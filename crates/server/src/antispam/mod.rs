//! Built-in spam protection for mail from other servers.
//!
//! Without an rspamd ([`crate::config::Spam::rspamd`]) the server scores
//! each incoming message itself:
//!
//! - **the connecting server** – DNS blocklists (some reject outright, see
//!   [`Spam::dnsbl_reject`]), a missing or unconfirmed reverse DNS name, a
//!   HELO name that is no host name or claims to be this server;
//! - **the authentication** – SPF, DKIM and DMARC results;
//! - **the message** – missing Date or Message-ID, a date far off, a display
//!   name that shows another address than the sender's, a shouting subject,
//!   a sender domain under a top-level domain mostly used for spam, none of
//!   the recipients in To or Cc;
//! - **the Bayesian filter** ([`bayes`]), trained by the users' Junk Email
//!   folders.
//!
//! The points add up; from [`Spam::junk_score`] (default 5) a message goes
//! to Junk Email, optionally to the quarantine or back to the sender. Each
//! mailbox's safe and blocked senders ([`senders`]) decide before the score.
//! Suspicious servers are also greylisted ([`greylist`]).

pub mod bayes;
pub mod greylist;
pub mod senders;
mod flow_tests;

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{debug, warn};

use crate::app::Shared;
use crate::config::Spam;

/// Junk score when none is configured.
pub const DEFAULT_JUNK_SCORE: f64 = 5.0;

/// What was found out about the connecting server (once per connection).
#[derive(Debug, Clone, Default)]
pub struct Client {
    /// Blocklists that list the address, with whether they reject.
    pub listed: Vec<(String, bool)>,
    /// The reverse DNS name, if any.
    pub ptr: Option<String>,
    /// The reverse name resolves back to the address.
    pub fcrdns: bool,
    /// Checks skipped: a local, private or loopback address.
    pub trusted: bool,
}

impl Client {
    /// A blocklist that rejects, if one lists the address.
    pub fn rejected_by(&self) -> Option<&str> {
        self.listed.iter().find(|(_, reject)| *reject).map(|(l, _)| l.as_str())
    }

    /// No confirmed reverse DNS name, or on a blocklist: worth greylisting.
    pub fn suspicious(&self) -> bool {
        !self.trusted && (!self.fcrdns || !self.listed.is_empty())
    }
}

/// Addresses that are not checked: this machine and private networks
/// (behind a gateway every connection may come from one of them).
pub fn is_trusted(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_trusted(IpAddr::V4(v4)),
            None => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.is_unspecified(),
        },
    }
}

/// The name under which a blocklist is asked about an address.
pub fn dnsbl_name(ip: IpAddr, list: &str) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.{}.{list}.", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => dnsbl_name(IpAddr::V4(v4), list),
            None => {
                let hex: String = v6.octets().iter().map(|b| format!("{b:02x}")).collect();
                let nibbles: Vec<String> = hex.chars().rev().map(|c| c.to_string()).collect();
                format!("{}.{list}.", nibbles.join("."))
            }
        },
    }
}

/// Looks up the connecting server: blocklists and reverse DNS.
pub async fn check_client(app: &Shared, ip: IpAddr) -> Client {
    let cfg = &app.spam();
    if is_trusted(ip) || !cfg.builtin {
        return Client { trusted: true, ..Default::default() };
    }
    let Some(dns) = &app.dns else { return Client { trusted: true, ..Default::default() } };
    let resolver = &dns.0;
    let lists: Vec<(String, bool)> = cfg.dnsbl.iter().map(|l| (l.clone(), false)).chain(cfg.dnsbl_reject.iter().map(|l| (l.clone(), true))).collect();
    let lookups = lists.iter().map(|(list, reject)| async move {
        match resolver.ipv4_lookup(dnsbl_name(ip, list)).await {
            Ok(answer) => {
                let codes: Vec<std::net::Ipv4Addr> = answer.answers().iter().filter_map(|r| match &r.data {
                    hickory_resolver::proto::rr::RData::A(a) => Some(a.0),
                    _ => None,
                }).collect();
                // 127.255.255.x: the list refused to answer (e.g. asked
                // through a public resolver), which says nothing.
                if codes.iter().any(|c| c.octets()[..3] == [127, 255, 255]) {
                    static WARNED: AtomicBool = AtomicBool::new(false);
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        warn!(%list, "the blocklist refuses queries from this server's DNS resolver; use a resolver of your own (e.g. unbound) for it to work");
                    }
                    return None;
                }
                codes.iter().any(|c| c.octets()[0] == 127).then(|| (list.clone(), *reject))
            }
            Err(_) => None,
        }
    });
    let ptr = async {
        let names: Vec<String> = match resolver.reverse_lookup(ip).await {
            Ok(r) => r.answers().iter().filter_map(|a| match &a.data {
                hickory_resolver::proto::rr::RData::PTR(p) => Some(p.to_utf8().trim_end_matches('.').to_ascii_lowercase()),
                _ => None,
            }).collect(),
            Err(_) => vec![],
        };
        let Some(name) = names.into_iter().next() else { return (None, false) };
        let back = resolver.lookup_ip(format!("{name}.")).await.map(|r| r.iter().any(|a| canonical(a) == canonical(ip))).unwrap_or(false);
        (Some(name), back)
    };
    let (listed, (ptr, fcrdns)) = tokio::join!(futures::future::join_all(lookups), ptr);
    let client = Client { listed: listed.into_iter().flatten().collect(), ptr, fcrdns, trusted: false };
    debug!(%ip, ?client, "client checked");
    client
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// The SPF, DKIM and DMARC results that count for the score.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Auth {
    pub spf_fail: bool,
    pub spf_softfail: bool,
    pub dkim_fail: bool,
    pub dmarc_fail: bool,
}

/// The points of a message and why.
#[derive(Debug, Clone, Default)]
pub struct Score {
    pub points: f64,
    pub tests: Vec<String>,
}

impl Score {
    fn add(&mut self, test: &str, points: f64) {
        self.points += points;
        self.tests.push(format!("{test}={points:+.1}"));
    }

    /// `X-Spam-Status` of a message.
    pub fn header(&self, junk_at: f64) -> String {
        format!("{}, score={:.1} required={junk_at:.1} tests={}", if self.points >= junk_at { "Yes" } else { "No" }, self.points, if self.tests.is_empty() { "none".into() } else { self.tests.join(",") })
    }
}

/// Score the connecting server.
pub fn score_client(client: &Client, helo: &str, app: &Shared, score: &mut Score) {
    if client.trusted {
        return;
    }
    for (list, _) in &client.listed {
        score.add(&format!("DNSBL({list})"), 4.0);
    }
    match (&client.ptr, client.fcrdns) {
        (None, _) => score.add("NO_RDNS", 1.5),
        (Some(_), false) => score.add("RDNS_MISMATCH", 1.0),
        _ => {}
    }
    let helo = helo.trim().trim_end_matches('.').to_ascii_lowercase();
    let literal = helo.starts_with('[') || helo.parse::<IpAddr>().is_ok();
    if literal {
        score.add("HELO_IP", 1.0);
    } else if !helo.contains('.') {
        score.add("HELO_NOT_FQDN", 1.5);
    }
    // Another server introducing itself as this one, or as a domain of it.
    let ours = helo == app.cfg.hostname || helo == app.cfg.mail_host() || app.store.is_local_domain(&helo);
    if ours {
        score.add("HELO_FORGED", 4.0);
    }
}

/// Score the authentication results.
pub fn score_auth(auth: Auth, score: &mut Score) {
    if auth.spf_fail {
        score.add("SPF_FAIL", 3.0);
    } else if auth.spf_softfail {
        score.add("SPF_SOFTFAIL", 1.0);
    }
    if auth.dkim_fail {
        score.add("DKIM_INVALID", 1.5);
    }
    if auth.dmarc_fail {
        score.add("DMARC_FAIL", 2.5);
    }
}

/// Score what the message itself shows.
pub fn score_message(raw: &[u8], now: i64, score: &mut Score) {
    let meta = crate::mime::parse_meta(raw);
    if !crate::mime::has_header(raw, "Date") {
        score.add("MISSING_DATE", 1.0);
    } else if let Some(date) = meta.date {
        if date > now + 86_400 {
            score.add("DATE_IN_FUTURE", 1.5);
        } else if date < now - 30 * 86_400 {
            score.add("DATE_IN_PAST", 1.0);
        }
    }
    if !crate::mime::has_header(raw, "Message-ID") {
        score.add("MISSING_MID", 1.0);
    }
    if let Some(from) = &meta.from {
        // "service@bank.example <x@elsewhere.example>": a name that shows another address.
        let name = from.name.to_ascii_lowercase();
        if let Some(shown) = name.split(|c: char| c.is_whitespace() || "<>\"'()".contains(c)).find(|w| w.contains('@') && w.contains('.'))
            && shown != from.email.to_ascii_lowercase()
        {
            score.add("FROM_NAME_HAS_ADDRESS", 2.5);
        }
        if from.email.is_empty() {
            score.add("FROM_EMPTY", 2.0);
        }
    } else {
        score.add("NO_FROM", 2.0);
    }
    let letters: Vec<char> = meta.subject.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() >= 12 && letters.iter().filter(|c| c.is_uppercase()).count() * 10 >= letters.len() * 8 {
        score.add("SUBJECT_ALL_CAPS", 1.0);
    }
    if meta.subject.trim().is_empty() {
        score.add("EMPTY_SUBJECT", 0.5);
    }
}

/// Top-level domains mostly seen on spam (cheap, rarely used for real mail).
const SPAMMY_TLDS: &[&str] = &["auction", "bid", "buzz", "cfd", "click", "country", "cyou", "date", "download", "faith", "gq", "icu", "loan", "men", "monster", "mom", "party", "quest", "racing", "rest", "review", "sbs", "stream", "tk", "top", "trade", "win", "work", "xyz", "zip"];

/// Score how the message is addressed: `rcpts` are the envelope recipients.
pub fn score_addressing(raw: &[u8], rcpts: &[String], score: &mut Score) {
    let meta = crate::mime::parse_meta(raw);
    if let Some(from) = &meta.from {
        let tld = from.email.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if SPAMMY_TLDS.contains(&tld.as_str()) {
            score.add("FROM_SPAMMY_TLD", 1.5);
        }
    }
    // None of the recipients appears in To or Cc, and it is no list mail:
    // sent blind to many, as spam is.
    let shown: Vec<String> = meta.to.iter().chain(&meta.cc).map(|p| p.email.to_ascii_lowercase()).collect();
    let list = crate::mime::has_header(raw, "List-Id");
    if !list && !rcpts.is_empty() && !rcpts.iter().any(|r| shown.contains(&r.to_ascii_lowercase())) {
        score.add("RCPT_NOT_IN_HEADERS", 1.5);
    }
}

/// Points from the Bayesian filter.
pub fn score_bayes(probability: Option<f64>, score: &mut Score) {
    match probability {
        Some(p) if p >= 0.99 => score.add("BAYES_99", 5.0),
        Some(p) if p >= 0.9 => score.add("BAYES_90", 3.0),
        Some(p) if p >= 0.7 => score.add("BAYES_70", 1.0),
        Some(p) if p <= 0.01 => score.add("BAYES_01", -3.0),
        Some(p) if p <= 0.1 => score.add("BAYES_10", -1.5),
        _ => {}
    }
}

/// From which score a message is junk.
pub fn junk_at(cfg: &Spam) -> f64 {
    cfg.junk_score.unwrap_or(DEFAULT_JUNK_SCORE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn blocklist_names() {
        assert_eq!(dnsbl_name("192.0.2.99".parse().unwrap(), "zen.spamhaus.org"), "99.2.0.192.zen.spamhaus.org.");
        assert_eq!(dnsbl_name(IpAddr::V6(Ipv6Addr::from([0, 0, 0, 0, 0, 0xffff, 0xc000, 0x0263])), "bl.example"), "99.2.0.192.bl.example.");
        let v6 = dnsbl_name("2001:db8::1".parse().unwrap(), "bl.example");
        assert!(v6.starts_with("1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2.bl.example."), "{v6}");
    }

    #[test]
    fn trusted_networks() {
        for ip in ["127.0.0.1", "10.30.0.1", "192.168.1.5", "::1", "fd00::5", "::ffff:10.0.0.1"] {
            assert!(is_trusted(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["188.245.40.242", "2a01:4f8::1", "::ffff:79.199.50.15"] {
            assert!(!is_trusted(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn message_points() {
        let now = 1_800_000_000;
        let mut s = Score::default();
        score_message(b"From: \"service@bank.example\" <x@elsewhere.example>\r\nSubject: URGENT ACCOUNT VERIFICATION NEEDED\r\n\r\nhi", now, &mut s);
        let tests = s.tests.join(" ");
        for t in ["MISSING_DATE", "MISSING_MID", "FROM_NAME_HAS_ADDRESS", "SUBJECT_ALL_CAPS"] {
            assert!(tests.contains(t), "{t} in {tests}");
        }
        assert!(s.points >= 5.0);

        let mut s = Score::default();
        score_message(b"From: Anna <anna@example.com>\r\nDate: Tue, 15 Jan 2027 10:00:00 +0000\r\nMessage-ID: <1@example.com>\r\nSubject: Lunch\r\n\r\nhi", 1_800_000_000, &mut s);
        assert_eq!(s.points, 0.0, "{:?}", s.tests);
    }

    #[test]
    fn addressing_points() {
        let raw = b"From: Gifts <x@deutscherverkauf.auction>\r\nTo: lizenzen-request@mikrolisten.de\r\nSubject: Grill\r\n\r\nhi";
        let mut s = Score::default();
        score_addressing(raw, &["niklas.linz@minegaming.de".into()], &mut s);
        assert_eq!(s.points, 3.0, "{:?}", s.tests);
        let mut s = Score::default();
        score_addressing(b"From: Anna <a@example.com>\r\nTo: Niklas <niklas@example.com>\r\n\r\nhi", &["niklas@example.com".into()], &mut s);
        assert_eq!(s.points, 0.0);
    }

    #[test]
    fn auth_and_bayes_points() {
        let mut s = Score::default();
        score_auth(Auth { spf_fail: true, dkim_fail: true, dmarc_fail: true, ..Default::default() }, &mut s);
        assert_eq!(s.points, 7.0);
        score_bayes(Some(0.005), &mut s);
        assert_eq!(s.points, 4.0);
        assert!(s.header(5.0).starts_with("No, score=4.0 required=5.0 tests=SPF_FAIL=+3.0,"));
    }
}
