//! What a document was like before.
//!
//! Every change is in the log (`collab_ops`), so any version can be put
//! together from the last text that was kept (`collab_snapshots`) and the
//! changes since. The log can't have them all for ever: whoever may change a
//! document, also a guest with a link, could fill the disk. When it is full,
//! [`Store::cut_log`] takes out the older half. What it had becomes texts,
//! one for each [`Change`]. Of these the ones go that are close to others in
//! time when there are too many, so they always reach back to the beginning,
//! and somebody who changes much in a short time only pushes out their own.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;

use super::ot::{Parts, TextOp, from_u16, to_u16};
use crate::db::{OptionalExtension, params};
use crate::store::{Store, sql_list};

/// What one person changes within this time belongs together (seconds).
const TOGETHER: i64 = 600;

/// How many texts a document has from before its log…
const MOST_TEXTS: usize = if cfg!(test) { 40 } else { 200 };

/// …and about how much room they may take, in bytes.
const TEXTS_ROOM: i64 = if cfg!(test) { 30_000 } else { 64 << 20 };

/// Texts are of the same value up to this size, larger ones of less.
const SMALL: i64 = if cfg!(test) { 100 } else { 64 << 10 };

/// An entry of a document's history: what one person changed in ten minutes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    /// The last of these changes. The version is the text after it.
    pub rev: i64,
    pub email: String,
    pub name: String,
    pub ts: i64,
    /// UTF-16 units.
    pub added: i64,
    pub removed: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Change {
    rev: i64,
    user_id: i64,
    ts: i64,
    added: i64,
    removed: i64,
}

/// Puts together what belongs together, in order of the revisions.
fn joined(changes: impl IntoIterator<Item = Change>) -> Vec<Change> {
    let mut by_time: HashMap<(i64, i64), Change> = HashMap::new();
    for c in changes {
        by_time
            .entry((c.ts / TOGETHER, c.user_id))
            .and_modify(|all| {
                let last = if c.rev > all.rev { c } else { *all };
                *all = Change { added: all.added + c.added, removed: all.removed + c.removed, ..last };
            })
            .or_insert(c);
    }
    let mut list: Vec<Change> = by_time.into_values().collect();
    list.sort_unstable_by_key(|c| c.rev);
    list
}

/// Which of the versions in `list`, each with the size of its text, stay: at
/// most `most`, with no more than `room` together. The first and the last do.
/// Of the others the one goes next whose neighbours are closest to each other
/// in time, a large one before a small one and a new one before an old one.
fn thin(list: &[(Change, i64)], most: usize, room: i64) -> Vec<Change> {
    let n = list.len();
    let (mut left, mut size) = (n, list.iter().map(|l| l.1).sum::<i64>());
    let mut before: Vec<usize> = (0..n).map(|i| i.saturating_sub(1)).collect();
    let mut after: Vec<usize> = (0..n).map(|i| i + 1).collect();
    let worth = |i: usize, before: &[usize], after: &[usize]| {
        let gap = (list[after[i]].0.ts - list[before[i]].0.ts).max(0) as u128;
        (gap << 40) / (list[i].1.max(0) + SMALL) as u128
    };
    let inner = 1..n.saturating_sub(1);
    let mut next: BinaryHeap<_> = inner.clone().map(|i| Reverse((worth(i, &before, &after), Reverse(i)))).collect();
    let mut gone = vec![false; n];
    while left > most || size > room {
        let Some(Reverse((w, Reverse(i)))) = next.pop() else { break };
        // It may have got more room around it since.
        if gone[i] || w != worth(i, &before, &after) {
            continue;
        }
        gone[i] = true;
        left -= 1;
        size -= list[i].1;
        let (b, a) = (before[i], after[i]);
        (after[b], before[a]) = (a, b);
        for near in [b, a] {
            if inner.contains(&near) {
                next.push(Reverse((worth(near, &before, &after), Reverse(near))));
            }
        }
    }
    list.iter().zip(gone).filter(|(_, gone)| !gone).map(|(l, _)| l.0).collect()
}

impl Store {
    /// The versions of a document, the newest first: half of `most` as they
    /// are, and of those before some from all of the time since the
    /// beginning.
    pub fn doc_history(&self, doc_id: i64, most: usize) -> Result<Vec<Entry>> {
        let log = self.changes_in_log(doc_id, i64::MAX)?;
        let start: i64 = self.db_read().query_row("SELECT COALESCE(MIN(revision), 0) FROM collab_ops WHERE doc_id = ?1", [doc_id], |r| r.get(0))?;
        // Those of releases up to 1.1.101 don't say when they were made.
        let texts = self.db_read().query_all(
            "SELECT revision, user_id, ts, added, removed FROM collab_snapshots WHERE doc_id = ?1 AND revision < ?2 AND ts > 0",
            params![doc_id, start],
            |r| Ok(Change { rev: r.get(0)?, user_id: r.get(1)?, ts: r.get(2)?, added: r.get(3)?, removed: r.get(4)? }),
        )?;
        let all = joined(texts.into_iter().chain(log));
        let (older, newest) = all.split_at(if all.len() > most { all.len() - most / 2 } else { 0 });
        let older = thin(&older.iter().map(|c| (*c, 0)).collect::<Vec<_>>(), most - most / 2, 0);
        let list: Vec<Change> = older.into_iter().chain(newest.iter().copied()).collect();

        let mut people: Vec<i64> = list.iter().map(|c| c.user_id).collect();
        people.sort_unstable();
        people.dedup();
        let people: HashMap<i64, (String, String)> = self
            .db_read()
            .query_all(&format!("SELECT id, email, name FROM users WHERE id IN ({})", sql_list(&people)), params![], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .into_iter()
            .collect();
        let entry = |c: &Change| {
            let (email, name) = people.get(&c.user_id).cloned().unwrap_or_else(|| ("?".into(), String::new()));
            Entry { rev: c.rev, email, name, ts: c.ts, added: c.added, removed: c.removed }
        };
        Ok(list.iter().rev().map(entry).collect())
    }

    /// What is in the log up to a revision.
    fn changes_in_log(&self, doc_id: i64, to: i64) -> Result<Vec<Change>> {
        // Changes from releases up to 1.1.101 don't say how much they added
        // and removed, only how long the text was before.
        let sql = format!(
            "SELECT MAX(revision), user_id, MAX(ts), CAST(SUM(plus) AS BIGINT), CAST(SUM(minus) AS BIGINT) FROM ( \
               SELECT revision, user_id, ts, \
                 CASE WHEN added + removed > 0 THEN added WHEN next_len > base_len THEN next_len - base_len ELSE 0 END AS plus, \
                 CASE WHEN added + removed > 0 THEN removed WHEN next_len < base_len THEN base_len - next_len ELSE 0 END AS minus \
               FROM (SELECT revision, user_id, ts, added, removed, base_len, COALESCE(LEAD(base_len) OVER (ORDER BY revision), base_len) AS next_len \
                     FROM collab_ops WHERE doc_id = ?1 AND revision <= ?2) AS o) AS c \
             GROUP BY ts / {TOGETHER}, user_id ORDER BY 1"
        );
        self.db_read().query_all(&sql, params![doc_id, to], |r| Ok(Change { rev: r.get(0)?, user_id: r.get(1)?, ts: r.get(2)?, added: r.get(3)?, removed: r.get(4)? }))
    }

    /// The text of a document as it was at `revision`.
    pub fn doc_content_at(&self, doc_id: i64, revision: i64) -> Result<String> {
        let revision = revision.min(self.doc_revision(doc_id)?.unwrap_or(0));
        self.replay(doc_id, revision, revision, |_, _| Ok(()))
    }

    /// Makes the changes up to `to` again, from the last text on that was kept
    /// before or at `from`, and returns the text then. `each` gets every
    /// revision and the text it had.
    fn replay(&self, doc_id: i64, from: i64, to: i64, mut each: impl FnMut(i64, &Parts) -> Result<()>) -> Result<String> {
        let kept: Option<(i64, String)> = self
            .db_read()
            .query_row("SELECT revision, content FROM collab_snapshots WHERE doc_id = ?1 AND revision <= ?2 ORDER BY revision DESC LIMIT 1", params![doc_id, from], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let (first, text) = kept.unwrap_or_default();
        let mut at = first;
        let mut doc = Parts::new(&to_u16(&text));
        for change in self.doc_changes(doc_id, first, to - first)? {
            let (rev, op, base_len) = change?;
            // The first of a log that was cut doesn't follow on nothing.
            if rev != at + 1 || rev > to {
                bail!("this version is no longer kept");
            }
            at = rev;
            let op = TextOp::from_json(&serde_json::from_str(&op)?, base_len).map_err(|e| anyhow!(e))?;
            doc.apply(&op).map_err(|e| anyhow!(e))?;
            each(rev, &doc)?;
        }
        if at < to {
            bail!("this version is no longer kept");
        }
        Ok(from_u16(&doc.text()))
    }

    /// Takes out of a full log what was changed before the last text but one
    /// that was kept, and keeps texts of it. Not part of the change that
    /// filled it: going through the log takes a while, in which others write.
    pub(super) fn cut_log(&self, doc_id: i64) -> Result<()> {
        let mut texts: Vec<(Change, i64)> = self.db_read().query_all(
            "SELECT revision, user_id, ts, added, removed, octet_length(content) FROM collab_snapshots WHERE doc_id = ?1 ORDER BY revision",
            [doc_id],
            |r| Ok((Change { rev: r.get(0)?, user_id: r.get(1)?, ts: r.get(2)?, added: r.get(3)?, removed: r.get(4)? }, r.get(5)?)),
        )?;
        // The last one is of now.
        texts.pop();
        let Some(end) = texts.last().map(|t| t.0.rev) else { return Ok(()) };
        let first: Option<i64> = self.db_read().query_row("SELECT MIN(revision) FROM collab_ops WHERE doc_id = ?1 AND revision <= ?2", params![doc_id, end], |r| r.get(0))?;
        let Some(first) = first else { return Ok(()) };

        let mut stay = Vec::new();
        // A file that is open has versions of its own.
        if self.office_item_for_doc(doc_id)?.is_none() {
            stay = self.versions_to_keep(doc_id, &texts, first, end)?;
            let new: BTreeMap<i64, Change> = stay.iter().filter(|c| c.rev >= first && c.rev < end).map(|c| (c.rev, *c)).collect();
            if let Some(last) = new.keys().last() {
                let kept = self.replay(doc_id, first - 1, *last, |rev, doc| {
                    let Some(c) = new.get(&rev) else { return Ok(()) };
                    self.db().execute(
                        "INSERT INTO collab_snapshots (doc_id, revision, content, user_id, ts, added, removed) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (doc_id, revision) DO NOTHING",
                        params![doc_id, c.rev, from_u16(&doc.text()), c.user_id, c.ts, c.added, c.removed],
                    )?;
                    Ok(())
                });
                if let Err(e) = kept {
                    tracing::warn!(doc_id, "older versions of a document can't be put together: {e:#}");
                }
            }
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM collab_ops WHERE doc_id = ?1 AND revision <= ?2", params![doc_id, end])?;
        let revisions: Vec<i64> = stay.iter().map(|c| c.rev).chain([end]).collect();
        tx.execute(&format!("DELETE FROM collab_snapshots WHERE doc_id = ?1 AND revision < ?2 AND revision NOT IN ({})", sql_list(&revisions)), params![doc_id, end])?;
        if let Some(c) = stay.last() {
            tx.execute(
                "UPDATE collab_snapshots SET user_id = ?3, ts = ?4, added = ?5, removed = ?6 WHERE doc_id = ?1 AND revision = ?2",
                params![doc_id, c.rev, c.user_id, c.ts, c.added, c.removed],
            )?;
        }
        tx.commit()
    }

    /// Which versions stay when the log, which begins with `first`, is cut
    /// after `end`: of the `texts` there are, and of the changes that go.
    fn versions_to_keep(&self, doc_id: i64, texts: &[(Change, i64)], first: i64, end: i64) -> Result<Vec<Change>> {
        let mut sizes: HashMap<i64, i64> = texts.iter().map(|(c, size)| (c.rev, *size)).collect();
        let older = texts.iter().map(|t| t.0).filter(|c| c.rev < first && c.ts > 0);
        let all = joined(older.chain(self.changes_in_log(doc_id, end)?));
        // Before their sizes are looked up, only as many as there may be.
        let all = thin(&all.into_iter().map(|c| (c, 0)).collect::<Vec<_>>(), MOST_TEXTS, 0);
        let unknown: Vec<i64> = all.iter().map(|c| c.rev + 1).filter(|r| !sizes.contains_key(&(r - 1))).collect();
        if !unknown.is_empty() {
            // How long a text is says the change made to it.
            let sql = format!("SELECT revision - 1, base_len FROM collab_ops WHERE doc_id = ?1 AND revision IN ({})", sql_list(&unknown));
            sizes.extend(self.db_read().query_all(&sql, [doc_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?);
        }
        Ok(thin(&all.iter().map(|c| (*c, sizes.get(&c.rev).copied().unwrap_or(0))).collect::<Vec<_>>(), MOST_TEXTS, TEXTS_ROOM))
    }
}

#[cfg(test)]
mod tests;
