//! The files over WebDAV, as the Nextcloud apps and other programs that speak
//! it see them: the personal drive at the top, and in the folder `Ondura
//! Sites` the libraries the account belongs to, together with the folders of
//! libraries it was given on their own.
//!
//! Sync clients keep a copy of all this and make it look like what they are
//! told here. That is why a failure is always told as one: what isn't in a
//! list, or "isn't there", they delete on the device ([`told`]).

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use super::{chunks, search, trashbin, versions, DAV_FILES, DAV_TRASHBIN, DAV_UPLOADS, DAV_VERSIONS, DAV_WEBDAV};
use crate::antivirus::Verdict;
use crate::app::Shared;
use crate::caldav::{requested, wants, Tag};
use crate::cloud::{effective_type, file_time, Item, Role, Way};
use crate::drive_view::Below;
use crate::filestore::New;
use crate::http::{NoRoom, Room, Taken};
use crate::store::{now, Refused, User};
use crate::webmail::drive_api::{self, ask_for_approval, ensure_nothing_closed, ensure_unlocked, file_path, if_same, Stored, Upload};
use crate::xml::escape;

/// Name of the virtual folder at the WebDAV home root that holds one folder per
/// shared library (Sites) the account belongs to. A personal item with this
/// name at the drive root is not reachable over WebDAV.
pub(super) const LIBRARIES_DIR: &str = "Ondura Sites";
/// The folder's name before 1.0.112. Requests under it still reach the
/// libraries (a client that hasn't listed the home again yet); listings
/// show only the new name.
pub(super) const OLD_LIBRARIES_DIR: &str = "SharePoint";

/// The longest question. Everything but the contents of files is short.
const MAX_ASKED: usize = 1024 * 1024;
/// The longest list, which is some fifty thousand files.
const MAX_LIST: usize = 64 * 1024 * 1024;
/// The most items one COPY makes.
const MOST_COPIED: usize = 10_000;
/// The colour of the tag on the profile folders, as Nextcloud says it: the apps
/// put the `#` in front.
const PROFILE_COLOR: &str = "0F6CBD";
/// The most properties one PROPPATCH changes.
const MOST_PROPERTIES: usize = 100;

// -------------------------------------------------------------- answers

/// Why something wasn't done.
pub(super) enum Halt {
    /// For a reason that the client is told.
    Said(Box<Response>),
    /// Because something on the server doesn't work.
    Failed(anyhow::Error),
}

pub(super) type Answer<T = Response> = Result<T, Halt>;

impl From<StatusCode> for Halt {
    fn from(code: StatusCode) -> Halt {
        Halt::Said(Box::new(code.into_response()))
    }
}

impl From<(StatusCode, String)> for Halt {
    fn from((code, text): (StatusCode, String)) -> Halt {
        if code == StatusCode::INTERNAL_SERVER_ERROR { Halt::Failed(anyhow::anyhow!(text)) } else { Halt::Said(Box::new((code, text).into_response())) }
    }
}

impl From<anyhow::Error> for Halt {
    fn from(e: anyhow::Error) -> Halt {
        match e.downcast_ref::<Refused>() {
            Some(why) if *why == crate::cloud::GONE => (StatusCode::CONFLICT, why.to_string()).into(),
            Some(why) => (StatusCode::BAD_REQUEST, why.to_string()).into(),
            None => Halt::Failed(e),
        }
    }
}

impl From<std::io::Error> for Halt {
    fn from(e: std::io::Error) -> Halt {
        Halt::Failed(e.into())
    }
}

/// What the client gets. When something couldn't be found out, that is what it
/// is told, and to come back later.
pub(super) fn told(answer: Answer) -> Response {
    let e = match answer {
        Ok(r) => return r,
        Err(Halt::Said(r)) => return *r,
        Err(Halt::Failed(e)) => e,
    };
    if e.is::<NoRoom>() {
        return crate::http::no_room();
    }
    if crate::filestore::is_full(&e) {
        return (StatusCode::INSUFFICIENT_STORAGE, "There is no room left for this on the server.").into_response();
    }
    tracing::warn!("a request to the Nextcloud interface failed: {e:#}");
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "30")], "This doesn't work right now. Please try again later.").into_response()
}

pub(super) const MULTISTATUS_OPEN: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\" xmlns:nc=\"http://nextcloud.org/ns\">";
const MULTISTATUS_CLOSE: &str = "</d:multistatus>";

pub(super) fn multistatus(responses: &str) -> Response {
    let body = format!("{MULTISTATUS_OPEN}{responses}{MULTISTATUS_CLOSE}");
    (StatusCode::MULTI_STATUS, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response()
}

/// A list that is written piece by piece. One that doesn't fit is none at
/// all: what is missing in it would be deleted on the device.
pub(super) struct List {
    out: String,
    room: Room,
}

impl List {
    pub fn new() -> List {
        List { out: MULTISTATUS_OPEN.into(), room: Room::new(usize::MAX, usize::MAX) }
    }

    pub fn push(&mut self, part: &str) -> Answer<()> {
        if self.out.len() + part.len() > MAX_LIST {
            return Err(too_long());
        }
        self.room.tell(part.len());
        if !self.room.is_left() {
            return Err(Halt::Failed(NoRoom.into()));
        }
        self.out.push_str(part);
        Ok(())
    }

    pub fn send(mut self) -> Response {
        self.out.push_str(MULTISTATUS_CLOSE);
        (StatusCode::MULTI_STATUS, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], self.out).into_response()
    }
}

pub(super) fn too_long() -> Halt {
    (StatusCode::INSUFFICIENT_STORAGE, "There is too much in this folder to list it at once.".to_string()).into()
}

/// The entry of a folder of which there is nothing to say but that it is one.
pub(super) fn collection(href: &str) -> String {
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        escape(href)
    )
}

pub(super) fn options() -> Response {
    let mut r = StatusCode::OK.into_response();
    let h = r.headers_mut();
    h.insert("DAV", HeaderValue::from_static("1, 2, 3"));
    h.insert(header::ALLOW, HeaderValue::from_static("OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, MOVE, COPY, LOCK, UNLOCK, REPORT, SEARCH"));
    h.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    r
}

pub(super) fn http_date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.format("%a, %d %b %Y %H:%M:%S GMT").to_string()).unwrap_or_default()
}

/// The type a file is reported with: what it was stored with, or by its name
/// when a client stored it without one.
pub(super) fn item_type(it: &Item) -> String {
    effective_type(&it.name, it.content_type.clone())
}

// ---------------------------------------------------------------- paths

pub(super) fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

/// The path within the files that a request path stands for, with its names
/// decoded.
fn rel_of(path: &str) -> String {
    let after = if let Some(r) = path.strip_prefix(DAV_FILES) {
        // The first one is the name of the account.
        r.split_once('/').map(|(_, rest)| rest).unwrap_or("")
    } else {
        path.strip_prefix(DAV_WEBDAV).unwrap_or("")
    };
    names(after)
}

/// The names of a path, decoded.
pub(super) fn parts(path: &str) -> Vec<String> {
    path.split('/').filter(|s| !s.is_empty()).map(super::pct_decode).collect()
}

/// The same with `/` between.
pub(super) fn names(path: &str) -> String {
    parts(path).join("/")
}

/// The same for the address in a header, which is a whole one or only a path.
fn rel_of_address(address: &str) -> String {
    let path = match address.strip_prefix("https://").or_else(|| address.strip_prefix("http://")) {
        Some(rest) => rest.find('/').map(|at| &rest[at..]).unwrap_or("/"),
        None => address,
    };
    rel_of(path.split('?').next().unwrap_or(""))
}

/// A folder in `Ondura Sites`: a library, or a folder of one that was given to
/// the account without the library.
pub(super) struct Dir {
    pub name: String,
    pub drive: i64,
    /// The folder of the library that it is, when it isn't the library.
    pub top: Option<i64>,
    pub role: Role,
}

impl Dir {
    pub fn path(&self) -> String {
        format!("{LIBRARIES_DIR}/{}", self.name)
    }

    /// The names of the way to an item from this folder on; `None` when it isn't
    /// in it.
    fn inner<'a>(&self, drive: i64, way: &'a Way) -> Option<&'a [String]> {
        let from = match self.top {
            _ if self.drive != drive => return None,
            None => 0,
            Some(top) => way.ids.iter().position(|id| *id == top)? + 1,
        };
        way.names.get(from..)
    }
}

/// The tag and the permissions that a drive is listed with, or a folder of one
/// (`top`) that is shown as if it were.
fn top_state(drive: i64, top: Option<i64>, role: Role, sum: Below) -> (String, &'static str) {
    let tag = match top {
        Some(id) => format!("\"{id}-{:x}\"", sum.print),
        None => format!("\"root-{drive}-{:x}\"", sum.print),
    };
    (tag, if role.can_write() { "GCKM" } else { "GM" })
}

/// The names of libraries (with their numbers) as folders. Those that share one
/// get their number behind it.
fn folder_names(libraries: &[(i64, &str)]) -> Vec<String> {
    let mut names: Vec<String> = libraries
        .iter()
        .map(|(_, name)| {
            let name = plain_name(name);
            let name = name.trim();
            if name.is_empty() || name == "." || name == ".." { "Library".to_string() } else { name.to_string() }
        })
        .collect();
    let mut same: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, n) in names.iter().enumerate() {
        same.entry(n.to_ascii_lowercase()).or_default().push(i);
    }
    let mut todo = Vec::new();
    same.retain(|_, who| {
        let one = who.len() == 1;
        if !one {
            todo.append(who);
        }
        one
    });
    while let Some(i) = todo.pop() {
        names[i] = format!("{} ({})", names[i], libraries[i].0);
        // Someone can have called their library just that. What is meant for
        // the one must not end up in the other.
        todo.extend(same.remove(&names[i].to_ascii_lowercase()).unwrap_or_default());
    }
    names
}

/// A name without what a path can't hold.
fn plain_name(name: &str) -> String {
    name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '-' } else { c }).collect()
}

/// Who asks, with what they reach.
pub(super) struct Ctx<'a> {
    pub app: &'a Shared,
    pub user: &'a User,
    /// The drive of the account.
    pub personal: i64,
    /// Where the addresses in answers begin.
    prefix: &'static str,
    dirs: OnceCell<Vec<Dir>>,
}

/// Where a path leads.
pub(super) enum Place {
    /// The folder with the libraries.
    Sites,
    /// Something in a drive, whether it is there or not.
    In(Target),
    /// A library or folder that isn't there for the account.
    Nowhere,
}

/// Something in a drive, or a place where there is nothing yet.
pub(super) struct Target {
    pub drive: i64,
    /// The path the account reaches it by.
    pub path: String,
    /// The top of what is shown of a drive, which can't be moved or deleted.
    top: bool,
    /// What there is on the way to it, from the top on, with itself.
    way: Vec<Item>,
    /// The names of the rest of the way, for which there is nothing.
    missing: Vec<String>,
    /// It is there, but waits for approval, and isn't shown to the account.
    hidden: bool,
    /// What the account may do with it, or in the last folder there is.
    pub role: Role,
}

impl<'a> Ctx<'a> {
    pub fn new(app: &'a Shared, user: &'a User, prefix: &'static str) -> Answer<Ctx<'a>> {
        Ok(Ctx { app, user, personal: app.store.ensure_personal_drive(user.id)?, prefix, dirs: OnceCell::new() })
    }

    /// What there is in the folder with the libraries.
    pub fn dirs(&self) -> Answer<&[Dir]> {
        if self.dirs.get().is_none() {
            let _ = self.dirs.set(self.read_dirs()?);
        }
        Ok(self.dirs.get().map(Vec::as_slice).unwrap_or_default())
    }

    fn read_dirs(&self) -> Answer<Vec<Dir>> {
        let store = &self.app.store;
        let libraries: Vec<_> = store.list_drives(self.user.id)?.into_iter().filter(|d| d.kind == "library").collect();
        let names = folder_names(&libraries.iter().map(|d| (d.id, d.name.as_str())).collect::<Vec<_>>());
        let mut taken: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
        let mut dirs: Vec<Dir> = libraries.iter().zip(names).map(|(d, name)| Dir { name, drive: d.id, top: None, role: Role::parse(&d.role) }).collect();
        let granted = store.folders_granted_to(self.user.id)?;
        let ways = store.ways(&granted.iter().map(|g| g.item_id).collect::<Vec<_>>())?;
        for g in granted {
            // With a folder it is in it can be in the recycle bin as well.
            if ways.get(&g.item_id).is_none_or(|w| w.trashed) {
                continue;
            }
            let mut name = format!("{} ({})", plain_name(&g.name), plain_name(&g.drive_name));
            while !taken.insert(name.to_ascii_lowercase()) {
                name = format!("{name} {}", g.item_id);
            }
            dirs.push(Dir { name, drive: g.drive_id, top: Some(g.item_id), role: Role::parse(&g.role) });
        }
        Ok(dirs)
    }

    /// Where a path (without the account) leads.
    pub fn locate(&self, rel: &str) -> Answer<Place> {
        let store = &self.app.store;
        let (first, rest) = rel.split_once('/').unwrap_or((rel, ""));
        let (drive, base, from, inner) = if first != LIBRARIES_DIR && first != OLD_LIBRARIES_DIR {
            (self.personal, String::new(), None, rel)
        } else if rest.is_empty() {
            return Ok(Place::Sites);
        } else {
            let (name, inner) = rest.split_once('/').unwrap_or((rest, ""));
            let Some(dir) = self.dirs()?.iter().find(|d| d.name == name) else { return Ok(Place::Nowhere) };
            let from = match dir.top {
                None => None,
                Some(top) => match store.drive_item(top)? {
                    Some(it) => Some(it),
                    None => return Ok(Place::Nowhere),
                },
            };
            (dir.drive, dir.path(), from, inner)
        };
        let above = usize::from(from.is_some());
        let way = store.way_down(drive, from, inner)?;
        let missing: Vec<String> = inner.split('/').filter(|s| !s.is_empty()).skip(way.len() - above).map(str::to_string).collect();
        // Inside a library the access can differ per folder: the last thing
        // there is on the way decides. A closed folder the account isn't on
        // the list of is treated as if it weren't there.
        let role = if drive == self.personal {
            Role::Owner
        } else {
            match store.item_role(self.user.id, drive, way.last().map(|it| it.id))? {
                Some(role) => role,
                None => return Ok(Place::Nowhere),
            }
        };
        let hidden = match way.last() {
            Some(it) if missing.is_empty() => store.hidden_until_approved(it, role)?,
            _ => false,
        };
        Ok(Place::In(Target { drive, path: join(&base, inner), top: inner.is_empty(), way, missing, hidden, role }))
    }

    /// The item with a number, if the account may open it.
    pub fn open(&self, id: i64) -> Answer<Item> {
        let it = self.app.store.drive_item(id)?.ok_or(StatusCode::NOT_FOUND)?;
        drive_api::role_at(self.app, self.user, it.drive_id, Some(id))?;
        if self.app.store.is_trashed(id)? {
            return Err(StatusCode::NOT_FOUND.into());
        }
        Ok(it)
    }

    /// The path the account reaches an item by; `None` when there is none.
    pub fn path_to(&self, drive: i64, way: &Way) -> Answer<Option<String>> {
        if drive == self.personal {
            let shown = way.names.first().is_some_and(|n| n != LIBRARIES_DIR && n != OLD_LIBRARIES_DIR);
            return Ok(shown.then(|| way.names.join("/")));
        }
        Ok(self.dirs()?.iter().find_map(|d| d.inner(drive, way).map(|inner| join(&d.path(), &inner.join("/")))))
    }

    /// The full address of a path, as answers have it.
    pub fn href(&self, path: &str, folder: bool) -> String {
        let mut href = if self.prefix == DAV_WEBDAV { DAV_WEBDAV.to_string() } else { format!("{DAV_FILES}{}", super::pct_encode_path(&self.user.email)) };
        if !path.is_empty() {
            href.push('/');
            href.push_str(&super::pct_encode_path(path));
        }
        if folder {
            href.push('/');
        }
        href
    }

    /// Where a MOVE or COPY goes: a place in a drive where the account may
    /// write.
    pub fn destination(&self, headers: &HeaderMap) -> Answer<Target> {
        let to = headers.get("Destination").and_then(|v| v.to_str().ok()).ok_or(StatusCode::BAD_REQUEST)?;
        match self.locate(&rel_of_address(to))? {
            Place::In(t) if t.role.can_write() && !t.top => Ok(t),
            Place::Nowhere => Err(StatusCode::CONFLICT.into()),
            _ => Err(StatusCode::FORBIDDEN.into()),
        }
    }
}

impl Target {
    /// The personal drive itself, which is also the WebDAV home.
    fn is_home(&self) -> bool {
        self.path.is_empty()
    }

    /// The name it has or gets.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("")
    }

    /// Whatever has the name.
    pub fn there(&self) -> Option<&Item> {
        self.way.last().filter(|_| self.missing.is_empty())
    }

    /// The item it is, `None` for a drive; "not found" for what isn't there or
    /// isn't shown. Online documents have no contents a file could have, and
    /// aren't listed either.
    pub fn found(&self) -> Answer<Option<&Item>> {
        let shown = self.missing.is_empty() && !self.hidden && self.way.last().is_none_or(|it| it.kind != "doc");
        if shown { Ok(self.way.last()) } else { Err(StatusCode::NOT_FOUND.into()) }
    }

    /// The same for something that has to be an item.
    pub fn item(&self) -> Answer<&Item> {
        self.found()?.ok_or_else(|| StatusCode::NOT_FOUND.into())
    }

    /// The folder it is in. What is missing on the way there is made, as the
    /// apps expect (photos go into folders by year and month).
    pub fn folder(&self, c: &Ctx) -> Answer<Option<i64>> {
        let Some((_, to_make)) = self.missing.split_last() else {
            return Ok(self.way.len().checked_sub(2).map(|i| self.way[i].id));
        };
        let in_the_way = || Halt::from((StatusCode::CONFLICT, "There is a file where a folder should be.".to_string()));
        if self.way.last().is_some_and(|it| it.kind != "folder") {
            return Err(in_the_way());
        }
        let mut folder = self.way.last().map(|it| it.id);
        for name in to_make {
            folder = match c.app.store.add_drive_folder(self.drive, folder, name, c.user.id)? {
                Ok(id) => Some(id),
                // Someone else was faster.
                Err((id, kind)) if kind == "folder" => Some(id),
                Err(_) => return Err(in_the_way()),
            };
        }
        Ok(folder)
    }

    /// Whether this is the item, or something in it.
    fn is_in(&self, item: &Item) -> bool {
        self.way.iter().any(|it| it.id == item.id)
    }
}

// ------------------------------------------------------------- requests

pub(super) fn handle(app: &Shared, user: &User, method: &Method, path: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    told(answer(app, user, method.as_str(), path, headers, body))
}

fn answer(app: &Shared, user: &User, m: &str, path: &str, headers: &HeaderMap, body: &Bytes) -> Answer {
    if m != "PUT" && body.len() > MAX_ASKED {
        return Err(StatusCode::PAYLOAD_TOO_LARGE.into());
    }
    let c = Ctx::new(app, user, if path.starts_with(DAV_WEBDAV) { DAV_WEBDAV } else { DAV_FILES })?;
    // Chunked uploads, the recycle bin and file versions live under their
    // own path spaces.
    if let Some(rest) = path.strip_prefix(DAV_UPLOADS) {
        return chunks::handle(&c, m, rest, headers, body);
    }
    if let Some(rest) = path.strip_prefix(DAV_TRASHBIN) {
        return trashbin::handle(&c, m, rest, headers);
    }
    if let Some(rest) = path.strip_prefix(DAV_VERSIONS) {
        return versions::handle(&c, m, rest, headers);
    }
    match m {
        "OPTIONS" => return Ok(options()),
        // SEARCH goes to the DAV root and names its scope in the body.
        "SEARCH" => return search::search(&c, body),
        _ => {}
    }
    if !path.starts_with(DAV_FILES) && !path.starts_with(DAV_WEBDAV) {
        return if m == "PROPFIND" && path.trim_end_matches('/') == "/remote.php/dav" { Ok(root(user)) } else { Err(StatusCode::NOT_FOUND.into()) };
    }
    let rel = rel_of(path);
    match m {
        // Locks are only pretended, as in Nextcloud, for clients (Finder,
        // Office over a mounted drive) that won't write without taking one.
        "LOCK" => return Ok(lock(&c, &rel, headers)),
        "UNLOCK" => return Ok(StatusCode::NO_CONTENT.into_response()),
        "REPORT" => return search::report(&c, &rel, body),
        _ => {}
    }
    let place = c.locate(&rel)?;
    let t = match (m, place) {
        ("PROPFIND", place) => return propfind(&c, place, headers, body),
        (_, Place::In(t)) => t,
        ("PROPPATCH", Place::Sites) => return proppatch(&c, &rel, None, body),
        // Nothing can be made in the folder with the libraries, or taken out.
        ("PUT" | "MKCOL" | "DELETE" | "MOVE" | "COPY", _) => return Err(StatusCode::FORBIDDEN.into()),
        _ => return Err(StatusCode::NOT_FOUND.into()),
    };
    match m {
        "GET" => get(&c, &t, headers, false),
        "HEAD" => get(&c, &t, headers, true),
        "PROPPATCH" => proppatch(&c, &rel, Some(&t), body),
        "COPY" => copy(&c, &t, headers),
        "PUT" | "MKCOL" | "DELETE" | "MOVE" if !t.role.can_write() => Err(StatusCode::FORBIDDEN.into()),
        "PUT" => put(&c, &t, &Expected::of(headers, &rel, true), headers, body),
        "MKCOL" => mkcol(&c, &t),
        "DELETE" => delete(&c, &t),
        "MOVE" => rename(&c, &t, headers),
        _ => Err(StatusCode::METHOD_NOT_ALLOWED.into()),
    }
}

/// PROPFIND of `/remote.php/dav/` itself: the collections a client can go on to.
fn root(user: &User) -> Response {
    let account = super::pct_encode_path(&user.email);
    let hrefs = ["/remote.php/dav/".to_string(), format!("{DAV_FILES}{account}/"), format!("{DAV_TRASHBIN}{account}/"), format!("{DAV_VERSIONS}{account}/")];
    multistatus(&hrefs.iter().map(|h| collection(h)).collect::<String>())
}

/// The token of a lock of ours that an `If` header names.
fn held_lock(v: &str) -> Option<String> {
    let (_, rest) = v.split_once("<opaquelocktoken:")?;
    let id = uuid::Uuid::parse_str(rest.split_once('>')?.0).ok()?;
    Some(format!("opaquelocktoken:{id}"))
}

/// A pretended LOCK: the answer a WebDAV client expects, with a fresh token,
/// but nothing is held (Ondura's check-out in the web app is the real lock).
fn lock(c: &Ctx, rel: &str, headers: &HeaderMap) -> Response {
    // A program that holds on to its lock names it in `If` and wants the same
    // one back; with another one it takes the file for lost.
    let held = headers.get("If").and_then(|v| v.to_str().ok()).and_then(held_lock);
    let token = held.unwrap_or_else(|| format!("opaquelocktoken:{}", uuid::Uuid::new_v4()));
    let said = |name: &str, otherwise: &str| escape(headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| v.len() <= 100).unwrap_or(otherwise));
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:prop xmlns:d=\"DAV:\"><d:lockdiscovery><d:activelock><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:depth>{}</d:depth><d:owner>{}</d:owner><d:timeout>{}</d:timeout><d:locktoken><d:href>{token}</d:href></d:locktoken><d:lockroot><d:href>{}</d:href></d:lockroot></d:activelock></d:lockdiscovery></d:prop>",
        said("Depth", "infinity"),
        escape(&c.user.email),
        said("Timeout", "Second-3600"),
        escape(&c.href(rel, false)),
    );
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("<{token}>")) {
        r.headers_mut().insert("Lock-Token", v);
    }
    r
}

// ------------------------------------------------------------- listings

/// The tag of a file, which is another one when its contents, its name or
/// its time are.
pub(super) fn file_tag(id: i64, mark: i64) -> String {
    format!("\"{id}-{mark}\"")
}

/// The tag of a folder, which is another one when anything in it is. `None`
/// for a folder that came after the sums were read: the next time it has one,
/// and the client looks again.
fn folder_tag(id: i64, below: Option<&Below>) -> String {
    format!("\"{id}-{:x}\"", below.map_or(0, |b| b.print))
}

/// What an entry of a listing is.
pub(super) enum What<'a> {
    /// With what is said about it: its tag, and the bytes in a folder.
    File(&'a Item),
    Folder(&'a Item, Option<&'a Below>),
    /// A drive, or a folder of one shown as if it were.
    Top { drive: i64, size: i64, tag: String, perms: &'static str },
    /// The folder with the libraries.
    Sites { tag: String },
}

/// The tag that marks a profile folder in the apps, in the language of the
/// account. Nobody can take it off.
fn profile_tag(c: &Ctx) -> anyhow::Result<String> {
    let language = c.app.store.settings(c.user.id)?.language.unwrap_or_default();
    let name = match language.as_str() {
        l if l.starts_with("de") => "Profilordner".to_string(),
        l => crate::i18n::text(crate::i18n::Ui::WebApp, l, "pfBadge").unwrap_or_else(|| "Profile folder".into()),
    };
    Ok(format!(
        "<nc:system-tags><nc:system-tag oc:can-assign=\"false\" oc:id=\"1\" oc:user-assignable=\"false\" oc:user-visible=\"true\" nc:color=\"{PROFILE_COLOR}\">{}</nc:system-tag></nc:system-tags>",
        escape(&name)
    ))
}

/// An answer with an entry for each file and folder.
pub(super) struct Listing<'a> {
    c: &'a Ctx<'a>,
    list: List,
    wanted: Option<Vec<String>>,
    favorites: HashSet<i64>,
    /// The items with a share link, by drive.
    linked: HashMap<i64, HashSet<i64>>,
    /// How much of the account's storage is left, `-3` for any amount (as
    /// Nextcloud says it).
    free: Option<i64>,
    owner: String,
    /// The backups of a computer's own folders, which stay where they are.
    profiles: HashSet<i64>,
    /// The tag they have in the apps.
    profile_tag: String,
}

impl<'a> Listing<'a> {
    /// `wanted`: what the client asked for, `None` for everything. Only what
    /// takes long to find out is left out when it didn't.
    pub fn new(c: &'a Ctx<'a>, wanted: Option<Vec<String>>) -> Answer<Listing<'a>> {
        let owner = format!("<oc:owner-id>{}</oc:owner-id><oc:owner-display-name>{}</oc:owner-display-name>", escape(&c.user.email), escape(&c.user.name));
        let favorites = c.app.store.favorite_ids(c.user.id)?.into_iter().collect();
        let profiles: HashSet<i64> = c.app.store.profile_folders(c.personal)?.into_keys().collect();
        let profile_tag = if profiles.is_empty() { String::new() } else { profile_tag(c)? };
        Ok(Listing { c, list: List::new(), wanted, favorites, linked: HashMap::new(), free: None, owner, profiles, profile_tag })
    }

    fn is_linked(&mut self, it: &Item) -> Answer<bool> {
        if !self.linked.contains_key(&it.drive_id) {
            self.linked.insert(it.drive_id, self.c.app.store.linked_items(it.drive_id)?);
        }
        Ok(self.linked.get(&it.drive_id).is_some_and(|l| l.contains(&it.id)))
    }

    fn free(&mut self) -> Answer<i64> {
        if let Some(free) = self.free {
            return Ok(free);
        }
        let quota = self.c.user.quota;
        let free = if quota > 0 { (quota - self.c.app.store.drive_total_size(self.c.personal)?).max(0) } else { -3 };
        self.free = Some(free);
        Ok(free)
    }

    /// Adds what is reached by `path`, where the account's role is `role`.
    /// Besides what WebDAV defines an entry has the properties the Nextcloud
    /// apps look at: ids, permissions, size, favorite, preview, owner.
    pub fn add(&mut self, path: &str, what: &What, role: Role) -> Answer<()> {
        let write = role.can_write();
        let (it, folder) = match what {
            What::File(it) => (Some(*it), false),
            What::Folder(it, _) => (Some(*it), true),
            _ => (None, true),
        };
        let tag = match what {
            What::File(it) => file_tag(it.id, it.mark),
            What::Folder(it, below) => folder_tag(it.id, *below),
            What::Top { tag, .. } | What::Sites { tag } => tag.clone(),
        };
        let profile = folder && it.is_some_and(|i| self.profiles.contains(&i.id));
        let perms = match what {
            // Without "delete", "rename" and "move" the apps don't offer them, and
            // a sync client brings the folder back when it is gone on the device.
            What::Folder(..) if profile && write => "RGCK",
            What::File(_) => if write { "RGDNVW" } else { "G" },
            What::Folder(..) => if write { "RGDNVCK" } else { "G" },
            What::Top { perms, .. } => perms,
            What::Sites { .. } => "GM",
        };
        let mut p = format!(
            "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:getlastmodified>{}</d:getlastmodified><d:getetag>{}</d:getetag>",
            escape(&self.c.href(path, folder)),
            http_date(it.map_or_else(now, |i| i.updated)),
            escape(&tag),
        );
        p.push_str(if folder { "<d:resourcetype><d:collection/></d:resourcetype>" } else { "<d:resourcetype/>" });
        let size = match what {
            What::File(it) => {
                p.push_str(&format!("<d:getcontentlength>{}</d:getcontentlength><d:getcontenttype>{}</d:getcontenttype>", it.size, escape(&item_type(it))));
                Some(it.size)
            }
            What::Folder(_, below) => Some(below.map_or(0, |b| b.size)),
            What::Top { size, .. } => Some(*size),
            What::Sites { .. } => None,
        };
        if let Some(size) = size {
            p.push_str(&format!("<oc:size>{size}</oc:size>"));
        }
        let (drive, inside) = match what {
            What::Folder(it, below) => (Some(it.drive_id), below.map_or(0, |b| b.size)),
            What::Top { drive, size, .. } => (Some(*drive), *size),
            _ => (None, 0),
        };
        if let Some(drive) = drive {
            if wants(&self.wanted, "quota-used-bytes") {
                // What is in the recycle bin counts for the whole.
                let used = if path.is_empty() { self.c.app.store.drive_total_size(drive)? } else { inside };
                p.push_str(&format!("<d:quota-used-bytes>{used}</d:quota-used-bytes>"));
            }
            if wants(&self.wanted, "quota-available-bytes") {
                let free = if drive == self.c.personal { self.free()? } else { -3 };
                p.push_str(&format!("<d:quota-available-bytes>{free}</d:quota-available-bytes>"));
            }
        }
        p.push_str(&format!("<oc:permissions>{perms}</oc:permissions>"));
        match it {
            Some(i) => p.push_str(&format!(
                "<oc:id>{}</oc:id><oc:fileid>{}</oc:fileid><d:displayname>{}</d:displayname><oc:favorite>{}</oc:favorite><nc:has-preview>{}</nc:has-preview>",
                i.id,
                i.id,
                escape(&i.name),
                u8::from(self.favorites.contains(&i.id)),
                crate::thumbs::has_preview(self.c.app, i),
            )),
            None => p.push_str("<oc:favorite>0</oc:favorite><nc:has-preview>false</nc:has-preview>"),
        }
        p.push_str(&self.owner);
        // Shared by a public link (Nextcloud's share type 3): the apps show the share icon.
        let linked = match it {
            Some(i) => self.is_linked(i)?,
            None => false,
        };
        p.push_str(if linked { "<oc:share-types><oc:share-type>3</oc:share-type></oc:share-types>" } else { "<oc:share-types/>" });
        if profile {
            p.push_str(&self.profile_tag);
        }
        p.push_str("</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>");
        self.list.push(&p)
    }

    pub fn send(self) -> Response {
        self.list.send()
    }
}

/// What is in each of the libraries, and the folder that holds them.
fn sites<'a>(c: &'a Ctx) -> Answer<(What<'static>, Vec<(&'a Dir, Below)>)> {
    let mut dirs = Vec::new();
    let mut tag = Tag::new("libs");
    for d in c.dirs()? {
        let sum = c.app.store.sum(c.user.id, d.drive, d.top, d.role)?;
        let (state, perms) = top_state(d.drive, d.top, d.role, sum);
        tag.add(&d.name, &format!("\n{state}{perms}\n"));
        dirs.push((d, sum));
    }
    Ok((What::Sites { tag: tag.done() }, dirs))
}

fn propfind(c: &Ctx, place: Place, headers: &HeaderMap, body: &Bytes) -> Answer {
    let deep = crate::caldav::depth(headers) > 0;
    let mut out = Listing::new(c, requested(body))?;
    let t = match place {
        Place::Nowhere => return Err(StatusCode::NOT_FOUND.into()),
        Place::Sites => {
            let (folder, dirs) = sites(c)?;
            out.add(LIBRARIES_DIR, &folder, Role::Viewer)?;
            for (d, sum) in dirs.iter().filter(|_| deep) {
                let (tag, perms) = top_state(d.drive, d.top, d.role, *sum);
                out.add(&d.path(), &What::Top { drive: d.drive, size: sum.size, tag, perms }, d.role)?;
            }
            return Ok(out.send());
        }
        Place::In(t) => t,
    };
    let it = t.found()?;
    if let Some(file) = it.filter(|it| it.kind != "folder") {
        out.add(&t.path, &What::File(file), t.role)?;
        return Ok(out.send());
    }
    // The sums before the items: a change in between is then news the next
    // time.
    let folder = it.map(|f| f.id);
    let (sum, folders) = if deep { c.app.store.below(c.user.id, t.drive, folder, t.role)? } else { (c.app.store.sum(c.user.id, t.drive, folder, t.role)?, HashMap::new()) };
    let mut libraries = None;
    let what = match it {
        Some(f) => What::Folder(f, Some(&sum)),
        None => {
            let (tag, perms) = top_state(t.drive, None, t.role, sum);
            if t.is_home() {
                let mut all = Tag::new("home");
                all.add("", &tag);
                // A folder that is locked or released is news as well: the
                // clients look at its permissions only then.
                let mut locked: Vec<i64> = out.profiles.iter().copied().collect();
                locked.sort_unstable();
                for id in locked {
                    all.add("\nprofile", &id.to_string());
                }
                let (sites, dirs) = sites(c)?;
                if let (What::Sites { tag }, false) = (&sites, dirs.is_empty()) {
                    all.add(LIBRARIES_DIR, tag);
                    libraries = Some(sites);
                }
                What::Top { drive: t.drive, size: sum.size, tag: all.done(), perms: "RGDNVCK" }
            } else {
                What::Top { drive: t.drive, size: sum.size, tag, perms }
            }
        }
    };
    out.add(&t.path, &what, t.role)?;
    if deep {
        let inside = c.app.store.seen_in(c.user.id, t.drive, folder, t.role)?;
        // A name leads to the oldest item that has it; the others can't be
        // reached.
        let mut oldest: HashMap<&str, i64> = HashMap::new();
        for (it, _) in &inside.items {
            oldest.entry(&it.name).and_modify(|id| *id = it.id.min(*id)).or_insert(it.id);
        }
        for (it, role) in &inside.items {
            let reserved = t.is_home() && (it.name == LIBRARIES_DIR || it.name == OLD_LIBRARIES_DIR);
            if reserved || it.kind == "doc" || oldest.get(it.name.as_str()) != Some(&it.id) {
                continue;
            }
            let what = if it.kind == "folder" { What::Folder(it, folders.get(&it.id)) } else { What::File(it) };
            out.add(&join(&t.path, &it.name), &what, *role)?;
        }
        if let Some(sites) = libraries {
            out.add(LIBRARIES_DIR, &sites, Role::Viewer)?;
        }
    }
    Ok(out.send())
}

// ----------------------------------------------------------- properties

/// The properties a PROPPATCH sets (with their value) or removes, each once:
/// the last one counts.
fn patched(body: &[u8]) -> Answer<Vec<(String, Option<String>)>> {
    let bad = || Halt::from(StatusCode::BAD_REQUEST);
    let doc = crate::xml::Node::parse(&String::from_utf8_lossy(body)).map_err(|_| bad())?;
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for op in doc.find("propertyupdate").into_iter().flat_map(|u| &u.children) {
        let set = match op.name.as_str() {
            "set" => true,
            "remove" => false,
            _ => continue,
        };
        for p in op.children_named("prop").flat_map(|p| &p.children) {
            // The name is repeated in the answer.
            let plain = p.name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') && p.name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
            if !plain || p.name.len() > 100 {
                return Err(bad());
            }
            let value = set.then(|| p.text.trim().to_string());
            if let Some(there) = out.iter_mut().find(|(name, _)| *name == p.name) {
                there.1 = value;
            } else if out.len() < MOST_PROPERTIES {
                out.push((p.name.clone(), value));
            } else {
                return Err(bad());
            }
        }
    }
    Ok(out)
}

/// A time a client sends for `lastmodified`: Unix seconds or an HTTP date.
pub(super) fn parse_time(v: &str) -> Option<i64> {
    v.parse()
        .ok()
        .or_else(|| chrono::DateTime::parse_from_rfc2822(v).ok().map(|d| d.timestamp()))
        .or_else(|| chrono::DateTime::parse_from_rfc3339(v).ok().map(|d| d.timestamp()))
}

/// PROPPATCH: marking an item as a favorite (as the apps' star does) and
/// setting its modification time are kept; other properties are accepted
/// and ignored. `t` is `None` for the folder with the libraries.
fn proppatch(c: &Ctx, rel: &str, t: Option<&Target>, body: &[u8]) -> Answer {
    let it = match t {
        Some(t) => t.found()?,
        None => None,
    };
    let write = t.is_some_and(|t| t.role.can_write());
    let (mut kept, mut refused) = (String::new(), String::new());
    for (name, value) in patched(body)? {
        let ok = match (name.as_str(), it, &value) {
            ("favorite", Some(it), _) => {
                c.app.store.set_favorite(c.user.id, it.id, value.is_some_and(|v| v != "0" && !v.is_empty()))?;
                true
            }
            ("lastmodified" | "getlastmodified", Some(it), Some(v)) => match parse_time(v).and_then(file_time) {
                Some(time) if write && !c.app.store.locked_for(it.id, Some(c.user.id))? => {
                    c.app.store.set_item_mtime(it.id, time)?;
                    true
                }
                _ => false,
            },
            _ => true,
        };
        let ns = match name.as_str() {
            "favorite" | "tags" => "oc",
            "creation_time" | "upload_time" | "hidden" => "nc",
            _ => "d",
        };
        (if ok { &mut kept } else { &mut refused }).push_str(&format!("<{ns}:{name}/>"));
    }
    let mut parts = format!("<d:response><d:href>{}</d:href>", escape(&c.href(rel, false)));
    for (props, status) in [(kept, "200 OK"), (refused, "403 Forbidden")] {
        if !props.is_empty() {
            parts.push_str(&format!("<d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 {status}</d:status></d:propstat>"));
        }
    }
    parts.push_str("</d:response>");
    Ok(multistatus(&parts))
}

// ------------------------------------------------------------- contents

/// The byte range a `Range` header asks for, as `(start, end)` inclusive,
/// within a file of `len` bytes: `None` for no (usable) range header, an
/// error for a range outside the file. One range only, as clients send it.
fn byte_range(headers: &HeaderMap, len: u64) -> Option<Result<(u64, u64), ()>> {
    let v = headers.get(header::RANGE)?.to_str().ok()?.trim();
    let spec = v.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let range = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(Err(()));
        }
        (len.saturating_sub(n), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(len.saturating_sub(1)) };
        if start >= len || end < start {
            return Some(Err(()));
        }
        (start, end)
    };
    Some(Ok(range))
}

fn get(c: &Ctx, t: &Target, headers: &HeaderMap, head_only: bool) -> Answer {
    let it = t.item()?;
    if it.kind != "file" {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let tag = file_tag(it.id, it.mark);
    let told = |mut r: Response| {
        for (name, value) in [("ETag", tag.as_str()), ("OC-ETag", &tag), ("Last-Modified", &http_date(it.updated)), ("OC-FileId", &it.id.to_string())] {
            put_header(&mut r, name, value);
        }
        r
    };
    // What the client has already isn't sent again. Only the tag says so, not
    // `If-Modified-Since`: a file has the date of the device it comes from, and
    // a later version may have an earlier one.
    if !(Expected { these: None, not_these: tags(headers, "If-None-Match") }).is(Some(it)) {
        let mut r = told(StatusCode::NOT_MODIFIED.into_response());
        if head_only {
            // The length of the file; without it the answer would say 0.
            r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(it.size));
        }
        return Ok(r);
    }
    // A file whose contents can't be read isn't an empty one: that would be
    // stored over the copy on the device.
    let path = file_path(c.app, t.drive, it.id);
    let unread = |e: std::io::Error| anyhow::Error::from(e).context(format!("the contents of the file {} in the drive {}", it.id, t.drive));
    let len = std::fs::metadata(&path).map_err(unread)?.len();
    let mut r = if head_only {
        StatusCode::OK.into_response()
    } else {
        // A part of the file: media players seek this way, and interrupted
        // downloads resume. When it was changed meanwhile (`If-Range` names
        // another version), all of it is sent: a new end behind an old start
        // would be a broken file.
        let same = headers.get(header::IF_RANGE).is_none_or(|v| *v == *tag);
        match byte_range(headers, len).filter(|_| same) {
            None => {
                let (body, len) = crate::filebody::whole(&path).map_err(unread)?;
                let mut r = body.into_response();
                r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
                r
            }
            Some(Ok((start, end))) => {
                let body = crate::filebody::part(&path, start, end - start + 1).map_err(unread)?;
                let mut r = (StatusCode::PARTIAL_CONTENT, body).into_response();
                r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
                put_header(&mut r, "Content-Range", &format!("bytes {start}-{end}/{len}"));
                r
            }
            Some(Err(())) => {
                let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                put_header(&mut r, "Content-Range", &format!("bytes */{len}"));
                return Ok(r);
            }
        }
    };
    r = told(r);
    let h = r.headers_mut();
    if head_only {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&item_type(it)).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // A file opened in a browser never runs script in this origin.
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    Ok(r)
}

fn put_header(r: &mut Response, name: &'static str, value: &str) {
    if let (Ok(name), Ok(value)) = (header::HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
        r.headers_mut().insert(name, value);
    }
}

/// Which file a client means to replace: the one it knows (`If-Match`, or `If`
/// as Nextcloud's desktop client puts it), or none at all (`If-None-Match: *`).
/// What someone else stored since then isn't replaced by accident.
pub(super) struct Expected {
    these: Option<Vec<String>>,
    not_these: Vec<String>,
}

impl Expected {
    /// `rel` is the file as the client calls it, `asked` whether the request
    /// is about it (and not about the pieces of an upload).
    fn of(headers: &HeaderMap, rel: &str, asked: bool) -> Expected {
        let matching = tags(headers, "If-Match");
        let these = if !asked || matching.is_empty() { headers.get("If").and_then(|v| v.to_str().ok()).and_then(|v| tags_of_if(v, rel, asked)) } else { Some(matching) };
        Expected { these, not_these: if asked { tags(headers, "If-None-Match") } else { Vec::new() } }
    }

    fn is(&self, there: Option<&Item>) -> bool {
        let tag = there.map(|it| bare(&file_tag(it.id, it.mark)));
        let among = |tags: &[String]| tag.as_ref().is_some_and(|tag| tags.iter().any(|t| t == "*" || t == tag));
        self.these.as_deref().is_none_or(among) && !among(&self.not_these)
    }
}

/// The tags in a header such as `If-Match`.
fn tags(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(bare).filter(|t| !t.is_empty()).collect()
}

/// A tag without quotes, and without what a proxy that packs answers adds.
fn bare(tag: &str) -> String {
    let tag = tag.trim();
    let tag = tag.strip_prefix("W/").unwrap_or(tag).trim_matches('"');
    tag.strip_suffix("-gzip").unwrap_or(tag).to_string()
}

/// The tags an `If` header (RFC 4918, 10.4) names for the file `rel`; `None`
/// when it says nothing about that. Locks are only pretended, so their tokens
/// don't count, and neither does what a file must not be.
fn tags_of_if(v: &str, rel: &str, mut about: bool) -> Option<Vec<String>> {
    let mut tags = Vec::new();
    let mut rest = v;
    while let Some(at) = rest.find(['<', '(']) {
        let resource = rest[at..].starts_with('<');
        let (inner, after) = rest[at + 1..].split_once(if resource { '>' } else { ')' })?;
        if resource {
            about = rel_of_address(inner) == rel;
        } else if about {
            if inner.trim_start().get(..3).is_some_and(|n| n.eq_ignore_ascii_case("not")) {
                return None;
            }
            tags.extend(inner.split('[').skip(1).filter_map(|t| t.split_once(']')).map(|(t, _)| bare(t)));
        }
        rest = after;
    }
    (!tags.is_empty()).then_some(tags)
}

/// Whether `size` bytes may be stored under a name that `there` has now.
fn may_store(c: &Ctx, drive: i64, size: i64, expected: &Expected, there: Option<&Item>) -> Result<(), (StatusCode, String)> {
    if let Some(it) = there {
        if it.kind != "file" {
            return Err((StatusCode::METHOD_NOT_ALLOWED, "There is something else with this name.".into()));
        }
        ensure_unlocked(c.app, c.user, it.id)?;
    }
    if_same(expected.is(there))?;
    if !c.app.store.fits(drive, there.map_or(0, |it| it.size), size).map_err(crate::webmail::internal)? {
        return Err((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".into()));
    }
    Ok(())
}

/// The time a file has on the device it comes from.
fn device_time(headers: &HeaderMap) -> Option<i64> {
    headers.get("X-OC-Mtime").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok()).and_then(file_time)
}

/// Stores a file at a place that `Ctx::destination` or the request itself named.
/// `make` gets what is to be stored, once it is clear that it may be.
pub(super) fn store(c: &Ctx, t: &Target, size: i64, kind: &str, expected: &Expected, headers: &HeaderMap, make: impl FnOnce() -> Answer<New>) -> Answer {
    if t.top {
        return Err(StatusCode::CONFLICT.into());
    }
    let may = |there: Option<&Item>| may_store(c, t.drive, size, expected, there);
    may(t.there())?;
    let new = make()?;
    let folder = t.folder(c)?;
    let time = device_time(headers);
    let stored = drive_api::store_under(c.app, t.drive, folder, t.name(), Upload { new, content_type: kind, by: c.user.id.into(), time }, may)?;
    ask_for_approval(c.app, t.drive, &[stored.id], Some(c.user));
    let Stored { id, mark, new } = stored;
    let mut r = (if new { StatusCode::CREATED } else { StatusCode::NO_CONTENT }).into_response();
    let tag = file_tag(id, mark);
    for (name, value) in [("ETag", tag.as_str()), ("OC-ETag", &tag), ("OC-FileId", &id.to_string())] {
        put_header(&mut r, name, value);
    }
    if time.is_some() {
        put_header(&mut r, "X-OC-MTime", "accepted");
    }
    Ok(r)
}

/// The type a file comes with.
fn content_type(headers: &HeaderMap) -> &str {
    headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).unwrap_or("application/octet-stream")
}

fn put(c: &Ctx, t: &Target, expected: &Expected, headers: &HeaderMap, body: &Bytes) -> Answer {
    store(c, t, i64::try_from(body.len()).unwrap_or(i64::MAX), content_type(headers), expected, headers, || {
        checked(c, t.name(), body)?;
        Ok(New::of(&drive_api::drive_dir(c.app, t.drive), body)?)
    })
}

/// The files that are being received ([`put_large`]), by account: how many and
/// how large. They count as stored, otherwise many at once could pass the
/// limit of the account.
static ARRIVING: LazyLock<Mutex<HashMap<i64, (usize, i64)>>> = LazyLock::new(Mutex::default);
/// The most of them for one account.
const MOST_ARRIVING: usize = 16;

/// One of them.
struct Coming {
    account: i64,
    size: i64,
}

impl Coming {
    fn begin(account: i64) -> Answer<Coming> {
        let mut all = ARRIVING.lock().unwrap_or_else(|e| e.into_inner());
        let its = all.entry(account).or_default();
        if its.0 >= MOST_ARRIVING {
            return Err(Halt::Said(Box::new(crate::http::no_room())));
        }
        its.0 += 1;
        Ok(Coming { account, size: 0 })
    }

    /// `n` more bytes are coming. Returns how much that is of all of them.
    fn grow(&mut self, n: i64) -> i64 {
        let mut all = ARRIVING.lock().unwrap_or_else(|e| e.into_inner());
        let its = all.entry(self.account).or_default();
        self.size = self.size.saturating_add(n);
        its.1 = its.1.saturating_add(n);
        its.1
    }
}

impl Drop for Coming {
    fn drop(&mut self) {
        let mut all = ARRIVING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(its) = all.get_mut(&self.account) {
            its.0 -= 1;
            its.1 = its.1.saturating_sub(self.size);
            if its.0 == 0 {
                all.remove(&self.account);
            }
        }
    }
}

/// How much comes without a length before the storage limit is looked at again.
const UNSAID: i64 = 16 << 20;

/// PUT of a file that is too large to be kept in memory, or that doesn't say
/// how large it is. Programs other than the Nextcloud apps send a file in one
/// piece, so it goes to the disk while it comes. Whether it may be stored is
/// found out before that.
pub(super) async fn put_large(app: &Shared, user: &User, path: &str, headers: &HeaderMap, mut body: crate::http::Incoming<'_>) -> Answer {
    let prefix = if path.starts_with(DAV_WEBDAV) { DAV_WEBDAV } else { DAV_FILES };
    let rel = rel_of(path);
    let expected = Expected::of(headers, &rel, true);
    let too_much = || Halt::from((StatusCode::INSUFFICIENT_STORAGE, "Not enough storage.".to_string()));
    let said = body.length().map(|n| i64::try_from(n).unwrap_or(i64::MAX));
    let target = |c: &Ctx| match c.locate(&rel)? {
        Place::In(t) if t.role.can_write() => Ok(t),
        _ => Err(Halt::from(StatusCode::FORBIDDEN)),
    };
    let mut coming = Coming::begin(user.id)?;
    let (drive, old, mut file) = crate::blocking(|| {
        let c = Ctx::new(app, user, prefix)?;
        let t = target(&c)?;
        if t.top {
            return Err(StatusCode::CONFLICT.into());
        }
        may_store(&c, t.drive, coming.grow(said.unwrap_or(0)), &expected, t.there())?;
        let file = New::arriving(&drive_api::drive_dir(app, t.drive), said.and_then(|n| u64::try_from(n).ok()))?;
        Ok::<_, Halt>((t.drive, t.there().map_or(0, |it| it.size), file))
    })?;
    let mut allowed = said.unwrap_or(0);
    let mut size = 0i64;
    while let Some(chunk) = body.next().await.map_err(Halt::Said)? {
        size = size.saturating_add(i64::try_from(chunk.len()).unwrap_or(i64::MAX));
        if said.is_none() && size > allowed {
            let more = (size - allowed).max(UNSAID);
            allowed += more;
            let all = coming.grow(more);
            // Of what was made room for only what is there counts.
            if !crate::blocking(|| app.store.fits(drive, old, all - (allowed - size)))? {
                return Err(too_much());
            }
        }
        crate::blocking(|| file.add(&chunk))?;
    }
    let Some(_seen_through) = body.busy() else { return Err(Halt::Said(Box::new(crate::http::no_room()))) };
    crate::blocking(|| {
        let new = file.done()?;
        let c = Ctx::new(app, user, prefix)?;
        let t = target(&c)?;
        // Its folder can have gone to another drive meanwhile.
        if t.drive != drive {
            return Err(StatusCode::CONFLICT.into());
        }
        store(&c, &t, new.size(), content_type(headers), &expected, headers, || {
            look_into(&c, t.name(), &new)?.refuses_file().map_err(|why| (StatusCode::FORBIDDEN, why))?;
            Ok(new)
        })
    })
}

/// Checks contents on the disk for viruses, when they aren't too large for that.
pub(super) fn look_into(c: &Ctx, name: &str, new: &New) -> Answer<Verdict> {
    if new.size() > i64::from(c.app.antivirus().max_mb) * 1024 * 1024 {
        return Ok(Verdict::Pass);
    }
    let _room = Taken::of(new.size()).ok_or_else(|| anyhow::Error::from(NoRoom))?;
    Ok(crate::antivirus::check_new(c.app, &c.user.email, name, &new.contents()?))
}

/// Refuses a file with a virus.
pub(super) fn checked(c: &Ctx, name: &str, data: &[u8]) -> Answer<()> {
    crate::antivirus::check_file(c.app, &c.user.email, name, data).map_err(|why| (StatusCode::FORBIDDEN, why).into())
}

/// Stores an upload that came in pieces: `make` puts them together.
pub(super) fn store_joined(c: &Ctx, size: i64, headers: &HeaderMap, make: impl FnOnce(&Path, &str) -> Answer<New>) -> Answer {
    let t = c.destination(headers)?;
    let rel = headers.get("Destination").and_then(|v| v.to_str().ok()).map(rel_of_address).unwrap_or_default();
    // Pieces come without a type: the name decides, as in Nextcloud.
    let kind = crate::cloud::type_for_name(t.name()).unwrap_or("application/octet-stream");
    store(c, &t, size, kind, &Expected::of(headers, &rel, false), headers, || make(&drive_api::drive_dir(c.app, t.drive), t.name()))
}

// -------------------------------------------------- folders, moves, copies

fn mkcol(c: &Ctx, t: &Target) -> Answer {
    let taken = || Halt::from(StatusCode::METHOD_NOT_ALLOWED);
    if t.top || t.there().is_some() {
        return Err(taken());
    }
    let folder = t.folder(c)?;
    match c.app.store.add_drive_folder(t.drive, folder, t.name(), c.user.id)? {
        Ok(_) => Ok(StatusCode::CREATED.into_response()),
        Err(_) => Err(taken()),
    }
}

/// DELETE moves the item to the drive's recycle bin, like the webmail does, so
/// a deletion made on a synced device can be undone.
fn delete(c: &Ctx, t: &Target) -> Answer {
    if t.top {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let it = t.item()?;
    may_go(c, it)?;
    c.app.store.trash_item(it.id, c.user.id)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Refuses to delete what someone else is working on, what holds something
/// closed to the account, and the backup of a computer's own folders, which
/// would be emptied there as well.
fn may_go(c: &Ctx, it: &Item) -> Result<(), (StatusCode, String)> {
    ensure_unlocked(c.app, c.user, it.id)?;
    stays(c, it)?;
    ensure_nothing_closed(c.app, c.user, it)
}

/// Refuses to delete, rename or move the backup of a computer's own folder: the
/// apps are told that they may not (`403`).
fn stays(c: &Ctx, it: &Item) -> Result<(), (StatusCode, String)> {
    drive_api::guard_profile(c.app, it, false).map_err(|(code, why)| (if code == StatusCode::CONFLICT { StatusCode::FORBIDDEN } else { code }, why))
}

/// What a MOVE or COPY replaces. It goes to the recycle bin under the same rules
/// as when it is deleted, and comes back when the rest doesn't work out.
struct Replaced<'a> {
    c: &'a Ctx<'a>,
    item: Option<i64>,
}

impl<'a> Replaced<'a> {
    fn at(c: &'a Ctx, t: &Target, headers: &HeaderMap) -> Answer<Replaced<'a>> {
        let Some(it) = t.there() else { return Ok(Replaced { c, item: None }) };
        if headers.get("Overwrite").and_then(|v| v.to_str().ok()).is_some_and(|v| v.trim().eq_ignore_ascii_case("f")) {
            return Err(StatusCode::PRECONDITION_FAILED.into());
        }
        // It isn't listed, so nobody can mean to replace it.
        if it.kind == "doc" {
            return Err((StatusCode::FORBIDDEN, "There is an online document with this name.".to_string()).into());
        }
        may_go(c, it)?;
        c.app.store.trash_item(it.id, c.user.id)?;
        Ok(Replaced { c, item: Some(it.id) })
    }

    /// The answer once something else has the place.
    fn done(mut self) -> Response {
        (if self.item.take().is_some() { StatusCode::NO_CONTENT } else { StatusCode::CREATED }).into_response()
    }
}

impl Drop for Replaced<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.item
            && let Err(e) = self.c.app.store.restore_item(id)
        {
            tracing::error!("the item {id} stays in the recycle bin although nothing took its place: {e:#}");
        }
    }
}

/// MOVE within a drive, or between drives (the personal drive and a library, or
/// two libraries). A replaced destination goes to its drive's recycle bin.
fn rename(c: &Ctx, src: &Target, headers: &HeaderMap) -> Answer {
    let store = &c.app.store;
    if src.top {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let it = src.item()?;
    ensure_unlocked(c.app, c.user, it.id)?;
    stays(c, it)?;
    let dst = c.destination(headers)?;
    if dst.is_in(it) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let elsewhere = dst.drive != src.drive;
    if elsewhere {
        // Another drive doesn't keep the permissions of the folders in it.
        ensure_nothing_closed(c.app, c.user, it)?;
        if !store.fits(dst.drive, 0, store.subtree_file_size(it.id)?)? {
            return Err(StatusCode::INSUFFICIENT_STORAGE.into());
        }
    }
    let folder = dst.folder(c)?;
    let replaced = Replaced::at(c, &dst, headers)?;
    if elsewhere {
        let files = store.move_to_drive(it.id, dst.drive, folder, dst.name(), c.user.id)?;
        for f in &files {
            drive_api::move_item_disk(c.app, src.drive, dst.drive, *f);
        }
        ask_for_approval(c.app, dst.drive, &files, Some(c.user));
    } else {
        store.relocate_item(it.id, folder, dst.name(), c.user.id)?;
    }
    Ok(replaced.done())
}

/// What a COPY has made so far; gone again when the rest doesn't work out.
struct Made<'a> {
    c: &'a Ctx<'a>,
    drive: i64,
    top: Option<i64>,
}

impl Drop for Made<'_> {
    fn drop(&mut self) {
        let Some(top) = self.top else { return };
        match self.c.app.store.delete_drive_item(top) {
            Ok(files) => files.into_iter().for_each(|f| drive_api::purge_item_disk(self.c.app, self.drive, f)),
            Err(e) => tracing::error!("the unfinished copy {top} wasn't removed: {e:#}"),
        }
    }
}

/// COPY a file, or a folder with everything in it, within a drive or to
/// another one. A replaced destination goes to its drive's recycle bin, as
/// with MOVE. Online documents and what the account can't see are left out.
fn copy(c: &Ctx, src: &Target, headers: &HeaderMap) -> Answer {
    let store = &c.app.store;
    let it = src.found()?.ok_or(StatusCode::FORBIDDEN)?;
    let dst = c.destination(headers)?;
    if dst.is_in(it) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    // Read before anything is replaced: it can be in what goes.
    let inside = match it.kind.as_str() {
        "folder" if headers.get("Depth").is_none_or(|d| d.as_bytes() != b"0") => Some(store.view(c.user.id, src.drive, Some(it.id), src.role)?),
        _ => None,
    };
    let list = inside.as_ref().map(|v| v.list.as_slice()).unwrap_or_default();
    if list.len() > MOST_COPIED {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "There is too much in this folder to copy it at once.".to_string()).into());
    }
    let size = list.iter().map(|s| &s.item).chain([it]).filter(|i| i.kind == "file").fold(0i64, |n, i| n.saturating_add(i.size));
    if !store.fits(dst.drive, 0, size)? {
        return Err(StatusCode::INSUFFICIENT_STORAGE.into());
    }
    let folder = dst.folder(c)?;
    let replaced = Replaced::at(c, &dst, headers)?;
    let mut files = Vec::new();
    // Dropped before what was replaced comes back.
    let mut made = Made { c, drive: dst.drive, top: None };
    let mut one = |it: &Item, folder: Option<i64>, name: &str| -> Answer<i64> {
        let taken = || Halt::from(StatusCode::CONFLICT);
        if it.kind == "folder" {
            return store.add_drive_folder(dst.drive, folder, name, c.user.id)?.map_err(|_| taken());
        }
        let new = New::like(&drive_api::drive_dir(c.app, dst.drive), &file_path(c.app, src.drive, it.id))?;
        let up = Upload { new, content_type: &it.content_type, by: c.user.id.into(), time: file_time(it.updated) };
        let id = drive_api::store_as(c.app, dst.drive, folder, name, up)?.map_err(|_| taken())?.id;
        files.push(id);
        Ok(id)
    };
    let top = one(it, folder, dst.name())?;
    made.top = Some(top);
    // Folders come before what is in them.
    let mut copies: Vec<Option<i64>> = Vec::with_capacity(list.len());
    for s in list {
        let into = match s.up {
            Some(up) => copies[up],
            None => Some(top),
        };
        copies.push(match into {
            Some(into) if s.item.kind != "doc" => Some(one(&s.item, Some(into), &store.free_name(dst.drive, Some(into), &crate::cloud::clean_name(&s.item.name))?)?),
            _ => None,
        });
    }
    made.top = None;
    drop(made);
    ask_for_approval(c.app, dst.drive, &files, Some(c.user));
    Ok(replaced.done())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libraries_of_one_name_stay_apart() {
        let names = |all: &[(i64, &str)]| folder_names(all).join(", ");
        assert_eq!(names(&[(7, "Team"), (12, "Sales")]), "Team, Sales");
        assert_eq!(names(&[(7, "Team"), (12, "team"), (9, "Sales")]), "Team (7), team (12), Sales");
        // The name that one of them gets can be another one's own.
        assert_eq!(names(&[(7, "Team"), (12, "Team"), (30, "Team (12)")]), "Team (7), Team (12), Team (12) (30)");
        assert_eq!(names(&[(30, "TEAM (12)"), (12, "Team"), (7, "Team"), (4, "Team (12) (30)")]), "TEAM (12) (30), Team (12), Team (7), Team (12) (30) (4)");
        assert_eq!(names(&[(1, "../.."), (2, " .. "), (3, ""), (4, "a/b\\c\n")]), "..-.., Library (2), Library (3), a-b-c-");
    }

    #[test]
    fn a_condition_names_a_file_and_its_tags() {
        let rel = "Photos/a b.jpg";
        let of = |v: &str, asked: bool| tags_of_if(v, rel, asked);
        let is = |tags: &[&str]| Some(tags.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        let to = "https://mail.example.com/remote.php/dav/files/me@example.com/Photos/a%20b.jpg";
        assert_eq!(of(&format!("<{to}> ([\"5-1f\"])"), false), is(&["5-1f"]));
        assert_eq!(of("(<opaquelocktoken:1> [W/\"5-1f\"]) ([\"5-20\"])", true), is(&["5-1f", "5-20"]));
        // About another file, only a lock, or what it must not be.
        assert_eq!(of("</remote.php/dav/files/me@example.com/other.jpg> ([\"5-1f\"])", false), None);
        assert_eq!(of("([\"5-1f\"])", false), None);
        assert_eq!(of("(<opaquelocktoken:1>)", true), None);
        assert_eq!(of("(Not [\"5-1f\"])", true), None);
        for odd in ["", "(", "<", "<a", "([", "([\"", "<a>", "(é[é]", "()", "[\"5-1f\"]"] {
            of(odd, true);
            of(odd, false);
        }
    }

    #[test]
    fn a_range_stays_within_the_file() {
        let range = |v: &str, len: u64| {
            let mut h = HeaderMap::new();
            h.insert(header::RANGE, HeaderValue::from_str(v).unwrap());
            byte_range(&h, len)
        };
        assert_eq!(range("bytes=0-", 10), Some(Ok((0, 9))));
        assert_eq!(range("bytes=2-4", 10), Some(Ok((2, 4))));
        assert_eq!(range("bytes=2-18446744073709551615", 10), Some(Ok((2, 9))));
        assert_eq!(range("bytes=-3", 10), Some(Ok((7, 9))));
        assert_eq!(range("bytes=-30", 10), Some(Ok((0, 9))));
        for outside in [("bytes=10-", 10), ("bytes=4-2", 10), ("bytes=-0", 10), ("bytes=0-", 0), ("bytes=-1", 0), ("bytes=18446744073709551615-", 10)] {
            assert_eq!(range(outside.0, outside.1), Some(Err(())), "{outside:?}");
        }
        for unused in ["bytes=0-1,3-4", "bytes=a-b", "items=0-1", "bytes=18446744073709551616-", "bytes"] {
            assert_eq!(range(unused, 10), None, "{unused}");
        }
    }
}
