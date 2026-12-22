//! A person's own calendars over CalDAV and contacts over CardDAV
//! (RFC 6352), next to the site calendars of [`crate::caldav`].
//!
//! Own calendar folders appear in the calendar home as
//! `/caldav/sites/me-<folder>/`, the calendar folders of people who share
//! their calendar with the caller (or whose mailbox they have full access to)
//! as `/caldav/sites/of-<folder>/`; contact folders under
//! `/carddav/books/<folder>/` (found through `/.well-known/carddav`). Each event or contact is one object;
//! an object a client created keeps the name it was given. Changes are saved
//! like those from other mail apps (ActiveSync, EWS and IMAP clients see
//! them).
//!
//! Meetings are scheduled by the server (RFC 6638, `calendar-auto-schedule`):
//! when a meeting the person organizes is put into one of their own
//! calendars, the attendees get the invitation (again when what matters
//! changed: time, place, title, description, repetition or the people;
//! removed people get a cancellation); deleting it cancels it. When the
//! person is an attendee and their answer changes, or they delete the
//! meeting, the organizer gets the reply (unless `Schedule-Reply: F`).

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::app::Shared;
use crate::caldav::{depth, digest_hex, multistatus, parse_utc, pct_decode, pct_encode, privileges, requested, response, status};
use crate::db::{OptionalExtension, params};
use crate::model::{FolderClass, ItemKind};
use crate::store::{Folder, Item, Store, User};
use crate::xml::{Node, escape};

const MAX_OBJECTS: i64 = 10_000;
const MAX_BODY: usize = 2 * 1024 * 1024;
const WRITER: &str = "dav";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Calendar,
    Contacts,
    /// Task folders as CalDAV task lists (VTODO).
    Tasks,
}

impl Kind {
    fn class(self) -> FolderClass {
        match self {
            Kind::Calendar => FolderClass::Calendar,
            Kind::Contacts => FolderClass::Contacts,
            Kind::Tasks => FolderClass::Tasks,
        }
    }
    fn item_kind(self) -> ItemKind {
        match self {
            Kind::Calendar => ItemKind::Event,
            Kind::Contacts => ItemKind::Contact,
            Kind::Tasks => ItemKind::Task,
        }
    }
    fn ext(self) -> &'static str {
        match self {
            Kind::Calendar | Kind::Tasks => "ics",
            Kind::Contacts => "vcf",
        }
    }
    fn data_prop(self) -> &'static str {
        match self {
            Kind::Calendar | Kind::Tasks => "calendar-data",
            Kind::Contacts => "address-data",
        }
    }
    fn content_type(self) -> &'static str {
        match self {
            Kind::Calendar => "text/calendar; charset=utf-8; component=vevent",
            Kind::Tasks => "text/calendar; charset=utf-8; component=vtodo",
            Kind::Contacts => "text/vcard; charset=utf-8",
        }
    }
}

// ------------------------------------------------------------ client names

impl Store {
    /// The item a client name stands for in a folder.
    pub fn dav_item_by_name(&self, folder_id: i64, name: &str) -> anyhow::Result<Option<i64>> {
        self.db_read().query_row("SELECT item_id FROM dav_names WHERE folder_id = ?1 AND name = ?2", params![folder_id, name], |r| r.get(0)).optional()
    }

    pub fn dav_names(&self, folder_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, name FROM dav_names WHERE folder_id = ?1")?;
        st.query_map([folder_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn set_dav_name(&self, item_id: i64, folder_id: i64, name: &str) -> anyhow::Result<()> {
        self.db().execute(
            "INSERT INTO dav_names (item_id, folder_id, name) VALUES (?1, ?2, ?3) ON CONFLICT (item_id) DO UPDATE SET folder_id = excluded.folder_id, name = excluded.name",
            params![item_id, folder_id, name],
        )?;
        Ok(())
    }

    pub fn delete_dav_name(&self, item_id: i64) -> anyhow::Result<()> {
        self.db().execute("DELETE FROM dav_names WHERE item_id = ?1", [item_id])?;
        Ok(())
    }
}

// ------------------------------------------------------------ objects

/// The caller's own folder of the given kind.
pub(crate) fn own_folder(app: &Shared, user: &User, id: i64, kind: Kind) -> Option<Folder> {
    app.store.folder(id).ok().flatten().filter(|f| f.user_id == user.id && f.class == kind.class() && !f.deleted && offered(app, user, f, kind))
}

/// Copies for mail apps stay out (CalDAV has the site calendars), except the
/// plan tasks assigned to the person, whose changes go back to the plans.
fn offered(app: &Shared, user: &User, f: &Folder, kind: Kind) -> bool {
    !app.store.is_mirror_folder(f.id).unwrap_or(false) || (kind == Kind::Tasks && app.store.plan_mirror_folder(user.id).ok().flatten() == Some(f.id))
}

/// One calendar or contact folder as a DAV collection, with what the caller
/// may do in it.
pub(crate) struct Coll {
    pub folder: Folder,
    pub kind: Kind,
    /// Address of the collection, ending in `/`.
    pub base: String,
    /// Name shown in apps.
    pub label: String,
    /// The caller may add, change and delete objects.
    pub write: bool,
    /// Someone else's calendar: private events are left out unless the caller
    /// may write, and meetings can't be changed (their mail would go out in
    /// the owner's name).
    pub shared: bool,
}

impl Coll {
    pub(crate) fn own(folder: Folder, kind: Kind) -> Coll {
        let base = match kind {
            Kind::Calendar => format!("/caldav/sites/me-{}/", folder.id),
            Kind::Tasks => format!("/caldav/sites/tasks-{}/", folder.id),
            Kind::Contacts => format!("/carddav/books/{}/", folder.id),
        };
        Coll { label: folder.name.clone(), base, folder, kind, write: true, shared: false }
    }

    /// Whether an object is visible here.
    fn shows(&self, item: &Item) -> bool {
        if !self.shared || self.write {
            return true;
        }
        !item.event().is_some_and(|e| matches!(e.sensitivity, crate::model::Sensitivity::Private | crate::model::Sensitivity::Confidential))
    }

    /// Whether the caller may change or delete an object.
    fn may_change(&self, item: &Item) -> bool {
        self.write && !(self.shared && item.event().is_some_and(|e| !e.attendees.is_empty()))
    }
}

/// A calendar folder of someone else the caller can open over CalDAV.
pub(crate) fn shared_folder(app: &Shared, user: &User, id: i64) -> Option<Coll> {
    let f = app.store.folder(id).ok().flatten().filter(|f| f.user_id != user.id && f.class == FolderClass::Calendar && !f.deleted)?;
    shared_coll(app, user, f)
}

fn shared_coll(app: &Shared, user: &User, f: Folder) -> Option<Coll> {
    use crate::calendar::CalendarAccess;
    let owner = app.store.user(f.user_id).ok().flatten().filter(|u| u.enabled && u.mailbox)?;
    let access = crate::calendar::calendar_access(app, user.id, owner.id);
    if access < CalendarAccess::Read {
        return None;
    }
    let who = if owner.name.is_empty() { owner.email.clone() } else { owner.name.clone() };
    Some(Coll { base: format!("/caldav/sites/of-{}/", f.id), label: format!("{} – {who}", f.name), folder: f, kind: Kind::Calendar, write: access == CalendarAccess::Write, shared: true })
}

/// The calendar folders of others the caller can open over CalDAV.
pub(crate) fn shared_folders(app: &Shared, user: &User) -> Vec<Coll> {
    let mut owners: Vec<i64> = app.store.calendars_shared_with(user.id).unwrap_or_default().into_iter().map(|(id, _)| id).collect();
    owners.extend(app.store.full_access_owners(user.id).unwrap_or_default());
    owners.sort_unstable();
    owners.dedup();
    owners
        .into_iter()
        .filter(|id| *id != user.id)
        .flat_map(|id| app.store.folders(id).unwrap_or_default())
        .filter(|f| f.class == FolderClass::Calendar && !f.deleted)
        .filter_map(|f| shared_coll(app, user, f))
        .collect()
}

/// The folders of a kind the caller has.
pub(crate) fn own_folders(app: &Shared, user: &User, kind: Kind) -> Vec<Folder> {
    app.store.folders(user.id).unwrap_or_default().into_iter().filter(|f| f.class == kind.class() && !f.deleted && offered(app, user, f, kind)).collect()
}

struct Obj {
    name: String,
    item: Item,
}

impl Obj {
    fn etag(&self) -> String {
        format!("\"{}-{}\"", self.item.id, self.item.modseq)
    }

    fn uid(&self, app: &Shared, kind: Kind) -> String {
        self.item.uid.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| format!("ondura-{}-{}@{}", kind.ext(), self.item.id, app.hostname()))
    }

    fn body(&self, app: &Shared, kind: Kind) -> String {
        match kind {
            Kind::Calendar => {
                let mut e = self.item.event().unwrap_or_default();
                e.uid = self.uid(app, kind);
                if e.tz.is_empty() {
                    e.tz = app.cfg.time_zone.clone();
                }
                crate::ical::write(&e, &crate::ical::WriteOptions { method: "PUBLISH", reply_from: None, occurrence: None }).replace("METHOD:PUBLISH\r\n", "")
            }
            Kind::Tasks => {
                crate::ical::write_todo(&self.item.task().unwrap_or_default(), &self.uid(app, kind), crate::model::default_tz(), chrono::Utc::now().timestamp())
            }
            Kind::Contacts => crate::contacts::to_vcard(&self.item.contact().unwrap_or_default(), Some(&self.uid(app, kind))),
        }
    }
}

fn objects(app: &Shared, c: &Coll) -> Vec<Obj> {
    let (folder, kind) = (&c.folder, c.kind);
    let names: std::collections::HashMap<i64, String> = app.store.dav_names(folder.id).unwrap_or_default().into_iter().collect();
    app.store
        .items(folder.id, 0, MAX_OBJECTS)
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.kind == kind.item_kind() && c.shows(i))
        .map(|item| Obj { name: names.get(&item.id).cloned().unwrap_or_else(|| format!("{}.{}", item.id, kind.ext())), item })
        .collect()
}

fn object(app: &Shared, c: &Coll, name: &str) -> Option<Obj> {
    let (folder, kind) = (&c.folder, c.kind);
    let id = match app.store.dav_item_by_name(folder.id, name).ok().flatten() {
        Some(id) => id,
        None => {
            let id: i64 = name.strip_suffix(&format!(".{}", kind.ext()))?.parse().ok()?;
            // An object with a client name is only found under it.
            if app.store.dav_names(folder.id).ok()?.iter().any(|(i, _)| *i == id) {
                return None;
            }
            id
        }
    };
    let item = app.store.item(id).ok().flatten().filter(|i| i.folder_id == folder.id && i.kind == kind.item_kind() && c.shows(i))?;
    Some(Obj { name: name.to_string(), item })
}

fn ctag(objs: &[Obj], folder: &Folder) -> String {
    let all: String = objs.iter().map(|o| format!("{}{}", o.name, o.etag())).collect();
    format!("\"{}\"", digest_hex(format!("{}\n{all}", folder.name).as_bytes()))
}

// ------------------------------------------------------------ properties

pub(crate) fn collection_props(app: &Shared, c: &Coll) -> Vec<(&'static str, String)> {
    let objs = objects(app, c);
    let mut v = vec![
        ("displayname", format!("<d:displayname>{}</d:displayname>", escape(&c.label))),
        ("getctag", format!("<cs:getctag>{}</cs:getctag>", escape(&ctag(&objs, &c.folder)))),
        ("current-user-privilege-set", privileges(c.write)),
        ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
    ];
    if !c.shared {
        v.push(("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()));
    }
    let color = if c.shared { ["#2E9E6BFF", "#D2694AFF", "#9B4AD2FF", "#D2A84AFF", "#4AA8D2FF"][(c.folder.user_id as usize) % 5] } else { "#4A62D2FF" };
    match c.kind {
        Kind::Calendar | Kind::Tasks => {
            let comp = if c.kind == Kind::Tasks { "VTODO" } else { "VEVENT" };
            v.push(("resourcetype", "<d:resourcetype><d:collection /><c:calendar /></d:resourcetype>".to_string()));
            v.push(("supported-calendar-component-set", format!("<c:supported-calendar-component-set><c:comp name=\"{comp}\" /></c:supported-calendar-component-set>")));
            v.push((
                "supported-report-set",
                "<d:supported-report-set><d:supported-report><d:report><c:calendar-multiget /></d:report></d:supported-report><d:supported-report><d:report><c:calendar-query /></d:report></d:supported-report></d:supported-report-set>".to_string(),
            ));
            v.push(("calendar-color", format!("<a:calendar-color>{color}</a:calendar-color>")));
        }
        Kind::Contacts => {
            v.push(("resourcetype", "<d:resourcetype><d:collection /><card:addressbook /></d:resourcetype>".to_string()));
            v.push(("supported-address-data", "<card:supported-address-data><card:address-data-type content-type=\"text/vcard\" version=\"3.0\" /></card:supported-address-data>".to_string()));
            v.push((
                "supported-report-set",
                "<d:supported-report-set><d:supported-report><d:report><card:addressbook-multiget /></d:report></d:supported-report><d:supported-report><d:report><card:addressbook-query /></d:report></d:supported-report></d:supported-report-set>".to_string(),
            ));
        }
    }
    v
}

fn object_response(app: &Shared, c: &Coll, o: &Obj, wanted: &Option<Vec<String>>) -> String {
    let (base, kind) = (&c.base, c.kind);
    let mut props = vec![
        ("resourcetype", "<d:resourcetype />".to_string()),
        ("getetag", format!("<d:getetag>{}</d:getetag>", escape(&o.etag()))),
        ("getcontenttype", format!("<d:getcontenttype>{}</d:getcontenttype>", kind.content_type())),
    ];
    if wanted.as_ref().is_some_and(|w| w.iter().any(|n| n == kind.data_prop())) {
        let tag = if kind == Kind::Contacts { "card:address-data" } else { "c:calendar-data" };
        props.push((kind.data_prop(), format!("<{tag}>{}</{tag}>", escape(&o.body(app, kind)))));
    }
    response(&format!("{base}{}", pct_encode(&o.name)), &props, wanted)
}

// ------------------------------------------------------------ requests

/// Requests to a calendar or contact folder, or to an object in it (`name`).
pub(crate) async fn collection(app: &Shared, method: &Method, c: &Coll, name: Option<&str>, headers: &HeaderMap, body: &Bytes) -> Response {
    let kind = c.kind;
    match (method.as_str(), name) {
        ("PROPFIND", None) => {
            let wanted = requested(body);
            let mut out = response(&c.base, &collection_props(app, c), &wanted);
            if depth(headers) > 0 {
                for o in objects(app, c) {
                    out.push_str(&object_response(app, c, &o, &wanted));
                }
            }
            multistatus(&out)
        }
        ("PROPFIND", Some(n)) => match object(app, c, n) {
            Some(o) => multistatus(&object_response(app, c, &o, &requested(body))),
            None => status(StatusCode::NOT_FOUND),
        },
        ("REPORT", None) => report(app, c, body),
        ("GET" | "HEAD", Some(n)) => match object(app, c, n) {
            Some(o) => {
                let text = if method == Method::HEAD { String::new() } else { o.body(app, kind) };
                let mut r = text.into_response();
                let h = r.headers_mut();
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind.content_type()));
                if let Ok(v) = HeaderValue::from_str(&o.etag()) {
                    h.insert(header::ETAG, v);
                }
                r
            }
            None => status(StatusCode::NOT_FOUND),
        },
        ("PUT", Some(_)) if !c.write => status(StatusCode::FORBIDDEN),
        ("PUT", Some(n)) => put(app, c, n, headers, body).await,
        ("DELETE", Some(n)) => match object(app, c, n) {
            Some(o) if !c.may_change(&o.item) => status(StatusCode::FORBIDDEN),
            Some(o) => {
                if let Some(m) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok())
                    && m.trim() != "*"
                    && m.trim() != o.etag()
                {
                    return status(StatusCode::PRECONDITION_FAILED);
                }
                let was = (kind == Kind::Calendar && !c.shared).then(|| o.item.event()).flatten();
                match app.store.delete_item(o.item.id, WRITER) {
                    Ok(()) => {
                        let _ = app.store.delete_dav_name(o.item.id);
                        if let Some(e) = was {
                            schedule_delete(app, c, &e, headers).await;
                        }
                        status(StatusCode::NO_CONTENT)
                    }
                    Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
                }
            }
            None => status(StatusCode::NOT_FOUND),
        },
        _ => status(StatusCode::METHOD_NOT_ALLOWED),
    }
}

fn report(app: &Shared, c: &Coll, body: &Bytes) -> Response {
    let (base, kind) = (c.base.as_str(), c.kind);
    let Ok(text) = std::str::from_utf8(body) else { return status(StatusCode::BAD_REQUEST) };
    let Ok(doc) = Node::parse(text) else { return status(StatusCode::BAD_REQUEST) };
    let Some(root) = doc.children.first() else { return status(StatusCode::BAD_REQUEST) };
    let wanted = requested(body).or_else(|| Some(vec!["getetag".into(), kind.data_prop().into()]));
    let mut out = String::new();
    match root.name.as_str() {
        "calendar-multiget" | "addressbook-multiget" => {
            for href in root.children_named("href") {
                let h = href.text.trim();
                let path = h.find(base).map_or(h, |i| &h[i..]);
                match path.strip_prefix(base).map(pct_decode).as_deref().and_then(|n| object(app, c, n)) {
                    Some(o) => out.push_str(&object_response(app, c, &o, &wanted)),
                    None => out.push_str(&format!("<d:response><d:href>{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>", escape(h))),
                }
            }
        }
        "calendar-query" | "addressbook-query" => {
            let range = root.find("time-range").map(|t| (t.attr("start").and_then(parse_utc), t.attr("end").and_then(parse_utc)));
            for o in objects(app, c) {
                if let (Some((from, to)), Some(e)) = (range, o.item.event()) {
                    let inside = e.recurrence.is_some() || (from.is_none_or(|f| e.end > f) && to.is_none_or(|t| e.start < t));
                    if !inside {
                        continue;
                    }
                }
                out.push_str(&object_response(app, c, &o, &wanted));
            }
        }
        _ => return status(StatusCode::FORBIDDEN),
    }
    multistatus(&out)
}

/// The UID line of a vCard.
fn vcard_uid(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.split(';').next()?.eq_ignore_ascii_case("UID").then(|| v.trim().to_string())
    })
}

async fn put(app: &Shared, c: &Coll, name: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let (folder, kind) = (&c.folder, c.kind);
    if body.len() > MAX_BODY {
        return status(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let Ok(text) = std::str::from_utf8(body) else { return status(StatusCode::BAD_REQUEST) };
    let mut new_event: Option<crate::model::Event> = None;
    let (uid, mut data) = match kind {
        Kind::Calendar => {
            let Some(mut e) = crate::ical::parse(text).events.into_iter().next() else { return status(StatusCode::BAD_REQUEST) };
            if e.tz.is_empty() {
                e.tz = app.cfg.time_zone.clone();
            }
            if e.end < e.start {
                return status(StatusCode::BAD_REQUEST);
            }
            if c.shared && !e.attendees.is_empty() {
                return status(StatusCode::FORBIDDEN);
            }
            new_event = Some(e.clone());
            (e.uid.clone(), serde_json::to_string(&e).unwrap_or_default())
        }
        Kind::Contacts => {
            let Some(c) = crate::contacts::parse_vcards(text).into_iter().next() else { return status(StatusCode::BAD_REQUEST) };
            (vcard_uid(text).unwrap_or_default(), serde_json::to_string(&c).unwrap_or_default())
        }
        Kind::Tasks => {
            let Some((mut t, uid)) = crate::ical::parse_todo(text) else { return status(StatusCode::BAD_REQUEST) };
            // What iCalendar doesn't carry stays as the task has it.
            let old = object(app, c, name).and_then(|o| o.item.task()).or_else(|| {
                (!uid.is_empty()).then(|| app.store.items_by_uid(folder.user_id, &uid).ok()).flatten()?.into_iter().find(|i| i.folder_id == folder.id && i.kind == ItemKind::Task)?.task()
            });
            if let Some(o) = old {
                t.steps = o.steps;
                t.assigned_to = o.assigned_to;
                t.assigned_copy = o.assigned_copy;
                t.assigned_by = o.assigned_by;
                t.assigned_origin = o.assigned_origin;
                t.source_message = o.source_message;
                t.my_day = o.my_day;
                if t.complete && o.complete {
                    t.completed_at = t.completed_at.or(o.completed_at);
                }
            }
            if t.complete && t.completed_at.is_none() {
                t.completed_at = Some(chrono::Utc::now().timestamp());
            }
            (uid, serde_json::to_string(&t).unwrap_or_default())
        }
    };
    let existing = object(app, c, name).or_else(|| {
        // A known object put at another address: match its UID.
        let item = (!uid.is_empty()).then(|| app.store.items_by_uid(folder.user_id, &uid).ok()).flatten()?.into_iter().find(|i| i.folder_id == folder.id && i.kind == kind.item_kind())?;
        Some(Obj { name: name.to_string(), item })
    });
    let if_none = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    match &existing {
        Some(_) if if_none == Some("*") => return status(StatusCode::PRECONDITION_FAILED),
        Some(o) if if_match.is_some_and(|m| m != "*" && m != o.etag()) => return status(StatusCode::PRECONDITION_FAILED),
        Some(o) if !c.may_change(&o.item) || !c.shows(&o.item) => return status(StatusCode::FORBIDDEN),
        None if if_match.is_some() => return status(StatusCode::PRECONDITION_FAILED),
        _ => {}
    }
    // What iCalendar doesn't carry stays as the event has it.
    if let Some(e) = &mut new_event
        && let Some(by) = existing.as_ref().and_then(|o| o.item.event()).and_then(|o| o.invited_by)
    {
        e.invited_by = Some(by);
        data = serde_json::to_string(e).unwrap_or(data);
    }
    // Meetings the person organizes: what changed decides whether attendees hear of it.
    let plan = match (&new_event, c.shared) {
        (Some(e), false) => schedule_plan(app, c, existing.as_ref().and_then(|o| o.item.event()), e),
        _ => None,
    };
    if let Some(p) = &plan {
        data = serde_json::to_string(&p.event).unwrap_or(data);
    }
    let id = match &existing {
        Some(o) => match app.store.update_pim(o.item.id, &data, WRITER) {
            Ok(()) => o.item.id,
            Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
        },
        None => match app.store.insert_pim(folder.user_id, folder.id, kind.item_kind(), &data, (!uid.is_empty()).then_some(uid.as_str()), WRITER) {
            Ok(id) => id,
            Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
        },
    };
    if name != format!("{id}.{}", kind.ext()) {
        let _ = app.store.set_dav_name(id, folder.id, name);
    }
    if let Some(p) = plan {
        schedule_send(app, c, p, headers).await;
    }
    let mut r = status(if existing.is_some() { StatusCode::NO_CONTENT } else { StatusCode::CREATED });
    if let Some(o) = object(app, c, name)
        && let Ok(v) = HeaderValue::from_str(&o.etag())
    {
        r.headers_mut().insert(header::ETAG, v);
    }
    r
}

// ------------------------------------------------------------ scheduling

/// What a put meeting needs sent.
struct Plan {
    user: User,
    event: crate::model::Event,
    /// Invitations to everyone (new meeting or something that matters changed).
    request: bool,
    /// People taken off the meeting.
    removed: Vec<crate::model::Person>,
    /// The person's own new answer, as an attendee.
    reply: Option<crate::model::Response>,
}

/// What matters to attendees of a meeting.
fn significant(e: &crate::model::Event) -> String {
    let mut people: Vec<String> = e.attendees.iter().map(|a| a.person.email.to_ascii_lowercase()).collect();
    people.sort();
    serde_json::to_string(&(e.start, e.end, e.all_day, &e.subject, &e.location, e.body.trim(), &e.recurrence, &e.exceptions, people)).unwrap_or_default()
}

fn schedule_plan(app: &Shared, c: &Coll, old: Option<crate::model::Event>, new: &crate::model::Event) -> Option<Plan> {
    if c.kind != Kind::Calendar || (new.attendees.is_empty() && old.as_ref().is_none_or(|o| o.attendees.is_empty())) {
        return None;
    }
    let user = app.store.user(c.folder.user_id).ok().flatten()?;
    let mut event = new.clone();
    if crate::calendar::user_is_organizer(app, &user, &event) {
        if event.organizer.is_none() && !event.attendees.is_empty() {
            event.organizer = Some(user.person());
        }
        let changed = old.as_ref().is_none_or(|o| significant(o) != significant(&event));
        if let Some(o) = &old
            && changed
            && event.sequence <= o.sequence
        {
            event.sequence = o.sequence + 1;
        }
        let removed = old
            .map(|o| o.attendees.into_iter().filter(|a| !event.attendees.iter().any(|n| n.person.email.eq_ignore_ascii_case(&a.person.email))).map(|a| a.person).collect())
            .unwrap_or_default();
        return Some(Plan { request: changed && !event.attendees.is_empty(), removed, reply: None, event, user });
    }
    // An attendee: their answer changed.
    let now = crate::calendar::own_answer(app, &user, &event)?;
    let before = old.as_ref().and_then(|o| crate::calendar::own_answer(app, &user, o));
    let answered = matches!(now, crate::model::Response::Accepted | crate::model::Response::Tentative | crate::model::Response::Declined);
    (answered && before != Some(now)).then(|| Plan { request: false, removed: vec![], reply: Some(now), event, user })
}

fn replies_wanted(headers: &HeaderMap) -> bool {
    headers.get("Schedule-Reply").and_then(|v| v.to_str().ok()).is_none_or(|v| !v.trim().eq_ignore_ascii_case("F"))
}

async fn schedule_send(app: &Shared, c: &Coll, p: Plan, headers: &HeaderMap) {
    let _ = c;
    if !p.removed.is_empty()
        && let Err(e) = crate::calendar::send_invitations(app, &p.user, &p.event, "CANCEL", Some(&p.removed), None).await
    {
        tracing::warn!("CalDAV meeting cancellation failed: {e:#}");
    }
    if p.request
        && let Err(e) = crate::calendar::send_invitations(app, &p.user, &p.event, "REQUEST", None, None).await
    {
        tracing::warn!("CalDAV meeting request failed: {e:#}");
    }
    if let Some(r) = p.reply
        && replies_wanted(headers)
        && let Err(e) = crate::calendar::send_reply(app, &p.user, &p.event, r, None, "").await
    {
        tracing::warn!("CalDAV meeting reply failed: {e:#}");
    }
}

async fn schedule_delete(app: &Shared, c: &Coll, e: &crate::model::Event, headers: &HeaderMap) {
    if e.attendees.is_empty() {
        return;
    }
    let Some(user) = app.store.user(c.folder.user_id).ok().flatten() else { return };
    let res = if crate::calendar::user_is_organizer(app, &user, e) {
        crate::calendar::send_invitations(app, &user, e, "CANCEL", None, None).await
    } else if replies_wanted(headers) && crate::calendar::own_answer(app, &user, e).is_some_and(|r| r != crate::model::Response::Declined) {
        crate::calendar::send_reply(app, &user, e, crate::model::Response::Declined, None, "").await
    } else {
        Ok(())
    };
    if let Err(err) = res {
        tracing::warn!("CalDAV meeting update on delete failed: {err:#}");
    }
}

// ------------------------------------------------------------ CardDAV

/// `/carddav/…`: principal, the address book home and the person's own
/// contact folders.
pub async fn carddav(app: Shared, user: User, method: Method, raw_path: &str, headers: &HeaderMap, body: Bytes) -> Response {
    if user.kind != "user" || !user.mailbox {
        return status(StatusCode::FORBIDDEN);
    }
    let rest = raw_path.strip_prefix("/carddav").unwrap_or("").trim_matches('/');
    let parts: Vec<&str> = if rest.is_empty() { Vec::new() } else { rest.split('/').collect() };
    if method == Method::OPTIONS {
        let mut r = status(StatusCode::OK);
        r.headers_mut().insert("DAV", HeaderValue::from_static("1, 3, addressbook"));
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, REPORT"));
        return r;
    }
    match parts.as_slice() {
        [] | ["principal"] if method.as_str() == "PROPFIND" => {
            let href = if parts.is_empty() { "/carddav/" } else { "/carddav/principal/" };
            let wanted = requested(&body);
            let found = vec![
                ("resourcetype", "<d:resourcetype><d:collection /></d:resourcetype>".to_string()),
                ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
                ("principal-URL", "<d:principal-URL><d:href>/caldav/principal/</d:href></d:principal-URL>".to_string()),
                ("addressbook-home-set", "<card:addressbook-home-set><d:href>/carddav/books/</d:href></card:addressbook-home-set>".to_string()),
                ("displayname", format!("<d:displayname>{}</d:displayname>", escape(if user.name.is_empty() { &user.email } else { &user.name }))),
            ];
            multistatus(&response(href, &found, &wanted))
        }
        ["books"] if method.as_str() == "PROPFIND" => {
            let wanted = requested(&body);
            let home = vec![
                ("resourcetype", "<d:resourcetype><d:collection /></d:resourcetype>".to_string()),
                ("displayname", "<d:displayname>Contacts</d:displayname>".to_string()),
                ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
                ("current-user-privilege-set", privileges(false)),
            ];
            let mut out = response("/carddav/books/", &home, &wanted);
            if depth(headers) > 0 {
                for f in own_folders(&app, &user, Kind::Contacts) {
                    let c = Coll::own(f, Kind::Contacts);
                    out.push_str(&response(&c.base, &collection_props(&app, &c), &wanted));
                }
            }
            multistatus(&out)
        }
        ["books", id] | ["books", id, _] => {
            let Some(folder) = id.parse().ok().and_then(|id| own_folder(&app, &user, id, Kind::Contacts)) else { return status(StatusCode::NOT_FOUND) };
            let name = parts.get(2).map(|n| pct_decode(n));
            if name.as_ref().is_some_and(|n| n.is_empty() || n.len() > 200 || n.contains(['/', '\\'])) {
                return status(StatusCode::NOT_FOUND);
            }
            collection(&app, &method, &Coll::own(folder, Kind::Contacts), name.as_deref(), headers, &body).await
        }
        _ if method == Method::GET => "Ondura CardDAV: add this server to a contacts app.\n".into_response(),
        _ => status(StatusCode::NOT_FOUND),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(app: &Shared, user: &User, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (StatusCode, HeaderMap, String) {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        let m = Method::from_bytes(method.as_bytes()).unwrap();
        let r = if path.starts_with("/carddav") { carddav(app.clone(), user.clone(), m, path, &h, Bytes::from(body.to_string())).await } else { crate::caldav::handle(app.clone(), user.clone(), m, path, &h, Bytes::from(body.to_string())).await };
        let (parts, b) = r.into_parts();
        (parts.status, parts.headers, String::from_utf8(axum::body::to_bytes(b, usize::MAX).await.unwrap().to_vec()).unwrap())
    }

    #[tokio::test]
    async fn task_lists() {
        let (app, user) = crate::app::App::test();
        let tasks = app.store.folder_by_role(user.id, "tasks").unwrap().unwrap().id;
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&format!("/caldav/sites/tasks-{tasks}/")) && xml.contains("VTODO"), "{xml}");
        // A task from an app, with a due date, a reminder and a priority.
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:todo-1\r\nSUMMARY:Angebot prüfen\r\nDESCRIPTION:Bis Freitag\\, bitte\r\nDUE;VALUE=DATE:20261204\r\nPRIORITY:1\r\nSTATUS:NEEDS-ACTION\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;RELATED=END:-PT1H\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let path = format!("/caldav/sites/tasks-{tasks}/todo-1.ics");
        assert_eq!(call(&app, &user, "PUT", &path, &[("If-None-Match", "*")], ics).await.0, StatusCode::CREATED);
        let item = app.store.items_by_uid(user.id, "todo-1").unwrap().into_iter().next().unwrap();
        let mut t = item.task().unwrap();
        assert_eq!((item.folder_id, t.subject.as_str(), t.body.as_str(), t.importance, t.complete), (tasks, "Angebot prüfen", "Bis Freitag, bitte", crate::model::Importance::High, false));
        assert_eq!(t.reminder, t.due.map(|d| d - 3600));
        // Steps made in the web app stay when the app completes the task.
        t.steps = vec![crate::model::TaskStep { text: "Preise".into(), done: false }];
        app.store.update_pim(item.id, &serde_json::to_string(&t).unwrap(), "web").unwrap();
        let (_, _, body) = call(&app, &user, "GET", &path, &[], "").await;
        assert!(body.contains("BEGIN:VTODO") && body.contains("DUE;VALUE=DATE:20261204") && body.contains("PRIORITY:1") && body.contains("STATUS:NEEDS-ACTION"), "{body}");
        let done = ics.replace("STATUS:NEEDS-ACTION", "STATUS:COMPLETED\r\nPERCENT-COMPLETE:100");
        assert_eq!(call(&app, &user, "PUT", &path, &[], &done).await.0, StatusCode::NO_CONTENT);
        let t = app.store.item(item.id).unwrap().unwrap().task().unwrap();
        assert!(t.complete && t.completed_at.is_some() && t.steps.len() == 1);
        let (_, _, body) = call(&app, &user, "GET", &path, &[], "").await;
        assert!(body.contains("STATUS:COMPLETED") && body.contains("COMPLETED:"));
        // Listed and deleted like events.
        let (_, _, xml) = call(&app, &user, "PROPFIND", &format!("/caldav/sites/tasks-{tasks}/"), &[("Depth", "1")], "").await;
        assert!(xml.contains("todo-1.ics") && xml.contains("component=vtodo"));
        assert_eq!(call(&app, &user, "DELETE", &path, &[], "").await.0, StatusCode::NO_CONTENT);
        assert!(app.store.item(item.id).unwrap().is_none_or(|i| i.kind != crate::model::ItemKind::Task || i.folder_id != tasks));
        // Plan tasks assigned to the person are a task list too; completing one finishes the plan task.
        let s = &app.store;
        let lib = s.create_library(user.id, "Projekte").unwrap();
        let plan = s.create_plan(lib, "Messe", "To do", user.id).unwrap();
        let bucket = s.buckets(plan).unwrap()[0].id;
        let card = crate::plans::Card { plan_id: plan, bucket_id: bucket, title: "Stand bestellen".into(), assignees: vec![user.id], ..Default::default() };
        let cid = s.save_card(&card, user.id).unwrap();
        crate::plan_mirror::mirror_plan_tasks(&app, &user).await.unwrap();
        let pf = s.plan_mirror_folder(user.id).unwrap().unwrap();
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&format!("/caldav/sites/tasks-{pf}/")));
        let (_, _, xml) = call(&app, &user, "PROPFIND", &format!("/caldav/sites/tasks-{pf}/"), &[("Depth", "1")], "").await;
        let href = xml.split("<d:href>").filter_map(|x| x.split_once("</d:href>").map(|(h, _)| h.to_string())).find(|h| h.ends_with(".ics")).unwrap();
        let (_, _, body) = call(&app, &user, "GET", &href, &[], "").await;
        assert!(body.contains("Stand bestellen"));
        let done = body.replace("STATUS:NEEDS-ACTION", "STATUS:COMPLETED").replace("PERCENT-COMPLETE:0", "PERCENT-COMPLETE:100");
        assert_eq!(call(&app, &user, "PUT", &href, &[], &done).await.0, StatusCode::NO_CONTENT);
        crate::plan_mirror::mirror_plan_tasks(&app, &user).await.unwrap();
        assert_eq!(s.card(cid).unwrap().unwrap().progress, 100);
    }

    #[tokio::test]
    async fn own_calendars_and_contacts() {
        let (app, user) = crate::app::App::test();
        let other = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let cal = app.store.folder_by_role(user.id, "calendar").unwrap().unwrap().id;
        let book = app.store.folder_by_role(user.id, "contacts").unwrap().unwrap().id;
        // The home lists the own calendar; the principal points to the address books.
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&format!("/caldav/sites/me-{cal}/")));
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/principal/", &[], "").await;
        assert!(xml.contains("/carddav/books/"));
        assert_eq!(call(&app, &other, "PROPFIND", &format!("/caldav/sites/me-{cal}/"), &[], "").await.0, StatusCode::NOT_FOUND);

        // An event from a calendar app lands in the calendar.
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:tb-1\r\nDTSTART:20261210T090000Z\r\nDTEND:20261210T100000Z\r\nSUMMARY:Zahnarzt\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let path = format!("/caldav/sites/me-{cal}/tb-1.ics");
        let (st, h, _) = call(&app, &user, "PUT", &path, &[("If-None-Match", "*")], ics).await;
        assert_eq!(st, StatusCode::CREATED);
        let tag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
        let item = app.store.items_by_uid(user.id, "tb-1").unwrap().into_iter().next().unwrap();
        assert_eq!((item.folder_id, item.event().unwrap().subject.as_str()), (cal, "Zahnarzt"));
        // Changes made elsewhere move the ETag; a stale one is refused.
        let mut e = item.event().unwrap();
        e.subject = "Zahnarzt (verschoben)".into();
        app.store.update_pim(item.id, &serde_json::to_string(&e).unwrap(), "web").unwrap();
        assert_eq!(call(&app, &user, "PUT", &path, &[("If-Match", &tag)], ics).await.0, StatusCode::PRECONDITION_FAILED);
        let (_, h, body) = call(&app, &user, "GET", &path, &[], "").await;
        assert!(body.contains("SUMMARY:Zahnarzt (verschoben)") && body.contains("UID:tb-1") && !body.contains("METHOD:"));
        let tag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
        let query = "<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\"><c:time-range start=\"20261201T000000Z\" end=\"20261231T000000Z\"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>";
        let (_, _, xml) = call(&app, &user, "REPORT", &format!("/caldav/sites/me-{cal}/"), &[], query).await;
        assert!(xml.contains("tb-1.ics") && xml.contains("Zahnarzt"));
        assert_eq!(call(&app, &user, "DELETE", &path, &[("If-Match", &tag)], "").await.0, StatusCode::NO_CONTENT);
        assert!(app.store.item(item.id).unwrap().is_none());

        // Contacts over CardDAV.
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/carddav/books/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&format!("/carddav/books/{book}/")) && xml.contains("<card:addressbook />"));
        let vcf = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:card-7\r\nFN:Max Becker\r\nN:Becker;Max;;;\r\nEMAIL;TYPE=WORK:max@example.com\r\nTEL;TYPE=CELL:+49 170 1234567\r\nEND:VCARD\r\n";
        let cpath = format!("/carddav/books/{book}/card-7.vcf");
        assert_eq!(call(&app, &user, "PUT", &cpath, &[], vcf).await.0, StatusCode::CREATED);
        let c = app.store.items_by_uid(user.id, "card-7").unwrap().into_iter().next().unwrap().contact().unwrap();
        assert_eq!((c.first_name.as_str(), c.last_name.as_str()), ("Max", "Becker"));
        let multiget = format!("<card:addressbook-multiget xmlns:d=\"DAV:\" xmlns:card=\"urn:ietf:params:xml:ns:carddav\"><d:prop><d:getetag/><card:address-data/></d:prop><d:href>{cpath}</d:href></card:addressbook-multiget>");
        let (_, _, xml) = call(&app, &user, "REPORT", &format!("/carddav/books/{book}/"), &[], &multiget).await;
        assert!(xml.contains("UID:card-7") && xml.contains("max@example.com"));
        assert_eq!(call(&app, &other, "GET", &cpath, &[], "").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn calendars_shared_by_others() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna Becker", "pw", "user").unwrap();
        let max = app.store.create_user("max@example.com", "Max", "pw", "user").unwrap();
        let cal = app.store.folder_by_role(anna.id, "calendar").unwrap().unwrap().id;
        let ev = |uid: &str, subject: &str, extra: &str| format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:20261210T090000Z\r\nDTEND:20261210T100000Z\r\nSUMMARY:{subject}\r\n{extra}END:VEVENT\r\nEND:VCALENDAR\r\n");
        let mine = |n: &str| format!("/caldav/sites/me-{cal}/{n}");
        call(&app, &anna, "PUT", &mine("a.ics"), &[], &ev("a", "Messe", "")).await;
        call(&app, &anna, "PUT", &mine("p.ics"), &[], &ev("p", "Arzt", "CLASS:PRIVATE\r\n")).await;
        call(&app, &anna, "PUT", &mine("m.ics"), &[], &ev("m", "Runde", "ORGANIZER:mailto:anna@example.com\r\nATTENDEE:mailto:max@example.com\r\n")).await;
        let base = format!("/caldav/sites/of-{cal}/");
        // Not shared: not listed, not reachable; free/busy alone is not enough.
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(!xml.contains(&base));
        app.store.set_calendar_share(anna.id, user.id, Some("freebusy")).unwrap();
        assert_eq!(call(&app, &user, "PROPFIND", &base, &[], "").await.0, StatusCode::NOT_FOUND);
        // Shared for reading: listed under the owner's name, read-only, private events left out.
        app.store.set_calendar_share(anna.id, user.id, Some("read")).unwrap();
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&base) && xml.contains("– Anna Becker"));
        let (_, _, xml) = call(&app, &user, "PROPFIND", &base, &[("Depth", "1")], "").await;
        assert!(xml.contains("a.ics") && xml.contains("m.ics") && !xml.contains("p.ics") && !xml.contains("<d:write />"));
        assert_eq!(call(&app, &user, "GET", &format!("{base}p.ics"), &[], "").await.0, StatusCode::NOT_FOUND);
        assert!(call(&app, &user, "GET", &format!("{base}a.ics"), &[], "").await.2.contains("SUMMARY:Messe"));
        assert_eq!(call(&app, &user, "PUT", &format!("{base}n.ics"), &[], &ev("n", "Neu", "")).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &user, "DELETE", &format!("{base}a.ics"), &[], "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &max, "PROPFIND", &base, &[], "").await.0, StatusCode::NOT_FOUND);
        // Shared for editing: everything shows; plain events change, meetings don't.
        app.store.set_calendar_share(anna.id, user.id, Some("write")).unwrap();
        let (_, _, xml) = call(&app, &user, "PROPFIND", &base, &[("Depth", "1")], "").await;
        assert!(xml.contains("p.ics"));
        assert_eq!(call(&app, &user, "PUT", &format!("{base}n.ics"), &[], &ev("n", "Neu", "")).await.0, StatusCode::CREATED);
        let n = app.store.items_by_uid(anna.id, "n").unwrap().into_iter().next().unwrap();
        assert_eq!((n.folder_id, n.user_id), (cal, anna.id));
        assert_eq!(call(&app, &user, "PUT", &format!("{base}a.ics"), &[], &ev("a", "Messe 2027", "")).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, &user, "PUT", &format!("{base}m.ics"), &[], &ev("m", "Runde", "")).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &user, "PUT", &format!("{base}x.ics"), &[], &ev("x", "Treffen", "ATTENDEE:mailto:max@example.com\r\n")).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &user, "DELETE", &format!("{base}m.ics"), &[], "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &user, "DELETE", &format!("{base}n.ics"), &[], "").await.0, StatusCode::NO_CONTENT);
        // Stopping the share takes the calendar away again.
        app.store.set_calendar_share(anna.id, user.id, None).unwrap();
        assert_eq!(call(&app, &user, "GET", &format!("{base}a.ics"), &[], "").await.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn vcard_uids() {
        assert_eq!(vcard_uid("BEGIN:VCARD\r\nUID:abc-1\r\nFN:X\r\nEND:VCARD").as_deref(), Some("abc-1"));
        assert_eq!(vcard_uid("BEGIN:VCARD\r\nFN:X\r\nEND:VCARD"), None);
    }
}
