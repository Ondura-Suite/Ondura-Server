//! Plan tasks in mail apps (ActiveSync, EWS): the tasks of plans assigned to
//! someone appear in their mailbox in a tasks folder *Assigned to me* under
//! *Tasks* (open ones, and completed ones for a week). Like the other copies
//! (see [`crate::copies`]) they are kept in step both ways: changes
//! in the plans reach the copies, and a task completed or changed in a mail
//! app changes the plan task for people who may edit the plan (through the
//! same call as the web app); otherwise the copy is put back. A copy deleted
//! in the app comes back (unassigning happens in the plan); a task added to
//! the folder in an app moves to the person's own *Tasks*.

use std::collections::BTreeMap;

use anyhow::Result;
use axum::body::Bytes;
use serde_json::json;

use crate::app::Shared;
use crate::copies::{Copy, Kind, Shown, answered, folder_for};
use crate::db::params;
use crate::model::{FolderClass, Importance, ItemKind, Task};
use crate::plans::Card;
use crate::store::{Item, Store, User, now};

/// Name of the folder (under *Tasks*).
pub const FOLDER_NAME: &str = "Assigned to me";
/// How long completed tasks stay in the folder.
const KEEP_DONE: i64 = 7 * 86_400;

/// The tasks assigned to someone.
struct Cards<'a> {
    app: &'a Shared,
    user: &'a User,
}

fn signature(c: &Card, plan: &str) -> String {
    let key = (&c.title, &c.notes, c.start, c.due, c.progress, c.priority, &c.checklist, plan);
    crate::caldav::digest_hex(serde_json::to_string(&key).unwrap_or_default().as_bytes())
}

fn importance(priority: u8) -> Importance {
    match priority {
        0 | 1 => Importance::High,
        3 => Importance::Low,
        _ => Importance::Normal,
    }
}

fn as_task(c: &Card, plan: &str) -> Task {
    Task {
        subject: c.title.clone(),
        body: c.notes.clone(),
        start: c.start,
        due: c.due,
        complete: c.progress == 100,
        completed_at: c.completed_at,
        percent_complete: c.progress,
        importance: importance(c.priority),
        categories: vec![plan.to_string()],
        steps: c.checklist.clone(),
        ..Default::default()
    }
}

/// The plan task with what a mail app changed.
fn from_app(t: &Task, before: &Card) -> Card {
    let progress = if t.complete || t.percent_complete >= 100 {
        100
    } else if t.percent_complete > 0 {
        50
    } else if before.progress == 100 {
        0
    } else {
        before.progress
    };
    let priority = match (t.importance, before.priority) {
        (Importance::High, p) if p <= 1 => p,
        (Importance::High, _) => 1,
        (Importance::Low, _) => 3,
        (Importance::Normal, p) if p == 2 => p,
        (Importance::Normal, _) => 2,
    };
    Card {
        title: if t.subject.trim().is_empty() { before.title.clone() } else { t.subject.trim().to_string() },
        notes: t.body.clone(),
        start: t.start,
        due: t.due,
        progress,
        priority,
        checklist: t.steps.clone(),
        ..before.clone()
    }
}

impl Shown for Cards<'_> {
    const KIND: Kind = Kind { items: "plan_mirror_items", of: "task_id", unused: "", item: ItemKind::Task, class: FolderClass::Tasks, writer: "plancopy" };

    fn there(&self) -> Result<BTreeMap<i64, String>> {
        let cards = self.app.store.cards_assigned_to(self.user.id, Some(now() - KEEP_DONE))?;
        Ok(cards.iter().map(|(c, plan)| (c.id, signature(c, plan))).collect())
    }

    fn copy(&self, id: i64) -> Result<Option<Copy>> {
        let store = &self.app.store;
        let Some(card) = store.card(id)? else { return Ok(None) };
        let Some(plan) = store.plan(card.plan_id)? else { return Ok(None) };
        Ok(Some(Copy { data: serde_json::to_string(&as_task(&card, &plan.name))?, uid: None }))
    }

    /// (It comes back: unassigning happens in the plan.)
    async fn deleted(&self, _: i64) -> Result<()> {
        Ok(())
    }

    async fn changed(&self, id: i64, item: &Item) -> Result<()> {
        let (Some(task), Some(before)) = (item.task(), self.app.store.card(id)?) else { return Ok(()) };
        let wanted = from_app(&task, &before);
        if signature(&wanted, "") != signature(&before, "") {
            // (Refused for a viewer of the plan.)
            answered(crate::webmail::plan_api::save_card(self.app, self.user, &Bytes::from(json!({ "card": wanted }).to_string())))?;
        }
        Ok(())
    }

    async fn added(&self, _: &Item) -> Result<Option<i64>> {
        Ok(None)
    }
}

impl Store {
    pub fn plan_mirror_folder(&self, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_opt("SELECT folder_id FROM plan_mirror_folders WHERE user_id = ?1", [user_id], |r| r.get(0))
    }
}

/// Brings someone's copies of their assigned plan tasks in line.
pub async fn mirror_plan_tasks(app: &Shared, user: &User) -> Result<()> {
    let store = &app.store;
    let cards = Cards { app, user };
    let was = store.plan_mirror_folder(user.id)?;
    let has_one = match was {
        Some(f) => store.folder(f)?.is_some_and(|f| !f.deleted),
        None => false,
    };
    // Nothing assigned and no folder yet: nothing to show.
    if !has_one && cards.there()?.is_empty() {
        return Ok(());
    }
    let Some(tasks) = store.folder_by_role(user.id, "tasks")? else { return Ok(()) };
    let Some((folder, new)) = folder_for(store, user.id, was, tasks.id, FOLDER_NAME, &Cards::KIND)? else { return Ok(()) };
    if new {
        let mut db = store.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM plan_mirror_items WHERE folder_id = ?1", [was.unwrap_or(0)])?;
        tx.execute("INSERT INTO plan_mirror_folders (user_id, folder_id) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET folder_id = excluded.folder_id", params![user.id, folder])?;
        tx.commit()?;
    }
    crate::copies::keep(store, user.id, folder, tasks.id, &cards).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::Role;

    #[tokio::test]
    async fn assigned_plan_tasks_in_mail_apps() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        // No assignments: no folder.
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert!(s.plan_mirror_folder(anna.id).unwrap().is_none());
        let lib = s.create_library(user.id, "Projekte").unwrap();
        s.set_drive_member(lib, anna.id, Role::Editor).unwrap();
        let plan = s.create_plan(lib, "Messe", "To do", user.id).unwrap();
        let bucket = s.buckets(plan).unwrap()[0].id;
        let card = Card { plan_id: plan, bucket_id: bucket, title: "Stand bestellen".into(), assignees: vec![anna.id], priority: 1, due: Some(2_000_000_000), ..Default::default() };
        let id = s.save_card(&card, user.id).unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        let folder = s.plan_mirror_folder(anna.id).unwrap().unwrap();
        assert!(s.is_mirror_folder(folder).unwrap());
        assert_eq!(s.folder(folder).unwrap().unwrap().name, FOLDER_NAME);
        let tasks = |f: i64| s.items(f, 0, 100).unwrap().into_iter().map(|i| (i.id, i.task().unwrap())).collect::<Vec<_>>();
        let list = tasks(folder);
        assert_eq!((list.len(), list[0].1.subject.as_str(), list[0].1.importance, list[0].1.categories[0].as_str()), (1, "Stand bestellen", Importance::High, "Messe"));
        // The web app's tasks leave the copy out.
        assert!(crate::webmail::pim_api::tasks(&app, &anna).unwrap()["tasks"].as_array().unwrap().is_empty());
        // Completed on the phone: the plan task is done.
        let (iid, mut t) = tasks(folder).remove(0);
        t.complete = true;
        s.update_pim(iid, &serde_json::to_string(&t).unwrap(), "eas").unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert_eq!(s.card(id).unwrap().unwrap().progress, 100);
        assert!(tasks(folder)[0].1.complete);
        // Reopened in the plan: the copy follows.
        let mut c = s.card(id).unwrap().unwrap();
        c.progress = 50;
        s.save_card(&c, user.id).unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert_eq!((tasks(folder)[0].1.complete, tasks(folder)[0].1.percent_complete), (false, 50));
        // Deleted in the app: it comes back; added in the app: it moves to Tasks.
        s.delete_item(tasks(folder)[0].0, "eas").unwrap();
        let own = Task { subject: "Privat".into(), ..Default::default() };
        let pid = s.insert_pim(anna.id, folder, ItemKind::Task, &serde_json::to_string(&own).unwrap(), None, "eas").unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert_eq!(tasks(folder).iter().map(|(_, t)| t.subject.as_str()).collect::<Vec<_>>(), ["Stand bestellen"]);
        assert_eq!(s.item(pid).unwrap().unwrap().folder_id, s.folder_by_role(anna.id, "tasks").unwrap().unwrap().id);
        // Viewers of the library can't change the plan: the copy is put back.
        s.set_drive_member(lib, anna.id, Role::Viewer).unwrap();
        let (iid, mut t) = tasks(folder).remove(0);
        t.subject = "Anders".into();
        s.update_pim(iid, &serde_json::to_string(&t).unwrap(), "eas").unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert_eq!(s.card(id).unwrap().unwrap().title, "Stand bestellen");
        assert_eq!(tasks(folder)[0].1.subject, "Stand bestellen");
        // Unassigned: the copy goes.
        let mut c = s.card(id).unwrap().unwrap();
        c.assignees.clear();
        s.save_card(&c, user.id).unwrap();
        mirror_plan_tasks(&app, &anna).await.unwrap();
        assert!(tasks(folder).is_empty());
    }
}
