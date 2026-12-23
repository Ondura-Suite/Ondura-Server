//! Copies for mail apps (ActiveSync, EWS): shared notebooks, site calendars
//! and assigned plan tasks appear in a mailbox as folders of their own, kept
//! in step both ways. Here is what the three kinds have in common; what each
//! shows, and what a change in an app does, is in [`crate::notebook_mirror`],
//! [`crate::calendar_mirror`] and [`crate::plan_mirror`].
//!
//! A run compares marks: what a copy showed when it was written (`sig`), and
//! the number of the item's last change. Only what differs is read. It happens
//! when a mail app talks to the server, every 30 seconds for those whose apps
//! did lately, and every ten minutes for everyone with such folders.
//!
//! What an app deletes is deleted for everybody, so a copy counts as deleted
//! only when it is known to be gone. An error is no answer: it ends the run,
//! and the next one starts again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;

use anyhow::Result;

use crate::app::Shared;
use crate::db::{Tx, params};
use crate::model::{FolderClass, ItemKind};
use crate::store::{Item, Pim, Store, User};

/// Where a kind of copies is noted, and what they are.
pub(crate) struct Kind {
    /// The table that says which item shows what …
    pub items: &'static str,
    /// … and its column for what is shown.
    pub of: &'static str,
    /// A column earlier versions used, which still wants a number.
    pub unused: &'static str,
    pub item: ItemKind,
    pub class: FolderClass,
    /// Who writes them, so that own changes are told apart from the apps'.
    pub writer: &'static str,
}

/// A copy as an item.
pub(crate) struct Copy {
    pub data: String,
    pub uid: Option<String>,
}

/// What a folder of copies shows.
pub(crate) trait Shown {
    const KIND: Kind;

    /// All there is to show, by id, with a mark that changes whenever its
    /// copy has to.
    fn there(&self) -> Result<BTreeMap<i64, String>>;

    /// One of them as an item. `None`: it is gone meanwhile.
    fn copy(&self, id: i64) -> Result<Option<Copy>>;

    /// An app deleted the copy. (What is still there gets a new one.)
    fn deleted(&self, id: i64) -> impl Future<Output = Result<()>> + Send;

    /// An app changed the copy. (It is written again afterwards.)
    fn changed(&self, id: i64, item: &Item) -> impl Future<Output = Result<()>> + Send;

    /// An app added an item to the folder: what it became. `None`: nothing,
    /// it goes to the person's own folder.
    fn added(&self, item: &Item) -> impl Future<Output = Result<Option<i64>>> + Send;
}

/// Which item shows what.
struct Row {
    item: i64,
    of: i64,
    sig: String,
    /// The item's change number when it was written …
    modseq: i64,
    /// … and as it is now.
    seen: i64,
}

/// What came of something that may be refused: `None` then. A refusal is an
/// answer, a failure isn't.
pub(crate) fn allowed<T>(done: Result<T>) -> Result<Option<T>> {
    match done {
        Err(e) if crate::webmail::for_people(&e).is_none() => Err(e),
        done => Ok(done.ok()),
    }
}

/// The same for what the web app's calls answer.
pub(crate) fn answered<T>(done: std::result::Result<T, (axum::http::StatusCode, String)>) -> Result<Option<T>> {
    match done {
        Ok(v) => Ok(Some(v)),
        Err((code, why)) if code.is_server_error() => Err(anyhow::Error::msg(why).context("not done")),
        Err(_) => Ok(None),
    }
}

/// The folder for copies: the one there `was`, renamed when what it shows has
/// another name now, or a new one under a free name (`true`). `None`: the
/// mailbox takes no more folders.
pub(crate) fn folder_for(store: &Store, user: i64, was: Option<i64>, parent: i64, name: &str, kind: &Kind) -> Result<Option<(i64, bool)>> {
    if let Some(id) = was
        && let Some(f) = store.folder(id)?.filter(|f| !f.deleted && f.user_id == user && f.class == kind.class)
    {
        if !f.name.starts_with(name) {
            allowed(store.update_folder(f.id, Some(name), None))?;
        }
        return Ok(Some((f.id, false)));
    }
    for n in 1..20 {
        let name = if n == 1 { name.to_string() } else { format!("{name} ({n})") };
        if let Some(f) = allowed(store.create_folder(user, Some(parent), &name, kind.class, kind.writer))? {
            return Ok(Some((f.id, true)));
        }
    }
    Ok(None)
}

/// Removes a folder of copies when it is still there.
pub(crate) fn remove_folder(store: &Store, user: i64, folder: i64, kind: &Kind) -> Result<()> {
    if store.folder(folder)?.is_some_and(|f| !f.deleted && f.user_id == user) {
        store.delete_folder(folder, kind.writer)?;
    }
    Ok(())
}

/// Notes what an item shows, as part of `tx`.
fn note(tx: &Tx, kind: &Kind, folder: i64, item: i64, of: i64, sig: &str, modseq: i64) -> Result<()> {
    let (table, column) = (kind.items, kind.of);
    let (unused, zero) = if kind.unused.is_empty() { (String::new(), "") } else { (format!(", {}", kind.unused), ", 0") };
    tx.execute(
        &format!(
            "INSERT INTO {table} (item_id, folder_id, {column}, sig, item_modseq{unused}) VALUES (?1, ?2, ?3, ?4, ?5{zero}) \
             ON CONFLICT (item_id) DO UPDATE SET folder_id = excluded.folder_id, {column} = excluded.{column}, sig = excluded.sig, item_modseq = excluded.item_modseq"
        ),
        params![item, folder, of, sig, modseq],
    )?;
    Ok(())
}

impl Store {
    fn copies(&self, kind: &Kind, folder: i64) -> Result<Vec<Row>> {
        self.db_read().query_all(&format!("SELECT item_id, {}, sig, item_modseq FROM {} WHERE folder_id = ?1 ORDER BY item_id", kind.of, kind.items), [folder], |r| {
            Ok(Row { item: r.get(0)?, of: r.get(1)?, sig: r.get(2)?, modseq: r.get(3)?, seen: 0 })
        })
    }

    fn forget_copy(&self, kind: &Kind, item: i64) -> Result<()> {
        self.db().execute(&format!("DELETE FROM {} WHERE item_id = ?1", kind.items), [item])?;
        Ok(())
    }

    /// Writes a copy and notes what it shows, in one step: with only one of
    /// the two done, the next run would take it for something an app did.
    fn put_copy(&self, kind: &Kind, (user, folder): (i64, i64), (of, sig): (i64, &str), row: Option<&Row>, copy: &Copy) -> Result<()> {
        let new = Pim::of(kind.item, &copy.data, copy.uid.as_deref(), kind.writer);
        let mut written = true;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let (item, modseq) = match row {
                None => new.add(&tx, user, folder)?,
                Some(r) => {
                    let now: Option<(i64, Option<String>)> = tx.query_opt("SELECT modseq, data FROM items WHERE id = ?1", [r.item], |x| Ok((x.get(0)?, x.get(1)?)))?;
                    match now.filter(|(modseq, _)| *modseq == r.seen) {
                        Some((modseq, data)) if data.as_ref() == Some(&copy.data) => {
                            written = false;
                            (r.item, modseq)
                        }
                        Some(_) => (r.item, new.write_over(&tx, user, r.item)?),
                        // An app changed or deleted it this moment: the next
                        // run sees to that.
                        None => return Ok(()),
                    }
                }
            };
            note(&tx, kind, folder, item, of, sig, modseq)?;
            tx.commit()?;
        }
        if written {
            self.notify(user, folder);
        }
        Ok(())
    }
}

/// Brings a folder of copies and what they show in line. `own` is the
/// person's own folder of that class.
pub(crate) async fn keep<S: Shown>(store: &Store, user: i64, folder: i64, own: i64, shown: &S) -> Result<()> {
    let kind = &S::KIND;
    let rows = store.copies(kind, folder)?;
    let items = store.item_marks(folder, kind.item)?;
    let mut there = shown.there()?;
    let mut changed = false;

    // 1. What was done in an app.
    let (mut kept, mut known) = (HashMap::new(), HashSet::new());
    for mut row in rows {
        // (The id of a deleted item can come again in old databases. Such an
        // item came after the copy was written.)
        let Some((seen, _)) = items.get(&row.item).filter(|(_, came)| row.modseq == 0 || *came <= row.modseq) else {
            if there.contains_key(&row.of) {
                shown.deleted(row.of).await?;
                changed = true;
            }
            store.forget_copy(kind, row.item)?;
            continue;
        };
        known.insert(row.item);
        row.seen = *seen;
        if kept.contains_key(&row.of) {
            // Two copies of one thing, from two runs at once in earlier versions.
            store.delete_item(row.item, kind.writer)?;
            store.forget_copy(kind, row.item)?;
            continue;
        }
        if row.seen > row.modseq && there.contains_key(&row.of) {
            if let Some(item) = store.item(row.item)? {
                shown.changed(row.of, &item).await?;
            }
            changed = true;
            // Taken over or not, the copy is written again.
            row.sig.clear();
        }
        kept.insert(row.of, row);
    }
    for id in items.keys().filter(|id| !known.contains(id)) {
        let Some(item) = store.item(*id)?.filter(|i| i.folder_id == folder) else { continue };
        let Some(of) = shown.added(&item).await? else {
            allowed(store.move_item(item.id, own, kind.writer))?;
            continue;
        };
        {
            let mut db = store.db();
            let tx = db.transaction()?;
            note(&tx, kind, folder, item.id, of, "", item.modseq)?;
            tx.commit()?;
        }
        kept.insert(of, Row { item: item.id, of, sig: String::new(), modseq: item.modseq, seen: item.modseq });
        changed = true;
    }

    // 2. What was done here.
    if changed {
        there = shown.there()?;
    }
    for (of, sig) in &there {
        let row = kept.get(of);
        if row.is_some_and(|r| r.sig == *sig && r.seen == r.modseq) {
            continue;
        }
        if let Some(copy) = shown.copy(*of)? {
            store.put_copy(kind, (user, folder), (*of, sig), row, &copy)?;
        }
    }
    for r in kept.values().filter(|r| !there.contains_key(&r.of)) {
        store.delete_item(r.item, kind.writer)?;
        store.forget_copy(kind, r.item)?;
    }
    Ok(())
}

// ------------------------------------------------------------------- runs

/// How long after the last request of a mail app someone's copies are looked
/// after closely: a phone waits up to an hour for news.
const ASKED: i64 = 2 * 3600;
/// Everyone's turn comes every so many rounds. (What somebody left goes from
/// their mailbox also when none of their apps asks.)
const EVERYONE: u64 = 20;

/// When copies were compared last, whose are being compared now, and whose
/// apps asked lately.
#[derive(Default)]
pub struct Runs {
    last: HashMap<i64, i64>,
    now: HashSet<i64>,
    asked: HashMap<i64, i64>,
}

fn runs(app: &Shared) -> std::sync::MutexGuard<'_, Runs> {
    app.copies.lock().unwrap_or_else(|e| e.into_inner())
}

/// One at a time for each person: two at once would both take a new note for
/// theirs to add.
struct Run<'a>(&'a Shared, i64);

impl<'a> Run<'a> {
    /// `None`: there is one, or it is less than `pause` seconds since.
    fn start(app: &'a Shared, user: i64, pause: i64) -> Option<Run<'a>> {
        let now = crate::store::now();
        let mut runs = runs(app);
        if runs.now.contains(&user) || runs.last.get(&user).is_some_and(|last| now - last < pause) {
            return None;
        }
        runs.last.insert(user, now);
        runs.now.insert(user);
        Some(Run(app, user))
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        runs(self.0).now.remove(&self.1);
    }
}

/// Compares someone's copies, at most every 15 seconds (on each request of
/// their mail apps).
pub async fn soon(app: &Shared, user: &User) {
    runs(app).asked.insert(user.id, crate::store::now());
    if let Some(_run) = Run::start(app, user.id, 15)
        && let Err(e) = all_kinds(app, user).await
    {
        tracing::warn!("copies for the mail apps of {}: {e:#}", user.email);
    }
}

/// All kinds of copies of someone. Those of a feature that is off stay as they
/// are until it is on again.
async fn all_kinds(app: &Shared, user: &User) -> Result<()> {
    if !user.mailbox || user.kind != "user" {
        return Ok(());
    }
    let mut failed = None;
    if app.collab_enabled() && crate::features::on(app, "notes") {
        failed = app.store.mirror_notebooks(user).await.err();
    }
    if crate::features::on(app, "sites") {
        failed = crate::calendar_mirror::mirror_site_calendars(app, user).await.err().or(failed);
    }
    if crate::features::plans_on(app) {
        failed = crate::plan_mirror::mirror_plan_tasks(app, user).await.err().or(failed);
    }
    failed.map_or(Ok(()), Err)
}

/// Keeps the copies of everyone who has some in line (part of the service
/// `scheduler`, with a loop of its own: mail scheduled for now doesn't wait
/// until many people's calendars are compared).
pub(crate) async fn run(app: Shared) -> Result<()> {
    let mut tick = crate::every(30);
    let mut round = 0u64;
    loop {
        tick.tick().await;
        if let Err(e) = a_round(&app, round.is_multiple_of(EVERYONE)).await {
            tracing::warn!("copies for mail apps: {e:#}");
        }
        round += 1;
    }
}

/// Compares the copies of everyone who has some, or only of those whose apps
/// asked lately.
async fn a_round(app: &Shared, everyone: bool) -> Result<()> {
    let asked: HashSet<i64> = {
        let (mut runs, now) = (runs(app), crate::store::now());
        runs.last.retain(|_, at| now - *at < 3600);
        runs.asked.retain(|_, at| now - *at < ASKED);
        runs.asked.keys().copied().collect()
    };
    let people = app.store.db_read().query_all(
        "SELECT user_id FROM notebook_mirror_folders UNION SELECT user_id FROM site_calendar_mirror_folders UNION SELECT user_id FROM plan_mirror_folders ORDER BY 1",
        params![],
        |r| r.get::<_, i64>(0),
    )?;
    for id in people.into_iter().filter(|id| everyone || asked.contains(id)) {
        let Some(user) = app.store.user(id)? else { continue };
        let (app, email) = (app.clone(), user.email.clone());
        let done = crate::services::apart("copies for mail apps", async move {
            match Run::start(&app, user.id, 0) {
                Some(_run) => all_kinds(&app, &user).await,
                None => Ok(()),
            }
        });
        match done.await {
            // Then it can't answer for the others either.
            Some(Err(e)) if crate::db::failed(&e) => return Err(e),
            Some(Err(e)) => tracing::warn!("copies for the mail apps of {email}: {e:#}"),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::model::{Event, Note};

    fn text(s: &Store, folder: i64) -> Vec<(i64, i64, Note)> {
        s.items(folder, 0, 100).unwrap().into_iter().map(|i| (i.id, i.modseq, i.note().unwrap())).collect()
    }

    /// What an app deletes is deleted for everybody: a failure mustn't look
    /// like that.
    #[tokio::test]
    async fn a_failure_deletes_nothing() {
        let (app, user) = App::test();
        let s = &app.store;
        let nb = s.create_notebook(user.id, "Wiki", 0).unwrap();
        s.add_notebook_page(nb, "", "Eins", "Text", user.id).unwrap();
        let site = s.create_site(user.id, "Messe", "").unwrap();
        s.save_site_event(site, &serde_json::from_value(serde_json::json!({ "title": "Aufbau", "start": 2_000_000_000, "end": 2_000_003_600 })).unwrap(), "N").unwrap();
        all_kinds(&app, &user).await.unwrap();
        for table in ["items", "folders", "site_members", "collab_docs", "site_events"] {
            let away = s.take_away(table);
            assert!(all_kinds(&app, &user).await.is_err(), "{table}");
            drop(away);
        }
        all_kinds(&app, &user).await.unwrap();
        assert_eq!((s.notebook_pages(nb).unwrap().len(), s.site_event_series(site, 0, i64::MAX / 2).unwrap().count()), (1, 1));
        let folders = [s.notebook_mirror_folders(user.id).unwrap(), s.site_calendar_mirror_folders(user.id).unwrap()].concat();
        assert_eq!(folders.iter().map(|(_, f)| s.items(*f, 0, 10).unwrap().len()).collect::<Vec<_>>(), [1, 1]);
        assert_eq!(s.folders(user.id).unwrap().iter().filter(|f| f.name.starts_with("Wiki") || f.name.starts_with("Messe")).count(), 2);
    }

    #[tokio::test]
    async fn what_is_not_taken_over_stays_with_the_person() {
        let (app, user) = App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let nb = s.create_notebook(user.id, "Wiki", 0).unwrap();
        s.set_notebook_member(nb, anna.id, false).unwrap();
        let site = s.create_site(user.id, "Messe", "").unwrap();
        s.set_site_member(site, anna.id, crate::cloud::Role::Editor).unwrap();
        all_kinds(&app, &anna).await.unwrap();
        let (wiki, calendar) = (s.notebook_mirror_folders(anna.id).unwrap()[0].1, s.site_calendar_mirror_folders(anna.id).unwrap()[0].1);
        // A note in a notebook one can only read, an event no calendar takes.
        let note = Note { subject: "Idee".into(), body: "Meine".into(), ..Default::default() };
        let note = s.insert_pim(anna.id, wiki, ItemKind::Note, &serde_json::to_string(&note).unwrap(), None, "eas").unwrap();
        let long = Event { subject: "Zwei Jahre".into(), start: 2_000_000_000, end: 2_000_000_000 + 730 * 86_400, ..Default::default() };
        let long = s.insert_pim(anna.id, calendar, ItemKind::Event, &serde_json::to_string(&long).unwrap(), None, "eas").unwrap();
        all_kinds(&app, &anna).await.unwrap();
        for (item, own) in [(note, "notes"), (long, "calendar")] {
            assert_eq!(s.item(item).unwrap().unwrap().folder_id, s.folder_by_role(anna.id, own).unwrap().unwrap().id);
        }
        assert!(s.notebook_pages(nb).unwrap().is_empty() && s.site_event_series(site, 0, i64::MAX / 2).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn only_what_differs_is_written() {
        let (app, user) = App::test();
        let s = &app.store;
        let nb = s.create_notebook(user.id, "Wiki", 0).unwrap();
        let page = s.add_notebook_page(nb, "", "Eins", "Text", user.id).unwrap();
        s.mirror_notebooks(&user).await.unwrap();
        let folder = s.notebook_mirror_folders(user.id).unwrap()[0].1;
        let first = text(s, folder);
        // Noted by an earlier version, without a mark: compared, not written.
        s.db().execute("UPDATE notebook_mirror_items SET sig = '', doc_rev = 1", params![]).unwrap();
        s.mirror_notebooks(&user).await.unwrap();
        assert_eq!(text(s, folder), first);
        // What doesn't change the page's text is noticed too.
        s.update_notebook_page(page.id, None, Some("Ablage"), Some(true), None).unwrap();
        s.mirror_notebooks(&user).await.unwrap();
        let second = text(s, folder);
        assert!(second[0].1 > first[0].1 && second[0].2.pinned && second[0].2.section == "Ablage");
        let c = s.add_comment(page.doc_id, user.id, None, 0, 4, "Stimmt das?").unwrap();
        s.mirror_notebooks(&user).await.unwrap();
        assert!(text(s, folder)[0].2.body.contains("Stimmt das?"));
        s.set_comment_resolved(c, true).unwrap();
        s.mirror_notebooks(&user).await.unwrap();
        let now = text(s, folder);
        assert_eq!(now[0].2, second[0].2);

        // An app changes a note just when its copy is written: the app's stays.
        let (item, seen) = (now[0].0, now[0].1);
        let theirs = Note { body: "Vom Handy".into(), ..now[0].2.clone() };
        s.update_pim(item, &serde_json::to_string(&theirs).unwrap(), "eas").unwrap();
        let row = Row { item, of: page.id, sig: String::new(), modseq: seen, seen };
        let kind = Kind { items: "notebook_mirror_items", of: "page_id", unused: "doc_rev", item: ItemKind::Note, class: FolderClass::Notes, writer: "notebook" };
        s.put_copy(&kind, (user.id, folder), (page.id, "x"), Some(&row), &Copy { data: "{}".into(), uid: None }).unwrap();
        assert_eq!(text(s, folder)[0].2, theirs);
        s.mirror_notebooks(&user).await.unwrap();
        assert_eq!(s.doc(page.doc_id).unwrap().unwrap().content, "Vom Handy");
    }

    #[test]
    fn one_run_at_a_time() {
        let (app, user) = App::test();
        let run = Run::start(&app, user.id, 0).unwrap();
        assert!(Run::start(&app, user.id, 0).is_none() && Run::start(&app, user.id + 1, 0).is_some());
        drop(run);
        assert!(Run::start(&app, user.id, 15).is_none() && Run::start(&app, user.id, 0).is_some());
    }

    #[tokio::test]
    async fn rounds_are_for_those_whose_apps_ask() {
        let (app, user) = App::test();
        let s = &app.store;
        let nb = s.create_notebook(user.id, "Wiki", 0).unwrap();
        all_kinds(&app, &user).await.unwrap();
        let folder = s.notebook_mirror_folders(user.id).unwrap()[0].1;
        let mut pages = 0;
        for (asks, everyone, shown) in [(false, false, 0), (false, true, 1), (true, false, 2), (false, false, 3)] {
            s.add_notebook_page(nb, "", &format!("Seite {pages}"), "", user.id).unwrap();
            pages += 1;
            if asks {
                // (Its own run comes at most every 15 seconds.)
                soon(&app, &user).await;
            }
            a_round(&app, everyone).await.unwrap();
            assert_eq!(s.items(folder, 0, 100).unwrap().len(), if shown == 0 { 0 } else { pages }, "{pages}");
        }
        assert!(runs(&app).now.is_empty());
    }
}
