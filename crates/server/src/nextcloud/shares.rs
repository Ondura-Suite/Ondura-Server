//! The Nextcloud share API (`/ocs/v[12].php/apps/files_sharing/api/v1/shares`)
//! for public links, so the Nextcloud apps' "Share link" makes an Ondura
//! share link: with a password, an expiry date, a label and a note, as view,
//! edit or file drop, and revocable again. Sharing with other accounts goes
//! through the web app and is not offered here.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

use super::webdav::{item_type, Answer, Ctx, Halt, Place};
use super::{base_url, form_value, DAV_FILES};
use crate::app::Shared;
use crate::cloud::{Item, ItemLink, Way};
use crate::store::User;
use crate::webmail::drive_api;

/// Nextcloud's share type of a public link.
const SHARE_TYPE_LINK: i64 = 3;
const PERM_READ: i64 = 1;
const PERM_UPDATE: i64 = 2;
const PERM_CREATE: i64 = 4;
const PERM_DELETE: i64 = 8;

/// The numeric id Nextcloud clients expect, derived from the link's token.
pub(super) fn share_id(token: &str) -> i64 {
    use sha2::Digest;
    let d = sha2::Sha256::digest(token.as_bytes());
    // 48 bits: unique enough per account and exact in every JSON parser.
    d[..6].iter().fold(0i64, |n, b| (n << 8) | *b as i64)
}

/// An OCS answer. OCS v1 says 100 where v2 says 200 for success.
fn ocs_reply(v2: bool, status: StatusCode, message: &str, data: Value) -> Response {
    let code = if status == StatusCode::OK { if v2 { 200 } else { 100 } } else { status.as_u16() as i64 };
    super::ocs_body(if v2 { status } else { StatusCode::OK }, code, message, data)
}

fn fail(v2: bool, status: StatusCode, message: &str) -> Response {
    ocs_reply(v2, status, message, json!([]))
}

/// The parameters of a request: the query string and a form body together.
struct Params {
    query: String,
    form: String,
}

impl Params {
    fn get(&self, key: &str) -> Option<String> {
        form_value(&self.form, key).or_else(|| form_value(&self.query, key))
    }
    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key).map(|v| matches!(v.as_str(), "true" | "1" | "yes"))
    }
}

/// `/ocs/…/apps/files_sharing/api/v1/shares[/<id>]`.
pub(super) fn handle(app: &Shared, user: &User, method: &Method, path: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> Answer {
    let c = Ctx::new(app, user, DAV_FILES)?;
    let v2 = path.starts_with("/ocs/v2.php");
    let rest = path.split_once("/apps/files_sharing/api/v1/shares").map(|(_, r)| r.trim_matches('/')).unwrap_or("");
    let form = if headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("application/json")) {
        // A JSON body: turn its fields into form pairs.
        serde_json::from_slice::<serde_json::Map<String, Value>>(body)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| format!("{k}={}", super::pct_encode_path(&match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    }).replace('/', "%2F")))
                    .collect::<Vec<_>>()
                    .join("&")
            })
            .unwrap_or_default()
    } else {
        String::from_utf8_lossy(body).into_owned()
    };
    let p = Params { query: query.to_string(), form };
    let missing = || fail(v2, StatusCode::NOT_FOUND, "Wrong share ID, share does not exist");
    match (method.as_str(), rest) {
        ("GET", "") => list(&c, v2, &p),
        ("POST", "") => create(&c, v2, &p),
        ("GET", id) => match find(&c, id)? {
            Some((it, l)) => Ok(ocs_reply(v2, StatusCode::OK, "OK", json!([share_json(&c, &it, &l, &way(&c, &it)?)?]))),
            None => Ok(missing()),
        },
        ("PUT", id) => update(&c, v2, id, &p),
        ("DELETE", id) => match find(&c, id)? {
            Some((_, l)) => match drive_api::revoke_item_link(app, user, &Bytes::from(json!({ "token": l.token }).to_string())) {
                Ok(_) => Ok(ocs_reply(v2, StatusCode::OK, "OK", json!([]))),
                Err(e) => said(v2, e),
            },
            None => Ok(missing()),
        },
        _ => Ok(fail(v2, StatusCode::NOT_FOUND, "Invalid request")),
    }
}

/// Why the web app wouldn't do something, as this API says it.
fn said(v2: bool, (status, message): (StatusCode, String)) -> Answer {
    match status {
        StatusCode::INTERNAL_SERVER_ERROR => Err((status, message).into()),
        _ => Ok(fail(v2, status, &message)),
    }
}

/// The share with Nextcloud id `id` among the links this account made.
fn find(c: &Ctx, id: &str) -> Answer<Option<(Item, ItemLink)>> {
    let Ok(id) = id.parse::<i64>() else { return Ok(None) };
    let Some((item, link)) = c.app.store.item_links_by(c.user.id)?.into_iter().find(|(_, l)| share_id(&l.token) == id) else { return Ok(None) };
    Ok(c.app.store.drive_item(item)?.map(|it| (it, link)))
}

/// The item at a Nextcloud path (as the app shows it: `/Photos/a.jpg`).
pub(super) fn item_at(c: &Ctx, path: &str) -> Answer<Item> {
    match c.locate(path.trim_matches('/'))? {
        Place::In(t) => t.item().cloned(),
        _ => Err(StatusCode::NOT_FOUND.into()),
    }
}

/// What `item_at` finds, `None` when there is nothing.
fn item_if_there(c: &Ctx, path: &str) -> Answer<Option<Item>> {
    match item_at(c, path) {
        Ok(it) => Ok(Some(it)),
        Err(Halt::Said(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn way(c: &Ctx, it: &Item) -> Answer<Way> {
    Ok(c.app.store.ways(&[it.id])?.remove(&it.id).unwrap_or_default())
}

/// A Nextcloud date (`YYYY-MM-DD`, or with a time) as the end of that day,
/// UTC. Empty: no expiry.
fn parse_date(s: &str) -> Result<Option<i64>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let day = chrono::NaiveDate::parse_from_str(s.get(..10).unwrap_or(s), "%Y-%m-%d").map_err(|_| ())?;
    Ok(day.and_hms_opt(23, 59, 59).map(|t| t.and_utc().timestamp()))
}

/// The address guests open a link at: the Files app's own host name where it
/// has one, else `/files` on the main host (as the web app makes them).
pub(crate) fn share_url(app: &Shared, token: &str) -> String {
    match app.cfg.http.apps.get("files") {
        Some(host) => format!("https://{host}/#s={token}"),
        None => format!("{}/files#s={token}", base_url(app)),
    }
}

/// A link as the API shows it. `way` is where its item is.
fn share_json(c: &Ctx, it: &Item, l: &ItemLink, way: &Way) -> Answer<Value> {
    let (app, user) = (c.app, c.user);
    let o = app.store.link_options(&l.token)?;
    let folder = it.kind == "folder";
    let permissions = if o.upload_only {
        PERM_CREATE
    } else if l.can_write {
        if folder { PERM_READ | PERM_UPDATE | PERM_CREATE | PERM_DELETE } else { PERM_READ | PERM_UPDATE }
    } else {
        PERM_READ
    };
    let has_password = app.store.link_password_hash(&l.token)?.is_some();
    let expiration = l.expires.and_then(|t| chrono::DateTime::from_timestamp(t, 0)).map(|d| d.format("%Y-%m-%d 00:00:00").to_string());
    // In the personal drive from the root, in a library under the folder that
    // holds them.
    let path = c.path_to(it.drive_id, way)?.unwrap_or_else(|| way.names.join("/"));
    Ok(json!({
        "id": share_id(&l.token).to_string(),
        "share_type": SHARE_TYPE_LINK,
        "uid_owner": user.email,
        "displayname_owner": user.name,
        "uid_file_owner": user.email,
        "displayname_file_owner": user.name,
        "permissions": permissions,
        "can_edit": true,
        "can_delete": true,
        "stime": l.created,
        "parent": null,
        "expiration": expiration,
        "token": l.token,
        "path": format!("/{path}"),
        "item_type": if folder { "folder" } else { "file" },
        "mimetype": if folder { "httpd/unix-directory".to_string() } else { item_type(it) },
        "has_preview": false,
        "storage_id": format!("home::{}", user.email),
        "storage": 1,
        "item_source": it.id,
        "file_source": it.id,
        "file_parent": it.parent_id.unwrap_or(0),
        "file_target": format!("/{}", it.name),
        "item_size": it.size,
        "item_mtime": it.updated,
        // Nextcloud puts the password's hash here; the clients only check
        // that there is one.
        "share_with": if has_password { Value::from("***") } else { Value::Null },
        "share_with_displayname": if has_password { Value::from("***") } else { Value::Null },
        "password": if has_password { Value::from("***") } else { Value::Null },
        "url": share_url(app, &l.token),
        "label": o.label,
        "note": o.note,
        "hide_download": o.hide_download as i64,
        "mail_send": 0,
        "send_password_by_talk": false,
        "attributes": null,
    }))
}

/// `GET shares[?path=…&subfiles=true]`: the links this account made, on one
/// item, on the items in a folder, or all of them.
fn list(c: &Ctx, v2: bool, p: &Params) -> Answer {
    let store = &c.app.store;
    let filter = match p.get("path").filter(|s| !s.is_empty() && s != "/") {
        Some(path) => match item_if_there(c, &path)? {
            Some(it) => Some((it.id, p.flag("subfiles").unwrap_or(false))),
            None => return Ok(fail(v2, StatusCode::NOT_FOUND, "Wrong path, file/folder does not exist")),
        },
        None => None,
    };
    let links = store.item_links_by(c.user.id)?;
    let items = store.drive_items_with(&links.iter().map(|(item, _)| *item).collect::<Vec<_>>())?;
    let wanted = |it: &Item| match filter {
        None => true,
        Some((id, false)) => it.id == id,
        Some((id, true)) => it.parent_id == Some(id),
    };
    let items: HashMap<i64, Item> = items.into_iter().filter(|(_, it)| wanted(it)).collect();
    let ways = store.ways(&items.keys().copied().collect::<Vec<_>>())?;
    let mut out = Vec::new();
    for (item, l) in &links {
        let (Some(it), Some(way)) = (items.get(item), ways.get(item)) else { continue };
        if !way.trashed {
            out.push(share_json(c, it, l, way)?);
        }
    }
    Ok(ocs_reply(v2, StatusCode::OK, "OK", Value::Array(out)))
}

/// What Nextcloud permissions ask a link to be: `(write, upload_only)`.
fn link_kind(perms: i64, folder: bool) -> (bool, bool) {
    if folder && perms & PERM_CREATE != 0 && perms & PERM_READ == 0 {
        (false, true)
    } else {
        (perms & (PERM_UPDATE | PERM_CREATE | PERM_DELETE) != 0, false)
    }
}

/// `POST shares`: a new public link on the item at `path`.
fn create(c: &Ctx, v2: bool, p: &Params) -> Answer {
    let share_type: i64 = p.get("shareType").and_then(|v| v.parse().ok()).unwrap_or(-1);
    if share_type != SHARE_TYPE_LINK {
        return Ok(fail(v2, StatusCode::FORBIDDEN, "Only public links can be made here; share with people in the web app."));
    }
    let Some(it) = item_if_there(c, &p.get("path").unwrap_or_default())? else {
        return Ok(fail(v2, StatusCode::NOT_FOUND, "Wrong path, file/folder does not exist"));
    };
    let folder = it.kind == "folder";
    let perms = p.get("permissions").and_then(|v| v.parse().ok()).unwrap_or(PERM_READ);
    let (mut write, upload_only) = link_kind(perms, folder);
    if p.flag("publicUpload") == Some(true) && folder {
        write = true;
    }
    let Ok(expires_at) = parse_date(&p.get("expireDate").unwrap_or_default()) else {
        return Ok(fail(v2, StatusCode::BAD_REQUEST, "Invalid date, date format must be YYYY-MM-DD"));
    };
    let settings = drive_api::LinkSettings {
        write,
        upload_only,
        expires_days: 0,
        expires_at,
        password: p.get("password").filter(|s| !s.is_empty()),
        hide_download: p.flag("hideDownload").unwrap_or(false),
        label: p.get("label").unwrap_or_default(),
        note: p.get("note").unwrap_or_default(),
    };
    match drive_api::make_item_link(c.app, c.user, it.id, &settings) {
        Ok(token) => told(c, v2, &it, &token),
        Err((s, m)) if s == StatusCode::BAD_REQUEST || s == StatusCode::INTERNAL_SERVER_ERROR => said(v2, (s, m)),
        Err((_, m)) => Ok(fail(v2, StatusCode::FORBIDDEN, &m)),
    }
}

/// The answer with a link that was made or changed.
fn told(c: &Ctx, v2: bool, it: &Item, token: &str) -> Answer {
    match c.app.store.item_links(it.id)?.into_iter().find(|l| l.token == token) {
        Some(l) => Ok(ocs_reply(v2, StatusCode::OK, "OK", share_json(c, it, &l, &way(c, it)?)?)),
        None => Ok(fail(v2, StatusCode::NOT_FOUND, "Wrong share ID, share does not exist")),
    }
}

/// `PUT shares/<id>`: change a link's permissions, password, expiry, label,
/// note or hidden download; every parameter left out stays.
fn update(c: &Ctx, v2: bool, id: &str, p: &Params) -> Answer {
    let Some((it, l)) = find(c, id)? else {
        return Ok(fail(v2, StatusCode::NOT_FOUND, "Wrong share ID, share does not exist"));
    };
    let mut change = serde_json::Map::new();
    change.insert("token".into(), json!(l.token));
    if let Some(perms) = p.get("permissions").and_then(|v| v.parse::<i64>().ok()) {
        let (write, upload_only) = link_kind(perms, it.kind == "folder");
        change.insert("write".into(), json!(write));
        change.insert("upload_only".into(), json!(upload_only));
    }
    if let Some(up) = p.flag("publicUpload") {
        change.insert("write".into(), json!(up));
        change.insert("upload_only".into(), json!(false));
    }
    if let Some(d) = p.get("expireDate") {
        match parse_date(&d) {
            Ok(t) => change.insert("expires_at".into(), json!(t.unwrap_or(0))),
            Err(()) => return Ok(fail(v2, StatusCode::BAD_REQUEST, "Invalid date, date format must be YYYY-MM-DD")),
        };
    }
    if let Some(pw) = p.get("password") {
        change.insert("password".into(), json!(pw));
    }
    if let Some(h) = p.flag("hideDownload") {
        change.insert("hide_download".into(), json!(h));
    }
    if let Some(v) = p.get("label") {
        change.insert("label".into(), json!(v));
    }
    if let Some(v) = p.get("note") {
        change.insert("note".into(), json!(v));
    }
    match drive_api::update_item_link(c.app, c.user, &Bytes::from(Value::Object(change).to_string())) {
        Ok(_) => told(c, v2, &it, &l.token),
        Err(e) => said(v2, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_map_to_link_kinds() {
        assert_eq!(link_kind(1, true), (false, false));
        assert_eq!(link_kind(15, true), (true, false));
        assert_eq!(link_kind(4, true), (false, true));
        assert_eq!(link_kind(3, false), (true, false));
        // A file can't be a file drop.
        assert_eq!(link_kind(4, false), (true, false));
    }

    #[test]
    fn dates_end_the_day() {
        assert_eq!(parse_date("").unwrap(), None);
        let t = parse_date("2030-01-02").unwrap().unwrap();
        assert_eq!(chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%d %H:%M").to_string(), "2030-01-02 23:59");
        assert_eq!(parse_date("2030-01-02 00:00:00").unwrap(), Some(t));
        assert!(parse_date("morgen").is_err());
    }

    #[test]
    fn links_open_on_the_files_host() {
        let (app, _) = crate::app::App::test();
        assert!(share_url(&app, "ab").ends_with("/files#s=ab"));
        let mut cfg = (*app.cfg).clone();
        cfg.http.apps.insert("files".into(), "drive.example.com".into());
        cfg.http.apps.insert("mail".into(), "mail.example.com".into());
        app.cfg.replace(cfg);
        assert_eq!(share_url(&app, "ab"), "https://drive.example.com/#s=ab");
    }
}
