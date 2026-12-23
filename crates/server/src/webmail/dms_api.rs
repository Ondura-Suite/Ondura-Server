//! The document archive (see [`crate::dms`]) in the web app.
//!
//! `archive` is the owner's account id (one's own when left out).
//!
//! - `GET /dms/archives`: one's own archive and those shared with one.
//! - `GET /dms/docs?archive=&q=&correspondent=&type=&tags=1,2&inbox=1&from=&to=&trash=1&sort=&asc=1&offset=&limit=`,
//!   or `?shared=1` for documents shared one by one.
//! - `GET /dms/doc?id=`, `POST /dms/doc` (`{ id, title?, created?, correspondent?, type?, tags?, asn?, note? }`),
//!   `POST /dms/doc/delete|restore|purge|reassign` (`{ id }`), `POST /dms/trash/empty` (`{ archive }`),
//!   `POST /dms/duplicates/delete` (`{ archive }`: duplicates to the bin),
//!   `POST /dms/bulk` (`{ ids, addTags?, removeTags?, correspondent?, type?, created?, done?, inbox?,
//!   reassign?, delete?, restore?, purge? }`).
//! - `GET /dms/labels?archive=`, `POST /dms/label` (`{ archive, id?, kind, name, color, match, algorithm, insensitive, inbox }`),
//!   `POST /dms/label/delete` (`{ id }`).
//! - `GET /dms/shares?archive=&doc=`, `POST /dms/share` (`{ archive, doc, email, role }`), `POST /dms/share/delete` (`{ archive, doc, user }`).
//! - `GET /dms/learning?archive=`, `POST /dms/learn` (`{ archive }`), `GET /dms/next-asn?archive=`.
//! - `POST /dms/from-drive` (`{ items, archive?, keep?, folderTags? }`), `POST /dms/from-mail` (`{ message, index, archive? }`).
//! - Binary: `POST /dms/upload?archive=&name=` (the file as the body), `GET /dms/file/<id>[?download=1]`, `GET /dms/thumb/<id>`.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::mail_api::{decode, query_param};
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::cloud::Role;
use crate::dms::{self, Doc, FileError, Filter, Label, Update};
use crate::http::Taken;
use crate::store::User;

/// Documents one request changes, and files it takes into the archive, at most.
const MOST_AT_ONCE: usize = if cfg!(test) { 50 } else { 5000 };

fn forbidden() -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, "You don't have access to this.".into())
}

fn num(query: &str, key: &str) -> Option<i64> {
    query_param(query, key).and_then(|v| v.parse().ok())
}

/// The archive asked for and one's role in it (404 when one has none).
fn archive(app: &Shared, user: &User, owner: Option<i64>) -> Result<(i64, Role), (StatusCode, String)> {
    let owner = owner.filter(|o| *o > 0).unwrap_or(user.id);
    let role = app.store.dms_archive_role(user.id, owner).map_err(internal)?.ok_or_else(not_found)?;
    Ok((owner, role))
}

fn writable(app: &Shared, user: &User, owner: Option<i64>) -> Result<i64, (StatusCode, String)> {
    let (owner, role) = archive(app, user, owner)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    Ok(owner)
}

/// A document and one's role on it.
fn open(app: &Shared, user: &User, id: i64) -> Result<(Doc, Role), (StatusCode, String)> {
    let d = app.store.dms_doc(id).map_err(internal)?.ok_or_else(not_found)?;
    let role = app.store.dms_doc_role(user.id, &d).map_err(internal)?.ok_or_else(not_found)?;
    Ok((d, role))
}

fn open_writable(app: &Shared, user: &User, id: i64) -> Result<Doc, (StatusCode, String)> {
    let (d, role) = open(app, user, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    Ok(d)
}

fn is_pdf(d: &Doc) -> bool {
    dms::extract::is_pdf(&d.file_name, &d.content_type)
}

fn has_preview(d: &Doc) -> bool {
    (is_pdf(d) && dms::extract::have_pdftoppm()) || dms::extract::is_image(&d.file_name, &d.content_type)
}

fn doc_json(d: &Doc, role: Role) -> Value {
    let mut v = serde_json::to_value(d).unwrap_or(Value::Null);
    v["role"] = json!(role.as_str());
    v["preview"] = json!(has_preview(d));
    v
}

/// The names of a document's labels, for those who don't see the
/// archive's label list (documents shared one by one).
struct Names {
    labels: HashMap<i64, Label>,
    people: HashMap<i64, (String, String)>,
}

impl Names {
    fn of(app: &Shared, docs: &[Doc]) -> anyhow::Result<Names> {
        let labels: HashSet<i64> = docs.iter().flat_map(|d| d.tags.iter().copied().chain([d.correspondent, d.doc_type])).collect();
        let labels = app.store.dms_labels_of(&Vec::from_iter(labels))?.into_iter().map(|l| (l.id, l)).collect();
        let people: HashSet<i64> = docs.iter().flat_map(|d| [d.owner_id, d.added_by]).collect();
        Ok(Names { labels, people: app.store.names_of(&Vec::from_iter(people))? })
    }

    fn labels(&self, d: &Doc) -> Value {
        let name = |id: i64| self.labels.get(&id).map(|l| json!({ "id": l.id, "name": l.name, "color": l.color, "inbox": l.inbox }));
        json!({
            "correspondent": name(d.correspondent),
            "type": name(d.doc_type),
            "tags": d.tags.iter().filter_map(|t| name(*t)).collect::<Vec<_>>(),
        })
    }

    fn person(&self, id: i64) -> &str {
        self.people.get(&id).map_or("", |(_, name)| name)
    }
}

pub fn archives(app: &Shared, user: &User) -> ApiResult {
    let list = app.store.dms_archives(user.id).map_err(internal)?;
    let (_, shared) = app.store.dms_shared_docs(user.id, 0, 0).map_err(internal)?;
    Ok(json!({ "archives": list, "sharedDocs": shared, "ocr": dms::extract::ocr_available(), "preview": dms::extract::have_pdftoppm() }))
}

pub fn docs(app: &Shared, user: &User, query: &str) -> ApiResult {
    let limit = num(query, "limit").unwrap_or(100);
    let offset = num(query, "offset").unwrap_or(0);
    if query_param(query, "shared") == Some("1") {
        let (ids, total) = app.store.dms_shared_docs(user.id, offset, limit.max(1)).map_err(internal)?;
        let docs = app.store.dms_docs(&ids).map_err(internal)?;
        let names = Names::of(app, &docs).map_err(internal)?;
        let mut out = Vec::new();
        for d in docs {
            // Not when it was taken back this moment.
            if let Some(role) = app.store.dms_doc_role(user.id, &d).map_err(internal)? {
                let mut v = doc_json(&d, role);
                v["names"] = names.labels(&d);
                v["ownerName"] = json!(names.person(d.owner_id));
                out.push(v);
            }
        }
        return Ok(json!({ "docs": out, "total": total }));
    }
    let (owner, role) = archive(app, user, num(query, "archive"))?;
    let text = |k: &str| query_param(query, k).map(decode).unwrap_or_default();
    let f = Filter {
        query: text("q"),
        correspondent: num(query, "correspondent"),
        doc_type: num(query, "type"),
        tags: text("tags").split(',').filter_map(|t| t.trim().parse().ok()).collect(),
        inbox: query_param(query, "inbox") == Some("1"),
        dups: query_param(query, "dups") == Some("1"),
        from: dms::dates::clean(&text("from")).unwrap_or_default(),
        to: dms::dates::clean(&text("to")).unwrap_or_default(),
        trash: query_param(query, "trash") == Some("1"),
        sort: text("sort"),
        asc: query_param(query, "asc") == Some("1"),
        offset,
        limit,
    };
    let (list, total) = app.store.dms_find(owner, &f).map_err(internal)?;
    Ok(json!({ "docs": list.iter().map(|d| doc_json(d, role)).collect::<Vec<_>>(), "total": total }))
}

pub fn doc(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (d, role) = open(app, user, num(query, "id").ok_or_else(|| bad("id required"))?)?;
    let mut v = doc_json(&d, role);
    v["content"] = json!(app.store.dms_content(d.id).map_err(internal)?);
    let names = Names::of(app, std::slice::from_ref(&d)).map_err(internal)?;
    v["names"] = names.labels(&d);
    v["ownerName"] = json!(names.person(d.owner_id));
    v["addedByName"] = json!(names.person(d.added_by));
    // Whether the person sees the whole archive (its labels) or only this document.
    v["inArchive"] = json!(app.store.dms_archive_role(user.id, d.owner_id).map_err(internal)?.is_some());
    v["canShare"] = json!(d.owner_id == user.id);
    if d.owner_id == user.id {
        v["shares"] = json!(app.store.dms_shares(d.owner_id, d.id).map_err(internal)?);
    }
    Ok(v)
}

#[derive(Deserialize)]
struct DocChange {
    id: i64,
    title: Option<String>,
    created: Option<String>,
    correspondent: Option<i64>,
    #[serde(rename = "type")]
    doc_type: Option<i64>,
    tags: Option<Vec<i64>>,
    asn: Option<i64>,
    note: Option<String>,
}

pub fn save_doc(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: DocChange = parse(body)?;
    let (d, role) = open(app, user, b.id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    // Labels are the archive's; who has only this document changes the rest.
    let in_archive = app.store.dms_archive_role(user.id, d.owner_id).map_err(internal)?.is_some_and(|r| r.can_write());
    let u = Update {
        title: b.title,
        created: b.created,
        note: b.note,
        correspondent: b.correspondent.filter(|_| in_archive),
        doc_type: b.doc_type.filter(|_| in_archive),
        tags: b.tags.filter(|_| in_archive),
        asn: b.asn.filter(|_| in_archive),
    };
    let d = app.store.dms_update(d.id, &u).map_err(internal)?;
    dms::wake();
    Ok(doc_json(&d, role))
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

pub fn delete_doc(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let d = open_writable(app, user, b.id)?;
    app.store.dms_trash(d.id, true).map_err(internal)?;
    Ok(json!({ "ok": true, "days": dms::TRASH_DAYS }))
}

pub fn restore_doc(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let d = open_writable(app, user, b.id)?;
    app.store.dms_trash(d.id, false).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

pub fn purge_doc(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (d, _) = open(app, user, b.id)?;
    if d.owner_id != user.id || d.deleted == 0 {
        return Err(forbidden());
    }
    dms::purge(app, d.owner_id, d.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

pub fn empty_trash(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        archive: Option<i64>,
    }
    let b: B = parse(body)?;
    let (owner, role) = archive(app, user, b.archive)?;
    if role != Role::Owner {
        return Err(forbidden());
    }
    let ids = app.store.dms_trashed(owner).map_err(internal)?;
    for id in &ids {
        dms::purge(app, owner, *id).map_err(internal)?;
    }
    Ok(json!({ "removed": ids.len() }))
}

/// Duplicates of an archive go to the bin; the oldest copy of each file stays.
pub fn delete_duplicates(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        archive: Option<i64>,
    }
    let b: B = parse(body)?;
    let owner = writable(app, user, b.archive)?;
    let removed = app.store.dms_trash_duplicates(owner).map_err(internal)?;
    Ok(json!({ "removed": removed, "days": dms::TRASH_DAYS }))
}

/// Assign a document again: what was assigned automatically is taken off,
/// then rules and what was learned run once more. It stays in the inbox:
/// this is not a check by a person.
fn assign_again(app: &Shared, d: &Doc, model: Option<&dms::learn::Model>) -> anyhow::Result<()> {
    let auto = &d.auto;
    let mut u = Update::default();
    if auto.get("correspondent").and_then(Value::as_i64) == Some(d.correspondent) {
        u.correspondent = Some(0);
    }
    if auto.get("type").and_then(Value::as_i64) == Some(d.doc_type) {
        u.doc_type = Some(0);
    }
    let auto_tags: Vec<i64> = auto.get("tags").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    u.tags = Some(d.tags.iter().copied().filter(|t| !auto_tags.contains(t)).collect());
    app.store.dms_update(d.id, &u)?;
    dms::classify(&app.store, d.id, model)
}

/// What an archive knows by now, to assign by it.
fn learned(app: &Shared, owner: i64) -> Result<Option<dms::learn::Model>, (StatusCode, String)> {
    dms::train(&app.store, owner, false).map_err(internal)?;
    dms::model(&app.store, owner).map_err(internal)
}

pub fn reassign(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let d = open_writable(app, user, b.id)?;
    assign_again(app, &d, learned(app, d.owner_id)?.as_ref()).map_err(internal)?;
    let (d, role) = open(app, user, d.id)?;
    Ok(doc_json(&d, role))
}

pub fn bulk(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        ids: Vec<i64>,
        #[serde(default)]
        add_tags: Vec<i64>,
        #[serde(default)]
        remove_tags: Vec<i64>,
        correspondent: Option<i64>,
        #[serde(rename = "type")]
        doc_type: Option<i64>,
        /// A date for all of them (`YYYY-MM-DD`, empty clears it).
        created: Option<String>,
        /// Out of the inbox (filed and checked).
        #[serde(default)]
        done: bool,
        /// Back into the inbox, to be checked again.
        #[serde(default)]
        inbox: bool,
        /// Automatic assignment once more.
        #[serde(default)]
        reassign: bool,
        #[serde(default)]
        delete: bool,
        #[serde(default)]
        restore: bool,
        /// Gone for good (only the owner, only from the bin).
        #[serde(default)]
        purge: bool,
    }
    let b: B = parse(body)?;
    let created = match &b.created {
        Some(c) if !c.trim().is_empty() => Some(dms::dates::clean(c).ok_or_else(|| bad("invalid date"))?),
        Some(_) => Some(String::new()),
        None => None,
    };
    if b.ids.len().max(b.add_tags.len()).max(b.remove_tags.len()) > MOST_AT_ONCE {
        return Err(bad(format!("At most {MOST_AT_ONCE} at once.")));
    }
    // One's role in the archives the documents are in. What isn't there any
    // more is left out; nothing is done when one of the others isn't one's
    // own to change.
    let mut archives: HashMap<i64, Option<Role>> = HashMap::new();
    let (mut ids, mut again) = (Vec::new(), HashSet::new());
    for d in app.store.dms_places(&b.ids).map_err(internal)? {
        let archive = match archives.entry(d.owner) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) => *e.insert(app.store.dms_archive_role(user.id, d.owner).map_err(internal)?),
        };
        let files = archive.is_some_and(|r| r.can_write());
        if !files {
            match app.store.dms_role_at(user.id, &d).map_err(internal)? {
                // Labels belong to the archive: only who may file in it sets them.
                Some(r) if r.can_write() && (b.delete || b.restore) => {}
                Some(_) => return Err(forbidden()),
                None => continue,
            }
        }
        if b.purge && (d.owner != user.id || !d.deleted) {
            return Err(forbidden());
        }
        if again.insert(d.id) {
            ids.push(d.id);
        }
    }
    if b.purge {
        for id in &ids {
            dms::purge(app, user.id, *id).map_err(internal)?;
        }
    } else if b.delete || b.restore {
        app.store.dms_trash_all(&ids, b.delete).map_err(internal)?;
    } else if b.reassign {
        // Rules can take seconds for a single long document: what isn't done
        // after a minute stays as it is, and the answer says how many are.
        let started = Instant::now();
        let mut models: HashMap<i64, Option<dms::learn::Model>> = HashMap::new();
        let mut done = 0;
        for id in &ids {
            if started.elapsed() > Duration::from_secs(60) {
                break;
            }
            let Some(d) = app.store.dms_doc(*id).map_err(internal)? else { continue };
            let model = match models.entry(d.owner_id) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => e.insert(learned(app, d.owner_id)?),
            };
            assign_again(app, &d, model.as_ref()).map_err(internal)?;
            done += 1;
        }
        ids.truncate(done);
    } else {
        let mut inboxes: HashMap<i64, Vec<i64>> = HashMap::new();
        let remove: HashSet<i64> = b.remove_tags.iter().copied().collect();
        for some in ids.chunks(100) {
            for d in app.store.dms_docs(some).map_err(internal)? {
                let inbox = match inboxes.entry(d.owner_id) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(app.store.dms_inbox(d.owner_id).map_err(internal)?),
                };
                let left = d.tags.iter().filter(|t| !remove.contains(t) && !(b.done && inbox.contains(t)));
                let tags = left.chain(&b.add_tags).chain(inbox.first().filter(|_| b.inbox)).copied().collect();
                let u = Update { correspondent: b.correspondent, doc_type: b.doc_type, created: created.clone(), tags: Some(tags), ..Default::default() };
                app.store.dms_update(d.id, &u).map_err(internal)?;
            }
        }
    }
    dms::wake();
    Ok(json!({ "changed": ids.len() }))
}

// --------------------------------------------------------------- labels

/// The language of the app asking (`lang`), for the starter set's names.
fn lang_of(query: &str, headers: Option<&HeaderMap>) -> String {
    query_param(query, "lang")
        .map(str::to_string)
        .or_else(|| headers.and_then(|h| h.get(header::ACCEPT_LANGUAGE)).and_then(|v| v.to_str().ok()).map(str::to_string))
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphabetic)
        .take(2)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// An archive gets its starter set when its owner first uses it.
fn seed(app: &Shared, user: &User, owner: i64, lang: &str) {
    if owner == user.id
        && let Err(e) = dms::defaults::ensure(&app.store, owner, lang)
    {
        tracing::warn!(error = %e, "archive starter set");
    }
}

pub fn labels(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (owner, role) = archive(app, user, num(query, "archive"))?;
    seed(app, user, owner, &lang_of(query, None));
    Ok(json!({ "labels": app.store.dms_labels(owner).map_err(internal)?, "role": role.as_str() }))
}

/// `POST /dms/defaults` (`{ archive?, lang }`): adds what is missing of the
/// starter set (common document types and tags).
pub fn defaults(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        archive: Option<i64>,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let owner = writable(app, user, b.archive)?;
    let added = dms::defaults::seed(&app.store, owner, &b.lang).map_err(internal)?;
    Ok(json!({ "added": added, "labels": app.store.dms_labels(owner).map_err(internal)? }))
}

pub fn save_label(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        archive: Option<i64>,
        #[serde(default)]
        id: i64,
        kind: String,
        name: String,
        #[serde(default)]
        color: String,
        #[serde(default, rename = "match")]
        matching: String,
        #[serde(default = "auto")]
        algorithm: String,
        #[serde(default = "yes")]
        insensitive: bool,
        #[serde(default)]
        inbox: bool,
    }
    fn auto() -> String {
        "auto".into()
    }
    fn yes() -> bool {
        true
    }
    let b: B = parse(body)?;
    let owner = writable(app, user, b.archive)?;
    if b.id > 0 && app.store.dms_label(b.id).map_err(internal)?.is_none_or(|l| l.owner_id != owner) {
        return Err(not_found());
    }
    let id = app.store.dms_save_label(owner, b.id, &b.kind, &b.name, &b.color, &b.matching, &b.algorithm, b.insensitive, b.inbox).map_err(internal)?;
    let mut label = app.store.dms_label(id).map_err(internal)?;
    if let Some(l) = &mut label {
        l.docs = app.store.dms_label_docs(l).map_err(internal)?;
    }
    Ok(json!({ "label": label }))
}

pub fn delete_label(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let l = app.store.dms_label(b.id).map_err(internal)?.ok_or_else(not_found)?;
    writable(app, user, Some(l.owner_id))?;
    app.store.dms_delete_label(l.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

// --------------------------------------------------------------- sharing

pub fn shares(app: &Shared, user: &User, query: &str) -> ApiResult {
    let doc = num(query, "doc").unwrap_or(0);
    let owner = if doc > 0 { open(app, user, doc)?.0.owner_id } else { archive(app, user, num(query, "archive"))?.0 };
    if owner != user.id {
        return Err(forbidden());
    }
    Ok(json!({ "shares": app.store.dms_shares(owner, doc).map_err(internal)? }))
}

pub fn share(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        doc: i64,
        email: String,
        #[serde(default)]
        role: String,
    }
    let b: B = parse(body)?;
    // 0: the whole archive.
    let doc = b.doc.max(0);
    let title = if doc > 0 {
        let (d, _) = open(app, user, doc)?;
        if d.owner_id != user.id {
            return Err(forbidden());
        }
        d.title
    } else {
        String::new()
    };
    let target = app.store.user_by_email(b.email.trim()).map_err(internal)?.filter(|u| u.enabled).ok_or_else(|| bad("There is no account with this address."))?;
    let edit = b.role == "editor";
    let new = app.store.dms_share(user.id, doc, target.id, edit).map_err(internal)?;
    app.store.audit(&user.email, "share.dms", &format!("{} {} {}", if doc > 0 { &title } else { "archive" }, target.email, if edit { "editor" } else { "viewer" }));
    if new {
        let (kind, subject, link) = if doc > 0 { ("dms_doc_shared", title.clone(), format!("/dms?doc={doc}")) } else { ("dms_shared", crate::activity::display_name(user), format!("/dms?archive={}", user.id)) };
        let _ = app.store.add_activity(target.id, (user.id, &crate::activity::display_name(user)), kind, &subject, "", &link);
    }
    Ok(json!({ "shares": app.store.dms_shares(user.id, doc).map_err(internal)? }))
}

pub fn unshare(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        archive: i64,
        #[serde(default)]
        doc: i64,
        user: i64,
    }
    let b: B = parse(body)?;
    let owner = if b.doc > 0 { open(app, user, b.doc)?.0.owner_id } else if b.archive > 0 { b.archive } else { user.id };
    // The owner takes someone off; anyone can leave what was shared with them.
    if owner != user.id && b.user != user.id {
        return Err(forbidden());
    }
    app.store.dms_unshare(owner, b.doc, b.user).map_err(internal)?;
    Ok(json!({ "shares": if owner == user.id { json!(app.store.dms_shares(owner, b.doc).map_err(internal)?) } else { json!([]) } }))
}

// -------------------------------------------------------------- learning

pub fn learning(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (owner, _) = archive(app, user, num(query, "archive"))?;
    dms::learning_json(&app.store, owner).map_err(internal)
}

pub fn learn(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        archive: Option<i64>,
    }
    let b: B = parse(body)?;
    let owner = writable(app, user, b.archive)?;
    dms::train(&app.store, owner, true).map_err(internal)?;
    dms::learning_json(&app.store, owner).map_err(internal)
}

pub fn next_asn(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (owner, _) = archive(app, user, num(query, "archive"))?;
    Ok(json!({ "asn": app.store.dms_next_asn(owner).map_err(internal)? }))
}

// --------------------------------------------------------- filing files

/// Refuses what an archive has no room for.
fn ensure_room(app: &Shared, owner: i64, new: i64) -> Result<(), (StatusCode, String)> {
    if app.store.dms_fits(owner, new).map_err(internal)? { Ok(()) } else { Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into())) }
}

fn file_error(e: FileError) -> (StatusCode, String) {
    match e {
        FileError::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.".into()),
        FileError::Other(e) => super::drive_api::not_stored(e),
    }
}

/// `POST /dms/upload?archive=&name=` with the file as the body.
pub fn upload(app: &Shared, user: &User, query: &str, headers: &HeaderMap, body: &Bytes) -> ApiResult {
    let owner = writable(app, user, num(query, "archive"))?;
    let name = query_param(query, "name").map(decode).unwrap_or_default();
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if body.is_empty() {
        return Err(bad("The file is empty."));
    }
    ensure_room(app, owner, body.len() as i64)?;
    crate::antivirus::check_file(app, &user.email, &name, body).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    seed(app, user, owner, &lang_of(query, Some(headers)));
    let id = dms::file_document(app, owner, user.id, &name, ct, body, "upload").map_err(file_error)?;
    let (d, role) = open(app, user, id)?;
    Ok(doc_json(&d, role))
}

/// Move (or copy, with `keep`) files and folders from Files into the
/// archive. Folders bring every file in them; with `folderTags` their
/// names become tags. What was filed (or was in the archive already) is
/// moved to the recycle bin of Files.
pub fn from_drive(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        items: Vec<i64>,
        archive: Option<i64>,
        #[serde(default)]
        keep: bool,
        #[serde(default = "yes")]
        folder_tags: bool,
        #[serde(default)]
        lang: String,
    }
    fn yes() -> bool {
        true
    }
    if !crate::features::on(app, "files") {
        return Err((StatusCode::FORBIDDEN, "Files is turned off by the administrator.".into()));
    }
    let b: B = parse(body)?;
    if b.items.len() > 500 {
        return Err(bad("At most 500 at once."));
    }
    let owner = writable(app, user, b.archive)?;
    // What was chosen: every file of it with the folders on its way, and
    // whether that is all there is in it. Nothing is filed before all of it
    // is known to be allowed, and not too much.
    let (mut chosen, mut seen) = (Vec::new(), 0);
    for top in &b.items {
        let Some(it) = super::drive_api::can_open(app, user, *top) else { continue };
        if !b.keep {
            let role = super::drive_api::role_at(app, user, it.drive_id, Some(it.id))?;
            if !role.can_write() {
                return Err(forbidden());
            }
            super::drive_api::ensure_unlocked(app, user, it.id)?;
            super::drive_api::guard_profile(app, &it, false)?;
            super::drive_api::ensure_nothing_closed(app, user, &it)?;
        }
        let (mut files, mut all_ok) = (Vec::new(), true);
        let mut stack = vec![(it.id, Rc::new(Vec::<String>::new()))];
        while let Some((id, path)) = stack.pop() {
            seen += 1;
            if seen + stack.len() > MOST_AT_ONCE {
                return Err(bad(format!("At most {MOST_AT_ONCE} files and folders at once.")));
            }
            let Some(x) = app.store.drive_item(id).map_err(internal)?.filter(|x| super::drive_api::visible(app, user, x)) else {
                all_ok = false;
                continue;
            };
            match x.kind.as_str() {
                "folder" => {
                    let children: Vec<i64> = app
                        .store
                        .db_read()
                        .query_all("SELECT id FROM drive_items WHERE drive_id = ?1 AND parent_id = ?2 AND trashed = 0 ORDER BY id LIMIT ?3", [x.drive_id, x.id, 1 + MOST_AT_ONCE as i64], |r| r.get(0))
                        .map_err(internal)?;
                    let way = Rc::new(path.iter().cloned().chain([x.name]).collect::<Vec<_>>());
                    stack.extend(children.into_iter().map(|c| (c, way.clone())));
                }
                "file" => files.push((x, path)),
                // Online documents of Files have no file to file.
                _ => all_ok = false,
            }
        }
        chosen.push((it.id, files, all_ok));
    }
    seed(app, user, owner, &b.lang);
    let (mut filed, mut known, mut failed) = (0, 0, Vec::<String>::new());
    let mut tag_ids: HashMap<String, i64> = app.store.dms_label_list(owner).map_err(internal)?.into_iter().filter(|l| l.kind == "tag").map(|l| (l.name.to_lowercase(), l.id)).collect();
    for (top, files, mut all_ok) in chosen {
        for (x, path) in files {
            let Some(id) = file_from_drive(app, user, owner, &x, b.keep) else {
                all_ok = false;
                failed.push(x.name);
                continue;
            };
            filed += 1;
            known += i32::from(app.store.dms_doc(id).map_err(internal)?.is_some_and(|d| d.dup_of > 0));
            if b.folder_tags {
                let mut tags = Vec::new();
                for name in path.iter() {
                    let key = name.trim().to_lowercase();
                    if !tag_ids.contains_key(&key) {
                        match app.store.dms_save_label(owner, 0, "tag", name, "", "", "auto", true, false) {
                            Ok(t) => {
                                tag_ids.insert(key.clone(), t);
                            }
                            // An archive has room for so many: the document goes without.
                            Err(e) => tracing::debug!("no tag for the folder {name:?}: {e:#}"),
                        }
                    }
                    tags.extend(tag_ids.get(&key));
                }
                app.store.dms_add_tags(id, &tags).map_err(internal)?;
            }
        }
        if !b.keep && all_ok {
            app.store.trash_item(top, user.id).map_err(internal)?;
        }
    }
    Ok(json!({ "filed": filed, "known": known, "failed": failed }))
}

/// Files a file from Files in an archive; `None` when that doesn't work.
fn file_from_drive(app: &Shared, user: &User, owner: i64, x: &crate::cloud::Item, keep: bool) -> Option<i64> {
    // A copy (or a file going into someone else's archive) needs room;
    // moving within one's own storage doesn't grow it.
    let fits = (!keep && owner == user.id) || app.store.dms_fits(owner, x.size.max(0)).unwrap_or(false);
    let file = super::drive_api::file_path(app, x.drive_id, x.id);
    // The archive takes files up to its own limit: a larger one is not read
    // to find that out.
    let size = std::fs::metadata(&file).ok()?.len();
    if !fits || size > dms::MAX_FILE as u64 {
        return None;
    }
    let _room = Taken::of(size as i64)?;
    let data = std::fs::read(&file).ok()?;
    match dms::file_document(app, owner, user.id, &x.name, &x.content_type, &data, "files") {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!("file {} wasn't filed in the archive: {e:?}", x.id);
            None
        }
    }
}

pub fn from_mail(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        message: i64,
        index: usize,
        archive: Option<i64>,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let owner = writable(app, user, b.archive)?;
    seed(app, user, owner, &b.lang);
    let (name, ct, data) = super::mail_api::attachment_file(app, user, b.message, b.index).ok_or_else(not_found)?;
    ensure_room(app, owner, data.len() as i64)?;
    let id = dms::file_document(app, owner, user.id, &name, &ct, &data, "mail").map_err(file_error)?;
    let (d, role) = open(app, user, id)?;
    Ok(doc_json(&d, role))
}

// ---------------------------------------------------------------- files

fn plain(code: StatusCode) -> Response {
    (code, code.canonical_reason().unwrap_or("")).into_response()
}

/// The document of a link to its file or preview.
fn linked(app: &Shared, user: &User, id: &str) -> Result<Doc, StatusCode> {
    let opened = id.parse().map_err(|_| not_found()).and_then(|id| open(app, user, id));
    opened.map(|(d, _)| d).map_err(|(code, _)| code)
}

/// `GET /dms/file/<id>`: shown in place when a browser can (PDF, pictures,
/// plain text), else downloaded; `?download=1` always downloads.
pub fn file(app: &Shared, user: &User, id: &str, query: &str) -> Response {
    let d = match linked(app, user, id) {
        Ok(d) => d,
        Err(code) => return plain(code),
    };
    let Some(mut r) = crate::filebody::answer(&dms::file_path(app, d.owner_id, d.id)) else { return plain(StatusCode::NOT_FOUND) };
    let ct = d.content_type.to_ascii_lowercase();
    let pdf = ct == "application/pdf";
    let inline = query_param(query, "download") != Some("1") && ((ct.starts_with("image/") && !ct.contains("svg")) || pdf || ct.starts_with("text/plain"));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&d.content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    let safe: String = d.file_name.chars().filter(|c| !c.is_control() && *c != '"' && *c != '\\').collect();
    let ascii: String = safe.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
    let disp = format!("{}; filename=\"{ascii}\"; filename*=UTF-8''{}", if inline { "inline" } else { "attachment" }, super::drive_api::urlencode(&safe));
    h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&disp).unwrap_or(HeaderValue::from_static("attachment")));
    let csp = if pdf { "default-src 'none'; frame-ancestors 'self'" } else { "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; frame-ancestors 'self'" };
    h.insert("Content-Security-Policy", HeaderValue::from_static(csp));
    h.insert("X-Frame-Options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    r
}

/// `GET /dms/thumb/<id>`: a picture of the first page (404: none).
pub async fn thumb(app: &Shared, user: &User, id: &str) -> Response {
    let d = match linked(app, user, id) {
        Ok(d) => d,
        Err(code) => return plain(code),
    };
    let made = if has_preview(&d) { crate::thumbs::document_preview(app, &dms::file_path(app, d.owner_id, d.id), &dms::thumb_path(app, d.id), is_pdf(&d)).await } else { None };
    let Some((mut r, ct)) = made.and_then(|(p, ct)| Some((crate::filebody::answer(&p)?, ct))) else { return plain(StatusCode::NOT_FOUND) };
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; sandbox"));
    r
}
