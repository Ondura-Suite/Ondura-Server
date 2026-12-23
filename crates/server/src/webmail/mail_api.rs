//! Mail endpoints: list, read, compose/send, draft, flag, move, delete.

use axum::body::Bytes;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use super::{bad, internal, not_found, own_item, parse, role_folder, ApiResult, WRITER};
use crate::app::Shared;
use crate::mime::{self, File, Outgoing};
use crate::model::{flags, ItemKind, Person};
use crate::smime::Cert;
use crate::smtp::submit;
use crate::store::{NewMail, User};

pub(crate) fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v)
}

/// A value of a query string.
pub(crate) fn decode(s: &str) -> String {
    crate::http::percent_decode(s, true)
}

fn person_json(p: &Person) -> Value {
    json!({ "name": p.name, "email": p.email })
}

fn flags_json(f: i64) -> Value {
    json!({
        "read": f & flags::READ != 0,
        "flagged": f & flags::FLAGGED != 0,
        "answered": f & flags::ANSWERED != 0,
        "draft": f & flags::DRAFT != 0,
    })
}

fn summary(item: &crate::store::Item) -> Value {
    json!({
        "id": item.id,
        "folder": item.folder_id,
        "subject": item.subject,
        "from": item.sender.as_ref().map(person_json),
        // The list names the first one; the message itself has them all.
        "to": item.recipients.to.iter().take(20).map(person_json).collect::<Vec<_>>(),
        "date": item.received,
        "preview": item.preview,
        "size": item.size,
        "hasAttachments": item.has_attachments,
        "flags": flags_json(item.flags),
        // The From domain passed DMARC (enforcing policy): its BIMI logo may show.
        "verified": item.flags & flags::SENDER_VERIFIED != 0,
        "categories": item.categories,
        "messageId": item.message_id,
        "inReplyTo": item.in_reply_to,
        "references": item.references,
    })
}

/// GET /messages?folder=<id>&offset=&limit=&search=
pub fn messages(app: &Shared, user: &User, query: &str) -> ApiResult {
    let offset: i64 = query_param(query, "offset").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: i64 = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(50).clamp(1, 200);
    let search = query_param(query, "search").map(decode).filter(|s| !s.trim().is_empty());

    if let Some(term) = search {
        let folders = app.store.folders(user.id).map_err(internal)?;
        let ids: Vec<i64> = folders.iter().filter(|f| matches!(f.class, crate::model::FolderClass::Mail)).map(|f| f.id).collect();
        let hits = app.store.search(user.id, &ids, &term, limit).map_err(internal)?;
        return Ok(json!({ "messages": hits.iter().map(summary).collect::<Vec<_>>(), "search": true }));
    }

    let folder: i64 = query_param(query, "folder").and_then(|v| v.parse().ok()).ok_or_else(|| bad("folder required"))?;
    // Confirm the folder belongs to the user.
    let owned = app.store.folder(folder).map_err(internal)?.filter(|f| f.user_id == user.id).is_some();
    if !owned {
        return Err(not_found());
    }
    // Focused Inbox: `view=focused` or `view=other` shows one half.
    let items = match query_param(query, "view") {
        Some("focused") => app.store.items_split(folder, false, offset, limit),
        Some("other") => app.store.items_split(folder, true, offset, limit),
        _ => app.store.items(folder, offset, limit),
    }
    .map_err(internal)?;
    Ok(json!({
        "messages": items.iter().map(summary).collect::<Vec<_>>(),
        "offset": offset,
        "limit": limit,
        "otherUnread": app.store.other_unread(folder).map_err(internal)?,
    }))
}

/// A message as it is stored, and room for reading it: what is in its parts
/// is in memory beside it.
pub(super) fn stored(app: &Shared, item: &crate::store::Item) -> Result<(Vec<u8>, crate::http::Taken), (StatusCode, String)> {
    let room = crate::http::Taken::of(item.size.saturating_mul(2)).ok_or_else(|| internal(crate::http::NoRoom.into()))?;
    Ok((app.store.mime(item.id).map_err(internal)?.unwrap_or_default(), room))
}

/// GET /message/<id>
pub fn message(app: &Shared, user: &User, id: &str, use_keys: bool) -> ApiResult {
    let id: i64 = id.parse().map_err(|_| not_found())?;
    let item = own_item(app, user, id)?;
    let (raw, _room) = stored(app, &item)?;
    let (raw, smime) = readable(app, user, &item, raw, use_keys);
    let (text, html) = mime::bodies(&raw);
    let attachments: Vec<Value> = mime::attachments(&raw)
        .iter()
        .filter(|a| !a.inline)
        .map(|a| json!({ "index": a.index, "name": a.name, "contentType": a.content_type, "size": a.size }))
        .collect();
    Ok(json!({
        "id": item.id,
        "folder": item.folder_id,
        "subject": item.subject,
        "from": item.sender.as_ref().map(person_json),
        "to": item.recipients.to.iter().map(person_json).collect::<Vec<_>>(),
        "cc": item.recipients.cc.iter().map(person_json).collect::<Vec<_>>(),
        "bcc": item.recipients.bcc.iter().map(person_json).collect::<Vec<_>>(),
        // Set when someone sent it on behalf of From.
        "onBehalfBy": mime::sender(&raw).filter(|s| item.sender.as_ref().is_none_or(|f| !f.email.eq_ignore_ascii_case(&s.email))).as_ref().map(person_json),
        "replyTo": item.recipients.reply_to.iter().map(person_json).collect::<Vec<_>>(),
        "date": item.received,
        "messageId": item.message_id,
        "messageClass": item.message_class,
        "flags": flags_json(item.flags),
        "categories": item.categories,
        "text": text,
        "html": html,
        "attachments": attachments,
        "smime": smime,
        "meeting": meeting_json(app, user, &item),
        "receipt": receipt_json(app, user, &item, &raw),
        "label": crate::labels::of_mail(&app.store, &raw).ok().flatten(),
    }))
}

/// Read receipts: the request to answer (someone asked for one and it isn't
/// answered yet) or, for one's own sent message, the receipts that came back.
fn receipt_json(app: &Shared, user: &User, item: &crate::store::Item, raw: &[u8]) -> Value {
    let Some(mid) = item.message_id.as_deref() else { return Value::Null };
    let own = app.store.send_as_addresses(user.id).unwrap_or_default();
    let mine = item.sender.as_ref().is_some_and(|p| own.iter().any(|a| a.eq_ignore_ascii_case(&p.email)));
    if mine {
        let got = app.store.receipts(user.id, mid).unwrap_or_default();
        return if got.is_empty() { Value::Null } else { json!({ "receipts": got }) };
    }
    let Some(to) = crate::mdn::requested(raw) else { return Value::Null };
    if item.flags & flags::DRAFT != 0 || app.store.mdn_answered(user.id, mid).unwrap_or(true) {
        return Value::Null;
    }
    // Asked automatically only when the receipt goes back to the sender.
    let to_sender = item.sender.as_ref().is_some_and(|p| p.email.eq_ignore_ascii_case(&to));
    json!({ "asked": to, "toSender": to_sender, "mode": app.store.settings(user.id).map(|s| s.read_receipts).unwrap_or_default() })
}

/// POST /message/receipt `{ id, send }` — answer a read receipt request:
/// send one, or record that none will be sent.
pub async fn answer_receipt(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        send: bool,
    }
    let b: B = parse(body)?;
    let item = own_item(app, user, b.id)?;
    let mid = item.message_id.clone().ok_or_else(|| bad("This message has no id."))?;
    let (raw, _room) = stored(app, &item)?;
    let to = crate::mdn::requested(&raw).ok_or_else(|| bad("No read receipt was asked for."))?;
    if app.store.mdn_answered(user.id, &mid).map_err(internal)? {
        return Ok(json!({ "ok": true }));
    }
    app.store.set_mdn_answered(user.id, &mid, b.send).map_err(internal)?;
    if b.send {
        let out = crate::mdn::build(&user.person(), &to, &raw, &item.subject, app.hostname());
        submit::send_generated(app, user, &out, false).await.map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
}

/// For a meeting message: what it is about and where the own calendar
/// stands, so the reader can answer right there.
fn meeting_json(app: &Shared, user: &User, item: &crate::store::Item) -> Value {
    if !item.message_class.starts_with("IPM.Schedule.Meeting") {
        return Value::Null;
    }
    let Some(ics) = item.data.as_deref() else { return Value::Null };
    let cal = crate::ical::parse(ics);
    let Some(e) = cal.events.first() else { return Value::Null };
    let own = crate::calendar::find_by_uid(app, user.id, &e.uid).ok().flatten().and_then(|i| i.event().map(|ev| (i.id, ev)));
    let lower = |r: crate::model::Response| serde_json::to_value(r).unwrap_or(Value::Null);
    // A reply names the answering attendee.
    let answer = (cal.method == "REPLY" || cal.method == "COUNTER" || cal.method == "DECLINECOUNTER")
        .then(|| {
            e.attendees.first().map(|a| {
                let mut p = a.person.clone();
                // Replies often carry only the address; the sender's name fills in.
                if p.name.is_empty()
                    && let Some(f) = item.sender.as_ref().filter(|f| f.email.eq_ignore_ascii_case(&p.email))
                {
                    p.name = f.name.clone();
                }
                json!({ "person": person_json(&p), "status": lower(a.status) })
            })
        })
        .flatten();
    json!({
        "method": cal.method,
        "uid": e.uid,
        "subject": e.subject,
        "location": e.location,
        "start": e.start,
        "end": e.end,
        "allDay": e.all_day,
        "recurring": e.recurrence.is_some(),
        "organizer": e.organizer.as_ref().map(person_json),
        "eventId": own.as_ref().map(|(id, _)| *id),
        "response": own.as_ref().map(|(_, ev)| lower(ev.response)),
        "cancelled": own.as_ref().is_some_and(|(_, ev)| ev.cancelled),
        // A newer version of the meeting already reached the calendar.
        "outdated": own.as_ref().is_some_and(|(_, ev)| ev.sequence > e.sequence),
        "answer": answer,
        // For a proposal: the meeting's time in the own calendar now.
        "current": own.as_ref().map(|(_, ev)| json!({ "start": ev.start, "end": ev.end })),
        "comment": if cal.method == "COUNTER" || cal.method == "DECLINECOUNTER" { e.body.clone() } else { String::new() },
        // How the organizer answered this proposal (`accepted`, `declined`).
        "proposalAnswer": if cal.method == "COUNTER" { app.store.proposal_answer(item.id).ok().flatten() } else { None },
    })
}

/// POST /message/meeting/propose { id, start, end, comment? } — propose
/// another time for the meeting request in a message.
pub async fn propose_meeting_time(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        start: i64,
        end: i64,
        #[serde(default)]
        comment: String,
    }
    let b: B = parse(body)?;
    let mail = own_item(app, user, b.id)?;
    if !mail.message_class.starts_with("IPM.Schedule.Meeting.Request") {
        return Err(bad("This message is not a meeting request."));
    }
    let event = crate::calendar::event_for_request(app, user, &mail).map_err(internal)?;
    crate::calendar::propose_time(app, user, event.id, b.start, b.end, &b.comment).await.map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /message/meeting/accept-proposal { id } — move the own meeting to
/// the time proposed in a message.
pub async fn accept_meeting_proposal(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let mail = own_item(app, user, b.id)?;
    let cal = mail.data.as_deref().map(crate::ical::parse).filter(|c| c.method == "COUNTER").ok_or_else(|| bad("This message is not a proposal."))?;
    let e = cal.events.into_iter().next().ok_or_else(|| bad("broken proposal"))?;
    crate::calendar::accept_proposal(app, user, &e.uid, e.start, e.end).await.map_err(internal)?;
    let _ = app.store.set_proposal_answer(mail.id, "accepted");
    Ok(json!({ "ok": true }))
}

/// POST /message/meeting/decline-proposal { id, comment? } — keep the own
/// meeting's time and tell the person who proposed another one.
pub async fn decline_meeting_proposal(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        comment: String,
    }
    let b: B = parse(body)?;
    let mail = own_item(app, user, b.id)?;
    let cal = mail.data.as_deref().map(crate::ical::parse).filter(|c| c.method == "COUNTER").ok_or_else(|| bad("This message is not a proposal."))?;
    let e = cal.events.into_iter().next().ok_or_else(|| bad("broken proposal"))?;
    // The proposal names its sender as the attendee; the mail's sender fills in.
    let mut proposer = e.attendees.first().map(|a| a.person.clone()).or_else(|| mail.sender.clone()).ok_or_else(|| bad("The proposal names nobody."))?;
    if proposer.name.is_empty()
        && let Some(f) = mail.sender.as_ref().filter(|f| f.email.eq_ignore_ascii_case(&proposer.email))
    {
        proposer.name = f.name.clone();
    }
    crate::calendar::decline_proposal(app, user, &e.uid, &proposer, &b.comment).await.map_err(internal)?;
    app.store.set_proposal_answer(mail.id, "declined").map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /message/meeting { id, response, comment?, send? } — answer the
/// meeting request in a message (`accepted`, `tentative`, `declined`).
pub async fn answer_meeting(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        response: String,
        #[serde(default)]
        comment: String,
        #[serde(default = "crate::serde_true")]
        send: bool,
    }
    let b: B = parse(body)?;
    let response = match b.response.as_str() {
        "accepted" => crate::model::Response::Accepted,
        "tentative" => crate::model::Response::Tentative,
        "declined" => crate::model::Response::Declined,
        _ => return Err(bad("invalid response")),
    };
    let mail = own_item(app, user, b.id)?;
    if !mail.message_class.starts_with("IPM.Schedule.Meeting.Request") {
        return Err(bad("This message is not a meeting request."));
    }
    let event = crate::calendar::event_for_request(app, user, &mail).map_err(internal)?;
    crate::calendar::respond(app, user, event.id, response, None, b.send, &b.comment).await.map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /message/meeting/remove { id } — take a cancelled meeting out of
/// the calendar.
pub fn remove_cancelled_meeting(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let mail = own_item(app, user, b.id)?;
    if !mail.message_class.starts_with("IPM.Schedule.Meeting.Canceled") {
        return Err(bad("This message is not a cancellation."));
    }
    let uid = mail.data.as_deref().map(crate::ical::parse).and_then(|c| c.events.into_iter().next()).map(|e| e.uid).ok_or_else(|| bad("broken cancellation"))?;
    if let Some(ev) = crate::calendar::find_by_uid(app, user.id, &uid).map_err(internal)? {
        app.store.delete_item(ev.id, WRITER).map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
}

/// POST /message/recall `{ id }` — take back a sent message from the
/// mailboxes here where it is still unread; a report goes to the inbox.
pub async fn recall(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let sent = own_item(app, user, b.id)?;
    let outcomes = crate::recall::recall(&app.store, user, &sent).map_err(internal)?;
    let de = app.store.settings(user.id).unwrap_or_default().language.as_deref().unwrap_or("en").starts_with("de");
    let (subject, text, html) = crate::recall::report(&sent.subject, &outcomes, de);
    let raw = crate::digest::message(app, user, &subject, &text, &html);
    if let Err(e) = crate::smtp::delivery::deliver(app, user.id, &raw, Default::default()).await {
        tracing::warn!("recall report for {} failed: {e:#}", user.email);
    }
    Ok(json!({ "results": outcomes }))
}

/// GET /quarantine — mail held for this mailbox.
pub fn quarantine(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "items": app.store.quarantine_list(Some(user.id), "").map_err(internal)?, "days": app.spam().quarantine_days.unwrap_or(crate::quarantine::DEFAULT_DAYS) }))
}

fn own_held(app: &Shared, user: &User, id: i64) -> Result<(crate::quarantine::Entry, Vec<u8>), (StatusCode, String)> {
    app.store.quarantine_entry(id).map_err(internal)?.filter(|(e, _)| e.user_id == user.id).ok_or_else(not_found)
}

/// GET /quarantine/<id> — a held message as plain text only (no HTML, no
/// pictures, no attachments opened).
pub fn quarantined(app: &Shared, user: &User, id: &str) -> ApiResult {
    let (e, raw) = own_held(app, user, id.parse().map_err(|_| not_found())?)?;
    let meta = mime::parse_meta(&raw);
    let (text, html) = mime::bodies(&raw);
    let text = text.or_else(|| html.as_deref().map(mime::html_to_text)).unwrap_or_default();
    Ok(json!({
        "entry": e,
        "from": meta.from.as_ref().map(person_json),
        "to": meta.to.iter().map(person_json).collect::<Vec<_>>(),
        "text": text.chars().take(20_000).collect::<String>(),
        "attachments": mime::attachments(&raw).iter().filter(|a| !a.inline).map(|a| json!({ "name": a.name, "size": a.size })).collect::<Vec<_>>(),
    }))
}

/// POST /quarantine/release `{ id }` and /quarantine/delete `{ id }`.
pub async fn quarantine_act(app: &Shared, user: &User, body: &Bytes, release: bool) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let (e, _) = own_held(app, user, b.id)?;
    if release {
        crate::quarantine::release(app, b.id).await.map_err(internal)?;
    } else {
        app.store.quarantine_delete(b.id).map_err(internal)?;
    }
    app.store.audit(&user.email, if release { "quarantine.release" } else { "quarantine.delete" }, &format!("{} \"{}\" from {}", e.mailbox, e.subject, e.sender));
    Ok(json!({ "ok": true }))
}

/// GET /message/<id>/attachment/<idx> — binary download.
pub fn attachment(app: &Shared, user: &User, id: &str, idx: &str, use_keys: bool) -> Response {
    let (Ok(id), Ok(idx)) = (id.parse::<i64>(), idx.parse::<usize>()) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let (info, data) = match find_attachment(app, user, id, idx, use_keys) {
        Ok(found) => found,
        Err((StatusCode::NOT_FOUND, _)) => return (StatusCode::NOT_FOUND, "Not found").into_response(),
        Err(e) => return e.into_response(),
    };
    let mut r = data.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&info.content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    h.insert(header::CONTENT_DISPOSITION, crate::filebody::attachment_name(&info.name));
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'"));
    r
}

/// An attachment of one's own message, as its reader sees it.
fn find_attachment(app: &Shared, user: &User, id: i64, idx: usize, use_keys: bool) -> Result<(mime::AttachmentInfo, Vec<u8>), (StatusCode, String)> {
    let item = own_item(app, user, id)?;
    let (raw, _room) = stored(app, &item)?;
    let (raw, _) = readable(app, user, &item, raw, use_keys);
    mime::attachment_data(&raw, idx).ok_or_else(not_found)
}

/// An attachment of one's own message: name, type and content (for filing
/// it in the document archive).
pub(crate) fn attachment_file(app: &Shared, user: &User, id: i64, idx: usize) -> Result<(String, String, Vec<u8>), (StatusCode, String)> {
    let (info, data) = find_attachment(app, user, id, idx, true)?;
    Ok((info.name, info.content_type, data))
}

fn parse_addresses(s: &str) -> Vec<Person> {
    // Split on commas and semicolons; accept "Name <addr>" or bare addresses.
    s.split([',', ';'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            if let (Some(lt), Some(gt)) = (p.find('<'), p.find('>'))
                && lt < gt
            {
                let name = p[..lt].trim().trim_matches('"').to_string();
                let email = p[lt + 1..gt].trim().to_string();
                return Person { name, email };
            }
            Person { name: String::new(), email: p.to_string() }
        })
        .filter(|p| p.email.contains('@'))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    name: String,
    #[serde(default = "octet")]
    content_type: String,
    #[serde(deserialize_with = "from_base64")]
    data: Vec<u8>,
}

/// The contents of a file from its base64 in the request, which isn't copied
/// for that.
fn from_base64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    struct Text;
    impl serde::de::Visitor<'_> for Text {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a file in base64")
        }
        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Vec<u8>, E> {
            B64.decode(text).map_err(|_| E::custom("invalid attachment encoding"))
        }
    }
    d.deserialize_str(Text)
}

fn octet() -> String {
    "application/octet-stream".into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compose {
    #[serde(default)]
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    html: Option<String>,
    #[serde(default)]
    in_reply_to: Option<String>,
    /// Address to send from; must be the user's own or one of their aliases.
    #[serde(default)]
    from: Option<String>,
    /// Id of a message being answered, so it can be flagged.
    #[serde(default)]
    answering: Option<i64>,
    /// Id of a draft being sent, removed from Drafts once the mail is on its way.
    #[serde(default)]
    draft_id: Option<i64>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    /// Send later, at this time (Unix seconds), instead of now.
    #[serde(default)]
    send_at: Option<i64>,
    /// Hold the message this many seconds so it can still be taken back.
    #[serde(default)]
    hold: Option<u32>,
    /// S/MIME: sign with the sender's certificate.
    #[serde(default)]
    sign: bool,
    /// S/MIME: encrypt for every recipient (and the sender).
    #[serde(default)]
    encrypt: bool,
    /// Ask for a read receipt (`Disposition-Notification-To`).
    #[serde(default)]
    read_receipt: bool,
    /// Sensitivity label (its id).
    #[serde(default)]
    label: Option<i64>,
}

/// The files attached to a composed message, which are taken out of it.
fn files_of(c: &mut Compose) -> impl Iterator<Item = File> + use<> {
    std::mem::take(&mut c.attachments).into_iter().map(|a| File { name: a.name, content_type: a.content_type, data: a.data, content_id: None, inline: false })
}

/// The message as it goes out. Its files are taken out of `c`.
fn build_outgoing(app: &Shared, user: &User, c: &mut Compose) -> Result<Outgoing, (StatusCode, String)> {
    let to = parse_addresses(&c.to);
    let cc = parse_addresses(&c.cc);
    let bcc = parse_addresses(&c.bcc);
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(bad("at least one recipient is required"));
    }
    // The From address defaults to the primary address; any other value must be
    // one the user is allowed to send as (their own aliases or a delegation).
    let from_email = match &c.from {
        Some(f) if !f.trim().is_empty() => {
            let f = f.trim().to_ascii_lowercase();
            let mut allowed = app.store.send_as_addresses(user.id).map_err(internal)?;
            allowed.extend(app.store.on_behalf_addresses(user.id).map_err(internal)?);
            if !allowed.iter().any(|a| a.to_ascii_lowercase() == f) && !app.store.delivers_to(user.id, &f).map_err(internal)? {
                return Err((StatusCode::FORBIDDEN, "You are not allowed to send from that address.".into()));
            }
            f
        }
        _ => user.email.clone(),
    };
    let mut files = Vec::new();
    let html = c.html.as_ref().map(|h| inline_pictures(app, h, &mut files)).transpose()?;
    files.extend(files_of(c));
    // Bcc goes in a header; it is included in the envelope recipients and then
    // stripped before the message is transmitted, so it stays hidden.
    let mut headers = Vec::new();
    if !bcc.is_empty() {
        let v = bcc.iter().map(|p| if p.name.is_empty() { p.email.clone() } else { format!("{} <{}>", p.name, p.email) }).collect::<Vec<_>>().join(", ");
        headers.push(("Bcc".to_string(), v));
    }
    if c.read_receipt {
        headers.push(("Disposition-Notification-To".to_string(), from_email.clone()));
    }
    if let Some(id) = c.label {
        let l = app.store.label(id).map_err(internal)?.ok_or_else(|| bad("unknown label"))?;
        headers.push((crate::labels::HEADER.to_string(), l.name.clone()));
        if l.restricted() {
            headers.push(("Sensitivity".to_string(), "Company-Confidential".to_string()));
        }
    }
    // Another mailbox's address (send as / on behalf) carries that mailbox's
    // name; the account's own aliases keep the account's name.
    let from_name = match app.store.resolve_address(&from_email).map_err(internal)? {
        Some((id, _)) if id != user.id => app.store.user(id).map_err(internal)?.map(|u| u.name).unwrap_or_default(),
        _ => user.name.clone(),
    };
    Ok(Outgoing {
        from: Person { name: from_name, email: from_email },
        to,
        cc,
        subject: c.subject.clone(),
        text: c.text.clone(),
        html,
        calendar: None,
        attachment: None,
        headers,
        in_reply_to: c.in_reply_to.clone(),
        multipart_report: None,
        files,
    })
}

/// Pictures from the picture store (`/mail/api/image/<token>`, e.g. in a
/// signature) can't be loaded by recipients, so they go along as inline parts
/// and the message refers to them by Content-ID.
fn inline_pictures(app: &Shared, html: &str, files: &mut Vec<File>) -> Result<String, (StatusCode, String)> {
    const PREFIX: &str = "/mail/api/image/";
    // A text can name a thousand of them. What doesn't fit in a message isn't
    // read first.
    let mut left = app.cfg.smtp.max_message_size;
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    let mut done: Vec<(String, String)> = Vec::new();
    while let Some(i) = rest.find(PREFIX) {
        let (before, after) = rest.split_at(i);
        let token: String = after[PREFIX.len()..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        // Only an address in an attribute value (src="…") is replaced.
        let quoted = before.ends_with('"') || before.ends_with('\'') || before.ends_with('=');
        let cid = if !quoted || token.is_empty() {
            None
        } else if let Some((_, cid)) = done.iter().find(|(t, _)| *t == token) {
            Some(cid.clone())
        } else if let Some((ct, data)) = app.store.image(&token).map_err(internal)? {
            left = left.checked_sub(data.len()).ok_or_else(|| bad(submit::too_large(app)))?;
            let cid = format!("img{}.{}@ondura", done.len() + 1, &token[..8.min(token.len())]);
            let ext = ct.rsplit('/').next().unwrap_or("png").replace("jpeg", "jpg");
            files.push(File { name: format!("image{}.{ext}", done.len() + 1), content_type: ct, data, content_id: Some(cid.clone()), inline: true });
            done.push((token.clone(), cid.clone()));
            Some(cid)
        } else {
            None
        };
        out.push_str(before);
        match cid {
            Some(cid) => {
                out.push_str("cid:");
                out.push_str(&cid);
                rest = &after[PREFIX.len() + token.len()..];
            }
            None => {
                out.push_str(PREFIX);
                rest = &after[PREFIX.len()..];
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Whether `by`, working in the mailbox `owner`, may write from `address`:
/// the mailbox's own addresses, and those `by` may use anyway. What the owner
/// may send as in turn isn't handed on.
pub(super) fn writes_from(app: &Shared, owner: &User, by: &User, address: &str) -> anyhow::Result<bool> {
    let own = address.eq_ignore_ascii_case(&owner.email) || app.store.delivers_to(owner.id, address)?;
    Ok(own || app.store.send_as_addresses(by.id)?.iter().any(|a| a.eq_ignore_ascii_case(address)))
}

/// POST /send by `by` in the mailbox `owner`, opened with full access.
pub async fn send_opened(app: &Shared, owner: &User, by: &User, body: &Bytes) -> ApiResult {
    let c: Compose = parse(body)?;
    if let Some(from) = c.from.as_deref().map(str::trim).filter(|f| !f.is_empty())
        && !writes_from(app, owner, by, from).map_err(internal)?
    {
        return Err((StatusCode::FORBIDDEN, "You are not allowed to send from that address.".into()));
    }
    // The key of a person signs for that person only.
    if c.sign && owner.kind != "shared" {
        return Err((StatusCode::FORBIDDEN, "Another person's S/MIME certificate can't be used to sign.".into()));
    }
    send(app, owner, body).await
}

/// The request as it is kept until the message is sent.
fn kept_request(body: &Bytes) -> Result<Value, (StatusCode, String)> {
    let mut v: Value = super::parse(body)?;
    if let Some(o) = v.as_object_mut() {
        o.insert("hold".into(), Value::Null);
        o.insert("sendAt".into(), Value::Null);
        o.insert("draftId".into(), Value::Null);
        // Only the server marks a message as built by a client.
        o.remove("native");
    }
    Ok(v)
}

/// POST /send
pub async fn send(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let mut c: Compose = parse(body)?;
    let out = build_outgoing(app, user, &mut c)?;
    let everybody = |out: Outgoing| out.to.iter().chain(&out.cc).map(|p| p.email.clone()).collect::<Vec<_>>().join(", ");
    // Undo send: keep the message for a few seconds (cancel works like for
    // any scheduled message), then send it. A restart in between leaves it to
    // the regular scheduled-mail run.
    if let Some(hold) = c.hold.filter(|h| *h > 0 && c.send_at.is_none()) {
        let hold = hold.min(super::settings_api::MAX_UNDO_SEND);
        let recipients = everybody(out);
        let v = kept_request(body)?;
        let id = app.store.schedule_mail(user.id, crate::store::now() + hold as i64, &c.subject, &recipients, &v.to_string()).map_err(internal)?;
        if let Some(did) = c.draft_id
            && let Ok(item) = own_item(app, user, did)
        {
            let _ = app.store.delete_item(item.id, WRITER);
        }
        let app = app.clone();
        let user_id = user.id;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(hold as u64)).await;
            send_scheduled(&app, id, user_id).await;
        });
        return Ok(json!({ "ok": true, "held": id, "seconds": hold }));
    }
    // Send later: keep the request and send it when it is due. The draft it
    // came from is no longer needed; cancelling turns it back into a draft.
    if let Some(at) = c.send_at.filter(|t| *t > crate::store::now() + 30) {
        if at > crate::store::now() + 366 * 86_400 {
            return Err(bad("That is too far ahead."));
        }
        let recipients = everybody(out);
        let v = kept_request(body)?;
        let id = app.store.schedule_mail(user.id, at, &c.subject, &recipients, &v.to_string()).map_err(internal)?;
        if let Some(did) = c.draft_id
            && let Ok(item) = own_item(app, user, did)
        {
            let _ = app.store.delete_item(item.id, WRITER);
        }
        return Ok(json!({ "ok": true, "scheduled": id }));
    }
    send_now(app, user, &c, out).await
}

/// Send a composed message now.
async fn send_now(app: &Shared, user: &User, c: &Compose, out: Outgoing) -> ApiResult {
    let mut raw = out.build(app.hostname());
    let mut recipients = None;
    if c.encrypt {
        submit::check_open(app, user, &raw).await.map_err(internal)?;
    }
    if c.sign || c.encrypt {
        let sealed = crate::blocking(|| protect(app, user, c, &out, raw))?;
        if !sealed.copies.is_empty() {
            // For all of them, before the first one goes out.
            crate::labels::check_mail(&app.store, &sealed.raw, &mime::recipients(&sealed.raw)).map_err(internal)?;
        }
        for (to, cert) in &sealed.copies {
            let readers = [&sealed.readers[..], std::slice::from_ref(cert)].concat();
            let copy = crate::blocking(|| crate::smime::encrypt_message(&sealed.plain, &readers)).map_err(internal)?;
            submit::send(app, user, copy, submit::Options { recipients: Some(vec![to.clone()]), ..Default::default() }).await.map_err(internal)?;
        }
        (raw, recipients) = (sealed.raw, sealed.recipients);
    }
    submit::send(app, user, raw, submit::Options { recipients, save_copy: true, ..Default::default() }).await.map_err(internal)?;
    if let Some(aid) = c.answering
        && let Ok(item) = own_item(app, user, aid)
    {
        let _ = app.store.update_flags(item.id, flags::ANSWERED, 0, None, WRITER);
    }
    // The mail is on its way, so drop the draft it was composed from.
    if let Some(did) = c.draft_id
        && let Ok(item) = own_item(app, user, did)
    {
        let _ = app.store.delete_item(item.id, WRITER);
    }
    Ok(json!({ "ok": true }))
}

/// A message as [`protect`] made it.
///
/// An encrypted message lists the certificates it can be opened with. A
/// hidden (Bcc) recipient would be on that list for all others to see, so
/// each of them gets a copy of their own (RFC 9787, 9.4.1).
struct Sealed {
    /// The one to keep in Sent Items.
    raw: Vec<u8>,
    /// Who `raw` goes to; `None`: everybody in its header.
    recipients: Option<Vec<String>>,
    /// The hidden recipients who get a copy. The copies go out before `raw`:
    /// when that is sent, everything is.
    copies: Vec<(String, Cert)>,
    /// What the copies are made of, and who can open all of them: the named
    /// recipients and the sender.
    plain: Vec<u8>,
    readers: Vec<Cert>,
}

/// All copies of a message together, in bytes. Encrypting for one more
/// reader is about as much work as some more of the message.
const MAX_COPIES: usize = 500 << 20;
const PER_READER: usize = 16 << 10;

/// Sign and/or encrypt a message with S/MIME. Encryption needs a certificate
/// for every recipient; the sender's own one is added so Sent Items stays
/// readable.
fn protect(app: &Shared, user: &User, c: &Compose, out: &Outgoing, raw: Vec<u8>) -> Result<Sealed, (StatusCode, String)> {
    let dir = &app.cfg.data_dir;
    let from = out.from.email.to_ascii_lowercase();
    let mut own = app.store.smime_signer(dir, user.id, &from).map_err(internal)?;
    // Sending as a shared mailbox: its own certificate.
    if own.is_none()
        && app.store.send_as_addresses(user.id).map_err(internal)?.iter().any(|a| a.eq_ignore_ascii_case(&from))
        && let Some((owner, _)) = app.store.resolve_address(&from).map_err(internal)?
        && owner != user.id
        && app.store.user(owner).map_err(internal)?.is_some_and(|o| o.kind == "shared")
    {
        own = app.store.smime_signer(dir, owner, &from).map_err(internal)?;
    }
    let mut raw = raw;
    if c.sign {
        let Some(id) = &own else { return Err(bad(format!("You have no valid S/MIME certificate for {from}. Add one in Settings → Security."))) };
        raw = crate::smime::sign_message(&raw, id).map_err(internal)?;
    }
    if !c.encrypt {
        return Ok(Sealed { raw, recipients: None, copies: Vec::new(), plain: Vec::new(), readers: Vec::new() });
    }
    let mut missing = Vec::new();
    // Everybody once, a named recipient isn't hidden as well.
    let mut seen = HashSet::new();
    let mut with_certs = |people: &[Person]| -> Result<Vec<(String, Cert)>, (StatusCode, String)> {
        let mut list = Vec::new();
        for p in people.iter().filter(|p| seen.insert(p.email.to_ascii_lowercase())) {
            match app.store.smime_recipient_cert(user.id, &p.email).map_err(internal)? {
                Some(cert) => list.push((p.email.clone(), cert)),
                None => missing.push(p.email.clone()),
            }
        }
        Ok(list)
    };
    let named = with_certs(&[&out.to[..], &out.cc[..]].concat())?;
    let mut copies = with_certs(&parse_addresses(&c.bcc))?;
    if !missing.is_empty() {
        return Err(bad(format!("No S/MIME certificate is known for: {}. They need to send you a signed message first.", missing.join(", "))));
    }
    let Some(id) = &own else { return Err(bad(format!("You have no valid S/MIME certificate for {from}. Add one in Settings → Security."))) };
    let mut recipients: Vec<String> = named.iter().map(|(a, _)| a.clone()).collect();
    let mut readers: Vec<Cert> = named.into_iter().map(|(_, cert)| cert).collect();
    readers.push(id.cert.clone());
    let mut first = readers.clone();
    if recipients.is_empty() && !copies.is_empty() {
        // Only hidden recipients: the message itself is the first one's copy.
        let (address, cert) = copies.remove(0);
        recipients.push(address);
        first.push(cert);
    }
    let most = MAX_COPIES / (raw.len() + readers.len() * PER_READER);
    if copies.len() > most {
        return Err(bad(format!("An encrypted message of this size can go to at most {most} hidden recipients (Bcc): each of them gets a copy of their own.")));
    }
    let sealed = crate::smime::encrypt_message(&raw, &first).map_err(internal)?;
    Ok(Sealed { raw: sealed, recipients: Some(recipients), copies, plain: raw, readers })
}

/// The message with S/MIME layers removed, and what they said. Keys are
/// used only with `use_keys` (the own mailbox, or a shared one).
fn readable(app: &Shared, user: &User, item: &crate::store::Item, raw: Vec<u8>, use_keys: bool) -> (Vec<u8>, Option<crate::smime::Status>) {
    if !crate::smime::is_smime(&raw) {
        return (raw, None);
    }
    let own = use_keys && item.user_id == user.id;
    let keys = || -> Vec<(crate::smime::Cert, crate::smime::PrivateKey)> {
        if !own {
            return Vec::new();
        }
        app.store
            .smime_identities(&app.cfg.data_dir, user.id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| i.key().ok().map(|k| (i.cert, k)))
            .collect()
    };
    let roots = app.store.smime_root_certs();
    let crl = |url: &str, c: &crate::smime::Cert, issuer: &crate::smime::Cert| app.store.smime_crl_says(url, c, issuer);
    let ocsp = |url: &str| app.store.smime_ocsp(url);
    let u = crate::smime::unwrap(&raw, &keys, &crate::smime::Trust { roots: &roots, crl: &crl, ocsp: &ocsp, now: crate::store::now() });
    crate::smime::fetch_wanted(app, &u.wanted);
    // Answers can be encrypted for the sender; not when somebody else seems
    // to have written the mail.
    if own
        && let Some(s) = &u.sender
        && !crate::smtp::sender_refuted(&raw, app.hostname())
        && app.store.folder(item.folder_id).ok().flatten().is_some_and(|f| f.role.as_deref() != Some("junkemail"))
    {
        let _ = if s.revoked { app.store.forget_smime_cert(user.id, &s.email, &s.cert.fingerprint()) } else { app.store.remember_smime_cert(user.id, s) };
    }
    (u.raw, Some(u.status))
}

/// POST /empty — permanently remove every message in one of the user's folders
/// (used for emptying Deleted Items).
pub fn empty(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct EmptyBody {
        folder: i64,
    }
    let b: EmptyBody = parse(body)?;
    let folder = app.store.folder(b.folder).map_err(internal)?.filter(|f| f.user_id == user.id).ok_or_else(not_found)?;
    app.store.empty_folder(folder.id, false, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /draft — save (or replace) a draft in the Drafts folder.
pub fn draft(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DraftBody {
        #[serde(flatten)]
        compose: Compose,
        /// Existing draft id to replace.
        #[serde(default)]
        id: Option<i64>,
    }
    let mut d: DraftBody = parse(body)?;
    let out = {
        // Drafts may have no recipient yet, so build directly.
        let to = parse_addresses(&d.compose.to);
        let cc = parse_addresses(&d.compose.cc);
        let bcc = parse_addresses(&d.compose.bcc);
        // Keep Bcc on the stored draft so it is restored when the draft is reopened.
        let mut headers = Vec::new();
        if !bcc.is_empty() {
            let v = bcc.iter().map(|p| if p.name.is_empty() { p.email.clone() } else { format!("{} <{}>", p.name, p.email) }).collect::<Vec<_>>().join(", ");
            headers.push(("Bcc".to_string(), v));
        }
        Outgoing {
            from: Person { name: user.name.clone(), email: user.email.clone() },
            to,
            cc,
            subject: d.compose.subject.clone(),
            text: d.compose.text.clone(),
            html: d.compose.html.clone(),
            calendar: None,
            attachment: None,
            headers,
            in_reply_to: d.compose.in_reply_to.clone(),
            multipart_report: None,
            files: files_of(&mut d.compose).collect(),
        }
    };
    let raw = out.build(app.hostname());
    crate::antivirus::check_stored_mail_now(app, &user.email, "draft", &raw).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let drafts = role_folder(app, user, "drafts")?;
    // Only a draft is written over, never another message.
    if let Some(id) = d.id
        && own_item(app, user, id).is_ok_and(|i| i.kind == ItemKind::Mail && (i.flags & flags::DRAFT != 0 || i.folder_id == drafts.id))
    {
        app.store.replace_mime(id, &raw, WRITER).map_err(internal)?;
        return Ok(json!({ "ok": true, "id": id }));
    }
    let id = app
        .store
        .insert_mail(NewMail { user_id: user.id, folder_id: drafts.id, mime: &raw, flags: flags::DRAFT, received: crate::store::now(), writer: WRITER })
        .map_err(internal)?;
    Ok(json!({ "ok": true, "id": id }))
}

/// POST /flag — set read/flagged state.
pub fn flag(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct FlagBody {
        id: i64,
        #[serde(default)]
        read: Option<bool>,
        #[serde(default)]
        flagged: Option<bool>,
    }
    let f: FlagBody = parse(body)?;
    let item = own_item(app, user, f.id)?;
    let (set, clear) = super::flag_bits(f.read, f.flagged);
    app.store.update_flags(item.id, set, clear, None, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /categories — the user's colour-category registry.
pub fn categories(app: &Shared, user: &User) -> ApiResult {
    let cats = app.store.categories(user.id).map_err(internal)?;
    Ok(json!({
        "categories": cats.iter().map(|(id, name, color)| json!({ "id": id, "name": name, "color": color })).collect::<Vec<_>>()
    }))
}

/// POST /category — create a colour category, or update one when `id` is given.
pub fn save_category(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        id: Option<i64>,
        name: String,
        #[serde(default)]
        color: String,
    }
    let b: Body = parse(body)?;
    let name = b.name.trim();
    if name.is_empty() {
        return Err(bad("category name is required"));
    }
    let color = if b.color.trim().is_empty() { "blue".to_string() } else { b.color.trim().to_string() };
    let id = match b.id {
        Some(id) => {
            app.store.update_category(user.id, id, name, &color).map_err(internal)?;
            id
        }
        None => app.store.create_category(user.id, name, &color).map_err(internal)?,
    };
    Ok(json!({ "ok": true, "id": id }))
}

/// POST /category/delete — remove a category and strip it from every message.
pub fn delete_category(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        id: i64,
    }
    let b: Body = parse(body)?;
    app.store.delete_category(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /categorize — set the exact category list on one message.
pub fn categorize(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        id: i64,
        #[serde(default)]
        categories: Vec<String>,
    }
    let b: Body = parse(body)?;
    let item = own_item(app, user, b.id)?;
    app.store.update_flags(item.id, 0, 0, Some(&b.categories), WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /rules — the user's inbox rules.
pub fn rules(app: &Shared, user: &User) -> ApiResult {
    let rules = app.store.rules(user.id).map_err(internal)?;
    Ok(json!({ "rules": rules }))
}

/// POST /rule — create or update an inbox rule.
pub fn save_rule(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    use crate::store::{RuleAction, RuleCondition};
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Body {
        #[serde(default)]
        id: Option<i64>,
        name: String,
        #[serde(default = "crate::serde_true")]
        enabled: bool,
        #[serde(default = "crate::serde_true")]
        match_all: bool,
        #[serde(default)]
        stop: bool,
        #[serde(default)]
        conditions: Vec<RuleCondition>,
        #[serde(default)]
        actions: Vec<RuleAction>,
    }
    let b: Body = parse(body)?;
    if b.name.trim().is_empty() {
        return Err(bad("rule name is required"));
    }
    let id = app
        .store
        .save_rule(user.id, b.id, b.name.trim(), b.enabled, b.match_all, b.stop, &b.conditions, &b.actions)
        .map_err(internal)?;
    Ok(json!({ "ok": true, "id": id }))
}

/// POST /rule/delete — remove an inbox rule.
pub fn delete_rule(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        id: i64,
    }
    let b: Body = parse(body)?;
    app.store.delete_rule(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /sweep — bulk-act on all mail from a sender within a folder.
pub fn sweep(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        from: String,
        folder: i64,
        #[serde(default)]
        action: String,
        #[serde(default)]
        target: Option<i64>,
    }
    let b: Body = parse(body)?;
    let folder = app.store.folder(b.folder).map_err(internal)?.filter(|f| f.user_id == user.id).ok_or_else(not_found)?;
    let from = b.from.trim().to_ascii_lowercase();
    if from.is_empty() {
        return Err(bad("sender is required"));
    }
    // The folder they go to; those in Deleted Items are deleted for good.
    let target = match b.action.as_str() {
        "move" => Some(app.store.folder(b.target.ok_or_else(|| bad("target folder required"))?).map_err(internal)?.filter(|f| f.user_id == user.id).ok_or_else(not_found)?.id),
        _ => Some(role_folder(app, user, "deleteditems")?.id).filter(|trash| *trash != folder.id),
    };
    let ids = app.store.mail_from(folder.id, std::slice::from_ref(&from)).map_err(internal)?;
    let mut done = 0;
    for id in ids.into_iter().skip(usize::from(b.action == "keepLatest")) {
        let r = match target {
            Some(t) => app.store.move_item(id, t, WRITER),
            None => app.store.delete_item_in(id, folder.id, WRITER).map(|_| ()),
        };
        if r.is_ok() {
            done += 1;
        }
    }
    Ok(json!({ "ok": true, "count": done }))
}

/// POST /move — move a message to another folder.
pub fn move_message(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct MoveBody {
        id: i64,
        folder: i64,
    }
    let m: MoveBody = parse(body)?;
    let item = own_item(app, user, m.id)?;
    let target = app.store.folder(m.folder).map_err(internal)?.filter(|f| f.user_id == user.id).ok_or_else(not_found)?;
    app.store.move_item(item.id, target.id, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /delete — move to Deleted Items, or delete permanently if already there.
pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct DeleteBody {
        id: i64,
    }
    let d: DeleteBody = parse(body)?;
    let item = own_item(app, user, d.id)?;
    let trash = role_folder(app, user, "deleteditems")?;
    if item.folder_id == trash.id {
        app.store.delete_item(item.id, WRITER).map_err(internal)?;
        Ok(json!({ "ok": true, "deleted": true }))
    } else {
        app.store.move_item(item.id, trash.id, WRITER).map_err(internal)?;
        Ok(json!({ "ok": true, "deleted": false }))
    }
}

// ------------------------------------------------------------ send later

/// GET /scheduled — messages waiting to be sent later.
pub fn scheduled(app: &Shared, user: &User) -> ApiResult {
    let list = app.store.scheduled_mail(user.id).map_err(internal)?;
    Ok(json!({ "items": list.iter().map(|(id, at, subject, to)| json!({ "id": id, "sendAt": at, "subject": subject, "to": to })).collect::<Vec<_>>() }))
}

/// POST /scheduled/cancel { id } — don't send it; it becomes a draft again.
pub fn cancel_scheduled(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let stored = app.store.claim_scheduled_mail(user.id, b.id, false).map_err(internal)?.ok_or_else(not_found)?;
    let draft = to_drafts(app, user, &stored)?;
    app.store.drop_scheduled_mail(b.id).unwrap_or_else(|e| tracing::warn!("scheduled mail: {e:#}"));
    Ok(json!({ "ok": true, "draft": draft }))
}

/// Send every scheduled message that is due. Run every 30 seconds. A message
/// that can't be sent goes back to the sender's Drafts with a notice.
pub async fn send_due(app: &Shared) {
    if let Err(e) = file_stranded(app) {
        tracing::warn!("scheduled mail: {e:#}");
    }
    let due = match app.store.due_scheduled_mail(crate::store::now()) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("scheduled mail: {e:#}");
            return;
        }
    };
    for (id, user_id) in due {
        send_scheduled(app, id, user_id).await;
    }
}

/// Send one scheduled message, unless it was cancelled or already sent.
async fn send_scheduled(app: &Shared, id: i64, user_id: i64) {
    if let Err(e) = try_scheduled(app, id, user_id).await {
        tracing::warn!("scheduled mail: {e:#}");
    }
}

/// An error leaves the message where it is: before it was claimed for the
/// next run, afterwards for [`file_stranded`].
async fn try_scheduled(app: &Shared, id: i64, user_id: i64) -> anyhow::Result<()> {
    let Some(user) = app.store.user(user_id)? else { return Ok(()) };
    let Some(body) = app.store.claim_scheduled_mail(user_id, id, true)? else { return Ok(()) };
    // Nothing goes out for an account that was disabled in the meantime.
    if !user.enabled {
        return file(app, &user, id, &body);
    }
    let (a, u, b) = (app.clone(), user.clone(), body.clone());
    let sent = crate::services::apart("sending a scheduled message", async move { send_kept(&a, &u, &b).await }).await;
    let Err(msg) = sent.unwrap_or_else(|| Err("internal error".into())) else { return app.store.drop_scheduled_mail(id) };
    tracing::warn!(user = %user.email, "scheduled mail not sent: {msg}");
    not_sent(app, &user, id, &body, &msg)?;
    file(app, &user, id, &body)
}

/// Tell the sender that a message didn't go out; it only has to get into
/// Drafts now.
fn not_sent(app: &Shared, user: &User, id: i64, body: &str, why: &str) -> anyhow::Result<()> {
    app.store.add_activity(user.id, (0, "Ondura"), "send_failed", &kept_subject(body), why, "/mail")?;
    app.store.mark_scheduled_mail(id, false)
}

/// Put a scheduled message into Drafts instead of sending it.
fn file(app: &Shared, user: &User, id: i64, body: &str) -> anyhow::Result<()> {
    match crate::services::held("filing a scheduled message", || to_drafts(app, user, body)) {
        Some(Ok(_)) => app.store.drop_scheduled_mail(id),
        Some(Err((_, why))) => anyhow::bail!("a message stays out of the drafts: {why}"),
        None => anyhow::bail!("a message stays out of the drafts"),
    }
}

/// How long a claimed message may take before its way counts as broken off.
const STRANDED: i64 = 30 * 60;

/// Messages that were on their way when the server stopped or the database
/// didn't answer any more. They may have gone out, so they aren't sent again:
/// they are filed in Drafts, and the sender is told.
fn file_stranded(app: &Shared) -> anyhow::Result<()> {
    let now = crate::store::now();
    for (id, user_id, sending) in app.store.stranded_scheduled_mail(now - STRANDED)? {
        // Its next try, should this one break off as well.
        app.store.mark_scheduled_mail(id, sending)?;
        let Some(user) = app.store.user(user_id)? else { continue };
        let Some((body, send_at)) = app.store.scheduled_mail_body(id)? else { continue };
        let filed = (|| {
            if sending {
                not_sent(app, &user, id, &body, "Sending was interrupted. Look into Sent Items before you send it again.")?;
            }
            file(app, &user, id, &body)
        })();
        if let Err(e) = filed {
            tracing::warn!(user = %user.email, "scheduled mail: {e:#}");
            // Refused for a week (a virus in it, for example).
            if send_at < now - 7 * 86_400 && !app.store.is_away() {
                app.store.drop_scheduled_mail(id)?;
            }
        }
    }
    Ok(())
}

/// Send a message from its kept request.
async fn send_kept(app: &Shared, user: &User, body: &str) -> Result<(), String> {
    // A message the Ondura client built itself (`/api/v1/submit` with `sendAt`).
    if let Some(n) = NativeScheduled::of(body) {
        let options = submit::Options { recipients: n.recipients, save_copy: n.save_copy, ..Default::default() };
        return submit::send(app, user, n.mime, options).await.map(|_| ()).map_err(|e| internal(e).1);
    }
    let result = async {
        let mut c: Compose = serde_json::from_str(body).map_err(|e| bad(e.to_string()))?;
        let out = build_outgoing(app, user, &mut c)?;
        send_now(app, user, &c, out).await
    };
    result.await.map(|_| ()).map_err(|(_, msg)| msg)
}

/// A scheduled message filed in Drafts again, with its files; returns its id.
fn to_drafts(app: &Shared, user: &User, body: &str) -> Result<i64, (StatusCode, String)> {
    if let Some(n) = NativeScheduled::of(body) {
        return n.back_to_drafts(app, user).map_err(internal);
    }
    let r = draft(app, user, &Bytes::from(body.to_string()))?;
    r["id"].as_i64().ok_or_else(not_found)
}

fn kept_subject(body: &str) -> String {
    if let Some(n) = NativeScheduled::of(body) {
        return n.subject();
    }
    serde_json::from_str::<Value>(body).ok().and_then(|v| v["subject"].as_str().map(str::to_string)).unwrap_or_default()
}

/// A scheduled message as the Ondura client built it: the whole message and
/// its envelope (stored as `{ "native": { mime, recipients, saveCopy } }`).
pub(crate) struct NativeScheduled {
    pub mime: Vec<u8>,
    pub recipients: Option<Vec<String>>,
    pub save_copy: bool,
}

impl NativeScheduled {
    pub fn to_json(&self) -> String {
        json!({ "native": { "mime": B64.encode(&self.mime), "recipients": self.recipients, "saveCopy": self.save_copy } }).to_string()
    }

    pub fn of(stored: &str) -> Option<NativeScheduled> {
        let v: Value = serde_json::from_str(stored).ok()?;
        let n = v.get("native")?;
        let mime = B64.decode(n.get("mime")?.as_str()?).ok()?;
        let recipients = n.get("recipients").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()).filter(|r| !r.is_empty());
        Some(NativeScheduled { mime, recipients, save_copy: n.get("saveCopy").and_then(Value::as_bool) != Some(false) })
    }

    pub fn subject(&self) -> String {
        mime::parse_meta(&self.mime).subject
    }

    /// The message filed in Drafts again (not sent, or taken back).
    pub fn back_to_drafts(&self, app: &Shared, user: &User) -> anyhow::Result<i64> {
        let drafts = app.store.ensure_folder(user.id, "drafts")?;
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: drafts.id, mime: &mime::crlf(&self.mime), flags: flags::DRAFT | flags::READ, received: crate::store::now(), writer: WRITER })
    }
}

impl crate::store::Store {
    pub fn schedule_mail(&self, user_id: i64, send_at: i64, subject: &str, recipients: &str, body: &str) -> anyhow::Result<i64> {
        self.keep_mail(user_id, send_at, subject, recipients, body, 0)
    }

    /// Schedule messages (when, subject, recipients, stored request): all of
    /// them or, when there is something wrong with one, none.
    pub fn schedule_mails(&self, user_id: i64, messages: impl Iterator<Item = anyhow::Result<(i64, String, String, String)>>) -> anyhow::Result<()> {
        let mut ids = Vec::new();
        // Together they can be large, so others get to write in between.
        // Until the last one is there they count as being sent.
        let all_there = messages
            .map(|m| m.and_then(|(at, subject, to, body)| self.keep_mail(user_id, at, &subject, &to, &body, started(true))))
            .try_for_each(|id| {
                ids.push(id?);
                anyhow::Ok(())
            })
            .and_then(|()| self.db().execute(&format!("UPDATE scheduled_mail SET started = 0 WHERE id IN ({})", crate::store::sql_list(&ids)), crate::db::params![]));
        if let Err(e) = all_there {
            if !ids.is_empty() {
                self.db().execute(&format!("DELETE FROM scheduled_mail WHERE id IN ({})", crate::store::sql_list(&ids)), crate::db::params![])?;
            }
            return Err(e);
        }
        Ok(())
    }

    fn keep_mail(&self, user_id: i64, send_at: i64, subject: &str, recipients: &str, body: &str, started: i64) -> anyhow::Result<i64> {
        self.room_for(body.len())?;
        self.db().query_row(
            "INSERT INTO scheduled_mail (user_id, send_at, subject, recipients, body, created, started) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            crate::db::params![user_id, send_at, subject, recipients, body, crate::store::now(), started],
            |r| r.get(0),
        )
    }

    /// An account's scheduled messages: `(id, send_at, subject, recipients)`.
    pub fn scheduled_mail(&self, user_id: i64) -> anyhow::Result<Vec<(i64, i64, String, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, send_at, subject, recipients FROM scheduled_mail WHERE started = 0 AND user_id = ?1 ORDER BY send_at, id")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    }

    /// Scheduled messages due at `now`: `(id, user_id)`.
    pub fn due_scheduled_mail(&self, now: i64) -> anyhow::Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, user_id FROM scheduled_mail WHERE started = 0 AND send_at <= ?1 ORDER BY send_at, id LIMIT 200")?;
        st.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Take a waiting message, to send it (`sending`) or to put it back into
    /// Drafts, and return its stored request, so that only one caller ever
    /// gets it. It isn't on the lists any more, but it is there until
    /// [`Self::drop_scheduled_mail`]: should the work break off, nothing is lost.
    pub fn claim_scheduled_mail(&self, user_id: i64, id: i64, sending: bool) -> anyhow::Result<Option<String>> {
        use crate::db::OptionalExtension;
        let sql = "UPDATE scheduled_mail SET started = ?3 WHERE id = ?1 AND user_id = ?2 AND started = 0 RETURNING body";
        self.db().query_row(sql, crate::db::params![id, user_id, started(sending)], |r| r.get(0)).optional()
    }

    /// Say again since when a message is being sent or put back.
    fn mark_scheduled_mail(&self, id: i64, sending: bool) -> anyhow::Result<()> {
        self.db().execute("UPDATE scheduled_mail SET started = ?2 WHERE id = ?1", crate::db::params![id, started(sending)])?;
        Ok(())
    }

    /// A message that is where it belongs leaves the queue.
    pub fn drop_scheduled_mail(&self, id: i64) -> anyhow::Result<()> {
        self.db().execute("DELETE FROM scheduled_mail WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Messages taken before `before` and still there: `(id, user_id, sending)`.
    fn stranded_scheduled_mail(&self, before: i64) -> anyhow::Result<Vec<(i64, i64, bool)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, user_id, started FROM scheduled_mail WHERE started <> 0 AND started < ?1 AND started > ?2 ORDER BY started LIMIT 200")?;
        st.query_map([before, -before], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? > 0)))
    }

    /// A message's stored request, and when it was to be sent.
    fn scheduled_mail_body(&self, id: i64) -> anyhow::Result<Option<(String, i64)>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT body, send_at FROM scheduled_mail WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }
}

/// What `scheduled_mail.started` says: 0 for a message that waits, the time
/// since when one is being sent, and that with a minus for one on its way
/// back to Drafts.
fn started(sending: bool) -> i64 {
    if sending { crate::store::now() } else { -crate::store::now() }
}

// ------------------------------------------------------------------ snooze

/// The folder snoozed messages wait in (created on first use).
fn snooze_folder(app: &Shared, user: &User) -> Result<crate::store::Folder, (StatusCode, String)> {
    if let Some(f) = app.store.folder_by_role(user.id, "snoozed").map_err(internal)? {
        return Ok(f);
    }
    let f = app.store.create_folder(user.id, None, "Snoozed", crate::model::FolderClass::Mail, WRITER).map_err(internal)?;
    app.store.set_folder_role(f.id, "snoozed").map_err(internal)?;
    Ok(f)
}

/// POST /snooze { id, until } — move a message out of the way until a time;
/// it then returns to the folder it came from, unread.
pub fn snooze(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        until: i64,
    }
    let b: B = parse(body)?;
    let now = crate::store::now();
    if b.until <= now + 60 || b.until > now + 366 * 86_400 {
        return Err(bad("Choose a time in the future."));
    }
    let item = own_item(app, user, b.id)?;
    if item.kind != ItemKind::Mail {
        return Err(bad("not a message"));
    }
    let folder = snooze_folder(app, user)?;
    let back = app.store.snoozed_origin(item.id).map_err(internal)?.unwrap_or(item.folder_id);
    app.store.move_item(item.id, folder.id, WRITER).map_err(internal)?;
    app.store.snooze_mail(item.id, user.id, b.until, back).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /unsnooze { id } — bring a snoozed message back now.
pub fn unsnooze(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let item = own_item(app, user, b.id)?;
    let back = app.store.snoozed_origin(item.id).map_err(internal)?.ok_or_else(not_found)?;
    return_snoozed(app, user.id, item.id, back).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /snoozed — when each snoozed message comes back: `{ id: until }`.
pub fn snoozed(app: &Shared, user: &User) -> ApiResult {
    let map: serde_json::Map<String, Value> = app.store.snoozed_mail(user.id).map_err(internal)?.into_iter().map(|(id, until)| (id.to_string(), json!(until))).collect();
    Ok(Value::Object(map))
}

/// Put a snoozed message back where it came from. It counts as snoozed until
/// that is done, so that it doesn't stay behind when something goes wrong.
fn return_snoozed(app: &Shared, user_id: i64, item_id: i64, folder_id: i64) -> anyhow::Result<()> {
    if app.store.item(item_id)?.is_some_and(|i| i.user_id == user_id) {
        let target = match app.store.folder(folder_id)?.filter(|f| f.user_id == user_id) {
            Some(f) => f.id,
            None => app.store.ensure_folder(user_id, "inbox")?.id,
        };
        app.store.move_item(item_id, target, WRITER)?;
        app.store.update_flags(item_id, 0, crate::model::flags::READ, None, WRITER)?;
    }
    app.store.unsnooze_mail(item_id)
}

/// Bring back every snoozed message whose time has come. Run with the
/// scheduled-mail job.
pub fn wake_snoozed(app: &Shared) {
    let due = match app.store.due_snoozed_mail(crate::store::now()) {
        Ok(due) => due,
        Err(e) => return tracing::warn!("snoozed mail: {e:#}"),
    };
    for (item, user, folder, until) in due {
        match crate::services::held("returning a snoozed message", || return_snoozed(app, user, item, folder)) {
            Some(Ok(())) => continue,
            // It wasn't refused: again at the next run, for a week.
            Some(Err(e)) if crate::db::failed(&e) && until > crate::store::now() - 7 * 86_400 => tracing::warn!("a snoozed message waits: {e:#}"),
            // One that can't be moved stays where it is, instead of being
            // tried every half a minute.
            _ => {
                let _ = app.store.unsnooze_mail(item);
            }
        }
    }
}

// --------------------------------------------------------------- templates

/// GET /templates
pub fn templates(app: &Shared, user: &User) -> ApiResult {
    let list = app.store.mail_templates(user.id).map_err(internal)?;
    Ok(json!({ "templates": list.iter().map(|(id, name, subject, html)| json!({ "id": id, "name": name, "subject": subject, "html": html })).collect::<Vec<_>>() }))
}

/// POST /template { id?, name, subject, html } — save a reusable message.
pub fn save_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        id: Option<i64>,
        name: String,
        #[serde(default)]
        subject: String,
        #[serde(default)]
        html: String,
    }
    let b: B = parse(body)?;
    if b.name.trim().is_empty() {
        return Err(bad("The template needs a name."));
    }
    if b.html.len() > 512 * 1024 {
        return Err(bad("The template is too large."));
    }
    let id = app.store.save_mail_template(user.id, b.id, b.name.trim(), &b.subject, &b.html).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /template/delete { id }
pub fn delete_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    app.store.delete_mail_template(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

impl crate::store::Store {
    pub fn set_folder_role(&self, folder_id: i64, role: &str) -> anyhow::Result<()> {
        self.db().execute("UPDATE folders SET role = ?1 WHERE id = ?2", crate::db::params![role, folder_id])?;
        Ok(())
    }

    pub fn snooze_mail(&self, item_id: i64, user_id: i64, until: i64, folder_id: i64) -> anyhow::Result<()> {
        self.db().execute(
            "INSERT INTO snoozed_mail (item_id, user_id, until, folder_id) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (item_id) DO UPDATE SET until = excluded.until, folder_id = excluded.folder_id",
            crate::db::params![item_id, user_id, until, folder_id],
        )?;
        Ok(())
    }

    /// The folder a snoozed message came from.
    pub fn snoozed_origin(&self, item_id: i64) -> anyhow::Result<Option<i64>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT folder_id FROM snoozed_mail WHERE item_id = ?1", [item_id], |r| r.get(0)).optional()
    }

    pub fn unsnooze_mail(&self, item_id: i64) -> anyhow::Result<()> {
        self.db().execute("DELETE FROM snoozed_mail WHERE item_id = ?1", [item_id])?;
        Ok(())
    }

    pub fn snoozed_mail(&self, user_id: i64) -> anyhow::Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, until FROM snoozed_mail WHERE user_id = ?1")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Snoozed messages due at `now`: `(item, user, folder to return to, since when)`.
    pub fn due_snoozed_mail(&self, now: i64) -> anyhow::Result<Vec<(i64, i64, i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, user_id, folder_id, until FROM snoozed_mail WHERE until <= ?1 ORDER BY until DESC, item_id LIMIT 500")?;
        st.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    }

    pub fn mail_templates(&self, user_id: i64) -> anyhow::Result<Vec<(i64, String, String, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, subject, html FROM mail_templates WHERE user_id = ?1 ORDER BY LOWER(name), id")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    }

    pub fn save_mail_template(&self, user_id: i64, id: Option<i64>, name: &str, subject: &str, html: &str) -> anyhow::Result<i64> {
        let db = self.db();
        match id {
            Some(id) => {
                if db.execute("UPDATE mail_templates SET name = ?1, subject = ?2, html = ?3 WHERE id = ?4 AND user_id = ?5", crate::db::params![name, subject, html, id, user_id])? == 0 {
                    anyhow::bail!("no such template");
                }
                Ok(id)
            }
            None => db.query_row("INSERT INTO mail_templates (user_id, name, subject, html) VALUES (?1, ?2, ?3, ?4) RETURNING id", crate::db::params![user_id, name, subject, html], |r| r.get(0)),
        }
    }

    pub fn delete_mail_template(&self, user_id: i64, id: i64) -> anyhow::Result<()> {
        self.db().execute("DELETE FROM mail_templates WHERE id = ?1 AND user_id = ?2", crate::db::params![id, user_id])?;
        Ok(())
    }
}

// ------------------------------------------------------------- mail merge

/// Most recipients of one mail merge, and the size of all its messages
/// together.
const MAX_MERGE: usize = 500;
const MAX_MERGED: usize = if cfg!(test) { 1 << 20 } else { 2 << 30 };
/// Longest value of a field: a text can name it any number of times.
const MAX_FIELD: usize = 500;

/// What a placeholder can stand for, per recipient.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct MergeFields {
    pub first_name: String,
    pub last_name: String,
    pub name: String,
    pub company: String,
    pub job_title: String,
    pub email: String,
}

/// What the account's contacts say about these recipients, by their address
/// in lower case.
fn merge_contacts(app: &Shared, user: &User, recipients: &[Person]) -> anyhow::Result<HashMap<String, MergeFields>> {
    let wanted: HashSet<String> = recipients.iter().map(|p| p.email.to_lowercase()).collect();
    let mut found = HashMap::new();
    for item in app.store.items_of_kind(&app.store.contact_folders(user.id)?, crate::model::ItemKind::Contact, 20_000)? {
        let Some(c) = item?.contact() else { continue };
        for email in c.emails.iter().map(|e| e.to_lowercase()).filter(|e| wanted.contains(e)) {
            found.entry(email).or_insert_with(|| {
                let name = if !c.display_name.is_empty() { c.display_name.clone() } else { format!("{} {}", c.first_name, c.last_name).trim().to_string() };
                MergeFields { first_name: c.first_name.clone(), last_name: c.last_name.clone(), name, company: c.company.clone(), job_title: c.job_title.clone(), email: String::new() }
            });
        }
    }
    Ok(found)
}

/// The fields of a recipient: from the caller's contacts, else from the
/// directory (accounts on this server), else from the address itself.
fn merge_fields(app: &Shared, person: &Person, contacts: &HashMap<String, MergeFields>) -> anyhow::Result<MergeFields> {
    let email = person.email.trim().to_string();
    let named = |name: &str, job_title: String| {
        let (first, last) = name.trim().split_once(char::is_whitespace).unwrap_or((name.trim(), ""));
        MergeFields { first_name: first.into(), last_name: last.trim().into(), name: name.into(), job_title, ..Default::default() }
    };
    let mut f = if let Some(known) = contacts.get(&email.to_lowercase()) {
        known.clone()
    } else {
        let account = match app.store.resolve_address(&email)? {
            Some((id, _)) => app.store.user(id)?.filter(|u| u.kind == "user"),
            None => None,
        };
        match account {
            Some(u) => named(&u.name, app.store.profile(u.id)?.title),
            None => named(&person.name, String::new()),
        }
    };
    f.email = email;
    for v in [&mut f.first_name, &mut f.last_name, &mut f.name, &mut f.company, &mut f.job_title] {
        *v = v.chars().take(MAX_FIELD).collect();
    }
    Ok(f)
}

/// Replace `{{placeholders}}` (German or English names, any case) with a
/// recipient's fields; `escape` for HTML. Unknown placeholders stay, and so
/// does what would make more than a very long message of it.
pub(crate) fn fill_placeholders(template: &str, f: &MergeFields, escape: bool) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    let most = template.len() + (4 << 20);
    while let Some(i) = rest.find("{{").filter(|_| out.len() < most) {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let Some(j) = after.find("}}").filter(|j| *j <= 40) else {
            out.push_str("{{");
            rest = after;
            continue;
        };
        let key = after[..j].trim().to_lowercase().replace([' ', '_', '-'], "");
        let value = match key.as_str() {
            "vorname" | "firstname" => Some(&f.first_name),
            "nachname" | "lastname" => Some(&f.last_name),
            "name" => Some(&f.name),
            "firma" | "company" => Some(&f.company),
            "position" | "jobtitle" | "title" => Some(&f.job_title),
            "email" | "e-mail" => Some(&f.email),
            _ => None,
        };
        match value {
            Some(v) if escape => out.push_str(&v.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")),
            Some(v) => out.push_str(v),
            None => out.push_str(&rest[i..i + 2 + j + 2]),
        }
        rest = &after[j + 2..];
    }
    out.push_str(rest);
    out
}

/// What is different in each message of a mail merge.
#[derive(serde::Serialize)]
struct Personal {
    to: String,
    subject: String,
    text: String,
    html: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Merge {
    #[serde(flatten)]
    compose: Compose,
    /// Only build the message for this recipient (preview), don't send.
    #[serde(default)]
    preview: Option<String>,
    /// Send the first recipient's message to the sender only.
    #[serde(default)]
    test: bool,
}

/// POST /merge — one message per address in `to`, with `{{placeholders}}`
/// filled from the recipient's contact (first name, last name, name,
/// company, position, e-mail). Messages go out through the scheduled-mail
/// queue, a few seconds apart; `sendAt` starts them later. Cc and Bcc are
/// not allowed (every message would carry them).
pub fn merge(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let mut m: Merge = parse(body)?;
    // The files go into the queue as they came.
    let mut rest: serde_json::Map<String, Value> = if m.preview.is_some() { Default::default() } else { parse(body)? };
    m.compose.attachments.clear();
    if !m.compose.cc.trim().is_empty() || !m.compose.bcc.trim().is_empty() {
        return Err(bad("A mail merge has no Cc or Bcc."));
    }
    let mut seen = HashSet::new();
    let recipients: Vec<Person> = parse_addresses(&m.compose.to).into_iter().filter(|p| seen.insert(p.email.to_ascii_lowercase())).collect();
    if recipients.is_empty() {
        return Err(bad("at least one recipient is required"));
    }
    if recipients.len() > MAX_MERGE {
        return Err(bad(format!("A mail merge goes to at most {MAX_MERGE} recipients.")));
    }
    if m.preview.is_none() {
        // Every message must be one the account may send (From address etc.).
        build_outgoing(app, user, &mut m.compose)?;
    }
    let c = &m.compose;
    let contacts = merge_contacts(app, user, &recipients).map_err(internal)?;
    let render = |p: &Person| -> anyhow::Result<Personal> {
        let f = merge_fields(app, p, &contacts)?;
        Ok(Personal {
            to: if p.name.is_empty() { p.email.clone() } else { format!("\"{}\" <{}>", p.name.replace('"', ""), p.email) },
            subject: fill_placeholders(&c.subject, &f, false),
            text: fill_placeholders(&c.text, &f, false),
            html: c.html.as_ref().map(|h| fill_placeholders(h, &f, true)),
        })
    };
    if let Some(addr) = &m.preview {
        let p = recipients.iter().find(|p| p.email.eq_ignore_ascii_case(addr)).unwrap_or(&recipients[0]);
        let mut v = json!(render(p).map_err(internal)?);
        v["count"] = json!(recipients.len());
        return Ok(v);
    }
    for k in ["to", "subject", "text", "html", "preview", "test", "draftId", "hold", "sendAt", "answering", "inReplyTo"] {
        rest.remove(k);
    }
    let rest = Value::Object(rest).to_string();
    // A message as the queue keeps it: its own part and the rest.
    let whole = |own: &Personal| {
        let own = json!(own).to_string();
        let join = if rest.len() > 2 { "," } else { "" };
        [&own[..own.len() - 1], join, &rest[1..]].concat()
    };
    let start = c.send_at.filter(|t| *t > crate::store::now()).unwrap_or_else(crate::store::now);
    if m.test {
        let mut v = render(&recipients[0]).map_err(internal)?;
        v.to = user.email.clone();
        v.subject = format!("[Test] {}", v.subject);
        app.store.schedule_mail(user.id, crate::store::now(), &v.subject, &user.email, &whole(&v)).map_err(internal)?;
        return Ok(json!({ "ok": true, "test": true }));
    }
    let mut size = 0;
    let messages = recipients.iter().enumerate().map(|(i, p)| {
        let own = render(p)?;
        let body = whole(&own);
        size += body.len();
        if size > MAX_MERGED {
            anyhow::bail!("The messages of this mail merge are too large together. Send it to fewer people at once, or leave out attachments.");
        }
        // Two seconds apart, so a large merge doesn't arrive as one burst.
        Ok((start + (i as i64) * 2, own.subject, p.email.clone(), body))
    });
    app.store.schedule_mails(user.id, messages).map_err(internal)?;
    if let Some(did) = c.draft_id
        && let Ok(item) = own_item(app, user, did)
    {
        let _ = app.store.delete_item(item.id, WRITER);
    }
    app.store.audit(&user.email, "mail.merge", &format!("{} recipients", recipients.len()));
    Ok(json!({ "ok": true, "count": recipients.len(), "first": start, "last": start + (recipients.len() as i64 - 1) * 2 }))
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn placeholders() {
        let f = MergeFields { first_name: "Anna".into(), last_name: "Becker".into(), name: "Anna Becker".into(), company: "A&B <GmbH>".into(), job_title: "CEO".into(), email: "anna@example.com".into() };
        assert_eq!(fill_placeholders("Hallo {{Vorname}} {{ nachname }}, {{Firma}} / {{company}} {{x}} {{", &f, false), "Hallo Anna Becker, A&B <GmbH> / A&B <GmbH> {{x}} {{");
        assert_eq!(fill_placeholders("<b>{{Firma}}</b> {{E-Mail}} {{first_name}}", &f, true), "<b>A&amp;B &lt;GmbH&gt;</b> anna@example.com Anna");
    }
}
