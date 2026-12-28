//! Teams in Meet: a team is a site with channels. Its members and owners are
//! the site's, its files are the site's libraries (each channel has a folder
//! in the first one, like a Teams channel in its SharePoint site), and its
//! channels are conversations of kind `channel` (see [`crate::channels`]).

use std::collections::HashMap;

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::mail_api::query_param;
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::cloud::Role;
use crate::store::{Refused, User};

fn general_name(de: bool) -> &'static str {
    if de { "Allgemein" } else { "General" }
}

/// The channels of a site, the first one made (General) first.
fn channels_json(mut list: Vec<(i64, String)>, mine: &HashMap<i64, crate::chat::ChatSummary>) -> Vec<Value> {
    if let Some(first) = list.iter().map(|(id, _)| *id).min() {
        list.sort_by_key(|(id, name)| (*id != first, name.to_lowercase()));
    }
    list.into_iter()
        .map(|(id, name)| {
            let s = mine.get(&id);
            json!({
                "id": id,
                "name": name,
                "unread": s.map_or(0, |c| if c.marked_unread { c.unread.max(1) } else { c.unread }),
                "muted": s.is_some_and(|c| c.muted),
                "last": s.and_then(|c| c.last.as_ref()).map(|m| json!({ "author": m.author, "created": m.created, "body": crate::chat::plain(&m.body, m.fmt).chars().take(140).collect::<String>(), "deleted": m.deleted })),
            })
        })
        .collect()
}

/// GET /teams — the caller's teams (sites with channels) with their channels,
/// and the sites they own that aren't teams yet.
pub fn list(app: &Shared, user: &User) -> ApiResult {
    app.store.sync_channels(user.id).map_err(internal)?;
    let mine: HashMap<i64, crate::chat::ChatSummary> = app.store.chats_for(user.id).map_err(internal)?.into_iter().map(|c| (c.chat.id, c)).collect();
    let mut channels = app.store.channels_of_sites(user.id).map_err(internal)?;
    let mut teams = Vec::new();
    let mut sites = Vec::new();
    for (s, role) in app.store.sites_for(user.id).map_err(internal)? {
        let crate::channels::SiteChannels { members, channels } = channels.remove(&s.id).unwrap_or_default();
        if channels.is_empty() {
            if role.can_admin() {
                sites.push(json!({ "id": s.id, "name": s.name, "description": s.description }));
            }
            continue;
        }
        teams.push(json!({ "id": s.id, "name": s.name, "description": s.description, "role": role.as_str(), "members": members, "channels": channels_json(channels, &mine) }));
    }
    Ok(json!({ "teams": teams, "sites": sites }))
}

/// POST /team { name, description, lang } — a new team: a site from the
/// team template (documents, tasks, notes, home page) with a General channel.
pub fn create(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let de = b.lang != "en";
    let by = if user.name.is_empty() { user.email.clone() } else { user.name.clone() };
    let site = crate::site_templates::create(&app.store, user.id, &by, "team", &b.name, &b.description, de).map_err(internal)?;
    let chat = app.store.create_site_channel(site, user.id, general_name(de)).map_err(internal)?;
    app.store.audit(&user.email, "team.create", &site.to_string());
    Ok(json!({ "id": site, "chat": chat }))
}

/// POST /team/enable { site, lang } — make an existing site a team (owners).
pub fn enable(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let role = app.store.site_role(b.site, user.id).map_err(internal)?.ok_or_else(not_found)?;
    if !role.can_admin() {
        return Err((StatusCode::FORBIDDEN, "Only the site's owners can do that.".into()));
    }
    if let Some((chat, _)) = app.store.site_channels(b.site).map_err(internal)?.into_iter().next() {
        return Ok(json!({ "id": b.site, "chat": chat }));
    }
    let chat = app.store.create_site_channel(b.site, user.id, general_name(b.lang != "en")).map_err(internal)?;
    Ok(json!({ "id": b.site, "chat": chat }))
}

/// POST /team/leave { site } — leave a team (and its site). The last owner
/// stays.
pub fn leave(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        site: i64,
    }
    let b: B = parse(body)?;
    app.store.site_role(b.site, user.id).map_err(internal)?.ok_or_else(not_found)?;
    let last = |e: anyhow::Error| if e.is::<Refused>() { bad("You are the team's last owner. Make someone else an owner first, or delete the team.") } else { internal(e) };
    app.store.remove_site_member(b.site, user.id).map_err(last)?;
    Ok(json!({ "ok": true }))
}

/// GET /team/files?chat=&lang= — where a channel keeps its files: its folder
/// in the team's first library. The folder (and, for editors, the library)
/// is made the first time someone looks.
pub fn files(app: &Shared, user: &User, query: &str) -> ApiResult {
    let chat: i64 = query_param(query, "chat").and_then(|v| v.parse().ok()).ok_or_else(|| bad("chat missing"))?;
    let de = query_param(query, "lang").is_none_or(|l| l != "en");
    let site = app.store.channel_site(chat).map_err(internal)?.ok_or_else(not_found)?;
    let role = app.store.site_role(site, user.id).map_err(internal)?.ok_or_else(not_found)?;
    let name = app.store.chat(chat).map_err(internal)?.ok_or_else(not_found)?.name;
    let drive = match app.store.site_drives(site).map_err(internal)?.first() {
        Some(d) => *d,
        None if role.can_write() => {
            let d = app.store.create_library(user.id, if de { "Dokumente" } else { "Documents" }).map_err(internal)?;
            app.store.add_site_drive(site, d).map_err(internal)?;
            d
        }
        None => return Ok(json!({ "drive": null, "folder": null, "role": role.as_str() })),
    };
    let there = |id: i64| Ok(app.store.drive_item(id)?.is_some_and(|it| it.drive_id == drive && it.kind == "folder") && !app.store.is_trashed(id)?);
    let mut folder = match app.store.channel_folder(chat).map_err(internal)? {
        Some(f) if there(f).map_err(internal)? => Some(f),
        _ => None,
    };
    if folder.is_none() {
        let clean: String = name.chars().map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect();
        folder = match app.store.child_by_name(drive, None, &clean).map_err(internal)? {
            Some(it) if it.kind == "folder" => Some(it.id),
            // Two people may open a new channel at the same moment.
            _ if role.can_write() => Some(app.store.open_dated_folder(drive, None, &clean, user.id, None, &[]).map_err(internal)?.unwrap_or_else(|there| there)),
            _ => None,
        };
        if let Some(f) = folder {
            app.store.set_channel_folder(chat, f).map_err(internal)?;
        }
    }
    let drive_name = app.store.drive_name(drive).map_err(internal)?.unwrap_or_default();
    let r = app.store.role_in_drive(user.id, drive).map_err(internal)?.unwrap_or(Role::Viewer);
    Ok(json!({ "drive": drive, "driveName": drive_name, "folder": folder, "name": name, "role": r.as_str(), "site": site }))
}
