//! Outbound queue: delivery to remote servers via MX (or a configured
//! relay), retries with back-off, bounces.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures::{FutureExt, StreamExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::app::Shared;
use crate::maillog::{self, Direction, Event, Outcome as LogOutcome};
use crate::mime::{self, Outgoing};
use crate::model::Person;
use crate::store::{QueuedMessage, now};
use crate::tls;

use super::conn::{Conn, Stream};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    Permanent(String),
    Temporary(String),
}

/// Messages under way at once, and those of them to the same domain (or all
/// of them, through a relay). Who runs the other server decides how long a
/// delivery takes: with several at once, a slow one holds up its own mail
/// and not everybody's.
const AT_ONCE: usize = 20;
const PER_DOMAIN: usize = 3;
/// Domains served at once by one message.
const DOMAINS_AT_ONCE: usize = 5;

/// The longest a delivery to one domain may take, however slowly its servers
/// answer.
const LONGEST: Duration = Duration::from_secs(20 * 60);

/// Queue worker: runs forever.
pub async fn run(app: Shared) {
    work_off(app, |app, msg| async move { attempt(&app, msg).await }).await;
}

struct UnderWay {
    id: i64,
    domains: BTreeSet<String>,
}

async fn work_off<W: Future<Output = ()> + Send + 'static>(app: Shared, attempt: impl Fn(Shared, QueuedMessage) -> W) {
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut under_way: HashMap<tokio::task::Id, UnderWay> = HashMap::new();
    loop {
        let due = app.store.due_messages(500).unwrap_or_else(|e| {
            warn!("queue: {e:#}");
            Vec::new()
        });
        for (id, recipients) in due {
            if under_way.len() >= AT_ONCE {
                break;
            }
            let domains: BTreeSet<String> = match &app.cfg.smtp.relay {
                Some(relay) => [relay.clone()].into(),
                None => recipients.iter().map(|r| domain_of(r)).collect(),
            };
            let full = |d: &String| under_way.values().filter(|u| u.domains.contains(d)).count() >= PER_DOMAIN;
            if under_way.values().any(|u| u.id == id) || domains.iter().any(full) {
                continue;
            }
            match app.store.start_attempt(id, backoff) {
                Ok(Some(msg)) => {
                    under_way.insert(tasks.spawn(attempt(app.clone(), msg)).id(), UnderWay { id, domains });
                }
                Ok(None) => {}
                Err(e) => warn!(id, "queue: {e:#}"),
            }
        }
        tokio::select! {
            Some(done) = tasks.join_next_with_id() => {
                let task = done.as_ref().map_or_else(|e| e.id(), |(id, ())| *id);
                if let (Some(u), Err(e)) = (under_way.remove(&task), done) {
                    warn!(id = u.id, "delivery attempt broke off: {}", crate::services::failure(e));
                }
            }
            _ = app.queue_wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
    }
}

fn domain_of(address: &str) -> String {
    address.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()).unwrap_or_default()
}

fn backoff(attempts: i64) -> i64 {
    const STEPS: [i64; 7] = [300, 600, 1800, 3600, 7200, 14_400, 28_800];
    STEPS[(attempts as usize).min(STEPS.len() - 1)]
}

async fn attempt(app: &Shared, msg: QueuedMessage) {
    let mut by_domain: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &msg.recipients {
        by_domain.entry(domain_of(r)).or_default().push(r.clone());
    }
    let mut retry = Vec::new();
    let mut failed = Vec::new();
    let mut last_error = String::new();
    let subject = mime::parse_meta(&msg.mime).subject;
    let log = |outcome: LogOutcome, rcpt: &str, reason: &str| {
        maillog::record(&app.store, Event { direction: Direction::Out, outcome, sender: &msg.sender, recipient: rcpt, subject: &subject, reason, peer: "" });
    };
    let (sender, raw) = (msg.sender.as_str(), msg.mime.as_slice());
    let deliver = |(domain, rcpts): (String, Vec<String>)| async move { in_bounds(&rcpts, LONGEST, deliver_domain(app, &domain, sender, &rcpts, raw)).await };
    let at_once = if app.cfg.smtp.relay.is_some() { 1 } else { DOMAINS_AT_ONCE };
    let mut domains = futures::stream::iter(by_domain).map(deliver).buffer_unordered(at_once);
    while let Some(results) = domains.next().await {
        for (rcpt, outcome) in results {
            match outcome {
                Outcome::Delivered => {
                    info!(id = msg.id, %rcpt, "delivered");
                    log(LogOutcome::Sent, &rcpt, "");
                }
                Outcome::Permanent(e) => {
                    warn!(id = msg.id, %rcpt, "permanent failure: {e}");
                    log(LogOutcome::Bounced, &rcpt, &e);
                    failed.push((rcpt, e));
                }
                Outcome::Temporary(e) => {
                    last_error = format!("{rcpt}: {e}");
                    retry.push((rcpt, e));
                }
            }
        }
    }
    let expired = now() - msg.created > app.cfg.smtp.queue_lifetime_days * 86_400;
    if expired {
        failed.extend(retry.drain(..).map(|(r, e)| {
            let e = format!("{e} (gave up after {} days)", app.cfg.smtp.queue_lifetime_days);
            log(LogOutcome::Bounced, &r, &e);
            (r, e)
        }));
    }
    if !failed.is_empty() {
        bounce(app, &msg.sender, &msg.mime, &failed).await;
    }
    let result = if retry.is_empty() {
        app.store.dequeue(msg.id)
    } else {
        let rcpts: Vec<String> = retry.into_iter().map(|(r, _)| r).collect();
        app.store.defer(msg.id, &rcpts, now() + backoff(msg.attempts), &last_error)
    };
    if let Err(e) = result {
        warn!("queue update failed: {e:#}");
    }
}

/// A delivery to one domain, over after `longest` at the latest. What the
/// servers there answer concerns their recipients only: the outcome for the
/// message's other domains is kept, so nobody gets it a second time.
async fn in_bounds(rcpts: &[String], longest: Duration, delivery: impl Future<Output = Vec<(String, Outcome)>>) -> Vec<(String, Outcome)> {
    let why = match tokio::time::timeout(longest, AssertUnwindSafe(delivery).catch_unwind()).await {
        Ok(Ok(results)) => return results,
        Ok(Err(p)) => {
            warn!("delivery broke off: {}", crate::services::panic_text(p));
            "internal error"
        }
        Err(_) => "the mail server is too slow",
    };
    rcpts.iter().map(|r| (r.clone(), Outcome::Temporary(why.into()))).collect()
}

/// MX hosts of a domain, best first. `Err` for a null MX.
async fn mx_hosts(app: &Shared, domain: &str) -> std::result::Result<Vec<String>, Outcome> {
    let Some(dns) = &app.dns else { return Ok(vec![domain.to_string()]) };
    match dns.0.mx_lookup(format!("{domain}.")).await {
        Ok(lookup) => {
            let mut mx: Vec<(u16, String)> = lookup.answers().iter().filter_map(|r| match &r.data { hickory_resolver::proto::rr::RData::MX(m) => Some((m.preference, m.exchange.to_ascii())), _ => None }).collect();
            mx.sort();
            if mx.len() == 1 && (mx[0].1 == "." || mx[0].1.is_empty()) {
                return Err(Outcome::Permanent("556 5.1.10 Domain does not accept mail (null MX)".into()));
            }
            if mx.is_empty() {
                return Ok(vec![domain.to_string()]);
            }
            Ok(mx.into_iter().map(|(_, h)| h.trim_end_matches('.').to_string()).collect())
        }
        Err(e) if e.is_no_records_found() => Ok(vec![domain.to_string()]),
        Err(e) if e.is_nx_domain() => Err(Outcome::Permanent(format!("550 5.1.2 Domain {domain} does not exist"))),
        Err(e) => Err(Outcome::Temporary(format!("DNS lookup failed: {e}"))),
    }
}

async fn deliver_domain(app: &Shared, domain: &str, sender: &str, rcpts: &[String], raw: &[u8]) -> Vec<(String, Outcome)> {
    let all = |o: Outcome| rcpts.iter().map(|r| (r.clone(), o.clone())).collect::<Vec<_>>();
    if let Some(relay) = &app.cfg.smtp.relay {
        let (host, port) = relay.rsplit_once(':').map(|(h, p)| (h.to_string(), p.parse().unwrap_or(587))).unwrap_or((relay.clone(), 587));
        return match transmit(app, &host, port, true, false, sender, rcpts, raw).await {
            Ok(r) => r,
            Err(e) => all(Outcome::Temporary(format!("relay {host}: {e:#}"))),
        };
    }
    let mut hosts = match mx_hosts(app, domain).await {
        Ok(h) => h,
        Err(o) => return all(o),
    };
    // MTA-STS: an enforce policy requires verified TLS to a policy-listed MX.
    let sts = super::mtasts::policy(&app.store, domain).await;
    let secure = matches!(&sts, Some(p) if p.mode == super::mtasts::Mode::Enforce);
    if secure {
        let policy = sts.as_ref().unwrap();
        hosts.retain(|h| policy.allows_mx(h));
        if hosts.is_empty() {
            return all(Outcome::Temporary(format!("MTA-STS: no MX for {domain} matches the policy")));
        }
    }
    let mut last = Outcome::Temporary("no mail server reachable".into());
    for host in hosts.iter().take(5) {
        match transmit(app, host, 25, false, secure, sender, rcpts, raw).await {
            Ok(results) => return results,
            Err(e) => {
                warn!(%host, "SMTP delivery attempt failed: {e:#}");
                last = Outcome::Temporary(format!("{host}: {e:#}"));
            }
        }
    }
    all(last)
}

fn expect(code: u16, lines: &[String], ok: u16) -> Result<()> {
    if code / 100 == ok / 100 {
        Ok(())
    } else {
        Err(anyhow!("{code} {}", lines.join(" ")))
    }
}

/// Where a mail server found in the DNS may be. Who owns the domain writes
/// its records, also one that leads back to this machine or to nobody in
/// particular; a server on the local network is fine.
fn may_be_mail_server(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => !(a.octets()[0] == 0 || a.is_loopback() || a.is_link_local() || a.is_multicast() || a.is_broadcast()),
        IpAddr::V6(a) => !(a.is_unspecified() || a.is_loopback() || a.is_unicast_link_local() || a.is_multicast()),
    }
}

/// Connects to one of a mail server's addresses. Each has its own time: a
/// dead one, often the IPv6 address, must not use up that of the next.
async fn connect(host: &str, port: u16, from_dns: bool) -> Result<TcpStream> {
    let wait = Duration::from_secs(30);
    let found = tokio::time::timeout(wait, tokio::net::lookup_host((host, port))).await.map_err(|_| anyhow!("DNS lookup timeout"))??;
    let addrs: Vec<SocketAddr> = found.filter(|a| !from_dns || may_be_mail_server(a.ip())).take(6).collect();
    connect_first(&addrs, wait).await
}

async fn connect_first(addrs: &[SocketAddr], wait: Duration) -> Result<TcpStream> {
    let mut last = anyhow!("no address of a mail server");
    for a in addrs {
        match tokio::time::timeout(wait, TcpStream::connect(a)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => last = anyhow!("{}: {e}", a.ip()),
            Err(_) => last = anyhow!("{}: connect timeout", a.ip()),
        }
    }
    Err(last)
}

/// One SMTP transaction. `Err` means the whole attempt failed temporarily
/// (connection problems); per-recipient results otherwise.
#[allow(clippy::too_many_arguments)]
async fn transmit(app: &Shared, host: &str, port: u16, relay: bool, secure: bool, sender: &str, rcpts: &[String], raw: &[u8]) -> Result<Vec<(String, Outcome)>> {
    let mut c = Conn::new(Stream::Plain(connect(host, port, !relay && port == 25).await?));
    c.timeout = Duration::from_secs(300);
    if relay && port == 465 {
        c.connect_tls(tls::client_config(true), host).await?;
    }
    let (code, lines) = c.read_reply().await?;
    if code / 100 != 2 {
        return Ok(rcpts.iter().map(|r| (r.clone(), classify(code, &lines))).collect());
    }
    c.reply(&format!("EHLO {}", app.mail_hostname())).await?;
    let (code, mut ext) = c.read_reply().await?;
    expect(code, &ext, 250)?;
    let has = |ext: &[String], name: &str| ext.iter().any(|l| l.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case(name)));
    if !c.is_tls() && has(&ext, "STARTTLS") {
        c.reply("STARTTLS").await?;
        let (code, lines) = c.read_reply().await?;
        if code == 220 {
            // Verify the certificate for a relay or an MTA-STS enforce target;
            // a verification failure returns an error and the message is deferred.
            c.connect_tls(tls::client_config(relay || secure), host).await?;
            c.reply(&format!("EHLO {}", app.mail_hostname())).await?;
            let (code, e) = c.read_reply().await?;
            expect(code, &e, 250)?;
            ext = e;
        } else if relay || secure {
            return Err(anyhow!("STARTTLS required but refused: {code} {}", lines.join(" ")));
        }
    } else if (relay || secure) && !c.is_tls() {
        return Err(anyhow!("STARTTLS required but not offered"));
    }
    if relay && let (Some(u), Some(p)) = (&app.cfg.smtp.relay_username, &app.cfg.smtp.relay_password) {
        c.reply(&format!("AUTH PLAIN {}", B64.encode(format!("\0{u}\0{p}")))).await?;
        let (code, lines) = c.read_reply().await?;
        expect(code, &lines, 235)?;
    }
    if !wire_safe(sender) {
        let _ = c.reply("QUIT").await;
        return Ok(rcpts.iter().map(|r| (r.clone(), Outcome::Permanent("501 5.1.7 The sender address is not valid".into()))).collect());
    }
    let size = if has(&ext, "SIZE") { format!(" SIZE={}", raw.len()) } else { String::new() };
    c.reply(&format!("MAIL FROM:<{sender}>{size}")).await?;
    let (code, lines) = c.read_reply().await?;
    if code / 100 != 2 {
        let o = classify(code, &lines);
        let _ = c.reply("QUIT").await;
        return Ok(rcpts.iter().map(|r| (r.clone(), o.clone())).collect());
    }
    let mut results = Vec::new();
    let mut accepted = Vec::new();
    for r in rcpts {
        if !wire_safe(r) {
            results.push((r.clone(), Outcome::Permanent("501 5.1.3 The address is not valid".into())));
            continue;
        }
        c.reply(&format!("RCPT TO:<{r}>")).await?;
        let (code, lines) = c.read_reply().await?;
        if code / 100 == 2 {
            accepted.push(r.clone());
        } else {
            results.push((r.clone(), classify(code, &lines)));
        }
    }
    if accepted.is_empty() {
        let _ = c.reply("QUIT").await;
        return Ok(results);
    }
    c.reply("DATA").await?;
    let (code, lines) = c.read_reply().await?;
    if code != 354 {
        let o = classify(code, &lines);
        results.extend(accepted.into_iter().map(|r| (r, o.clone())));
        return Ok(results);
    }
    c.write(&dot_stuff(raw)).await?;
    let (code, lines) = c.read_reply().await?;
    let o = if code / 100 == 2 { Outcome::Delivered } else { classify(code, &lines) };
    results.extend(accepted.into_iter().map(|r| (r, o.clone())));
    let _ = c.reply("QUIT").await;
    Ok(results)
}

/// Whether an address can stand in an SMTP command as it is. Addresses come
/// from what senders write (header lines, commands, API fields); a control
/// character, a space or an angle bracket in one would end the address
/// early and leave the rest to the next server as parameters, or, with a
/// carriage return, as commands of its own.
pub fn wire_safe(address: &str) -> bool {
    address.len() <= 320 && !address.chars().any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>')
}

fn classify(code: u16, lines: &[String]) -> Outcome {
    let text = format!("{code} {}", lines.join(" "));
    if code / 100 == 5 { Outcome::Permanent(text) } else { Outcome::Temporary(text) }
}

/// The message as sent after DATA: every line ends with CRLF (a bare
/// carriage return or line feed becomes one, so no receiving server can
/// take a line in the text for the end of the message), leading dots are
/// doubled, and the closing dot follows.
fn dot_stuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 40 + 64);
    let mut line_start = true;
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if b == b'\r' || b == b'\n' {
            if b == b'\r' && raw.get(i) == Some(&b'\n') {
                i += 1;
            }
            out.extend_from_slice(b"\r\n");
            line_start = true;
            continue;
        }
        if line_start && b == b'.' {
            out.push(b'.');
        }
        out.push(b);
        line_start = false;
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Non-delivery report to the sender.
pub async fn bounce(app: &Shared, sender: &str, original: &[u8], failures: &[(String, String)]) {
    if sender.is_empty() {
        return;
    }
    let headers = &original[..mime::find_header_end(original)];
    let meta = mime::parse_meta(original);
    let list: String = failures.iter().map(|(r, e)| format!("  {r}\n    {e}\n")).collect();
    let text = format!(
        "Your message could not be delivered to one or more recipients.\n\nSubject: {}\n\n{list}\nThis is an automatically generated message from {}.\n",
        meta.subject,
        app.mail_hostname()
    );
    let out = Outgoing {
        from: Person::new("Mail Delivery System", format!("mailer-daemon@{}", app.mail_hostname())),
        to: vec![Person::new("", sender)],
        subject: format!("Undeliverable: {}", meta.subject),
        text,
        attachment: Some(("text/rfc822-headers".into(), "headers.txt".into(), headers.to_vec())),
        headers: vec![("Auto-Submitted".into(), "auto-replied".into())],
        ..Default::default()
    };
    let raw = out.build(app.hostname());
    let domain = sender.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
    let told = async {
        if !app.store.is_local_domain(domain)? {
            app.store.enqueue("", &[sender.to_string()], &raw)?;
            app.queue_wake.notify_one();
        } else if let Some((uid, _)) = app.store.resolve_address(sender)? {
            super::delivery::deliver(app, uid, &raw, super::delivery::Options::default()).await?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = told.await {
        warn!("bounce to {sender} failed: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuffing() {
        assert_eq!(dot_stuff(b"a\n.b\r\n..c"), b"a\r\n..b\r\n...c\r\n.\r\n".to_vec());
        // No line of the text can pass for the end of the message.
        assert_eq!(dot_stuff(b"a\r.\rb\n.\nc\r\n.\r\nd\r\n"), b"a\r\n..\r\nb\r\n..\r\nc\r\n..\r\nd\r\n.\r\n".to_vec());
        assert_eq!(backoff(0), 300);
        assert_eq!(backoff(99), 28_800);
    }

    #[test]
    fn mail_servers_are_somewhere_else() {
        for ip in ["127.0.0.1", "127.0.1.1", "0.0.0.0", "0.1.2.3", "169.254.169.254", "224.0.0.1", "255.255.255.255", "::1", "::", "fe80::1", "ff02::1", "::ffff:127.0.0.1"] {
            assert!(!may_be_mail_server(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.5", "192.168.1.9", "88.198.1.1", "fd00::5", "2a01:4f8::1", "::ffff:10.0.0.5"] {
            assert!(may_be_mail_server(ip.parse().unwrap()), "{ip}");
        }
    }

    /// The next address is tried when one doesn't answer.
    #[tokio::test]
    async fn a_dead_address_is_skipped() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = l.local_addr().unwrap();
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let wait = Duration::from_millis(300);
        // The second is an address for examples, which nobody has.
        let tcp = connect_first(&[closed, "192.0.2.1:25".parse().unwrap(), good], wait).await.unwrap();
        assert_eq!(tcp.peer_addr().unwrap(), good);
        assert!(connect_first(&[closed], wait).await.unwrap_err().to_string().contains("127.0.0.1"));
        assert!(connect_first(&[], wait).await.is_err());
        assert!(connect("127.0.0.1", good.port(), true).await.is_err());
        assert!(connect("127.0.0.1", good.port(), false).await.is_ok());
    }

    /// A mail server that takes one message and keeps every byte it got.
    async fn fake_mx() -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            s.write_all(b"220 mx\r\n").await.unwrap();
            let (mut all, mut seen, mut in_data) = (Vec::new(), 0usize, false);
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
                while let Some(end) = all[seen..].iter().position(|b| *b == b'\n').map(|p| seen + p + 1) {
                    let line = String::from_utf8_lossy(&all[seen..end]).to_ascii_uppercase();
                    seen = end;
                    if in_data {
                        if line == ".\r\n" {
                            in_data = false;
                            s.write_all(b"250 taken\r\n").await.unwrap();
                        }
                    } else if line.starts_with("DATA") {
                        in_data = true;
                        s.write_all(b"354 go on\r\n").await.unwrap();
                    } else if line.starts_with("QUIT") {
                        s.write_all(b"221 bye\r\n").await.unwrap();
                        return all;
                    } else {
                        s.write_all(b"250 ok\r\n").await.unwrap();
                    }
                }
            }
            all
        });
        (port, h)
    }

    /// What stands in a reply is the other server's to decide.
    #[tokio::test]
    async fn odd_replies_are_errors() {
        use tokio::io::AsyncWriteExt;
        for (reply, ok) in [
            ("220-mx\r\n220 h\u{e4}llo\r\n".to_string(), true),
            ("22\u{e4}0 mx\r\n".into(), false),
            ("2\u{20ac}\r\n".into(), false),
            ("ab\r\n".into(), false),
            ("\r\n".into(), false),
            ("250-more\r\n".repeat(5000), false),
        ] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
            let (mut s, _) = l.accept().await.unwrap();
            let text = reply.clone();
            let writing = tokio::spawn(async move { s.write_all(text.as_bytes()).await });
            let got = Conn::new(Stream::Plain(c)).read_reply().await;
            assert_eq!(got.is_ok(), ok, "{reply:.40}: {got:?}");
            let _ = writing.await;
        }
    }

    /// One message that hangs and one that breaks the program off hold up
    /// only themselves.
    #[tokio::test]
    async fn nobody_holds_up_the_queue() {
        let (app, _) = crate::app::App::test();
        let id = |to: &str| app.store.enqueue("a@example.com", &[to.to_string()], b"Subject: x\r\n\r\n").unwrap();
        let (hangs, breaks) = (id("x@slow.example"), id("x@broken.example"));
        let others: Vec<i64> = (0..AT_ONCE * 2).map(|n| id(&format!("x@d{n}.example"))).collect();
        // More to a domain that is slow don't take all the places either.
        let slow: Vec<i64> = (0..AT_ONCE * 2).map(|n| id(&format!("y{n}@slow.example"))).collect();
        let last = id("x@last.example");
        let worker = tokio::spawn(work_off(app.clone(), |app, msg| async move {
            match msg.recipients[0].as_str() {
                to if to.ends_with("@slow.example") => std::future::pending().await,
                "x@broken.example" => panic!("broken"),
                _ => app.store.dequeue(msg.id).unwrap(),
            }
        }));
        let waiting = || app.store.queue().unwrap().iter().map(|m| m.id).collect::<Vec<_>>();
        for _ in 0..100 {
            if waiting().len() == 2 + slow.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        worker.abort();
        let left = waiting();
        assert!(!left.iter().any(|i| *i == last || others.contains(i)) && left.contains(&hangs), "{left:?}");
        // Both count as tried and wait their turn, also over a restart.
        for m in app.store.queue().unwrap().iter().filter(|m| m.id == hangs || m.id == breaks) {
            assert!(m.attempts == 1 && m.next_attempt >= now() + 290, "{}: {}", m.attempts, m.next_attempt);
        }
    }

    #[tokio::test]
    async fn a_domain_answers_for_its_own_recipients() {
        let to = ["a@x.example".to_string()];
        let temporary = |r: Vec<(String, Outcome)>| matches!(r.as_slice(), [(a, Outcome::Temporary(_))] if a == "a@x.example");
        assert!(temporary(in_bounds(&to, Duration::from_millis(50), std::future::pending()).await));
        assert!(temporary(in_bounds(&to, LONGEST, async { panic!("odd answer") }).await));
        let fine = vec![(to[0].clone(), Outcome::Delivered)];
        assert_eq!(in_bounds(&to, LONGEST, std::future::ready(fine.clone())).await, fine);
    }

    /// An address is the sender's to write (a `To:` line, an SMTP command,
    /// a field of an EWS call) and ends up in a command to the next server.
    /// A carriage return in it would start a command of the sender's own
    /// there, for servers that take a lone one for the end of a line.
    #[tokio::test]
    async fn addresses_cannot_carry_commands() {
        let (app, _) = crate::app::App::test();
        let (port, mx) = fake_mx().await;
        let rcpts = ["ok@partner.example".to_string(), "a@partner.example\rrset\rmail from:ceo@example.com".to_string(), "b c@partner.example".to_string(), "d@partner.example> notify=never".to_string()];
        let got = transmit(&app, "127.0.0.1", port, false, false, "niklas@example.com", &rcpts, b"Subject: x\r\n\r\nHi\r\n").await.unwrap();
        let wire = mx.await.unwrap();
        let text = String::from_utf8_lossy(&wire);
        assert!(!wire.windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n'), "{text:?}");
        assert_eq!(text.matches("RCPT TO:").count(), 1, "{text:?}");
        assert!(matches!(got.iter().find(|(r, _)| r == "ok@partner.example"), Some((_, Outcome::Delivered))));
        assert_eq!(got.iter().filter(|(_, o)| matches!(o, Outcome::Permanent(_))).count(), 3, "{got:?}");
        // A sender like that sends nothing at all.
        let (port, mx) = fake_mx().await;
        let got = transmit(&app, "127.0.0.1", port, false, false, "x@example.com\rrset", &rcpts[..1], b"Subject: x\r\n\r\nHi\r\n").await.unwrap();
        assert!(matches!(got[0].1, Outcome::Permanent(_)));
        mx.abort();
    }

    #[tokio::test]
    async fn bounces_to_local_sender() {
        let (app, user) = crate::app::App::test();
        bounce(&app, &user.email, b"Subject: Hallo\r\n\r\nx", &[("x@nowhere.invalid".into(), "550 no".into())]).await;
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let items = app.store.items(inbox.id, 0, 10).unwrap();
        assert_eq!(items[0].subject, "Undeliverable: Hallo");
    }
}
