//! A drive as one person sees it.
//!
//! What someone sees of a library depends on every folder above an item:
//! folders can have permissions of their own, and new files can wait for an
//! owner's approval. Asked item by item those are several queries for each,
//! and one that fails looks like an item that isn't there: a sync client then
//! deletes its copy. So lists read the drive, its closed folders and the
//! waiting files at once, and when one of the three can't be read there is no
//! list at all.
//!
//! The same way every folder gets a number that differs as soon as anything
//! below it does, for this person ([`Below::print`]). Sync clients compare it to
//! find out where they have to look.
//!
//! What is read first matters: the change number of the drive, then the
//! items, then who may see them. Something that changes in between is then
//! told with the state before it at worst, and is news the next time.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::cloud::{item_from_row, Item, Role, Way, ITEM_COLUMNS, MARK};
use crate::db::{params, Row};
use crate::drive_changes::wait_now;
use crate::http::Taken;
use crate::store::Store;

/// About what an item of a list takes in memory with its name, without it, and
/// together with what is said about it in an answer.
const ITEM_SIZE: i64 = 400;
const SLIM_SIZE: i64 = 200;
const TOLD_SIZE: i64 = 2000;

/// There is no memory for a list right now (see [`crate::http::Taken`]).
#[derive(Debug)]
pub struct NoRoom;

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Too many large requests at once. Please try again shortly.")
    }
}

impl std::error::Error for NoRoom {}

/// Room for `count` items of `each` bytes.
fn room_for(count: i64, each: i64) -> Result<Taken> {
    Taken::of(count.saturating_mul(each)).ok_or_else(|| NoRoom.into())
}

/// Whose view of a drive it is.
#[derive(Clone, Copy)]
pub enum Reader {
    Account(i64),
    /// Someone without an account, on a share link.
    Guest,
}

impl From<i64> for Reader {
    fn from(account: i64) -> Reader {
        Reader::Account(account)
    }
}

/// What one person may do in a whole drive.
pub struct Access {
    /// Their role in the drive; `None` for someone who only has folders of it.
    pub role: Option<Role>,
    /// The folders with permissions of their own, with the person's role
    /// there. For guests also what a label keeps inside the organisation.
    own: HashMap<i64, Option<Role>>,
    /// The files that wait for an owner's approval, or didn't get it. Only
    /// those who may change files see them.
    waiting: HashSet<i64>,
}

impl Access {
    /// The person's role on an item in a folder where it is `above`; `None`
    /// when they don't see the item.
    fn on(&self, above: Role, item: &impl Entry) -> Option<Role> {
        let role = self.own.get(&item.id()).copied().unwrap_or(Some(above))?;
        self.shown(item.id(), role)
    }

    /// The person's role on the last of these items, each of which is in the
    /// one before it, from the top of the drive on; `None` when they don't
    /// see it.
    pub fn along(&self, way: &[i64]) -> Option<Role> {
        let role = way.iter().rev().find_map(|id| self.own.get(id).copied()).unwrap_or(self.role)?;
        self.shown(*way.last()?, role)
    }

    fn shown(&self, item: i64, role: Role) -> Option<Role> {
        (role.can_write() || !self.waiting.contains(&item)).then_some(role)
    }

    /// Whether nothing in the drive is closed or hidden from anyone.
    fn is_plain(&self) -> bool {
        self.own.is_empty() && self.waiting.is_empty()
    }
}

/// An item of a drive, as far as finding what is in what needs it.
trait Entry {
    fn id(&self) -> i64;
    fn parent(&self) -> Option<i64>;
    fn kind(&self) -> &str;
    fn size(&self) -> i64;
    fn mark(&self) -> i64;
}

impl Entry for Item {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent(&self) -> Option<i64> {
        self.parent_id
    }
    fn kind(&self) -> &str {
        &self.kind
    }
    fn size(&self) -> i64 {
        self.size
    }
    fn mark(&self) -> i64 {
        self.mark
    }
}

/// An item without its name.
struct Slim {
    id: i64,
    parent: Option<i64>,
    kind: &'static str,
    size: i64,
    mark: i64,
}

impl Slim {
    fn from_row(r: &Row) -> Result<Slim> {
        let kind: String = r.get(2)?;
        let kind = ["folder", "file"].into_iter().find(|k| *k == kind).unwrap_or("doc");
        Ok(Slim { id: r.get(0)?, parent: r.get(1)?, kind, size: r.get(3)?, mark: r.get(4)? })
    }
}

impl Entry for Slim {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent(&self) -> Option<i64> {
        self.parent
    }
    fn kind(&self) -> &str {
        self.kind
    }
    fn size(&self) -> i64 {
        self.size
    }
    fn mark(&self) -> i64 {
        self.mark
    }
}

/// An item the person sees.
pub struct Seen<T = Item> {
    pub item: T,
    /// The folder it is in, by its place in the list; `None` for what is at
    /// the top.
    pub up: Option<usize>,
    pub role: Role,
}

/// Everything below a folder, added up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Below {
    /// Another number whenever something in it is changed, comes or goes, or is
    /// opened or closed to the person.
    pub print: u64,
    /// The bytes of its files.
    pub size: i64,
}

impl Below {
    fn add(&mut self, more: Below) {
        // The order things are read in doesn't matter for a sum.
        self.print = self.print.wrapping_add(more.print);
        self.size = self.size.saturating_add(more.size);
    }

    /// What one item adds, without what is in it.
    fn of(item: &impl Entry, role: Role) -> Below {
        let mut print = 0;
        for n in [item.id(), item.mark(), i64::from(role.can_write())] {
            print = scatter(print ^ n as u64);
        }
        Below { print, size: if item.kind() == "file" { item.size() } else { 0 } }
    }
}

/// What was worked out about drives, for as long as nothing changes in them.
/// A sync client asks twice a minute for the state of everything it keeps:
/// with a few hundred of them the database would do little else than read the
/// same items again.
#[derive(Default)]
pub struct Kept {
    sums: Mutex<HashMap<Place, Known<Below>>>,
    counts: Mutex<HashMap<i64, Known<i64>>>,
}

/// Whose sum it is, of which drive and folder, and whether they may write.
type Place = (i64, i64, Option<i64>, bool);

/// In place of the account for those who see all there is: the sums are the
/// same for all of them.
const ANYONE: i64 = 0;

struct Known<T> {
    what: T,
    /// The change number of the drive, read before anything else.
    at: u64,
    since: Instant,
}

impl<T: Copy> Known<T> {
    /// It is looked at again after a while even when nothing was announced:
    /// commands run on the server write to the database by themselves.
    fn still(&self, drive: i64) -> Option<T> {
        (self.at == wait_now(drive) && self.since.elapsed() < Duration::from_secs(600)).then_some(self.what)
    }
}

/// Keeps `what`; when there are many already, those from before go.
fn keep<K: Eq + std::hash::Hash, T>(all: &Mutex<HashMap<K, Known<T>>>, key: K, what: T, at: u64) {
    const MOST: usize = 10_000;
    let mut all = open(all);
    if all.len() >= MOST && !all.contains_key(&key) {
        all.retain(|_, k| k.since.elapsed() < Duration::from_secs(60));
        if all.len() >= MOST {
            all.clear();
        }
    }
    all.insert(key, Known { what, at, since: Instant::now() });
}

fn open<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Spreads the bits of a number over all 64 (SplitMix64), so that sums of
/// such numbers don't come out the same by chance.
fn scatter(n: u64) -> u64 {
    let n = n.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let n = (n ^ (n >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let n = (n ^ (n >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    n ^ (n >> 31)
}

/// The items of `list` a person sees below `top` (`None`: the drive itself),
/// where their role is `role`. Folders come before what is in them, the
/// items of a folder in the order of `list`.
fn in_order<T: Entry>(mut list: Vec<T>, top: Option<i64>, role: Role, access: &Access) -> Vec<Seen<T>> {
    list.sort_by_key(|i| i.parent());
    // Where the items of a folder start and end.
    let places: HashMap<Option<i64>, (usize, usize)> = {
        let mut places = HashMap::new();
        let mut start = 0;
        for run in list.chunk_by(|a, b| a.parent() == b.parent()) {
            places.insert(run[0].parent(), (start, start + run.len()));
            start += run.len();
        }
        places
    };
    let mut list: Vec<Option<T>> = list.into_iter().map(Some).collect();
    let mut out: Vec<Seen<T>> = Vec::new();
    let mut open = vec![(top, None, role)];
    while let Some((folder, up, role)) = open.pop() {
        let Some((from, to)) = places.get(&folder).copied() else { continue };
        for slot in &mut list[from..to] {
            let Some(role) = slot.as_ref().and_then(|i| access.on(role, i)) else { continue };
            let Some(item) = slot.take() else { continue };
            if item.kind() == "folder" {
                open.push((Some(item.id()), Some(out.len()), role));
            }
            out.push(Seen { item, up, role });
        }
    }
    out
}

/// What is below each item of the list, and in all of it.
fn sums<T: Entry>(list: &[Seen<T>]) -> (Vec<Below>, Below) {
    let mut each = vec![Below::default(); list.len()];
    let mut all = Below::default();
    for i in (0..list.len()).rev() {
        let mut own = Below::of(&list[i].item, list[i].role);
        own.add(each[i]);
        match list[i].up {
            Some(up) => each[up].add(own),
            None => all.add(own),
        }
    }
    (each, all)
}

/// The items below a folder (`?1`) that aren't in the recycle bin.
const LIVE_BELOW: &str = "WITH RECURSIVE sub(id) AS (SELECT id FROM drive_items WHERE parent_id = ?1 AND trashed = 0 \
     UNION SELECT d.id FROM drive_items d JOIN sub ON d.parent_id = sub.id WHERE d.trashed = 0)";

/// A drive, or a folder of it, as one person sees it.
pub struct View {
    pub list: Vec<Seen>,
    /// What is below each of them.
    below: Vec<Below>,
    _room: Taken,
}

/// What someone sees right in a folder, with their role on each.
pub struct Inside {
    pub items: Vec<(Item, Role)>,
    _room: Taken,
}

/// What someone sees in the recycle bin of a drive, the last one that came in
/// first.
pub struct Bin {
    pub items: Vec<Binned>,
    _room: Taken,
}

pub struct Binned {
    pub item: Item,
    pub role: Role,
    /// Where it was.
    pub way: Way,
    /// When it came in.
    pub since: i64,
}

impl View {
    /// The sum of an item of the list with everything below it, as
    /// [`Store::below`] has it for folders.
    pub fn sum(&self, at: usize) -> Below {
        let mut sum = Below::of(&self.list[at].item, self.list[at].role);
        sum.add(self.below[at]);
        sum
    }

    /// The names from the top down to an item of the list, with `/` between.
    pub fn path(&self, at: usize) -> String {
        let mut names = vec![self.list[at].item.name.as_str()];
        let mut up = self.list[at].up;
        while let Some(i) = up {
            names.push(&self.list[i].item.name);
            up = self.list[i].up;
        }
        names.reverse();
        names.join("/")
    }
}

impl Store {
    /// What someone may do in a drive. Read after the items it is for: a
    /// folder closed in between is closed then, with what was in it.
    pub fn access(&self, reader: impl Into<Reader>, drive_id: i64) -> Result<Access> {
        // There is no account 0: guests are on no list of a folder.
        let (user_id, guest) = match reader.into() {
            Reader::Account(id) => (id, false),
            Reader::Guest => (0, true),
        };
        let role = if guest { None } else { self.role_in_drive(user_id, drive_id)? };
        let mut access = Access { role, own: HashMap::new(), waiting: HashSet::new() };
        if role.is_some_and(|r| r.can_admin()) {
            return Ok(access);
        }
        let approval = self.requires_approval(drive_id)?;
        let db = self.db_read();
        access.own = db
            .query_all(
                "SELECT r.item_id, a.role FROM drive_restricted r JOIN drive_items i ON i.id = r.item_id \
                 LEFT JOIN drive_item_acl a ON a.item_id = r.item_id AND a.user_id = ?2 WHERE i.drive_id = ?1",
                params![drive_id, user_id],
                |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.map(|r| Role::parse(&r)))),
            )?
            .into_iter()
            .collect();
        if guest {
            let inside: Vec<i64> = db.query_all(
                "SELECT l.item_id FROM item_labels l JOIN sensitivity_labels s ON s.id = l.label_id JOIN drive_items i ON i.id = l.item_id WHERE i.drive_id = ?1 AND s.internal_only <> 0",
                [drive_id],
                |r| r.get(0),
            )?;
            access.own.extend(inside.into_iter().map(|id| (id, None)));
        }
        if approval {
            access.waiting = db
                .query_all(
                    "SELECT a.item_id FROM drive_approvals a JOIN drive_items i ON i.id = a.item_id WHERE i.drive_id = ?1 AND i.kind = 'file' AND a.status <> 'approved'",
                    [drive_id],
                    |r| r.get(0),
                )?
                .into_iter()
                .collect();
        }
        Ok(access)
    }

    /// How many items there are in a drive, without the recycle bin.
    pub fn drive_count(&self, drive_id: i64) -> Result<i64> {
        if let Some(n) = open(&self.sums.counts).get(&drive_id).and_then(|k| k.still(drive_id)) {
            return Ok(n);
        }
        let at = wait_now(drive_id);
        let n = self.db_read().query_row("SELECT COUNT(*) FROM drive_items WHERE drive_id = ?1 AND trashed = 0", [drive_id], |r| r.get(0))?;
        keep(&self.sums.counts, drive_id, n, at);
        Ok(n)
    }

    /// Everything below `folder` (`None`: the whole drive) that someone sees
    /// whose role there is `role`.
    pub fn view(&self, reader: impl Into<Reader>, drive_id: i64, folder: Option<i64>, role: Role) -> Result<View> {
        let order = "ORDER BY CASE kind WHEN 'folder' THEN 0 ELSE 1 END, LOWER(name), id";
        let room = room_for(self.drive_count(drive_id)?, ITEM_SIZE)?;
        let items = match folder {
            None => self.drive_items_all(drive_id)?,
            Some(f) => self.db_read().query_all(&format!("{LIVE_BELOW} SELECT {ITEM_COLUMNS} FROM drive_items WHERE id IN (SELECT id FROM sub) {order}"), [f], item_from_row)?,
        };
        let list = in_order(items, folder, role, &self.access(reader, drive_id)?);
        let below = sums(&list).0;
        Ok(View { list, below, _room: room })
    }

    /// The sums of a folder (`None`: the whole drive) with everything below it
    /// for someone whose role there is `role`, and those of the folders right in
    /// it. To be read before the items of the folder.
    pub fn below(&self, user_id: i64, drive_id: i64, folder: Option<i64>, role: Role) -> Result<(Below, HashMap<i64, Below>)> {
        let at = wait_now(drive_id);
        let columns = format!("id, parent_id, kind, size, {MARK}");
        // With its own mark, so that a folder has the same sum here and in the
        // list of the folder above.
        let own = match folder {
            None => Below::default(),
            Some(f) => self.drive_item(f)?.map(|f| Below::of(&f, role)).unwrap_or_default(),
        };
        let _room = room_for(self.drive_count(drive_id)?, SLIM_SIZE)?;
        let items = match folder {
            None => self.db_read().query_all(&format!("SELECT {columns} FROM drive_items WHERE drive_id = ?1 AND trashed = 0"), [drive_id], Slim::from_row)?,
            Some(f) => self.db_read().query_all(&format!("{LIVE_BELOW} SELECT {columns} FROM drive_items WHERE id IN (SELECT id FROM sub)"), [f], Slim::from_row)?,
        };
        let access = self.access(user_id, drive_id)?;
        let list = in_order(items, folder, role, &access);
        let (each, mut all) = sums(&list);
        all.add(own);
        let mut folders = HashMap::new();
        for (i, s) in list.iter().enumerate().filter(|(_, s)| s.up.is_none() && s.item.kind == "folder") {
            let mut own = Below::of(&s.item, s.role);
            own.add(each[i]);
            folders.insert(s.item.id, own);
        }
        for whose in [Some(user_id), access.is_plain().then_some(ANYONE)].into_iter().flatten() {
            keep(&self.sums.sums, (whose, drive_id, folder, role.can_write()), all, at);
        }
        Ok((all, folders))
    }

    /// The first of [`Self::below`] alone, which is known already when nothing
    /// changed since someone asked for it.
    pub fn sum(&self, user_id: i64, drive_id: i64, folder: Option<i64>, role: Role) -> Result<Below> {
        let known = |whose| open(&self.sums.sums).get(&(whose, drive_id, folder, role.can_write())).and_then(|k| k.still(drive_id));
        if let Some(sum) = known(user_id) {
            return Ok(sum);
        }
        let at = wait_now(drive_id);
        if self.access(user_id, drive_id)?.is_plain()
            && let Some(sum) = known(ANYONE)
        {
            keep(&self.sums.sums, (user_id, drive_id, folder, role.can_write()), sum, at);
            return Ok(sum);
        }
        Ok(self.below(user_id, drive_id, folder, role)?.0)
    }

    /// What someone sees right in a folder where their role is `role`.
    pub fn seen_in(&self, reader: impl Into<Reader>, drive_id: i64, folder: Option<i64>, role: Role) -> Result<Inside> {
        let sql = "SELECT COUNT(*) FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND parent_id";
        let count = match folder {
            None => self.db_read().query_row(&format!("{sql} IS NULL"), [drive_id], |r| r.get(0))?,
            Some(f) => self.db_read().query_row(&format!("{sql} = ?2"), params![drive_id, f], |r| r.get(0))?,
        };
        let room = room_for(count, TOLD_SIZE)?;
        let items = self.drive_items(drive_id, folder)?;
        let access = self.access(reader, drive_id)?;
        let items = items.into_iter().filter_map(|i| access.on(role, &i).map(|r| (i, r))).collect();
        Ok(Inside { items, _room: room })
    }

    /// What someone sees in the recycle bin of a drive, at most `most` items.
    /// What is in a folder there is there with it.
    pub fn bin(&self, user_id: i64, drive_id: i64, most: i64) -> Result<Bin> {
        let count: i64 = self.db_read().query_row("SELECT COUNT(*) FROM drive_items WHERE drive_id = ?1 AND trashed = 1", [drive_id], |r| r.get(0))?;
        let room = room_for(count.min(most), TOLD_SIZE)?;
        let items = self.db_read().query_all(
            &format!("SELECT {ITEM_COLUMNS}, trashed_at FROM drive_items WHERE drive_id = ?1 AND trashed = 1 ORDER BY COALESCE(trashed_at, updated) DESC, id DESC LIMIT ?2"),
            params![drive_id, most],
            |r| Ok((item_from_row(r)?, r.get::<_, Option<i64>>(10)?)),
        )?;
        let mut ways = self.ways(&items.iter().map(|(it, _)| it.id).collect::<Vec<_>>())?;
        let access = self.access(user_id, drive_id)?;
        let seen = items.into_iter().filter_map(|(item, since)| {
            let way = ways.remove(&item.id)?;
            let role = access.along(&way.ids)?;
            let since = since.unwrap_or(item.updated);
            Some(Binned { item, role, way, since })
        });
        Ok(Bin { items: seen.collect(), _room: room })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    fn access(own: &[(i64, Option<Role>)], waiting: &[i64]) -> Access {
        Access { role: Some(Role::Viewer), own: own.iter().copied().collect(), waiting: waiting.iter().copied().collect() }
    }

    fn slim(id: i64, parent: Option<i64>, kind: &'static str) -> Slim {
        Slim { id, parent, kind, size: 10, mark: 1 }
    }

    #[test]
    fn closed_folders_and_waiting_files_are_left_out_with_all_that_is_in_them() {
        let drive = || {
            vec![
                slim(7, Some(6), "file"),
                slim(1, None, "folder"),
                slim(2, Some(1), "file"),
                slim(3, Some(1), "folder"),
                slim(4, Some(3), "file"),
                slim(5, None, "file"),
                slim(6, Some(3), "folder"),
                // In a folder that isn't there (it is in the recycle bin).
                slim(8, Some(99), "file"),
            ]
        };
        let ids = |a: &Access| {
            let list = in_order(drive(), None, Role::Viewer, a);
            for (i, s) in list.iter().enumerate() {
                assert!(s.up.is_none_or(|up| up < i && Some(list[up].item.id) == s.item.parent));
            }
            let mut ids: Vec<i64> = list.iter().map(|s| s.item.id).collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(&access(&[], &[])), [1, 2, 3, 4, 5, 6, 7]);
        // Closed, with everything below.
        assert_eq!(ids(&access(&[(3, None)], &[])), [1, 2, 5]);
        // Waiting files show to those who may change them.
        assert_eq!(ids(&access(&[], &[4, 5])), [1, 2, 3, 6, 7]);
        assert_eq!(ids(&access(&[(3, Some(Role::Editor))], &[4, 5])), [1, 2, 3, 4, 6, 7]);
        // From a folder on.
        let list = in_order(drive(), Some(3), Role::Viewer, &access(&[], &[]));
        assert_eq!(list.iter().map(|s| (s.item.id, s.up)).collect::<Vec<_>>(), [(4, None), (6, None), (7, Some(1))]);
    }

    #[test]
    fn a_ring_of_folders_has_an_end() {
        let list = in_order(vec![slim(1, Some(2), "folder"), slim(2, Some(1), "folder"), slim(3, Some(3), "folder"), slim(4, None, "file")], None, Role::Owner, &access(&[], &[]));
        assert_eq!(list.iter().map(|s| s.item.id).collect::<Vec<_>>(), [4]);
        let list = in_order(vec![slim(1, Some(2), "folder"), slim(2, Some(1), "folder")], Some(1), Role::Owner, &access(&[], &[]));
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn a_folder_s_number_tells_every_change_the_person_can_see() {
        let (app, owner) = App::test();
        let s = &app.store;
        let ann = s.create_user("ann@example.com", "Ann", "pw", "user").unwrap();
        let lib = s.create_library(owner.id, "Team").unwrap();
        s.set_drive_member(lib, ann.id, Role::Viewer).unwrap();
        let a = s.create_drive_folder(lib, None, "A", owner.id).unwrap();
        let b = s.create_drive_folder(lib, Some(a), "B", owner.id).unwrap();
        let file = s.create_drive_file(lib, Some(b), "x.txt", 5, "text/plain", owner.id).unwrap();
        let other = s.create_drive_folder(lib, None, "Other", owner.id).unwrap();
        let look = |who: i64, role: Role| {
            let (all, folders) = s.below(who, lib, None, role).unwrap();
            (all, folders.get(&a).copied(), folders.get(&other).copied())
        };
        let mine = || look(owner.id, Role::Owner);
        let hers = || look(ann.id, Role::Viewer);
        assert_eq!(mine(), mine());
        assert_eq!(mine().0.size, 5);
        // Runs a change and tells whether the number of the folder A, of the
        // whole drive and of the other folder is another one for both.
        let mut before = (mine(), hers());
        let mut changed = |what: &dyn Fn()| {
            what();
            let after = (mine(), hers());
            let told = |x: &(Below, Option<Below>, Option<Below>), y: &(Below, Option<Below>, Option<Below>)| (x.1 != y.1, x.0 != y.0, x.2 != y.2);
            let out = (told(&before.0, &after.0), told(&before.1, &after.1));
            before = after;
            out
        };
        let (yes, no) = ((true, true, false), (false, false, false));
        let store = |size: i64, by: i64, time: Option<i64>| {
            s.set_contents(file, &crate::cloud::Contents { size, content_type: "text/plain", by: by.into(), time }, || Ok(())).unwrap();
        };
        // New contents, also with the same size and an older date, or twice
        // with the same one.
        assert_eq!(changed(&|| store(5, owner.id, Some(1_000_000))), (yes, yes));
        assert_eq!(changed(&|| store(5, owner.id, Some(1_000_000))), (yes, yes));
        // A date in the future doesn't hide what comes after it.
        assert_eq!(changed(&|| s.set_item_mtime(file, 9_000_000_000).unwrap()), (yes, yes));
        assert_eq!(changed(&|| s.rename_drive_item(file, "y.txt", owner.id).unwrap()), (yes, yes));
        assert_eq!(changed(&|| s.trash_item(file, owner.id).unwrap()), (yes, yes));
        assert_eq!(changed(&|| s.restore_item(file).unwrap()), (yes, yes));
        // One goes while another comes.
        let swap = s.create_drive_file(lib, Some(b), "z.txt", 5, "text/plain", owner.id).unwrap();
        s.trash_item(swap, owner.id).unwrap();
        changed(&|| {});
        assert_eq!(changed(&|| (s.trash_item(file, owner.id).unwrap(), s.restore_item(swap).unwrap()).0), (yes, yes));
        assert_eq!(changed(&|| (s.trash_item(swap, owner.id).unwrap(), s.restore_item(file).unwrap()).0), (yes, yes));
        // A folder closed to Ann is gone for her, nothing changed for the owner.
        assert_eq!(changed(&|| s.set_restricted(b, true).unwrap()), (no, no));
        assert_eq!(changed(&|| s.remove_item_acl(b, ann.id).unwrap()), (no, yes));
        assert_eq!(hers().0.size, 0);
        // What happens in it doesn't show.
        assert_eq!(changed(&|| store(7, owner.id, None)), (yes, no));
        assert_eq!(changed(&|| s.set_item_acl(b, ann.id, Role::Editor).unwrap()), (no, yes));
        assert_eq!(changed(&|| s.set_item_acl(b, ann.id, Role::Viewer).unwrap()), (no, yes));
        assert_eq!(changed(&|| s.set_restricted(b, false).unwrap()), (no, no));
        // A file that waits for approval, and gets it.
        s.set_requires_approval(lib, true).unwrap();
        s.set_drive_member(lib, ann.id, Role::Editor).unwrap();
        store(7, ann.id, None);
        s.set_drive_member(lib, ann.id, Role::Viewer).unwrap();
        changed(&|| {});
        assert!(!s.view(ann.id, lib, None, Role::Viewer).unwrap().list.iter().any(|x| x.item.id == file));
        assert_eq!(changed(&|| s.review_file(file, owner.id, true, "").unwrap()), (no, yes));
        let view = s.view(ann.id, lib, None, Role::Viewer).unwrap();
        let at = view.list.iter().position(|x| x.item.id == file).unwrap();
        assert_eq!(view.path(at), "A/B/y.txt");
        // The sums of a list with names are the same ones.
        let i = view.list.iter().position(|x| x.item.id == b).unwrap();
        assert_eq!(view.sum(i), s.below(ann.id, lib, Some(b), Role::Viewer).unwrap().0);
        assert_eq!(s.below(ann.id, lib, Some(a), Role::Viewer).unwrap().1.get(&b), Some(&view.sum(i)));
        assert_eq!(view.sum(i).size, 7);
        // Moved to the other folder: both are other ones.
        assert_eq!(changed(&|| s.move_drive_item(file, Some(other), owner.id).unwrap()), ((true, true, true), (true, true, true)));
        assert_eq!(s.below(ann.id, lib, Some(b), Role::Viewer).unwrap().0.size, 0);
        assert_eq!(s.below(ann.id, lib, Some(other), Role::Viewer).unwrap().0.size, 7);
    }

    #[test]
    fn marks_are_never_the_same_twice() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let f = s.create_drive_file(d, None, "a", 1, "x", user.id).unwrap();
        let mut seen = HashSet::new();
        for _ in 0..200 {
            s.set_item_mtime(f, 1_000_000).unwrap();
            assert!(seen.insert(s.drive_item(f).unwrap().unwrap().mark));
        }
        // From before there were marks: the time of the last change.
        s.db().execute("UPDATE drive_items SET stamp = 0, updated = 1234 WHERE id = ?1", [f]).unwrap();
        assert_eq!(s.drive_item(f).unwrap().unwrap().mark, 1234);
    }
}
