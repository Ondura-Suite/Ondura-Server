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
        "counts": app.store.plan_card_counts(id).map_err(internal)?.into_iter().map(|(k, (c, a))| (k.to_string(), json!({ "comments": c, "attachments": a }))).collect::<serde_json::Map<_, _>>(),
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
        /// A saved template, or a template given in full (built-in ones).
        #[serde(default)]
        template: Option<i64>,
        #[serde(default)]
        spec: Option<crate::plans::Template>,
        /// Day the template's dates count from (Unix time).
        #[serde(default)]
        start: Option<i64>,
    }
    let b: B = parse(body)?;
    if app.store.drive_kind(b.drive).map_err(internal)?.as_deref() != Some("library") {
        return Err(bad("Plans belong to a library."));
    }
    let role = app.store.role_in_drive(user.id, b.drive).map_err(internal)?.ok_or_else(not_found)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let template = match (b.template, b.spec) {
        (Some(tid), _) => {
            let t = app.store.plan_template(tid).map_err(internal)?.ok_or_else(not_found)?;
            app.store.role_in_drive(user.id, t.drive_id).map_err(internal)?.ok_or_else(not_found)?;
            Some(t.template)
        }
        (None, Some(spec)) => Some(spec),
        (None, None) => None,
    };
    let id = match template {
        Some(t) => {
            let start = b.start.unwrap_or_else(crate::store::now);
            app.store.create_plan_from_template(b.drive, &b.name, &t, start, user.id).map_err(|e| bad(e.to_string()))?
        }
        None => app.store.create_plan(b.drive, &b.name, &b.bucket, user.id).map_err(internal)?,
    };
    Ok(json!({ "id": id }))
}

/// GET /plan/templates — saved templates of the caller's libraries.
pub fn templates(app: &Shared, user: &User) -> ApiResult {
    let drives: Vec<(i64, String, bool)> = app
        .store
        .plans_libraries(user.id)
        .map_err(internal)?;
    let ids: Vec<i64> = drives.iter().map(|d| d.0).collect();
    let list = app.store.plan_templates(&ids).map_err(internal)?;
    Ok(json!({ "templates": list.iter().map(|t| {
        let lib = drives.iter().find(|d| d.0 == t.drive_id);
        json!({
            "id": t.id, "name": t.name, "library": lib.map(|d| d.1.clone()).unwrap_or_default(),
            "canDelete": lib.is_some_and(|d| d.2), "hasDates": t.template.has_dates(),
            "buckets": t.template.buckets.len(), "tasks": t.template.buckets.iter().map(|b| b.cards.len()).sum::<usize>(),
        })
    }).collect::<Vec<_>>() }))
}

/// POST /plan/template { plan, name } — save a plan's structure as a template
/// of its library.
pub fn save_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        plan: i64,
        name: String,
    }
    let b: B = parse(body)?;
    let plan = writable(app, user, b.plan)?;
    let t = app.store.plan_as_template(plan.id).map_err(internal)?;
    let id = app.store.save_plan_template(plan.drive_id, &b.name, &t, user.id).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "id": id }))
}

/// POST /plan/template/delete { id } — editors of the template's library.
pub fn delete_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let t = app.store.plan_template(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let role = app.store.role_in_drive(user.id, t.drive_id).map_err(internal)?.ok_or_else(not_found)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    app.store.delete_plan_template(t.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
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

/// The card's plan and the caller's role there.
fn card_role(app: &Shared, user: &User, card: i64) -> Result<(Card, Plan, Role), (StatusCode, String)> {
    let c = app.store.card(card).map_err(internal)?.ok_or_else(not_found)?;
    let (plan, role) = plan_role(app, user, c.plan_id)?;
    Ok((c, plan, role))
}

/// GET /plan/card/detail?id= — comments and attachments of a card.
pub fn card_detail(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = query_param(query, "id").and_then(|v| v.parse().ok()).ok_or_else(|| bad("id required"))?;
    let (_, plan, _) = card_role(app, user, id)?;
    // Files in folders the caller may not open are left out.
    let attachments: Vec<_> = app
        .store
        .plan_attachments(id)
        .map_err(internal)?
        .into_iter()
        .filter(|a| a.item_id.is_none_or(|i| super::drive_api::role_at(app, user, plan.drive_id, Some(i)).is_ok()))
        .collect();
    Ok(json!({ "comments": app.store.plan_comments(id).map_err(internal)?, "attachments": attachments }))
}

/// POST /plan/card/comment — `{ "id", "body" }`. Any member of the library
/// may comment; the assignees and the card's creator get a notice.
pub fn add_comment(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        body: String,
    }
    let b: B = parse(body)?;
    let (card, plan, _) = card_role(app, user, b.id)?;
    let cid = app.store.add_plan_comment(card.id, user.id, &b.body).map_err(|e| bad(e.to_string()))?;
    let actor = crate::activity::display_name(user);
    let mut notify = card.assignees.clone();
    notify.push(card.created_by);
    notify.sort_unstable();
    notify.dedup();
    let text: String = b.body.trim().chars().take(200).collect();
    for u in notify {
        if app.store.role_in_drive(u, plan.drive_id).ok().flatten().is_some() {
            let _ = app.store.add_activity(u, (user.id, &actor), "plan_comment", &card.title, &text, &format!("/tasks#plan={}", plan.id));
        }
    }
    Ok(json!({ "id": cid }))
}

/// POST /plan/card/comment/delete — by its author or a library owner.
pub fn delete_comment(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (task, author) = app.store.plan_comment(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, _, role) = card_role(app, user, task)?;
    if author != user.id && !role.can_admin() {
        return Err((StatusCode::FORBIDDEN, "You can only delete your own comments.".into()));
    }
    app.store.delete_plan_comment(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /plan/card/attach — `{ "id", "item" }` for a file or document of the
/// plan's library, or `{ "id", "url", "name" }` for a web link.
pub fn attach(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        item: Option<i64>,
        #[serde(default)]
        url: String,
        #[serde(default)]
        name: String,
    }
    let b: B = parse(body)?;
    let (card, plan, role) = card_role(app, user, b.id)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    let id = match b.item {
        Some(item) => {
            let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
            if it.drive_id != plan.drive_id || it.kind == "folder" || app.store.is_trashed(item).map_err(internal)? {
                return Err(bad("Only files and documents of the plan's library can be attached."));
            }
            super::drive_api::role_at(app, user, it.drive_id, Some(it.id))?;
            app.store.add_plan_attachment(card.id, Some(item), "", "", user.id)
        }
        None => {
            let url = b.url.trim();
            if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() > 2000 || url.contains(char::is_whitespace) {
                return Err(bad("Enter a web address starting with https://."));
            }
            let name = if b.name.trim().is_empty() { url } else { b.name.trim() };
            app.store.add_plan_attachment(card.id, None, url, name, user.id)
        }
    }
    .map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "id": id }))
}

/// POST /plan/card/attach/delete — `{ "id" }` of the attachment.
pub fn detach(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let task = app.store.plan_attachment_task(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, _, role) = card_role(app, user, task)?;
    if !role.can_write() {
        return Err(forbidden());
    }
    app.store.delete_plan_attachment(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}
