//! The document archive (DMS): letters, invoices, contracts and other
//! papers filed with a correspondent, a document type, tags, a date and an
//! archive serial number, found again by their text.
//!
//! Each person has an archive of their own. They can share it whole with
//! others (to read, or to file in it too), or share single documents.
//! Labels (correspondents, types, tags) belong to an archive.
//!
//! New documents land in the inbox (the tags marked as inbox tags) and are
//! assigned as far as possible: by the label's rule (any or all of some
//! words, an exact phrase, a regular expression, a similar phrase) or, for
//! labels set to "auto", by what the archive has learned from the
//! documents filed by hand so far (see [`learn`]). Taking a document out of
//! the inbox says it is filed right; from then on it is learned from.
//!
//! Files are kept under `<data_dir>/dms/<owner>/<id>`, previews under
//! `<data_dir>/dms/thumbs/`. Deleted documents stay in the archive's
//! recycle bin for [`TRASH_DAYS`] days.

pub mod dates;
pub mod defaults;
pub mod extract;
pub mod learn;
pub mod paperless;
mod rules;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cloud::Role;
use crate::db::{OptionalExtension, Tx, Val, like_literal, params};
use crate::store::{Store, now, sql_list};

/// Days a deleted document stays in the recycle bin.
pub const TRASH_DAYS: i64 = 30;
/// Documents per archive, at most.
const MAX_DOCS: i64 = if cfg!(test) { 60 } else { 200_000 };
/// Characters kept of what a document says.
const MAX_CONTENT: usize = 1_000_000;
/// Labels per archive and kind, at most.
const MAX_LABELS: i64 = 2000;
/// Tags a document can have.
const MAX_TAGS: usize = 100;
/// Characters of the note on a document.
const MAX_NOTE: usize = 20_000;
/// Highest archive serial number (as in Paperless-ngx).
const MAX_ASN: i64 = 0xffff_ffff;
/// People an archive or document is shared with, at most.
pub const MAX_SHARES: i64 = 200;
/// Largest file filed.
pub const MAX_FILE: usize = 100 * 1024 * 1024;

pub const KINDS: &[&str] = &["correspondent", "type", "tag"];
/// How a label finds its documents (as in Paperless-ngx).
pub const ALGORITHMS: &[&str] = &["auto", "any", "all", "literal", "regex", "fuzzy", "none"];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Doc {
    pub id: i64,
    pub owner_id: i64,
    pub title: String,
    pub file_name: String,
    pub content_type: String,
    pub size: i64,
    pub sha256: String,
    /// The date of the document (YYYY-MM-DD), or empty.
    pub created: String,
    pub added: i64,
    pub modified: i64,
    pub added_by: i64,
    pub correspondent: i64,
    #[serde(rename = "type")]
    pub doc_type: i64,
    pub tags: Vec<i64>,
    pub asn: i64,
    pub note: String,
    /// `new` (text not read yet), `ocr` (waiting to be read with OCR), `ready`.
    pub state: String,
    /// What was assigned automatically: `{ correspondent, type, tags,
    /// how: { correspondent: "rule"|"learned", … }, score: {…} }`.
    pub auto: Value,
    pub source: String,
    pub deleted: i64,
    /// The same file is already in the archive, as this older document
    /// (not in the bin): this one is a duplicate. 0 when it isn't.
    pub dup_of: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub id: i64,
    pub owner_id: i64,
    pub kind: String,
    pub name: String,
    pub color: String,
    #[serde(rename = "match")]
    pub matching: String,
    pub algorithm: String,
    pub insensitive: bool,
    pub inbox: bool,
    pub docs: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Share {
    pub user_id: i64,
    pub email: String,
    pub name: String,
    pub role: &'static str,
}

/// An archive someone can open: their own, or one shared with them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Archive {
    pub owner_id: i64,
    pub owner_name: String,
    pub owner_email: String,
    pub role: &'static str,
    pub docs: i64,
    pub inbox: i64,
    /// Documents whose file is in the archive already (duplicates).
    pub dups: i64,
}

/// What a document list is filtered by.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub query: String,
    /// `Some(0)`: without one.
    pub correspondent: Option<i64>,
    pub doc_type: Option<i64>,
    /// All of these.
    pub tags: Vec<i64>,
    pub inbox: bool,
    /// Only duplicates.
    pub dups: bool,
    pub from: String,
    pub to: String,
    pub trash: bool,
    pub sort: String,
    pub asc: bool,
    pub offset: i64,
    pub limit: i64,
}

/// The changes to a document; `None` keeps the value.
#[derive(Debug, Clone, Default)]
pub struct Update {
    pub title: Option<String>,
    pub created: Option<String>,
    pub correspondent: Option<i64>,
    pub doc_type: Option<i64>,
    pub tags: Option<Vec<i64>>,
    pub asn: Option<i64>,
    pub note: Option<String>,
}

/// Where a document is.
pub struct Place {
    pub id: i64,
    /// Whose archive it is in.
    pub owner: i64,
    /// In its recycle bin.
    pub deleted: bool,
}

/// `d` is a duplicate: an older document of its archive, not in the bin,
/// has the same file.
const DUP: &str = "EXISTS (SELECT 1 FROM dms_docs o WHERE o.owner_id = d.owner_id AND o.sha256 = d.sha256 AND o.deleted = 0 AND o.id < d.id)";

/// `d` waits in the inbox.
const IN_INBOX: &str = "EXISTS (SELECT 1 FROM dms_doc_tags t JOIN dms_labels l ON l.id = t.tag_id WHERE t.doc_id = d.id AND l.inbox = 1)";

/// What [`doc_row`] reads; the last is the oldest document with the same file.
const DOC_COLS: &str = "d.id, d.owner_id, d.title, d.file_name, d.content_type, d.size, d.sha256, d.created, d.added, d.modified, d.added_by, d.correspondent_id, d.type_id, d.asn, d.note, d.state, d.auto, d.source, d.deleted,
    COALESCE((SELECT o.id FROM dms_docs o WHERE o.owner_id = d.owner_id AND o.sha256 = d.sha256 AND o.deleted = 0 AND o.id < d.id ORDER BY o.id LIMIT 1), 0)";

fn doc_row(r: &crate::db::Row) -> Result<Doc> {
    Ok(Doc {
        id: r.get(0)?,
        owner_id: r.get(1)?,
        title: r.get(2)?,
        file_name: r.get(3)?,
        content_type: r.get(4)?,
        size: r.get(5)?,
        sha256: r.get(6)?,
        created: r.get(7)?,
        added: r.get(8)?,
        modified: r.get(9)?,
        added_by: r.get(10)?,
        correspondent: r.get(11)?,
        doc_type: r.get(12)?,
        tags: Vec::new(),
        asn: r.get(13)?,
        note: r.get(14)?,
        state: r.get(15)?,
        auto: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or(Value::Null),
        source: r.get(17)?,
        deleted: r.get(18)?,
        dup_of: r.get(19)?,
    })
}

const LABEL_COLS: &str = "l.id, l.owner_id, l.kind, l.name, l.color, l.matching, l.algorithm, l.insensitive, l.inbox";

fn label_row(r: &crate::db::Row) -> Result<Label> {
    Ok(Label {
        id: r.get(0)?,
        owner_id: r.get(1)?,
        kind: r.get(2)?,
        name: r.get(3)?,
        color: r.get(4)?,
        matching: r.get(5)?,
        algorithm: r.get(6)?,
        insensitive: r.get::<_, i64>(7)? != 0,
        inbox: r.get::<_, i64>(8)? != 0,
        docs: 0,
    })
}

fn clean(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect()
}

/// A title from a file name: without the extension, with spaces for `_`.
pub fn title_from_name(name: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.len() <= 5 => s,
        _ => name,
    };
    let t = clean(&stem.replace('_', " "), 200);
    if t.is_empty() { "Document".into() } else { t }
}

/// Text for searching: title, file name, note and content, lower case.
fn search_text(title: &str, file_name: &str, note: &str, content: &str) -> String {
    crate::filetext::normalize(&format!("{title}\n{file_name}\n{note}\n{content}"))
}

/// Builds the placeholders of a statement with a varying number of values.
struct Args(Vec<Val>);
impl Args {
    fn add(&mut self, v: impl Into<Val>) -> String {
        self.0.push(v.into());
        format!("?{}", self.0.len())
    }
}

/// Gives a document these tags too, as far as its archive has them and the
/// document has room for them.
fn add_tags(tx: &Tx, doc: i64, tags: &[i64]) -> Result<()> {
    let mut has: HashSet<i64> = tx.query_all("SELECT tag_id FROM dms_doc_tags WHERE doc_id = ?1", [doc], |r| r.get(0))?.into_iter().collect();
    for t in tags {
        if has.len() < MAX_TAGS && !has.contains(t) {
            let there: Option<i64> = tx.query_opt("SELECT l.id FROM dms_labels l JOIN dms_docs d ON d.owner_id = l.owner_id WHERE l.id = ?1 AND l.kind = 'tag' AND d.id = ?2", params![*t, doc], |r| r.get(0))?;
            if there.is_some() {
                tx.execute("INSERT INTO dms_doc_tags (doc_id, tag_id) VALUES (?1, ?2)", params![doc, *t])?;
                has.insert(*t);
            }
        }
    }
    Ok(())
}

/// Compares what was assigned automatically with what the person kept: how
/// the assignment did goes into the archive's hit rate.
fn count_review(tx: &Tx, owner: i64, auto: &Value, correspondent: i64, doc_type: i64, tags: &[i64]) -> Result<()> {
    let (mut hits, mut misses) = (0i64, 0i64);
    let mut count = |ok: bool| if ok { hits += 1 } else { misses += 1 };
    if let Some(c) = auto.get("correspondent").and_then(Value::as_i64) {
        count(c == correspondent);
    }
    if let Some(c) = auto.get("type").and_then(Value::as_i64) {
        count(c == doc_type);
    }
    for t in auto.get("tags").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64) {
        count(tags.contains(&t));
    }
    if hits + misses > 0 {
        tx.execute(
            "INSERT INTO dms_models (owner_id, trained, docs, hash, model, hits, misses) VALUES (?1, 0, 0, '', '', ?2, ?3)
             ON CONFLICT (owner_id) DO UPDATE SET hits = dms_models.hits + ?2, misses = dms_models.misses + ?3",
            params![owner, hits, misses],
        )?;
    }
    Ok(())
}

impl Store {
    // ---------------------------------------------------------- documents

    pub fn dms_doc(&self, id: i64) -> Result<Option<Doc>> {
        Ok(self.dms_docs(&[id])?.pop())
    }

    /// These documents, in this order; those that aren't there are left out.
    pub fn dms_docs(&self, ids: &[i64]) -> Result<Vec<Doc>> {
        let mut found: HashMap<i64, Doc> = HashMap::new();
        for some in ids.chunks(500) {
            let (db, list) = (self.db_read(), sql_list(some));
            let docs = db.query_all(&format!("SELECT {DOC_COLS} FROM dms_docs d WHERE d.id IN ({list})"), params![], doc_row)?;
            found.extend(docs.into_iter().map(|d| (d.id, d)));
            let tags: Vec<(i64, i64)> = db.query_all(&format!("SELECT doc_id, tag_id FROM dms_doc_tags WHERE doc_id IN ({list}) ORDER BY tag_id"), params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for (doc, tag) in tags {
                if let Some(d) = found.get_mut(&doc) {
                    d.tags.push(tag);
                }
            }
        }
        Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
    }

    /// Where these documents are, in this order; those that aren't there are
    /// left out.
    pub fn dms_places(&self, ids: &[i64]) -> Result<Vec<Place>> {
        let mut found: HashMap<i64, Place> = HashMap::new();
        for some in ids.chunks(500) {
            let places = self.db_read().query_all(&format!("SELECT id, owner_id, deleted FROM dms_docs WHERE id IN ({})", sql_list(some)), params![], |r| Ok(Place { id: r.get(0)?, owner: r.get(1)?, deleted: r.get::<_, i64>(2)? > 0 }))?;
            found.extend(places.into_iter().map(|p| (p.id, p)));
        }
        Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
    }

    /// The text read from a document.
    pub fn dms_content(&self, id: i64) -> Result<String> {
        Ok(self.db_read().query_row("SELECT content FROM dms_docs WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or_default())
    }

    /// Puts every duplicate of an archive (a document whose file an older
    /// one has too) in the bin; the oldest copy stays. Returns how many.
    pub fn dms_trash_duplicates(&self, owner: i64) -> Result<usize> {
        let ids: Vec<i64> = self.db_read().query_all(&format!("SELECT d.id FROM dms_docs d WHERE d.owner_id = ?1 AND d.deleted = 0 AND {DUP}"), [owner], |r| r.get(0))?;
        self.dms_trash_all(&ids, true)?;
        Ok(ids.len())
    }

    /// File a new document (its text is read afterwards).
    #[allow(clippy::too_many_arguments)]
    pub fn dms_add(&self, owner: i64, by: i64, file_name: &str, content_type: &str, size: i64, sha256: &str, source: &str) -> Result<i64> {
        let name = clean(file_name, 250);
        let title = title_from_name(&name);
        let mut db = self.db();
        let tx = db.transaction()?;
        let docs: i64 = tx.query_one("SELECT COUNT(*) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        if docs >= MAX_DOCS {
            bail!("This archive has too many documents.");
        }
        let id: i64 = tx.query_one(
            "INSERT INTO dms_docs (owner_id, title, file_name, content_type, size, sha256, created, added, modified, added_by, correspondent_id, type_id, asn, note, content, search, state, auto, source, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7, ?7, ?8, 0, 0, 0, '', '', ?9, 'new', '', ?10, 0) RETURNING id",
            params![owner, &title, &name, content_type, size, sha256, now(), by, search_text(&title, &name, "", ""), source],
            |r| r.get(0),
        )?;
        // New documents start in the inbox.
        let inbox: Vec<i64> = tx.query_all("SELECT id FROM dms_labels WHERE owner_id = ?1 AND kind = 'tag' AND inbox = 1 ORDER BY id", [owner], |r| r.get(0))?;
        add_tags(&tx, id, &inbox)?;
        tx.commit()?;
        Ok(id)
    }

    /// Keep the text read from a document, and its date when it has none.
    pub fn dms_set_text(&self, id: i64, content: &str, state: &str) -> Result<()> {
        let content: String = content.chars().take(MAX_CONTENT).collect();
        let created = dates::find(&content).unwrap_or_default();
        let mut db = self.db();
        let tx = db.transaction()?;
        let Some((title, name, note)) = tx.query_opt("SELECT title, file_name, note FROM dms_docs WHERE id = ?1", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? else {
            return Ok(());
        };
        tx.execute(
            "UPDATE dms_docs SET content = ?2, search = ?3, state = ?4, created = CASE WHEN created = '' THEN ?5 ELSE created END WHERE id = ?1",
            params![id, &content, search_text(&title, &name, &note, &content), state, &created],
        )?;
        tx.commit()
    }

    /// Give a document more tags; those its archive doesn't have are left out.
    pub fn dms_add_tags(&self, id: i64, tags: &[i64]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        add_tags(&tx, id, tags)?;
        tx.commit()
    }

    /// Change a document. Labels must be the archive's (checked here).
    pub fn dms_update(&self, id: i64, u: &Update) -> Result<Doc> {
        const GONE: &str = "This document isn't there any more.";
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let Some(d) = tx.query_opt(&format!("SELECT {DOC_COLS} FROM dms_docs d WHERE d.id = ?1"), [id], doc_row)? else { bail!(GONE) };
            let had: Vec<i64> = tx.query_all("SELECT tag_id FROM dms_doc_tags WHERE doc_id = ?1 ORDER BY tag_id", [id], |r| r.get(0))?;
            let tags = match &u.tags {
                Some(t) if t.len() > 10 * MAX_TAGS => bail!("A document can have at most {MAX_TAGS} tags."),
                Some(t) => {
                    let mut seen = HashSet::new();
                    let t: Vec<i64> = t.iter().copied().filter(|t| seen.insert(*t)).collect();
                    if t.len() > MAX_TAGS && t.len() > had.len() {
                        bail!("A document can have at most {MAX_TAGS} tags.");
                    }
                    t
                }
                None => had.clone(),
            };
            let (correspondent, doc_type) = (u.correspondent.unwrap_or(d.correspondent), u.doc_type.unwrap_or(d.doc_type));
            // Of the archive's labels those that matter here: kind, inbox tag.
            let asked: Vec<i64> = tags.iter().chain(&had).copied().chain([correspondent, doc_type]).collect();
            let labels: HashMap<i64, (String, bool)> = tx
                .query_all(&format!("SELECT id, kind, inbox FROM dms_labels WHERE owner_id = ?1 AND id IN ({})", sql_list(&asked)), [d.owner_id], |r| Ok((r.get(0)?, (r.get(1)?, r.get::<_, i64>(2)? != 0))))?
                .into_iter()
                .collect();
            let is = |kind: &str, l: i64| labels.get(&l).is_some_and(|(k, _)| k == kind);
            let unknown = |kind: &str, l: Option<i64>| l.is_some_and(|l| l != 0 && !is(kind, l));
            if unknown("correspondent", u.correspondent) || unknown("type", u.doc_type) || (u.tags.is_some() && !tags.iter().all(|t| is("tag", *t))) {
                bail!("The archive doesn't have this label.");
            }
            let title = match &u.title {
                Some(t) => Some(clean(t, 200)).filter(|t| !t.is_empty()).ok_or_else(|| anyhow::anyhow!("The document needs a title."))?,
                None => d.title.clone(),
            };
            let created = match &u.created {
                Some(c) => dates::clean(c).ok_or_else(|| anyhow::anyhow!("The date isn't valid."))?,
                None => d.created.clone(),
            };
            let note = u.note.as_deref().map_or_else(|| d.note.clone(), |n| clean(n, MAX_NOTE));
            let asn = u.asn.unwrap_or(d.asn).max(0);
            if asn > 0 && asn != d.asn {
                if asn > MAX_ASN {
                    bail!("This archive serial number is too large.");
                }
                if tx.query_opt("SELECT id FROM dms_docs WHERE owner_id = ?1 AND asn = ?2 AND id <> ?3 LIMIT 1", params![d.owner_id, asn, id], |r| r.get::<_, i64>(0))?.is_some() {
                    bail!("This archive serial number is already in use.");
                }
            }
            tx.execute(
                "UPDATE dms_docs SET title = ?2, created = ?3, correspondent_id = ?4, type_id = ?5, asn = ?6, note = ?7, modified = ?8 WHERE id = ?1",
                params![id, &title, &created, correspondent, doc_type, asn, &note, now()],
            )?;
            if title != d.title || note != d.note {
                let content: String = tx.query_one("SELECT content FROM dms_docs WHERE id = ?1", [id], |r| r.get(0))?;
                tx.execute("UPDATE dms_docs SET search = ?2 WHERE id = ?1", params![id, search_text(&title, &d.file_name, &note, &content)])?;
            }
            if u.tags.is_some() {
                tx.execute("DELETE FROM dms_doc_tags WHERE doc_id = ?1", [id])?;
                for t in &tags {
                    tx.execute("INSERT INTO dms_doc_tags (doc_id, tag_id) VALUES (?1, ?2)", params![id, *t])?;
                }
                // Out of the inbox: the assignment counts as checked.
                let waits = |tags: &[i64]| tags.iter().any(|t| labels.get(t).is_some_and(|(_, inbox)| *inbox));
                if waits(&had) && !waits(&tags) {
                    count_review(&tx, d.owner_id, &d.auto, correspondent, doc_type, &tags)?;
                }
            }
            tx.commit()?;
        }
        self.dms_doc(id)?.ok_or_else(|| anyhow::anyhow!(GONE))
    }

    /// The next free archive serial number of an archive.
    pub fn dms_next_asn(&self, owner: i64) -> Result<i64> {
        let m: i64 = self.db_read().query_row("SELECT CAST(COALESCE(MAX(asn), 0) AS BIGINT) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        Ok(m.saturating_add(1))
    }

    /// Into the recycle bin, or back out of it.
    pub fn dms_trash(&self, id: i64, trash: bool) -> Result<()> {
        self.dms_trash_all(&[id], trash)
    }

    pub fn dms_trash_all(&self, ids: &[i64], trash: bool) -> Result<()> {
        for some in ids.chunks(500) {
            // What is in the bin already stays there as long as it would have.
            let sql = format!("UPDATE dms_docs SET deleted = ?1 WHERE id IN ({}) AND deleted {} 0", sql_list(some), if trash { "=" } else { ">" });
            self.db().execute(&sql, [if trash { now() } else { 0 }])?;
        }
        Ok(())
    }

    /// Delete a document for good (its file is the caller's to remove).
    pub fn dms_purge(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM dms_doc_tags WHERE doc_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_shares WHERE doc_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_docs WHERE id = ?1", [id])?;
        tx.commit()
    }

    /// Documents in recycle bins since before `before`: (owner, id).
    pub fn dms_trashed_before(&self, before: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().query_all("SELECT owner_id, id FROM dms_docs WHERE deleted > 0 AND deleted < ?1", [before], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn dms_trashed(&self, owner: i64) -> Result<Vec<i64>> {
        self.db_read().query_all("SELECT id FROM dms_docs WHERE owner_id = ?1 AND deleted > 0", [owner], |r| r.get(0))
    }

    /// Whether an archive has room for `new` bytes more: it shares its
    /// owner's storage with the files in their drive.
    pub fn dms_fits(&self, owner: i64, new: i64) -> Result<bool> {
        let quota = self.user(owner)?.map_or(0, |u| u.quota);
        if quota <= 0 {
            return Ok(true);
        }
        let drive = self.ensure_personal_drive(owner)?;
        let archive: i64 = self.db_read().query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        self.fits(drive, 0, archive.saturating_add(new))
    }

    /// A page of an archive's documents, and how many match in all.
    pub fn dms_find(&self, owner: i64, f: &Filter) -> Result<(Vec<Doc>, i64)> {
        let mut a = Args(Vec::new());
        let mut w = format!("d.owner_id = {}", a.add(owner));
        w += if f.trash { " AND d.deleted > 0" } else { " AND d.deleted = 0" };
        for word in f.query.split_whitespace().take(10) {
            let p = a.add(format!("%{}%", like_literal(&crate::filetext::normalize(word))));
            w += &format!(" AND d.search LIKE {p} ESCAPE '\\'");
        }
        if let Some(c) = f.correspondent {
            w += &format!(" AND d.correspondent_id = {}", a.add(c));
        }
        if let Some(c) = f.doc_type {
            w += &format!(" AND d.type_id = {}", a.add(c));
        }
        for t in f.tags.iter().take(MAX_TAGS) {
            w += &format!(" AND d.id IN (SELECT doc_id FROM dms_doc_tags WHERE tag_id = {})", a.add(*t));
        }
        if f.dups {
            w += &format!(" AND {DUP}");
        }
        if f.inbox {
            w += &format!(" AND {IN_INBOX}");
        }
        if !f.from.is_empty() {
            w += &format!(" AND d.created <> '' AND d.created >= {}", a.add(f.from.clone()));
        }
        if !f.to.is_empty() {
            w += &format!(" AND d.created <> '' AND d.created <= {}", a.add(f.to.clone()));
        }
        let dir = if f.asc { "ASC" } else { "DESC" };
        let order = match f.sort.as_str() {
            "added" => format!("d.added {dir}, d.id {dir}"),
            "title" => format!("LOWER(d.title) {dir}, d.id {dir}"),
            "asn" => format!("d.asn {dir}, d.id {dir}"),
            "correspondent" => format!("(SELECT LOWER(name) FROM dms_labels WHERE id = d.correspondent_id) {dir}, d.id {dir}"),
            _ => format!("CASE WHEN d.created = '' THEN 1 ELSE 0 END, d.created {dir}, d.added {dir}, d.id {dir}"),
        };
        let (total, ids) = {
            let db = self.db_read();
            let total: i64 = db.query_row(&format!("SELECT COUNT(*) FROM dms_docs d WHERE {w}"), a.0.clone(), |r| r.get(0))?;
            let (limit, offset) = (a.add(f.limit.clamp(1, 500)), a.add(f.offset.max(0)));
            (total, db.query_all(&format!("SELECT d.id FROM dms_docs d WHERE {w} ORDER BY {order} LIMIT {limit} OFFSET {offset}"), a.0, |r| r.get(0))?)
        };
        let ids: Vec<i64> = ids;
        Ok((self.dms_docs(&ids)?, total))
    }

    /// Documents waiting to be read: (id, owner, state). Those of one archive
    /// don't keep the others waiting, however many they are.
    pub fn dms_pending(&self, limit: i64) -> Result<Vec<(i64, i64, String)>> {
        self.db_read().query_all(
            "SELECT id, owner_id, state FROM (
                 SELECT id, owner_id, state, ROW_NUMBER() OVER (PARTITION BY owner_id ORDER BY CASE state WHEN 'new' THEN 0 ELSE 1 END, id) AS turn
                 FROM dms_docs WHERE state <> 'ready' AND deleted = 0) AS p
             ORDER BY turn, CASE state WHEN 'new' THEN 0 ELSE 1 END, id LIMIT ?1",
            [limit],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    // ------------------------------------------------------------- labels

    /// An archive's labels, with how many documents carry each.
    pub fn dms_labels(&self, owner: i64) -> Result<Vec<Label>> {
        let mut labels = self.dms_label_list(owner)?;
        let counts = self.dms_label_counts(&[owner])?;
        for l in labels.iter_mut() {
            l.docs = counts.get(&l.id).copied().unwrap_or(0);
        }
        Ok(labels)
    }

    /// An archive's labels, without the number of documents.
    pub fn dms_label_list(&self, owner: i64) -> Result<Vec<Label>> {
        self.db_read().query_all(&format!("SELECT {LABEL_COLS} FROM dms_labels l WHERE l.owner_id = ?1 ORDER BY LOWER(l.name), l.id"), [owner], label_row)
    }

    /// How many documents carry each label of these archives.
    pub fn dms_label_counts(&self, owners: &[i64]) -> Result<HashMap<i64, i64>> {
        if owners.is_empty() {
            return Ok(HashMap::new());
        }
        let list = sql_list(owners);
        let counts: Vec<(i64, i64)> = self.db_read().query_all(
            &format!(
                "SELECT correspondent_id, COUNT(*) FROM dms_docs WHERE owner_id IN ({list}) AND deleted = 0 GROUP BY correspondent_id
                 UNION ALL SELECT type_id, COUNT(*) FROM dms_docs WHERE owner_id IN ({list}) AND deleted = 0 GROUP BY type_id
                 UNION ALL SELECT t.tag_id, COUNT(*) FROM dms_doc_tags t JOIN dms_docs d ON d.id = t.doc_id WHERE d.owner_id IN ({list}) AND d.deleted = 0 GROUP BY t.tag_id"
            ),
            params![],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(counts.into_iter().filter(|(id, _)| *id > 0).collect())
    }

    pub fn dms_label(&self, id: i64) -> Result<Option<Label>> {
        Ok(self.dms_labels_of(&[id])?.pop())
    }

    /// These labels, whatever archive they belong to.
    pub fn dms_labels_of(&self, ids: &[i64]) -> Result<Vec<Label>> {
        let mut out = Vec::new();
        for some in ids.chunks(500) {
            out.extend(self.db_read().query_all(&format!("SELECT {LABEL_COLS} FROM dms_labels l WHERE l.id IN ({}) ORDER BY l.id", sql_list(some)), params![], label_row)?);
        }
        Ok(out)
    }

    /// How many documents carry this label.
    pub fn dms_label_docs(&self, l: &Label) -> Result<i64> {
        let which = match l.kind.as_str() {
            "correspondent" => "correspondent_id = ?2",
            "type" => "type_id = ?2",
            _ => "id IN (SELECT doc_id FROM dms_doc_tags WHERE tag_id = ?2)",
        };
        self.db_read().query_row(&format!("SELECT COUNT(*) FROM dms_docs WHERE owner_id = ?1 AND deleted = 0 AND {which}"), [l.owner_id, l.id], |r| r.get(0))
    }

    /// The inbox tags of an archive.
    pub fn dms_inbox(&self, owner: i64) -> Result<Vec<i64>> {
        self.db_read().query_all("SELECT id FROM dms_labels WHERE owner_id = ?1 AND kind = 'tag' AND inbox = 1 ORDER BY LOWER(name), id", [owner], |r| r.get(0))
    }

    /// Create (`id` 0) or change a label of an archive.
    #[allow(clippy::too_many_arguments)]
    pub fn dms_save_label(&self, owner: i64, id: i64, kind: &str, name: &str, color: &str, matching: &str, algorithm: &str, insensitive: bool, inbox: bool) -> Result<i64> {
        if !KINDS.contains(&kind) {
            bail!("unknown kind");
        }
        if !ALGORITHMS.contains(&algorithm) {
            bail!("unknown matching");
        }
        let name = clean(name, 120).replace('\n', " ");
        if name.is_empty() {
            bail!("The label needs a name.");
        }
        let matching = clean(matching, 1000);
        if algorithm == "regex" && !matching.is_empty() && rules::expression(&matching, insensitive).is_none() {
            bail!("The regular expression isn't valid.");
        }
        let color: String = color.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '#').take(20).collect();
        let inbox = inbox && kind == "tag";
        let mut db = self.db();
        let tx = db.transaction()?;
        let same = tx.query_opt("SELECT id FROM dms_labels WHERE owner_id = ?1 AND kind = ?2 AND LOWER(name) = LOWER(?3) AND id <> ?4 LIMIT 1", params![owner, kind, &name, id], |r| r.get::<_, i64>(0))?;
        if same.is_some() {
            bail!("A label with this name already exists.");
        }
        let id = if id == 0 {
            let n: i64 = tx.query_one("SELECT COUNT(*) FROM dms_labels WHERE owner_id = ?1 AND kind = ?2", params![owner, kind], |r| r.get(0))?;
            if n >= MAX_LABELS {
                bail!("This archive has too many labels.");
            }
            tx.query_one(
                "INSERT INTO dms_labels (owner_id, kind, name, color, matching, algorithm, insensitive, inbox) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
                params![owner, kind, &name, &color, &matching, algorithm, insensitive, inbox],
                |r| r.get(0),
            )?
        } else {
            tx.execute(
                "UPDATE dms_labels SET name = ?3, color = ?4, matching = ?5, algorithm = ?6, insensitive = ?7, inbox = ?8 WHERE id = ?1 AND owner_id = ?2",
                params![id, owner, &name, &color, &matching, algorithm, insensitive, inbox],
            )?;
            // What is learned may change: learn again.
            tx.execute("UPDATE dms_models SET stale = 1 WHERE owner_id = ?1", [owner])?;
            id
        };
        tx.commit()?;
        Ok(id)
    }

    /// Delete a label; its documents keep everything else.
    pub fn dms_delete_label(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let Some(owner) = tx.query_opt("SELECT owner_id FROM dms_labels WHERE id = ?1", [id], |r| r.get::<_, i64>(0))? else { return Ok(()) };
        tx.execute("UPDATE dms_docs SET correspondent_id = 0 WHERE owner_id = ?1 AND correspondent_id = ?2", [owner, id])?;
        tx.execute("UPDATE dms_docs SET type_id = 0 WHERE owner_id = ?1 AND type_id = ?2", [owner, id])?;
        tx.execute("DELETE FROM dms_doc_tags WHERE tag_id = ?1", [id])?;
        tx.execute("UPDATE dms_models SET stale = 1 WHERE owner_id = ?1", [owner])?;
        tx.execute("DELETE FROM dms_labels WHERE id = ?1", [id])?;
        tx.commit()
    }

    // -------------------------------------------------------------- access

    /// Someone's role in an archive: the owner, or what it was shared with them as.
    pub fn dms_archive_role(&self, user: i64, owner: i64) -> Result<Option<Role>> {
        if user == owner {
            return Ok(Some(Role::Owner));
        }
        let edit: Option<i64> = self.db_read().query_row("SELECT can_edit FROM dms_shares WHERE owner_id = ?1 AND doc_id = 0 AND user_id = ?2", params![owner, user], |r| r.get(0)).optional()?;
        Ok(edit.map(|e| if e != 0 { Role::Editor } else { Role::Viewer }))
    }

    /// Someone's role on a document: through its archive, or the document
    /// shared with them on its own.
    pub fn dms_doc_role(&self, user: i64, doc: &Doc) -> Result<Option<Role>> {
        self.dms_role_at(user, &Place { id: doc.id, owner: doc.owner_id, deleted: doc.deleted > 0 })
    }

    pub fn dms_role_at(&self, user: i64, doc: &Place) -> Result<Option<Role>> {
        let archive = self.dms_archive_role(user, doc.owner)?;
        // A document in the recycle bin is the archive's alone.
        let single: Option<i64> = if doc.deleted { None } else { self.db_read().query_row("SELECT can_edit FROM dms_shares WHERE doc_id = ?1 AND user_id = ?2", params![doc.id, user], |r| r.get(0)).optional()? };
        let single = single.map(|e| if e != 0 { Role::Editor } else { Role::Viewer });
        Ok(match (archive, single) {
            (Some(a), Some(s)) => Some(if a.can_write() { a } else { s }),
            (a, s) => a.or(s),
        })
    }

    /// Who an archive (`doc` 0) or a document is shared with.
    pub fn dms_shares(&self, owner: i64, doc: i64) -> Result<Vec<Share>> {
        self.db_read()
            .prepare("SELECT s.user_id, u.email, u.name, s.can_edit FROM dms_shares s JOIN users u ON u.id = s.user_id WHERE s.owner_id = ?1 AND s.doc_id = ?2 ORDER BY LOWER(u.email)")?
            .query_map(params![owner, doc], |r| Ok(Share { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, role: if r.get::<_, i64>(3)? != 0 { "editor" } else { "viewer" } }))
    }

    /// Share an archive (`doc` 0) or a document with someone. Returns
    /// whether it is new for them.
    pub fn dms_share(&self, owner: i64, doc: i64, user: i64, can_edit: bool) -> Result<bool> {
        if user == owner {
            bail!("This is the archive's owner.");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let had = tx.query_opt("SELECT user_id FROM dms_shares WHERE owner_id = ?1 AND doc_id = ?2 AND user_id = ?3", params![owner, doc, user], |r| r.get::<_, i64>(0))?;
        if had.is_none() {
            let n: i64 = tx.query_one("SELECT COUNT(*) FROM dms_shares WHERE owner_id = ?1 AND doc_id = ?2", params![owner, doc], |r| r.get(0))?;
            if n >= MAX_SHARES {
                bail!("This is shared with too many people.");
            }
        }
        tx.execute(
            "INSERT INTO dms_shares (owner_id, doc_id, user_id, can_edit, created) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (owner_id, doc_id, user_id) DO UPDATE SET can_edit = excluded.can_edit",
            params![owner, doc, user, can_edit, now()],
        )?;
        tx.commit()?;
        Ok(had.is_none())
    }

    pub fn dms_unshare(&self, owner: i64, doc: i64, user: i64) -> Result<()> {
        self.db().execute("DELETE FROM dms_shares WHERE owner_id = ?1 AND doc_id = ?2 AND user_id = ?3", params![owner, doc, user])?;
        Ok(())
    }

    /// The archives someone can open: their own first, then those shared with them.
    pub fn dms_archives(&self, user: i64) -> Result<Vec<Archive>> {
        let db = self.db_read();
        let mut list: Vec<(i64, String, String, &'static str)> = db
            .query_row("SELECT id, name, email FROM users WHERE id = ?1", [user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, "owner")))
            .optional()?
            .into_iter()
            .collect();
        let shared: Vec<(i64, String, String, &'static str)> = db
            .prepare("SELECT u.id, u.name, u.email, s.can_edit FROM dms_shares s JOIN users u ON u.id = s.owner_id WHERE s.doc_id = 0 AND s.user_id = ?1 ORDER BY LOWER(u.name), LOWER(u.email)")?
            .query_map([user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, if r.get::<_, i64>(3)? != 0 { "editor" } else { "viewer" })))?;
        list.extend(shared);
        let mut out = Vec::new();
        for (owner, name, email, role) in list {
            let (docs, inbox): (i64, i64) = db.query_row(
                "SELECT COUNT(*), CAST(COALESCE(SUM(CASE WHEN id IN (SELECT t.doc_id FROM dms_doc_tags t JOIN dms_labels l ON l.id = t.tag_id WHERE l.inbox = 1 AND l.owner_id = ?1) THEN 1 ELSE 0 END), 0) AS BIGINT) FROM dms_docs WHERE owner_id = ?1 AND deleted = 0",
                [owner],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let dups: i64 = db.query_row(&format!("SELECT COUNT(*) FROM dms_docs d WHERE d.owner_id = ?1 AND d.deleted = 0 AND {DUP}"), [owner], |r| r.get(0))?;
            out.push(Archive { owner_id: owner, owner_name: name, owner_email: email, role, docs, inbox, dups });
        }
        Ok(out)
    }

    /// Documents shared with someone one by one (not through a whole archive
    /// they can open anyway): some of them, the newest first, and how many
    /// there are.
    pub fn dms_shared_docs(&self, user: i64, offset: i64, limit: i64) -> Result<(Vec<i64>, i64)> {
        let from = "FROM dms_shares s JOIN dms_docs d ON d.id = s.doc_id WHERE s.user_id = ?1 AND s.doc_id > 0 AND d.deleted = 0
                    AND NOT EXISTS (SELECT 1 FROM dms_shares a WHERE a.owner_id = s.owner_id AND a.doc_id = 0 AND a.user_id = ?1)";
        let db = self.db_read();
        let total = db.query_row(&format!("SELECT COUNT(*) {from}"), [user], |r| r.get(0))?;
        let ids = db.query_all(&format!("SELECT s.doc_id {from} ORDER BY s.doc_id DESC LIMIT ?2 OFFSET ?3"), [user, limit.clamp(0, 500), offset.max(0)], |r| r.get(0))?;
        Ok((ids, total))
    }

    // ------------------------------------------------------------- models

    /// How far an archive has learned.
    pub fn dms_model(&self, owner: i64) -> Result<Option<ModelInfo>> {
        self.db_read()
            .query_row("SELECT trained, docs, hash, hits, misses, info, CASE WHEN model = '' THEN 0 ELSE 1 END FROM dms_models WHERE owner_id = ?1", [owner], |r| {
                Ok(ModelInfo {
                    trained: r.get(0)?,
                    docs: r.get(1)?,
                    hash: r.get(2)?,
                    hits: r.get(3)?,
                    misses: r.get(4)?,
                    learned: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                    active: r.get::<_, i64>(6)? != 0,
                })
            })
            .optional()
    }

    /// Whether the archive got its starter set (see `defaults`).
    pub fn dms_seeded(&self, owner: i64) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM dms_seeded WHERE owner_id = ?1", [owner], |r| r.get::<_, i64>(0)).optional()?.is_some())
    }

    pub fn dms_mark_seeded(&self, owner: i64) -> Result<()> {
        self.db().execute("INSERT INTO dms_seeded (owner_id, at) VALUES (?1, ?2) ON CONFLICT (owner_id) DO NOTHING", params![owner, now()])?;
        Ok(())
    }

    /// Archives changed since they were last learned from, and those with a
    /// model of an earlier version.
    pub fn dms_stale_archives(&self) -> Result<Vec<i64>> {
        self.db_read().query_all(
            "SELECT d.owner_id FROM dms_docs d LEFT JOIN dms_models m ON m.owner_id = d.owner_id GROUP BY d.owner_id, m.trained, m.stale, m.hash
             HAVING MAX(d.modified) > COALESCE(m.trained, 0) OR COALESCE(m.stale, 0) <> 0 OR (COALESCE(m.hash, '') <> '' AND SUBSTR(m.hash, 1, 2) <> ?1)",
            [FORM],
            |r| r.get(0),
        )
    }

    /// The documents an archive learns from, without their text: the newest
    /// out of the inbox.
    fn dms_basis(&self, owner: i64) -> Result<Basis> {
        let db = self.db_read();
        let mut docs: Vec<(i64, learn::Sample)> = Vec::new();
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        let rows: Vec<(i64, i64, i64, i64)> = db.query_all(
            &format!(
                "SELECT d.id, d.correspondent_id, d.type_id, d.modified FROM dms_docs d
                 WHERE d.owner_id = ?1 AND d.deleted = 0 AND d.id NOT IN (SELECT id FROM dms_docs WHERE owner_id = ?1 AND state <> 'ready') AND NOT {IN_INBOX} ORDER BY d.id DESC LIMIT ?2"
            ),
            [owner, learn::MAX_DOCS as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        for (id, correspondent, doc_type, modified) in rows {
            h.update(format!("d{id},{modified};"));
            docs.push((id, learn::Sample { terms: Vec::new(), correspondent, doc_type, tags: Vec::new() }));
        }
        for some in docs.chunks_mut(500) {
            let ids: Vec<i64> = some.iter().map(|d| d.0).collect();
            let tags: Vec<(i64, i64)> = db.query_all(&format!("SELECT doc_id, tag_id FROM dms_doc_tags WHERE doc_id IN ({}) ORDER BY doc_id DESC, tag_id", sql_list(&ids)), params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut tags = tags.into_iter().peekable();
            // Both are in the same order.
            for (id, sample) in some {
                while let Some((_, tag)) = tags.next_if(|(doc, _)| doc == id) {
                    if sample.tags.len() < learn::MAX_TAGS {
                        sample.tags.push(tag);
                    }
                }
                h.update(format!("{},{},{:?};", sample.correspondent, sample.doc_type, sample.tags));
            }
        }
        let labels: Vec<(i64, String, String, i64)> = db.query_all("SELECT id, kind, algorithm, inbox FROM dms_labels WHERE owner_id = ?1 ORDER BY id", [owner], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        let mut auto = learn::Auto::default();
        for (id, kind, algorithm, inbox) in labels {
            h.update(format!("l{id}{algorithm}{inbox};"));
            if algorithm == "auto" && inbox == 0 {
                match kind.as_str() {
                    "correspondent" => auto.correspondents.insert(id),
                    "type" => auto.types.insert(id),
                    _ => auto.tags.insert(id),
                };
            }
        }
        Ok(Basis { docs, auto, hash: format!("{FORM}{}", hex::encode(h.finalize())) })
    }
}

/// What an archive learns from. The hash changes with it.
struct Basis {
    docs: Vec<(i64, learn::Sample)>,
    auto: learn::Auto,
    hash: String,
}

/// Before the hash of a model of the form [`learn`] has now.
const FORM: &str = "2:";

pub struct ModelInfo {
    /// When it was learned last.
    pub trained: i64,
    pub docs: i64,
    pub hash: String,
    pub hits: i64,
    pub misses: i64,
    learned: Learned,
    /// Whether it assigns anything yet.
    active: bool,
}

/// What is known of a model without loading it.
#[derive(Default, Serialize, serde::Deserialize)]
struct Learned {
    /// How long it took, in milliseconds.
    took: i64,
    info: Option<learn::Info>,
}

// ------------------------------------------------------------ matching

/// Whether the archive assigns from what it learned: then start words are
/// no longer used. A label nobody gave to the checked documents is then
/// left out on purpose, so its start words must not bring it back (a
/// payslip mentions "Steuer" and "Krankenversicherung" without being about
/// taxes or health).
fn learning(model: Option<&learn::Model>) -> bool {
    model.is_some_and(|m| (m.docs as usize) >= learn::MIN_DOCS)
}

/// Assign labels to a document that has none of that kind yet: by rules
/// first, then by what was learned, and until the archive has learned
/// by the start words of its learned labels. Records what was assigned.
pub fn classify(store: &Store, doc_id: i64, model: Option<&learn::Model>) -> Result<()> {
    // Whoever files it meanwhile knows better: then what they left open is
    // looked at again.
    for _ in 0..3 {
        if assign(store, doc_id, model)? {
            break;
        }
    }
    Ok(())
}

/// Returns `false` when the document or a label was changed meanwhile, and
/// nothing was assigned.
fn assign(store: &Store, doc_id: i64, model: Option<&learn::Model>) -> Result<bool> {
    let Some(d) = store.dms_doc(doc_id)? else { return Ok(true) };
    let labels = store.dms_label_list(d.owner_id)?;
    let text = format!("{}\n{}", d.title, store.dms_content(doc_id)?);
    let prediction = model.map(|m| m.predict(&text)).unwrap_or_default();
    let text = rules::Text::new(&text);
    let mut auto = serde_json::Map::new();
    let mut how = serde_json::Map::new();
    let mut score = serde_json::Map::new();
    let hints = |l: &Label| if l.algorithm == "auto" && !learning(model) { text.starts(l) } else { None };
    let pick = |kind: &str, learned: Option<learn::Pick>| -> Option<(i64, &'static str, f32)> {
        let of_kind = || labels.iter().filter(|l| l.kind == kind);
        if let Some(l) = of_kind().find(|l| text.fits(l)) {
            return Some((l.id, "rule", 1.0));
        }
        if let Some(p) = learned.filter(|p| of_kind().any(|l| l.id == p.id && l.algorithm == "auto")) {
            return Some((p.id, "learned", p.score));
        }
        of_kind().filter_map(|l| hints(l).map(|fit| (l, fit))).max_by(|(_, a), (_, b)| a.0.cmp(&b.0).then(b.1.cmp(&a.1))).map(|(l, _)| (l.id, "hint", 1.0))
    };
    let mut single = |kind: &str, has: i64, learned: Option<learn::Pick>| -> i64 {
        if has != 0 {
            return has;
        }
        let Some((id, h, s)) = pick(kind, learned) else { return 0 };
        auto.insert(kind.into(), json!(id));
        how.insert(kind.into(), json!(h));
        score.insert(kind.into(), json!((s * 100.0).round()));
        id
    };
    let correspondent = single("correspondent", d.correspondent, prediction.correspondent);
    let doc_type = single("type", d.doc_type, prediction.doc_type);
    let learned: HashMap<i64, f32> = prediction.tags.iter().map(|p| (p.id, p.score)).collect();
    let mut added = Vec::new();
    for l in labels.iter().filter(|l| l.kind == "tag" && !l.inbox && !d.tags.contains(&l.id)) {
        if d.tags.len() + added.len() >= MAX_TAGS {
            break;
        }
        let hit = match learned.get(&l.id).filter(|_| l.algorithm == "auto") {
            Some(s) => Some(("learned", *s)),
            None if hints(l).is_some() => Some(("hint", 1.0)),
            None => text.fits(l).then_some(("rule", 1.0)),
        };
        if let Some((h, s)) = hit {
            added.push(l.id);
            how.insert(format!("tag{}", l.id), json!(h));
            score.insert(format!("tag{}", l.id), json!((s * 100.0).round()));
        }
    }
    if !added.is_empty() {
        auto.insert("tags".into(), json!(added));
    }
    auto.insert("how".into(), Value::Object(how));
    auto.insert("score".into(), Value::Object(score));
    let mut db = store.db();
    let tx = db.transaction()?;
    let given: Vec<i64> = added.iter().copied().chain([correspondent, doc_type]).filter(|l| *l != 0).collect();
    let there: i64 = if given.is_empty() { 0 } else { tx.query_one(&format!("SELECT COUNT(*) FROM dms_labels WHERE id IN ({})", sql_list(&given)), params![], |r| r.get(0))? };
    // The time alone doesn't tell: it is in seconds.
    let as_read = tx.query_opt("SELECT id FROM dms_docs WHERE id = ?1 AND modified = ?2 AND correspondent_id = ?3 AND type_id = ?4", [doc_id, d.modified, d.correspondent, d.doc_type], |r| r.get::<_, i64>(0))?;
    if there != given.len() as i64 || as_read.is_none() {
        return Ok(false);
    }
    // Assigned automatically, the document still waits in the inbox for a
    // person to check it; its modification time stays (nothing was learned).
    tx.execute("UPDATE dms_docs SET correspondent_id = ?2, type_id = ?3, auto = ?4 WHERE id = ?1", params![doc_id, correspondent, doc_type, Value::Object(auto).to_string()])?;
    add_tags(&tx, doc_id, &added)?;
    tx.commit()?;
    Ok(true)
}

// ------------------------------------------------------------- learning

/// One archive at a time is learned from: that takes a processor for some
/// seconds, and memory.
struct Turn(Whose, #[allow(dead_code)] MutexGuard<'static, ()>);

/// The store it is in (each test has its own) and whose it is.
type Whose = (usize, i64);

static AT_IT: Mutex<Vec<Whose>> = Mutex::new(Vec::new());

impl Turn {
    /// `None`: this archive is being learned from, or will be next.
    fn of(store: &Store, owner: i64) -> Option<Turn> {
        static ONE: Mutex<()> = Mutex::new(());
        let whose = (std::ptr::from_ref(store) as usize, owner);
        {
            let mut at_it = AT_IT.lock().unwrap_or_else(|e| e.into_inner());
            if at_it.contains(&whose) {
                return None;
            }
            at_it.push(whose);
        }
        Some(Turn(whose, ONE.lock().unwrap_or_else(|e| e.into_inner())))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        AT_IT.lock().unwrap_or_else(|e| e.into_inner()).retain(|o| *o != self.0);
    }
}

/// Learn from an archive again when its documents or labels changed. Unless
/// somebody asked for it, an archive then rests for twenty times as long as
/// that took: one that changes all the time would otherwise be learned from
/// all the time.
pub fn train(store: &Store, owner: i64, asked: bool) -> Result<()> {
    // What changes from now on, also within this second, is for the next time.
    let (trained, started) = (now() - 1, Instant::now());
    let before = store.dms_model(owner)?;
    if !asked && before.as_ref().is_some_and(|m| trained < m.trained + m.learned.took * 20 / 1000) {
        return Ok(());
    }
    let Some(_turn) = Turn::of(store, owner) else { return Ok(()) };
    let mut basis = store.dms_basis(owner)?;
    if before.is_some_and(|m| m.hash == basis.hash) {
        // Nothing new: only note that it is up to date.
        store.db().execute("UPDATE dms_models SET trained = ?2, stale = 0 WHERE owner_id = ?1", params![owner, trained])?;
        return Ok(());
    }
    let chars = learn::chars_of_each(basis.docs.len());
    for some in basis.docs.chunks_mut(100) {
        let ids: Vec<i64> = some.iter().map(|d| d.0).collect();
        let texts: Vec<(i64, String, String)> =
            store.db_read().query_all(&format!("SELECT id, title, SUBSTR(content, 1, {chars}) FROM dms_docs WHERE id IN ({})", sql_list(&ids)), params![], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        for (id, title, content) in texts {
            if let Some((_, sample)) = some.iter_mut().find(|d| d.0 == id) {
                sample.terms = learn::terms(&format!("{title}\n{content}"), chars);
            }
        }
    }
    let docs = basis.docs.len() as i64;
    let learned = learn::Model::train(basis.docs.into_iter().map(|d| d.1).collect(), chars, &basis.auto);
    let (model, info) = learned.map_or((String::new(), None), |(m, info)| (serde_json::to_string(&m).unwrap_or_default(), Some(info)));
    let info = serde_json::to_string(&Learned { took: started.elapsed().as_millis() as i64, info }).unwrap_or_default();
    store.db().execute(
        "INSERT INTO dms_models (owner_id, trained, docs, hash, model, info, hits, misses) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0)
         ON CONFLICT (owner_id) DO UPDATE SET trained = excluded.trained, docs = excluded.docs, hash = excluded.hash, model = excluded.model, info = excluded.info, stale = 0",
        params![owner, trained, docs, &basis.hash, &model, &info],
    )?;
    Ok(())
}

/// What an archive has learned, to assign by it. `None`: nothing yet.
pub fn model(store: &Store, owner: i64) -> Result<Option<learn::Model>> {
    let kept = || store.db_read().query_opt("SELECT hash, model FROM dms_models WHERE owner_id = ?1 AND model <> ''", [owner], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    let mut found = kept()?;
    if found.as_ref().is_some_and(|(hash, _)| !hash.starts_with(FORM)) {
        // In the form of an earlier version.
        train(store, owner, true)?;
        found = kept()?;
    }
    Ok(found.filter(|(hash, _)| hash.starts_with(FORM)).and_then(|(_, m)| serde_json::from_str(&m).inspect_err(|e| tracing::warn!("what archive {owner} learned can't be read: {e}")).ok()))
}

/// How far an archive has learned, for the app.
pub fn learning_json(store: &Store, owner: i64) -> Result<Value> {
    let m = store.dms_model(owner)?;
    let pending: i64 = store.db_read().query_row("SELECT COUNT(*) FROM dms_docs WHERE owner_id = ?1 AND state <> 'ready' AND deleted = 0", [owner], |r| r.get(0))?;
    let active = m.as_ref().is_some_and(|m| m.active && m.hash.starts_with(FORM));
    let info = m.as_ref().and_then(|m| m.learned.info.as_ref()).filter(|_| active);
    let rate = |of: fn(&learn::Info) -> &learn::Rate| info.map_or(Value::Null, |i| json!({ "labels": of(i).labels, "accuracy": of(i).accuracy.map(|a| (a * 100.0).round()), "checked": of(i).checked }));
    let number = |of: fn(&ModelInfo) -> i64| m.as_ref().map_or(0, of);
    Ok(json!({
        "trained": number(|m| m.trained),
        "docs": number(|m| m.docs),
        "minDocs": learn::MIN_DOCS,
        "active": active,
        "vocabulary": info.map_or(0, |i| i.vocabulary),
        "correspondent": rate(|i| &i.correspondent),
        "type": rate(|i| &i.doc_type),
        "tags": rate(|i| &i.tags),
        "hits": number(|m| m.hits),
        "misses": number(|m| m.misses),
        "pending": pending,
        "ocr": extract::ocr_available(),
    }))
}

// --------------------------------------------------------------- files

pub fn dir(app: &crate::app::App) -> PathBuf {
    app.cfg.data_dir.join("dms")
}

pub fn file_path(app: &crate::app::App, owner: i64, id: i64) -> PathBuf {
    dir(app).join(owner.to_string()).join(id.to_string())
}

/// Where the preview of a document is kept, without its extension (see
/// [`crate::thumbs::document_preview`]).
pub fn thumb_path(app: &crate::app::App, id: i64) -> PathBuf {
    dir(app).join("thumbs").join(id.to_string())
}

/// Remove a document with its file and preview.
pub fn purge(app: &crate::app::App, owner: i64, id: i64) -> Result<()> {
    app.store.dms_purge(id)?;
    let _ = std::fs::remove_file(file_path(app, owner, id));
    crate::thumbs::forget_document_preview(&thumb_path(app, id));
    Ok(())
}

/// Store a file as a new document of an archive and read what it says
/// (scans are read later). A file the archive already has is filed too,
/// marked as a duplicate (`dup_of`), so it can be found and deleted.
pub fn file_document(app: &crate::app::App, owner: i64, by: i64, name: &str, content_type: &str, data: &[u8], source: &str) -> Result<i64, FileError> {
    use sha2::Digest;
    if data.len() > MAX_FILE {
        return Err(FileError::TooLarge);
    }
    let sha = hex::encode(sha2::Sha256::digest(data));
    // The type a client named: only a plain `type/subtype` (no parameters,
    // nothing a header can't carry); else what the name says.
    let named: String = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let plain = named.len() <= 100 && named.split_once('/').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty()) && named.chars().all(|c| c.is_ascii_alphanumeric() || "/.+-_".contains(c));
    let content_type = if !plain || named == "application/octet-stream" { guess_type(name) } else { named };
    let mut new = crate::filestore::New::of(&dir(app).join(owner.to_string()), data).map_err(|e| FileError::Other(e.into()))?;
    let id = app.store.dms_add(owner, by, name, &content_type, data.len() as i64, &sha, source).map_err(FileError::Other)?;
    let path = file_path(app, owner, id);
    if let Err(e) = new.put(&path) {
        let _ = app.store.dms_purge(id);
        return Err(FileError::Other(e.into()));
    }
    // Text that is in the file is read right away, so the document is
    // filed while the person still looks at it; scans wait for OCR.
    let (text, scan) = extract::text_of(data, name, &content_type);
    let assigned = app.store.dms_set_text(id, &text, if scan { "ocr" } else { "ready" }).and_then(|()| if scan { Ok(()) } else { classify(&app.store, id, model(&app.store, owner)?.as_ref()) });
    if let Err(e) = assigned {
        tracing::warn!("document {id} was filed, but not assigned: {e:#}");
    }
    wake();
    Ok(id)
}

#[derive(Debug)]
pub enum FileError {
    TooLarge,
    Other(anyhow::Error),
}

fn guess_type(name: &str) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "tif" | "tiff" => "image/tiff",
        "txt" => "text/plain",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "odt" => "application/vnd.oasis.opendocument.text",
        _ => "application/octet-stream",
    }
    .into()
}

// --------------------------------------------------------- background

fn notify() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// Something new waits to be read.
pub fn wake() {
    notify().notify_one();
}

/// One round of background work: read scans, assign what was read, learn
/// from archives that changed. Returns whether there is more to read.
/// Blocking.
pub fn work(app: &crate::app::App) -> bool {
    const AT_ONCE: usize = 20;
    let started = Instant::now();
    let waiting = app.store.dms_pending(AT_ONCE as i64).unwrap_or_default();
    let mut more = waiting.len() == AT_ONCE;
    let mut read = 0;
    for (id, owner, state) in waiting {
        if started.elapsed() > Duration::from_secs(120) {
            more = true;
            break;
        }
        let Ok(Some(d)) = app.store.dms_doc(id) else { continue };
        let work = dir(app).join("work").join(id.to_string());
        // One document that can't be read doesn't keep the others waiting.
        let text = || {
            let _tries = crate::services::Tries::start(&app.cfg.data_dir, &format!("document-{id}"))?;
            let file = file_path(app, owner, id);
            let (text, scan) = extract::text_of(&std::fs::read(&file).ok()?, &d.file_name, &d.content_type);
            let longer = |t: &String| t.trim().len() > text.trim().len();
            let ocr = if scan && state == "ocr" { extract::ocr(&file, &d.file_name, &d.content_type, &work) } else { None };
            Some(ocr.filter(longer).unwrap_or(text))
        };
        let text = crate::services::held("reading a document", text).flatten().unwrap_or_default();
        let kept = app.store.dms_set_text(id, &text, "ready").and_then(|()| {
            read += 1;
            crate::services::held("assigning a document", || classify(&app.store, id, model(&app.store, owner)?.as_ref())).unwrap_or(Ok(()))
        });
        if let Err(e) = kept {
            tracing::warn!("document {id} wasn't assigned: {e:#}");
        }
    }
    for owner in app.store.dms_stale_archives().unwrap_or_default() {
        if let Some(Err(e)) = crate::services::held("learning from an archive", || train(&app.store, owner, false)) {
            tracing::warn!("archive {owner} wasn't learned from: {e:#}");
        }
    }
    more && read > 0
}

/// Empties old recycle bins and removes the files of accounts that were
/// deleted. Blocking.
fn clean_up(app: &crate::app::App) {
    for (owner, id) in app.store.dms_trashed_before(now() - TRASH_DAYS * 86400).unwrap_or_default() {
        let _ = purge(app, owner, id);
    }
    for e in std::fs::read_dir(dir(app)).into_iter().flatten().flatten() {
        if let Some(owner) = e.file_name().to_str().and_then(|n| n.parse::<i64>().ok())
            && matches!(app.store.user(owner), Ok(None))
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Runs the background work: after each new document, and every few minutes.
pub async fn run(app: crate::app::Shared) {
    const EVERY: Duration = Duration::from_secs(300);
    let mut cleaned: Option<Instant> = None;
    loop {
        let mut more = false;
        if crate::features::on(&app, "dms") {
            let clean = cleaned.is_none_or(|at| at.elapsed() >= EVERY);
            if clean {
                cleaned = Some(Instant::now());
            }
            let a = app.clone();
            let round = move || {
                if clean {
                    clean_up(&a);
                }
                work(&a)
            };
            more = tokio::task::spawn_blocking(round).await.unwrap_or(false);
        }
        if !more {
            let _ = tokio::time::timeout(EVERY, notify().notified()).await;
        }
    }
}

#[cfg(test)]
mod tests;
