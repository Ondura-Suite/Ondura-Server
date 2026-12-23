//! FolderSync, folder commands, Sync, GetItemEstimate and Ping.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::Result;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ondura_wbxml::{Element, Node};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tracing::debug;

use super::convert::{self, BodyPrefs};
use super::{Ctx, class_name, empty, folder, folder_type, item_id, room, server_id, wbxml};
use crate::auth::Standing;
use crate::http::{Room, no_room};
use crate::model::{Contact, Event, FolderClass, ItemKind, Note, Task};
use crate::store::{ChangeKind, Folder, Interest, Item, Notice, SyncPoint, now};

const HIERARCHY: &str = "hierarchy";

// ----------------------------------------------------------- folder sync

fn visible(f: &Folder) -> bool {
    f.class != FolderClass::Root
}

fn parent_id(ctx: &Ctx, f: &Folder) -> Result<String> {
    let Some(parent) = f.parent_id else { return Ok("0".into()) };
    Ok(match ctx.app.store.folder(parent)? {
        Some(p) if p.class != FolderClass::Root => p.id.to_string(),
        _ => "0".into(),
    })
}

fn folder_element(ctx: &Ctx, tag: &str, f: &Folder) -> Result<Element> {
    Ok(Element::new(tag)
        .with_text("FolderHierarchy:ServerId", f.id.to_string())
        .with_text("FolderHierarchy:ParentId", parent_id(ctx, f)?)
        .with_text("FolderHierarchy:DisplayName", f.name.clone())
        .with_text("FolderHierarchy:Type", folder_type(f).to_string()))
}

fn hierarchy_key(ctx: &Ctx, key: &str) -> Result<Option<i64>> {
    let Ok(key) = key.trim().parse::<i64>() else { return Ok(None) };
    Ok(ctx.app.store.sync_key(ctx.user.id, &ctx.device_id, HIERARCHY, key)?.map(|p| p.changed))
}

fn next_hierarchy_key(ctx: &Ctx, modseq: i64) -> Result<i64> {
    let next = ctx.app.store.latest_sync_key(ctx.user.id, &ctx.device_id, HIERARCHY)?.map(|(k, _)| k + 1).unwrap_or(1);
    ctx.app.store.save_sync_key(ctx.user.id, &ctx.device_id, HIERARCHY, next, SyncPoint::at(modseq))?;
    Ok(next)
}

pub fn folder_sync(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let key = doc.and_then(|d| d.text_of("FolderHierarchy:SyncKey")).unwrap_or_else(|| "0".into());
    // Key 0: the whole folder list again. The folders' own sync states stay
    // valid, as with Exchange: Outlook for iOS and Android (through its
    // cloud service) starts every session with FolderSync 0 and then goes
    // on with the keys it has. Dropping them answered its next Sync with
    // status 3, which made it start over – in a loop that never reached the
    // calendar. A collection starts over with its own Sync key 0.
    let base = if key.trim() == "0" {
        0
    } else {
        match hierarchy_key(ctx, &key)? {
            Some(m) => m,
            None => return Ok(wbxml(&Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:Status", "9"))),
        }
    };
    let changes = ctx.app.store.hierarchy_changes(ctx.user.id, base)?;
    let mut list = Element::new("FolderHierarchy:Changes");
    let mut count = 0;
    let mut items = Vec::new();
    for f in changes.updated.iter().filter(|f| visible(f)) {
        items.push(folder_element(ctx, "FolderHierarchy:Update", f)?);
    }
    for f in changes.deleted.iter().filter(|f| visible(f)) {
        items.push(Element::new("FolderHierarchy:Delete").with_text("FolderHierarchy:ServerId", f.id.to_string()));
    }
    for f in changes.added.iter().filter(|f| visible(f)) {
        items.push(folder_element(ctx, "FolderHierarchy:Add", f)?);
    }
    count += items.len();
    list.push_text("FolderHierarchy:Count", count.to_string());
    for i in items {
        list.push(i);
    }
    let new_key = next_hierarchy_key(ctx, changes.modseq)?;
    Ok(wbxml(
        &Element::new("FolderHierarchy:FolderSync")
            .with_text("FolderHierarchy:Status", "1")
            .with_text("FolderHierarchy:SyncKey", new_key.to_string())
            .with(list),
    ))
}

fn folder_class_for_type(t: &str) -> FolderClass {
    match t.trim() {
        "13" | "8" => FolderClass::Calendar,
        "14" | "9" => FolderClass::Contacts,
        "15" | "7" => FolderClass::Tasks,
        "17" | "10" => FolderClass::Notes,
        _ => FolderClass::Mail,
    }
}

fn folder_reply(tag: &str, status: &str, key: Option<i64>, server_id: Option<i64>) -> Response {
    let mut e = Element::new(tag).with_text("FolderHierarchy:Status", status);
    if let Some(k) = key {
        e.push_text("FolderHierarchy:SyncKey", k.to_string());
    }
    if let Some(id) = server_id {
        e.push_text("FolderHierarchy:ServerId", id.to_string());
    }
    wbxml(&e)
}

pub fn folder_create(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    const TAG: &str = "FolderHierarchy:FolderCreate";
    let Some(d) = doc else { return Ok(folder_reply(TAG, "10", None, None)) };
    if hierarchy_key(ctx, &d.text_of("FolderHierarchy:SyncKey").unwrap_or_default())?.is_none() {
        return Ok(folder_reply(TAG, "9", None, None));
    }
    let name = d.text_of("FolderHierarchy:DisplayName").unwrap_or_default();
    let parent = d.text_of("FolderHierarchy:ParentId").unwrap_or_else(|| "0".into());
    let parent_folder = if parent.trim() == "0" { None } else { folder(ctx, &parent)? };
    if parent.trim() != "0" && parent_folder.is_none() {
        return Ok(folder_reply(TAG, "5", None, None));
    }
    let class = folder_class_for_type(&d.text_of("FolderHierarchy:Type").unwrap_or_default());
    match ctx.app.store.create_folder(ctx.user.id, parent_folder.map(|p| p.id), &name, class, &ctx.writer) {
        Ok(f) => {
            let key = next_hierarchy_key(ctx, ctx.app.store.current_modseq(ctx.user.id)?)?;
            Ok(folder_reply(TAG, "1", Some(key), Some(f.id)))
        }
        Err(e) => Ok(folder_reply(TAG, refused(&e), None, None)),
    }
}

/// The status for a folder that can't be made, renamed or moved as asked.
fn refused(e: &anyhow::Error) -> &'static str {
    use crate::store::FolderRefused::*;
    match e.downcast_ref() {
        Some(Taken(_)) => "2",
        Some(NoParent) => "5",
        Some(NoName | LongName) => "10",
        _ => "6",
    }
}

pub fn folder_update(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    const TAG: &str = "FolderHierarchy:FolderUpdate";
    let Some(d) = doc else { return Ok(folder_reply(TAG, "10", None, None)) };
    if hierarchy_key(ctx, &d.text_of("FolderHierarchy:SyncKey").unwrap_or_default())?.is_none() {
        return Ok(folder_reply(TAG, "9", None, None));
    }
    let Some(f) = folder(ctx, &d.text_of("FolderHierarchy:ServerId").unwrap_or_default())? else {
        return Ok(folder_reply(TAG, "4", None, None));
    };
    let parent = match d.text_of("FolderHierarchy:ParentId").as_deref().map(str::trim) {
        Some("0") | None => ctx.app.store.folder_by_role(ctx.user.id, "msgfolderroot")?.map(|r| r.id),
        Some(p) => match folder(ctx, p)? {
            Some(pf) => Some(pf.id),
            None => return Ok(folder_reply(TAG, "5", None, None)),
        },
    };
    let name = d.text_of("FolderHierarchy:DisplayName");
    match ctx.app.store.update_folder(f.id, name.as_deref(), parent) {
        Ok(_) => {
            let key = next_hierarchy_key(ctx, ctx.app.store.current_modseq(ctx.user.id)?)?;
            Ok(folder_reply(TAG, "1", Some(key), None))
        }
        Err(e) if e.to_string().contains("default folders") => Ok(folder_reply(TAG, "2", None, None)),
        Err(e) => Ok(folder_reply(TAG, refused(&e), None, None)),
    }
}

pub fn folder_delete(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    const TAG: &str = "FolderHierarchy:FolderDelete";
    let Some(d) = doc else { return Ok(folder_reply(TAG, "10", None, None)) };
    if hierarchy_key(ctx, &d.text_of("FolderHierarchy:SyncKey").unwrap_or_default())?.is_none() {
        return Ok(folder_reply(TAG, "9", None, None));
    }
    let Some(f) = folder(ctx, &d.text_of("FolderHierarchy:ServerId").unwrap_or_default())? else {
        return Ok(folder_reply(TAG, "4", None, None));
    };
    if f.role.is_some() {
        return Ok(folder_reply(TAG, "3", None, None));
    }
    ctx.app.store.delete_folder(f.id, &ctx.writer)?;
    let key = next_hierarchy_key(ctx, ctx.app.store.current_modseq(ctx.user.id)?)?;
    Ok(folder_reply(TAG, "1", Some(key), None))
}

// ---------------------------------------------------------------- waiting

/// A phone that waits for something to happen (Ping, and Sync with a time to
/// wait).
struct Wait<'a> {
    ctx: &'a Ctx,
    news: Receiver<Notice>,
    until: tokio::time::Instant,
    recheck: tokio::time::Interval,
}

impl<'a> Wait<'a> {
    /// To be made before the first look at what there is: what happens after
    /// that is noticed.
    fn new(ctx: &'a Ctx, secs: u64) -> Wait<'a> {
        let mut recheck = tokio::time::interval(Standing::RECHECK * 2);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Wait { ctx, news: ctx.app.store.subscribe(), until: tokio::time::Instant::now() + Duration::from_secs(secs), recheck }
    }

    /// Those of the `folders` in which something happened (all of them when
    /// it was in the folder list). `None` when the time is over, or when the
    /// phone may not go on: it learns why from its next request.
    async fn news(&mut self, folders: &HashSet<i64>) -> Option<HashSet<i64>> {
        let mut hit = HashSet::new();
        loop {
            tokio::select! {
                notice = self.news.recv() => {
                    match notice {
                        Ok(n) if n.user_id != self.ctx.user.id => {}
                        Ok(n) if n.folder_id != 0 => hit.extend(folders.get(&n.folder_id)),
                        // The folder list, or more than is remembered.
                        Ok(_) | Err(RecvError::Lagged(_)) => hit.extend(folders),
                        Err(RecvError::Closed) => return None,
                    }
                    if !hit.is_empty() {
                        break;
                    }
                }
                _ = tokio::time::sleep_until(self.until) => return None,
                _ = self.recheck.tick() => {
                    if !self.ctx.may_go_on() {
                        return None;
                    }
                }
            }
        }
        // There is often more right after.
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.ctx.may_go_on().then_some(hit)
    }
}

// ------------------------------------------------------------------ sync

/// Earliest date for a FilterType (`None` = everything).
fn filter_cutoff(filter: u8) -> Option<i64> {
    let days = match filter {
        1 => 1,
        2 => 3,
        3 => 7,
        4 => 14,
        5 => 31,
        6 => 92,
        7 => 183,
        _ => return None,
    };
    Some(now() - days * 86_400)
}

/// The part of a filter the database can't look at (see [`Interest`]).
fn passes_filter(item: &Item, filter: u8) -> bool {
    item.kind != ItemKind::Task || filter != 8 || item.task().is_none_or(|t| !t.complete)
}

/// Render the ApplicationData of an item.
pub fn render(ctx: &Ctx, item: &Item, prefs: &BodyPrefs, full: bool) -> Result<Element> {
    Ok(match item.kind {
        ItemKind::Mail => {
            if full {
                // An error, not a message without text: the phone would keep that.
                let raw = ctx.app.store.mime(item.id)?;
                let meeting = ["IPM.Schedule.Meeting.Request", "IPM.Schedule.Meeting.Canceled"].iter().any(|c| item.message_class.starts_with(c));
                let meeting = if meeting { ctx.app.store.meeting_text(item) } else { None };
                convert::email(item, raw.as_deref(), meeting.as_deref(), prefs, ctx.version, &ctx.user.email)
            } else {
                convert::email_flags(item, ctx.version)
            }
        }
        ItemKind::Event => convert::event(&item.event().unwrap_or_default(), prefs, ctx.version, &ctx.me, &ctx.user.person()),
        ItemKind::Contact => convert::contact(&item.contact().unwrap_or_default(), prefs, ctx.version),
        ItemKind::Task => convert::task(&item.task().unwrap_or_default(), prefs),
        ItemKind::Note => convert::note(&item.note().unwrap_or_default(), prefs, item.received, &format!("https://{}", ctx.app.cfg.hostname)),
    })
}

/// The most folders one request can name (Exchange has the same limit).
const MOST_FOLDERS: usize = 1000;

/// The most changes of its own a phone can send at once. Exchange takes 200.
const MOST_COMMANDS: usize = 1000;

/// The longest request that is remembered for one that refers to it.
const LONGEST_KEPT: usize = 100_000;

struct CollectionRequest<'a> {
    key: String,
    id: String,
    get_changes: Option<bool>,
    window: usize,
    filter: u8,
    prefs: BodyPrefs,
    deletes_as_moves: bool,
    commands: Option<&'a Element>,
}

/// A window size as the protocol reads it: none and more than 512 are 512.
fn window(size: usize) -> usize {
    if size == 0 { 512 } else { size.min(512) }
}

fn parse_collection(c: &Element, default_window: usize) -> CollectionRequest<'_> {
    let options = c.children_named("AirSync:Options").find(|o| o.text_of("AirSync:Class").is_none_or(|cl| cl != "SMS")).or_else(|| c.child("AirSync:Options"));
    CollectionRequest {
        key: c.text_of("AirSync:SyncKey").unwrap_or_else(|| "0".into()).trim().to_string(),
        id: c.text_of("AirSync:CollectionId").unwrap_or_default().trim().to_string(),
        get_changes: c.child("AirSync:GetChanges").map(|g| g.content().trim() != "0"),
        window: c.text_of("AirSync:WindowSize").and_then(|w| w.trim().parse().ok()).map_or(default_window, window),
        filter: options.and_then(|o| o.text_of("AirSync:FilterType")).and_then(|f| f.trim().parse().ok()).unwrap_or(0),
        prefs: BodyPrefs::parse(options),
        deletes_as_moves: c.text_of("AirSync:DeletesAsMoves").is_none_or(|v| v.trim() != "0"),
        commands: c.child("AirSync:Commands"),
    }
}

struct Pending<'a> {
    req: CollectionRequest<'a>,
    folder: Option<Folder>,
    status: &'static str,
    responses: Vec<Element>,
    /// Server changes to send, and what the phone knows before and after them.
    commands: Vec<Element>,
    more: bool,
    from: SyncPoint,
    point: SyncPoint,
    /// Respond with this collection even without changes.
    force: bool,
}

/// Apply the client's Add/Change/Delete/Fetch commands.
fn apply_commands(ctx: &Ctx, folder: &Folder, req: &CollectionRequest, room: &Room, responses: &mut Vec<Element>) -> Result<()> {
    let Some(cmds) = req.commands else { return Ok(()) };
    let store = &ctx.app.store;
    // Only what is in this folder. A phone that hasn't heard yet that a
    // message was moved elsewhere must not delete it there. (An error is one:
    // told that something is gone, the phone drops its copy.)
    let here = |sid: &str| -> Result<Option<Item>> {
        let Some(id) = item_id(sid) else { return Ok(None) };
        Ok(store.item(id)?.filter(|i| i.user_id == ctx.user.id && i.folder_id == folder.id))
    };
    for cmd in cmds.elements() {
        match cmd.tag {
            "Add" => {
                let client_id = cmd.text_of("AirSync:ClientId").unwrap_or_default();
                let Some(data) = cmd.child("AirSync:ApplicationData") else { continue };
                let created = match folder.class {
                    FolderClass::Calendar => {
                        let e = convert::apply_event(data, Event::default(), &ctx.user.person());
                        // Avoid duplicates when a client retries an Add.
                        match crate::calendar::find_by_uid(&ctx.app, ctx.user.id, &e.uid)? {
                            Some(existing) if existing.folder_id == folder.id => Some(existing.id),
                            _ => Some(store.insert_pim(ctx.user.id, folder.id, ItemKind::Event, &serde_json::to_string(&e)?, Some(&e.uid), &ctx.writer)?),
                        }
                    }
                    FolderClass::Contacts => {
                        let c = convert::apply_contact(data, Contact::default());
                        Some(store.insert_pim(ctx.user.id, folder.id, ItemKind::Contact, &serde_json::to_string(&c)?, None, &ctx.writer)?)
                    }
                    FolderClass::Tasks => {
                        let t = convert::apply_task(data, Task::default());
                        Some(store.insert_pim(ctx.user.id, folder.id, ItemKind::Task, &serde_json::to_string(&t)?, None, &ctx.writer)?)
                    }
                    FolderClass::Notes => {
                        let n = convert::apply_note(data, Note::default());
                        Some(store.insert_pim(ctx.user.id, folder.id, ItemKind::Note, &serde_json::to_string(&n)?, None, &ctx.writer)?)
                    }
                    _ => None,
                };
                let mut r = Element::new("AirSync:Add").with_text("AirSync:ClientId", client_id);
                match created {
                    Some(id) => {
                        r.push_text("AirSync:ServerId", server_id(folder.id, id));
                        r.push_text("AirSync:Status", "1");
                    }
                    None => r.push_text("AirSync:Status", "6"),
                }
                responses.push(r);
            }
            "Change" => {
                let sid = cmd.text_of("AirSync:ServerId").unwrap_or_default();
                let Some(item) = here(&sid)? else {
                    responses.push(Element::new("AirSync:Change").with_text("AirSync:ServerId", sid).with_text("AirSync:Status", "8"));
                    continue;
                };
                let Some(data) = cmd.child("AirSync:ApplicationData") else { continue };
                let result: Result<()> = match item.kind {
                    ItemKind::Mail => {
                        let (set, clear, cats) = convert::email_changes(data);
                        store.update_flags(item.id, set, clear, cats.as_deref(), &ctx.writer)
                    }
                    ItemKind::Event => {
                        let e = convert::apply_event(data, item.event().unwrap_or_default(), &ctx.user.person());
                        store.update_pim(item.id, &serde_json::to_string(&e)?, &ctx.writer)
                    }
                    ItemKind::Contact => {
                        let c = convert::apply_contact(data, item.contact().unwrap_or_default());
                        store.update_pim(item.id, &serde_json::to_string(&c)?, &ctx.writer)
                    }
                    ItemKind::Task => {
                        let t = convert::apply_task(data, item.task().unwrap_or_default());
                        store.update_pim(item.id, &serde_json::to_string(&t)?, &ctx.writer)
                    }
                    ItemKind::Note => {
                        let n = convert::apply_note(data, item.note().unwrap_or_default());
                        store.update_pim(item.id, &serde_json::to_string(&n)?, &ctx.writer)
                    }
                };
                if result.is_err() {
                    responses.push(Element::new("AirSync:Change").with_text("AirSync:ServerId", sid).with_text("AirSync:Status", "6"));
                }
            }
            "Delete" => {
                let sid = cmd.text_of("AirSync:ServerId").unwrap_or_default();
                let Some(item) = here(&sid)? else { continue };
                if item.kind == ItemKind::Mail && req.deletes_as_moves && folder.role.as_deref() != Some("deleteditems") {
                    let trash = store.ensure_folder(ctx.user.id, "deleteditems")?;
                    store.move_item(item.id, trash.id, &ctx.writer)?;
                } else {
                    store.delete_item(item.id, &ctx.writer)?;
                }
            }
            "Fetch" => {
                let sid = cmd.text_of("AirSync:ServerId").unwrap_or_default();
                let mut r = Element::new("AirSync:Fetch").with_text("AirSync:ServerId", sid.clone());
                match here(&sid)?.map(|item| room.read(item.size, || render(ctx, &item, &req.prefs, true))) {
                    Some(Some(data)) => {
                        let data = data?;
                        room.tell(data.weight());
                        r.push_text("AirSync:Status", "1");
                        r.push(data);
                    }
                    // To be asked for again.
                    Some(None) => r.push_text("AirSync:Status", "5"),
                    None => r.push_text("AirSync:Status", "8"),
                }
                responses.push(r);
            }
            _ => {}
        }
    }
    Ok(())
}

/// What happened in a folder that the phone doesn't know yet (no side
/// effects), as far as its window and the room for this answer allow; then
/// whether there is more, and what the phone knows after it.
fn collect(ctx: &Ctx, folder: &Folder, req: &CollectionRequest, from: SyncPoint, room: &Room) -> Result<(Vec<Element>, bool, SyncPoint)> {
    let store = &ctx.app.store;
    let of = Interest { not_by: Some(&ctx.writer), since: filter_cutoff(req.filter) };
    let mut out = Vec::new();
    let mut point = from;
    // Before what happened at once, which is told at once.
    let mut before = (from, 0);
    loop {
        let changes = store.changes(folder, point, of, req.window)?;
        let mut items = store.items_by_number(changes.to_load()).peekable();
        for c in &changes.list {
            if c.then != point {
                if out.len() >= req.window || !room.is_left() {
                    return Ok((out, true, point));
                }
                before = (point, out.len());
                point = c.then;
            }
            let sid = server_id(folder.id, c.item_id);
            let (tag, full) = match c.kind {
                ChangeKind::Delete => {
                    out.push(Element::new("AirSync:Delete").with_text("AirSync:ServerId", sid));
                    continue;
                }
                ChangeKind::Add => ("AirSync:Add", true),
                ChangeKind::Update => ("AirSync:Change", folder.class != FolderClass::Mail || folder.role.as_deref() == Some("drafts")),
            };
            let loaded = match items.peek() {
                Some(Ok(i)) if i.id != c.item_id => None,
                _ => items.next().transpose()?,
            };
            // One deleted or moved on meanwhile is told of next time.
            let Some(item) = loaded.filter(|i| i.folder_id == folder.id) else { continue };
            if c.kind == ChangeKind::Add && !passes_filter(&item, req.filter) {
                continue;
            }
            let full = full || item.kind != ItemKind::Mail;
            let Some(data) = room.read(if full { item.size } else { 0 }, || render(ctx, &item, &req.prefs, full)) else {
                out.truncate(before.1);
                return Ok((out, true, before.0));
            };
            let data = data?;
            room.tell(data.weight());
            out.push(Element::new(tag).with_text("AirSync:ServerId", sid).with(data));
        }
        point = changes.then;
        if !changes.more {
            return Ok((out, false, point));
        }
    }
}

fn sync_status(code: &str) -> Response {
    wbxml(&Element::new("AirSync:Sync").with_text("AirSync:Status", code))
}

/// The request as a later one can refer to it: without what the phone wanted
/// done, and without the sync keys, which move on.
fn to_remember(request: &Element) -> String {
    let mut kept = Element::new("AirSync:Sync");
    for e in request.elements() {
        if e.tag != "Collections" {
            kept.push(e.clone());
            continue;
        }
        let mut cols = Element::new("AirSync:Collections");
        for c in e.children_named("AirSync:Collection") {
            let mut col = Element::new("AirSync:Collection");
            c.elements().filter(|x| x.tag != "Commands" && x.tag != "SyncKey").for_each(|x| col.push(x.clone()));
            cols.push(col);
        }
        kept.push(cols);
    }
    // One that isn't kept has to be sent in full again.
    if kept.weight() > LONGEST_KEPT { String::new() } else { B64.encode(kept.encode()) }
}

/// A partial request put together with the one before it: its folders take
/// the place of the ones it names again.
fn merged(mut last: Element, d: &Element) -> Element {
    if let Some(Node::Element(cols)) = last.children.iter_mut().find(|n| matches!(n, Node::Element(e) if e.tag == "Collections"))
        && let Some(new) = d.child("AirSync:Collections")
    {
        let ids: HashSet<String> = new.children_named("AirSync:Collection").filter_map(|x| x.text_of("AirSync:CollectionId")).collect();
        cols.children.retain(|n| !matches!(n, Node::Element(e) if e.text_of("AirSync:CollectionId").is_some_and(|id| ids.contains(&id))));
        new.children_named("AirSync:Collection").for_each(|x| cols.push(x.clone()));
    }
    for name in ["AirSync:Wait", "AirSync:HeartbeatInterval", "AirSync:WindowSize"] {
        last.children.retain(|n| !matches!(n, Node::Element(e) if e.is(name)));
        if let Some(v) = d.child(name) {
            last.push(v.clone());
        }
    }
    last
}

pub async fn sync(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let store = &ctx.app.store;
    // Without a request, or with a part of one, the phone means the last one
    // it sent in full.
    let remembered = store.device_state(ctx.user.id, &ctx.device_id, "sync_request")?.unwrap_or_default();
    let last = || B64.decode(&remembered).ok().and_then(|b| Element::decode(&b).ok());
    let request = match doc {
        Some(d) if !d.has("AirSync:Partial") => Cow::Borrowed(d),
        _ => match (last(), doc) {
            (None, _) => return Ok(sync_status("13")),
            (Some(last), None) => Cow::Owned(last),
            (Some(last), Some(d)) => Cow::Owned(merged(last, d)),
        },
    };
    let default_window = request.text_of("AirSync:WindowSize").and_then(|w| w.trim().parse().ok()).map_or(100, window);
    let wait_secs: Option<u64> = request
        .text_of("AirSync:HeartbeatInterval")
        .and_then(|h| h.trim().parse().ok())
        .or_else(|| request.text_of("AirSync:Wait").and_then(|w| w.trim().parse::<u64>().ok()).map(|m| m.saturating_mul(60)));
    let limited = |status: &str, limit: String| Ok(wbxml(&Element::new("AirSync:Sync").with_text("AirSync:Status", status).with_text("AirSync:Limit", limit)));
    if let Some(w) = wait_secs
        && (w < 60 || w > ctx.app.cfg.activesync.max_heartbeat.max(60))
    {
        let limit = if w < 60 { 60 } else { ctx.app.cfg.activesync.max_heartbeat };
        return limited("14", if request.has("AirSync:Wait") { (limit / 60).to_string() } else { limit.to_string() });
    }
    let remember = || -> Result<()> {
        let kept = to_remember(&request);
        if kept != remembered { store.set_device_state(ctx.user.id, &ctx.device_id, "sync_request", &kept) } else { Ok(()) }
    };

    let Some(cols) = request.child("AirSync:Collections") else { return Ok(sync_status("4")) };
    let named: Vec<&Element> = cols.children_named("AirSync:Collection").collect();
    if named.len() > MOST_FOLDERS {
        return limited("15", MOST_FOLDERS.to_string());
    }
    if named.iter().filter_map(|c| c.child("AirSync:Commands")).map(|c| c.elements().count()).sum::<usize>() > MOST_COMMANDS {
        return Ok(sync_status("4"));
    }
    let mut wait = Wait::new(ctx, wait_secs.unwrap_or(0));
    let first = room();
    let mut pending: Vec<Pending> = Vec::new();
    let mut had_commands = false;
    let mut seen = HashSet::new();
    for c in named {
        let mut req = parse_collection(c, default_window);
        let folder = folder(ctx, &req.id)?;
        if let Some(f) = &folder {
            // Each folder once, however often it is named.
            if !seen.insert(f.id) {
                continue;
            }
            // A remembered request carries no sync key: the phone means its last one.
            if !c.has("AirSync:SyncKey")
                && let Some((k, _)) = store.latest_sync_key(ctx.user.id, &ctx.device_id, &f.id.to_string())?
            {
                req.key = k.to_string();
            }
        }
        had_commands |= req.commands.is_some();
        let mut p = Pending { req, folder, status: "1", responses: vec![], commands: vec![], more: false, from: SyncPoint::default(), point: SyncPoint::default(), force: false };
        let Some(f) = &p.folder else {
            p.status = "12";
            p.force = true;
            pending.push(p);
            continue;
        };
        let collection = f.id.to_string();
        if p.req.key == "0" {
            store.reset_sync(ctx.user.id, &ctx.device_id, Some(&collection))?;
            p.force = true;
            pending.push(p);
            continue;
        }
        let Some(from) = store.sync_key(ctx.user.id, &ctx.device_id, &collection, p.req.key.parse().unwrap_or(-1))? else {
            p.status = "3";
            p.force = true;
            pending.push(p);
            continue;
        };
        crate::blocking(|| apply_commands(ctx, f, &p.req, &first, &mut p.responses))?;
        p.force = p.req.commands.is_some();
        (p.from, p.point) = (from, from);
        // A phone that doesn't want to hear of changes now gets them later.
        if p.req.get_changes.unwrap_or(true) {
            (p.commands, p.more, p.point) = crate::blocking(|| collect(ctx, f, &p.req, from, &first))?;
        }
        pending.push(p);
    }

    let nothing = |pending: &[Pending]| pending.iter().all(|p| !p.force && p.commands.is_empty() && !p.more);
    if nothing(&pending) && !had_commands {
        let folders: HashSet<i64> = pending.iter().filter(|p| p.req.get_changes.unwrap_or(true)).filter_map(|p| p.folder.as_ref().map(|f| f.id)).collect();
        while wait_secs.is_some()
            && nothing(&pending)
            && let Some(hit) = wait.news(&folders).await
        {
            let room = room();
            for p in pending.iter_mut() {
                if let Some(f) = p.folder.as_ref().filter(|f| hit.contains(&f.id)) {
                    (p.commands, p.more, p.point) = crate::blocking(|| collect(ctx, f, &p.req, p.point, &room))?;
                }
            }
        }
        if nothing(&pending) {
            // The keys stay, but they stand for what has been looked at by
            // now. Something the phone's filter leaves out would else be news
            // for each of its next requests, which it then sends all the time.
            for p in &pending {
                if let (Some(f), Ok(key)) = (&p.folder, p.req.key.parse())
                    && p.point != p.from
                    && store.has_changes(f.id, p.from, Some(&ctx.writer))?
                {
                    store.save_sync_key(ctx.user.id, &ctx.device_id, &f.id.to_string(), key, p.point)?;
                }
            }
            remember()?;
            return Ok(empty());
        }
    }

    // There is something, but no memory for it at the moment. Told only that,
    // the phone would ask again at once.
    if !had_commands && pending.iter().all(|p| !p.force && p.commands.is_empty()) {
        return Ok(no_room());
    }
    let mut collections = Element::new("AirSync:Collections");
    for p in pending {
        let mut c = Element::new("AirSync:Collection");
        if ctx.version < 14.0
            && let Some(f) = &p.folder
        {
            c.push_text("AirSync:Class", class_name(f.class));
        }
        match &p.folder {
            Some(f) if p.status == "1" => {
                let new_key = p.req.key.parse::<i64>().unwrap_or(0) + 1;
                store.save_sync_key(ctx.user.id, &ctx.device_id, &f.id.to_string(), new_key, p.point)?;
                c.push_text("AirSync:SyncKey", new_key.to_string());
            }
            _ => c.push_text("AirSync:SyncKey", if p.status == "3" { "0".to_string() } else { p.req.key.clone() }),
        }
        c.push_text("AirSync:CollectionId", p.req.id.clone());
        c.push_text("AirSync:Status", p.status);
        if p.more {
            c.push(Element::new("AirSync:MoreAvailable"));
        }
        for (tag, list) in [("AirSync:Commands", p.commands), ("AirSync:Responses", p.responses)] {
            if !list.is_empty() {
                let mut all = Element::new(tag);
                list.into_iter().for_each(|x| all.push(x));
                c.push(all);
            }
        }
        collections.push(c);
    }
    remember()?;
    Ok(wbxml(&Element::new("AirSync:Sync").with(collections)))
}

// ------------------------------------------------------- GetItemEstimate

pub fn get_item_estimate(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let mut root = Element::new("GetItemEstimate:GetItemEstimate");
    let Some(cols) = doc.and_then(|d| d.child("GetItemEstimate:Collections")) else {
        return Ok(wbxml(&root.with(Element::new("GetItemEstimate:Response").with_text("GetItemEstimate:Status", "2"))));
    };
    if cols.elements().count() > MOST_FOLDERS {
        return Ok(wbxml(&root.with_text("GetItemEstimate:Status", "103")));
    }
    let store = &ctx.app.store;
    for c in cols.children_named("GetItemEstimate:Collection") {
        let id = c.text_of("GetItemEstimate:CollectionId").unwrap_or_default();
        let key = c.text_of("AirSync:SyncKey").unwrap_or_else(|| "0".into());
        let filter: u8 = c.child("AirSync:Options").and_then(|o| o.text_of("AirSync:FilterType")).and_then(|f| f.trim().parse().ok()).unwrap_or(0);
        let mut resp = Element::new("GetItemEstimate:Response");
        let Some(f) = folder(ctx, &id)? else {
            resp.push_text("GetItemEstimate:Status", "2");
            root.push(resp);
            continue;
        };
        let from = if key.trim() == "0" { Some(SyncPoint::default()) } else { store.sync_key(ctx.user.id, &ctx.device_id, &f.id.to_string(), key.trim().parse().unwrap_or(-1))? };
        let Some(from) = from else {
            resp.push_text("GetItemEstimate:Status", "4");
            root.push(resp);
            continue;
        };
        let estimate = store.count_changes(&f, from, Interest { not_by: Some(&ctx.writer), since: filter_cutoff(filter) })?;
        resp.push_text("GetItemEstimate:Status", "1");
        resp.push(Element::new("GetItemEstimate:Collection").with_text("GetItemEstimate:CollectionId", id).with_text("GetItemEstimate:Estimate", estimate.to_string()));
        root.push(resp);
    }
    Ok(wbxml(&root))
}

// ------------------------------------------------------------------ ping

fn ping_status(code: &str) -> Response {
    wbxml(&Element::new("Ping:Ping").with_text("Ping:Status", code))
}

pub async fn ping(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let store = &ctx.app.store;
    let max = ctx.app.cfg.activesync.max_heartbeat.max(60);
    // What the phone leaves out is as in its last request.
    let remembered = store.device_state(ctx.user.id, &ctx.device_id, "ping")?.unwrap_or_default();
    let last: Option<(u64, Vec<String>)> = serde_json::from_str(&remembered).ok();
    let (heartbeat, folders): (u64, Vec<String>) = match doc {
        Some(d) => {
            let hb = d.text_of("Ping:HeartbeatInterval").and_then(|h| h.trim().parse().ok());
            let ids: Vec<String> = d.child("Ping:Folders").map(|f| f.children_named("Ping:Folder").filter_map(|x| x.text_of("Ping:Id")).collect()).unwrap_or_default();
            let hb = hb.or(last.as_ref().map(|c| c.0)).unwrap_or(480);
            let ids = if ids.is_empty() { last.map(|c| c.1).unwrap_or_default() } else { ids };
            (hb, ids)
        }
        None => match last {
            Some(c) => c,
            None => return Ok(ping_status("3")),
        },
    };
    if heartbeat < 60 || heartbeat > max {
        return Ok(wbxml(&Element::new("Ping:Ping").with_text("Ping:Status", "5").with_text("Ping:HeartbeatInterval", if heartbeat < 60 { "60".to_string() } else { max.to_string() })));
    }
    if folders.is_empty() {
        return Ok(ping_status("3"));
    }
    if folders.len() > MOST_FOLDERS {
        return Ok(wbxml(&Element::new("Ping:Ping").with_text("Ping:Status", "6").with_text("Ping:MaxFolders", MOST_FOLDERS.to_string())));
    }
    let mut wait = Wait::new(ctx, heartbeat);
    let mut watched: HashMap<i64, Option<SyncPoint>> = HashMap::new();
    for id in &folders {
        let Some(f) = folder(ctx, id)? else {
            return Ok(ping_status("7"));
        };
        watched.insert(f.id, store.latest_sync_key(ctx.user.id, &ctx.device_id, &f.id.to_string())?.map(|(_, p)| p));
    }
    let mut ids: Vec<i64> = watched.keys().copied().collect();
    ids.sort_unstable();
    let kept = serde_json::to_string(&(heartbeat, ids.iter().map(i64::to_string).collect::<Vec<_>>()))?;
    if kept != remembered {
        store.set_device_state(ctx.user.id, &ctx.device_id, "ping", &kept)?;
    }
    // Whether there is something to fetch: always for one never fetched.
    let changed = |id: i64| match watched[&id] {
        Some(known) => store.has_changes(id, known, Some(&ctx.writer)),
        None => Ok(true),
    };
    let mut hit = Vec::new();
    for id in &ids {
        if changed(*id)? {
            hit.push(*id);
        }
    }
    let all: HashSet<i64> = ids.into_iter().collect();
    while hit.is_empty()
        && let Some(news) = wait.news(&all).await
    {
        for id in news {
            // It can have been deleted.
            if store.folder(id)?.is_none() {
                return Ok(ping_status("7"));
            }
            if changed(id)? {
                hit.push(id);
            }
        }
    }
    if hit.is_empty() {
        debug!(device = %ctx.device_id, "ping expired");
        return Ok(ping_status("1"));
    }
    let mut list = Element::new("Ping:Folders");
    for id in hit {
        list.push_text("Ping:Folder", id.to_string());
    }
    Ok(wbxml(&Element::new("Ping:Ping").with_text("Ping:Status", "2").with(list)))
}
