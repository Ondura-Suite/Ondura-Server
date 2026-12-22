//! Opening, saving and creating files edited in the browser (see `office`).
//!
//! When a file is opened, a copy of it is kept beside the session
//! (`<data_dir>/office/<doc>.xlsx`, whatever the format); writing back starts
//! from that copy, so everything the editor doesn't hold stays in the file
//! (see `xlsxkeep`, `docxfile`, `pdfedit`). For PDF files the pictures of the
//! pages and the word positions are made from it too, and kept beside it
//! (`<doc>-…`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};

use super::drive_api::{file_path, file_changed, over_quota, role_at, snapshot_version, store_new_file};
use super::{bad, internal, not_found, parse, ApiResult};
use crate::app::Shared;
use crate::office::{format_of, signature};
use crate::sheetfile::{read_csv, read_xlsx, write_xlsx, Book};
use crate::store::User;

/// One write-back at a time, so two people's saves don't interleave.
static WRITING: Mutex<()> = Mutex::new(());

/// The copy of the file as it was when the session started.
fn original_path(app: &Shared, doc: i64) -> PathBuf {
    app.cfg.data_dir.join("office").join(format!("{doc}.xlsx"))
}

/// Remove the kept copies of documents that are gone, with what was made from them.
pub(crate) fn forget_originals(app: &Shared, docs: &[i64]) {
    let dir = app.cfg.data_dir.join("office");
    let names: Vec<String> = std::fs::read_dir(&dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    for d in docs {
        let _ = std::fs::remove_file(original_path(app, *d));
        let prefix = format!("{d}-");
        for n in names.iter().filter(|n| n.starts_with(&prefix)) {
            let _ = std::fs::remove_file(dir.join(n));
        }
    }
}

/// Pictures added to a document in the editor (see `upload`), by name.
fn uploads_of(app: &Shared, doc: i64) -> impl Fn(&str) -> Option<Vec<u8>> + use<> {
    let dir = app.cfg.data_dir.join("office");
    move |name: &str| {
        if name.contains(['/', '\\']) || name.starts_with('.') {
            return None;
        }
        std::fs::read(dir.join(format!("{doc}-{name}"))).ok()
    }
}

/// Largest file opened for editing.
const MAX_FILE: u64 = 50 * 1024 * 1024;
/// A file written within this many seconds isn't kept as a version again.
const VERSION_GAP: i64 = 600;
/// Most UTF-16 units of a document (see `collab::docstore`).
const MAX_TEXT: usize = 1_900_000;

const XLSX_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const DOCX_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const PPTX_TYPE: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const ODS_TYPE: &str = "application/vnd.oasis.opendocument.spreadsheet";

#[derive(Deserialize)]
struct ItemRef {
    item: i64,
}

/// Who is working on a file: an account, or a guest on a share link
/// (`/cloud/shared/<token>/office/…`), whose changes count as the link
/// creator's.
pub enum Who<'a> {
    User(&'a User),
    Guest(&'a str),
}

impl Who<'_> {
    /// Whether the file may be opened (`Some`) and changed (`true`).
    fn may(&self, app: &Shared, item: i64, doc: i64) -> Option<bool> {
        match self {
            Who::User(u) => app.store.doc_access(u.id, doc).ok().flatten().map(|a| a.write),
            Who::Guest(token) => super::drive_api::link_file_access(app, token, item).map(|(w, _)| w),
        }
    }
    fn user(&self) -> Option<&User> {
        match self {
            Who::User(u) => Some(u),
            Who::Guest(_) => None,
        }
    }
}

fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name)
}

/// `POST /cloud/office/open {item}` — the document to edit a file in,
/// read from the file unless it is already open and unchanged.
/// The lock that runs the opens of one file one after the other.
fn open_lock(item: i64) -> std::sync::Arc<Mutex<()>> {
    use std::sync::{Arc, OnceLock, Weak};
    static LOCKS: OnceLock<Mutex<HashMap<i64, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut m = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = m.get(&item).and_then(Weak::upgrade) {
        return l;
    }
    m.retain(|_, w| w.strong_count() > 0);
    let l = Arc::new(Mutex::new(()));
    m.insert(item, Arc::downgrade(&l));
    l
}

pub fn open(app: &Shared, who: &Who, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" || app.store.is_trashed(it.id).map_err(internal)? {
        return Err(not_found());
    }
    let by = match who {
        Who::User(user) => {
            role_at(app, user, it.drive_id, Some(it.id))?;
            user.id
        }
        Who::Guest(token) => super::drive_api::link_file_access(app, token, it.id).ok_or_else(not_found)?.1,
    };
    let Some(format) = format_of(&it.name) else { return Err(bad("This kind of file can't be edited in the browser.")) };
    if format == "pdf" && !crate::thumbs::have_pdftoppm() {
        return Err(bad("PDF files can't be shown here: poppler-utils is not installed on the server."));
    }
    let path = file_path(app, it.drive_id, it.id);
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_FILE {
        return Err(bad("The file is too large to edit in the browser."));
    }
    // Two opens of one file at once (two people, or a page asking twice)
    // must end on the same document: the second waits for the first.
    let lock = open_lock(it.id);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    let data = std::fs::read(&path).unwrap_or_default();
    let sig = signature(&data);
    let before = app.store.office_session(it.id).map_err(internal)?;
    let current = before.clone().filter(|s| s.sig == sig && app.store.doc(s.doc_id).ok().flatten().is_some());
    let doc = match current {
        Some(s) => s.doc_id,
        None => {
            // An empty Word file (made elsewhere) starts as a new document.
            let data = if format == "docx" && data.is_empty() { crate::docxfile::empty_docx() } else { data };
            let data = if format == "pptx" && data.is_empty() { crate::pptxfile::empty_pptx() } else { data };
            // A presentation edited as itself goes through the slide editor's
            // model; the copy kept for writing is that pptx (pictures come
            // from it, and the file's masters are kept in it).
            let mut odp_text: Option<String> = None;
            let data = if format != "odp" {
                data
            } else if data.is_empty() {
                crate::pptxfile::empty_pptx()
            } else if !crate::odpwrite::odp_keeps(&data) {
                return Err((StatusCode::CONFLICT, "This file has parts the editor can't keep; edit a copy instead.".into()));
            } else {
                let (pptx, text) = crate::odf::odp_session(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?;
                odp_text = Some(text);
                pptx
            };
            let text = if let Some(t) = odp_text.take() {
                t
            } else if format == "whiteboard" {
                crate::whiteboard::session_text(&data)
            } else if format == "pptx" || format == "odp" {
                crate::pptxfile::read_pptx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?
            } else if format == "pdf" {
                crate::pdfedit::read_pdf(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?
            } else if format == "odt" {
                // Only files the editor holds completely are edited as themselves.
                if !data.is_empty() && !crate::odf::odt_keeps(&data) {
                    return Err((StatusCode::CONFLICT, "This file has parts the editor can't keep; edit a copy instead.".into()));
                }
                if data.is_empty() { crate::docxfile::read_docx(&crate::docxfile::empty_docx()) } else { crate::odf::odt_session_text(&data) }.map_err(|e| bad(format!("The file can't be read: {e}")))?
            } else if format == "docx" {
                crate::docxfile::read_docx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?
            } else {
                let book = if data.is_empty() {
                    Book::empty("Sheet1")
                } else if format == "ods" {
                    // Only files the editor holds completely are edited as themselves.
                    if !crate::odswrite::ods_keeps(&data) {
                        return Err((StatusCode::CONFLICT, "This file has parts the editor can't keep; edit a copy instead.".into()));
                    }
                    crate::odf::read_ods(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?.0
                } else if format == "csv" {
                    read_csv(&data, file_stem(&it.name)).map_err(|e| bad(format!("The file can't be read: {e}")))?
                } else {
                    read_xlsx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?
                };
                // Charts the editor can change come in as its own.
                let mut book = book;
                if format == "xlsx" {
                    book.own_charts = true;
                    for (sid, charts) in crate::sheetlook::editable_charts(&data) {
                        if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
                            sh.charts = charts;
                        }
                    }
                    // Pivot tables, when each is of the kind the editor keeps.
                    if crate::sheetpivot::can_own(&data) {
                        book.own_pivots = true;
                        for (sid, list) in crate::sheetpivot::file_pivots(&data) {
                            if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
                                sh.pivots = list;
                            }
                        }
                    }
                    // Notes too, when the file's note drawings hold nothing else.
                    if crate::sheetnotes::can_own(&data) {
                        book.own_notes = true;
                        for (sid, notes) in crate::sheetnotes::file_notes(&data) {
                            if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
                                sh.notes = notes;
                            }
                        }
                    }
                }
                book.to_text()
            };
            if text.encode_utf16().count() > MAX_TEXT {
                return Err(bad("The file is too large to edit in the browser."));
            }
            let doc = app.store.start_office_session(it.id, by, &it.name, &text, &sig).map_err(internal)?;
            if let Some(old) = before {
                forget_originals(app, &[old.doc_id]);
            }
            if format != "csv" && !data.is_empty() {
                let path = original_path(app, doc);
                if std::fs::create_dir_all(path.parent().unwrap_or(&path)).and_then(|_| std::fs::write(&path, &data)).is_err() {
                    tracing::warn!("could not keep a copy of {} for writing back", it.name);
                }
            }
            doc
        }
    };
    let write = who.may(app, it.id, doc).ok_or_else(not_found)?;
    // Changes not in the file yet (someone left before they were written):
    // the editor writes them right away.
    let sess = app.store.office_session(it.id).map_err(internal)?;
    let unsaved = sess.is_some_and(|s| app.store.doc(doc).ok().flatten().is_some_and(|d| d.revision > s.saved_rev));
    Ok(json!({ "doc": doc, "item": it.id, "drive": it.drive_id, "parent": it.parent_id, "name": it.name, "format": format, "canWrite": write, "unsaved": unsaved }))
}

#[derive(Deserialize)]
struct SaveBody {
    item: i64,
    doc: i64,
    rev: i64,
    /// What formulas came to: sheet id → cell → value.
    #[serde(default)]
    values: HashMap<String, HashMap<String, Value>>,
    /// The whole file, for formats the browser writes itself (csv).
    #[serde(default)]
    text: Option<String>,
}

/// `POST /cloud/office/save` — write a revision of the document to the file.
/// Answers `saved`, or `stale` (the document moved on; the newest revision
/// gets saved later) or `conflict` (the file was changed elsewhere).
pub fn save(app: &Shared, who: &Who, body: &Bytes) -> ApiResult {
    let b: SaveBody = parse(body)?;
    let sess = app.store.office_session(b.item).map_err(internal)?.ok_or_else(not_found)?;
    let write = who.may(app, b.item, sess.doc_id).ok_or_else(not_found)?;
    if sess.doc_id != b.doc {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    if !write {
        return Err((StatusCode::FORBIDDEN, "You can't change this file.".into()));
    }
    let by = match who {
        Who::User(u) => u.id,
        Who::Guest(token) => super::drive_api::link_file_access(app, token, b.item).map(|(_, by)| by).unwrap_or(0),
    };
    write_back(app, who.user(), by, b.item, b.doc, b.rev, &b.values, b.text)
}

/// Write revision `rev` of a file's document to the file. Answers `saved`,
/// `stale` (the document moved on) or `conflict` (the file changed elsewhere).
#[allow(clippy::too_many_arguments)]
fn write_back(app: &Shared, user: Option<&User>, by: i64, item: i64, doc: i64, rev: i64, values: &HashMap<String, HashMap<String, Value>>, text: Option<String>) -> ApiResult {
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let sess = app.store.office_session(item).map_err(internal)?.ok_or_else(not_found)?;
    if sess.doc_id != doc {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    let doc = app.store.doc(sess.doc_id).map_err(internal)?.ok_or_else(not_found)?;
    if rev != doc.revision {
        return Ok(json!({ "saved": false, "stale": true }));
    }
    if rev == sess.saved_rev {
        return Ok(json!({ "saved": true }));
    }
    let path = file_path(app, it.drive_id, it.id);
    let old = std::fs::read(&path).unwrap_or_default();
    if signature(&old) != sess.sig {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    let book = Book::parse(&doc.content);
    let data = match format_of(&it.name) {
        Some("docx") => {
            let orig = std::fs::read(original_path(app, doc.id)).unwrap_or_else(|_| crate::docxfile::empty_docx());
            let uploads = uploads_of(app, doc.id);
            crate::docxfile::write_with(&orig, &doc.content, &uploads).map_err(|e| internal(e.context("writing the document")))?
        }
        Some("pptx") => {
            let orig = std::fs::read(original_path(app, doc.id)).unwrap_or_else(|_| crate::pptxfile::empty_pptx());
            let uploads = uploads_of(app, doc.id);
            crate::pptxfile::write_onto(&orig, &doc.content, &uploads).map_err(|e| bad(format!("The file can't be written: {e}")))?
        }
        Some("pdf") => {
            let orig = std::fs::read(original_path(app, doc.id)).map_err(|e| internal(e.into()))?;
            let uploads = uploads_of(app, doc.id);
            crate::pdfedit::write_with(&orig, &doc.content, &uploads).map_err(|e| bad(format!("The file can't be written: {e}")))?
        }
        Some("odp") => {
            let orig = std::fs::read(original_path(app, doc.id)).unwrap_or_else(|_| crate::pptxfile::empty_pptx());
            let zip = crate::zipread::Archive::open(&orig).map_err(|e| internal(e.context("reading the presentation")))?;
            let uploads = uploads_of(app, doc.id);
            let picture = |src: &str| match src.strip_prefix("upload:") {
                Some(name) => uploads(name),
                None => zip.read(src).ok().flatten(),
            };
            crate::odpwrite::write_odp(&doc.content, &picture).map_err(|e| bad(format!("The file can't be written: {e}")))?
        }
        Some("odt") => {
            // Pictures come from the opened file or from uploads in the editor.
            let orig = std::fs::read(original_path(app, doc.id)).unwrap_or_default();
            let zip = crate::zipread::Archive::open(&orig).ok();
            let uploads = uploads_of(app, doc.id);
            let picture = |src: &str| match src.strip_prefix("upload:") {
                Some(name) => uploads(name),
                None if src.starts_with("Pictures/") || src == "meta.xml" => zip.as_ref().and_then(|z| z.read(src).ok().flatten()),
                None => None,
            };
            crate::odtwrite::write_odt(&doc.content, &picture).map_err(|e| internal(e.context("writing the document")))?
        }
        Some("whiteboard") => doc.content.clone().into_bytes(),
        Some("ods") => crate::odswrite::write_ods(&book, values).map_err(|e| internal(e.context("writing the spreadsheet")))?,
        Some("csv") => match text {
            Some(t) => t.into_bytes(),
            None => csv_from_inputs(&book, &old).into_bytes(),
        },
        Some(_) => match std::fs::read(original_path(app, doc.id)) {
            Ok(orig) => match crate::xlsxkeep::write_onto_with(&orig, &book, values, &uploads_of(app, doc.id)) {
                Ok(d) => d,
                Err(e) => {
                    // Never lose the edit: without the file's extras rather than not at all.
                    tracing::warn!("writing {} onto the original failed ({e:#}); writing it plain", it.name);
                    write_xlsx(&book, values)
                }
            },
            Err(_) => write_xlsx(&book, values),
        },
        None => return Err(bad("This kind of file can't be edited in the browser.")),
    };
    if user.map_or_else(|| super::drive_api::guest_over_quota(app, it.drive_id, old.len() as i64, data.len() as i64), |u| over_quota(app, u, it.drive_id, old.len() as i64, data.len() as i64)) {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into()));
    }
    // What the editor wrote is scanned like any stored file.
    let who = user.map_or_else(|| "(browser editor)".to_string(), |u| u.email.clone());
    crate::antivirus::check_file(app, &who, &it.name, &data).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    // Keep what was there before a round of editing as a version.
    if sess.saved_at < crate::store::now() - VERSION_GAP {
        snapshot_version(app, it.drive_id, it.id, by);
    }
    let ctype = if it.content_type.is_empty() || it.content_type == "application/octet-stream" { match format_of(&it.name) { Some("xlsx") => XLSX_TYPE, Some("docx") => DOCX_TYPE, Some("pdf") => "application/pdf", Some("pptx") => PPTX_TYPE, Some("ods") => ODS_TYPE, Some("odt") => "application/vnd.oasis.opendocument.text", Some("odp") => "application/vnd.oasis.opendocument.presentation", Some("whiteboard") => crate::whiteboard::CONTENT_TYPE, _ => "text/csv" } } else { it.content_type.as_str() };
    app.store.set_file_meta(it.id, data.len() as i64, ctype, by).map_err(internal)?;
    std::fs::write(&path, &data).map_err(|e| internal(e.into()))?;
    app.store.office_saved(it.id, &signature(&data), rev).map_err(internal)?;
    file_changed(app, it.id, user);
    Ok(json!({ "saved": true }))
}

/// A csv file from the typed inputs of the first sheet (formulas as typed),
/// with the separator the file had.
fn csv_from_inputs(book: &Book, old: &[u8]) -> String {
    let first = String::from_utf8_lossy(old).lines().next().unwrap_or("").to_string();
    let sep = if first.matches(';').count() > first.matches(',').count() { ';' } else { ',' };
    let Some(sh) = book.sheets.first() else { return String::new() };
    let (mut mr, mut mc) = (None::<u32>, 0u32);
    for (r, c) in sh.cells.keys() {
        mr = Some(mr.map_or(*r, |m| m.max(*r)));
        mc = mc.max(*c);
    }
    let Some(mr) = mr else { return String::new() };
    let mut out = String::new();
    for r in 0..=mr {
        let row: Vec<String> = (0..=mc)
            .map(|c| {
                let v = sh.cells.get(&(r, c)).map(|x| x.raw.strip_prefix('\'').unwrap_or(&x.raw).to_string()).unwrap_or_default();
                if v.contains(sep) || v.contains('"') || v.contains('\n') { format!("\"{}\"", v.replace('"', "\"\"")) } else { v }
            })
            .collect();
        out.push_str(&row.join(&sep.to_string()));
        out.push_str("\r\n");
    }
    out
}

/// Write documents nobody saved (the editor was closed before its write)
/// once they've been quiet for two minutes. Formula results aren't known
/// here; Excel and LibreOffice calculate them on opening.
pub(crate) fn save_idle(app: &Shared) {
    let Ok(sessions) = app.store.office_sessions() else { return };
    let now = crate::store::now();
    for s in sessions {
        let Ok(Some((rev, updated, owner))) = app.store.doc(s.doc_id).map(|d| d.map(|d| (d.revision, doc_updated(app, d.id), d.owner_id))) else { continue };
        if rev <= s.saved_rev || updated > now - 120 {
            continue;
        }
        let user = app.store.user(owner).ok().flatten();
        match write_back(app, None, user.as_ref().map(|u| u.id).unwrap_or(0), s.item_id, s.doc_id, rev, &HashMap::new(), None) {
            Ok(v) if v["saved"] == true => tracing::info!(item = s.item_id, "unsaved changes written to the file"),
            Ok(v) => tracing::debug!(item = s.item_id, "not written: {v}"),
            Err((_, e)) => tracing::warn!(item = s.item_id, "writing unsaved changes failed: {e}"),
        }
    }
}

fn doc_updated(app: &Shared, doc: i64) -> i64 {
    app.store.doc_updated(doc).ok().flatten().unwrap_or(0)
}

#[derive(Deserialize)]
struct NewBody {
    drive: i64,
    parent: Option<i64>,
    name: String,
    #[serde(default)]
    sheet: Option<String>,
    /// "sheet" (default), "text" or "slides".
    #[serde(default)]
    kind: Option<String>,
}

/// `POST /cloud/office/new {drive, parent, name, sheet, kind}` — a new empty
/// workbook (xlsx) or, with `kind: "text"`, Word document (docx) or, with
/// `kind: "slides"`, presentation (pptx) in a folder.
pub fn create(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NewBody = parse(body)?;
    if b.kind.as_deref() == Some("pdf") {
        let name = b.name.trim();
        let name = if name.is_empty() { "Document" } else { name };
        let name = if format_of(name) == Some("pdf") { name.to_string() } else { format!("{name}.pdf") };
        let (w, h) = crate::pdfedit::create::A4;
        let id = store_new_file(app, user, b.drive, b.parent, &name, "application/pdf", &crate::pdfedit::create::blank(w, h))?;
        return Ok(json!({ "item": id }));
    }
    if b.kind.as_deref() == Some("whiteboard") {
        let name = b.name.trim();
        let name = if name.is_empty() { "Whiteboard" } else { name };
        let name = if format_of(name) == Some("whiteboard") { name.to_string() } else { format!("{name}.whiteboard") };
        let id = store_new_file(app, user, b.drive, b.parent, &name, crate::whiteboard::CONTENT_TYPE, &crate::whiteboard::empty())?;
        return Ok(json!({ "item": id }));
    }
    if b.kind.as_deref() == Some("slides") {
        let name = b.name.trim();
        let name = if name.is_empty() { "Presentation" } else { name };
        let name = if format_of(name) == Some("pptx") { name.to_string() } else { format!("{name}.pptx") };
        let id = store_new_file(app, user, b.drive, b.parent, &name, PPTX_TYPE, &crate::pptxfile::empty_pptx())?;
        return Ok(json!({ "item": id }));
    }
    if b.kind.as_deref() == Some("text") {
        let name = b.name.trim();
        let name = if name.is_empty() { "Document" } else { name };
        let name = if format_of(name) == Some("docx") { name.to_string() } else { format!("{name}.docx") };
        let id = store_new_file(app, user, b.drive, b.parent, &name, DOCX_TYPE, &crate::docxfile::empty_docx())?;
        return Ok(json!({ "item": id }));
    }
    let name = b.name.trim();
    let name = if name.is_empty() { "Book" } else { name };
    let name = if format_of(name) == Some("xlsx") { name.to_string() } else { format!("{name}.xlsx") };
    let sheet = b.sheet.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Sheet1");
    let data = write_xlsx(&Book::empty(sheet), &HashMap::new());
    let id = store_new_file(app, user, b.drive, b.parent, &name, XLSX_TYPE, &data)?;
    Ok(json!({ "item": id }))
}

#[derive(Deserialize)]
struct RevisionsBody {
    item: i64,
    doc: i64,
    rev: i64,
    accept: bool,
    /// Just this change (its id), not all.
    #[serde(default)]
    id: Option<String>,
}

/// `POST /cloud/office/revisions {item, doc, rev, accept, id?}` — accept or
/// reject all tracked changes of an open Word file (or the one with `id`): what was edited so far
/// is written first, the file before keeps as a version, and the answer is
/// the new session (as `open`), which everyone then reopens.
pub fn revisions(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: RevisionsBody = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    let odt = match format_of(&it.name) {
        Some("docx") => false,
        Some("odt") => true,
        _ => return Err(bad("Only text documents have tracked changes here.")),
    };
    let sess = app.store.office_session(b.item).map_err(internal)?.ok_or_else(not_found)?;
    let write = Who::User(user).may(app, b.item, sess.doc_id).ok_or_else(not_found)?;
    if sess.doc_id != b.doc {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    if !write {
        return Err((StatusCode::FORBIDDEN, "You can't change this file.".into()));
    }
    let saved = write_back(app, Some(user), user.id, b.item, b.doc, b.rev, &HashMap::new(), None)?;
    if saved["saved"] != json!(true) {
        return Ok(saved);
    }
    let path = file_path(app, it.drive_id, it.id);
    let data = std::fs::read(&path).map_err(|e| internal(e.into()))?;
    let out = if odt { crate::odtwrite::resolve_revisions(&data, b.accept, b.id.as_deref()) } else { crate::docxfile::resolve_revisions(&data, b.accept, b.id.as_deref()) }.map_err(|e| bad(format!("The file can't be read: {e}")))?;
    if over_quota(app, user, it.drive_id, data.len() as i64, out.len() as i64) {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into()));
    }
    snapshot_version(app, it.drive_id, it.id, user.id);
    app.store.set_file_meta(it.id, out.len() as i64, &it.content_type, user.id).map_err(internal)?;
    std::fs::write(&path, &out).map_err(|e| internal(e.into()))?;
    file_changed(app, it.id, Some(user));
    app.store.audit(&user.email, if b.accept { "office.revisions.accept" } else { "office.revisions.reject" }, &format!("{} (#{})", it.name, it.id));
    open(app, &Who::User(user), &Bytes::from(json!({ "item": it.id }).to_string()))
}

/// `POST /cloud/office/topdf {drive, parent, name, items}` — one new PDF
/// from PDFs and pictures (JPEG, PNG) the caller can open, in the order
/// given: every page of each PDF, a page per picture.
pub fn to_pdf(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        drive: i64,
        #[serde(default)]
        parent: Option<i64>,
        name: String,
        items: Vec<i64>,
    }
    let b: B = parse(body)?;
    if b.items.is_empty() || b.items.len() > 200 {
        return Err(bad("Choose between 1 and 200 files."));
    }
    let mut parts = Vec::new();
    let mut total = 0u64;
    for id in &b.items {
        let it = app.store.drive_item(*id).map_err(internal)?.ok_or_else(not_found)?;
        if it.kind != "file" || app.store.is_trashed(it.id).map_err(internal)? {
            return Err(not_found());
        }
        role_at(app, user, it.drive_id, Some(it.id))?;
        let path = file_path(app, it.drive_id, it.id);
        total += std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if total > MAX_FILE {
            return Err(bad("The files are too large together."));
        }
        parts.push((it.name.clone(), std::fs::read(&path).map_err(|e| internal(e.into()))?));
    }
    let out = crate::pdfedit::create::combine(&parts).map_err(|e| bad(e.to_string()))?;
    let name = b.name.trim();
    let name = if name.is_empty() { "Document" } else { name };
    let name = if format_of(name) == Some("pdf") { name.to_string() } else { format!("{name}.pdf") };
    let id = store_new_file(app, user, b.drive, b.parent, &name, "application/pdf", &out)?;
    Ok(json!({ "item": id }))
}

/// `POST /cloud/office/convert {item}` — an OpenDocument spreadsheet, text
/// document or presentation (ods, odt, odp) copied as an xlsx, docx or pptx
/// file beside it, for the
/// editors (see `odf`); answers the new item. The original stays as it is.
pub fn convert(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" || app.store.is_trashed(it.id).map_err(internal)? {
        return Err(not_found());
    }
    role_at(app, user, it.drive_id, Some(it.id))?;
    let path = file_path(app, it.drive_id, it.id);
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_FILE {
        return Err(bad("The file is too large to edit in the browser."));
    }
    let data = std::fs::read(&path).map_err(|e| internal(e.into()))?;
    let ext = it.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let (name, ctype, out) = match ext.as_str() {
        "ods" => {
            let (book, values) = crate::odf::read_ods(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?;
            (format!("{}.xlsx", file_stem(&it.name)), XLSX_TYPE, write_xlsx(&book, &values))
        }
        "odt" => (format!("{}.docx", file_stem(&it.name)), DOCX_TYPE, crate::odf::odt_to_docx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?),
        "odp" => (format!("{}.pptx", file_stem(&it.name)), PPTX_TYPE, crate::odf::odp_to_pptx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?),
        _ => return Err(bad("Only OpenDocument spreadsheets, text documents and presentations are copied this way.")),
    };
    // Beside the file, or in one's own files when one can only read there.
    let here = role_at(app, user, it.drive_id, it.parent_id).is_ok_and(|r| r.can_write());
    let (drive, parent) = if here { (it.drive_id, it.parent_id) } else { (app.store.ensure_personal_drive(user.id).map_err(internal)?, None) };
    let id = store_new_file(app, user, drive, parent, &name, ctype, &out)?;
    let made = app.store.drive_item(id).map_err(internal)?.ok_or_else(not_found)?;
    Ok(json!({ "item": id, "name": made.name, "drive": drive, "parent": parent, "elsewhere": !here }))
}

#[derive(Deserialize)]
struct ExtractBody {
    item: i64,
    /// Pages to keep, by their index in the open document's file, in order.
    pages: Vec<i64>,
}

/// `POST /cloud/office/extract { item, pages }` — a new PDF beside the open
/// one with only the given pages (as they are in the editor: turned,
/// annotated), named after it.
pub fn extract(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ExtractBody = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" || format_of(&it.name) != Some("pdf") {
        return Err(not_found());
    }
    role_at(app, user, it.drive_id, Some(it.id))?;
    if b.pages.is_empty() || b.pages.len() > 5000 {
        return Err(bad("Choose the pages to keep."));
    }
    let sess = app.store.office_session(it.id).map_err(internal)?.ok_or_else(not_found)?;
    let doc = app.store.doc(sess.doc_id).map_err(internal)?.ok_or_else(not_found)?;
    let page_of = |l: &str, k: &str| serde_json::from_str::<Value>(&l[2..]).ok().and_then(|v| v.get(k).and_then(Value::as_i64));
    let mut pages: Vec<(usize, &str)> = Vec::new();
    let mut other: Vec<&str> = Vec::new();
    for l in doc.content.lines() {
        if l.starts_with("P ") {
            if let Some(pos) = page_of(l, "o").and_then(|o| b.pages.iter().position(|p| *p == o)) {
                pages.push((pos, l));
            }
        } else if !(l.starts_with("A ") && page_of(l, "p").is_some_and(|p| !b.pages.contains(&p))) {
            other.push(l);
        }
    }
    if pages.is_empty() {
        return Err(bad("Choose the pages to keep."));
    }
    pages.sort_by_key(|(pos, _)| *pos);
    let text: String = other.iter().copied().chain(pages.iter().map(|(_, l)| *l)).map(|l| format!("{l}\n")).collect();
    let orig = std::fs::read(original_path(app, doc.id)).map_err(|e| internal(e.into()))?;
    let out = crate::pdfedit::write_with(&orig, &text, &uploads_of(app, doc.id)).map_err(|e| bad(format!("The pages can't be written: {e}")))?;
    let name = format!("{} ({}).pdf", file_stem(&it.name), if pages.len() == 1 { "1 page".to_string() } else { format!("{} pages", pages.len()) });
    let here = role_at(app, user, it.drive_id, it.parent_id).is_ok_and(|r| r.can_write());
    let (drive, parent) = if here { (it.drive_id, it.parent_id) } else { (app.store.ensure_personal_drive(user.id).map_err(internal)?, None) };
    let id = store_new_file(app, user, drive, parent, &name, "application/pdf", &out)?;
    let made = app.store.drive_item(id).map_err(internal)?.ok_or_else(not_found)?;
    Ok(json!({ "item": id, "name": made.name, "drive": drive, "parent": parent, "elsewhere": !here }))
}

type PdfNow = (crate::cloud::Item, Vec<u8>, String, (i64, Option<i64>), bool);

/// The open PDF's current state written out (marks and all), with its item
/// and where a new file beside it goes.
fn current_pdf(app: &Shared, user: &User, item: i64) -> Result<PdfNow, (axum::http::StatusCode, String)> {
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" || format_of(&it.name) != Some("pdf") {
        return Err(not_found());
    }
    role_at(app, user, it.drive_id, Some(it.id))?;
    let sess = app.store.office_session(it.id).map_err(internal)?.ok_or_else(not_found)?;
    let doc = app.store.doc(sess.doc_id).map_err(internal)?.ok_or_else(not_found)?;
    let orig = std::fs::read(original_path(app, doc.id)).map_err(|e| internal(e.into()))?;
    let here = role_at(app, user, it.drive_id, it.parent_id).is_ok_and(|r| r.can_write());
    let place = if here { (it.drive_id, it.parent_id) } else { (app.store.ensure_personal_drive(user.id).map_err(internal)?, None) };
    Ok((it, orig, doc.content, place, !here))
}

/// `POST /cloud/office/redact { item }` — applies the redaction marks of the
/// open PDF into a new file beside it ("… (redacted).pdf"); the open file
/// keeps its marks.
pub fn redact(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        item: i64,
    }
    let b: B = parse(body)?;
    let (it, orig, text, (drive, parent), elsewhere) = current_pdf(app, user, b.item)?;
    let sess = app.store.office_session(it.id).map_err(internal)?.ok_or_else(not_found)?;
    let (out, n) = crate::pdfedit::redact(&orig, &text, &uploads_of(app, sess.doc_id)).map_err(|e| bad(e.to_string()))?;
    let name = format!("{} (redacted).pdf", file_stem(&it.name));
    let id = store_new_file(app, user, drive, parent, &name, "application/pdf", &out)?;
    let made = app.store.drive_item(id).map_err(internal)?.ok_or_else(not_found)?;
    app.store.audit(&user.email, "pdf.redact", &format!("{} → {} ({n} areas)", it.name, made.name));
    Ok(json!({ "item": id, "name": made.name, "drive": drive, "parent": parent, "elsewhere": elsewhere, "areas": n }))
}

/// `POST /cloud/office/sign { item, page?, rect?, reason? }` — the open PDF,
/// as it stands, signed with the account's S/MIME certificate into a new file
/// beside it ("… (signed).pdf"). With `rect` the signature is visible there.
pub fn sign(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        item: i64,
        #[serde(default)]
        page: usize,
        rect: Option<[f64; 4]>,
        #[serde(default)]
        reason: String,
    }
    let b: B = parse(body)?;
    let (it, orig, text, (drive, parent), elsewhere) = current_pdf(app, user, b.item)?;
    let id = app.store.smime_signer(&app.cfg.data_dir, user.id, &user.email).map_err(internal)?.ok_or_else(|| bad("Signing needs an S/MIME certificate for your address (Settings → S/MIME)."))?;
    let key = id.key().map_err(internal)?;
    let sess = app.store.office_session(it.id).map_err(internal)?.ok_or_else(not_found)?;
    let current = crate::pdfedit::write_with(&orig, &text, &uploads_of(app, sess.doc_id)).map_err(|e| bad(format!("The file can't be written: {e}")))?;
    let name_shown = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let reason: String = b.reason.chars().filter(|c| !c.is_control()).take(200).collect();
    let place = b.rect.map(|r| crate::pdfedit::Place { page: b.page, rect: [r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])] });
    let out = crate::pdfedit::sign(&current, &id.cert, &id.chain, &key, crate::store::now(), &name_shown, &reason, place).map_err(|e| bad(e.to_string()))?;
    let name = format!("{} (signed).pdf", file_stem(&it.name));
    let nid = store_new_file(app, user, drive, parent, &name, "application/pdf", &out)?;
    let made = app.store.drive_item(nid).map_err(internal)?.ok_or_else(not_found)?;
    app.store.audit(&user.email, "pdf.sign", &format!("{} → {}", it.name, made.name));
    Ok(json!({ "item": nid, "name": made.name, "drive": drive, "parent": parent, "elsewhere": elsewhere }))
}

/// `GET /cloud/office/signatures?item=` — the signatures in a PDF file, checked.
pub fn signatures(app: &Shared, user: &User, query: &str) -> ApiResult {
    let item: i64 = super::mail_api::query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item missing"))?;
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    role_at(app, user, it.drive_id, Some(it.id))?;
    let path = super::drive_api::file_path(app, it.drive_id, it.id);
    // A file in Files can be gigabytes; one that large is never read whole.
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_FILE {
        return Err(bad("The file is too large to check here."));
    }
    let data = std::fs::read(&path).map_err(|e| internal(e.into()))?;
    let list = crate::pdfedit::signatures(&data).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "signatures": list }))
}

#[derive(Deserialize)]
struct MentionBody {
    item: i64,
    text: String,
}

/// `POST /cloud/office/mention { item, text }` — the people a comment in an
/// open file mentions as `@address`: those who can open the file get a notice
/// (and an e-mail when they have a mailbox) with a link that opens it; the
/// addresses of those who can't come back, so the author can share it.
pub fn mention(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: MentionBody = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    role_at(app, user, it.drive_id, Some(it.id))?;
    let text: String = b.text.chars().take(2000).collect();
    let mut can: Vec<User> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for word in text.split_whitespace().filter_map(|w| w.strip_prefix('@')).take(20) {
        let addr = word.trim_end_matches(|c: char| !c.is_alphanumeric());
        if !addr.contains('@') {
            continue;
        }
        let Some(u) = app.store.user_of_address(addr).ok().flatten() else { continue };
        if u.id == user.id || !u.enabled || can.iter().any(|x| x.id == u.id) || missing.contains(&u.email) {
            continue;
        }
        if role_at(app, &u, it.drive_id, Some(it.id)).is_ok() {
            can.push(u);
        } else {
            missing.push(u.email.clone());
        }
    }
    let who = crate::activity::display_name(user);
    for u in &can {
        let _ = app.store.add_activity(u.id, (user.id, &who), "mention", &it.name, text.trim(), &format!("/files#open={}", it.id));
    }
    let people: Vec<User> = can.into_iter().filter(|u| u.mailbox).collect();
    if !people.is_empty() {
        let link = format!("https://{}/files#open={}", app.cfg.hostname, it.id);
        let body = format!("{who} mentioned you in a comment on \"{}\":\n\n{}\n\nOpen the file: {link}\n", it.name, text.trim());
        let out = crate::mime::Outgoing {
            from: user.person(),
            to: people.iter().map(|u| u.person()).collect(),
            subject: format!("{who} mentioned you in \"{}\"", it.name),
            html: Some(crate::mime::text_to_html(&body)),
            text: body,
            ..Default::default()
        };
        let (app, author) = (app.clone(), user.clone());
        tokio::spawn(async move {
            if let Err(e) = crate::smtp::submit::send_generated(&app, &author, &out, false).await {
                tracing::warn!("mention notification failed: {e:#}");
            }
        });
    }
    Ok(json!({ "missing": missing }))
}

/// `GET /cloud/office/item?item=` — a file one can open, as the file lists
/// give it (for links that open it).
pub fn item_info(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = super::mail_api::query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let it = app.store.drive_item(id).map_err(internal)?.ok_or_else(not_found)?;
    if app.store.is_trashed(it.id).map_err(internal)? {
        return Err(not_found());
    }
    role_at(app, user, it.drive_id, Some(it.id))?;
    let kind = app.store.list_drives(user.id).map_err(internal)?.into_iter().find(|d| d.id == it.drive_id).map(|d| d.kind).unwrap_or_default();
    let mut v = super::drive_api::item_json(&it);
    v["driveId"] = json!(it.drive_id);
    v["driveKind"] = json!(kind);
    Ok(v)
}

/// `GET /cloud/office/odf?item=` — whether an OpenDocument file is edited
/// as itself (`direct`) or as an xlsx, docx or pptx copy.
pub fn odf_info(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = super::mail_api::query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let it = app.store.drive_item(id).map_err(internal)?.ok_or_else(not_found)?;
    role_at(app, user, it.drive_id, Some(it.id))?;
    let path = file_path(app, it.drive_id, it.id);
    // Too large to open in the browser anyway: not read to find out.
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_FILE {
        return Ok(json!({ "direct": false }));
    }
    let data = std::fs::read(&path).unwrap_or_default();
    let direct = match format_of(&it.name) {
        Some("ods") => data.is_empty() || crate::odswrite::ods_keeps(&data),
        Some("odt") => data.is_empty() || crate::odf::odt_keeps(&data),
        Some("odp") => data.is_empty() || crate::odpwrite::odp_keeps(&data),
        _ => false,
    };
    Ok(json!({ "direct": direct }))
}

/// `GET /cloud/office/media?item=&path=` — a picture inside an open file
/// (from the copy kept when it was opened), for the editor.
pub fn media(app: &Shared, who: &Who, query: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let q = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(n, _)| *n == k).map(|(_, v)| super::mail_api::decode(v));
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some(item) = q("item").and_then(|v| v.parse::<i64>().ok()) else { return nf() };
    let Some(path) = q("path") else { return nf() };
    let Ok(Some(sess)) = app.store.office_session(item) else { return nf() };
    if who.may(app, item, sess.doc_id).is_none() {
        return nf();
    }
    let found = match path.strip_prefix("upload:") {
        Some(name) if !name.contains(['/', '\\']) && !name.starts_with('.') => std::fs::read(app.cfg.data_dir.join("office").join(format!("{}-{name}", sess.doc_id))).ok().and_then(|b| image_type(&b).or_else(|| audio_type(&b)).map(|ct| (b, ct))),
        Some(_) => None,
        None => std::fs::read(original_path(app, sess.doc_id)).ok().and_then(|orig| crate::docxfile::media(&orig, &path)),
    };
    let Some((bytes, ct)) = found else { return nf() };
    let mut r = bytes.into_response();
    let h = r.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static(ct));
    h.insert(axum::http::header::CONTENT_SECURITY_POLICY, axum::http::HeaderValue::from_static("sandbox; default-src 'none'"));
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, max-age=3600"));
    r
}

/// The open PDF a page or word request is for: its document, the page and
/// the PDF added in the editor it is from (`src`, or none for the file's
/// own), when the user may open it.
fn pdf_session(app: &Shared, who: &Who, query: &str) -> Option<(i64, usize, Option<String>)> {
    let q = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(n, _)| *n == k).map(|(_, v)| super::mail_api::decode(v));
    let item = q("item")?.parse::<i64>().ok()?;
    let page = q("page")?.parse::<usize>().ok()?;
    let src = q("src").map(|s| s.trim_start_matches("upload:").to_string());
    if src.as_deref().is_some_and(|s| s.contains(['/', '\\']) || s.starts_with('.') || !s.ends_with(".pdf")) {
        return None;
    }
    let sess = app.store.office_session(item).ok()??;
    who.may(app, item, sess.doc_id)?;
    Some((sess.doc_id, page, src))
}

/// The copy the pages are shown from (see `pdfedit::view_copy`), made once:
/// of the file, or of a PDF added in the editor.
async fn pdf_view(app: &Shared, doc: i64, src: Option<&str>) -> Option<PathBuf> {
    let stem = match src {
        Some(s) => format!("{doc}-{}", s.trim_end_matches(".pdf")),
        None => doc.to_string(),
    };
    let path = app.cfg.data_dir.join("office").join(format!("{stem}-view.pdf"));
    if path.exists() {
        return Some(path);
    }
    let orig = match src {
        Some(s) => app.cfg.data_dir.join("office").join(format!("{doc}-{s}")),
        None => original_path(app, doc),
    };
    let made = tokio::task::spawn_blocking(move || std::fs::read(orig).ok().and_then(|d| crate::pdfedit::view_copy(&d).ok())).await.ok()??;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, made).ok()?;
    std::fs::rename(&tmp, &path).ok()?;
    Some(path)
}

fn poppler_slots() -> &'static tokio::sync::Semaphore {
    static S: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    S.get_or_init(|| tokio::sync::Semaphore::new(3))
}

/// What a tool writes out: the words of one page, never more than this.
const MAX_ANSWER: u64 = 32 << 20;

async fn run_tool(cmd: &mut tokio::process::Command) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let _slot = poppler_slots().acquire().await.ok()?;
    let mut child = cmd.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().ok()?;
    let out = child.stdout.take()?;
    let work = async {
        let mut answer = Vec::new();
        out.take(MAX_ANSWER).read_to_end(&mut answer).await.ok()?;
        child.wait().await.ok()?.success().then_some(answer)
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), work).await.ok()?
}

fn cached(bytes: Vec<u8>, ct: &'static str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut r = bytes.into_response();
    let h = r.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static(ct));
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, max-age=3600"));
    r
}

/// `GET /cloud/office/pdfpage?item=&page=&w=` — a page of an open PDF as a
/// PNG picture `w` pixels wide (rounded up to 100), without what the editor
/// draws itself.
pub async fn pdf_page(app: &Shared, who: &Who<'_>, query: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some((doc, page, src)) = pdf_session(app, who, query) else { return nf() };
    let w = query.split('&').find_map(|p| p.strip_prefix("w=")).and_then(|v| v.parse::<u32>().ok()).unwrap_or(800).clamp(100, 3000).div_ceil(100) * 100;
    let tag = src.as_deref().map(|s| format!("{}-", s.trim_end_matches(".pdf"))).unwrap_or_default();
    let cache = app.cfg.data_dir.join("office").join(format!("{doc}-{tag}p{page}-{w}.png"));
    if let Ok(b) = std::fs::read(&cache) {
        return cached(b, "image/png");
    }
    let Some(view) = pdf_view(app, doc, src.as_deref()).await else { return nf() };
    let n = (page + 1).to_string();
    // In a directory of its own: next to the picture are everyone's documents.
    let dir = std::env::temp_dir().join(format!("ondura-page-{}", uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&dir).is_err() {
        return nf();
    }
    // pdftoppm adds ".png" to the name it is given.
    let ok = run_tool(tokio::process::Command::from(crate::sandbox::command("pdftoppm", &[&view], &[&dir])).args(["-png", "-f", &n, "-l", &n, "-singlefile", "-scale-to-x", &w.to_string(), "-scale-to-y", "-1"]).arg(&view).arg(dir.join("page"))).await.is_some();
    let png = std::fs::read(dir.join("page.png")).ok().filter(|p| ok && p.starts_with(b"\x89PNG"));
    let _ = std::fs::remove_dir_all(&dir);
    let Some(png) = png else { return nf() };
    let _ = std::fs::write(&cache, &png);
    cached(png, "image/png")
}

/// `GET /cloud/office/pdfwords?item=&page=` — the words on a page with their
/// boxes (points from the top left of the visible page), for marking text:
/// `{"w":width,"h":height,"words":[[x0,y0,x1,y1,"text"],…]}`.
pub async fn pdf_words(app: &Shared, who: &Who<'_>, query: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some((doc, page, src)) = pdf_session(app, who, query) else { return nf() };
    let tag = src.as_deref().map(|s| format!("{}-", s.trim_end_matches(".pdf"))).unwrap_or_default();
    let cache = app.cfg.data_dir.join("office").join(format!("{doc}-{tag}w{page}.json"));
    if let Ok(b) = std::fs::read(&cache) {
        return cached(b, "application/json");
    }
    let Some(view) = pdf_view(app, doc, src.as_deref()).await else { return nf() };
    let n = (page + 1).to_string();
    let Some(html) = run_tool(tokio::process::Command::from(crate::sandbox::command("pdftotext", &[&view], &[])).args(["-bbox", "-f", &n, "-l", &n]).arg(&view).arg("-")).await else { return nf() };
    let body = serde_json::to_vec(&words_of(&String::from_utf8_lossy(&html))).unwrap_or_default();
    let _ = std::fs::write(&cache, &body);
    cached(body, "application/json")
}

/// Words and page size from `pdftotext -bbox` output.
fn words_of(html: &str) -> Value {
    let attr = |tag: &str, k: &str| -> f64 {
        tag.split_once(&format!("{k}=\"")).and_then(|(_, r)| r.split_once('"')).and_then(|(v, _)| v.parse().ok()).unwrap_or(0.0)
    };
    let r2 = |x: f64| (x * 100.0).round() / 100.0;
    let unescape = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&");
    let mut size = (0.0, 0.0);
    let mut words = Vec::new();
    for line in html.lines() {
        let l = line.trim();
        if l.starts_with("<page ") {
            size = (attr(l, "width"), attr(l, "height"));
        } else if let Some(rest) = l.strip_prefix("<word ") {
            let Some((tag, text)) = rest.split_once('>') else { continue };
            let text = unescape(text.strip_suffix("</word>").unwrap_or(text));
            words.push(json!([r2(attr(tag, "xMin")), r2(attr(tag, "yMin")), r2(attr(tag, "xMax")), r2(attr(tag, "yMax")), text]));
        }
    }
    json!({ "w": size.0, "h": size.1, "words": words })
}

/// The kind of sound by its first bytes (WAV, MP3, MPEG-4 audio).
fn audio_type(b: &[u8]) -> Option<&'static str> {
    if b.len() > 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WAVE" {
        Some("audio/wav")
    } else if b.starts_with(b"ID3") || (b.len() > 2 && b[0] == 0xff && b[1] & 0xe0 == 0xe0) {
        Some("audio/mpeg")
    } else if b.len() > 12 && &b[4..8] == b"ftyp" && matches!(&b[8..11], b"M4A" | b"mp4" | b"iso") {
        Some("audio/mp4")
    } else {
        None
    }
}

/// The kind of picture by its first bytes (only kinds browsers and Office show).
fn image_type(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else {
        None
    }
}

/// `POST /cloud/office/upload?item=` (picture bytes) — a picture to put into
/// an open file; answers `{src}` for the editor (`upload:<name>`). Kept beside
/// the session and added to the file when it is written.
pub fn upload(app: &Shared, who: &Who, query: &str, body: &Bytes) -> ApiResult {
    let item = query.split('&').find_map(|p| p.strip_prefix("item=")).and_then(|v| v.parse::<i64>().ok()).ok_or_else(|| bad("item required"))?;
    let sess = app.store.office_session(item).map_err(internal)?.ok_or_else(not_found)?;
    if who.may(app, item, sess.doc_id) != Some(true) {
        return Err((StatusCode::FORBIDDEN, "You can't change this file.".into()));
    }
    let who = match who {
        Who::User(u) => u.email.clone(),
        _ => "(share link)".to_string(),
    };
    crate::antivirus::check_file(app, &who, "picture or page for an opened file", body).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    // Into a PDF: pages of another PDF.
    let into_pdf = app.store.drive_item(item).ok().flatten().is_some_and(|it| format_of(&it.name) == Some("pdf"));
    // A picture put into a PDF becomes a page of its own.
    let converted;
    let body: &Bytes = if into_pdf && crate::pdfedit::create::is_picture(body) {
        converted = Bytes::from(crate::pdfedit::create::from_picture(body).map_err(|e| bad(e.to_string()))?);
        &converted
    } else {
        body
    };
    if into_pdf && body.starts_with(b"%PDF") {
        if body.len() as u64 > MAX_FILE {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.".into()));
        }
        let pages = crate::pdfedit::page_boxes(body).map_err(|e| bad(format!("The file can't be read: {e}")))?;
        let name = format!("u{}.pdf", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let path = app.cfg.data_dir.join("office").join(format!("{}-{name}", sess.doc_id));
        std::fs::create_dir_all(path.parent().unwrap_or(&path)).and_then(|_| std::fs::write(&path, body)).map_err(|e| internal(e.into()))?;
        return Ok(json!({ "src": name, "pages": pages.iter().map(|(b, r)| json!({ "b": b, "r": r })).collect::<Vec<_>>() }));
    }
    // Sounds (narration recorded for slides) may be larger.
    let sound = !into_pdf && audio_type(body).is_some();
    if body.len() > if sound { 60 } else { 15 } * 1024 * 1024 {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, if sound { "The sound is too large (60 MB at most)." } else { "The picture is too large (15 MB at most)." }.into()));
    }
    let ext = match image_type(body).or_else(|| if sound { audio_type(body) } else { None }) {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpeg",
        Some("image/gif") => "gif",
        Some("audio/wav") => "wav",
        Some("audio/mpeg") => "mp3",
        Some("audio/mp4") => "m4a",
        _ => return Err(bad("Only PNG, JPEG and GIF pictures (or WAV, MP3 and M4A sounds) can be added.")),
    };
    let name = format!("u{}.{ext}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
    let path = app.cfg.data_dir.join("office").join(format!("{}-{name}", sess.doc_id));
    std::fs::create_dir_all(path.parent().unwrap_or(&path)).and_then(|_| std::fs::write(&path, body)).map_err(|e| internal(e.into()))?;
    Ok(json!({ "src": format!("upload:{name}") }))
}

/// `GET /cloud/office/chart?item=&path=` — a chart part of the open file
/// (Word documents) with the values it keeps, for drawing it (see
/// `sheetlook::chart_cached`).
pub fn chart(app: &Shared, who: &Who, query: &str) -> ApiResult {
    let q = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(n, _)| *n == k).map(|(_, v)| super::mail_api::decode(v));
    let item = q("item").and_then(|v| v.parse::<i64>().ok()).ok_or_else(|| bad("item required"))?;
    let path = q("path").filter(|p| p.ends_with(".xml") && !p.contains("..") && (p.starts_with("word/charts/") || p.starts_with("ppt/charts/"))).ok_or_else(not_found)?;
    let sess = app.store.office_session(item).map_err(internal)?.ok_or_else(not_found)?;
    who.may(app, item, sess.doc_id).ok_or_else(not_found)?;
    let orig = std::fs::read(original_path(app, sess.doc_id)).map_err(|_| not_found())?;
    let zip = crate::zipread::Archive::open(&orig).map_err(|_| not_found())?;
    let xml = zip.text(&path).ok().flatten().ok_or_else(not_found)?;
    crate::sheetlook::chart_cached(&xml).ok_or_else(not_found)
}

/// `GET /cloud/office/sheetextras?item=` — charts, conditional formats and
/// filter ranges of an open xlsx file as it was opened (see `sheetlook`).
pub fn sheet_extras(app: &Shared, who: &Who, query: &str) -> ApiResult {
    let item = query.split('&').find_map(|p| p.strip_prefix("item=")).and_then(|v| v.parse::<i64>().ok()).ok_or_else(|| bad("item required"))?;
    let sess = app.store.office_session(item).map_err(internal)?.ok_or_else(not_found)?;
    who.may(app, item, sess.doc_id).ok_or_else(not_found)?;
    let Ok(orig) = std::fs::read(original_path(app, sess.doc_id)) else { return Ok(json!({ "sheets": {} })) };
    Ok(crate::sheetlook::extras(&orig).unwrap_or_else(|_| json!({ "sheets": {} })))
}
