//! Status checks for the Admin Center: whether the server is set up so that
//! everything works — data directory writable and owned by the service user,
//! enough disk space, database reachable, a TLS certificate that is valid and
//! covers the server's names, a reverse proxy that is trusted, and blocklists
//! that answer.
//!
//! Each check returns an id, a state (`ok`, `warn`, `error`) and values for
//! the Admin Center's texts; the texts themselves live in the Admin Center so
//! they follow its language.

use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;

use crate::app::App;

/// Below this much free space (bytes) or share, the disk check warns.
const LOW_SPACE: u64 = 2 << 30;
const LOW_SHARE: f64 = 0.05;
/// Days before the certificate runs out when the check starts to warn.
const CERT_WARN_DAYS: i64 = 14;

/// Proxies that sent forwarding headers without being trusted, with when.
static UNTRUSTED: Mutex<Vec<(IpAddr, i64)>> = Mutex::new(Vec::new());
/// The last request through a trusted proxy: when, and whether it said https.
static TRUSTED_SEEN: Mutex<Option<(i64, bool)>> = Mutex::new(None);

/// A request came with `X-Forwarded-For` from `peer`. `trusted` says whether
/// the server took the client address from it.
pub fn note_forwarded(peer: IpAddr, trusted: bool, proto_https: bool) {
    let now = crate::store::now();
    if trusted {
        *TRUSTED_SEEN.lock().unwrap_or_else(|e| e.into_inner()) = Some((now, proto_https));
        return;
    }
    let mut g = UNTRUSTED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = g.iter_mut().find(|(ip, _)| *ip == peer) {
        e.1 = now;
    } else if g.len() < 16 {
        g.push((peer, now));
    }
}

fn check(id: &str, state: &str, values: Value) -> Value {
    json!({ "id": id, "state": state, "values": values })
}

/// All checks, in the order the Admin Center shows them. Blocking (file
/// system, database): run it off the async threads.
pub fn checks(app: &App) -> Vec<Value> {
    let cfg = &app.cfg;
    let mut out = vec![dir_check("dataDir", &cfg.data_dir)];
    if cfg.cloud.enabled {
        let files = cfg.cloud.files_dir(&cfg.data_dir);
        if !files.starts_with(&cfg.data_dir) {
            out.push(dir_check("filesDir", &files));
        }
    }
    out.push(database_check(app));
    out.push(tls_check(app));
    out.push(proxy_check(app));
    if app.spam().rspamd.is_none() && app.spam().builtin {
        let refused = crate::antispam::refused_lists();
        out.push(check("blocklists", if refused.is_empty() { "ok" } else { "warn" }, json!({ "lists": refused })));
    }
    out
}

/// Writable, owned by the service user, enough free space.
fn dir_check(id: &str, dir: &Path) -> Value {
    let path = dir.display().to_string();
    let meta = match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return check(id, "error", json!({ "path": path, "problem": "notDir" })),
        Err(e) => return check(id, "error", json!({ "path": path, "problem": "missing", "error": e.to_string() })),
    };
    let probe = dir.join(".ondura-write-test");
    if let Err(e) = std::fs::write(&probe, b"") {
        let problem = if e.raw_os_error() == Some(30) { "sandbox" } else { "notWritable" };
        return check(id, "error", json!({ "path": path, "problem": problem, "error": e.to_string(), "user": process_user() }));
    }
    let _ = std::fs::remove_file(&probe);
    let (free, total) = disk_space(dir).unwrap_or((0, 0));
    let mut values = json!({ "path": path, "free": free, "total": total, "user": process_user() });
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me {
        values["problem"] = json!("owner");
        values["owner"] = json!(user_name(meta.uid()).unwrap_or_else(|| meta.uid().to_string()));
        return check(id, "warn", values);
    }
    if low_space(free, total) {
        values["problem"] = json!("space");
        return check(id, "warn", values);
    }
    check(id, "ok", values)
}

/// Whether so little is free that the disk check warns.
fn low_space(free: u64, total: u64) -> bool {
    total > 0 && (free < LOW_SPACE || (free as f64) < LOW_SHARE * total as f64)
}

/// The disks the server stores on, for the load card: the one with the data
/// directory, and the one with the files when that is another.
pub fn disks(app: &App) -> Vec<Value> {
    use std::os::unix::fs::MetadataExt;
    let cfg = &app.cfg;
    let mut dirs = vec![("data", cfg.data_dir.clone())];
    if cfg.cloud.enabled {
        dirs.push(("files", cfg.cloud.files_dir(&cfg.data_dir)));
    }
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for (id, dir) in dirs {
        // (The files directory is only made with the first file.)
        let Ok(device) = std::fs::metadata(&dir).map(|m| m.dev()) else { continue };
        if seen.contains(&device) {
            continue;
        }
        seen.push(device);
        // (Not every file system says how large it is.)
        if let Some((free, total)) = disk_space(&dir).filter(|(_, total)| *total > 0) {
            out.push(json!({ "id": id, "free": free, "total": total, "low": low_space(free, total) }));
        }
    }
    out
}

/// Free and total bytes of the file system holding `dir`.
pub(crate) fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid NUL-terminated path and `st` is plain data that
    // statvfs fills in.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = st.f_frsize as u64;
    Some((st.f_bavail as u64 * frsize, st.f_blocks as u64 * frsize))
}

/// The user the server runs as, by name.
fn process_user() -> String {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    user_name(uid).unwrap_or_else(|| uid.to_string())
}

/// A user's name from /etc/passwd.
fn user_name(uid: u32) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|l| {
        let mut f = l.split(':');
        let name = f.next()?;
        let id: u32 = f.nth(1)?.parse().ok()?;
        (id == uid).then(|| name.to_string())
    })
}

fn database_check(app: &App) -> Value {
    let backend = match app.cfg.database.backend {
        crate::config::DbBackend::Postgres => "PostgreSQL",
        crate::config::DbBackend::Sqlite => "SQLite",
    };
    match app.store.domains() {
        // SQLite works, but PostgreSQL is the backend meant for servers.
        Ok(_) if backend == "SQLite" => check("database", "warn", json!({ "backend": backend, "problem": "sqlite" })),
        Ok(_) => check("database", "ok", json!({ "backend": backend })),
        Err(e) => check("database", "error", json!({ "backend": backend, "problem": "unreachable", "error": format!("{e:#}") })),
    }
}

/// The certificate at `[tls] cert`: readable, valid, not self-signed and
/// covering the host names. SMTP, IMAP and POP3 use it even behind a proxy.
fn tls_check(app: &App) -> Value {
    let cfg = &app.cfg;
    let Some(path) = cfg.tls.cert.as_ref() else {
        return check("tls", "error", json!({ "problem": "none" }));
    };
    let file = path.display().to_string();
    let pem = match std::fs::read(path) {
        Ok(p) => p,
        Err(e) => return check("tls", "error", json!({ "path": file, "problem": "unreadable", "error": e.to_string() })),
    };
    let Some(der) = CertificateDer::pem_slice_iter(&pem).find_map(|c| c.ok()) else {
        return check("tls", "error", json!({ "path": file, "problem": "unreadable", "error": "no certificate in the file" }));
    };
    let cert = match crate::smime::cert::Cert::parse(der.as_ref()) {
        Ok(c) => c,
        Err(e) => return check("tls", "error", json!({ "path": file, "problem": "unreadable", "error": format!("{e:#}") })),
    };
    let days = (cert.not_after - crate::store::now()).div_euclid(86_400);
    let mut names: Vec<String> = vec![cfg.hostname.to_ascii_lowercase()];
    for n in cfg.mail_hostname.iter().chain(cfg.http.apps.values()) {
        let n = n.to_ascii_lowercase();
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let missing: Vec<String> = names.into_iter().filter(|n| !cert.dns_names.iter().any(|c| name_matches(c, n))).collect();
    let mut values = json!({ "path": file, "days": days, "issuer": cert.issuer, "names": cert.dns_names, "missing": missing });
    let (state, problem) = if days < 0 {
        ("error", "expired")
    } else if !missing.is_empty() {
        ("warn", "names")
    } else if cert.subject_raw == cert.issuer_raw {
        ("warn", "selfSigned")
    } else if days < CERT_WARN_DAYS {
        ("warn", "expiring")
    } else {
        ("ok", "")
    };
    if !problem.is_empty() {
        values["problem"] = json!(problem);
    }
    check("tls", state, values)
}

/// A certificate name (`*.example.com` or `mail.example.com`) covers `host`.
fn name_matches(cert_name: &str, host: &str) -> bool {
    let c = cert_name.trim_end_matches('.').to_ascii_lowercase();
    match c.strip_prefix("*.") {
        Some(base) => host.split_once('.').is_some_and(|(first, rest)| !first.is_empty() && rest == base),
        None => c == host,
    }
}

/// Behind a reverse proxy, the proxy must be trusted so the server sees the
/// visitors' addresses (sign-in limits, audit log) — and it must say https.
fn proxy_check(app: &App) -> Value {
    let http = &app.cfg.http;
    let since = crate::store::now() - 86_400;
    let untrusted: Vec<String> = UNTRUSTED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, at)| *at >= since).map(|(ip, _)| ip.to_string()).collect();
    let trusted: Vec<String> = http.trusted_proxies.iter().map(|ip| ip.to_string()).collect();
    if !untrusted.is_empty() {
        return check("proxy", "warn", json!({ "problem": if http.behind_proxy { "untrusted" } else { "notBehind" }, "untrusted": untrusted, "trusted": trusted }));
    }
    if !http.behind_proxy {
        return check("proxy", "ok", json!({ "mode": "direct" }));
    }
    let seen = *TRUSTED_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    match seen {
        Some((at, false)) if at >= since => check("proxy", "warn", json!({ "problem": "proto", "trusted": trusted })),
        _ => check("proxy", "ok", json!({ "mode": "proxy", "trusted": trusted })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_names() {
        assert!(name_matches("*.mirracloud.de", "drive.mirracloud.de"));
        assert!(!name_matches("*.mirracloud.de", "mirracloud.de"));
        assert!(!name_matches("*.mirracloud.de", "a.b.mirracloud.de"));
        assert!(name_matches("Mail.Example.com.", "mail.example.com"));
    }

    #[test]
    fn certificate_names_are_read() {
        let c = rcgen::generate_simple_self_signed(vec!["*.example.com".to_string(), "mail.example.org".to_string()]).unwrap();
        let cert = crate::smime::cert::Cert::parse(c.cert.der()).unwrap();
        assert_eq!(cert.dns_names, vec!["*.example.com".to_string(), "mail.example.org".to_string()]);
        assert!(cert.dns_names.iter().any(|n| name_matches(n, "drive.example.com")));
        assert_eq!(cert.subject_raw, cert.issuer_raw);
    }

    #[test]
    fn data_dir_checks() {
        let dir = std::env::temp_dir().join(format!("ondura-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = dir_check("dataDir", &dir);
        assert_ne!(c["state"], "error", "{c}");
        assert!(c["values"]["total"].as_u64().unwrap() > 0);
        let c = dir_check("dataDir", &dir.join("missing"));
        assert_eq!(c["state"], "error");
        assert_eq!(c["values"]["problem"], "missing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn all_checks_run() {
        let (app, _) = App::test();
        let list = checks(&app);
        let ids: Vec<&str> = list.iter().filter_map(|c| c["id"].as_str()).collect();
        assert!(ids.contains(&"dataDir") && ids.contains(&"database") && ids.contains(&"tls") && ids.contains(&"proxy"), "{ids:?}");
    }
}
