//! `ondura-server certificate`: a Let's Encrypt certificate for the server's
//! host name, obtained with certbot.
//!
//! The running server answers the HTTP-01 challenge itself: certbot writes the
//! challenge files into `<data_dir>/acme` (webroot mode) and the plain HTTP
//! listener serves them under `/.well-known/acme-challenge/`. So neither the
//! first certificate nor the renewals (certbot's own timer) need port 80 to
//! be free. certbot stores `ondura-server certificate install` as the deploy
//! hook of the certificate, which copies each renewed certificate to the
//! paths in `[tls]`; the server picks it up without a restart.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::Config;

const CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

/// Folder certbot writes the challenge files into (`--webroot-path`).
pub fn webroot(data_dir: &Path) -> PathBuf {
    data_dir.join("acme")
}

/// The file for a request path under `/.well-known/acme-challenge/`, if the
/// token is well-formed (base64url, as ACME tokens are) and the file exists.
pub fn challenge_file(data_dir: &Path, request_path: &str) -> Option<PathBuf> {
    let token = request_path.strip_prefix(CHALLENGE_PREFIX)?;
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let file = webroot(data_dir).join(".well-known/acme-challenge").join(token);
    file.is_file().then_some(file)
}

/// Options of `ondura-server certificate`.
pub struct Request {
    /// Address for Let's Encrypt's expiry notices.
    pub email: Option<String>,
    /// More host names in the same certificate (e.g. autodiscover.example.com).
    pub domains: Vec<String>,
    /// Let's Encrypt's staging environment (untrusted certificates, generous limits).
    pub staging: bool,
    /// Ask Let's Encrypt for a test run without saving a certificate.
    pub dry_run: bool,
    /// Skip the check that the server can be reached under its host name.
    pub skip_check: bool,
}

pub fn obtain(config_path: &Path, cfg: &Config, req: Request) -> Result<()> {
    if !is_root() {
        bail!("run this as root (sudo ondura-server certificate …)");
    }
    let (Some(_), Some(_)) = (&cfg.tls.cert, &cfg.tls.key) else {
        bail!("set `cert` and `key` under [tls] in {} first", config_path.display());
    };
    let certbot = which("certbot").ok_or_else(|| anyhow!("certbot is not installed: sudo apt install certbot"))?;
    let Some(listener) = cfg.http.http.first().copied() else {
        bail!("Let's Encrypt checks the host name over plain HTTP on port 80: add http = [\"[::]:80\"] under [http] in {} and restart the server", config_path.display());
    };
    if listener.port() != 80 && !cfg.http.behind_proxy {
        println!("Note: the HTTP listener is on port {}, but Let's Encrypt connects to port 80.", listener.port());
    }

    let dir = webroot(&cfg.data_dir).join(".well-known/acme-challenge");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    for d in [webroot(&cfg.data_dir), webroot(&cfg.data_dir).join(".well-known"), dir.clone()] {
        set_mode(&d, 0o755)?;
    }

    // Before asking Let's Encrypt (whose limits allow only a few failed
    // attempts an hour): does the server answer a challenge file at all?
    let token = format!("ondura-check-{:016x}", rand::random::<u64>());
    let probe = dir.join(&token);
    std::fs::write(&probe, &token).context("write the test file")?;
    set_mode(&probe, 0o644)?;
    let path = format!("{CHALLENGE_PREFIX}{token}");
    let local = loopback(listener).iter().any(|a| fetch(*a, &cfg.hostname, &path).is_some_and(|b| b == token));
    let public = req.skip_check || !local || reachable(&cfg.hostname, &path, &token);
    let _ = std::fs::remove_file(&probe);
    if !local {
        bail!("Ondura Server doesn't answer on {listener}. Start it first (systemctl start ondura-server) – until it has a certificate it uses a self-signed one.");
    }
    if !public {
        bail!(
            "http://{0}/ doesn't reach this server. Check that the DNS records (A/AAAA) of {0} point here and that port 80 is open in the firewall, \
             or run again with --skip-check if this server can't reach itself under its public address.",
            cfg.hostname
        );
    }

    let exe = std::env::current_exe().context("find own executable")?;
    let hook = format!("{} --config {} certificate install", shell_quote(&exe.to_string_lossy()), shell_quote(&config_path.to_string_lossy()));
    let mut cmd = Command::new(&certbot);
    cmd.args(["certonly", "--non-interactive", "--agree-tos", "--expand", "--webroot"]);
    cmd.arg("--webroot-path").arg(webroot(&cfg.data_dir));
    cmd.arg("--cert-name").arg(&cfg.hostname);
    // The host name, the mail server's, the apps' own host names ([http.apps])
    // and any more asked for.
    let mut domains = vec![cfg.hostname.clone()];
    for d in cfg.mail_hostname.iter().chain(cfg.http.apps.values()).chain(&req.domains).map(|d| d.to_ascii_lowercase()) {
        if !domains.contains(&d) {
            domains.push(d);
        }
    }
    for domain in &domains {
        cmd.arg("-d").arg(domain);
    }
    match &req.email {
        Some(email) => cmd.arg("-m").arg(email),
        None => cmd.arg("--register-unsafely-without-email"),
    };
    cmd.arg("--deploy-hook").arg(&hook);
    if req.staging {
        cmd.arg("--test-cert");
    }
    if req.dry_run {
        cmd.arg("--dry-run");
    }
    let status = cmd.status().with_context(|| format!("run {}", certbot.display()))?;
    if !status.success() {
        bail!("certbot failed (see above)");
    }
    if req.dry_run {
        println!("Test run passed; no certificate was saved.");
        return Ok(());
    }
    // certbot runs the deploy hook only when it issued a certificate; install
    // the current one in any case (e.g. it was still valid and kept).
    install(cfg, Some(lineage(&cfg.hostname)))?;
    println!("Renewals run automatically (certbot's timer) and are installed the same way.");
    Ok(())
}

/// `ondura-server certificate install`: copies the certificate of `lineage`
/// (certbot's `RENEWED_LINEAGE` when run as its deploy hook) to the paths in
/// `[tls]`, readable by the service's group.
pub fn install(cfg: &Config, lineage: Option<PathBuf>) -> Result<()> {
    let lineage = lineage.or_else(|| std::env::var_os("RENEWED_LINEAGE").map(PathBuf::from)).unwrap_or_else(|| self::lineage(&cfg.hostname));
    let (Some(cert), Some(key)) = (&cfg.tls.cert, &cfg.tls.key) else {
        bail!("no `cert` and `key` under [tls] in the configuration");
    };
    let gid = group_id("ondura");
    for (from, to, what) in [(lineage.join("fullchain.pem"), cert, "certificate"), (lineage.join("privkey.pem"), key, "key")] {
        let data = std::fs::read(&from).with_context(|| format!("read {}", from.display()))?;
        if let Some(dir) = to.parent()
            && !dir.exists()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
            set_mode(dir, 0o750)?;
            if let Some(gid) = gid {
                std::os::unix::fs::chown(dir, None, Some(gid))?;
            }
        }
        // Written next to the target and renamed: the server never reads a half-written file.
        let tmp = to.with_extension("new");
        {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp).with_context(|| format!("write {}", tmp.display()))?;
            set_mode(&tmp, 0o640)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        if let Some(gid) = gid {
            std::os::unix::fs::chown(&tmp, None, Some(gid))?;
        }
        std::fs::rename(&tmp, to).with_context(|| format!("replace {}", to.display()))?;
        println!("Installed the {what} as {}", to.display());
    }
    println!("Ondura Server uses the new certificate within five minutes, without a restart.");
    Ok(())
}

fn lineage(hostname: &str) -> PathBuf {
    Path::new("/etc/letsencrypt/live").join(hostname)
}

/// Loopback addresses to reach a listener on this machine.
fn loopback(listener: SocketAddr) -> Vec<SocketAddr> {
    let port = listener.port();
    if listener.ip().is_unspecified() {
        vec![SocketAddr::from(([127, 0, 0, 1], port)), SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))]
    } else {
        vec![listener]
    }
}

/// Whether one of the host name's addresses serves the probe on port 80.
fn reachable(hostname: &str, path: &str, expect: &str) -> bool {
    let Ok(addrs) = (hostname, 80).to_socket_addrs() else { return false };
    addrs.into_iter().any(|a| fetch(a, hostname, path).is_some_and(|b| b == expect))
}

/// A plain HTTP GET; the body of a 200 answer.
fn fetch(addr: SocketAddr, host: &str, path: &str) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").ok()?;
    let mut buf = Vec::new();
    s.take(64 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?;
    if status.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    Some(body.trim().to_string())
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(["/usr/bin", "/usr/local/bin", "/snap/bin"].map(PathBuf::from))
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// Group id from /etc/group.
fn group_id(name: &str) -> Option<u32> {
    std::fs::read_to_string("/etc/group").ok()?.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == name).then(|| f.nth(1)?.parse().ok()).flatten()
    })
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| format!("set permissions of {}", path.display()))
}

fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false)
}

/// Single-quoted for the shell that runs certbot's hooks.
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_tokens() {
        let dir = std::env::temp_dir().join(format!("ondura-acme-{}", std::process::id()));
        let files = webroot(&dir).join(".well-known/acme-challenge");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("abc-DEF_123"), "x").unwrap();
        assert!(challenge_file(&dir, "/.well-known/acme-challenge/abc-DEF_123").is_some());
        assert!(challenge_file(&dir, "/.well-known/acme-challenge/missing").is_none());
        assert!(challenge_file(&dir, "/.well-known/acme-challenge/../../config.toml").is_none());
        assert!(challenge_file(&dir, "/.well-known/acme-challenge/").is_none());
        assert!(challenge_file(&dir, "/.well-known/acme-challenge/a%2Fb").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/usr/bin/ondura-server"), "/usr/bin/ondura-server");
        assert_eq!(shell_quote("/opt/my server/x"), "'/opt/my server/x'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}
