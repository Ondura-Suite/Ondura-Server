//! Meeting rooms of Ondura Meet (see [`crate::meetings`]): `/mail/api/meet/…`.
//!
//! Everyone with a room's link may open it. People signed in to the server
//! join its call right away; guests give a name, wait in the lobby and are
//! let in by someone in the call. Guests identify themselves with the key
//! they got (header `X-Ondura-Guest`), which only works for that room.

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use super::calls_api::{call_json, note_missed, signal_from, wait_for};
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::meetings::{MeetingRoom, place};
use crate::store::User;

/// Who is asking: an account, or a guest of this room.
enum Who {
    User(User),
    Guest(i64),
}

impl Who {
    fn id(&self) -> i64 {
        match self {
            Who::User(u) => u.id,
            Who::Guest(g) => *g,
        }
    }
}

fn who(app: &Shared, user: Option<User>, headers: &HeaderMap, room: &MeetingRoom) -> Option<Who> {
    if let Some(u) = user {
        return Some(Who::User(u));
    }
    let key = headers.get("X-Ondura-Guest").and_then(|v| v.to_str().ok())?;
    app.calls.guest_by_key(place(room), key).map(Who::Guest)
}

/// GET /meet/<token>/avatar/<id>?k=<guest key> — the picture of someone in
/// the room's call, for anyone in it (guests pass their key in the address,
/// since a picture is loaded without headers).
pub fn avatar(app: &Shared, user: Option<User>, token: &str, id: &str, query: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Ok(Some(room)) = app.store.meeting_room(token) else { return StatusCode::NOT_FOUND.into_response() };
    let at = place(&room);
    let me = match user {
        Some(u) => Some(u.id),
        None => crate::webmail::mail_api::query_param(query, "k").and_then(|k| app.calls.guest_by_key(at, k)),
    };
    let Ok(id) = id.parse::<i64>() else { return StatusCode::NOT_FOUND.into_response() };
    // Breakout rooms count as the same call.
    let main = app.calls.active(at);
    let allowed = me.is_some_and(|me| main.is_some_and(|c| app.calls.in_family(c.id, me) && app.calls.in_family(c.id, id)));
    if !allowed || id <= 0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    crate::api::serve_avatar(app, &id.to_string())
}

/// The meeting link of a room.
pub fn link(app: &Shared, room: &MeetingRoom) -> String {
    format!("https://{}/meet/join/{}", app.hostname(), room.token)
}

/// POST /meet { title } — a new meeting link (signed in).
pub fn create(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        title: String,
    }
    let b: B = parse(body)?;
    let r = app.store.create_meeting_room(user.id, &b.title).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "id": r.id, "token": r.token, "url": link(app, &r) }))
}

#[derive(Deserialize)]
struct WebinarBody {
    #[serde(default)]
    title: String,
    #[serde(flatten)]
    spec: crate::webinars::Spec,
}

/// POST /meet/webinar — a new webinar (signed in): a meeting room with time,
/// description, presenters, registration and Q&A.
pub fn create_webinar(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: WebinarBody = parse(body)?;
    let spec = b.spec.clean().map_err(|e| bad(e.to_string()))?;
    let r = app.store.create_meeting_room(user.id, &b.title).map_err(|e| bad(e.to_string()))?;
    app.store.set_webinar(r.id, &spec).map_err(internal)?;
    Ok(json!({ "id": r.id, "token": r.token, "url": link(app, &r) }))
}

/// GET /meet/webinars — one's own webinars with their registration counts.
pub fn webinars(app: &Shared, user: &User) -> ApiResult {
    let list: Vec<_> = app
        .store
        .webinars_of(user.id)
        .map_err(internal)?
        .into_iter()
        .map(|(r, spec, regs)| json!({ "id": r.id, "token": r.token, "title": r.title, "url": link(app, &r), "spec": spec, "registrations": regs }))
        .collect();
    Ok(json!({ "webinars": list }))
}

/// Whether someone presents in a webinar: the owner and the addresses named.
fn presenter(app: &Shared, room: &MeetingRoom, spec: &crate::webinars::Spec, w: &Who) -> bool {
    match w {
        Who::User(u) => {
            u.id == room.owner_id || {
                let mine = app.store.send_as_addresses(u.id).unwrap_or_default();
                spec.presenters.iter().any(|p| mine.iter().any(|a| a.eq_ignore_ascii_case(p)))
            }
        }
        Who::Guest(_) => false,
    }
}

/// The name a question is asked under.
fn who_name(app: &Shared, w: &Who) -> String {
    match w {
        Who::User(u) => crate::activity::display_name(u),
        Who::Guest(g) => app.calls.guest_name(*g).unwrap_or_default(),
    }
}

/// The registration mail with the personal link.
async fn send_registration(app: &Shared, room: &MeetingRoom, spec: &crate::webinars::Spec, reg: &crate::webinars::Registration) {
    let Ok(Some(owner)) = app.store.user(room.owner_id) else { return };
    let tz: chrono_tz::Tz = app.store.settings(owner.id).ok().and_then(|s| s.time_zone).and_then(|z| z.parse().ok()).or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC);
    let when = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap_or_default().with_timezone(&tz).format("%d.%m.%Y %H:%M").to_string();
    let url = format!("{}?r={}", link(app, room), reg.token);
    let text = format!(
        "Hello {name},\n\nyou are registered for \u{201c}{title}\u{201d} on {start} – {end} ({tz}).\n\nJoin with your personal link:\n{url}\n\n—\n\nHallo {name},\n\ndu bist für \u{201e}{title}\u{201c} am {start} – {end} ({tz}) angemeldet.\n\nDein persönlicher Link:\n{url}\n",
        name = reg.name,
        title = room.title,
        start = when(spec.start),
        end = when(spec.end),
    );
    let out = crate::mime::Outgoing {
        from: owner.person(),
        to: vec![crate::model::Person::new(reg.name.clone(), reg.email.clone())],
        subject: format!("{} – {}", room.title, when(spec.start)),
        html: Some(crate::mime::text_to_html(&text)),
        text,
        headers: vec![("Auto-Submitted".into(), "auto-generated".into())],
        ..Default::default()
    };
    if let Err(e) = crate::smtp::submit::send_generated(app, &owner, &out, false).await {
        tracing::warn!("webinar registration mail to {} failed: {e:#}", reg.email);
    }
}

/// Whether a registration mail may go to an address again (once per ten
/// minutes per webinar).
fn resend_due(room: i64, email: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<HashMap<(i64, String), i64>>> = OnceLock::new();
    let now = crate::store::now();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    last.retain(|_, t| now - *t < 600);
    match last.entry((room, email.to_string())) {
        std::collections::hash_map::Entry::Occupied(_) => false,
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(now);
            true
        }
    }
}

/// Requests under `/meet/<token>/…`, for accounts and guests.
pub async fn handle(app: &Shared, user: Option<User>, method: &Method, rest: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> ApiResult {
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let room = app.store.meeting_room(token).map_err(internal)?.ok_or_else(not_found)?;
    let at = place(&room);
    let now = crate::store::now();
    match (method.as_str(), sub) {
        // What the join page shows.
        ("GET", "") => {
            let owner = app.store.user(room.owner_id).map_err(internal)?.map(|u| crate::activity::display_name(&u)).unwrap_or_default();
            let call = app.calls.active(at);
            let me = who(app, user.clone(), headers, &room).map(|w| match w {
                Who::User(u) => json!({ "id": u.id, "name": crate::activity::display_name(&u), "guest": false }),
                Who::Guest(g) => json!({ "id": g, "name": app.calls.guest_name(g).unwrap_or_default(), "guest": true }),
            });
            let webinar = app.store.webinar(room.id).map_err(internal)?.map(|spec| {
                let w = who(app, user.clone(), headers, &room);
                let reg = crate::webmail::mail_api::query_param(query, "r").and_then(|r| app.store.registration(room.id, r).ok().flatten());
                json!({
                    "start": spec.start, "end": spec.end, "description": spec.description, "registration": spec.registration, "qa": spec.qa,
                    "presenter": w.as_ref().is_some_and(|w| presenter(app, &room, &spec, w)),
                    "registered": reg.as_ref().map(|r| r.name.clone()),
                    "owner": user.as_ref().is_some_and(|u| u.id == room.owner_id),
                })
            });
            Ok(json!({ "title": room.title, "owner": owner, "running": call.as_ref().is_some_and(|c| !c.members.is_empty()), "people": call.map_or(0, |c| c.members.len()), "me": me, "webinar": webinar }))
        }
        // A guest gives their name.
        ("POST", "guest") => {
            #[derive(Deserialize)]
            struct B {
                #[serde(default)]
                name: String,
                /// A webinar registration's token.
                #[serde(default)]
                reg: String,
            }
            let b: B = parse(body)?;
            let mut name: String = b.name.trim().chars().filter(|c| !c.is_control()).take(80).collect();
            if let Some(spec) = app.store.webinar(room.id).map_err(internal)?
                && spec.registration
            {
                let r = app.store.registration(room.id, &b.reg).map_err(internal)?.ok_or_else(|| (StatusCode::FORBIDDEN, "Please register for the webinar first.".to_string()))?;
                name = r.name;
            }
            if name.is_empty() {
                return Err(bad("Please enter your name."));
            }
            let (id, key) = app.calls.add_guest(at, &name, now).map_err(|e| bad(e.to_string()))?;
            Ok(json!({ "id": id, "key": key, "name": name }))
        }
        // Signing up for a webinar (anyone with the link).
        ("POST", "register") => {
            #[derive(Deserialize)]
            struct B {
                name: String,
                email: String,
            }
            let b: B = parse(body)?;
            let spec = app.store.webinar(room.id).map_err(internal)?.filter(|s| s.registration).ok_or_else(not_found)?;
            if spec.end < now {
                return Err(bad("The webinar is over."));
            }
            let known = app.store.registrations(room.id).map_err(internal)?.into_iter().any(|r| r.email == b.email.trim().to_ascii_lowercase());
            let r = app.store.register(room.id, &b.name, &b.email).map_err(|e| bad(e.to_string()))?;
            if known {
                // Whoever types an address that is registered already doesn't get
                // that person's link: it goes to the address again (at most every
                // ten minutes, so nobody is flooded with mail).
                if resend_due(room.id, &r.email) {
                    send_registration(app, &room, &spec, &r).await;
                }
                return Ok(json!({ "sent": true }));
            }
            send_registration(app, &room, &spec, &r).await;
            Ok(json!({ "token": r.token, "name": r.name }))
        }
        ("GET", "registrations") => {
            match &user {
                Some(u) if u.id == room.owner_id => {}
                _ => return Err(not_found()),
            }
            Ok(json!({ "registrations": app.store.registrations(room.id).map_err(internal)? }))
        }
        ("GET", "qa") => {
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            let spec = app.store.webinar(room.id).map_err(internal)?.filter(|s| s.qa).ok_or_else(not_found)?;
            let pres = presenter(app, &room, &spec, &w);
            let me = w.id();
            let list: Vec<_> = app
                .store
                .questions(room.id)
                .map_err(internal)?
                .into_iter()
                .filter(|q| pres || !q.hidden || q.by == me)
                .map(|q| json!({ "id": q.id, "author": q.author, "text": q.text, "votes": q.votes.len(), "voted": q.votes.contains(&me), "answered": q.answered, "hidden": q.hidden, "mine": q.by == me, "at": q.created }))
                .collect();
            Ok(json!({ "questions": list, "presenter": pres }))
        }
        ("POST", "qa") | ("POST", "qa/vote") | ("POST", "qa/mark") => {
            #[derive(Deserialize)]
            struct B {
                #[serde(default)]
                text: String,
                #[serde(default)]
                id: i64,
                answered: Option<bool>,
                hidden: Option<bool>,
            }
            let b: B = parse(body)?;
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            let spec = app.store.webinar(room.id).map_err(internal)?.filter(|s| s.qa).ok_or_else(not_found)?;
            match sub {
                "qa" => {
                    let id = app.store.ask(room.id, w.id(), &who_name(app, &w), &b.text).map_err(|e| bad(e.to_string()))?;
                    return Ok(json!({ "id": id }));
                }
                "qa/vote" => app.store.vote(room.id, b.id, w.id()).map_err(|e| bad(e.to_string()))?,
                _ => {
                    if !presenter(app, &room, &spec, &w) {
                        return Err((StatusCode::FORBIDDEN, "Only presenters do that.".into()));
                    }
                    app.store.mark_question(room.id, b.id, b.answered, b.hidden).map_err(|e| bad(e.to_string()))?;
                }
            }
            Ok(json!({ "ok": true }))
        }
        ("GET", "ice") => {
            // The relay is for those in the call: a guest gets it once let in.
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            if let Who::Guest(g) = w
                && !app.calls.active(at).is_some_and(|m| app.calls.in_family(m.id, g))
            {
                return Err(not_found());
            }
            Ok(json!({ "iceServers": crate::turn::all_ice_servers(app, w.id()) }))
        }
        // Into the call: accounts right away, guests once let in.
        ("POST", "join") => {
            #[derive(Deserialize)]
            struct B {
                #[serde(default)]
                video: bool,
            }
            let b: B = parse(body)?;
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            if let Some(spec) = app.store.webinar(room.id).map_err(internal)? {
                if presenter(app, &room, &spec, &w) {
                    let (c, _) = app.calls.start(at, w.id(), &[w.id()], b.video, now).map_err(|e| bad(e.to_string()))?;
                    return Ok(json!({ "call": call_json(app, &c, w.id()), "presenter": true }));
                }
                // Attendees come in without the lobby once a presenter is there.
                if app.calls.was_sent_away(at, w.id()) {
                    return Err((StatusCode::FORBIDDEN, "You were removed from this meeting.".into()));
                }
                return match app.calls.active(at) {
                    Some(c) => {
                        let c = app.calls.join_as(c.id, w.id(), true, now).map_err(|e| bad(e.to_string()))?;
                        Ok(json!({ "call": call_json(app, &c, w.id()), "attendee": true }))
                    }
                    None => Ok(json!({ "waiting": true, "webinar": true })),
                };
            }
            match w {
                Who::User(u) => {
                    let (c, new) = app.calls.start(at, u.id, &[u.id], b.video, now).map_err(|e| bad(e.to_string()))?;
                    // The meeting's conversation, in everyone's chat list.
                    let chat = app.store.join_meeting_chat(&room, u.id).ok();
                    // Its people learn that the meeting started.
                    if new && let Some(id) = chat {
                        let people: Vec<i64> = app.store.chat_members(id).map(|m| m.into_iter().map(|m| m.user_id).collect()).unwrap_or_default();
                        app.calls.announce_start(c.id, u.id, &people, json!({ "title": room.title, "room": room.token, "chatId": id, "video": b.video }), now);
                    }
                    Ok(json!({ "call": call_json(app, &c, u.id), "chat": chat }))
                }
                Who::Guest(g) => match app.calls.active(at) {
                    Some(c) if app.calls.is_admitted(at, g) => {
                        let c = app.calls.join(c.id, g, now).map_err(|e| bad(e.to_string()))?;
                        Ok(json!({ "call": call_json(app, &c, g) }))
                    }
                    _ => {
                        app.calls.knock(at, g, now);
                        Ok(json!({ "waiting": true }))
                    }
                },
            }
        }
        // Someone in the call lets a guest in or turns them away.
        ("POST", "admit") => {
            #[derive(Deserialize)]
            struct B {
                guest: i64,
                #[serde(default = "yes")]
                admit: bool,
            }
            fn yes() -> bool {
                true
            }
            let b: B = parse(body)?;
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            app.calls.admit(at, w.id(), b.guest, b.admit, now).map_err(|e| (StatusCode::FORBIDDEN, e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        ("GET", "wait") => {
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            wait_for(app, w.id(), query).await
        }
        ("POST", "signal") => {
            if body.len() > crate::calls::MAX_SIGNAL {
                return Err(bad("too large"));
            }
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            signal_from(app, w.id(), body)
        }
        // Guests go between breakout rooms and the main call too.
        ("GET", "rooms") => {
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            let main = app.calls.active(at).filter(|m| app.calls.in_family(m.id, w.id())).ok_or_else(not_found)?;
            let rooms: Vec<_> = app.calls.rooms(main.id).iter().map(|r| json!({ "id": r.id, "name": r.name, "people": r.members.len() })).collect();
            Ok(json!({ "main": main.id, "rooms": rooms, "until": main.rooms_until, "host": false }))
        }
        ("POST", "move") => {
            #[derive(Deserialize)]
            struct B {
                to: i64,
            }
            let b: B = parse(body)?;
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            let main = app.calls.active(at).ok_or_else(|| bad("The meeting has ended."))?;
            app.calls.move_to(main.id, w.id(), b.to, now).map_err(|e| bad(e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        ("POST", "leave") => {
            let w = who(app, user, headers, &room).ok_or_else(not_found)?;
            if let Some(c) = app.calls.call_with(at, w.id()) {
                let l = app.calls.leave(c.id, w.id(), now);
                note_missed(app, &c, &l.missed);
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(not_found()),
    }
}
