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
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde_json::json;

use super::webdav::{collection, http_date, multistatus, options, parts, Answer, Ctx, List};
use super::{pct_encode_path, DAV_VERSIONS};
use crate::cloud::FileVersion;
use crate::webmail::drive_api;
use crate::xml::escape;

pub(super) fn handle(c: &Ctx, m: &str, rest: &str, headers: &HeaderMap) -> Answer {
    if m == "OPTIONS" {
        return Ok(options());
    }
    // rest = "<user>/versions/<fileid>[/<version>]" or "<user>/restore[/target]"
    let parts = parts(rest);
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let nothing = StatusCode::NOT_FOUND;
    let top = format!("{DAV_VERSIONS}{}/", pct_encode_path(&c.user.email));
    let (file, version) = match parts.get(1..).unwrap_or_default() {
        [] if m == "PROPFIND" => return Ok(multistatus(&collection(&top))),
        ["restore", ..] if m == "PROPFIND" => return Ok(multistatus(&collection(&format!("{top}restore/")))),
        ["versions", file] => (*file, None),
        ["versions", file, version, ..] => (*file, Some(*version)),
        _ => return Err(nothing.into()),
    };
    let it = c.open(file.parse().map_err(|_| nothing)?)?;
    if it.kind != "file" {
        return Err(nothing.into());
    }
    let base = format!("{top}versions/{}/", it.id);
    let version = match version {
        None => None,
        Some(v) => Some(c.app.store.file_version(v.parse().map_err(|_| nothing)?)?.filter(|v| v.item_id == it.id).ok_or(nothing)?),
    };
    match (m, version) {
        ("PROPFIND", None) => {
            let mut out = List::new();
            out.push(&collection(&base))?;
            if crate::caldav::depth(headers) > 0 {
                for v in c.app.store.item_versions(it.id)? {
                    out.push(&entry(c, &base, &v)?)?;
                }
            }
            Ok(out.send())
        }
        ("PROPFIND", Some(v)) => Ok(multistatus(&entry(c, &base, &v)?)),
        ("GET" | "HEAD", Some(v)) => Ok(drive_api::download_version(c.app, c.user, &format!("version={}", v.id))),
        ("MOVE", Some(v)) => {
            if !headers.get("Destination").and_then(|d| d.to_str().ok()).is_some_and(|d| d.contains("/restore")) {
                return Err(StatusCode::FORBIDDEN.into());
            }
            drive_api::restore_version(c.app, c.user, &Bytes::from(json!({ "item": it.id, "version": v.id }).to_string()))?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("DELETE" | "PROPPATCH", _) => Err(StatusCode::FORBIDDEN.into()),
        (_, None) => Err(nothing.into()),
        _ => Err(StatusCode::METHOD_NOT_ALLOWED.into()),
    }
}

fn entry(c: &Ctx, base: &str, v: &FileVersion) -> Answer<String> {
    let author = c.app.store.user(v.created_by)?.map(|u| u.email).unwrap_or_default();
    Ok(format!(
        "<d:response><d:href>{}{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{}</d:getcontentlength><d:getcontenttype>{}</d:getcontenttype><d:getlastmodified>{}</d:getlastmodified><d:getetag>\"v{}\"</d:getetag><nc:version-author>{}</nc:version-author><nc:has-preview>false</nc:has-preview></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        escape(base),
        v.id,
        v.size,
        escape(&v.content_type),
        http_date(v.created),
        v.id,
        escape(&author),
    ))
}
