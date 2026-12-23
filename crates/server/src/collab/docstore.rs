//! Storage and server-side reconciliation for collaborative documents.

use anyhow::{bail, Result};
use serde_json::Value;

use crate::db::{params, OptionalExtension, Tx};

use super::ot::{to_u16, Parts, TextOp};
use crate::store::{now, sql_list, Portions, Store};

/// Upper bound on a document's size, in UTF-16 units, to bound memory.
const MAX_DOC_LEN: u32 = 2_000_000;

/// How far behind a change may be: the changes others made meanwhile are
/// gone through one by one, and nobody else can write until that is done.
/// An open editor hears of every change at once and is a handful behind.
const MOST_BEHIND: i64 = 500;

/// The work that may be (the texts of all those changes, and this one's for
/// each of them).
const MOST_WORK: usize = if cfg!(test) { 20_000 } else { 50 << 20 };

/// Parts one change may have. Those of the editors have a few.
const MOST_PARTS: usize = 10_000;

/// How much of a document's log of changes is kept at least, in bytes. It is
/// cut when there is twice as much: otherwise whoever may change a document,
/// also a guest with a link, could fill the disk with changes.
const LOG_KEPT: i64 = if cfg!(test) { 10_000 } else { 32 << 20 };

/// Comments on one document, replies included.
const MOST_COMMENTS: i64 = 5_000;

/// One revision in a document's history: (revision, editor email, editor name,
/// timestamp, units added, units removed).
pub type HistoryEntry = (i64, String, String, i64, i64, i64);

/// Count the UTF-16 units inserted and deleted by a stored operation.
fn op_deltas(op_json: &str) -> (i64, i64) {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(op_json) else { return (0, 0) };
    let mut added = 0i64;
    let mut removed = 0i64;
    for it in items {
        if let Some(n) = it.as_i64() {
            if n < 0 {
                removed += -n;
            }
        } else if let Some(s) = it.as_str() {
            added += s.encode_utf16().count() as i64;
        }
    }
    (added, removed)
}

/// Metadata about a collaborative document (no content).
#[derive(Debug, Clone)]
pub struct DocMeta {
    pub id: i64,
    pub owner_id: i64,
    pub name: String,
    pub revision: i64,
    pub updated: i64,
    pub can_write: bool,
    pub owned: bool,
}

/// Full document state.
#[derive(Debug, Clone)]
pub struct Doc {
    pub id: i64,
    pub owner_id: i64,
    pub name: String,
    pub content: String,
    pub revision: i64,
}

/// A comment on a document. A thread has an anchor (`start..end`, UTF-16
/// offsets kept up to date as the text changes) and the text it quotes;
/// replies point at their thread through `parent_id`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Comment {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub user_id: i64,
    pub author: String,
    pub email: String,
    pub start: i64,
    pub end: i64,
    pub quote: String,
    pub body: String,
    pub created: i64,
    pub resolved: bool,
}

/// A user's access to a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub read: bool,
    pub write: bool,
}

impl Store {
    pub fn create_doc(&self, owner_id: i64, name: &str) -> Result<i64> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let id = new_doc(&tx, owner_id, name)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn doc(&self, id: i64) -> Result<Option<Doc>> {
        self
            .db_read()
            .query_row(
                "SELECT id, owner_id, name, content, revision FROM collab_docs WHERE id = ?1",
                [id],
                |r| {
                    Ok(Doc {
                        id: r.get(0)?,
                        owner_id: r.get(1)?,
                        name: r.get(2)?,
                        content: r.get(3)?,
                        revision: r.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// The number of the last change.
    pub fn doc_revision(&self, id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT revision FROM collab_docs WHERE id = ?1", [id], |r| r.get(0)).optional()
    }

    /// Documents the user owns or that are shared with them, most recent first.
    pub fn docs_for(&self, user_id: i64) -> Result<Vec<DocMeta>> {
        let db = self.db_read();
        let stmt = db.prepare(
            "SELECT d.id, d.owner_id, d.name, d.revision, d.updated,
                    CASE WHEN d.owner_id = ?1 THEN 1 ELSE COALESCE(s.can_write, 0) END AS can_write,
                    CASE WHEN d.owner_id = ?1 THEN 1 ELSE 0 END AS owned
             FROM collab_docs d
             LEFT JOIN collab_shares s ON s.doc_id = d.id AND s.user_id = ?1
             WHERE d.owner_id = ?1 OR s.user_id = ?1
             ORDER BY d.updated DESC",
        )?;
        let rows = stmt
            .query_map([user_id], |r| {
                Ok(DocMeta {
                    id: r.get(0)?,
                    owner_id: r.get(1)?,
                    name: r.get(2)?,
                    revision: r.get(3)?,
                    updated: r.get(4)?,
                    can_write: r.get::<_, i64>(5)? != 0,
                    owned: r.get::<_, i64>(6)? != 0,
                })
            })?
;
        Ok(rows)
    }

    /// What access `user_id` has to document `doc_id`.
    pub fn doc_access(&self, user_id: i64, doc_id: i64) -> Result<Option<Access>> {
        // A page of a shared notebook: only the role in the notebook counts.
        if let Some(nb) = self.notebook_for_doc(doc_id)? {
            let Some(nb) = self.notebook(nb)? else { return Ok(None) };
            return Ok(self.notebook_role(user_id, &nb)?.map(|r| Access { read: true, write: r.can_write() }));
        }
        // A file opened in the browser: the role on the file counts, and only
        // whoever may change the file (and hasn't been locked out) writes.
        if let Some(item) = self.office_item_for_doc(doc_id)? {
            let Some(it) = self.drive_item(item)?.filter(|_| !self.is_trashed(item).unwrap_or(true)) else { return Ok(None) };
            let Some(role) = self.item_role(user_id, it.drive_id, Some(item))? else { return Ok(None) };
            // What is written in it now isn't approved either.
            if self.hidden_until_approved(&it, role)? {
                return Ok(None);
            }
            let write = role.can_write() && !self.locked_for(item, Some(user_id))?;
            return Ok(Some(Access { read: true, write }));
        }
        let db = self.db_read();
        let owner: Option<i64> = db.query_row("SELECT owner_id FROM collab_docs WHERE id = ?1", [doc_id], |r| r.get(0)).optional()?;
        let Some(owner) = owner else { return Ok(None) };
        let share: Option<i64> = db
            .query_row("SELECT can_write FROM collab_shares WHERE doc_id = ?1 AND user_id = ?2", params![doc_id, user_id], |r| r.get(0))
            .optional()?;
        drop(db);
        // A document stored in a drive is accessible like any item there: by the
        // drive's members, or a restricted folder's access list. A viewer may
        // read, an editor or owner may write. Having made it doesn't count:
        // whoever leaves a library leaves their documents there.
        let here = match self.drive_item_for_doc(doc_id)? {
            Some(item) => self.item_role(user_id, item.drive_id, Some(item.id))?.map(|r| r.can_write()),
            None => (owner == user_id).then_some(true),
        };
        Ok(here.max(share.map(|w| w != 0)).map(|write| Access { read: true, write }))
    }

    pub fn rename_doc(&self, doc_id: i64, name: &str) -> Result<()> {
        self.db().execute("UPDATE collab_docs SET name = ?1, updated = ?2 WHERE id = ?3", params![name.trim(), now(), doc_id])?;
        Ok(())
    }

    pub fn delete_doc(&self, doc_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM collab_docs WHERE id = ?1", [doc_id])?;
        Ok(())
    }

    pub fn share_doc(&self, doc_id: i64, user_id: i64, can_write: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO collab_shares (doc_id, user_id, can_write) VALUES (?1, ?2, ?3)
             ON CONFLICT(doc_id, user_id) DO UPDATE SET can_write = excluded.can_write",
            params![doc_id, user_id, can_write as i64],
        )?;
        Ok(())
    }

    pub fn unshare_doc(&self, doc_id: i64, user_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM collab_shares WHERE doc_id = ?1 AND user_id = ?2", params![doc_id, user_id])?;
        Ok(())
    }

    /// Users a document is shared with: (user_id, email, name, can_write).
    /// Documents shared directly with a user (not ones they own), newest first.
    /// Returns, per document, its id, name, the drive item wrapping it, the
    /// owner's display name and the last-updated time.
    pub fn docs_shared_with(&self, user_id: i64) -> Result<Vec<crate::cloud::SharedDoc>> {
        let db = self.db_read();
        let stmt = db.prepare(
            "SELECT d.id, d.name, i.id, COALESCE(NULLIF(u.name, ''), u.email), d.updated \
             FROM collab_shares s \
             JOIN collab_docs d ON d.id = s.doc_id \
             JOIN users u ON u.id = d.owner_id \
             JOIN drive_items i ON i.doc_id = d.id AND i.trashed = 0 \
             WHERE s.user_id = ?1 AND d.owner_id <> ?1 \
             ORDER BY d.updated DESC, d.id DESC",
        )?;
        stmt.query_map([user_id], |r| {
            Ok(crate::cloud::SharedDoc { doc_id: r.get(0)?, name: r.get(1)?, item_id: r.get(2)?, owner: r.get(3)?, updated: r.get(4)? })
        })
    }

    pub fn doc_shares(&self, doc_id: i64) -> Result<Vec<(i64, String, String, bool)>> {
        let db = self.db_read();
        let stmt = db.prepare(
            "SELECT u.id, u.email, u.name, s.can_write FROM collab_shares s JOIN users u ON u.id = s.user_id WHERE s.doc_id = ?1 ORDER BY u.email",
        )?;
        let rows = stmt
            .query_map([doc_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)))?
;
        Ok(rows)
    }

    // ---------------------------------------------------------------- comments

    /// Add a comment to a document: a new thread anchored at `start..end` (UTF-16
    /// offsets) with the text it was made on, or a reply to `parent`.
    pub fn add_comment(&self, doc_id: i64, user_id: i64, parent: Option<i64>, start: u32, end: u32, body: &str) -> Result<i64> {
        let body = body.trim();
        if body.is_empty() {
            bail!("empty comment");
        }
        if body.chars().count() > 10_000 {
            bail!("comment too long");
        }
        let db = self.db();
        // Everyone who has the document open gets them all, again after each
        // change of one.
        let count: i64 = db.query_row("SELECT COUNT(*) FROM collab_comments WHERE doc_id = ?1", [doc_id], |r| r.get(0))?;
        if count >= MOST_COMMENTS {
            bail!("This document has too many comments.");
        }
        if let Some(p) = parent {
            let ok: Option<i64> = db.query_row("SELECT 1 FROM collab_comments WHERE id = ?1 AND doc_id = ?2 AND parent_id IS NULL", params![p, doc_id], |r| r.get(0)).optional()?;
            if ok.is_none() {
                bail!("no such comment");
            }
            return db.query_row(
                "INSERT INTO collab_comments (doc_id, parent_id, user_id, body, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
                params![doc_id, p, user_id, body, now()],
                |r| r.get(0),
            );
        }
        let content: String = db.query_row("SELECT content FROM collab_docs WHERE id = ?1", [doc_id], |r| r.get(0))?;
        let text = to_u16(&content);
        let (start, end) = (start.min(text.len() as u32), end.min(text.len() as u32));
        if end < start {
            bail!("invalid range");
        }
        let quote: String = super::ot::from_u16(&text[start as usize..end as usize]).chars().take(500).collect();
        db.query_row(
            "INSERT INTO collab_comments (doc_id, user_id, start_pos, end_pos, quote, body, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![doc_id, user_id, start as i64, end as i64, quote, body, now()],
            |r| r.get(0),
        )
    }

    /// A document's comments, threads first and replies after, oldest first.
    pub fn doc_comments(&self, doc_id: i64) -> Result<Vec<Comment>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT c.id, c.parent_id, c.user_id, COALESCE(NULLIF(u.name, ''), u.email), u.email, c.start_pos, c.end_pos, c.quote, c.body, c.created, c.resolved \
             FROM collab_comments c JOIN users u ON u.id = c.user_id WHERE c.doc_id = ?1 ORDER BY c.created, c.id",
        )?;
        st.query_map([doc_id], |r| {
            Ok(Comment {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                user_id: r.get(2)?,
                author: r.get(3)?,
                email: r.get(4)?,
                start: r.get(5)?,
                end: r.get(6)?,
                quote: r.get(7)?,
                body: r.get(8)?,
                created: r.get(9)?,
                resolved: r.get::<_, i64>(10)? != 0,
            })
        })
    }

    /// One comment, by id, within a document.
    pub fn doc_comment(&self, doc_id: i64, id: i64) -> Result<Option<Comment>> {
        Ok(self.doc_comments(doc_id)?.into_iter().find(|c| c.id == id))
    }

    pub fn set_comment_resolved(&self, id: i64, resolved: bool) -> Result<()> {
        self.db().execute("UPDATE collab_comments SET resolved = ?1 WHERE id = ?2", params![resolved as i64, id])?;
        Ok(())
    }

    /// Delete a comment; deleting a thread deletes its replies.
    pub fn delete_comment(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM collab_comments WHERE id = ?1 OR parent_id = ?1", [id])?;
        Ok(())
    }

    // ------------------------------------------------------------ share links

    /// Create a shareable link for a document and return its token. The link
    /// grants view or edit access to anyone who holds it, signed in or not,
    /// until `expires` (`None`: until it is revoked).
    pub fn create_link(&self, doc_id: i64, can_write: bool, expires: Option<i64>) -> Result<String> {
        let mut bytes = [0u8; 24];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        self.db().execute(
            "INSERT INTO collab_links (token, doc_id, can_write, created, expires) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![&token, doc_id, can_write as i64, now(), expires],
        )?;
        Ok(token)
    }

    /// Resolve a link token to (doc_id, can_write), if it exists and hasn't
    /// expired. Whether it opens now is for `collab::server::opened_by_link`.
    pub fn link(&self, token: &str) -> Result<Option<(i64, bool)>> {
        self.db_read()
            .query_row("SELECT doc_id, can_write FROM collab_links WHERE token = ?1 AND (expires IS NULL OR expires > ?2)", params![token, now()], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0)))
            .optional()
    }

    /// The document of a link, expired or not (for managing the link).
    pub fn link_doc(&self, token: &str) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT doc_id FROM collab_links WHERE token = ?1", [token], |r| r.get(0)).optional()
    }

    /// A document's links: (token, can_write, expires).
    pub fn doc_links(&self, doc_id: i64) -> Result<Vec<(String, bool, Option<i64>)>> {
        let db = self.db_read();
        let stmt = db.prepare("SELECT token, can_write, expires FROM collab_links WHERE doc_id = ?1 ORDER BY created")?;
        stmt.query_map([doc_id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)))
    }

    pub fn set_link_write(&self, token: &str, can_write: bool) -> Result<()> {
        self.db().execute("UPDATE collab_links SET can_write = ?1 WHERE token = ?2", params![can_write as i64, token])?;
        Ok(())
    }

    pub fn revoke_link(&self, token: &str) -> Result<()> {
        self.db().execute("DELETE FROM collab_links WHERE token = ?1", [token])?;
        Ok(())
    }

    /// Revision history, newest first: (revision, editor email, editor name,
    /// timestamp, units added, units deleted).
    pub fn doc_history(&self, doc_id: i64, limit: i64) -> Result<Vec<HistoryEntry>> {
        let limit = limit.clamp(1, 1000) as usize;
        let mut list: Vec<HistoryEntry> = Vec::new();
        let mut before = i64::MAX;
        // A few at a time: a change can hold a megabyte of text.
        while list.len() < limit {
            let page: Vec<(i64, String, String, i64, String)> = self.db_read().query_all(
                "SELECT o.revision, COALESCE(u.email, '?'), COALESCE(u.name, ''), o.ts, o.op
                 FROM collab_ops o LEFT JOIN users u ON u.id = o.user_id
                 WHERE o.doc_id = ?1 AND o.revision < ?2 ORDER BY o.revision DESC LIMIT ?3",
                params![doc_id, before, (limit - list.len()).min(20) as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            let Some(last) = page.last() else { break };
            before = last.0;
            list.extend(page.into_iter().map(|(rev, email, name, ts, op)| {
                let (added, removed) = op_deltas(&op);
                (rev, email, name, ts, added, removed)
            }));
        }
        Ok(list)
    }

    /// The changes after revision `after`, the first `most` of them in order:
    /// the revision, the operation and the length of the text it was made for.
    fn doc_changes(&self, doc_id: i64, after: i64, most: i64) -> Result<Portions<'_, (i64, String, u32)>> {
        let rows = self.db_read().query_all(
            "SELECT revision, octet_length(op) FROM collab_ops WHERE doc_id = ?1 AND revision > ?2 ORDER BY revision LIMIT ?3",
            params![doc_id, after, most],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Portions::new(rows, move |revisions| {
            let sql = format!("SELECT revision, op, base_len FROM collab_ops WHERE doc_id = ?1 AND revision IN ({}) ORDER BY revision", sql_list(revisions));
            self.db_read().query_all(&sql, [doc_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        }))
    }

    /// Reconstruct the document content as it stood at `revision` by
    /// replaying the log of changes, from its beginning or from the last text
    /// that was kept for this.
    pub fn doc_content_at(&self, doc_id: i64, revision: i64) -> Result<String> {
        let revision = revision.min(self.doc_revision(doc_id)?.unwrap_or(0));
        let kept: Option<(i64, String)> = self
            .db_read()
            .query_row("SELECT revision, content FROM collab_snapshots WHERE doc_id = ?1 AND revision <= ?2 ORDER BY revision DESC LIMIT 1", params![doc_id, revision], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (mut at, text) = kept.unwrap_or_default();
        let first = at;
        let mut doc = Parts::new(&to_u16(&text));
        for change in self.doc_changes(doc_id, first, revision - first)? {
            let (rev, op, base_len) = change?;
            // The first of a log that was cut doesn't follow on nothing.
            if rev != at + 1 || rev > revision {
                bail!("this version is no longer kept");
            }
            at = rev;
            let op = TextOp::from_json(&serde_json::from_str(&op)?, base_len).map_err(|e| anyhow::anyhow!(e))?;
            doc.apply(&op).map_err(|e| anyhow::anyhow!(e))?;
        }
        if at < revision {
            bail!("this version is no longer kept");
        }
        Ok(super::ot::from_u16(&doc.into_text()))
    }

    /// Operations with revision greater than `since`, for client catch-up: at
    /// most the next thousand, or two megabytes.
    pub fn ops_since(&self, doc_id: i64, since: i64) -> Result<Vec<(i64, Value)>> {
        let mut list = Vec::new();
        let mut size = 0;
        for change in self.doc_changes(doc_id, since, 1000)? {
            let (rev, op, _) = change?;
            size += op.len();
            list.push((rev, serde_json::from_str(&op)?));
            if size > 2 << 20 {
                break;
            }
        }
        Ok(list)
    }

    /// Apply a client operation made against `base_rev`. The server transforms it
    /// over any operations committed since `base_rev`, applies it, bumps the
    /// revision and logs it. Returns `(new_revision, transformed_op)` to
    /// broadcast to the other participants. Runs under the store lock, so
    /// concurrent submissions are serialised and can't race.
    pub fn apply_op(&self, doc_id: i64, user_id: i64, base_rev: i64, op_json: &Value) -> Result<(i64, Value)> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let done = change_doc(&tx, doc_id, user_id, base_rev, op_json)?;
        tx.commit()?;
        Ok(done)
    }
}

/// Make an empty document as part of `tx`; returns its id.
pub(crate) fn new_doc(tx: &Tx, owner_id: i64, name: &str) -> Result<i64> {
    let name = name.trim();
    let name = if name.is_empty() { "Untitled" } else { name };
    tx.query_row(
        "INSERT INTO collab_docs (owner_id, name, content, revision, created, updated) VALUES (?1, ?2, '', 0, ?3, ?3) RETURNING id",
        params![owner_id, name, now()],
        |r| r.get(0),
    )
}

/// [`Store::apply_op`] as part of `tx`.
pub(crate) fn change_doc(tx: &Tx, doc_id: i64, user_id: i64, base_rev: i64, op_json: &Value) -> Result<(i64, Value)> {
    if op_json.as_array().is_some_and(|parts| parts.len() > MOST_PARTS) {
        bail!("the operation has too many parts");
    }
    let cur_rev: i64 = tx.query_row("SELECT revision FROM collab_docs WHERE id = ?1", [doc_id], |r| r.get(0))?;
    if base_rev > cur_rev || base_rev < 0 {
        bail!("base revision {base_rev} out of range (current {cur_rev})");
    }
    if cur_rev - base_rev > MOST_BEHIND {
        bail!("base revision {base_rev} too far behind (current {cur_rev})");
    }
    let (content, log): (String, i64) = tx.query_row("SELECT content, log_size FROM collab_docs WHERE id = ?1", [doc_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let doc_u16 = to_u16(&content);

    // The document length the client built its operation against.
    let base_len: u32 = if base_rev == cur_rev {
        doc_u16.len() as u32
    } else {
        // The first concurrent op records the length it applied to.
        tx.query_row(
            "SELECT base_len FROM collab_ops WHERE doc_id = ?1 AND revision = ?2",
            params![doc_id, base_rev + 1],
            |r| r.get(0),
        )?
    };

    let mut incoming = TextOp::from_json(op_json, base_len).map_err(|e| anyhow::anyhow!(e))?;

    // Transform the incoming op forward over each already-committed op.
    let (mut at, mut work) = (base_rev, 0);
    while at < cur_rev {
        let page: Vec<(i64, String, u32)> = tx.query_all(
            "SELECT revision, op, base_len FROM collab_ops WHERE doc_id = ?1 AND revision > ?2 ORDER BY revision LIMIT 20",
            params![doc_id, at],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let Some(last) = page.last() else { bail!("the changes since revision {base_rev} are missing") };
        at = last.0;
        for (_, op, server_base_len) in &page {
            work += op.len() + incoming.inserted();
            if work > MOST_WORK {
                bail!("base revision {base_rev} too far behind (current {cur_rev})");
            }
            let server_op = TextOp::from_json(&serde_json::from_str(op)?, *server_base_len).map_err(|e| anyhow::anyhow!(e))?;
            // incoming and server_op share the same base here.
            let (incoming_prime, _server_prime) = TextOp::transform(&incoming, &server_op).map_err(|e| anyhow::anyhow!(e))?;
            incoming = incoming_prime;
        }
    }

    // Now incoming applies to the current content.
    if incoming.base_len() != doc_u16.len() as u32 {
        bail!("reconciled operation does not fit the current document");
    }
    if incoming.target_len() > MAX_DOC_LEN {
        bail!("document would exceed the size limit");
    }
    let content = super::ot::from_u16(&incoming.apply(&doc_u16).map_err(|e| anyhow::anyhow!(e))?);
    let new_rev = cur_rev + 1;
    let transformed = incoming.to_json();
    let op = transformed.to_string();

    tx.execute(
        "INSERT INTO collab_ops (doc_id, revision, user_id, op, base_len, ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![doc_id, new_rev, user_id, &op, doc_u16.len() as u32, now()],
    )?;
    // Also a change of one letter takes a row.
    let mut log = log + op.len() as i64 + 100;
    if log > LOG_KEPT {
        // The text as it is now, for replays to start from. What was
        // changed before the one kept last time goes.
        tx.execute("INSERT INTO collab_snapshots (doc_id, revision, content) VALUES (?1, ?2, ?3)", params![doc_id, new_rev, &content])?;
        let before: Option<i64> =
            tx.query_row("SELECT revision FROM collab_snapshots WHERE doc_id = ?1 AND revision < ?2 ORDER BY revision DESC LIMIT 1", params![doc_id, new_rev], |r| r.get(0)).optional()?;
        if let Some(before) = before {
            tx.execute("DELETE FROM collab_ops WHERE doc_id = ?1 AND revision <= ?2", params![doc_id, before])?;
            tx.execute("DELETE FROM collab_snapshots WHERE doc_id = ?1 AND revision < ?2", params![doc_id, before])?;
        }
        log = 0;
    }
    tx.execute("UPDATE collab_docs SET content = ?1, revision = ?2, updated = ?3, log_size = ?4 WHERE id = ?5", params![content, new_rev, now(), log, doc_id])?;
    // Comment anchors move with the text: text typed at the start of a
    // commented range stays outside it, and so does text typed at its end.
    // Those behind a change all move by the same.
    let anchors: Vec<(i64, u32, u32)> = tx.query_all(
        "SELECT id, start_pos, end_pos FROM collab_comments WHERE doc_id = ?1 AND parent_id IS NULL",
        [doc_id],
        |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, i64>(2)? as u32)),
    )?;
    let mut moves: std::collections::BTreeMap<(i64, i64), Vec<String>> = Default::default();
    for (cid, start, end) in anchors {
        let s2 = incoming.transform_index(start, true);
        let e2 = incoming.transform_index(end, false).max(s2);
        if (s2, e2) != (start, end) {
            moves.entry((s2 as i64 - start as i64, e2 as i64 - end as i64)).or_default().push(cid.to_string());
        }
    }
    for ((by, end_by), ids) in moves {
        tx.execute(&format!("UPDATE collab_comments SET start_pos = start_pos + ?1, end_pos = end_pos + ?2 WHERE id IN ({})", ids.join(",")), params![by, end_by])?;
    }
    Ok((new_rev, transformed))
}
