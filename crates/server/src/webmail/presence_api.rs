//! Presence in Ondura Meet (see [`crate::presence`]).

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::mail_api::query_param;
use super::{ApiResult, bad, internal, parse};
use crate::app::Shared;
use crate::store::User;

/// Most people asked about at once.
const MAX_PEOPLE: usize = 500;

#[derive(Deserialize, Default)]
#[serde(default)]
struct Report {
    /// A heartbeat: whether the person is idle at this client.
    idle: Option<bool>,
    /// A new choice: `auto`, `busy`, `dnd`, `brb`, `away`, `offline`.
    status: Option<String>,
    /// With `status`: when it goes back to `auto` (Unix seconds, 0 = stays).
    until: i64,
    /// A new status message (an empty text clears it).
    note: Option<crate::presence::Note>,
    /// The client signs out or quits.
    leave: bool,
    /// Whose status to return.
    users: Vec<i64>,
}

/// What `people` answers besides the status: what some are doing (`call`,
/// `meeting`), their status messages and out-of-office notes.
struct More {
    details: Value,
    notes: Value,
    oof: Value,
}

/// Everyone's status, and what more there is to say about them.
fn people(app: &Shared, viewer: i64, ids: &[i64], now: i64) -> Result<(Value, More), (axum::http::StatusCode, String)> {
    let mut ids: Vec<i64> = ids.iter().copied().filter(|i| *i > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(MAX_PEOPLE);
    let choices = app.store.presences(&ids).map_err(internal)?;
    let mut out = Map::new();
    let mut details = Map::new();
    let mut notes = Map::new();
    let mut oof = Map::new();
    for id in ids {
        // Someone who blocked the viewer shows as offline, with nothing more.
        if app.store.settings(id).is_ok_and(|s| s.meet.blocked.contains(&viewer)) {
            out.insert(id.to_string(), json!("offline"));
            continue;
        }
        let choice = choices.get(&id).cloned().unwrap_or_default();
        let (status, detail) = of(app, id, &choice.status, now);
        out.insert(id.to_string(), json!(status));
        if !detail.is_empty() {
            details.insert(id.to_string(), json!(detail));
        }
        if !choice.note.text.is_empty() {
            notes.insert(id.to_string(), json!(choice.note));
        }
        if let Some(text) = out_of_office(app, id, now) {
            oof.insert(id.to_string(), json!(text));
        }
    }
    Ok((Value::Object(out), More { details: Value::Object(details), notes: Value::Object(notes), oof: Value::Object(oof) }))
}

/// The internal automatic reply of someone who is out of office now (Teams
/// shows it on their card and in a chat with them), as plain text.
fn out_of_office(app: &Shared, id: i64, now: i64) -> Option<String> {
    let s = app.store.settings(id).ok()?;
    if !s.oof.active(now) {
        return None;
    }
    let text = crate::mime::html_to_text(&s.oof.internal_reply);
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(400).collect();
    Some(if text.is_empty() { " ".into() } else { text })
}

/// Status and detail of one person (see [`crate::presence::status_detail`]).
fn of(app: &Shared, id: i64, choice: &str, now: i64) -> (&'static str, &'static str) {
    crate::presence::status_detail(choice, id, app.calls.doing(id), || crate::presence::in_appointment(id, now, || in_appointment(app, id, now)), now)
}

/// A busy appointment right now that isn't a whole-day one.
fn in_appointment(app: &Shared, id: i64, now: i64) -> bool {
    crate::calendar::busy_times(app, id, now, now + 1)
        .map(|b| b.iter().any(|b| b.status == crate::model::BusyStatus::Busy && b.start <= now && b.end > now && b.end - b.start < 86_400))
        .unwrap_or(false)
}

fn me(app: &Shared, user: &User, now: i64) -> Result<Value, (axum::http::StatusCode, String)> {
    let choice = app.store.presence(user.id).map_err(internal)?;
    let (status, detail) = of(app, user.id, &choice.status, now);
    let note = if choice.note.text.is_empty() { Value::Null } else { json!(choice.note) };
    Ok(json!({ "status": status, "detail": detail, "choice": choice.status, "until": choice.until, "note": note, "oof": out_of_office(app, user.id, now).is_some() }))
}

fn answer(app: &Shared, user: &User, ids: &[i64], now: i64) -> ApiResult {
    let (people, more) = people(app, user.id, ids, now)?;
    Ok(json!({ "me": me(app, user, now)?, "people": people, "details": more.details, "notes": more.notes, "oof": more.oof }))
}

/// GET /presence?users=1,2,3 — the status of people (and one's own).
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let now = crate::store::now();
    let ids: Vec<i64> = super::mail_api::decode(query_param(query, "users").unwrap_or("")).split(',').filter_map(|v| v.trim().parse().ok()).collect();
    answer(app, user, &ids, now)
}

/// POST /presence { idle?, status?, leave?, users? } — a heartbeat, a new
/// choice or signing off; returns one's own status and that of `users`.
pub fn post(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let r: Report = if body.is_empty() { Report::default() } else { parse(body)? };
    let now = crate::store::now();
    if let Some(s) = &r.status {
        if !crate::presence::CHOICES.contains(&s.as_str()) {
            return Err(bad("Unknown status."));
        }
        if r.until > 0 && r.until <= now {
            return Err(bad("The time has passed."));
        }
        app.store.set_presence_until(user.id, s, r.until).map_err(internal)?;
    }
    if let Some(n) = &r.note {
        app.store.set_presence_note(user.id, n).map_err(internal)?;
    }
    if r.leave {
        crate::presence::leave(user.id);
    } else if let Some(idle) = r.idle {
        crate::presence::beat(user.id, idle, now);
    } else if r.status.is_some() || r.note.is_some() {
        // Choosing a status is being there.
        crate::presence::beat(user.id, false, now);
    }
    answer(app, user, &r.users, now)
}
