//! Shared notebooks in the Notes app (see `crate::notebooks`). Pages are
//! collaborative documents, opened with the document editor.

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};

use super::mail_api::query_param;
use super::{bad, internal, not_found, own_item, parse, ApiResult, WRITER};
use crate::app::Shared;
use crate::cloud::Role;
use crate::model::ItemKind;
use crate::notebooks::Notebook;
use crate::store::User;

fn forbidden(msg: &str) -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, msg.into())
}

fn enabled(app: &Shared) -> Result<(), (StatusCode, String)> {
    if app.collab_enabled() { Ok(()) } else { Err(not_found()) }
}

fn name_of(user: &User) -> String {
    if user.name.is_empty() { user.email.clone() } else { user.name.clone() }
}

/// The notebook and the caller's role in it (404 for others).
fn open(app: &Shared, user: &User, id: i64) -> Result<(Notebook, Role), (StatusCode, String)> {
    let nb = app.store.notebook(id).map_err(internal)?.ok_or_else(not_found)?;
    let role = app.store.notebook_role(user.id, &nb).map_err(internal)?.ok_or_else(not_found)?;
    Ok((nb, role))
}

fn writable(app: &Shared, user: &User, id: i64) -> Result<Notebook, (StatusCode, String)> {
    let (nb, role) = open(app, user, id)?;
    if !role.can_write() {
        return Err(forbidden("You can only read this notebook."));
    }
    Ok(nb)
}

fn managed(app: &Shared, user: &User, id: i64) -> Result<Notebook, (StatusCode, String)> {
    let (nb, _) = open(app, user, id)?;
    if !app.store.notebook_can_manage(user.id, &nb).map_err(internal)? {
        return Err(forbidden("Only the notebook's owner can do that."));
    }
    Ok(nb)
}

/// GET /notebooks — the caller's shared notebooks and the sites they may
/// add one to.
pub fn list(app: &Shared, user: &User) -> ApiResult {
    enabled(app)?;
    let sites: Vec<Value> = app.store.sites_for(user.id).map_err(internal)?.into_iter().filter(|(_, r)| r.can_write()).map(|(s, _)| json!({ "id": s.id, "name": s.name })).collect();
    Ok(json!({ "notebooks": app.store.notebooks_for(user.id).map_err(internal)?, "sites": sites }))
}

/// GET /notebook?id= — a notebook with its pages (and members).
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    enabled(app)?;
    let id: i64 = query_param(query, "id").and_then(|v| v.parse().ok()).ok_or_else(|| bad("id required"))?;
    let (nb, role) = open(app, user, id)?;
    let entry = app.store.notebook_for(user.id, id).map_err(internal)?.ok_or_else(not_found)?;
    let members = if nb.site_id == 0 { app.store.notebook_members(id).map_err(internal)? } else { Vec::new() };
    Ok(json!({ "notebook": entry, "role": role.as_str(), "pages": app.store.notebook_pages(id).map_err(internal)?, "members": members, "me": user.id }))
}

/// POST /notebook { id?, name, site? } — create (shared, or for a site the
/// caller can write in) or rename.
pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        id: Option<i64>,
        name: String,
        #[serde(default)]
        site: i64,
    }
    let b: B = parse(body)?;
    if let Some(id) = b.id {
        managed(app, user, id)?;
        app.store.rename_notebook(id, &b.name).map_err(internal)?;
        return Ok(json!({ "id": id }));
    }
    if b.site > 0 && !app.store.site_role(b.site, user.id).map_err(internal)?.is_some_and(|r| r.can_write()) {
        return Err(forbidden("You can't add notebooks to this site."));
    }
    let id = app.store.create_notebook(user.id, &b.name, b.site.max(0)).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /notebook/delete { id } — with all its pages.
pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let nb = managed(app, user, b.id)?;
    app.store.delete_notebook(nb.id).map_err(internal)?;
    app.store.audit(&user.email, "notebook.delete", &nb.name);
    Ok(json!({ "ok": true }))
}

/// POST /notebook/member { notebook, email, role } — share a notebook with
/// someone (`editor` or `viewer`).
pub fn set_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        notebook: i64,
        email: String,
        #[serde(default)]
        role: String,
    }
    let b: B = parse(body)?;
    let nb = managed(app, user, b.notebook)?;
    if nb.site_id > 0 {
        return Err(bad("A site's notebook is shared with the site's members."));
    }
    let target = app.store.user_by_email(b.email.trim()).map_err(internal)?.filter(|u| u.enabled).ok_or_else(|| bad("There is no account with this address."))?;
    if target.id == nb.owner_id {
        return Err(bad("The notebook already belongs to this person."));
    }
    let had = app.store.notebook_role(target.id, &nb).map_err(internal)?.is_some();
    let can_write = match b.role.as_str() {
        "editor" | "" => true,
        "viewer" => false,
        _ => return Err(bad("no such role")),
    };
    app.store.set_notebook_member(nb.id, target.id, can_write).map_err(internal)?;
    app.store.audit(&user.email, "share.notebook", &format!("{} {} {}", nb.name, target.email, if can_write { "editor" } else { "viewer" }));
    if !had {
        let _ = app.store.add_activity(target.id, (user.id, &name_of(user)), "notebook_shared", &nb.name, "", &format!("/notes#notebook={}", nb.id));
    }
    Ok(json!({ "members": app.store.notebook_members(nb.id).map_err(internal)? }))
}

/// POST /notebook/member/delete { notebook, user } — the owner removes
/// someone, or a member leaves.
pub fn remove_member(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        notebook: i64,
        user: i64,
    }
    let b: B = parse(body)?;
    let nb = if b.user == user.id { open(app, user, b.notebook)?.0 } else { managed(app, user, b.notebook)? };
    app.store.remove_notebook_member(nb.id, b.user).map_err(internal)?;
    app.store.audit(&user.email, "share.notebook.remove", &format!("{} #{}", nb.name, b.user));
    Ok(json!({ "members": app.store.notebook_members(nb.id).map_err(internal)? }))
}

/// POST /notebook/page { notebook, id?, title?, section?, pinned?, body?,
/// moveTo? } — add a page (with `title`) or change one.
pub fn save_page(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        notebook: i64,
        id: Option<i64>,
        title: Option<String>,
        section: Option<String>,
        pinned: Option<bool>,
        #[serde(default)]
        body: String,
        move_to: Option<i64>,
    }
    let b: B = parse(body)?;
    let nb = writable(app, user, b.notebook)?;
    let Some(id) = b.id else {
        let page = app.store.add_notebook_page(nb.id, b.section.as_deref().unwrap_or(""), b.title.as_deref().unwrap_or(""), &b.body, user.id).map_err(internal)?;
        return Ok(json!({ "page": page }));
    };
    let page = app.store.notebook_page(id).map_err(internal)?.filter(|p| p.notebook_id == nb.id).ok_or_else(not_found)?;
    if let Some(to) = b.move_to.filter(|t| *t != nb.id) {
        writable(app, user, to)?;
    }
    app.store.update_notebook_page(page.id, b.title.as_deref(), b.section.as_deref(), b.pinned, b.move_to).map_err(internal)?;
    Ok(json!({ "page": app.store.notebook_page(page.id).map_err(internal)? }))
}

/// POST /notebook/page/delete { id }
pub fn delete_page(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let page = app.store.notebook_page(b.id).map_err(internal)?.ok_or_else(not_found)?;
    writable(app, user, page.notebook_id)?;
    app.store.delete_notebook_page(page.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /notebook/section { notebook, from, to } — rename a section.
pub fn rename_section(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        notebook: i64,
        from: String,
        to: String,
    }
    let b: B = parse(body)?;
    let nb = writable(app, user, b.notebook)?;
    let n = app.store.rename_notebook_section(nb.id, &b.from, &b.to).map_err(internal)?;
    Ok(json!({ "pages": n }))
}

/// The text a personal note brings into a page: its body and, below, links to
/// its attachments (which stay in the owner's Files).
fn note_text(note: &crate::model::Note) -> String {
    let mut text = note.body.clone();
    if !note.attachments.is_empty() {
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        text.push('\n');
        for a in &note.attachments {
            let name = a.name.replace(['[', ']'], "");
            text.push_str(&format!("- 📎 [{name}](/mail/api/cloud/download/{})\n", a.item));
        }
    }
    text
}

/// POST /notebook/from-notes { notebook, name?, site?, into? } — move the
/// caller's personal notebook `notebook` (its notes, with their sections)
/// into a shared notebook: a new one (`name`, optionally for `site`) or an
/// existing one the caller can write in (`into`).
pub fn from_notes(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        notebook: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        site: i64,
        into: Option<i64>,
    }
    let b: B = parse(body)?;
    let folder = app.store.folder_by_role(user.id, "notes").map_err(internal)?.ok_or_else(not_found)?;
    let theirs = |i: &crate::store::Item| i.note().filter(|n| n.notebook == b.notebook.trim() && !b.notebook.trim().is_empty());
    let notes: Vec<i64> = app
        .store
        .items_of_kind(&[folder.id], ItemKind::Note, 5000)
        .map_err(internal)?
        .filter_map(|i| i.map(|i| theirs(&i).map(|_| i.id)).transpose())
        .collect::<anyhow::Result<_>>()
        .map_err(internal)?;
    if notes.is_empty() {
        return Err(bad("This notebook has no notes."));
    }
    let target = match b.into {
        Some(id) => writable(app, user, id)?.id,
        None => {
            if b.site > 0 && !app.store.site_role(b.site, user.id).map_err(internal)?.is_some_and(|r| r.can_write()) {
                return Err(forbidden("You can't add notebooks to this site."));
            }
            let name = if b.name.trim().is_empty() { b.notebook.trim() } else { b.name.trim() };
            app.store.create_notebook(user.id, name, b.site.max(0)).map_err(internal)?
        }
    };
    let mut moved = 0;
    for item in notes {
        let Some(note) = app.store.item(item).map_err(internal)?.and_then(|i| theirs(&i)) else { continue };
        let page = app.store.add_notebook_page(target, &note.section, &note.subject, &note_text(&note), user.id).map_err(internal)?;
        if note.pinned {
            app.store.update_notebook_page(page.id, None, None, Some(true), None).map_err(internal)?;
        }
        app.store.delete_item(item, WRITER).map_err(internal)?;
        moved += 1;
    }
    Ok(json!({ "id": target, "pages": moved }))
}

/// POST /note/to-notebook { id, notebook, section? } — move one personal
/// note into a shared notebook as a page.
pub fn note_to_notebook(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    enabled(app)?;
    #[derive(Deserialize)]
    struct B {
        id: i64,
        notebook: i64,
        section: Option<String>,
    }
    let b: B = parse(body)?;
    let nb = writable(app, user, b.notebook)?;
    let item = own_item(app, user, b.id)?;
    let note = item.note().filter(|_| item.kind == ItemKind::Note).ok_or_else(|| bad("not a note"))?;
    let section = b.section.unwrap_or_else(|| note.section.clone());
    let page = app.store.add_notebook_page(nb.id, &section, &note.subject, &note_text(&note), user.id).map_err(internal)?;
    app.store.delete_item(item.id, WRITER).map_err(internal)?;
    Ok(json!({ "page": page }))
}

/// GET /page-templates?notebook= — the caller's own page templates and,
/// with a notebook, that notebook's.
pub fn page_templates(app: &Shared, user: &User, query: &str) -> ApiResult {
    let notebook = query_param(query, "notebook").and_then(|v| v.parse::<i64>().ok()).filter(|id| *id > 0);
    let _room = crate::http::room_for_list(app.store.page_templates_size(user.id, notebook.unwrap_or(0)).map_err(internal)?).map_err(internal)?;
    let mine = app.store.personal_page_templates(user.id).map_err(internal)?;
    let mut shared = Vec::new();
    let mut can_add = false;
    if let Some(id) = notebook {
        enabled(app)?;
        let (nb, role) = open(app, user, id)?;
        can_add = role.can_write();
        let manage = app.store.notebook_can_manage(user.id, &nb).map_err(internal)?;
        shared = app
            .store
            .notebook_page_templates(id)
            .map_err(internal)?
            .into_iter()
            .map(|t| {
                let mine = t.owner_id == user.id || manage;
                let mut v = serde_json::to_value(&t).unwrap_or_default();
                v["canDelete"] = json!(mine);
                v
            })
            .collect();
    }
    Ok(json!({ "mine": mine, "notebook": shared, "canAddToNotebook": can_add }))
}

/// POST /page-template { name, body, notebook? } — save a page as a
/// template, for oneself or (editors) for a shared notebook.
pub fn save_page_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        name: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        notebook: i64,
    }
    let b: B = parse(body)?;
    if b.notebook > 0 {
        enabled(app)?;
        writable(app, user, b.notebook)?;
    }
    let id = app.store.add_page_template(user.id, b.notebook.max(0), &b.name, &b.body).map_err(internal)?;
    Ok(json!({ "id": id }))
}

/// POST /page-template/delete { id } — its creator, or for a notebook's
/// template also the notebook's owner.
pub fn delete_page_template(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    let t = app.store.page_template(b.id).map_err(internal)?.ok_or_else(not_found)?;
    let allowed = if t.notebook_id == 0 {
        t.owner_id == user.id
    } else {
        let (nb, _) = open(app, user, t.notebook_id)?;
        t.owner_id == user.id || app.store.notebook_can_manage(user.id, &nb).map_err(internal)?
    };
    if !allowed {
        return Err(if t.notebook_id == 0 { not_found() } else { forbidden("Only its creator or the notebook's owner can delete this template.") });
    }
    app.store.delete_page_template(t.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}
