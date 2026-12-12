//! Earlier versions of a file the way Nextcloud offers them over WebDAV, so
//! the apps' *Versions* view works.
//!
//! - `PROPFIND /remote.php/dav/versions/<user>/versions/<fileid>` lists the
//!   stored versions, newest first, each at `…/<fileid>/<version>`.
//! - `GET …/<fileid>/<version>` downloads one.
//! - `MOVE …/<fileid>/<version>` to `…/versions/<user>/restore/target`
//!   makes it the current contents (the replaced contents are kept as a
//!   version, as in the web app).
//!
//! Versions can't be deleted or labelled here.

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::{http_date, multistatus, pct_decode, pct_encode_path, xml_escape, DAV_VERSIONS, MULTISTATUS_OPEN};
use crate::app::Shared;
use crate::cloud::Item;
use crate::store::User;
use crate::webmail::drive_api;

/// The file a versions folder is for, if the account may open it.
fn file(app: &Shared, user: &User, id: &str) -> Option<Item> {
    let it = drive_api::can_open(app, user, id.parse().ok()?)?;
    (it.kind == "file").then_some(it)
}

pub(super) fn handle(app: &Shared, user: &User, method: &Method, rest: &str, headers: &HeaderMap) -> Response {
    // rest = "<user>/versions/<fileid>[/<version>]" or "<user>/restore[/target]"
    let parts: Vec<String> = rest.split('/').filter(|s| !s.is_empty()).map(pct_decode).collect();
    let nf = || StatusCode::NOT_FOUND.into_response();
    let m = method.as_str();
    if m == "OPTIONS" {
        return super::dav_options();
    }
    if parts.get(1).map(String::as_str) != Some("versions") {
        return match (m, parts.len()) {
            ("PROPFIND", 1) => multistatus(format!("{MULTISTATUS_OPEN}{}</d:multistatus>", collection(&format!("{DAV_VERSIONS}{}/", pct_encode_path(&user.email))))),
            ("PROPFIND", _) if parts.get(1).map(String::as_str) == Some("restore") => {
                multistatus(format!("{MULTISTATUS_OPEN}{}</d:multistatus>", collection(&format!("{DAV_VERSIONS}{}/restore/", pct_encode_path(&user.email)))))
            }
            _ => nf(),
        };
    }
    let Some(it) = parts.get(2).and_then(|id| file(app, user, id)) else { return nf() };
    let base = format!("{DAV_VERSIONS}{}/versions/{}/", pct_encode_path(&user.email), it.id);
    let version = match parts.get(3) {
        None => None,
        Some(v) => match v.parse::<i64>().ok().and_then(|v| app.store.file_version(v).ok().flatten()).filter(|v| v.item_id == it.id) {
            Some(v) => Some(v),
            None => return nf(),
        },
    };
    match (m, version) {
        ("PROPFIND", None) => {
            let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1");
            let mut body = String::from(MULTISTATUS_OPEN);
            body.push_str(&collection(&base));
            if depth != "0" {
                for v in app.store.item_versions(it.id).unwrap_or_default() {
                    body.push_str(&version_xml(app, &base, &v));
                }
            }
            body.push_str("</d:multistatus>");
            multistatus(body)
        }
        ("PROPFIND", Some(v)) => multistatus(format!("{MULTISTATUS_OPEN}{}</d:multistatus>", version_xml(app, &base, &v))),
        ("GET" | "HEAD", Some(v)) => drive_api::download_version(app, user, &format!("version={}", v.id)),
        ("MOVE", Some(v)) => {
            let restore = headers.get("Destination").and_then(|d| d.to_str().ok()).is_some_and(|d| d.contains("/restore"));
            if !restore {
                return StatusCode::FORBIDDEN.into_response();
            }
            match drive_api::restore_version(app, user, &Bytes::from(json!({ "item": it.id, "version": v.id }).to_string())) {
                Ok(_) => StatusCode::NO_CONTENT.into_response(),
                Err((code, msg)) => (code, msg).into_response(),
            }
        }
        ("DELETE" | "PROPPATCH", _) => StatusCode::FORBIDDEN.into_response(),
        (_, None) => nf(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn collection(href: &str) -> String {
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(href)
    )
}

fn version_xml(app: &Shared, base: &str, v: &crate::cloud::FileVersion) -> String {
    let author = app.store.user(v.created_by).ok().flatten().map(|u| u.email).unwrap_or_default();
    format!(
        "<d:response><d:href>{}{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{}</d:getcontentlength><d:getcontenttype>{}</d:getcontenttype><d:getlastmodified>{}</d:getlastmodified><d:getetag>\"v{}\"</d:getetag><nc:version-author>{}</nc:version-author><nc:has-preview>false</nc:has-preview></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(base),
        v.id,
        v.size,
        xml_escape(&v.content_type),
        http_date(v.created),
        v.id,
        xml_escape(&author),
    )
}
