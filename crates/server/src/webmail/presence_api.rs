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
    /// A new choice: `auto`, `busy`, `away`, `offline`.
    status: Option<String>,
    /// The client signs out or quits.
    leave: bool,
    /// Whose status to return.
    users: Vec<i64>,
}

/// Everyone's status, and for some what they are doing (`call`, `meeting`).
fn people(app: &Shared, ids: &[i64], now: i64) -> Result<(Value, Value), (axum::http::StatusCode, String)> {
    let mut ids: Vec<i64> = ids.iter().copied().filter(|i| *i > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(MAX_PEOPLE);
    let choices = app.store.presence_choices(&ids).map_err(internal)?;
    let mut out = Map::new();
    let mut details = Map::new();
    for id in ids {
        let choice = choices.get(&id).map(String::as_str).unwrap_or("auto");
        let (status, detail) = of(app, id, choice, now);
        out.insert(id.to_string(), json!(status));
        if !detail.is_empty() {
            details.insert(id.to_string(), json!(detail));
        }
    }
    Ok((Value::Object(out), Value::Object(details)))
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
    let choice = app.store.presence_choice(user.id).map_err(internal)?;
    let (status, detail) = of(app, user.id, &choice, now);
    Ok(json!({ "status": status, "detail": detail, "choice": choice }))
}

/// GET /presence?users=1,2,3 — the status of people (and one's own).
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let now = crate::store::now();
    let ids: Vec<i64> = super::mail_api::decode(query_param(query, "users").unwrap_or("")).split(',').filter_map(|v| v.trim().parse().ok()).collect();
    let (people, details) = people(app, &ids, now)?;
    Ok(json!({ "me": me(app, user, now)?, "people": people, "details": details }))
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
        app.store.set_presence_choice(user.id, s).map_err(internal)?;
    }
    if r.leave {
        crate::presence::leave(user.id);
    } else if let Some(idle) = r.idle {
        crate::presence::beat(user.id, idle, now);
    } else if r.status.is_some() {
        // Choosing a status is being there.
        crate::presence::beat(user.id, false, now);
    }
    let (people, details) = people(app, &r.users, now)?;
    Ok(json!({ "me": me(app, user, now)?, "people": people, "details": details }))
}
