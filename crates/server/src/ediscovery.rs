//! eDiscovery: content search across mailboxes for admins.
//!
//! A search names words (all must occur in subject, sender, recipients or
//! the text), optionally a sender and a recipient (parts of addresses or
//! names), a period, "with attachments", the mailboxes (none = all) and
//! whether items kept by a litigation hold are searched too (by subject,
//! sender and folder). It answers with counts per mailbox and the newest
//! matches; the matches can be downloaded one by one (`.eml`), exported as
//! one mbox file (the `From ` line names the mailbox) and listed as CSV.
//! Every search, opened message and export is recorded in the audit log.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::db::{Val, params};
use crate::store::Store;

/// Most matches listed; exports go up to [`MAX_EXPORT`].
pub const MAX_LIST: i64 = 500;
pub const MAX_EXPORT: i64 = 50_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Query {
    pub words: String,
    pub from: String,
    pub to: String,
    /// Unix times, 0 = open.
    pub after: i64,
    pub before: i64,
    pub attachments: bool,
    /// Account ids; empty = all mailboxes.
    pub mailboxes: Vec<i64>,
    pub held: bool,
}

impl Query {
    pub fn is_empty(&self) -> bool {
        self.words.trim().is_empty() && self.from.trim().is_empty() && self.to.trim().is_empty() && self.after == 0 && self.before == 0 && !self.attachments
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    /// `m<item id>` for mail in a mailbox, `h<id>` for a held item.
    pub id: String,
    pub mailbox: String,
    pub folder: String,
    pub subject: String,
    pub sender: String,
    pub received: i64,
    pub size: i64,
    pub attachments: bool,
    pub held: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Count {
    pub mailbox: String,
    pub items: i64,
    pub bytes: i64,
    /// Items kept by a litigation hold.
    pub held: bool,
}

fn like(s: &str) -> String {
    format!("%{}%", s.trim().replace(['%', '_'], ""))
}

fn words(q: &str) -> Vec<String> {
    q.split_whitespace().map(like).filter(|w| w.len() > 3).collect()
}

/// The WHERE part for mail items and its values (after the given ones).
fn mail_where(q: &Query, values: &mut Vec<Val>) -> String {
    let mut w = format!(
        "i.kind = 'mail' AND u.mailbox <> 0 AND f.deleted = 0 AND i.folder_id NOT IN ({})",
        crate::store::MIRROR_FOLDERS
    );
    let arg = |values: &mut Vec<Val>, v: Val| {
        values.push(v);
        format!("?{}", values.len())
    };
    for word in words(&q.words) {
        let p = arg(values, word.into());
        w.push_str(&format!(" AND (i.subject LIKE {p} OR COALESCE(i.sender, '') LIKE {p} OR i.recipients LIKE {p} OR COALESCE(i.body_text, '') LIKE {p})"));
    }
    if !q.from.trim().is_empty() {
        let p = arg(values, like(&q.from).into());
        w.push_str(&format!(" AND COALESCE(i.sender, '') LIKE {p}"));
    }
    if !q.to.trim().is_empty() {
        let p = arg(values, like(&q.to).into());
        w.push_str(&format!(" AND i.recipients LIKE {p}"));
    }
    if q.after > 0 {
        let p = arg(values, q.after.into());
        w.push_str(&format!(" AND i.received >= {p}"));
    }
    if q.before > 0 {
        let p = arg(values, q.before.into());
        w.push_str(&format!(" AND i.received < {p}"));
    }
    if q.attachments {
        w.push_str(" AND i.has_attachments <> 0");
    }
    if !q.mailboxes.is_empty() {
        w.push_str(&format!(" AND i.user_id IN ({})", q.mailboxes.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(",")));
    }
    w
}

fn held_where(q: &Query, values: &mut Vec<Val>) -> String {
    let mut w = String::from("h.kind = 'mail'");
    let arg = |values: &mut Vec<Val>, v: Val| {
        values.push(v);
        format!("?{}", values.len())
    };
    for word in words(&q.words) {
        let p = arg(values, word.into());
        w.push_str(&format!(" AND (h.subject LIKE {p} OR h.sender LIKE {p} OR h.folder LIKE {p})"));
    }
    if !q.from.trim().is_empty() {
        let p = arg(values, like(&q.from).into());
        w.push_str(&format!(" AND h.sender LIKE {p}"));
    }
    if q.after > 0 {
        let p = arg(values, q.after.into());
        w.push_str(&format!(" AND h.received >= {p}"));
    }
    if q.before > 0 {
        let p = arg(values, q.before.into());
        w.push_str(&format!(" AND h.received < {p}"));
    }
    // Recipients and attachments aren't known of held items: such a search leaves them out.
    if !q.to.trim().is_empty() || q.attachments {
        w.push_str(" AND 1 = 0");
    }
    if !q.mailboxes.is_empty() {
        w.push_str(&format!(" AND h.user_id IN ({})", q.mailboxes.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(",")));
    }
    w
}

fn sender_text(raw: &str) -> String {
    match serde_json::from_str::<crate::model::Person>(raw) {
        Ok(p) if p.name.is_empty() => p.email,
        Ok(p) => format!("{} <{}>", p.name, p.email),
        Err(_) => raw.to_string(),
    }
}

impl Store {
    /// Counts per mailbox and the newest `limit` matches.
    pub fn ediscovery(&self, q: &Query, limit: i64) -> Result<(Vec<Count>, Vec<Hit>)> {
        let db = self.db_read();
        let mut counts: Vec<Count> = Vec::new();
        let mut hits: Vec<Hit> = Vec::new();
        {
            let mut v = Vec::new();
            let w = mail_where(q, &mut v);
            let sql = format!(
                "SELECT u.email, COUNT(*), CAST(COALESCE(SUM(i.size), 0) AS BIGINT) FROM items i JOIN users u ON u.id = i.user_id JOIN folders f ON f.id = i.folder_id WHERE {w} GROUP BY u.email ORDER BY 2 DESC"
            );
            counts.extend(db.query_all(&sql, v.clone(), |r| Ok(Count { mailbox: r.get(0)?, items: r.get(1)?, bytes: r.get(2)?, held: false }))?);
            v.push(limit.into());
            let sql = format!(
                "SELECT i.id, u.email, f.name, i.subject, COALESCE(i.sender, ''), i.received, i.size, i.has_attachments FROM items i JOIN users u ON u.id = i.user_id JOIN folders f ON f.id = i.folder_id WHERE {w} ORDER BY i.received DESC, i.id DESC LIMIT ?{}",
                v.len()
            );
            hits.extend(db.query_all(&sql, v, |r| {
                let id: i64 = r.get(0)?;
                let sender: String = r.get(4)?;
                let att: i64 = r.get(7)?;
                Ok(Hit { id: format!("m{id}"), mailbox: r.get(1)?, folder: r.get(2)?, subject: r.get(3)?, sender: sender_text(&sender), received: r.get(5)?, size: r.get(6)?, attachments: att != 0, held: false })
            })?);
        }
        if q.held {
            let mut v = Vec::new();
            let w = held_where(q, &mut v);
            let sql = format!("SELECT u.email, COUNT(*), CAST(COALESCE(SUM(h.size), 0) AS BIGINT) FROM held_items h JOIN users u ON u.id = h.user_id WHERE {w} GROUP BY u.email");
            for c in db.query_all(&sql, v.clone(), |r| Ok(Count { mailbox: r.get(0)?, items: r.get(1)?, bytes: r.get(2)?, held: true }))? {
                counts.push(c);
            }
            v.push(limit.into());
            let sql = format!(
                "SELECT h.id, u.email, h.folder, h.subject, h.sender, h.received, h.size FROM held_items h JOIN users u ON u.id = h.user_id WHERE {w} ORDER BY h.received DESC, h.id DESC LIMIT ?{}",
                v.len()
            );
            hits.extend(db.query_all(&sql, v, |r| {
                let id: i64 = r.get(0)?;
                let sender: String = r.get(4)?;
                Ok(Hit { id: format!("h{id}"), mailbox: r.get(1)?, folder: r.get(2)?, subject: r.get(3)?, sender: sender_text(&sender), received: r.get(5)?, size: r.get(6)?, attachments: false, held: true })
            })?);
            hits.sort_by_key(|h| std::cmp::Reverse(h.received));
            hits.truncate(limit.max(0) as usize);
        }
        Ok((counts, hits))
    }

    /// The message of a match (`m<id>` or `h<id>`) with its mailbox.
    pub fn ediscovery_message(&self, id: &str) -> Result<Option<(String, i64, Vec<u8>)>> {
        let db = self.db_read();
        if let Some(n) = id.strip_prefix('m').and_then(|n| n.parse::<i64>().ok()) {
            return db.query_opt("SELECT u.email, i.received, i.mime FROM items i JOIN users u ON u.id = i.user_id WHERE i.id = ?1 AND i.kind = 'mail'", params![n], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default()))
            });
        }
        if let Some(n) = id.strip_prefix('h').and_then(|n| n.parse::<i64>().ok()) {
            return db.query_opt("SELECT u.email, h.received, h.mime FROM held_items h JOIN users u ON u.id = h.user_id WHERE h.id = ?1 AND h.kind = 'mail'", params![n], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default()))
            });
        }
        Ok(None)
    }
}

/// The matches as one mbox file; each message's `From ` line names its mailbox.
pub fn export_mbox(store: &Store, hits: &[Hit]) -> Vec<u8> {
    let mut out = Vec::new();
    for h in hits {
        let Ok(Some((mailbox, received, raw))) = store.ediscovery_message(&h.id) else { continue };
        let one = crate::compliance::mbox(std::iter::once((received, raw)));
        // `From MAILER-DAEMON …` → `From <mailbox> …`.
        let one = String::from_utf8_lossy(&one[..one.len().min(40)]).find("MAILER-DAEMON").map_or(one.clone(), |p| [&one[..p], mailbox.as_bytes(), &one[p + "MAILER-DAEMON".len()..]].concat());
        out.extend(one);
    }
    out
}

/// The matches as CSV (UTF-8, times in UTC).
pub fn to_csv(hits: &[Hit]) -> String {
    let cell = |s: &str| {
        let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
        format!("\"{}\"", s.replace('"', "\"\""))
    };
    let mut out = String::from("mailbox,folder,received,from,subject,size,attachments,held\r\n");
    for h in hits {
        let t = chrono::DateTime::from_timestamp(h.received, 0).map(|d| d.to_rfc3339()).unwrap_or_default();
        out.push_str(&format!("{},{},{},{},{},{},{},{}\r\n", cell(&h.mailbox), cell(&h.folder), cell(&t), cell(&h.sender), cell(&h.subject), h.size, h.attachments, h.held));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NewMail;

    #[test]
    fn search_across_mailboxes() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let a = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let b = s.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let put = |u: i64, from: &str, to: &str, subject: &str, body: &str, t: i64| {
            let inbox = s.folder_by_role(u, "inbox").unwrap().unwrap();
            let raw = format!("From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nContent-Type: text/plain\r\n\r\n{body}\r\n");
            s.insert_mail(NewMail { user_id: u, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: t, writer: "t" }).unwrap()
        };
        put(a.id, "lieferant@extern.de", "anna@example.com", "Angebot Projekt Nordlicht", "Preis 12.000 Euro", 1000);
        put(b.id, "anna@example.com", "ben@example.com", "Re: Nordlicht", "Der Preis passt.", 2000);
        let other = put(b.id, "news@example.org", "ben@example.com", "Newsletter", "Nichts", 3000);
        let q = |words: &str| Query { words: words.into(), ..Default::default() };
        let (counts, hits) = s.ediscovery(&q("nordlicht preis"), 100).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(counts.len(), 2);
        assert_eq!(hits[0].mailbox, "ben@example.com");
        // Sender, recipient, period, mailbox.
        assert_eq!(s.ediscovery(&Query { from: "extern.de".into(), ..Default::default() }, 100).unwrap().1.len(), 1);
        assert_eq!(s.ediscovery(&Query { to: "ben@".into(), after: 1500, ..Default::default() }, 100).unwrap().1.len(), 2);
        assert_eq!(s.ediscovery(&Query { words: "nordlicht".into(), mailboxes: vec![a.id], ..Default::default() }, 100).unwrap().1.len(), 1);
        // Held items are found when asked for.
        s.set_hold(b.id, Some("Fall"), "admin").unwrap();
        s.delete_item(other, "t").unwrap();
        assert!(s.ediscovery(&q("newsletter"), 100).unwrap().1.is_empty());
        let (_, hits) = s.ediscovery(&Query { words: "newsletter".into(), held: true, ..Default::default() }, 100).unwrap();
        assert!(hits.len() == 1 && hits[0].held);
        // Export: the mailbox in each From line, the message whole.
        let (_, hits) = s.ediscovery(&Query { words: "nordlicht".into(), held: true, ..Default::default() }, 100).unwrap();
        let mb = String::from_utf8(export_mbox(&s, &hits)).unwrap();
        assert!(mb.starts_with("From ben@example.com ") && mb.contains("\nFrom anna@example.com ") && mb.contains("Preis 12.000 Euro"));
        assert!(to_csv(&hits).lines().nth(1).unwrap().starts_with("\"ben@example.com\",\"Inbox\""));
    }
}
