//! Junk Email in the web app: marking a message as junk or not junk (which
//! also teaches the spam filter, see `antispam::bayes`), and the mailbox's
//! safe and blocked senders.

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::json;

use super::{ApiResult, WRITER, bad, internal, own_item, parse, role_folder};
use crate::app::Shared;
use crate::store::User;

/// POST /junk {id, junk, sender: "block" | "safe" | null}: into Junk Email
/// or back into the inbox; optionally the sender on the blocked or safe list.
pub fn mark(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        junk: bool,
        #[serde(default)]
        sender: Option<String>,
    }
    let b: B = parse(body)?;
    let item = own_item(app, user, b.id)?;
    let target = role_folder(app, user, if b.junk { "junkemail" } else { "inbox" })?;
    if let Some(what) = b.sender.as_deref() {
        let raw = app.store.mime(item.id).map_err(internal)?.unwrap_or_default();
        let from = crate::mime::parse_meta(&raw).from.map(|p| p.email).unwrap_or_default();
        if from.is_empty() {
            return Err(bad("The message has no sender."));
        }
        app.store.junk_sender_set(user.id, &from, what == "block").map_err(internal)?;
    }
    app.store.move_item(item.id, target.id, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true, "folder": target.id }))
}

/// GET /junk/senders: the safe and blocked senders.
pub fn senders(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "senders": app.store.junk_senders(user.id).map_err(internal)? }))
}

/// POST /junk/sender {entry, blocked}: add or change; {entry, remove: true}: remove.
pub fn set_sender(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        entry: String,
        #[serde(default)]
        blocked: bool,
        #[serde(default)]
        remove: bool,
    }
    let b: B = parse(body)?;
    if b.remove {
        app.store.junk_sender_remove(user.id, &b.entry).map_err(internal)?;
    } else if crate::antispam::senders::normalize(&b.entry).is_none() {
        return Err(bad("Enter an address (name@example.com) or a domain (example.com)."));
    } else {
        app.store.junk_sender_set(user.id, &b.entry, b.blocked).map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
}
