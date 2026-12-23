//! Booking pages (see [`crate::bookings`]).
//!
//! Signed in: `GET /bookings` (own pages with upcoming bookings, and the
//! pages of colleagues one is asked to take bookings for), `POST /bookings`
//! (`{ id?, title, spec }`), `POST /bookings/delete` (`{ id }`), `POST
//! /bookings/cancel` (`{ id }`, a booking), `POST /bookings/team` (`{ id,
//! join }`, the answer to a colleague's page).
//! Through the link, signed in or not: `GET /book/<token>?from=&service=&staff=`
//! (page, its services and people, free times) and `POST /book/<token>`
//! (`{ start, service?, staff?, name, email, note? }`);
//! `GET /book/c/<cancel>` and `POST /book/c/<cancel>` to see and cancel a
//! booking.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::activity::display_name;
use crate::bookings::{Booking, Consent, MAX_NOTE, OpenBooking, Page, booker, candidate_starts, clip, free_starts, team, valid_email};
use crate::model::{Attendee, AttendeeKind, BusyStatus, Event, ItemKind, Person, Response};
use crate::store::{User, now};

const WRITER: &str = "bookings";
/// Free times are sent for this many days at once.
const WINDOW_DAYS: i64 = 14;
/// Open bookings one address may hold on one page.
const PER_PERSON: i64 = 3;

type Told<T> = Result<T, (StatusCode, String)>;

/// Booking and cancelling go one at a time, so two people can't take the
/// same time.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The time zone the hours of somebody's pages are in.
fn tz_of(app: &Shared, owner: i64) -> anyhow::Result<chrono_tz::Tz> {
    let own = app.store.settings(owner)?.time_zone.and_then(|t| t.parse().ok());
    Ok(own.or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC))
}

/// The link people book through.
fn link_of(app: &Shared, p: &Page) -> String {
    format!("https://{}/book/{}", app.hostname(), p.token)
}

fn page_json(app: &Shared, p: &Page, bookings: &[OpenBooking]) -> anyhow::Result<Value> {
    let consents = app.store.booking_consents(p.id)?;
    let mut people = Vec::new();
    for e in team(&p.spec) {
        let who = colleague(app, e)?;
        let state = who.as_ref().map_or("gone", |u| consent_of(app, p, u, &consents).as_str());
        people.push(json!({ "email": e, "name": who.map(|u| u.name), "state": state }));
    }
    Ok(json!({
        "id": p.id, "title": p.title, "spec": p.spec, "token": p.token, "created": p.created,
        "url": link_of(app, p), "team": people,
        "bookings": bookings,
    }))
}

/// The account behind an address, when it can take bookings.
fn colleague(app: &Shared, email: &str) -> anyhow::Result<Option<User>> {
    Ok(match app.store.user_by_email(email)?.filter(|u| u.enabled) {
        Some(u) if app.store.folder_by_role(u.id, "calendar")?.is_some() => Some(u),
        _ => None,
    })
}

/// Whether an account may act for another one all the way: its own, or a
/// mailbox it works in and sends for (say `info@`).
fn acts_for(app: &Shared, owner: i64, u: &User) -> bool {
    app.store.can_access(owner, u.id) && app.store.can_send_as(owner, u.id)
}

/// Whether somebody takes bookings of a page: its owner and whom the owner
/// acts for do, everyone else is asked.
fn consent_of(app: &Shared, page: &Page, u: &User, answers: &[(i64, Consent)]) -> Consent {
    if acts_for(app, page.owner_id, u) {
        return Consent::Yes;
    }
    answers.iter().find(|(id, _)| *id == u.id).map_or(Consent::Asked, |(_, c)| *c)
}

/// The people who take bookings of a page (for a service): those of its
/// staff with a mailbox here who agreed to it, or the owner alone.
fn staff_of(app: &Shared, page: &Page, service: Option<&Value>) -> anyhow::Result<Vec<User>> {
    let listed = team(&page.spec);
    if listed.is_empty() {
        return Ok(app.store.user(page.owner_id)?.filter(|u| u.enabled).into_iter().collect());
    }
    let only: Vec<&str> = service.and_then(|s| s.get("staff")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let answers = app.store.booking_consents(page.id)?;
    let mut people = Vec::new();
    for e in listed.into_iter().filter(|e| only.is_empty() || only.contains(e)) {
        people.extend(colleague(app, e)?.filter(|u| consent_of(app, page, u, &answers) == Consent::Yes));
    }
    Ok(people)
}

/// Asks the people newly named in a page's team, by a notice that leads to
/// the page's place under Bookings.
fn ask_team(app: &Shared, owner: &User, page: &Page) -> anyhow::Result<()> {
    let mut people: Vec<User> = Vec::new();
    for e in team(&page.spec) {
        people.extend(app.store.user_by_email(e)?.filter(|u| u.id != page.owner_id));
    }
    app.store.keep_booking_staff(page.id, &people.iter().map(|u| u.id).collect::<Vec<_>>())?;
    for u in people {
        if app.store.ask_booking_staff(page.id, u.id)? && consent_of(app, page, &u, &[]) != Consent::Yes {
            app.store.add_activity(u.id, (owner.id, &display_name(owner)), "booking_ask", &page.title, "", "/bookings")?;
        }
    }
    Ok(())
}

fn own(app: &Shared, user: &User, id: i64) -> Result<Page, (StatusCode, String)> {
    app.store.booking_page(id).map_err(internal)?.filter(|p| p.owner_id == user.id).ok_or_else(not_found)
}

pub fn list(app: &Shared, user: &User) -> ApiResult {
    let at = now();
    let _room = crate::http::room_for_list(app.store.open_bookings_size(user.id, at).map_err(internal)?).map_err(internal)?;
    let mut out = Vec::new();
    for p in app.store.booking_pages_of(user.id).map_err(internal)? {
        out.push(page_json(app, &p, &app.store.open_bookings(&p, at, None).map_err(internal)?).map_err(internal)?);
    }
    // Colleagues' pages that name this account, with its own bookings there.
    let mut teams = Vec::new();
    for (p, consent) in app.store.booking_teams_of(user.id).map_err(internal)? {
        if !names(&p, user) {
            continue;
        }
        let (owner, owner_email) = owner_name(app, p.owner_id)?;
        let mine = app.store.open_bookings(&p, at, Some(user.id)).map_err(internal)?;
        teams.push(json!({ "id": p.id, "title": p.title, "owner": owner, "ownerEmail": owner_email, "state": consent.as_str(), "url": link_of(app, &p), "bookings": mine }));
    }
    Ok(json!({ "pages": out, "teams": teams, "timeZone": tz_of(app, user.id).map_err(internal)?.name() }))
}

/// Whether a page of somebody else names this account in its team.
fn names(page: &Page, user: &User) -> bool {
    page.owner_id != user.id && team(&page.spec).iter().any(|e| e.eq_ignore_ascii_case(&user.email))
}

/// An answer to a colleague who named this account in the team of a page:
/// taking its bookings, or not (any more). Bookings made before stay.
pub fn answer(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        join: bool,
    }
    let b: B = parse(body)?;
    let page = app.store.booking_page(b.id).map_err(internal)?.filter(|p| names(p, user)).ok_or_else(not_found)?;
    let new = app.store.answer_booking_staff(page.id, user.id, b.join).map_err(internal)?.ok_or_else(not_found)?;
    if new {
        let kind = if b.join { "booking_yes" } else { "booking_no" };
        app.store.add_activity(page.owner_id, (user.id, &display_name(user)), kind, &page.title, "", "/bookings").map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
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
    // Everyone in the team needs a calendar here, and somebody who can agree:
    // nobody signs in to a shared mailbox or a room.
    let answers = b.id.map_or(Ok(Vec::new()), |id| app.store.booking_consents(id)).map_err(internal)?;
    for e in team(&b.spec).into_iter().map(str::trim).filter(|e| !e.is_empty()).take(50) {
        let Some(u) = colleague(app, e).map_err(internal)? else {
            return Err(bad(format!("{e} has no calendar on this server.")));
        };
        if u.kind != "user" && !acts_for(app, user.id, &u) && !answers.contains(&(u.id, Consent::Yes)) {
            return Err(bad(format!("{e} is a shared mailbox or a room. It can take bookings when you have full access to it and may send as it.")));
        }
    }
    let p = match b.id {
        Some(id) => {
            own(app, user, id)?;
            app.store.update_booking_page(id, &b.title, &b.spec).map_err(internal)?;
            app.store.booking_page(id).map_err(internal)?.ok_or_else(not_found)?
        }
        None => app.store.add_booking_page(user.id, &b.title, &b.spec).map_err(internal)?,
    };
    ask_team(app, user, &p).map_err(internal)?;
    let upcoming = app.store.open_bookings(&p, now(), None).map_err(internal)?;
    page_json(app, &p, &upcoming).map_err(internal)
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

/// Removes the meeting (sending the cancellation) and the booking. What the
/// guest wrote isn't in that mail either, and the link to the call that was
/// made for it goes too.
async fn drop_booking(app: &Shared, owner: &User, bk: &Booking) -> Result<(), (StatusCode, String)> {
    if let Some(item) = app.store.item(bk.item_id).map_err(internal)?.filter(|i| i.user_id == owner.id && i.kind == ItemKind::Event) {
        if let Some(mut ev) = item.data.as_deref().and_then(|d| serde_json::from_str::<Event>(d).ok()) {
            ev.sequence += 1;
            ev.body.clear();
            if let Some(room) = ev.online_meeting_url.as_deref().and_then(|u| u.rsplit('/').next())
                && let Some(room) = app.store.meeting_room(room).map_err(internal)?.filter(|r| r.owner_id == owner.id && (r.created - bk.created).abs() <= 60)
            {
                app.store.delete_meeting_room(room.id).map_err(internal)?;
            }
            if let Err(e) = crate::calendar::send_invitations(app, owner, &ev, "CANCEL", None, None).await {
                tracing::warn!("booking cancellation failed: {e:#}");
            }
        }
        app.store.delete_item(item.id, WRITER).map_err(internal)?;
    }
    app.store.delete_booking(bk.id).map_err(internal)?;
    Ok(())
}

/// A question about the free times of a page: what is looked up once for
/// everybody who takes its bookings.
struct Question {
    /// The page's spec for the service asked for.
    spec: Value,
    /// The page owner's time zone, which its hours are in.
    tz: chrono_tz::Tz,
    from: i64,
    to: i64,
    /// Who takes the bookings there are, and when they start.
    booked: Vec<(i64, i64)>,
}

impl Question {
    fn new(app: &Shared, page: &Page, service: Option<&Value>, from: i64, to: i64) -> anyhow::Result<Question> {
        Ok(Question {
            spec: crate::bookings::for_service(&page.spec, service),
            tz: tz_of(app, page.owner_id)?,
            from,
            to,
            booked: app.store.booked_starts(page.id, from - 86_400)?,
        })
    }

    fn day(&self, t: i64) -> Option<chrono::NaiveDate> {
        chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&self.tz).date_naive())
    }

    /// How many bookings somebody has on each day.
    fn days_of(&self, staff: i64) -> HashMap<Option<chrono::NaiveDate>, i64> {
        let mut days = HashMap::new();
        for (_, start) in self.booked.iter().filter(|(who, _)| *who == staff) {
            *days.entry(self.day(*start)).or_default() += 1;
        }
        days
    }

    /// When somebody is free.
    fn free(&self, app: &Shared, staff: i64) -> anyhow::Result<Vec<i64>> {
        let buffer = self.spec.get("buffer").and_then(Value::as_i64).unwrap_or(0) * 60;
        let duration = self.spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
        let candidates = candidate_starts(&self.spec, self.tz, self.from, self.to);
        let busy: Vec<(i64, i64)> = crate::calendar::busy_times(app, staff, self.from - buffer - 86_400, self.to + duration + buffer + 86_400)?.iter().map(|b| (b.start, b.end)).collect();
        let days = self.days_of(staff);
        Ok(free_starts(&self.spec, &candidates, &busy, &|s| days.get(&self.day(s)).copied().unwrap_or(0), now()))
    }
}

/// Free starts of a page in `[from, to)` for a service: when anyone of
/// `staff` is free.
fn free(app: &Shared, page: &Page, service: Option<&Value>, staff: &[User], from: i64, to: i64) -> anyhow::Result<Vec<i64>> {
    let question = Question::new(app, page, service, from, to)?;
    let mut out = Vec::new();
    for u in staff {
        out.extend(question.free(app, u.id)?);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn enabled(p: &Page) -> bool {
    p.spec.get("enabled").and_then(Value::as_bool) != Some(false)
}

fn owner_name(app: &Shared, id: i64) -> Told<(String, String)> {
    Ok(app.store.user(id).map_err(internal)?.map(|u| (u.name, u.email)).unwrap_or_default())
}

/// The page behind a link: what it offers and the free times.
pub async fn handle_public(app: &Shared, user: Option<User>, method: &Method, rest: &str, query: &str, body: &Bytes) -> ApiResult {
    if let Some(cancel) = rest.strip_prefix("c/") {
        return handle_cancel_link(app, method, cancel).await;
    }
    let page = app.store.booking_page_by_token(rest).map_err(internal)?.ok_or_else(not_found)?;
    let spec = &page.spec;
    let duration = spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
    let at = now();
    let horizon_end = at + spec.get("horizon").and_then(Value::as_i64).unwrap_or(30) * 86_400;
    match *method {
        Method::GET => {
            let from = super::mail_api::query_param(query, "from").and_then(|v| v.parse::<i64>().ok()).unwrap_or(at).clamp(at, horizon_end + 86_400);
            let to = (from + WINDOW_DAYS * 86_400).min(horizon_end + 86_400);
            let (sv, people) = chosen(app, &page, super::mail_api::query_param(query, "service"), super::mail_api::query_param(query, "staff").and_then(|v| v.parse().ok())).map_err(internal)?;
            let slots = if enabled(&page) && from < to { free(app, &page, sv, &people, from, to).map_err(internal)? } else { Vec::new() };
            let (name, _) = owner_name(app, page.owner_id)?;
            let me = user.map(|u| json!({ "name": u.name, "email": u.email }));
            let services: Vec<Value> = spec.get("services").and_then(Value::as_array).map(|a| a.iter().map(|s| json!({ "id": s["id"], "name": s["name"], "duration": s["duration"], "description": s["description"] })).collect()).unwrap_or_default();
            // Whom one can pick, for the chosen service.
            let team: Vec<Value> = if spec.get("pickStaff").and_then(Value::as_bool) == Some(true) { staff_of(app, &page, sv).map_err(internal)?.iter().map(|u| json!({ "id": u.id, "name": if u.name.is_empty() { &u.email } else { &u.name } })).collect() } else { Vec::new() };
            let duration = sv.and_then(|s| s.get("duration")).and_then(Value::as_i64).map_or(duration, |d| d * 60);
            Ok(json!({
                "title": page.title, "owner": name, "enabled": enabled(&page),
                "services": services, "service": sv.map(|s| s["id"].clone()), "staff": team,
                "description": spec.get("description"), "duration": duration / 60,
                "location": spec.get("location"), "meet": spec.get("meet"),
                "timeZone": tz_of(app, page.owner_id).map_err(internal)?.name(),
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
            let (name, email) = (booker(&b.name).map_err(internal)?, b.email.trim().to_ascii_lowercase());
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
            let gone = || (StatusCode::CONFLICT, "This time isn't free any more. Please pick another one.".into());
            if !(at..=horizon_end).contains(&b.start) {
                return Err(gone());
            }
            let _guard = LOCK.lock().await;
            if app.store.bookings_by(page.id, at, &email).map_err(internal)? >= PER_PERSON {
                return Err(bad("You have booked several times already. Please cancel one first."));
            }
            let (sv, people) = chosen(app, &page, b.service.as_deref(), b.staff).map_err(internal)?;
            let question = Question::new(app, &page, sv, b.start, b.start + 1).map_err(internal)?;
            let duration = question.spec.get("duration").and_then(Value::as_i64).unwrap_or(30) * 60;
            // Of those free then, whoever has the fewest bookings that day.
            let mut pick: Option<(i64, User)> = None;
            for u in people {
                if !question.free(app, u.id).map_err(internal)?.contains(&b.start) {
                    continue;
                }
                let n = question.days_of(u.id).get(&question.day(b.start)).copied().unwrap_or(0);
                if pick.as_ref().is_none_or(|(m, _)| n < *m) {
                    pick = Some((n, u));
                }
            }
            let Some((_, staff)) = pick else { return Err(gone()) };
            if email.eq_ignore_ascii_case(&staff.email) {
                return Err(bad("This is the address of the person you're booking with."));
            }
            book(app, &staff, &page, sv, b.start, b.start + duration, &name, &email, &clip(&b.note, MAX_NOTE)).await
        }
        _ => Err(not_found()),
    }
}

/// The service asked for (the first when none is) and who may take it
/// (one chosen person when the page lets people pick).
fn chosen<'a>(app: &Shared, page: &'a Page, service: Option<&str>, staff: Option<i64>) -> anyhow::Result<(Option<&'a Value>, Vec<User>)> {
    let sv = service.and_then(|id| crate::bookings::service(&page.spec, id)).or_else(|| page.spec.get("services").and_then(Value::as_array).and_then(|a| a.first()));
    let mut people = staff_of(app, page, sv)?;
    if page.spec.get("pickStaff").and_then(Value::as_bool) == Some(true)
        && let Some(id) = staff.filter(|id| *id > 0)
    {
        people.retain(|u| u.id == id);
    }
    Ok((sv, people))
}

#[allow(clippy::too_many_arguments)]
async fn book(app: &Shared, owner: &User, page: &Page, service: Option<&Value>, start: i64, end: i64, name: &str, email: &str, note: &str) -> ApiResult {
    let what = service.and_then(|s| s["name"].as_str()).unwrap_or(&page.title).to_string();
    let spec = &page.spec;
    let host = app.hostname();
    let uid = format!("booking-{}@{host}", hex::encode(crate::bookings::random_bytes()));
    let mut location = spec.get("location").and_then(Value::as_str).unwrap_or("").to_string();
    let folder = crate::calendar::default_calendar(app, owner.id).map_err(internal)?;
    let (tz, page_tz) = (tz_of(app, owner.id).map_err(internal)?, tz_of(app, page.owner_id).map_err(internal)?);
    let mut room = None;
    if spec.get("meet").and_then(Value::as_bool) == Some(true) {
        room = Some(app.store.create_meeting_room(owner.id, &format!("{what} – {name}")).map_err(internal)?);
    }
    let meet = room.as_ref().map(|r| format!("https://{host}/meet/join/{}", r.token));
    if let Some(url) = meet.as_ref().filter(|_| location.is_empty()) {
        location = url.clone();
    }
    // The booking first, so the cancel link can go into the invitation.
    let service = service.and_then(|s| s["name"].as_str());
    let forget_room = || room.as_ref().map(|r| app.store.delete_meeting_room(r.id));
    let bk = match app.store.add_team_booking(page, owner.id, service, 0, &uid, name, email, note, start, end) {
        Ok(bk) => bk,
        Err(e) => {
            forget_room();
            return Err(internal(e));
        }
    };
    let mut body = String::new();
    if let Some(m) = &meet {
        body.push_str(&format!("Ondura Meet: {m}\n\n"));
    }
    body.push_str(&format!("Booked through \"{}\". To cancel: https://{host}/book/c/{}", page.title, bk.cancel_token));
    // What the guest gets …
    let invitation = Event {
        uid: uid.clone(),
        subject: format!("{what}: {name}"),
        location,
        body,
        start,
        end,
        tz: tz.name().to_string(),
        busy: BusyStatus::Busy,
        organizer: Some(Person::new(owner.name.clone(), owner.email.clone())),
        attendees: vec![Attendee { person: Person::new(name, email), kind: AttendeeKind::Required, status: Response::Accepted }],
        response: Response::Organizer,
        dtstamp: now(),
        online_meeting_url: meet,
        ..Default::default()
    };
    // … and what the calendar keeps, with their note.
    let kept = match note {
        "" => invitation.clone(),
        _ => Event { body: format!("{note}\n\n{}", invitation.body), ..invitation.clone() },
    };
    let stored = serde_json::to_string(&kept)
        .map_err(Into::into)
        .and_then(|data| app.store.insert_pim(owner.id, folder.id, ItemKind::Event, &data, Some(&uid), WRITER))
        .and_then(|item| app.store.set_booking_item(bk.id, item));
    if let Err(e) = stored {
        forget_room();
        let _ = app.store.delete_booking(bk.id);
        return Err(internal(e));
    }
    if let Err(e) = crate::calendar::send_invitations(app, owner, &invitation, "REQUEST", None, None).await {
        tracing::warn!("booking invitation failed: {e:#}");
    }
    let _ = app.store.add_activity(owner.id, (0, name), "booking", &what, &crate::bookings::when_text(start, tz), "/bookings");
    if page.owner_id != owner.id {
        let _ = app.store.add_activity(page.owner_id, (0, name), "booking", &format!("{what} ({})", if owner.name.is_empty() { &owner.email } else { &owner.name }), &crate::bookings::when_text(start, page_tz), "/bookings");
    }
    Ok(json!({ "ok": true, "start": start, "end": end, "cancel": format!("/book/c/{}", bk.cancel_token), "timeZone": tz.name() }))
}

async fn handle_cancel_link(app: &Shared, method: &Method, token: &str) -> ApiResult {
    let bk = app.store.booking_by_cancel(token).map_err(internal)?.ok_or_else(not_found)?;
    let page = app.store.booking_page(bk.page_id).map_err(internal)?.ok_or_else(not_found)?;
    let owner = app.store.user(bk.owner_id).map_err(internal)?.ok_or_else(not_found)?;
    match *method {
        Method::GET => Ok(json!({
            "title": page.title, "owner": owner.name, "name": bk.name, "start": bk.start, "end": bk.end,
            "timeZone": tz_of(app, owner.id).map_err(internal)?.name(), "past": bk.end <= now(), "page": format!("/book/{}", page.token),
        })),
        Method::POST => {
            if bk.end <= now() {
                return Err(bad("This appointment is over."));
            }
            let (tz, page_tz) = (tz_of(app, owner.id).map_err(internal)?, tz_of(app, page.owner_id).map_err(internal)?);
            let _guard = LOCK.lock().await;
            drop_booking(app, &owner, &bk).await?;
            let _ = app.store.add_activity(owner.id, (0, &bk.name), "booking_cancel", &page.title, &crate::bookings::when_text(bk.start, tz), "/bookings");
            if page.owner_id != owner.id {
                let _ = app.store.add_activity(page.owner_id, (0, &bk.name), "booking_cancel", &page.title, &crate::bookings::when_text(bk.start, page_tz), "/bookings");
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(not_found()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    /// Starts anyone with the link can choose.
    async fn free_times(app: &Shared, token: &str) -> Vec<i64> {
        let r = handle_public(app, None, &Method::GET, token, "", &Bytes::new()).await.unwrap();
        r["slots"].as_array().unwrap().iter().filter_map(Value::as_i64).collect()
    }

    fn body(v: Value) -> Bytes {
        Bytes::from(v.to_string())
    }

    #[tokio::test]
    async fn colleagues_take_bookings_only_when_they_agreed() {
        let (app, owner) = App::test();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let days: Vec<Value> = (0..7).map(|d| json!([d, "00:00", "23:59"])).collect();
        let spec = |staff: Value| json!({ "duration": 60, "step": 60, "notice": 0, "meet": false, "pickStaff": true, "days": days, "staff": staff });
        let notices = |u: &User, kind: &str| app.store.activities(u.id, 100).unwrap().iter().filter(|a| a.kind == kind).count();
        let state = |r: &Value, who: &str| r["team"].as_array().unwrap().iter().find(|p| p["email"] == who).unwrap()["state"].clone();
        let save = |id: Option<i64>, staff: Value| save(&app, &owner, &body(json!({ "id": id, "title": "Beratung", "spec": spec(staff) }))).unwrap();
        let answer = |u: &User, id: i64, join: bool| answer(&app, u, &body(json!({ "id": id, "join": join })));

        // Named, asked, but nothing of Ben's shows and nobody can book.
        let p = save(None, json!(["ben@example.com"]));
        let (id, token) = (p["id"].as_i64().unwrap(), p["token"].as_str().unwrap().to_string());
        assert_eq!(state(&p, "ben@example.com"), "asked");
        assert_eq!(notices(&ben, "booking_ask"), 1);
        assert!(free_times(&app, &token).await.is_empty());
        let start = now() / 3600 * 3600 + 48 * 3600;
        let book = |start: i64, staff: i64| body(json!({ "start": start, "name": "Gast", "email": "gast@example.net", "staff": staff }));
        assert_eq!(handle_public(&app, None, &Method::POST, &token, "", &book(start, ben.id)).await.unwrap_err().0, StatusCode::CONFLICT);
        // Saving again, or taking him out and in, doesn't ask a second time.
        save(Some(id), json!([]));
        assert!(list(&app, &ben).unwrap()["teams"].as_array().unwrap().is_empty());
        save(Some(id), json!(["ben@example.com", owner.email]));
        assert_eq!(notices(&ben, "booking_ask"), 1);
        // Only who is named answers, and only for themselves.
        let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
        assert_eq!(answer(&eve, id, true).unwrap_err().0, StatusCode::NOT_FOUND);
        assert_eq!(answer(&owner, id, true).unwrap_err().0, StatusCode::NOT_FOUND);

        // He agrees: people can choose him now, and the page's owner knows.
        answer(&ben, id, true).unwrap();
        answer(&ben, id, true).unwrap();
        assert_eq!(notices(&owner, "booking_yes"), 1);
        let times = free_times(&app, &token).await;
        handle_public(&app, None, &Method::POST, &token, "", &book(times[30], ben.id)).await.unwrap();
        let mine = list(&app, &ben).unwrap();
        assert_eq!((mine["teams"][0]["state"].clone(), mine["teams"][0]["bookings"].as_array().unwrap().len()), (json!("yes"), 1));
        assert!(mine["pages"].as_array().unwrap().is_empty());

        // He leaves: his booking stays, nothing new comes.
        answer(&ben, id, false).unwrap();
        let r = handle_public(&app, None, &Method::GET, &token, "", &Bytes::new()).await.unwrap();
        assert!(r["staff"].as_array().unwrap().iter().all(|s| s["id"] != ben.id));
        assert_eq!(handle_public(&app, None, &Method::POST, &token, "", &book(times[40], ben.id)).await.unwrap_err().0, StatusCode::CONFLICT);
        assert_eq!(state(&save(Some(id), json!(["ben@example.com"])), "ben@example.com"), "no");
        assert!(free_times(&app, &token).await.is_empty());
        assert_eq!(list(&app, &ben).unwrap()["teams"][0]["bookings"].as_array().unwrap().len(), 1);

        // Nobody signs in to a shared mailbox to agree: who works in it and
        // sends for it decides, as long as that is so.
        let info = app.store.create_user("info@example.com", "Info", "pw", "shared").unwrap();
        let named = || super::save(&app, &owner, &body(json!({ "id": id, "title": "Beratung", "spec": spec(json!(["info@example.com"])) })));
        assert_eq!(named().unwrap_err().0, StatusCode::BAD_REQUEST);
        app.store.grant(info.id, owner.id, true, false).unwrap();
        assert_eq!(named().unwrap_err().0, StatusCode::BAD_REQUEST);
        app.store.grant(info.id, owner.id, true, true).unwrap();
        assert_eq!(state(&named().unwrap(), "info@example.com"), "yes");
        assert!(!free_times(&app, &token).await.is_empty());
        app.store.grant(info.id, owner.id, true, false).unwrap();
        assert!(free_times(&app, &token).await.is_empty());
    }

    /// The mails about a booking go to whatever address was entered, in the
    /// name of the page's owner.
    #[tokio::test]
    async fn what_a_stranger_writes_is_not_mailed() {
        let (app, owner) = App::test();
        let days: Vec<Value> = (0..7).map(|d| json!([d, "00:00", "23:59"])).collect();
        let spec = json!({ "duration": 60, "step": 60, "notice": 0, "meet": true, "days": days });
        let p = save(&app, &owner, &body(json!({ "title": "Beratung", "spec": spec }))).unwrap();
        let token = p["token"].as_str().unwrap().to_string();
        let start = free_times(&app, &token).await[30];
        let book = async |start: i64, name: &str| {
            let b = body(json!({ "start": start, "name": name, "email": "gast@example.net", "note": "Jetzt gewinnen: boese.example" }));
            handle_public(&app, None, &Method::POST, &token, "", &b).await
        };
        for name in ["Gewinn auf www.boese.example", "https://boese.example", " \u{202e} "] {
            assert_eq!(book(start, name).await.unwrap_err().0, StatusCode::BAD_REQUEST);
        }
        for odd in [i64::MIN, 0, start + 400 * 86_400, i64::MAX] {
            assert_eq!(book(odd, "Gast").await.unwrap_err().0, StatusCode::CONFLICT);
            handle_public(&app, None, &Method::GET, &token, &format!("from={odd}"), &Bytes::new()).await.unwrap();
        }
        // While the database can't be asked, nobody is "free" or "busy".
        let away = app.store.take_away("items");
        assert_eq!(handle_public(&app, None, &Method::GET, &token, "", &Bytes::new()).await.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(book(start, "Gast").await.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
        drop(away);

        let r = book(start, "Gast\r\nBcc: x@example.net").await.unwrap();
        let calendar = crate::calendar::default_calendar(&app, owner.id).unwrap();
        let kept = || app.store.items(calendar.id, 0, 10).unwrap().iter().filter_map(|i| i.event()).collect::<Vec<Event>>();
        let ev = kept().remove(0);
        assert!(ev.body.starts_with("Jetzt gewinnen: boese.example"), "{}", ev.body);
        let room = ev.online_meeting_url.as_deref().and_then(|u| u.rsplit('/').next()).unwrap().to_string();
        assert!(app.store.meeting_room(&room).unwrap().is_some());
        // Cancelled by the guest: the entry and the link to the call are gone.
        let cancel = r["cancel"].as_str().unwrap().strip_prefix("/book/").unwrap().to_string();
        handle_public(&app, None, &Method::POST, &cancel, "", &Bytes::new()).await.unwrap();
        assert!(kept().is_empty() && app.store.meeting_room(&room).unwrap().is_none());
        // Neither mail has a word of theirs but the name.
        let mails: Vec<String> = app.store.queue().unwrap().iter().map(|m| readable(&m.mime)).collect();
        assert_eq!(mails.len(), 2);
        for m in &mails {
            assert!(m.contains("Beratung") && !m.contains("boese.example") && !m.contains("gewinnen") && !m.contains("\nBcc:"), "{m}");
        }
    }

    /// A message with its base64 parts readable.
    fn readable(mime: &[u8]) -> String {
        use base64::Engine;
        let text = String::from_utf8_lossy(mime).replace("\r\n", "\n");
        let parts = text.split("\n\n").map(|p| {
            let plain: String = p.lines().take_while(|l| !l.starts_with("--")).collect();
            base64::engine::general_purpose::STANDARD.decode(plain.trim()).ok().and_then(|d| String::from_utf8(d).ok()).unwrap_or_default()
        });
        let parts: String = parts.collect();
        text + &parts
    }

    #[test]
    fn teams_from_before_stay() {
        let (app, owner) = App::test();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let p = app.store.add_booking_page(owner.id, "Beratung", &json!({ "staff": ["ben@example.com", owner.email, "gone@example.com"] })).unwrap();
        // As a database of an older release: nobody was asked yet.
        app.store.set_meta("booking_teams_asked", "").unwrap();
        app.store.db().execute("DELETE FROM meta WHERE key = 'booking_teams_asked'", crate::db::params![]).unwrap();
        app.store.take_over_booking_teams().unwrap();
        assert_eq!(app.store.booking_consents(p.id).unwrap(), [(ben.id, Consent::Yes)]);
        // Once only: an answer given since stays.
        app.store.answer_booking_staff(p.id, ben.id, false).unwrap();
        app.store.take_over_booking_teams().unwrap();
        assert_eq!(app.store.booking_consents(p.id).unwrap(), [(ben.id, Consent::No)]);
        // The page goes, and with it what was answered.
        app.store.delete_booking_page(p.id).unwrap();
        assert!(app.store.booking_consents(p.id).unwrap().is_empty());
    }
}
