//! Site calendars in mail apps (ActiveSync, EWS): each site someone belongs
//! to appears in their mailbox as a calendar folder under *Calendar*, one
//! event per site event (series with their single changes). Like the
//! notebook copies (see [`crate::notebook_mirror`]) they are kept in step
//! both ways: site events reach the copies, and events changed, added or
//! deleted in a mail app change the site calendar for its editors (through
//! the same calls as the web app, so invitations go out); for viewers the
//! copies are put back. Copies are shown as free, so they don't block anyone,
//! carry no reminder, and stay out of the web app's and CalDAV's own
//! calendars, where the site calendars show themselves.

use std::collections::HashMap;

use anyhow::Result;
use axum::body::Bytes;
use serde_json::json;

use crate::app::Shared;
use crate::db::params;
use crate::model::{BusyStatus, Event, FolderClass, ItemKind};
use crate::sites::SiteEvent;
use crate::store::{Store, User};

const WRITER: &str = "sitecalendar";
const MAX_EVENTS: usize = 5000;

struct Row {
    item_id: i64,
    event_id: i64,
    sig: String,
    item_modseq: i64,
}

/// What a site event looks like in a copy; it changes when the copy must.
fn signature(e: &SiteEvent) -> String {
    let key = (&e.title, &e.location, &e.notes, e.start, e.end, e.all_day, &e.recurrence, &e.exceptions);
    crate::caldav::digest_hex(serde_json::to_string(&key).unwrap_or_default().as_bytes())
}

fn as_event(e: &SiteEvent, uid: String, tz: &str) -> Event {
    Event {
        uid,
        subject: e.title.clone(),
        location: e.location.clone(),
        body: e.notes.clone(),
        start: e.start,
        end: e.end,
        all_day: e.all_day,
        tz: tz.to_string(),
        busy: BusyStatus::Free,
        recurrence: e.recurrence.clone(),
        exceptions: e.exceptions.clone(),
        ..Default::default()
    }
}

impl Store {
    pub fn site_calendar_mirror_folders(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT site_id, folder_id FROM site_calendar_mirror_folders WHERE user_id = ?1")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Everyone with site calendar copies.
    pub fn site_calendar_mirror_users(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT DISTINCT user_id FROM site_calendar_mirror_folders")?;
        st.query_map(params![], |r| r.get(0))
    }

    /// Whether a folder holds a copy of a site calendar, notebook or plan tasks.
    pub fn is_mirror_folder(&self, folder_id: i64) -> Result<bool> {
        use crate::db::OptionalExtension;
        let found: Option<i64> = self
            .db_read()
            .query_row("SELECT 1 FROM site_calendar_mirror_folders WHERE folder_id = ?1 UNION SELECT 1 FROM notebook_mirror_folders WHERE folder_id = ?1 UNION SELECT 1 FROM plan_mirror_folders WHERE folder_id = ?1", [folder_id], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    fn mirror_rows(&self, folder: i64) -> Result<Vec<Row>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, event_id, sig, item_modseq FROM site_calendar_mirror_items WHERE folder_id = ?1")?;
        st.query_map([folder], |r| Ok(Row { item_id: r.get(0)?, event_id: r.get(1)?, sig: r.get(2)?, item_modseq: r.get(3)? }))
    }

    fn set_mirror_row(&self, item_id: i64, folder: i64, event_id: i64, sig: &str, modseq: i64) -> Result<()> {
        self.db().execute(
            "INSERT INTO site_calendar_mirror_items (item_id, folder_id, event_id, sig, item_modseq) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (item_id) DO UPDATE SET event_id = excluded.event_id, sig = excluded.sig, item_modseq = excluded.item_modseq",
            params![item_id, folder, event_id, sig, modseq],
        )?;
        Ok(())
    }

    fn forget_mirror_row(&self, item_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_calendar_mirror_items WHERE item_id = ?1", [item_id])?;
        Ok(())
    }
}

/// Bring someone's site calendar copies in line with their sites.
pub async fn mirror_site_calendars(app: &Shared, user: &User) -> Result<()> {
    if !user.mailbox || user.kind != "user" {
        return Ok(());
    }
    let store = &app.store;
    let Some(cal) = store.folder_by_role(user.id, "calendar")? else { return Ok(()) };
    let sites = store.sites_for(user.id)?;
    let mut mapped: HashMap<i64, i64> = store.site_calendar_mirror_folders(user.id)?.into_iter().collect();
    for (site, folder) in mapped.clone() {
        if !sites.iter().any(|(s, _)| s.id == site) {
            if store.folder(folder)?.is_some_and(|f| !f.deleted && f.user_id == user.id) {
                let _ = store.delete_folder(folder, WRITER);
            }
            store.db().execute("DELETE FROM site_calendar_mirror_items WHERE folder_id = ?1", [folder])?;
            store.db().execute("DELETE FROM site_calendar_mirror_folders WHERE site_id = ?1 AND user_id = ?2", params![site, user.id])?;
            mapped.remove(&site);
        }
    }
    for (site, role) in &sites {
        let want = crate::store::as_folder_name(&site.name);
        let existing = match mapped.get(&site.id) {
            Some(f) => store.folder(*f)?.filter(|f| !f.deleted && f.user_id == user.id && f.class == FolderClass::Calendar),
            None => None,
        };
        let folder = match existing {
            Some(f) => {
                if !f.name.starts_with(&want) {
                    let _ = store.update_folder(f.id, Some(&want), None);
                }
                f.id
            }
            None => {
                if let Some(old) = mapped.get(&site.id) {
                    store.db().execute("DELETE FROM site_calendar_mirror_items WHERE folder_id = ?1", [*old])?;
                }
                let mut made = None;
                for n in 1..20 {
                    let name = if n == 1 { want.clone() } else { format!("{want} ({n})") };
                    if let Ok(f) = store.create_folder(user.id, Some(cal.id), &name, FolderClass::Calendar, WRITER) {
                        made = Some(f.id);
                        break;
                    }
                }
                let Some(id) = made else { continue };
                store.db().execute(
                    "INSERT INTO site_calendar_mirror_folders (site_id, user_id, folder_id) VALUES (?1, ?2, ?3) ON CONFLICT (site_id, user_id) DO UPDATE SET folder_id = excluded.folder_id",
                    params![site.id, user.id, id],
                )?;
                id
            }
        };
        mirror_site(app, user, site.id, folder, role.can_write()).await?;
    }
    Ok(())
}

/// A site event from what a mail app holds.
fn from_app(e: &Event, site: i64, before: Option<&SiteEvent>) -> SiteEvent {
    SiteEvent {
        id: before.map_or(0, |b| b.id),
        site_id: site,
        title: if e.subject.trim().is_empty() { "(no title)".into() } else { e.subject.clone() },
        location: e.location.clone(),
        notes: e.body.clone(),
        start: e.start,
        end: e.end,
        all_day: e.all_day,
        created_by: String::new(),
        updated: 0,
        updated_by: String::new(),
        recurrence: e.recurrence.clone(),
        series_start: None,
        series_end: None,
        occurrence_start: None,
        exceptions: Vec::new(),
        attendees: before.map(|b| b.attendees.clone()).unwrap_or_default(),
        organizer: None,
    }
}

/// Save a site event as the person would in the web app; returns its id.
async fn save(app: &Shared, user: &User, ev: &SiteEvent, exceptions: &[crate::model::Exception]) -> Option<i64> {
    let mut v = serde_json::to_value(ev).ok()?;
    v["site"] = json!(ev.site_id);
    let id = crate::webmail::site_api::save_event(app, user, &Bytes::from(v.to_string())).await.ok()?["id"].as_i64()?;
    if ev.recurrence.is_some() && crate::caldav::sync_exceptions(app, id, exceptions) {
        let _ = crate::webmail::site_api::resend_site_invites(app, user, id).await;
    }
    Some(id)
}

async fn mirror_site(app: &Shared, user: &User, site: i64, folder: i64, can_write: bool) -> Result<()> {
    let store = &app.store;
    let rows = store.mirror_rows(folder)?;
    let items: HashMap<i64, crate::store::Item> = store.items(folder, 0, MAX_EVENTS as i64 + 100)?.into_iter().filter(|i| i.kind == ItemKind::Event).map(|i| (i.id, i)).collect();
    // 1. What the mail app changed.
    let mut kept: Vec<Row> = Vec::new();
    for row in rows {
        let current = store.site_event(row.event_id)?.filter(|e| e.site_id == site);
        match (items.get(&row.item_id).filter(|i| crate::notebook_mirror::same_item(i, row.item_modseq)), current) {
            (None, Some(e)) if can_write => {
                let _ = crate::webmail::site_api::delete_event(app, user, &Bytes::from(json!({ "id": e.id }).to_string())).await;
                store.forget_mirror_row(row.item_id)?;
            }
            (None, _) => store.forget_mirror_row(row.item_id)?,
            (Some(item), Some(e)) if item.modseq > row.item_modseq && can_write => {
                if let Some(ev) = item.event() {
                    let wanted = from_app(&ev, site, Some(&e));
                    // Only a change of the event itself (not a reminder or the like) goes back.
                    let changed = signature(&SiteEvent { exceptions: ev.exceptions.clone(), ..wanted.clone() }) != signature(&e);
                    if changed {
                        save(app, user, &wanted, &ev.exceptions).await;
                    }
                }
                kept.push(Row { sig: String::new(), ..row });
            }
            _ => kept.push(row),
        }
    }
    // Events added in the app.
    let known: Vec<i64> = kept.iter().map(|r| r.item_id).collect();
    for item in items.values().filter(|i| !known.contains(&i.id)) {
        let ev = item.event();
        let made = match (&ev, can_write) {
            (Some(ev), true) => save(app, user, &from_app(ev, site, None), &ev.exceptions).await,
            _ => None,
        };
        match made {
            Some(id) => {
                store.set_mirror_row(item.id, folder, id, "", 0)?;
                kept.push(Row { item_id: item.id, event_id: id, sig: String::new(), item_modseq: 0 });
            }
            None => store.delete_item(item.id, WRITER)?,
        }
    }
    // 2. What changed in the site calendar.
    let events = store.site_event_series(site, i64::MIN / 2, i64::MAX / 2)?.collect::<Result<Vec<_>>>()?;
    let host = app.hostname().to_string();
    for e in &events {
        let sig = signature(e);
        let row = kept.iter().find(|r| r.event_id == e.id);
        let data = serde_json::to_string(&as_event(e, format!("site-copy-{site}-{}@{host}", e.id), &app.cfg.time_zone))?;
        let uid = format!("site-copy-{site}-{}@{host}", e.id);
        let item_id = match row.and_then(|r| items.get(&r.item_id).map(|i| (r, i))) {
            Some((r, i)) if r.sig == sig && i.modseq == r.item_modseq => continue,
            Some((r, _)) => {
                store.update_pim(r.item_id, &data, WRITER)?;
                r.item_id
            }
            None => store.insert_pim(user.id, folder, ItemKind::Event, &data, Some(&uid), WRITER)?,
        };
        let modseq = store.item(item_id)?.map(|i| i.modseq).unwrap_or(0);
        store.set_mirror_row(item_id, folder, e.id, &sig, modseq)?;
    }
    // Events gone from the site.
    for r in kept.iter().filter(|r| !events.iter().any(|e| e.id == r.event_id)) {
        if items.contains_key(&r.item_id) {
            store.delete_item(r.item_id, WRITER)?;
        }
        store.forget_mirror_row(r.item_id)?;
    }
    Ok(())
}

/// Notebook, site calendar and plan task copies for someone, at most every 15 seconds
/// (called on each request of their mail apps).
pub async fn mirror_soon(app: &Shared, user: &User) {
    let t = crate::store::now();
    {
        let mut last = app.mirrored.lock().unwrap_or_else(|e| e.into_inner());
        if last.get(&user.id).is_some_and(|l| t - l < 15) {
            return;
        }
        last.insert(user.id, t);
        last.retain(|_, l| t - *l < 3600);
    }
    mirror_now(app, user).await;
}

/// Run all kinds of copies for someone now.
pub async fn mirror_now(app: &Shared, user: &User) {
    if app.collab_enabled()
        && crate::features::on(app, "notes")
        && let Err(e) = app.store.mirror_notebooks(user.id)
    {
        tracing::debug!("notebook copies for {}: {e:#}", user.email);
    }
    // Copies of a feature that is off are left as they are until it is on again.
    if crate::features::on(app, "sites")
        && let Err(e) = mirror_site_calendars(app, user).await
    {
        tracing::debug!("site calendar copies for {}: {e:#}", user.email);
    }
    if crate::features::plans_on(app)
        && let Err(e) = crate::plan_mirror::mirror_plan_tasks(app, user).await
    {
        tracing::debug!("plan task copies for {}: {e:#}", user.email);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::Role;

    #[tokio::test]
    async fn site_calendars_in_mail_apps() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let site = s.create_site(user.id, "Messe", "").unwrap();
        s.set_site_member(site, anna.id, Role::Editor).unwrap();
        let t0 = 2_000_000_000;
        let save_as = |u: &User, v: serde_json::Value| {
            let (app, u) = (app.clone(), u.clone());
            async move { crate::webmail::site_api::save_event(&app, &u, &Bytes::from(v.to_string())).await.unwrap()["id"].as_i64().unwrap() }
        };
        let ev = save_as(&user, json!({ "site": site, "title": "Aufbau", "start": t0, "end": t0 + 3600 })).await;
        mirror_site_calendars(&app, &anna).await.unwrap();
        let folder = s.site_calendar_mirror_folders(anna.id).unwrap()[0].1;
        assert!(s.is_mirror_folder(folder).unwrap());
        assert_eq!(s.folder(folder).unwrap().unwrap().name, "Messe");
        let events = |f: i64| s.items(f, 0, 100).unwrap().into_iter().map(|i| (i.id, i.event().unwrap())).collect::<Vec<_>>();
        let list = events(folder);
        assert_eq!((list.len(), list[0].1.subject.as_str(), list[0].1.busy), (1, "Aufbau", BusyStatus::Free));
        // Unchanged: nothing written.
        let m = s.item(list[0].0).unwrap().unwrap().modseq;
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert_eq!(s.item(list[0].0).unwrap().unwrap().modseq, m);
        // The web app's calendar leaves the copy out.
        let r = crate::webmail::calendar_api::list(&app, &anna, &format!("from={}&to={}", t0 - 10, t0 + 7200)).unwrap();
        assert!(r["events"].as_array().unwrap().is_empty());
        // A change in the app reaches the site event.
        let (iid, mut e) = events(folder).remove(0);
        e.subject = "Aufbau Halle 3".into();
        e.start += 1800;
        e.end += 1800;
        s.update_pim(iid, &serde_json::to_string(&e).unwrap(), "eas").unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        let se = s.site_event(ev).unwrap().unwrap();
        assert_eq!((se.title.as_str(), se.start), ("Aufbau Halle 3", t0 + 1800));
        // A reminder set on the phone doesn't touch the site event.
        let (iid, mut e) = events(folder).remove(0);
        e.reminder = Some(15);
        s.update_pim(iid, &serde_json::to_string(&e).unwrap(), "eas").unwrap();
        let updated = s.site_event(ev).unwrap().unwrap().updated;
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert_eq!(s.site_event(ev).unwrap().unwrap().updated, updated);
        // An event added in the app joins the site calendar; one deleted leaves it.
        let new = Event { subject: "Abbau".into(), start: t0 + 86_400, end: t0 + 90_000, ..Default::default() };
        let nid = s.insert_pim(anna.id, folder, ItemKind::Event, &serde_json::to_string(&new).unwrap(), None, "eas").unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        let all: Vec<_> = s.site_event_series(site, 0, i64::MAX / 2).unwrap().map(Result::unwrap).collect();
        assert!(all.iter().any(|x| x.title == "Abbau"));
        s.delete_item(nid, "eas").unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert_eq!(s.site_event_series(site, 0, i64::MAX / 2).unwrap().count(), 1);
        // A change on the site reaches the copy of someone else.
        mirror_site_calendars(&app, &user).await.unwrap();
        let own = s.site_calendar_mirror_folders(user.id).unwrap()[0].1;
        assert_eq!(events(own)[0].1.subject, "Aufbau Halle 3");
        // Viewers: changes and deletions are put back.
        s.set_site_member(site, anna.id, Role::Viewer).unwrap();
        let (iid, mut e) = events(folder).remove(0);
        e.subject = "Falsch".into();
        s.update_pim(iid, &serde_json::to_string(&e).unwrap(), "eas").unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert_eq!(s.site_event(ev).unwrap().unwrap().title, "Aufbau Halle 3");
        assert_eq!(events(folder)[0].1.subject, "Aufbau Halle 3");
        s.delete_item(events(folder)[0].0, "eas").unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert!(s.site_event(ev).unwrap().is_some());
        assert_eq!(events(folder).len(), 1);
        // Leaving the site removes the folder.
        s.remove_site_member(site, anna.id).unwrap();
        mirror_site_calendars(&app, &anna).await.unwrap();
        assert!(s.site_calendar_mirror_folders(anna.id).unwrap().is_empty());
    }
}
