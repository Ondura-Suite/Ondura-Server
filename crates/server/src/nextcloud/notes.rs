//! The Nextcloud Notes API (version 1.4) on top of the personal notes, so the
//! Nextcloud Notes apps (Android, iOS, desktop clients such as QOwnNotes)
//! can read and write a person's Ondura notes.
//!
//! Served at `/index.php/apps/notes/api/v1/…` (also `…/v1.4/…`):
//! `GET/POST /notes`, `GET/PUT/DELETE /notes/<id>`, `GET/PUT /settings` and,
//! while Files is on, `GET/POST/DELETE /attachment/<id>` (API 1.4). A Nextcloud note
//! maps onto an Ondura note like this:
//!
//! | Nextcloud  | Ondura                                                  |
//! |------------|---------------------------------------------------------|
//! | `id`       | the note's item id                                      |
//! | `title`    | the subject                                             |
//! | `content`  | the text (Markdown in both)                             |
//! | `category` | `notebook` or `notebook/section`                        |
//! | `favorite` | pinned                                                  |
//! | `modified` | when the note last changed, see below                   |
//!
//! Only the account's own notes are listed (its Notes folders; the copies of
//! shared notebooks kept for mail apps stay out, as in the web app). New
//! notes go into the Notes folder.
//!
//! Ondura doesn't keep a change time on mail items, and the apps depend on
//! one: they ask for "everything changed since" (`pruneBefore`). So this
//! module remembers, per note, a hash of what it last served and when that
//! changed (`nc_notes`). A note edited elsewhere (web app, ActiveSync, EWS)
//! gets a new hash and with it the current time as its change time the next
//! time an app asks.
//!
//! Attachments are the note's attachments in Ondura: files in the personal
//! drive (folder *Notes*), linked to the note. The apps name them
//! `.attachments.<note id>/<file name>` and put that path into the text;
//! only the file name is used to find them.
//!
//! The API is only there while the Notes feature is on (see
//! [`crate::features`]) and, like the rest of the Nextcloud surface, for
//! accounts that turned the Nextcloud apps on in their settings.

use std::collections::HashSet;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use crate::app::Shared;
use crate::db::{params, OptionalExtension};
use crate::drive_view::NoRoom;
use crate::http::Room;
use crate::model::{FolderClass, ItemKind, Note};
use crate::store::{now, sql_list, Item, Refused, Store, User};

/// The API versions answered, for the capabilities and the
/// `X-Notes-API-Versions` header. 1.4 (attachments) needs the file store.
pub fn api_versions(app: &Shared) -> &'static [&'static str] {
    if crate::features::on(app, "files") { &["1.3", "1.4"] } else { &["1.3"] }
}
/// The Notes app version reported in the capabilities.
pub const APP_VERSION: &str = "4.10.0";
/// The folder the apps are told notes live in (shown in their settings).
const NOTES_PATH: &str = "Notes";
/// Who writes notes here, for the change log of mail apps.
const WRITER: &str = "nextcloud";
/// Longest title and category part kept.
const MAX_TITLE: usize = 200;
const MAX_CATEGORY: usize = 80;
/// The most parts of a form a file comes in. The apps send one.
const MAX_FORM_PARTS: usize = 100;
/// What the API says about a note besides its id.
const FIELDS: [&str; 9] = ["etag", "readonly", "content", "title", "category", "favorite", "modified", "error", "errorType"];

/// The `notes` entry of the OCS capabilities.
pub fn capability(app: &Shared) -> Value {
    json!({ "api_version": api_versions(app), "version": APP_VERSION, "notes_path": NOTES_PATH })
}

// --------------------------------------------------------------- storage

impl Store {
    /// The remembered `(hash, modified)` of the notes of an account.
    fn nc_note_states(&self, user_id: i64) -> anyhow::Result<std::collections::HashMap<i64, (String, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, hash, modified FROM nc_notes WHERE user_id = ?1")?;
        Ok(st.query_map([user_id], |r| Ok((r.get::<_, i64>(0)?, (r.get::<_, String>(1)?, r.get::<_, i64>(2)?))))?.into_iter().collect())
    }

    fn set_nc_note_state(&self, user_id: i64, item_id: i64, hash: &str, modified: i64) -> anyhow::Result<()> {
        self.set_nc_note_states(user_id, &[(item_id, hash.to_string(), modified)])
    }

    /// Remember the `(id, hash, modified)` of these notes.
    fn set_nc_note_states(&self, user_id: i64, notes: &[(i64, String, i64)]) -> anyhow::Result<()> {
        for some in notes.chunks(500) {
            let mut db = self.db();
            let tx = db.transaction()?;
            for (item, hash, modified) in some {
                tx.execute(
                    "INSERT INTO nc_notes (item_id, user_id, hash, modified) VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT (item_id) DO UPDATE SET user_id = excluded.user_id, hash = excluded.hash, modified = excluded.modified",
                    params![item, user_id, hash.as_str(), modified],
                )?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    fn nc_note_state(&self, item_id: i64) -> anyhow::Result<Option<(i64, String, i64)>> {
        self.db_read()
            .query_row("SELECT user_id, hash, modified FROM nc_notes WHERE item_id = ?1", [item_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
    }

    /// Forget the states of notes that are gone.
    fn forget_nc_notes(&self, gone: &[i64]) -> anyhow::Result<()> {
        for some in gone.chunks(500) {
            self.db().execute(&format!("DELETE FROM nc_notes WHERE item_id IN ({})", sql_list(some)), params![])?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------- mapping

/// A note as the API shows it.
struct NcNote {
    id: i64,
    title: String,
    content: String,
    category: String,
    favorite: bool,
    modified: i64,
}

impl NcNote {
    fn from_item(item: &Item, note: &Note) -> NcNote {
        NcNote {
            id: item.id,
            title: note.subject.clone(),
            content: note.body.clone(),
            category: category_of(note),
            favorite: note.pinned,
            modified: item.received,
        }
    }

    /// A hash of what the API shows, without the change time: tells whether
    /// the note changed since it was last served.
    fn hash(&self) -> String {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for part in [self.title.as_str(), "\0", self.content.as_str(), "\0", self.category.as_str(), "\0", if self.favorite { "1" } else { "0" }] {
            h.update(part.as_bytes());
        }
        hex::encode(&h.finalize()[..16])
    }

    fn etag(&self) -> String {
        use sha2::Digest;
        hex::encode(&sha2::Sha256::digest(format!("{}:{}:{}", self.id, self.hash(), self.modified).as_bytes())[..16])
    }

    /// The note with these [`FIELDS`].
    fn json(&self, fields: &[&str]) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), json!(self.id));
        for f in fields {
            let v = match *f {
                "etag" => json!(self.etag()),
                "readonly" | "error" => json!(false),
                "content" => json!(self.content),
                "title" => json!(self.title),
                "category" => json!(self.category),
                "favorite" => json!(self.favorite),
                "modified" => json!(self.modified),
                _ => json!(""),
            };
            m.insert((*f).into(), v);
        }
        Value::Object(m)
    }
}

/// The Nextcloud category of a note: its notebook, and its section below it.
fn category_of(note: &Note) -> String {
    match (note.notebook.trim(), note.section.trim()) {
        ("", _) => String::new(),
        (nb, "") => nb.to_string(),
        (nb, sec) => format!("{nb}/{sec}"),
    }
}

/// Clean up a category part: no control characters, no slashes, trimmed.
fn clean_part(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && *c != '/' && *c != '\\').collect::<String>().trim().chars().take(MAX_CATEGORY).collect()
}

/// Sets notebook and section from a category: the first part is the
/// notebook, the rest (sub-categories) the section.
fn set_category(note: &mut Note, category: &str) {
    let mut parts = category.split(['/', '\\']).map(clean_part).filter(|p| !p.is_empty());
    note.notebook = parts.next().unwrap_or_default();
    let rest: Vec<String> = parts.collect();
    note.section = if note.notebook.is_empty() { String::new() } else { rest.join(" / ").chars().take(MAX_CATEGORY).collect() };
}

fn clean_title(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_TITLE).collect()
}

/// A title from the start of the text, for notes created without one.
fn title_from_content(content: &str) -> String {
    let line = content.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("");
    let t = clean_title(line);
    if t.is_empty() { "New note".to_string() } else { t }
}

// ------------------------------------------------------------- requests

/// Whether the notes in a folder are the account's own.
fn holds_own_notes(app: &Shared, f: &crate::store::Folder) -> anyhow::Result<bool> {
    Ok(matches!(f.class, FolderClass::Notes) && !app.store.is_mirror_folder(f.id)?)
}

/// The change time of a note: the remembered one while it is unchanged,
/// else now (or, the first time it is seen, when it was created). With the
/// hash of the note when that has to be remembered.
fn changed_at(n: &NcNote, state: Option<&(String, i64)>) -> (i64, Option<String>) {
    let hash = n.hash();
    match state {
        Some((h, m)) if *h == hash => (*m, None),
        Some(_) => (now(), Some(hash)),
        None => (n.modified, Some(hash)),
    }
}

/// One of the account's own notes, by id.
fn own_note(app: &Shared, user: &User, id: i64) -> anyhow::Result<Option<(Item, Note, NcNote)>> {
    let Some(item) = app.store.item(id)? else { return Ok(None) };
    if item.user_id != user.id || item.kind != ItemKind::Note {
        return Ok(None);
    }
    let Some(folder) = app.store.folder(item.folder_id)? else { return Ok(None) };
    if !holds_own_notes(app, &folder)? {
        return Ok(None);
    }
    let Some(note) = item.note() else { return Ok(None) };
    let mut n = NcNote::from_item(&item, &note);
    let state = app.store.nc_note_state(id)?.filter(|(u, _, _)| *u == user.id).map(|(_, h, m)| (h, m));
    let (modified, new) = changed_at(&n, state.as_ref());
    if let Some(hash) = new {
        app.store.set_nc_note_state(user.id, id, &hash, modified)?;
    }
    n.modified = modified;
    Ok(Some((item, note, n)))
}

fn versions_header() -> HeaderValue {
    HeaderValue::from_static("1.3")
}

fn respond(status: StatusCode, body: &Value) -> Response {
    respond_with(status, body.to_string())
}

fn respond_with(status: StatusCode, json: String) -> Response {
    let mut r = (status, [(header::CONTENT_TYPE, "application/json; charset=utf-8")], json).into_response();
    r.headers_mut().insert("X-Notes-API-Versions", versions_header());
    r
}

fn error(status: StatusCode, msg: &str) -> Response {
    respond(status, &json!({ "message": msg }))
}

fn with_etag(mut r: Response, etag: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        r.headers_mut().insert(header::ETAG, v);
    }
    r
}

/// Whether an `If-None-Match`/`If-Match` header names the given tag.
fn tag_matches(headers: &HeaderMap, name: header::HeaderName, etag: &str) -> Option<bool> {
    let v = headers.get(name)?.to_str().ok()?;
    Some(v.split(',').map(|t| t.trim().trim_start_matches("W/").trim_matches('"')).any(|t| t == etag || t == "*"))
}

fn query_value(query: &str, key: &str) -> Option<String> {
    crate::webmail::mail_api::query_param(query, key).map(crate::webmail::mail_api::decode)
}

/// The parameters of a write: the JSON body, else a form body, with the
/// query string as a fallback (the Nextcloud framework reads all three).
fn write_params(query: &str, headers: &HeaderMap, body: &Bytes) -> Result<serde_json::Map<String, Value>, Box<Response>> {
    let mut m = serde_json::Map::new();
    for pair in query.split('&').filter_map(|p| p.split_once('=')) {
        m.insert(crate::webmail::mail_api::decode(pair.0), json!(crate::webmail::mail_api::decode(pair.1)));
    }
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(m);
    }
    let form = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
    if form {
        for pair in String::from_utf8_lossy(body).split('&').filter_map(|p| p.split_once('=')) {
            m.insert(crate::webmail::mail_api::decode(pair.0), json!(crate::webmail::mail_api::decode(pair.1)));
        }
        return Ok(m);
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(o)) => {
            m.extend(o);
            Ok(m)
        }
        _ => Err(Box::new(error(StatusCode::BAD_REQUEST, "The request body is not a JSON object."))),
    }
}

fn str_param(p: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match p.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        v => Some(v.to_string()),
    }
}

fn bool_param(p: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    match p.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_i64() != Some(0)),
        Value::String(s) => Some(matches!(s.as_str(), "true" | "1")),
        _ => None,
    }
}

fn int_param(p: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    match p.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn internal(e: anyhow::Error) -> Response {
    if let Some(why) = e.downcast_ref::<Refused>() {
        return error(StatusCode::BAD_REQUEST, &why.to_string());
    }
    if e.is::<NoRoom>() {
        return crate::http::no_room();
    }
    tracing::warn!("a request to the Nextcloud Notes interface failed: {e:#}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
}

// ------------------------------------------------------------- dispatch

/// `rest` is the path below `/index.php/apps/notes/api/`.
pub fn handle(app: &Shared, user: &User, method: &Method, rest: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let mut r = route(app, user, method, rest, query, headers, body);
    if let Ok(v) = HeaderValue::from_str(&api_versions(app).join(", ")) {
        r.headers_mut().insert("X-Notes-API-Versions", v);
    }
    r
}

fn route(app: &Shared, user: &User, method: &Method, rest: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let rest = rest.trim_end_matches('/');
    let Some(rest) = rest.strip_prefix("v1.4").or_else(|| rest.strip_prefix("v1")).filter(|r| r.is_empty() || r.starts_with('/')) else {
        return error(StatusCode::NOT_FOUND, "This API version is not supported.");
    };
    let r = match (method.as_str(), rest) {
        ("GET", "/notes") => list(app, user, query, headers),
        ("POST", "/notes") => create(app, user, query, headers, body),
        ("GET", "/settings") => Ok(settings()),
        ("PUT", "/settings") => Ok(settings()),
        (m, p) if p.starts_with("/attachment/") => {
            let Ok(id) = p["/attachment/".len()..].parse::<i64>() else {
                return error(StatusCode::BAD_REQUEST, "Invalid note id.");
            };
            if !crate::features::on(app, "files") {
                return error(if m == "GET" { StatusCode::NOT_FOUND } else { StatusCode::METHOD_NOT_ALLOWED }, "Attachments need the Files app.");
            }
            match m {
                "GET" => get_attachment(app, user, id, query),
                "POST" => put_attachment(app, user, id, headers, body),
                "DELETE" => delete_attachment(app, user, id, query),
                _ => Ok(error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.")),
            }
        }
        (m, p) if p.starts_with("/notes/") => {
            let Ok(id) = p["/notes/".len()..].parse::<i64>() else {
                return error(StatusCode::BAD_REQUEST, "Invalid note id.");
            };
            match m {
                "GET" => get(app, user, id, query, headers),
                "PUT" => update(app, user, id, query, headers, body),
                "DELETE" => delete(app, user, id),
                _ => Ok(error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.")),
            }
        }
        _ => Ok(error(StatusCode::NOT_FOUND, "Not found.")),
    };
    r.unwrap_or_else(internal)
}

fn settings() -> Response {
    respond(StatusCode::OK, &json!({ "notesPath": NOTES_PATH, "fileSuffix": ".md", "noteMode": "edit" }))
}

/// What the client wants to know about a note: all but what it excludes.
fn wanted_fields(query: &str) -> Vec<&'static str> {
    let without = query_value(query, "exclude").unwrap_or_default();
    let without: HashSet<&str> = without.split(',').map(str::trim).collect();
    FIELDS.into_iter().filter(|f| !without.contains(f)).collect()
}

/// `GET /notes` — all notes; `category` filters, `exclude` drops fields,
/// notes unchanged since `pruneBefore` carry only their id. Everything comes
/// in one answer (`chunkSize` is accepted, no cursor is ever handed out).
///
/// The apps delete their copies of notes that aren't in it, so when some
/// can't be read there is no list. Changes made elsewhere since the last
/// request are remembered with it.
fn list(app: &Shared, user: &User, query: &str, headers: &HeaderMap) -> anyhow::Result<Response> {
    use sha2::Digest;
    let category = query_value(query, "category");
    let fields = wanted_fields(query);
    let prune_before: Option<i64> = query_value(query, "pruneBefore").and_then(|v| v.parse().ok()).filter(|v| *v > 0);

    let mut folders = Vec::new();
    for f in app.store.folders(user.id)? {
        if holds_own_notes(app, &f)? {
            folders.push(f.id);
        }
    }
    let mut states = app.store.nc_note_states(user.id)?;
    let mut changed = Vec::new();
    let mut last_modified = 0;
    // The list's tag covers every note and the request's shape.
    let mut tag = sha2::Sha256::new();
    tag.update(query.as_bytes());
    let room = Room::new(usize::MAX, usize::MAX);
    let mut out = String::from("[");
    for item in app.store.items_in(&folders, ItemKind::Note)? {
        let item = item?;
        let Some(note) = item.note() else { continue };
        let mut n = NcNote::from_item(&item, &note);
        let (modified, new) = changed_at(&n, states.remove(&n.id).as_ref());
        changed.extend(new.map(|hash| (n.id, hash, modified)));
        n.modified = modified;
        if category.as_ref().is_some_and(|c| n.category != *c) {
            continue;
        }
        tag.update(n.etag().as_bytes());
        last_modified = last_modified.max(n.modified);
        let told = if prune_before.is_some_and(|p| n.modified < p) { json!({ "id": n.id }) } else { n.json(&fields) }.to_string();
        room.tell(told.len() + 1);
        if !room.is_left() {
            return Err(NoRoom.into());
        }
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(&told);
    }
    out.push(']');
    app.store.set_nc_note_states(user.id, &changed)?;
    // Those that are left weren't among the notes any more.
    app.store.forget_nc_notes(&states.into_keys().collect::<Vec<_>>())?;

    let etag = hex::encode(&tag.finalize()[..16]);
    if tag_matches(headers, header::IF_NONE_MATCH, &etag) == Some(true) {
        let mut r = with_etag(StatusCode::NOT_MODIFIED.into_response(), &etag);
        r.headers_mut().insert("X-Notes-API-Versions", versions_header());
        return Ok(r);
    }
    let mut r = with_etag(respond_with(StatusCode::OK, out), &etag);
    if last_modified > 0
        && let Ok(v) = HeaderValue::from_str(&super::webdav::http_date(last_modified))
    {
        r.headers_mut().insert(header::LAST_MODIFIED, v);
    }
    Ok(r)
}

/// `GET /notes/<id>`.
fn get(app: &Shared, user: &User, id: i64, query: &str, headers: &HeaderMap) -> anyhow::Result<Response> {
    let Some((_, _, n)) = own_note(app, user, id)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Note not found."));
    };
    let etag = n.etag();
    if tag_matches(headers, header::IF_NONE_MATCH, &etag) == Some(true) {
        let mut r = with_etag(StatusCode::NOT_MODIFIED.into_response(), &etag);
        r.headers_mut().insert("X-Notes-API-Versions", versions_header());
        return Ok(r);
    }
    Ok(with_etag(respond(StatusCode::OK, &n.json(&wanted_fields(query))), &etag))
}

/// `POST /notes` — a new note in the Notes folder.
fn create(app: &Shared, user: &User, query: &str, headers: &HeaderMap, body: &Bytes) -> anyhow::Result<Response> {
    let p = match write_params(query, headers, body) {
        Ok(p) => p,
        Err(r) => return Ok(*r),
    };
    let content = str_param(&p, "content").unwrap_or_default();
    let mut note = Note { body: content, ..Default::default() };
    note.subject = str_param(&p, "title").map(|t| clean_title(&t)).filter(|t| !t.is_empty()).unwrap_or_else(|| title_from_content(&note.body));
    if let Some(c) = str_param(&p, "category") {
        set_category(&mut note, &c);
    }
    note.pinned = bool_param(&p, "favorite").unwrap_or(false);
    let Some(folder) = app.store.folder_by_role(user.id, "notes")? else {
        return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "The account has no Notes folder."));
    };
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let id = app.store.insert_pim(user.id, folder.id, ItemKind::Note, &serde_json::to_string(&note)?, Some(&uid), WRITER)?;
    let item = app.store.item(id)?.ok_or_else(|| anyhow::anyhow!("note {id} vanished"))?;
    let mut n = NcNote::from_item(&item, &note);
    n.modified = int_param(&p, "modified").filter(|m| *m > 0).unwrap_or_else(now);
    app.store.set_nc_note_state(user.id, id, &n.hash(), n.modified)?;
    Ok(with_etag(respond(StatusCode::OK, &n.json(&FIELDS)), &n.etag()))
}

/// `PUT /notes/<id>` — change some or all fields; with `If-Match`, only if
/// the note is still the one the app knows (else `412` with the current one).
fn update(app: &Shared, user: &User, id: i64, query: &str, headers: &HeaderMap, body: &Bytes) -> anyhow::Result<Response> {
    let Some((item, mut note, current)) = own_note(app, user, id)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Note not found."));
    };
    if tag_matches(headers, header::IF_MATCH, &current.etag()) == Some(false) {
        return Ok(with_etag(respond(StatusCode::PRECONDITION_FAILED, &current.json(&FIELDS)), &current.etag()));
    }
    let p = match write_params(query, headers, body) {
        Ok(p) => p,
        Err(r) => return Ok(*r),
    };
    let before = (note.subject.clone(), note.body.clone(), category_of(&note));
    if let Some(c) = str_param(&p, "content") {
        note.body = c;
    }
    if let Some(t) = str_param(&p, "title") {
        let t = clean_title(&t);
        note.subject = if t.is_empty() { title_from_content(&note.body) } else { t };
    }
    // Apps send the category back as they got it: leave notebook and section
    // alone then (a section may itself contain a slash).
    if let Some(c) = str_param(&p, "category").filter(|c| *c != before.2) {
        set_category(&mut note, &c);
    }
    if let Some(f) = bool_param(&p, "favorite") {
        note.pinned = f;
    }
    let changed_text = before != (note.subject.clone(), note.body.clone(), category_of(&note));
    let mut n = NcNote::from_item(&item, &note);
    // The app's time if it sent one; else now when the text changed, and the
    // old time when only the favourite mark did (as Nextcloud does).
    n.modified = int_param(&p, "modified").filter(|m| *m > 0).unwrap_or(if changed_text { now() } else { current.modified });
    if n.hash() != current.hash() {
        app.store.update_pim(item.id, &serde_json::to_string(&note)?, WRITER)?;
    }
    app.store.set_nc_note_state(user.id, item.id, &n.hash(), n.modified)?;
    Ok(with_etag(respond(StatusCode::OK, &n.json(&FIELDS)), &n.etag()))
}

/// `DELETE /notes/<id>`.
fn delete(app: &Shared, user: &User, id: i64) -> anyhow::Result<Response> {
    let Some((item, _, _)) = own_note(app, user, id)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Note not found."));
    };
    app.store.delete_item(item.id, WRITER)?;
    app.store.db().execute("DELETE FROM nc_notes WHERE item_id = ?1", [item.id])?;
    Ok(respond(StatusCode::OK, &json!([])))
}

// ----------------------------------------------------------- attachments

/// Where the apps find an attachment: `.attachments.<note id>/<name>`.
fn attachment_path(note_id: i64, name: &str) -> String {
    format!(".attachments.{note_id}/{name}")
}

/// The file name in an attachment path: what follows the last slash.
fn attachment_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or("").trim()
}

/// A name for a new attachment that no other attachment of the note has:
/// `photo.jpg`, then `photo (2).jpg`, ….
fn unique_attachment_name(note: &Note, wanted: &str) -> String {
    let taken = |n: &str| note.attachments.iter().any(|a| a.name.eq_ignore_ascii_case(n));
    if !taken(wanted) {
        return wanted.to_string();
    }
    let (stem, ext) = match wanted.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (wanted, String::new()),
    };
    (2..).map(|i| format!("{stem} ({i}){ext}")).find(|n| !taken(n)).expect("unbounded")
}

/// The file sent with `POST /attachment/<id>`: the `file` part of a
/// multipart form, or else the whole body (name from `?name=` is not
/// offered by the apps, so it is `attachment`). Returns `(name, type, bytes)`.
fn uploaded_file<'a>(headers: &HeaderMap, body: &'a [u8]) -> Option<(String, String, &'a [u8])> {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !ct.to_ascii_lowercase().starts_with("multipart/form-data") {
        let ct = if ct.is_empty() { "application/octet-stream" } else { ct };
        return (!body.is_empty()).then(|| ("attachment".into(), ct.to_string(), body));
    }
    let boundary = ct.split(';').map(str::trim).find_map(|p| p.strip_prefix("boundary=").or_else(|| p.strip_prefix("BOUNDARY=")))?.trim_matches('"');
    // RFC 2046, 5.1.1.
    if !(1..=70).contains(&boundary.len()) {
        return None;
    }
    let mut fallback = None;
    for part in form_parts(body, format!("--{boundary}").as_bytes()) {
        // What is said about a part is short.
        let Some(end) = part.get(..16 * 1024).unwrap_or(part).windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&part[..end]).into_owned();
        let data = &part[end + 4..];
        let disp = head.lines().find(|l| l.to_ascii_lowercase().starts_with("content-disposition:")).unwrap_or("");
        let field = disp_param(disp, "name");
        let Some(filename) = disp_param(disp, "filename") else { continue };
        let ptype = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-type")).map(|(_, v)| v.trim().to_string()))
            .unwrap_or_else(|| "application/octet-stream".into());
        let f = (filename, ptype, data);
        if field.as_deref() == Some("file") {
            return Some(f);
        }
        fallback.get_or_insert(f);
    }
    fallback
}

fn disp_param(disp: &str, key: &str) -> Option<String> {
    disp.split(';').map(str::trim).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k.trim().eq_ignore_ascii_case(key)).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// The parts of a form between the lines that begin with `delim`, without the
/// line ends that belong to those.
fn form_parts<'a>(body: &'a [u8], delim: &[u8]) -> Vec<&'a [u8]> {
    let mut parts = Vec::new();
    // Where the part begins that is gone through.
    let mut open = None;
    let mut line = 0;
    while line < body.len() && parts.len() < MAX_FORM_PARTS {
        let next = body[line..].iter().position(|b| *b == b'\n').map_or(body.len(), |at| line + at + 1);
        if body[line..next].starts_with(delim) {
            if let Some(from) = open {
                let part: &[u8] = &body[from..line];
                parts.push(part.strip_suffix(b"\r\n").or_else(|| part.strip_suffix(b"\n")).unwrap_or(part));
            }
            open = Some(next);
        }
        line = next;
    }
    parts
}

/// `GET /attachment/<id>?path=…` — the file. Any error is `404`.
fn get_attachment(app: &Shared, user: &User, id: i64, query: &str) -> anyhow::Result<Response> {
    let not_found = || error(StatusCode::NOT_FOUND, "Attachment not found.");
    let Some((_, note, _)) = own_note(app, user, id)? else { return Ok(not_found()) };
    let name = query_value(query, "path").unwrap_or_default();
    let name = attachment_name(&name);
    let Some(att) = note.attachments.iter().find(|a| a.name == name).or_else(|| note.attachments.iter().find(|a| a.name.eq_ignore_ascii_case(name))) else {
        return Ok(not_found());
    };
    let Some(it) = crate::webmail::drive_api::can_open(app, user, att.item).filter(|it| it.kind == "file") else { return Ok(not_found()) };
    let Some(mut r) = crate::filebody::answer(&crate::webmail::drive_api::file_path(app, it.drive_id, it.id)) else { return Ok(not_found()) };
    let ct = if it.content_type.is_empty() { "application/octet-stream".to_string() } else { it.content_type.clone() };
    if let Ok(v) = HeaderValue::from_str(&ct) {
        r.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    r.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    Ok(r)
}

/// `POST /attachment/<id>` — store the file in the *Notes* folder of the
/// personal drive and attach it to the note.
fn put_attachment(app: &Shared, user: &User, id: i64, headers: &HeaderMap, body: &Bytes) -> anyhow::Result<Response> {
    let Some((item, mut note, _)) = own_note(app, user, id)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Note not found."));
    };
    let Some((name, ct, data)) = uploaded_file(headers, body) else {
        return Ok(error(StatusCode::BAD_REQUEST, "No file in the request."));
    };
    let name: String = attachment_name(&name).chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(200).collect();
    if name.is_empty() || name == "." || name == ".." {
        return Ok(error(StatusCode::BAD_REQUEST, "Invalid file name."));
    }
    if note.attachments.len() >= crate::webmail::pim_api::MAX_NOTE_ATTACHMENTS {
        return Ok(error(StatusCode::BAD_REQUEST, "This note has too many attachments."));
    }
    let name = unique_attachment_name(&note, &name);
    let drive = app.store.ensure_personal_drive(user.id)?;
    let folder = app.store.ensure_folders(drive, "Notes", user.id)?;
    let file = match crate::webmail::drive_api::store_new_file(app, user, drive, folder, &name, &ct, data) {
        Ok(f) => f,
        Err((status, msg)) => return Ok(error(status, &msg)),
    };
    let it = app.store.drive_item(file)?.ok_or_else(|| anyhow::anyhow!("file {file} vanished"))?;
    note.attachments.push(crate::model::NoteAttachment { item: it.id, name: name.clone(), size: it.size, content_type: it.content_type, kind: it.kind, doc: it.doc_id });
    app.store.update_pim(item.id, &serde_json::to_string(&note)?, WRITER)?;
    // The text didn't change: keep the note's change time and tag as the app knows them.
    Ok(respond(StatusCode::OK, &json!({ "filename": attachment_path(id, &name) })))
}

/// `DELETE /attachment/<id>?path=…` — detach the file and move it to the
/// recycle bin of the personal drive.
fn delete_attachment(app: &Shared, user: &User, id: i64, query: &str) -> anyhow::Result<Response> {
    let Some((item, mut note, _)) = own_note(app, user, id)? else {
        return Ok(error(StatusCode::NOT_FOUND, "Note not found."));
    };
    let path = query_value(query, "path").unwrap_or_default();
    let name = attachment_name(&path);
    if name.is_empty() {
        return Ok(error(StatusCode::BAD_REQUEST, "Invalid file name."));
    }
    let Some(pos) = note.attachments.iter().position(|a| a.name == name) else {
        return Ok(error(StatusCode::NOT_FOUND, "Attachment not found."));
    };
    let att = note.attachments.remove(pos);
    app.store.update_pim(item.id, &serde_json::to_string(&note)?, WRITER)?;
    // Only a file of the person's own drive goes to the bin; a linked file
    // from elsewhere is just detached.
    let personal = app.store.ensure_personal_drive(user.id)?;
    if let Some(it) = app.store.drive_item(att.item)?
        && it.drive_id == personal
        && it.kind == "file"
    {
        app.store.trash_item(it.id, user.id)?;
    }
    Ok(respond(StatusCode::OK, &json!([])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_map_to_notebook_and_section() {
        let mut n = Note::default();
        set_category(&mut n, "Work/Projects/Ondura");
        assert_eq!((n.notebook.as_str(), n.section.as_str()), ("Work", "Projects / Ondura"));
        set_category(&mut n, " Recipes ");
        assert_eq!((n.notebook.as_str(), n.section.as_str()), ("Recipes", ""));
        assert_eq!(category_of(&n), "Recipes");
        n.section = "Cakes".into();
        assert_eq!(category_of(&n), "Recipes/Cakes");
        set_category(&mut n, "");
        assert_eq!((n.notebook.as_str(), n.section.as_str()), ("", ""));
        assert_eq!(title_from_content("\n# Shopping list\n- milk"), "Shopping list");
        assert_eq!(title_from_content(""), "New note");
    }

    #[test]
    fn files_come_in_forms() {
        let file = |ct: &str, body: &[u8]| {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ct).unwrap());
            uploaded_file(&h, body).map(|(name, ct, data)| (name, ct, data.to_vec()))
        };
        let form = "multipart/form-data; boundary=\"XyZ\"";
        let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nno file\r\n--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
                     Content-Type: image/png\r\n\r\none --XyZ\r\n\r\n\r\n--XyZ--\r\n";
        // What only looks like the end of the part belongs to the file.
        assert_eq!(file(form, body), Some(("a.png".into(), "image/png".into(), b"one --XyZ\r\n\r\n".to_vec())));
        assert_eq!(file("image/png", b"x"), Some(("attachment".into(), "image/png".into(), b"x".to_vec())));
        assert_eq!(file("image/png", b""), None);
        assert_eq!(file("multipart/form-data; boundary=", b"--\r\n--\r\n"), None);
        assert_eq!(file(&format!("multipart/form-data; boundary={}", "x".repeat(71)), b"--"), None);
        // A form of nothing but ends, and one that nearly ends all the time.
        let started = std::time::Instant::now();
        assert_eq!(file(form, &b"--XyZ\n".repeat(1_000_000)), None);
        let long = "x".repeat(70);
        assert_eq!(file(&format!("multipart/form-data; boundary={long}"), format!("--{}y", &long[1..]).repeat(100_000).as_bytes()), None);
        assert!(started.elapsed().as_secs() < 5);
    }
}

#[cfg(test)]
mod api_tests {
    use std::collections::BTreeMap;

    use axum::body::Bytes;
    use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
    use base64::Engine;
    use serde_json::{json, Value};

    use crate::app::{App, Shared};
    use crate::model::{ItemKind, Note};

    const BASE: &str = "/index.php/apps/notes/api/v1";

    fn auth(app: &Shared, user: &crate::store::User) -> HeaderMap {
        let mut st = app.store.settings(user.id).unwrap();
        st.nextcloud = true;
        app.store.set_settings(user.id, &st).unwrap();
        let pw = app.store.create_app_password(user.id, "Notes").unwrap();
        let mut h = HeaderMap::new();
        let enc = base64::engine::general_purpose::STANDARD.encode(format!("{}:{pw}", user.email));
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Basic {enc}")).unwrap());
        h
    }

    async fn call(app: &Shared, method: &str, path: &str, query: &str, headers: &HeaderMap, body: Value) -> (StatusCode, HeaderMap, Value) {
        let body = if body.is_null() { Bytes::new() } else { Bytes::from(body.to_string()) };
        let r = super::super::handle(app.clone(), Method::from_bytes(method.as_bytes()).unwrap(), path, query, headers, body).await;
        let (status, h) = (r.status(), r.headers().clone());
        let b = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
        (status, h, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn notes_roundtrip_through_the_api() {
        let (app, user) = App::test();
        // Without the Nextcloud apps turned on for the account: no access.
        let (s, _, _) = call(&app, "GET", &format!("{BASE}/notes"), "", &HeaderMap::new(), Value::Null).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let h = auth(&app, &user);

        // The capabilities announce the API.
        let (s, _, caps) = call(&app, "GET", "/ocs/v2.php/cloud/capabilities", "format=json", &h, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(caps["ocs"]["data"]["capabilities"]["notes"]["api_version"], json!(["1.3", "1.4"]));

        // Create, with a category that maps onto notebook and section.
        let (s, hd, n) = call(&app, "POST", &format!("{BASE}/notes"), "", &h, json!({ "title": "Shopping", "content": "- milk", "category": "Home/Lists", "favorite": true })).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(hd.get("X-Notes-API-Versions").unwrap(), "1.3, 1.4");
        let id = n["id"].as_i64().unwrap();
        assert_eq!((n["title"].as_str(), n["category"].as_str(), n["favorite"].as_bool()), (Some("Shopping"), Some("Home/Lists"), Some(true)));
        let item = app.store.item(id).unwrap().unwrap();
        let note = item.note().unwrap();
        assert_eq!((note.notebook.as_str(), note.section.as_str(), note.pinned, note.body.as_str()), ("Home", "Lists", true, "- milk"));

        // A note written in the web app shows up too, titled from its text when it has none.
        let folder = app.store.folder_by_role(user.id, "notes").unwrap().unwrap();
        let web = Note { subject: "Ideas".into(), body: "one".into(), ..Default::default() };
        let web_id = app.store.insert_pim(user.id, folder.id, ItemKind::Note, &serde_json::to_string(&web).unwrap(), None, "webmail").unwrap();
        let (s, hd, list) = call(&app, "GET", &format!("{BASE}/notes"), "", &h, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(list.as_array().unwrap().len(), 2);
        let list_tag = hd.get(header::ETAG).unwrap().clone();
        assert!(hd.get(header::LAST_MODIFIED).is_some());

        // Unchanged list: 304. Category filter and exclude.
        let mut h2 = h.clone();
        h2.insert(header::IF_NONE_MATCH, list_tag);
        assert_eq!(call(&app, "GET", &format!("{BASE}/notes"), "", &h2, Value::Null).await.0, StatusCode::NOT_MODIFIED);
        let (_, _, only) = call(&app, "GET", &format!("{BASE}/notes"), "category=Home%2FLists&exclude=content", &h, Value::Null).await;
        assert_eq!(only.as_array().unwrap().len(), 1);
        assert!(only[0].get("content").is_none() && only[0]["title"] == "Shopping");

        // pruneBefore: notes not changed since then come as bare ids.
        let later = crate::store::now() + 3600;
        let (_, _, pruned) = call(&app, "GET", &format!("{BASE}/notes"), &format!("pruneBefore={later}"), &h, Value::Null).await;
        assert!(pruned.as_array().unwrap().iter().all(|n| n.as_object().unwrap().len() == 1));

        // Update with a stale ETag: 412 with the current note.
        let (_, _, cur) = call(&app, "GET", &format!("{BASE}/notes/{id}"), "", &h, Value::Null).await;
        let tag = cur["etag"].as_str().unwrap().to_string();
        let mut stale = h.clone();
        stale.insert(header::IF_MATCH, HeaderValue::from_static("\"nope\""));
        let (s, _, body) = call(&app, "PUT", &format!("{BASE}/notes/{id}"), "", &stale, json!({ "content": "x" })).await;
        assert_eq!(s, StatusCode::PRECONDITION_FAILED);
        assert_eq!(body["content"], "- milk");
        // With the right one it goes through; the category sent back as is
        // leaves notebook and section alone.
        let mut fresh = h.clone();
        fresh.insert(header::IF_MATCH, HeaderValue::from_str(&format!("\"{tag}\"")).unwrap());
        let (s, _, upd) = call(&app, "PUT", &format!("{BASE}/notes/{id}"), "", &fresh, json!({ "content": "- milk\n- bread", "category": "Home/Lists", "modified": 1_700_000_000 })).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(upd["modified"], 1_700_000_000);
        assert_ne!(upd["etag"].as_str().unwrap(), tag);
        assert_eq!(app.store.item(id).unwrap().unwrap().note().unwrap().body, "- milk\n- bread");

        // A change made elsewhere gets a new change time.
        let mut n2 = app.store.item(id).unwrap().unwrap().note().unwrap();
        n2.body = "changed on the web".into();
        app.store.update_pim(id, &serde_json::to_string(&n2).unwrap(), "webmail").unwrap();
        let (_, _, got) = call(&app, "GET", &format!("{BASE}/notes/{id}"), "", &h, Value::Null).await;
        assert!(got["modified"].as_i64().unwrap() > 1_700_000_000);
        assert_eq!(got["content"], "changed on the web");

        // Delete; someone else's note or a missing one is not found.
        let (s, _, _) = call(&app, "DELETE", &format!("{BASE}/notes/{web_id}"), "", &h, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert!(app.store.item(web_id).unwrap().is_none());
        assert_eq!(call(&app, "GET", &format!("{BASE}/notes/{web_id}"), "", &h, Value::Null).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "GET", &format!("{BASE}/notes/abc"), "", &h, Value::Null).await.0, StatusCode::BAD_REQUEST);
        let (s, _, settings) = call(&app, "GET", &format!("{BASE}/settings"), "", &h, Value::Null).await;
        assert_eq!((s, settings["fileSuffix"].as_str()), (StatusCode::OK, Some(".md")));
    }

    async fn raw(app: &Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Vec<u8>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let r = super::super::handle(app.clone(), method, path, query, headers, Bytes::from(body)).await;
        let (status, h) = (r.status(), r.headers().clone());
        (status, h, axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn attachments_upload_download_and_delete() {
        let (app, user) = App::test();
        let h = auth(&app, &user);
        let (_, _, n) = call(&app, "POST", "/index.php/apps/notes/api/v1.4/notes", "", &h, json!({ "title": "Trip", "content": "photos" })).await;
        let id = n["id"].as_i64().unwrap();
        let tag = n["etag"].clone();

        // Upload as the apps do: multipart with a `file` part, twice the same name.
        let mut mh = h.clone();
        mh.insert(header::CONTENT_TYPE, HeaderValue::from_static("multipart/form-data; boundary=XyZ"));
        let form = b"--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"beach.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\nbytes\r\n--XyZ--\r\n".to_vec();
        let (s, _, b) = raw(&app, Method::POST, &format!("{BASE}/attachment/{id}"), "", &mh, form.clone()).await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["filename"], format!(".attachments.{id}/beach.png"));
        let (_, _, b) = raw(&app, Method::POST, &format!("{BASE}/attachment/{id}"), "", &mh, form).await;
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["filename"], format!(".attachments.{id}/beach (2).png"));

        // It is a real attachment of the note, stored in the personal drive.
        let note = app.store.item(id).unwrap().unwrap().note().unwrap();
        assert_eq!(note.attachments.len(), 2);
        assert_eq!(note.attachments[0].content_type, "image/png");
        // Attaching doesn't change what the app sees of the note.
        let (_, _, again) = call(&app, "GET", &format!("{BASE}/notes/{id}"), "", &h, Value::Null).await;
        assert_eq!(again["etag"], tag);

        // Download by path (also by the bare name).
        let (s, hd, data) = raw(&app, Method::GET, &format!("{BASE}/attachment/{id}"), &format!("path=.attachments.{id}%2Fbeach.png"), &h, vec![]).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(hd.get(header::CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(data, b"\x89PNG\r\nbytes");
        assert_eq!(raw(&app, Method::GET, &format!("{BASE}/attachment/{id}"), "path=beach%20(2).png", &h, vec![]).await.0, StatusCode::OK);
        assert_eq!(raw(&app, Method::GET, &format!("{BASE}/attachment/{id}"), "path=nope.png", &h, vec![]).await.0, StatusCode::NOT_FOUND);

        // Delete: detached and in the recycle bin.
        let file = note.attachments[0].item;
        let (s, _, _) = raw(&app, Method::DELETE, &format!("{BASE}/attachment/{id}"), &format!("path=.attachments.{id}/beach.png"), &h, vec![]).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(app.store.item(id).unwrap().unwrap().note().unwrap().attachments.len(), 1);
        assert!(app.store.is_trashed(file).unwrap());
        assert_eq!(raw(&app, Method::DELETE, &format!("{BASE}/attachment/{id}"), "path=beach.png", &h, vec![]).await.0, StatusCode::NOT_FOUND);
        // Not a multipart form and empty: bad request.
        assert_eq!(raw(&app, Method::POST, &format!("{BASE}/attachment/{id}"), "", &h, vec![]).await.0, StatusCode::BAD_REQUEST);
    }

    /// The apps delete their copies of notes that aren't in the list.
    #[tokio::test]
    async fn the_list_is_complete_or_there_is_none() {
        let (app, user) = App::test();
        let h = auth(&app, &user);
        let folder = app.store.folder_by_role(user.id, "notes").unwrap().unwrap().id;
        // More than are read at once, and more than were listed before.
        let db = |sql: &str| app.store.db().execute_batch(sql).unwrap();
        let note = serde_json::to_string(&Note { subject: "One of many".into(), ..Default::default() }).unwrap();
        {
            let mut db = app.store.db();
            let tx = db.transaction().unwrap();
            for _ in 0..5_100 {
                tx.execute("INSERT INTO items (user_id, folder_id, kind, data, received, modseq, created_modseq) VALUES (?1, ?2, 'note', ?3, 5, 1, 1)", crate::db::params![user.id, folder, note.as_str()]).unwrap();
            }
            tx.commit().unwrap();
        }
        let get = async || call(&app, "GET", &format!("{BASE}/notes"), "exclude=content", &h, Value::Null).await;
        assert_eq!(get().await.2.as_array().unwrap().len(), 5_100);
        db("ALTER TABLE nc_notes RENAME TO away");
        let (status, _, body) = get().await;
        db("ALTER TABLE away RENAME TO nc_notes");
        assert_eq!((status, body), (StatusCode::INTERNAL_SERVER_ERROR, json!({ "message": "Internal error" })));
        assert_eq!(get().await.2.as_array().unwrap().len(), 5_100);
    }

    #[tokio::test]
    async fn the_api_follows_the_notes_feature() {
        let (app, user) = App::test();
        let h = auth(&app, &user);
        crate::features::set(&app, &BTreeMap::from([("notes".to_string(), false)])).unwrap();
        let (s, _, body) = call(&app, "GET", &format!("{BASE}/notes"), "", &h, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(body["feature"], "notes");
        let (_, _, caps) = call(&app, "GET", "/ocs/v2.php/cloud/capabilities", "", &h, Value::Null).await;
        assert!(caps["ocs"]["data"]["capabilities"].get("notes").is_none());

        // Notes on, Files off: notes still work, the file access doesn't.
        crate::features::set(&app, &BTreeMap::from([("notes".to_string(), true), ("files".to_string(), false)])).unwrap();
        assert_eq!(call(&app, "GET", &format!("{BASE}/notes"), "", &h, Value::Null).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/status.php", "", &HeaderMap::new(), Value::Null).await.0, StatusCode::OK);
        let (_, _, caps) = call(&app, "GET", "/ocs/v2.php/cloud/capabilities", "", &h, Value::Null).await;
        assert!(caps["ocs"]["data"]["capabilities"].get("files").is_none());
        assert_eq!(caps["ocs"]["data"]["capabilities"]["notes"]["api_version"], json!(["1.3"]));
        let (_, _, n) = call(&app, "POST", &format!("{BASE}/notes"), "", &h, json!({ "content": "x" })).await;
        let r = super::super::handle(app.clone(), Method::POST, &format!("{BASE}/attachment/{}", n["id"]), "", &h, Bytes::from_static(b"data")).await;
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(call(&app, "PROPFIND", "/remote.php/dav/files/x/", "", &h, Value::Null).await.0, StatusCode::FORBIDDEN);

        // Both off: nothing of the Nextcloud surface is there.
        crate::features::set(&app, &BTreeMap::from([("notes".to_string(), false)])).unwrap();
        assert_eq!(call(&app, "GET", "/status.php", "", &HeaderMap::new(), Value::Null).await.0, StatusCode::NOT_FOUND);
    }
}
