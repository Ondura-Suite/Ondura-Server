//! Team plans in the web app: boards of a SharePoint library (see `plans.rs`).

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use super::mail_api::query_param;
use super::{bad, internal, not_found, parse, ApiResult};
use crate::app::Shared;
use crate::cloud::Role;
use crate::plans::{Card, Plan};
use crate::store::User;

fn forbidden() -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, "You can only view this plan.".into())
}

/// The plan and the caller's role in its library (404 for non-members).
fn plan_role(app: &Shared, user: &User, id: i64) -> Result<(Plan, Role), (StatusCode, String)> {
    let plan = app.store.plan(id).map_err(internal)?.ok_or_else(not_found)?;
    let role = app.store.role_in_drive(user.id, plan.drive_id).map_err(internal)?.ok_or_else(not_found)?;
    Ok((plan, role))
}

fn writable(app: &Shared, user: &User, id: i64) -> Result<Plan, (StatusCode, String)> {
    let (plan, role) = plan_role(app, user, id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    Ok(plan)
}

/// GET /plans — plans of the caller's libraries and their open cards.
pub fn list(app: &Shared, user: &User) -> ApiResult {
    let plans: Vec<_> = app
        .store
        .plans_for(user.id)
        .map_err(internal)?
        .into_iter()
        .map(|(p, library, role)| {
            let cards = app.store.cards(p.id).unwrap_or_default();
            let open = cards.iter().filter(|c| c.progress < 100).count();
            let late = cards.iter().filter(|c| c.progress < 100 && c.due.is_some_and(|d| d < crate::store::now())).count();
            json!({ "id": p.id, "name": p.name, "driveId": p.drive_id, "library": library, "role": role, "open": open, "late": late, "total": cards.len() })
        })
        .collect();
    let assigned: Vec<_> = app
        .store
        .cards_assigned_to(user.id)
        .map_err(internal)?
        .into_iter()
        .map(|(c, plan)| json!({ "card": c, "plan": plan }))
        .collect();
    Ok(json!({ "plans": plans, "assigned": assigned }))
}

/// GET /plan?id= — a whole board.
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = query_param(query, "id").and_then(|v| v.parse().ok()).ok_or_else(|| bad("id required"))?;
    let (plan, role) = plan_role(app, user, id)?;
    let library = app.store.list_drives(user.id).map_err(internal)?.into_iter().find(|d| d.id == plan.drive_id).map(|d| d.name).unwrap_or_default();
    let members: Vec<_> = app
        .store
        .drive_members(plan.drive_id)
        .map_err(internal)?
        .into_iter()
        .map(|m| json!({ "id": m.user_id, "name": m.name, "email": m.email, "avatar": app.store.avatar_updated(m.user_id).ok().flatten() }))
        .collect();
    Ok(json!({
        "plan": plan, "library": library, "role": role.as_str(), "canWrite": role.can_write(), "canManage": role.can_admin(),
        "buckets": app.store.buckets(id).map_err(internal)?,
        "cards": app.store.cards(id).map_err(internal)?,
        "members": members,
    }))
}

/// POST /plan — `{ "drive", "name", "bucket" }`.
pub fn create(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        drive: i64,
        name: String,
        #[serde(default)]
        bucket: String,
    }
    let b: B = parse(body)?;
    if app.store.drive_kind(b.drive).map_err(internal)?.as_deref() != Some("library") {
        return Err(bad("Plans belong to a library."));
    }
    let role = app.store.role_in_drive(user.id, b.drive).map_err(internal)?.ok_or_else(not_found)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let id = app.store.create_plan(b.drive, &b.name, &b.bucket, user.id).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /plan/update — `{ "id", "name"?, "labels"? }`.
pub fn update(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        name: Option<String>,
        labels: Option<Vec<String>>,
    }
    let b: B = parse(body)?;
    writable(app, user, b.id)?;
    if let Some(n) = &b.name {
        app.store.rename_plan(b.id, n).map_err(internal)?;
    }
    if let Some(l) = &b.labels {
        app.store.set_plan_labels(b.id, l).map_err(internal)?;
    }
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

/// POST /plan/delete — library owners only.
pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (plan, role) = plan_role(app, user, b.id)?;
    if !role.can_admin() {
        return Err((StatusCode::FORBIDDEN, "Only library owners can delete a plan.".into()));
    }
    app.store.delete_plan(plan.id).map_err(internal)?;
    app.store.audit(&user.email, "plan.delete", &format!("{} (#{})", plan.name, plan.id));
    Ok(json!({ "ok": true }))
}

/// POST /plan/bucket — `{ "plan", "id"?, "name" }`: add or rename.
pub fn save_bucket(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        plan: i64,
        id: Option<i64>,
        name: String,
    }
    let b: B = parse(body)?;
    writable(app, user, b.plan)?;
    match b.id {
        Some(id) => {
            if app.store.bucket_plan(id).map_err(internal)? != Some(b.plan) {
                return Err(not_found());
            }
            app.store.rename_bucket(id, &b.name).map_err(internal)?;
            Ok(json!({ "id": id }))
        }
        None => Ok(json!({ "id": app.store.add_bucket(b.plan, &b.name).map_err(|e| bad(e.to_string()))? })),
    }
}

fn bucket_writable(app: &Shared, user: &User, bucket: i64) -> Result<i64, (StatusCode, String)> {
    let plan = app.store.bucket_plan(bucket).map_err(internal)?.ok_or_else(not_found)?;
    writable(app, user, plan)?;
    Ok(plan)
}

/// POST /plan/bucket/move — `{ "id", "index" }`.
pub fn move_bucket(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        index: usize,
    }
    let b: B = parse(body)?;
    bucket_writable(app, user, b.id)?;
    app.store.move_bucket(b.id, b.index).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /plan/bucket/delete — removes the bucket's cards too.
pub fn delete_bucket(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    bucket_writable(app, user, b.id)?;
    app.store.delete_bucket(b.id).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// POST /plan/card — `{ "card": {...} }`; `id` 0 or missing creates one.
/// Assignees must be members of the library; newly assigned people get a
/// notice.
pub fn save_card(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        card: Card,
    }
    let b: B = parse(body)?;
    let plan = writable(app, user, b.card.plan_id)?;
    let members: Vec<i64> = app.store.drive_members(plan.drive_id).map_err(internal)?.into_iter().map(|m| m.user_id).collect();
    if b.card.assignees.iter().any(|a| !members.contains(a)) {
        return Err(bad("Only members of the library can be assigned."));
    }
    let before: Vec<i64> = if b.card.id > 0 {
        let old = app.store.card(b.card.id).map_err(internal)?.filter(|c| c.plan_id == plan.id).ok_or_else(not_found)?;
        old.assignees
    } else {
        Vec::new()
    };
    let id = app.store.save_card(&b.card, user.id).map_err(|e| bad(e.to_string()))?;
    let card = app.store.card(id).map_err(internal)?.ok_or_else(not_found)?;
    let actor = crate::activity::display_name(user);
    for a in card.assignees.iter().filter(|a| !before.contains(a)) {
        let _ = app.store.add_activity(*a, (user.id, &actor), "plan_assigned", &card.title, &plan.name, &format!("/tasks#plan={}", plan.id));
    }
    Ok(json!({ "card": card }))
}

/// POST /plan/card/move — `{ "id", "bucket", "index" }`.
pub fn move_card(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        bucket: i64,
        index: usize,
    }
    let b: B = parse(body)?;
    let card = app.store.card(b.id).map_err(internal)?.ok_or_else(not_found)?;
    writable(app, user, card.plan_id)?;
    app.store.move_card(b.id, b.bucket, b.index).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// POST /plan/card/delete.
pub fn delete_card(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let card = app.store.card(b.id).map_err(internal)?.ok_or_else(not_found)?;
    writable(app, user, card.plan_id)?;
    app.store.delete_card(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}
