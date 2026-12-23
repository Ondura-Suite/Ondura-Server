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

use std::collections::HashSet;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;

use super::webdav::{collection, http_date, item_type, multistatus, options, parts, Answer, Ctx, List};
use super::{pct_encode_path, DAV_TRASHBIN};
use crate::drive_view::Binned;
use crate::webmail::drive_api;
use crate::xml::escape;

/// How much of a recycle bin is listed, the newest first. Nothing on a device
/// goes by this list, it is only looked at.
const MOST_LISTED: i64 = 10_000;

/// The drives whose recycle bins the account sees: its own, and those of the
/// libraries where it may change something.
fn drives(c: &Ctx) -> Answer<Vec<i64>> {
    let mut seen = HashSet::from([c.personal]);
    let mut drives = vec![c.personal];
    drives.extend(c.dirs()?.iter().filter(|d| d.role.can_write() && seen.insert(d.drive)).map(|d| d.drive));
    Ok(drives)
}

/// The item an entry name stands for.
fn find(c: &Ctx, name: &str) -> Answer<Binned> {
    let (store, nothing) = (&c.app.store, StatusCode::NOT_FOUND);
    let id: i64 = name.rsplit_once(".d").and_then(|(_, id)| id.parse().ok()).ok_or(nothing)?;
    let item = store.drive_item(id)?.ok_or(nothing)?;
    let since = store.trashed_at(id)?.ok_or(nothing)?;
    let role = drive_api::role_at(c.app, c.user, item.drive_id, Some(id))?;
    if !role.can_write() {
        return Err(nothing.into());
    }
    let way = store.ways(&[id])?.remove(&id).unwrap_or_default();
    Ok(Binned { item, role, way, since })
}

pub(super) fn handle(c: &Ctx, m: &str, rest: &str, headers: &HeaderMap) -> Answer {
    // rest = "<user>[/trash[/<entry>…]]" or "<user>/restore[/<name>]"
    let parts = parts(rest);
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let deep = crate::caldav::depth(headers) > 0;
    match (m, parts.get(1..).unwrap_or_default()) {
        ("OPTIONS", _) => Ok(options()),
        ("PROPFIND", []) => {
            let inside = if deep { collection(&href(c, "trash")) + &collection(&href(c, "restore")) } else { String::new() };
            Ok(multistatus(&(collection(&href(c, "")) + &inside)))
        }
        ("PROPFIND", ["restore"]) => Ok(multistatus(&collection(&href(c, "restore")))),
        ("PROPFIND", ["trash"]) => {
            let mut out = List::new();
            out.push(&collection(&href(c, "trash")))?;
            if deep {
                let mut left = MOST_LISTED;
                for drive in drives(c)? {
                    left -= list(c, drive, left, &mut out)?;
                }
            }
            Ok(out.send())
        }
        // The contents of a deleted folder aren't listed: it is restored
        // or deleted as a whole.
        ("PROPFIND", ["trash", name]) => {
            let b = find(c, name)?;
            let size = c.app.store.subtree_file_size(b.item.id)?;
            Ok(multistatus(&entry(c, &b, size)?))
        }
        ("MOVE", ["trash", name]) => {
            let restore = headers.get("Destination").and_then(|v| v.to_str().ok()).is_some_and(|d| d.contains("/restore/") || d.trim_end_matches('/').ends_with("/restore"));
            if !restore {
                return Err(StatusCode::FORBIDDEN.into());
            }
            drive_api::bring_back(c.app, c.user, find(c, name)?.item.id)?;
            Ok(StatusCode::CREATED.into_response())
        }
        ("DELETE", ["trash", name]) => {
            drive_api::delete_for_good(c.app, c.user, find(c, name)?.item.id)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("DELETE", ["trash"]) => {
            for drive in drives(c)? {
                drive_api::empty_bin(c.app, c.user, drive)?;
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("PROPFIND" | "GET" | "HEAD", _) => Err(StatusCode::NOT_FOUND.into()),
        _ => Err(StatusCode::METHOD_NOT_ALLOWED.into()),
    }
}

/// Lists at most `most` of what is in the recycle bin of a drive. Returns how
/// many there were.
fn list(c: &Ctx, drive: i64, most: i64, out: &mut List) -> Answer<i64> {
    if most <= 0 {
        return Ok(0);
    }
    let bin = c.app.store.bin(c.user.id, drive, most)?;
    let shown: Vec<&Binned> = bin.items.iter().filter(|b| b.role.can_write()).collect();
    let folders: Vec<i64> = shown.iter().filter(|b| b.item.kind == "folder").map(|b| b.item.id).collect();
    let sizes = c.app.store.sizes_below(&folders)?;
    for b in &shown {
        let size = sizes.get(&b.item.id).copied().unwrap_or(if b.item.kind == "folder" { 0 } else { b.item.size });
        out.push(&entry(c, b, size)?)?;
    }
    Ok(shown.len() as i64)
}

fn href(c: &Ctx, rel: &str) -> String {
    let mut h = format!("{DAV_TRASHBIN}{}/", pct_encode_path(&c.user.email));
    if !rel.is_empty() {
        h.push_str(rel);
        h.push('/');
    }
    h
}

/// One entry; `size` is what it takes with everything in it.
fn entry(c: &Ctx, b: &Binned, size: i64) -> Answer<String> {
    let (it, deleted) = (&b.item, b.since);
    let folder = it.kind == "folder";
    let mut h = format!("{DAV_TRASHBIN}{}/trash/{}", pct_encode_path(&c.user.email), pct_encode_path(&format!("{}.d{}", it.name, it.id)));
    if folder {
        h.push('/');
    }
    let location = c.path_to(it.drive_id, &b.way)?.unwrap_or_else(|| it.name.clone());
    let kind = if folder {
        "<d:resourcetype><d:collection/></d:resourcetype>".to_string()
    } else {
        format!("<d:resourcetype/><d:getcontentlength>{size}</d:getcontentlength><d:getcontenttype>{}</d:getcontenttype>", escape(&item_type(it)))
    };
    Ok(format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop>{kind}<oc:size>{size}</oc:size><d:getlastmodified>{}</d:getlastmodified><d:getetag>\"trash-{}-{deleted}\"</d:getetag><oc:id>{}</oc:id><oc:fileid>{}</oc:fileid><d:displayname>{}</d:displayname><nc:trashbin-filename>{}</nc:trashbin-filename><nc:trashbin-original-location>{}</nc:trashbin-original-location><nc:trashbin-deletion-time>{deleted}</nc:trashbin-deletion-time><nc:has-preview>false</nc:has-preview><oc:permissions>RGD</oc:permissions></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        escape(&h),
        http_date(it.updated),
        it.id,
        it.id,
        it.id,
        escape(&it.name),
        escape(&it.name),
        escape(&location),
    ))
}
