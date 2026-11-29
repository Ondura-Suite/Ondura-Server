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

/// The call, if the caller is in its conversation.
fn call_for(app: &Shared, user: &User, id: i64) -> Result<crate::calls::Call, (StatusCode, String)> {
    let c = app.calls.call(id).ok_or_else(|| bad("The call has ended."))?;
    app.store.chat_joined(c.chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    Ok(c)
}

/// Name and address of someone in a call (guests have no address).
fn person(app: &Shared, id: i64) -> Option<Value> {
    if id < 0 {
        return app.calls.guest_name(id).map(|n| json!({ "id": id, "name": n, "email": "", "guest": true }));
    }
    app.store.user(id).ok().flatten().map(|u| json!({ "id": u.id, "name": name_of(&u), "email": u.email }))
}

/// The call with names, for the web app.
pub(crate) fn call_json(app: &Shared, c: &crate::calls::Call) -> Value {
    json!({
        "id": c.id, "chat": c.chat, "video": c.video, "started": c.started, "startedBy": c.started_by,
        "members": c.members.iter().filter_map(|m| person(app, *m)).collect::<Vec<_>>(),
        "ringing": c.ringing.iter().filter_map(|m| person(app, *m)).collect::<Vec<_>>(),
        "lobby": app.calls.lobby(c.chat).iter().filter_map(|m| person(app, *m)).collect::<Vec<_>>(),
    })
}

/// Bell notices for people a call rang for without an answer.
pub(crate) fn note_missed(app: &Shared, c: &crate::calls::Call, missed: &[i64]) {
    let Some(by) = app.store.user(c.started_by).ok().flatten() else { return };
    let chat = app.store.chat(c.chat).ok().flatten().map(|x| x.name).unwrap_or_default();
    for m in missed {
        let _ = app.store.add_activity(*m, (by.id, &name_of(&by)), "call_missed", &chat, "", &format!("/meet/{}", c.chat));
    }
}

/// GET /call/ice — STUN/TURN servers for the browser.
pub fn ice(app: &Shared) -> ApiResult {
    Ok(json!({ "iceServers": app.ice().ice_servers() }))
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
    let c = app.store.chat(b.chat).map_err(internal)?.ok_or_else(not_found)?;
    app.store.chat_joined(b.chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    let members: Vec<i64> = app.store.chat_members(b.chat).map_err(internal)?.into_iter().map(|m| m.user_id).collect();
    if (members.len() > crate::calls::MAX_IN_CALL || c.kind == "channel") && app.calls.active(b.chat).is_none() {
        // Channels and large groups: nobody is rung, people join from the conversation.
        let (call, _) = app.calls.start(b.chat, user.id, &[user.id], b.video, crate::store::now()).map_err(|e| bad(e.to_string()))?;
        return Ok(json!({ "call": call_json(app, &call) }));
    }
    let (call, new) = app.calls.start(b.chat, user.id, &members, b.video, crate::store::now()).map_err(|e| bad(e.to_string()))?;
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
    Ok(json!({ "call": call_json(app, &call) }))
}

/// POST /call/join { call }
pub fn join(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    call_for(app, user, b.call)?;
    let c = app.calls.join(b.call, user.id, crate::store::now()).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "call": call_json(app, &c) }))
}

/// POST /call/decline { call }
pub fn decline(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    call_for(app, user, b.call)?;
    app.calls.decline(b.call, user.id, crate::store::now());
    Ok(json!({ "ok": true }))
}

/// POST /call/leave { call }
pub fn leave(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CallRef = parse(body)?;
    let Some(c) = app.calls.call(b.call) else { return Ok(json!({ "ok": true })) };
    let l = app.calls.leave(b.call, user.id, crate::store::now());
    note_missed(app, &c, &l.missed);
    Ok(json!({ "ok": true, "ended": l.ended }))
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
    app.calls.relay(b.call, from, b.to, b.data, crate::store::now()).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// GET /call/wait?after= — messages about calls, waiting up to 25 seconds.
pub async fn wait(app: &Shared, user: &User, query: &str) -> ApiResult {
    wait_for(app, user.id, query).await
}

/// Messages for someone (account or guest) about calls; `after=-1` returns
/// the counter and the calls ringing now.
pub(crate) async fn wait_for(app: &Shared, id: i64, query: &str) -> ApiResult {
    let after: i64 = query_param(query, "after").and_then(|v| v.parse().ok()).unwrap_or(-1);
    let (list, seq, ended) = if after < 0 { app.calls.poll(id, i64::MAX, crate::store::now()) } else { app.calls.wait(id, after, Duration::from_secs(25)).await };
    for (c, l) in &ended {
        note_missed(app, c, &l.missed);
    }
    // A call ringing right now, for a window opened while it rings.
    let ringing: Vec<Value> = if after < 0 { app.calls.ringing_for(id).iter().map(|c| call_json(app, c)).collect() } else { Vec::new() };
    let from: Vec<Value> = list
        .iter()
        .map(|s| {
            let mut v = serde_json::to_value(s).unwrap_or_default();
            if s.kind == "ring" || s.kind == "joined" {
                v["name"] = person(app, s.from).map(|p| p["name"].clone()).unwrap_or_default();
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
    Ok(json!({ "call": app.calls.active(chat).map(|c| call_json(app, &c)) }))
}
