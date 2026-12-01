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

use std::collections::HashMap;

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

const DAV: &str = "DAV:";
pub(crate) const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
const CS: &str = "http://calendarserver.org/ns/";
const APPLE: &str = "http://apple.com/ns/ical/";

/// Most events a calendar lists.
const MAX_EVENTS: usize = 5000;
/// Largest calendar object accepted.
const MAX_BODY: usize = 512 * 1024;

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
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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

pub(crate) fn multistatus(responses: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"{DAV}\" xmlns:c=\"{CALDAV}\" xmlns:card=\"urn:ietf:params:xml:ns:carddav\" xmlns:cs=\"{CS}\" xmlns:a=\"{APPLE}\">{responses}</d:multistatus>"
    );
    let mut r = (StatusCode::MULTI_STATUS, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml; charset=utf-8"));
    r
}

/// The properties a PROPFIND or REPORT asks for (local names); `None` for
/// all of them.
pub(crate) fn requested(body: &Bytes) -> Option<Vec<String>> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let doc = Node::parse(text).ok()?;
    let prop = doc.find("prop")?;
    Some(prop.children.iter().map(|c| c.name.clone()).collect())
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
    ring::digest::digest(&ring::digest::SHA256, data).as_ref()[..12].iter().map(|b| format!("{b:02x}")).collect()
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

fn objects(app: &Shared, site: i64) -> Vec<Object> {
    let host = app.hostname().to_string();
    let mut events = app.store.site_event_series(site, i64::MIN / 2, i64::MAX / 2).unwrap_or_default();
    events.truncate(MAX_EVENTS);
    events
        .into_iter()
        .map(|event| {
            let (name, uid) = match app.store.caldav_name(event.id).ok().flatten() {
                Some(n) => (n.name, n.uid),
                None => (format!("{}.ics", event.id), crate::sites::site_event_uid(site, event.id, &host)),
            };
            Object { name, uid, event }
        })
        .collect()
}

fn object(app: &Shared, site: i64, name: &str) -> Option<Object> {
    let id = match app.store.caldav_event_by_name(site, name).ok().flatten() {
        Some(id) => id,
        None => {
            let id: i64 = name.strip_suffix(".ics")?.parse().ok()?;
            // A renamed event is only found under its client name.
            if app.store.caldav_name(id).ok().flatten().is_some() {
                return None;
            }
            id
        }
    };
    let event = app.store.site_event(id).ok().flatten().filter(|e| e.site_id == site)?;
    let (name, uid) = match app.store.caldav_name(id).ok().flatten() {
        Some(n) => (n.name, n.uid),
        None => (format!("{id}.ics"), crate::sites::site_event_uid(site, id, app.hostname())),
    };
    Some(Object { name, uid, event })
}

fn ctag(objs: &[Object], site_name: &str) -> String {
    let all: String = objs.iter().map(|o| format!("{}{}", o.name, o.etag())).collect();
    format!("\"{}\"", digest_hex(format!("{site_name}\n{all}").as_bytes()))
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
    if user.kind != "user" {
        return status(StatusCode::FORBIDDEN);
    }
    let Some(loc) = locate(raw_path) else { return status(StatusCode::NOT_FOUND) };
    // The site and the caller's role in it.
    let site = |id: i64| -> Option<(crate::sites::Site, crate::cloud::Role)> {
        let role = app.store.site_role(id, user.id).ok().flatten()?;
        Some((app.store.site(id).ok().flatten()?, role))
    };
    match (method.as_str(), loc) {
        ("OPTIONS", _) => options(),
        (_, Loc::Mine(folder, name)) => {
            let Some(f) = user.mailbox.then(|| crate::dav_pim::own_folder(&app, &user, folder, crate::dav_pim::Kind::Calendar)).flatten() else { return status(StatusCode::NOT_FOUND) };
            crate::dav_pim::collection(&app, &method, &crate::dav_pim::Coll::own(f, crate::dav_pim::Kind::Calendar), name.as_deref(), headers, &body).await
        }
        (_, Loc::Tasks(folder, name)) => {
            // The plan tasks assigned to the person are brought up to date first.
            if app.store.plan_mirror_folder(user.id).ok().flatten() == Some(folder) {
                crate::calendar_mirror::mirror_soon(&app, &user).await;
            }
            let Some(f) = crate::dav_pim::own_folder(&app, &user, folder, crate::dav_pim::Kind::Tasks) else { return status(StatusCode::NOT_FOUND) };
            crate::dav_pim::collection(&app, &method, &crate::dav_pim::Coll::own(f, crate::dav_pim::Kind::Tasks), name.as_deref(), headers, &body).await
        }
        (_, Loc::Theirs(folder, name)) => {
            let Some(c) = user.mailbox.then(|| crate::dav_pim::shared_folder(&app, &user, folder)).flatten() else { return status(StatusCode::NOT_FOUND) };
            crate::dav_pim::collection(&app, &method, &c, name.as_deref(), headers, &body).await
        }
        ("PROPFIND", Loc::Root) => propfind_root(&app, &user, &body, "/caldav/"),
        ("PROPFIND", Loc::Principal) => propfind_root(&app, &user, &body, "/caldav/principal/"),
        ("PROPFIND", place @ (Loc::Inbox | Loc::Outbox)) => {
            let inbox = matches!(place, Loc::Inbox);
            let (href, kind) = if inbox { ("/caldav/inbox/", "schedule-inbox") } else { ("/caldav/outbox/", "schedule-outbox") };
            let found = vec![
                ("resourcetype", format!("<d:resourcetype><d:collection /><c:{kind} /></d:resourcetype>")),
                ("displayname", format!("<d:displayname>{}</d:displayname>", if inbox { "Inbox" } else { "Outbox" })),
                ("current-user-privilege-set", privileges(false)),
                ("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()),
            ];
            multistatus(&response(href, &found, &requested(&body)))
        }
        ("REPORT", Loc::Inbox) => multistatus(""),
        ("POST", Loc::Outbox) if user.mailbox => free_busy(&app, &user, &body),
        ("PROPFIND", Loc::Home) => propfind_home(&app, &user, headers, &body),
        ("PROPFIND", Loc::Calendar(id)) => match site(id) {
            Some((s, role)) => propfind_calendar(&app, &s, role.can_write(), headers, &body),
            None => status(StatusCode::NOT_FOUND),
        },
        ("PROPFIND", Loc::Object(id, name)) => match (site(id), object(&app, id, &name)) {
            (Some(_), Some(o)) => {
                let wanted = requested(&body);
                multistatus(&object_response(&app, id, &o, &wanted))
            }
            _ => status(StatusCode::NOT_FOUND),
        },
        ("REPORT", Loc::Calendar(id)) => match site(id) {
            Some(_) => report(&app, id, &body),
            None => status(StatusCode::NOT_FOUND),
        },
        ("GET" | "HEAD", Loc::Object(id, name)) => match (site(id), object(&app, id, &name)) {
            (Some(_), Some(o)) => {
                let text = if method == Method::HEAD { String::new() } else { o.ics(&app) };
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
        ("PUT", Loc::Object(id, name)) => match site(id) {
            Some((_, role)) if role.can_write() => put(&app, &user, id, &name, headers, &body).await,
            Some(_) => status(StatusCode::FORBIDDEN),
            None => status(StatusCode::NOT_FOUND),
        },
        ("DELETE", Loc::Object(id, name)) => match (site(id), object(&app, id, &name)) {
            (Some((_, role)), Some(_)) if !role.can_write() => status(StatusCode::FORBIDDEN),
            (Some(_), Some(o)) => {
                if let Some(m) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok())
                    && m.trim() != "*"
                    && m.trim() != o.etag()
                {
                    return status(StatusCode::PRECONDITION_FAILED);
                }
                let b = Bytes::from(json!({ "id": o.event.id }).to_string());
                match crate::webmail::site_api::delete_event(&app, &user, &b).await {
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
    }
}

/// A free/busy request posted to the outbox (RFC 6638): when each asked-for
/// person of this server is busy, as far as the caller may see.
fn free_busy(app: &Shared, user: &User, body: &Bytes) -> Response {
    let Ok(text) = std::str::from_utf8(body) else { return status(StatusCode::BAD_REQUEST) };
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
    let (Some(from), Some(to)) = (from, to) else { return status(StatusCode::BAD_REQUEST) };
    if to <= from || to - from > 62 * 86_400 || people.len() > 50 {
        return status(StatusCode::BAD_REQUEST);
    }
    let stamp = |t: i64| chrono_like(t);
    let mut out = String::new();
    for email in people {
        let owner = app.store.resolve_address(&email).ok().flatten().and_then(|(id, _)| app.store.user(id).ok().flatten()).filter(|u| u.enabled && u.mailbox);
        let (code, data) = match owner {
            None => ("3.7;Invalid calendar user", String::new()),
            Some(o) => {
                let busy = crate::calendar::busy_times(app, o.id, from, to).unwrap_or_default();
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
        let _ = user;
        out.push_str(&format!(
            "<c:response><c:recipient><d:href>mailto:{}</d:href></c:recipient><c:request-status>{code}</c:request-status>{}</c:response>",
            escape(&email),
            if data.is_empty() { String::new() } else { format!("<c:calendar-data>{}</c:calendar-data>", escape(&data)) }
        ));
    }
    let body = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<c:schedule-response xmlns:d=\"{DAV}\" xmlns:c=\"{CALDAV}\">{out}</c:schedule-response>");
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml; charset=utf-8"));
    r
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

fn calendar_props(app: &Shared, s: &crate::sites::Site, write: bool, objs: &[Object]) -> Vec<(&'static str, String)> {
    let color = ["#4A62D2FF", "#2E9E6BFF", "#D2694AFF", "#9B4AD2FF", "#D2A84AFF", "#4AA8D2FF"][(s.id as usize) % 6];
    let _ = app;
    vec![
        ("resourcetype", "<d:resourcetype><d:collection /><c:calendar /></d:resourcetype>".to_string()),
        ("displayname", format!("<d:displayname>{}</d:displayname>", escape(&s.name))),
        ("calendar-description", format!("<c:calendar-description>{}</c:calendar-description>", escape(&s.description))),
        ("getctag", format!("<cs:getctag>{}</cs:getctag>", escape(&ctag(objs, &s.name)))),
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
fn propfind_home(app: &Shared, user: &User, headers: &HeaderMap, body: &Bytes) -> Response {
    let wanted = requested(body);
    let home = vec![
        ("resourcetype", "<d:resourcetype><d:collection /></d:resourcetype>".to_string()),
        ("displayname", "<d:displayname>Calendars</d:displayname>".to_string()),
        ("current-user-principal", "<d:current-user-principal><d:href>/caldav/principal/</d:href></d:current-user-principal>".to_string()),
        ("owner", "<d:owner><d:href>/caldav/principal/</d:href></d:owner>".to_string()),
        ("current-user-privilege-set", privileges(false)),
    ];
    let mut out = response("/caldav/sites/", &home, &wanted);
    if depth(headers) > 0 && user.mailbox {
        let own = crate::dav_pim::own_folders(app, user, crate::dav_pim::Kind::Calendar).into_iter().map(|f| crate::dav_pim::Coll::own(f, crate::dav_pim::Kind::Calendar));
        for c in own.chain(crate::dav_pim::shared_folders(app, user)) {
            out.push_str(&response(&c.base, &crate::dav_pim::collection_props(app, &c), &wanted));
        }
    }
    // Task folders (accounts without a mailbox have tasks too).
    if depth(headers) > 0 {
        for f in crate::dav_pim::own_folders(app, user, crate::dav_pim::Kind::Tasks) {
            let c = crate::dav_pim::Coll::own(f, crate::dav_pim::Kind::Tasks);
            out.push_str(&response(&c.base, &crate::dav_pim::collection_props(app, &c), &wanted));
        }
    }
    if depth(headers) > 0 {
        for (s, role) in app.store.sites_for(user.id).unwrap_or_default() {
            let objs = objects(app, s.id);
            out.push_str(&response(&format!("/caldav/sites/{}/", s.id), &calendar_props(app, &s, role.can_write(), &objs), &wanted));
        }
    }
    multistatus(&out)
}

fn object_props(app: &Shared, o: &Object, with_data: bool) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("resourcetype", "<d:resourcetype />".to_string()),
        ("getetag", format!("<d:getetag>{}</d:getetag>", escape(&o.etag()))),
        ("getcontenttype", "<d:getcontenttype>text/calendar; charset=utf-8; component=vevent</d:getcontenttype>".to_string()),
    ];
    if with_data {
        v.push(("calendar-data", format!("<c:calendar-data>{}</c:calendar-data>", escape(&o.ics(app)))));
    }
    v
}

fn object_response(app: &Shared, site: i64, o: &Object, wanted: &Option<Vec<String>>) -> String {
    let data = wanted.as_ref().is_some_and(|w| w.iter().any(|n| n == "calendar-data"));
    response(&format!("/caldav/sites/{site}/{}", pct_encode(&o.name)), &object_props(app, o, data), wanted)
}

fn propfind_calendar(app: &Shared, s: &crate::sites::Site, write: bool, headers: &HeaderMap, body: &Bytes) -> Response {
    let wanted = requested(body);
    let objs = objects(app, s.id);
    let mut out = response(&format!("/caldav/sites/{}/", s.id), &calendar_props(app, s, write, &objs), &wanted);
    if depth(headers) > 0 {
        for o in &objs {
            out.push_str(&object_response(app, s.id, o, &wanted));
        }
    }
    multistatus(&out)
}

/// calendar-multiget (the events named) and calendar-query (events in a
/// time range, or all).
fn report(app: &Shared, site: i64, body: &Bytes) -> Response {
    let Ok(text) = std::str::from_utf8(body) else { return status(StatusCode::BAD_REQUEST) };
    let Ok(doc) = Node::parse(text) else { return status(StatusCode::BAD_REQUEST) };
    let Some(root) = doc.children.first() else { return status(StatusCode::BAD_REQUEST) };
    let wanted = requested(body).or_else(|| Some(vec!["getetag".into(), "calendar-data".into()]));
    let mut out = String::new();
    match root.name.as_str() {
        "calendar-multiget" => {
            let prefix = format!("/caldav/sites/{site}/");
            for href in root.children_named("href") {
                let h = href.text.trim();
                let path = h.find("/caldav/").map_or(h, |i| &h[i..]);
                let name = path.strip_prefix(&prefix).map(pct_decode);
                match name.as_deref().and_then(|n| object(app, site, n)) {
                    Some(o) => out.push_str(&object_response(app, site, &o, &wanted)),
                    None => out.push_str(&format!("<d:response><d:href>{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>", escape(h))),
                }
            }
        }
        "calendar-query" => {
            let range = root.find("time-range").map(|t| {
                let at = |k: &str| t.attr(k).and_then(parse_utc);
                (at("start"), at("end"))
            });
            for o in objects(app, site) {
                if let Some((from, to)) = range {
                    let e = &o.event;
                    // Series are always listed; their occurrences may fall in range.
                    let inside = e.recurrence.is_some() || (from.is_none_or(|f| e.end > f) && to.is_none_or(|t| e.start < t));
                    if !inside {
                        continue;
                    }
                }
                out.push_str(&object_response(app, site, &o, &wanted));
            }
        }
        _ => return status(StatusCode::FORBIDDEN),
    }
    multistatus(&out)
}

/// `20261129T120000Z` as Unix seconds.
pub(crate) fn parse_utc(s: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(s.trim().trim_end_matches('Z'), "%Y%m%dT%H%M%S").ok().map(|d| d.and_utc().timestamp())
}

/// PUT: a new event at the client's address, or a change to one.
async fn put(app: &Shared, user: &User, site: i64, name: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    if body.len() > MAX_BODY {
        return status(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let Ok(text) = std::str::from_utf8(body) else { return status(StatusCode::BAD_REQUEST) };
    let cal = crate::ical::parse(text);
    let Some(ev) = cal.events.into_iter().next() else { return status(StatusCode::BAD_REQUEST) };
    let existing = object(app, site, name).or_else(|| {
        // Some clients put a known event at another address: match its UID.
        let id = app.store.caldav_event_by_uid(site, &ev.uid).ok().flatten().or_else(|| crate::sites::parse_site_event_uid(&ev.uid).filter(|(s, _)| *s == site).map(|(_, id)| id))?;
        let event = app.store.site_event(id).ok().flatten().filter(|e| e.site_id == site)?;
        Some(Object { name: name.to_string(), uid: ev.uid.clone(), event })
    });
    let if_none = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    match &existing {
        Some(_) if if_none == Some("*") => return status(StatusCode::PRECONDITION_FAILED),
        Some(o) if if_match.is_some_and(|m| m != "*" && m != o.etag()) => return status(StatusCode::PRECONDITION_FAILED),
        None if if_match.is_some() => return status(StatusCode::PRECONDITION_FAILED),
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
            return status(if code == StatusCode::BAD_REQUEST { StatusCode::FORBIDDEN } else { code });
        }
    };
    // Single changes of a series.
    if ev.recurrence.is_some() && sync_exceptions(app, id, &ev.exceptions) {
        let _ = crate::webmail::site_api::resend_site_invites(app, user, id).await;
    }
    // Keep the client's address and UID unless they are the default ones.
    let host = app.hostname().to_string();
    if name != format!("{id}.ics") || ev.uid != crate::sites::site_event_uid(site, id, &host) {
        let _ = app.store.set_caldav_name(id, site, name, &ev.uid);
    }
    let mut r = status(if before.is_some() { StatusCode::NO_CONTENT } else { StatusCode::CREATED });
    if let Some(o) = object(app, site, name)
        && let Ok(v) = HeaderValue::from_str(&o.etag())
    {
        r.headers_mut().insert(header::ETAG, v);
    }
    r
}

/// Bring a series' single changes in line with what the client sent;
/// true when something changed.
pub(crate) fn sync_exceptions(app: &Shared, id: i64, wanted: &[crate::model::Exception]) -> bool {
    let Some(e) = app.store.site_event(id).ok().flatten() else { return false };
    let key = |x: &crate::model::Exception| (x.deleted, x.subject.clone(), x.location.clone(), x.body.clone(), x.start, x.end);
    let have: HashMap<i64, _> = e.exceptions.iter().map(|x| (x.original_start, key(x))).collect();
    let mut changed = false;
    for x in wanted.iter().take(500) {
        if have.get(&x.original_start) == Some(&key(x)) {
            continue;
        }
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
        if app.store.set_site_occurrence(id, x.original_start, Some(change)).is_ok() {
            changed = true;
        }
    }
    for orig in have.keys().filter(|o| !wanted.iter().any(|x| x.original_start == **o)) {
        if app.store.set_site_occurrence(id, *orig, None).is_ok() {
            changed = true;
        }
    }
    changed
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
        let ev = &app.store.site_event_series(site, 0, i64::MAX / 2).unwrap()[0];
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
        let ev = &app.store.site_event_series(site, 0, i64::MAX / 2).unwrap()[0];
        assert_eq!((ev.title.as_str(), ev.exceptions.len()), ("Daily", 1));
        // Dropping the moved occurrence from the object restores it.
        let plain = changed.split("BEGIN:VEVENT\r\nUID:client-uid-1\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID").next().unwrap().to_string() + "END:VCALENDAR\r\n";
        assert_eq!(call(&app, &user, "PUT", &path, &[], &plain).await.0, StatusCode::NO_CONTENT);
        assert!(app.store.site_event_series(site, 0, i64::MAX / 2).unwrap()[0].exceptions.is_empty());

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
