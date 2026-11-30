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
            Ok(json!({ "title": room.title, "owner": owner, "running": call.as_ref().is_some_and(|c| !c.members.is_empty()), "people": call.map_or(0, |c| c.members.len()), "me": me }))
        }
        // A guest gives their name.
        ("POST", "guest") => {
            #[derive(Deserialize)]
            struct B {
                name: String,
            }
            let b: B = parse(body)?;
            let name: String = b.name.trim().chars().filter(|c| !c.is_control()).take(80).collect();
            if name.is_empty() {
                return Err(bad("Please enter your name."));
            }
            let (id, key) = app.calls.add_guest(at, &name, now).map_err(|e| bad(e.to_string()))?;
            Ok(json!({ "id": id, "key": key, "name": name }))
        }
        ("GET", "ice") => {
            who(app, user, headers, &room).ok_or_else(not_found)?;
            Ok(json!({ "iceServers": app.ice().ice_servers() }))
        }
        // Into the call: accounts right away, guests once let in.
        ("POST", "join") => {
            #[derive(Deserialize)]
            struct B {
                #[serde(default)]
                video: bool,
            }
            let b: B = parse(body)?;
            match who(app, user, headers, &room).ok_or_else(not_found)? {
                Who::User(u) => {
                    let (c, _) = app.calls.start(at, u.id, &[u.id], b.video, now).map_err(|e| bad(e.to_string()))?;
                    Ok(json!({ "call": call_json(app, &c) }))
                }
                Who::Guest(g) => match app.calls.active(at) {
                    Some(c) if app.calls.is_admitted(at, g) => {
                        let c = app.calls.join(c.id, g, now).map_err(|e| bad(e.to_string()))?;
                        Ok(json!({ "call": call_json(app, &c) }))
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
