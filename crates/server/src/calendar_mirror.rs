//! Site calendars in mail apps (ActiveSync, EWS): each site someone belongs
//! to appears in their mailbox as a calendar folder under *Calendar*, one
//! event per site event (series with their single changes). They are kept in
//! step both ways (see [`crate::copies`]): site events reach the copies, and
//! events changed, added or deleted in a mail app change the site calendar
//! for its editors (through the same calls as the web app, so invitations go
//! out). For viewers the copies are put back, and a new event goes to their
//! own calendar, as does one the site calendar can't take. Copies are shown
//! as free, so they don't block anyone, carry no reminder, and stay out of
//! the web app's and CalDAV's own calendars, where the site calendars show
//! themselves.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use axum::body::Bytes;
use serde_json::json;

use crate::app::Shared;
use crate::copies::{Copy, Kind, Shown, answered, folder_for, remove_folder};
use crate::db::params;
use crate::model::{BusyStatus, Event, Exception, FolderClass, ItemKind};
use crate::sites::SiteEvent;
use crate::store::{Item, Store, User};

/// The events of a site's calendar.
struct Events<'a> {
    app: &'a Shared,
    user: &'a User,
    site: i64,
    can_write: bool,
}

/// What of an event the site calendar has: a change of anything else (a
/// reminder set on the phone) stays there.
fn same(a: &SiteEvent, b: &SiteEvent) -> bool {
    let shows = |e: &SiteEvent| json!([e.title, e.location, e.notes, e.start, e.end, e.all_day, e.recurrence, e.exceptions]);
    shows(a) == shows(b)
}

impl Events<'_> {
    /// Saves a site event as the person would in the web app: its id, or
    /// `None` when it was refused.
    async fn save(&self, ev: &SiteEvent, exceptions: &[Exception]) -> Result<Option<i64>> {
        let mut v = serde_json::to_value(ev)?;
        v["site"] = json!(self.site);
        let done = crate::webmail::site_api::save_event(self.app, self.user, &Bytes::from(v.to_string())).await;
        let Some(id) = answered(done)?.and_then(|r| r["id"].as_i64()) else { return Ok(None) };
        if ev.recurrence.is_some() && crate::caldav::sync_exceptions(self.app, id, exceptions)? {
            answered(crate::webmail::site_api::resend_site_invites(self.app, self.user, id).await)?;
        }
        Ok(Some(id))
    }

    /// A site event from what a mail app holds.
    fn as_site_event(&self, e: &Event, before: Option<&SiteEvent>) -> SiteEvent {
        SiteEvent {
            id: before.map_or(0, |b| b.id),
            site_id: self.site,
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
}

impl Shown for Events<'_> {
    const KIND: Kind = Kind { items: "site_calendar_mirror_items", of: "event_id", unused: "", item: ItemKind::Event, class: FolderClass::Calendar, writer: "sitecalendar" };

    fn there(&self) -> Result<BTreeMap<i64, String>> {
        let rows = self.app.store.db_read().query_all("SELECT id, version FROM site_events WHERE site_id = ?1", [self.site], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.to_string())))?;
        Ok(rows.into_iter().collect())
    }

    fn copy(&self, id: i64) -> Result<Option<Copy>> {
        let Some(e) = self.app.store.site_event(id)?.filter(|e| e.site_id == self.site) else { return Ok(None) };
        let uid = format!("site-copy-{}-{id}@{}", self.site, self.app.hostname());
        let ev = Event {
            uid: uid.clone(),
            subject: e.title,
            location: e.location,
            body: e.notes,
            start: e.start,
            end: e.end,
            all_day: e.all_day,
            tz: self.app.cfg.time_zone.clone(),
            busy: BusyStatus::Free,
            recurrence: e.recurrence,
            exceptions: e.exceptions,
            ..Default::default()
        };
        Ok(Some(Copy { data: serde_json::to_string(&ev)?, uid: Some(uid) }))
    }

    async fn deleted(&self, id: i64) -> Result<()> {
        if self.can_write {
            answered(crate::webmail::site_api::delete_event(self.app, self.user, &Bytes::from(json!({ "id": id }).to_string())).await)?;
        }
        Ok(())
    }

    async fn changed(&self, id: i64, item: &Item) -> Result<()> {
        let Some(ev) = item.event().filter(|_| self.can_write) else { return Ok(()) };
        let Some(e) = self.app.store.site_event(id)? else { return Ok(()) };
        let wanted = self.as_site_event(&ev, Some(&e));
        if !same(&SiteEvent { exceptions: ev.exceptions.clone(), ..wanted.clone() }, &e) {
            self.save(&wanted, &ev.exceptions).await?;
        }
        Ok(())
    }

    async fn added(&self, item: &Item) -> Result<Option<i64>> {
        let Some(ev) = item.event().filter(|_| self.can_write) else { return Ok(None) };
        self.save(&self.as_site_event(&ev, None), &ev.exceptions).await
    }
}

impl Store {
    pub fn site_calendar_mirror_folders(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().query_all("SELECT site_id, folder_id FROM site_calendar_mirror_folders WHERE user_id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Whether a folder holds a copy of a site calendar, notebook or plan tasks.
    pub fn is_mirror_folder(&self, folder_id: i64) -> Result<bool> {
        let found: Option<i64> = self.db_read().query_opt(
            "SELECT 1 FROM site_calendar_mirror_folders WHERE folder_id = ?1 UNION SELECT 1 FROM notebook_mirror_folders WHERE folder_id = ?1 UNION SELECT 1 FROM plan_mirror_folders WHERE folder_id = ?1",
            [folder_id],
            |r| r.get(0),
        )?;
        Ok(found.is_some())
    }

    /// Someone's folders of a class, without those that hold copies: what
    /// they show shows itself in the web app.
    pub fn own_folders(&self, user_id: i64, class: FolderClass) -> Result<Vec<i64>> {
        let copies: HashSet<i64> = self
            .db_read()
            .query_all(
                "SELECT folder_id FROM site_calendar_mirror_folders WHERE user_id = ?1 UNION SELECT folder_id FROM notebook_mirror_folders WHERE user_id = ?1 UNION SELECT folder_id FROM plan_mirror_folders WHERE user_id = ?1",
                [user_id],
                |r| r.get(0),
            )?
            .into_iter()
            .collect();
        Ok(self.folders(user_id)?.into_iter().filter(|f| f.class == class && !copies.contains(&f.id)).map(|f| f.id).collect())
    }
}

/// Brings someone's site calendar copies in line with their sites.
pub async fn mirror_site_calendars(app: &Shared, user: &User) -> Result<()> {
    let (store, kind) = (&app.store, &Events::KIND);
    let Some(calendar) = store.folder_by_role(user.id, "calendar")? else { return Ok(()) };
    let sites = store.sites_for(user.id)?;
    let mapped: HashMap<i64, i64> = store.site_calendar_mirror_folders(user.id)?.into_iter().collect();
    let open: HashSet<i64> = sites.iter().map(|(s, _)| s.id).collect();
    // Sites the person left.
    for (site, folder) in mapped.iter().filter(|(s, _)| !open.contains(s)) {
        remove_folder(store, user.id, *folder, kind)?;
        let mut db = store.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM site_calendar_mirror_items WHERE folder_id = ?1", [folder])?;
        tx.execute("DELETE FROM site_calendar_mirror_folders WHERE site_id = ?1 AND user_id = ?2", params![site, user.id])?;
        tx.commit()?;
    }
    for (site, role) in &sites {
        let was = mapped.get(&site.id).copied();
        let Some((folder, new)) = folder_for(store, user.id, was, calendar.id, &crate::store::as_folder_name(&site.name), kind)? else { continue };
        if new {
            let mut db = store.db();
            let tx = db.transaction()?;
            tx.execute("DELETE FROM site_calendar_mirror_items WHERE folder_id = ?1", [was.unwrap_or(0)])?;
            tx.execute(
                "INSERT INTO site_calendar_mirror_folders (site_id, user_id, folder_id) VALUES (?1, ?2, ?3) ON CONFLICT (site_id, user_id) DO UPDATE SET folder_id = excluded.folder_id",
                params![site.id, user.id, folder],
            )?;
            tx.commit()?;
        }
        let events = Events { app, user, site: site.id, can_write: role.can_write() };
        crate::copies::keep(store, user.id, folder, calendar.id, &events).await?;
    }
    Ok(())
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
        // One date of a series changed on the site reaches it as well.
        let weekly = save_as(&user, json!({ "site": site, "title": "Runde", "start": t0, "end": t0 + 3600, "recurrence": { "freq": "daily", "interval": 1, "count": 3 } })).await;
        mirror_site_calendars(&app, &user).await.unwrap();
        let change = Exception { original_start: t0 + 86_400, subject: Some("Runde am Stand".into()), ..Default::default() };
        s.set_site_occurrence(weekly, t0 + 86_400, Some(change)).unwrap();
        mirror_site_calendars(&app, &user).await.unwrap();
        assert!(events(own).iter().any(|(_, e)| e.exceptions.iter().any(|x| x.subject.as_deref() == Some("Runde am Stand"))));
        s.delete_site_event(weekly).unwrap();
        mirror_site_calendars(&app, &user).await.unwrap();
        assert_eq!(events(own).len(), 1);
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
