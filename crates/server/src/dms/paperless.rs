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

// Errors are whole answers (`{ "detail": … }`), as the apps expect them.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::{Args, DOC_COLS, Doc, FileError, Label, Update, doc_row, like_escape};
use crate::app::Shared;
use crate::cloud::Role;
use crate::store::{Store, User};

/// The Paperless-ngx version the apps are told.
pub const VERSION: &str = "2.20.5";
/// The highest Paperless API version answered.
pub const API_VERSION: u32 = 9;
/// Name of the app passwords made at sign-in.
const TOKEN_NAME: &str = "Paperless app";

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

fn bad(msg: impl std::fmt::Display) -> Response {
    detail(StatusCode::BAD_REQUEST, &msg.to_string())
}

fn internal(e: impl std::fmt::Display) -> Response {
    tracing::warn!("paperless api: {e}");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal error.")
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
    let ctx = Ctx { app: app.clone(), base: base_url(app, headers), scope: Scope::load(app, &user).map_err(internal)?, user };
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
        ["users"] if get => ok(page_of(ctx, p, "users", users(ctx)?)),
        ["users", id] if get => one_of(users(ctx)?, id),
        ["groups" | "storage_paths" | "saved_views" | "custom_fields" | "share_links" | "workflows" | "workflow_triggers" | "workflow_actions" | "mail_accounts" | "mail_rules"] if get => ok(page_of(ctx, p, "", Vec::new())),
        ["groups" | "storage_paths" | "saved_views" | "custom_fields" | "share_links" | "workflows" | "mail_accounts" | "mail_rules", ..] => Err(forbidden()),
        ["config"] if get => ok(json!([{ "id": 1, "barcode_asn_prefix": "ASN" }])),
        ["remote_version"] if get => ok(json!({ "version": VERSION, "update_available": false })),
        ["statistics"] if get => statistics(ctx),
        ["search", "autocomplete"] if get => autocomplete(ctx, p),
        ["tasks"] if get => tasks(ctx, p),
        ["tasks", "acknowledge"] | ["acknowledge_tasks"] if post => acknowledge(ctx, body),
        ["tasks", id] if get => {
            let list = task_list(ctx.user.id, |t| t.id.to_string() == *id || t.uuid == *id);
            list.into_iter().next().map(|t| t.json()).map(ok).unwrap_or_else(|| Err(not_found()))
        }
        ["trash"] if get => trash(ctx, p),
        ["trash"] if post => trash_action(ctx, body),
        ["documents"] if get => documents(ctx, p),
        ["documents", "post_document"] if post => post_document(ctx, headers, body),
        ["documents", "bulk_edit"] if post => bulk_edit(ctx, body),
        ["documents", "next_asn"] if get => ok(json!(ctx.app.store.dms_next_asn(ctx.user.id).map_err(internal)?)),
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
        [kind @ ("tags" | "correspondents" | "document_types")] if get => labels(ctx, kind_of(kind), p),
        [kind @ ("tags" | "correspondents" | "document_types")] if post => save_label(ctx, kind_of(kind), None, body),
        [kind @ ("tags" | "correspondents" | "document_types"), id] if get => one_of(label_list(ctx, kind_of(kind), &Params::default())?, id),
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

/// The entry of a list with this id.
fn one_of(list: Vec<Value>, id: &str) -> Res {
    list.into_iter().find(|x| x["id"].as_i64().is_some_and(|i| i.to_string() == id)).map(ok).unwrap_or_else(|| Err(not_found()))
}

// ------------------------------------------------------------ sign-in

/// `Authorization: Token <app password>` (what `POST /api/token/` gave), or HTTP Basic.
async fn authenticate(app: &Shared, headers: &HeaderMap, ip: IpAddr) -> std::result::Result<User, Response> {
    let h = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    let (scheme, value) = h.split_once(' ').unwrap_or((h, ""));
    if scheme.eq_ignore_ascii_case("token") || scheme.eq_ignore_ascii_case("bearer") {
        let token = crate::auth::normalize_app_password(value);
        let store = app.store.clone();
        let user = crate::blocking(move || {
            let id = store.app_password_user(&token).ok().flatten()?;
            let u = store.user(id).ok().flatten()?;
            if !u.enabled || u.kind != "user" || !crate::signin::allowed_from(&store, u.id, Some(ip)) {
                return None;
            }
            store.touch_app_password(&token);
            Some(u)
        });
        return user.ok_or_else(|| unauthorized("Invalid token."));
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
        let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
        (v["username"].as_str().unwrap_or("").to_string(), v["password"].as_str().unwrap_or("").to_string())
    } else if ct.starts_with("multipart/form-data") {
        let form = Form::parse(headers, body).unwrap_or_default();
        (form.text("username").unwrap_or_default(), form.text("password").unwrap_or_default())
    } else {
        let p = Params::parse(&String::from_utf8_lossy(body));
        (p.get("username").unwrap_or("").to_string(), p.get("password").unwrap_or("").to_string())
    };
    let refused = |msg: &str| Err(json_response(StatusCode::BAD_REQUEST, json!({ "non_field_errors": [msg] })));
    if username.trim().is_empty() || password.is_empty() {
        return refused("Unable to log in with provided credentials.");
    }
    match crate::auth::login_app(&app.store, &username, &password, Some(ip)) {
        Ok(u) if u.kind == "user" && u.enabled => {
            // Signed in with an app password: the app keeps using that one.
            let given = crate::auth::normalize_app_password(&password);
            let token = if app.store.app_password_user(&given).ok().flatten() == Some(u.id) { given } else { app.store.create_app_password(u.id, TOKEN_NAME).map_err(internal)? };
            ok(json!({ "token": token }))
        }
        Err(crate::auth::LoginError::AppPasswordNeeded) => refused("This account signs in to apps with app passwords only. Create an app password in the account settings and sign in with it."),
        Err(crate::auth::LoginError::Locked) => refused("Too many failed sign-ins. Try again later."),
        Err(crate::auth::LoginError::Network) => refused("Signing in from this network is not allowed for this account."),
        Err(crate::auth::LoginError::Internal(e)) => Err(internal(e)),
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

/// The archives a person can open, and documents shared with them one by one.
struct Scope {
    archives: Vec<(i64, Role)>,
    single: Vec<i64>,
}

impl Scope {
    fn load(app: &Shared, user: &User) -> Result<Scope> {
        let archives = app.store.dms_archives(user.id)?.into_iter().map(|a| (a.owner_id, Role::parse(a.role))).collect();
        Ok(Scope { archives, single: app.store.dms_shared_docs(user.id)? })
    }

    fn role(&self, owner: i64) -> Option<Role> {
        self.archives.iter().find(|(o, _)| *o == owner).map(|(_, r)| *r)
    }

    fn owners(&self) -> Vec<i64> {
        self.archives.iter().map(|(o, _)| *o).collect()
    }
}

struct Ctx {
    app: Shared,
    user: User,
    base: String,
    scope: Scope,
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
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ids(v: &str) -> Vec<i64> {
    v.split(',').filter_map(|x| x.trim().parse().ok()).collect()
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

fn display(app: &Shared, id: i64) -> (String, String) {
    match app.store.user(id).ok().flatten() {
        Some(u) => (u.email.clone(), crate::activity::display_name(&u)),
        None => (String::new(), String::new()),
    }
}

/// An answer page as Paperless gives it: `{ count, next, previous, all, results }`.
fn page_of(ctx: &Ctx, p: &Params, path: &str, all: Vec<Value>) -> Value {
    let size = p.num("page_size").unwrap_or(25).clamp(1, 100_000) as usize;
    let page = p.num("page").unwrap_or(1).max(1) as usize;
    let count = all.len();
    let ids: Vec<Value> = all.iter().map(|v| v["id"].clone()).collect();
    let results: Vec<Value> = all.into_iter().skip((page - 1) * size).take(size).collect();
    let link = |n: usize| {
        let q: Vec<String> = p.0.iter().filter(|(k, _)| k != "page").map(|(k, v)| format!("{}={}", enc(k), enc(v))).chain(std::iter::once(format!("page={n}"))).collect();
        json!(format!("{}/api/{}/?{}", ctx.base, path, q.join("&")))
    };
    let next = if !path.is_empty() && page * size < count { link(page + 1) } else { Value::Null };
    let previous = if !path.is_empty() && page > 1 { link(page - 1) } else { Value::Null };
    json!({ "count": count, "next": next, "previous": previous, "all": ids, "results": results })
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

/// A page past the end is an error in Paperless.
fn check_page(p: &Params, count: usize) -> std::result::Result<(), Response> {
    let size = p.num("page_size").unwrap_or(25).clamp(1, 100_000) as usize;
    let page = p.num("page").unwrap_or(1).max(1) as usize;
    if page > 1 && (page - 1) * size >= count {
        return Err(detail(StatusCode::NOT_FOUND, "Invalid page."));
    }
    Ok(())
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

/// The people one meets in the archives: oneself, the owners of shared
/// archives and the people one's own archive or documents are shared with.
fn users(ctx: &Ctx) -> std::result::Result<Vec<Value>, Response> {
    let mut ids: Vec<i64> = vec![ctx.user.id];
    ids.extend(ctx.scope.owners());
    let shared: Vec<i64> = ctx.app.store.db_read().query_all("SELECT DISTINCT user_id FROM dms_shares WHERE owner_id = ?1", [ctx.user.id], |r| r.get(0)).map_err(internal)?;
    ids.extend(shared);
    for d in &ctx.scope.single {
        if let Ok(Some(doc)) = ctx.app.store.dms_doc(*d) {
            ids.push(doc.owner_id);
        }
    }
    let mut seen = HashSet::new();
    Ok(ids.into_iter().filter(|i| seen.insert(*i)).filter_map(|i| ctx.app.store.user(i).ok().flatten()).map(|u| user_json(&u)).collect())
}

fn statistics(ctx: &Ctx) -> Res {
    let docs = visible_docs(ctx, &Params::default(), false).map_err(internal)?;
    let labels = visible_labels(ctx).map_err(internal)?;
    let inbox: HashSet<i64> = labels.iter().filter(|l| l.label.inbox).map(|l| l.label.id).collect();
    let mut types: HashMap<String, i64> = HashMap::new();
    for d in &docs {
        *types.entry(d.content_type.clone()).or_default() += 1;
    }
    let count = |k: &str| labels.iter().filter(|l| l.label.kind == k).count();
    ok(json!({
        "documents_total": docs.len(),
        "documents_inbox": docs.iter().filter(|d| d.tags.iter().any(|t| inbox.contains(t))).count(),
        "inbox_tag": inbox.iter().min(),
        "inbox_tags": inbox.iter().collect::<Vec<_>>(),
        "document_file_type_counts": types.into_iter().map(|(t, n)| json!({ "mime_type": t, "mime_type_count": n })).collect::<Vec<_>>(),
        "character_count": 0,
        "tag_count": count("tag"),
        "correspondent_count": count("correspondent"),
        "document_type_count": count("type"),
        "storage_path_count": 0,
        "current_asn": ctx.app.store.dms_next_asn(ctx.user.id).unwrap_or(1) - 1,
    }))
}

/// Words of titles and labels that start with `term`.
fn autocomplete(ctx: &Ctx, p: &Params) -> Res {
    let term = crate::filetext::normalize(p.get("term").unwrap_or(""));
    let limit = p.num("limit").unwrap_or(10).clamp(1, 50) as usize;
    if term.trim().is_empty() {
        return ok(json!([]));
    }
    let docs = visible_docs(ctx, &Params::default(), false).map_err(internal)?;
    let mut words: Vec<String> = Vec::new();
    let names = docs.iter().map(|d| d.title.clone()).chain(visible_labels(ctx).map_err(internal)?.into_iter().map(|l| l.label.name));
    for text in names {
        for w in crate::filetext::normalize(&text).split(|c: char| !c.is_alphanumeric()) {
            if w.starts_with(term.trim()) && !words.iter().any(|x| x == w) {
                words.push(w.to_string());
            }
        }
    }
    words.sort();
    words.truncate(limit);
    ok(json!(words))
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

/// The labels of every archive one can open (and those of documents shared one by one).
fn visible_labels(ctx: &Ctx) -> Result<Vec<Seen>> {
    let mut out = Vec::new();
    for (owner, role) in &ctx.scope.archives {
        let who = if *owner == ctx.user.id { String::new() } else { display(&ctx.app, *owner).1 };
        for l in ctx.app.store.dms_labels(*owner)? {
            out.push(Seen { label: l, role: *role, owner: who.clone() });
        }
    }
    let mut seen: HashSet<i64> = out.iter().map(|s| s.label.id).collect();
    for id in &ctx.scope.single {
        let Some(d) = ctx.app.store.dms_doc(*id)? else { continue };
        for l in d.tags.iter().chain([d.correspondent, d.doc_type].iter()).filter(|l| **l > 0) {
            if seen.insert(*l)
                && let Some(label) = ctx.app.store.dms_label(*l)?
            {
                let who = display(&ctx.app, label.owner_id).1;
                out.push(Seen { label, role: Role::Viewer, owner: who });
            }
        }
    }
    Ok(out)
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

fn label_json(s: &Seen) -> Value {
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

fn labels(ctx: &Ctx, kind: &str, p: &Params) -> Res {
    let path = match kind {
        "tag" => "tags",
        "correspondent" => "correspondents",
        _ => "document_types",
    };
    ok(page_of(ctx, p, path, label_list(ctx, kind, p)?))
}

fn label_list(ctx: &Ctx, kind: &str, p: &Params) -> std::result::Result<Vec<Value>, Response> {
    let mut list: Vec<Seen> = visible_labels(ctx).map_err(internal)?.into_iter().filter(|s| s.label.kind == kind).collect();
    if let Some(f) = p.get("id__in") {
        let want = ids(f);
        list.retain(|s| want.contains(&s.label.id));
    }
    for (key, exact) in [("name__icontains", false), ("name__iexact", true)] {
        if let Some(f) = p.get(key) {
            let f = f.to_lowercase();
            list.retain(|s| if exact { s.name().to_lowercase() == f } else { s.name().to_lowercase().contains(&f) });
        }
    }
    Ok(list.iter().map(label_json).collect())
}

fn save_label(ctx: &Ctx, kind: &str, id: Option<&&str>, body: &Bytes) -> Res {
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    let (owner, current) = match id {
        Some(id) => {
            let l = id.parse().ok().and_then(|i| ctx.app.store.dms_label(i).ok().flatten()).filter(|l| l.kind == kind).ok_or_else(not_found)?;
            match ctx.scope.role(l.owner_id) {
                Some(r) if r.can_write() => {}
                Some(_) => return Err(forbidden()),
                None => return Err(not_found()),
            }
            (l.owner_id, Some(l))
        }
        None => (ctx.user.id, None),
    };
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let b = |k: &str| v.get(k).and_then(Value::as_bool);
    // A label of another archive carries its owner's name: not part of the label's own name.
    let suffix = if owner == ctx.user.id { String::new() } else { format!(" ({})", display(&ctx.app, owner).1) };
    let name = s("name").map(|n| n.strip_suffix(&suffix).filter(|_| !suffix.is_empty()).map(str::to_string).unwrap_or(n)).or_else(|| current.as_ref().map(|l| l.name.clone())).unwrap_or_default();
    let algorithm = v.get("matching_algorithm").and_then(Value::as_u64).and_then(|n| ALGOS.get(n as usize)).map(|a| a.to_string()).or_else(|| current.as_ref().map(|l| l.algorithm.clone())).unwrap_or_else(|| "auto".into());
    let matching = s("match").or_else(|| current.as_ref().map(|l| l.matching.clone())).unwrap_or_default();
    let insensitive = b("is_insensitive").or_else(|| current.as_ref().map(|l| l.insensitive)).unwrap_or(true);
    let color = s("color").or_else(|| current.as_ref().map(|l| l.color.clone())).unwrap_or_default();
    let inbox = b("is_inbox_tag").or_else(|| current.as_ref().map(|l| l.inbox)).unwrap_or(false);
    let id = ctx.app.store.dms_save_label(owner, current.as_ref().map(|l| l.id).unwrap_or(0), kind, &name, &color, &matching, &algorithm, insensitive, inbox).map_err(|e| json_response(StatusCode::BAD_REQUEST, json!({ "name": [e.to_string()] })))?;
    let label = ctx.app.store.dms_labels(owner).map_err(internal)?.into_iter().find(|l| l.id == id).ok_or_else(not_found)?;
    let who = if owner == ctx.user.id { String::new() } else { display(&ctx.app, owner).1 };
    let code = if current.is_some() { StatusCode::OK } else { StatusCode::CREATED };
    Ok(json_response(code, label_json(&Seen { label, role: Role::Owner, owner: who })))
}

fn delete_label(ctx: &Ctx, kind: &str, id: &str) -> Res {
    let l = id.parse().ok().and_then(|i| ctx.app.store.dms_label(i).ok().flatten()).filter(|l| l.kind == kind).ok_or_else(not_found)?;
    match ctx.scope.role(l.owner_id) {
        Some(r) if r.can_write() => {}
        Some(_) => return Err(forbidden()),
        None => return Err(not_found()),
    }
    ctx.app.store.dms_delete_label(l.id).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ------------------------------------------------------------- documents

impl Store {
    /// Documents of these archives and these single documents, whose
    /// columns contain every one of the given words (`(column, word)`).
    fn paperless_docs(&self, owners: &[i64], single: &[i64], trash: bool, words: &[(&str, String)]) -> Result<Vec<Doc>> {
        if owners.is_empty() && single.is_empty() {
            return Ok(Vec::new());
        }
        let list = |v: &[i64]| v.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut scope = Vec::new();
        if !owners.is_empty() {
            scope.push(format!("d.owner_id IN ({})", list(owners)));
        }
        if !single.is_empty() {
            scope.push(format!("d.id IN ({})", list(single)));
        }
        let mut a = Args(Vec::new());
        let mut w = format!("({}){}", scope.join(" OR "), if trash { " AND d.deleted > 0" } else { " AND d.deleted = 0" });
        for (col, word) in words.iter().take(20) {
            let p = a.add(format!("%{}%", like_escape(word)));
            w += &format!(" AND {col} LIKE {p} ESCAPE '\\'");
        }
        let mut docs: Vec<Doc> = self.db_read().query_all(&format!("SELECT {DOC_COLS} FROM dms_docs d WHERE {w}"), a.0, doc_row)?;
        self.dms_fill_tags(&mut docs)?;
        Ok(docs)
    }

    /// The text of these documents, cut to `max` characters when given.
    fn paperless_contents(&self, ids: &[i64], max: Option<usize>) -> Result<HashMap<i64, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let rows: Vec<(i64, String)> = self.db_read().query_all(&format!("SELECT id, content FROM dms_docs WHERE id IN ({list})"), Vec::<crate::db::Val>::new(), |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.into_iter().map(|(id, c)| (id, match max { Some(m) => c.chars().take(m).collect(), None => c })).collect())
    }

    /// Who the archives (`doc` 0) and documents of these owners are shared with: `(owner, doc, user, can_edit)`.
    fn paperless_shares(&self, owners: &[i64]) -> Result<Vec<(i64, i64, i64, bool)>> {
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        let list = owners.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        self.db_read().query_all(&format!("SELECT owner_id, doc_id, user_id, can_edit FROM dms_shares WHERE owner_id IN ({list})"), Vec::<crate::db::Val>::new(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)))
    }
}

/// The documents one can open, narrowed by the text filters (the others are applied by [`matches`]).
fn visible_docs(ctx: &Ctx, p: &Params, trash: bool) -> Result<Vec<Doc>> {
    let mut words: Vec<(&str, String)> = Vec::new();
    for (k, v) in &p.0 {
        let col = match k.as_str() {
            "title_content" | "query" | "text" | "title_search" | "search" => "d.search",
            "title__icontains" => "LOWER(d.title)",
            "content__icontains" => "LOWER(d.content)",
            "original_filename__icontains" => "LOWER(d.file_name)",
            _ => continue,
        };
        for w in v.split_whitespace() {
            let w = if col == "d.search" { crate::filetext::normalize(w) } else { w.to_lowercase() };
            words.push((col, w));
        }
    }
    let (owners, single) = if trash {
        (ctx.scope.archives.iter().filter(|(_, r)| r.can_write()).map(|(o, _)| *o).collect(), Vec::new())
    } else {
        (ctx.scope.owners(), ctx.scope.single.clone())
    };
    ctx.app.store.paperless_docs(&owners, &single, trash, &words)
}

/// Whether a document passes the other filters of a document list.
fn matches(d: &Doc, p: &Params, inbox: &HashSet<i64>) -> bool {
    let date_cmp = |date: &str, op: &str, v: &str| {
        let v = v.get(..10).unwrap_or(v);
        match op {
            "gt" => date > v,
            "gte" => date >= v,
            "lt" => date < v,
            "lte" => date <= v,
            _ => true,
        }
    };
    let created = created_of(d);
    for (k, v) in &p.0 {
        let one = || v.trim().parse::<i64>().unwrap_or(-1);
        let pass = match k.as_str() {
            "id" => d.id == one(),
            "id__in" => ids(v).contains(&d.id),
            "correspondent__id" => d.correspondent == one(),
            "correspondent__id__in" => ids(v).contains(&d.correspondent),
            "correspondent__id__none" => !ids(v).contains(&d.correspondent),
            "correspondent__isnull" => (d.correspondent == 0) == truthy(v),
            "document_type__id" => d.doc_type == one(),
            "document_type__id__in" => ids(v).contains(&d.doc_type),
            "document_type__id__none" => !ids(v).contains(&d.doc_type),
            "document_type__isnull" => (d.doc_type == 0) == truthy(v),
            "storage_path__id" | "storage_path__id__in" | "custom_fields__id__all" | "custom_fields__id__in" => false,
            "storage_path__isnull" => truthy(v),
            "has_custom_fields" => !truthy(v),
            "tags__id" => d.tags.contains(&one()),
            "tags__id__all" => ids(v).iter().all(|t| d.tags.contains(t)),
            "tags__id__in" => ids(v).iter().any(|t| d.tags.contains(t)),
            "tags__id__none" => !ids(v).iter().any(|t| d.tags.contains(t)),
            "is_tagged" => d.tags.iter().any(|t| !inbox.contains(t)) == truthy(v),
            "is_in_inbox" => d.tags.iter().any(|t| inbox.contains(t)) == truthy(v),
            "archive_serial_number" => d.asn == one(),
            "archive_serial_number__isnull" => (d.asn == 0) == truthy(v),
            "archive_serial_number__gt" => d.asn > 0 && d.asn > one(),
            "archive_serial_number__gte" => d.asn > 0 && d.asn >= one(),
            "archive_serial_number__lt" => d.asn > 0 && d.asn < one(),
            "archive_serial_number__lte" => d.asn > 0 && d.asn <= one(),
            "owner__id" | "shared_by__id" => d.owner_id == one(),
            "owner__id__in" => ids(v).contains(&d.owner_id),
            "owner__id__none" => !ids(v).contains(&d.owner_id),
            "owner__isnull" => !truthy(v),
            "mime_type" => d.content_type.eq_ignore_ascii_case(v),
            "created__year" => created.get(..4) == Some(v.as_str()),
            "created__month" => created.get(5..7).and_then(|m| m.parse::<i64>().ok()) == v.parse().ok(),
            "created__day" => created.get(8..10).and_then(|m| m.parse::<i64>().ok()) == v.parse().ok(),
            k => {
                let field = |f: &str| match f {
                    "created" => Some(created.clone()),
                    "added" => Some(ymd(d.added)),
                    "modified" => Some(ymd(d.modified)),
                    _ => None,
                };
                let mut parts = k.split("__");
                let (f, a, b) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let op = if a == "date" { b } else { a };
                match field(f) {
                    Some(date) if !op.is_empty() && !v.is_empty() => date_cmp(&date, op, v),
                    _ => true,
                }
            }
        };
        if !pass {
            return false;
        }
    }
    true
}

/// Sort as `ordering` asks (`-created,id`).
fn sort(docs: &mut [Doc], ordering: &str, names: &HashMap<i64, String>) {
    let terms: Vec<(bool, String)> = ordering.split(',').map(str::trim).filter(|t| !t.is_empty()).map(|t| (t.starts_with('-'), t.trim_start_matches('-').to_string())).collect();
    let terms = if terms.is_empty() { vec![(true, "created".to_string())] } else { terms };
    let name = |id: i64| names.get(&id).map(|n| n.to_lowercase()).unwrap_or_default();
    docs.sort_by(|a, b| {
        for (desc, f) in &terms {
            let o = match f.as_str() {
                "created" => created_of(a).cmp(&created_of(b)).then(a.added.cmp(&b.added)),
                "added" => a.added.cmp(&b.added),
                "modified" => a.modified.cmp(&b.modified),
                "title" => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                "archive_serial_number" => a.asn.cmp(&b.asn),
                "correspondent__name" => name(a.correspondent).cmp(&name(b.correspondent)),
                "document_type__name" => name(a.doc_type).cmp(&name(b.doc_type)),
                "owner" => a.owner_id.cmp(&b.owner_id),
                "mime_type" => a.content_type.cmp(&b.content_type),
                "num_notes" => (!a.note.trim().is_empty()).cmp(&!b.note.trim().is_empty()),
                "id" => a.id.cmp(&b.id),
                _ => std::cmp::Ordering::Equal,
            };
            let o = if *desc { o.reverse() } else { o };
            if o != std::cmp::Ordering::Equal {
                return o;
            }
        }
        b.id.cmp(&a.id)
    });
}

/// What is needed to describe documents: who they are shared with, and names.
struct Shares {
    /// Per owner: the people the whole archive is shared with (`user`, `can_edit`).
    archive: HashMap<i64, Vec<(i64, bool)>>,
    doc: HashMap<i64, Vec<(i64, bool)>>,
}

impl Shares {
    fn load(ctx: &Ctx, docs: &[Doc]) -> Result<Shares> {
        let owners: Vec<i64> = docs.iter().map(|d| d.owner_id).collect::<HashSet<_>>().into_iter().collect();
        let mut s = Shares { archive: HashMap::new(), doc: HashMap::new() };
        for (owner, doc, user, edit) in ctx.app.store.paperless_shares(&owners)? {
            if doc == 0 {
                s.archive.entry(owner).or_default().push((user, edit));
            } else {
                s.doc.entry(doc).or_default().push((user, edit));
            }
        }
        Ok(s)
    }
}

fn note_json(ctx: &Ctx, d: &Doc) -> Value {
    if d.note.trim().is_empty() {
        return json!([]);
    }
    let (email, name) = display(&ctx.app, d.added_by);
    let (first, last) = split_name(&name);
    json!([{ "id": 1, "note": d.note, "created": rfc(d.modified), "user": { "id": d.added_by, "username": email, "first_name": first, "last_name": last } }])
}

fn doc_json(ctx: &Ctx, d: &Doc, shares: &Shares, content: Option<&String>) -> Value {
    let all: Vec<(i64, bool)> = shares.archive.get(&d.owner_id).into_iter().flatten().chain(shares.doc.get(&d.id).into_iter().flatten()).copied().collect();
    let view: Vec<i64> = all.iter().filter(|(_, e)| !e).map(|(u, _)| *u).collect::<HashSet<_>>().into_iter().collect();
    let edit: Vec<i64> = all.iter().filter(|(_, e)| *e).map(|(u, _)| *u).collect::<HashSet<_>>().into_iter().collect();
    let can_change = ctx.scope.role(d.owner_id).is_some_and(|r| r.can_write()) || edit.contains(&ctx.user.id);
    let pdf = d.content_type.eq_ignore_ascii_case("application/pdf");
    json!({
        "id": d.id,
        "correspondent": some_id(d.correspondent),
        "document_type": some_id(d.doc_type),
        "storage_path": Value::Null,
        "title": d.title,
        "content": content.cloned().unwrap_or_default(),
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
        "is_shared_by_requester": d.owner_id == ctx.user.id && !all.is_empty(),
        "permissions": { "view": { "users": view, "groups": [] }, "change": { "users": edit, "groups": [] } },
        "notes": note_json(ctx, d),
        "custom_fields": [],
        "page_count": Value::Null,
        "mime_type": d.content_type,
    })
}

/// Only the fields asked for with `fields=a,b`.
fn project(v: Value, fields: Option<&str>) -> Value {
    let Some(fields) = fields.filter(|f| !f.trim().is_empty()) else { return v };
    let want: Vec<&str> = fields.split(',').map(str::trim).collect();
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(k, _)| want.contains(&k.as_str())).collect()),
        v => v,
    }
}

fn documents(ctx: &Ctx, p: &Params) -> Res {
    list_documents(ctx, p, false, "documents")
}

fn list_documents(ctx: &Ctx, p: &Params, trash: bool, path: &str) -> Res {
    let mut docs = visible_docs(ctx, p, trash).map_err(internal)?;
    let labels = visible_labels(ctx).map_err(internal)?;
    let inbox: HashSet<i64> = labels.iter().filter(|l| l.label.inbox).map(|l| l.label.id).collect();
    docs.retain(|d| matches(d, p, &inbox));
    let names: HashMap<i64, String> = labels.iter().map(|l| (l.label.id, l.name())).collect();
    sort(&mut docs, p.get("ordering").unwrap_or(""), &names);
    check_page(p, docs.len())?;
    let size = p.num("page_size").unwrap_or(25).clamp(1, 100_000) as usize;
    let page = p.num("page").unwrap_or(1).max(1) as usize;
    let shown: Vec<i64> = docs.iter().skip((page - 1) * size).take(size).map(|d| d.id).collect();
    let fields = p.get("fields");
    let wants_content = fields.is_none_or(|f| f.split(',').any(|x| x.trim() == "content"));
    let contents = if wants_content { ctx.app.store.paperless_contents(&shown, p.flag("truncate_content").then_some(300)).map_err(internal)? } else { HashMap::new() };
    let page_docs: Vec<Doc> = docs.iter().filter(|d| shown.contains(&d.id)).cloned().collect();
    let shares = Shares::load(ctx, &page_docs).map_err(internal)?;
    // Each listed document once in `all`; only the page is described in full.
    let all: Vec<Value> = docs.iter().map(|d| if shown.contains(&d.id) { project(doc_json(ctx, d, &shares, contents.get(&d.id)), fields) } else { json!({ "id": d.id }) }).collect();
    let mut v = page_of(ctx, p, path, all);
    if let Some(results) = v["results"].as_array_mut() {
        for r in results.iter_mut() {
            if let Some(f) = fields
                && !f.split(',').any(|x| x.trim() == "id")
                && let Some(m) = r.as_object_mut()
            {
                m.remove("id");
            }
        }
    }
    ok(v)
}

/// A document and one's role on it (`404` when one can't open it).
fn open(ctx: &Ctx, id: &str) -> std::result::Result<(Doc, Role), Response> {
    let d = id.parse().ok().and_then(|i| ctx.app.store.dms_doc(i).ok().flatten()).ok_or_else(not_found)?;
    let role = ctx.app.store.dms_doc_role(ctx.user.id, &d).map_err(internal)?.ok_or_else(not_found)?;
    Ok((d, role))
}

fn describe(ctx: &Ctx, d: &Doc) -> Res {
    let shares = Shares::load(ctx, std::slice::from_ref(d)).map_err(internal)?;
    let content = ctx.app.store.dms_content(d.id).map_err(internal)?;
    ok(doc_json(ctx, d, &shares, Some(&content)))
}

fn document(ctx: &Ctx, id: &str, p: &Params) -> Res {
    let (d, _) = open(ctx, id)?;
    let shares = Shares::load(ctx, std::slice::from_ref(&d)).map_err(internal)?;
    let content = ctx.app.store.dms_content(d.id).map_err(internal)?;
    ok(project(doc_json(ctx, &d, &shares, Some(&content)), p.get("fields")))
}

/// `PATCH`/`PUT /api/documents/<id>/`: title, date, correspondent, type,
/// tags, archive serial number; `remove_inbox_tags` takes it out of the inbox.
fn update_document(ctx: &Ctx, id: &str, body: &Bytes) -> Res {
    let (d, role) = open(ctx, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    // Labels belong to the archive: who has the document alone changes the rest.
    let in_archive = ctx.scope.role(d.owner_id).is_some_and(|r| r.can_write());
    let id_of = |k: &str| v.get(k).map(|x| x.as_i64().unwrap_or(0));
    let mut u = Update { title: v.get("title").and_then(Value::as_str).map(str::to_string), ..Default::default() };
    if let Some(c) = v.get("created").and_then(Value::as_str) {
        let c = c.get(..10).unwrap_or(c);
        // The added day stands in for a missing date: sending it back keeps it missing.
        if !(d.created.is_empty() && c == ymd(d.added)) && c != d.created {
            u.created = Some(c.to_string());
        }
    }
    if in_archive {
        u.correspondent = id_of("correspondent");
        u.doc_type = id_of("document_type");
        u.asn = id_of("archive_serial_number");
        let mut tags: Option<Vec<i64>> = v.get("tags").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_i64).collect());
        if v.get("remove_inbox_tags").and_then(Value::as_bool) == Some(true) {
            let inbox: Vec<i64> = ctx.app.store.dms_labels(d.owner_id).map_err(internal)?.into_iter().filter(|l| l.inbox).map(|l| l.id).collect();
            tags = Some(tags.unwrap_or(d.tags.clone()).into_iter().filter(|t| !inbox.contains(t)).collect());
        }
        u.tags = tags;
    }
    let d = ctx.app.store.dms_update(d.id, &u).map_err(bad)?;
    super::wake();
    describe(ctx, &d)
}

fn delete_document(ctx: &Ctx, id: &str) -> Res {
    let (d, role) = open(ctx, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    ctx.app.store.dms_trash(d.id, true).map_err(internal)?;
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

fn notes(ctx: &Ctx, id: &str) -> Res {
    let (d, _) = open(ctx, id)?;
    ok(note_json(ctx, &d))
}

/// A new note is added to the document's note, below what is there.
fn add_note(ctx: &Ctx, id: &str, body: &Bytes) -> Res {
    let (d, role) = open(ctx, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    let text = v["note"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err(bad("The note is empty."));
    }
    let note = if d.note.trim().is_empty() { text } else { format!("{}\n\n{text}", d.note.trim_end()) };
    let d = ctx.app.store.dms_update(d.id, &Update { note: Some(note), ..Default::default() }).map_err(bad)?;
    ok(note_json(ctx, &d))
}

fn delete_note(ctx: &Ctx, id: &str) -> Res {
    let (d, role) = open(ctx, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let d = ctx.app.store.dms_update(d.id, &Update { note: Some(String::new()), ..Default::default() }).map_err(bad)?;
    ok(note_json(ctx, &d))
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

fn bulk_edit(ctx: &Ctx, body: &Bytes) -> Res {
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    let list: Vec<i64> = v["documents"].as_array().into_iter().flatten().filter_map(Value::as_i64).take(1000).collect();
    let method = v["method"].as_str().unwrap_or("");
    let par = &v["parameters"];
    let id_list = |k: &str| par[k].as_array().into_iter().flatten().filter_map(Value::as_i64).collect::<Vec<i64>>();
    for id in &list {
        let (d, role) = open(ctx, &id.to_string())?;
        if !role.can_write() || !ctx.scope.role(d.owner_id).is_some_and(|r| r.can_write()) {
            return Err(forbidden());
        }
        let mut u = Update::default();
        let mut tags = d.tags.clone();
        match method {
            "add_tag" => tags.extend(par["tag"].as_i64()),
            "remove_tag" => tags.retain(|t| Some(*t) != par["tag"].as_i64()),
            "modify_tags" => {
                let remove = id_list("remove_tags");
                tags.retain(|t| !remove.contains(t));
                tags.extend(id_list("add_tags"));
            }
            "set_correspondent" => u.correspondent = Some(par["correspondent"].as_i64().unwrap_or(0)),
            "set_document_type" => u.doc_type = Some(par["document_type"].as_i64().unwrap_or(0)),
            "delete" => {
                ctx.app.store.dms_trash(d.id, true).map_err(internal)?;
                continue;
            }
            "set_storage_path" | "modify_custom_fields" | "set_permissions" | "reprocess" | "rotate" => continue,
            _ => return Err(bad(format!("Unsupported method {method}."))),
        }
        tags.dedup();
        let mut seen = HashSet::new();
        tags.retain(|t| seen.insert(*t));
        if tags != d.tags {
            u.tags = Some(tags);
        }
        ctx.app.store.dms_update(d.id, &u).map_err(bad)?;
    }
    super::wake();
    ok(json!({ "result": "OK" }))
}

fn trash(ctx: &Ctx, p: &Params) -> Res {
    list_documents(ctx, p, true, "trash")
}

/// `POST /api/trash/` (`{ action: "restore" | "empty", documents }`).
fn trash_action(ctx: &Ctx, body: &Bytes) -> Res {
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    let mut list: Vec<i64> = v["documents"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
    let action = v["action"].as_str().unwrap_or("");
    if list.is_empty() && action == "empty" {
        list = ctx.app.store.dms_trashed(ctx.user.id).map_err(internal)?;
    }
    for id in list {
        let (d, _) = open(ctx, &id.to_string())?;
        if d.deleted == 0 || !ctx.scope.role(d.owner_id).is_some_and(|r| r.can_write()) {
            return Err(forbidden());
        }
        match action {
            "restore" => ctx.app.store.dms_trash(d.id, false).map_err(internal)?,
            // Deleting for good is the owner's.
            "empty" if d.owner_id == ctx.user.id => super::purge(&ctx.app, d.owner_id, d.id).map_err(internal)?,
            "empty" => return Err(forbidden()),
            _ => return Err(bad("Unknown action.")),
        }
    }
    ok(json!({ "result": "OK" }))
}

// ------------------------------------------------------------- uploads

/// A multipart form: its fields and files.
#[derive(Default)]
struct Form {
    parts: Vec<(String, Option<String>, String, Vec<u8>)>,
}

impl Form {
    fn parse(headers: &HeaderMap, body: &[u8]) -> Option<Form> {
        let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
        let boundary = ct.split(';').map(str::trim).find_map(|p| p.strip_prefix("boundary=").or_else(|| p.strip_prefix("BOUNDARY=")))?.trim_matches('"');
        let delim = format!("--{boundary}");
        let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
        let mut form = Form::default();
        let mut start = find(body, delim.as_bytes())? + delim.len();
        while let Some(i) = find(&body[start..], delim.as_bytes()) {
            let part = &body[start..start + i];
            start += i + delim.len();
            let part = part.strip_prefix(b"\r\n").unwrap_or(part);
            let Some(end) = find(part, b"\r\n\r\n") else { continue };
            let head = String::from_utf8_lossy(&part[..end]).into_owned();
            let data = &part[end + 4..];
            let data = data.strip_suffix(b"\r\n").unwrap_or(data);
            let disp = head.lines().find(|l| l.to_ascii_lowercase().starts_with("content-disposition:")).unwrap_or("");
            let param = |key: &str| {
                disp.split(';').map(str::trim).find_map(|p| {
                    let (k, v) = p.split_once('=')?;
                    k.trim().eq_ignore_ascii_case(key).then(|| v.trim().trim_matches('"').to_string())
                })
            };
            let Some(name) = param("name") else { continue };
            let ptype = head
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-type")).map(|(_, v)| v.trim().to_string()))
                .unwrap_or_default();
            form.parts.push((name, param("filename"), ptype, data.to_vec()));
        }
        Some(form)
    }

    fn text(&self, name: &str) -> Option<String> {
        self.parts.iter().find(|p| p.0 == name && p.1.is_none()).map(|p| String::from_utf8_lossy(&p.3).trim().to_string())
    }

    fn texts(&self, name: &str) -> Vec<String> {
        self.parts.iter().filter(|p| p.0 == name && p.1.is_none()).map(|p| String::from_utf8_lossy(&p.3).trim().to_string()).collect()
    }

    fn file(&self, name: &str) -> Option<&(String, Option<String>, String, Vec<u8>)> {
        self.parts.iter().find(|p| p.0 == name && p.1.is_some()).or_else(|| self.parts.iter().find(|p| p.1.is_some()))
    }
}

fn over_quota(app: &Shared, owner: i64, new: i64) -> bool {
    let Ok(Some(u)) = app.store.user(owner) else { return false };
    if u.quota <= 0 {
        return false;
    }
    let drive = app.store.ensure_personal_drive(owner).ok().and_then(|d| app.store.drive_total_size(d).ok()).unwrap_or(0);
    drive + app.store.dms_size(owner).unwrap_or(0) + new > u.quota
}

/// `POST /api/documents/post_document/`: the file goes into one's own
/// archive with what was given (title, date, correspondent, type, tags,
/// archive serial number); answers the id of a task, as Paperless does.
fn post_document(ctx: &Ctx, headers: &HeaderMap, body: &Bytes) -> Res {
    let form = Form::parse(headers, body).ok_or_else(|| bad("A multipart form is needed."))?;
    let (_, filename, ptype, data) = form.file("document").ok_or_else(|| json_response(StatusCode::BAD_REQUEST, json!({ "document": ["No file was submitted."] })))?;
    let name = filename.clone().unwrap_or_default();
    let name = if name.trim().is_empty() { "document.pdf".to_string() } else { name };
    if data.is_empty() {
        return Err(json_response(StatusCode::BAD_REQUEST, json!({ "document": ["The submitted file is empty."] })));
    }
    let owner = ctx.user.id;
    if over_quota(&ctx.app, owner, data.len() as i64) {
        return Err(detail(StatusCode::INSUFFICIENT_STORAGE, "Not enough storage."));
    }
    crate::antivirus::check_file(&ctx.app, &ctx.user.email, &name, data).map_err(|m| json_response(StatusCode::BAD_REQUEST, json!({ "document": [m] })))?;
    if let Err(e) = super::defaults::ensure(&ctx.app.store, owner, "") {
        tracing::warn!(error = %e, "archive starter set");
    }
    let mut task = Task::new(ctx.user.id, &name);
    match super::file_document(&ctx.app, owner, ctx.user.id, &name, ptype, data, "upload") {
        Ok(id) => {
            let num = |k: &str| form.text(k).and_then(|v| v.parse::<i64>().ok());
            let mut u = Update {
                title: form.text("title").filter(|t| !t.is_empty()),
                created: form.text("created").map(|c| c.get(..10).unwrap_or(&c).to_string()).filter(|c| super::dates::clean(c).is_some()),
                correspondent: num("correspondent"),
                doc_type: num("document_type"),
                asn: num("archive_serial_number"),
                ..Default::default()
            };
            let extra: Vec<i64> = form.texts("tags").iter().flat_map(|t| ids(t)).collect();
            if !extra.is_empty() {
                let mut tags = ctx.app.store.dms_doc_tags(id).map_err(internal)?;
                tags.extend(extra.iter().filter(|t| !tags.contains(t)).copied().collect::<Vec<_>>());
                u.tags = Some(tags);
            }
            // Labels of another archive or a number in use are left out rather than refusing the file.
            if ctx.app.store.dms_update(id, &u).is_err() {
                u.correspondent = None;
                u.doc_type = None;
                u.tags = None;
                u.asn = None;
                let _ = ctx.app.store.dms_update(id, &u);
            }
            task.done(Some(id), "SUCCESS", &format!("Success. New document id {id} created"));
        }
        Err(FileError::Duplicate(d)) => task.done(None, "FAILURE", &format!("{name}: Not consuming {name}: It is a duplicate of {} (#{}).", d.title, d.id)),
        Err(FileError::TooLarge) => return Err(detail(StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.")),
        Err(FileError::Other(e)) => return Err(internal(e)),
    }
    let uuid = task.uuid.clone();
    remember(task);
    super::wake();
    ok(json!(uuid))
}

// ---------------------------------------------------------------- tasks

/// An upload, as the apps follow it (kept in memory for a day).
#[derive(Clone)]
struct Task {
    id: i64,
    uuid: String,
    user: i64,
    file_name: String,
    created: i64,
    done: i64,
    status: &'static str,
    result: String,
    doc: Option<i64>,
    acknowledged: bool,
}

impl Task {
    fn new(user: i64, file_name: &str) -> Task {
        static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
        let now = crate::store::now();
        Task {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            uuid: uuid::Uuid::new_v4().to_string(),
            user,
            file_name: file_name.to_string(),
            created: now,
            done: 0,
            status: "PENDING",
            result: String::new(),
            doc: None,
            acknowledged: false,
        }
    }

    fn done(&mut self, doc: Option<i64>, status: &'static str, result: &str) {
        self.doc = doc;
        self.status = status;
        self.result = result.to_string();
        self.done = crate::store::now();
    }

    fn json(&self) -> Value {
        json!({
            "id": self.id, "task_id": self.uuid, "task_file_name": self.file_name, "task_name": "consume_file",
            "date_created": rfc(self.created), "date_done": if self.done > 0 { json!(rfc(self.done)) } else { Value::Null },
            "type": "file", "status": self.status, "result": self.result, "acknowledged": self.acknowledged,
            "related_document": self.doc.map(|d| d.to_string()), "owner": self.user,
        })
    }
}

fn task_store() -> &'static Mutex<Vec<Task>> {
    static TASKS: OnceLock<Mutex<Vec<Task>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(Vec::new()))
}

fn remember(t: Task) {
    let mut list = task_store().lock().unwrap_or_else(|e| e.into_inner());
    let day_ago = crate::store::now() - 86_400;
    list.retain(|x| x.created > day_ago);
    list.push(t);
    if list.len() > 1000 {
        let cut = list.len() - 1000;
        list.drain(..cut);
    }
}

fn task_list(user: i64, keep: impl Fn(&Task) -> bool) -> Vec<Task> {
    task_store().lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|t| t.user == user && keep(t)).cloned().collect()
}

/// `GET /api/tasks/` (`task_id`, `acknowledged`): a plain list, as API version 9 has it.
fn tasks(ctx: &Ctx, p: &Params) -> Res {
    let uuid = p.get("task_id");
    let ack = p.get("acknowledged").map(truthy);
    let list = task_list(ctx.user.id, |t| uuid.is_none_or(|u| t.uuid == u) && ack.is_none_or(|a| t.acknowledged == a));
    ok(Value::Array(list.iter().rev().map(Task::json).collect()))
}

fn acknowledge(ctx: &Ctx, body: &Bytes) -> Res {
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("JSON parse error."))?;
    let want: Vec<i64> = v["tasks"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
    let mut n = 0;
    for t in task_store().lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
        if t.user == ctx.user.id && want.contains(&t.id) {
            t.acknowledged = true;
            n += 1;
        }
    }
    ok(json!({ "result": n }))
}

#[cfg(test)]
mod tests;
