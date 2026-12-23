//! Finding files the way the Nextcloud apps ask for them.
//!
//! - `SEARCH /remote.php/dav/` with a `d:basicsearch` body (RFC 5323), as the
//!   apps send it for their search, the photo/media view and recent files:
//!   a scope under `/files/<user>/`, a `where` of `and`, `or`, `not`, `eq`,
//!   `lt`, `lte`, `gt`, `gte`, `like` and `is-collection` over the name,
//!   type, size, modification time, favorite and file id, an `orderby` and
//!   a `limit` (`nresults`, and `firstresult` for paging).
//! - `REPORT` with `oc:filter-files` on a folder: the account's favorites
//!   below it (`oc:favorite` rule). Tag rules find nothing (no tags here).

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::StatusCode;

use super::webdav::{item_type, join, names, parse_time, Answer, Ctx, Halt, Listing, Place, What, LIBRARIES_DIR, OLD_LIBRARIES_DIR};
use crate::cloud::Item;
use crate::drive_view::View;
use crate::xml::Node;

/// Most items a search looks through.
const MAX_SCAN: i64 = 200_000;
/// How long it may take.
const MAX_TIME: Duration = Duration::from_secs(10);
/// Most items it finds.
const MAX_FOUND: usize = 50_000;
/// Most comparisons it consists of.
const MAX_CONDITIONS: usize = 250;
/// How many things the results are put in order by.
const MAX_ORDERS: usize = 5;

/// A folder that is searched.
struct Part {
    /// The path the account reaches it by.
    path: String,
    view: View,
    /// Whether only what is right in it counts.
    flat: bool,
}

/// What is in a scope (a path as the account sees it): the folder's contents,
/// and for the home also the libraries.
fn scope(c: &Ctx, path: &str, deep: bool) -> Answer<Vec<Part>> {
    let store = &c.app.store;
    let mut parts = Vec::new();
    let mut left = MAX_SCAN;
    let all = match c.locate(path)? {
        Place::Nowhere => return Ok(parts),
        Place::Sites => true,
        Place::In(t) => {
            // A folder that isn't there has nothing in it.
            let folder = match t.found() {
                Ok(None) => None,
                Ok(Some(it)) if it.kind == "folder" => Some(it.id),
                _ => return Ok(parts),
            };
            left -= store.drive_count(t.drive)?;
            if left < 0 {
                return Err(too_much());
            }
            let view = store.view(c.user.id, t.drive, folder, t.role)?;
            let home = t.path.is_empty();
            parts.push(Part { path: t.path, view, flat: !deep });
            home && deep
        }
    };
    for d in c.dirs()?.iter().filter(|_| all) {
        // The own files are all looked through, the libraries as far as that
        // goes.
        let count = store.drive_count(d.drive)?;
        if count > left {
            continue;
        }
        left -= count;
        parts.push(Part { path: d.path(), view: store.view(c.user.id, d.drive, d.top, d.role)?, flat: false });
    }
    Ok(parts)
}

fn too_much() -> Halt {
    (StatusCode::INSUFFICIENT_STORAGE, "There is too much to look through for this search.".to_string()).into()
}

// ---------------------------------------------------------------- SEARCH

/// A property items are compared by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prop {
    Name,
    Type,
    Owner,
    Time,
    Size,
    Favorite,
    Id,
}

impl Prop {
    fn named(name: &str) -> Option<Prop> {
        Some(match name {
            "displayname" | "name" => Prop::Name,
            "getcontenttype" | "mimetype" => Prop::Type,
            "owner-id" => Prop::Owner,
            "getlastmodified" | "upload_time" | "creation_time" | "lastmodified" => Prop::Time,
            "getcontentlength" | "size" => Prop::Size,
            "favorite" => Prop::Favorite,
            "fileid" | "id" => Prop::Id,
            _ => return None,
        })
    }

    /// The property that a condition or an order is about.
    fn of(n: &Node) -> Option<Option<Prop>> {
        n.child("prop").and_then(|p| p.children.first()).map(|p| Prop::named(&p.name))
    }
}

/// An item with what it is compared by.
struct Row<'a> {
    it: &'a Item,
    favorite: bool,
    /// The account, in small letters.
    owner: &'a [char],
    name: OnceCell<Vec<char>>,
    kind: OnceCell<Vec<char>>,
}

/// Text to compare without regard to capital letters.
fn small(text: &str) -> Vec<char> {
    text.to_lowercase().chars().collect()
}

impl Row<'_> {
    fn text(&self, p: Prop) -> Option<&[char]> {
        match p {
            Prop::Name => Some(self.name.get_or_init(|| small(&self.it.name))),
            Prop::Type => Some(self.kind.get_or_init(|| small(&if self.it.kind == "folder" { "httpd/unix-directory".into() } else { item_type(self.it) }))),
            Prop::Owner => Some(self.owner),
            _ => None,
        }
    }

    fn number(&self, p: Prop) -> i64 {
        match p {
            Prop::Time => self.it.updated,
            Prop::Size => self.it.size,
            Prop::Favorite => i64::from(self.favorite),
            _ => self.it.id,
        }
    }
}

/// What an item has to be, read once from the question.
enum Cond {
    All(Vec<Cond>),
    Any(Vec<Cond>),
    Not(Box<Cond>),
    Folder,
    Always(bool),
    Like(Prop, Vec<char>),
    Text(Prop, fn(Ordering) -> bool, Vec<char>),
    Number(Prop, fn(Ordering) -> bool, i64),
}

impl Cond {
    /// `left` is how many more there may be.
    fn read(n: &Node, left: &mut usize) -> Option<Cond> {
        *left = left.checked_sub(1)?;
        let mut all = || n.children.iter().map(|c| Cond::read(c, left)).collect::<Option<Vec<_>>>();
        Some(match n.name.as_str() {
            "and" => Cond::All(all()?),
            "or" => Cond::Any(all()?),
            "not" => match n.children.first() {
                Some(c) => Cond::Not(Box::new(Cond::read(c, left)?)),
                None => Cond::Always(true),
            },
            "is-collection" => Cond::Folder,
            "is-defined" => Cond::Always(Prop::of(n).flatten().is_some()),
            op @ ("eq" | "lt" | "lte" | "gt" | "gte" | "like") => {
                let Some(prop) = Prop::of(n) else { return Some(Cond::Always(false)) };
                // Properties this server doesn't have don't narrow the search.
                let Some(prop) = prop else { return Some(Cond::Always(true)) };
                let literal = n.text_of("literal").unwrap_or("");
                let is: fn(Ordering) -> bool = match op {
                    "lt" => Ordering::is_lt,
                    "lte" => Ordering::is_le,
                    "gt" => Ordering::is_gt,
                    "gte" => Ordering::is_ge,
                    _ => Ordering::is_eq,
                };
                match prop {
                    Prop::Name | Prop::Type | Prop::Owner if op == "like" => Cond::Like(prop, small(literal)),
                    Prop::Name | Prop::Type | Prop::Owner => Cond::Text(prop, is, small(literal)),
                    _ => Cond::Number(prop, is, number(literal)),
                }
            }
            _ => Cond::Always(true),
        })
    }

    fn holds(&self, r: &Row) -> bool {
        match self {
            Cond::All(all) => all.iter().all(|c| c.holds(r)),
            Cond::Any(any) => any.iter().any(|c| c.holds(r)),
            Cond::Not(c) => !c.holds(r),
            Cond::Folder => r.it.kind == "folder",
            Cond::Always(yes) => *yes,
            Cond::Like(p, pattern) => r.text(*p).is_some_and(|t| like(t, pattern)),
            Cond::Text(p, is, text) => r.text(*p).is_some_and(|t| is(t.cmp(text.as_slice()))),
            Cond::Number(p, is, n) => is(r.number(*p).cmp(n)),
        }
    }
}

/// Times as Unix seconds or a date, numbers as numbers.
fn number(text: &str) -> i64 {
    let day = || chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp());
    parse_time(text).or_else(day).unwrap_or(0)
}

/// SQL `LIKE`: `%` any run, `_` one character. The pattern is the client's:
/// what doesn't fit after a `%` is tried one place further, and only for the
/// last one there was, so that thousands of them take no longer than their
/// number times the length of the text.
fn like(text: &[char], pattern: &[char]) -> bool {
    let (mut t, mut p) = (0, 0);
    let mut last = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('%') => {
                p += 1;
                last = Some((p, t));
            }
            Some(c) if *c == '_' || *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((after, from)) = last else { return false };
                (p, t) = (after, from + 1);
                last = Some((after, t));
            }
        }
    }
    pattern[p..].iter().all(|c| *c == '%')
}

/// The path that a search scope (`/files/<user>/<path>`, possibly as a full
/// address) stands for.
fn scope_path(href: &str) -> Option<String> {
    let (_, path) = href.split_once("/files/")?;
    // The first one is the name of the account.
    Some(names(path.split_once('/').map(|(_, rest)| rest).unwrap_or("")))
}

/// What a result is put in order by.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    None,
    Number(i64),
    Text(Vec<char>),
}

pub(super) fn search(c: &Ctx, body: &Bytes) -> Answer {
    let started = Instant::now();
    let bad = || Halt::from(StatusCode::BAD_REQUEST);
    let doc = Node::parse(&String::from_utf8_lossy(body)).map_err(|_| bad())?;
    let question = doc.find("basicsearch").ok_or_else(bad)?;
    let from = question.find("scope").ok_or_else(bad)?;
    let path = from.text_of("href").and_then(scope_path).ok_or_else(bad)?;
    let deep = from.text_of("depth").is_none_or(|d| d.eq_ignore_ascii_case("infinity"));
    let cond = match question.child("where").and_then(|w| w.children.first()) {
        Some(n) => Cond::read(n, &mut MAX_CONDITIONS.clone()).ok_or_else(bad)?,
        None => Cond::Always(true),
    };
    // Without an order, newest first.
    let mut orders: Vec<(Option<Prop>, bool)> = question
        .child("orderby")
        .map(|o| o.children_named("order").filter_map(|o| Prop::of(o).map(|p| (p, o.child("descending").is_some()))).take(MAX_ORDERS).collect())
        .unwrap_or_default();
    if orders.is_empty() {
        orders.push((Some(Prop::Time), true));
    }
    let limit = |name: &str| question.child("limit").and_then(|l| l.text_of(name)).and_then(|v| v.parse::<usize>().ok());

    let parts = scope(c, &path, deep)?;
    let favorites: HashSet<i64> = c.app.store.favorite_ids(c.user.id)?.into_iter().collect();
    let owner = small(&c.user.email);
    let mut found: Vec<(Vec<Key>, &Part, usize)> = Vec::new();
    for part in &parts {
        // What can't be reached, with everything in it.
        let mut closed = vec![false; part.view.list.len()];
        for (at, seen) in part.view.list.iter().enumerate() {
            let it = &seen.item;
            closed[at] = match seen.up {
                Some(up) => closed[up],
                None => part.path.is_empty() && (it.name == LIBRARIES_DIR || it.name == OLD_LIBRARIES_DIR),
            };
            if closed[at] || it.kind == "doc" || (part.flat && seen.up.is_some()) {
                continue;
            }
            if started.elapsed() > MAX_TIME {
                return Err(too_much());
            }
            let row = Row { it, favorite: favorites.contains(&it.id), owner: &owner, name: OnceCell::new(), kind: OnceCell::new() };
            if cond.holds(&row) {
                let key = |p: &Option<Prop>| match p {
                    None => Key::None,
                    Some(p) => row.text(*p).map_or_else(|| Key::Number(row.number(*p)), |t| Key::Text(t.to_vec())),
                };
                found.push((orders.iter().map(|(p, _)| key(p)).collect(), part, at));
            }
        }
    }
    found.sort_by(|(a, ..), (b, ..)| {
        let each = orders.iter().zip(a.iter().zip(b)).map(|((_, down), (a, b))| if *down { b.cmp(a) } else { a.cmp(b) });
        each.fold(Ordering::Equal, Ordering::then)
    });
    let mut out = Listing::new(c, None)?;
    for (_, part, at) in found.iter().skip(limit("firstresult").unwrap_or(0)).take(limit("nresults").unwrap_or(MAX_FOUND).min(MAX_FOUND)) {
        let seen = &part.view.list[*at];
        let sum = part.view.sum(*at);
        let what = if seen.item.kind == "folder" { What::Folder(&seen.item, Some(&sum)) } else { What::File(&seen.item) };
        out.add(&join(&part.path, &part.view.path(*at)), &what, seen.role)?;
    }
    Ok(out.send())
}

// ---------------------------------------------------------------- REPORT

pub(super) fn report(c: &Ctx, path: &str, body: &Bytes) -> Answer {
    let doc = Node::parse(&String::from_utf8_lossy(body)).map_err(|_| StatusCode::BAD_REQUEST)?;
    let filter = doc.find("filter-files").ok_or(StatusCode::NOT_IMPLEMENTED)?;
    let rules = filter.child("filter-rules");
    let favorites_only = rules.and_then(|r| r.text_of("favorite")).is_some_and(|v| v == "1");
    let tagged = rules.is_some_and(|r| r.child("systemtag").is_some());
    let mut out = Listing::new(c, None)?;
    if favorites_only && !tagged {
        let store = &c.app.store;
        let favorites = store.favorites(c.user.id)?;
        let ways = store.ways(&favorites.iter().map(|it| it.id).collect::<Vec<_>>())?;
        let mut drives = HashMap::new();
        for it in favorites.iter().filter(|it| it.kind != "doc") {
            let Some(way) = ways.get(&it.id).filter(|w| !w.trashed) else { continue };
            let access = match drives.entry(it.drive_id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(store.access(c.user.id, it.drive_id)?),
            };
            let Some(role) = access.along(&way.ids) else { continue };
            let Some(there) = c.path_to(it.drive_id, way)? else { continue };
            if !path.is_empty() && there != path && !there.strip_prefix(path).is_some_and(|rest| rest.starts_with('/')) {
                continue;
            }
            if it.kind == "folder" {
                out.add(&there, &What::Folder(it, Some(&store.sum(c.user.id, it.drive_id, Some(it.id), role)?)), role)?;
            } else {
                out.add(&there, &What::File(it), role)?;
            }
        }
    }
    Ok(out.send())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        let like = |t: &str, p: &str| super::like(&small(t), &small(p));
        assert!(like("Report.PDF", "%.pdf") && like("report.pdf", "rep_rt%") && !like("report.pdf", "%.doc"));
        assert!(like("", "") && like("", "%") && !like("", "_") && like("abc", "a%c") && !like("abc", "a_"));
        assert!(like("abcbc", "a%bc") && like("aXbXc", "a%x%c") && !like("abc", "abcd") && !like("abc", "ab"));
        // Thousands of wildcards neither overflow the stack nor take for ever.
        assert!(like("report.pdf", &"%".repeat(100_000)));
        let t = std::time::Instant::now();
        assert!(!like(&"a".repeat(2000), &format!("{}b", "%a".repeat(400))));
        assert!(!like(&"a".repeat(255), &format!("{}b", "%a%".repeat(300_000))));
        assert!(t.elapsed().as_secs() < 5);
    }

    #[test]
    fn a_question_has_an_end() {
        let read = |xml: &str| Cond::read(&Node::parse(xml).unwrap().children[0], &mut MAX_CONDITIONS.clone());
        let one = "<eq><prop><displayname/></prop><literal>a</literal></eq>";
        assert!(read(&format!("<or>{}</or>", one.repeat(249))).is_some());
        assert!(read(&format!("<or>{}</or>", one.repeat(250))).is_none());
        assert!(read(&format!("{}{one}{}", "<not>".repeat(150), "</not>".repeat(150))).is_some());
    }

    #[test]
    fn the_scope_is_a_path() {
        assert_eq!(scope_path("/files/a@example.com/Photos/2026%20Alps/").as_deref(), Some("Photos/2026 Alps"));
        assert_eq!(scope_path("https://cloud.example.com/remote.php/dav/files/a@example.com").as_deref(), Some(""));
        assert_eq!(scope_path("/uploads/x"), None);
    }
}
