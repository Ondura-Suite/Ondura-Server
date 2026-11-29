//! Opening, saving and creating files edited in the browser (see `office`).

use std::collections::HashMap;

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

/// Largest file opened for editing.
const MAX_FILE: u64 = 50 * 1024 * 1024;
/// A file written within this many seconds isn't kept as a version again.
const VERSION_GAP: i64 = 600;
/// Most UTF-16 units of a document (see `collab::docstore`).
const MAX_TEXT: usize = 1_900_000;

const XLSX_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

#[derive(Deserialize)]
struct ItemRef {
    item: i64,
}

fn file_stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name)
}

/// `POST /cloud/office/open {item}` — the document to edit a file in,
/// read from the file unless it is already open and unchanged.
pub fn open(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" || app.store.is_trashed(it.id).map_err(internal)? {
        return Err(not_found());
    }
    role_at(app, user, it.drive_id, Some(it.id))?;
    let Some(format) = format_of(&it.name) else { return Err(bad("This kind of file can't be edited in the browser.")) };
    let path = file_path(app, it.drive_id, it.id);
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_FILE {
        return Err(bad("The file is too large to edit in the browser."));
    }
    let data = std::fs::read(&path).unwrap_or_default();
    let sig = signature(&data);
    let current = app.store.office_session(it.id).map_err(internal)?.filter(|s| s.sig == sig && app.store.doc(s.doc_id).ok().flatten().is_some());
    let doc = match current {
        Some(s) => s.doc_id,
        None => {
            let book = if data.is_empty() {
                Book::empty("Sheet1")
            } else if format == "csv" {
                read_csv(&data, file_stem(&it.name)).map_err(|e| bad(format!("The file can't be read: {e}")))?
            } else {
                read_xlsx(&data).map_err(|e| bad(format!("The file can't be read: {e}")))?
            };
            let text = book.to_text();
            if text.encode_utf16().count() > MAX_TEXT {
                return Err(bad("The file is too large to edit in the browser."));
            }
            app.store.start_office_session(it.id, user.id, &it.name, &text, &sig).map_err(internal)?
        }
    };
    let access = app.store.doc_access(user.id, doc).map_err(internal)?.ok_or_else(not_found)?;
    Ok(json!({ "doc": doc, "item": it.id, "drive": it.drive_id, "parent": it.parent_id, "name": it.name, "format": format, "canWrite": access.write }))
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
pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: SaveBody = parse(body)?;
    let sess = app.store.office_session(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if sess.doc_id != b.doc {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    if !app.store.doc_access(user.id, b.doc).map_err(internal)?.is_some_and(|a| a.write) {
        return Err((StatusCode::FORBIDDEN, "You can't change this file.".into()));
    }
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    let doc = app.store.doc(b.doc).map_err(internal)?.ok_or_else(not_found)?;
    if b.rev != doc.revision {
        return Ok(json!({ "saved": false, "stale": true }));
    }
    if b.rev == sess.saved_rev {
        return Ok(json!({ "saved": true }));
    }
    let path = file_path(app, it.drive_id, it.id);
    let old = std::fs::read(&path).unwrap_or_default();
    if signature(&old) != sess.sig {
        return Ok(json!({ "saved": false, "conflict": true }));
    }
    let data = match format_of(&it.name) {
        Some("csv") => b.text.ok_or_else(|| bad("text required"))?.into_bytes(),
        Some(_) => write_xlsx(&Book::parse(&doc.content), &b.values),
        None => return Err(bad("This kind of file can't be edited in the browser.")),
    };
    if over_quota(app, user, it.drive_id, old.len() as i64, data.len() as i64) {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into()));
    }
    // Keep what was there before a round of editing as a version.
    if sess.saved_at < crate::store::now() - VERSION_GAP {
        snapshot_version(app, it.drive_id, it.id, user.id);
    }
    let ctype = if it.content_type.is_empty() || it.content_type == "application/octet-stream" { if format_of(&it.name) == Some("xlsx") { XLSX_TYPE } else { "text/csv" } } else { it.content_type.as_str() };
    app.store.set_file_meta(it.id, data.len() as i64, ctype, user.id).map_err(internal)?;
    std::fs::write(&path, &data).map_err(|e| internal(e.into()))?;
    app.store.office_saved(it.id, &signature(&data), b.rev).map_err(internal)?;
    file_changed(app, it.id, Some(user));
    Ok(json!({ "saved": true }))
}

#[derive(Deserialize)]
struct NewBody {
    drive: i64,
    parent: Option<i64>,
    name: String,
    #[serde(default)]
    sheet: Option<String>,
}

/// `POST /cloud/office/new {drive, parent, name, sheet}` — a new empty
/// workbook (xlsx) in a folder.
pub fn create(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NewBody = parse(body)?;
    let name = b.name.trim();
    let name = if name.is_empty() { "Book" } else { name };
    let name = if format_of(name) == Some("xlsx") { name.to_string() } else { format!("{name}.xlsx") };
    let sheet = b.sheet.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Sheet1");
    let data = write_xlsx(&Book::empty(sheet), &HashMap::new());
    let id = store_new_file(app, user, b.drive, b.parent, &name, XLSX_TYPE, &data)?;
    Ok(json!({ "item": id }))
}
