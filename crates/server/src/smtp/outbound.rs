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
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::app::Shared;
use crate::config::Smtp;
use crate::dnssec::{Dnssec, Lookups, Ready};
use crate::maillog::{self, Direction, Event, Outcome as LogOutcome};
use crate::mime::{self, Outgoing};
use crate::model::Person;
use crate::store::{QueuedMessage, now};

use super::conn::{Conn, Stream};
use super::dane::{self, Demand};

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

/// Mail servers of a domain that are tried.
const MOST_HOSTS: usize = 5;

/// The longest a delivery to one domain may take, however slowly its servers
/// answer.
const LONGEST: Duration = Duration::from_secs(20 * 60);

/// Queue worker: runs forever.
pub async fn run(app: Shared) {
    // Tried out at once, so the log tells at the start whether it works.
    if app.cfg.smtp.dane
        && app.cfg.smtp.relay.is_none()
        && let Some(dnssec) = &app.dnssec
    {
        dnssec.ready().await;
    }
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

/// The mail servers of a domain.
#[derive(Debug, Default, PartialEq)]
struct Servers {
    /// Best first.
    hosts: Vec<String>,
    /// The names of the domain if it has signed that these are its servers.
    signed_by: Vec<String>,
}

fn no_domain(domain: &str) -> Outcome {
    Outcome::Permanent(format!("550 5.1.2 Domain {domain} does not exist"))
}

/// The mail servers of a domain. `Err` if it takes no mail.
async fn mail_servers(app: &Shared, domain: &str) -> std::result::Result<Servers, Outcome> {
    let Some(dns) = &app.dns else { return Ok(Servers { hosts: vec![domain.to_string()], ..Default::default() }) };
    let hosts = match dns.0.mx_lookup(format!("{domain}.")).await {
        Ok(lookup) => best_first(lookup.answers(), domain)?,
        Err(e) if e.is_no_records_found() => best_first(&[], domain)?,
        Err(e) if e.is_nx_domain() => return Err(no_domain(domain)),
        Err(e) => return Err(Outcome::Temporary(format!("DNS lookup failed: {e}"))),
    };
    Ok(Servers { hosts, ..Default::default() })
}

/// The same with the signatures checked.
async fn signed_mail_servers(lookups: &Lookups, domain: &str) -> std::result::Result<Servers, Outcome> {
    let found = match format!("{domain}.").parse::<Name>() {
        Ok(name) => lookups.ask(&name, RecordType::MX).await,
        Err(e) => Err(e.into()),
    };
    let found = found.map_err(|e| Outcome::Temporary(format!("{e:#}")))?;
    if !found.exists {
        return Err(no_domain(domain));
    }
    let mut signed_by = Vec::new();
    if found.secure {
        signed_by.push(domain.to_string());
        if found.alias.is_some() {
            signed_by.push(found.name.to_ascii().trim_end_matches('.').to_string());
        }
    }
    Ok(Servers { hosts: best_first(&found.records, domain)?, signed_by })
}

/// The hosts that MX records name, or the domain itself if there are none.
/// `Err` for a null MX.
fn best_first(records: &[Record], domain: &str) -> std::result::Result<Vec<String>, Outcome> {
    let mut mx: Vec<(u16, String)> = records.iter().filter_map(|r| if let RData::MX(m) = &r.data { Some((m.preference, m.exchange.to_ascii())) } else { None }).collect();
    mx.sort();
    if mx.len() == 1 && (mx[0].1 == "." || mx[0].1.is_empty()) {
        return Err(Outcome::Permanent("556 5.1.10 Domain does not accept mail (null MX)".into()));
    }
    if mx.is_empty() {
        return Ok(vec![domain.to_string()]);
    }
    Ok(mx.into_iter().map(|(_, h)| h.trim_end_matches('.').to_string()).collect())
}

async fn deliver_domain(app: &Shared, domain: &str, sender: &str, rcpts: &[String], raw: &[u8]) -> Vec<(String, Outcome)> {
    let all = |o: Outcome| rcpts.iter().map(|r| (r.clone(), o.clone())).collect::<Vec<_>>();
    if let Some(relay) = &app.cfg.smtp.relay {
        let (host, port) = relay.rsplit_once(':').map(|(h, p)| (h.to_string(), p.parse().unwrap_or(587))).unwrap_or((relay.clone(), 587));
        return match transmit(app, &host, port, true, &Demand::Authority, sender, rcpts, raw).await {
            Ok(r) => r,
            Err(e) => all(Outcome::Temporary(format!("relay {host}: {e:#}"))),
        };
    }
    // DANE: what the domain has signed about its servers (see `dane`).
    let dnssec = app.dnssec.as_ref().filter(|_| dane::covers(&app.cfg.smtp, domain));
    let signed = match dnssec {
        Some(d) => match d.ready().await {
            Ready::Yes(lookups) => Some(lookups),
            Ready::Wait => return all(Outcome::Temporary("the DNS servers of this machine have stopped passing on DNSSEC signatures (see the log)".into())),
            Ready::No => None,
        },
        None => None,
    };
    let servers = match &signed {
        Some(lookups) => signed_mail_servers(lookups, domain).await,
        None => mail_servers(app, domain).await,
    };
    let Servers { mut hosts, signed_by } = match servers {
        Ok(s) => s,
        Err(o) => {
            if let (Some(d), Outcome::Temporary(_)) = (dnssec, &o) {
                d.doubt().await;
            }
            return all(o);
        }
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
    for host in hosts.iter().take(MOST_HOSTS) {
        let demand = match &signed {
            Some(lookups) if dane::covers(&app.cfg.smtp, host) => dane::demand(lookups, host, &signed_by).await,
            _ => Ok(Demand::Nothing),
        };
        let demand = match demand {
            // What the DNS names comes first (RFC 8461, 2).
            Ok(Demand::Published(p)) => Demand::Published(p),
            Ok(_) if secure => Demand::Authority,
            Ok(d) => d,
            Err(e) => {
                warn!(%host, "SMTP delivery attempt failed: {e:#}");
                last = Outcome::Temporary(format!("{host}: {e:#}"));
                if let Some(d) = dnssec {
                    d.doubt().await;
                }
                continue;
            }
        };
        match transmit(app, host, 25, false, &demand, sender, rcpts, raw).await {
            Ok(results) => return results,
            Err(e) => {
                warn!(%host, "SMTP delivery attempt failed: {e:#}");
                last = Outcome::Temporary(format!("{host}: {e:#}"));
            }
        }
    }
    all(last)
}

/// For `ondura-server dane`: whether this machine's DNS servers pass
/// signatures on, and what mail to some domains asks of their servers.
pub async fn dane_report(cfg: &Smtp, dnssec: &Dnssec, domains: &[String]) -> Result<String> {
    use std::fmt::Write;
    let mut out = String::new();
    for (server, works) in dnssec.servers().await? {
        match works {
            Ok(()) => writeln!(out, "DNS server {}: passes DNSSEC signatures on", server.ip)?,
            Err(e) => writeln!(out, "DNS server {}: doesn't pass DNSSEC signatures on ({e:#})", server.ip)?,
        }
    }
    if let Some(relay) = &cfg.relay {
        writeln!(out, "All mail goes to the relay {relay}, so DANE isn't used.")?;
    } else if !cfg.dane {
        writeln!(out, "DANE is switched off (dane = false).")?;
    }
    let cfg = &Smtp { dane: true, ..cfg.clone() };
    let Ok(lookups) = dnssec.open().await else {
        writeln!(out, "Mail goes without DANE until one of them does.")?;
        return Ok(out);
    };
    let mut reports = futures::stream::iter(domains).map(|d| report_on(cfg, &lookups, d)).buffered(AT_ONCE);
    while let Some(report) = reports.next().await {
        out += &report?;
    }
    Ok(out)
}

async fn report_on(cfg: &Smtp, lookups: &Lookups, domain: &str) -> Result<String> {
    use std::fmt::Write;
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let mut out = format!("\n{domain}\n");
    if !dane::covers(cfg, &domain) {
        writeln!(out, "  left out: a local name or one of dane_exceptions")?;
        return Ok(out);
    }
    let servers = match signed_mail_servers(lookups, &domain).await {
        Ok(s) => s,
        Err(Outcome::Permanent(e) | Outcome::Temporary(e)) => {
            writeln!(out, "  no mail server: {e}")?;
            return Ok(out);
        }
        Err(Outcome::Delivered) => return Ok(out),
    };
    writeln!(out, "  the domain {} which mail servers it has", if servers.signed_by.is_empty() { "doesn't sign" } else { "signs" })?;
    for host in servers.hosts.iter().take(MOST_HOSTS) {
        let demand = match dane::covers(cfg, host) {
            true => dane::demand(lookups, host, &servers.signed_by).await,
            false => Ok(Demand::Nothing),
        };
        match demand {
            Ok(d) => writeln!(out, "  {host}: {d}")?,
            Err(e) => writeln!(out, "  {host}: gets no mail for now, {e:#}")?,
        }
    }
    Ok(out)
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
    #[cfg(test)]
    if let Some(at) = tests::found_at(host) {
        return connect_first(&[at], wait).await;
    }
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
async fn transmit(app: &Shared, host: &str, port: u16, relay: bool, demand: &Demand, sender: &str, rcpts: &[String], raw: &[u8]) -> Result<Vec<(String, Outcome)>> {
    let mut c = Conn::new(Stream::Plain(connect(host, port, !relay && port == 25).await?));
    c.timeout = Duration::from_secs(300);
    if relay && port == 465 {
        c.connect_tls(demand.tls(), demand.name(host)).await?;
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
            // With another certificate than the one demanded, that's an error
            // and the message is deferred.
            c.connect_tls(demand.tls(), demand.name(host)).await?;
            c.reply(&format!("EHLO {}", app.mail_hostname())).await?;
            let (code, e) = c.read_reply().await?;
            expect(code, &e, 250)?;
            ext = e;
        } else if *demand != Demand::Nothing {
            return Err(anyhow!("STARTTLS required but refused: {code} {}", lines.join(" ")));
        }
    } else if *demand != Demand::Nothing && !c.is_tls() {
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
    use std::sync::{Arc, LazyLock, Mutex};

    use super::dane::tests::Made;
    use super::*;
    use crate::dnssec::testzone::{Dns, HASHED, Kind, QUICK};
    use crate::dnssec::{TIMES, Times};
    use crate::smtp::mtasts::{self, Mode, Policy};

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
        let got = transmit(&app, "127.0.0.1", port, false, &Demand::Nothing, "niklas@example.com", &rcpts, b"Subject: x\r\n\r\nHi\r\n").await.unwrap();
        let wire = mx.await.unwrap();
        let text = String::from_utf8_lossy(&wire);
        assert!(!wire.windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n'), "{text:?}");
        assert_eq!(text.matches("RCPT TO:").count(), 1, "{text:?}");
        assert!(matches!(got.iter().find(|(r, _)| r == "ok@partner.example"), Some((_, Outcome::Delivered))));
        assert_eq!(got.iter().filter(|(_, o)| matches!(o, Outcome::Permanent(_))).count(), 3, "{got:?}");
        // A sender like that sends nothing at all.
        let (port, mx) = fake_mx().await;
        let got = transmit(&app, "127.0.0.1", port, false, &Demand::Nothing, "x@example.com\rrset", &rcpts[..1], b"Subject: x\r\n\r\nHi\r\n").await.unwrap();
        assert!(matches!(got[0].1, Outcome::Permanent(_)));
        mx.abort();
    }

    /// Where the mail servers of the tests are.
    static MAIL_SERVERS: LazyLock<Mutex<HashMap<String, SocketAddr>>> = LazyLock::new(Default::default);

    pub fn found_at(host: &str) -> Option<SocketAddr> {
        MAIL_SERVERS.lock().unwrap().get(host).copied()
    }

    /// What a mail server says to STARTTLS.
    #[derive(Clone)]
    enum Tls {
        /// It has these certificates.
        Shows(Arc<rustls::ServerConfig>),
        NotOffered,
        Refused,
    }

    fn shows(chain: &[&Made]) -> Tls {
        let certs = chain.iter().map(|m| m.cert.der().clone()).collect();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(chain[0].key.serialize_der().into());
        let cfg = rustls::ServerConfig::builder_with_provider(crate::tls::provider()).with_safe_default_protocol_versions().unwrap();
        Tls::Shows(Arc::new(cfg.with_no_client_auth().with_single_cert(certs, key).unwrap()))
    }

    /// A mail server that takes every message. What it gets to see is kept:
    /// the commands and, as `tls <name>`, what it is asked for.
    async fn mail_server(host: &str, tls: Tls) -> Arc<Mutex<Vec<String>>> {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        MAIL_SERVERS.lock().unwrap().insert(host.into(), l.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = l.accept().await {
                tokio::spawn(serve(Conn::new(Stream::Plain(tcp)), tls.clone(), log.clone()));
            }
        });
        seen
    }

    async fn serve(mut c: Conn, tls: Tls, seen: Arc<Mutex<Vec<String>>>) -> std::io::Result<()> {
        c.reply("220 mx").await?;
        while let Some(line) = c.read_line(2000).await? {
            seen.lock().unwrap().push(line.clone());
            match line.split(' ').next().unwrap() {
                "EHLO" if c.is_tls() || matches!(tls, Tls::NotOffered) => c.reply("250 mx").await?,
                "EHLO" => c.reply("250-mx\n250 STARTTLS").await?,
                "STARTTLS" => {
                    let Tls::Shows(cfg) = &tls else {
                        c.reply("454 not now").await?;
                        continue;
                    };
                    c.reply("220 go on").await?;
                    c.accept_tls(cfg.clone().into()).await?;
                    if let Stream::ServerTls(s) = &c.stream {
                        seen.lock().unwrap().push(format!("tls {}", s.get_ref().1.server_name().unwrap_or("-")));
                    }
                }
                "DATA" => {
                    c.reply("354 go on").await?;
                    while c.read_line(2000).await?.is_some_and(|l| l != ".") {}
                    c.reply("250 taken").await?;
                }
                _ => c.reply("250 ok").await?,
            }
        }
        Ok(())
    }

    /// Who doesn't show what is demanded gets nothing at all of a message.
    #[tokio::test]
    async fn only_who_shows_it_gets_the_mail() {
        let (app, _) = crate::app::App::test();
        let host = "mx.transmit.tld";
        let own = Made::new(None, &[host], |_| {});
        let other = Made::new(None, &[host], |_| {});
        let published = |m: &Made| Demand::Published(dane::tests::published(&["mx.transmit.tld"], &[m.record(3, 1, 1)]));
        let rcpts = ["a@transmit.tld".to_string()];
        for (tls, what) in [(shows(&[&own]), "own"), (Tls::NotOffered, "not offered"), (Tls::Refused, "refused")] {
            let encrypts = what == "own";
            for (demand, right) in [(Demand::Nothing, true), (Demand::Encryption, encrypts), (published(&own), encrypts), (published(&other), false), (Demand::Authority, false)] {
                let seen = mail_server(host, tls.clone()).await;
                let got = transmit(&app, host, 25, false, &demand, "niklas@example.com", &rcpts, b"Subject: x\r\n\r\nHi\r\n").await;
                let seen = seen.lock().unwrap().join("\n");
                match got {
                    Ok(r) => assert!(right && r == [(rcpts[0].clone(), Outcome::Delivered)], "{what} {demand:?} {r:?}"),
                    Err(e) => assert!(!right, "{what} {demand:?} {e:#}"),
                }
                assert_eq!(seen.contains("MAIL FROM"), right, "{what} {demand:?} {seen}");
                assert_eq!(seen.contains(&format!("tls {host}")), right && encrypts, "{what} {demand:?} {seen}");
            }
        }
    }

    /// An app that looks up domains there.
    async fn with_dns(dns: &Arc<Dns>, times: Times) -> Shared {
        let (mut app, _) = crate::app::App::test();
        Arc::get_mut(&mut app).unwrap().dnssec = Some(dns.found_at(vec![dns.serve().await], times));
        set_dane(&app, true, &[]);
        app
    }

    fn set_dane(app: &Shared, dane: bool, exceptions: &[&str]) {
        let mut cfg = app.cfg.clone();
        cfg.smtp.dane = dane;
        cfg.smtp.dane_exceptions = exceptions.iter().map(|e| e.to_string()).collect();
        app.cfg.replace(cfg);
    }

    /// Delivers a message to a domain and tells what has become of it.
    async fn send(app: &Shared, domain: &str) -> String {
        let to = [format!("a@{domain}")];
        // In a box: a test has many of these.
        let mut got = Box::pin(deliver_domain(app, domain, "niklas@example.com", &to, b"Subject: x\r\n\r\nHi\r\n")).await;
        assert_eq!((got.len(), got[0].0.as_str()), (1, to[0].as_str()));
        match got.remove(0).1 {
            Outcome::Delivered => "delivered".into(),
            Outcome::Permanent(e) => format!("no: {e}"),
            Outcome::Temporary(e) => format!("later: {e}"),
        }
    }

    /// The name that a mail server was asked for, or `-` without encryption,
    /// if it got a message since the last time.
    fn took(seen: &Mutex<Vec<String>>) -> String {
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        let name = seen.iter().find_map(|l| l.strip_prefix("tls ")).unwrap_or("-");
        if seen.iter().any(|l| l == "DATA") { name.into() } else { String::new() }
    }

    /// The DNS server of this machine doesn't pass signatures on any more.
    #[tokio::test]
    async fn without_signatures_mail_waits_for_a_while() {
        let own = Made::new(None, &["mx.stops.tld"], |_| {});
        let zone = format!("@ MX 10 mx.stops.tld.\nmx A 192.0.2.1\n_25._tcp.mx TLSA {}", own.record(3, 1, 1));
        let dns = Dns::new(&[(".", Kind::Nsec, ""), ("tld.", HASHED, ""), ("plain.tld.", Kind::Unsigned, ""), ("stops.tld.", Kind::Nsec, &zone)]);
        let app = with_dns(&dns, QUICK).await;
        mtasts::known("stops.tld", None);
        let mx = mail_server("mx.stops.tld", shows(&[&own])).await;
        // (Without a DNS server in the tests, a domain is its own mail server.)
        let domain = mail_server("stops.tld", Tls::NotOffered).await;
        assert_eq!((send(&app, "stops.tld").await, took(&mx)), ("delivered".into(), "mx.stops.tld".into()));
        dns.lie(|_, _, m| m.answers.retain(|r| r.record_type() != RecordType::RRSIG));
        // At first it may be this domain, then it's clear that it's all.
        let first = send(&app, "stops.tld").await;
        assert!(first.starts_with("later: ") && !first.contains("DNS servers of this machine"), "{first}");
        assert!(send(&app, "stops.tld").await.starts_with("later: the DNS servers of this machine have stopped"));
        assert_eq!((took(&mx), took(&domain)), ("".into(), "".into()));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!((send(&app, "stops.tld").await, took(&mx), took(&domain)), ("delivered".into(), "".into(), "-".into()));
        // They are back.
        dns.lie(|_, _, _| {});
        assert_eq!((send(&app, "stops.tld").await, took(&mx)), ("delivered".into(), "mx.stops.tld".into()));
        // The same with a look-up for one of the servers.
        dns.lie(|_, query, m| {
            if query.query_type() != RecordType::MX {
                m.answers.retain(|r| r.record_type() != RecordType::RRSIG);
            }
        });
        assert!(send(&app, "stops.tld").await.starts_with("later: mx.stops.tld: "));
        assert!(send(&app, "stops.tld").await.starts_with("later: the DNS servers of this machine have stopped"));
    }

    /// From the MX records to the certificate.
    #[tokio::test]
    async fn dane_from_end_to_end() {
        let made = |name: &str| Made::new(None, &[name], |_| {});
        let (one, two, wrong) = (made("one.signed.tld"), made("x.invalid"), made("two.signed.tld"));
        let ca = Made::new(None, &[], |p| p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained));
        // Issued for the domains, not for their mail server.
        let issued = Made::new(Some(&ca), &["ca.tld", "ca.plain.tld"], |_| {});
        let signed = format!(
            "@ MX 10 one.signed.tld.
            @ MX 20 two.signed.tld.
            one A 192.0.2.1
            _25._tcp.one TLSA {}
            two A 192.0.2.2
            _25._tcp.two TLSA {}
            three A 192.0.2.3
            alias CNAME two.signed.tld.
            old A 192.0.2.4
            _25._tcp.old TLSA 1 1 1 {}
            to CNAME ca.tld.",
            one.record(3, 1, 1),
            two.record(3, 0, 2),
            "ab".repeat(32)
        );
        let by_ca = format!("@ MX 10 mx.ca.tld.\nmx A 192.0.2.1\n_25._tcp.mx TLSA {}", ca.record(2, 0, 1));
        let dns = Dns::new(&[
            (".", Kind::Nsec, ""),
            ("tld.", HASHED, ""),
            ("signed.tld.", Kind::Nsec, &signed),
            ("ca.tld.", Kind::Nsec, &by_ca),
            ("second.tld.", HASHED, "@ MX 10 alias.signed.tld."),
            ("only.tld.", Kind::Nsec, "@ MX 10 three.signed.tld."),
            ("old.tld.", Kind::Nsec, "@ MX 10 old.signed.tld."),
            ("null.tld.", Kind::Nsec, "@ MX 0 ."),
            ("late.tld.", Kind::Expired, "@ MX 10 three.signed.tld."),
            ("plain.tld.", Kind::Unsigned, "@ MX 10 one.signed.tld.\nca MX 10 mx.ca.tld."),
        ]);
        let app = with_dns(&dns, TIMES).await;
        let sts = |domain: &str, mx: &[&str]| {
            let policy = Policy { mode: Mode::Enforce, mx: mx.iter().map(|m| m.to_string()).collect() };
            mtasts::known(domain, Some(policy).filter(|p| !p.mx.is_empty()));
        };
        for d in ["signed.tld", "ca.tld", "second.tld", "only.tld", "old.tld", "null.tld", "late.tld", "plain.tld", "ca.plain.tld", "none.tld", "a.signed.tld", "to.signed.tld"] {
            sts(d, &[]);
        }
        let send = async |domain: &str| send(&app, domain).await;

        let first = mail_server("one.signed.tld", shows(&[&one])).await;
        let second = mail_server("two.signed.tld", shows(&[&two])).await;
        let third = mail_server("three.signed.tld", shows(&[&wrong])).await;
        assert_eq!(send("signed.tld").await, "delivered");
        assert_eq!((took(&first), took(&second)), ("one.signed.tld".into(), "".into()));
        // The first has another certificate or doesn't encrypt any more: the
        // second takes over.
        for tls in [shows(&[&wrong]), Tls::NotOffered, Tls::Refused] {
            let first = mail_server("one.signed.tld", tls).await;
            assert_eq!(send("signed.tld").await, "delivered");
            assert_eq!((took(&first), took(&second)), ("".into(), "two.signed.tld".into()));
        }
        let second = mail_server("two.signed.tld", shows(&[&wrong])).await;
        let e = send("signed.tld").await;
        assert!(e.starts_with("later: ") && e.contains("two.signed.tld") && took(&second).is_empty(), "{e}");

        // The server is known by another name, and is asked for the one that
        // the certificate is published for.
        let second = mail_server("alias.signed.tld", shows(&[&two])).await;
        assert_eq!((send("second.tld").await, took(&second)), ("delivered".into(), "two.signed.tld".into()));
        // The issuer is published: a certificate for the domain is enough, if
        // it's sure that the domain has named the server.
        let mx = mail_server("mx.ca.tld", shows(&[&issued, &ca])).await;
        assert_eq!((send("ca.tld").await, took(&mx)), ("delivered".into(), "mx.ca.tld".into()));
        assert_eq!((send("to.signed.tld").await, took(&mx)), ("delivered".into(), "mx.ca.tld".into()));
        let e = send("ca.plain.tld").await;
        assert!(e.starts_with("later: ") && e.contains("another name") && took(&mx).is_empty(), "{e}");
        // An unsigned domain can't be sure of its servers, but these show
        // what they publish.
        mail_server("one.signed.tld", shows(&[&wrong])).await;
        assert!(send("plain.tld").await.starts_with("later: "));
        mail_server("one.signed.tld", shows(&[&one])).await;
        assert_eq!(send("plain.tld").await, "delivered");

        // Nothing is published: any certificate will do, or none.
        assert_eq!((send("only.tld").await, took(&third)), ("delivered".into(), "three.signed.tld".into()));
        let third = mail_server("three.signed.tld", Tls::NotOffered).await;
        assert_eq!((send("only.tld").await, took(&third)), ("delivered".into(), "-".into()));
        // What is published can't be used, but it's clear that it encrypts.
        let old = mail_server("old.signed.tld", shows(&[&wrong])).await;
        assert_eq!((send("old.tld").await, took(&old)), ("delivered".into(), "old.signed.tld".into()));
        let old = mail_server("old.signed.tld", Tls::NotOffered).await;
        assert!(send("old.tld").await.starts_with("later: ") && took(&old).is_empty());

        // MTA-STS wants a certificate from a CA, but not where one is
        // published. Its list of servers counts in any case.
        sts("signed.tld", &["one.signed.tld"]);
        sts("only.tld", &["*.signed.tld"]);
        assert_eq!(send("signed.tld").await, "delivered");
        mail_server("one.signed.tld", shows(&[&wrong])).await;
        mail_server("two.signed.tld", shows(&[&two])).await;
        let third = mail_server("three.signed.tld", shows(&[&wrong])).await;
        assert!(send("signed.tld").await.starts_with("later: one.signed.tld"));
        assert!(send("only.tld").await.starts_with("later: three.signed.tld") && took(&third).is_empty());
        sts("signed.tld", &[]);
        sts("only.tld", &[]);

        // Domains that take no mail, or can't be looked up.
        assert!(send("null.tld").await.starts_with("no: 556 "));
        assert!(send("none.tld").await.starts_with("no: 550 5.1.2 "));
        assert!(send("late.tld").await.starts_with("later: "));
        // Without MX records the domain is its own mail server.
        assert!(send("a.signed.tld").await.starts_with("no: 550 5.1.2 "));
        mtasts::known("three.signed.tld", None);
        assert_eq!((send("three.signed.tld").await, took(&third)), ("delivered".into(), "three.signed.tld".into()));

        // Somebody hides what one of the servers publishes: the next is asked,
        // and if there is none, the mail waits.
        dns.lie(|_, query, m| {
            if query.query_type() == RecordType::TLSA && query.name().to_ascii().contains("one") {
                m.answers.clear();
            }
        });
        let first = mail_server("one.signed.tld", Tls::NotOffered).await;
        let second = mail_server("two.signed.tld", shows(&[&two])).await;
        assert_eq!((send("signed.tld").await, took(&first), took(&second)), ("delivered".into(), "".into(), "two.signed.tld".into()));
        assert!(send("plain.tld").await.starts_with("later: ") && took(&first).is_empty());
        // Unless this domain or server is left out.
        set_dane(&app, true, &["one.signed.tld"]);
        assert_eq!((send("plain.tld").await, took(&first)), ("delivered".into(), "-".into()));
        // (Without a DNS server in the tests, a domain is its own mail server.)
        for (dane, exceptions) in [(true, &["signed.tld"][..]), (false, &[])] {
            set_dane(&app, dane, exceptions);
            let own = mail_server("signed.tld", Tls::NotOffered).await;
            assert_eq!((send("signed.tld").await, took(&own)), ("delivered".into(), "-".into()));
        }
    }

    /// What the command shows.
    #[tokio::test]
    async fn dane_in_words() {
        let hash = "ab".repeat(32);
        let zone = format!("@ MX 10 mx.signed.tld.\n@ MX 20 none.signed.tld.\nmx A 192.0.2.1\n_25._tcp.mx TLSA 2 0 1 {hash}\n_25._tcp.mx TLSA 3 1 1 {hash}\nnone A 192.0.2.1");
        let dns = Dns::new(&[
            (".", Kind::Nsec, ""),
            ("tld.", HASHED, ""),
            ("signed.tld.", Kind::Nsec, &zone),
            ("late.tld.", Kind::Expired, "mx A 192.0.2.1"),
            ("plain.tld.", Kind::Unsigned, "@ MX 10 mx.late.tld."),
        ]);
        let dnssec = dns.found_at(vec![dns.serve().await], TIMES);
        let mut cfg = Smtp { dane: true, dane_exceptions: vec!["left.tld".into()], ..Default::default() };
        let domains = ["Signed.tld.", "plain.tld", "gone.tld", "left.tld", "mail.lan"].map(String::from);
        let said = dane_report(&cfg, &dnssec, &domains).await.unwrap();
        let (server, rest) = said.split_once('\n').unwrap();
        assert_eq!(server, "DNS server 127.0.0.1: passes DNSSEC signatures on");
        let (mx, rest) = rest.split_once("mx.late.tld: gets no mail for now, ").unwrap();
        assert_eq!(
            mx,
            "\nsigned.tld\n  the domain signs which mail servers it has\n  \
             mx.signed.tld: has to show a certificate as published for mx.signed.tld (2 0 1 abababababababab…, 3 1 1 abababababababab…)\n  \
             none.signed.tld: nothing is published, so any certificate will do\n\n\
             plain.tld\n  the domain doesn't sign which mail servers it has\n  "
        );
        assert_eq!(
            rest.split_once('\n').unwrap().1,
            "\ngone.tld\n  no mail server: 550 5.1.2 Domain gone.tld does not exist\n\n\
             left.tld\n  left out: a local name or one of dane_exceptions\n\n\
             mail.lan\n  left out: a local name or one of dane_exceptions\n"
        );
        cfg.dane = false;
        let said_off = dane_report(&cfg, &dnssec, &domains).await.unwrap();
        assert_eq!(said_off.replace("DANE is switched off (dane = false).\n", "").lines().take(5).collect::<Vec<_>>(), said.lines().take(5).collect::<Vec<_>>());
        assert!(said_off.contains("DANE is switched off"));
        dns.lie(|_, _, m| m.answers.retain(|r| r.record_type() != RecordType::RRSIG));
        let said = dane_report(&cfg, &dnssec, &domains).await.unwrap();
        assert!(said.starts_with("DNS server 127.0.0.1: doesn't pass DNSSEC signatures on (") && said.ends_with("until one of them does.\n"), "{said}");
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
