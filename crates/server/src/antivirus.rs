//! Optional virus scanning with ClamAV (`clamd`), over its socket protocol.
//!
//! Set up in the Admin Center: the clamd address (`/run/clamav/clamd.ctl` or
//! `unix:/path` for its local socket, `host:port` for TCP), whether mail and
//! files are scanned, and what happens when clamd can't be reached (let
//! things through with a warning, or refuse them for now).
//!
//! Mail: incoming mail from other servers is refused (`550 5.7.1`) and sent
//! mail is not sent when clamd finds something. Files: uploads in the web
//! app and through share links, WebDAV/Nextcloud uploads and files in chats
//! are refused. Anything larger than the size limit isn't scanned (clamd has
//! a stream limit of its own, 25 MB by default). Finds are recorded in the
//! audit log (`antivirus.found`).
//!
//! The protocol: `zINSTREAM\0`, then chunks of `<u32 length><bytes>`, then a
//! zero length; clamd answers `stream: OK`, `stream: <name> FOUND` or `…
//! ERROR`. The sockets are plain blocking ones with timeouts, so scans can
//! run from synchronous code too.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::app::Shared;

const TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK: usize = 64 * 1024;

/// The standard EICAR test file, which every scanner reports.
pub const EICAR: &[u8] = br"X5O!P%@AP[4\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AntivirusSettings {
    pub enabled: bool,
    /// clamd's address: a socket path (`/run/clamav/clamd.ctl`,
    /// `unix:/path`) or `host:port`.
    pub address: String,
    pub scan_mail: bool,
    pub scan_files: bool,
    /// Refuse mail and files while clamd can't be reached (else they pass).
    pub fail_closed: bool,
    /// Larger things aren't scanned (MB).
    pub max_mb: u32,
}

impl Default for AntivirusSettings {
    fn default() -> Self {
        AntivirusSettings { enabled: false, address: "/run/clamav/clamd.ctl".into(), scan_mail: true, scan_files: true, fail_closed: false, max_mb: 25 }
    }
}

impl AntivirusSettings {
    pub fn validate(&self) -> Result<()> {
        if self.enabled && self.address.trim().is_empty() {
            bail!("Enter clamd's address.");
        }
        if !(1..=1024).contains(&self.max_mb) {
            bail!("The size limit is between 1 and 1024 MB.");
        }
        if self.address.len() > 300 || self.address.contains(char::is_whitespace) {
            bail!("Not a valid clamd address.");
        }
        Ok(())
    }
}

trait Conn: Read + Write {}
impl<T: Read + Write> Conn for T {}

fn connect(address: &str) -> Result<Box<dyn Conn>> {
    let a = address.trim();
    let path = a.strip_prefix("unix:").or_else(|| a.starts_with('/').then_some(a));
    if let Some(path) = path {
        #[cfg(unix)]
        {
            let s = std::os::unix::net::UnixStream::connect(path).map_err(|e| anyhow!("clamd at {path}: {e}"))?;
            s.set_read_timeout(Some(TIMEOUT))?;
            s.set_write_timeout(Some(TIMEOUT))?;
            return Ok(Box::new(s));
        }
        #[cfg(not(unix))]
        bail!("Unix sockets aren't available here ({path}).");
    }
    let addr = a.strip_prefix("tcp:").unwrap_or(a);
    let mut last = None;
    for sa in std::net::ToSocketAddrs::to_socket_addrs(addr).map_err(|e| anyhow!("clamd at {addr}: {e}"))? {
        match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
            Ok(s) => {
                s.set_read_timeout(Some(TIMEOUT))?;
                s.set_write_timeout(Some(TIMEOUT))?;
                return Ok(Box::new(s));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow!("clamd at {addr}: {}", last.map_or("no address".to_string(), |e| e.to_string())))
}

fn answer(c: &mut dyn Conn) -> Result<String> {
    let mut out = Vec::new();
    let mut b = [0u8; 512];
    loop {
        let n = c.read(&mut b)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[..n]);
        if out.contains(&0) || out.len() > 4096 {
            break;
        }
    }
    let s = String::from_utf8_lossy(&out);
    Ok(s.trim_end_matches(['\0', '\n']).trim().to_string())
}

/// clamd's version line (`ClamAV 1.0.3/27100/…`).
pub fn version(address: &str) -> Result<String> {
    let mut c = connect(address)?;
    c.write_all(b"zVERSION\0")?;
    answer(&mut *c)
}

/// Scans bytes: `None` when clean, the name of what was found otherwise.
pub fn scan(address: &str, data: &[u8]) -> Result<Option<String>> {
    crate::netlimit::give_back();
    let mut c = connect(address)?;
    c.write_all(b"zINSTREAM\0")?;
    for chunk in data.chunks(CHUNK) {
        c.write_all(&(chunk.len() as u32).to_be_bytes())?;
        c.write_all(chunk)?;
    }
    c.write_all(&0u32.to_be_bytes())?;
    c.flush()?;
    let a = answer(&mut *c)?;
    parse_answer(&a)
}

fn parse_answer(a: &str) -> Result<Option<String>> {
    let rest = a.strip_prefix("stream:").unwrap_or(a).trim();
    if rest == "OK" {
        return Ok(None);
    }
    if let Some(name) = rest.strip_suffix("FOUND") {
        return Ok(Some(name.trim().to_string()));
    }
    bail!("clamd: {a}")
}

/// What scanning decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Clean, not scanned (off, too large) or clamd unreachable with
    /// fail-open.
    Pass,
    /// Something was found.
    Infected(String),
    /// clamd couldn't be asked and the setting says to refuse.
    Unavailable,
}

fn check(app: &Shared, data: &[u8], mail: bool, who: &str, what: &str) -> Verdict {
    let s = app.antivirus();
    if !s.enabled || (mail && !s.scan_mail) || (!mail && !s.scan_files) {
        return Verdict::Pass;
    }
    if data.len() as u64 > u64::from(s.max_mb) * 1024 * 1024 {
        return Verdict::Pass;
    }
    match scan(&s.address, data) {
        Ok(None) => Verdict::Pass,
        Ok(Some(name)) => {
            tracing::warn!(%who, %what, %name, "virus found");
            app.store.audit(who, "antivirus.found", &format!("{what}: {name}"));
            Verdict::Infected(name)
        }
        Err(e) => {
            tracing::warn!("virus scan failed: {e:#}");
            if s.fail_closed { Verdict::Unavailable } else { Verdict::Pass }
        }
    }
}

impl Verdict {
    /// `Err` with a message for the person when a file must not be stored.
    pub fn refuses_file(self) -> std::result::Result<(), String> {
        match self {
            Verdict::Pass => Ok(()),
            Verdict::Infected(v) => Err(format!("The file contains a virus ({v}) and was not stored.")),
            Verdict::Unavailable => Err("Files can't be checked for viruses right now; please try again later.".into()),
        }
    }
}

/// Scans a file being stored.
pub fn check_new(app: &Shared, who: &str, name: &str, data: &[u8]) -> Verdict {
    check(app, data, false, who, name)
}

/// Scans a file being stored; `Err` with a message for the person when it
/// must not be stored.
pub fn check_file(app: &Shared, who: &str, name: &str, data: &[u8]) -> std::result::Result<(), String> {
    check_new(app, who, name, data).refuses_file()
}

/// Scans a message a client stores itself (IMAP `APPEND`, EWS, drafts);
/// `Err` with a message when it must not be stored.
pub async fn check_stored_mail(app: &Shared, who: &str, what: &str, raw: &[u8]) -> std::result::Result<(), String> {
    match check_mail(app, who, what, raw).await {
        Verdict::Pass => Ok(()),
        Verdict::Infected(v) => Err(format!("The message contains a virus ({v}) and was not stored.")),
        Verdict::Unavailable => Err("Mail can't be checked for viruses right now; please try again later.".into()),
    }
}

/// The same, scanning right here (for callers that aren't async).
pub fn check_stored_mail_now(app: &Shared, who: &str, what: &str, raw: &[u8]) -> std::result::Result<(), String> {
    match check(app, raw, true, who, what) {
        Verdict::Pass => Ok(()),
        Verdict::Infected(v) => Err(format!("The message contains a virus ({v}) and was not stored.")),
        Verdict::Unavailable => Err("Mail can't be checked for viruses right now; please try again later.".into()),
    }
}

/// Scans a message (in a blocking thread).
pub async fn check_mail(app: &Shared, who: &str, what: &str, raw: &[u8]) -> Verdict {
    let s = app.antivirus();
    if !s.enabled || !s.scan_mail {
        return Verdict::Pass;
    }
    let (app2, who, what, raw) = (app.clone(), who.to_string(), what.to_string(), raw.to_vec());
    let scan = tokio::task::spawn_blocking(move || check(&app2, &raw, true, &who, &what)).await;
    scan.unwrap_or(if s.fail_closed { Verdict::Unavailable } else { Verdict::Pass })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A tiny clamd for tests: answers VERSION and INSTREAM (finding EICAR).
    pub fn fake_clamd() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                std::thread::spawn(move || {
                    let mut cmd = Vec::new();
                    let mut b = [0u8; 1];
                    while s.read_exact(&mut b).is_ok() && b[0] != 0 {
                        cmd.push(b[0]);
                    }
                    match cmd.as_slice() {
                        b"zVERSION" => {
                            let _ = s.write_all(b"ClamAV 1.0.0/1/test\0");
                        }
                        b"zINSTREAM" => {
                            let mut data = Vec::new();
                            loop {
                                let mut n = [0u8; 4];
                                if s.read_exact(&mut n).is_err() {
                                    return;
                                }
                                let n = u32::from_be_bytes(n) as usize;
                                if n == 0 {
                                    break;
                                }
                                let mut c = vec![0u8; n];
                                if s.read_exact(&mut c).is_err() {
                                    return;
                                }
                                data.extend(c);
                            }
                            let found = data.windows(EICAR.len()).any(|w| w == EICAR);
                            let _ = s.write_all(if found { b"stream: Win.Test.EICAR_HDB-1 FOUND\0" as &[u8] } else { b"stream: OK\0" });
                        }
                        _ => {
                            let _ = s.write_all(b"UNKNOWN COMMAND\0");
                        }
                    }
                });
            }
        });
        addr
    }

    #[test]
    fn scanning() {
        let addr = fake_clamd();
        assert!(version(&addr).unwrap().starts_with("ClamAV"));
        assert_eq!(scan(&addr, b"hello").unwrap(), None);
        let big: Vec<u8> = [vec![b'x'; 200_000], EICAR.to_vec()].concat();
        assert_eq!(scan(&addr, &big).unwrap().as_deref(), Some("Win.Test.EICAR_HDB-1"));
        assert!(scan("127.0.0.1:1", b"x").is_err());
        assert_eq!(parse_answer("stream: OK").unwrap(), None);
        assert!(parse_answer("INSTREAM size limit exceeded. ERROR").is_err());
    }

    #[test]
    fn settings_decide() {
        let (app, _) = crate::app::App::test();
        assert_eq!(check(&app, EICAR, false, "a", "x"), Verdict::Pass, "off by default");
        let addr = fake_clamd();
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(AntivirusSettings { enabled: true, address: addr, ..Default::default() }), ..Default::default() }).unwrap();
        assert!(check_file(&app, "a@example.com", "x.com", EICAR).unwrap_err().contains("EICAR"));
        assert!(check_file(&app, "a@example.com", "ok.txt", b"fine").is_ok());
        // Unreachable: through by default, refused when set so.
        let dead = AntivirusSettings { enabled: true, address: "127.0.0.1:1".into(), ..Default::default() };
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(dead.clone()), ..Default::default() }).unwrap();
        assert!(check_file(&app, "a", "x", EICAR).is_ok());
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(AntivirusSettings { fail_closed: true, ..dead }), ..Default::default() }).unwrap();
        assert!(check_file(&app, "a", "x", b"x").is_err());
    }

    #[tokio::test]
    async fn sent_mail_is_scanned() {
        let (app, user) = crate::app::App::test();
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(AntivirusSettings { enabled: true, address: fake_clamd(), ..Default::default() }), ..Default::default() }).unwrap();
        let mail = |body: &[u8]| [format!("From: {}\r\nTo: {}\r\nSubject: t\r\n\r\n", user.email, user.email).as_bytes(), body].concat();
        let err = crate::smtp::submit::send(&app, &user, mail(EICAR), Default::default()).await.unwrap_err();
        assert!(err.to_string().contains("virus"));
        crate::smtp::submit::send(&app, &user, mail(b"hello"), Default::default()).await.unwrap();
        assert!(app.store.audit_actions().unwrap().iter().any(|a| a == "antivirus.found"));
    }

    #[tokio::test]
    async fn stored_mail_is_scanned() {
        let (app, _) = crate::app::App::test();
        let mail = [b"Subject: t\r\n\r\n".as_slice(), EICAR].concat();
        assert!(check_stored_mail(&app, "a", "APPEND", &mail).await.is_ok(), "off");
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(AntivirusSettings { enabled: true, address: fake_clamd(), ..Default::default() }), ..Default::default() }).unwrap();
        assert!(check_stored_mail(&app, "a", "APPEND", &mail).await.unwrap_err().contains("virus"));
        assert!(check_stored_mail_now(&app, "a", "draft", &mail).is_err());
        assert!(check_stored_mail_now(&app, "a", "draft", b"Subject: t\r\n\r\nhello").is_ok());
    }
}
