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

use std::cmp::Ordering;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::{dav_dirs, dav_path_of, entry_state, item_type, join, locate, multistatus, pct_decode, response_xml, Loc, Props, Target, DAV_FILES, LIBRARIES_DIR, MULTISTATUS_OPEN};
use crate::app::Shared;
use crate::cloud::Item;
use crate::store::User;
use crate::xml::Node;

/// Most items a search looks through.
const MAX_SCAN: usize = 200_000;

/// A found item with what its `<d:response>` needs.
struct Hit {
    item: Item,
    rel: String,
    drive: i64,
    tag: String,
    perms: &'static str,
}

/// Everything below `start` (or the drive root) in a drive, depth first,
/// that the account can see. `deep` false: only the direct children.
fn walk(app: &Shared, user: &User, t: &Target, start: Option<i64>, base_rel: &str, deep: bool, out: &mut Vec<Hit>) {
    let mut stack: Vec<(Option<i64>, String, Target)> = vec![(start, base_rel.to_string(), Target { drive: t.drive, rel: t.rel.clone(), writable: t.writable, base: t.base.clone(), root: t.root.clone() })];
    while let Some((parent, rel, tgt)) = stack.pop() {
        let Ok(items) = app.store.drive_items(tgt.drive, parent) else { continue };
        for it in items {
            if out.len() >= MAX_SCAN {
                return;
            }
            if tgt.is_home() && (it.name == LIBRARIES_DIR || it.name == super::OLD_LIBRARIES_DIR) {
                continue;
            }
            let Some((tag, perms)) = entry_state(app, user, &tgt, &it) else { continue };
            let child_rel = join(&rel, &it.name);
            if it.kind == "folder" && deep {
                let writable = perms.contains('C');
                let sub = Target { drive: tgt.drive, rel: join(&tgt.rel, &it.name), writable, base: tgt.base.clone(), root: tgt.root.clone() };
                stack.push((Some(it.id), child_rel.clone(), sub));
            }
            out.push(Hit { drive: tgt.drive, rel: child_rel, item: it, tag, perms });
        }
    }
}

/// The items in a scope (a DAV-relative folder): the folder's contents, and
/// for the home also the libraries.
fn scope_items(app: &Shared, user: &User, personal: i64, scope: &str, deep: bool) -> Vec<Hit> {
    let mut out = Vec::new();
    let Some(loc) = locate(app, user, personal, scope) else { return out };
    let libs = match loc {
        Loc::Libraries => true,
        Loc::Drive(t) => {
            let start = if t.rel.is_empty() {
                None
            } else {
                // A folder shared on its own starts at that folder.
                match app.store.resolve_path(t.drive, &t.rel).ok().flatten() {
                    Some(it) if it.kind == "folder" => Some(it.id),
                    _ => return out,
                }
            };
            walk(app, user, &t, start, scope, deep, &mut out);
            t.is_home() && deep
        }
    };
    if libs {
        for d in dav_dirs(app, user) {
            let rel = format!("{LIBRARIES_DIR}/{}", d.name);
            if let Some(Loc::Drive(t)) = locate(app, user, personal, &rel) {
                let start = d.item;
                walk(app, user, &t, start, &rel, true, &mut out);
            }
        }
    }
    out
}

// ---------------------------------------------------------------- SEARCH

/// The value of a property of an item, for comparing.
enum Val {
    Num(i64),
    Text(String),
}

fn prop_name(n: &Node) -> Option<&str> {
    n.child("prop").and_then(|p| p.children.first()).map(|c| c.name.as_str())
}

fn value(h: &Hit, favorite: bool, owner: &str, prop: &str) -> Option<Val> {
    let it = &h.item;
    Some(match prop {
        "displayname" | "name" => Val::Text(it.name.clone()),
        "getcontenttype" | "mimetype" => Val::Text(if it.kind == "folder" { "httpd/unix-directory".into() } else { item_type(it) }),
        "getlastmodified" | "upload_time" | "creation_time" | "lastmodified" => Val::Num(it.updated),
        "getcontentlength" | "size" => Val::Num(it.size),
        "favorite" => Val::Num(i64::from(favorite)),
        "fileid" | "id" => Val::Num(it.id),
        "owner-id" => Val::Text(owner.to_string()),
        _ => return None,
    })
}

/// A literal as the type of what it is compared with: times as Unix seconds
/// or a date, numbers as numbers.
fn literal(v: &Val, text: &str) -> Val {
    match v {
        Val::Num(_) => Val::Num(super::parse_time(text).or_else(|| chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp())).unwrap_or(0)),
        Val::Text(_) => Val::Text(text.to_string()),
    }
}

/// SQL `LIKE`: `%` any run, `_` one character, case ignored.
/// Stepped through the text once with the places in the pattern reached
/// so far: the pattern is the client's, and one with thousands of `%`
/// must take neither a call inside a call for each of them nor time that
/// doubles with each.
fn like(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    if p.len() > 1024 {
        return false;
    }
    let spread = |at: &mut [bool]| {
        for i in 0..p.len() {
            if at[i] && p[i] == '%' {
                at[i + 1] = true;
            }
        }
    };
    let mut at = vec![false; p.len() + 1];
    at[0] = true;
    spread(&mut at);
    for c in t {
        let mut next = vec![false; p.len() + 1];
        for i in 0..p.len() {
            if !at[i] {
                continue;
            }
            match p[i] {
                '%' => next[i] = true,
                x if x == '_' || x == c => next[i + 1] = true,
                _ => {}
            }
        }
        spread(&mut next);
        at = next;
    }
    at[p.len()]
}

fn matches(n: &Node, h: &Hit, favorite: bool, owner: &str) -> bool {
    match n.name.as_str() {
        "and" => n.children.iter().all(|c| matches(c, h, favorite, owner)),
        "or" => n.children.iter().any(|c| matches(c, h, favorite, owner)),
        "not" => !n.children.first().is_some_and(|c| matches(c, h, favorite, owner)),
        "is-collection" => h.item.kind == "folder",
        "is-defined" => prop_name(n).is_some_and(|p| value(h, favorite, owner, p).is_some()),
        op @ ("eq" | "lt" | "lte" | "gt" | "gte" | "like") => {
            let Some(prop) = prop_name(n) else { return false };
            // Properties this server doesn't have don't narrow the search.
            let Some(v) = value(h, favorite, owner, prop) else { return true };
            let lit = literal(&v, n.text_of("literal").unwrap_or(""));
            let ord = match (&v, &lit) {
                (Val::Num(a), Val::Num(b)) => a.cmp(b),
                (Val::Text(a), Val::Text(b)) => {
                    if op == "like" {
                        return like(a, b);
                    }
                    a.to_lowercase().cmp(&b.to_lowercase())
                }
                _ => return false,
            };
            match op {
                "eq" | "like" => ord == Ordering::Equal,
                "lt" => ord == Ordering::Less,
                "lte" => ord != Ordering::Greater,
                "gt" => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            }
        }
        _ => true,
    }
}

/// The DAV-relative folder a search scope (`/files/<user>/<path>`, possibly
/// as a full URL) stands for.
fn scope_rel(href: &str) -> Option<String> {
    let path = &href[href.find("/files/")? + "/files/".len()..];
    // Drop the account segment.
    let rest = path.split_once('/').map(|(_, r)| r).unwrap_or("");
    Some(rest.split('/').filter(|s| !s.is_empty()).map(pct_decode).collect::<Vec<_>>().join("/"))
}

pub(super) fn search(app: &Shared, user: &User, personal: i64, body: &[u8]) -> Response {
    let bad = || (StatusCode::BAD_REQUEST, "").into_response();
    let Ok(doc) = Node::parse(&String::from_utf8_lossy(body)) else { return bad() };
    let Some(bs) = doc.find("basicsearch") else { return bad() };
    let scope = bs.find("scope");
    let Some(rel) = scope.and_then(|s| s.text_of("href")).and_then(scope_rel) else { return bad() };
    let deep = scope.and_then(|s| s.text_of("depth")).is_none_or(|d| d.eq_ignore_ascii_case("infinity"));
    let mut hits = scope_items(app, user, personal, &rel, deep);
    let favorites: std::collections::HashSet<i64> = app.store.favorite_ids(user.id).unwrap_or_default().into_iter().collect();
    if let Some(cond) = bs.child("where").and_then(|w| w.children.first()) {
        hits.retain(|h| matches(cond, h, favorites.contains(&h.item.id), &user.email));
    }
    // Order: each `order` in turn; without one, newest first.
    let orders: Vec<(String, bool)> = bs
        .child("orderby")
        .map(|o| o.children_named("order").filter_map(|o| prop_name(o).map(|p| (p.to_string(), o.child("descending").is_some()))).collect())
        .unwrap_or_default();
    let orders = if orders.is_empty() { vec![("getlastmodified".to_string(), true)] } else { orders };
    hits.sort_by(|a, b| {
        for (prop, desc) in &orders {
            let fa = favorites.contains(&a.item.id);
            let fb = favorites.contains(&b.item.id);
            let ord = match (value(a, fa, &user.email, prop), value(b, fb, &user.email, prop)) {
                (Some(Val::Num(x)), Some(Val::Num(y))) => x.cmp(&y),
                (Some(Val::Text(x)), Some(Val::Text(y))) => x.to_lowercase().cmp(&y.to_lowercase()),
                _ => Ordering::Equal,
            };
            let ord = if *desc { ord.reverse() } else { ord };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    let limit = bs.child("limit");
    let first: usize = limit.and_then(|l| l.text_of("firstresult")).and_then(|v| v.parse().ok()).unwrap_or(0);
    let n: usize = limit.and_then(|l| l.text_of("nresults")).and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let props = Props::new(app, user, personal, DAV_FILES);
    let mut out = String::from(MULTISTATUS_OPEN);
    for h in hits.iter().skip(first).take(n) {
        out.push_str(&response_xml(&props, &h.rel, Some(&h.item), Some(h.drive), &h.tag, h.perms));
    }
    out.push_str("</d:multistatus>");
    multistatus(out)
}

// ---------------------------------------------------------------- REPORT

pub(super) fn report(p: &Props, rel: &str, body: &[u8]) -> Response {
    let Ok(doc) = Node::parse(&String::from_utf8_lossy(body)) else { return (StatusCode::BAD_REQUEST, "").into_response() };
    let Some(filter) = doc.find("filter-files") else { return (StatusCode::NOT_IMPLEMENTED, "").into_response() };
    let rules = filter.child("filter-rules");
    let favorites_only = rules.and_then(|r| r.text_of("favorite")).is_some_and(|v| v == "1");
    let tagged = rules.is_some_and(|r| r.child("systemtag").is_some());
    let mut out = String::from(MULTISTATUS_OPEN);
    if favorites_only && !tagged {
        for it in p.app.store.favorites(p.user.id).unwrap_or_default() {
            let Some(path) = dav_path_of(p.app, p.user, &it) else { continue };
            let below = rel.is_empty() || path == rel || path.starts_with(&format!("{rel}/"));
            if !below {
                continue;
            }
            let Some(Loc::Drive(t)) = locate(p.app, p.user, p.personal, &path) else { continue };
            let Some((tag, perms)) = entry_state(p.app, p.user, &t, &it) else { continue };
            out.push_str(&response_xml(p, &path, Some(&it), Some(it.drive_id), &tag, perms));
        }
    }
    out.push_str("</d:multistatus>");
    multistatus(out)
}

#[cfg(test)]
mod tests {
    use super::like;

    #[test]
    fn like_patterns() {
        assert!(like("Report.PDF", "%.pdf") && like("report.pdf", "rep_rt%") && !like("report.pdf", "%.doc"));
        assert!(like("", "") && like("", "%") && !like("", "_") && like("abc", "a%c") && !like("abc", "a_"));
        // Thousands of wildcards neither overflow the stack nor take for ever.
        assert!(!like("report.pdf", &"%".repeat(100_000)));
        let t = std::time::Instant::now();
        assert!(!like(&"a".repeat(2000), &format!("{}b", "%a".repeat(400))));
        assert!(t.elapsed().as_secs() < 5);
    }
}
