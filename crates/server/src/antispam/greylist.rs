//! Greylisting: the first attempt of an unknown sender is answered with
//! "try again later". Real mail servers do so after a few minutes; most
//! spam software never comes back.
//!
//! What is remembered is the sender's network (/24, IPv6 /64), the envelope
//! sender and the recipient. Once a network has come back, all its mail is
//! accepted at once for [`PASS_DAYS`]. With `greylisting = "suspicious"`
//! (the default) only servers without a confirmed reverse DNS name or on a
//! blocklist are greylisted, so mail from well-run servers is not delayed.
//! A server the sender's SPF record authorizes is never greylisted (see
//! `smtp::Session::greylisted`).

use std::net::IpAddr;
use std::time::Duration;

use anyhow::Result;

use crate::db::params;
use crate::netlimit::Tally;
use crate::store::Store;

/// How long a passed network is let through without waiting.
pub const PASS_DAYS: i64 = 35;
/// Attempts older than this are forgotten.
const ENTRY_DAYS: i64 = 2;
/// How many new attempts are remembered in an hour, of one address and in
/// all: every sender and recipient somebody thinks up is another one. The
/// others are told to come back as well, and count when they do so later.
static REMEMBERED: Tally = Tally::new(Duration::from_secs(3600), 200, 50_000);

/// The network a greylisting entry is kept for.
pub fn network(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.0/24", o[0], o[1], o[2])
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => network(IpAddr::V4(v4)),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

impl Store {
    /// Whether mail from `ip` for this sender and recipient may come in now
    /// (`true`), or the sender has to try again later.
    pub fn greylist_pass(&self, ip: IpAddr, sender: &str, rcpt: &str, delay: i64, now: i64) -> Result<bool> {
        let net = network(ip);
        let db = self.db();
        // A network that came back before is let through.
        if db.query_opt("SELECT 1 FROM greylist WHERE key = ?1 AND passed > ?2", params![format!("net {net}"), now - PASS_DAYS * 86_400], |_| Ok(()))?.is_some() {
            return Ok(true);
        }
        let key = format!("{net} {} {}", sender.to_ascii_lowercase(), rcpt.to_ascii_lowercase());
        match db.query_opt("SELECT first_seen FROM greylist WHERE key = ?1", params![key.clone()], |r| r.get::<_, i64>(0))? {
            Some(first) if now - first >= delay => {
                db.execute("INSERT INTO greylist (key, first_seen, passed) VALUES (?1, ?2, ?2) ON CONFLICT (key) DO UPDATE SET passed = ?2", params![format!("net {net}"), now])?;
                db.execute("DELETE FROM greylist WHERE key = ?1", params![key])?;
                Ok(true)
            }
            Some(_) => Ok(false),
            None if !REMEMBERED.one_more(ip) => Ok(false),
            None => {
                db.execute("INSERT INTO greylist (key, first_seen, passed) VALUES (?1, ?2, 0) ON CONFLICT (key) DO NOTHING", params![key.clone(), now])?;
                Ok(false)
            }
        }
    }

    /// Forget old attempts and networks that have not sent for a long time.
    pub fn greylist_prune(&self, now: i64) -> Result<u64> {
        self.db().execute(
            "DELETE FROM greylist WHERE (passed = 0 AND first_seen < ?1) OR (passed > 0 AND passed < ?2)",
            params![now - ENTRY_DAYS * 86_400, now - PASS_DAYS * 86_400],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        assert_eq!(network("192.0.2.77".parse().unwrap()), "192.0.2.0/24");
        assert_eq!(network("2001:db8:1:2:3:4:5:6".parse().unwrap()), "2001:db8:1:2::/64");
        assert_eq!(network("::ffff:192.0.2.77".parse().unwrap()), "192.0.2.0/24");
    }

    #[test]
    fn try_again_then_pass() {
        let store = Store::open_memory().unwrap();
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let t = 1_800_000_000;
        assert!(!store.greylist_pass(ip, "a@x.example", "me@here.example", 300, t).unwrap());
        // Too soon.
        assert!(!store.greylist_pass(ip, "a@x.example", "me@here.example", 300, t + 60).unwrap());
        // Back after the delay, from another address of the network.
        assert!(store.greylist_pass("192.0.2.11".parse().unwrap(), "a@x.example", "me@here.example", 300, t + 400).unwrap());
        // Now the whole network passes, also for other senders.
        assert!(store.greylist_pass(ip, "b@x.example", "you@here.example", 300, t + 500).unwrap());
        // Another network waits.
        assert!(!store.greylist_pass("198.51.100.1".parse().unwrap(), "a@x.example", "me@here.example", 300, t + 500).unwrap());
        // Pruned after a long time.
        assert_eq!(store.greylist_prune(t + (PASS_DAYS + 1) * 86_400).unwrap(), 2);
    }
}
