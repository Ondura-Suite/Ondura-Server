//! MTA-STS (RFC 8461) policy discovery and caching for outbound delivery.
//!
//! When a recipient domain publishes an `enforce` policy, delivery must use a
//! TLS connection whose certificate is valid for an MX host the policy allows;
//! otherwise the message is deferred rather than sent in cleartext. Policies are
//! fetched over HTTPS (with WebPKI verification).
//!
//! The policy holds for its `max_age`, also when it can't be fetched again:
//! who sits between the servers can keep this one from the policy as well,
//! and would otherwise only have to wait. A domain that gets mail is asked
//! again once an hour, so a new policy counts soon, and `enforce` policies
//! are stored, so that they outlast a restart.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::debug;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Enforce,
    Testing,
    None,
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub mode: Mode,
    /// Allowed MX host patterns, each possibly a `*.` wildcard.
    pub mx: Vec<String>,
}

impl Policy {
    /// Whether an MX host is allowed by the policy's `mx` patterns.
    pub fn allows_mx(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.mx.iter().any(|p| mx_match(p, &host))
    }
}

/// RFC 8461 MX matching: a `*.` wildcard matches exactly one leading label.
/// The host is in small letters.
pub(super) fn mx_match(pattern: &str, host: &str) -> bool {
    let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    match p.strip_prefix("*.") {
        Some(suffix) => host.split_once('.').map(|(_, rest)| rest == suffix).unwrap_or(false),
        None => host == p,
    }
}

/// A policy and until when it holds.
#[derive(Clone, Debug)]
struct Held {
    policy: Policy,
    until: i64,
}

struct Known {
    asked: Instant,
    held: Option<Held>,
}

/// Most domains whose policy is remembered.
const CACHE_MAX: usize = 5000;
/// How long an answer (also "there is none") is good before the domain is
/// asked again.
const ASK_AGAIN: Duration = Duration::from_secs(3600);
/// The longest a policy may hold (RFC 8461, 3.2).
const LONGEST: u64 = 31_557_600;
/// Host patterns of a policy, and their length: a domain has a handful.
const MAX_HOSTS: usize = 100;
const MAX_NAME: usize = 255;

fn cache() -> &'static Mutex<HashMap<String, Known>> {
    static C: OnceLock<Mutex<HashMap<String, Known>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The MTA-STS policy for a domain. `None` when it publishes no usable one.
pub async fn policy(store: &Store, domain: &str) -> Option<Policy> {
    let domain = domain.to_ascii_lowercase();
    let known = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&domain).map(|k| (k.asked, k.held.clone()));
    let before = match known {
        Some((asked, held)) if asked.elapsed() < ASK_AGAIN => return in_force(held),
        Some((_, held)) => held,
        None => store.sts_policy(&domain).unwrap_or_else(|e| {
            debug!(%domain, "MTA-STS: {e:#}");
            None
        }),
    };
    let held = settle(before.clone(), fetch(&domain).await, now());
    if let Err(e) = store.keep_sts_policy(&domain, before.as_ref(), held.as_ref()) {
        debug!(%domain, "MTA-STS: {e:#}");
    }
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    // Bounded: who would be asked again anyway goes first, and everybody
    // when that isn't enough.
    if c.len() >= CACHE_MAX {
        c.retain(|_, k| k.asked.elapsed() < ASK_AGAIN);
        if c.len() >= CACHE_MAX {
            c.clear();
        }
    }
    c.insert(domain, Known { asked: Instant::now(), held: held.clone() });
    in_force(held)
}

/// As if the domain had been asked just now.
#[cfg(test)]
pub(super) fn known(domain: &str, policy: Option<Policy>) {
    cache().lock().unwrap().insert(domain.into(), Known { asked: Instant::now(), held: policy.map(|policy| Held { policy, until: now() + 3600 }) });
}

fn in_force(held: Option<Held>) -> Option<Policy> {
    held.filter(|h| h.until > now()).map(|h| h.policy)
}

/// What holds after a domain was asked: its new policy, else the one before
/// as long as that was meant to last.
fn settle(before: Option<Held>, found: Option<(Policy, u64)>, now: i64) -> Option<Held> {
    match found {
        Some((policy, max_age)) => Some(Held { policy, until: now + max_age.clamp(3600, LONGEST) as i64 }),
        None => before.filter(|h| h.until > now),
    }
}

impl Store {
    /// The stored `enforce` policy of a domain.
    fn sts_policy(&self, domain: &str) -> Result<Option<Held>> {
        self.db_read()
            .query_row("SELECT mx, valid_until FROM mta_sts WHERE domain = ?1 AND valid_until > ?2", params![domain, now()], |r| {
                let mx: String = r.get(0)?;
                Ok(Held { policy: Policy { mode: Mode::Enforce, mx: mx.lines().map(String::from).collect() }, until: r.get(1)? })
            })
            .optional()
    }

    /// Stores what holds now, if that is more than a few hours' difference.
    fn keep_sts_policy(&self, domain: &str, before: Option<&Held>, held: Option<&Held>) -> Result<()> {
        let enforced = |h: Option<&Held>| h.filter(|h| h.policy.mode == Mode::Enforce).map(|h| (h.policy.mx.join("\n"), h.until));
        let (before, held) = (enforced(before), enforced(held));
        let Some((mx, until)) = held else {
            if before.is_some() {
                self.db().execute("DELETE FROM mta_sts WHERE domain = ?1", [domain])?;
            }
            return Ok(());
        };
        if before.is_some_and(|(m, u)| m == mx && until - u < 6 * 3600) {
            return Ok(());
        }
        let db = self.db();
        db.execute(
            "INSERT INTO mta_sts (domain, mx, valid_until) VALUES (?1, ?2, ?3) ON CONFLICT (domain) DO UPDATE SET mx = excluded.mx, valid_until = excluded.valid_until",
            params![domain, mx, until],
        )?;
        db.execute("DELETE FROM mta_sts WHERE valid_until <= ?1 OR domain NOT IN (SELECT domain FROM mta_sts ORDER BY valid_until DESC LIMIT ?2)", params![now(), CACHE_MAX as i64])?;
        Ok(())
    }
}

async fn fetch(domain: &str) -> Option<(Policy, u64)> {
    let host = format!("mta-sts.{domain}");
    match fetch_https(&host, "/.well-known/mta-sts.txt").await {
        Ok(body) => parse(&body),
        Err(e) => {
            debug!(%domain, "MTA-STS fetch failed: {e}");
            None
        }
    }
}

/// Parse a policy file into (policy, max_age). `None` if it is not an STSv1 file.
fn parse(body: &str) -> Option<(Policy, u64)> {
    let mut version_ok = false;
    let mut mode = Mode::None;
    let mut mx = Vec::new();
    let mut max_age: u64 = 86400;
    for line in body.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "version" => version_ok = v.eq_ignore_ascii_case("STSv1"),
            "mode" => {
                mode = match v.to_ascii_lowercase().as_str() {
                    "enforce" => Mode::Enforce,
                    "testing" => Mode::Testing,
                    _ => Mode::None,
                }
            }
            "mx" if mx.len() < MAX_HOSTS && v.len() <= MAX_NAME => mx.push(v.to_string()),
            "max_age" => {
                if let Ok(n) = v.parse() {
                    max_age = n;
                }
            }
            _ => {}
        }
    }
    version_ok.then_some((Policy { mode, mx }, max_age))
}

/// The policy file. MTA-STS wants verified TLS and forbids redirects.
async fn fetch_https(host: &str, path: &str) -> anyhow::Result<String> {
    let (status, body) = crate::fetch::public_request("GET", &format!("https://{host}{path}"), &[("Accept", "text/plain".into())], &[], 65_536).await?;
    if status != 200 {
        anyhow::bail!("HTTP status {status}");
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_enforce_policy() {
        let body = "version: STSv1\nmode: enforce\nmx: mail.example.com\nmx: *.example.net\nmax_age: 604800\n";
        let (p, age) = parse(body).unwrap();
        assert_eq!(p.mode, Mode::Enforce);
        assert_eq!(age, 604800);
        assert!(p.allows_mx("mail.example.com"));
        assert!(p.allows_mx("mx1.example.net")); // wildcard, one label
        assert!(!p.allows_mx("a.b.example.net")); // wildcard is single-label
        assert!(!p.allows_mx("evil.test"));
    }

    /// Whoever can keep this server from a policy doesn't get rid of it.
    #[test]
    fn a_policy_outlasts_blocked_requests() {
        let enforce = |mx: &str| Policy { mode: Mode::Enforce, mx: vec![mx.into()] };
        let first = settle(None, Some((enforce("mail.example.com"), 14 * 86_400)), 1000).unwrap();
        assert_eq!(first.until, 1000 + 14 * 86_400);
        let later = settle(Some(first.clone()), None, 1000 + 13 * 86_400).unwrap();
        assert_eq!((later.until, later.policy.mx[0].as_str()), (first.until, "mail.example.com"));
        assert!(settle(Some(first.clone()), None, first.until).is_none());
        // A new one replaces it at once, also one that asks for nothing.
        assert_eq!(settle(Some(first.clone()), Some((enforce("mx.example.net"), 86_400)), 2000).unwrap().policy.mx, ["mx.example.net"]);
        let none = settle(Some(first), Some((Policy { mode: Mode::None, mx: Vec::new() }, 0)), 2000).unwrap();
        assert_eq!((none.policy.mode, none.until), (Mode::None, 5600));
        assert_eq!(settle(None, Some((enforce("x.example"), u64::MAX)), 0).unwrap().until, LONGEST as i64);
    }

    #[test]
    fn policies_outlast_a_restart() {
        let (s, _) = crate::store::test_store();
        let held = |mode: Mode, mx: &[&str], days: i64| Held { policy: Policy { mode, mx: mx.iter().map(|m| m.to_string()).collect() }, until: now() + days * 86_400 };
        let first = held(Mode::Enforce, &["mail.example.com", "*.example.net"], 7);
        s.keep_sts_policy("example.com", None, Some(&first)).unwrap();
        let back = s.sts_policy("example.com").unwrap().unwrap();
        assert_eq!((back.policy.mx, back.until), (first.policy.mx.clone(), first.until));
        assert!(s.sts_policy("example.org").unwrap().is_none());
        // Written again when it changes or lasts longer.
        let next = held(Mode::Enforce, &["mail.example.com", "*.example.net"], 8);
        s.keep_sts_policy("example.com", Some(&first), Some(&next)).unwrap();
        assert_eq!(s.sts_policy("example.com").unwrap().unwrap().until, next.until);
        s.keep_sts_policy("example.com", Some(&next), Some(&held(Mode::Testing, &["x.example"], 9))).unwrap();
        assert!(s.sts_policy("example.com").unwrap().is_none());
        // What ran out goes with the next one.
        s.keep_sts_policy("old.example", None, Some(&held(Mode::Enforce, &["x.example"], -1))).unwrap();
        s.keep_sts_policy("example.com", None, Some(&next)).unwrap();
        assert_eq!(s.db().query_row("SELECT COUNT(*) FROM mta_sts", params![], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn a_policy_has_a_size() {
        let body = format!("version: STSv1\nmode: enforce\nmx: {}\n{}max_age: 1\n", "x".repeat(300), "mx: a.example\n".repeat(5000));
        assert_eq!(parse(&body).unwrap().0.mx.len(), MAX_HOSTS);
    }

    #[test]
    fn rejects_non_stsv1() {
        assert!(parse("mode: enforce\nmx: x\n").is_none());
    }
}
