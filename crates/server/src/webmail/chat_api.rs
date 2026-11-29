//! Chat in the web app (see [`crate::chat`]).

use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use super::mail_api::query_param;
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::store::User;

/// The caller's conversation and when they joined it (404 for others).
fn joined(app: &Shared, user: &User, chat: i64) -> Result<(crate::chat::Chat, i64), (StatusCode, String)> {
    let c = app.store.chat(chat).map_err(internal)?.ok_or_else(not_found)?;
    let j = app.store.chat_joined(chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    Ok((c, j))
}

/// An account people can chat with.
fn person(app: &Shared, user: &User, email: &str) -> Result<User, (StatusCode, String)> {
    let email = email.trim();
    let other = (email.contains('@')).then(|| app.store.user_for_login(email).ok().flatten()).flatten().filter(|u| u.kind == "user" && u.enabled);
    match other {
        Some(u) if u.id == user.id => Err(bad("That's you.")),
        Some(u) => Ok(u),
        None => Err(bad(format!("There is no account for {email}."))),
    }
}

/// GET /chats — the caller's conversations, unread messages and the change
/// counter for /chat/wait.
pub fn list(app: &Shared, user: &User) -> ApiResult {
    let seq = crate::chat::seq();
    let chats = app.store.chats_for(user.id).map_err(internal)?;
    let unread: i64 = chats.iter().map(|c| c.unread).sum();
    Ok(json!({ "chats": chats, "unread": unread, "seq": seq, "me": user.id }))
}

/// GET /chat/unread — just the number, for the badge.
pub fn unread(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "unread": app.store.chat_unread(user.id).map_err(internal)?, "seq": crate::chat::seq() }))
}

/// GET /chat/wait?seq= — returns when something changed (or after 25 s).
pub async fn wait(query: &str) -> ApiResult {
    let seen = query_param(query, "seq").and_then(|v| v.parse().ok()).unwrap_or(-1);
    Ok(json!({ "seq": crate::chat::wait(seen, Duration::from_secs(25)).await }))
}

/// POST /chat { email } for a one-to-one conversation, or { emails, name }
/// for a group.
pub fn open(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        email: Option<String>,
        #[serde(default)]
        emails: Vec<String>,
        #[serde(default)]
        name: String,
    }
    let b: B = parse(body)?;
    let id = match b.email {
        Some(e) => {
            let other = person(app, user, &e)?;
            app.store.direct_chat(user.id, other.id).map_err(|e| bad(e.to_string()))?
        }
        None => {
            let mut ids = Vec::new();
            for e in b.emails.iter().filter(|e| !e.trim().is_empty()).take(crate::chat::MAX_MEMBERS) {
                ids.push(person(app, user, e)?.id);
            }
            app.store.group_chat(&b.name, user.id, &ids).map_err(|e| bad(e.to_string()))?
        }
    };
    Ok(json!({ "id": id }))
}

/// GET /chat?id=&before= — a conversation with its newest (or older)
/// messages.
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id = query_param(query, "id").and_then(|v| v.parse().ok()).ok_or_else(|| bad("id missing"))?;
    let before = query_param(query, "before").and_then(|v| v.parse().ok()).unwrap_or(0);
    let (chat, joined_at) = joined(app, user, id)?;
    let messages = app.store.chat_messages(id, joined_at, before, 50).map_err(internal)?;
    Ok(json!({ "chat": chat, "members": app.store.chat_members(id).map_err(internal)?, "messages": messages, "more": messages.len() == 50 }))
}

#[derive(Deserialize)]
struct ChatRef {
    chat: i64,
}

/// POST /chat/message { chat, body }
pub fn post(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        body: String,
    }
    let b: B = parse(body)?;
    joined(app, user, b.chat)?;
    let m = app.store.post_chat_message(b.chat, user.id, &b.body).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "message": m }))
}

/// POST /chat/message/edit { id, body } and /chat/message/delete { id } —
/// the author only.
pub fn edit(app: &Shared, user: &User, body: &Bytes, delete: bool) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        body: String,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    joined(app, user, m.chat_id)?;
    if m.user_id != user.id {
        return Err((StatusCode::FORBIDDEN, "Only its author can change a message.".into()));
    }
    app.store.edit_chat_message(m.id, (!delete).then_some(b.body.as_str())).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/read { chat }
pub fn read(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    joined(app, user, b.chat)?;
    app.store.mark_chat_read(b.chat, user.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/member { chat, email } — anyone in a group adds people.
pub fn add_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        email: String,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind != "group" {
        return Err(bad("People are added to group conversations; start a group instead."));
    }
    let other = person(app, user, &b.email)?;
    app.store.add_chat_member(chat.id, other.id).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "members": app.store.chat_members(chat.id).map_err(internal)? }))
}

/// POST /chat/leave { chat }
pub fn leave(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    joined(app, user, b.chat)?;
    app.store.leave_chat(b.chat, user.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/rename { chat, name } — groups only.
pub fn rename(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        name: String,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind != "group" {
        return Err(bad("Only group conversations have a name."));
    }
    app.store.rename_chat(chat.id, &b.name).map_err(internal)?;
    Ok(json!({ "ok": true }))
}
