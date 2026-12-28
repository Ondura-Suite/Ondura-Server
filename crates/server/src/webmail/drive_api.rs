//! Cloud storage API under `/mail/api/cloud`: personal drives and shared
//! libraries holding folders, uploaded files and collaborative documents.
//!
//! JSON endpoints are dispatched from `route`; binary upload and download are
//! handled in `handle` before the JSON router. The whole surface is gated
//! behind `[cloud] enabled`.

use std::path::PathBuf;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{json, Value};

use super::mail_api::{decode, query_param};
use super::{bad, internal, not_found, parse, ApiResult};
use crate::app::Shared;
use crate::cloud::{Author, Contents, Item, Role};
use crate::drive_view::Reader;
use crate::filestore::New;
use crate::store::User;

/// The most items [`tree`] tells of a drive.
const MOST_IN_TREE: i64 = 200_000;

/// Largest file accepted in a single upload (held in memory for now).
const MAX_UPLOAD: usize = 100 * 1024 * 1024;

fn forbidden() -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, "You don't have access to this.".into())
}

/// Whether storing `new` bytes (replacing `old`) would push the user's personal
/// drive past their quota. Only personal drives are metered; a quota of 0 means
/// unlimited.
pub(crate) fn over_quota(app: &Shared, user: &User, drive_id: i64, old: i64, new: i64) -> bool {
    if user.quota <= 0 {
        return false;
    }
    app.store.ensure_personal_drive(user.id).ok() == Some(drive_id) && guest_over_quota(app, drive_id, old, new)
}

/// The directory that holds a drive's file contents on disk.
pub(crate) fn drive_dir(app: &Shared, drive_id: i64) -> PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir).join(drive_id.to_string())
}

pub(crate) fn file_path(app: &Shared, drive_id: i64, item_id: i64) -> PathBuf {
    drive_dir(app, drive_id).join(item_id.to_string())
}

/// Where a file's previous versions are stored, one file per version id.
fn versions_dir(app: &Shared, drive_id: i64, item_id: i64) -> PathBuf {
    drive_dir(app, drive_id).join(format!("{item_id}.versions"))
}

/// How many previous versions of a file are kept.
const KEEP_VERSIONS: i64 = 50;

/// Remove a deleted file's contents and its version history from disk.
pub(crate) fn purge_item_disk(app: &Shared, drive_id: i64, item_id: i64) {
    let _ = std::fs::remove_file(file_path(app, drive_id, item_id));
    let _ = std::fs::remove_dir_all(versions_dir(app, drive_id, item_id));
    crate::thumbs::forget(app, item_id);
}

/// Remove from disk what a retention run took out of Files.
pub(crate) fn purge_retained(app: &Shared, r: &crate::retention::FilesRemoved) {
    for (drive, item) in &r.files {
        purge_item_disk(app, *drive, *item);
    }
    for (drive, item, version) in &r.versions {
        let _ = std::fs::remove_file(versions_dir(app, *drive, *item).join(version.to_string()));
    }
}

/// Move a file's contents and its version history to another drive's directory
/// after the item itself was moved there.
pub(crate) fn move_item_disk(app: &Shared, from_drive: i64, to_drive: i64, item_id: i64) {
    let _turn = crate::filestore::turn(item_id);
    let _ = std::fs::create_dir_all(drive_dir(app, to_drive));
    if file_path(app, to_drive, item_id).exists() {
        // Written anew since it is there: what came from the old place is
        // older.
        let _ = std::fs::remove_file(file_path(app, from_drive, item_id));
    }
    for (from, to) in [
        (file_path(app, from_drive, item_id), file_path(app, to_drive, item_id)),
        (versions_dir(app, from_drive, item_id), versions_dir(app, to_drive, item_id)),
    ] {
        if from.exists() && std::fs::rename(&from, &to).is_err() {
            // Different filesystems: fall back to copy and remove.
            if from.is_dir() {
                let _ = std::fs::create_dir_all(&to);
                if let Ok(entries) = std::fs::read_dir(&from) {
                    for e in entries.flatten() {
                        let _ = std::fs::copy(e.path(), to.join(e.file_name()));
                    }
                }
                let _ = std::fs::remove_dir_all(&from);
            } else if std::fs::copy(&from, &to).is_ok() {
                let _ = std::fs::remove_file(&from);
            }
        }
    }
}

/// Snapshot a file's current contents as a new version before it is overwritten
/// or restored over. Best-effort: a snapshot failure never blocks the write.
fn snapshot_version(app: &Shared, drive_id: i64, item_id: i64, by: i64) {
    let Ok(Some(vid)) = app.store.snapshot_file_version(item_id, by) else { return };
    let dir = versions_dir(app, drive_id, item_id);
    let same = || New::like(&drive_dir(app, drive_id), &file_path(app, drive_id, item_id));
    if std::fs::create_dir_all(&dir).and_then(|()| same()?.put(&dir.join(vid.to_string()))).is_err() {
        let _ = app.store.delete_file_version(vid);
        return;
    }
    if let Ok(gone) = app.store.prune_file_versions(item_id, KEEP_VERSIONS) {
        for g in gone {
            let _ = std::fs::remove_file(dir.join(g.to_string()));
        }
    }
    // Versions don't count against the storage of a person, but fifty times
    // a file that fills it are more than was meant to be given.
    if let Ok(Some(quota)) = app.store.drive_quota(drive_id)
        && quota > 0
    {
        for (item, version) in app.store.trim_drive_versions(drive_id, quota).unwrap_or_default() {
            let _ = std::fs::remove_file(versions_dir(app, drive_id, item).join(version.to_string()));
        }
    }
}

/// Contents to be stored in a drive, and what is known about them.
pub(crate) struct Upload<'a> {
    pub new: New,
    pub content_type: &'a str,
    pub by: Author,
    /// The time the file has where it comes from.
    pub time: Option<i64>,
}

impl<'a> Upload<'a> {
    pub fn of(app: &Shared, drive_id: i64, data: &[u8], content_type: &'a str, by: impl Into<Author>) -> Result<Upload<'a>, (StatusCode, String)> {
        let new = New::of(&drive_dir(app, drive_id), data).map_err(|e| not_stored(e.into()))?;
        Ok(Upload { new, content_type, by: by.into(), time: None })
    }

    fn about(&self) -> Contents<'a> {
        Contents { size: self.new.size(), content_type: self.content_type, by: self.by, time: self.time }
    }
}

/// The contents of a stored file. Contents that can't be read are an error,
/// never an empty file: that would be shown, and saved over what is there.
pub(crate) fn contents(app: &Shared, it: &Item) -> Result<Vec<u8>, (StatusCode, String)> {
    std::fs::read(file_path(app, it.drive_id, it.id)).map_err(|e| {
        tracing::error!("the contents of the file {} in the drive {} can't be read: {e}", it.id, it.drive_id);
        (StatusCode::INTERNAL_SERVER_ERROR, "The contents of this file can't be read right now.".into())
    })
}

/// Why a file wasn't stored.
pub(crate) fn not_stored(e: anyhow::Error) -> (StatusCode, String) {
    if super::for_people(&e).is_some() || crate::filestore::is_full(&e) {
        return super::internal(e);
    }
    tracing::warn!("a file wasn't stored: {e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "The file could not be stored.".into())
}

/// A file as it was just stored.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stored {
    pub id: i64,
    /// Its mark with these contents (see [`Item::mark`]).
    pub mark: i64,
    /// Whether it wasn't there before.
    pub new: bool,
}

/// `412` for a file that isn't the one new contents were meant for any more.
pub(crate) fn if_same(same: bool) -> Result<(), (StatusCode, String)> {
    same.then_some(()).ok_or_else(|| (StatusCode::PRECONDITION_FAILED, "The file was changed by someone else in the meantime.".into()))
}

/// Stores new contents over those of a file. The old ones become a version
/// where `keep` says so. `still` looks at the file once nobody else can change
/// it, and says whether the new contents may take the place.
pub(crate) fn store_over(app: &Shared, item: i64, mut up: Upload, keep: bool, still: impl FnOnce(&Item) -> Result<(), (StatusCode, String)>) -> Result<Stored, (StatusCode, String)> {
    let _turn = crate::filestore::turn(item);
    // Looked at again: it may be somewhere else by now, or gone.
    let it = app.store.drive_item(item).map_err(internal)?.filter(|it| it.kind == "file").ok_or_else(not_found)?;
    still(&it)?;
    let place = file_path(app, it.drive_id, it.id);
    if keep {
        snapshot_version(app, it.drive_id, it.id, up.by.account());
    }
    let old = New::like(&drive_dir(app, it.drive_id), &place).ok();
    let about = up.about();
    let mut there = false;
    let stored = app.store.set_contents(it.id, &about, || {
        up.new.put(&place)?;
        there = true;
        Ok(())
    });
    match stored {
        Ok(mark) => Ok(Stored { id: it.id, mark, new: false }),
        Err(e) => {
            // The contents stay with what is known about them.
            if let Some(mut old) = old.filter(|_| there) {
                let _ = old.put(&place);
            }
            Err(not_stored(e))
        }
    }
}

/// Stores contents as a new file. `Err` gives them back when something in
/// the folder has that name by now.
pub(crate) fn store_as<'a>(app: &Shared, drive_id: i64, parent: Option<i64>, name: &str, mut up: Upload<'a>) -> Result<Result<Stored, Upload<'a>>, (StatusCode, String)> {
    let name = crate::cloud::sanitize_name(name).map_err(internal)?;
    let dir = drive_dir(app, drive_id);
    let mut place = None;
    let about = up.about();
    let stored = app.store.add_drive_file(drive_id, parent, &name, &about, |id| {
        let to = place.insert(dir.join(id.to_string()));
        Ok(up.new.put(to)?)
    });
    match stored {
        Ok(Some((id, mark))) => Ok(Ok(Stored { id, mark, new: true })),
        Ok(None) => Ok(Err(up)),
        Err(e) => {
            if let Some(place) = place {
                let _ = std::fs::remove_file(place);
            }
            Err(not_stored(e))
        }
    }
}

/// Stores contents under a name in a folder, over the file that has it or as a
/// new one. `may` says whether that is allowed for the item that has the name.
pub(crate) fn store_under(app: &Shared, drive_id: i64, parent: Option<i64>, name: &str, mut up: Upload, may: impl Fn(Option<&Item>) -> Result<(), (StatusCode, String)>) -> Result<Stored, (StatusCode, String)> {
    let name = crate::cloud::sanitize_name(name).map_err(internal)?;
    // Someone else can store the same file in between, or delete it.
    for _ in 0..5 {
        let there = app.store.child_by_name(drive_id, parent, &name).map_err(internal)?;
        may(there.as_ref())?;
        match there {
            Some(it) if it.kind == "file" => return store_over(app, it.id, up, true, |now| may(Some(now))),
            Some(_) => return Err((StatusCode::METHOD_NOT_ALLOWED, "There is something else with this name.".into())),
            None => match store_as(app, drive_id, parent, &name, up)? {
                Ok(stored) => return Ok(stored),
                Err(back) => up = back,
            },
        }
    }
    Err((StatusCode::CONFLICT, "The file is being changed by someone else. Please try again.".into()))
}

/// The caller's role in a drive, or 404 if they can't see it.
fn role(app: &Shared, user: &User, drive_id: i64) -> Result<Role, (StatusCode, String)> {
    app.store.role_in_drive(user.id, drive_id).map_err(internal)?.ok_or_else(not_found)
}

/// The caller's effective role on an item of a drive (or on the drive root when
/// `item` is `None`), taking restricted folders into account; 404 if they can't
/// see it (also when it is a file that waits for approval) or the item isn't a
/// live item of that drive.
pub(crate) fn role_at(app: &Shared, user: &User, drive_id: i64, item: Option<i64>) -> Result<Role, (StatusCode, String)> {
    let it = match item {
        Some(id) => Some(app.store.drive_item(id).map_err(internal)?.filter(|it| it.drive_id == drive_id).ok_or_else(not_found)?),
        None => None,
    };
    let role = app.store.item_role(user.id, drive_id, item).map_err(internal)?.ok_or_else(not_found)?;
    // A file that waits for approval is there for those who may change it.
    if let Some(it) = it
        && app.store.hidden_until_approved(&it, role).map_err(internal)?
    {
        return Err(not_found());
    }
    Ok(role)
}

/// Whether the caller can see an item at all: they have access, and it isn't
/// a file waiting for approval that their read-only access doesn't show.
pub(crate) fn visible(app: &Shared, user: &User, it: &crate::cloud::Item) -> bool {
    match app.store.item_role(user.id, it.drive_id, Some(it.id)).ok().flatten() {
        Some(r) => !app.store.hidden_until_approved(it, r).unwrap_or(true),
        None => false,
    }
}

/// After files came into a drive or were changed there (`by` is `None` for a
/// guest): in a library where they wait for approval now, the owners hear of
/// it. Of many at once the first ones are enough: they are all in the library.
pub(crate) fn ask_for_approval(app: &Shared, drive_id: i64, files: &[i64], by: Option<&User>) {
    let waits = app.store.status_of_new(drive_id, by.map_or(Author::Guest(0), |u| Author::Account(u.id)));
    if !matches!(waits, Ok(Some("pending"))) {
        return;
    }
    let actor = by.map(crate::activity::display_name).unwrap_or_else(|| "Guest".into());
    for it in files.iter().take(20).filter_map(|f| app.store.drive_item(*f).ok().flatten()) {
        let link = format!("/sharepoint/{}{}", it.drive_id, it.parent_id.map(|p| format!("/{p}")).unwrap_or_default());
        for m in app.store.drive_members(it.drive_id).unwrap_or_default().into_iter().filter(|m| m.role == "owner") {
            let _ = app.store.add_activity(m.user_id, (by.map(|u| u.id).unwrap_or(0), &actor), "approval_requested", &it.name, "", &link);
        }
    }
}

/// Refuse a change to an item (or anything below it) that someone else has
/// checked out.
pub(crate) fn ensure_unlocked(app: &Shared, user: &User, item: i64) -> Result<(), (StatusCode, String)> {
    if app.store.locked_for(item, Some(user.id)).map_err(internal)? {
        return Err((StatusCode::LOCKED, "Checked out by someone else.".into()));
    }
    Ok(())
}

/// Refuses what would take a folder with everything in it away (deleting it,
/// moving it to another drive) when something in it is closed to the caller.
pub(crate) fn ensure_nothing_closed(app: &Shared, user: &User, it: &crate::cloud::Item) -> Result<(), (StatusCode, String)> {
    if it.kind == "folder" && app.store.holds_closed_folder(user.id, it.drive_id, it.id).map_err(internal)? {
        return Err((StatusCode::FORBIDDEN, "There is a folder in it that you can't open or change. Ask an owner of the library to do this.".into()));
    }
    Ok(())
}

pub(super) fn item_json(it: &crate::cloud::Item) -> Value {
    json!({
        "id": it.id,
        "drive": it.drive_id,
        "parent": it.parent_id,
        "kind": it.kind,
        "name": it.name,
        "size": it.size,
        "contentType": it.content_type,
        "doc": it.doc_id,
        "updated": it.updated,
        "contents": it.contents,
    })
}

// -------------------------------------------------------------------- drives

pub fn drives(app: &Shared, user: &User) -> ApiResult {
    let drives = app.store.list_drives(user.id).map_err(internal)?;
    Ok(json!({
        "drives": drives.iter().map(|d| json!({
            "id": d.id, "kind": d.kind, "name": d.name, "role": d.role,
        })).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

pub fn create_library(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NameBody = parse(body)?;
    let id = app.store.create_library(user.id, &b.name).map_err(internal)?;
    Ok(json!({ "id": id }))
}

#[derive(Deserialize)]
struct RenameDrive {
    drive: i64,
    name: String,
}

pub fn rename_drive(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: RenameDrive = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    app.store.rename_drive(b.drive, &b.name).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct DriveRef {
    drive: i64,
}

pub fn delete_library(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: DriveRef = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    let files = app.store.delete_library(b.drive).map_err(internal)?;
    for id in files {
        let _ = std::fs::remove_file(file_path(app, b.drive, id));
    }
    let _ = std::fs::remove_dir_all(drive_dir(app, b.drive));
    Ok(json!({ "ok": true }))
}

// --------------------------------------------------------------------- items

/// GET /cloud/tree?drive= — every item of a drive the caller can see, in
/// one answer (sync clients compare it with their copy instead of listing
/// folder by folder). Each item has its `parent`; trashed ones are left out.
/// `mark`: the highest mark of them, for deleting only what is as it was here.
/// Whoever may delete a folder sees all of it ([`ensure_nothing_closed`]).
pub fn tree(app: &Shared, user: &User, query: &str) -> Response {
    match tree_text(app, user, query) {
        Ok(text) => ([(header::CONTENT_TYPE, "application/json")], text).into_response(),
        Err(e) => super::json_response(Err(e)),
    }
}

/// The answer of [`tree`]. Written as text at once: as values, a large drive
/// takes many times the memory.
fn tree_text(app: &Shared, user: &User, query: &str) -> Result<Vec<u8>, (StatusCode, String)> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Line<'a> {
        id: i64,
        drive: i64,
        parent: Option<i64>,
        kind: &'a str,
        name: &'a str,
        size: i64,
        content_type: &'a str,
        doc: Option<i64>,
        updated: i64,
        contents: i64,
    }
    let drive_id: i64 = query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    let role = role_at(app, user, drive_id, None)?;
    // Read before the items: a change while they are read gives a newer
    // number, so a client that keeps the tree for this number asks again.
    let seq = crate::drive_changes::wait_now(drive_id);
    if app.store.drive_count(drive_id).map_err(internal)? > MOST_IN_TREE {
        return Err(bad("too many items"));
    }
    let make = || {
        let view = app.store.view(user.id, drive_id, None, role)?;
        let mut out = br#"{"items":["#.to_vec();
        for (i, seen) in view.list.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            let it = &seen.item;
            let line = Line { id: it.id, drive: it.drive_id, parent: it.parent_id, kind: &it.kind, name: &it.name, size: it.size, content_type: &it.content_type, doc: it.doc_id, updated: it.updated, contents: it.contents };
            serde_json::to_writer(&mut out, &line)?;
        }
        let mark = view.list.iter().map(|s| s.item.mark).max().unwrap_or(0);
        out.extend_from_slice(format!("],\"seq\":{seq},\"mark\":{mark}}}").as_bytes());
        anyhow::Ok(out)
    };
    make().map_err(internal)
}

/// GET /cloud/wait?drives=1,2&known=1:<n>,2:<n> — waits (at most 50 s) until
/// something changes in one of the drives, then returns their change
/// numbers: `{ "seq": { "1": n, "2": n } }`. Sync clients call it in a loop.
pub async fn wait(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drives: Vec<i64> = query_param(query, "drives").map(decode).unwrap_or_default().split(',').filter_map(|d| d.trim().parse().ok()).take(100).collect();
    if drives.is_empty() {
        return Err(bad("drives required"));
    }
    for d in &drives {
        role_at(app, user, *d, None)?;
    }
    let known: std::collections::HashMap<i64, u64> = query_param(query, "known")
        .map(decode)
        .unwrap_or_default()
        .split(',')
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(d, n)| Some((d.trim().parse().ok()?, n.trim().parse().ok()?)))
        .collect();
    let now = crate::drive_changes::wait(&drives, &known, std::time::Duration::from_secs(50)).await;
    let seq: serde_json::Map<String, Value> = now.into_iter().map(|(d, n)| (d.to_string(), json!(n))).collect();
    Ok(json!({ "seq": seq }))
}

pub fn items(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drive_id: i64 = query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    let parent: Option<i64> = query_param(query, "parent").and_then(|v| v.parse().ok());
    let r = role_at(app, user, drive_id, parent)?;
    let drive_role = app.store.role_in_drive(user.id, drive_id).map_err(internal)?;
    // Restricted subfolders the caller has no access to are left out.
    let inside = app.store.seen_in(user.id, drive_id, parent, r).map_err(internal)?;
    let items: Vec<&Item> = inside.items.iter().map(|(it, _)| it).collect();
    let restricted = app.store.restricted_folders(drive_id).map_err(internal)?;
    // The breadcrumb starts at the first folder the caller can see, so someone
    // given access to one folder doesn't see the names above it.
    let path: Vec<(i64, String)> = match parent {
        Some(p) => {
            let full = app.store.drive_item_path(p).map_err(internal)?;
            if drive_role.is_some() {
                full
            } else {
                let first = full.iter().position(|(id, _)| app.store.item_role(user.id, drive_id, Some(*id)).ok().flatten().is_some()).unwrap_or(full.len());
                full[first..].to_vec()
            }
        }
        None => Vec::new(),
    };
    use std::collections::{HashMap, HashSet};
    let checkouts: HashMap<i64, _> = app.store.checkouts_in_folder(drive_id, parent).map_err(internal)?.into_iter().collect();
    let mut fields: HashMap<i64, serde_json::Map<String, Value>> = HashMap::new();
    for (item, column, value) in app.store.fields_in_folder(drive_id, parent).map_err(internal)? {
        fields.entry(item).or_default().insert(column.to_string(), json!(value));
    }
    let columns = app.store.drive_columns(drive_id).map_err(internal)?;
    let approvals: HashMap<i64, _> = app.store.approvals_in_folder(drive_id, parent).map_err(internal)?.into_iter().collect();
    let favs: HashSet<i64> = app.store.favorite_ids(user.id).map_err(internal)?.into_iter().collect();
    let require_approval = app.store.requires_approval(drive_id).map_err(internal)?;
    let labels = app.store.item_labels(&items.iter().map(|it| it.id).collect::<Vec<_>>()).map_err(internal)?;
    let linked = app.store.linked_items(drive_id).map_err(internal)?;
    let profile = if parent.is_none() { app.store.profile_folders(drive_id).map_err(internal)? } else { Default::default() };
    Ok(json!({
        "requireApproval": require_approval,
        "drive": drive_id,
        "role": r.as_str(),
        "canWrite": r.can_write(),
        "canManage": r.can_admin(),
        "member": drive_role.is_some(),
        "libraryOwner": drive_role.is_some_and(|d| d.can_admin()),
        "parent": parent,
        "path": path.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
        "columns": columns,
        "items": items.iter().map(|it| {
            let mut v = item_json(it);
            if it.kind == "folder" {
                v["restricted"] = json!(restricted.contains(&it.id));
            }
            if let Some(c) = checkouts.get(&it.id) {
                v["checkedOut"] = json!({ "id": c.user_id, "name": c.name, "email": c.email, "since": c.since, "mine": c.user_id == user.id });
            }
            if favs.contains(&it.id) {
                v["favorite"] = json!(true);
            }
            if linked.contains(&it.id) {
                v["shared"] = json!(true);
            }
            if let Some((kind, devices)) = profile.get(&it.id) {
                v["profile"] = json!({ "kind": kind, "devices": devices.iter().map(|(d, at)| json!({ "name": d, "at": at })).collect::<Vec<_>>() });
            }
            if let Some(l) = labels.get(&it.id) {
                v["label"] = json!(l);
            }
            if require_approval && let Some(a) = approvals.get(&it.id) {
                v["approval"] = json!({ "status": a.status, "note": a.note, "by": a.submitted_by, "at": a.submitted_at, "mine": a.submitted_by == user.id });
            }
            if let Some(f) = fields.remove(&it.id) {
                v["fields"] = Value::Object(f);
            }
            v
        }).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct NewFolder {
    drive: i64,
    parent: Option<i64>,
    name: String,
    /// The date the folder has on the computer it comes from.
    #[serde(default)]
    modified: Option<i64>,
    /// A folder of that name that is there already is as good.
    #[serde(default)]
    existing: bool,
}

pub fn create_folder(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NewFolder = parse(body)?;
    if !role_at(app, user, b.drive, b.parent)?.can_write() {
        return Err(forbidden());
    }
    let time = b.modified.and_then(crate::cloud::file_time);
    if !b.existing {
        let id = app.store.create_dated_folder(b.drive, b.parent, &b.name, user.id, time).map_err(internal)?;
        return Ok(json!({ "id": id }));
    }
    // Not one that is closed to the caller, who doesn't get to know of it.
    let mut closed = Vec::new();
    loop {
        match app.store.open_dated_folder(b.drive, b.parent, &b.name, user.id, time, &closed).map_err(internal)? {
            Ok(id) => return Ok(json!({ "id": id })),
            Err(there) if role_at(app, user, b.drive, Some(there)).is_ok_and(|r| r.can_write()) => return Ok(json!({ "id": there })),
            Err(there) => closed.push(there),
        }
    }
}

pub fn create_doc(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NewFolder = parse(body)?;
    if !role_at(app, user, b.drive, b.parent)?.can_write() {
        return Err(forbidden());
    }
    let (item, doc) = app.store.create_drive_doc(b.drive, b.parent, &b.name, user.id).map_err(internal)?;
    Ok(json!({ "id": item, "doc": doc }))
}

#[derive(Deserialize)]
struct ItemRename {
    item: i64,
    name: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    taken: Option<Taken>,
}

/// What happens to an item when something else in the folder has its name.
/// Without it both have it: sync clients that carry over what was done on a
/// computer step by step need that in between.
#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Taken {
    /// It gets a number behind its name.
    Number,
    /// It stays as it is (`412`).
    Refuse,
}

/// Gives an item a folder and a name, and tells the name it got.
fn place(app: &Shared, user: &User, item: i64, parent: Option<i64>, name: &str, taken: Taken) -> ApiResult {
    let name = app.store.place_item(item, parent, name, user.id, taken == Taken::Number).map_err(internal)?;
    let name = name.ok_or_else(|| (StatusCode::PRECONDITION_FAILED, "There is something with this name already.".to_string()))?;
    Ok(json!({ "ok": true, "name": name }))
}

/// A folder a computer backs up a profile folder into (Desktop, Documents …)
/// is not deleted, renamed or moved: the change would reach that computer.
/// What is inside it is changed as usual. The lock ends when the backup
/// ends (the app reports it), when the computer is released in the web app,
/// or when it hasn't reported for [`crate::library::PROFILE_STALE`] seconds.
pub(crate) fn guard_profile(app: &Shared, it: &crate::cloud::Item, _force: bool) -> Result<(), (StatusCode, String)> {
    if it.kind == "folder" && app.store.is_profile_folder(it.id).map_err(internal)? {
        return Err((StatusCode::CONFLICT, "This folder is the backup of a profile folder (Desktop, Documents …) of a computer with Ondura Drive and can't be deleted, renamed or moved here. Turn off its backup in Ondura Drive on that computer first.".into()));
    }
    Ok(())
}

pub fn rename_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRename = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    ensure_unlocked(app, user, it.id)?;
    guard_profile(app, &it, b.force)?;
    if let Some(taken) = b.taken {
        return place(app, user, it.id, it.parent_id, &b.name, taken);
    }
    app.store.rename_drive_item(b.item, &b.name, user.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct ItemMove {
    item: i64,
    parent: Option<i64>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    taken: Option<Taken>,
}

pub fn move_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemMove = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() || !role_at(app, user, it.drive_id, b.parent)?.can_write() {
        return Err(forbidden());
    }
    ensure_unlocked(app, user, it.id)?;
    // A destination folder must be in the same drive.
    if let Some(p) = b.parent {
        let dest = app.store.drive_item(p).map_err(internal)?.ok_or_else(not_found)?;
        if dest.drive_id != it.drive_id || dest.kind != "folder" {
            return Err(bad("invalid destination"));
        }
    }
    guard_profile(app, &it, b.force)?;
    if let Some(taken) = b.taken {
        return place(app, user, it.id, b.parent, &it.name, taken);
    }
    app.store.move_drive_item(b.item, b.parent, user.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct ItemRef {
    item: i64,
}

#[derive(Deserialize)]
struct ItemDelete {
    item: i64,
    #[serde(default)]
    force: bool,
    /// The `mark` of the tree the caller goes by: a sync client deletes what
    /// it saw, not what came from another computer since (`412`).
    #[serde(default)]
    known: Option<i64>,
}

pub fn delete_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemDelete = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    ensure_unlocked(app, user, it.id)?;
    guard_profile(app, &it, b.force)?;
    ensure_nothing_closed(app, user, &it)?;
    // Soft delete: the item (and its subtree) moves to the drive's recycle bin
    // and keeps counting toward quota until the bin is emptied or the
    // retention policy removes it (30 days unless set otherwise).
    if_same(app.store.trash_known(b.item, user.id, b.known.unwrap_or(i64::MAX)).map_err(internal)?)?;
    Ok(json!({ "ok": true }))
}

// ------------------------------------------------------------------- recycle bin

pub fn trash(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drive_id: i64 = query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    let role = role(app, user, drive_id)?;
    let bin = app.store.bin(user.id, drive_id, i64::MAX).map_err(internal)?;
    // Someone who only reads the drive may still change what is in one of its folders.
    let items = bin.items.iter().map(|b| {
        let mut item = item_json(&b.item);
        item["canWrite"] = b.role.can_write().into();
        item
    });
    Ok(json!({ "items": items.collect::<Vec<_>>(), "binDays": app.retention().bin_days, "canWrite": role.can_write() }))
}

pub fn restore_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    bring_back(app, user, b.item)?;
    Ok(json!({ "ok": true }))
}

/// Takes an item out of the recycle bin.
pub(crate) fn bring_back(app: &Shared, user: &User, item: i64) -> Result<(), (StatusCode, String)> {
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    // Without its folder an item goes back to the top of the library, where
    // every member sees it: not out of a folder with its own permissions.
    if let Some(p) = it.parent_id
        && app.store.restriction_of(p).map_err(internal)?.is_some()
        && app.store.is_trashed(p).map_err(internal)?
    {
        return Err((StatusCode::CONFLICT, "The folder it was in is in the recycle bin too. Restore that folder first.".into()));
    }
    app.store.restore_item(it.id).map_err(internal)
}

pub fn trash_delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    delete_for_good(app, user, b.item)?;
    Ok(json!({ "ok": true }))
}

/// Deletes something in the recycle bin for good. Only there: what is on its way
/// into the bin is asked for first (is someone working on it, is it the backup
/// of a computer's own folder), and can be brought back.
pub(crate) fn delete_for_good(app: &Shared, user: &User, item: i64) -> Result<(), (StatusCode, String)> {
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    if !app.store.is_trashed(it.id).map_err(internal)? {
        return Err((StatusCode::CONFLICT, "This isn't in the recycle bin.".into()));
    }
    ensure_nothing_closed(app, user, &it)?;
    erase(app, &it)
}

/// Removes an item in the recycle bin with everything in it, and their
/// contents. One that somebody just brought back stays.
fn erase(app: &Shared, it: &Item) -> Result<(), (StatusCode, String)> {
    for id in app.store.delete_from_bin(it.id).map_err(internal)?.unwrap_or_default() {
        purge_item_disk(app, it.drive_id, id);
    }
    Ok(())
}

pub fn trash_empty(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: DriveRef = parse(body)?;
    if !role(app, user, b.drive)?.can_write() {
        return Err(forbidden());
    }
    empty_bin(app, user, b.drive)?;
    Ok(json!({ "ok": true }))
}

/// Deletes for good what is in a drive's recycle bin and the caller may change.
/// What comes from folders closed to them stays.
pub(crate) fn empty_bin(app: &Shared, user: &User, drive_id: i64) -> Result<(), (StatusCode, String)> {
    let bin = app.store.bin(user.id, drive_id, i64::MAX).map_err(internal)?;
    for b in bin.items.iter().filter(|b| b.role.can_write()) {
        match ensure_nothing_closed(app, user, &b.item) {
            Ok(()) => erase(app, &b.item)?,
            Err((StatusCode::FORBIDDEN, _)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- members

pub fn members(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drive_id: i64 = query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    role(app, user, drive_id)?;
    let members = app.store.drive_members(drive_id).map_err(internal)?;
    Ok(json!({
        "members": members.iter().map(|m| json!({
            "id": m.user_id, "email": m.email, "name": m.name, "role": m.role,
        })).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct SetMember {
    drive: i64,
    email: String,
    role: String,
}

pub fn set_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: SetMember = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    let role = Role::named(&b.role).ok_or_else(|| bad("no such role"))?;
    let target = app.store.user_by_email(b.email.trim()).map_err(internal)?.ok_or_else(|| bad("no such user"))?;
    let was_member = app.store.role_in_drive(target.id, b.drive).map_err(internal)?.is_some();
    app.store.set_drive_member(b.drive, target.id, role).map_err(internal)?;
    app.store.audit(&user.email, "share.member.set", &format!("library #{} {} {}", b.drive, target.email, role.as_str()));
    if !was_member {
        let name = app.store.list_drives(target.id).map_err(internal)?.into_iter().find(|d| d.id == b.drive).map(|d| d.name).unwrap_or_default();
        let _ = app.store.add_activity(target.id, (user.id, &crate::activity::display_name(user)), "library_member", &name, "", &format!("/sharepoint/{}", b.drive));
    }
    Ok(json!({ "id": target.id }))
}

#[derive(Deserialize)]
struct RemoveMember {
    drive: i64,
    user: i64,
}

pub fn remove_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: RemoveMember = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    app.store.remove_drive_member(b.drive, b.user).map_err(internal)?;
    app.store.audit(&user.email, "share.member.remove", &format!("library #{} account #{}", b.drive, b.user));
    Ok(json!({ "ok": true }))
}

// ------------------------------------------------------------ binary up/down

/// `POST /mail/api/cloud/upload?drive=&parent=&name=` with the file as the raw
/// body. Returns the new item as JSON. With `append=<item>` the body is added
/// to the end of that file instead (one's own file, for things written as
/// they are made, such as call recordings); files grow to 4 GB this way.
/// With `over=<item>:<contents>` only over that file as it was listed, with
/// `over=new` only when no file has the name (`412` otherwise). Nothing goes
/// into a folder that is in the recycle bin (`410`).
pub fn upload(app: &Shared, user: &User, query: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let json_err = |code: StatusCode, msg: &str| (code, axum::Json(json!({ "error": msg }))).into_response();
    // The date the file has on the computer it comes from.
    let time = query_param(query, "modified").and_then(|v| v.parse().ok()).and_then(crate::cloud::file_time);
    if let Some(item) = query_param(query, "append").and_then(|v| v.parse::<i64>().ok()) {
        let Ok(Some(it)) = app.store.drive_item(item) else { return json_err(StatusCode::NOT_FOUND, "not found") };
        if it.kind != "file" || app.store.item_creator(item).ok().flatten() != Some(user.id) {
            return json_err(StatusCode::NOT_FOUND, "not found");
        }
        if app.store.is_trashed(item).unwrap_or(true) {
            return json_err(StatusCode::GONE, &crate::cloud::GONE.to_string());
        }
        match role_at(app, user, it.drive_id, Some(item)) {
            Ok(r) if r.can_write() => {}
            _ => return json_err(StatusCode::FORBIDDEN, "read-only"),
        }
        if app.store.locked_for(item, Some(user.id)).unwrap_or(true) {
            return json_err(StatusCode::LOCKED, "checked out by someone else");
        }
        if body.len() > MAX_UPLOAD || it.size + body.len() as i64 > 4 * 1024 * 1024 * 1024 {
            return json_err(StatusCode::PAYLOAD_TOO_LARGE, "file too large");
        }
        if over_quota(app, user, it.drive_id, 0, body.len() as i64) {
            return json_err(StatusCode::INSUFFICIENT_STORAGE, "not enough storage");
        }
        // Pieces come every few seconds: the owners of a library are asked for
        // the first one after their last decision.
        let asked = app.store.approval_of(item).is_ok_and(|a| a.is_some_and(|a| a.status == "pending"));
        let size = {
            let _turn = crate::filestore::turn(item);
            let added = crate::filestore::append(&file_path(app, it.drive_id, item), body).map_err(anyhow::Error::from);
            added.and_then(|size| {
                let size = i64::try_from(size)?;
                app.store.set_contents(item, &Contents { size, content_type: &it.content_type, by: user.id.into(), time }, || Ok(())).map(|mark| (size, mark))
            })
        };
        let (size, contents) = match size {
            Ok(stored) => stored,
            Err(e) => {
                let (code, msg) = not_stored(e);
                return json_err(code, &msg);
            }
        };
        if !asked {
            ask_for_approval(app, it.drive_id, &[item], Some(user));
        }
        return (StatusCode::OK, axum::Json(json!({ "id": item, "size": size, "contents": contents }))).into_response();
    }
    let Some(drive_id) = query_param(query, "drive").and_then(|v| v.parse::<i64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "drive required");
    };
    let parent: Option<i64> = query_param(query, "parent").and_then(|v| v.parse().ok());
    match role_at(app, user, drive_id, parent) {
        Ok(r) if r.can_write() => {}
        Ok(_) => return json_err(StatusCode::FORBIDDEN, "read-only"),
        Err(_) => return json_err(StatusCode::NOT_FOUND, "not found"),
    }
    if body.len() > MAX_UPLOAD {
        return json_err(StatusCode::PAYLOAD_TOO_LARGE, "file too large");
    }
    let name = query_param(query, "name").map(decode).unwrap_or_default();
    // A sync client looked at the folder a while ago: what another computer
    // sent since isn't written over.
    let over = match query_param(query, "over").map(decode).as_deref() {
        None => None,
        Some("new") => Some(None),
        Some(v) => match v.split_once(':').and_then(|(item, contents)| Some((item.parse::<i64>().ok()?, contents.parse::<i64>().ok()?))) {
            Some(file) => Some(Some(file)),
            None => return json_err(StatusCode::BAD_REQUEST, "over: new or <item>:<contents>"),
        },
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .unwrap_or("application/octet-stream");
    if let Err(msg) = crate::antivirus::check_file(app, &user.email, &name, body) {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, &msg);
    }
    // Uploading over an existing file of the same name overwrites it and keeps
    // the previous contents as a version.
    let may = |there: Option<&Item>| {
        if let Some(over) = over
            && there.is_none_or(|e| e.kind == "file")
        {
            if_same(there.map(|e| (e.id, e.contents)) == over)?;
        }
        if let Some(e) = there {
            ensure_unlocked(app, user, e.id)?;
        }
        if over_quota(app, user, drive_id, there.map_or(0, |e| e.size), body.len() as i64) {
            return Err((StatusCode::INSUFFICIENT_STORAGE, "not enough storage".into()));
        }
        Ok(())
    };
    let stored = Upload::of(app, drive_id, body, content_type, user.id).and_then(|up| store_under(app, drive_id, parent, &name, Upload { time, ..up }, may));
    let Stored { id: item, mark: contents, .. } = match stored {
        Ok(stored) => stored,
        Err((code, msg)) => return json_err(code, &msg),
    };
    ask_for_approval(app, drive_id, &[item], Some(user));
    (StatusCode::OK, axum::Json(json!({ "id": item, "contents": contents }))).into_response()
}

/// Files and folders dated in one request at most.
const MOST_DATED: usize = 1000;

#[derive(Deserialize)]
struct DatesBody {
    drive: i64,
    /// `[id, contents, time]` each.
    items: Vec<(i64, i64, i64)>,
}

/// POST /cloud/dates { drive, items: [[id, contents, time], …] } — Ondura
/// Drive gives files and folders that were uploaded without it the date they
/// have on the computer they come from. See
/// [`crate::store::Store::date_items`].
pub fn date_items(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: DatesBody = parse(body)?;
    if b.items.len() > MOST_DATED {
        return Err(bad("too many items"));
    }
    let role = role_at(app, user, b.drive, None)?;
    let writable: std::collections::HashSet<i64> = app.store.view(user.id, b.drive, None, role).map_err(internal)?.list.iter().filter(|s| s.role.can_write()).map(|s| s.item.id).collect();
    let items: Vec<_> = b.items.into_iter().filter(|(id, _, time)| writable.contains(id) && crate::cloud::file_time(*time).is_some()).collect();
    let dated = app.store.date_items(b.drive, &items).map_err(internal)?;
    Ok(json!({ "dated": dated }))
}

/// Store a new file in a drive folder the caller can write to, under a name
/// not used there yet ("name (2).ext", …). Returns the item id.
pub(crate) fn store_new_file(app: &Shared, user: &User, drive_id: i64, parent: Option<i64>, name: &str, content_type: &str, data: &[u8]) -> Result<i64, (StatusCode, String)> {
    if !role_at(app, user, drive_id, parent)?.can_write() {
        return Err(forbidden());
    }
    if data.len() > MAX_UPLOAD {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.".into()));
    }
    crate::antivirus::check_file(app, &user.email, name, data).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    if over_quota(app, user, drive_id, 0, data.len() as i64) {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into()));
    }
    let name = crate::cloud::clean_name(name);
    let id = store_beside(app, drive_id, parent, &name, Upload::of(app, drive_id, data, content_type, user.id)?)?;
    ask_for_approval(app, drive_id, &[id], Some(user));
    Ok(id)
}

/// Stores contents as a new file, with a number behind the name when that is
/// taken.
pub(crate) fn store_beside(app: &Shared, drive_id: i64, parent: Option<i64>, name: &str, mut up: Upload) -> Result<i64, (StatusCode, String)> {
    for _ in 0..20 {
        let free = app.store.free_name(drive_id, parent, name).map_err(internal)?;
        match store_as(app, drive_id, parent, &free, up)? {
            Ok(stored) => return Ok(stored.id),
            Err(back) => up = back,
        }
    }
    Err((StatusCode::CONFLICT, "The file could not be stored. Please try again.".into()))
}

/// Whether the caller can open a drive item (used by links to items, such as
/// note attachments).
pub(crate) fn can_open(app: &Shared, user: &User, item: i64) -> Option<crate::cloud::Item> {
    let it = app.store.drive_item(item).ok().flatten()?;
    (visible(app, user, &it) && !app.store.is_trashed(it.id).unwrap_or(true)).then_some(it)
}

/// `GET /mail/api/cloud/download/{item}` — stream a stored file to the browser.
pub fn download(app: &Shared, user: &User, item_id: &str) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Ok(id) = item_id.parse::<i64>() else { return not_found() };
    let Ok(Some(it)) = app.store.drive_item(id) else { return not_found() };
    if it.kind != "file" || !visible(app, user, &it) {
        return not_found();
    }
    serve_file(app, &it, inline_wanted(&it))
}

/// `GET /cloud/digest/{item}`: the SHA-256 of a file's contents, so that a
/// computer that has a file already can tell whether it is this one without
/// downloading it.
pub fn digest(app: &Shared, user: &User, item: &str) -> ApiResult {
    use sha2::Digest;
    let it = item.parse().ok().map(|id| app.store.drive_item(id)).transpose().map_err(internal)?.flatten().filter(|it| it.kind == "file").ok_or_else(not_found)?;
    if !visible(app, user, &it) {
        return Err(not_found());
    }
    let mut hash = sha2::Sha256::new();
    let read = std::fs::File::open(file_path(app, it.drive_id, it.id)).and_then(|mut f| {
        let mut part = vec![0; 1 << 20];
        loop {
            match std::io::Read::read(&mut f, &mut part)? {
                0 => return Ok(()),
                n => hash.update(&part[..n]),
            }
        }
    });
    read.map_err(|e| {
        tracing::error!("the contents of the file {} in the drive {} can't be read: {e}", it.id, it.drive_id);
        (StatusCode::INTERNAL_SERVER_ERROR, "The contents of this file can't be read right now.".into())
    })?;
    Ok(json!({ "sha256": hex::encode(hash.finalize()), "contents": it.contents }))
}

/// Files that go into one zip archive.
#[derive(Default)]
struct Archive {
    files: Vec<crate::filebody::Entry>,
    names: std::collections::HashSet<String>,
    items: std::collections::HashSet<i64>,
    total: u64,
}

impl Archive {
    /// Adds a file under `path`; anything else is left out. `false` when all of
    /// it gets too much to download at once: an archive with only a part of the
    /// files would look complete.
    fn add(&mut self, app: &Shared, it: &Item, path: String) -> bool {
        const MOST_FILES: usize = 10_000;
        const MOST_BYTES: u64 = 1024 * 1024 * 1024;
        if it.kind != "file" || !self.items.insert(it.id) {
            return true;
        }
        let file = file_path(app, it.drive_id, it.id);
        let Ok(size) = std::fs::metadata(&file).map(|m| m.len()) else {
            tracing::error!("the contents of the file {} in the drive {} are missing", it.id, it.drive_id);
            return true;
        };
        self.total = self.total.saturating_add(size);
        if self.files.len() >= MOST_FILES || self.total > MOST_BYTES {
            return false;
        }
        let name = self.free(path);
        self.names.insert(name.clone());
        self.files.push(crate::filebody::Entry { name, path: file, size });
        true
    }

    /// `path`, or `path (2)` and so on when the archive already has that name.
    fn free(&self, path: String) -> String {
        if !self.names.contains(&path) {
            return path;
        }
        let (stem, ext) = match path.rfind('.') {
            Some(i) if i > path.rfind('/').map(|j| j + 1).unwrap_or(0) => (&path[..i], &path[i..]),
            _ => (path.as_str(), ""),
        };
        (2u64..).map(|n| format!("{stem} ({n}){ext}")).find(|c| !self.names.contains(c)).unwrap_or_default()
    }
}

/// `GET /mail/api/cloud/zip?items=1,2,3` — several files (folders with
/// everything in them) as one zip archive, for downloading a selection the
/// way OneDrive does. Items the user can't see are left out.
pub fn download_zip(app: &Shared, user: &User, query: &str) -> Response {
    let too_big = || (StatusCode::PAYLOAD_TOO_LARGE, "The selection is too large to download at once.").into_response();
    let ids: Vec<i64> = query_param(query, "items").map(decode).unwrap_or_default().split(',').filter_map(|v| v.trim().parse().ok()).take(500).collect();
    let mut zip = Archive::default();
    for top in ids.iter().filter_map(|id| can_open(app, user, *id)) {
        if top.kind != "folder" {
            if !zip.add(app, &top, top.name.clone()) {
                return too_big();
            }
            continue;
        }
        let view = role_at(app, user, top.drive_id, Some(top.id)).and_then(|role| app.store.view(user.id, top.drive_id, Some(top.id), role).map_err(internal));
        let view = match view {
            Ok(view) => view,
            Err((code, msg)) => return (code, msg).into_response(),
        };
        for (at, seen) in view.list.iter().enumerate() {
            if !zip.add(app, &seen.item, format!("{}/{}", top.name, view.path(at))) {
                return too_big();
            }
        }
    }
    if zip.files.is_empty() {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    // The archive is written while it is sent: nothing of it is kept in
    // memory, however many download at once.
    let Some(mut r) = zip_answer(zip.files) else { return too_big() };
    r.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment; filename=\"Ondura.zip\""));
    r
}

/// The files as one zip archive, sent piece by piece.
fn zip_answer(files: Vec<crate::filebody::Entry>) -> Option<Response> {
    let (body, len) = crate::filebody::zip(files)?;
    let mut r = Response::new(body);
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    Some(r)
}

/// `GET /mail/api/cloud/thumb/{item}` — a small preview of a picture, PDF or
/// Office file (`404` when there is none; the web app then shows the icon).
pub async fn thumb(app: &Shared, user: &User, item_id: &str) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Ok(id) = item_id.parse::<i64>() else { return not_found() };
    let Ok(Some(it)) = app.store.drive_item(id) else { return not_found() };
    if it.kind != "file" || !visible(app, user, &it) {
        return not_found();
    }
    let source = file_path(app, it.drive_id, it.id);
    let made = if crate::thumbs::is_image(&it.content_type, &it.name) {
        crate::thumbs::image_preview(app, &it, &source, crate::thumbs::TILE).await
    } else {
        crate::thumbs::thumbnail(app, &it, &source).await
    };
    let Some((path, ct)) = made else { return not_found() };
    let Ok(data) = std::fs::read(path) else { return not_found() };
    let mut r = data.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    // A preview is only ever a picture, even when opened on its own.
    h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox"));
    r
}

/// Which preview kinds this server can make, for the web app.
pub fn thumb_support(app: &Shared) -> serde_json::Value {
    json!({ "pdf": crate::thumbs::supported(app, crate::thumbs::Source::Pdf), "office": crate::thumbs::supported(app, crate::thumbs::Source::Office), "heif": crate::thumbs::picture_supported(crate::thumbs::Picture::Heif) })
}

/// True for types a browser can safely render in place (images, PDFs); these are
/// served inline so a preview can show them, everything else as a download.
fn inline_wanted(it: &crate::cloud::Item) -> bool {
    let ct = it.content_type.to_ascii_lowercase();
    // SVG and HTML can carry script, so they are always downloaded.
    (ct.starts_with("image/") && !ct.contains("svg")) || ct == "application/pdf" || matches!(ct.split(';').next().unwrap_or("").trim(), "text/plain" | "text/markdown" | "text/csv")
}

/// Stream a stored file's bytes with the right type and disposition.
fn serve_file(app: &Shared, it: &crate::cloud::Item, inline: bool) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "Not found").into_response();
    // Sent piece by piece: files here can be gigabytes.
    let Some(mut r) = crate::filebody::answer(&file_path(app, it.drive_id, it.id)) else { return not_found() };
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&it.content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    let safe: String = it.name.chars().filter(|c| !c.is_control() && *c != '"').collect();
    let disp = if inline { "inline" } else { "attachment" };
    h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("{disp}; filename=\"{safe}\"")).unwrap_or(HeaderValue::from_static("attachment")));
    // Stored files never run script in this origin. PDFs keep the browser's
    // viewer (which a sandbox would block); everything else is sandboxed.
    let pdf = it.content_type.eq_ignore_ascii_case("application/pdf");
    let csp = if pdf { "default-src 'none'; frame-ancestors 'self'" } else { "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'; frame-ancestors 'self'" };
    h.insert("Content-Security-Policy", HeaderValue::from_static(csp));
    // The web app shows previews in a frame of its own page.
    h.insert("X-Frame-Options", HeaderValue::from_static("SAMEORIGIN"));
    r
}

/// Recently updated files and documents across the user's drives.
pub fn recent(app: &Shared, user: &User, query: &str) -> ApiResult {
    let limit: i64 = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(50).clamp(1, 200);
    // Files in a trashed folder are not marked themselves: ask for more and
    // drop those.
    let items = app.store.recent_items(user.id, limit * 2 + 20).map_err(internal)?;
    Ok(json!({
        "items": items.iter().filter(|r| visible(app, user, &r.item) && !app.store.is_trashed(r.item.id).unwrap_or(true)).take(limit as usize).map(|r| {
            let mut v = item_json(&r.item);
            v["driveId"] = json!(r.drive_id);
            v["driveName"] = json!(r.drive_name);
            v["driveKind"] = json!(r.drive_kind);
            v
        }).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct AliveReq {
    items: Vec<i64>,
}

/// `POST /cloud/alive {items}`: which of these files the user can still open
/// (not deleted, not in the trash, still shared). Apps use it to keep files
/// they remember, such as their recent list, from showing gone ones.
pub fn alive(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: AliveReq = parse(body)?;
    let alive: Vec<i64> = b
        .items
        .into_iter()
        .take(200)
        .filter(|id| {
            app.store.drive_item(*id).ok().flatten().is_some_and(|it| visible(app, user, &it)) && !app.store.is_trashed(*id).unwrap_or(true)
        })
        .collect();
    Ok(json!({ "alive": alive }))
}

// ---------------------------------------------------------------- file versions

/// List a file's stored versions.
pub fn versions(app: &Shared, user: &User, query: &str) -> ApiResult {
    let item_id: i64 = query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let it = app.store.drive_item(item_id).map_err(internal)?.ok_or_else(not_found)?;
    role_at(app, user, it.drive_id, Some(it.id))?;
    let versions = app.store.item_versions(item_id).map_err(internal)?;
    Ok(json!({
        "versions": versions.iter().map(|v| json!({
            "id": v.id, "size": v.size, "contentType": v.content_type, "created": v.created, "by": v.created_by,
        })).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct VersionRef {
    item: i64,
    version: i64,
}

/// Make a stored version the file's current contents. The contents being
/// replaced are themselves kept as a new version first, so a restore is
/// reversible.
pub fn restore_version(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: VersionRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    ensure_unlocked(app, user, it.id)?;
    let v = app.store.file_version(b.version).map_err(internal)?.filter(|v| v.item_id == b.item).ok_or_else(not_found)?;
    let vpath = versions_dir(app, it.drive_id, it.id).join(v.id.to_string());
    if over_quota(app, user, it.drive_id, it.size, v.size) {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "not enough storage".into()));
    }
    // Taken first: keeping the current contents as a version can drop the
    // oldest one, which may be this.
    let new = New::like(&drive_dir(app, it.drive_id), &vpath).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { not_found() } else { not_stored(e.into()) })?;
    store_over(app, it.id, Upload { new, content_type: &v.content_type, by: user.id.into(), time: None }, true, |_| Ok(()))?;
    ask_for_approval(app, it.drive_id, &[it.id], Some(user));
    Ok(json!({ "ok": true }))
}

/// Download one stored version of a file.
pub fn download_version(app: &Shared, user: &User, query: &str) -> Response {
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some(version_id) = query_param(query, "version").and_then(|v| v.parse::<i64>().ok()) else { return nf() };
    let Ok(Some(v)) = app.store.file_version(version_id) else { return nf() };
    let Ok(Some(it)) = app.store.drive_item(v.item_id) else { return nf() };
    if !visible(app, user, &it) {
        return nf();
    }
    let path = versions_dir(app, it.drive_id, it.id).join(v.id.to_string());
    let Some(mut r) = crate::filebody::answer(&path) else { return nf() };
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&v.content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    let safe: String = it.name.chars().filter(|c| !c.is_control() && *c != '"').collect();
    h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")).unwrap_or(HeaderValue::from_static("attachment")));
    r
}

/// Search files, folders and documents by name across the user's drives.
pub fn search(app: &Shared, user: &User, query: &str) -> ApiResult {
    let q = query_param(query, "q").map(decode).unwrap_or_default();
    let q = q.trim();
    if q.is_empty() {
        return Ok(json!({ "items": [] }));
    }
    let items = app.store.search_items(user.id, q, 100).map_err(internal)?;
    let needle = crate::filetext::normalize(q);
    Ok(json!({
        "items": items.iter().filter(|r| visible(app, user, &r.item) && !app.store.is_trashed(r.item.id).unwrap_or(true)).take(50).map(|r| {
            let mut v = item_json(&r.item);
            v["driveId"] = json!(r.drive_id);
            v["driveName"] = json!(r.drive_name);
            v["driveKind"] = json!(r.drive_kind);
            // Found by what it says: where.
            if !r.item.name.to_lowercase().contains(&needle) {
                let text = match r.item.doc_id {
                    Some(d) => app.store.doc(d).ok().flatten().map(|d| crate::filetext::normalize(&d.content)),
                    None => app.store.file_text(r.item.id).ok().flatten(),
                };
                if let Some(s) = text.and_then(|t| crate::filetext::snippet(&t, &needle)) {
                    v["snippet"] = json!(s);
                }
            }
            v
        }).collect::<Vec<_>>(),
    }))
}

/// Documents shared directly with the signed-in user (not ones they own), and
/// library folders they were given access to without being a library member.
pub fn shared_with_me(app: &Shared, user: &User) -> ApiResult {
    let docs = app.store.docs_shared_with(user.id).map_err(internal)?;
    let folders = app.store.folders_granted_to(user.id).map_err(internal)?;
    let mut items: Vec<Value> = docs
        .iter()
        .map(|d| json!({ "kind": "doc", "doc": d.doc_id, "item": d.item_id, "name": d.name, "owner": d.owner, "updated": d.updated }))
        .collect();
    items.extend(folders.iter().map(|f| {
        json!({ "kind": "folder", "item": f.item_id, "drive": f.drive_id, "name": f.name, "owner": f.drive_name, "role": f.role, "updated": f.updated })
    }));
    items.sort_by_key(|v| std::cmp::Reverse(v["updated"].as_i64().unwrap_or(0)));
    Ok(json!({ "items": items }))
}

/// Everything the signed-in user shares, to see and undo it in one place:
/// the links they made on files and folders, and — in libraries they manage —
/// the libraries' own links and the people on folder access lists; plus the
/// documents they own that are shared with people. Grouped by what is shared.
pub fn shared_by_me(app: &Shared, user: &User) -> ApiResult {
    let drives = app.store.list_drives(user.id).map_err(internal)?;
    let drive_of = |id: i64| drives.iter().find(|d| d.id == id);
    let mut groups: Vec<Value> = Vec::new();
    // One group per shared item, in the order first met.
    let push = |groups: &mut Vec<Value>, key: String, head: Value, share: Value| {
        match groups.iter_mut().find(|g| g["key"] == key) {
            Some(g) => g["shares"].as_array_mut().expect("array").push(share),
            None => {
                let mut g = head;
                g["key"] = json!(key);
                g["shares"] = json!([share]);
                groups.push(g);
            }
        }
    };
    let item_head = |it: &crate::cloud::Item| {
        let mut v = item_json(it);
        if let Some(d) = drive_of(it.drive_id) {
            v["driveKind"] = json!(d.kind);
            v["driveName"] = json!(d.name);
        }
        v
    };
    for (item, l) in app.store.item_links_by(user.id).map_err(internal)? {
        let Some(it) = app.store.drive_item(item).map_err(internal)? else { continue };
        if app.store.is_trashed(it.id).unwrap_or(true) {
            continue;
        }
        push(&mut groups, format!("i{}", it.id), item_head(&it), json!({ "type": "link", "link": link_json(app, &l) }));
    }
    for d in drives.iter().filter(|d| d.kind == "library" && Role::parse(&d.role).can_admin()) {
        for l in app.store.library_links(d.id).map_err(internal)? {
            push(&mut groups, format!("d{}", d.id), json!({ "kind": "library", "drive": d.id, "name": d.name, "driveKind": "library", "driveName": d.name }), json!({ "type": "link", "link": link_json(app, &l) }));
        }
        for (item, m) in app.store.acl_entries_in_drive(d.id).map_err(internal)? {
            if m.user_id == user.id {
                continue;
            }
            let Some(it) = app.store.drive_item(item).map_err(internal)? else { continue };
            push(&mut groups, format!("i{}", it.id), item_head(&it), json!({ "type": "person", "user": m.user_id, "email": m.email, "name": m.name, "role": m.role }));
        }
    }
    for (doc, name, item, uid, email, uname, write) in app.store.doc_shares_by_owner(user.id).map_err(internal)? {
        let head = match item.and_then(|i| app.store.drive_item(i).ok().flatten()) {
            Some(it) => item_head(&it),
            None => json!({ "kind": "doc", "name": name, "doc": doc }),
        };
        push(&mut groups, format!("c{doc}"), head, json!({ "type": "docPerson", "doc": doc, "user": uid, "email": email, "name": uname, "role": if write { "editor" } else { "viewer" } }));
    }
    Ok(json!({ "items": groups }))
}

// ------------------------------------------------------------- item share links

/// The settings of a new share link, as the web app and the Nextcloud share
/// API ask for them.
#[derive(Deserialize, Default)]
pub(crate) struct LinkSettings {
    #[serde(default)]
    pub write: bool,
    /// A file drop on a folder: guests may only upload.
    #[serde(default)]
    pub upload_only: bool,
    /// Days from now until the link expires; `0`/absent means it never expires.
    #[serde(default)]
    pub expires_days: i64,
    /// An exact expiry (Unix time); wins over `expires_days`.
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// Guests must enter this password to open the link.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub hide_download: bool,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub note: String,
}

impl LinkSettings {
    fn wanted_expiry(&self) -> Option<i64> {
        self.expires_at.filter(|t| *t > 0).or_else(|| expiry_from_days(self.expires_days))
    }
}

#[derive(Deserialize)]
struct LinkCreate {
    item: i64,
    #[serde(flatten)]
    link: LinkSettings,
}

/// A change to a link: every field left out stays as it is.
#[derive(Deserialize)]
struct LinkRef {
    token: String,
    #[serde(default)]
    write: Option<bool>,
    #[serde(default)]
    upload_only: Option<bool>,
    #[serde(default)]
    expires_days: Option<i64>,
    #[serde(default)]
    expires_at: Option<i64>,
    /// Absent: unchanged; empty: no password; otherwise the new password.
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    hide_download: Option<bool>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

/// A number of days (from now) turned into an absolute expiry time, or `None`.
fn expiry_from_days(days: i64) -> Option<i64> {
    (days > 0).then(|| crate::store::now() + days * 86_400)
}

/// A link's label or note, trimmed and kept to a sensible length.
fn clean_text(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect()
}

/// Check a link's settings against the organisation's policy. Returns the
/// expiry the link gets. `folder`: the link opens a folder (or library).
pub(crate) fn check_link(app: &Shared, folder: bool, write: bool, upload_only: bool, expires: Option<i64>, password: Option<&str>) -> Result<Option<i64>, (StatusCode, String)> {
    let policy = app.link_policy();
    if !policy.enabled {
        return Err((StatusCode::FORBIDDEN, "Public links are turned off on this server.".into()));
    }
    if (write || upload_only) && !policy.allow_upload {
        return Err((StatusCode::FORBIDDEN, "Links on this server can only let people view.".into()));
    }
    if upload_only && !folder {
        return Err(bad("Only a folder can be a file drop."));
    }
    if policy.require_password && password.is_none_or(|p| p.is_empty()) {
        return Err(bad("Links on this server need a password."));
    }
    if password.is_some_and(|p| !p.is_empty() && p.chars().count() < 4) {
        return Err(bad("Use a password of at least 4 characters."));
    }
    policy.expiry(expires).map_err(internal)
}

/// A link as the web app shows it to the people managing it.
fn link_json(app: &Shared, l: &crate::cloud::ItemLink) -> Value {
    let o = app.store.link_options(&l.token).unwrap_or_default();
    json!({
        "token": l.token,
        "canWrite": l.can_write && !o.upload_only,
        "uploadOnly": o.upload_only,
        "hideDownload": o.hide_download,
        "label": o.label,
        "note": o.note,
        "downloads": o.downloads,
        "created": l.created,
        "expires": l.expires,
        "hasPassword": app.store.link_password_hash(&l.token).ok().flatten().is_some(),
    })
}

/// The policy, for the web app to offer only what is allowed.
fn policy_json(app: &Shared) -> Value {
    serde_json::to_value(app.link_policy()).unwrap_or(Value::Null)
}

/// List an item's share links (anyone with write access to the drive).
pub fn item_links(app: &Shared, user: &User, query: &str) -> ApiResult {
    let item_id: i64 = query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let it = app.store.drive_item(item_id).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    let links = app.store.item_links(item_id).map_err(internal)?;
    Ok(json!({
        "links": links.iter().map(|l| link_json(app, l)).collect::<Vec<_>>(),
        "policy": policy_json(app),
    }))
}

/// What the audit log says about a new link.
fn link_detail(name: &str, id: i64, write: bool, upload_only: bool, password: Option<&str>) -> String {
    let pw = if password.is_some_and(|p| !p.is_empty()) { ", password" } else { "" };
    let kind = if upload_only { "file drop" } else if write { "edit" } else { "view" };
    format!("{name} (#{id}) {kind}{pw}")
}

/// Make a share link on a file or folder for `user`; returns its token.
pub(crate) fn make_item_link(app: &Shared, user: &User, item: i64, b: &LinkSettings) -> Result<String, (StatusCode, String)> {
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind == "doc" {
        // Documents are shared through their own collaborative-link mechanism.
        return Err(bad("documents use document share links"));
    }
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    if let Some(l) = app.store.kept_inside(it.id).map_err(internal)? {
        return Err(bad(format!("This is labelled \u{201c}{}\u{201d} and stays inside the organisation; it can't get a share link.", l.name)));
    }
    let expires = check_link(app, it.kind == "folder", b.write, b.upload_only, b.wanted_expiry(), b.password.as_deref())?;
    // A file drop takes uploads, so it is stored as a link that may write.
    let token = app.store.create_item_link(item, b.write || b.upload_only, expires, user.id).map_err(internal)?;
    app.store.set_link_password(&token, b.password.as_deref()).map_err(internal)?;
    let o = crate::library::LinkOptions { upload_only: b.upload_only, hide_download: b.hide_download && !b.upload_only, label: clean_text(&b.label, 80), note: clean_text(&b.note, 2000), downloads: 0 };
    app.store.set_link_options(&token, &o).map_err(internal)?;
    app.store.audit(&user.email, "share.link.create", &link_detail(&it.name, it.id, b.write, b.upload_only, b.password.as_deref()));
    Ok(token)
}

pub fn create_item_link(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: LinkCreate = parse(body)?;
    let token = make_item_link(app, user, b.item, &b.link)?;
    Ok(json!({ "token": token, "canWrite": b.link.write && !b.link.upload_only, "uploadOnly": b.link.upload_only }))
}

/// Apply a change to a link the user may manage. `folder`: whether the link
/// opens a folder or library; `current`: the link as it is.
fn change_link(app: &Shared, b: &LinkRef, folder: bool, current: &crate::cloud::ItemLink) -> Result<(), (StatusCode, String)> {
    let mut o = app.store.link_options(&b.token).map_err(internal)?;
    let upload_only = b.upload_only.unwrap_or(o.upload_only);
    let write = b.write.unwrap_or(current.can_write && !o.upload_only) && !upload_only;
    let expires = match (b.expires_at, b.expires_days) {
        (Some(t), _) => (t > 0).then_some(t),
        (None, Some(d)) => expiry_from_days(d),
        (None, None) => current.expires,
    };
    // Only what changes has to meet the policy: an old link without a
    // password keeps working when passwords become required, and so on.
    let policy = app.link_policy();
    if !policy.enabled {
        return Err((StatusCode::FORBIDDEN, "Public links are turned off on this server.".into()));
    }
    let was_writing = current.can_write;
    if (write || upload_only) && !was_writing && !policy.allow_upload {
        return Err((StatusCode::FORBIDDEN, "Links on this server can only let people view.".into()));
    }
    if upload_only && !folder {
        return Err(bad("Only a folder can be a file drop."));
    }
    if let Some(p) = &b.password {
        if p.is_empty() && policy.require_password {
            return Err(bad("Links on this server need a password."));
        }
        if !p.is_empty() && p.chars().count() < 4 {
            return Err(bad("Use a password of at least 4 characters."));
        }
    }
    let expires = if b.expires_at.is_some() || b.expires_days.is_some() { policy.expiry(expires).map_err(internal)? } else { expires };
    o.upload_only = upload_only;
    if let Some(h) = b.hide_download {
        o.hide_download = h;
    }
    o.hide_download &= !upload_only;
    if let Some(l) = &b.label {
        o.label = clean_text(l, 80);
    }
    if let Some(n) = &b.note {
        o.note = clean_text(n, 2000);
    }
    app.store.set_link_options(&b.token, &o).map_err(internal)?;
    if b.password.is_some() {
        app.store.set_link_password(&b.token, b.password.as_deref()).map_err(internal)?;
    }
    if app.store.library_link_drive(&b.token).map_err(internal)?.is_some() {
        app.store.set_library_link(&b.token, write || upload_only, expires).map_err(internal)?;
    } else {
        app.store.set_item_link(&b.token, write || upload_only, expires).map_err(internal)?;
    }
    Ok(())
}

pub fn update_item_link(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: LinkRef = parse(body)?;
    if let Some(drive) = app.store.library_link_drive(&b.token).map_err(internal)? {
        if !role(app, user, drive)?.can_admin() {
            return Err(forbidden());
        }
        let current = app.store.library_links(drive).map_err(internal)?.into_iter().find(|l| l.token == b.token).ok_or_else(not_found)?;
        change_link(app, &b, true, &current)?;
        return Ok(json!({ "ok": true }));
    }
    let item_id = app.store.item_link_item(&b.token).map_err(internal)?.ok_or_else(not_found)?;
    let it = app.store.drive_item(item_id).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    let current = app.store.item_links(item_id).map_err(internal)?.into_iter().find(|l| l.token == b.token).ok_or_else(not_found)?;
    change_link(app, &b, it.kind == "folder", &current)?;
    app.store.audit(&user.email, "share.link.change", &format!("{} (#{})", it.name, it.id));
    Ok(json!({ "ok": true }))
}

pub fn revoke_item_link(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        token: String,
    }
    let b: B = parse(body)?;
    if let Some(drive) = app.store.library_link_drive(&b.token).map_err(internal)? {
        if !role(app, user, drive)?.can_admin() {
            return Err(forbidden());
        }
        app.store.revoke_library_link(&b.token).map_err(internal)?;
        app.store.forget_link(&b.token).map_err(internal)?;
        app.store.audit(&user.email, "share.link.revoke", &format!("library #{drive}"));
        return Ok(json!({ "ok": true }));
    }
    let item_id = app.store.item_link_item(&b.token).map_err(internal)?.ok_or_else(not_found)?;
    let it = app.store.drive_item(item_id).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    app.store.revoke_item_link(&b.token).map_err(internal)?;
    app.store.forget_link(&b.token).map_err(internal)?;
    app.store.audit(&user.email, "share.link.revoke", &format!("{} (#{})", it.name, it.id));
    Ok(json!({ "ok": true }))
}

// --------------------------------------------------------- public (guest) access

/// What a share link opens: one file or folder, or a whole library.
struct LinkScope {
    drive: i64,
    /// The shared item, or `None` for a library link (the library root).
    root: Option<crate::cloud::Item>,
    /// Display name: the item's or the library's.
    name: String,
    can_write: bool,
    /// The account that created the link; a guest's changes are attributed to it.
    by: i64,
    opts: crate::library::LinkOptions,
}

fn link_scope(app: &Shared, token: &str) -> Option<LinkScope> {
    // Public links turned off for the organisation: none of them opens.
    if !app.link_policy().enabled {
        return None;
    }
    // What can't be looked up right now is refused, here and in `reaches`:
    // without its options a file drop would show what is in it.
    let opts = app.store.link_options(token).ok()?;
    if let Some((it, can_write)) = app.store.item_by_link(token).ok()? {
        // Labelled to stay inside: links stop working.
        if app.store.kept_inside(it.id).ok()?.is_some() {
            return None;
        }
        let by = app.store.item_link_creator(token).ok().flatten().unwrap_or(0);
        return Some(LinkScope { drive: it.drive_id, name: it.name.clone(), root: Some(it), can_write, by, opts });
    }
    let (drive, name, can_write, by) = app.store.library_by_link(token).ok().flatten()?;
    Some(LinkScope { drive, root: None, name, can_write, by, opts })
}

impl LinkScope {
    fn is_folder(&self) -> bool {
        self.root.as_ref().is_none_or(|r| r.kind == "folder")
    }
    fn root_id(&self) -> Option<i64> {
        self.root.as_ref().map(|r| r.id)
    }
    /// Whether `item` is reachable through this link: inside the shared folder
    /// (or library), live, and not below a restricted folder under the link's
    /// root — restricted folders keep their own audience even from links.
    fn reaches(&self, app: &Shared, item: i64) -> bool {
        // A file drop shows nothing that is in it.
        if self.opts.upload_only {
            return false;
        }
        let Ok(Some(it)) = app.store.drive_item(item) else { return false };
        if it.drive_id != self.drive {
            return false;
        }
        let Ok(path) = app.store.drive_item_path(item) else { return false };
        let below: Vec<i64> = match self.root_id() {
            Some(r) => match path.iter().position(|(id, _)| *id == r) {
                Some(pos) => path[pos + 1..].iter().map(|(id, _)| *id).collect(),
                None => return false,
            },
            None => path.iter().map(|(id, _)| *id).collect(),
        };
        if below.iter().any(|id| app.store.is_restricted(*id).unwrap_or(true)) {
            return false;
        }
        if path.iter().any(|(id, _)| app.store.item_label(*id).map_or(true, |l| l.is_some_and(|l| l.internal_only))) {
            return false;
        }
        // Guests only see approved files in a library that requires approval.
        if app.store.hidden_until_approved(&it, Role::Viewer).unwrap_or(true) {
            return false;
        }
        // Nothing on the way down may be in the recycle bin.
        !app.store.is_trashed(item).unwrap_or(true)
    }
    /// A folder (or the root, for `None`) the guest may list or upload into.
    fn folder_ok(&self, app: &Shared, folder: Option<i64>) -> bool {
        if self.opts.upload_only {
            return folder == self.root_id();
        }
        match folder {
            None => self.root.is_none(),
            Some(f) if Some(f) == self.root_id() => true,
            Some(f) => self.reaches(app, f) && app.store.drive_item(f).ok().flatten().is_some_and(|it| it.kind == "folder"),
        }
    }
}

/// What a guest on share link `token` may do with file `item`: `None` when
/// the link doesn't reach it, else whether they may change it (an edit link,
/// and nobody has it checked out) and the account their changes count as.
pub(crate) fn link_file_access(app: &Shared, token: &str, item: i64) -> Option<(bool, i64)> {
    let sc = link_scope(app, token)?;
    let it = app.store.drive_item(item).ok()??;
    if it.kind != "file" || !sc.reaches(app, item) {
        return None;
    }
    let write = sc.can_write && !app.store.locked_for(item, None).unwrap_or(true);
    Some((write, sc.by))
}

/// Metadata for a shared link, with no account required. For a folder or a
/// library the guest can browse the contents; a file can be previewed or
/// downloaded.
pub fn shared_meta(app: &Shared, token: &str) -> ApiResult {
    let sc = link_scope(app, token).ok_or_else(not_found)?;
    let (kind, size, ct) = match &sc.root {
        Some(it) => (it.kind.as_str(), it.size, it.content_type.as_str()),
        None => ("folder", 0, ""),
    };
    Ok(json!({
        "kind": kind,
        "name": sc.name,
        "size": size,
        "contentType": ct,
        "canWrite": sc.can_write && !sc.opts.upload_only,
        "uploadOnly": sc.opts.upload_only,
        "hideDownload": sc.opts.hide_download,
        "note": sc.opts.note,
        "expires": link_expiry(app, token),
        "root": sc.root_id(),
        "library": sc.root.is_none(),
    }))
}

/// List a folder share's children. `parent` must be the shared folder itself or
/// a folder below it, so a link can't reach the rest of the drive.
pub fn shared_items(app: &Shared, token: &str, query: &str) -> ApiResult {
    let sc = link_scope(app, token).ok_or_else(not_found)?;
    if !sc.is_folder() || sc.opts.upload_only {
        return Err(not_found());
    }
    let parent: Option<i64> = query_param(query, "parent").and_then(|v| v.parse().ok()).or(sc.root_id());
    if !sc.folder_ok(app, parent) {
        return Err(not_found());
    }
    let inside = app.store.seen_in(Reader::Guest, sc.drive, parent, Role::Viewer).map_err(internal)?;
    // Breadcrumb within the share only (root-relative).
    let path: Vec<(i64, String)> = match parent {
        None => Vec::new(),
        Some(p) => {
            let full = app.store.drive_item_path(p).map_err(internal)?;
            match sc.root_id() {
                Some(r) => full.into_iter().skip_while(|(id, _)| *id != r).collect(),
                None => full,
            }
        }
    };
    Ok(json!({
        "items": inside.items.iter().map(|(it, _)| item_json(it)).collect::<Vec<_>>(),
        "path": path.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
        "canWrite": sc.can_write,
        "hideDownload": sc.opts.hide_download,
        "parent": parent,
    }))
}

/// Would storing `new` bytes (replacing `old`) push a metered drive over quota?
pub(crate) fn guest_over_quota(app: &Shared, drive_id: i64, old: i64, new: i64) -> bool {
    !app.store.fits(drive_id, old, new).unwrap_or(true)
}

/// Stores what a guest sends: over the file the link is for or that has the
/// name in the folder, or as a new one.
fn guest_store(app: &Shared, sc: &LinkScope, token: &str, query: &str, content_type: &str, body: &Bytes) -> Result<i64, (StatusCode, String)> {
    let name = query_param(query, "name").map(decode).unwrap_or_default();
    let (parent, name) = match sc.root.as_ref().filter(|_| !sc.is_folder()) {
        Some(file) if file.kind == "file" => (file.parent_id, file.name.clone()),
        Some(_) => return Err(not_found()),
        None => {
            let parent: Option<i64> = query_param(query, "parent").and_then(|v| v.parse().ok()).or(sc.root_id());
            if !sc.folder_ok(app, parent) {
                return Err(not_found());
            }
            (parent, crate::cloud::sanitize_name(&name).map_err(internal)?)
        }
    };
    crate::antivirus::check_file(app, &format!("(share link {})", &token[..token.len().min(8)]), &name, body).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let room = |old: i64| {
        if guest_over_quota(app, sc.drive, old, body.len() as i64) {
            return Err((StatusCode::INSUFFICIENT_STORAGE, "not enough storage".to_string()));
        }
        Ok(())
    };
    let mut up = Upload::of(app, sc.drive, body, content_type, Author::Guest(sc.by))?;
    for _ in 0..5 {
        let there = if sc.is_folder() { app.store.child_by_name(sc.drive, parent, &name).map_err(internal)? } else { sc.root.clone() };
        // A file drop never replaces what someone else dropped, and a file
        // the link doesn't show (labelled to stay inside, waiting for
        // approval) isn't replaced through it either: a name that is taken
        // gets a number.
        let mine = |e: &Item| e.kind == "file" && !sc.opts.upload_only && (!sc.is_folder() || sc.reaches(app, e.id));
        match there {
            Some(e) if mine(&e) => {
                if app.store.locked_for(e.id, None).map_err(internal)? {
                    return Err((StatusCode::LOCKED, "checked out".into()));
                }
                room(e.size)?;
                return store_over(app, e.id, up, true, |_| Ok(())).map(|stored| stored.id);
            }
            Some(_) => {
                room(0)?;
                return store_beside(app, sc.drive, parent, &name, up);
            }
            None => {
                room(0)?;
                match store_as(app, sc.drive, parent, &name, up)? {
                    Ok(stored) => return Ok(stored.id),
                    Err(back) => up = back,
                }
            }
        }
    }
    Err((StatusCode::CONFLICT, "The file is being changed by someone else. Please try again.".into()))
}

/// Upload through an edit share link, with no account. A folder or library
/// link drops the file into the shared folder (or one below it); a file link
/// replaces that file, keeping the old contents as a version. Checked-out
/// files can't be replaced.
pub fn shared_upload(app: &Shared, token: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let json_err = |code: StatusCode, msg: &str| (code, axum::Json(json!({ "error": msg }))).into_response();
    let Some(sc) = link_scope(app, token) else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };
    if !sc.can_write {
        return json_err(StatusCode::FORBIDDEN, "read-only");
    }
    if body.len() > MAX_UPLOAD {
        return json_err(StatusCode::PAYLOAD_TOO_LARGE, "file too large");
    }
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).unwrap_or("application/octet-stream");
    let item = match guest_store(app, &sc, token, query, content_type, body) {
        Ok(item) => item,
        Err((code, msg)) => return json_err(code, &msg),
    };
    ask_for_approval(app, sc.drive, &[item], None);
    (StatusCode::OK, axum::Json(json!({ "id": item }))).into_response()
}

/// Download (or preview) a file reached through a share link. For a folder or
/// library share an `item` query names a file below it; for a file share it is
/// the file.
pub fn shared_download(app: &Shared, token: &str, query: &str) -> Response {
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some(sc) = link_scope(app, token) else { return nf() };
    let target = if sc.is_folder() {
        let Some(id) = query_param(query, "item").and_then(|v| v.parse::<i64>().ok()) else { return nf() };
        if !sc.reaches(app, id) {
            return nf();
        }
        match app.store.drive_item(id) {
            Ok(Some(it)) => it,
            _ => return nf(),
        }
    } else {
        match sc.root {
            Some(r) => r,
            None => return nf(),
        }
    };
    if target.kind != "file" {
        return nf();
    }
    let inline = query_param(query, "inline").is_some();
    if !inline {
        // Hidden downloads: the file can be viewed on the page only.
        if sc.opts.hide_download {
            return (StatusCode::FORBIDDEN, "Downloading is turned off for this link.").into_response();
        }
        let _ = app.store.count_link_download(token);
    }
    serve_file(app, &target, inline && inline_wanted(&target))
}

/// A link's expiry, for the guest page to say how long it stays open.
fn link_expiry(app: &Shared, token: &str) -> Option<i64> {
    if let Some(item) = app.store.item_link_item(token).ok().flatten() {
        return app.store.item_links(item).ok()?.into_iter().find(|l| l.token == token)?.expires;
    }
    let drive = app.store.library_link_drive(token).ok().flatten()?;
    app.store.library_links(drive).ok()?.into_iter().find(|l| l.token == token)?.expires
}

/// `GET /cloud/shared/{token}/zip?parent=` — a folder reached through a
/// share link, with everything in it the link reaches, as one zip archive.
pub fn shared_zip(app: &Shared, token: &str, query: &str) -> Response {
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Some(sc) = link_scope(app, token) else { return nf() };
    if !sc.is_folder() || sc.opts.upload_only {
        return nf();
    }
    if sc.opts.hide_download {
        return (StatusCode::FORBIDDEN, "Downloading is turned off for this link.").into_response();
    }
    let parent: Option<i64> = query_param(query, "parent").and_then(|v| v.parse().ok()).or(sc.root_id());
    if !sc.folder_ok(app, parent) {
        return nf();
    }
    let too_big = || (StatusCode::PAYLOAD_TOO_LARGE, "The folder is too large to download at once.").into_response();
    let view = match app.store.view(Reader::Guest, sc.drive, parent, Role::Viewer) {
        Ok(view) => view,
        Err(e) => return super::json_response(Err(internal(e))),
    };
    let mut zip = Archive::default();
    for (at, seen) in view.list.iter().enumerate() {
        if !zip.add(app, &seen.item, view.path(at)) {
            return too_big();
        }
    }
    if zip.files.is_empty() {
        return nf();
    }
    let Some(mut r) = zip_answer(zip.files) else { return too_big() };
    let _ = app.store.count_link_download(token);
    let name = match parent {
        Some(p) if Some(p) != sc.root_id() => app.store.drive_item(p).ok().flatten().map(|it| it.name).unwrap_or_else(|| sc.name.clone()),
        _ => sc.name.clone(),
    };
    let h = r.headers_mut();
    let ascii: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || " -_.()".contains(c) { c } else { '_' }).collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{ascii}.zip\"; filename*=UTF-8''{}.zip", urlencode(&name))) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

/// Percent-encode a file name for `filename*`.
pub(crate) fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

// ------------------------------------------------------------- library extras

/// The library's own share links (owners only).
pub fn library_links(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drive: i64 = query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    if !role(app, user, drive)?.can_admin() {
        return Err(forbidden());
    }
    let links = app.store.library_links(drive).map_err(internal)?;
    Ok(json!({
        "links": links.iter().map(|l| link_json(app, l)).collect::<Vec<_>>(),
        "policy": policy_json(app),
    }))
}

#[derive(Deserialize)]
struct LibraryLinkCreate {
    drive: i64,
    #[serde(flatten)]
    link: LinkSettings,
}

pub fn create_library_link(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: LibraryLinkCreate = parse(body)?;
    if app.store.drive_kind(b.drive).map_err(internal)?.as_deref() != Some("library") {
        return Err(bad("only libraries have library links"));
    }
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    let l = &b.link;
    let expires = check_link(app, true, l.write, l.upload_only, l.wanted_expiry(), l.password.as_deref())?;
    let token = app.store.create_library_link(b.drive, l.write || l.upload_only, expires, user.id).map_err(internal)?;
    app.store.set_link_password(&token, l.password.as_deref()).map_err(internal)?;
    let o = crate::library::LinkOptions { upload_only: l.upload_only, hide_download: l.hide_download && !l.upload_only, label: clean_text(&l.label, 80), note: clean_text(&l.note, 2000), downloads: 0 };
    app.store.set_link_options(&token, &o).map_err(internal)?;
    app.store.audit(&user.email, "share.link.create", &link_detail("library", b.drive, l.write, l.upload_only, l.password.as_deref()));
    Ok(json!({ "token": token, "canWrite": l.write && !l.upload_only, "uploadOnly": l.upload_only }))
}

/// A folder's permissions: whether it has its own, and its access list.
pub fn permissions(app: &Shared, user: &User, query: &str) -> ApiResult {
    let item: i64 = query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    let r = role_at(app, user, it.drive_id, Some(item))?;
    let restricted = app.store.is_restricted(item).map_err(internal)?;
    let from = app.store.restriction_of(item).map_err(internal)?.filter(|f| *f != item);
    let entries = if restricted { app.store.item_acl(item).map_err(internal)? } else { Vec::new() };
    Ok(json!({
        "restricted": restricted,
        "inheritsFrom": from.and_then(|f| app.store.drive_item(f).ok().flatten()).map(|f| json!({ "id": f.id, "name": f.name })),
        "canManage": r.can_admin(),
        "entries": entries.iter().map(|m| json!({ "id": m.user_id, "email": m.email, "name": m.name, "role": m.role })).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct Restrict {
    item: i64,
    restricted: bool,
}

/// Give a folder its own permissions or let it inherit again. Only library
/// owners and owners of the folder's access list may do this; library drives
/// only (a personal drive is shared through links).
pub fn set_restricted(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Restrict = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if app.store.drive_kind(it.drive_id).map_err(internal)?.as_deref() != Some("library") {
        return Err(bad("only library folders have their own permissions"));
    }
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_admin() {
        return Err(forbidden());
    }
    app.store.set_restricted(b.item, b.restricted).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct AclSet {
    item: i64,
    email: String,
    role: String,
}

pub fn set_permission(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: AclSet = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_admin() {
        return Err(forbidden());
    }
    if !app.store.is_restricted(b.item).map_err(internal)? {
        return Err(bad("the folder inherits its permissions"));
    }
    let role = Role::named(&b.role).ok_or_else(|| bad("no such role"))?;
    let target = app.store.user_by_email(b.email.trim()).map_err(internal)?.ok_or_else(|| bad("no such user"))?;
    let had_access = app.store.item_role(target.id, it.drive_id, Some(it.id)).map_err(internal)?.is_some();
    app.store.set_item_acl(b.item, target.id, role).map_err(internal)?;
    app.store.audit(&user.email, "share.folder.set", &format!("{} (#{}) {} {}", it.name, it.id, target.email, role.as_str()));
    if !had_access {
        let link = format!("/sharepoint/{}/{}", it.drive_id, it.id);
        let _ = app.store.add_activity(target.id, (user.id, &crate::activity::display_name(user)), "folder_access", &it.name, "", &link);
    }
    Ok(json!({ "id": target.id }))
}

#[derive(Deserialize)]
struct AclRemove {
    item: i64,
    user: i64,
}

pub fn remove_permission(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: AclRemove = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_admin() {
        return Err(forbidden());
    }
    app.store.remove_item_acl(b.item, b.user).map_err(internal)?;
    app.store.audit(&user.email, "share.folder.remove", &format!("{} (#{}) account #{}", it.name, it.id, b.user));
    Ok(json!({ "ok": true }))
}

/// Check a file out: until it is checked in, only this account can change it.
pub fn check_out(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if it.kind != "file" {
        return Err(bad("only files can be checked out"));
    }
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    app.store.check_out(it.id, user.id).map_err(|e| super::for_people(&e).map(|why| (StatusCode::LOCKED, why)).unwrap_or_else(|| internal(e)))?;
    Ok(json!({ "ok": true }))
}

/// Check a file back in. The holder can always; whoever may manage the item
/// can also discard someone else's check-out.
pub fn check_in(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ItemRef = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    let r = role_at(app, user, it.drive_id, Some(it.id))?;
    let Some(c) = app.store.checkout_of(it.id).map_err(internal)? else { return Ok(json!({ "ok": true })) };
    if c.user_id != user.id && !r.can_admin() {
        return Err(forbidden());
    }
    app.store.check_in(it.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct NewColumn {
    drive: i64,
    name: String,
    kind: String,
    #[serde(default)]
    choices: Vec<String>,
}

/// Add a metadata column to a library (library owners).
pub fn add_column(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: NewColumn = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    let id = app.store.add_drive_column(b.drive, &b.name, &b.kind, &b.choices).map_err(internal)?;
    Ok(json!({ "id": id }))
}

#[derive(Deserialize)]
struct ColumnRef {
    drive: i64,
    id: i64,
}

pub fn delete_column(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ColumnRef = parse(body)?;
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    app.store.delete_drive_column(b.drive, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct FieldSet {
    item: i64,
    column: i64,
    #[serde(default)]
    value: String,
}

/// Set one metadata value on an item (anyone who can edit it).
pub fn set_field(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: FieldSet = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    ensure_unlocked(app, user, it.id)?;
    app.store.set_item_field(it.id, b.column, &b.value).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct LibrarySettings {
    drive: i64,
    require_approval: bool,
}

/// Library settings (owners): whether changes need an owner's approval.
pub fn library_settings(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: LibrarySettings = parse(body)?;
    if app.store.drive_kind(b.drive).map_err(internal)?.as_deref() != Some("library") {
        return Err(bad("only libraries have settings"));
    }
    if !role(app, user, b.drive)?.can_admin() {
        return Err(forbidden());
    }
    app.store.set_requires_approval(b.drive, b.require_approval).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct Review {
    item: i64,
    approve: bool,
    #[serde(default)]
    note: String,
}

/// Approve or reject a waiting file (library owners). The person who submitted
/// it is told the outcome.
pub fn review(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Review = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role(app, user, it.drive_id)?.can_admin() {
        return Err(forbidden());
    }
    let before = app.store.approval_of(it.id).map_err(internal)?.ok_or_else(|| bad("nothing to approve"))?;
    app.store.review_file(it.id, user.id, b.approve, &b.note).map_err(internal)?;
    let link = format!("/sharepoint/{}{}", it.drive_id, it.parent_id.map(|p| format!("/{p}")).unwrap_or_default());
    let kind = if b.approve { "approved" } else { "rejected" };
    let _ = app.store.add_activity(before.submitted_by, (user.id, &crate::activity::display_name(user)), kind, &it.name, b.note.trim(), &link);
    Ok(json!({ "ok": true }))
}

// ------------------------------------------------------ link passwords (guests)

/// The cookie that remembers an unlocked share link in the guest's browser.
fn unlock_cookie_name(token: &str) -> String {
    format!("olk_{}", &token[..token.len().min(16)])
}

/// What the unlock cookie holds: derived from the stored password hash, so it
/// can't be made up and stops working when the password changes.
fn unlock_cookie_value(hash: &str, token: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(format!("{hash}\n{token}").as_bytes()))
}

/// Whether a guest may use a share link: it has no password, or the browser
/// holds the cookie from entering it.
pub fn link_unlocked(app: &Shared, token: &str, headers: &HeaderMap) -> bool {
    let hash = match app.store.link_password_hash(token) {
        Ok(Some(hash)) => hash,
        Ok(None) => return true,
        // Not known whether it has one: locked.
        Err(_) => return false,
    };
    let want = unlock_cookie_value(&hash, token);
    let name = unlock_cookie_name(token);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .any(|(k, v)| k == name && v == want)
}

static UNLOCK_FAILURES: std::sync::Mutex<Option<std::collections::HashMap<String, (u32, std::time::Instant)>>> = std::sync::Mutex::new(None);

/// POST /cloud/shared/{token}/unlock { password } — open a password-protected
/// share link; sets a cookie for it. Ten wrong passwords per link lock it for
/// 15 minutes.
pub fn unlock_link(app: &Shared, token: &str, body: &Bytes, secure: bool) -> Response {
    #[derive(Deserialize)]
    struct B {
        password: String,
    }
    let err = |code: StatusCode, msg: &str| (code, axum::Json(json!({ "error": msg }))).into_response();
    let Ok(b) = crate::http::json::<B>(body) else { return err(StatusCode::BAD_REQUEST, "invalid request") };
    let Ok(Some(hash)) = app.store.link_password_hash(token) else { return err(StatusCode::NOT_FOUND, "not found") };
    {
        let mut g = UNLOCK_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(Default::default);
        m.retain(|_, (_, t)| t.elapsed() < std::time::Duration::from_secs(900));
        if m.get(token).is_some_and(|(n, _)| *n >= 10) {
            return err(StatusCode::TOO_MANY_REQUESTS, "Too many wrong passwords. Try again later.");
        }
        // Counted before the check, so parallel guesses can't all get past
        // the limit; a right password takes it back.
        m.entry(token.to_string()).or_insert((0, std::time::Instant::now())).0 += 1;
    }
    if !crate::auth::verify_hash(&b.password, &hash) {
        return err(StatusCode::FORBIDDEN, "The password is not correct.");
    }
    if let Some((n, _)) = UNLOCK_FAILURES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.get_mut(token)) {
        *n = n.saturating_sub(1);
    }
    let mut r = axum::Json(json!({ "ok": true })).into_response();
    let cookie = format!(
        "{}={}; Path=/mail/api/cloud/shared/{token}; HttpOnly;{} SameSite=Strict; Max-Age=86400",
        unlock_cookie_name(token),
        unlock_cookie_value(&hash, token),
        if secure { " Secure;" } else { "" }
    );
    // The same again for the editors' connection to a file opened through the link.
    let ws = cookie.replacen(&format!("Path=/mail/api/cloud/shared/{token}"), "Path=/collab/ws", 1);
    for c in [cookie, ws] {
        if let Ok(v) = HeaderValue::from_str(&c) {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    r
}

// ------------------------------------------------------------------ favorites

#[derive(Deserialize)]
struct FavBody {
    item: i64,
    on: bool,
}

#[derive(Deserialize)]
struct ProfileBody {
    item: i64,
    /// `desktop`, `documents`, `pictures`, `music`, `videos` or
    /// `downloads`.
    #[serde(default)]
    kind: String,
    /// The computer's name.
    device: String,
    on: bool,
}

/// POST /cloud/profile-folder { item, kind, device, on } — Ondura Drive
/// reports the folder at the top of the personal drive that it backs up a
/// profile folder of this computer into (and when the backup ends).
pub fn set_profile_folder(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ProfileBody = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if app.store.role_in_drive(user.id, it.drive_id).map_err(internal)?.is_none_or(|r| !r.can_write()) {
        return Err(forbidden());
    }
    let device = clean_text(&b.device, 100);
    if device.is_empty() {
        return Err(bad("device required"));
    }
    if b.on {
        if it.kind != "folder" || it.parent_id.is_some() || !matches!(b.kind.as_str(), "desktop" | "documents" | "pictures" | "music" | "videos" | "downloads") {
            return Err(bad("not a profile folder"));
        }
        let personal = app.store.list_drives(user.id).map_err(internal)?.iter().any(|d| d.id == it.drive_id && d.kind == "personal");
        if !personal {
            return Err(bad("not a profile folder"));
        }
    }
    app.store.set_profile_folder(it.id, &device, &b.kind, b.on).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /cloud/favorite { item, on }
pub fn set_favorite(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: FavBody = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !visible(app, user, &it) {
        return Err(not_found());
    }
    app.store.set_favorite(user.id, it.id, b.on).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /cloud/favorites — the user's favorites they can still open, with
/// the drive each lives in.
pub fn favorites(app: &Shared, user: &User) -> ApiResult {
    let drives = app.store.list_drives(user.id).map_err(internal)?;
    let items = app.store.favorites(user.id).map_err(internal)?;
    Ok(json!({
        "items": items.iter().filter(|it| visible(app, user, it)).map(|it| {
            let mut v = item_json(it);
            v["favorite"] = json!(true);
            v["driveId"] = json!(it.drive_id);
            if let Some(d) = drives.iter().find(|d| d.id == it.drive_id) {
                v["driveName"] = json!(d.name);
                v["driveKind"] = json!(d.kind);
            } else {
                v["driveKind"] = json!("library");
            }
            v
        }).collect::<Vec<_>>(),
    }))
}

// ------------------------------------------------------------- saved views

/// `GET /cloud/views?drive=` — the library's shared views and the caller's own.
pub fn views(app: &Shared, user: &User, query: &str) -> ApiResult {
    let drive: i64 = super::mail_api::query_param(query, "drive").and_then(|v| v.parse().ok()).ok_or_else(|| bad("drive required"))?;
    let role = role_at(app, user, drive, None)?;
    let list = app.store.library_views(drive, user.id).map_err(internal)?;
    Ok(json!({ "views": list, "canShare": role.can_admin() }))
}

/// May the caller change this view: their own, or a shared one as library owner.
fn view_writable(app: &Shared, user: &User, v: &crate::views::View) -> Result<(), (StatusCode, String)> {
    let role = role_at(app, user, v.drive_id, None)?;
    if (v.owner_id == user.id && !v.shared) || (v.shared && role.can_admin()) {
        Ok(())
    } else {
        Err(forbidden())
    }
}

/// `POST /cloud/view` `{ id?, drive, name, shared, isDefault, spec }` — save a view.
pub fn save_view(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        id: Option<i64>,
        drive: i64,
        name: String,
        #[serde(default)]
        shared: bool,
        #[serde(default)]
        is_default: bool,
        #[serde(default)]
        spec: crate::views::ViewSpec,
    }
    let b: B = parse(body)?;
    let role = role_at(app, user, b.drive, None)?;
    if (b.shared || b.is_default) && !role.can_admin() {
        return Err((StatusCode::FORBIDDEN, "Only the library's owners can share views.".into()));
    }
    if let Some(id) = b.id {
        let v = app.store.library_view(id).map_err(internal)?.filter(|v| v.drive_id == b.drive).ok_or_else(not_found)?;
        view_writable(app, user, &v)?;
    }
    let spec = b.spec.cleaned().map_err(internal)?;
    let id = app.store.save_library_view(b.id, b.drive, user.id, crate::views::ViewMeta { name: &b.name, shared: b.shared, is_default: b.is_default }, &spec).map_err(internal)?;
    Ok(json!({ "id": id, "views": app.store.library_views(b.drive, user.id).map_err(internal)? }))
}

/// `POST /cloud/view/delete` `{ id }`
pub fn delete_view(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let v = app.store.library_view(b.id).map_err(internal)?.ok_or_else(not_found)?;
    view_writable(app, user, &v)?;
    app.store.delete_library_view(v.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// `POST /cloud/label {item, label}` — set or remove (`null`) the
/// sensitivity label of a file or folder (editors).
pub fn set_label(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        item: i64,
        label: Option<i64>,
    }
    let b: B = parse(body)?;
    let it = app.store.drive_item(b.item).map_err(internal)?.ok_or_else(not_found)?;
    if !role_at(app, user, it.drive_id, Some(it.id))?.can_write() {
        return Err(forbidden());
    }
    let label = match b.label {
        Some(id) => Some(app.store.label(id).map_err(internal)?.ok_or_else(not_found)?),
        None => None,
    };
    app.store.set_item_label(it.id, label.as_ref().map(|l| l.id), user.id).map_err(internal)?;
    app.store.audit(&user.email, "label.file", &format!("{} #{}: {}", it.name, it.id, label.as_ref().map_or("—", |l| l.name.as_str())));
    Ok(json!({ "ok": true }))
}

/// `GET /labels` — the organisation's sensitivity labels.
pub fn labels(app: &Shared) -> ApiResult {
    Ok(json!({ "labels": app.store.labels().map_err(internal)? }))
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    fn ids(v: &Value) -> Vec<i64> {
        let mut ids: Vec<i64> = v["items"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn everyone_gets_the_same_tree() {
        let (app, owner) = crate::app::App::test();
        let s = &app.store;
        let editor = s.create_user("eva@example.com", "Eva", "pw", "user").unwrap();
        let lib = s.create_library(owner.id, "Projekte").unwrap();
        s.set_drive_member(lib, editor.id, Role::Editor).unwrap();
        let a = s.create_drive_folder(lib, None, "A", owner.id).unwrap();
        let b = s.create_drive_folder(lib, Some(a), "B", owner.id).unwrap();
        let gone = s.create_drive_folder(lib, None, "Alt", owner.id).unwrap();
        let mut want = vec![a, b];
        want.push(s.create_drive_file(lib, None, "top.txt", 1, "text/plain", owner.id).unwrap());
        want.push(s.create_drive_file(lib, Some(b), "deep.txt", 1, "text/plain", owner.id).unwrap());
        s.create_drive_file(lib, Some(gone), "im-papierkorb.txt", 1, "text/plain", owner.id).unwrap();
        s.trash_item(gone, owner.id).unwrap();
        want.sort_unstable();
        let q = format!("drive={lib}");
        let tree = |who: &User| -> Value { serde_json::from_slice(&tree_text(&app, who, &q).unwrap()).unwrap() };
        assert_eq!(ids(&tree(&owner)), want);
        assert_eq!(ids(&tree(&editor)), want);
        assert_eq!(tree(&owner)["seq"], tree(&editor)["seq"]);
        // What sync clients look at.
        let first = &tree(&owner)["items"][0];
        assert_eq!((&first["kind"], &first["name"], &first["parent"]), (&json!("folder"), &json!("A"), &Value::Null));
    }
}
