//! MTA-STS (RFC 8461) policy discovery and caching for outbound delivery.
//!
//! When a recipient domain publishes an `enforce` policy, delivery must use a
//! TLS connection whose certificate is valid for an MX host the policy allows;
//! otherwise the message is deferred rather than sent in cleartext. Policies are
//! fetched over HTTPS (with WebPKI verification) and cached for their `max_age`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tracing::debug;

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
fn mx_match(pattern: &str, host: &str) -> bool {
    let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    match p.strip_prefix("*.") {
        Some(suffix) => host.split_once('.').map(|(_, rest)| rest == suffix).unwrap_or(false),
        None => host == p,
    }
}

struct Cached {
    policy: Option<Policy>,
    expires: Instant,
}

/// Most domains whose policy is remembered.
const CACHE_MAX: usize = 5000;

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    static C: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The MTA-STS policy for a domain, cached by its `max_age`. `None` when the
/// domain publishes no usable policy.
pub async fn policy(domain: &str) -> Option<Policy> {
    let key = domain.to_ascii_lowercase();
    {
        let c = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = c.get(&key)
            && entry.expires > Instant::now()
        {
            return entry.policy.clone();
        }
    }
    let (policy, ttl) = fetch(&key).await;
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    // Bounded: what ran out goes first, and everything when that isn't
    // enough (the policies are fetched again when needed).
    if c.len() >= CACHE_MAX {
        let now = Instant::now();
        c.retain(|_, e| e.expires > now);
        if c.len() >= CACHE_MAX {
            c.clear();
        }
    }
    c.insert(key, Cached { policy: policy.clone(), expires: Instant::now() + ttl });
    policy
}

async fn fetch(domain: &str) -> (Option<Policy>, Duration) {
    // Remember a missing policy for an hour so it isn't re-fetched every message.
    let neg = Duration::from_secs(3600);
    let host = format!("mta-sts.{domain}");
    let body = match fetch_https(&host, "/.well-known/mta-sts.txt").await {
        Ok(b) => b,
        Err(e) => {
            debug!(%domain, "MTA-STS fetch failed: {e}");
            return (None, neg);
        }
    };
    parse(&body).map(|(p, max_age)| (Some(p), Duration::from_secs(max_age.clamp(3600, 604_800)))).unwrap_or((None, neg))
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
            "mx" => mx.push(v.to_string()),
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

    #[test]
    fn rejects_non_stsv1() {
        assert!(parse("mode: enforce\nmx: x\n").is_none());
    }
}
