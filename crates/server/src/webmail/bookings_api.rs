//! Booking pages (see [`crate::bookings`]).
//!
//! Signed in: `GET /bookings` (own pages with upcoming bookings), `POST
//! /bookings` (`{ id?, title, spec }`), `POST /bookings/delete` (`{ id }`),
//! `POST /bookings/cancel` (`{ id }`, a booking).
//! Through the link, signed in or not: `GET /book/<token>?from=&service=&staff=`
//! (page, its services and people, free times) and `POST /book/<token>`
//! (`{ start, service?, staff?, name, email, note? }`);
//! `GET /book/c/<cancel>` and `POST /book/c/<cancel>` to see and cancel a
//! booking.

use axum::body::Bytes;
use axum::http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::bookings::{Booking, Page, candidate_starts, free_starts, valid_email};
use crate::model::{Attendee, AttendeeKind, BusyStatus, Event, ItemKind, Person, Response};
use crate::store::{User, now};

const WRITER: &str = "bookings";
/// Free times are sent for this many days at once.
const WINDOW_DAYS: i64 = 14;
/// Open bookings one address may hold on one page.
const PER_PERSON: usize = 3;

/// Booking and cancelling go one at a time, so two people can't take the
/// same time.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn tz_of(app: &Shared, owner: i64) -> chrono_tz::Tz {
    app.store
        .settings(owner)
        .ok()
        .and_then(|s| s.time_zone)
        .and_then(|t| t.parse().ok())
        .or_else(|| app.cfg.time_zone.parse().ok())
        .unwrap_or(chrono_tz::UTC)
}

fn page_json(app: &Shared, p: &Page, upcoming: &[Booking]) -> Value {
    let bookings: Vec<Value> = upcoming
        .iter()
        .map(|b| {
            let mut v = serde_json::to_value(b).unwrap_or(Value::Null);
            if b.owner_id != p.owner_id {
                v["staff"] = Value::from(owner_name(app, b.owner_id).0);
            }
            if let Ok(Some(sv)) = app.store.booking_service(b.id) {
                v["service"] = Value::from(sv);
            }
            v
        })
        .collect();
    json!({
        "id": p.id, "title": p.title, "spec": p.spec, "token": p.token, "created": p.created,
        "url": format!("https://{}/book/{}", app.hostname(), p.token),
        "bookings": bookings,
    })
}

/// The people who take bookings of a page (for a service): its staff with
/// a mailbox here, or the owner alone.
fn staff_of(app: &Shared, page: &Page, service: Option<&Value>) -> Vec<User> {
    let listed: Vec<&str> = page.spec.get("staff").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if listed.is_empty() {
        return app.store.user(page.owner_id).ok().flatten().filter(|u| u.enabled).into_iter().collect();
    }
    let only: Vec<&str> = service.and_then(|s| s.get("staff")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    listed
        .into_iter()
        .filter(|e| only.is_empty() || only.contains(e))
        .filter_map(|e| app.store.user_by_email(e).ok().flatten())
        .filter(|u| u.enabled && app.store.folder_by_role(u.id, "calendar").ok().flatten().is_some())
        .collect()
}

fn own(app: &Shared, user: &User, id: i64) -> Result<Page, (StatusCode, String)> {
    app.store.booking_page(id).map_err(internal)?.filter(|p| p.owner_id == user.id).ok_or_else(not_found)
}

pub fn list(app: &Shared, user: &User) -> ApiResult {
    let at = now();
    let mut out = Vec::new();
    for p in app.store.booking_pages_of(user.id).map_err(internal)? {
        let upcoming = app.store.bookings_of(p.id, at).map_err(internal)?;
        out.push(page_json(app, &p, &upcoming));
    }
    Ok(json!({ "pages": out, "timeZone": tz_of(app, user.id).name() }))
}

pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: Option<i64>,
        title: String,
        spec: Value,
    }
    let b: B = parse(body)?;
    if app.store.folder_by_role(user.id, "calendar").map_err(internal)?.is_none() && app.store.folder_by_role(user.id, "inbox").map_err(internal)?.is_none() {
        return Err(bad("Booking pages need a mailbox."));
    }
    // Everyone in the team needs a calendar here.
    for e in b.spec.get("staff").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str) {
        let e = e.trim();
        if e.is_empty() {
            continue;
        }
        let ok = app.store.user_by_email(e).map_err(internal)?.filter(|u| u.enabled).is_some_and(|u| app.store.folder_by_role(u.id, "calendar").ok().flatten().is_some());
        if !ok {
            return Err(bad(format!("{e} has no calendar on this server.")));
        }
    }
    let p = match b.id {
        Some(id) => {
            own(app, user, id)?;
            app.store.update_booking_page(id, &b.title, &b.spec).map_err(|e| bad(e.to_string()))?;
            app.store.booking_page(id).map_err(internal)?.ok_or_else(not_found)?
        }
        None => app.store.add_booking_page(user.id, &b.title, &b.spec).map_err(|e| bad(e.to_string()))?,
    };
    let upcoming = app.store.bookings_of(p.id, now()).map_err(internal)?;
    Ok(page_json(app, &p, &upcoming))
}

pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    own(app, user, b.id)?;
    app.store.delete_booking_page(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// The owner cancels a booking: the meeting goes and the person who booked
/// gets the cancellation.
pub async fn cancel(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let bk = app.store.booking(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let page_owner = app.store.booking_page(bk.page_id).map_err(internal)?.map(|p| p.owner_id);
    if bk.owner_id != user.id && page_owner != Some(user.id) {
        return Err(not_found());
    }
    let staff = app.store.user(bk.owner_id).map_err(internal)?.ok_or_else(not_found)?;
    let _guard = LOCK.lock().await;
    drop_booking(app, &staff, &bk).await?;
    Ok(json!({ "ok": true }))
}

/// Removes the meeting (sending the cancellation) and the booking.
async fn drop_booking(app: &Shared, owner: &User, bk: &Booking) -> Result<(), (StatusCode, String)> {
    if let Some(item) = app.store.item(bk.item_id).map_err(internal)?.filter(|i| i.user_id == owner.id && i.kind == ItemKind::Event) {
        if let Some(mut ev) = item.data.as_deref().and_then(|d| serde_json::from_str::<Event>(d).ok()) {
            ev.sequence += 1;
            if let Err(e) = crate::calendar::send_invitations(app, owner, &ev, "CANCEL", None, None).await {
                tracing::warn!("booking cancellation failed: {e:#}");
            }
        }
        app.store.delete_item(item.id, WRITER).map_err(internal)?;
    }
    app.store.delete_booking(bk.id).map_err(internal)?;
    Ok(())
}

/// Free starts in `[from, to)` of one person of a page (hours in the page
/// owner's time zone, busy times from that person's calendars).
fn free_of(app: &Shared, page: &Page, spec: &Value, staff: i64, from: i64, to: i64) -> Result<Vec<i64>, (StatusCode, String)> {
    let tz = tz_of(app, page.owner_id);
    let buffer = spec.get("buffer").and_then(Value::as_i64).unwrap_or(0) * 60;
    let duration = spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
    let candidates = candidate_starts(spec, tz, from, to);
    let busy: Vec<(i64, i64)> = crate::calendar::busy_times(app, staff, from - buffer - 86_400, to + duration + buffer + 86_400).map_err(internal)?.iter().map(|b| (b.start, b.end)).collect();
    let booked = bookings_on(app, page, staff, from)?;
    let day = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&tz).date_naive());
    let booked_on = |s: i64| booked.iter().filter(|b| day(b.start) == day(s)).count() as i64;
    Ok(free_starts(spec, &candidates, &busy, &booked_on, now()))
}

/// A person's bookings through a page from a day before `from` on.
fn bookings_on(app: &Shared, page: &Page, staff: i64, from: i64) -> Result<Vec<Booking>, (StatusCode, String)> {
    Ok(app.store.bookings_of(page.id, from - 86_400).map_err(internal)?.into_iter().filter(|b| b.owner_id == staff).collect())
}

/// Free starts of a page in `[from, to)` for a service: when anyone of
/// `staff` is free.
fn free(app: &Shared, page: &Page, service: Option<&Value>, staff: &[User], from: i64, to: i64) -> Result<Vec<i64>, (StatusCode, String)> {
    let spec = crate::bookings::for_service(&page.spec, service);
    let mut out = Vec::new();
    for u in staff {
        out.extend(free_of(app, page, &spec, u.id, from, to)?);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn enabled(p: &Page) -> bool {
    p.spec.get("enabled").and_then(Value::as_bool) != Some(false)
}

fn owner_name(app: &Shared, id: i64) -> (String, String) {
    app.store.user(id).ok().flatten().map(|u| (u.name, u.email)).unwrap_or_default()
}

/// The page behind a link: what it offers and the free times.
pub async fn handle_public(app: &Shared, user: Option<User>, method: &Method, rest: &str, query: &str, body: &Bytes) -> ApiResult {
    if let Some(cancel) = rest.strip_prefix("c/") {
        return handle_cancel_link(app, method, cancel).await;
    }
    let page = app.store.booking_page_by_token(rest).map_err(internal)?.ok_or_else(not_found)?;
    let spec = &page.spec;
    let duration = spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
    match *method {
        Method::GET => {
            let at = now();
            let from = super::mail_api::query_param(query, "from").and_then(|v| v.parse::<i64>().ok()).unwrap_or(at).max(at);
            let horizon_end = at + spec.get("horizon").and_then(Value::as_i64).unwrap_or(30) * 86_400;
            let to = (from + WINDOW_DAYS * 86_400).min(horizon_end + 86_400);
            let (sv, people) = chosen(app, &page, super::mail_api::query_param(query, "service"), super::mail_api::query_param(query, "staff").and_then(|v| v.parse().ok()));
            let slots = if enabled(&page) && from < to { free(app, &page, sv, &people, from, to)? } else { Vec::new() };
            let (name, _) = owner_name(app, page.owner_id);
            let me = user.map(|u| json!({ "name": u.name, "email": u.email }));
            let services: Vec<Value> = spec.get("services").and_then(Value::as_array).map(|a| a.iter().map(|s| json!({ "id": s["id"], "name": s["name"], "duration": s["duration"], "description": s["description"] })).collect()).unwrap_or_default();
            // Whom one can pick, for the chosen service.
            let team: Vec<Value> = if spec.get("pickStaff").and_then(Value::as_bool) == Some(true) { staff_of(app, &page, sv).iter().map(|u| json!({ "id": u.id, "name": if u.name.is_empty() { &u.email } else { &u.name } })).collect() } else { Vec::new() };
            let duration = sv.and_then(|s| s.get("duration")).and_then(Value::as_i64).map_or(duration, |d| d * 60);
            Ok(json!({
                "title": page.title, "owner": name, "enabled": enabled(&page),
                "services": services, "service": sv.map(|s| s["id"].clone()), "staff": team,
                "description": spec.get("description"), "duration": duration / 60,
                "location": spec.get("location"), "meet": spec.get("meet"),
                "timeZone": tz_of(app, page.owner_id).name(),
                "from": from, "to": to, "horizonEnd": horizon_end, "more": to < horizon_end,
                "slots": slots, "me": me,
            }))
        }
        Method::POST => {
            #[derive(Deserialize)]
            struct B {
                start: i64,
                name: String,
                email: String,
                #[serde(default)]
                note: String,
                #[serde(default)]
                service: Option<String>,
                #[serde(default)]
                staff: Option<i64>,
            }
            let b: B = parse(body)?;
            let (name, email) = (b.name.trim().to_string(), b.email.trim().to_ascii_lowercase());
            if name.is_empty() {
                return Err(bad("Please enter your name."));
            }
            if !valid_email(&email) {
                return Err(bad("Please enter a valid email address."));
            }
            if !enabled(&page) {
                return Err(bad("This page takes no bookings at the moment."));
            }
            let owner = app.store.user(page.owner_id).map_err(internal)?.ok_or_else(not_found)?;
            if email.eq_ignore_ascii_case(&owner.email) {
                return Err(bad("This is the address of the person you're booking with."));
            }
            let _guard = LOCK.lock().await;
            let at = now();
            let mine = app.store.bookings_of(page.id, at).map_err(internal)?.into_iter().filter(|x| x.email.eq_ignore_ascii_case(&email)).count();
            if mine >= PER_PERSON {
                return Err(bad("You have booked several times already. Please cancel one first."));
            }
            let (sv, people) = chosen(app, &page, b.service.as_deref(), b.staff);
            let spec_sv = crate::bookings::for_service(&page.spec, sv);
            let duration = spec_sv.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
            // Of those free then, whoever has the fewest bookings that day.
            let tz = tz_of(app, page.owner_id);
            let day = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&tz).date_naive());
            let mut pick: Option<(usize, User)> = None;
            for u in people {
                if !free_of(app, &page, &spec_sv, u.id, b.start, b.start + 1)?.contains(&b.start) {
                    continue;
                }
                let n = bookings_on(app, &page, u.id, b.start)?.iter().filter(|x| day(x.start) == day(b.start)).count();
                if pick.as_ref().is_none_or(|(m, _)| n < *m) {
                    pick = Some((n, u));
                }
            }
            let Some((_, staff)) = pick else {
                return Err((StatusCode::CONFLICT, "This time isn't free any more. Please pick another one.".into()));
            };
            if email.eq_ignore_ascii_case(&staff.email) {
                return Err(bad("This is the address of the person you're booking with."));
            }
            book(app, &staff, &page, sv, b.start, b.start + duration, &name, &email, &b.note).await
        }
        _ => Err(not_found()),
    }
}

/// The service asked for (the first when none is) and who may take it
/// (one chosen person when the page lets people pick).
fn chosen<'a>(app: &Shared, page: &'a Page, service: Option<&str>, staff: Option<i64>) -> (Option<&'a Value>, Vec<User>) {
    let sv = service.and_then(|id| crate::bookings::service(&page.spec, id)).or_else(|| page.spec.get("services").and_then(Value::as_array).and_then(|a| a.first()));
    let mut people = staff_of(app, page, sv);
    if page.spec.get("pickStaff").and_then(Value::as_bool) == Some(true)
        && let Some(id) = staff.filter(|id| *id > 0)
    {
        people.retain(|u| u.id == id);
    }
    (sv, people)
}

#[allow(clippy::too_many_arguments)]
async fn book(app: &Shared, owner: &User, page: &Page, service: Option<&Value>, start: i64, end: i64, name: &str, email: &str, note: &str) -> ApiResult {
    let what = service.and_then(|s| s["name"].as_str()).unwrap_or(&page.title).to_string();
    let spec = &page.spec;
    let host = app.hostname();
    let uid = format!("booking-{}@{host}", hex::encode(crate::bookings::random_bytes()));
    let mut location = spec.get("location").and_then(Value::as_str).unwrap_or("").to_string();
    let mut meet = None;
    if spec.get("meet").and_then(Value::as_bool) == Some(true) {
        let room = app.store.create_meeting_room(owner.id, &format!("{what} – {name}")).map_err(|e| bad(e.to_string()))?;
        let url = format!("https://{host}/meet/join/{}", room.token);
        if location.is_empty() {
            location = url.clone();
        }
        meet = Some(url);
    }
    let folder = crate::calendar::default_calendar(app, owner.id).map_err(internal)?;
    // The booking first, so the cancel link can go into the invitation.
    let bk = app.store.add_team_booking(page, owner.id, service.and_then(|s| s["name"].as_str()), 0, &uid, name, email, note, start, end).map_err(|e| bad(e.to_string()))?;
    let cancel_url = format!("https://{host}/book/c/{}", bk.cancel_token);
    let mut body = String::new();
    if !note.trim().is_empty() {
        body.push_str(note.trim());
        body.push_str("\n\n");
    }
    if let Some(m) = &meet {
        body.push_str(&format!("Ondura Meet: {m}\n\n"));
    }
    body.push_str(&format!("Booked through \"{}\". To cancel: {cancel_url}", page.title));
    let ev = Event {
        uid: uid.clone(),
        subject: format!("{what}: {name}"),
        location,
        body,
        start,
        end,
        tz: tz_of(app, owner.id).name().to_string(),
        busy: BusyStatus::Busy,
        organizer: Some(Person::new(owner.name.clone(), owner.email.clone())),
        attendees: vec![Attendee { person: Person::new(name, email), kind: AttendeeKind::Required, status: Response::Accepted }],
        response: Response::Organizer,
        dtstamp: now(),
        online_meeting_url: meet,
        ..Default::default()
    };
    let data = serde_json::to_string(&ev).map_err(|e| internal(e.into()))?;
    let item = match app.store.insert_pim(owner.id, folder.id, ItemKind::Event, &data, Some(&uid), WRITER) {
        Ok(id) => id,
        Err(e) => {
            let _ = app.store.delete_booking(bk.id);
            return Err(internal(e));
        }
    };
    app.store.set_booking_item(bk.id, item).map_err(internal)?;
    if let Err(e) = crate::calendar::send_invitations(app, owner, &ev, "REQUEST", None, None).await {
        tracing::warn!("booking invitation failed: {e:#}");
    }
    let _ = app.store.add_activity(owner.id, (0, name), "booking", &what, &crate::bookings::when_text(start, tz_of(app, owner.id)), "/bookings");
    if page.owner_id != owner.id {
        let _ = app.store.add_activity(page.owner_id, (0, name), "booking", &format!("{what} ({})", if owner.name.is_empty() { &owner.email } else { &owner.name }), &crate::bookings::when_text(start, tz_of(app, page.owner_id)), "/bookings");
    }
    Ok(json!({ "ok": true, "start": start, "end": end, "cancel": format!("/book/c/{}", bk.cancel_token), "timeZone": tz_of(app, owner.id).name() }))
}

async fn handle_cancel_link(app: &Shared, method: &Method, token: &str) -> ApiResult {
    let bk = app.store.booking_by_cancel(token).map_err(internal)?.ok_or_else(not_found)?;
    let page = app.store.booking_page(bk.page_id).map_err(internal)?.ok_or_else(not_found)?;
    let owner = app.store.user(bk.owner_id).map_err(internal)?.ok_or_else(not_found)?;
    match *method {
        Method::GET => Ok(json!({
            "title": page.title, "owner": owner.name, "name": bk.name, "start": bk.start, "end": bk.end,
            "timeZone": tz_of(app, owner.id).name(), "past": bk.end <= now(), "page": format!("/book/{}", page.token),
        })),
        Method::POST => {
            if bk.end <= now() {
                return Err(bad("This appointment is over."));
            }
            let _guard = LOCK.lock().await;
            drop_booking(app, &owner, &bk).await?;
            let _ = app.store.add_activity(owner.id, (0, &bk.name), "booking_cancel", &page.title, &crate::bookings::when_text(bk.start, tz_of(app, owner.id)), "/bookings");
            if page.owner_id != owner.id {
                let _ = app.store.add_activity(page.owner_id, (0, &bk.name), "booking_cancel", &page.title, &crate::bookings::when_text(bk.start, tz_of(app, page.owner_id)), "/bookings");
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(not_found()),
    }
}
