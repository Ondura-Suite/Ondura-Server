//! Sites in the web app: a team's home with several libraries and lists
//! (see `sites.rs`).

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};

use super::drive_api::not_stored;
use super::mail_api::query_param;
use super::{bad, internal, not_found, parse, ApiResult};
use crate::app::Shared;
use crate::cloud::Role;
use crate::http::room_for_list;
use crate::sites::{ListColumn, SiteInvite};
use crate::store::User;

fn forbidden(msg: &str) -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, msg.into())
}

/// The caller's role in a site (404 for non-members).
fn site_role(app: &Shared, user: &User, site: i64) -> Result<Role, (StatusCode, String)> {
    app.store.site_role(site, user.id).map_err(internal)?.ok_or_else(not_found)
}

fn owner(app: &Shared, user: &User, site: i64) -> Result<(), (StatusCode, String)> {
    if site_role(app, user, site)?.can_admin() { Ok(()) } else { Err(forbidden("Only the site's owners can do that.")) }
}

fn id_param(query: &str, k: &str) -> Result<i64, (StatusCode, String)> {
    query_param(query, k).and_then(|v| v.parse().ok()).ok_or_else(|| bad(format!("{k} required")))
}

/// GET /sites
pub fn list(app: &Shared, user: &User) -> ApiResult {
    let mut sites = Vec::new();
    for (s, r) in app.store.sites_for(user.id).map_err(internal)? {
        let libraries = app.store.site_drives(s.id).map_err(internal)?;
        sites.push(json!({ "id": s.id, "name": s.name, "description": s.description, "role": r.as_str(), "libraries": libraries }));
    }
    Ok(json!({ "sites": sites }))
}

/// GET /site?id= — the site with its members, the libraries the caller can
/// open, and its lists.
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id = id_param(query, "id")?;
    let role = site_role(app, user, id)?;
    let site = app.store.site(id).map_err(internal)?.ok_or_else(not_found)?;
    let mut libraries = Vec::new();
    for d in app.store.site_drives(id).map_err(internal)? {
        if let (Some(r), Some(name)) = (app.store.role_in_drive(user.id, d).map_err(internal)?, app.store.drive_name(d).map_err(internal)?) {
            libraries.push(json!({ "id": d, "name": name, "role": r.as_str() }));
        }
    }
    Ok(json!({
        "site": site,
        "role": role.as_str(),
        "members": app.store.site_members(id).map_err(internal)?,
        "libraries": libraries,
        "lists": app.store.site_lists(id).map_err(internal)?,
        "upcoming": app.store.site_events(id, crate::store::now() - 3600, crate::store::now() + 60 * 86_400).map_err(internal)?.into_iter().take(5).collect::<Vec<_>>(),
        "pages": app.store.site_pages(id).map_err(internal)?.into_iter().map(|p| {
            let excerpt = crate::sites::excerpt(&p.body, 220);
            json!({ "id": p.id, "title": p.title, "news": p.news, "excerpt": excerpt, "updated": p.updated, "updatedBy": p.updated_by, "created": p.created, "createdBy": p.created_by })
        }).collect::<Vec<_>>(),
    }))
}

/// POST /site { id?, name, description }
pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: Option<i64>,
        name: String,
        #[serde(default)]
        description: String,
    }
    let b: B = parse(body)?;
    let id = match b.id {
        Some(id) => {
            owner(app, user, id)?;
            app.store.update_site(id, &b.name, &b.description).map_err(internal)?;
            id
        }
        None => app.store.create_site(user.id, &b.name, &b.description).map_err(internal)?,
    };
    Ok(json!({ "id": id }))
}

/// POST /site/from-template { template, name, description, lang } — a new
/// site with libraries, lists, a notebook and a first page.
pub fn from_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        template: String,
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let id = match b.template.strip_prefix("saved:") {
        Some(t) => {
            let t: i64 = t.parse().map_err(|_| bad("Unknown template."))?;
            let (_, bp) = app.store.saved_site_template(t).map_err(internal)?.ok_or_else(not_found)?;
            crate::site_templates::create_from_blueprint(&app.store, user.id, &by, &bp, &b.name, &b.description)
        }
        None => crate::site_templates::create(&app.store, user.id, &by, &b.template, &b.name, &b.description, b.lang != "en"),
    }
    .map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// GET /site/templates — templates saved from sites, for everyone.
pub fn saved_templates(app: &Shared, user: &User) -> ApiResult {
    let list = app.store.saved_site_templates().map_err(internal)?;
    let list: Vec<Value> = list
        .into_iter()
        .map(|t| {
            let mine = t.created_by == user.id || user.is_admin;
            let mut v = serde_json::to_value(&t).unwrap_or_default();
            v["canDelete"] = json!(mine);
            v
        })
        .collect();
    Ok(json!({ "templates": list }))
}

/// POST /site/save-template { site, name, description, notebookPages } —
/// keep a site's structure as a template (site owners).
pub fn save_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        site: i64,
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default = "yes")]
        notebook_pages: bool,
    }
    fn yes() -> bool {
        true
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    let bp = app.store.site_blueprint(b.site, user.id, b.notebook_pages).map_err(internal)?;
    let id = app.store.save_site_template(&b.name, &b.description, &bp, user.id).map_err(internal)?;
    app.store.audit(&user.email, "site.template.save", &format!("{} -> {id}", b.site));
    Ok(json!({ "id": id }))
}

/// POST /site/template/delete { id } — its creator or an admin.
pub fn delete_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (by, _) = app.store.saved_site_template(b.id).map_err(internal)?.ok_or_else(not_found)?;
    if by != user.id && !user.is_admin {
        return Err((StatusCode::FORBIDDEN, "Only its creator or an admin can delete this template.".into()));
    }
    app.store.delete_site_template(b.id).map_err(internal)?;
    app.store.audit(&user.email, "site.template.delete", &b.id.to_string());
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
pub(super) struct Id {
    pub(super) id: i64,
}

/// POST /site/delete { id } — the libraries stay.
pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    owner(app, user, b.id)?;
    let files = app.store.files_below(None, None, Some(b.id)).map_err(internal)?;
    let channels = app.store.site_channels(b.id).map_err(internal)?;
    app.store.delete_site(b.id).map_err(internal)?;
    remove_files(app, files);
    for ch in channels {
        let _ = std::fs::remove_dir_all(app.cfg.cloud.files_dir(&app.cfg.data_dir).join("chat-files").join(ch.0.to_string()));
    }
    app.store.audit(&user.email, "site.delete", &b.id.to_string());
    Ok(json!({ "ok": true }))
}

/// POST /site/member { site, email, role } — add or change a member.
pub fn set_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        email: String,
        role: String,
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    let target = app.store.user_of_address(&b.email).map_err(internal)?.filter(|u| u.kind == "user" && u.enabled).ok_or_else(|| bad("No account with that address."))?;
    let role = match b.role.as_str() {
        "owner" => Role::Owner,
        "editor" => Role::Editor,
        "viewer" => Role::Viewer,
        _ => return Err(bad("unknown role")),
    };
    app.store.set_site_member(b.site, target.id, role).map_err(internal)?;
    let name = app.store.site(b.site).map_err(internal)?.map(|s| s.name).unwrap_or_default();
    let _ = app.store.add_activity(target.id, (user.id, &user.name), "site_member", &name, "", &format!("/sharepoint/site/{}", b.site));
    app.store.audit(&user.email, "share.site", &format!("{} {} {}", name, target.email, role.as_str()));
    Ok(json!({ "members": app.store.site_members(b.site).map_err(internal)? }))
}

/// POST /site/member/delete { site, user }
pub fn remove_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        user: i64,
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    app.store.remove_site_member(b.site, b.user).map_err(internal)?;
    app.store.audit(&user.email, "share.site.remove", &format!("site #{} account #{}", b.site, b.user));
    Ok(json!({ "members": app.store.site_members(b.site).map_err(internal)? }))
}

/// POST /site/library { site, name?, drive? } — make a new library in the
/// site, or add an existing one the caller owns.
pub fn add_library(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        #[serde(default)]
        name: String,
        drive: Option<i64>,
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    let drive = match b.drive {
        Some(d) => {
            if app.store.drive_kind(d).map_err(internal)?.as_deref() != Some("library") || app.store.role_in_drive(user.id, d).map_err(internal)? != Some(Role::Owner) {
                return Err(forbidden("You can only add libraries you own."));
            }
            d
        }
        None => {
            let name = b.name.trim();
            if name.is_empty() {
                return Err(bad("A library needs a name."));
            }
            app.store.create_library(user.id, name).map_err(internal)?
        }
    };
    app.store.add_site_drive(b.site, drive).map_err(internal)?;
    Ok(json!({ "drive": drive }))
}

/// POST /site/library/remove { site, drive } — the library itself stays.
pub fn remove_library(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        drive: i64,
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    app.store.remove_site_drive(b.site, b.drive).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /site/list { site, id?, name, columns } — owners create and change lists.
pub fn save_list(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        id: Option<i64>,
        name: String,
        #[serde(default)]
        columns: Vec<ListColumn>,
    }
    let b: B = parse(body)?;
    owner(app, user, b.site)?;
    if let Some(id) = b.id
        && app.store.site_list(id).map_err(internal)?.is_none_or(|l| l.site_id != b.site)
    {
        return Err(not_found());
    }
    let id = app.store.save_site_list(b.site, b.id, &b.name, b.columns).map_err(internal)?;
    Ok(json!({ "id": id, "list": app.store.site_list(id).map_err(internal)? }))
}

/// The list and the caller's role in its site.
fn list_role(app: &Shared, user: &User, id: i64) -> Result<(crate::sites::List, Role), (StatusCode, String)> {
    let list = app.store.site_list(id).map_err(internal)?.ok_or_else(not_found)?;
    let role = site_role(app, user, list.site_id)?;
    Ok((list, role))
}

/// POST /site/list/delete { id }
pub fn delete_list(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (list, role) = list_role(app, user, b.id)?;
    if !role.can_admin() {
        return Err(forbidden("Only the site's owners can delete lists."));
    }
    let files = app.store.files_below(None, Some(list.id), None).map_err(internal)?;
    app.store.delete_site_list(list.id).map_err(internal)?;
    remove_files(app, files);
    app.store.audit(&user.email, "site.list.delete", &list.name);
    Ok(json!({ "ok": true }))
}

/// GET /site/list?id= — the list with its items.
pub fn get_list(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (list, role) = list_role(app, user, id_param(query, "id")?)?;
    let _room = room_for_list(app.store.list_size(list.id).map_err(internal)?).map_err(internal)?;
    let items = app.store.list_items(list.id).map_err(internal)?;
    let views = app.store.list_views(list.id, user.id).map_err(internal)?;
    Ok(json!({ "list": list, "items": items, "role": role.as_str(), "views": views, "me": user.id }))
}

/// POST /site/list/item { list, id?, title, values } — editors add and change items.
pub fn save_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        list: i64,
        id: Option<i64>,
        title: String,
        #[serde(default)]
        values: BTreeMap<String, Value>,
    }
    let b: B = parse(body)?;
    let (list, role) = list_role(app, user, b.list)?;
    if !role.can_write() {
        return Err(forbidden("You can only view this list."));
    }
    if let Some(id) = b.id
        && app.store.list_item_list(id).map_err(internal)? != Some(list.id)
    {
        return Err(not_found());
    }
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let id = app.store.save_list_item(&list, b.id, &b.title, b.values, &by).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /site/list/item/delete { id }
pub fn delete_item(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let list = app.store.list_item_list(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, role) = list_role(app, user, list)?;
    if !role.can_write() {
        return Err(forbidden("You can only view this list."));
    }
    let files = app.store.files_below(Some(b.id), None, None).map_err(internal)?;
    app.store.delete_list_item(b.id).map_err(internal)?;
    remove_files(app, files);
    Ok(json!({ "ok": true }))
}

/// The list and site role for an item.
fn item_role(app: &Shared, user: &User, item: i64) -> Result<(crate::sites::List, crate::sites::ListItem, Role), (StatusCode, String)> {
    let it = app.store.list_item(item).map_err(internal)?.ok_or_else(not_found)?;
    let list = app.store.list_item_list(item).map_err(internal)?.ok_or_else(not_found)?;
    let (list, role) = list_role(app, user, list)?;
    Ok((list, it, role))
}

/// Where a site's list files are kept.
fn files_dir(app: &Shared, site: i64) -> std::path::PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir).join("site-files").join(site.to_string())
}

fn remove_files(app: &Shared, files: Vec<(i64, i64)>) {
    for (id, site) in files {
        let _ = std::fs::remove_file(files_dir(app, site).join(id.to_string()));
    }
}

/// POST /site/list/file?item=&name= — attach the request body to an item.
pub fn upload_file(app: &Shared, user: &User, query: &str, headers: &axum::http::HeaderMap, body: &Bytes) -> ApiResult {
    let item: i64 = super::mail_api::query_param(query, "item").and_then(|v| v.parse().ok()).ok_or_else(|| bad("item required"))?;
    let name = super::mail_api::query_param(query, "name").map(super::mail_api::decode).unwrap_or_default();
    let (list, it, role) = item_role(app, user, item)?;
    if !role.can_write() {
        return Err(forbidden("You can only view this list."));
    }
    let ct = headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).unwrap_or("application/octet-stream");
    crate::antivirus::check_file(app, &user.email, &name, body).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let dir = files_dir(app, list.site_id);
    let mut new = crate::filestore::New::of(&dir, body).map_err(|e| not_stored(e.into()))?;
    let id = app.store.add_item_file(it.id, list.site_id, &name, ct, body.len() as i64, &by).map_err(internal)?;
    if let Err(e) = new.put(&dir.join(id.to_string())) {
        let _ = app.store.delete_item_file(id, &by);
        return Err(not_stored(e.into()));
    }
    Ok(json!({ "files": app.store.item_files(it.id).map_err(internal)? }))
}

/// POST /site/list/file/delete { id }
pub fn delete_file(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let f = app.store.item_file(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, _, role) = item_role(app, user, f.item_id)?;
    if !role.can_write() {
        return Err(forbidden("You can only view this list."));
    }
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    app.store.delete_item_file(f.id, &by).map_err(internal)?;
    remove_files(app, vec![(f.id, f.site_id)]);
    Ok(json!({ "files": app.store.item_files(f.item_id).map_err(internal)? }))
}

/// GET /site/list/file/<id> — a list file for members of the site. Pictures
/// and PDFs open in the browser (sandboxed), anything else downloads.
pub fn download_file(app: &Shared, user: &User, id: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;
    let nf = || (StatusCode::NOT_FOUND, "Not found").into_response();
    let Ok(id) = id.parse::<i64>() else { return nf() };
    let Ok(Some(f)) = app.store.item_file(id) else { return nf() };
    if item_role(app, user, f.item_id).is_err() {
        return nf();
    }
    let Some(mut r) = crate::filebody::answer(&files_dir(app, f.site_id).join(f.id.to_string())) else { return nf() };
    let ct = f.content_type.to_ascii_lowercase();
    let inline = matches!(ct.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf");
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(if inline { &ct } else { "application/octet-stream" }).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    let safe: String = f.name.chars().filter(|c| c.is_ascii() && !c.is_ascii_control() && *c != '"' && *c != '\\').collect();
    let star: String = f.name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let disp = format!("{}; filename=\"{safe}\"; filename*=UTF-8''{star}", if inline { "inline" } else { "attachment" });
    if let Ok(v) = HeaderValue::from_str(&disp) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'; img-src 'self'; style-src 'unsafe-inline'"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    r
}

/// GET /site/list/item?id= — an item's comments and history.
pub fn get_item(app: &Shared, user: &User, query: &str) -> ApiResult {
    let (_, it, role) = item_role(app, user, id_param(query, "id")?)?;
    Ok(json!({
        "item": it,
        "comments": app.store.item_comments(it.id).map_err(internal)?,
        "files": app.store.item_files(it.id).map_err(internal)?,
        "history": app.store.item_history(it.id).map_err(internal)?,
        "me": user.id,
        "canModerate": role.can_admin(),
    }))
}

/// POST /site/list/item/comment { item, body } — every member can comment;
/// the others who commented on the item before get a notice.
pub fn add_comment(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        item: i64,
        body: String,
    }
    let b: B = parse(body)?;
    let (list, it, _) = item_role(app, user, b.item)?;
    let name = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let before = app.store.item_comments(it.id).map_err(internal)?;
    app.store.add_item_comment(it.id, user.id, &name, &b.body).map_err(internal)?;
    let mut told = std::collections::BTreeSet::new();
    let text: String = b.body.trim().chars().take(140).collect();
    for c in before {
        if c.author_id != user.id
            && told.insert(c.author_id)
            && app.store.site_role(list.site_id, c.author_id).map_err(internal)?.is_some()
        {
            let _ = app.store.add_activity(c.author_id, (user.id, &user.name), "list_comment", &it.title, &text, &format!("/sharepoint/list/{}#item={}", list.id, it.id));
        }
    }
    Ok(json!({ "comments": app.store.item_comments(it.id).map_err(internal)? }))
}

/// POST /site/list/item/comment/delete { id } — the author or a site owner.
pub fn delete_comment(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let (item, author) = app.store.item_comment_owner(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (_, it, role) = item_role(app, user, item)?;
    if author != user.id && !role.can_admin() {
        return Err(forbidden("You can only delete your own comments."));
    }
    app.store.delete_item_comment(b.id).map_err(internal)?;
    Ok(json!({ "comments": app.store.item_comments(it.id).map_err(internal)? }))
}

/// POST /site/list/view { list, id?, name, shared, isDefault, spec } — members
/// save personal views; owners also shared ones and the default.
pub fn save_view(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        list: i64,
        id: Option<i64>,
        name: String,
        #[serde(default)]
        shared: bool,
        #[serde(default)]
        is_default: bool,
        #[serde(default)]
        spec: crate::sites::ListViewSpec,
    }
    let b: B = parse(body)?;
    let (list, role) = list_role(app, user, b.list)?;
    if (b.shared || b.is_default) && !role.can_admin() {
        return Err(forbidden("Only the site's owners can share views."));
    }
    if let Some(id) = b.id {
        let v = app.store.list_view(id).map_err(internal)?.filter(|v| v.list_id == list.id).ok_or_else(not_found)?;
        if v.owner_id != user.id && !(v.shared && role.can_admin()) {
            return Err(forbidden("You can only change your own views."));
        }
    }
    let spec = b.spec.cleaned(&list.columns).map_err(internal)?;
    let id = app.store.save_list_view(b.id, list.id, user.id, (&b.name, b.shared, b.is_default), &spec).map_err(internal)?;
    Ok(json!({ "id": id, "views": app.store.list_views(list.id, user.id).map_err(internal)? }))
}

/// POST /site/list/view/delete { id }
pub fn delete_view(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let v = app.store.list_view(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let (list, role) = list_role(app, user, v.list_id)?;
    if v.owner_id != user.id && !(v.shared && role.can_admin()) {
        return Err(forbidden("You can only delete your own views."));
    }
    app.store.delete_list_view(v.id).map_err(internal)?;
    Ok(json!({ "views": app.store.list_views(list.id, user.id).map_err(internal)? }))
}

/// GET /site/events?site=&from=&to= — a site's events in a range (at most
/// 62 days, like calendars).
pub fn events(app: &Shared, user: &User, query: &str) -> ApiResult {
    let get = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(x, _)| *x == k).and_then(|(_, v)| v.parse::<i64>().ok());
    let (site, from, to) = (get("site").ok_or_else(|| bad("site required"))?, get("from").ok_or_else(|| bad("from required"))?, get("to").ok_or_else(|| bad("to required"))?);
    if to <= from || to.saturating_sub(from) > 62 * 86_400 {
        return Err(bad("invalid range"));
    }
    let role = site_role(app, user, site)?;
    Ok(json!({ "events": app.store.site_events(site, from, to).map_err(internal)?, "canEdit": role.can_write() }))
}

// ------------------------------------------------------------ invitations

/// A site event as the calendar event its invitations carry.
fn invite_event(app: &Shared, e: &crate::sites::SiteEvent, inv: &SiteInvite) -> crate::model::Event {
    crate::model::Event {
        uid: crate::sites::site_event_uid(e.site_id, e.id, app.hostname()),
        subject: e.title.clone(),
        location: e.location.clone(),
        body: e.notes.clone(),
        start: e.start,
        end: e.end,
        all_day: e.all_day,
        tz: app.cfg.time_zone.clone(),
        recurrence: e.recurrence.clone(),
        exceptions: e.exceptions.clone(),
        organizer: Some(inv.organizer.clone()),
        attendees: inv.attendees.clone(),
        sequence: inv.sequence,
        ..Default::default()
    }
}

/// The attendees asked for, checked: addresses only, each once, answers kept
/// from before.
fn clean_attendees(wanted: &[crate::model::Attendee], old: Option<&SiteInvite>) -> Result<Vec<crate::model::Attendee>, (StatusCode, String)> {
    let mut out: Vec<crate::model::Attendee> = Vec::new();
    for a in wanted {
        if out.len() > crate::sites::MAX_ATTENDEES {
            break;
        }
        let email = a.person.email.trim().to_ascii_lowercase();
        if email.is_empty() {
            continue;
        }
        if email.len() > 254 || email.contains(char::is_whitespace) || !email.split_once('@').is_some_and(|(l, d)| !l.is_empty() && d.contains('.')) {
            return Err(bad(format!("“{email}” is not an e-mail address.")));
        }
        if out.iter().any(|x| x.person.email == email) {
            continue;
        }
        let before = old.and_then(|o| o.attendees.iter().find(|x| x.person.email.eq_ignore_ascii_case(&email)));
        out.push(crate::model::Attendee {
            person: crate::model::Person::new(before.map(|b| b.person.name.clone()).unwrap_or_else(|| a.person.name.trim().chars().take(100).collect()), email),
            kind: crate::model::AttendeeKind::Required,
            status: before.map_or(crate::model::Response::NotResponded, |b| b.status),
        });
    }
    if out.len() > crate::sites::MAX_ATTENDEES {
        return Err(bad("Too many people invited."));
    }
    Ok(out)
}

/// The event is saved, but the people invited didn't hear of it.
fn not_told(e: anyhow::Error) -> (StatusCode, String) {
    let (code, why) = internal(e);
    (code, format!("Saved, but the invitations could not be sent: {why}"))
}

/// Send what changed to the invited people: invitations to new ones (to
/// everyone when the event itself changed), cancellations to removed ones.
async fn send_site_invites(app: &Shared, user: &User, before: Option<&crate::sites::SiteEvent>, after: &crate::sites::SiteEvent, wanted: Vec<crate::model::Attendee>) -> Result<(), (StatusCode, String)> {
    let old = app.store.site_invite(after.id).map_err(internal)?;
    if wanted.is_empty() {
        if let Some(mut inv) = old {
            inv.sequence = inv.sequence.saturating_add(1);
            crate::calendar::send_invitations(app, user, &invite_event(app, after, &inv), "CANCEL", None, None).await.map_err(not_told)?;
            app.store.set_site_invite(after.id, None).map_err(internal)?;
        }
        return Ok(());
    }
    if !user.mailbox {
        return Err(bad("Invitations are sent by mail; your account has no mailbox."));
    }
    let changed = match (before, &old) {
        (Some(b), Some(_)) => (&b.title, &b.location, &b.notes, b.start, b.end, b.all_day, &b.recurrence, &b.exceptions) != (&after.title, &after.location, &after.notes, after.start, after.end, after.all_day, &after.recurrence, &after.exceptions),
        _ => true,
    };
    let times_changed = before.is_some_and(|b| (b.start, b.end, b.all_day, &b.recurrence, &b.exceptions) != (after.start, after.end, after.all_day, &after.recurrence, &after.exceptions));
    let inv = old.clone().unwrap_or_else(|| SiteInvite { organizer: user.person(), attendees: Vec::new(), sequence: 0 });
    let is_new = |a: &crate::model::Attendee| !inv.attendees.iter().any(|x| x.person.email.eq_ignore_ascii_case(&a.person.email));
    let added: Vec<crate::model::Person> = wanted.iter().filter(|a| is_new(a)).map(|a| a.person.clone()).collect();
    let removed: Vec<crate::model::Person> = inv.attendees.iter().filter(|x| !wanted.iter().any(|a| a.person.email.eq_ignore_ascii_case(&x.person.email))).map(|a| a.person.clone()).collect();
    if !removed.is_empty() {
        crate::calendar::send_invitations(app, user, &invite_event(app, after, &inv), "CANCEL", Some(&removed), None).await.map_err(not_told)?;
    }
    let kept = app.store.change_site_invite(after.id, |now| {
        let mut new = now.clone().unwrap_or(inv);
        if changed && old.is_some() {
            new.sequence = new.sequence.saturating_add(1);
        }
        // Whoever answered meanwhile has answered.
        let answers = |email: &str| now.as_ref().and_then(|n| n.attendees.iter().find(|x| x.person.email.eq_ignore_ascii_case(email))).map(|x| x.status);
        new.attendees = wanted;
        for a in &mut new.attendees {
            a.status = if times_changed { crate::model::Response::NotResponded } else { answers(&a.person.email).unwrap_or(a.status) };
        }
        Some(new)
    });
    let inv = kept.map_err(internal)?.ok_or_else(not_found)?;
    let ev = invite_event(app, after, &inv);
    let to = if changed { None } else { Some(added.as_slice()) };
    crate::calendar::send_invitations(app, user, &ev, "REQUEST", to, None).await.map_err(not_told)?;
    Ok(())
}

/// After a single occurrence changed: everyone gets the series again.
pub(crate) async fn resend_site_invites(app: &Shared, user: &User, event_id: i64) -> Result<(), (StatusCode, String)> {
    let next = |inv: Option<SiteInvite>| inv.map(|i| SiteInvite { sequence: i.sequence.saturating_add(1), ..i });
    let Some(inv) = app.store.change_site_invite(event_id, next).map_err(internal)? else { return Ok(()) };
    let e = app.store.site_event(event_id).map_err(internal)?.ok_or_else(not_found)?;
    crate::calendar::send_invitations(app, user, &invite_event(app, &e, &inv), "REQUEST", None, None)
        .await
        .map_err(not_told)
}

/// POST /site/event { site, id?, title, location, notes, start, end, allDay,
/// recurrence?, attendees? } — editors keep the site's calendar; attendees
/// get invitations by mail.
pub async fn save_event(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        #[serde(flatten)]
        event: crate::sites::SiteEvent,
    }
    let b: B = parse(body)?;
    if !site_role(app, user, b.site)?.can_write() {
        return Err(forbidden("You can only read this site."));
    }
    let before = if b.event.id > 0 { Some(app.store.site_event(b.event.id).map_err(internal)?.filter(|e| e.site_id == b.site).ok_or_else(not_found)?) } else { None };
    let old_inv = match &before {
        Some(e) => app.store.site_invite(e.id).map_err(internal)?,
        None => None,
    };
    let wanted = clean_attendees(&b.event.attendees, old_inv.as_ref())?;
    if !wanted.is_empty() && !user.mailbox {
        return Err(bad("Invitations are sent by mail; your account has no mailbox."));
    }
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let id = app.store.save_site_event(b.site, &b.event, &by).map_err(internal)?;
    let after = app.store.site_event(id).map_err(internal)?.ok_or_else(not_found)?;
    send_site_invites(app, user, before.as_ref(), &after, wanted).await?;
    Ok(json!({ "id": id }))
}

/// GET /site/event?id= — one event as saved (a series with its rule).
pub fn get_event(app: &Shared, user: &User, query: &str) -> ApiResult {
    let e = app.store.site_event(id_param(query, "id")?).map_err(internal)?.ok_or_else(not_found)?;
    let role = site_role(app, user, e.site_id)?;
    Ok(json!({ "event": e, "canEdit": role.can_write() }))
}

/// POST /site/event/occurrence { id, occurrence, delete?, reset?, title?,
/// location?, notes?, start?, end? } — change, cancel or restore one
/// occurrence of a series.
pub async fn save_occurrence(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        occurrence: i64,
        #[serde(default)]
        delete: bool,
        #[serde(default)]
        reset: bool,
        title: Option<String>,
        location: Option<String>,
        notes: Option<String>,
        start: Option<i64>,
        end: Option<i64>,
    }
    let b: B = parse(body)?;
    let e = app.store.site_event(b.id).map_err(internal)?.ok_or_else(not_found)?;
    if !site_role(app, user, e.site_id)?.can_write() {
        return Err(forbidden("You can only read this site."));
    }
    let change = (!b.reset).then(|| crate::model::Exception {
        original_start: b.occurrence,
        deleted: b.delete,
        subject: b.title,
        location: b.location,
        body: b.notes,
        start: b.start,
        end: b.end,
        ..Default::default()
    });
    app.store.set_site_occurrence(e.id, b.occurrence, change).map_err(internal)?;
    resend_site_invites(app, user, e.id).await?;
    Ok(json!({ "ok": true }))
}

/// POST /site/event/delete { id } — invited people get a cancellation.
pub async fn delete_event(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let e = app.store.site_event(b.id).map_err(internal)?.ok_or_else(not_found)?;
    if !site_role(app, user, e.site_id)?.can_write() {
        return Err(forbidden("You can only read this site."));
    }
    if let Some(mut inv) = app.store.site_invite(e.id).map_err(internal)? {
        inv.sequence = inv.sequence.saturating_add(1);
        if let Err(err) = crate::calendar::send_invitations(app, user, &invite_event(app, &e, &inv), "CANCEL", None, None).await {
            tracing::warn!(event = e.id, "site event cancellations not sent: {err:#}");
        }
    }
    app.store.delete_site_event(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /site/feed { site, renew? } — the caller's subscription link to the
/// site's calendar.
pub fn feed(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        #[serde(default)]
        renew: bool,
    }
    let b: B = parse(body)?;
    site_role(app, user, b.site)?;
    let token = app.store.site_feed_token(user.id, b.site, b.renew).map_err(internal)?;
    Ok(json!({ "path": format!("/mail/api/site/feed/{token}.ics") }))
}

/// GET /site/feed/<token>.ics — a site's calendar for calendar apps. The
/// link stands for its person: it stops working when they leave the site.
pub fn feed_ics(app: &Shared, token: &str) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    let token = token.trim_end_matches(".ics");
    // The link is as good as the account it was made for.
    let found = || {
        let Some((user_id, site_id)) = app.store.site_feed(token)? else { return Ok(None) };
        let member = app.store.user(user_id)?.is_some_and(|u| u.enabled) && app.store.site_role(site_id, user_id)?.is_some();
        if member { app.store.site(site_id) } else { Ok(None) }
    };
    let site = match found() {
        Ok(Some(site)) => site,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        // "Not there" would make a calendar app drop the calendar.
        Err(e) => return crate::http::not_checked(&e),
    };
    let site_id = site.id;
    let now = crate::store::now();
    // Series go out as one event with its rule, so apps expand them.
    let host = app.hostname().to_string();
    let event = |e: crate::sites::SiteEvent| crate::model::Event {
        uid: crate::sites::site_event_uid(site_id, e.id, &host),
        subject: e.title,
        location: e.location,
        body: e.notes,
        start: e.start,
        end: e.end,
        all_day: e.all_day,
        tz: app.cfg.time_zone.clone(),
        recurrence: e.recurrence,
        exceptions: e.exceptions,
        ..Default::default()
    };
    // The first 16 MB of text come along, the other events without theirs.
    let room = crate::http::Room::new(1, 64 << 20);
    let all = || {
        let mut list = Vec::new();
        for e in app.store.site_event_series(site_id, now - 366 * 86_400, now + 3 * 366 * 86_400)? {
            let mut e = event(e?);
            if !room.is_left() {
                e.body.clear();
                e.exceptions.iter_mut().for_each(|x| x.body = None);
            }
            let text = e.body.len() + e.exceptions.iter().map(|x| 200 + x.body.as_ref().map_or(0, String::len)).sum::<usize>();
            room.tell(4 * text + 1_000);
            list.push(e);
        }
        anyhow::Ok(crate::ical::write_many(&list, &site.name))
    };
    let mut r = match all() {
        Ok(text) => text.into_response(),
        Err(e) => return crate::http::not_checked(&e),
    };
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/calendar; charset=utf-8"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=300"));
    r
}

/// GET /site/page?id=
pub fn get_page(app: &Shared, user: &User, query: &str) -> ApiResult {
    let page = app.store.site_page(id_param(query, "id")?).map_err(internal)?.ok_or_else(not_found)?;
    let role = site_role(app, user, page.site_id)?;
    Ok(json!({ "page": page, "canEdit": role.can_write() }))
}

/// POST /site/page { site, id?, title, body, news, layout? } — editors write
/// pages. With a layout (sections of web parts) the body is taken from its
/// text parts.
pub fn save_page(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        id: Option<i64>,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        news: bool,
        #[serde(default)]
        layout: Option<crate::sites::PageLayout>,
    }
    let b: B = parse(body)?;
    if !site_role(app, user, b.site)?.can_write() {
        return Err(forbidden("You can only read this site."));
    }
    if let Some(id) = b.id
        && app.store.site_page(id).map_err(internal)?.is_none_or(|p| p.site_id != b.site)
    {
        return Err(not_found());
    }
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let layout = match b.layout {
        Some(l) => {
            let lists: Vec<i64> = app.store.site_lists(b.site).map_err(internal)?.iter().map(|l| l.id).collect();
            let drives = app.store.site_drives(b.site).map_err(internal)?;
            let notebooks: Vec<i64> = app.store.site_notebook_ids(b.site).map_err(internal)?;
            let l = l.cleaned(&lists, &drives, &notebooks).map_err(internal)?;
            for p in l.sections.iter().flat_map(|s| s.columns.iter().flatten()).filter(|p| p.kind == "document") {
                embeddable(app, user, p.drive, p.item)?;
            }
            Some(l)
        }
        None => None,
    };
    let id = app.store.save_site_page(b.site, b.id, &crate::sites::PageInput { title: &b.title, body: &b.body, news: b.news, layout: layout.as_ref() }, &by).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /site/page/delete { id }
pub fn delete_page(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: Id = parse(body)?;
    let page = app.store.site_page(b.id).map_err(internal)?.ok_or_else(not_found)?;
    if !site_role(app, user, page.site_id)?.can_write() {
        return Err(forbidden("You can only read this site."));
    }
    app.store.delete_site_page(page.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// A library item a document web part may show: a collaborative document, a
/// PDF or an Office file in `drive` that the caller can see.
fn embeddable(app: &Shared, user: &User, drive: i64, item: i64) -> Result<crate::cloud::Item, (StatusCode, String)> {
    let it = app.store.drive_item(item).map_err(internal)?.filter(|it| it.drive_id == drive).ok_or_else(|| bad("This file isn't in the chosen library."))?;
    let file = it.kind == "file" && crate::thumbs::source(&it.content_type, &it.name).is_some();
    if !(it.kind == "doc" || file) {
        return Err(bad("Only documents, PDFs and Office files can be shown on a page."));
    }
    if !super::drive_api::visible(app, user, &it) || app.store.is_trashed(it.id).map_err(internal)? {
        return Err(not_found());
    }
    Ok(it)
}

/// GET /site/documents?site= — documents, PDFs and Office files in the
/// site's libraries, for the document web part (the first 500 of each).
pub fn documents(app: &Shared, user: &User, query: &str) -> ApiResult {
    let site = query_param(query, "site").and_then(|v| v.parse().ok()).ok_or_else(|| bad("site missing"))?;
    site_role(app, user, site)?;
    let mut out = Vec::new();
    for d in app.store.site_drives(site).map_err(internal)? {
        let Some(role) = app.store.role_in_drive(user.id, d).map_err(internal)? else { continue };
        let view = app.store.view(user.id, d, None, role).map_err(internal)?;
        let shown = |it: &crate::cloud::Item| it.kind == "doc" || it.kind == "file" && crate::thumbs::source(&it.content_type, &it.name).is_some();
        for (at, seen) in view.list.iter().enumerate().filter(|(_, s)| shown(&s.item)).take(500) {
            let mut v = super::drive_api::item_json(&seen.item);
            v["path"] = json!(view.path(at).rsplit_once('/').map_or(String::new(), |(folders, _)| folders.replace('/', " / ")));
            out.push(v);
        }
    }
    Ok(json!({ "items": out }))
}

/// GET /site/document?site=&item= — one embedded item; a collaborative
/// document comes with its text.
pub fn document(app: &Shared, user: &User, query: &str) -> ApiResult {
    let num = |k: &str| query_param(query, k).and_then(|v| v.parse::<i64>().ok()).ok_or_else(|| bad("missing parameter"));
    let (site, item) = (num("site")?, num("item")?);
    site_role(app, user, site)?;
    let it = app.store.drive_item(item).map_err(internal)?.ok_or_else(not_found)?;
    if !app.store.site_drives(site).map_err(internal)?.contains(&it.drive_id) {
        return Err(not_found());
    }
    let it = embeddable(app, user, it.drive_id, item)?;
    let mut v = super::drive_api::item_json(&it);
    if let Some(d) = it.doc_id
        && let Some(doc) = app.store.doc(d).map_err(internal)?
    {
        v["content"] = json!(doc.content);
    }
    Ok(v)
}
