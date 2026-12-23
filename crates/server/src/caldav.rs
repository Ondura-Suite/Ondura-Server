//! CalDAV (RFC 4791) for site calendars, so phones, Thunderbird and other
//! calendar apps can show and edit them.
//!
//! Layout under `/caldav/`: the principal at `principal/`, the calendar home
//! at `sites/` and one calendar per site the person belongs to at
//! `sites/<site>/`, holding one resource per event (a series with its rule
//! and single changes). Editors and owners of a site may add, change and
//! delete events; viewers only read. Changes go through the same code as
//! the web app, so invited people get updates. Clients find the service at
//! `/.well-known/caldav` and sign in with HTTP Basic (account or app
//! password).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::model::Event;
use crate::sites::SiteEvent;
use crate::store::{Store, User};
use crate::xml::{Node, escape};

pub(crate) const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

/// Largest calendar object accepted.
const MAX_BODY: usize = 512 * 1024;
/// Largest request for something else (which properties, which objects).
const MAX_ASKED: usize = 4 << 20;
/// Largest answer.
const MAX_ANSWER: usize = if cfg!(test) { 100_000 } else { 64 << 20 };

// ------------------------------------------------------------ client names

/// The name (and UID) a client gave an event it created, so the event stays
/// at the address the client put it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientName {
    pub name: String,
    pub uid: String,
}

impl Store {
    pub fn caldav_name(&self, event_id: i64) -> Result<Option<ClientName>> {
        self.db_read()
            .query_row("SELECT name, uid FROM caldav_site_events WHERE event_id = ?1", [event_id], |r| Ok(ClientName { name: r.get(0)?, uid: r.get(1)? }))
            .optional()
    }

    /// The names clients gave the events of a site.
    fn caldav_names(&self, site_id: i64) -> Result<HashMap<i64, ClientName>> {
        let rows = self.db_read().query_all("SELECT event_id, name, uid FROM caldav_site_events WHERE site_id = ?1", [site_id], |r| Ok((r.get(0)?, ClientName { name: r.get(1)?, uid: r.get(2)? })))?;
        Ok(rows.into_iter().collect())
    }

    /// The event a client name stands for in a site's calendar.
    pub fn caldav_event_by_name(&self, site_id: i64, name: &str) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT event_id FROM caldav_site_events WHERE site_id = ?1 AND name = ?2", params![site_id, name], |r| r.get(0)).optional()
    }

    /// The event a client UID stands for in a site's calendar.
    pub fn caldav_event_by_uid(&self, site_id: i64, uid: &str) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT event_id FROM caldav_site_events WHERE site_id = ?1 AND uid = ?2", params![site_id, uid], |r| r.get(0)).optional()
    }

    pub fn set_caldav_name(&self, event_id: i64, site_id: i64, name: &str, uid: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO caldav_site_events (event_id, site_id, name, uid) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (event_id) DO UPDATE SET name = excluded.name, uid = excluded.uid",
            params![event_id, site_id, name, uid],
        )?;
        Ok(())
    }

    pub fn delete_caldav_name(&self, event_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM caldav_site_events WHERE event_id = ?1", [event_id])?;
        Ok(())
    }
}

// ------------------------------------------------------------------ helpers

pub(crate) fn pct_decode(s: &str) -> String {
    crate::http::percent_decode(s, false)
}

pub(crate) fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'@' => (c as char).to_string(),
            _ => format!("%{c:02X}"),
        })
        .collect()
}

pub(crate) fn status(code: StatusCode) -> Response {
    code.into_response()
}

/// What can't be looked up right now comes later: an answer without it would
/// tell the client that it is gone.
pub(crate) fn answered(r: Result<Response>) -> Response {
    r.unwrap_or_else(|e| {
        tracing::warn!("CalDAV/CardDAV: {e:#}");
        status(StatusCode::SERVICE_UNAVAILABLE)
    })
}

/// A request that is only a question may not be longer than one.
pub(crate) fn too_long(method: &Method, body: &Bytes) -> bool {
    matches!(method.as_str(), "PROPFIND" | "REPORT" | "POST") && body.len() > MAX_ASKED
}

/// An answer with a part for each thing asked for.
pub(crate) struct Answer {
    out: String,
    /// What was asked, for saying that not all of it fits.
    href: String,
    full: bool,
}

impl Answer {
    const HEAD: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" xmlns:card=\"urn:ietf:params:xml:ns:carddav\" xmlns:cs=\"http://calendarserver.org/ns/\" xmlns:a=\"http://apple.com/ns/ical/\">";

    pub fn new(href: &str) -> Answer {
        Answer { out: Self::HEAD.into(), href: href.into(), full: false }
    }

    /// `false` when there is no more room. The client hears of that as RFC
    /// 6352 (8.6.2) says.
    pub fn add(&mut self, part: &str) -> bool {
        if !self.full && self.out.len() + part.len() > MAX_ANSWER {
            self.full = true;
            let href = escape(&self.href);
            self.out.push_str(&format!("<d:response><d:href>{href}</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status><d:error><d:number-of-matches-within-limits /></d:error></d:response>"));
        }
        if !self.full {
            self.out.push_str(part);
        }
        !self.full
    }

    /// Puts what was asked for itself before its members.
    fn first(&mut self, part: &str) {
        self.out.insert_str(Self::HEAD.len(), part);
    }

    pub fn send(mut self) -> Response {
        self.out.push_str("</d:multistatus>");
        let mut r = (StatusCode::MULTI_STATUS, self.out).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml; charset=utf-8"));
        r
    }
}

pub(crate) fn multistatus(responses: &str) -> Response {
    let mut a = Answer::new("");
    a.first(responses);
    a.send()
}

/// The properties a PROPFIND or REPORT asks for (local names, each once);
/// `None` for all of them.
pub(crate) fn requested(body: &Bytes) -> Option<Vec<String>> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let doc = Node::parse(text).ok()?;
    let prop = doc.find("prop")?;
    let mut seen = HashSet::new();
    Some(prop.children.iter().map(|c| c.name.clone()).filter(|n| n.len() <= 100 && seen.insert(n.clone())).take(100).collect())
}

/// Whether `name` is among them.
pub(crate) fn wants(wanted: &Option<Vec<String>>, name: &str) -> bool {
    wanted.as_ref().is_none_or(|w| w.iter().any(|n| n == name))
}

/// The tag of a collection, which changes with everything in it.
pub(crate) struct Tag(ring::digest::Context);

impl Tag {
    pub fn new(label: &str) -> Tag {
        let mut c = ring::digest::Context::new(&ring::digest::SHA256);
        c.update(label.as_bytes());
        c.update(b"\n");
        Tag(c)
    }

    pub fn add(&mut self, name: &str, etag: &str) {
        self.0.update(name.as_bytes());
        self.0.update(etag.as_bytes());
    }

    pub fn done(self) -> String {
        format!("\"{}\"", hex_12(self.0.finish().as_ref()))
    }
}

fn hex_12(digest: &[u8]) -> String {
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// One `<d:response>` with the properties found; the rest are reported as
/// not found.
pub(crate) fn response(href: &str, found: &[(&str, String)], wanted: &Option<Vec<String>>) -> String {
    let mut ok = String::new();
    let mut missing = String::new();
    match wanted {
        None => {
            for (_, xml) in found {
                ok.push_str(xml);
            }
        }
        Some(names) => {
            for n in names {
                match found.iter().find(|(k, _)| k == n) {
                    Some((_, xml)) => ok.push_str(xml),
                    None => missing.push_str(&format!("<d:{} />", escape(n))),
                }
            }
        }
    }
    let mut out = format!("<d:response><d:href>{}</d:href>", escape(href));
    if !ok.is_empty() || missing.is_empty() {
        out.push_str(&format!("<d:propstat><d:prop>{ok}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>"));
    }
    if !missing.is_empty() {
        out.push_str(&format!("<d:propstat><d:prop>{missing}</d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>"));
    }
    out.push_str("</d:response>");
    out
}

pub(crate) fn depth(headers: &HeaderMap) -> u8 {
    match headers.get("depth").and_then(|v| v.to_str().ok()).map(str::trim) {
        Some("0") => 0,
        _ => 1,
    }
}

pub(crate) fn privileges(write: bool) -> String {
    let mut p = String::from("<d:current-user-privilege-set><d:privilege><d:read /></d:privilege><d:privilege><d:read-current-user-privilege-set /></d:privilege>");
    if write {
        p.push_str("<d:privilege><d:write /></d:privilege><d:privilege><d:write-content /></d:privilege><d:privilege><d:bind /></d:privilege><d:privilege><d:unbind /></d:privilege>");
    }
    p.push_str("</d:current-user-privilege-set>");
    p
}

pub(crate) fn digest_hex(data: &[u8]) -> String {
    hex_12(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

/// A site event as the calendar object a client sees.
struct Object {
    name: String,
    uid: String,
    event: SiteEvent,
}

impl Object {
    fn etag(&self) -> String {
        let mut e = self.event.clone();
        // Answers of invited people don't change the calendar object.
        e.attendees.clear();
        format!("\"{}\"", digest_hex(serde_json::to_string(&(&e, &self.uid)).unwrap_or_default().as_bytes()))
    }

    fn ics(&self, app: &Shared) -> String {
        let e = &self.event;
        let model = Event {
            uid: self.uid.clone(),
            subject: e.title.clone(),
            location: e.location.clone(),
            body: e.notes.clone(),
            start: e.start,
            end: e.end,
            all_day: e.all_day,
            tz: app.cfg.time_zone.clone(),
            recurrence: e.recurrence.clone(),
            exceptions: e.exceptions.clone(),
            ..Default::default()
        };
        let text = crate::ical::write(&model, &crate::ical::WriteOptions { method: "PUBLISH", reply_from: None, occurrence: None });
        // Stored calendar objects carry no METHOD (RFC 4791, 4.1).
        text.replace("METHOD:PUBLISH\r\n", "")
    }
}

/// A site's events by start, loaded while they are gone through.
fn objects(app: &Shared, site: i64) -> Result<impl Iterator<Item = Result<Object>>> {
    let mut names = app.store.caldav_names(site)?;
    let events = app.store.site_event_series(site, i64::MIN / 2, i64::MAX / 2)?;
    Ok(events.map(move |event| {
        let event = event?;
        let n = names.remove(&event.id).unwrap_or_else(|| own_name(app, site, event.id));
        Ok(Object { name: n.name, uid: n.uid, event })
    }))
}

/// What an event is called that no client gave a name.
fn own_name(app: &Shared, site: i64, id: i64) -> ClientName {
    ClientName { name: format!("{id}.ics"), uid: crate::sites::site_event_uid(site, id, app.hostname()) }
}

fn object(app: &Shared, site: i64, name: &str) -> Result<Option<Object>> {
    let id = match app.store.caldav_event_by_name(site, name)? {
        Some(id) => id,
        None => match name.strip_suffix(".ics").and_then(|n| n.parse().ok()) {
            // A renamed event is only found under its client name.
            Some(id) if app.store.caldav_name(id)?.is_none() => id,
            _ => return Ok(None),
        },
    };
    let Some(event) = app.store.site_event(id)?.filter(|e| e.site_id == site) else { return Ok(None) };
    let n = app.store.caldav_name(id)?.unwrap_or_else(|| own_name(app, site, id));
    Ok(Some(Object { name: n.name, uid: n.uid, event }))
}

// ------------------------------------------------------------------ routing

enum Loc {
    Root,
    Principal,
    Home,
    Calendar(i64),
    Object(i64, String),
    /// One of the person's own calendar folders (`me-<folder>`).
    Mine(i64, Option<String>),
    /// A calendar folder someone shares with the person (`of-<folder>`).
    Theirs(i64, Option<String>),
    /// One of the person's own task folders (`tasks-<folder>`), as a task list.
    Tasks(i64, Option<String>),
    /// Scheduling inbox and outbox (RFC 6638).
    Inbox,
    Outbox,
}

fn locate(path: &str) -> Option<Loc> {
    let rest = path.strip_prefix("/caldav")?.trim_matches('/');
    let parts: Vec<&str> = if rest.is_empty() { Vec::new() } else { rest.split('/').collect() };
    match parts.as_slice() {
        [] => Some(Loc::Root),
        ["principal"] => Some(Loc::Principal),
        ["inbox"] => Some(Loc::Inbox),
        ["outbox"] => Some(Loc::Outbox),
        ["sites"] => Some(Loc::Home),
        ["sites", id] if id.starts_with("me-") => Some(Loc::Mine(id[3..].parse().ok()?, None)),
        ["sites", id] if id.starts_with("tasks-") => Some(Loc::Tasks(id[6..].parse().ok()?, None)),
        ["sites", id] if id.starts_with("of-") => Some(Loc::Theirs(id[3..].parse().ok()?, None)),
        ["sites", id] => Some(Loc::Calendar(id.parse().ok()?)),
        ["sites", id, name] => {
            let name = pct_decode(name);
            if name.is_empty() || name.len() > 200 || name.contains(['/', '\\']) {
                return None;
            }
            if let Some(f) = id.strip_prefix("me-") {
                return Some(Loc::Mine(f.parse().ok()?, Some(name)));
            }
            if let Some(f) = id.strip_prefix("tasks-") {
                return Some(Loc::Tasks(f.parse().ok()?, Some(name)));
            }
            if let Some(f) = id.strip_prefix("of-") {
                return Some(Loc::Theirs(f.parse().ok()?, Some(name)));
            }
            Some(Loc::Object(id.parse().ok()?, name))
        }
        _ => None,
    }
}

pub async fn handle(app: Shared, user: User, method: Method, raw_path: &str, headers: &HeaderMap, body: Bytes) -> Response {
    answered(respond(&app, &user, &method, raw_path, headers, &body).await)
}

async fn respond(app: &Shared, user: &User, method: &Method, raw_path: &str, headers: &HeaderMap, body: &Bytes) -> Result<Response> {
    use crate::dav_pim::{Coll, Kind, collection, own_folder, shared_folder};
    if user.kind != "user" {
        return Ok(status(StatusCode::FORBIDDEN));
    }
    if too_long(method, body) {
        return Ok(status(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let not_found = || Ok(status(StatusCode::NOT_FOUND));
    let Some(loc) = locate(raw_path) else { return not_found() };
    // The site and the caller's role in it.
    let site = |id: i64| -> Result<Option<(crate::sites::Site, crate::cloud::Role)>> {
        let Some(role) = app.store.site_role(id, user.id)? else { return Ok(None) };
        Ok(app.store.site(id)?.map(|s| (s, role)))
    };
    Ok(match (method.as_str(), loc) {
        ("OPTIONS", _) => options(),
        (_, Loc::Mine(folder, name)) => {
            let Some(f) = own_folder(app, user, folder, Kind::Calendar)?.filter(|_| user.mailbox) else { return not_found() };
            collection(app, method, &Coll::own(f, Kind::Calendar), name.as_deref(), headers, body).await?
        }
        (_, Loc::Tasks(folder, name)) => {
            // The plan tasks assigned to the person are brought up to date first.
            if app.store.plan_mirror_folder(user.id)? == Some(folder) {
                crate::copies::soon(app, user).await;
            }
            let Some(f) = own_folder(app, user, folder, Kind::Tasks)? else { return not_found() };
            collection(app, method, &Coll::own(f, Kind::Tasks), name.as_deref(), headers, body).await?
        }
        (_, Loc::Theirs(folder, name)) => {
            let Some(c) = shared_folder(app, user, folder)?.filter(|_| user.mailbox) else { return not_found() };
            collection(app, method, &c, name.as_deref(), headers, body).await?
        }
        ("PROPFIND", Loc::Root) => propfind_root(app, user, body, "/caldav/"),
        ("PROPFIND", Loc::Principal) => propfind_root(app, user, body, "/caldav/principal/"),
        ("PROPFIND", place @ (Loc::Inbox | Loc::Outbox)) => {
            let inbox = matches!(place, Loc::Inbox);
            let (href, kind) = if inbox { ("/caldav/inbox/", "schedule-inbox") } else { ("/caldav/outbox/", "schedule-outbox") };
            let found = vec![
                ("resourcetype", format!("<d:resourcetype><d:collection /><c:{kind} /></d:resourcetype>")),
                ("displayname", format!("<d:displayname>{}</d:displayname>", if inbox { "Inbox" } else { "Outbox" })),
                ("current-user-privilege-set", privileges(false)),
                ("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()),
            ];
            multistatus(&response(href, &found, &requested(body)))
        }
        ("REPORT", Loc::Inbox) => multistatus(""),
        ("POST", Loc::Outbox) if user.mailbox => free_busy(app, body)?,
        ("PROPFIND", Loc::Home) => propfind_home(app, user, headers, body)?,
        ("PROPFIND", Loc::Calendar(id)) => match site(id)? {
            Some((s, role)) => propfind_calendar(app, &s, role.can_write(), headers, body)?,
            None => status(StatusCode::NOT_FOUND),
        },
        ("PROPFIND", Loc::Object(id, name)) => match (site(id)?, object(app, id, &name)?) {
            (Some(_), Some(o)) => multistatus(&object_response(app, id, &o, &o.etag(), &requested(body))),
            _ => status(StatusCode::NOT_FOUND),
        },
        ("REPORT", Loc::Calendar(id)) => match site(id)? {
            Some(_) => report(app, id, body)?,
            None => status(StatusCode::NOT_FOUND),
        },
        ("GET" | "HEAD", Loc::Object(id, name)) => match (site(id)?, object(app, id, &name)?) {
            (Some(_), Some(o)) => {
                let text = if method == Method::HEAD { String::new() } else { o.ics(app) };
                let mut r = text.into_response();
                let h = r.headers_mut();
                h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/calendar; charset=utf-8"));
                if let Ok(v) = HeaderValue::from_str(&o.etag()) {
                    h.insert(header::ETAG, v);
                }
                r
            }
            _ => status(StatusCode::NOT_FOUND),
        },
        ("PUT", Loc::Object(id, name)) => match site(id)? {
            Some((_, role)) if role.can_write() => put(app, user, id, &name, headers, body).await?,
            Some(_) => status(StatusCode::FORBIDDEN),
            None => status(StatusCode::NOT_FOUND),
        },
        ("DELETE", Loc::Object(id, name)) => match (site(id)?, object(app, id, &name)?) {
            (Some((_, role)), Some(_)) if !role.can_write() => status(StatusCode::FORBIDDEN),
            (Some(_), Some(o)) => {
                if let Some(m) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok())
                    && m.trim() != "*"
                    && m.trim() != o.etag()
                {
                    return Ok(status(StatusCode::PRECONDITION_FAILED));
                }
                let b = Bytes::from(json!({ "id": o.event.id }).to_string());
                match crate::webmail::site_api::delete_event(app, user, &b).await {
                    Ok(_) => {
                        let _ = app.store.delete_caldav_name(o.event.id);
                        status(StatusCode::NO_CONTENT)
                    }
                    Err((code, _)) => status(code),
                }
            }
            _ => status(StatusCode::NOT_FOUND),
        },
        ("GET" | "HEAD", _) => {
            // Browsers opening the address get a short pointer.
            let mut r = "Ondura CalDAV: add this server to a calendar app to see the calendars of your sites.\n".into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
            r
        }
        ("PROPPATCH", _) | ("MKCALENDAR", _) | ("MKCOL", _) | ("MOVE", _) | ("COPY", _) => status(StatusCode::FORBIDDEN),
        _ => status(StatusCode::METHOD_NOT_ALLOWED),
    })
}

/// A free/busy request posted to the outbox (RFC 6638): when each asked-for
/// person of this server is busy (times only, which everyone here may see).
fn free_busy(app: &Shared, body: &Bytes) -> Result<Response> {
    let bad = || Ok(status(StatusCode::BAD_REQUEST));
    let Some(text) = std::str::from_utf8(body).ok().filter(|t| t.len() <= 256 << 10) else { return bad() };
    // Unfolded lines of the VFREEBUSY.
    let unfolded = text.replace("\r\n ", "").replace("\r\n\t", "").replace("\n ", "").replace("\n\t", "");
    let mut from = None;
    let mut to = None;
    let mut people: Vec<String> = Vec::new();
    let mut uid = String::new();
    let mut organizer = String::new();
    let value = |l: &str| l.split_once(':').map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    for l in unfolded.lines() {
        let key = l.split([';', ':']).next().unwrap_or("").to_ascii_uppercase();
        match key.as_str() {
            "DTSTART" => from = parse_utc(&value(l)),
            "DTEND" => to = parse_utc(&value(l)),
            "UID" => uid = value(l),
            "ORGANIZER" => organizer = value(l),
            "ATTENDEE" => people.push(value(l).trim_start_matches("mailto:").trim_start_matches("MAILTO:").to_string()),
            _ => {}
        }
    }
    let (Some(from), Some(to)) = (from, to) else { return bad() };
    // (The UID and the organizer come back with each answer.)
    if to <= from || to.saturating_sub(from) > 62 * 86_400 || people.len() > 50 || uid.len().max(organizer.len()) > 1_000 {
        return bad();
    }
    let stamp = |t: i64| chrono_like(t);
    let mut out = String::new();
    for email in people {
        let owner = app.store.user_of_address(&email)?.filter(|u| u.enabled && u.mailbox);
        let (code, data) = match owner {
            None => ("3.7;Invalid calendar user", String::new()),
            Some(o) => {
                let busy = crate::calendar::busy_times(app, o.id, from, to)?;
                let mut ics = format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Ondura//CalDAV//EN\r\nMETHOD:REPLY\r\nBEGIN:VFREEBUSY\r\nUID:{uid}\r\nDTSTAMP:{}\r\nDTSTART:{}\r\nDTEND:{}\r\nORGANIZER:{organizer}\r\nATTENDEE:mailto:{email}\r\n", stamp(crate::store::now()), stamp(from), stamp(to));
                for b in busy.iter().filter(|b| b.end > from && b.start < to) {
                    let kind = match b.status {
                        crate::model::BusyStatus::Free => continue,
                        crate::model::BusyStatus::Tentative => "BUSY-TENTATIVE",
                        crate::model::BusyStatus::Oof => "BUSY-UNAVAILABLE",
                        _ => "BUSY",
                    };
                    ics.push_str(&format!("FREEBUSY;FBTYPE={kind}:{}/{}\r\n", stamp(b.start.max(from)), stamp(b.end.min(to))));
                }
                ics.push_str("END:VFREEBUSY\r\nEND:VCALENDAR\r\n");
                ("2.0;Success", ics)
            }
        };
        out.push_str(&format!(
            "<c:response><c:recipient><d:href>mailto:{}</d:href></c:recipient><c:request-status>{code}</c:request-status>{}</c:response>",
            escape(&email),
            if data.is_empty() { String::new() } else { format!("<c:calendar-data>{}</c:calendar-data>", escape(&data)) }
        ));
    }
    let body = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<c:schedule-response xmlns:d=\"DAV:\" xmlns:c=\"{CALDAV}\">{out}</c:schedule-response>");
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml; charset=utf-8"));
    Ok(r)
}

/// A UTC time as iCalendar writes it (20261130T090000Z).
fn chrono_like(t: i64) -> String {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

fn options() -> Response {
    let mut r = status(StatusCode::OK);
    let h = r.headers_mut();
    h.insert("DAV", HeaderValue::from_static("1, 3, calendar-access, calendar-auto-schedule, addressbook"));
    h.insert(header::ALLOW, HeaderValue::from_static("OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, REPORT, POST"));
    r
}

/// The root and the principal: who is signed in and where the calendars are.
fn propfind_root(app: &Shared, user: &User, body: &Bytes, href: &str) -> Response {
    let wanted = requested(body);
    let name = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let principal = href == "/caldav/principal/";
    let found = vec![
        ("resourcetype", if principal { "<d:resourcetype><d:collection /><d:principal /></d:resourcetype>".to_string() } else { "<d:resourcetype><d:collection /></d:resourcetype>".to_string() }),
        ("displayname", format!("<d:displayname>{}</d:displayname>", escape(&name))),
        ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
        ("principal-URL", "<d:principal-URL><d:href>/caldav/principal/</d:href></d:principal-URL>".to_string()),
        ("principal-collection-set", "<d:principal-collection-set><d:href>/caldav/</d:href></d:principal-collection-set>".to_string()),
        ("calendar-home-set", "<c:calendar-home-set><d:href>/caldav/sites/</d:href></c:calendar-home-set>".to_string()),
        ("addressbook-home-set", "<card:addressbook-home-set><d:href>/carddav/books/</d:href></card:addressbook-home-set>".to_string()),
        (
            "calendar-user-address-set",
            {
                let mut addrs = vec![user.email.clone()];
                for a in app.store.send_as_addresses(user.id).unwrap_or_default() {
                    if !addrs.iter().any(|x| x.eq_ignore_ascii_case(&a)) {
                        addrs.push(a);
                    }
                }
                let hrefs: String = addrs.iter().map(|a| format!("<d:href>mailto:{}</d:href>", escape(a))).collect();
                format!("<c:calendar-user-address-set>{hrefs}<d:href>/caldav/principal/</d:href></c:calendar-user-address-set>")
            },
        ),
        ("calendar-user-type", "<c:calendar-user-type>INDIVIDUAL</c:calendar-user-type>".to_string()),
        ("schedule-inbox-URL", "<c:schedule-inbox-URL><d:href>/caldav/inbox/</d:href></c:schedule-inbox-URL>".to_string()),
        ("schedule-outbox-URL", "<c:schedule-outbox-URL><d:href>/caldav/outbox/</d:href></c:schedule-outbox-URL>".to_string()),
        ("current-user-privilege-set", privileges(false)),
    ];
    multistatus(&response(href, &found, &wanted))
}

fn calendar_props(s: &crate::sites::Site, write: bool, ctag: &str) -> Vec<(&'static str, String)> {
    let color = ["#4A62D2FF", "#2E9E6BFF", "#D2694AFF", "#9B4AD2FF", "#D2A84AFF", "#4AA8D2FF"][(s.id as usize) % 6];
    vec![
        ("resourcetype", "<d:resourcetype><d:collection /><c:calendar /></d:resourcetype>".to_string()),
        ("displayname", format!("<d:displayname>{}</d:displayname>", escape(&s.name))),
        ("calendar-description", format!("<c:calendar-description>{}</c:calendar-description>", escape(&s.description))),
        ("getctag", format!("<cs:getctag>{}</cs:getctag>", escape(ctag))),
        ("supported-calendar-component-set", "<c:supported-calendar-component-set><c:comp name=\"VEVENT\" /></c:supported-calendar-component-set>".to_string()),
        (
            "supported-report-set",
            "<d:supported-report-set><d:supported-report><d:report><c:calendar-multiget /></d:report></d:supported-report><d:supported-report><d:report><c:calendar-query /></d:report></d:supported-report></d:supported-report-set>".to_string(),
        ),
        ("current-user-privilege-set", privileges(write)),
        ("calendar-color", format!("<a:calendar-color>{color}</a:calendar-color>")),
        ("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()),
        ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
    ]
}

/// The calendar home: one calendar per site.
fn propfind_home(app: &Shared, user: &User, headers: &HeaderMap, body: &Bytes) -> Result<Response> {
    let wanted = requested(body);
    let home = vec![
        ("resourcetype", "<d:resourcetype><d:collection /></d:resourcetype>".to_string()),
        ("displayname", "<d:displayname>Calendars</d:displayname>".to_string()),
        ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
        ("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()),
        ("current-user-privilege-set", privileges(false)),
    ];
    let mut out = Answer::new("/caldav/sites/");
    out.add(&response("/caldav/sites/", &home, &wanted));
    if depth(headers) == 0 {
        return Ok(out.send());
    }
    use crate::dav_pim::{Coll, Kind, collection_response, own_folders, shared_folders};
    if user.mailbox {
        let own = own_folders(app, user, Kind::Calendar)?.into_iter().map(|f| Coll::own(f, Kind::Calendar));
        for c in own.chain(shared_folders(app, user)?) {
            out.add(&collection_response(app, &c, &wanted)?);
        }
    }
    // Task folders (accounts without a mailbox have tasks too).
    for f in own_folders(app, user, Kind::Tasks)? {
        out.add(&collection_response(app, &Coll::own(f, Kind::Tasks), &wanted)?);
    }
    for (s, role) in app.store.sites_for(user.id)? {
        let mut tag = Tag::new(&s.name);
        if wants(&wanted, "getctag") {
            for o in objects(app, s.id)? {
                let o = o?;
                tag.add(&o.name, &o.etag());
            }
        }
        out.add(&response(&format!("/caldav/sites/{}/", s.id), &calendar_props(&s, role.can_write(), &tag.done()), &wanted));
    }
    Ok(out.send())
}

fn object_response(app: &Shared, site: i64, o: &Object, etag: &str, wanted: &Option<Vec<String>>) -> String {
    let mut props = vec![
        ("resourcetype", "<d:resourcetype />".to_string()),
        ("getetag", format!("<d:getetag>{}</d:getetag>", escape(etag))),
        ("getcontenttype", "<d:getcontenttype>text/calendar; charset=utf-8; component=vevent</d:getcontenttype>".to_string()),
    ];
    // Only when it is named (RFC 4791, 9.6).
    if wanted.is_some() && wants(wanted, "calendar-data") {
        props.push(("calendar-data", format!("<c:calendar-data>{}</c:calendar-data>", escape(&o.ics(app)))));
    }
    response(&format!("/caldav/sites/{site}/{}", pct_encode(&o.name)), &props, wanted)
}

fn propfind_calendar(app: &Shared, s: &crate::sites::Site, write: bool, headers: &HeaderMap, body: &Bytes) -> Result<Response> {
    let wanted = requested(body);
    let members = depth(headers) > 0;
    let href = format!("/caldav/sites/{}/", s.id);
    let mut out = Answer::new(&href);
    let mut tag = Tag::new(&s.name);
    if members || wants(&wanted, "getctag") {
        for o in objects(app, s.id)? {
            let o = o?;
            let etag = o.etag();
            tag.add(&o.name, &etag);
            if members {
                out.add(&object_response(app, s.id, &o, &etag, &wanted));
            }
        }
    }
    out.first(&response(&href, &calendar_props(s, write, &tag.done()), &wanted));
    Ok(out.send())
}

/// calendar-multiget (the events named) and calendar-query (events in a
/// time range, or all).
fn report(app: &Shared, site: i64, body: &Bytes) -> Result<Response> {
    let bad = || Ok(status(StatusCode::BAD_REQUEST));
    let Ok(text) = std::str::from_utf8(body) else { return bad() };
    let Ok(doc) = Node::parse(text) else { return bad() };
    let Some(root) = doc.children.first() else { return bad() };
    let wanted = requested(body).or_else(|| Some(vec!["getetag".into(), "calendar-data".into()]));
    let base = format!("/caldav/sites/{site}/");
    let mut out = Answer::new(&base);
    match root.name.as_str() {
        "calendar-multiget" => {
            for (href, name) in named(root, &base) {
                let found = match &name {
                    Some(n) => object(app, site, n)?,
                    None => None,
                };
                if !out.add(&found.map_or_else(|| gone(href), |o| object_response(app, site, &o, &o.etag(), &wanted))) {
                    break;
                }
            }
        }
        "calendar-query" => {
            let range = time_range(root);
            for o in objects(app, site)? {
                let o = o?;
                let e = &o.event;
                if in_range(range, e.start, e.end, e.recurrence.is_some()) && !out.add(&object_response(app, site, &o, &o.etag(), &wanted)) {
                    break;
                }
            }
        }
        _ => return Ok(status(StatusCode::FORBIDDEN)),
    }
    Ok(out.send())
}

/// The objects a multiget names, each once and no more than a collection has:
/// the address as it was given, and the name in the collection at `base`.
pub(crate) fn named<'a>(root: &'a Node, base: &str) -> Vec<(&'a str, Option<String>)> {
    let mut seen = HashSet::new();
    let href = |n: &'a Node| {
        let h = n.text.trim();
        let path = h.find(base).map_or(h, |i| &h[i..]);
        (h, path.strip_prefix(base).map(pct_decode))
    };
    root.children_named("href").map(href).filter(|(h, name)| seen.insert(name.clone().unwrap_or_else(|| h.to_string()))).take(crate::dav_pim::MAX_OBJECTS as usize).collect()
}

/// The answer for an object that isn't there.
pub(crate) fn gone(href: &str) -> String {
    format!("<d:response><d:href>{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>", escape(href))
}

/// The time a query asks for: from and to, both can be open.
pub(crate) type Range = Option<(Option<i64>, Option<i64>)>;

pub(crate) fn time_range(root: &Node) -> Range {
    root.find("time-range").map(|t| (t.attr("start").and_then(parse_utc), t.attr("end").and_then(parse_utc)))
}

/// Series are always in range; their occurrences may fall into it.
pub(crate) fn in_range(range: Range, start: i64, end: i64, series: bool) -> bool {
    range.is_none_or(|(from, to)| series || (from.is_none_or(|f| end > f) && to.is_none_or(|t| start < t)))
}

/// `20261129T120000Z` as Unix seconds.
pub(crate) fn parse_utc(s: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(s.trim().trim_end_matches('Z'), "%Y%m%dT%H%M%S").ok().map(|d| d.and_utc().timestamp())
}

/// PUT: a new event at the client's address, or a change to one.
async fn put(app: &Shared, user: &User, site: i64, name: &str, headers: &HeaderMap, body: &Bytes) -> Result<Response> {
    if body.len() > MAX_BODY {
        return Ok(status(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let Some(ev) = std::str::from_utf8(body).ok().and_then(|t| crate::ical::parse(t).events.into_iter().next()) else { return Ok(status(StatusCode::BAD_REQUEST)) };
    let mut existing = object(app, site, name)?;
    if existing.is_none() {
        // Some clients put a known event at another address: match its UID.
        let id = app.store.caldav_event_by_uid(site, &ev.uid)?.or_else(|| crate::sites::parse_site_event_uid(&ev.uid).filter(|(s, _)| *s == site).map(|(_, id)| id));
        if let Some(event) = id.map(|id| app.store.site_event(id)).transpose()?.flatten().filter(|e| e.site_id == site) {
            existing = Some(Object { name: name.to_string(), uid: ev.uid.clone(), event });
        }
    }
    let if_none = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    match &existing {
        Some(_) if if_none == Some("*") => return Ok(status(StatusCode::PRECONDITION_FAILED)),
        Some(o) if if_match.is_some_and(|m| m != "*" && m != o.etag()) => return Ok(status(StatusCode::PRECONDITION_FAILED)),
        None if if_match.is_some() => return Ok(status(StatusCode::PRECONDITION_FAILED)),
        _ => {}
    }
    let before = existing.as_ref().map(|o| o.event.clone());
    let title = if ev.subject.trim().is_empty() { "(no title)".to_string() } else { ev.subject.clone() };
    let event = SiteEvent {
        id: before.as_ref().map_or(0, |b| b.id),
        site_id: site,
        title,
        location: ev.location.clone(),
        notes: ev.body.clone(),
        start: ev.start,
        end: ev.end,
        all_day: ev.all_day,
        created_by: String::new(),
        updated: 0,
        updated_by: String::new(),
        recurrence: ev.recurrence.clone(),
        series_start: None,
        series_end: None,
        occurrence_start: None,
        exceptions: Vec::new(),
        // Invitations stay as they are; calendar apps don't manage them here.
        attendees: before.as_ref().map(|b| b.attendees.clone()).unwrap_or_default(),
        organizer: None,
    };
    let mut v = serde_json::to_value(&event).unwrap_or_default();
    v["site"] = json!(site);
    let id = match crate::webmail::site_api::save_event(app, user, &Bytes::from(v.to_string())).await {
        Ok(r) => r["id"].as_i64().unwrap_or(0),
        Err((code, msg)) => {
            tracing::debug!(site, name, "CalDAV PUT refused: {msg}");
            return Ok(status(if code == StatusCode::BAD_REQUEST { StatusCode::FORBIDDEN } else { code }));
        }
    };
    // Single changes of a series.
    if ev.recurrence.is_some() && sync_exceptions(app, id, &ev.exceptions)? {
        crate::copies::answered(crate::webmail::site_api::resend_site_invites(app, user, id).await)?;
    }
    // Keep the client's address and UID unless they are the default ones.
    let host = app.hostname().to_string();
    if name != format!("{id}.ics") || ev.uid != crate::sites::site_event_uid(site, id, &host) {
        let _ = app.store.set_caldav_name(id, site, name, &ev.uid);
    }
    let mut r = status(if before.is_some() { StatusCode::NO_CONTENT } else { StatusCode::CREATED });
    if let Some(o) = object(app, site, name)?
        && let Ok(v) = HeaderValue::from_str(&o.etag())
    {
        r.headers_mut().insert(header::ETAG, v);
    }
    Ok(r)
}

/// Bring a series' single changes in line with what the client sent;
/// true when something changed.
pub(crate) fn sync_exceptions(app: &Shared, id: i64, wanted: &[crate::model::Exception]) -> anyhow::Result<bool> {
    let Some(e) = app.store.site_event(id)? else { return Ok(false) };
    let key = |x: &crate::model::Exception| (x.deleted, x.subject.clone(), x.location.clone(), x.body.clone(), x.start, x.end);
    let have: HashMap<i64, _> = e.exceptions.iter().map(|x| (x.original_start, key(x))).collect();
    let sent: HashSet<i64> = wanted.iter().map(|x| x.original_start).collect();
    let gone = have.keys().filter(|o| !sent.contains(o)).map(|o| (*o, None));
    let changes = wanted.iter().take(crate::sites::MAX_EXCEPTIONS).filter(|x| have.get(&x.original_start) != Some(&key(x))).map(|x| {
        let change = crate::model::Exception {
            original_start: x.original_start,
            deleted: x.deleted,
            subject: x.subject.clone(),
            location: x.location.clone(),
            body: x.body.clone(),
            start: x.start,
            end: x.end,
            ..Default::default()
        };
        (x.original_start, Some(change))
    });
    let changes: Vec<_> = gone.chain(changes).collect();
    Ok(!changes.is_empty() && crate::copies::allowed(app.store.set_site_occurrences(id, changes))?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_names() {
        assert!(matches!(locate("/caldav"), Some(Loc::Root)));
        assert!(matches!(locate("/caldav/principal/"), Some(Loc::Principal)));
        assert!(matches!(locate("/caldav/sites/"), Some(Loc::Home)));
        assert!(matches!(locate("/caldav/sites/7/"), Some(Loc::Calendar(7))));
        assert!(matches!(locate("/caldav/sites/7/A%20B.ics"), Some(Loc::Object(7, n)) if n == "A B.ics"));
        assert!(locate("/caldav/sites/x/").is_none());
        assert!(locate("/caldav/sites/7/a%2Fb.ics").is_none());
        assert!(locate("/caldav/other").is_none());
        assert_eq!(pct_encode("A B@x.ics"), "A%20B@x.ics");
        assert_eq!(parse_utc("20261129T120000Z"), Some(1_795_953_600));
    }

    #[test]
    fn what_is_asked_for() {
        let asked = |props: &str| requested(&Bytes::from(format!("<d:propfind xmlns:d=\"DAV:\"><d:prop>{props}</d:prop></d:propfind>")));
        assert_eq!(requested(&Bytes::new()), None);
        assert_eq!(asked(&"<d:getetag/><d:displayname/>".repeat(5_000)).unwrap(), ["getetag", "displayname"]);
        let many: String = (0..5_000).map(|i| format!("<d:p{i}/>")).collect();
        assert_eq!(asked(&many).unwrap().len(), 100);
        assert!(asked(&format!("<d:{}/>", "x".repeat(5_000))).unwrap().is_empty());
        // Each address once, however it is written.
        let xml = format!("<m>{}<href>https://ondura.example/caldav/sites/7/A%20B.ics</href><href>/other</href><href>/other</href></m>", "<href>/caldav/sites/7/A B.ics</href>".repeat(1_000));
        let doc = Node::parse(&xml).unwrap();
        assert_eq!(named(&doc.children[0], "/caldav/sites/7/"), [("/caldav/sites/7/A B.ics", Some("A B.ics".to_string())), ("/other", None)]);
        let many: String = (0..20_000).map(|i| format!("<href>/caldav/sites/7/{i}.ics</href>")).collect();
        assert_eq!(named(&Node::parse(&format!("<m>{many}</m>")).unwrap().children[0], "/caldav/sites/7/").len(), 10_000);
        // The tag of a collection is the one clients have from before.
        let mut tag = Tag::new("Team");
        tag.add("1.ics", "\"a\"");
        tag.add("2.ics", "\"b\"");
        assert_eq!(tag.done(), format!("\"{}\"", digest_hex(b"Team\n1.ics\"a\"2.ics\"b\"")));
    }

    async fn call(app: &Shared, user: &User, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (StatusCode, HeaderMap, String) {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.insert(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        let r = handle(app.clone(), user.clone(), Method::from_bytes(method.as_bytes()).unwrap(), path, &h, Bytes::from(body.to_string())).await;
        let (parts, b) = r.into_parts();
        let text = String::from_utf8(axum::body::to_bytes(b, usize::MAX).await.unwrap().to_vec()).unwrap();
        (parts.status, parts.headers, text)
    }

    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VEVENT\r\nUID:client-uid-1\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261202T090000Z\r\nDTEND:20261202T100000Z\r\nSUMMARY:Standup\r\nLOCATION:Raum 1\r\nRRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:client-uid-1\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID:20261209T090000Z\r\nDTSTART:20261209T130000Z\r\nDTEND:20261209T140000Z\r\nSUMMARY:Standup (später)\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[tokio::test]
    async fn meetings_put_over_caldav_are_scheduled() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let cal = crate::calendar::default_calendar(&app, niklas.id).unwrap();
        let (_, h, _) = call(&app, &niklas, "OPTIONS", "/caldav/", &[], "").await;
        assert!(h.get("DAV").unwrap().to_str().unwrap().contains("calendar-auto-schedule"));
        let (_, _, xml) = call(&app, &niklas, "PROPFIND", "/caldav/principal/", &[("Depth", "0")], "<d:propfind xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><c:schedule-outbox-URL/><c:calendar-user-address-set/></d:prop></d:propfind>").await;
        assert!(xml.contains("/caldav/outbox/") && xml.contains(&format!("mailto:{}", niklas.email)));
        let ev = |seq: u32, summary: &str, partstat: &str| format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VEVENT\r\nUID:dav-meet-1\r\nDTSTAMP:20261101T000000Z\r\nSEQUENCE:{seq}\r\nDTSTART:20261202T090000Z\r\nDTEND:20261202T100000Z\r\nSUMMARY:{summary}\r\nORGANIZER:mailto:{}\r\nATTENDEE;PARTSTAT={partstat};CN=Anna:mailto:anna@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n", niklas.email);
        let path = format!("/caldav/sites/me-{}/meet.ics", cal.id);
        let (st, _, _) = call(&app, &niklas, "PUT", &path, &[], &ev(0, "Planung", "NEEDS-ACTION")).await;
        assert_eq!(st, StatusCode::CREATED);
        // Anna got the invitation, and the meeting is in her calendar.
        let item = crate::calendar::find_by_uid(&app, anna.id, "dav-meet-1").unwrap().expect("invited");
        assert_eq!(item.event().unwrap().subject, "Planung");
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
        // Putting it again unchanged (an alarm, say) sends nothing; a new title does.
        call(&app, &niklas, "PUT", &path, &[], &ev(0, "Planung", "NEEDS-ACTION")).await;
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
        call(&app, &niklas, "PUT", &path, &[], &ev(0, "Planung neu", "NEEDS-ACTION")).await;
        assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 2);
        assert_eq!(crate::calendar::find_by_uid(&app, anna.id, "dav-meet-1").unwrap().unwrap().event().unwrap().subject, "Planung neu");
        // Anna accepts in her calendar app: Niklas's meeting shows it.
        let acal = crate::calendar::default_calendar(&app, anna.id).unwrap();
        let aitem = crate::calendar::find_by_uid(&app, anna.id, "dav-meet-1").unwrap().unwrap();
        let (_, _, list) = call(&app, &anna, "PROPFIND", &format!("/caldav/sites/me-{}/", acal.id), &[("Depth", "1")], "").await;
        let name = list.split("<d:href>").filter_map(|x| x.split_once("</d:href>").map(|(h, _)| h.to_string())).find(|h| h.ends_with(".ics")).unwrap_or(format!("/caldav/sites/me-{}/{}.ics", acal.id, aitem.id));
        let (st, _, _) = call(&app, &anna, "PUT", &name, &[], &ev(1, "Planung neu", "ACCEPTED")).await;
        assert!(st.is_success(), "{st}");
        let own = crate::calendar::find_by_uid(&app, niklas.id, "dav-meet-1").unwrap().unwrap();
        assert_eq!(own.event().unwrap().attendees[0].status, crate::model::Response::Accepted);
        // Free/busy through the outbox.
        let fb = format!("BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VFREEBUSY\r\nUID:fb1\r\nDTSTART:20261202T000000Z\r\nDTEND:20261203T000000Z\r\nORGANIZER:mailto:{}\r\nATTENDEE:mailto:anna@example.com\r\nATTENDEE:mailto:nobody@else.example\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n", niklas.email);
        let (st, _, xml) = call(&app, &niklas, "POST", "/caldav/outbox/", &[], &fb).await;
        assert_eq!(st, StatusCode::OK);
        assert!(xml.contains("2.0;Success") && xml.contains("FREEBUSY;FBTYPE=BUSY:20261202T090000Z/20261202T100000Z") && xml.contains("3.7;"), "{xml}");
        // Deleting it cancels it.
        let (st, _, _) = call(&app, &niklas, "DELETE", &path, &[], "").await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert!(crate::calendar::find_by_uid(&app, anna.id, "dav-meet-1").unwrap().unwrap().event().unwrap().cancelled);
    }

    #[tokio::test]
    async fn an_answer_has_an_end() {
        let (app, user) = crate::app::App::test();
        let site = app.store.create_site(user.id, "Team", "").unwrap();
        let cal = crate::calendar::default_calendar(&app, user.id).unwrap().id;
        let query = |what: &str| format!("<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:getetag/>{what}</d:prop></c:calendar-query>");
        for base in [format!("/caldav/sites/{site}/"), format!("/caldav/sites/me-{cal}/")] {
            for i in 0..20 {
                let ics = format!("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e{i}\r\nDTSTART:20261202T090000Z\r\nDTEND:20261202T100000Z\r\nSUMMARY:E{i}\r\nDESCRIPTION:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n", "x".repeat(9_000));
                assert_eq!(call(&app, &user, "PUT", &format!("{base}e{i}.ics"), &[], &ics).await.0, StatusCode::CREATED);
            }
            // All of them without their contents, and with contents as many as fit.
            let (st, _, xml) = call(&app, &user, "REPORT", &base, &[], &query("")).await;
            assert_eq!((st, xml.matches(".ics</d:href>").count(), xml.contains("HTTP/1.1 507")), (StatusCode::MULTI_STATUS, 20, false));
            let (st, _, xml) = call(&app, &user, "REPORT", &base, &[], &query("<c:calendar-data/>")).await;
            let fit = xml.matches(".ics</d:href>").count();
            assert!(st == StatusCode::MULTI_STATUS && (5..20).contains(&fit), "{st} {fit}");
            assert!(xml.len() < MAX_ANSWER + 1_000 && xml.ends_with(&format!("<d:response><d:href>{base}</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status><d:error><d:number-of-matches-within-limits /></d:error></d:response></d:multistatus>")));
            // One named a thousand times is one.
            let hrefs = format!("<d:href>{base}e1.ics</d:href>").repeat(1_000);
            let (_, _, xml) = call(&app, &user, "REPORT", &base, &[], &query("<c:calendar-data/>").replace("calendar-query", "calendar-multiget").replace("</c:calendar-multiget>", &format!("{hrefs}</c:calendar-multiget>"))).await;
            assert_eq!((xml.matches("BEGIN:VEVENT").count(), xml.contains("HTTP/1.1 507")), (1, false));
            assert_eq!(call(&app, &user, "REPORT", &base, &[], &" ".repeat(MAX_ASKED + 1)).await.0, StatusCode::PAYLOAD_TOO_LARGE);
        }
        // What can't be looked up isn't gone: a client would delete it.
        let db = |sql: &str| app.store.db().execute(sql, params![]).unwrap();
        for (table, base) in [("site_events", format!("/caldav/sites/{site}/")), ("dav_names", format!("/caldav/sites/me-{cal}/")), ("site_events", "/caldav/sites/".into()), ("calendar_shares", "/caldav/sites/".into())] {
            db(&format!("ALTER TABLE {table} RENAME TO away"));
            assert_eq!(call(&app, &user, "PROPFIND", &base, &[], "").await.0, StatusCode::SERVICE_UNAVAILABLE, "{table} {base}");
            db(&format!("ALTER TABLE away RENAME TO {table}"));
            assert_eq!(call(&app, &user, "PROPFIND", &base, &[], "").await.0, StatusCode::MULTI_STATUS, "{table} {base}");
        }
    }

    #[tokio::test]
    async fn site_calendars_over_caldav() {
        let (app, user) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let site = app.store.create_site(user.id, "Team", "Unser Team").unwrap();
        app.store.set_site_member(site, anna.id, crate::cloud::Role::Viewer).unwrap();
        let other = app.store.create_site(anna.id, "Fremd", "").unwrap();

        // Discovery: principal, home, calendars of one's own sites.
        let (st, _, xml) = call(&app, &user, "PROPFIND", "/caldav/", &[("Depth", "0")], "<d:propfind xmlns:d=\"DAV:\"><d:prop><d:current-user-principal/></d:prop></d:propfind>").await;
        assert_eq!(st, StatusCode::MULTI_STATUS);
        assert!(xml.contains("<d:href>/caldav/principal/</d:href>"));
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/principal/", &[("Depth", "0")], "<d:propfind xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><c:calendar-home-set/><d:foo/></d:prop></d:propfind>").await;
        assert!(xml.contains("/caldav/sites/") && xml.contains("404 Not Found"));
        let (_, _, xml) = call(&app, &user, "PROPFIND", "/caldav/sites/", &[("Depth", "1")], "").await;
        assert!(xml.contains(&format!("/caldav/sites/{site}/")) && !xml.contains(&format!("/caldav/sites/{other}/")) && xml.contains("<c:calendar />"));
        assert_eq!(call(&app, &user, "PROPFIND", &format!("/caldav/sites/{other}/"), &[], "").await.0, StatusCode::NOT_FOUND);

        // A client creates a series with one moved occurrence.
        let path = format!("/caldav/sites/{site}/abc-123.ics");
        let (st, h, _) = call(&app, &user, "PUT", &path, &[("If-None-Match", "*")], SERIES).await;
        assert_eq!(st, StatusCode::CREATED);
        let tag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
        let first = || app.store.site_event_series(site, 0, i64::MAX / 2).unwrap().next().unwrap().unwrap();
        let ev = first();
        assert_eq!((ev.title.as_str(), ev.recurrence.is_some(), ev.exceptions.len()), ("Standup", true, 1));
        assert_eq!(ev.exceptions[0].start, Some(1_796_821_200));
        // Again at the same address with If-None-Match fails.
        assert_eq!(call(&app, &user, "PUT", &path, &[("If-None-Match", "*")], SERIES).await.0, StatusCode::PRECONDITION_FAILED);

        // Listing and multiget give it back under the client's name and UID.
        let (_, _, xml) = call(&app, &anna, "PROPFIND", &format!("/caldav/sites/{site}/"), &[("Depth", "1")], "<d:propfind xmlns:d=\"DAV:\"><d:prop><d:getetag/><d:current-user-privilege-set/></d:prop></d:propfind>").await;
        assert!(xml.contains("abc-123.ics") && xml.contains(&escape(&tag)) && !xml.contains("<d:write />"));
        let multiget = format!("<c:calendar-multiget xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:getetag/><c:calendar-data/></d:prop><d:href>{path}</d:href><d:href>/caldav/sites/{site}/missing.ics</d:href></c:calendar-multiget>");
        let (_, _, xml) = call(&app, &anna, "REPORT", &format!("/caldav/sites/{site}/"), &[], &multiget).await;
        assert!(xml.contains("UID:client-uid-1") && xml.contains("RRULE:FREQ=WEEKLY") && xml.contains("RECURRENCE-ID") && !xml.contains("METHOD:"));
        assert!(xml.contains("missing.ics</d:href><d:status>HTTP/1.1 404"));

        // Viewers read but don't write.
        assert_eq!(call(&app, &anna, "PUT", &path, &[], SERIES).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(&app, &anna, "DELETE", &path, &[], "").await.0, StatusCode::FORBIDDEN);
        let (st, h, ics) = call(&app, &anna, "GET", &path, &[], "").await;
        assert_eq!((st, h.get(header::ETAG).unwrap().to_str().unwrap()), (StatusCode::OK, tag.as_str()));
        assert!(ics.contains("SUMMARY:Standup (später)"));

        // A change needs the current ETag; then the title follows.
        let changed = SERIES.replacen("SUMMARY:Standup\r\n", "SUMMARY:Daily\r\n", 1);
        assert_eq!(call(&app, &user, "PUT", &path, &[("If-Match", "\"old\"")], &changed).await.0, StatusCode::PRECONDITION_FAILED);
        assert_eq!(call(&app, &user, "PUT", &path, &[("If-Match", &tag)], &changed).await.0, StatusCode::NO_CONTENT);
        let ev = first();
        assert_eq!((ev.title.as_str(), ev.exceptions.len()), ("Daily", 1));
        // Dropping the moved occurrence from the object restores it.
        let plain = changed.split("BEGIN:VEVENT\r\nUID:client-uid-1\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID").next().unwrap().to_string() + "END:VCALENDAR\r\n";
        assert_eq!(call(&app, &user, "PUT", &path, &[], &plain).await.0, StatusCode::NO_CONTENT);
        assert!(first().exceptions.is_empty());

        // Events made in the web app show under their id and site UID.
        let web = app.store.save_site_event(site, &SiteEvent { id: 0, site_id: site, title: "Sommerfest".into(), location: String::new(), notes: String::new(), start: 1_800_000_000, end: 1_800_003_600, all_day: false, created_by: String::new(), updated: 0, updated_by: String::new(), recurrence: None, series_start: None, series_end: None, occurrence_start: None, exceptions: vec![], attendees: vec![], organizer: None }, "N").unwrap();
        let query = "<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:getetag/></d:prop><c:filter><c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\"><c:time-range start=\"20270101T000000Z\" end=\"20280101T000000Z\"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>";
        let (_, _, xml) = call(&app, &user, "REPORT", &format!("/caldav/sites/{site}/"), &[], query).await;
        assert!(xml.contains(&format!("{web}.ics")) && xml.contains("abc-123.ics"));
        let (_, _, ics) = call(&app, &user, "GET", &format!("/caldav/sites/{site}/{web}.ics"), &[], "").await;
        assert!(ics.contains(&format!("UID:site-{site}-{web}@")));
        // The collection's tag moves with its content.
        let ctag = |xml: &str| xml.split("<cs:getctag>").nth(1).unwrap().split('<').next().unwrap().to_string();
        let before = ctag(&call(&app, &user, "PROPFIND", &format!("/caldav/sites/{site}/"), &[("Depth", "0")], "").await.2);
        assert_eq!(call(&app, &user, "DELETE", &path, &[], "").await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, &user, "GET", &path, &[], "").await.0, StatusCode::NOT_FOUND);
        let after = ctag(&call(&app, &user, "PROPFIND", &format!("/caldav/sites/{site}/"), &[("Depth", "0")], "").await.2);
        assert_ne!(before, after);
        assert!(app.store.caldav_event_by_name(site, "abc-123.ics").unwrap().is_none());
    }
}
