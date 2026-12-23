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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cloud::Role;
use crate::db::{OptionalExtension, Val, like_literal, params};
use crate::store::{Store, now};

/// Days a deleted document stays in the recycle bin.
pub const TRASH_DAYS: i64 = 30;
/// Labels per archive and kind, at most.
pub const MAX_LABELS: i64 = 2000;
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
    /// Only these documents (shared ones).
    pub only: Option<Vec<i64>>,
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

/// `d` is a duplicate: an older document of its archive, not in the bin,
/// has the same file.
const DUP: &str = "EXISTS (SELECT 1 FROM dms_docs o WHERE o.owner_id = d.owner_id AND o.sha256 = d.sha256 AND o.deleted = 0 AND o.id < d.id)";

const DOC_COLS: &str = "d.id, d.owner_id, d.title, d.file_name, d.content_type, d.size, d.sha256, d.created, d.added, d.modified, d.added_by, d.correspondent_id, d.type_id, d.asn, d.note, d.state, d.auto, d.source, d.deleted";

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
        dup_of: 0,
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

impl Store {
    // ---------------------------------------------------------- documents

    pub fn dms_doc(&self, id: i64) -> Result<Option<Doc>> {
        let d = self.db_read().query_row(&format!("SELECT {DOC_COLS} FROM dms_docs d WHERE d.id = ?1"), [id], doc_row).optional()?;
        let Some(d) = d else { return Ok(None) };
        let mut list = [d];
        self.dms_fill_tags(&mut list)?;
        let [d] = list;
        Ok(Some(d))
    }

    pub fn dms_doc_tags(&self, id: i64) -> Result<Vec<i64>> {
        self.db_read().prepare("SELECT tag_id FROM dms_doc_tags WHERE doc_id = ?1 ORDER BY tag_id")?.query_map([id], |r| r.get(0))
    }

    /// The text read from a document.
    pub fn dms_content(&self, id: i64) -> Result<String> {
        Ok(self.db_read().query_row("SELECT content FROM dms_docs WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or_default())
    }

    /// Puts every duplicate of an archive (a document whose file an older
    /// one has too) in the bin; the oldest copy stays. Returns their ids.
    pub fn dms_trash_duplicates(&self, owner: i64) -> Result<Vec<i64>> {
        let ids: Vec<i64> = self.db_read().prepare(&format!("SELECT d.id FROM dms_docs d WHERE d.owner_id = ?1 AND d.deleted = 0 AND {DUP}"))?.query_map([owner], |r| r.get(0))?;
        for id in &ids {
            self.dms_trash(*id, true)?;
        }
        Ok(ids)
    }

    /// File a new document (its text is read afterwards).
    #[allow(clippy::too_many_arguments)]
    pub fn dms_add(&self, owner: i64, by: i64, file_name: &str, content_type: &str, size: i64, sha256: &str, source: &str) -> Result<i64> {
        let name = clean(file_name, 250);
        let title = title_from_name(&name);
        let t = now();
        let id: i64 = self.db().query_row(
            "INSERT INTO dms_docs (owner_id, title, file_name, content_type, size, sha256, created, added, modified, added_by, correspondent_id, type_id, asn, note, content, search, state, auto, source, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7, ?7, ?8, 0, 0, 0, '', '', ?9, 'new', '', ?10, 0) RETURNING id",
            params![owner, &title, &name, content_type, size, sha256, t, by, search_text(&title, &name, "", ""), source],
            |r| r.get(0),
        )?;
        // New documents start in the inbox.
        let inbox: Vec<i64> = self.db_read().prepare("SELECT id FROM dms_labels WHERE owner_id = ?1 AND kind = 'tag' AND inbox = 1")?.query_map([owner], |r| r.get(0))?;
        self.dms_set_tags(id, &inbox)?;
        Ok(id)
    }

    /// Keep the text read from a document, and its date when it has none.
    pub fn dms_set_text(&self, id: i64, content: &str, state: &str) -> Result<()> {
        let Some(d) = self.dms_doc(id)? else { return Ok(()) };
        let content: String = content.chars().take(1_000_000).collect();
        let created = if d.created.is_empty() { dates::find(&content).unwrap_or_default() } else { d.created.clone() };
        self.db().execute(
            "UPDATE dms_docs SET content = ?2, search = ?3, state = ?4, created = ?5 WHERE id = ?1",
            params![id, &content, search_text(&d.title, &d.file_name, &d.note, &content), state, &created],
        )?;
        Ok(())
    }

    pub fn dms_set_tags(&self, id: i64, tags: &[i64]) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM dms_doc_tags WHERE doc_id = ?1", [id])?;
        let mut seen = std::collections::HashSet::new();
        for t in tags {
            if seen.insert(*t) {
                db.execute("INSERT INTO dms_doc_tags (doc_id, tag_id) VALUES (?1, ?2)", params![id, *t])?;
            }
        }
        Ok(())
    }

    /// Change a document. Labels must be the archive's (checked here).
    pub fn dms_update(&self, id: i64, u: &Update) -> Result<Doc> {
        let Some(d) = self.dms_doc(id)? else { bail!("no such document") };
        let labels = self.dms_labels(d.owner_id)?;
        let own = |kind: &str, l: i64| l == 0 || labels.iter().any(|x| x.id == l && x.kind == kind);
        if u.correspondent.is_some_and(|c| !own("correspondent", c)) || u.doc_type.is_some_and(|c| !own("type", c)) || u.tags.as_ref().is_some_and(|t| t.iter().any(|x| !own("tag", *x) || *x == 0)) {
            bail!("unknown label");
        }
        let title = match &u.title {
            Some(t) => {
                let t = clean(t, 200);
                if t.is_empty() {
                    bail!("The document needs a title.");
                }
                t
            }
            None => d.title.clone(),
        };
        let created = match &u.created {
            Some(c) => dates::clean(c).ok_or_else(|| anyhow::anyhow!("invalid date"))?,
            None => d.created.clone(),
        };
        let note = u.note.as_deref().map(|n| clean(n, 20_000)).unwrap_or(d.note.clone());
        let asn = u.asn.unwrap_or(d.asn).max(0);
        if asn > 0 && asn != d.asn {
            let taken: Option<i64> = self.db_read().query_row("SELECT id FROM dms_docs WHERE owner_id = ?1 AND asn = ?2 AND id <> ?3", params![d.owner_id, asn, id], |r| r.get(0)).optional()?;
            if taken.is_some() {
                bail!("This archive serial number is already in use.");
            }
        }
        let content = self.dms_content(id)?;
        self.db().execute(
            "UPDATE dms_docs SET title = ?2, created = ?3, correspondent_id = ?4, type_id = ?5, asn = ?6, note = ?7, search = ?8, modified = ?9 WHERE id = ?1",
            params![id, &title, &created, u.correspondent.unwrap_or(d.correspondent), u.doc_type.unwrap_or(d.doc_type), asn, &note, search_text(&title, &d.file_name, &note, &content), now()],
        )?;
        if let Some(tags) = &u.tags {
            self.dms_set_tags(id, tags)?;
            // Out of the inbox: the assignment counts as checked; how the
            // automatic one did goes into the archive's hit rate.
            let inbox: Vec<i64> = labels.iter().filter(|l| l.inbox).map(|l| l.id).collect();
            let was = d.tags.iter().any(|t| inbox.contains(t));
            let is = tags.iter().any(|t| inbox.contains(t));
            if was && !is {
                let after = self.dms_doc(id)?.unwrap_or(d.clone());
                self.dms_count_review(d.owner_id, &d.auto, &after)?;
            }
        }
        self.dms_doc(id)?.ok_or_else(|| anyhow::anyhow!("no such document"))
    }

    /// Compare what was assigned automatically with what the person kept.
    fn dms_count_review(&self, owner: i64, auto: &Value, doc: &Doc) -> Result<()> {
        let (mut hits, mut misses) = (0i64, 0i64);
        let mut count = |ok: bool| if ok { hits += 1 } else { misses += 1 };
        if let Some(c) = auto.get("correspondent").and_then(Value::as_i64) {
            count(c == doc.correspondent);
        }
        if let Some(c) = auto.get("type").and_then(Value::as_i64) {
            count(c == doc.doc_type);
        }
        for t in auto.get("tags").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64) {
            count(doc.tags.contains(&t));
        }
        if hits + misses > 0 {
            self.db().execute(
                "INSERT INTO dms_models (owner_id, trained, docs, hash, model, hits, misses) VALUES (?1, 0, 0, '', '', ?2, ?3)
                 ON CONFLICT (owner_id) DO UPDATE SET hits = dms_models.hits + ?2, misses = dms_models.misses + ?3",
                params![owner, hits, misses],
            )?;
        }
        Ok(())
    }

    /// The next free archive serial number of an archive.
    pub fn dms_next_asn(&self, owner: i64) -> Result<i64> {
        let m: i64 = self.db_read().query_row("SELECT CAST(COALESCE(MAX(asn), 0) AS BIGINT) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        Ok(m + 1)
    }

    /// Into the recycle bin, or back out of it.
    pub fn dms_trash(&self, id: i64, trash: bool) -> Result<()> {
        self.db().execute("UPDATE dms_docs SET deleted = ?2 WHERE id = ?1", params![id, if trash { now() } else { 0 }])?;
        Ok(())
    }

    /// Delete a document for good (its file is the caller's to remove).
    pub fn dms_purge(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM dms_doc_tags WHERE doc_id = ?1", [id])?;
        db.execute("DELETE FROM dms_shares WHERE doc_id = ?1", [id])?;
        db.execute("DELETE FROM dms_docs WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Documents in recycle bins since before `before`: (owner, id).
    pub fn dms_trashed_before(&self, before: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().prepare("SELECT owner_id, id FROM dms_docs WHERE deleted > 0 AND deleted < ?1")?.query_map([before], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn dms_trashed(&self, owner: i64) -> Result<Vec<i64>> {
        self.db_read().prepare("SELECT id FROM dms_docs WHERE owner_id = ?1 AND deleted > 0")?.query_map([owner], |r| r.get(0))
    }

    /// Storage an archive takes.
    pub fn dms_size(&self, owner: i64) -> Result<i64> {
        self.db_read().query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get(0))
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
        for t in &f.tags {
            w += &format!(" AND d.id IN (SELECT doc_id FROM dms_doc_tags WHERE tag_id = {})", a.add(*t));
        }
        if f.dups {
            w += &format!(" AND {DUP}");
        }
        if f.inbox {
            w += " AND d.id IN (SELECT t.doc_id FROM dms_doc_tags t JOIN dms_labels l ON l.id = t.tag_id WHERE l.inbox = 1)";
        }
        if !f.from.is_empty() {
            w += &format!(" AND d.created <> '' AND d.created >= {}", a.add(f.from.clone()));
        }
        if !f.to.is_empty() {
            w += &format!(" AND d.created <> '' AND d.created <= {}", a.add(f.to.clone()));
        }
        if let Some(only) = &f.only {
            if only.is_empty() {
                return Ok((Vec::new(), 0));
            }
            let list: Vec<String> = only.iter().map(|i| i.to_string()).collect();
            w += &format!(" AND d.id IN ({})", list.join(","));
        }
        let db = self.db_read();
        let total: i64 = db.query_row(&format!("SELECT COUNT(*) FROM dms_docs d WHERE {w}"), a.0.clone(), |r| r.get(0))?;
        let dir = if f.asc { "ASC" } else { "DESC" };
        let order = match f.sort.as_str() {
            "added" => format!("d.added {dir}, d.id {dir}"),
            "title" => format!("LOWER(d.title) {dir}, d.id {dir}"),
            "asn" => format!("d.asn {dir}, d.id {dir}"),
            "correspondent" => format!("(SELECT LOWER(name) FROM dms_labels WHERE id = d.correspondent_id) {dir}, d.id {dir}"),
            _ => format!("CASE WHEN d.created = '' THEN 1 ELSE 0 END, d.created {dir}, d.added {dir}, d.id {dir}"),
        };
        let limit = f.limit.clamp(1, 500);
        let lp = a.add(limit);
        let op = a.add(f.offset.max(0));
        let mut docs: Vec<Doc> = db.query_all(&format!("SELECT {DOC_COLS} FROM dms_docs d WHERE {w} ORDER BY {order} LIMIT {lp} OFFSET {op}"), a.0, doc_row)?;
        drop(db);
        self.dms_fill_tags(&mut docs)?;
        Ok((docs, total))
    }

    fn dms_fill_tags(&self, docs: &mut [Doc]) -> Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = docs.iter().map(|d| d.id.to_string()).collect();
        let pairs: Vec<(i64, i64)> = self.db_read().query_all(&format!("SELECT doc_id, tag_id FROM dms_doc_tags WHERE doc_id IN ({}) ORDER BY tag_id", ids.join(",")), Vec::<Val>::new(), |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut by: HashMap<i64, Vec<i64>> = HashMap::new();
        for (d, t) in pairs {
            by.entry(d).or_default().push(t);
        }
        let older: HashMap<i64, i64> = self
            .db_read()
            .query_all(
                &format!("SELECT d.id, MIN(o.id) FROM dms_docs d JOIN dms_docs o ON o.owner_id = d.owner_id AND o.sha256 = d.sha256 AND o.deleted = 0 AND o.id < d.id WHERE d.id IN ({}) GROUP BY d.id", ids.join(",")),
                Vec::<Val>::new(),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .into_iter()
            .collect();
        for d in docs.iter_mut() {
            d.tags = by.remove(&d.id).unwrap_or_default();
            d.dup_of = older.get(&d.id).copied().unwrap_or(0);
        }
        Ok(())
    }

    /// Documents waiting to be read: (id, owner, state).
    pub fn dms_pending(&self, limit: i64) -> Result<Vec<(i64, i64, String)>> {
        self.db_read().prepare("SELECT id, owner_id, state FROM dms_docs WHERE state <> 'ready' AND deleted = 0 ORDER BY CASE state WHEN 'new' THEN 0 ELSE 1 END, id LIMIT ?1")?.query_map([limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    }

    // ------------------------------------------------------------- labels

    /// An archive's labels, with how many documents carry each.
    pub fn dms_labels(&self, owner: i64) -> Result<Vec<Label>> {
        let db = self.db_read();
        let mut labels: Vec<Label> = db.prepare(&format!("SELECT {LABEL_COLS} FROM dms_labels l WHERE l.owner_id = ?1 ORDER BY LOWER(l.name), l.id"))?.query_map([owner], label_row)?;
        let counts: Vec<(i64, i64)> = db.query_all(
            "SELECT correspondent_id, COUNT(*) FROM dms_docs WHERE owner_id = ?1 AND deleted = 0 GROUP BY correspondent_id
             UNION ALL SELECT type_id, COUNT(*) FROM dms_docs WHERE owner_id = ?1 AND deleted = 0 GROUP BY type_id
             UNION ALL SELECT t.tag_id, COUNT(*) FROM dms_doc_tags t JOIN dms_docs d ON d.id = t.doc_id WHERE d.owner_id = ?1 AND d.deleted = 0 GROUP BY t.tag_id",
            [owner],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut by: HashMap<i64, i64> = HashMap::new();
        for (id, n) in counts {
            if id > 0 {
                *by.entry(id).or_default() += n;
            }
        }
        for l in labels.iter_mut() {
            l.docs = by.get(&l.id).copied().unwrap_or(0);
        }
        Ok(labels)
    }

    pub fn dms_label(&self, id: i64) -> Result<Option<Label>> {
        self.db_read().query_row(&format!("SELECT {LABEL_COLS} FROM dms_labels l WHERE l.id = ?1"), [id], label_row).optional()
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
        if algorithm == "regex" && !matching.is_empty() {
            regex_for(&matching, insensitive).ok_or_else(|| anyhow::anyhow!("The regular expression isn't valid."))?;
        }
        let color: String = color.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '#').take(20).collect();
        let inbox = inbox && kind == "tag";
        let db = self.db();
        let same: Option<i64> = db.query_row("SELECT id FROM dms_labels WHERE owner_id = ?1 AND kind = ?2 AND LOWER(name) = LOWER(?3) AND id <> ?4", params![owner, kind, &name, id], |r| r.get(0)).optional()?;
        if same.is_some() {
            bail!("A label with this name already exists.");
        }
        if id == 0 {
            let n: i64 = db.query_row("SELECT COUNT(*) FROM dms_labels WHERE owner_id = ?1 AND kind = ?2", params![owner, kind], |r| r.get(0))?;
            if n >= MAX_LABELS {
                bail!("This archive has too many labels.");
            }
            return db.query_row(
                "INSERT INTO dms_labels (owner_id, kind, name, color, matching, algorithm, insensitive, inbox) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
                params![owner, kind, &name, &color, &matching, algorithm, insensitive, inbox],
                |r| r.get(0),
            );
        }
        db.execute(
            "UPDATE dms_labels SET name = ?3, color = ?4, matching = ?5, algorithm = ?6, insensitive = ?7, inbox = ?8 WHERE id = ?1 AND owner_id = ?2",
            params![id, owner, &name, &color, &matching, algorithm, insensitive, inbox],
        )?;
        // What is learned may change: learn again.
        db.execute("UPDATE dms_models SET trained = 0 WHERE owner_id = ?1", [owner])?;
        Ok(id)
    }

    /// Delete a label; its documents keep everything else.
    pub fn dms_delete_label(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("UPDATE dms_docs SET correspondent_id = 0 WHERE correspondent_id = ?1", [id])?;
        db.execute("UPDATE dms_docs SET type_id = 0 WHERE type_id = ?1", [id])?;
        db.execute("DELETE FROM dms_doc_tags WHERE tag_id = ?1", [id])?;
        db.execute("UPDATE dms_models SET trained = 0 WHERE owner_id = (SELECT owner_id FROM dms_labels WHERE id = ?1)", [id])?;
        db.execute("DELETE FROM dms_labels WHERE id = ?1", [id])?;
        Ok(())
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
        let archive = self.dms_archive_role(user, doc.owner_id)?;
        // A document in the recycle bin is the archive's alone.
        let single: Option<i64> = if doc.deleted > 0 { None } else { self.db_read().query_row("SELECT can_edit FROM dms_shares WHERE doc_id = ?1 AND user_id = ?2", params![doc.id, user], |r| r.get(0)).optional()? };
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
        let db = self.db();
        let had: Option<i64> = db.query_row("SELECT user_id FROM dms_shares WHERE owner_id = ?1 AND doc_id = ?2 AND user_id = ?3", params![owner, doc, user], |r| r.get(0)).optional()?;
        if had.is_none() {
            let n: i64 = db.query_row("SELECT COUNT(*) FROM dms_shares WHERE owner_id = ?1 AND doc_id = ?2", params![owner, doc], |r| r.get(0))?;
            if n >= MAX_SHARES {
                bail!("This is shared with too many people.");
            }
        }
        db.execute(
            "INSERT INTO dms_shares (owner_id, doc_id, user_id, can_edit, created) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (owner_id, doc_id, user_id) DO UPDATE SET can_edit = excluded.can_edit",
            params![owner, doc, user, can_edit, now()],
        )?;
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

    /// Documents shared with someone one by one (not through a whole
    /// archive they can open anyway).
    pub fn dms_shared_docs(&self, user: i64) -> Result<Vec<i64>> {
        self.db_read()
            .prepare("SELECT s.doc_id FROM dms_shares s JOIN dms_docs d ON d.id = s.doc_id WHERE s.user_id = ?1 AND s.doc_id > 0 AND d.deleted = 0 AND NOT EXISTS (SELECT 1 FROM dms_shares a WHERE a.owner_id = s.owner_id AND a.doc_id = 0 AND a.user_id = ?1)")?
            .query_map([user], |r| r.get(0))
    }

    // ------------------------------------------------------------- models

    /// An archive's learned model, when it has one.
    pub fn dms_model(&self, owner: i64) -> Result<Option<ModelInfo>> {
        self.db_read()
            .query_row("SELECT trained, docs, hash, model, hits, misses FROM dms_models WHERE owner_id = ?1", [owner], |r| {
                Ok(ModelInfo { trained: r.get(0)?, docs: r.get(1)?, hash: r.get(2)?, model: r.get(3)?, hits: r.get(4)?, misses: r.get(5)? })
            })
            .optional()
    }

    fn dms_save_model(&self, owner: i64, docs: i64, hash: &str, model: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO dms_models (owner_id, trained, docs, hash, model, hits, misses) VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)
             ON CONFLICT (owner_id) DO UPDATE SET trained = excluded.trained, docs = excluded.docs, hash = excluded.hash, model = excluded.model",
            params![owner, now(), docs, hash, model],
        )?;
        Ok(())
    }

    /// Whether the archive got its starter set (see `defaults`).
    pub fn dms_seeded(&self, owner: i64) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM dms_seeded WHERE owner_id = ?1", [owner], |r| r.get::<_, i64>(0)).optional()?.is_some())
    }

    pub fn dms_mark_seeded(&self, owner: i64) -> Result<()> {
        self.db().execute("INSERT INTO dms_seeded (owner_id, at) VALUES (?1, ?2) ON CONFLICT (owner_id) DO NOTHING", params![owner, now()])?;
        Ok(())
    }

    /// Archives changed since they were last learned from.
    pub fn dms_stale_archives(&self) -> Result<Vec<i64>> {
        self.db_read()
            .prepare("SELECT d.owner_id FROM dms_docs d LEFT JOIN dms_models m ON m.owner_id = d.owner_id GROUP BY d.owner_id, m.trained HAVING MAX(d.modified) > COALESCE(m.trained, 0)")?
            .query_map([] as [i64; 0], |r| r.get(0))
    }

    /// The documents an archive learns from: out of the inbox, with text or labels.
    fn dms_samples(&self, owner: i64) -> Result<(Vec<learn::Sample>, String)> {
        let db = self.db_read();
        let rows: Vec<(i64, String, String, i64, i64, i64)> = db.query_all(
            "SELECT d.id, d.title, d.content, d.correspondent_id, d.type_id, d.modified FROM dms_docs d WHERE d.owner_id = ?1 AND d.deleted = 0 AND d.state = 'ready'
             AND NOT EXISTS (SELECT 1 FROM dms_doc_tags t JOIN dms_labels l ON l.id = t.tag_id WHERE t.doc_id = d.id AND l.inbox = 1) ORDER BY d.id",
            [owner],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )?;
        let tags: Vec<(i64, i64)> = db.query_all("SELECT t.doc_id, t.tag_id FROM dms_doc_tags t JOIN dms_docs d ON d.id = t.doc_id WHERE d.owner_id = ?1 ORDER BY t.tag_id", [owner], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let labels: Vec<(i64, String, i64)> = db.query_all("SELECT id, algorithm, inbox FROM dms_labels WHERE owner_id = ?1 ORDER BY id", [owner], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        drop(db);
        let mut by: HashMap<i64, Vec<i64>> = HashMap::new();
        for (d, t) in tags {
            by.entry(d).or_default().push(t);
        }
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for (id, algo, inbox) in &labels {
            h.update(format!("l{id}{algo}{inbox};"));
        }
        let samples = rows
            .into_iter()
            .map(|(id, title, content, c, t, modified)| {
                let tags = by.remove(&id).unwrap_or_default();
                h.update(format!("d{id},{modified},{c},{t},{tags:?};"));
                learn::Sample { text: format!("{title}\n{content}"), correspondent: c, doc_type: t, tags }
            })
            .collect();
        Ok((samples, hex::encode(h.finalize())))
    }
}

pub struct ModelInfo {
    pub trained: i64,
    pub docs: i64,
    pub hash: String,
    pub model: String,
    pub hits: i64,
    pub misses: i64,
}

// ------------------------------------------------------------ matching

fn regex_for(pattern: &str, insensitive: bool) -> Option<regex::Regex> {
    regex::RegexBuilder::new(pattern).case_insensitive(insensitive).size_limit(1 << 20).build().ok()
}

/// The words of a label's match text; "quoted phrases" stay together.
fn match_words(m: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, part) in m.split('"').enumerate() {
        if i % 2 == 1 {
            if !part.trim().is_empty() {
                out.push(part.trim().to_string());
            }
        } else {
            out.extend(part.split_whitespace().map(str::to_string));
        }
    }
    out
}

fn word_regex(word: &str, insensitive: bool) -> Option<regex::Regex> {
    let w = regex::escape(word).replace("\\ ", "\\s+").replace(' ', "\\s+");
    regex_for(&format!(r"(?:^|\W){w}(?:$|\W)"), insensitive)
}

/// Levenshtein similarity of two strings, 0..1.
fn similarity(a: &[char], b: &[char]) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + (ca != cb) as usize).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    1.0 - prev[b.len()] as f32 / a.len().max(b.len()) as f32
}

/// Whether a phrase occurs nearly as written (OCR errors, spelling): some
/// run of as many words in the text is at least 85 % alike.
fn fuzzy(phrase: &str, text: &str) -> bool {
    let norm = |s: &str| learn::words(s);
    let p = norm(phrase);
    if p.is_empty() {
        return false;
    }
    let want: Vec<char> = p.join(" ").chars().collect();
    let words = norm(text);
    let n = p.len();
    if words.len() < n {
        return similarity(&want, &words.join(" ").chars().collect::<Vec<_>>()) >= 0.85;
    }
    words.windows(n).take(50_000).any(|w| {
        let got: Vec<char> = w.join(" ").chars().collect();
        (got.len() as isize - want.len() as isize).unsigned_abs() <= want.len() / 4 + 1 && similarity(&want, &got) >= 0.85
    })
}

/// Whether a label's rule finds it in a text (never for "auto" and "none").
pub fn rule_matches(l: &Label, text: &str) -> bool {
    let m = l.matching.trim();
    if m.is_empty() {
        return false;
    }
    match l.algorithm.as_str() {
        "any" => match_words(m).iter().any(|w| word_regex(w, l.insensitive).is_some_and(|r| r.is_match(text))),
        "all" => {
            let w = match_words(m);
            !w.is_empty() && w.iter().all(|w| word_regex(w, l.insensitive).is_some_and(|r| r.is_match(text)))
        }
        "literal" => word_regex(m, l.insensitive).is_some_and(|r| r.is_match(text)),
        "regex" => regex_for(m, l.insensitive).is_some_and(|r| r.is_match(text)),
        "fuzzy" => fuzzy(m, text),
        _ => false,
    }
}

/// Whether the archive assigns from what it learned: then start words are
/// no longer used. A label nobody gave to the checked documents is then
/// left out on purpose, so its start words must not bring it back (a
/// payslip mentions "Steuer" and "Krankenversicherung" without being about
/// taxes or health).
fn learning(model: Option<&learn::Model>) -> bool {
    model.is_some_and(|m| (m.docs as usize) >= learn::MIN_DOCS)
}

/// How well the start words of a learned label fit a text (until the
/// archive has learned): how many of them occur, and where the first one is
/// (earlier is better). `None` when none occurs.
fn start_words(l: &Label, text: &str) -> Option<(usize, usize)> {
    let mut hits = 0;
    let mut first = usize::MAX;
    for w in match_words(l.matching.trim()) {
        if let Some(m) = word_regex(&w, l.insensitive).and_then(|r| r.find(text)) {
            hits += 1;
            first = first.min(m.start());
        }
    }
    (hits > 0).then_some((hits, first))
}

/// Assign labels to a document that has none of that kind yet: by rules
/// first, then by what was learned, and until the archive has learned
/// by the start words of its learned labels. Records what was assigned.
pub fn classify(store: &Store, doc_id: i64, model: Option<&learn::Model>) -> Result<()> {
    let Some(d) = store.dms_doc(doc_id)? else { return Ok(()) };
    let labels = store.dms_labels(d.owner_id)?;
    let text = format!("{}\n{}", d.title, store.dms_content(doc_id)?);
    let prediction = model.map(|m| m.predict(&text)).unwrap_or_default();
    let mut auto = serde_json::Map::new();
    let mut how = serde_json::Map::new();
    let mut score = serde_json::Map::new();
    let pick = |kind: &str, learned: Option<learn::Pick>| -> Option<(i64, &'static str, f32)> {
        let by_rule = labels.iter().filter(|l| l.kind == kind && !matches!(l.algorithm.as_str(), "auto" | "none")).find(|l| rule_matches(l, &text));
        if let Some(l) = by_rule {
            return Some((l.id, "rule", 1.0));
        }
        if let Some(p) = learned
            && labels.iter().any(|l| l.id == p.id && l.kind == kind && l.algorithm == "auto")
        {
            return Some((p.id, "learned", p.score));
        }
        labels
            .iter()
            .filter(|l| l.kind == kind && l.algorithm == "auto" && !l.matching.trim().is_empty() && !learning(model))
            .filter_map(|l| start_words(l, &text).map(|fit| (l, fit)))
            .max_by(|(_, a), (_, b)| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
            .map(|(l, _)| (l.id, "hint", 1.0))
    };
    let mut u = Update::default();
    if d.correspondent == 0 && let Some((id, h, s)) = pick("correspondent", prediction.correspondent) {
        u.correspondent = Some(id);
        auto.insert("correspondent".into(), json!(id));
        how.insert("correspondent".into(), json!(h));
        score.insert("correspondent".into(), json!((s * 100.0).round()));
    }
    if d.doc_type == 0 && let Some((id, h, s)) = pick("type", prediction.doc_type) {
        u.doc_type = Some(id);
        auto.insert("type".into(), json!(id));
        how.insert("type".into(), json!(h));
        score.insert("type".into(), json!((s * 100.0).round()));
    }
    let mut tags = d.tags.clone();
    let mut added = Vec::new();
    for l in labels.iter().filter(|l| l.kind == "tag" && !l.inbox) {
        if tags.contains(&l.id) {
            continue;
        }
        let hit = match l.algorithm.as_str() {
            "auto" => prediction.tags.iter().find(|p| p.id == l.id).map(|p| ("learned", p.score)).or_else(|| {
                (!l.matching.trim().is_empty() && !learning(model) && start_words(l, &text).is_some()).then_some(("hint", 1.0))
            }),
            "none" => None,
            _ => rule_matches(l, &text).then_some(("rule", 1.0)),
        };
        if let Some((h, s)) = hit {
            tags.push(l.id);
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
    // Assigned automatically, the document still waits in the inbox for a
    // person to check it; its modification time stays (nothing was learned).
    let db = store.db();
    db.execute(
        "UPDATE dms_docs SET correspondent_id = ?2, type_id = ?3, auto = ?4 WHERE id = ?1",
        params![doc_id, u.correspondent.unwrap_or(d.correspondent), u.doc_type.unwrap_or(d.doc_type), Value::Object(auto).to_string()],
    )?;
    drop(db);
    if !added.is_empty() {
        store.dms_set_tags(doc_id, &tags)?;
    }
    Ok(())
}

/// Learn from an archive again when its documents changed. Returns the
/// model (also when unchanged).
pub fn train(store: &Store, owner: i64, force: bool) -> Result<Option<learn::Model>> {
    let (samples, hash) = store.dms_samples(owner)?;
    let current = store.dms_model(owner)?;
    if !force && let Some(m) = &current && m.hash == hash && !m.model.is_empty() {
        // Nothing new: only note that it is up to date.
        store.db().execute("UPDATE dms_models SET trained = ?2 WHERE owner_id = ?1", params![owner, now()])?;
        return Ok(serde_json::from_str(&m.model).ok());
    }
    let labels = store.dms_labels(owner)?;
    let auto = |kind: &str| -> Vec<i64> { labels.iter().filter(|l| l.kind == kind && l.algorithm == "auto" && !l.inbox).map(|l| l.id).collect() };
    let model = learn::Model::train(&samples, &auto("correspondent"), &auto("type"), &auto("tag"));
    let text = model.as_ref().map(|m| serde_json::to_string(m).unwrap_or_default()).unwrap_or_default();
    store.dms_save_model(owner, samples.len() as i64, &hash, &text)?;
    Ok(model)
}

/// The loaded model of an archive.
pub fn model(store: &Store, owner: i64) -> Option<learn::Model> {
    let m = store.dms_model(owner).ok()??;
    if m.model.is_empty() {
        return None;
    }
    serde_json::from_str(&m.model).ok()
}

/// How far an archive has learned, for the app.
pub fn learning_json(store: &Store, owner: i64) -> Value {
    let info = store.dms_model(owner).ok().flatten();
    let model = info.as_ref().and_then(|m| (!m.model.is_empty()).then(|| serde_json::from_str::<learn::Model>(&m.model).ok()).flatten());
    let group = |g: Option<&learn::Group>| g.map(|g| json!({ "labels": g.classes.len(), "accuracy": if g.accuracy < 0.0 { Value::Null } else { json!((g.accuracy * 100.0).round()) }, "checked": g.checked })).unwrap_or(Value::Null);
    let pending: i64 = store.db_read().query_row("SELECT COUNT(*) FROM dms_docs WHERE owner_id = ?1 AND state <> 'ready' AND deleted = 0", [owner], |r| r.get(0)).unwrap_or(0);
    json!({
        "trained": info.as_ref().map(|m| m.trained).unwrap_or(0),
        "docs": info.as_ref().map(|m| m.docs).unwrap_or(0),
        "minDocs": learn::MIN_DOCS,
        "active": model.is_some(),
        "vocabulary": model.as_ref().map(|m| m.vocab.len()).unwrap_or(0),
        "correspondent": group(model.as_ref().map(|m| &m.correspondent)),
        "type": group(model.as_ref().map(|m| &m.doc_type)),
        "tags": group(model.as_ref().map(|m| &m.tags)),
        "hits": info.as_ref().map(|m| m.hits).unwrap_or(0),
        "misses": info.as_ref().map(|m| m.misses).unwrap_or(0),
        "pending": pending,
        "ocr": extract::ocr_available(),
    })
}

// --------------------------------------------------------------- files

pub fn dir(app: &crate::app::App) -> PathBuf {
    app.cfg.data_dir.join("dms")
}

pub fn file_path(app: &crate::app::App, owner: i64, id: i64) -> PathBuf {
    dir(app).join(owner.to_string()).join(id.to_string())
}

pub fn thumb_path(app: &crate::app::App, id: i64) -> PathBuf {
    dir(app).join("thumbs").join(format!("{id}.png"))
}

/// Remove a document with its file and preview.
pub fn purge(app: &crate::app::App, owner: i64, id: i64) -> Result<()> {
    app.store.dms_purge(id)?;
    let _ = std::fs::remove_file(file_path(app, owner, id));
    let _ = std::fs::remove_file(thumb_path(app, id));
    let _ = std::fs::remove_file(thumb_path(app, id).with_extension("fail"));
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
    let work = dir(app).join("work").join(id.to_string());
    let (text, wants_ocr) = extract::text_of(&path, name, &content_type, false, &work);
    let _ = app.store.dms_set_text(id, &text, if wants_ocr { "ocr" } else { "ready" });
    if !wants_ocr {
        let m = model(&app.store, owner);
        let _ = classify(&app.store, id, m.as_ref());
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
/// from archives that changed, empty old recycle bins. Blocking.
pub fn work(app: &crate::app::App) -> usize {
    let mut done = 0;
    let started = std::time::Instant::now();
    for (id, owner, state) in app.store.dms_pending(20).unwrap_or_default() {
        if started.elapsed() > std::time::Duration::from_secs(120) {
            break;
        }
        let Ok(Some(d)) = app.store.dms_doc(id) else { continue };
        let work = dir(app).join("work").join(id.to_string());
        // One document that can't be read doesn't keep the others waiting.
        let read = || {
            let _tries = crate::services::Tries::start(&app.cfg.data_dir, &format!("document-{id}"))?;
            Some(extract::text_of(&file_path(app, owner, id), &d.file_name, &d.content_type, state == "ocr", &work).0)
        };
        let text = crate::services::held("reading a document", read).flatten().unwrap_or_default();
        if app.store.dms_set_text(id, &text, "ready").is_ok() {
            let assign = || {
                let m = model(&app.store, owner);
                let _ = classify(&app.store, id, m.as_ref());
            };
            crate::services::held("assigning a document", assign);
            done += 1;
        }
    }
    for owner in app.store.dms_stale_archives().unwrap_or_default() {
        crate::services::held("learning from an archive", || train(&app.store, owner, false).is_ok());
    }
    for (owner, id) in app.store.dms_trashed_before(now() - TRASH_DAYS * 86400).unwrap_or_default() {
        let _ = purge(app, owner, id);
    }
    // Files of accounts that were deleted.
    for e in std::fs::read_dir(dir(app)).into_iter().flatten().flatten() {
        if let Some(owner) = e.file_name().to_str().and_then(|n| n.parse::<i64>().ok())
            && matches!(app.store.user(owner), Ok(None))
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    done
}

/// Runs the background work: after each new document, and every few minutes.
pub async fn run(app: crate::app::Shared) {
    loop {
        let a = app.clone();
        if crate::features::on(&app, "dms") {
            let _ = tokio::task::spawn_blocking(move || work(&a)).await;
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(300), notify().notified()).await;
    }
}

#[cfg(test)]
mod tests;
