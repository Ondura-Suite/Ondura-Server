//! The recycle bin the way Nextcloud offers it over WebDAV, so the apps'
//! *Deleted files* view works.
//!
//! - `PROPFIND /remote.php/dav/trashbin/<user>/trash` lists what was deleted
//!   in the personal drive and in the libraries the account may change.
//!   Entries are named `<name>.d<id>` and carry `nc:trashbin-filename`,
//!   `nc:trashbin-original-location` and `nc:trashbin-deletion-time`.
//! - `MOVE …/trash/<entry>` to `…/restore/<name>` restores an entry.
//! - `DELETE …/trash/<entry>` deletes it for good; `DELETE …/trash` empties
//!   everything listed.
//!
//! The same rules as in the web app apply (it does the work).

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::{dav_path_of, http_date, item_type, library_dirs, multistatus, pct_decode, pct_encode_path, xml_escape, DAV_TRASHBIN, MULTISTATUS_OPEN};
use crate::app::Shared;
use crate::cloud::Item;
use crate::db::OptionalExtension;
use crate::store::{Store, User};
use crate::webmail::drive_api;

impl Store {
    /// When an item was moved to the recycle bin.
    fn trashed_at(&self, id: i64) -> Option<i64> {
        self.db_read().query_row("SELECT trashed_at FROM drive_items WHERE id = ?1", [id], |r| r.get::<_, Option<i64>>(0)).optional().ok().flatten().flatten()
    }
}

/// The deleted items the account sees: of the personal drive, and of the
/// libraries it may change.
fn entries(app: &Shared, user: &User, personal: i64) -> Vec<Item> {
    let mut drives = vec![personal];
    drives.extend(library_dirs(app, user).into_iter().filter(|(_, _, w)| *w).map(|(_, d, _)| d));
    drives
        .into_iter()
        .flat_map(|d| app.store.trashed_items(d).unwrap_or_default())
        .filter(|it| drive_api::visible(app, user, it))
        .collect()
}

fn entry_name(it: &Item) -> String {
    format!("{}.d{}", it.name, it.id)
}

/// The item an entry name stands for, if it is one the account sees.
fn find(app: &Shared, user: &User, personal: i64, name: &str) -> Option<Item> {
    let id: i64 = name.rsplit_once(".d")?.1.parse().ok()?;
    entries(app, user, personal).into_iter().find(|it| it.id == id)
}

fn api_response(r: crate::webmail::ApiResult, ok: StatusCode) -> Response {
    match r {
        Ok(_) => (ok, "").into_response(),
        Err((code, msg)) => (code, msg).into_response(),
    }
}

pub(super) fn handle(app: &Shared, user: &User, personal: i64, method: &Method, rest: &str, headers: &HeaderMap) -> Response {
    // rest = "<user>[/trash[/<entry>…]]" or "<user>/restore[/<name>]"
    let parts: Vec<String> = rest.split('/').filter(|s| !s.is_empty()).map(pct_decode).collect();
    let section = parts.get(1).map(String::as_str);
    let entry = parts.get(2).map(String::as_str);
    match (method.as_str(), section, entry) {
        ("OPTIONS", _, _) => super::dav_options(),
        ("PROPFIND", None, _) => {
            let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1");
            let mut body = String::from(MULTISTATUS_OPEN);
            body.push_str(&collection(&href(user, "")));
            if depth != "0" {
                body.push_str(&collection(&href(user, "trash")));
                body.push_str(&collection(&href(user, "restore")));
            }
            body.push_str("</d:multistatus>");
            multistatus(body)
        }
        ("PROPFIND", Some("restore"), None) => multistatus(format!("{MULTISTATUS_OPEN}{}</d:multistatus>", collection(&href(user, "restore")))),
        ("PROPFIND", Some("trash"), None) => {
            let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1");
            let mut body = String::from(MULTISTATUS_OPEN);
            body.push_str(&collection(&href(user, "trash")));
            if depth != "0" {
                for it in entries(app, user, personal) {
                    body.push_str(&entry_xml(app, user, &it));
                }
            }
            body.push_str("</d:multistatus>");
            multistatus(body)
        }
        ("PROPFIND", Some("trash"), Some(name)) => match find(app, user, personal, name) {
            // The contents of a deleted folder aren't listed: it is restored
            // or deleted as a whole.
            Some(it) if parts.len() == 3 => multistatus(format!("{MULTISTATUS_OPEN}{}</d:multistatus>", entry_xml(app, user, &it))),
            _ => StatusCode::NOT_FOUND.into_response(),
        },
        ("MOVE", Some("trash"), Some(name)) if parts.len() == 3 => {
            let restore = headers.get("Destination").and_then(|v| v.to_str().ok()).is_some_and(|d| d.contains("/restore/") || d.trim_end_matches('/').ends_with("/restore"));
            if !restore {
                return StatusCode::FORBIDDEN.into_response();
            }
            let Some(it) = find(app, user, personal, name) else { return StatusCode::NOT_FOUND.into_response() };
            api_response(drive_api::restore_item(app, user, &Bytes::from(json!({ "item": it.id }).to_string())), StatusCode::CREATED)
        }
        ("DELETE", Some("trash"), Some(name)) if parts.len() == 3 => {
            let Some(it) = find(app, user, personal, name) else { return StatusCode::NOT_FOUND.into_response() };
            api_response(drive_api::trash_delete(app, user, &Bytes::from(json!({ "item": it.id }).to_string())), StatusCode::NO_CONTENT)
        }
        ("DELETE", Some("trash"), None) => {
            for it in entries(app, user, personal) {
                let _ = drive_api::trash_delete(app, user, &Bytes::from(json!({ "item": it.id }).to_string()));
            }
            StatusCode::NO_CONTENT.into_response()
        }
        ("PROPFIND", _, _) | ("GET" | "HEAD", _, _) => StatusCode::NOT_FOUND.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn href(user: &User, rel: &str) -> String {
    let mut h = format!("{DAV_TRASHBIN}{}/", pct_encode_path(&user.email));
    if !rel.is_empty() {
        h.push_str(&pct_encode_path(rel));
        h.push('/');
    }
    h
}

fn collection(href: &str) -> String {
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(href)
    )
}

fn entry_xml(app: &Shared, user: &User, it: &Item) -> String {
    let folder = it.kind == "folder";
    let mut h = format!("{DAV_TRASHBIN}{}/trash/{}", pct_encode_path(&user.email), pct_encode_path(&entry_name(it)));
    if folder {
        h.push('/');
    }
    let deleted = app.store.trashed_at(it.id).unwrap_or(it.updated);
    let location = dav_path_of(app, user, it).unwrap_or_else(|| it.name.clone());
    let mut props = String::new();
    if folder {
        props.push_str("<d:resourcetype><d:collection/></d:resourcetype>");
        props.push_str(&format!("<oc:size>{}</oc:size>", app.store.subtree_file_size(it.id).unwrap_or(0)));
    } else {
        props.push_str("<d:resourcetype/>");
        props.push_str(&format!("<d:getcontentlength>{}</d:getcontentlength><oc:size>{}</oc:size>", it.size, it.size));
        props.push_str(&format!("<d:getcontenttype>{}</d:getcontenttype>", xml_escape(&item_type(it))));
    }
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop>{props}<d:getlastmodified>{}</d:getlastmodified><d:getetag>\"trash-{}-{deleted}\"</d:getetag><oc:id>{}</oc:id><oc:fileid>{}</oc:fileid><d:displayname>{}</d:displayname><nc:trashbin-filename>{}</nc:trashbin-filename><nc:trashbin-original-location>{}</nc:trashbin-original-location><nc:trashbin-deletion-time>{deleted}</nc:trashbin-deletion-time><nc:has-preview>false</nc:has-preview><oc:permissions>RGD</oc:permissions></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(&h),
        http_date(it.updated),
        it.id,
        it.id,
        it.id,
        xml_escape(&it.name),
        xml_escape(&it.name),
        xml_escape(&location),
    )
}
