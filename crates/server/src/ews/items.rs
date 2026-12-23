//! Folder and item operations.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

use super::read::{self, parse_time};
use super::write::{event_xml, folder_xml, item_xml, utc};
use super::{Ctx, EwsError, EwsResult, ItemRef, MESSAGE_FLAGS, Shape, class_element, each, folder_in, item_id_xml, item_ref, load_item, message, property_tag, resolve_folder, wrap};
use crate::calendar;
use crate::ical::MAX_CHANGES;
use crate::mime;
use crate::model::{Event, FolderClass, ItemKind, Person, Response, flags};
use crate::smtp::submit;
use crate::store::{ChangeKind, Folder, Interest, Item, NewMail, SyncPoint, now};
use crate::xml::Node;

const WRITER: &str = "ews";

fn folder_refs(n: Option<&Node>) -> Vec<&Node> {
    n.map(|n| n.children.iter().filter(|c| c.name == "FolderId" || c.name == "DistinguishedFolderId").collect()).unwrap_or_default()
}

fn item_refs(n: Option<&Node>) -> Vec<&Node> {
    n.map(|n| n.children.iter().filter(|c| matches!(c.name.as_str(), "ItemId" | "OccurrenceItemId" | "RecurringMasterItemId")).collect()).unwrap_or_default()
}

fn visible(f: &Folder) -> bool {
    f.class != FolderClass::Root
}

// ------------------------------------------------------------------ folders

pub fn get_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("FolderShape"));
    let out = each(ctx, "GetFolder", folder_refs(op.child("FolderIds")), |r| {
        let f = resolve_folder(ctx, r)?;
        Ok(format!("<m:Folders>{}</m:Folders>", folder_xml(ctx, &f, &shape)?))
    });
    Ok(wrap("GetFolder", &out))
}

pub fn find_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("FolderShape"));
    let deep = op.attr("Traversal").is_some_and(|t| t == "Deep");
    let out = each(ctx, "FindFolder", folder_refs(op.child("ParentFolderIds")), |r| {
        let parent = resolve_folder(ctx, r)?;
        let tree = ctx.tree(parent.user_id)?;
        let list: Vec<&Folder> = tree.below(parent.id, deep).into_iter().filter(|f| visible(f)).collect();
        let inner = list.iter().map(|f| folder_xml(ctx, f, &shape)).collect::<EwsResult<String>>()?;
        Ok(format!(r#"<m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="true"><t:Folders>{inner}</t:Folders></m:RootFolder>"#, list.len()))
    });
    Ok(wrap("FindFolder", &out))
}

/// A folder that can't be made, renamed or moved as asked; `code` where
/// there is no code of its own for the reason.
fn refused(e: anyhow::Error, code: &'static str) -> EwsError {
    use crate::store::FolderRefused::*;
    match e.downcast_ref() {
        Some(Taken(_)) => EwsError::new("ErrorFolderExists", "A folder with the specified name already exists."),
        Some(NoParent) => EwsError::folder_not_found(),
        Some(other) => EwsError::new(code, other.to_string()),
        None if e.to_string().contains("default folders") => EwsError::new(code, e.to_string()),
        None => EwsError::from(e),
    }
}

pub fn create_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let parent = folder_in(ctx, op.child("ParentFolderId")).unwrap_or_else(|| Err(EwsError::folder_not_found()));
    let out = each(ctx, "CreateFolder", op.child("Folders").map(|f| f.children.as_slice()).unwrap_or_default(), |f| {
        let p = parent.as_ref().map_err(EwsError::clone)?;
        let class = match f.name.as_str() {
            "CalendarFolder" => FolderClass::Calendar,
            "ContactsFolder" => FolderClass::Contacts,
            "TasksFolder" => FolderClass::Tasks,
            _ => f.text_of("FolderClass").map(FolderClass::from_ipf).unwrap_or(FolderClass::Mail),
        };
        let name = f.text_of("DisplayName").unwrap_or_default();
        let created = ctx.app.store.create_folder(p.user_id, Some(p.id), name, class, WRITER).map_err(|e| refused(e, "ErrorInvalidOperation"))?;
        Ok(format!("<m:Folders><t:{0}>{1}</t:{0}></m:Folders>", class_element(created.class), super::folder_id(&created)))
    });
    Ok(wrap("CreateFolder", &out))
}

pub fn delete_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let out = each(ctx, "DeleteFolder", folder_refs(op.child("FolderIds")), |r| {
        let f = resolve_folder(ctx, r)?;
        if f.role.is_some() {
            return Err(EwsError::new("ErrorDeleteDistinguishedFolder", "Distinguished folders cannot be deleted."));
        }
        ctx.app.store.delete_folder(f.id, WRITER)?;
        Ok(String::new())
    });
    Ok(wrap("DeleteFolder", &out))
}

pub fn update_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let out = each(ctx, "UpdateFolder", op.child("FolderChanges").map(|c| c.children.as_slice()).unwrap_or_default(), |change| {
        let target = change.children.iter().find(|c| c.name == "FolderId" || c.name == "DistinguishedFolderId").ok_or_else(EwsError::folder_not_found)?;
        let f = resolve_folder(ctx, target)?;
        let name = change.child("Updates").and_then(|u| u.find("DisplayName")).map(|n| n.text.trim().to_string());
        let f = ctx.app.store.update_folder(f.id, name.as_deref(), None).map_err(|e| refused(e, "ErrorInvalidOperation"))?;
        Ok(format!("<m:Folders><t:{0}>{1}</t:{0}></m:Folders>", class_element(f.class), super::folder_id(&f)))
    });
    Ok(wrap("UpdateFolder", &out))
}

pub fn move_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let target = folder_in(ctx, op.child("ToFolderId")).unwrap_or_else(|| Err(EwsError::folder_not_found()));
    let out = each(ctx, "MoveFolder", folder_refs(op.child("FolderIds")), |r| {
        let to = target.as_ref().map_err(EwsError::clone)?;
        let f = resolve_folder(ctx, r)?;
        if f.user_id != to.user_id {
            return Err(EwsError::new("ErrorMoveCopyFailed", "Folders cannot be moved between mailboxes."));
        }
        let f = ctx.app.store.update_folder(f.id, None, Some(to.id)).map_err(|e| refused(e, "ErrorMoveCopyFailed"))?;
        Ok(format!("<m:Folders><t:{0}>{1}</t:{0}></m:Folders>", class_element(f.class), super::folder_id(&f)))
    });
    Ok(wrap("MoveFolder", &out))
}

pub fn empty_folder(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let sub = op.attr("DeleteSubFolders").is_some_and(|v| v == "true");
    let out = each(ctx, "EmptyFolder", folder_refs(op.child("FolderIds")), |r| {
        ctx.app.store.empty_folder(resolve_folder(ctx, r)?.id, sub, WRITER)?;
        Ok(String::new())
    });
    Ok(wrap("EmptyFolder", &out))
}

pub fn sync_folder_hierarchy(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("FolderShape"));
    let owner = match folder_in(ctx, op.child("SyncFolderId")) {
        Some(f) => f?.user_id,
        None => ctx.user.id,
    };
    let since = match op.text_of("SyncState").filter(|s| !s.is_empty()) {
        Some(s) => s.strip_prefix('H').and_then(|m| m.parse().ok()).ok_or_else(broken_state)?,
        None => 0,
    };
    let ch = ctx.app.store.hierarchy_changes(owner, since)?;
    let mut changes = String::new();
    for (tag, list) in [("Create", &ch.added), ("Update", &ch.updated)] {
        for f in list.iter().filter(|f| visible(f)) {
            let _ = write!(changes, "<t:{tag}>{}</t:{tag}>", folder_xml(ctx, f, &shape)?);
        }
    }
    for f in ch.deleted.iter().filter(|f| visible(f)) {
        let _ = write!(changes, r#"<t:Delete><t:FolderId Id="F.{}"/></t:Delete>"#, f.id);
    }
    let inner = format!("<m:SyncState>H{}</m:SyncState><m:IncludesLastFolderInRange>true</m:IncludesLastFolderInRange><m:Changes>{changes}</m:Changes>", ch.modseq);
    Ok(wrap("SyncFolderHierarchy", &message("SyncFolderHierarchy", Ok(inner))))
}

fn broken_state() -> EwsError {
    EwsError::new("ErrorInvalidSyncStateData", "Synchronization state data is corrupt or otherwise invalid.")
}

/// How far a client is according to the state it was given:
/// `S<folder>:<changed>:<added>` (see [`SyncPoint`]), or from an earlier
/// version `S<folder>:<both>`.
fn sync_state(state: &str, folder: i64) -> Option<SyncPoint> {
    let numbers = state.strip_prefix('S')?.split(':').map(|n| n.parse::<i64>().ok().filter(|n| *n >= 0)).collect::<Option<Vec<i64>>>()?;
    match numbers[..] {
        [of, both] if of == folder => Some(SyncPoint::at(both)),
        [of, changed, added] if of == folder => Some(SyncPoint { changed, added }),
        _ => None,
    }
}

pub fn sync_folder_items(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("ItemShape"));
    let res = (|| {
        let folder = folder_in(ctx, op.child("SyncFolderId")).unwrap_or_else(|| Err(EwsError::folder_not_found()))?;
        let max: usize = op.text_of("MaxChangesReturned").and_then(|m| m.parse().ok()).unwrap_or(512).clamp(1, 512);
        let from = match op.text_of("SyncState").filter(|s| !s.is_empty()) {
            Some(s) => sync_state(s, folder.id).ok_or_else(broken_state)?,
            None => SyncPoint::default(),
        };
        // It would never hear of what was deleted since, or of what comes next
        // when the server was set back to a backup: it starts over.
        let store = &ctx.app.store;
        if from != SyncPoint::default() && !(store.forgotten(folder.user_id)?..=store.current_modseq(folder.user_id)?).contains(&from.changed) {
            return Err(broken_state());
        }
        let (out, more, point) = new_items(ctx, &folder, from, max, &shape)?;
        Ok(format!(
            "<m:SyncState>S{}:{}:{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{out}</m:Changes>",
            folder.id, point.changed, point.added, !more
        ))
    })();
    Ok(wrap("SyncFolderItems", &message("SyncFolderItems", res)))
}

/// What happened in a folder that a client at `from` doesn't know, up to
/// about `max` of it and as much as there is room for; whether there is
/// more, and how far the client is then.
fn new_items(ctx: &Ctx, folder: &Folder, from: SyncPoint, max: usize, shape: &Shape) -> EwsResult<(String, bool, SyncPoint)> {
    let store = &ctx.app.store;
    let changes = store.changes(folder, from, Interest::default(), max)?;
    let mut items = store.items_by_number(changes.to_load()).peekable();
    let mut out = String::new();
    let (mut point, mut count) = (from, 0);
    // Before what happened at once, which is told at once.
    let mut before = (from, 0);
    for c in &changes.list {
        if c.then != point {
            if count >= max {
                return Ok((out, true, point));
            }
            before = (point, out.len());
            point = c.then;
        }
        count += 1;
        let tag = match c.kind {
            ChangeKind::Delete => {
                let _ = write!(out, r#"<t:Delete><t:ItemId Id="I.{}"/></t:Delete>"#, c.item_id);
                continue;
            }
            ChangeKind::Add => "Create",
            ChangeKind::Update => "Update",
        };
        let loaded = match items.peek() {
            Some(Ok(i)) if i.id != c.item_id => None,
            _ => items.next().transpose()?,
        };
        // One deleted or moved on meanwhile is told of next time.
        let Some(item) = loaded.filter(|i| i.folder_id == folder.id) else { continue };
        match item_xml(ctx, &item, shape, true) {
            Ok(x) => {
                let _ = write!(out, "<t:{tag}>{x}</t:{tag}>");
            }
            Err(e) if e.is_busy() && before.0 != from => {
                out.truncate(before.1);
                return Ok((out, true, before.0));
            }
            Err(e) => return Err(e),
        }
    }
    Ok((out, changes.more, changes.then))
}

// ------------------------------------------------------------ restrictions

/// What an item has in a field, to search and sort by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Value {
    Time(i64),
    Text(String),
}

fn field_value(ctx: &Ctx, item: &Item, uri: &str) -> EwsResult<Option<Value>> {
    let text = match uri {
        "item:DateTimeReceived" | "item:DateTimeSent" | "item:DateTimeCreated" | "item:LastModifiedTime" => return Ok(Some(Value::Time(item.received))),
        "calendar:Start" => return Ok(item.event().map(|e| Value::Time(e.start))),
        "calendar:End" => return Ok(item.event().map(|e| Value::Time(e.end))),
        "item:Subject" | "contacts:DisplayName" | "contacts:FileAs" => item.subject.clone(),
        "item:ItemClass" => item.message_class.clone(),
        "item:Importance" => item.importance.ews().to_string(),
        "item:HasAttachments" => item.has_attachments.to_string(),
        "item:Categories" => item.categories.join(" "),
        "message:IsRead" => (item.flags & flags::READ != 0).to_string(),
        "message:From" | "message:Sender" => item.sender.as_ref().map(|p| format!("{} {}", p.name, p.email)).unwrap_or_default(),
        "message:InternetMessageId" => item.message_id.clone().unwrap_or_default(),
        "item:Body" | "item:Preview" => item.preview.clone(),
        "item:ParentFolderId" => format!("F.{}", item.folder_id),
        "item:InferenceClassification" => (if ctx.app.store.is_other(item.id)? { "Other" } else { "Focused" }).to_string(),
        _ => return Ok(None),
    };
    Ok(Some(Value::Text(text)))
}

/// A restriction, made ready to be held against every item of a folder.
enum Test {
    All(Vec<Test>),
    Any(Vec<Test>),
    None(Vec<Test>),
    Exists(String),
    Contains { uri: String, text: String, any_case: bool, whole: bool, start: bool },
    Compare { uri: String, text: String, time: Option<i64>, holds: fn(Ordering) -> bool },
    /// A kind there is no answer to: it leaves out nothing.
    Unknown,
}

/// How many conditions a restriction can have, and how long the text of one
/// can be.
const MOST_TESTS: usize = 250;
const LONGEST_TEXT: usize = 1_000;

impl Test {
    fn read(r: &Node, left: &mut usize) -> EwsResult<Test> {
        let too_complex = || EwsError::new("ErrorRestrictionTooComplex", "The restriction is too complex.");
        *left = left.checked_sub(1).ok_or_else(too_complex)?;
        let uri = || r.children.iter().find(|c| c.name == "FieldURI" || c.name == "IndexedFieldURI").and_then(|f| f.attr("FieldURI")).unwrap_or_default().to_string();
        let text = || {
            let text = r.find("Constant").and_then(|c| c.attr("Value")).ok_or_else(|| EwsError::invalid("The restriction compares with nothing."))?;
            if text.len() > LONGEST_TEXT { Err(too_complex()) } else { Ok(text.to_string()) }
        };
        let all = |left: &mut usize| r.children.iter().map(|c| Test::read(c, left)).collect::<EwsResult<Vec<Test>>>();
        Ok(match r.name.as_str() {
            "And" => Test::All(all(left)?),
            "Or" => Test::Any(all(left)?),
            "Not" => Test::None(all(left)?),
            "Exists" => Test::Exists(uri()),
            "Contains" => {
                let any_case = r.attr("ContainmentComparison").is_none_or(|m| m.contains("Ignore") || m == "Loose");
                let mode = r.attr("ContainmentMode").unwrap_or("Substring");
                let text = text()?;
                Test::Contains { uri: uri(), text: if any_case { text.to_lowercase() } else { text }, any_case, whole: mode == "FullString", start: mode == "Prefixed" }
            }
            "IsEqualTo" | "IsNotEqualTo" | "IsGreaterThan" | "IsGreaterThanOrEqualTo" | "IsLessThan" | "IsLessThanOrEqualTo" => {
                let text = text()?;
                Test::Compare {
                    uri: uri(),
                    time: parse_time(&text, chrono_tz::UTC),
                    text: text.to_lowercase(),
                    holds: match r.name.as_str() {
                        "IsEqualTo" => Ordering::is_eq,
                        "IsNotEqualTo" => Ordering::is_ne,
                        "IsGreaterThan" => Ordering::is_gt,
                        "IsGreaterThanOrEqualTo" => Ordering::is_ge,
                        "IsLessThan" => Ordering::is_lt,
                        _ => Ordering::is_le,
                    },
                }
            }
            _ => Test::Unknown,
        })
    }

    fn holds(&self, ctx: &Ctx, item: &Item) -> EwsResult<bool> {
        let any = |list: &[Test], is: bool| -> EwsResult<bool> {
            for t in list {
                if t.holds(ctx, item)? == is {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        Ok(match self {
            Test::All(list) => !any(list, false)?,
            Test::Any(list) => any(list, true)?,
            Test::None(list) => !any(list, true)?,
            Test::Exists(uri) => match field_value(ctx, item, uri)? {
                Some(Value::Text(t)) => !t.is_empty(),
                v => v.is_some(),
            },
            Test::Contains { uri, text, any_case, whole, start } => {
                let has = match field_value(ctx, item, uri)? {
                    Some(Value::Text(t)) if *any_case => t.to_lowercase(),
                    Some(Value::Text(t)) => t,
                    Some(Value::Time(t)) if *any_case => utc(t).to_lowercase(),
                    Some(Value::Time(t)) => utc(t),
                    None => return Ok(false),
                };
                if *whole { has == *text } else if *start { has.starts_with(text) } else { has.contains(text) }
            }
            Test::Compare { uri, text, time, holds } => match (field_value(ctx, item, uri)?, time) {
                (Some(Value::Text(t)), _) => holds(t.to_lowercase().cmp(text)),
                (Some(Value::Time(t)), Some(with)) => holds(t.cmp(with)),
                _ => false,
            },
            Test::Unknown => true,
        })
    }
}

/// What a list is sorted by.
struct Order {
    uri: String,
    descending: bool,
}

impl Order {
    /// As the client wants it. Contacts come by their names otherwise,
    /// everything else (`None`) newest first.
    fn read(op: &Node, folder: &Folder) -> Option<Order> {
        match op.child("SortOrder") {
            Some(o) => {
                let by = o.child("FieldOrder")?;
                let uri = by.children.first().and_then(|f| f.attr("FieldURI")).unwrap_or("item:DateTimeReceived").to_string();
                Some(Order { uri, descending: by.attr("Order").is_none_or(|o| o == "Descending") })
            }
            None => (folder.class == FolderClass::Contacts).then(|| Order { uri: "item:Subject".into(), descending: false }),
        }
    }

    /// The place of an item. Everything of a field is of one kind, so that
    /// there is an order; the start of a long text is enough for it.
    fn key(&self, ctx: &Ctx, item: &Item) -> EwsResult<Option<Value>> {
        Ok(match field_value(ctx, item, &self.uri)? {
            Some(Value::Text(t)) => Some(Value::Text(t.chars().take(200).collect::<String>().to_lowercase())),
            v => v,
        })
    }
}

// -------------------------------------------------------------- FindItem

/// The most items in one answer; for the others the client asks again.
const MAX_PAGE: usize = 5_000;

pub fn find_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("ItemShape"));
    let associated = op.attr("Traversal").is_some_and(|t| t == "Associated");
    let test = op.child("Restriction").and_then(|r| r.children.first()).map(|r| Test::read(r, &mut { MOST_TESTS })).transpose()?;
    let out = each(ctx, "FindItem", folder_refs(op.child("ParentFolderIds")), |r| {
        let folder = resolve_folder(ctx, r)?;
        if associated {
            return Ok(r#"<m:RootFolder TotalItemsInView="0" IncludesLastItemInRange="true"><t:Items/></m:RootFolder>"#.to_string());
        }
        match op.child("CalendarView") {
            Some(view) => calendar_view(ctx, &folder, view, &shape),
            None => find_in(ctx, op, &folder, test.as_ref(), &shape),
        }
    });
    Ok(wrap("FindItem", &out))
}

fn find_in(ctx: &Ctx, op: &Node, folder: &Folder, test: Option<&Test>, shape: &Shape) -> EwsResult<String> {
    let store = &ctx.app.store;
    let mut rows = match op.text_of("QueryString").filter(|q| !q.is_empty()) {
        Some(q) => store.search_numbers(folder.user_id, &[folder.id], None, q, 5000)?,
        None => store.numbers_in(folder.id, 100_000)?,
    };
    ctx.room.spend(100 * rows.len() as i64);
    let order = Order::read(op, folder);
    if test.is_some() || order.is_some() {
        // Of a folder with a hundred thousand messages only the numbers and
        // what they are sorted by are kept.
        let mut found = Vec::new();
        for item in store.outlines(rows.clone()) {
            let item = item?;
            ctx.room.spend(500 + item.data.as_ref().map_or(0, |d| d.len() as i64));
            if test.map_or(Ok(true), |t| t.holds(ctx, &item))? {
                let key = order.as_ref().map(|o| o.key(ctx, &item)).transpose()?.flatten();
                found.push((key, item.id));
            }
        }
        match &order {
            Some(o) if o.descending => found.sort_by(|a, b| b.0.cmp(&a.0)),
            Some(_) => found.sort_by(|a, b| a.0.cmp(&b.0)),
            None => {}
        }
        let sizes: HashMap<i64, i64> = rows.into_iter().collect();
        rows = found.into_iter().map(|(_, id)| (id, sizes.get(&id).copied().unwrap_or(0))).collect();
    }
    let total = rows.len();
    let (offset, max) = match op.child("IndexedPageItemView").or(op.child("FractionalPageItemView")).or(op.child("ContactsView")) {
        Some(v) => {
            let max: usize = v.attr("MaxEntriesReturned").and_then(|m| m.parse().ok()).unwrap_or(total);
            let off: usize = v.attr("Offset").and_then(|m| m.parse().ok()).unwrap_or(0);
            (if v.attr("BasePoint") == Some("End") { total.saturating_sub(off.saturating_add(max)) } else { off.min(total) }, max)
        }
        None => (0, total),
    };
    let page: Vec<(i64, i64)> = rows.into_iter().skip(offset).take(max.min(MAX_PAGE)).collect();
    let mut next = offset + page.len();
    let mut inner = String::new();
    for item in store.items_by_number(page.clone()) {
        let item = item?;
        match item_xml(ctx, &item, shape, true) {
            Ok(x) => inner.push_str(&x),
            // There is no room for the rest of the page.
            Err(e) if e.is_busy() && !inner.is_empty() => {
                next = offset + page.iter().position(|p| p.0 == item.id).unwrap_or(0);
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(format!(
        r#"<m:RootFolder IndexedPagingOffset="{next}" TotalItemsInView="{total}" IncludesLastItemInRange="{}"><t:Items>{inner}</t:Items></m:RootFolder>"#,
        next >= total
    ))
}

fn calendar_view(ctx: &Ctx, folder: &Folder, view: &Node, shape: &Shape) -> EwsResult<String> {
    let from = view.attr("StartDate").and_then(|s| parse_time(s, ctx.tz)).ok_or_else(|| EwsError::invalid("CalendarView needs StartDate"))?;
    let to = view.attr("EndDate").and_then(|s| parse_time(s, ctx.tz)).ok_or_else(|| EwsError::invalid("CalendarView needs EndDate"))?;
    if to.saturating_sub(from) > 2 * 366 * 86_400 {
        return Err(EwsError::new("ErrorCalendarViewRangeTooBig", "The time range of a calendar view may be at most two years."));
    }
    let max: usize = view.attr("MaxEntriesReturned").and_then(|m| m.parse().ok()).unwrap_or(1000);
    let store = &ctx.app.store;
    // First only what happens when: a series comes once for each day, and a
    // calendar can hold thousands of long texts.
    let mut entries: Vec<(i64, i64, Option<i64>)> = Vec::new();
    let mut sizes: HashMap<i64, i64> = HashMap::new();
    for item in store.events_in_range(folder.id, from, to)? {
        let item = item?;
        let size = item.data.as_ref().map_or(0, |d| d.len() as i64);
        ctx.room.spend(500 + size);
        let Some(e) = item.event() else { continue };
        sizes.insert(item.id, size);
        if e.recurrence.is_some() {
            entries.extend(e.occurrences(from, to).into_iter().map(|o| (o.start, item.id, Some(o.original_start))));
        } else if e.start < to && (e.end > from || e.start >= from) {
            entries.push((e.start, item.id, None));
        }
        if entries.len() > calendar::MOST_SHOWN {
            break;
        }
    }
    entries.sort_by_key(|(start, ..)| *start);
    let total = entries.len();
    entries.truncate(max.min(calendar::MOST_SHOWN));
    // Then each item once, in the order in which they come first, and what
    // is written of it goes to its places.
    let mut places: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut load = Vec::new();
    for (at, (_, id, _)) in entries.iter().enumerate() {
        places.entry(*id).or_insert_with(|| {
            load.push((*id, sizes.get(id).copied().unwrap_or(0)));
            Vec::new()
        }).push(at);
    }
    let mut pieces: Vec<Option<String>> = vec![None; entries.len()];
    let mut end = entries.len();
    'items: for item in store.items_by_number(load) {
        let item = item?;
        let Some(e) = item.event() else { continue };
        for at in places.remove(&item.id).unwrap_or_default() {
            let occurrence = match entries[at].2 {
                Some(original) => match e.occurrence(original) {
                    Some(o) => Some(o),
                    None => continue,
                },
                None => None,
            };
            match event_xml(ctx, &item, &e, occurrence.as_ref(), shape, true) {
                Ok(x) => pieces[at] = Some(x),
                // Without room for all of it, the answer ends before the
                // first that is missing.
                Err(e) if e.is_busy() => {
                    end = places.values().flatten().copied().fold(at, usize::min);
                    if end == 0 {
                        return Err(e);
                    }
                    break 'items;
                }
                Err(e) => return Err(e),
            }
        }
    }
    let inner: String = pieces.into_iter().take(end).flatten().collect();
    Ok(format!(r#"<m:RootFolder TotalItemsInView="{total}" IncludesLastItemInRange="{}"><t:Items>{inner}</t:Items></m:RootFolder>"#, total <= max && end == entries.len()))
}

// --------------------------------------------------------------- GetItem

fn render_ref(ctx: &Ctx, r: ItemRef, shape: &Shape) -> EwsResult<String> {
    let item = load_item(ctx, r)?;
    match r {
        ItemRef::Occurrence(_, original) => {
            let e = item.event().ok_or_else(EwsError::not_found)?;
            let o = e.occurrence(original).ok_or_else(|| EwsError::new("ErrorItemNotFound", "The occurrence does not exist."))?;
            event_xml(ctx, &item, &e, Some(&o), shape, false)
        }
        ItemRef::Item(_) => item_xml(ctx, &item, shape, false),
    }
}

pub fn get_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let shape = Shape::parse(op.child("ItemShape"));
    let out = each(ctx, "GetItem", item_refs(op.child("ItemIds")), |r| Ok(format!("<m:Items>{}</m:Items>", render_ref(ctx, item_ref(ctx, r)?, &shape)?)));
    Ok(wrap("GetItem", &out))
}

// ------------------------------------------------------------ CreateItem

fn id_only(kind: &str, id: i64, modseq: i64) -> String {
    format!("<t:{kind}>{}</t:{kind}>", item_id_xml(id, modseq))
}

fn saved_folder(ctx: &Ctx, op: &Node, role: &str) -> EwsResult<Folder> {
    match folder_in(ctx, op.child("SavedItemFolderId")) {
        Some(f) => f,
        None => Ok(ctx.app.store.ensure_folder(ctx.user.id, role)?),
    }
}

/// PR_MESSAGE_FLAGS (0x0E07) in a message element: (read, draft).
fn message_flag_prop(n: &Node) -> Option<(bool, bool)> {
    n.children_named("ExtendedProperty").find_map(|p| {
        if property_tag(p.child("ExtendedFieldURI")?.attr("PropertyTag")?)? != MESSAGE_FLAGS {
            return None;
        }
        let v: i64 = p.text_of("Value")?.parse().ok()?;
        Some((v & 1 != 0, v & 8 != 0))
    })
}

fn sends(disposition: &str) -> bool {
    matches!(disposition, "SendOnly" | "SendAndSaveCopy")
}

fn invitations_requested(v: Option<&str>) -> bool {
    matches!(v, Some("SendOnlyToAll" | "SendToAllAndSaveCopy" | "SendOnlyToChanged" | "SendToChangedAndSaveCopy"))
}

fn raw_message(ctx: &Ctx, n: &Node) -> EwsResult<Vec<u8>> {
    match n.text_of("MimeContent") {
        Some(b64) => mime_content(b64),
        None => Ok(read::outgoing_from_fields(n, ctx.user.person()).build(ctx.app.hostname())),
    }
}

fn mime_content(b64: &str) -> EwsResult<Vec<u8>> {
    B64.decode(b64.split_whitespace().collect::<String>()).map_err(|_| EwsError::new("ErrorMimeContentInvalid", "The MIME content is not valid base64."))
}

/// A message as it is about to be stored: every way of doing that goes
/// through here, also changing a draft, or adding something to it.
pub async fn check_message(ctx: &Ctx, what: &str, raw: &[u8]) -> EwsResult<()> {
    let most = ctx.app.cfg.smtp.max_message_size;
    if raw.len() > most {
        return Err(EwsError::new("ErrorMessageSizeExceeded", format!("The message is larger than the allowed {} MB.", most / 1024 / 1024)));
    }
    crate::antivirus::check_stored_mail(&ctx.app, &ctx.user.email, what, raw).await.map_err(|m| EwsError::new("ErrorVirusDetected", m))
}

/// The message of an item, as long as the request may read more.
pub fn message_of(ctx: &Ctx, item: &Item) -> EwsResult<Vec<u8>> {
    let raw = ctx.room.read(item.size, || ctx.app.store.mime(item.id)).ok_or_else(EwsError::busy)??;
    raw.ok_or_else(EwsError::not_found)
}

/// Whether the person may invite to this meeting, change it for everybody
/// and cancel it.
fn organizes(ctx: &Ctx, e: &Event) -> EwsResult<bool> {
    let me = ctx.owner(ctx.user.id)?;
    Ok(e.organizer.as_ref().is_none_or(|o| me.is(&o.email)))
}

/// Tells the attendees of a meeting. What keeps it from being sent is for
/// the person to know.
async fn tell_attendees(ctx: &Ctx, e: &Event, method: &str, occurrence: Option<i64>) -> EwsResult<()> {
    calendar::send_invitations(&ctx.app, &ctx.user, e, method, None, occurrence).await.map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))
}

fn too_many_changes(e: &Event, original: i64) -> EwsResult<()> {
    if e.exceptions.len() >= MAX_CHANGES && !e.exceptions.iter().any(|x| x.original_start == original) {
        return Err(EwsError::new("ErrorDataSizeLimitExceeded", "Too many dates of this series were changed."));
    }
    Ok(())
}

/// Takes a calendar item away, or one occurrence of it, and with `cancel`
/// tells the attendees that the meeting won't be.
async fn remove_event(ctx: &Ctx, r: ItemRef, item: &Item, cancel: bool) -> EwsResult<()> {
    let store = &ctx.app.store;
    let mut e = item.event().ok_or_else(EwsError::not_found)?;
    let cancel = cancel && !e.attendees.is_empty() && !e.cancelled && organizes(ctx, &e)?;
    if let ItemRef::Occurrence(_, original) = r {
        too_many_changes(&e, original)?;
        e.exception_mut(original).deleted = true;
        store.update_pim(item.id, &serde_json::to_string(&e).map_err(anyhow::Error::from)?, WRITER)?;
        if cancel {
            tell_attendees(ctx, &e, "CANCEL", Some(original)).await?;
        }
        return Ok(());
    }
    if cancel {
        tell_attendees(ctx, &e, "CANCEL", None).await?;
    }
    store.delete_item(item.id, WRITER)?;
    Ok(())
}

/// Recipients of a Message element that are not part of the MIME (Bcc).
fn extra_bcc(n: &Node) -> Vec<String> {
    read::persons(n.child("BccRecipients")).into_iter().map(|p| p.email).collect()
}

async fn create_one(ctx: &Ctx, op: &Node, n: &Node) -> EwsResult<String> {
    let disposition = op.attr("MessageDisposition").unwrap_or("SaveOnly");
    let store = &ctx.app.store;
    match n.name.as_str() {
        "Message" => {
            let raw = raw_message(ctx, n)?;
            let (read_flag, draft) = message_flag_prop(n).unwrap_or((false, !sends(disposition)));
            if sends(disposition) {
                let mut recipients = mime::recipients(&raw);
                if n.text_of("MimeContent").is_some() {
                    for b in extra_bcc(n) {
                        if !recipients.contains(&b) {
                            recipients.push(b);
                        }
                    }
                }
                submit::send(&ctx.app, &ctx.user, raw, submit::Options { recipients: Some(recipients), save_copy: disposition == "SendAndSaveCopy", ..Default::default() })
                    .await
                    .map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))?;
                return Ok(String::new());
            }
            let folder = saved_folder(ctx, op, "drafts")?;
            let mut f = 0;
            if read_flag || draft {
                f |= flags::READ;
            }
            if draft {
                f |= flags::DRAFT;
            }
            let raw = mime::complete_headers(&raw, ctx.app.hostname());
            check_message(ctx, "EWS CreateItem", &raw).await?;
            let id = store.insert_mail(NewMail { user_id: folder.user_id, folder_id: folder.id, mime: &raw, flags: f, received: now(), writer: "ews" })?;
            let item = store.item(id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Message", id, item.modseq))
        }
        "CalendarItem" => {
            let folder = saved_folder(ctx, op, "calendar")?;
            let mut e = read::apply_event(n, Event { tz: ctx.tz.name().to_string(), dtstamp: now(), ..Default::default() }, ctx.tz);
            if !e.attendees.is_empty() && e.organizer.is_none() {
                e.organizer = Some(ctx.user.person());
                e.response = Response::Organizer;
            }
            let id = store.insert_pim(folder.user_id, folder.id, ItemKind::Event, &serde_json::to_string(&e).map_err(anyhow::Error::from)?, Some(&e.uid), WRITER)?;
            if !e.attendees.is_empty() && invitations_requested(op.attr("SendMeetingInvitations")) {
                tell_attendees(ctx, &e, "REQUEST", None).await?;
            }
            let item = store.item(id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("CalendarItem", id, item.modseq))
        }
        "Contact" => {
            let folder = saved_folder(ctx, op, "contacts")?;
            let c = read::apply_contact(n, Default::default());
            let id = store.insert_pim(folder.user_id, folder.id, ItemKind::Contact, &serde_json::to_string(&c).map_err(anyhow::Error::from)?, None, WRITER)?;
            let item = store.item(id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Contact", id, item.modseq))
        }
        "Task" => {
            let folder = saved_folder(ctx, op, "tasks")?;
            let t = read::apply_task(n, Default::default(), ctx.tz);
            let id = store.insert_pim(folder.user_id, folder.id, ItemKind::Task, &serde_json::to_string(&t).map_err(anyhow::Error::from)?, None, WRITER)?;
            let item = store.item(id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Task", id, item.modseq))
        }
        "AcceptItem" | "TentativelyAcceptItem" | "DeclineItem" => {
            let r = n.child("ReferenceItemId").ok_or_else(EwsError::not_found).and_then(|x| item_ref(ctx, x))?;
            let item = load_item(ctx, r)?;
            let event = match item.kind {
                ItemKind::Event => item,
                ItemKind::Mail => calendar::event_for_request(&ctx.app, &ctx.user, &item).map_err(|e| EwsError::new("ErrorItemNotFound", e.to_string()))?,
                _ => return Err(EwsError::not_found()),
            };
            let answer = match n.name.as_str() {
                "AcceptItem" => Response::Accepted,
                "TentativelyAcceptItem" => Response::Tentative,
                _ => Response::Declined,
            };
            let occurrence = match r {
                ItemRef::Occurrence(_, o) => Some(o),
                _ => None,
            };
            let comment = n.child("Body").map(|b| mime::html_to_text(&b.text)).unwrap_or_default();
            calendar::respond(&ctx.app, &ctx.user, event.id, answer, occurrence, disposition != "SaveOnly", &comment).await.map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))?;
            Ok(String::new())
        }
        "CancelCalendarItem" => {
            let r = n.child("ReferenceItemId").ok_or_else(EwsError::not_found).and_then(|x| item_ref(ctx, x))?;
            let item = load_item(ctx, r)?;
            // Who was invited can't call it off for the others.
            if !organizes(ctx, &item.event().ok_or_else(EwsError::not_found)?)? {
                return Err(EwsError::new("ErrorCalendarIsNotOrganizer", "Only the meeting organizer can cancel the meeting."));
            }
            remove_event(ctx, r, &item, true).await?;
            Ok(String::new())
        }
        "ReplyToItem" | "ReplyAllToItem" | "ForwardItem" => {
            let r = n.child("ReferenceItemId").ok_or_else(EwsError::not_found).and_then(|x| item_ref(ctx, x))?;
            let original = load_item(ctx, r)?;
            let orig_raw = message_of(ctx, &original)?;
            let forward = n.name == "ForwardItem";
            let me = ctx.owner(ctx.user.id)?;
            let mut to: Vec<Person> = read::persons(n.child("ToRecipients"));
            let mut cc: Vec<Person> = read::persons(n.child("CcRecipients"));
            if !forward && to.is_empty() {
                let reply_to = if original.recipients.reply_to.is_empty() { original.sender.clone().into_iter().collect() } else { original.recipients.reply_to.clone() };
                to = reply_to;
                if n.name == "ReplyAllToItem" {
                    to.extend(original.recipients.to.iter().filter(|p| !me.is(&p.email)).cloned());
                    cc.extend(original.recipients.cc.iter().filter(|p| !me.is(&p.email)).cloned());
                }
            }
            let prefix = if forward { "FW: " } else { "RE: " };
            let subject = n.raw_text_of("Subject").map(str::to_string).unwrap_or_else(|| format!("{prefix}{}", original.subject));
            let body = n.child("NewBodyContent").or_else(|| n.child("Body"));
            let (text, html) = match body {
                Some(b) if b.attr("BodyType") == Some("HTML") => (mime::html_to_text(&b.text), Some(b.text.clone())),
                Some(b) => (b.text.clone(), None),
                None => (String::new(), None),
            };
            let new = mime::Outgoing {
                from: ctx.user.person(),
                to,
                cc,
                subject,
                text,
                html,
                in_reply_to: original.message_id.clone(),
                ..Default::default()
            }
            .build(ctx.app.hostname());
            let combined = mime::combine_with_original(&new, &orig_raw, forward);
            if sends(disposition) {
                submit::send(&ctx.app, &ctx.user, combined, submit::Options { save_copy: disposition == "SendAndSaveCopy", ..Default::default() })
                    .await
                    .map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))?;
                store.update_flags(original.id, if forward { flags::FORWARDED } else { flags::ANSWERED }, 0, None, WRITER)?;
                Ok(String::new())
            } else {
                let drafts = saved_folder(ctx, op, "drafts")?;
                check_message(ctx, "EWS draft", &combined).await?;
                let id = store.insert_mail(NewMail { user_id: drafts.user_id, folder_id: drafts.id, mime: &combined, flags: flags::READ | flags::DRAFT, received: now(), writer: WRITER })?;
                let item = store.item(id)?.ok_or_else(EwsError::not_found)?;
                Ok(id_only("Message", id, item.modseq))
            }
        }
        other => Err(EwsError::new("ErrorInvalidRequest", format!("Creating {other} items is not supported."))),
    }
}

pub async fn create_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let mut out = String::new();
    for n in op.child("Items").map(|i| i.children.as_slice()).unwrap_or_default() {
        let res = if ctx.room.is_left() { create_one(ctx, op, n).await } else { Err(EwsError::busy()) };
        let res = res.map(|x| if x.is_empty() { "<m:Items/>".to_string() } else { format!("<m:Items>{x}</m:Items>") });
        out.push_str(&message("CreateItem", res));
    }
    Ok(wrap("CreateItem", &out))
}

// ------------------------------------------------------------ UpdateItem

/// Lists of which an update names one entry at a time (e-mail addresses,
/// phones).
const COLLECTED: [&str; 4] = ["EmailAddresses", "PhoneNumbers", "PhysicalAddresses", "ImAddresses"];

/// All item-field values of the Set/Append updates merged into one element,
/// and the fields to clear.
fn merged_updates(updates: &Node) -> (Node, Vec<(String, Option<String>)>) {
    let mut merged = Node { name: "Item".into(), ..Default::default() };
    // Where each field is; the last of a name counts.
    let mut places: HashMap<&str, usize> = HashMap::new();
    let mut deletes = Vec::new();
    let is_uri = |c: &Node| matches!(c.name.as_str(), "FieldURI" | "IndexedFieldURI" | "ExtendedFieldURI");
    for u in &updates.children {
        match u.name.as_str() {
            "SetItemField" | "AppendToItemField" => {
                for c in u.children.iter().find(|c| !is_uri(c)).map(|i| i.children.as_slice()).unwrap_or_default() {
                    match places.get(c.name.as_str()) {
                        Some(at) if COLLECTED.contains(&c.name.as_str()) => merged.children[*at].children.extend(c.children.iter().cloned()),
                        Some(at) if c.name != "ExtendedProperty" => merged.children[*at] = c.clone(),
                        _ => {
                            places.insert(&c.name, merged.children.len());
                            merged.children.push(c.clone());
                        }
                    }
                }
            }
            "DeleteItemField" => {
                if let Some(f) = u.children.iter().find(|c| is_uri(c)) {
                    deletes.push((f.attr("FieldURI").unwrap_or_default().to_string(), f.attr("FieldIndex").map(str::to_string)));
                }
            }
            _ => {}
        }
    }
    (merged, deletes)
}

async fn update_one(ctx: &Ctx, op: &Node, change: &Node) -> EwsResult<String> {
    let store = &ctx.app.store;
    let target = change.children.iter().find(|c| matches!(c.name.as_str(), "ItemId" | "OccurrenceItemId" | "RecurringMasterItemId")).ok_or_else(EwsError::not_found)?;
    let r = item_ref(ctx, target)?;
    let item = load_item(ctx, r)?;
    let (merged, deletes) = merged_updates(change.child("Updates").ok_or_else(|| EwsError::invalid("ItemChange without Updates"))?);
    let disposition = op.attr("MessageDisposition").unwrap_or("SaveOnly");
    match item.kind {
        ItemKind::Mail | ItemKind::Note => {
            let (mut set, mut clear, mut cats) = read::message_flags(&merged);
            if let Some((r, _)) = message_flag_prop(&merged) {
                if r {
                    set |= flags::READ;
                } else {
                    clear |= flags::READ;
                }
            }
            if deletes.iter().any(|(u, _)| u == "item:Categories") {
                cats = Some(vec![]);
            }
            if deletes.iter().any(|(u, _)| u == "item:Flag") {
                clear |= flags::FLAGGED | flags::COMPLETE;
            }
            // Focused Inbox: moving between Focused and Other.
            if item.kind == ItemKind::Mail
                && let Some(c) = merged.text_of("InferenceClassification")
            {
                store.move_to_view(item.user_id, &[item.id], c.eq_ignore_ascii_case("Other"), false)?;
            }
            store.update_flags(item.id, set, clear, cats.as_deref(), WRITER)?;
            let content_change = ["Subject", "Body", "ToRecipients", "CcRecipients", "BccRecipients", "Importance", "MimeContent"].iter().any(|f| merged.child(f).is_some());
            if content_change && item.flags & flags::DRAFT != 0 {
                let raw = match merged.text_of("MimeContent") {
                    Some(b64) => mime_content(b64)?,
                    None => rebuild_draft(ctx, &item, &merged)?,
                };
                check_message(ctx, "EWS UpdateItem", &raw).await?;
                store.replace_mime(item.id, &raw, WRITER)?;
            }
            if sends(disposition) {
                let raw = message_of(ctx, &store.item(item.id)?.ok_or_else(EwsError::not_found)?)?;
                submit::send(&ctx.app, &ctx.user, raw, submit::Options { save_copy: disposition == "SendAndSaveCopy", ..Default::default() })
                    .await
                    .map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))?;
                store.delete_item(item.id, WRITER)?;
                return Ok(String::new());
            }
            let fresh = store.item(item.id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Message", fresh.id, fresh.modseq))
        }
        ItemKind::Event => {
            let mut e = item.event().ok_or_else(EwsError::not_found)?;
            let occurrence = match r {
                ItemRef::Occurrence(_, original) => {
                    let o = e.occurrence(original).ok_or_else(EwsError::not_found)?;
                    too_many_changes(&e, original)?;
                    // Apply onto a single event shaped like the occurrence, then store the differences.
                    let mut one = e.clone();
                    one.recurrence = None;
                    one.exceptions.clear();
                    one.start = o.start;
                    one.end = o.end;
                    if let Some(x) = &o.exception {
                        one.subject = x.subject.clone().unwrap_or(one.subject);
                        one.location = x.location.clone().unwrap_or(one.location);
                        one.body = x.body.clone().unwrap_or(one.body);
                        one.busy = x.busy.unwrap_or(one.busy);
                        one.reminder = x.reminder.unwrap_or(one.reminder);
                    }
                    let changed = read::apply_event(&merged, one, e.zone());
                    let ex = e.exception_mut(original);
                    ex.start = Some(changed.start);
                    ex.end = Some(changed.end);
                    ex.subject = Some(changed.subject.clone());
                    ex.location = Some(changed.location.clone());
                    ex.body = Some(changed.body.clone());
                    ex.busy = Some(changed.busy);
                    ex.reminder = Some(changed.reminder);
                    Some(original)
                }
                ItemRef::Item(_) => {
                    let old_rule = e.recurrence.clone();
                    e = read::apply_event(&merged, e, ctx.tz);
                    for (uri, _) in &deletes {
                        read::delete_event_field(&mut e, uri);
                    }
                    if e.recurrence != old_rule {
                        e.exceptions.retain(|x| x.deleted);
                    }
                    None
                }
            };
            let notify = !e.attendees.is_empty() && invitations_requested(op.attr("SendMeetingInvitationsOrCancellations")) && organizes(ctx, &e)?;
            if notify {
                e.sequence += 1;
                if e.organizer.is_none() {
                    e.organizer = Some(ctx.user.person());
                }
            }
            store.update_pim(item.id, &serde_json::to_string(&e).map_err(anyhow::Error::from)?, WRITER)?;
            if notify {
                tell_attendees(ctx, &e, "REQUEST", occurrence).await?;
            }
            let fresh = store.item(item.id)?.ok_or_else(EwsError::not_found)?;
            Ok(match occurrence {
                Some(o) => format!(r#"<t:CalendarItem><t:ItemId Id="O.{}.{o}" ChangeKey="C{}"/></t:CalendarItem>"#, fresh.id, fresh.modseq),
                None => id_only("CalendarItem", fresh.id, fresh.modseq),
            })
        }
        ItemKind::Contact => {
            let mut c = read::apply_contact(&merged, item.contact().unwrap_or_default());
            for (uri, index) in &deletes {
                read::delete_contact_field(&mut c, uri, index.as_deref());
            }
            store.update_pim(item.id, &serde_json::to_string(&c).map_err(anyhow::Error::from)?, WRITER)?;
            let fresh = store.item(item.id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Contact", fresh.id, fresh.modseq))
        }
        ItemKind::Task => {
            let mut t = read::apply_task(&merged, item.task().unwrap_or_default(), ctx.tz);
            for (uri, _) in &deletes {
                match uri.as_str() {
                    "task:DueDate" => t.due = None,
                    "task:StartDate" => t.start = None,
                    "item:Body" => t.body.clear(),
                    "item:Categories" => t.categories.clear(),
                    "item:ReminderIsSet" | "item:ReminderDueBy" => t.reminder = None,
                    _ => {}
                }
            }
            store.update_pim(item.id, &serde_json::to_string(&t).map_err(anyhow::Error::from)?, WRITER)?;
            let fresh = store.item(item.id)?.ok_or_else(EwsError::not_found)?;
            Ok(id_only("Task", fresh.id, fresh.modseq))
        }
    }
}

/// New MIME for a draft whose fields changed (attachments are kept).
fn rebuild_draft(ctx: &Ctx, item: &Item, merged: &Node) -> EwsResult<Vec<u8>> {
    let raw = message_of(ctx, item)?;
    let meta = mime::parse_meta(&raw);
    let (text, html) = mime::bodies(&raw);
    let fields = read::outgoing_from_fields(merged, meta.from.clone().unwrap_or_else(|| ctx.user.person()));
    let files = mime::files_of(&raw);
    let mut headers = fields.headers.clone();
    if merged.child("BccRecipients").is_none() && !meta.bcc.is_empty() {
        headers.push(("Bcc".into(), mime::format_list(&meta.bcc)));
    }
    let out = mime::Outgoing {
        from: fields.from,
        to: if merged.child("ToRecipients").is_some() { fields.to } else { meta.to },
        cc: if merged.child("CcRecipients").is_some() { fields.cc } else { meta.cc },
        subject: if merged.child("Subject").is_some() { fields.subject } else { meta.subject },
        text: if merged.child("Body").is_some() { fields.text } else { text.unwrap_or_default() },
        html: if merged.child("Body").is_some() { fields.html } else { html },
        headers,
        files,
        ..Default::default()
    };
    Ok(out.build(ctx.app.hostname()))
}

pub async fn update_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let mut out = String::new();
    for change in op.child("ItemChanges").map(|c| c.children.as_slice()).unwrap_or_default() {
        let res = if ctx.room.is_left() { update_one(ctx, op, change).await } else { Err(EwsError::busy()) };
        let res = res.map(|x| format!("<m:Items>{x}</m:Items><m:ConflictResults><t:Count>0</t:Count></m:ConflictResults>"));
        out.push_str(&message("UpdateItem", res));
    }
    Ok(wrap("UpdateItem", &out))
}

// ------------------------------------------------------------ DeleteItem

pub async fn delete_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let delete_type = op.attr("DeleteType").unwrap_or("MoveToDeletedItems");
    let cancel = invitations_requested(op.attr("SendMeetingCancellations"));
    let store = &ctx.app.store;
    let mut out = String::new();
    for r in item_refs(op.child("ItemIds")) {
        let res: EwsResult<String> = async {
            let r = item_ref(ctx, r)?;
            let item = load_item(ctx, r)?;
            if item.kind == ItemKind::Event {
                remove_event(ctx, r, &item, cancel).await?;
                return Ok(String::new());
            }
            let folder = store.folder(item.folder_id)?;
            if delete_type == "MoveToDeletedItems" && item.kind == ItemKind::Mail && folder.as_ref().and_then(|f| f.role.as_deref()) != Some("deleteditems") {
                let trash = store.ensure_folder(item.user_id, "deleteditems")?;
                store.move_item(item.id, trash.id, WRITER)?;
            } else {
                store.delete_item(item.id, WRITER)?;
            }
            Ok(String::new())
        }
        .await;
        out.push_str(&message("DeleteItem", res));
    }
    Ok(wrap("DeleteItem", &out))
}

pub fn move_or_copy(ctx: &Ctx, op: &Node, copy: bool) -> EwsResult<String> {
    let name = if copy { "CopyItem" } else { "MoveItem" };
    let target = folder_in(ctx, op.child("ToFolderId")).unwrap_or_else(|| Err(EwsError::folder_not_found()));
    let store = &ctx.app.store;
    let out = each(ctx, name, item_refs(op.child("ItemIds")), |r| {
        let to = target.as_ref().map_err(EwsError::clone)?;
        let item = load_item(ctx, item_ref(ctx, r)?)?;
        let new_id = if copy || item.user_id != to.user_id {
            ctx.room.spend(item.size);
            let id = store.copy_item(item.id, to.id, WRITER)?;
            if !copy {
                store.delete_item(item.id, WRITER)?;
            }
            id
        } else {
            store.move_item(item.id, to.id, WRITER)?;
            item.id
        };
        let fresh = store.item(new_id)?.ok_or_else(EwsError::not_found)?;
        let el = match fresh.kind {
            ItemKind::Event => "CalendarItem",
            ItemKind::Contact => "Contact",
            ItemKind::Task => "Task",
            _ => "Message",
        };
        Ok(format!("<m:Items>{}</m:Items>", id_only(el, fresh.id, fresh.modseq)))
    });
    Ok(wrap(name, &out))
}

/// MarkAsJunk (Outlook: Junk → Block sender / Never block sender): the
/// sender on the mailbox's blocked or safe list, the message optionally into
/// Junk Email or back into the inbox (which teaches the spam filter).
pub fn mark_as_junk(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let junk = op.attr("IsJunk").is_some_and(|v| v == "true");
    let move_item = op.attr("MoveItem").is_some_and(|v| v == "true");
    let store = &ctx.app.store;
    let out = each(ctx, "MarkAsJunk", item_refs(op.child("ItemIds")), |r| {
        let item = load_item(ctx, item_ref(ctx, r)?)?;
        if let Some(from) = mime::parse_meta(&message_of(ctx, &item)?).from.filter(|p| !p.email.is_empty()) {
            store.junk_sender_of_mail(item.user_id, &from.email, junk)?;
        }
        if !move_item {
            return Ok(String::new());
        }
        let to = store.ensure_folder(item.user_id, if junk { "junkemail" } else { "inbox" })?;
        store.move_item(item.id, to.id, WRITER)?;
        let fresh = store.item(item.id)?.ok_or_else(EwsError::not_found)?;
        Ok(format!(r#"<m:MovedItemId Id="I.{}" ChangeKey="C{}"/>"#, fresh.id, fresh.modseq))
    });
    Ok(wrap("MarkAsJunk", &out))
}

pub async fn send_item(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let save = op.attr("SaveItemToFolder").is_none_or(|v| v == "true");
    let mut out = String::new();
    for r in item_refs(op.child("ItemIds")) {
        let res: EwsResult<String> = async {
            let item = load_item(ctx, item_ref(ctx, r)?)?;
            let raw = message_of(ctx, &item)?;
            submit::send(&ctx.app, &ctx.user, raw, submit::Options { save_copy: save, ..Default::default() })
                .await
                .map_err(|e| EwsError::new("ErrorMessageSubmissionBlocked", e.to_string()))?;
            ctx.app.store.delete_item(item.id, WRITER)?;
            Ok(String::new())
        }
        .await;
        out.push_str(&message("SendItem", res));
    }
    Ok(wrap("SendItem", &out))
}

pub fn mark_all_read(ctx: &Ctx, op: &Node) -> EwsResult<String> {
    let read = op.text_of("ReadFlag").is_none_or(|v| v == "true");
    let out = each(ctx, "MarkAllItemsAsRead", folder_refs(op.child("FolderIds")), |r| {
        let changed = ctx.app.store.mark_folder_read(&resolve_folder(ctx, r)?, read, WRITER)?;
        ctx.room.spend(500 * changed as i64);
        Ok(String::new())
    });
    Ok(wrap("MarkAllItemsAsRead", &out))
}
