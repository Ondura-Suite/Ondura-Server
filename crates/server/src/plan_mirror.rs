//! Plan tasks in mail apps (ActiveSync, EWS): the tasks of plans assigned to
//! someone appear in their mailbox in a tasks folder *Assigned to me* under
//! *Tasks* (open ones, and completed ones for a week). Like the other copies
//! (see [`crate::calendar_mirror`]) they are kept in step both ways: changes
//! in the plans reach the copies, and a task completed or changed in a mail
//! app changes the plan task for people who may edit the plan (through the
//! same call as the web app); otherwise the copy is put back. A copy deleted
//! in the app comes back (unassigning happens in the plan); a task added to
//! the folder in an app moves to the person's own *Tasks*.

use std::collections::HashMap;

use anyhow::Result;
use axum::body::Bytes;
use serde_json::json;

use crate::app::Shared;
use crate::db::params;
use crate::model::{FolderClass, Importance, ItemKind, Task};
use crate::plans::Card;
use crate::store::{Store, User, now};

const WRITER: &str = "plancopy";
/// Name of the folder (under *Tasks*).
pub const FOLDER_NAME: &str = "Assigned to me";
/// How long completed tasks stay in the folder.
const KEEP_DONE: i64 = 7 * 86_400;

struct Row {
    item_id: i64,
    task_id: i64,
    sig: String,
    item_modseq: i64,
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

impl Store {
    /// Plan tasks assigned to someone for their copies: open ones, and those
    /// completed since `done_since` (card, plan name).
    pub fn cards_for_copies(&self, user_id: i64, done_since: i64) -> Result<Vec<(Card, String)>> {
        let mut list = self.cards_assigned_to(user_id)?;
        let done: Vec<i64> = {
            let db = self.db_read();
            let st = db.prepare(
                "SELECT t.id FROM plan_tasks t JOIN plan_assignees a ON a.task_id = t.id AND a.user_id = ?1 \
                 JOIN plans p ON p.id = t.plan_id JOIN drive_members m ON m.drive_id = p.drive_id AND m.user_id = ?1 \
                 WHERE t.progress = 100 AND t.completed_at >= ?2",
            )?;
            st.query_map(params![user_id, done_since], |r| r.get(0))?
        };
        for id in done {
            if let Some(c) = self.card(id)?
                && let Some(p) = self.plan(c.plan_id)?
            {
                list.push((c, p.name));
            }
        }
        Ok(list)
    }

    pub fn plan_mirror_folder(&self, user_id: i64) -> Result<Option<i64>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT folder_id FROM plan_mirror_folders WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    /// Everyone with plan task copies.
    pub fn plan_mirror_users(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT user_id FROM plan_mirror_folders")?;
        st.query_map(params![], |r| r.get(0))
    }

    fn plan_rows(&self, folder: i64) -> Result<Vec<Row>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, task_id, sig, item_modseq FROM plan_mirror_items WHERE folder_id = ?1")?;
        st.query_map([folder], |r| Ok(Row { item_id: r.get(0)?, task_id: r.get(1)?, sig: r.get(2)?, item_modseq: r.get(3)? }))
    }
}

/// Bring someone's copies of their assigned plan tasks in line.
pub async fn mirror_plan_tasks(app: &Shared, user: &User) -> Result<()> {
    if !user.mailbox || user.kind != "user" {
        return Ok(());
    }
    let store = &app.store;
    let cards = store.cards_for_copies(user.id, now() - KEEP_DONE)?;
    let existing = match store.plan_mirror_folder(user.id)? {
        Some(f) => store.folder(f)?.filter(|f| !f.deleted && f.user_id == user.id && f.class == FolderClass::Tasks),
        None => None,
    };
    // Nothing assigned and no folder yet: nothing to show.
    if cards.is_empty() && existing.is_none() {
        return Ok(());
    }
    let Some(tasks_root) = store.folder_by_role(user.id, "tasks")? else { return Ok(()) };
    let folder = match existing {
        Some(f) => f.id,
        None => {
            if let Some(old) = store.plan_mirror_folder(user.id)? {
                store.db().execute("DELETE FROM plan_mirror_items WHERE folder_id = ?1", [old])?;
            }
            let mut made = None;
            for n in 1..20 {
                let name = if n == 1 { FOLDER_NAME.to_string() } else { format!("{FOLDER_NAME} ({n})") };
                if let Ok(f) = store.create_folder(user.id, Some(tasks_root.id), &name, FolderClass::Tasks, WRITER) {
                    made = Some(f.id);
                    break;
                }
            }
            let Some(id) = made else { return Ok(()) };
            store.db().execute(
                "INSERT INTO plan_mirror_folders (user_id, folder_id) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET folder_id = excluded.folder_id",
                params![user.id, id],
            )?;
            id
        }
    };
    let rows = store.plan_rows(folder)?;
    let items: HashMap<i64, crate::store::Item> = store.items(folder, 0, 5000)?.into_iter().filter(|i| i.kind == ItemKind::Task).map(|i| (i.id, i)).collect();
    // 1. What the mail app changed.
    let mut valid = Vec::new();
    for row in &rows {
        let Some(item) = items.get(&row.item_id).filter(|i| crate::notebook_mirror::same_item(i, row.item_modseq)) else {
            // Deleted in the app: it comes back below.
            store.db().execute("DELETE FROM plan_mirror_items WHERE item_id = ?1", [row.item_id])?;
            continue;
        };
        valid.push(row.item_id);
        if item.modseq <= row.item_modseq {
            continue;
        }
        if let (Some(t), Some(before)) = (item.task(), store.card(row.task_id)?) {
            let wanted = from_app(&t, &before);
            let plan = cards.iter().find(|(c, _)| c.id == before.id).map(|(_, p)| p.clone()).unwrap_or_default();
            if signature(&wanted, &plan) != signature(&before, &plan) {
                // Refused (a viewer of the plan): the copy is put back below.
                let _ = crate::webmail::plan_api::save_card(app, user, &Bytes::from(json!({ "card": wanted }).to_string()));
            }
        }
        store.db().execute("UPDATE plan_mirror_items SET sig = '' WHERE item_id = ?1", [row.item_id])?;
    }
    // Tasks added to the folder in the app go to the person's own tasks.
    for item in items.values().filter(|i| !valid.contains(&i.id)) {
        store.move_item(item.id, tasks_root.id, WRITER)?;
    }
    // 2. What changed in the plans.
    let rows = store.plan_rows(folder)?;
    let items: HashMap<i64, crate::store::Item> = store.items(folder, 0, 5000)?.into_iter().filter(|i| i.kind == ItemKind::Task).map(|i| (i.id, i)).collect();
    let cards = store.cards_for_copies(user.id, now() - KEEP_DONE)?;
    for (card, plan) in &cards {
        let sig = signature(card, plan);
        let row = rows.iter().find(|r| r.task_id == card.id).and_then(|r| items.get(&r.item_id).map(|i| (r, i)));
        let data = serde_json::to_string(&as_task(card, plan))?;
        let item_id = match row {
            Some((r, i)) if r.sig == sig && i.modseq == r.item_modseq => continue,
            Some((r, _)) => {
                store.update_pim(r.item_id, &data, WRITER)?;
                r.item_id
            }
            None => store.insert_pim(user.id, folder, ItemKind::Task, &data, None, WRITER)?,
        };
        let modseq = store.item(item_id)?.map(|i| i.modseq).unwrap_or(0);
        store.db().execute(
            "INSERT INTO plan_mirror_items (item_id, folder_id, task_id, sig, item_modseq) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (item_id) DO UPDATE SET task_id = excluded.task_id, sig = excluded.sig, item_modseq = excluded.item_modseq",
            params![item_id, folder, card.id, sig, modseq],
        )?;
    }
    // No longer assigned, gone, or completed long ago.
    for r in rows.iter().filter(|r| !cards.iter().any(|(c, _)| c.id == r.task_id)) {
        if items.contains_key(&r.item_id) {
            store.delete_item(r.item_id, WRITER)?;
        }
        store.db().execute("DELETE FROM plan_mirror_items WHERE item_id = ?1", [r.item_id])?;
    }
    Ok(())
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
