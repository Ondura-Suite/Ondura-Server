//! Tests for what is kept of a document's earlier versions.

use std::ops::RangeInclusive;

use serde_json::json;

use super::*;
use crate::app::App;
use crate::store::User;

const DAY: i64 = 86_400;

/// A document and every text it has had.
struct Doc<'a> {
    store: &'a Store,
    id: i64,
    texts: Vec<String>,
}

impl<'a> Doc<'a> {
    fn new(store: &'a Store, user: &User) -> Doc<'a> {
        Doc { store, id: store.create_doc(user.id, "Notes").unwrap(), texts: vec![String::new()] }
    }

    /// The next version, made by `user` at `ts`.
    fn write(&mut self, user: &User, ts: i64, text: &str) {
        let (old, new) = (to_u16(self.texts.last().unwrap()).len() as i64, text);
        let op = match new.strip_prefix(self.texts.last().unwrap().as_str()) {
            Some(more) if old > 0 => json!([old, more]),
            Some(more) => json!([more]),
            None => json!([-old, new]),
        };
        let rev = self.texts.len() as i64;
        // The change that fills the log is the last to be cut out of it.
        self.store.apply_op(self.id, user.id, rev - 1, &op).unwrap();
        self.made_at(rev..=rev, ts);
        self.texts.push(text.to_string());
    }

    fn made_at(&self, revs: RangeInclusive<i64>, ts: i64) {
        for table in ["collab_ops", "collab_snapshots"] {
            let sql = format!("UPDATE {table} SET ts = ?4 WHERE doc_id = ?1 AND revision BETWEEN ?2 AND ?3");
            self.store.db().execute(&sql, params![self.id, *revs.start(), *revs.end(), ts]).unwrap();
        }
    }

    /// (version, who, when, added, removed), the newest first.
    fn list(&self, most: usize) -> Vec<(i64, String, i64, i64, i64)> {
        self.store.doc_history(self.id, most).unwrap().into_iter().map(|e| (e.rev, e.name, e.ts, e.added, e.removed)).collect()
    }

    /// The versions in the list. Each can be read, and is what it was.
    fn versions(&self) -> Vec<i64> {
        let revs: Vec<i64> = self.list(1000).iter().map(|e| e.0).collect();
        assert!(revs.is_sorted_by(|a, b| a > b), "{revs:?}");
        for rev in &revs {
            assert_eq!(self.at(*rev).as_ref(), Some(&self.texts[*rev as usize]), "{rev}");
        }
        revs
    }

    fn at(&self, rev: i64) -> Option<String> {
        self.store.doc_content_at(self.id, rev).ok()
    }

    /// How many texts are kept, and how much room they take.
    fn kept(&self) -> (i64, i64) {
        let sql = "SELECT COUNT(*), CAST(COALESCE(SUM(octet_length(content)), 0) AS BIGINT) FROM collab_snapshots WHERE doc_id = ?1";
        self.store.db().query_row(sql, [self.id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    /// The first change that is still in the log.
    fn first(&self) -> i64 {
        self.store.db().query_row("SELECT MIN(revision) FROM collab_ops WHERE doc_id = ?1", [self.id], |r| r.get(0)).unwrap()
    }

    fn last(&self) -> i64 {
        self.texts.len() as i64 - 1
    }
}

fn bob(store: &Store) -> User {
    store.create_user("bob@example.com", "Bob", "pw", "user").unwrap()
}

#[test]
fn what_belongs_together_is_one_entry() {
    let (app, user) = App::test();
    let bob = bob(&app.store);
    let me = || user.name.clone();
    let mut doc = Doc::new(&app.store, &user);
    doc.write(&user, 1_000_200, "hello");
    doc.write(&user, 1_000_300, "hello world");
    doc.write(&user, 1_000_400, "world");
    doc.write(&bob, 1_000_500, "world!");
    assert_eq!(doc.list(100), [(4, "Bob".into(), 1_000_500, 1, 0), (3, me(), 1_000_400, 16, 11)]);
    doc.made_at(1..=1, 999_000);
    assert_eq!(doc.list(100), [(4, "Bob".into(), 1_000_500, 1, 0), (3, me(), 1_000_400, 11, 11), (1, me(), 999_000, 5, 0)]);
    assert_eq!(doc.versions(), [4, 3, 1]);

    // Any other can be read as well, and one that isn't there yet is the
    // last.
    assert_eq!((doc.at(0).unwrap(), doc.at(2).unwrap(), doc.at(9).unwrap()), ("".into(), "hello world".into(), "world!".into()));

    // Changes from releases up to 1.1.101 don't say how much they added and
    // removed, only how long the text was before.
    app.store.db().execute("UPDATE collab_ops SET added = 0, removed = 0 WHERE doc_id = ?1", [doc.id]).unwrap();
    assert_eq!(doc.list(100), [(4, "Bob".into(), 1_000_500, 0, 0), (3, me(), 1_000_400, 6, 6), (1, me(), 999_000, 5, 0)]);
}

/// The log doesn't grow for ever, and what is left of it still gives every
/// version there is.
#[test]
fn the_log_is_cut_and_still_replays() {
    let (app, user) = App::test();
    let mut doc = Doc::new(&app.store, &user);
    for n in 0..400 {
        let old = doc.texts.last().unwrap().clone();
        let half = old.char_indices().nth(old.chars().count() / 2).map_or(0, |c| c.0);
        let new = if n % 7 == 6 { old[half..].to_string() } else { format!("{old}{n} ü, ") };
        doc.write(&user, 1_000_200, &new);
    }
    let (first, last) = (doc.first(), doc.last());
    assert_eq!(app.store.doc(doc.id).unwrap().map(|d| (d.revision, d.content)), Some((last, doc.texts.last().unwrap().clone())));
    assert!(first > 1 && first < last - 50, "{first} {last}");
    for rev in first - 1..=last {
        assert_eq!(doc.at(rev).as_ref(), Some(&doc.texts[rev as usize]), "{rev}");
    }
    // All of it in a few minutes, so nothing is kept from before.
    assert_eq!(doc.at(first - 2), None);
    assert_eq!((doc.kept().0, doc.versions()), (2, vec![last]));
    app.store.delete_doc(doc.id).unwrap();
    assert_eq!(doc.kept(), (0, 0));
}

/// Whoever may write can fill the log, but what was there before stays.
#[test]
fn much_that_is_new_does_not_push_out_what_is_old() {
    let (app, user) = App::test();
    let bob = bob(&app.store);
    let mut doc = Doc::new(&app.store, &user);
    for n in 1..=20 {
        doc.write(&user, n * DAY, &format!("Day {n}: {}", "work ".repeat(n as usize)));
    }
    let good = doc.versions();
    assert_eq!(good, (1..=20).rev().collect::<Vec<_>>());

    // Many small changes in an hour, then large ones over a day.
    let start = 21 * DAY;
    for n in 0..600 {
        doc.write(&bob, start + n * 6, &format!("{n}"));
    }
    assert!(doc.first() > 400, "{}", doc.first());
    for n in 0..140 {
        doc.write(&bob, start + 2 * 3600 + n * 600, &n.to_string().repeat(900));
    }
    let list = doc.versions();
    assert!(list.ends_with(&good), "{list:?}");
    // Of the others there are some from all of the time.
    let others = &list[..list.len() - good.len()];
    assert!(others.len() > 10 && others.iter().any(|r| *r < 700), "{others:?}");
    let (texts, room) = doc.kept();
    // The two that the log starts from may come on top.
    assert!(texts <= MOST_TEXTS as i64 + 1 && room <= TEXTS_ROOM + 2 * 2700, "{texts} {room}");

    // Nor from the list, however short it is.
    let short = doc.list(10);
    assert_eq!(short.len(), 10);
    assert_eq!(short[..5].iter().map(|e| e.0).collect::<Vec<_>>(), list[..5]);
    assert_eq!(short.last().unwrap().0, 1);
}

/// A document from release 1.1.101 or before.
#[test]
fn a_log_that_was_cut_before_goes_on() {
    let (app, user) = App::test();
    let mut doc = Doc::new(&app.store, &user);
    for n in 0..200 {
        doc.write(&user, 1_000_200 + n * 60, &format!("{n}"));
    }
    let first = doc.first();
    assert!(first > 1);
    let db = || app.store.db();
    db().execute("UPDATE collab_ops SET added = 0, removed = 0 WHERE doc_id = ?1", [doc.id]).unwrap();
    db().execute("UPDATE collab_snapshots SET ts = 0, user_id = 0, added = 0, removed = 0 WHERE doc_id = ?1", [doc.id]).unwrap();
    db().execute("DELETE FROM collab_snapshots WHERE doc_id = ?1 AND revision < ?2", params![doc.id, first - 1]).unwrap();
    // Only the log says when something was.
    let list = doc.versions();
    assert!(list.iter().all(|r| *r >= first), "{first} {list:?}");
    for n in 200..500 {
        doc.write(&user, 1_000_200 + n * 60, &format!("{n}"));
    }
    assert!(doc.first() > 300);
    let now = doc.versions();
    assert!(now.ends_with(&list[1..]), "{list:?} {now:?}");
    assert!(doc.list(1000).iter().all(|e| e.1 == user.name && e.2 > 1_000_000), "{:?}", doc.list(1000));
}

/// An open file has versions of its own, and its document doesn't begin
/// empty.
#[test]
fn an_open_file_keeps_none() {
    let (app, user) = App::test();
    let library = app.store.create_library(user.id, "Team").unwrap();
    let file = app.store.create_drive_file(library, None, "a.md", 5, "text/markdown", user.id).unwrap();
    let id = app.store.start_office_session(file, user.id, "a.md", "Hello", "1-0").unwrap();
    let mut doc = Doc { store: &app.store, id, texts: vec!["Hello".into()] };
    for n in 1..=300 {
        doc.write(&user, n * DAY, &format!("Hello {n}"));
    }
    let (first, last) = (doc.first(), doc.last());
    assert!(first > 100, "{first}");
    assert_eq!((doc.at(first - 2), doc.at(first - 1), doc.at(last)), (None, Some(doc.texts[first as usize - 1].clone()), Some("Hello 300".into())));
    assert_eq!(doc.kept().0, 2);
}

/// Also a log that can't be gone through doesn't grow for ever.
#[test]
fn a_broken_log_is_cut_as_well() {
    let (app, user) = App::test();
    let mut doc = Doc::new(&app.store, &user);
    for n in 1..=60 {
        doc.write(&user, n * DAY, &format!("{n}"));
    }
    app.store.db().execute("UPDATE collab_ops SET op = '[7]' WHERE doc_id = ?1 AND revision = 30", [doc.id]).unwrap();
    for n in 61..=300 {
        doc.write(&user, n * DAY, &format!("{n}"));
    }
    assert!(doc.first() > 100, "{}", doc.first());
    // What was before the break is there, and what came after the cut.
    let list = doc.versions();
    let before = list.iter().filter(|r| **r < 30).count();
    assert!(before > 1 && list.len() > before + 20, "{list:?}");
    assert_eq!(doc.at(30), None);
}

#[test]
fn what_is_close_to_others_goes_first() {
    // (version, time, size)
    let thinned = |list: &[(i64, i64, i64)], most, room| {
        let list: Vec<_> = list.iter().map(|(rev, ts, size)| (Change { rev: *rev, user_id: 1, ts: *ts, added: 0, removed: 0 }, *size)).collect();
        thin(&list, most, room).iter().map(|c| c.rev).collect::<Vec<_>>()
    };
    let far = [(1, 0, 10), (2, 1000, 10), (3, 2000, 10), (4, 2010, 10), (5, 2020, 10), (6, 5000, 10)];
    assert_eq!(thinned(&far, 6, 60), [1, 2, 3, 4, 5, 6]);
    assert_eq!(thinned(&far, 5, 60), [1, 2, 3, 5, 6]);
    assert_eq!(thinned(&far, 4, 60), [1, 2, 5, 6]);
    assert_eq!(thinned(&far, 6, 45), [1, 2, 5, 6]);
    // The first and the last stay, also when there is no room at all.
    assert_eq!(thinned(&far, 0, 0), [1, 6]);
    assert_eq!((thinned(&far[..1], 0, 0), thinned(&[], 0, 0)), (vec![1], vec![]));
    // A large one goes before small ones, a new one before an old one.
    let large = [(1, 0, 10), (2, 1000, 10), (3, 2000, 4000), (4, 3000, 10), (5, 4000, 10)];
    assert_eq!(thinned(&large, 5, 4000), [1, 2, 4, 5]);
    assert_eq!(thinned(&large, 3, 5000), [1, 2, 5]);
    // Many are no trouble.
    let many: Vec<_> = (0..200_000).map(|n| (n, n / 7, n % 50)).collect();
    let start = std::time::Instant::now();
    let left = thinned(&many, 200, 1 << 30);
    assert_eq!((left.len(), left[0], left[199]), (200, 0, 199_999));
    assert!(start.elapsed().as_secs() < 10);
}
