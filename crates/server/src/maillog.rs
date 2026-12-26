//! The mail log: one line per recipient for every message the server took
//! in, handed on, refused, asked to come back later or could not deliver.
//! The admin console shows it under "Mail traffic" together with the totals
//! of the day, so an admin can see which mail was rejected, between whom and
//! why.
//!
//! Lines are kept for as many days as the Admin Center setting says
//! (default [`DEFAULT_KEEP_DAYS`], `0` forever); the maintenance service
//! removes older ones. Writing a line never fails the mail it describes: errors are
//! only logged.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;
use tracing::warn;

use crate::db::params;
use crate::store::{Store, now};

/// How long log lines are kept unless the Admin Center says otherwise: a
/// year, so "this year" in the console reaches back far enough.
pub const DEFAULT_KEEP_DAYS: u32 = 365;
/// Most lines one request returns.
pub const MAX_LIST: i64 = 500;

/// Where a message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// From another server (SMTP port 25).
    In,
    /// From one of the server's own accounts (submission, web app, ActiveSync, EWS).
    Out,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::In => "in",
            Direction::Out => "out",
        }
    }
}

/// What became of a message for one recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Delivered to a local mailbox.
    Received,
    /// Delivered to a local mailbox's junk folder.
    Junk,
    /// Held in the quarantine.
    Quarantined,
    /// Handed to the recipient's server, or delivered locally for an
    /// outgoing message.
    Sent,
    /// Refused for good (5xx), or not sent because of a policy.
    Rejected,
    /// Asked to try again later (4xx, e.g. greylisting).
    Deferred,
    /// The recipient's server refused it, or the queue gave up.
    Bounced,
}

impl Outcome {
    pub const ALL: [Outcome; 7] = [Outcome::Received, Outcome::Junk, Outcome::Quarantined, Outcome::Sent, Outcome::Rejected, Outcome::Deferred, Outcome::Bounced];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Received => "received",
            Outcome::Junk => "junk",
            Outcome::Quarantined => "quarantined",
            Outcome::Sent => "sent",
            Outcome::Rejected => "rejected",
            Outcome::Deferred => "deferred",
            Outcome::Bounced => "bounced",
        }
    }
}

/// A line to write.
#[derive(Debug, Clone, Copy)]
pub struct Event<'a> {
    pub direction: Direction,
    pub outcome: Outcome,
    /// Envelope sender (empty for bounces).
    pub sender: &'a str,
    pub recipient: &'a str,
    pub subject: &'a str,
    /// Why, for anything but a plain delivery: the SMTP reply or the check
    /// that decided.
    pub reason: &'a str,
    /// The other side: the connecting server's address for incoming mail.
    pub peer: &'a str,
}

/// A line as the admin console shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub id: i64,
    pub at: i64,
    pub direction: String,
    pub outcome: String,
    pub sender: String,
    pub recipient: String,
    pub subject: String,
    pub reason: String,
    pub peer: String,
}

/// Which lines to list.
#[derive(Debug, Default, Clone)]
pub struct Query {
    /// `in` or `out`; empty for both.
    pub direction: String,
    /// One outcome or several separated by commas; empty for all.
    pub outcome: String,
    /// Part of the sender, recipient, subject or reason.
    pub search: String,
    /// Only lines written at or after this time (unix seconds).
    pub since: Option<i64>,
    /// Only lines older than this id (paging).
    pub before: Option<i64>,
    pub limit: i64,
    /// Only lines whose sender or recipient is in one of these domains
    /// (an admin limited to domains); `None`: all.
    pub domains: Option<Vec<String>>,
}

/// `domains` as the SQL parameter of the domain condition: `,a.org,b.org,`, or
/// empty for no limit. An empty list matches nothing.
fn domain_param(domains: Option<&[String]>) -> String {
    match domains {
        None => String::new(),
        Some([]) => ",".into(),
        Some(list) => format!(",{},", list.iter().map(|d| d.to_ascii_lowercase()).collect::<Vec<_>>().join(",")),
    }
}

/// The domain a line belongs to. The queries match it as a pattern, and an
/// outside sender can call itself `x@%`: that is no domain of anyone's.
fn domain_of(address: &str) -> String {
    address.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()).filter(|d| !d.contains(['%', '_', ','])).unwrap_or_default()
}

fn cut(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

impl Store {
    pub fn mail_log_add(&self, e: &Event) -> Result<()> {
        self.db().execute(
            "INSERT INTO mail_log (at, direction, outcome, sender, recipient, subject, reason, peer, sender_domain, recipient_domain) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                now(),
                e.direction.as_str(),
                e.outcome.as_str(),
                cut(e.sender, 320),
                cut(&e.recipient.to_ascii_lowercase(), 320),
                cut(e.subject, 300),
                cut(e.reason, 500),
                cut(e.peer, 100),
                cut(&domain_of(e.sender), 255),
                cut(&domain_of(e.recipient), 255)
            ],
        )?;
        Ok(())
    }

    /// The newest lines that match `q`.
    pub fn mail_log(&self, q: &Query) -> Result<Vec<Entry>> {
        let search = format!("%{}%", q.search.trim().to_lowercase().replace(['%', '_'], ""));
        let limit = if q.limit <= 0 { 100 } else { q.limit.min(MAX_LIST) };
        let outcomes = if q.outcome.is_empty() { String::new() } else { format!(",{},", q.outcome) };
        let db = self.db_read();
        let st = db.prepare(
            "SELECT id, at, direction, outcome, sender, recipient, subject, reason, peer FROM mail_log
             WHERE (?1 = '' OR direction = ?1) AND (?2 = '' OR ?2 LIKE '%,' || outcome || ',%')
               AND (LOWER(sender) LIKE ?3 OR LOWER(recipient) LIKE ?3 OR LOWER(subject) LIKE ?3 OR LOWER(reason) LIKE ?3 OR peer LIKE ?3)
               AND (?4 = 0 OR id < ?4)
               AND (?6 = '' OR ?6 LIKE '%,' || sender_domain || ',%' OR ?6 LIKE '%,' || recipient_domain || ',%')
               AND at >= ?7
             ORDER BY id DESC LIMIT ?5",
        )?;
        st.query_map(params![q.direction.clone(), outcomes, search, q.before.unwrap_or(0), limit, domain_param(q.domains.as_deref()), q.since.unwrap_or(0)], |r| {
            Ok(Entry {
                id: r.get(0)?,
                at: r.get(1)?,
                direction: r.get(2)?,
                outcome: r.get(3)?,
                sender: r.get(4)?,
                recipient: r.get(5)?,
                subject: r.get(6)?,
                reason: r.get(7)?,
                peer: r.get(8)?,
            })
        })
    }

    /// How many lines per direction and outcome since `since`
    /// (key `"in received"`, `"out rejected"`, …).
    pub fn mail_counts(&self, since: i64, domains: Option<&[String]>) -> Result<BTreeMap<String, i64>> {
        let rows = self.db_read().query_all(
            "SELECT direction, outcome, COUNT(*) FROM mail_log WHERE at >= ?1
               AND (?2 = '' OR ?2 LIKE '%,' || sender_domain || ',%' OR ?2 LIKE '%,' || recipient_domain || ',%')
             GROUP BY direction, outcome",
            params![since, domain_param(domains)],
            |r| Ok((format!("{} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)?)),
        )?;
        Ok(rows.into_iter().collect())
    }

    /// Lines per day and outcome since `since`. Days start at midnight of the
    /// time zone `offset` seconds east of UTC; the key is the day's start (UTC
    /// seconds).
    pub fn mail_daily(&self, since: i64, offset: i64, domains: Option<&[String]>) -> Result<Vec<(i64, String, i64)>> {
        self.db_read().query_all(
            "SELECT (at + ?2) / 86400 AS day, outcome, COUNT(*) FROM mail_log WHERE at >= ?1
               AND (?3 = '' OR ?3 LIKE '%,' || sender_domain || ',%' OR ?3 LIKE '%,' || recipient_domain || ',%')
             GROUP BY day, outcome ORDER BY day",
            params![since, offset, domain_param(domains)],
            |r| Ok((r.get::<_, i64>(0)? * 86_400 - offset, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
        )
    }

    /// When the oldest line (of `domains`, if limited) was written.
    pub fn mail_log_oldest(&self, domains: Option<&[String]>) -> Result<Option<i64>> {
        let rows = self.db_read().query_all(
            "SELECT MIN(at) FROM mail_log WHERE (?1 = '' OR ?1 LIKE '%,' || sender_domain || ',%' OR ?1 LIKE '%,' || recipient_domain || ',%')",
            params![domain_param(domains)],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        Ok(rows.into_iter().next().flatten())
    }

    /// Remove lines written before `before`.
    pub fn mail_log_prune(&self, before: i64) -> Result<u64> {
        self.db().execute("DELETE FROM mail_log WHERE at < ?1", params![before])
    }
}

/// Write a line; a failure is only logged.
pub fn record(store: &Store, e: Event) {
    if let Err(err) = store.mail_log_add(&e) {
        warn!("mail log: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev<'a>(direction: Direction, outcome: Outcome, rcpt: &'a str, reason: &'a str) -> Event<'a> {
        Event { direction, outcome, sender: "a@other.org", recipient: rcpt, subject: "Hallo", reason, peer: "203.0.113.5" }
    }

    #[test]
    fn log_counts_and_filters() {
        let (s, _) = crate::store::test_store();
        s.mail_log_add(&ev(Direction::In, Outcome::Received, "Anna@Example.com", "")).unwrap();
        s.mail_log_add(&ev(Direction::In, Outcome::Rejected, "max@example.com", "550 5.7.1 Message rejected as spam")).unwrap();
        s.mail_log_add(&ev(Direction::Out, Outcome::Sent, "x@other.org", "")).unwrap();
        let counts = s.mail_counts(0, None).unwrap();
        assert_eq!(counts.get("in received"), Some(&1));
        assert_eq!(counts.get("in rejected"), Some(&1));
        assert_eq!(counts.get("out sent"), Some(&1));
        let rejected = s.mail_log(&Query { outcome: "rejected".into(), ..Default::default() }).unwrap();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].recipient, "max@example.com");
        assert!(rejected[0].reason.contains("spam"));
        // Several outcomes at once, as the console's "Received" lists them.
        let both = s.mail_log(&Query { outcome: "received,rejected".into(), ..Default::default() }).unwrap();
        assert_eq!(both.iter().map(|e| e.outcome.as_str()).collect::<Vec<_>>(), ["rejected", "received"]);
        let found = s.mail_log(&Query { search: "ANNA".into(), ..Default::default() }).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].recipient, "anna@example.com");
        let out = s.mail_log(&Query { direction: "out".into(), ..Default::default() }).unwrap();
        assert_eq!(out.len(), 1);
        let all = s.mail_log(&Query::default()).unwrap();
        let older = s.mail_log(&Query { before: Some(all[0].id), ..Default::default() }).unwrap();
        assert_eq!(older.len(), 2);
        let days = s.mail_daily(0, 3600, None).unwrap();
        // Limited to domains: lines with the domain as sender or recipient.
        let other = vec!["other.org".to_string()];
        assert_eq!(s.mail_counts(0, Some(&other)).unwrap().values().sum::<i64>(), 3);
        let mine = vec!["example.com".to_string()];
        assert_eq!(s.mail_log(&Query { domains: Some(mine.clone()), ..Default::default() }).unwrap().len(), 2);
        assert!(s.mail_log(&Query { domains: Some(vec![]), ..Default::default() }).unwrap().is_empty());
        assert_eq!(s.mail_daily(0, 0, Some(&mine)).unwrap().iter().map(|d| d.2).sum::<i64>(), 2);
        assert_eq!(days.iter().map(|d| d.2).sum::<i64>(), 3);
        // An outside sender can't name a domain that matches all of them.
        s.mail_log_add(&Event { sender: "a@%", ..ev(Direction::In, Outcome::Received, "anna@example.com", "") }).unwrap();
        assert_eq!(s.mail_counts(0, Some(&other)).unwrap().values().sum::<i64>(), 3);
        assert_eq!(s.mail_counts(0, Some(&mine)).unwrap().values().sum::<i64>(), 3);
        // A period: only lines written since then.
        assert_eq!(s.mail_log(&Query { since: Some(now() - 60), ..Default::default() }).unwrap().len(), 4);
        assert!(s.mail_log(&Query { since: Some(now() + 60), ..Default::default() }).unwrap().is_empty());
        assert!(s.mail_log_oldest(None).unwrap().is_some_and(|t| t <= now()));
        assert_eq!(s.mail_log_oldest(Some(&[])).unwrap(), None);
        assert_eq!(s.mail_log_prune(now() + 10).unwrap(), 4);
        assert!(s.mail_log(&Query::default()).unwrap().is_empty());
    }
}
