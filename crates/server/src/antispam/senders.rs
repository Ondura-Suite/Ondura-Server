//! Each mailbox's safe and blocked senders: addresses or whole domains.
//! Mail from a blocked sender goes to Junk Email; mail from a safe sender
//! (or, unless switched off, a contact) never does, whatever its spam score.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::db::params;
use crate::store::Store;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SenderEntry {
    /// `name@example.com`, or `example.com` for the domain and its subdomains.
    pub entry: String,
    pub blocked: bool,
}

/// What a mailbox's lists say about a sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    Safe,
    Blocked,
    No,
}

/// `name@example.com`, `@example.com` or `example.com` in a normal form;
/// `None` for anything else.
pub fn normalize(entry: &str) -> Option<String> {
    let e = entry.trim().trim_start_matches('@').trim_end_matches('.').to_ascii_lowercase();
    let (local, domain) = match e.rsplit_once('@') {
        Some((l, d)) => (Some(l), d),
        None => (None, e.as_str()),
    };
    let domain_ok = domain.contains('.') && domain.split('.').all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let local_ok = local.is_none_or(|l| !l.is_empty() && !l.contains(char::is_whitespace));
    (domain_ok && local_ok && e.len() <= 254).then_some(e)
}

/// Whether `entry` covers `address`.
fn matches(entry: &str, address: &str) -> bool {
    if entry.contains('@') {
        return entry == address;
    }
    let domain = address.rsplit_once('@').map_or(address, |(_, d)| d);
    domain == entry || domain.ends_with(&format!(".{entry}"))
}

impl Store {
    pub fn junk_senders(&self, user_id: i64) -> Result<Vec<SenderEntry>> {
        self.db_read().query_all("SELECT entry, blocked FROM junk_senders WHERE user_id = ?1 ORDER BY entry", params![user_id], |r| {
            Ok(SenderEntry { entry: r.get(0)?, blocked: r.get::<_, i64>(1)? != 0 })
        })
    }

    /// Put a sender on the safe or blocked list (off the other one).
    pub fn junk_sender_set(&self, user_id: i64, entry: &str, blocked: bool) -> Result<()> {
        let Some(e) = normalize(entry) else { bail!("not an address or domain: {entry}") };
        self.db().execute(
            "INSERT INTO junk_senders (user_id, entry, blocked, created) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (user_id, entry) DO UPDATE SET blocked = ?3",
            params![user_id, e, i64::from(blocked), crate::store::now()],
        )?;
        Ok(())
    }

    /// Put who sent a message on the list. `false` when the message names no
    /// complete address: "From: example.com" would stand for a whole domain,
    /// chosen by whoever wrote the message.
    pub fn junk_sender_of_mail(&self, user_id: i64, address: &str, blocked: bool) -> Result<bool> {
        let complete = normalize(address).is_some_and(|e| e.contains('@'));
        if complete {
            self.junk_sender_set(user_id, address, blocked)?;
        }
        Ok(complete)
    }

    pub fn junk_sender_remove(&self, user_id: i64, entry: &str) -> Result<()> {
        let e = normalize(entry).unwrap_or_else(|| entry.trim().to_ascii_lowercase());
        self.db().execute("DELETE FROM junk_senders WHERE user_id = ?1 AND entry = ?2", params![user_id, e])?;
        Ok(())
    }

    /// What the mailbox's lists say about `address`. An address entry wins
    /// over a domain entry.
    pub fn junk_listed(&self, user_id: i64, address: &str) -> Result<Listed> {
        let address = address.trim().to_ascii_lowercase();
        if address.is_empty() {
            return Ok(Listed::No);
        }
        let list = self.junk_senders(user_id)?;
        let pick = |want_address: bool| list.iter().find(|e| e.entry.contains('@') == want_address && matches(&e.entry, &address));
        Ok(match pick(true).or_else(|| pick(false)) {
            Some(e) if e.blocked => Listed::Blocked,
            Some(_) => Listed::Safe,
            None => Listed::No,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_forms() {
        assert_eq!(normalize(" Max@Example.COM ").as_deref(), Some("max@example.com"));
        assert_eq!(normalize("@example.com").as_deref(), Some("example.com"));
        assert_eq!(normalize("example.com.").as_deref(), Some("example.com"));
        assert_eq!(normalize("not a domain"), None);
        assert_eq!(normalize("localhost"), None);
        assert_eq!(normalize("@"), None);
    }

    #[test]
    fn lists() {
        let store = Store::open_memory().unwrap();
        store.junk_sender_set(1, "news.example.com", true).unwrap();
        store.junk_sender_set(1, "boss@news.example.com", false).unwrap();
        assert_eq!(store.junk_listed(1, "promo@news.example.com").unwrap(), Listed::Blocked);
        assert_eq!(store.junk_listed(1, "x@mail.news.example.com").unwrap(), Listed::Blocked);
        assert_eq!(store.junk_listed(1, "Boss@News.example.com").unwrap(), Listed::Safe);
        assert_eq!(store.junk_listed(1, "x@othernews.example.com").unwrap(), Listed::No);
        assert_eq!(store.junk_listed(2, "promo@news.example.com").unwrap(), Listed::No);
        // From blocked to safe.
        store.junk_sender_set(1, "@news.example.com", false).unwrap();
        assert_eq!(store.junk_listed(1, "promo@news.example.com").unwrap(), Listed::Safe);
        store.junk_sender_remove(1, "news.example.com").unwrap();
        assert_eq!(store.junk_senders(1).unwrap().len(), 1);
        assert!(store.junk_sender_set(1, "nonsense", true).is_err());
        // The sender of a message is one address, never a domain.
        assert!(store.junk_sender_of_mail(1, "New@Shop.example.com", true).unwrap());
        assert_eq!(store.junk_listed(1, "new@shop.example.com").unwrap(), Listed::Blocked);
        for odd in ["example.com", "@example.com", "", "x@", "a b@example.com"] {
            assert!(!store.junk_sender_of_mail(1, odd, true).unwrap(), "{odd}");
        }
        assert_eq!(store.junk_listed(1, "anyone@example.com").unwrap(), Listed::No);
    }
}
