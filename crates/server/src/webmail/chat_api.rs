//! Chat in the web app (see [`crate::chat`]).

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use super::drive_api::not_stored;
use super::mail_api::query_param;
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::filestore::New;
use crate::store::{User, UserSettings};

/// The caller's conversation and when they joined it (404 for others).
fn joined(app: &Shared, user: &User, chat: i64) -> Result<(crate::chat::Chat, i64), (StatusCode, String)> {
    let c = app.store.chat(chat).map_err(internal)?.ok_or_else(not_found)?;
    if c.kind == "channel" {
        app.store.sync_channels(user.id).map_err(internal)?;
    }
    let j = app.store.chat_joined(chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    Ok((c, j))
}

/// The caller's conversation to write in: refused where the other person
/// blocked them (one-to-one chats).
fn writable(app: &Shared, user: &User, chat: i64) -> Result<crate::chat::Chat, (StatusCode, String)> {
    let (c, _) = joined(app, user, chat)?;
    if blocked_by_other(app, user, &c).map_err(internal)? {
        return Err(bad("This person doesn't take messages from you."));
    }
    Ok(c)
}

/// A message the caller can see: in their conversation and not from before
/// they joined it (404 otherwise).
fn seen(app: &Shared, user: &User, m: &crate::chat::ChatMessage) -> Result<(), (StatusCode, String)> {
    let (_, joined_at) = joined(app, user, m.chat_id)?;
    if m.created < joined_at {
        return Err(not_found());
    }
    Ok(())
}

/// A message may answer another one of its conversation that the writer can
/// see: the start of that one shows in the answer.
fn answers(app: &Shared, user: &User, chat: i64, reply_to: Option<i64>) -> Result<(), (StatusCode, String)> {
    let Some(id) = reply_to else { return Ok(()) };
    match app.store.chat_message(id).map_err(internal)?.filter(|m| m.chat_id == chat) {
        Some(m) => seen(app, user, &m),
        None => Err(bad("The message you answer is not in this conversation.")),
    }
}

/// An account people can chat with.
fn person(app: &Shared, user: &User, email: &str) -> Result<User, (StatusCode, String)> {
    let email = email.trim();
    let other = if email.contains('@') { app.store.user_for_login(email).map_err(internal)? } else { None };
    match other.filter(|u| u.kind == "user" && u.enabled) {
        Some(u) if u.id == user.id => Err(bad("That's you.")),
        Some(u) => Ok(u),
        None if crate::federation::is_external(app, email).map_err(internal)? => Err(bad(format!("{email} is in another organisation; people from other organisations can only be in one-to-one conversations."))),
        None => Err(bad(format!("There is no account for {email}."))),
    }
}

/// Conversations with someone from another server do text only.
fn local_only(app: &Shared, chat: i64) -> Result<(), (StatusCode, String)> {
    match app.store.chat_fed_contact(chat).map_err(internal)? {
        Some(_) => Err(bad("This isn't available in conversations with people from other organisations.")),
        None => Ok(()),
    }
}

/// The meeting link of a meeting's conversation.
fn meeting_json(app: &Shared, room: Option<&crate::meetings::MeetingRoom>) -> serde_json::Value {
    room.map_or_else(Default::default, |r| json!({ "url": super::meet_api::link(app, r), "token": r.token, "title": r.title }))
}

/// The person from another server in a conversation, as the web app shows
/// them.
fn external_json(contact: Option<&crate::federation::Contact>) -> serde_json::Value {
    contact.map_or_else(Default::default, |c| json!({ "address": c.address, "name": c.name, "state": c.state, "domain": c.address.rsplit_once('@').map(|(_, d)| d).unwrap_or(""), "id": -c.id }))
}

/// GET /chats — the caller's conversations, unread messages and the change
/// counter for /chat/wait.
pub fn list(app: &Shared, user: &User) -> ApiResult {
    app.store.sync_channels(user.id).map_err(internal)?;
    let seq = app.store.chat_seq();
    let mut chats = app.store.chats_for(user.id).map_err(internal)?;
    // Their members count: whole sites are in their channels.
    let _room = crate::http::room_for_list(chats.iter().map(|c| 100 * c.members.len() as i64).sum()).map_err(internal)?;
    without_receipts(app, user, chats.iter_mut().flat_map(|c| c.members.iter_mut()).collect())?;
    let unread: i64 = chats.iter().map(|c| if c.marked_unread { 1 } else { c.unread }).sum();
    // Channels carry their site, meetings their link, conversations with
    // someone on another server who that is.
    let sites = app.store.channel_sites(user.id).map_err(internal)?;
    let meetings: Vec<i64> = chats.iter().filter(|c| c.chat.kind == "meeting").map(|c| c.chat.id).collect();
    let rooms = app.store.meeting_rooms_of_chats(&meetings).map_err(internal)?;
    let contacts: HashMap<i64, crate::federation::Contact> = app.store.fed_contacts(user.id).map_err(internal)?.into_iter().map(|c| (-c.id, c)).collect();
    let list: Vec<serde_json::Value> = chats
        .iter()
        .map(|c| {
            let mut v = serde_json::to_value(c).unwrap_or_default();
            if c.chat.kind == "channel" {
                v["site"] = sites.get(&c.chat.id).map_or_else(Default::default, |(id, name)| json!({ "id": id, "name": name }));
            }
            if c.chat.kind == "meeting" {
                v["meeting"] = meeting_json(app, rooms.get(&c.chat.id));
            }
            if let Some(m) = c.members.iter().find(|m| m.external) {
                v["external"] = external_json(contacts.get(&m.user_id));
            }
            v
        })
        .collect();
    Ok(json!({ "chats": list, "unread": unread, "seq": seq, "me": user.id, "rules": app.meet() }))
}

/// The caller's role in a channel's site.
fn channel_role(app: &Shared, user: &User, chat: i64) -> Result<crate::cloud::Role, (StatusCode, String)> {
    let site = app.store.channel_site(chat).map_err(internal)?.ok_or_else(not_found)?;
    app.store.site_role(site, user.id).map_err(internal)?.ok_or_else(not_found)
}

/// GET /site/channels?site= — a site's channels.
pub fn site_channels(app: &Shared, user: &User, query: &str) -> ApiResult {
    let site: i64 = query_param(query, "site").and_then(|v| v.parse().ok()).ok_or_else(|| bad("site missing"))?;
    app.store.site_role(site, user.id).map_err(internal)?.ok_or_else(not_found)?;
    app.store.sync_channels(user.id).map_err(internal)?;
    let mine = app.store.chats_for(user.id).map_err(internal)?;
    let list: Vec<serde_json::Value> = app
        .store
        .site_channels(site)
        .map_err(internal)?
        .into_iter()
        .map(|(id, name)| {
            let s = mine.iter().find(|c| c.chat.id == id);
            json!({ "id": id, "name": name, "unread": s.map_or(0, |c| c.unread), "last": s.and_then(|c| c.last.clone()) })
        })
        .collect();
    Ok(json!({ "channels": list }))
}

/// POST /site/channel { site, name } — site editors and owners.
pub fn create_channel(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        name: String,
    }
    let b: B = parse(body)?;
    let role = app.store.site_role(b.site, user.id).map_err(internal)?.ok_or_else(not_found)?;
    if !role.can_write() {
        return Err((StatusCode::FORBIDDEN, "Only editors of the site add channels.".into()));
    }
    let id = app.store.create_site_channel(b.site, user.id, &b.name).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /site/channel/delete { chat } — site owners.
pub fn delete_channel(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    if !matches!(channel_role(app, user, b.chat)?, crate::cloud::Role::Owner) {
        return Err((StatusCode::FORBIDDEN, "Only owners of the site delete channels.".into()));
    }
    app.store.delete_chat(b.chat).map_err(internal)?;
    let _ = std::fs::remove_dir_all(files_dir(app, b.chat));
    Ok(json!({ "ok": true }))
}

/// GET /chat/unread — just the number, for the badge.
pub fn unread(app: &Shared, user: &User) -> ApiResult {
    let seq = app.store.chat_seq();
    Ok(json!({ "unread": app.store.chat_unread(user.id).map_err(internal)?, "seq": seq }))
}

/// GET /chat/wait?seq= — returns when something changed in the caller's
/// conversations (or after 25 s).
pub async fn wait(app: &Shared, user: &User, query: &str) -> ApiResult {
    let seen = query_param(query, "seq").and_then(|v| v.parse().ok()).unwrap_or(-1);
    Ok(json!({ "seq": app.store.chat_wait(user.id, seen, Duration::from_secs(25)).await }))
}

/// POST /chat { email } for a one-to-one conversation, or { emails, name }
/// for a group.
pub async fn open(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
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
        // Someone on another Ondura server (see `federation`).
        Some(e) if app.store.user_for_login(e.trim()).map_err(internal)?.is_none() && crate::federation::is_external(app, &e).map_err(internal)? => crate::federation::open_chat(app, user, &e).await.map_err(internal)?,
        Some(e) => {
            let other = person(app, user, &e)?;
            app.store.direct_chat(user.id, other.id).map_err(internal)?
        }
        None => {
            let mut ids = Vec::new();
            let max = app.meet().max_group as usize;
            for e in b.emails.iter().filter(|e| !e.trim().is_empty()).take(crate::chat::MAX_MEMBERS) {
                ids.push(person(app, user, e)?.id);
            }
            if ids.len() + 1 > max {
                return Err(bad(format!("A group can have at most {max} people on this server.")));
            }
            app.store.group_chat(&b.name, user.id, &ids).map_err(internal)?
        }
    };
    // Opening a hidden conversation brings it back into the list.
    app.store.unhide_chat(id, user.id).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// GET /chat?id=&before= — a conversation with its newest (or older)
/// messages.
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id = query_param(query, "id").and_then(|v| v.parse().ok()).ok_or_else(|| bad("id missing"))?;
    let before = query_param(query, "before").and_then(|v| v.parse().ok()).unwrap_or(0);
    let (chat, joined_at) = joined(app, user, id)?;
    // Channels page by posts (Teams): the posts with the newest activity and
    // all their replies; `cursor` (or `before`) continues with older ones.
    let (mut messages, more, cursor) = if chat.kind == "channel" {
        let from = query_param(query, "cursor").and_then(|v| v.parse().ok()).unwrap_or(before);
        let (ids, next) = app.store.channel_page(id, joined_at, from, 20).map_err(internal)?;
        (app.store.chat_messages_by_id(id, &ids).map_err(internal)?, next.is_some(), json!(next))
    } else {
        let m = app.store.chat_messages(id, joined_at, before, 50).map_err(internal)?;
        let more = m.len() == 50;
        (m, more, serde_json::Value::Null)
    };
    app.store.fill_polls(user.id, &mut messages).map_err(internal)?;
    app.store.fill_saved(user.id, &mut messages).map_err(internal)?;
    let mut members = app.store.chat_members(id).map_err(internal)?;
    without_receipts(app, user, members.iter_mut().collect())?;
    let meeting = if chat.kind == "meeting" { meeting_json(app, app.store.meeting_room_of_chat(id).map_err(internal)?.as_ref()) } else { serde_json::Value::Null };
    let contact = app.store.chat_fed_contact(id).map_err(internal)?;
    // Pinned messages from before someone joined stay hidden from them.
    let picture = app.store.chat_picture(id).map_err(internal)?;
    let pins: Vec<serde_json::Value> = app
        .store
        .chat_pins(id)
        .map_err(internal)?
        .into_iter()
        .filter(|(m, ..)| m.created >= joined_at)
        .map(|(m, by, at)| json!({ "message": m, "by": by, "at": at }))
        .collect();
    Ok(json!({ "chat": chat, "members": members, "messages": messages, "more": more, "cursor": cursor, "external": external_json(contact.as_ref()), "meeting": meeting, "pins": pins, "picture": picture, "scheduled": app.store.scheduled_chat(user.id, id).map_err(internal)? }))
}

/// With read receipts off, nobody sees how far the others have read.
/// Someone who turned read receipts off neither shows how far they read nor
/// sees it of others (like Teams).
fn without_receipts(app: &Shared, user: &User, members: Vec<&mut crate::chat::ChatMember>) -> Result<(), (StatusCode, String)> {
    let shown = app.meet().read_receipts && receipts_on(app, user.id)?;
    let mut off = std::collections::HashSet::new();
    if shown {
        let mut people: Vec<i64> = members.iter().map(|m| m.user_id).filter(|u| *u > 0).collect();
        people.sort_unstable();
        people.dedup();
        off = app.store.without_receipts(&people).map_err(internal)?;
    }
    for m in members.into_iter().filter(|m| m.user_id != user.id) {
        if !shown || off.contains(&m.user_id) {
            m.last_read = 0;
        }
    }
    Ok(())
}

fn receipts_on(app: &Shared, user: i64) -> Result<bool, (StatusCode, String)> {
    Ok(app.store.settings(user).map_err(internal)?.meet.read_receipts)
}

/// In a one-to-one chat: the other person blocked `user`. (Someone on another
/// server blocks there; what that means here is in their contact.)
pub(super) fn blocked_by_other(app: &Shared, user: &User, chat: &crate::chat::Chat) -> anyhow::Result<bool> {
    if chat.kind == "direct" {
        for m in app.store.chat_members(chat.id)?.iter().filter(|m| m.user_id != user.id && !m.external) {
            if app.store.settings(m.user_id)?.meet.blocked.contains(&user.id) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// POST /chat/block { email, block } — block or unblock someone.
pub fn block(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        email: String,
        block: bool,
    }
    let b: B = parse(body)?;
    let other = person(app, user, &b.email)?;
    if other.id == user.id {
        return Err(bad("You can't block yourself."));
    }
    let change = |s: &mut UserSettings| {
        s.meet.blocked.retain(|i| *i != other.id);
        if b.block {
            s.meet.blocked.push(other.id);
        }
        Ok(())
    };
    app.store.change_settings(user.id, change).map_err(internal)?;
    Ok(json!({ "ok": true, "blocked": b.block }))
}

/// The people one blocked, for Settings > Privacy.
pub fn blocked_people(app: &Shared, user: &User) -> serde_json::Value {
    let ids = app.store.settings(user.id).map(|s| s.meet.blocked).unwrap_or_default();
    json!(ids.iter().filter_map(|i| app.store.user(*i).ok().flatten()).map(|u| json!({ "id": u.id, "name": u.name, "email": u.email })).collect::<Vec<_>>())
}

#[derive(Deserialize)]
struct ChatRef {
    chat: i64,
}

/// POST /chat/message { chat, body, reply_to? }
pub fn post(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        body: String,
        #[serde(default)]
        reply_to: Option<i64>,
        /// The body is formatted text (see `chat::plain`).
        #[serde(default)]
        fmt: bool,
        /// 1 important, 2 urgent.
        #[serde(default)]
        importance: i64,
    }
    let b: B = parse(body)?;
    writable(app, user, b.chat)?;
    answers(app, user, b.chat, b.reply_to)?;
    let ext = app.store.chat_fed_contact(b.chat).map_err(internal)?;
    if let Some(c) = &ext {
        crate::federation::before_post(app, user, c).map_err(internal)?;
    }
    // Other servers get plain text.
    let (text, fmt, importance) = if ext.is_some() { (crate::chat::plain(&b.body, b.fmt), false, 0) } else { (b.body.clone(), b.fmt, b.importance) };
    let o = crate::chat::SendOpts { reply_to: b.reply_to, fmt, importance, ..Default::default() };
    let m = app.store.post_chat(b.chat, user.id, &text, o).map_err(internal)?;
    if let Some(c) = &ext {
        crate::federation::sent(app, user, c, &m).map_err(internal)?;
    }
    note_mentions(app, user, b.chat, &text, fmt, m.id);
    if let Some(r) = b.reply_to {
        note_reply(app, user, r, &text, fmt, m.id);
    }
    Ok(json!({ "message": m }))
}

/// The conversation's name for a notice (empty for one-to-one chats, which
/// the reader names by the person).
fn notice_chat(app: &Shared, chat: i64) -> String {
    app.store.chat(chat).ok().flatten().map(|c| c.name).unwrap_or_default()
}

/// Whether someone still is in a conversation: who left hears no more of it.
fn is_in(app: &Shared, chat: i64, user: i64) -> bool {
    app.store.chat_joined(chat, user).is_ok_and(|j| j.is_some())
}

/// Puts a notice in the activity of the person whose message was answered
/// (Teams: "replied to your message").
fn note_reply(app: &Shared, user: &User, reply_to: i64, text: &str, fmt: bool, msg: i64) {
    let Ok(Some(orig)) = app.store.chat_message(reply_to) else { return };
    if orig.user_id == user.id || orig.deleted || !is_in(app, orig.chat_id, orig.user_id) {
        return;
    }
    let detail: String = crate::chat::plain(text, fmt).chars().take(200).collect();
    let by = crate::activity::display_name(user);
    let _ = app.store.add_activity(orig.user_id, (user.id, &by), "chat_reply", &notice_chat(app, orig.chat_id), &detail, &format!("/meet/{}?msg={msg}", orig.chat_id));
}

/// Puts a notice in the bell of everyone a group message mentions.
fn note_mentions(app: &Shared, user: &User, chat: i64, text: &str, fmt: bool, msg: i64) {
    if !text.contains('@') {
        return;
    }
    let Ok(Some(c)) = app.store.chat(chat) else { return };
    if c.kind == "direct" {
        return;
    }
    let by = crate::activity::display_name(user);
    let detail: String = crate::chat::plain(text, fmt).chars().take(200).collect();
    let people: Vec<i64> = app.store.chat_members(chat).unwrap_or_default().into_iter().filter(|m| crate::chat::mentions(text, &m.name, &m.email)).map(|m| m.user_id).collect();
    if let Err(e) = app.store.add_activity_for(&people, (user.id, &by), "chat_mention", &c.name, &detail, &format!("/meet/{chat}?msg={msg}")) {
        tracing::warn!("telling people of a message that mentions them: {e:#}");
    }
}

/// Where a conversation's files are kept.
fn files_dir(app: &Shared, chat: i64) -> std::path::PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir).join("chat-files").join(chat.to_string())
}

/// Puts the contents of a file in their place once its message is there;
/// without them there is no message either.
fn keep_file(app: &Shared, chat: i64, message: i64, file: i64, new: &mut New) -> Result<(), (StatusCode, String)> {
    new.put(&files_dir(app, chat).join(file.to_string())).map_err(|e| {
        let _ = app.store.edit_chat_message(message, None);
        not_stored(e.into())
    })
}

/// POST /chat/file?chat=&name=&text= — send the request body as a file.
pub fn upload(app: &Shared, user: &User, query: &str, headers: &axum::http::HeaderMap, body: &Bytes) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).ok_or_else(|| bad("chat missing"))?;
    let name = query_param(query, "name").map(super::mail_api::decode).unwrap_or_default();
    let text = query_param(query, "text").map(super::mail_api::decode).unwrap_or_default();
    let fmt = query_param(query, "fmt").is_some_and(|v| v == "1");
    let importance = query_param(query, "importance").and_then(|v| v.parse().ok()).unwrap_or(0);
    writable(app, user, chat)?;
    local_only(app, chat)?;
    let rules = app.meet();
    if !rules.allow_files {
        return Err((StatusCode::FORBIDDEN, "Files can't be sent in chats on this server.".into()));
    }
    if body.is_empty() || body.len() > rules.max_file() {
        return Err(bad(format!("Files can be up to {} MB.", rules.max_file_mb)));
    }
    crate::antivirus::check_file(app, &user.email, &name, body).map_err(|m| (axum::http::StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let ct = headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).unwrap_or("application/octet-stream");
    let o = crate::chat::SendOpts { fmt, importance, ..Default::default() };
    let mut new = New::of(&files_dir(app, chat), body).map_err(|e| not_stored(e.into()))?;
    let (m, fid) = app.store.post_chat_file_with(chat, user.id, &name, ct, body.len() as i64, &text, o).map_err(internal)?;
    keep_file(app, chat, m.id, fid, &mut new)?;
    note_mentions(app, user, chat, &text, fmt, m.id);
    Ok(json!({ "message": m }))
}

/// GET /chat/file/<id> — for people in the conversation. Pictures and PDFs
/// open in the browser (sandboxed), anything else downloads.
pub fn download(app: &Shared, user: &User, id: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Ok(id) = id.parse::<i64>() else { return nf() };
    let Ok(Some((chat, message, name, ct))) = app.store.chat_file(id) else { return nf() };
    // Files sent before someone joined stay hidden from them, like the messages.
    let Ok(Some(m)) = app.store.chat_message(message) else { return nf() };
    if m.chat_id != chat || seen(app, user, &m).is_err() {
        return nf();
    }
    let Some(mut r) = crate::filebody::answer(&files_dir(app, chat).join(id.to_string())) else { return nf() };
    let ct = ct.to_ascii_lowercase();
    let inline = matches!(ct.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf");
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(if inline { &ct } else { "application/octet-stream" }).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    let safe: String = name.chars().filter(|c| c.is_ascii() && !c.is_ascii_control() && *c != '"' && *c != '\\').collect();
    let star: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    if let Ok(v) = HeaderValue::from_str(&format!("{}; filename=\"{safe}\"; filename*=UTF-8''{star}", if inline { "inline" } else { "attachment" })) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'; img-src 'self'; style-src 'unsafe-inline'"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    r
}

/// GET /chat/thumb/<id> — a small version of a picture for the conversation
/// and the Photos tab, for the same people as the file. The file itself where
/// a small one makes no sense (see [`crate::thumbs::chat_preview`]).
pub async fn thumb(app: &Shared, user: &User, id: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    let full = download(app, user, id);
    if !full.status().is_success() {
        return full;
    }
    let Some((chat, _, _, ct)) = id.parse().ok().and_then(|id| app.store.chat_file(id).ok().flatten()) else { return full };
    let Some((path, ct)) = crate::thumbs::chat_preview(app, &files_dir(app, chat).join(id), &ct.to_ascii_lowercase()).await else { return full };
    let Some(mut small) = crate::filebody::answer(&path) else { return full };
    let h = small.headers_mut();
    for name in ["content-security-policy", "x-content-type-options", "cache-control"] {
        if let Some(v) = full.headers().get(name) {
            h.insert(name, v.clone());
        }
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    small
}

/// GET /chat/files?chat=&pictures=1&before= — everything sent as a file in
/// a conversation (the Files tab), or the pictures and GIFs (the Photos
/// tab), newest first, 100 at a time.
pub fn files(app: &Shared, user: &User, query: &str) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).ok_or_else(|| bad("chat missing"))?;
    let pictures = query_param(query, "pictures").is_some_and(|v| v == "1" || v == "true");
    let before = query_param(query, "before").and_then(|v| v.parse().ok()).unwrap_or(0);
    let (_, joined_at) = joined(app, user, chat)?;
    let list = app.store.chat_files_of(chat, joined_at, pictures, before, 100).map_err(internal)?;
    let more = list.len() == 100;
    Ok(json!({ "files": list, "more": more }))
}

/// Ask GIPHY (with the server's key) for GIFs.
async fn giphy(app: &Shared, path: &str, params: &str) -> Result<serde_json::Value, (StatusCode, String)> {
    let g = app.gifs();
    if !g.search() {
        return Err(not_found());
    }
    let url = format!("https://api.giphy.com/v1/gifs/{path}?api_key={}&rating={}&{params}", g.giphy_key, g.rating);
    let body = crate::fetch::get_bytes(&url, 2 * 1024 * 1024, "application/json").await.map_err(|e| (StatusCode::BAD_GATEWAY, format!("GIPHY: {e}")))?;
    serde_json::from_slice(&body).map_err(|_| (StatusCode::BAD_GATEWAY, "GIPHY sent something unexpected.".to_string()))
}

/// GET /chat/gif/search?q=&offset=&lang= — GIFs for a search (trending
/// ones without one), as ids the apps load through /chat/gif/preview/.
pub async fn gif_search(app: &Shared, query: &str) -> ApiResult {
    let g = app.gifs();
    if !g.enabled {
        return Ok(json!({ "enabled": false, "search": false, "gifs": [] }));
    }
    if !g.search() {
        return Ok(json!({ "enabled": true, "search": false, "gifs": [] }));
    }
    let q: String = query_param(query, "q").map(super::mail_api::decode).unwrap_or_default().trim().chars().take(50).collect();
    let offset: u32 = query_param(query, "offset").and_then(|v| v.parse().ok()).unwrap_or(0).min(4999);
    let lang: String = query_param(query, "lang").unwrap_or("en").chars().filter(|c| c.is_ascii_alphabetic()).take(2).collect();
    let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let v = if q.is_empty() { giphy(app, "trending", &format!("limit=24&offset={offset}")).await? } else { giphy(app, "search", &format!("q={enc}&limit=24&offset={offset}&lang={lang}")).await? };
    let gifs: Vec<serde_json::Value> = v["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let id = x["id"].as_str().filter(|id| crate::chat::is_gif_id(id))?;
                    let img = &x["images"]["fixed_width"];
                    let n = |k: &str| img[k].as_str().and_then(|v| v.parse::<u32>().ok()).unwrap_or(200);
                    Some(json!({ "id": id, "title": x["title"].as_str().unwrap_or(""), "width": n("width"), "height": n("height") }))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "enabled": true, "search": true, "gifs": gifs, "next": offset + 24 }))
}

/// GET /chat/gif/preview/<id> — a small GIF from GIPHY, fetched by the
/// server so the apps don't connect there.
pub async fn gif_preview(app: &Shared, id: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;
    if !app.gifs().search() || !crate::chat::is_gif_id(id) {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    match crate::fetch::get_bytes(&format!("https://media.giphy.com/media/{id}/200w.gif"), 4 * 1024 * 1024, "image/gif").await {
        Ok(data) if data.starts_with(b"GIF8") => {
            let mut r = data.into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/gif"));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=604800"));
            h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
            r
        }
        _ => (StatusCode::BAD_GATEWAY, "Not available").into_response(),
    }
}

/// POST /chat/gif { chat, id, title, text } — send a GIF from GIPHY: the
/// server fetches it and sends it as a picture.
pub async fn gif_send(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        text: String,
    }
    let b: B = parse(body)?;
    writable(app, user, b.chat)?;
    local_only(app, b.chat)?;
    let rules = app.meet();
    if !rules.allow_files {
        return Err((StatusCode::FORBIDDEN, "Files can't be sent in chats on this server.".into()));
    }
    if !app.gifs().search() || !crate::chat::is_gif_id(&b.id) {
        return Err(not_found());
    }
    let mut data = crate::fetch::get_bytes(&format!("https://media.giphy.com/media/{}/giphy-downsized.gif", b.id), rules.max_file(), "image/gif").await;
    if data.as_ref().map_or(true, |d| !d.starts_with(b"GIF8")) {
        data = crate::fetch::get_bytes(&format!("https://media.giphy.com/media/{}/200.gif", b.id), rules.max_file(), "image/gif").await;
    }
    let data = data.ok().filter(|d| d.starts_with(b"GIF8")).ok_or_else(|| (StatusCode::BAD_GATEWAY, "The GIF could not be fetched from GIPHY.".to_string()))?;
    let title: String = b.title.trim().chars().filter(|c| !c.is_control() && !"/\\:*?\"<>|".contains(*c)).take(60).collect();
    let name = format!("{}.gif", if title.is_empty() { "GIF" } else { title.as_str() });
    let mut new = New::of(&files_dir(app, b.chat), &data).map_err(|e| not_stored(e.into()))?;
    let (m, fid) = app.store.post_chat_file(b.chat, user.id, &name, "image/gif", data.len() as i64, &b.text).map_err(internal)?;
    keep_file(app, b.chat, m.id, fid, &mut new)?;
    note_mentions(app, user, b.chat, &b.text, false, m.id);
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
        #[serde(default)]
        fmt: Option<bool>,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    joined(app, user, m.chat_id)?;
    if m.user_id != user.id {
        return Err((StatusCode::FORBIDDEN, "Only its author can change a message.".into()));
    }
    let ext = app.store.chat_fed_contact(m.chat_id).map_err(internal)?;
    let (text, fmt) = if ext.is_some() { (crate::chat::plain(&b.body, b.fmt.unwrap_or(false)), Some(false)) } else { (b.body.clone(), b.fmt) };
    if m.deleted {
        return Err(bad("This message was already deleted."));
    }
    // The server's rules (Admin Center → Settings → Meet) hold for every client.
    if let Some(why) = app.meet().refuse(delete, m.created, crate::store::now()) {
        return Err((StatusCode::FORBIDDEN, why));
    }
    // A deleted message keeps its file for an hour, so its author can undo.
    app.store.edit_chat_message_fmt(m.id, (!delete).then_some(text.as_str()), fmt).map_err(internal)?;
    if let Some(c) = ext {
        crate::federation::edited(app, user, &c, m.id, (!delete).then_some(text.trim_end())).map_err(internal)?;
    }
    Ok(json!({ "ok": true, "undoSecs": crate::chat::UNDO_DELETE_SECS }))
}

/// POST /chat/message/restore { id } — its author takes a deletion back
/// within an hour (not in conversations with other organisations, where the
/// deletion has already gone out).
pub fn restore(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    joined(app, user, m.chat_id)?;
    local_only(app, m.chat_id)?;
    if m.user_id != user.id {
        return Err((StatusCode::FORBIDDEN, "Only its author can bring a message back.".into()));
    }
    if !app.store.restore_chat_message(m.id).map_err(internal)? {
        return Err(bad("This message can no longer be brought back."));
    }
    Ok(json!({ "ok": true }))
}

/// Wipe deleted messages past their undo time and remove their files.
pub fn purge_deleted(app: &Shared) {
    loop {
        let (files, more) = match app.store.purge_deleted_chat_messages() {
            Ok(done) => done,
            Err(e) => return tracing::warn!("purging deleted chat messages failed: {e:#}"),
        };
        for (chat, f) in files {
            let path = files_dir(app, chat).join(f.to_string());
            crate::thumbs::forget_chat_preview(&path);
            let _ = std::fs::remove_file(path);
        }
        if !more {
            return;
        }
    }
}

/// POST /chat/save { id, on } — keep a message in one's saved list.
pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        on: bool,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    seen(app, user, &m)?;
    app.store.save_chat_message(m.id, m.chat_id, user.id, b.on && !m.deleted).map_err(internal)?;
    Ok(json!({ "saved": b.on && !m.deleted }))
}

/// GET /chat/saved — the caller's saved messages with their conversation.
pub fn saved(app: &Shared, user: &User) -> ApiResult {
    let messages = app.store.saved_chat_messages(user.id).map_err(internal)?;
    let mut chats: HashMap<i64, (Option<crate::chat::Chat>, Vec<crate::chat::ChatMember>)> = HashMap::new();
    for (m, _) in &messages {
        if let std::collections::hash_map::Entry::Vacant(new) = chats.entry(m.chat_id) {
            new.insert((app.store.chat(m.chat_id).map_err(internal)?, app.store.chat_members(m.chat_id).map_err(internal)?));
        }
    }
    let list: Vec<serde_json::Value> = messages
        .into_iter()
        .map(|(mut m, at)| {
            m.saved = true;
            let chat = chats.get(&m.chat_id).and_then(|(c, members)| c.as_ref().map(|c| (c, members))).map(|(c, members)| {
                // The people a title is made of, and who wrote the message.
                let title = if c.name.is_empty() { 20 } else { 0 };
                let members: Vec<serde_json::Value> =
                    members.iter().enumerate().filter(|(i, x)| *i < title || x.user_id == m.user_id).map(|(_, x)| json!({ "userId": x.user_id, "name": x.name, "email": x.email })).collect();
                json!({ "id": c.id, "kind": c.kind, "name": c.name, "members": members })
            });
            json!({ "message": m, "chat": chat, "savedAt": at })
        })
        .collect();
    Ok(json!({ "saved": list }))
}

/// POST /chat/pin { id, on } — pin a message at the top of its conversation
/// for everyone in it (up to three).
pub fn pin(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        on: bool,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, joined_at) = joined(app, user, m.chat_id)?;
    if m.deleted || m.created < joined_at {
        return Err(not_found());
    }
    app.store.pin_chat_message(m.id, m.chat_id, user.id, b.on).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/forward { id, chats: [id], emails: [address], comment, fmt }
/// — pass a message on to other conversations (made for addresses without
/// one), each with the comment above it. A file travels along as a copy.
pub fn forward(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        chats: Vec<i64>,
        #[serde(default)]
        emails: Vec<String>,
        #[serde(default)]
        comment: String,
        #[serde(default)]
        fmt: bool,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (src, joined_at) = joined(app, user, m.chat_id)?;
    if m.deleted || m.created < joined_at || m.poll.is_some() {
        return Err(not_found());
    }
    if b.comment.len() > crate::chat::MAX_BODY {
        return Err(bad("The message is too long."));
    }
    let mut targets: Vec<i64> = Vec::new();
    for c in b.chats.iter().take(20) {
        writable(app, user, *c)?;
        targets.push(*c);
    }
    for e in b.emails.iter().filter(|e| !e.trim().is_empty()).take(20) {
        let other = person(app, user, e)?;
        let c = app.store.direct_chat(user.id, other.id).map_err(internal)?;
        writable(app, user, c)?;
        targets.push(c);
    }
    targets.sort_unstable();
    targets.dedup();
    if targets.is_empty() {
        return Err(bad("Pick where to forward the message."));
    }
    // A forwarded message passes on what it forwarded.
    let (author, created, text, fmt) = match &m.forward {
        Some(f) => (f["author"].as_str().unwrap_or("").to_string(), f["created"].as_i64().unwrap_or(m.created), f["text"].as_str().unwrap_or("").to_string(), f["fmt"].as_bool().unwrap_or(false)),
        None => (m.author.clone(), m.created, m.body.clone(), m.fmt),
    };
    let chat_name = if src.kind == "direct" { String::new() } else { src.name.clone() };
    let fwd = json!({ "author": author, "created": created, "chat": chat_name, "text": text, "fmt": fmt });
    let mut sent = Vec::new();
    for c in targets {
        local_only(app, c)?;
        app.store.unhide_chat(c, user.id).map_err(internal)?;
        let o = crate::chat::SendOpts { fmt: b.fmt, forward: Some(fwd.clone()), ..Default::default() };
        let out = match &m.file {
            Some(f) => {
                let there = files_dir(app, m.chat_id).join(f.id.to_string());
                let mut new = New::like(&files_dir(app, c), &there).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { not_found() } else { not_stored(e.into()) })?;
                let (nm, fid) = app.store.post_chat_file_with(c, user.id, &f.name, &f.content_type, f.size, &b.comment, o).map_err(internal)?;
                keep_file(app, c, nm.id, fid, &mut new)?;
                nm
            }
            None => app.store.post_chat(c, user.id, &b.comment, o).map_err(internal)?,
        };
        note_mentions(app, user, c, &b.comment, b.fmt, out.id);
        sent.push(json!({ "chat": c, "id": out.id }));
    }
    Ok(json!({ "sent": sent }))
}

/// POST /chat/read { chat }
pub fn read(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    joined(app, user, b.chat)?;
    if app.store.mark_chat_read(b.chat, user.id).map_err(internal)? && app.meet().read_receipts && receipts_on(app, user.id)? {
        // The others see that it was read.
        app.calls.tell(&member_ids(app, b.chat), b.chat, user.id, "read", json!({}), crate::store::now());
    }
    Ok(json!({ "ok": true }))
}

fn member_ids(app: &Shared, chat: i64) -> Vec<i64> {
    app.store.chat_members(chat).unwrap_or_default().into_iter().map(|m| m.user_id).collect()
}

/// POST /chat/typing { chat } — tells the others someone is writing.
pub fn typing(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if !app.meet().typing || blocked_by_other(app, user, &chat).map_err(internal)? {
        return Ok(json!({ "ok": true }));
    }
    app.calls.tell(&member_ids(app, b.chat), b.chat, user.id, "typing", json!({ "name": crate::activity::display_name(user) }), crate::store::now());
    Ok(json!({ "ok": true }))
}

/// POST /chat/poll { chat, question, options, multi?, anon? } — ask a poll.
pub fn poll(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        question: String,
        options: Vec<String>,
        #[serde(default)]
        multi: bool,
        #[serde(default)]
        anon: bool,
    }
    let b: B = parse(body)?;
    writable(app, user, b.chat)?;
    if !app.meet().allow_polls {
        return Err((StatusCode::FORBIDDEN, "Polls are turned off on this server.".into()));
    }
    local_only(app, b.chat)?;
    let mut m = vec![app.store.post_chat_poll(b.chat, user.id, &b.question, &b.options, b.multi, b.anon).map_err(internal)?];
    app.store.fill_polls(user.id, &mut m).map_err(internal)?;
    Ok(json!({ "message": m.remove(0) }))
}

/// POST /chat/vote { id, choices } — vote (an empty list takes the vote
/// back); POST /chat/poll/close { id } — the poll's author ends it.
pub fn vote(app: &Shared, user: &User, body: &Bytes, close: bool) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        choices: Vec<usize>,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.filter(|m| !m.deleted).ok_or_else(not_found)?;
    seen(app, user, &m)?;
    if close {
        if m.user_id != user.id {
            return Err((axum::http::StatusCode::FORBIDDEN, "Only who asked can end the poll.".into()));
        }
        app.store.close_chat_poll(b.id).map_err(internal)?;
    } else {
        app.store.vote_chat_poll(b.id, user.id, &b.choices).map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
}

/// POST /chat/react { id, emoji } — give or take back a reaction.
pub fn react(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        emoji: String,
    }
    let b: B = parse(body)?;
    let m = app.store.chat_message(b.id).map_err(internal)?.filter(|m| !m.deleted).ok_or_else(not_found)?;
    seen(app, user, &m)?;
    local_only(app, m.chat_id)?;
    let on = app.store.toggle_chat_reaction(b.id, user.id, &b.emoji).map_err(internal)?;
    // Teams: "reacted to your message" in the author's activity.
    if on && m.user_id != user.id && !m.deleted && is_in(app, m.chat_id, m.user_id) {
        let text: String = crate::chat::plain(&m.body, m.fmt).chars().take(160).collect();
        let by = crate::activity::display_name(user);
        let _ = app.store.add_activity(m.user_id, (user.id, &by), "chat_reaction", &notice_chat(app, m.chat_id), &format!("{} {text}", b.emoji), &format!("/meet/{}?msg={}", m.chat_id, m.id));
    }
    Ok(json!({ "on": on }))
}

/// POST /chat/member { chat, email } — anyone in a group adds people.
pub fn add_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        email: String,
        /// How much of the history they see (Teams: "Include chat
        /// history"): `none`, `all` or a number of days.
        #[serde(default)]
        history: Option<serde_json::Value>,
    }
    let b: B = parse(body)?;
    let (chat, own) = joined(app, user, b.chat)?;
    if chat.kind != "group" && chat.kind != "meeting" {
        return Err(bad("People are added to group conversations; start a group instead."));
    }
    let other = person(app, user, &b.email)?;
    let now = crate::store::now();
    // Nobody passes on more of it than they see themselves.
    let from = match &b.history {
        Some(serde_json::Value::String(s)) if s == "all" => own,
        Some(serde_json::Value::Number(n)) => n.as_i64().map_or(now, |days| (now - days.clamp(0, 36_500) * 86_400).max(own)),
        _ => now,
    };
    app.store.add_chat_member_from(chat.id, other.id, from, app.meet().max_group as usize).map_err(internal)?;
    let mut members = app.store.chat_members(chat.id).map_err(internal)?;
    without_receipts(app, user, members.iter_mut().collect())?;
    Ok(json!({ "members": members }))
}

/// POST /chat/member/remove { chat, user } — take someone out of a group
/// (any member can, like Teams).
pub fn remove_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        user: i64,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind != "group" {
        return Err(bad("Only people in group conversations can be removed."));
    }
    if b.user == user.id {
        return Err(bad("Leave the conversation instead."));
    }
    let members = app.store.chat_members(chat.id).map_err(internal)?;
    if !members.iter().any(|m| m.user_id == b.user) {
        return Err(not_found());
    }
    app.store.leave_chat(chat.id, b.user).map_err(internal)?;
    let mut members = app.store.chat_members(chat.id).map_err(internal)?;
    without_receipts(app, user, members.iter_mut().collect())?;
    Ok(json!({ "members": members }))
}

/// POST /chat/picture { chat, picture } — a group's picture as a data URL
/// (a small JPEG, PNG or WebP; empty removes it).
pub fn picture(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        #[serde(default)]
        picture: String,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind != "group" && chat.kind != "meeting" {
        return Err(bad("Only group conversations have a picture."));
    }
    let p = b.picture.trim();
    if !p.is_empty() && !["data:image/jpeg;base64,", "data:image/png;base64,", "data:image/webp;base64,"].iter().any(|x| p.starts_with(x)) {
        return Err(bad("The picture must be a JPEG, PNG or WebP image."));
    }
    app.store.set_chat_picture(chat.id, p).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/schedule { chat, body, fmt, importance, reply_to?, at } — send
/// a message later (Teams: "Schedule message").
pub fn schedule(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        body: String,
        #[serde(default)]
        fmt: bool,
        #[serde(default)]
        importance: i64,
        #[serde(default)]
        reply_to: Option<i64>,
        at: i64,
    }
    let b: B = parse(body)?;
    if !app.meet().schedule_send {
        return Err(bad("Scheduled messages are off on this server."));
    }
    writable(app, user, b.chat)?;
    local_only(app, b.chat)?;
    answers(app, user, b.chat, b.reply_to)?;
    let now = crate::store::now();
    if b.at < now + 30 || b.at > now + 366 * 86_400 {
        return Err(bad("Choose a time in the future (within a year)."));
    }
    if b.body.trim().is_empty() || b.body.len() > crate::chat::MAX_BODY {
        return Err(bad("The message is empty or too long."));
    }
    let s = crate::chat::Scheduled { id: 0, chat_id: b.chat, user_id: user.id, body: b.body, fmt: b.fmt, importance: b.importance.clamp(0, 2), reply_to: b.reply_to.unwrap_or(0), at: b.at };
    let id = app.store.schedule_chat(&s).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// GET /chat/scheduled?chat= — the caller's waiting messages.
pub fn scheduled(app: &Shared, user: &User, query: &str) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).unwrap_or(0);
    Ok(json!({ "scheduled": app.store.scheduled_chat(user.id, chat).map_err(internal)? }))
}

/// POST /chat/scheduled { id, at } — move a waiting message (`at` 0
/// deletes it; `now` sends it right away).
pub fn reschedule(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        at: i64,
        #[serde(default)]
        now: bool,
    }
    let b: B = parse(body)?;
    let at = if b.now { crate::store::now() } else { b.at };
    if !app.store.reschedule_chat(b.id, user.id, at).map_err(internal)? {
        return Err(not_found());
    }
    if b.now {
        send_scheduled(app);
    }
    Ok(json!({ "ok": true }))
}

/// Sends the scheduled messages whose time has come (scheduler, every 30 s).
pub fn send_scheduled(app: &Shared) {
    let due = match app.store.due_scheduled(crate::store::now()) {
        Ok(d) => d,
        Err(e) => return tracing::warn!("scheduled chat messages: {e:#}"),
    };
    for s in due {
        match crate::services::held("sending a scheduled chat message", || send_one_scheduled(app, &s)) {
            Some(Ok(true)) => {}
            // Not sent, and it won't be: it leaves the queue.
            Some(Ok(false)) | None => {
                let _ = app.store.reschedule_chat(s.id, s.user_id, 0);
            }
            // The database can't tell: it stays for the next run.
            Some(Err(e)) => tracing::warn!("a scheduled chat message waits: {e:#}"),
        }
    }
}

/// Posts a message that waited; `false`: it can't be posted any more.
fn send_one_scheduled(app: &Shared, s: &crate::chat::Scheduled) -> anyhow::Result<bool> {
    // Still in the conversation?
    if app.store.chat_joined(s.chat_id, s.user_id)?.is_none() {
        return Ok(false);
    }
    let Some(user) = app.store.user(s.user_id)?.filter(|u| u.enabled) else { return Ok(false) };
    // Blocked in the meantime: the message isn't delivered.
    match writable(app, &user, s.chat_id) {
        Ok(_) => {}
        Err((code, why)) if code.is_server_error() => anyhow::bail!("{why}"),
        Err(_) => return Ok(false),
    }
    let reply_to = (s.reply_to > 0).then_some(s.reply_to);
    let o = crate::chat::SendOpts { reply_to, fmt: s.fmt, importance: s.importance, waiting: Some(s.id), ..Default::default() };
    match app.store.post_chat(s.chat_id, s.user_id, &s.body, o) {
        Ok(m) => note_mentions(app, &user, s.chat_id, &s.body, s.fmt, m.id),
        Err(e) if crate::db::failed(&e) => return Err(e),
        Err(e) => {
            tracing::warn!("sending a scheduled chat message failed: {e:#}");
            return Ok(false);
        }
    }
    Ok(true)
}

/// GET /chat/preview?url= — a link's title, text and picture (Open Graph),
/// fetched by the server so the apps don't contact the site; cached a day.
pub async fn preview(app: &Shared, query: &str) -> ApiResult {
    let url = query_param(query, "url").map(super::mail_api::decode).unwrap_or_default();
    if !app.meet().link_previews || !(url.starts_with("https://") || url.starts_with("http://")) || url.len() > 2000 {
        return Ok(json!({}));
    }
    if let Ok(Some(d)) = app.store.link_preview(&url, 86_400) {
        return Ok(serde_json::from_str(&d).unwrap_or_else(|_| json!({})));
    }
    let v = fetch_preview(&url).await.unwrap_or_else(|_| json!({}));
    let _ = app.store.set_link_preview(&url, &v.to_string());
    Ok(v)
}

async fn fetch_preview(url: &str) -> anyhow::Result<serde_json::Value> {
    let page = crate::fetch::get_start(url, 256 * 1024, "text/html").await?;
    let html = String::from_utf8_lossy(&page);
    let head = html.split("</head>").next().unwrap_or(&html);
    let p = link_meta(head, url);
    if p.title.is_empty() {
        return Ok(json!({}));
    }
    let mut image = String::new();
    if !p.image.is_empty()
        && let Ok(data) = crate::fetch::get_bytes(&p.image, 400 * 1024, "image/*").await
        && let Some(kind) = image_kind(&data)
    {
        use base64::Engine;
        image = format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(&data));
    }
    Ok(json!({ "url": url, "title": p.title, "description": p.description, "site": p.site, "image": image }))
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct LinkMeta {
    pub title: String,
    pub description: String,
    pub site: String,
    pub image: String,
}

/// Title, description, site name and picture from a page's head.
pub(crate) fn link_meta(head: &str, url: &str) -> LinkMeta {
    let attr = |tag: &str, name: &str| -> Option<String> {
        let lower = tag.to_ascii_lowercase();
        let at = lower.find(&format!("{name}="))? + name.len() + 1;
        let rest = &tag[at..];
        let (q, rest) = match rest.chars().next()? {
            c @ ('"' | '\'') => (c, &rest[1..]),
            _ => (' ', rest),
        };
        let end = rest.find(|c: char| c == q || (q == ' ' && c == '>')).unwrap_or(rest.len());
        Some(unescape_html(&rest[..end]))
    };
    let mut m = LinkMeta::default();
    let lower = head.to_ascii_lowercase();
    let mut i = 0;
    while let Some(off) = lower[i..].find("<meta") {
        let start = i + off;
        let end = lower[start..].find('>').map(|e| start + e).unwrap_or(lower.len());
        let tag = &head[start..end];
        i = end;
        let key = attr(tag, "property").or_else(|| attr(tag, "name")).unwrap_or_default().to_ascii_lowercase();
        let Some(content) = attr(tag, "content") else { continue };
        let content = content.trim().to_string();
        match key.as_str() {
            "og:title" | "twitter:title" if m.title.is_empty() => m.title = content,
            "og:description" | "twitter:description" | "description" if m.description.is_empty() => m.description = content,
            "og:site_name" if m.site.is_empty() => m.site = content,
            "og:image" | "og:image:url" | "twitter:image" if m.image.is_empty() => m.image = content,
            _ => {}
        }
    }
    if m.title.is_empty()
        && let Some(a) = lower.find("<title")
        && let Some(b) = lower[a..].find('>')
        && let Some(c) = lower[a + b..].find("</title")
    {
        m.title = unescape_html(head[a + b + 1..a + b + c].trim());
    }
    // A picture given relative to the page.
    if m.image.starts_with("//") {
        m.image = format!("https:{}", m.image);
    } else if m.image.starts_with('/')
        && let Some(origin) = url.find("://").and_then(|p| url[p + 3..].find('/').map(|q| &url[..p + 3 + q]).or(Some(url)))
    {
        m.image = format!("{origin}{}", m.image);
    } else if !m.image.is_empty() && !m.image.starts_with("http") {
        m.image.clear();
    }
    if m.site.is_empty() {
        m.site = url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").trim_start_matches("www.").to_string();
    }
    m.title = m.title.chars().take(200).collect();
    m.description = m.description.chars().take(300).collect();
    m.site = m.site.chars().take(100).collect();
    m
}

fn unescape_html(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#39;", "'").replace("&#x27;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ").replace("&amp;", "&")
}

/// The picture formats a preview may carry, by their first bytes.
fn image_kind(d: &[u8]) -> Option<&'static str> {
    if d.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if d.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if d.starts_with(b"GIF8") {
        Some("image/gif")
    } else if d.len() > 12 && &d[..4] == b"RIFF" && &d[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// POST /chat/leave { chat }
pub fn leave(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind == "channel" {
        return Err(bad("Channels belong to the site; leave the site to leave them."));
    }
    app.store.leave_chat(b.chat, user.id).map_err(internal)?;
    // The last one out takes the files with them.
    if app.store.chat(b.chat).map_err(internal)?.is_none() {
        let _ = std::fs::remove_dir_all(files_dir(app, b.chat));
    }
    Ok(json!({ "ok": true }))
}

/// POST /chat/settings { chat, pinned?, muted?, unread?, hidden? } — how a
/// conversation shows in the caller's own list.
pub fn settings(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        pinned: Option<bool>,
        muted: Option<bool>,
        unread: Option<bool>,
        hidden: Option<bool>,
        /// Mark unread from this message on.
        #[serde(default, rename = "unreadFrom")]
        unread_from: Option<i64>,
        /// 0 all notifications, 1 only mentions.
        notify: Option<i64>,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if let Some(from) = b.unread_from {
        app.store.unread_from(chat.id, user.id, from).map_err(internal)?;
        return Ok(json!({ "ok": true }));
    }
    if b.hidden == Some(true) && chat.kind == "channel" {
        return Err(bad("Channels belong to the site; leave the site to leave them."));
    }
    app.store.set_chat_prefs(chat.id, user.id, crate::chat::ChatPrefs { pinned: b.pinned, muted: b.muted, unread: b.unread, hidden: b.hidden, notify: b.notify }).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/clear { chat } — delete the conversation for the caller: its
/// messages so far are gone for them and it leaves their list until someone
/// writes again (the others keep everything).
pub fn clear(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ChatRef = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    if chat.kind == "channel" {
        return Err(bad("Channels belong to the site; leave the site to leave them."));
    }
    app.store.clear_chat_for(chat.id, user.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /chat/rename { chat, name } — groups, and channels by site editors.
pub fn rename(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        name: String,
    }
    let b: B = parse(body)?;
    let (chat, _) = joined(app, user, b.chat)?;
    match chat.kind.as_str() {
        "group" | "meeting" => {}
        "channel" if channel_role(app, user, chat.id)?.can_write() => {}
        "channel" => return Err((StatusCode::FORBIDDEN, "Only editors of the site rename channels.".into())),
        _ => return Err(bad("Only group conversations have a name.")),
    }
    app.store.rename_chat(chat.id, &b.name).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /federation/lookup?address= — someone on another Ondura server.
pub async fn fed_lookup(app: &Shared, user: &User, query: &str) -> ApiResult {
    let address = query_param(query, "address").map(super::mail_api::decode).unwrap_or_default();
    crate::federation::lookup(app, user, &address).await.map_err(internal)
}

/// GET /federation/contacts — the people from other servers the caller
/// knows, with the state of each.
pub fn fed_contacts(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "contacts": app.store.fed_contacts(user.id).map_err(internal)?, "enabled": crate::federation::enabled(app) }))
}

/// POST /federation/contact { address, action } — accept, block or unblock.
pub fn fed_contact(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        address: String,
        action: String,
    }
    let b: B = parse(body)?;
    crate::federation::contact_action(app, user, &b.address, &b.action).map_err(internal)
}

/// GET /chat/notes?chat= — a meeting's shared notes (Teams: "Notes").
pub fn notes(app: &Shared, user: &User, query: &str) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).ok_or_else(|| bad("chat missing"))?;
    app.store.chat_joined(chat, user.id).map_err(internal)?.ok_or_else(not_found)?;
    let (text, updated, by) = app.store.chat_notes(chat).map_err(internal)?;
    Ok(json!({ "text": text, "updated": updated, "by": by }))
}

/// POST /chat/notes { chat, text, base } — saves the notes; `base` is the
/// `updated` they were read at, so two people don't overwrite each other.
pub fn set_notes(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        chat: i64,
        text: String,
        #[serde(default)]
        base: Option<i64>,
    }
    let b: B = parse(body)?;
    writable(app, user, b.chat)?;
    if b.text.len() > 200_000 {
        return Err(bad("The notes are too long."));
    }
    let name = crate::activity::display_name(user);
    match app.store.save_chat_notes(b.chat, &b.text, &name, b.base).map_err(internal)? {
        Some(at) => Ok(json!({ "text": b.text, "updated": at, "by": name })),
        None => {
            let (text, updated, by) = app.store.chat_notes(b.chat).map_err(internal)?;
            Ok(json!({ "conflict": true, "text": text, "updated": updated, "by": by }))
        }
    }
}
