//! Spam quarantine: incoming mail held on the server instead of being
//! delivered, until the recipient or an administrator releases or deletes
//! it.
//!
//! Mail lands here when rspamd scores it at or above `spam.quarantine_score`
//! (below `reject_score`) or when a transport rule says so. One entry per
//! recipient mailbox (table `quarantine`, with the whole message). Released
//! mail is delivered to the inbox as usual (rules, Focused Inbox) and the
//! entry removed; entries older than `spam.quarantine_days` (default 30) go
//! away once a day.

use anyhow::Result;
use serde::Serialize;

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

pub const DEFAULT_DAYS: u32 = 30;
/// Entries listed at most (newest first).
pub const MAX_LIST: i64 = 500;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    pub user_id: i64,
    pub mailbox: String,
    pub received: i64,
    pub sender: String,
    pub subject: String,
    /// Why it was held: `spam <score>` or `rule <name>`.
    pub reason: String,
    pub size: i64,
}

impl Store {
    /// Hold `raw` for the mailbox `user_id`.
    pub fn quarantine_add(&self, user_id: i64, raw: &[u8], reason: &str) -> Result<i64> {
        let meta = crate::mime::parse_meta(raw);
        let sender = meta.from.map(|p| p.email).unwrap_or_default();
        let subject: String = meta.subject.chars().take(300).collect();
        self.db().query_row(
            "INSERT INTO quarantine (user_id, received, sender, subject, reason, size, mime) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![user_id, now(), sender, subject, reason, raw.len() as i64, raw],
            |r| r.get(0),
        )
    }

    /// Entries of one mailbox (or all), newest first; `query` matches sender,
    /// subject or mailbox.
    pub fn quarantine_list(&self, user_id: Option<i64>, query: &str) -> Result<Vec<Entry>> {
        let q = format!("%{}%", query.trim().to_lowercase().replace(['%', '_'], ""));
        let db = self.db_read();
        let st = db.prepare(
            "SELECT q.id, q.user_id, u.email, q.received, q.sender, q.subject, q.reason, q.size FROM quarantine q JOIN users u ON u.id = q.user_id
             WHERE (?1 = 0 OR q.user_id = ?1) AND (LOWER(q.sender) LIKE ?2 OR LOWER(q.subject) LIKE ?2 OR LOWER(u.email) LIKE ?2)
             ORDER BY q.received DESC, q.id DESC LIMIT ?3",
        )?;
        let rows = st.query_map(params![user_id.unwrap_or(0), q, MAX_LIST], |r| {
            Ok(Entry { id: r.get(0)?, user_id: r.get(1)?, mailbox: r.get(2)?, received: r.get(3)?, sender: r.get(4)?, subject: r.get(5)?, reason: r.get(6)?, size: r.get(7)? })
        })?;
        Ok(rows)
    }

    pub fn quarantine_count(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT COUNT(*) FROM quarantine WHERE user_id = ?1", [user_id], |r| r.get(0))
    }

    /// The entry and its message.
    pub fn quarantine_entry(&self, id: i64) -> Result<Option<(Entry, Vec<u8>)>> {
        self.db_read()
            .query_row(
                "SELECT q.id, q.user_id, u.email, q.received, q.sender, q.subject, q.reason, q.size, q.mime FROM quarantine q JOIN users u ON u.id = q.user_id WHERE q.id = ?1",
                [id],
                |r| {
                    Ok((
                        Entry { id: r.get(0)?, user_id: r.get(1)?, mailbox: r.get(2)?, received: r.get(3)?, sender: r.get(4)?, subject: r.get(5)?, reason: r.get(6)?, size: r.get(7)? },
                        r.get::<_, Vec<u8>>(8)?,
                    ))
                },
            )
            .optional()
    }

    pub fn quarantine_delete(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM quarantine WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Remove entries held longer than `days`; returns how many.
    pub fn quarantine_purge(&self, days: u32) -> Result<u64> {
        self.db().execute("DELETE FROM quarantine WHERE received < ?1", [now() - i64::from(days.max(1)) * 86_400])
    }

}

/// Deliver a held message to its mailbox and drop the entry.
pub async fn release(app: &Shared, id: i64) -> Result<Entry> {
    let (entry, raw) = app.store.quarantine_entry(id)?.ok_or_else(|| anyhow::anyhow!("not found"))?;
    let raw = crate::mime::prepend_headers(&raw, &[("X-Ondura-Released".into(), "quarantine".into())]);
    crate::smtp::delivery::deliver(app, entry.user_id, &raw, Default::default()).await?;
    app.store.quarantine_delete(id)?;
    Ok(entry)
}

/// The daily clean-up.
pub fn purge(app: &Shared) {
    let days = app.cfg.spam.quarantine_days.unwrap_or(DEFAULT_DAYS);
    match app.store.quarantine_purge(days) {
        Ok(n) if n > 0 => tracing::info!(removed = n, "old quarantined messages removed"),
        Ok(_) => {}
        Err(e) => tracing::warn!("quarantine clean-up failed: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn held_listed_released_and_purged() {
        let (app, user) = crate::app::App::test();
        let raw = b"From: Spammer <win@lotto.example>\r\nTo: niklas@example.com\r\nSubject: You won\r\n\r\nclick".to_vec();
        let id = app.store.quarantine_add(user.id, &raw, "spam 12.0").unwrap();
        app.store.quarantine_add(user.id, b"From: a@b.example\r\nSubject: Other\r\n\r\nx", "rule Block").unwrap();
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 2);
        let found = app.store.quarantine_list(Some(user.id), "lotto").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject, "You won");
        assert_eq!(found[0].reason, "spam 12.0");
        assert_eq!(app.store.quarantine_list(None, "").unwrap().len(), 2);
        super::release(&app, id).await.unwrap();
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap()[0].subject, "You won");
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 1);
        app.store.db().execute("UPDATE quarantine SET received = 0", crate::db::params![]).unwrap();
        assert_eq!(app.store.quarantine_purge(30).unwrap(), 1);
        assert_eq!(app.store.quarantine_count(user.id).unwrap(), 0);
    }
}
