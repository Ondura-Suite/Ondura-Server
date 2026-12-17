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

fn people(app: &Shared, ids: &[i64], now: i64) -> Result<Value, (axum::http::StatusCode, String)> {
    let mut ids: Vec<i64> = ids.iter().copied().filter(|i| *i > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(MAX_PEOPLE);
    let choices = app.store.presence_choices(&ids).map_err(internal)?;
    let mut out = Map::new();
    for id in ids {
        let choice = choices.get(&id).map(String::as_str).unwrap_or("auto");
        out.insert(id.to_string(), json!(crate::presence::status(choice, id, app.calls.in_call(id), now)));
    }
    Ok(Value::Object(out))
}

fn me(app: &Shared, user: &User, now: i64) -> Result<Value, (axum::http::StatusCode, String)> {
    let choice = app.store.presence_choice(user.id).map_err(internal)?;
    Ok(json!({ "status": crate::presence::status(&choice, user.id, app.calls.in_call(user.id), now), "choice": choice }))
}

/// GET /presence?users=1,2,3 — the status of people (and one's own).
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let now = crate::store::now();
    let ids: Vec<i64> = super::mail_api::decode(query_param(query, "users").unwrap_or("")).split(',').filter_map(|v| v.trim().parse().ok()).collect();
    Ok(json!({ "me": me(app, user, now)?, "people": people(app, &ids, now)? }))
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
    Ok(json!({ "me": me(app, user, now)?, "people": people(app, &r.users, now)? }))
}
