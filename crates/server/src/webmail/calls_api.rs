//! Calls in chat conversations (see [`crate::calls`]).

use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::mail_api::query_param;
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::store::User;

#[derive(Deserialize)]
struct CallRef {
    call: i64,
}

fn name_of(u: &User) -> String {
    crate::activity::display_name(u)
}

/// The call, if the caller is in its conversation, or in the call or rung
/// for it (people added to a running call needn't be in its conversation).
fn call_for(app: &Shared, user: &User, id: i64) -> Result<crate::calls::Call, (StatusCode, String)> {
    let c = app.calls.call(id).ok_or_else(|| bad("The call has ended."))?;
    if c.members.contains(&user.id) || c.ringing.contains(&user.id) {
        return Ok(c);
    }
    app.store.chat_joined(c.chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    Ok(c)
}

/// Whether someone lets `caller` call them (hasn't blocked them).
fn takes_calls(app: &Shared, id: i64, caller: i64) -> Result<bool, (StatusCode, String)> {
    Ok(!app.store.settings(id).map_err(internal)?.meet.blocked.contains(&caller))
}

const NOT_FROM_YOU: &str = "This person doesn't take calls from you.";

/// A meeting room's token and title for a call in it (`None` for a
/// conversation's call).
fn room_of(app: &Shared, c: &crate::calls::Call) -> Option<(String, String)> {
    if c.chat >= 0 {
        return None;
    }
    app.store.meeting_room_by_id(-c.chat).ok().flatten().map(|r| (r.token, r.title))
}

/// Name and address of someone in a call as `viewer` sees them. Guests have
/// no address, and don't get those of others: anyone with a meeting's link
/// may be one.
fn person(app: &Shared, id: i64, viewer: i64) -> Option<Value> {
    if id < 0 {
        return app.calls.guest_name(id).map(|n| json!({ "id": id, "name": n, "email": "", "guest": true }));
    }
    let u = app.store.user(id).ok().flatten()?;
    if viewer < 0 {
        let name = if u.name.trim().is_empty() { u.email.split('@').next().unwrap_or("").to_string() } else { name_of(&u) };
        return Some(json!({ "id": u.id, "name": name, "email": "" }));
    }
    Some(json!({ "id": u.id, "name": name_of(&u), "email": u.email }))
}

/// The call with names, as `viewer` (an account or a guest) sees it. Who only
/// watches a webinar learns who presents, not who else watches; who waits
/// outside is for the people who may let them in.
pub(crate) fn call_json(app: &Shared, c: &crate::calls::Call, viewer: i64) -> Value {
    let watching = c.attendees.contains(&viewer);
    let shown = |id: i64| !watching || id == viewer || !c.attendees.contains(&id);
    let people = |ids: &[i64]| ids.iter().filter(|m| shown(**m)).filter_map(|m| person(app, *m, viewer)).collect::<Vec<_>>();
    json!({
        "id": c.id, "chat": c.chat, "video": c.video, "started": c.started, "startedBy": c.started_by,
        "members": people(&c.members),
        "ringing": people(&c.ringing),
        "lobby": if viewer > 0 && !watching { people(&app.calls.lobby(c.chat)) } else { Vec::new() },
        "parent": c.parent, "name": c.name, "roomsOpen": !c.rooms.is_empty(),
        "attendees": c.attendees.iter().filter(|m| shown(**m)).collect::<Vec<_>>(),
        "room": room_of(app, c).map(|r| json!({ "token": r.0, "title": r.1 })),
    })
}

// ------------------------------------------------------------ breakout rooms

/// Whether someone may open and close breakout rooms: whoever started the
/// call, or the owner of the meeting room.
fn is_host(app: &Shared, user: &User, main: &crate::calls::Call) -> bool {
    main.started_by == user.id || (main.chat < 0 && app.store.meeting_room_by_id(-main.chat).ok().flatten().is_some_and(|r| r.owner_id == user.id))
}

/// The main call of `call`, when `id` is in it or one of its rooms.
fn family_main(app: &Shared, call: i64, id: i64) -> Result<crate::calls::Call, (StatusCode, String)> {
    let main = app.calls.main_of(call).ok_or_else(|| bad("The call has ended."))?;
    if !app.calls.in_family(main.id, id) {
        return Err(not_found());
    }
    Ok(main)
}

fn rooms_json(app: &Shared, main: &crate::calls::Call, user: i64) -> Value {
    let people = |ids: &[i64]| ids.iter().filter_map(|m| person(app, *m, user)).collect::<Vec<_>>();
    let rooms: Vec<Value> = app.calls.rooms(main.id).iter().map(|r| json!({ "id": r.id, "name": r.name, "members": people(&r.members) })).collect();
    json!({ "main": main.id, "mainMembers": people(&main.members), "rooms": rooms, "until": main.rooms_until })
}

/// Requests under `/call/rooms…` and `/call/move` from accounts.
pub fn rooms(app: &Shared, user: &User, method: &axum::http::Method, api: &str, query: &str, body: &Bytes) -> ApiResult {
    let now = crate::store::now();
    if api == "/call/rooms" && method == axum::http::Method::GET {
        let call: i64 = query_param(query, "call").and_then(|v| v.parse().ok()).ok_or_else(|| bad("call missing"))?;
        let main = family_main(app, call, user.id)?;
        let mut v = rooms_json(app, &main, user.id);
        v["host"] = json!(is_host(app, user, &main));
        return Ok(v);
    }
    #[derive(Deserialize)]
    struct Room {
        #[serde(default)]
        name: String,
        #[serde(default)]
        members: Vec<i64>,
    }
    #[derive(Deserialize)]
    struct B {
        call: i64,
        #[serde(default)]
        rooms: Vec<Room>,
        #[serde(default)]
        minutes: i64,
        #[serde(default)]
        text: String,
        #[serde(default)]
        to: i64,
    }
    let b: B = parse(body)?;
    let main = family_main(app, b.call, user.id)?;
    let host = || if is_host(app, user, &main) { Ok(()) } else { Err((StatusCode::FORBIDDEN, "Only the host can do this.".to_string())) };
    match api {
        "/call/rooms" => {
            host()?;
            let rooms: Vec<(String, Vec<i64>)> = b.rooms.into_iter().map(|r| (r.name, r.members)).collect();
            app.calls.open_rooms(main.id, &rooms, b.minutes, now).map_err(internal)?;
        }
        "/call/rooms/close" => {
            host()?;
            app.calls.close_rooms(main.id, now);
        }
        "/call/rooms/announce" => {
            host()?;
            app.calls.announce(main.id, user.id, &b.text, now);
        }
        "/call/move" => app.calls.move_to(main.id, user.id, b.to, now).map_err(internal)?,
        _ => return Err(not_found()),
    }
    let main = app.calls.call(main.id).unwrap_or(main);
    Ok(rooms_json(app, &main, user.id))
}

/// Bell notices for people a call rang for without an answer.
pub(crate) fn note_missed(app: &Shared, c: &crate::calls::Call, missed: &[i64]) {
    let Some(by) = app.store.user(c.started_by).ok().flatten() else { return };
    let chat = app.store.chat(c.chat).ok().flatten().map(|x| x.name).unwrap_or_default();
    for m in missed {
        let _ = app.store.add_activity(*m, (by.id, &name_of(&by)), "call_missed", &chat, "", &format!("/meet/{}", c.chat));
    }
}

/// Keeps the calls list (see [`crate::call_log`]); a failure there doesn't
/// stop the call.
fn log(app: &Shared, c: &crate::calls::Call, f: impl FnOnce(&crate::store::Store) -> anyhow::Result<()>) {
    if crate::call_log::listed(c)
        && let Err(e) = f(&app.store)
    {
        tracing::warn!("calls list: {e:#}");
    }
}

/// A call (or one's part in it) is over.
fn log_left(app: &Shared, c: &crate::calls::Call, user: Option<i64>, l: &crate::calls::Left) {
    let now = crate::store::now();
    log(app, c, |s| {
        if let Some(u) = user {
            s.log_call_ended(c, Some(u), now)?;
        }
        if l.ended { s.log_call_ended(c, None, now) } else { Ok(()) }
    });
}

/// GET /call/ice — STUN/TURN servers for the browser.
pub fn ice(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "iceServers": crate::turn::all_ice_servers(app, user.id) }))
}

/// POST /call/start { chat, video } — call the others in a conversation, or
/// join the call running there.
pub async fn start(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        #[serde(default)]
        video: bool,
    }
    let b: B = parse(body)?;
    app.calls.set_ring_seconds(app.meet().ring_seconds);
    let c = app.store.chat(b.chat).map_err(internal)?.ok_or_else(not_found)?;
    app.store.chat_joined(b.chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    if app.store.chat_fed_contact(b.chat).map_err(internal)?.is_some() {
        return Err(bad("Calls with people from other organisations aren't available yet."));
    }
    if super::chat_api::blocked_by_other(app, user, &c).map_err(internal)? {
        return Err(bad(NOT_FROM_YOU));
    }
    let members: Vec<i64> = app.store.chat_members(b.chat).map_err(internal)?.into_iter().map(|m| m.user_id).collect();
    if (members.len() > crate::calls::RING_UP_TO || c.kind == "channel") && app.calls.active(b.chat).is_none() {
        // Channels and large groups: nobody is rung, people join from the
        // conversation; the apps show that a meeting started.
        let (call, new) = app.calls.start(b.chat, user.id, &[user.id], b.video, crate::store::now()).map_err(internal)?;
        let now = crate::store::now();
        log(app, &call, |s| s.log_call(user.id, &call, new, now));
        if new {
            app.calls.announce_start(call.id, user.id, &members, json!({ "title": c.name, "video": b.video }), crate::store::now());
        }
        return Ok(json!({ "call": call_json(app, &call, user.id) }));
    }
    // In a group, whoever blocked the caller isn't rung either (and can join).
    let mut rung = Vec::new();
    for m in members {
        if m <= 0 || m == user.id || takes_calls(app, m, user.id)? {
            rung.push(m);
        }
    }
    let (call, new) = app.calls.start(b.chat, user.id, &rung, b.video, crate::store::now()).map_err(internal)?;
    let now = crate::store::now();
    log(app, &call, |s| {
        if !new {
            return s.log_call_joined(user.id, &call, now);
        }
        s.log_call(user.id, &call, true, now)?;
        call.ringing.iter().try_for_each(|r| s.log_call(*r, &call, false, 0))
    });
    if new {
        // Phones and closed tabs ring through Web Push.
        let who = name_of(user);
        let group = c.kind == "group" && !c.name.is_empty();
        let chat_name = c.name.clone();
        let title_for = move |de: bool| match (group, de) {
            (true, true) => format!("{who} ruft in „{chat_name}“ an"),
            (true, false) => format!("{who} is calling in “{chat_name}”"),
            (false, true) => format!("{who} ruft an"),
            (false, false) => format!("{who} is calling"),
        };
        let (app2, ringing, chat, id, video) = (app.clone(), call.ringing.clone(), call.chat, call.id, call.video);
        tokio::spawn(async move {
            for r in ringing {
                let msg = |de: bool| crate::webpush::Message {
                    title: title_for(de),
                    body: match (video, de) {
                        (true, true) => "Videoanruf".into(),
                        (true, false) => "Video call".into(),
                        (false, true) => "Anruf".into(),
                        (false, false) => "Call".into(),
                    },
                    url: format!("/meet/{chat}"),
                    tag: format!("call-{id}"),
                };
                crate::webpush::send(&app2, r, &msg).await;
            }
        });
    }
    Ok(json!({ "call": call_json(app, &call, user.id) }))
}

/// POST /call/join { call }
pub fn join(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    call_for(app, user, b.call)?;
    let c = app.calls.join(b.call, user.id, crate::store::now()).map_err(internal)?;
    log(app, &c, |s| s.log_call_joined(user.id, &c, crate::store::now()));
    Ok(json!({ "call": call_json(app, &c, user.id) }))
}

/// POST /call/invite { call, emails } — someone in a call rings for more
/// people of the organisation (also people outside the call's conversation).
pub async fn invite(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        call: i64,
        emails: Vec<String>,
    }
    let b: B = parse(body)?;
    let c = app.calls.call(b.call).ok_or_else(|| bad("The call has ended."))?;
    if !c.members.contains(&user.id) {
        return Err(not_found());
    }
    app.calls.set_ring_seconds(app.meet().ring_seconds);
    let mut people = Vec::new();
    for e in b.emails.iter().map(|e| e.trim()).filter(|e| !e.is_empty()).take(crate::calls::MAX_IN_CALL) {
        let u = if e.contains('@') { app.store.user_for_login(e).map_err(internal)? } else { None };
        match u.filter(|u| u.kind == "user" && u.enabled) {
            Some(u) if people.contains(&u.id) => {}
            Some(u) if !takes_calls(app, u.id, user.id)? => return Err(bad(NOT_FROM_YOU)),
            Some(u) => people.push(u.id),
            None if crate::federation::is_external(app, e).map_err(internal)? => return Err(bad(format!("{e} is in another organisation; calls with people from other organisations aren't available yet."))),
            None => return Err(bad(format!("There is no account for {e}."))),
        }
    }
    let room = room_of(app, &c);
    let chat = app.store.chat(c.chat).map_err(internal)?;
    // What the ringing window shows: the meeting's or the group's name.
    let title = room.as_ref().map(|r| r.1.clone()).or_else(|| chat.as_ref().filter(|x| x.kind != "direct").map(|x| x.name.clone())).unwrap_or_default();
    let mut data = json!({ "video": c.video, "title": title });
    if let Some((token, _)) = &room {
        data["room"] = json!(token);
    }
    let (call, new) = app.calls.invite(b.call, user.id, &people, data, crate::store::now()).map_err(internal)?;
    log(app, &call, |s| new.iter().try_for_each(|r| s.log_call(*r, &call, false, 0)));
    let (app2, who, id, video) = (app.clone(), name_of(user), call.id, call.video);
    let url = match &room {
        Some((token, _)) => format!("/meet/join/{token}"),
        None => format!("/meet/{}", call.chat),
    };
    tokio::spawn(async move {
        for r in new {
            let msg = |de: bool| crate::webpush::Message {
                title: if de { format!("{who} ruft an") } else { format!("{who} is calling") },
                body: match (video, de) {
                    (true, true) => "Videoanruf".into(),
                    (true, false) => "Video call".into(),
                    (false, true) => "Anruf".into(),
                    (false, false) => "Call".into(),
                },
                url: url.clone(),
                tag: format!("call-{id}"),
            };
            crate::webpush::send(&app2, r, &msg).await;
        }
    });
    Ok(json!({ "call": call_json(app, &call, user.id) }))
}

/// POST /call/decline { call }
pub fn decline(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    call_for(app, user, b.call)?;
    if let Some(c) = app.calls.call(b.call) {
        log(app, &c, |s| s.log_call_declined(user.id, &c));
    }
    app.calls.decline(b.call, user.id, crate::store::now());
    Ok(json!({ "ok": true }))
}

/// POST /call/leave { call }
pub fn leave(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    let Some(c) = app.calls.call(b.call) else { return Ok(json!({ "ok": true })) };
    let l = app.calls.leave(b.call, user.id, crate::store::now());
    note_missed(app, &c, &l.missed);
    log_left(app, &c, Some(user.id), &l);
    Ok(json!({ "ok": true, "ended": l.ended }))
}

/// POST /call/remove { call, user } — the organizer takes someone out of
/// the call (Teams: "Remove from meeting").
pub fn remove(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        call: i64,
        user: i64,
    }
    let b: B = parse(body)?;
    let c = call_for(app, user, b.call)?;
    let main = if c.parent != 0 { app.calls.call(c.parent).unwrap_or_else(|| c.clone()) } else { c.clone() };
    if !is_host(app, user, &main) {
        return Err((StatusCode::FORBIDDEN, "Only the organizer can remove people.".into()));
    }
    let (c, l) = app.calls.remove_person(b.call, user.id, b.user, crate::store::now()).map_err(internal)?;
    log_left(app, &c, Some(b.user), &l);
    Ok(json!({ "ok": true }))
}

/// GET /call/attendance?call= — who came and went (Teams' attendance
/// report), also for a day after the call ended.
pub fn attendance(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = query_param(query, "call").and_then(|v| v.parse().ok()).ok_or_else(|| bad("call missing"))?;
    let list = app.calls.attendance(id);
    if list.is_empty() {
        return Err(not_found());
    }
    // Only someone who was in it (or is in its conversation) sees it.
    if !list.iter().any(|a| a.user == user.id) {
        call_for(app, user, id)?;
    }
    let rows: Vec<Value> = list
        .iter()
        .map(|a| {
            let p = person(app, a.user, user.id).unwrap_or_else(|| json!({ "id": a.user, "name": "", "email": "" }));
            json!({ "id": a.user, "name": p["name"], "email": p["email"], "joined": a.joined, "left": a.left })
        })
        .collect();
    Ok(json!({ "call": id, "attendance": rows }))
}

/// POST /call/signal { call, to, data } — a WebRTC message for someone in
/// the call.
pub fn signal(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    signal_from(app, user.id, body)
}

pub(crate) fn signal_from(app: &Shared, from: i64, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        call: i64,
        to: i64,
        data: Value,
    }
    if body.len() > crate::calls::MAX_SIGNAL {
        return Err(bad("too large"));
    }
    let b: B = parse(body)?;
    if crate::calls::weight(&b.data) > 4 * crate::calls::MAX_SIGNAL {
        return Err(bad("too large"));
    }
    let data = b.data.clone();
    app.calls.relay(b.call, from, b.to, b.data, crate::store::now()).map_err(internal)?;
    crate::turn::heard(from, &data);
    Ok(json!({ "ok": true }))
}

/// GET /call/wait?after= — messages about calls, waiting up to 25 seconds.
pub async fn wait(app: &Shared, user: &User, query: &str) -> ApiResult {
    wait_for(app, user.id, query).await
}

/// Messages for someone (account or guest) about calls; `after=-1` returns
/// the counter and the calls ringing now. `watch=1`: a client only watching
/// for calls in the background, which doesn't count as being in a call.
pub(crate) async fn wait_for(app: &Shared, id: i64, query: &str) -> ApiResult {
    let after: i64 = query_param(query, "after").and_then(|v| v.parse().ok()).unwrap_or(-1);
    let present = id < 0 || query_param(query, "watch") != Some("1");
    let (list, seq, ended) = if after < 0 { app.calls.poll_as(id, i64::MAX, crate::store::now(), present) } else { app.calls.wait_as(id, after, Duration::from_secs(25), present).await };
    for (c, l) in &ended {
        note_missed(app, c, &l.missed);
        log_left(app, c, None, l);
    }
    // A call ringing right now, for a window opened while it rings.
    let ringing: Vec<Value> = if after < 0 { app.calls.ringing_for(id).iter().map(|c| call_json(app, c, id)).collect() } else { Vec::new() };
    let from: Vec<Value> = list
        .iter()
        .map(|s| {
            let mut v = serde_json::to_value(s).unwrap_or_default();
            if s.kind == "ring" || s.kind == "joined" || s.kind == "started" {
                let p = person(app, s.from, id).unwrap_or_default();
                v["name"] = p["name"].clone();
                // The caller's picture in the call windows of the apps, and
                // the picture on the tile of who joined.
                v["email"] = p["email"].clone();
                if s.kind != "joined" {
                    v["avatar"] = json!(if s.from > 0 { app.store.avatar_updated(s.from).ok().flatten() } else { None });
                }
            }
            if s.kind == "moved" {
                let people: Vec<Value> = s.data["members"].as_array().map(|a| a.iter().filter_map(|m| m.as_i64().and_then(|m| person(app, m, id))).collect()).unwrap_or_default();
                v["data"]["members"] = Value::Array(people);
            }
            v
        })
        .collect();
    Ok(json!({ "signals": from, "seq": seq, "ringing": ringing }))
}

/// GET /call?chat= — the call running in a conversation.
pub fn active(app: &Shared, user: &User, query: &str) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).ok_or_else(|| bad("chat missing"))?;
    app.store.chat_joined(chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    Ok(json!({ "call": app.calls.active(chat).map(|c| call_json(app, &c, user.id)) }))
}

/// GET /call/history?before= — one's calls, newest first, with the other
/// people of each conversation.
pub fn history(app: &Shared, user: &User, query: &str) -> ApiResult {
    let before = query_param(query, "before").and_then(|v| v.parse().ok());
    let list = app.store.call_history(user.id, before, 50).map_err(internal)?;
    let mut chats: std::collections::HashMap<i64, Value> = std::collections::HashMap::new();
    let mut out = Vec::new();
    for e in &list {
        let with = chats
            .entry(e.chat_id)
            .or_insert_with(|| {
                let c = app.store.chat(e.chat_id).ok().flatten();
                let people: Vec<Value> = app
                    .store
                    .chat_members(e.chat_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| m.user_id != user.id)
                    .take(6)
                    .map(|m| json!({ "userId": m.user_id, "name": m.name, "email": m.email }))
                    .collect();
                json!({ "kind": c.as_ref().map(|c| c.kind.as_str()).unwrap_or(""), "name": c.map(|c| c.name).unwrap_or_default(), "people": people })
            })
            .clone();
        let mut v = json!(e);
        v["chat"] = with;
        out.push(v);
    }
    Ok(json!({ "calls": out, "more": list.len() == 50 }))
}

/// POST /call/history/delete { id? } — removes one entry, or all of them.
pub fn forget(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        id: Option<i64>,
    }
    let b: B = parse(body)?;
    app.store.forget_calls(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /call/speeddial — the people one keeps for quick calls.
pub fn speed_dial(app: &Shared, user: &User) -> ApiResult {
    let people: Vec<Value> = app
        .store
        .speed_dial(user.id)
        .map_err(internal)?
        .into_iter()
        .map(|email| {
            let u = app.store.user_for_login(&email).ok().flatten();
            json!({ "email": email, "name": u.as_ref().map(|u| u.name.clone()).unwrap_or_default(), "userId": u.map(|u| u.id).unwrap_or(0) })
        })
        .collect();
    Ok(json!({ "people": people }))
}

/// POST /call/speeddial { email, on } — adds someone to speed dial or takes
/// them off.
pub fn set_speed_dial(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        email: String,
        on: bool,
    }
    let b: B = parse(body)?;
    if b.on && !app.store.user_for_login(b.email.trim()).ok().flatten().is_some_and(|u| u.enabled && u.kind == "user") {
        return Err(bad(format!("There is no account for {}.", b.email.trim())));
    }
    app.store.set_speed_dial(user.id, &b.email, b.on).map_err(internal)?;
    speed_dial(app, user)
}
