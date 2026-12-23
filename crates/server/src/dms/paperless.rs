//! The document archive through the REST API of Paperless-ngx, so the
//! Paperless apps (Swift Paperless on iPhone and iPad, Paperless Mobile,
//! Paperparrot and others) can be pointed at an Ondura server.
//!
//! The apps are given the server's address; they talk to `/api/…` below it
//! (Ondura's own API is `/api/v1`, which Paperless doesn't use). Sign-in is
//! `POST /api/token/` with the account and its password (or an app
//! password), which answers with an app password of the account that the
//! app then sends as `Authorization: Token …`. HTTP Basic works too.
//!
//! What a person sees is everything the web app shows them: their own
//! archive, archives shared with them (the labels of those carry the
//! owner's name) and documents shared one by one. New documents and labels
//! go into their own archive. Correspondents, document types and tags are
//! the archive's labels with the same matching algorithms; the note of a
//! document is its one note; storage paths, saved views, custom fields,
//! share links, mail and workflows are empty lists.
//!
//! The server says it is Paperless-ngx [`VERSION`] with API version
//! [`API_VERSION`] (`X-Version`, `X-Api-Version`), and refuses newer API
//! versions with `406` as Paperless does, so apps fall back to this one.
//!
//! An archive can hold a hundred thousand documents and texts of
//! megabytes, and an app can ask for any part of it as often as it likes.
//! So the database finds, sorts and counts; only the numbers of what it
//! found are kept here, and only one page is described.

// Errors are whole answers (`{ "detail": … }`), as the apps expect them.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, OnceLock};

use anyhow::Result;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{Args, Doc, FileError, IN_INBOX, LABEL_COLS, Label, Place, Update, label_row};
use crate::app::Shared;
use crate::auth::LoginError;
use crate::cloud::Role;
use crate::db::{Backend, like_literal, params};
use crate::form::Form;
use crate::http::{Taken, no_room, not_checked};
use crate::store::{Store, User, sql_list};

/// The Paperless-ngx version the apps are told.
pub const VERSION: &str = "2.20.5";
/// The highest Paperless API version answered.
pub const API_VERSION: u32 = 9;
/// Name of the app passwords made at sign-in.
const TOKEN_NAME: &str = "Paperless app";

/// Entries on a page, at most: of labels, or of documents of which only the
/// ids are asked for.
const MOST_ENTRIES: i64 = 100_000;
/// Documents on a page, at most (`next` leads to the others).
const MOST_DOCS: i64 = if cfg!(test) { 5 } else { 1000 };
/// Documents one answer names (`all`), at most.
const MOST_FOUND: usize = 1_000_000;
/// The texts of documents in one answer, in bytes. What doesn't fit is
/// shortened as with `truncate_content`.
const MOST_TEXT: i64 = if cfg!(test) { 2_000 } else { 16 << 20 };
const SHORT_TEXT: usize = 300;
/// Ids in one request, conditions and sort terms of one list, at most.
const MOST_IDS: usize = 5000;
const MOST_FILTERS: usize = 100;
const MOST_TERMS: usize = 5;

/// Whether a request path is for this API (every `/api/` path but Ondura's own `/api/v1`).
pub fn claims(path: &str) -> bool {
    (path == "/api" || path.starts_with("/api/")) && path != "/api/v1" && !path.starts_with("/api/v1/")
}

type Res = std::result::Result<Response, Response>;

fn json_response(code: StatusCode, v: Value) -> Response {
    (code, axum::Json(v)).into_response()
}

fn ok(v: Value) -> Res {
    Ok(json_response(StatusCode::OK, v))
}

fn detail(code: StatusCode, msg: &str) -> Response {
    json_response(code, json!({ "detail": msg }))
}

fn not_found() -> Response {
    detail(StatusCode::NOT_FOUND, "No Document matches the given query.")
}

fn forbidden() -> Response {
    detail(StatusCode::FORBIDDEN, "You do not have permission to perform this action.")
}

fn bad(msg: &str) -> Response {
    detail(StatusCode::BAD_REQUEST, msg)
}

/// The answer to something that wasn't done: the reason, or else that
/// something went wrong, and the log says what. Never "not found": apps
/// forget what isn't there any more.
fn internal(e: anyhow::Error) -> Response {
    refused(e, |why| json!({ "detail": why }))
}

fn refused(e: anyhow::Error, why: impl Fn(&str) -> Value) -> Response {
    match crate::webmail::for_people(&e) {
        Some(reason) => json_response(StatusCode::BAD_REQUEST, why(&reason)),
        None => {
            tracing::warn!("paperless api: {e:#}");
            detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal error.")
        }
    }
}

fn read(body: &Bytes) -> std::result::Result<Value, Response> {
    serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))
}

fn unauthorized(msg: &str) -> Response {
    let mut r = detail(StatusCode::UNAUTHORIZED, msg);
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Token"));
    r
}

fn not_allowed(method: &Method) -> Response {
    detail(StatusCode::METHOD_NOT_ALLOWED, &format!("Method \"{method}\" not allowed."))
}

// ------------------------------------------------------------------ dispatch

pub async fn handle(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Response {
    let mut r = match route(&app, &method, path, query, headers, body, ip).await {
        Ok(r) | Err(r) => r,
    };
    let h = r.headers_mut();
    h.insert("X-Version", HeaderValue::from_static(VERSION));
    h.insert("X-Api-Version", HeaderValue::from(API_VERSION));
    r
}

/// The API version asked for in `Accept` (`application/json; version=N`).
fn asked_version(headers: &HeaderMap) -> Option<u32> {
    let accept = headers.get(header::ACCEPT)?.to_str().ok()?;
    let (_, rest) = accept.split_once("version=")?;
    rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
}

async fn route(app: &Shared, method: &Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Res {
    if !crate::features::on(app, "dms") {
        return Err(detail(StatusCode::NOT_FOUND, "Not found."));
    }
    if asked_version(headers).is_some_and(|v| v == 0 || v > API_VERSION) {
        return Err(detail(StatusCode::NOT_ACCEPTABLE, "Invalid version in \"Accept\" header."));
    }
    let rest = path.strip_prefix("/api").unwrap_or("").trim_matches('/');
    let seg: Vec<&str> = if rest.is_empty() { Vec::new() } else { rest.split('/').collect() };
    if seg.first() == Some(&"token") {
        if method != Method::POST {
            return Err(not_allowed(method));
        }
        let app2 = app.clone();
        let headers2 = headers.clone();
        return crate::blocking(move || token(&app2, &headers2, &body, ip));
    }
    let user = authenticate(app, headers, ip).await?;
    let p = Params::parse(query);
    let scope = crate::blocking(|| Scope::load(&app.store, user.id)).map_err(internal)?;
    let ctx = Ctx { app: app.clone(), base: base_url(app, headers), scope, user };
    match (method, seg.as_slice()) {
        (&Method::GET, ["documents", id, "thumb"]) => Ok(super_api::thumb(app, &ctx.user, id).await),
        (&Method::GET, ["documents", id, "preview" | "download"]) => file(&ctx, id, headers),
        _ => {
            let (method, headers) = (method.clone(), headers.clone());
            crate::blocking(move || api(&ctx, &method, &seg, &p, &headers, &body))
        }
    }
}

use crate::webmail::dms_api as super_api;

#[allow(clippy::too_many_lines)]
fn api(ctx: &Ctx, method: &Method, seg: &[&str], p: &Params, headers: &HeaderMap, body: &Bytes) -> Res {
    let get = method == Method::GET;
    let post = method == Method::POST;
    let change = method == Method::PATCH || method == Method::PUT;
    let delete = method == Method::DELETE;
    match seg {
        [] if get => ok(root(ctx)),
        ["ui_settings"] if get => ui_settings(ctx, headers),
        ["ui_settings"] if post => ok(json!({ "success": true })),
        ["profile"] if get => profile(ctx),
        ["users"] if get => users(ctx, p),
        ["users", id] if get => people(ctx).map_err(internal)?.iter().find(|u| u.id.to_string() == *id).map_or_else(|| Err(not_found()), |u| ok(user_json(u))),
        ["groups" | "storage_paths" | "saved_views" | "custom_fields" | "share_links" | "workflows" | "workflow_triggers" | "workflow_actions" | "mail_accounts" | "mail_rules"] if get => ok(json!({ "count": 0, "next": null, "previous": null, "all": [], "results": [] })),
        ["groups" | "storage_paths" | "saved_views" | "custom_fields" | "share_links" | "workflows" | "mail_accounts" | "mail_rules", ..] => Err(forbidden()),
        ["config"] if get => ok(json!([{ "id": 1, "barcode_asn_prefix": "ASN" }])),
        ["remote_version"] if get => ok(json!({ "version": VERSION, "update_available": false })),
        ["statistics"] if get => statistics(ctx).map_err(internal).and_then(ok),
        ["search", "autocomplete"] if get => autocomplete(ctx, p).map_err(internal).and_then(ok),
        ["tasks"] if get => tasks(ctx, p),
        ["tasks", "acknowledge"] | ["acknowledge_tasks"] if post => acknowledge(ctx, body),
        ["tasks", id] if get => {
            task_list(ctx.user.id, |t| t.id.to_string() == *id || t.uuid == *id).pop().map_or_else(|| Err(not_found()), ok)
        }
        ["trash"] if get => documents(ctx, p, "trash"),
        ["trash"] if post => trash_action(ctx, body),
        ["documents"] if get => documents(ctx, p, "documents"),
        ["documents", "post_document"] if post => post_document(ctx, headers, body),
        ["documents", "bulk_edit"] if post => bulk_edit(ctx, body),
        ["documents", "next_asn"] if get => ok(json!(ctx.store().dms_next_asn(ctx.user.id).map_err(internal)?)),
        ["documents", "selection_data"] if post => ok(json!({ "selected_correspondents": [], "selected_tags": [], "selected_document_types": [], "selected_storage_paths": [], "selected_custom_fields": [] })),
        ["documents", id] if get => document(ctx, id, p),
        ["documents", id] if change => update_document(ctx, id, body),
        ["documents", id] if delete => delete_document(ctx, id),
        ["documents", id, "metadata"] if get => metadata(ctx, id),
        ["documents", id, "notes"] if get => notes(ctx, id),
        ["documents", id, "notes"] if post => add_note(ctx, id, body),
        ["documents", id, "notes"] if delete => delete_note(ctx, id),
        ["documents", id, "suggestions"] if get => suggestions(ctx, id),
        ["documents", id, "share_links"] if get => {
            open(ctx, id)?;
            ok(json!([]))
        }
        [kind @ ("tags" | "correspondents" | "document_types")] if get => labels(ctx, kind, p),
        [kind @ ("tags" | "correspondents" | "document_types")] if post => save_label(ctx, kind_of(kind), None, body),
        [kind @ ("tags" | "correspondents" | "document_types"), id] if get => ok(label_json(ctx, seen_label(ctx, kind_of(kind), id)?)?),
        [kind @ ("tags" | "correspondents" | "document_types"), id] if change => save_label(ctx, kind_of(kind), Some(id), body),
        [kind @ ("tags" | "correspondents" | "document_types"), id] if delete => delete_label(ctx, kind_of(kind), id),
        ["documents" | "tags" | "correspondents" | "document_types" | "ui_settings" | "trash" | "tasks", ..] => Err(not_allowed(method)),
        _ => Err(detail(StatusCode::NOT_FOUND, "Not found.")),
    }
}

fn kind_of(path: &str) -> &'static str {
    match path {
        "tags" => "tag",
        "correspondents" => "correspondent",
        _ => "type",
    }
}

// ------------------------------------------------------------ sign-in

/// `Authorization: Token <app password>` (what `POST /api/token/` gave), or HTTP Basic.
async fn authenticate(app: &Shared, headers: &HeaderMap, ip: IpAddr) -> std::result::Result<User, Response> {
    let h = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    let (scheme, value) = h.split_once(' ').unwrap_or((h, ""));
    if scheme.eq_ignore_ascii_case("token") || scheme.eq_ignore_ascii_case("bearer") {
        let token = crate::auth::normalize_app_password(value);
        let store = &app.store;
        let found = crate::blocking(|| -> Result<Option<User>> {
            let Some(u) = store.app_password_user(&token)?.map(|id| store.user(id)).transpose()?.flatten() else { return Ok(None) };
            if !u.enabled || u.kind != "user" || !store.effective_signin_rule(u.id)?.allows(Some(ip)) {
                return Ok(None);
            }
            store.touch_app_password(&token);
            Ok(Some(u))
        });
        return match found {
            Ok(Some(u)) => {
                crate::http::signed_in(u.id);
                Ok(u)
            }
            Ok(None) => Err(unauthorized("Invalid token.")),
            // Told that it is invalid, the apps would sign out.
            Err(e) => Err(not_checked(&e)),
        };
    }
    if scheme.eq_ignore_ascii_case("basic") {
        return match crate::http::basic_login(app, headers, ip, false).await {
            Ok(u) if u.kind == "user" => Ok(u),
            Ok(_) => Err(unauthorized("Invalid username/password.")),
            Err(r) if r.status() == StatusCode::UNAUTHORIZED => Err(unauthorized("Invalid username/password.")),
            Err(r) => Err(*r),
        };
    }
    Err(unauthorized("Authentication credentials were not provided."))
}

/// `POST /api/token/` (`{ username, password }`, JSON or a form): an app
/// password of the account for the app to sign in with.
fn token(app: &Shared, headers: &HeaderMap, body: &Bytes, ip: IpAddr) -> Res {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let (username, password) = if ct.starts_with("application/json") || body.first() == Some(&b'{') {
        #[derive(serde::Deserialize)]
        struct B {
            #[serde(default)]
            username: String,
            #[serde(default)]
            password: String,
        }
        let b: B = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
        (b.username, b.password)
    } else if crate::form::is_form(headers) {
        let form = Form::read(headers, body);
        let text = |name| form.as_ref().and_then(|f| f.text(name)).unwrap_or_default();
        (text("username"), text("password"))
    } else {
        let p = Params::parse(&String::from_utf8_lossy(body));
        (p.get("username").unwrap_or("").to_string(), p.get("password").unwrap_or("").to_string())
    };
    let refused = |msg: &str| Err(json_response(StatusCode::BAD_REQUEST, json!({ "non_field_errors": [msg] })));
    if username.trim().is_empty() || password.is_empty() {
        return refused("Unable to log in with provided credentials.");
    }
    let signed_in = crate::auth::login_app(&app.store, &username, &password, Some(ip));
    if let Err(e) = &signed_in {
        crate::audit::app_sign_in_failed(app, "Paperless", &username, e, ip);
    }
    match signed_in {
        Ok(u) if u.kind == "user" && u.enabled => {
            // Signed in with an app password: the app keeps using that one.
            let given = crate::auth::normalize_app_password(&password);
            let token = match app.store.app_password_user(&given) {
                Ok(Some(id)) if id == u.id => given,
                Ok(_) => app.store.create_app_password(u.id, TOKEN_NAME).map_err(internal)?,
                Err(e) => return Err(not_checked(&e)),
            };
            ok(json!({ "token": token }))
        }
        Err(LoginError::AppPasswordNeeded) => refused("This account signs in to apps with app passwords only. Create an app password in the account settings and sign in with it."),
        Err(LoginError::Locked) => refused("Too many failed sign-ins. Try again later."),
        Err(LoginError::Network) => refused("Signing in from this network is not allowed for this account."),
        Err(LoginError::Internal(e)) => Err(not_checked(&e)),
        _ => refused("Unable to log in with provided credentials."),
    }
}

fn base_url(app: &Shared, headers: &HeaderMap) -> String {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(|v| v.split(',').next().unwrap_or("").trim().to_string()).filter(|v| !v.is_empty());
    let host = h("x-forwarded-host").or_else(|| h("host")).unwrap_or_else(|| app.cfg.hostname.clone());
    let host: String = host.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')).collect();
    let proto = h("x-forwarded-proto").filter(|p| p == "http").unwrap_or_else(|| "https".into());
    format!("{proto}://{host}")
}

// --------------------------------------------------------------- context

/// What a person can open: their own archive, then those shared with them,
/// and documents shared one by one.
struct Scope {
    user: i64,
    archives: Vec<Archive>,
    roles: HashMap<i64, Role>,
    /// Whether there are documents shared one by one.
    single: bool,
}

struct Archive {
    owner: i64,
    /// The owner's name, shown with labels of archives of others.
    name: String,
}

impl Scope {
    fn load(store: &Store, user: i64) -> Result<Scope> {
        let db = store.db_read();
        let shared: Vec<(i64, bool, String, String)> = db.query_all(
            "SELECT s.owner_id, s.can_edit, u.name, u.email FROM dms_shares s JOIN users u ON u.id = s.owner_id WHERE s.doc_id = 0 AND s.user_id = ?1 ORDER BY LOWER(u.name), LOWER(u.email)",
            [user],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?, r.get(3)?)),
        )?;
        let single = db.query_opt("SELECT doc_id FROM dms_shares WHERE user_id = ?1 AND doc_id > 0 LIMIT 1", [user], |r| r.get::<_, i64>(0))?.is_some();
        let mut scope = Scope { user, archives: vec![Archive { owner: user, name: String::new() }], roles: HashMap::from([(user, Role::Owner)]), single };
        for (owner, edit, name, email) in shared {
            scope.roles.insert(owner, if edit { Role::Editor } else { Role::Viewer });
            scope.archives.push(Archive { owner, name: if name.trim().is_empty() { email } else { name } });
        }
        Ok(scope)
    }

    fn role(&self, owner: i64) -> Option<Role> {
        self.roles.get(&owner).copied()
    }

    /// Whether one may file in this archive: its labels are only for those.
    fn files(&self, owner: i64) -> bool {
        self.role(owner).is_some_and(|r| r.can_write())
    }

    fn owners(&self) -> String {
        sql_list(&self.archives.iter().map(|a| a.owner).collect::<Vec<_>>())
    }

    /// The documents one can open, as a condition on `d`.
    fn docs(&self) -> String {
        let archives = format!("d.owner_id IN ({}) AND d.deleted = 0", self.owners());
        if !self.single {
            return archives;
        }
        format!("({archives} OR d.id IN (SELECT doc_id FROM dms_shares WHERE user_id = {} AND doc_id > 0) AND d.deleted = 0)", self.user)
    }

    /// What is in the recycle bins of the archives one files in.
    fn trash(&self) -> String {
        let owners: Vec<i64> = self.roles.keys().copied().filter(|o| self.files(*o)).collect();
        format!("d.owner_id IN ({}) AND d.deleted > 0", sql_list(&owners))
    }

    /// The labels of the archives one can open, and those on documents
    /// shared one by one, as a condition on `l`.
    fn labels(&self) -> String {
        let archives = format!("l.owner_id IN ({})", self.owners());
        if !self.single {
            return archives;
        }
        let docs = format!("FROM dms_shares s JOIN dms_docs d ON d.id = s.doc_id WHERE s.user_id = {} AND s.doc_id > 0 AND d.deleted = 0", self.user);
        format!("({archives} OR l.id IN (SELECT d.correspondent_id {docs} UNION SELECT d.type_id {docs} UNION SELECT t.tag_id FROM dms_doc_tags t WHERE t.doc_id IN (SELECT d.id {docs})))")
    }
}

struct Ctx {
    app: Shared,
    user: User,
    base: String,
    scope: Scope,
}

impl Ctx {
    fn store(&self) -> &Store {
        &self.app.store
    }
}

/// Query parameters, decoded, in order.
#[derive(Default)]
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(query: &str) -> Params {
        Params(query.split('&').filter(|s| !s.is_empty()).map(|kv| kv.split_once('=').unwrap_or((kv, ""))).map(|(k, v)| (pct(k), pct(v))).collect())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn num(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(|v| v.trim().parse().ok())
    }

    fn flag(&self, key: &str) -> bool {
        self.get(key).is_some_and(truthy)
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// Percent-decoding of a query part (`+` is a space).
fn pct(s: &str) -> String {
    crate::http::percent_decode(s, true)
}

fn ids(v: &str) -> Vec<i64> {
    v.split(',').filter_map(|x| x.trim().parse().ok()).collect()
}

/// An id in what an app sent: a number, also as text, and 0 for none.
fn id_in(v: &Value) -> Option<i64> {
    if v.is_null() { Some(0) } else { v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()) }
}

/// A list of ids in what an app sent.
fn ids_in(v: &Value) -> std::result::Result<Vec<i64>, Response> {
    let list = v.as_array().map(Vec::as_slice).unwrap_or_default();
    if list.len() > MOST_IDS {
        return Err(bad(&format!("At most {MOST_IDS} at once.")));
    }
    list.iter().map(|x| id_in(x).ok_or_else(|| bad("A valid integer is required."))).collect()
}

fn rfc(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Utc.timestamp_opt(ts, 0).single().map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

fn ymd(ts: i64) -> String {
    rfc(ts).get(..10).unwrap_or("").to_string()
}

/// The date of a document; Paperless always has one, so the day it was added when it has none.
fn created_of(d: &Doc) -> String {
    if d.created.is_empty() { ymd(d.added) } else { d.created.clone() }
}

fn some_id(id: i64) -> Value {
    if id > 0 { json!(id) } else { Value::Null }
}

/// Which part of a list is asked for, with `page` and `page_size`.
struct Page {
    size: usize,
    number: usize,
}

impl Page {
    fn of(p: &Params, most: i64) -> Page {
        Page { size: p.num("page_size").unwrap_or(25).clamp(1, most) as usize, number: p.num("page").unwrap_or(1).max(1) as usize }
    }

    fn start(&self) -> usize {
        (self.number - 1).saturating_mul(self.size)
    }

    fn cut<'a, T>(&self, all: &'a [T]) -> &'a [T] {
        let rest = all.get(self.start()..).unwrap_or_default();
        &rest[..rest.len().min(self.size)]
    }

    /// The page as Paperless gives it; `all` are the ids on all of them.
    fn answer(&self, ctx: &Ctx, p: &Params, path: &str, all: &[i64], results: Vec<Value>) -> Response {
        #[derive(Serialize)]
        struct Answer<'a> {
            count: usize,
            next: Option<String>,
            previous: Option<String>,
            all: &'a [i64],
            results: Vec<Value>,
        }
        let link = |n: usize| {
            let q: Vec<String> = p.0.iter().filter(|(k, _)| k != "page").map(|(k, v)| format!("{}={}", enc(k), enc(v))).chain(std::iter::once(format!("page={n}"))).collect();
            format!("{}/api/{}/?{}", ctx.base, path, q.join("&"))
        };
        let next = (self.start().saturating_add(self.size) < all.len()).then(|| link(self.number + 1));
        let previous = (self.number > 1).then(|| link(self.number - 1));
        axum::Json(Answer { count: all.len(), next, previous, all, results }).into_response()
    }
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'-' | b'_' | b'.' | b'~' | b',' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ------------------------------------------------------------- settings

fn root(ctx: &Ctx) -> Value {
    let mut m = Map::new();
    for k in ["correspondents", "document_types", "documents", "logs", "tags", "saved_views", "storage_paths", "tasks", "users", "groups", "mail_accounts", "mail_rules", "share_links", "workflows", "custom_fields", "config", "ui_settings", "profile", "statistics", "trash"] {
        m.insert(k.into(), json!(format!("{}/api/{k}/", ctx.base)));
    }
    Value::Object(m)
}

const PERMS: &[&str] = &["document", "tag", "correspondent", "documenttype", "note", "uisettings", "paperlesstask"];
const READ_ONLY: &[&str] = &["storagepath", "savedview", "user", "group", "customfield", "sharelink", "applicationconfiguration"];

fn ui_settings(ctx: &Ctx, headers: &HeaderMap) -> Res {
    // The starter set of types and tags, as when the archive is first opened in the web app.
    let lang: String = headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).unwrap_or("").chars().filter(char::is_ascii_alphabetic).take(2).collect::<String>().to_ascii_lowercase();
    if let Err(e) = super::defaults::ensure(&ctx.app.store, ctx.user.id, &lang) {
        tracing::warn!(error = %e, "archive starter set");
    }
    let mut perms: Vec<String> = Vec::new();
    for r in PERMS {
        for op in ["view", "add", "change", "delete"] {
            perms.push(format!("{op}_{r}"));
        }
    }
    perms.extend(READ_ONLY.iter().map(|r| format!("view_{r}")));
    let (first, last) = split_name(&ctx.user.name);
    let title = crate::branding::name(&ctx.app);
    ok(json!({
        "user": { "id": ctx.user.id, "username": ctx.user.email, "is_staff": false, "is_superuser": false, "groups": [], "first_name": first, "last_name": last },
        "settings": {
            "app_title": if title.is_empty() { Value::Null } else { json!(title) },
            "document_editing": { "remove_inbox_tags": false },
            "update_checking": { "enabled": false, "backend_setting": "default" },
            "trash_delay": super::TRASH_DAYS,
            "auditlog_enabled": false,
            "email_enabled": false,
        },
        "permissions": perms,
    }))
}

fn split_name(name: &str) -> (String, String) {
    let name = name.trim();
    match name.rsplit_once(' ') {
        Some((f, l)) => (f.to_string(), l.to_string()),
        None => (name.to_string(), String::new()),
    }
}

fn user_json(u: &User) -> Value {
    let (first, last) = split_name(&u.name);
    json!({
        "id": u.id, "username": u.email, "email": u.email, "first_name": first, "last_name": last,
        "date_joined": rfc(u.created), "is_staff": false, "is_active": u.enabled, "is_superuser": false,
        "groups": [], "user_permissions": [], "inherited_permissions": [], "is_mfa_enabled": false,
    })
}

fn profile(ctx: &Ctx) -> Res {
    let (first, last) = split_name(&ctx.user.name);
    ok(json!({ "email": ctx.user.email, "password": "**********", "first_name": first, "last_name": last, "auth_token": Value::Null, "social_accounts": [], "has_usable_password": true, "is_mfa_enabled": false }))
}

/// The people one meets in the archives: oneself, the owners of what is
/// shared with one, and those one shares one's own with.
fn people(ctx: &Ctx) -> Result<Vec<User>> {
    let shared = "SELECT user_id FROM dms_shares WHERE owner_id = ?1 UNION SELECT owner_id FROM dms_shares WHERE user_id = ?1";
    ctx.store().users_where(&format!("id = ?1 OR id IN ({shared}) ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, id"), [ctx.user.id])
}

fn users(ctx: &Ctx, p: &Params) -> Res {
    let all = people(ctx).map_err(internal)?;
    let page = Page::of(p, MOST_ENTRIES);
    let ids: Vec<i64> = all.iter().map(|u| u.id).collect();
    Ok(page.answer(ctx, p, "users", &ids, page.cut(&all).iter().map(user_json).collect()))
}

fn statistics(ctx: &Ctx) -> Result<Value> {
    let asn = ctx.store().dms_next_asn(ctx.user.id)? - 1;
    let (docs, labels) = (ctx.scope.docs(), ctx.scope.labels());
    let db = ctx.store().db_read();
    let number = |sql: String| db.query_row(&sql, params![], |r| r.get::<_, i64>(0));
    let types: Vec<(String, i64)> = db.query_all(&format!("SELECT d.content_type, COUNT(*) FROM dms_docs d WHERE {docs} GROUP BY d.content_type ORDER BY COUNT(*) DESC, d.content_type LIMIT 100"), params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let kinds: HashMap<String, i64> = db.query_all(&format!("SELECT l.kind, COUNT(*) FROM dms_labels l WHERE {labels} GROUP BY l.kind"), params![], |r| Ok((r.get(0)?, r.get(1)?)))?.into_iter().collect();
    let inbox: Vec<i64> = db.query_all(&format!("SELECT l.id FROM dms_labels l WHERE {labels} AND l.inbox = 1 ORDER BY l.id"), params![], |r| r.get(0))?;
    let count = |k: &str| kinds.get(k).copied().unwrap_or(0);
    Ok(json!({
        "documents_total": number(format!("SELECT COUNT(*) FROM dms_docs d WHERE {docs}"))?,
        "documents_inbox": number(format!("SELECT COUNT(*) FROM dms_docs d WHERE {docs} AND {IN_INBOX}"))?,
        "inbox_tag": inbox.first(),
        "inbox_tags": inbox,
        "document_file_type_counts": types.into_iter().map(|(t, n)| json!({ "mime_type": t, "mime_type_count": n })).collect::<Vec<_>>(),
        "character_count": 0,
        "tag_count": count("tag"),
        "correspondent_count": count("correspondent"),
        "document_type_count": count("type"),
        "storage_path_count": 0,
        "current_asn": asn,
    }))
}

/// Words of labels and of the newest titles that start with `term`.
fn autocomplete(ctx: &Ctx, p: &Params) -> Result<Value> {
    let term = crate::filetext::normalize(p.get("term").unwrap_or(""));
    let limit = p.num("limit").unwrap_or(10).clamp(1, 50) as usize;
    if term.is_empty() {
        return Ok(json!([]));
    }
    let db = ctx.store().db_read();
    let mut names: Vec<String> = db.query_all(&format!("SELECT d.title FROM dms_docs d WHERE {} ORDER BY d.id DESC LIMIT 20000", ctx.scope.docs()), params![], |r| r.get(0))?;
    names.extend(db.query_all(&format!("SELECT l.name FROM dms_labels l WHERE {} ORDER BY l.id DESC LIMIT 20000", ctx.scope.labels()), params![], |r| r.get(0))?);
    // The first ones by the alphabet.
    let mut words: BTreeSet<String> = BTreeSet::new();
    for name in names {
        for w in crate::filetext::normalize(&name).split(|c: char| !c.is_alphanumeric()).filter(|w| w.starts_with(&term)) {
            words.insert(w.to_string());
            if words.len() > limit {
                words.pop_last();
            }
        }
    }
    Ok(json!(words))
}

// --------------------------------------------------------------- labels

const ALGOS: &[&str] = &["none", "any", "all", "literal", "regex", "fuzzy", "auto"];

fn algo_num(a: &str) -> usize {
    ALGOS.iter().position(|x| *x == a).unwrap_or(6)
}

struct Seen {
    label: Label,
    role: Role,
    /// The owner's name, shown with labels of archives of others.
    owner: String,
}

impl Seen {
    fn name(&self) -> String {
        if self.owner.is_empty() { self.label.name.clone() } else { format!("{} ({})", self.label.name, self.owner) }
    }
}

/// The labels one can see of which `which` (a condition on `l`) is true: by
/// archive, one's own first, and by name. Without the number of documents.
fn visible_labels(ctx: &Ctx, which: &str) -> std::result::Result<(Vec<Seen>, Taken), Response> {
    // What one of them takes until it is told, most of it for its rule.
    const EACH: i64 = 6000;
    let w = format!("{} AND {which}", ctx.scope.labels());
    let (labels, room) = {
        let db = ctx.store().db_read();
        let count: i64 = db.query_row(&format!("SELECT COUNT(*) FROM dms_labels l WHERE {w}"), params![], |r| r.get(0)).map_err(internal)?;
        let room = Taken::of(count.saturating_mul(EACH)).ok_or_else(no_room)?;
        (db.query_all(&format!("SELECT {LABEL_COLS} FROM dms_labels l WHERE {w} ORDER BY LOWER(l.name), l.id"), params![], label_row).map_err(internal)?, room)
    };
    let archives: HashMap<i64, (usize, &str)> = ctx.scope.archives.iter().enumerate().map(|(i, a)| (a.owner, (i, a.name.as_str()))).collect();
    let others: Vec<i64> = labels.iter().map(|l| l.owner_id).filter(|o| !archives.contains_key(o)).collect::<HashSet<_>>().into_iter().collect();
    let others = ctx.store().names_of(&others).map_err(internal)?;
    let mut out: Vec<Seen> = labels
        .into_iter()
        .map(|label| {
            let owner = match archives.get(&label.owner_id) {
                Some((_, name)) => name.to_string(),
                None => others.get(&label.owner_id).map(|(_, name)| name.clone()).unwrap_or_default(),
            };
            Seen { role: ctx.scope.role(label.owner_id).unwrap_or(Role::Viewer), owner, label }
        })
        .collect();
    out.sort_by_key(|s| archives.get(&s.label.owner_id).map_or(usize::MAX, |(i, _)| *i));
    Ok((out, room))
}

fn seen_label(ctx: &Ctx, kind: &str, id: &str) -> std::result::Result<Seen, Response> {
    let id: i64 = id.parse().map_err(|_| not_found())?;
    visible_labels(ctx, &format!("l.kind = '{kind}' AND l.id = {id}"))?.0.pop().ok_or_else(not_found)
}

/// A label one may change.
fn own_label(ctx: &Ctx, kind: &str, id: &str) -> std::result::Result<Seen, Response> {
    let seen = seen_label(ctx, kind, id)?;
    if seen.role.can_write() { Ok(seen) } else { Err(forbidden()) }
}

fn slug(name: &str) -> String {
    let s: String = crate::filetext::normalize(name).chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    s.split('-').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("-")
}

/// Black or white text on a label's colour.
fn text_color(color: &str) -> &'static str {
    let hex = color.trim_start_matches('#');
    let c = |i: usize| hex.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok()).unwrap_or(0) as f32;
    if hex.len() >= 6 && 0.299 * c(0) + 0.587 * c(2) + 0.114 * c(4) > 150.0 { "#000000" } else { "#ffffff" }
}

/// A single label, with the number of its documents.
fn label_json(ctx: &Ctx, mut s: Seen) -> std::result::Result<Value, Response> {
    s.label.docs = ctx.store().dms_label_docs(&s.label).map_err(internal)?;
    Ok(describe_label(&s))
}

fn describe_label(s: &Seen) -> Value {
    let l = &s.label;
    let color = if l.color.starts_with('#') && l.color.len() == 7 { l.color.clone() } else { "#8b5e34".into() };
    let mut v = json!({
        "id": l.id, "slug": slug(&l.name), "name": s.name(),
        "match": l.matching, "matching_algorithm": algo_num(&l.algorithm), "is_insensitive": l.insensitive,
        "document_count": l.docs, "owner": l.owner_id, "user_can_change": s.role.can_write(),
        "permissions": { "view": { "users": [], "groups": [] }, "change": { "users": [], "groups": [] } },
    });
    match l.kind.as_str() {
        "tag" => {
            v["color"] = json!(color);
            v["text_color"] = json!(text_color(&color));
            v["is_inbox_tag"] = json!(l.inbox);
            v["parent"] = Value::Null;
            v["children"] = json!([]);
        }
        "correspondent" => v["last_correspondence"] = Value::Null,
        _ => {}
    }
    v
}

fn labels(ctx: &Ctx, path: &str, p: &Params) -> Res {
    let (mut list, _room) = visible_labels(ctx, &format!("l.kind = '{}'", kind_of(path)))?;
    if let Some(f) = p.get("id__in") {
        let want: HashSet<i64> = ids(f).into_iter().collect();
        list.retain(|s| want.contains(&s.label.id));
    }
    for (key, exact) in [("name__icontains", false), ("name__iexact", true)] {
        if let Some(f) = p.get(key) {
            let f = f.to_lowercase();
            list.retain(|s| if exact { s.name().to_lowercase() == f } else { s.name().to_lowercase().contains(&f) });
        }
    }
    let docs = ctx.store().dms_label_counts(&ctx.scope.archives.iter().map(|a| a.owner).collect::<Vec<_>>()).map_err(internal)?;
    for s in list.iter_mut() {
        s.label.docs = docs.get(&s.label.id).copied().unwrap_or(0);
    }
    let page = Page::of(p, MOST_ENTRIES);
    let ids: Vec<i64> = list.iter().map(|s| s.label.id).collect();
    Ok(page.answer(ctx, p, path, &ids, page.cut(&list).iter().map(describe_label).collect()))
}

fn save_label(ctx: &Ctx, kind: &str, id: Option<&&str>, body: &Bytes) -> Res {
    let v = read(body)?;
    let current = id.map(|id| own_label(ctx, kind, id)).transpose()?;
    let old = current.as_ref().map(|s| &s.label);
    let owner = old.map_or(ctx.user.id, |l| l.owner_id);
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let b = |k: &str| v.get(k).and_then(Value::as_bool);
    // A label of another archive carries its owner's name: not part of the label's own name.
    let suffix = current.as_ref().filter(|s| !s.owner.is_empty()).map(|s| format!(" ({})", s.owner));
    let name = s("name").map(|n| suffix.and_then(|s| n.strip_suffix(&s).map(str::to_string)).unwrap_or(n)).or_else(|| old.map(|l| l.name.clone())).unwrap_or_default();
    let algorithm = v.get("matching_algorithm").and_then(Value::as_u64).and_then(|n| ALGOS.get(n as usize)).copied().or_else(|| old.map(|l| l.algorithm.as_str())).unwrap_or("auto");
    let matching = s("match").or_else(|| old.map(|l| l.matching.clone())).unwrap_or_default();
    let insensitive = b("is_insensitive").or_else(|| old.map(|l| l.insensitive)).unwrap_or(true);
    let color = s("color").or_else(|| old.map(|l| l.color.clone())).unwrap_or_default();
    let inbox = b("is_inbox_tag").or_else(|| old.map(|l| l.inbox)).unwrap_or(false);
    let saved = ctx.store().dms_save_label(owner, old.map_or(0, |l| l.id), kind, &name, &color, &matching, algorithm, insensitive, inbox);
    let id = saved.map_err(|e| refused(e, |why| json!({ "name": [why] })))?;
    let code = if current.is_some() { StatusCode::OK } else { StatusCode::CREATED };
    Ok(json_response(code, label_json(ctx, seen_label(ctx, kind, &id.to_string())?)?))
}

fn delete_label(ctx: &Ctx, kind: &str, id: &str) -> Res {
    let label = own_label(ctx, kind, id)?.label;
    ctx.store().dms_delete_label(label.id).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ------------------------------------------------------------- documents

/// The day of a time (in UTC, as told), in SQL.
fn day(db: Backend, column: &str) -> String {
    match db {
        Backend::Sqlite => format!("STRFTIME('%Y-%m-%d', {column}, 'unixepoch')"),
        Backend::Postgres => format!("TO_CHAR(TO_TIMESTAMP({column}) AT TIME ZONE 'UTC', 'YYYY-MM-DD')"),
    }
}

/// The date of a document, in SQL (see [`created_of`]).
fn created(db: Backend) -> String {
    format!("CASE WHEN d.created = '' THEN {} ELSE d.created END", day(db, "d.added"))
}

/// The filters of a document list, as conditions on `d` that begin with
/// `AND`. As in Paperless one without a value is none.
fn filters(p: &Params, db: Backend, a: &mut Args) -> std::result::Result<String, Response> {
    let (mut w, mut count, mut words) = (String::new(), 0, 0);
    for (k, v) in p.0.iter().map(|(k, v)| (k.as_str(), v.trim())).filter(|(_, v)| !v.is_empty()) {
        let text = match k {
            "title_content" | "query" | "text" | "title_search" | "search" => Some("d.search"),
            "title__icontains" => Some("LOWER(d.title)"),
            "content__icontains" => Some("LOWER(d.content)"),
            "original_filename__icontains" => Some("LOWER(d.file_name)"),
            _ => None,
        };
        if let Some(column) = text {
            // Every one of the words, the first twenty.
            for word in v.split_whitespace().take(20 - words) {
                let word = if column == "d.search" { crate::filetext::normalize(word) } else { word.to_lowercase() };
                w += &format!(" AND {column} LIKE {} ESCAPE '\\'", a.add(format!("%{}%", like_literal(&word))));
                words += 1;
            }
        } else if let Some(condition) = filter(k, v, db, a)? {
            w += &format!(" AND {condition}");
            count += 1;
            if count > MOST_FILTERS {
                return Err(bad("Too many filters."));
            }
        }
    }
    Ok(w)
}

/// A filter as a condition on `d`; `None` for what isn't one.
fn filter(key: &str, v: &str, db: Backend, a: &mut Args) -> std::result::Result<Option<String>, Response> {
    // What isn't a number, and a list without one, finds nothing.
    let one = v.parse::<i64>().unwrap_or(-1);
    let list = || {
        let ids = ids(v);
        if ids.len() > MOST_IDS { Err(bad(&format!("At most {MOST_IDS} at once."))) } else { Ok(if ids.is_empty() { "-1".to_string() } else { sql_list(&ids) }) }
    };
    let when = |c: &str, yes: bool| if yes { format!("({c})") } else { format!("NOT ({c})") };
    let tagged = |tags: &str| format!("d.id IN (SELECT doc_id FROM dms_doc_tags WHERE tag_id IN ({tags}))");
    Ok(Some(match key {
        "id" => format!("d.id = {one}"),
        "id__in" => format!("d.id IN ({})", list()?),
        "correspondent__id" => format!("d.correspondent_id = {one}"),
        "correspondent__id__in" => format!("d.correspondent_id IN ({})", list()?),
        "correspondent__id__none" => format!("d.correspondent_id NOT IN ({})", list()?),
        "correspondent__isnull" => when("d.correspondent_id = 0", truthy(v)),
        "document_type__id" => format!("d.type_id = {one}"),
        "document_type__id__in" => format!("d.type_id IN ({})", list()?),
        "document_type__id__none" => format!("d.type_id NOT IN ({})", list()?),
        "document_type__isnull" => when("d.type_id = 0", truthy(v)),
        "storage_path__id" | "storage_path__id__in" | "custom_fields__id__all" | "custom_fields__id__in" => "1 = 0".into(),
        "storage_path__isnull" => when("1 = 1", truthy(v)),
        "has_custom_fields" => when("1 = 0", truthy(v)),
        "tags__id" => tagged(&one.to_string()),
        "tags__id__all" => {
            let tags = ids(v);
            if tags.len() > super::MAX_TAGS {
                return Err(bad("Too many tags."));
            }
            if tags.is_empty() { "1 = 1".into() } else { tags.iter().map(|t| tagged(&t.to_string())).collect::<Vec<_>>().join(" AND ") }
        }
        "tags__id__in" => tagged(&list()?),
        "tags__id__none" => when(&tagged(&list()?), false),
        "is_tagged" => when("EXISTS (SELECT 1 FROM dms_doc_tags t JOIN dms_labels l ON l.id = t.tag_id WHERE t.doc_id = d.id AND l.inbox = 0)", truthy(v)),
        "is_in_inbox" => when(IN_INBOX, truthy(v)),
        "archive_serial_number" => format!("d.asn = {one}"),
        "archive_serial_number__isnull" => when("d.asn = 0", truthy(v)),
        "archive_serial_number__gt" => format!("d.asn > 0 AND d.asn > {one}"),
        "archive_serial_number__gte" => format!("d.asn > 0 AND d.asn >= {one}"),
        "archive_serial_number__lt" => format!("d.asn > 0 AND d.asn < {one}"),
        "archive_serial_number__lte" => format!("d.asn > 0 AND d.asn <= {one}"),
        "owner__id" | "shared_by__id" => format!("d.owner_id = {one}"),
        "owner__id__in" => format!("d.owner_id IN ({})", list()?),
        "owner__id__none" => format!("d.owner_id NOT IN ({})", list()?),
        "owner__isnull" => when("1 = 0", truthy(v)),
        "mime_type" => format!("LOWER(d.content_type) = {}", a.add(v.to_lowercase())),
        _ => {
            let Some((field, asked)) = key.split_once("__") else { return Ok(None) };
            let date = match field {
                "created" => created(db),
                "added" => day(db, "d.added"),
                "modified" => day(db, "d.modified"),
                _ => return Ok(None),
            };
            let op = match asked.strip_prefix("date__").unwrap_or(asked) {
                "gt" => ">",
                "gte" => ">=",
                "lt" => "<",
                "lte" => "<=",
                part @ ("year" | "month" | "day") => {
                    let (from, long) = match part {
                        "year" => (1, 4),
                        "month" => (6, 2),
                        _ => (9, 2),
                    };
                    return Ok(Some(format!("SUBSTR({date}, {from}, {long}) = {}", a.add(format!("{one:0>long$}")))));
                }
                _ => return Ok(None),
            };
            // Also a time: its day counts.
            let v = super::dates::clean(v.get(..10).unwrap_or(v)).filter(|d| !d.is_empty()).ok_or_else(|| bad("Enter a valid date."))?;
            format!("{date} {op} {}", a.add(v))
        }
    }))
}

/// The order asked for (`-created,id`), in SQL.
fn ordering(asked: &str, db: Backend) -> String {
    let mut terms: Vec<String> = Vec::new();
    for term in asked.split(',').map(str::trim) {
        let (dir, field) = term.strip_prefix('-').map_or(("ASC", term), |f| ("DESC", f));
        let label = |column: &str| format!("COALESCE((SELECT LOWER(name) FROM dms_labels WHERE id = d.{column}), '')");
        let by = match field {
            "created" => format!("{} {dir}, d.added", created(db)),
            "added" => "d.added".into(),
            "modified" => "d.modified".into(),
            "title" => "LOWER(d.title)".into(),
            "archive_serial_number" => "d.asn".into(),
            "correspondent__name" => label("correspondent_id"),
            "document_type__name" => label("type_id"),
            "owner" => "d.owner_id".into(),
            "mime_type" => "d.content_type".into(),
            "num_notes" => "CASE WHEN d.note = '' THEN 0 ELSE 1 END".into(),
            "id" => "d.id".into(),
            _ => continue,
        };
        terms.push(format!("{by} {dir}"));
        if terms.len() == MOST_TERMS {
            break;
        }
    }
    if terms.is_empty() {
        return ordering("-created", db);
    }
    format!("{}, d.id DESC", terms.join(", "))
}

/// The ids of the documents a list has, on all its pages.
fn find(ctx: &Ctx, p: &Params, trash: bool) -> std::result::Result<Vec<i64>, Response> {
    let db = ctx.store().db_read();
    let mut a = Args(Vec::new());
    let mut which = if trash { ctx.scope.trash() } else { ctx.scope.docs() };
    which += &filters(p, db.backend(), &mut a)?;
    let order = ordering(p.get("ordering").unwrap_or(""), db.backend());
    let ids: Vec<i64> = db.query_all(&format!("SELECT d.id FROM dms_docs d WHERE {which} ORDER BY {order} LIMIT {}", MOST_FOUND + 1), a.0, |r| r.get(0)).map_err(internal)?;
    if ids.len() > MOST_FOUND {
        return Err(bad("Too many documents: narrow the list down."));
    }
    Ok(ids)
}

impl Store {
    /// How much text these documents have, in bytes: what was read, and the rest.
    fn paperless_sizes(&self, ids: &str) -> Result<HashMap<i64, (i64, i64)>> {
        let sizes = "SELECT id, OCTET_LENGTH(content), OCTET_LENGTH(note) + OCTET_LENGTH(title) + OCTET_LENGTH(file_name) + OCTET_LENGTH(auto) FROM dms_docs";
        Ok(self.db_read().query_all(&format!("{sizes} WHERE id IN ({ids})"), params![], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.into_iter().collect())
    }

    /// What these documents say: `whole` of them everything, the others their beginning.
    fn paperless_texts(&self, ids: &str, whole: &[i64]) -> Result<HashMap<i64, String>> {
        let text = if whole.is_empty() { format!("SUBSTR(content, 1, {SHORT_TEXT})") } else { format!("CASE WHEN id IN ({}) THEN content ELSE SUBSTR(content, 1, {SHORT_TEXT}) END", sql_list(whole)) };
        Ok(self.db_read().query_all(&format!("SELECT id, {text} FROM dms_docs WHERE id IN ({ids})"), params![], |r| Ok((r.get(0)?, r.get(1)?)))?.into_iter().collect())
    }
}

/// What else is told about some documents: who they are shared with (all of
/// them only to their owner, others learn about themselves), and the names
/// of those who wrote notes.
struct About {
    /// Per owner whose whole archive is shared, and per document: `(account, can_edit)`.
    archives: HashMap<i64, Vec<(i64, bool)>>,
    docs: HashMap<i64, Vec<(i64, bool)>>,
    names: HashMap<i64, (String, String)>,
}

impl About {
    fn load(ctx: &Ctx, docs: &[Doc]) -> Result<About> {
        let mut about = About { archives: HashMap::new(), docs: HashMap::new(), names: HashMap::new() };
        if docs.is_empty() {
            return Ok(about);
        }
        let ids = sql_list(&docs.iter().map(|d| d.id).collect::<Vec<_>>());
        let shares: Vec<(i64, i64, i64, bool)> = ctx.store().db_read().query_all(
            &format!("SELECT owner_id, doc_id, user_id, can_edit FROM dms_shares WHERE (owner_id = ?1 OR user_id = ?1) AND (doc_id = 0 OR doc_id IN ({ids})) ORDER BY user_id"),
            [ctx.user.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)),
        )?;
        for (owner, doc, user, edit) in shares {
            if doc == 0 { about.archives.entry(owner) } else { about.docs.entry(doc) }.or_default().push((user, edit));
        }
        let writers: Vec<i64> = docs.iter().filter(|d| !d.note.is_empty()).map(|d| d.added_by).collect::<HashSet<_>>().into_iter().collect();
        about.names = ctx.store().names_of(&writers)?;
        Ok(about)
    }
}

fn note_json(d: &Doc, about: &About) -> Value {
    if d.note.is_empty() {
        return json!([]);
    }
    let (email, name) = about.names.get(&d.added_by).cloned().unwrap_or_default();
    let (first, last) = split_name(&name);
    json!([{ "id": 1, "note": d.note, "created": rfc(d.modified), "user": { "id": d.added_by, "username": email, "first_name": first, "last_name": last } }])
}

fn doc_json(ctx: &Ctx, d: &Doc, about: &About, content: String) -> Value {
    let all = || about.archives.get(&d.owner_id).into_iter().chain(about.docs.get(&d.id)).flatten();
    let people = |edits: bool| all().filter(|(_, e)| *e == edits).map(|(u, _)| *u).collect::<BTreeSet<i64>>();
    let (view, edit) = (people(false), people(true));
    let can_change = ctx.scope.files(d.owner_id) || edit.contains(&ctx.user.id);
    let pdf = d.content_type.eq_ignore_ascii_case("application/pdf");
    json!({
        "id": d.id,
        "correspondent": some_id(d.correspondent),
        "document_type": some_id(d.doc_type),
        "storage_path": Value::Null,
        "title": d.title,
        "content": content,
        "tags": d.tags,
        "created": created_of(d),
        "created_date": created_of(d),
        "modified": rfc(d.modified),
        "added": rfc(d.added),
        "deleted_at": if d.deleted > 0 { json!(rfc(d.deleted)) } else { Value::Null },
        "archive_serial_number": if d.asn > 0 { json!(d.asn) } else { Value::Null },
        "original_file_name": d.file_name,
        "archived_file_name": if pdf { json!(d.file_name) } else { Value::Null },
        "owner": d.owner_id,
        "user_can_change": can_change,
        "is_shared_by_requester": d.owner_id == ctx.user.id && all().next().is_some(),
        "permissions": { "view": { "users": view, "groups": [] }, "change": { "users": edit, "groups": [] } },
        "notes": note_json(d, about),
        "custom_fields": [],
        "page_count": Value::Null,
        "mime_type": d.content_type,
    })
}

/// The fields asked for with `fields=a,b`; `None` for all.
fn fields(p: &Params) -> Option<HashSet<&str>> {
    p.get("fields").filter(|f| !f.trim().is_empty()).map(|f| f.split(',').map(str::trim).collect())
}

fn project(v: Value, fields: Option<&HashSet<&str>>) -> Value {
    match (v, fields) {
        (Value::Object(m), Some(want)) => Value::Object(m.into_iter().filter(|(k, _)| want.contains(k.as_str())).collect()),
        (v, _) => v,
    }
}

/// `GET /api/documents/` and `/api/trash/`.
fn documents(ctx: &Ctx, p: &Params, path: &str) -> Res {
    let fields = fields(p);
    let ids_only = fields.as_ref().is_some_and(|f| f.len() == 1 && f.contains("id"));
    let all = find(ctx, p, path == "trash")?;
    let page = Page::of(p, if ids_only { MOST_ENTRIES } else { MOST_DOCS });
    let shown = page.cut(&all);
    if shown.is_empty() && page.number > 1 {
        return Err(detail(StatusCode::NOT_FOUND, "Invalid page."));
    }
    if ids_only || shown.is_empty() {
        return Ok(page.answer(ctx, p, path, &all, shown.iter().map(|id| json!({ "id": id })).collect()));
    }
    let (store, list) = (ctx.store(), sql_list(shown));
    let sizes = store.paperless_sizes(&list).map_err(internal)?;
    let texts = fields.as_ref().is_none_or(|f| f.contains("content"));
    // The documents whose whole text there is room for, and how much is told.
    let (mut whole, mut told, mut left) = (Vec::new(), 0, MOST_TEXT);
    for id in shown {
        let Some((text, rest)) = sizes.get(id) else { continue };
        told += rest;
        if texts && !p.flag("truncate_content") && *text <= left {
            whole.push(*id);
            told += text;
            left -= text;
        }
    }
    // Everything is here twice, as it was read and as it is told, and each
    // document takes some more.
    let _room = Taken::of(2 * told + 8000 * shown.len() as i64).ok_or_else(no_room)?;
    let mut texts = if texts { store.paperless_texts(&list, &whole).map_err(internal)? } else { HashMap::new() };
    let docs = store.dms_docs(shown).map_err(internal)?;
    let about = About::load(ctx, &docs).map_err(internal)?;
    let results = docs.iter().map(|d| project(doc_json(ctx, d, &about, texts.remove(&d.id).unwrap_or_default()), fields.as_ref())).collect();
    Ok(page.answer(ctx, p, path, &all, results))
}

/// A document and one's role on it (`404` when one can't open it).
fn open(ctx: &Ctx, id: &str) -> std::result::Result<(Doc, Role), Response> {
    let id = id.parse().map_err(|_| not_found())?;
    let d = ctx.store().dms_doc(id).map_err(internal)?.ok_or_else(not_found)?;
    let role = ctx.store().dms_doc_role(ctx.user.id, &d).map_err(internal)?.ok_or_else(not_found)?;
    Ok((d, role))
}

/// A document one may change.
fn open_writable(ctx: &Ctx, id: &str) -> std::result::Result<Doc, Response> {
    let (d, role) = open(ctx, id)?;
    if role.can_write() { Ok(d) } else { Err(forbidden()) }
}

fn describe(ctx: &Ctx, d: &Doc) -> Result<Value> {
    let about = About::load(ctx, std::slice::from_ref(d))?;
    Ok(doc_json(ctx, d, &about, ctx.store().dms_content(d.id)?))
}

fn document(ctx: &Ctx, id: &str, p: &Params) -> Res {
    let (d, _) = open(ctx, id)?;
    ok(project(describe(ctx, &d).map_err(internal)?, fields(p).as_ref()))
}

/// `PATCH`/`PUT /api/documents/<id>/`: title, date, correspondent, type,
/// tags, archive serial number; `remove_inbox_tags` takes it out of the inbox.
fn update_document(ctx: &Ctx, id: &str, body: &Bytes) -> Res {
    let d = open_writable(ctx, id)?;
    let v = read(body)?;
    let mut u = Update { title: v.get("title").and_then(Value::as_str).map(str::to_string), ..Default::default() };
    if let Some(c) = v.get("created").and_then(Value::as_str) {
        let c = c.get(..10).unwrap_or(c);
        // The added day stands in for a missing date: sending it back keeps it missing.
        if !(d.created.is_empty() && c == ymd(d.added)) && c != d.created {
            u.created = Some(c.to_string());
        }
    }
    // Labels belong to the archive: who has the document alone changes the rest.
    if ctx.scope.files(d.owner_id) {
        let id_of = |k: &str| v.get(k).map(|x| id_in(x).ok_or_else(|| json_response(StatusCode::BAD_REQUEST, json!({ k: ["A valid integer is required."] })))).transpose();
        u.correspondent = id_of("correspondent")?;
        u.doc_type = id_of("document_type")?;
        u.asn = id_of("archive_serial_number")?;
        u.tags = v.get("tags").filter(|t| t.is_array()).map(ids_in).transpose()?;
        if v.get("remove_inbox_tags").and_then(Value::as_bool) == Some(true) {
            let inbox = ctx.store().dms_inbox(d.owner_id).map_err(internal)?;
            u.tags = Some(u.tags.unwrap_or(d.tags).into_iter().filter(|t| !inbox.contains(t)).collect());
        }
    }
    let d = ctx.store().dms_update(d.id, &u).map_err(internal)?;
    super::wake();
    describe(ctx, &d).map_err(internal).and_then(ok)
}

fn delete_document(ctx: &Ctx, id: &str) -> Res {
    let d = open_writable(ctx, id)?;
    ctx.store().dms_trash(d.id, true).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The file (`preview` and `download` alike: there is no separate archived version).
fn file(ctx: &Ctx, id: &str, headers: &HeaderMap) -> Res {
    let (d, _) = open(ctx, id)?;
    let etag = format!("\"{}\"", d.sha256);
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag)) {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }
    let mut r = super_api::file(&ctx.app, &ctx.user, id, "");
    if let Ok(v) = HeaderValue::from_str(&etag) {
        r.headers_mut().insert(header::ETAG, v);
    }
    Ok(r)
}

fn metadata(ctx: &Ctx, id: &str) -> Res {
    let (d, _) = open(ctx, id)?;
    ok(json!({
        "original_checksum": d.sha256, "original_size": d.size, "original_mime_type": d.content_type,
        "media_filename": d.file_name, "has_archive_version": false, "original_metadata": [],
        "archive_checksum": Value::Null, "archive_media_filename": Value::Null, "original_filename": d.file_name,
        "archive_size": Value::Null, "archive_metadata": Value::Null, "lang": "de",
    }))
}

fn notes_of(ctx: &Ctx, d: &Doc) -> Res {
    ok(note_json(d, &About::load(ctx, std::slice::from_ref(d)).map_err(internal)?))
}

fn notes(ctx: &Ctx, id: &str) -> Res {
    notes_of(ctx, &open(ctx, id)?.0)
}

/// A new note is added to the document's note, below what is there.
fn add_note(ctx: &Ctx, id: &str, body: &Bytes) -> Res {
    let d = open_writable(ctx, id)?;
    let v = read(body)?;
    let text = v["note"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err(bad("The note is empty."));
    }
    let note = if d.note.trim().is_empty() { text } else { format!("{}\n\n{text}", d.note.trim_end()) };
    if note.chars().count() > super::MAX_NOTE {
        return Err(bad("The note is too long."));
    }
    notes_of(ctx, &ctx.store().dms_update(d.id, &Update { note: Some(note), ..Default::default() }).map_err(internal)?)
}

fn delete_note(ctx: &Ctx, id: &str) -> Res {
    let d = open_writable(ctx, id)?;
    notes_of(ctx, &ctx.store().dms_update(d.id, &Update { note: Some(String::new()), ..Default::default() }).map_err(internal)?)
}

/// What was assigned automatically (or would be).
fn suggestions(ctx: &Ctx, id: &str) -> Res {
    let (d, _) = open(ctx, id)?;
    let auto = &d.auto;
    let one = |k: &str| auto.get(k).and_then(Value::as_i64).map(|x| vec![x]).unwrap_or_default();
    let tags: Vec<i64> = auto.get("tags").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let dates: Vec<String> = if d.created.is_empty() { Vec::new() } else { vec![d.created.clone()] };
    ok(json!({ "correspondents": one("correspondent"), "document_types": one("type"), "tags": tags, "storage_paths": [], "dates": dates }))
}

/// The documents a request names; nothing is done when one of them isn't
/// there or not one's to change.
fn named(ctx: &Ctx, ids: &[i64], trash: bool) -> std::result::Result<Vec<Place>, Response> {
    let docs = ctx.store().dms_places(ids).map_err(internal)?;
    let there: HashSet<i64> = docs.iter().map(|d| d.id).collect();
    if ids.iter().any(|id| !there.contains(id)) || docs.iter().any(|d| ctx.scope.role(d.owner).is_none()) {
        return Err(not_found());
    }
    if docs.iter().any(|d| !ctx.scope.files(d.owner) || (trash && !d.deleted)) {
        return Err(forbidden());
    }
    Ok(docs)
}

fn bulk_edit(ctx: &Ctx, body: &Bytes) -> Res {
    let v = read(body)?;
    let par = &v["parameters"];
    let one = |k: &str| id_in(&par[k]).ok_or_else(|| bad("A valid integer is required."));
    let (mut add, mut remove, mut u) = (Vec::new(), HashSet::new(), Update::default());
    match v["method"].as_str().unwrap_or("") {
        "add_tag" => add.push(one("tag")?),
        "remove_tag" => {
            remove.insert(one("tag")?);
        }
        "modify_tags" => {
            add = ids_in(&par["add_tags"])?;
            remove = ids_in(&par["remove_tags"])?.into_iter().collect();
        }
        "set_correspondent" => u.correspondent = Some(one("correspondent")?),
        "set_document_type" => u.doc_type = Some(one("document_type")?),
        "delete" | "set_storage_path" | "modify_custom_fields" | "reprocess" => {}
        method => return Err(bad(&format!("Unsupported method {method}."))),
    }
    let ids = ids_in(&v["documents"])?;
    named(ctx, &ids, false)?;
    if v["method"] == "delete" {
        ctx.store().dms_trash_all(&ids, true).map_err(internal)?;
    }
    let tags = !add.is_empty() || !remove.is_empty();
    if tags || u.correspondent.is_some() || u.doc_type.is_some() {
        for some in ids.chunks(100) {
            for d in ctx.store().dms_docs(some).map_err(internal)? {
                u.tags = tags.then(|| d.tags.iter().filter(|t| !remove.contains(t)).chain(&add).copied().collect());
                ctx.store().dms_update(d.id, &u).map_err(internal)?;
            }
        }
    }
    super::wake();
    ok(json!({ "result": "OK" }))
}

/// `POST /api/trash/` (`{ action: "restore" | "empty", documents }`).
fn trash_action(ctx: &Ctx, body: &Bytes) -> Res {
    let v = read(body)?;
    let mut list = ids_in(&v["documents"])?;
    match v["action"].as_str() {
        Some("restore") => {
            named(ctx, &list, true)?;
            ctx.store().dms_trash_all(&list, false).map_err(internal)?;
        }
        Some("empty") => {
            if list.is_empty() {
                list = ctx.store().dms_trashed(ctx.user.id).map_err(internal)?;
            } else if named(ctx, &list, true)?.iter().any(|d| d.owner != ctx.user.id) {
                // Deleting for good is the owner's.
                return Err(forbidden());
            }
            for id in list {
                super::purge(&ctx.app, ctx.user.id, id).map_err(internal)?;
            }
        }
        _ => return Err(bad("Unknown action.")),
    }
    ok(json!({ "result": "OK" }))
}

// ------------------------------------------------------------- uploads

/// `POST /api/documents/post_document/`: the file goes into one's own
/// archive with what was given (title, date, correspondent, type, tags,
/// archive serial number); answers the id of a task, as Paperless does.
fn post_document(ctx: &Ctx, headers: &HeaderMap, body: &Bytes) -> Res {
    let refuse = |why: &str| json_response(StatusCode::BAD_REQUEST, json!({ "document": [why] }));
    let form = Form::read(headers, body).ok_or_else(|| bad("A multipart form is needed."))?;
    let file = form.file("document").ok_or_else(|| refuse("No file was submitted."))?;
    let name = file.file.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("document.pdf");
    if file.data.is_empty() {
        return Err(refuse("The submitted file is empty."));
    }
    let (store, owner) = (ctx.store(), ctx.user.id);
    if !store.dms_fits(owner, file.data.len() as i64).map_err(internal)? {
        return Err(detail(StatusCode::INSUFFICIENT_STORAGE, "Not enough storage."));
    }
    crate::antivirus::check_file(&ctx.app, &ctx.user.email, name, file.data).map_err(|m| refuse(&m))?;
    if let Err(e) = super::defaults::ensure(store, owner, "") {
        tracing::warn!(error = %e, "archive starter set");
    }
    let id = match super::file_document(&ctx.app, owner, owner, name, &file.content_type, file.data, "upload") {
        Ok(id) => id,
        Err(FileError::TooLarge) => return Err(detail(StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.")),
        Err(FileError::Other(e)) if crate::filestore::is_full(&e) => return Err(detail(StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.")),
        Err(FileError::Other(e)) => return Err(refused(e, |why| json!({ "document": [why] }))),
    };
    let num = |k: &str| form.text(k).and_then(|v| v.parse::<i64>().ok());
    let mut u = Update {
        title: form.text("title").filter(|t| !t.is_empty()),
        created: form.text("created").map(|c| c.get(..10).unwrap_or(&c).to_string()).filter(|c| super::dates::clean(c).is_some()),
        correspondent: num("correspondent"),
        doc_type: num("document_type"),
        asn: num("archive_serial_number"),
        ..Default::default()
    };
    // It is filed by now, whatever becomes of the rest.
    let extra: Vec<i64> = form.texts("tags").flat_map(|t| ids(&t)).take(MOST_IDS).collect();
    let described = store.dms_add_tags(id, &extra).and_then(|()| {
        store.dms_update(id, &u).or_else(|_| {
            // Labels of another archive or a number in use are left out rather than refusing the file.
            (u.correspondent, u.doc_type, u.asn) = (None, None, None);
            store.dms_update(id, &u)
        })
    });
    if let Err(e) = described {
        tracing::warn!("document {id} was filed without what was said about it: {e:#}");
    }
    let task = Task::done(name, id);
    let uuid = task.uuid.clone();
    remember(owner, task);
    super::wake();
    ok(json!(uuid))
}

// ---------------------------------------------------------------- tasks

/// An upload, as the apps follow it (kept in memory for a day). It is filed
/// when the app hears of it.
struct Task {
    id: i64,
    uuid: String,
    file_name: String,
    at: i64,
    doc: i64,
    acknowledged: bool,
}

/// Tasks kept for one account.
const MOST_TASKS: usize = 100;

impl Task {
    fn done(file_name: &str, doc: i64) -> Task {
        static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
        Task {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            uuid: uuid::Uuid::new_v4().to_string(),
            file_name: file_name.chars().take(250).collect(),
            at: crate::store::now(),
            doc,
            acknowledged: false,
        }
    }

    fn json(&self, owner: i64) -> Value {
        json!({
            "id": self.id, "task_id": self.uuid, "task_file_name": self.file_name, "task_name": "consume_file",
            "date_created": rfc(self.at), "date_done": rfc(self.at),
            "type": "file", "status": "SUCCESS", "result": format!("Success. New document id {} created", self.doc), "acknowledged": self.acknowledged,
            "related_document": self.doc.to_string(), "owner": owner,
        })
    }
}

/// The tasks of each account, the newest first.
fn all_tasks() -> MutexGuard<'static, HashMap<i64, VecDeque<Task>>> {
    static TASKS: OnceLock<Mutex<HashMap<i64, VecDeque<Task>>>> = OnceLock::new();
    TASKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn remember(user: i64, t: Task) {
    let day_ago = crate::store::now() - 86_400;
    let mut tasks = all_tasks();
    tasks.entry(user).or_default().push_front(t);
    tasks.retain(|_, list| {
        list.truncate(MOST_TASKS);
        list.retain(|t| t.at > day_ago);
        !list.is_empty()
    });
}

/// `GET /api/tasks/` (`task_id`, `acknowledged`): a plain list, as API version 9 has it.
fn tasks(ctx: &Ctx, p: &Params) -> Res {
    let uuid = p.get("task_id");
    let ack = p.get("acknowledged").map(truthy);
    ok(Value::Array(task_list(ctx.user.id, |t| uuid.is_none_or(|u| t.uuid == u) && ack.is_none_or(|a| t.acknowledged == a))))
}

fn task_list(user: i64, which: impl Fn(&Task) -> bool) -> Vec<Value> {
    all_tasks().get(&user).into_iter().flatten().filter(|t| which(t)).map(|t| t.json(user)).collect()
}

fn acknowledge(ctx: &Ctx, body: &Bytes) -> Res {
    let want: HashSet<i64> = ids_in(&read(body)?["tasks"])?.into_iter().collect();
    let mut n = 0;
    for t in all_tasks().get_mut(&ctx.user.id).into_iter().flatten().filter(|t| want.contains(&t.id)) {
        t.acknowledged = true;
        n += 1;
    }
    ok(json!({ "result": n }))
}

#[cfg(test)]
mod tests;
