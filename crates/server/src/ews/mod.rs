//! Exchange Web Services (SOAP) for mail, calendars, contacts and tasks.
//!
//! Ids are opaque strings: `F.<folder>`, `I.<item>`, `O.<item>.<original
//! start>` for occurrences of a series and `A.<item>.<index>` for
//! attachments. Change keys carry the modseq of the object.

mod items;
mod misc;
pub(crate) mod read;
pub(crate) mod write;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono_tz::Tz;
use tracing::{debug, warn};

use crate::app::Shared;
use crate::auth::Standing;
use crate::http::Room;
use crate::model::{FolderClass, Person, default_tz};
use crate::store::{Folder, User};
use crate::tzinfo;
use crate::xml::{Node, escape};

pub const NS_T: &str = "http://schemas.microsoft.com/exchange/services/2006/types";
pub const NS_M: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";

pub struct Ctx {
    pub app: Shared,
    /// Authenticated user.
    pub user: User,
    /// Time zone for times without offset (TimeZoneContext header).
    pub tz: Tz,
    pub version: String,
    /// How much the request may still read, and be told.
    pub room: Room,
    /// What the sign-in rests on, for connections that wait for news.
    standing: Option<Standing>,
    known: Known,
}

/// What was looked up for a request. It can name the same folder, or items
/// of the same mailbox, thousands of times.
#[derive(Default)]
struct Known {
    trees: Mutex<HashMap<i64, Arc<Tree>>>,
    owners: Mutex<HashMap<i64, Arc<Owner>>>,
    counts: Mutex<HashMap<i64, (i64, i64)>>,
    sizes: Mutex<HashMap<i64, i64>>,
}

/// The folders of a mailbox, in the order of their ids.
pub struct Tree {
    folders: Vec<Folder>,
    children: HashMap<i64, Vec<usize>>,
}

impl Tree {
    /// What is in a folder (`deep`: also further down), without the root.
    pub fn below(&self, folder: i64, deep: bool) -> Vec<&Folder> {
        let mut found: Vec<usize> = self.children.get(&folder).cloned().unwrap_or_default();
        let mut at = 0;
        while deep && at < found.len() {
            found.extend(self.children.get(&self.folders[found[at]].id).into_iter().flatten());
            at += 1;
        }
        found.sort_unstable();
        found.into_iter().map(|i| &self.folders[i]).collect()
    }

    pub fn children(&self, folder: i64) -> usize {
        self.children.get(&folder).map_or(0, Vec::len)
    }
}

/// Whose a mailbox is.
#[derive(Default)]
pub struct Owner {
    pub person: Person,
    /// What they can send from.
    pub addresses: Vec<String>,
}

impl Owner {
    pub fn is(&self, email: &str) -> bool {
        self.addresses.iter().any(|a| a.eq_ignore_ascii_case(email))
    }
}

fn once<T: Clone>(known: &Mutex<HashMap<i64, T>>, id: i64, look: impl FnOnce() -> anyhow::Result<T>) -> EwsResult<T> {
    if let Some(v) = known.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
        return Ok(v.clone());
    }
    let v = look()?;
    known.lock().unwrap_or_else(|e| e.into_inner()).insert(id, v.clone());
    Ok(v)
}

impl Ctx {
    pub fn tree(&self, mailbox: i64) -> EwsResult<Arc<Tree>> {
        once(&self.known.trees, mailbox, || {
            let mut folders = self.app.store.folders(mailbox)?;
            folders.sort_by_key(|f| f.id);
            let mut children: HashMap<i64, Vec<usize>> = HashMap::new();
            for (at, f) in folders.iter().enumerate() {
                if let Some(p) = f.parent_id {
                    children.entry(p).or_default().push(at);
                }
            }
            Ok(Arc::new(Tree { folders, children }))
        })
    }

    pub fn owner(&self, mailbox: i64) -> EwsResult<Arc<Owner>> {
        once(&self.known.owners, mailbox, || {
            let person = self.app.store.user(mailbox)?.map(|u| u.person()).unwrap_or_default();
            Ok(Arc::new(Owner { person, addresses: self.app.store.send_as_addresses(mailbox)? }))
        })
    }

    /// How many items a folder has, and how many of them are unread.
    pub fn count(&self, folder: i64) -> EwsResult<(i64, i64)> {
        once(&self.known.counts, folder, || self.app.store.unread_count(folder))
    }

    pub fn size(&self, folder: i64) -> EwsResult<i64> {
        once(&self.known.sizes, folder, || self.app.store.folder_size(folder))
    }

    /// Whether a connection that waits for news may go on: meanwhile the
    /// password can have been changed, or access to the mailbox withdrawn.
    fn may_go_on(&self, mailbox: i64) -> bool {
        self.standing.as_ref().is_none_or(|s| matches!(s.mailbox_user(&self.app.store), Ok(Some(_)))) && self.app.store.can_access(self.user.id, mailbox)
    }
}

/// How much one request reads and is told.
fn room() -> Room {
    if cfg!(test) { Room::new(4 << 20, 200_000) } else { Room::new(400 << 20, 64 << 20) }
}

/// The most things one request can name in a list. (Exchange has a limit of
/// a thousand for most.)
const MOST_ENTRIES: usize = 5_000;

/// The most elements and attributes a request consists of.
const MOST_ELEMENTS: usize = 250_000;

/// Error of a single response message.
#[derive(Debug, Clone)]
pub struct EwsError {
    pub code: &'static str,
    pub message: String,
}

impl EwsError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        EwsError { code, message: message.into() }
    }

    pub fn not_found() -> Self {
        Self::new("ErrorItemNotFound", "The specified object was not found in the store.")
    }

    pub fn folder_not_found() -> Self {
        Self::new("ErrorFolderNotFound", "The specified folder could not be found in the store.")
    }

    pub fn denied() -> Self {
        Self::new("ErrorAccessDenied", "Access is denied. Check credentials and try again.")
    }

    /// Refused with `code` and the reason, or something went wrong here.
    pub fn refused(code: &'static str, e: anyhow::Error) -> Self {
        match crate::webmail::for_people(&e) {
            Some(why) => Self::new(code, why),
            None => e.into(),
        }
    }

    /// The request has read or been told as much as one can: programs ask
    /// for the rest again.
    pub fn busy() -> Self {
        Self::new("ErrorServerBusy", "The server cannot service this request right now. Try again later.")
    }

    pub fn is_busy(&self) -> bool {
        self.code == "ErrorServerBusy"
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("ErrorInvalidRequest", message)
    }
}

/// Something went wrong here. What it was is in the log, and no business of
/// the client's.
impl From<anyhow::Error> for EwsError {
    fn from(e: anyhow::Error) -> Self {
        warn!("EWS internal error: {e:#}");
        EwsError::new("ErrorInternalServerError", "An internal server error occurred. The operation failed.")
    }
}

pub type EwsResult<T> = Result<T, EwsError>;

/// One `<m:XxxResponseMessage>`.
pub fn message(name: &str, result: EwsResult<String>) -> String {
    match result {
        Ok(inner) => format!(r#"<m:{name}ResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>{inner}</m:{name}ResponseMessage>"#),
        Err(e) => format!(
            r#"<m:{name}ResponseMessage ResponseClass="Error"><m:MessageText>{}</m:MessageText><m:ResponseCode>{}</m:ResponseCode><m:DescriptiveLinkKey>0</m:DescriptiveLinkKey>{}</m:{name}ResponseMessage>"#,
            escape(&e.message),
            e.code,
            if e.is_busy() { r#"<m:MessageXml><t:Value Name="BackOffMilliseconds">1000</t:Value></m:MessageXml>"# } else { "" }
        ),
    }
}

/// The answers for a list of things, one after the other, as long as the
/// request has room for more.
pub fn each<'a, T: 'a>(ctx: &Ctx, name: &str, list: impl IntoIterator<Item = &'a T>, mut answer: impl FnMut(&'a T) -> EwsResult<String>) -> String {
    list.into_iter().map(|x| message(name, if ctx.room.is_left() { answer(x) } else { Err(EwsError::busy()) })).collect()
}

/// `<m:XxxResponse><m:ResponseMessages>…</m:ResponseMessages></m:XxxResponse>`
pub fn wrap(name: &str, messages: &str) -> String {
    format!(r#"<m:{name}Response xmlns:m="{NS_M}" xmlns:t="{NS_T}"><m:ResponseMessages>{messages}</m:ResponseMessages></m:{name}Response>"#)
}

pub fn envelope(body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Header><h:ServerVersionInfo MajorVersion="15" MinorVersion="1" MajorBuildNumber="2507" MinorBuildNumber="6" Version="V2017_07_11" xmlns:h="{NS_T}" xmlns="{NS_T}"/></s:Header><s:Body xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">{body}</s:Body></s:Envelope>"#
    )
}

fn soap_response(body: String) -> Response {
    let mut r = (StatusCode::OK, envelope(&body)).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/xml; charset=utf-8"));
    r
}

pub fn fault(code: &str, text: &str) -> Response {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode xmlns:a="{NS_T}">a:{code}</faultcode><faultstring xml:lang="en-US">{}</faultstring><detail><e:ResponseCode xmlns:e="{NS_M}">{code}</e:ResponseCode><e:Message xmlns:e="{NS_M}">{}</e:Message></detail></s:Fault></s:Body></s:Envelope>"#,
        escape(text),
        escape(text)
    );
    let mut r = (StatusCode::INTERNAL_SERVER_ERROR, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/xml; charset=utf-8"));
    r
}

/// Whether some list in a request is longer than it may be.
fn too_long(n: &Node) -> bool {
    n.children.len() > MOST_ENTRIES || n.children.iter().any(too_long)
}

pub async fn handle(app: Shared, user: User, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Response {
    let text = String::from_utf8_lossy(&body);
    let doc = match Node::parse_within(&text, MOST_ELEMENTS) {
        Ok(d) => d,
        Err(e) => return fault("ErrorSchemaValidation", &format!("The request is not valid XML: {e}")),
    };
    let Some(op) = doc.find("Body").and_then(|b| b.children.first()) else {
        return fault("ErrorInvalidRequest", "The request has no SOAP body.");
    };
    if too_long(op) {
        return fault("ErrorInvalidRequest", &format!("A request can name at most {MOST_ENTRIES} things at once."));
    }
    let header = doc.find("Header");
    let tz = header
        .and_then(|h| h.find("TimeZoneDefinition"))
        .and_then(|d| d.attr("Id"))
        .and_then(tzinfo::from_windows_name)
        .or_else(|| app.store.settings(user.id).ok().and_then(|s| s.time_zone).and_then(|t| t.parse().ok()))
        .unwrap_or_else(default_tz);
    let version = header.and_then(|h| h.find("RequestServerVersion")).and_then(|v| v.attr("Version")).unwrap_or("Exchange2013_SP1").to_string();
    crate::calendar_mirror::mirror_soon(&app, &user).await;
    let password = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(crate::auth::parse_basic).map(|(_, p)| p);
    let standing = match password.filter(|_| op.name == "GetStreamingEvents").map(|p| Standing::of_password(&app.store, &user, &p, Some(ip))).transpose() {
        Ok(standing) => standing,
        Err(e) => return crate::http::not_checked(&e),
    };
    let ctx = Ctx { app, user, tz, version, room: room(), standing, known: Known::default() };
    debug!(op = %op.name, user = %ctx.user.email, "EWS request");
    if op.name == "GetStreamingEvents" {
        return misc::get_streaming_events(ctx, op).await;
    }
    let result = match op.name.as_str() {
        "GetFolder" => items::get_folder(&ctx, op),
        "FindFolder" => items::find_folder(&ctx, op),
        "CreateFolder" => items::create_folder(&ctx, op),
        "DeleteFolder" => items::delete_folder(&ctx, op),
        "UpdateFolder" => items::update_folder(&ctx, op),
        "MoveFolder" => items::move_folder(&ctx, op),
        "EmptyFolder" => items::empty_folder(&ctx, op),
        "SyncFolderHierarchy" => items::sync_folder_hierarchy(&ctx, op),
        "SyncFolderItems" => items::sync_folder_items(&ctx, op),
        "FindItem" => items::find_item(&ctx, op),
        "GetItem" => items::get_item(&ctx, op),
        "CreateItem" => items::create_item(&ctx, op).await,
        "UpdateItem" => items::update_item(&ctx, op).await,
        "DeleteItem" => items::delete_item(&ctx, op).await,
        "MoveItem" => items::move_or_copy(&ctx, op, false),
        "CopyItem" => items::move_or_copy(&ctx, op, true),
        "MarkAsJunk" => items::mark_as_junk(&ctx, op),
        "SendItem" => items::send_item(&ctx, op).await,
        "MarkAllItemsAsRead" => items::mark_all_read(&ctx, op),
        "GetAttachment" => misc::get_attachment(&ctx, op),
        "CreateAttachment" => misc::create_attachment(&ctx, op).await,
        "DeleteAttachment" => misc::delete_attachment(&ctx, op),
        "ResolveNames" => misc::resolve_names(&ctx, op),
        "ExpandDL" => Ok(wrap("ExpandDL", &message("ExpandDL", Err(EwsError::new("ErrorNameResolutionNoResults", "No results were found."))))),
        "GetUserOofSettingsRequest" => misc::get_oof(&ctx, op),
        "SetUserOofSettingsRequest" => misc::set_oof(&ctx, op),
        "GetUserAvailabilityRequest" => misc::availability(&ctx, op),
        "GetRoomLists" => misc::room_lists(&ctx),
        "GetRooms" => misc::rooms(&ctx, op),
        "Subscribe" => misc::subscribe(&ctx, op),
        "Unsubscribe" => misc::unsubscribe(&ctx, op),
        "GetEvents" => misc::get_events(&ctx, op),
        "GetServerTimeZones" => misc::server_time_zones(),
        "ConvertId" => misc::convert_id(op),
        "GetInboxRules" => misc::get_inbox_rules(&ctx),
        "UpdateInboxRules" | "SetInboxRules" => misc::update_inbox_rules(&ctx, op),
        "GetUserConfiguration" => misc::get_user_configuration(&ctx, op),
        "CreateUserConfiguration" => misc::write_user_configuration(&ctx, op, "Create"),
        "UpdateUserConfiguration" => misc::write_user_configuration(&ctx, op, "Update"),
        "DeleteUserConfiguration" => misc::write_user_configuration(&ctx, op, "Delete"),
        "GetMailTips" => misc::mail_tips(&ctx, op),
        other => {
            warn!(op = other, "unsupported EWS operation");
            return fault("ErrorInvalidRequest", &format!("The operation {other} is not supported by this server."));
        }
    };
    match result {
        Ok(body) => soap_response(body),
        Err(e) => fault(e.code, &e.message),
    }
}

// --------------------------------------------------------------------- ids

pub fn folder_id(f: &Folder) -> String {
    format!(r#"<t:FolderId Id="F.{}" ChangeKey="C{}"/>"#, f.id, f.modseq)
}

pub fn item_id_xml(id: i64, modseq: i64) -> String {
    format!(r#"<t:ItemId Id="I.{id}" ChangeKey="C{modseq}"/>"#)
}

/// Which object an item id names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemRef {
    Item(i64),
    Occurrence(i64, i64),
}

impl ItemRef {
    pub fn item(self) -> i64 {
        match self {
            ItemRef::Item(i) | ItemRef::Occurrence(i, _) => i,
        }
    }
}

pub fn parse_item_id(id: &str) -> Option<ItemRef> {
    let mut parts = id.split('.');
    match (parts.next()?, parts.next(), parts.next()) {
        ("I", Some(i), None) => i.parse().ok().map(ItemRef::Item),
        ("O", Some(i), Some(t)) => Some(ItemRef::Occurrence(i.parse().ok()?, t.parse().ok()?)),
        _ => None,
    }
}

/// Item reference from `ItemId`, `OccurrenceItemId` or `RecurringMasterItemId`.
pub fn item_ref(ctx: &Ctx, n: &Node) -> EwsResult<ItemRef> {
    match n.name.as_str() {
        "ItemId" | "ReferenceItemId" | "ParentItemId" => n.attr("Id").and_then(parse_item_id).ok_or_else(EwsError::not_found),
        "RecurringMasterItemId" => {
            let r = n.attr("OccurrenceId").and_then(parse_item_id).ok_or_else(EwsError::not_found)?;
            Ok(ItemRef::Item(r.item()))
        }
        "OccurrenceItemId" => {
            let master = n.attr("RecurringMasterId").and_then(parse_item_id).ok_or_else(EwsError::not_found)?.item();
            let index: u64 = n.attr("InstanceIndex").and_then(|i| i.parse().ok()).filter(|i| *i >= 1).ok_or_else(EwsError::not_found)?;
            let e = load_item(ctx, ItemRef::Item(master))?.event().ok_or_else(EwsError::not_found)?;
            // Deleted ones count too.
            let start = e.nth_start(index - 1).ok_or_else(|| EwsError::new("ErrorCalendarOccurrenceIndexIsOutOfRecurrenceRange", "The occurrence index is out of range."))?;
            if e.occurrence(start).is_none() {
                return Err(EwsError::new("ErrorCalendarOccurrenceIsDeletedFromRecurrence", "The occurrence was deleted."));
            }
            Ok(ItemRef::Occurrence(master, start))
        }
        _ => Err(EwsError::new("ErrorInvalidIdMalformed", "Id is malformed.")),
    }
}

/// Load an item the user may access.
pub fn load_item(ctx: &Ctx, r: ItemRef) -> EwsResult<crate::store::Item> {
    let item = ctx.app.store.item(r.item())?.ok_or_else(EwsError::not_found)?;
    if !ctx.app.store.can_access(ctx.user.id, item.user_id) {
        return Err(EwsError::denied());
    }
    Ok(item)
}

/// Mailbox owner named in a `Mailbox` element (shared mailboxes), else the user.
fn mailbox_owner(ctx: &Ctx, n: &Node) -> EwsResult<i64> {
    let Some(addr) = n.child("Mailbox").and_then(|m| m.text_of("EmailAddress")) else { return Ok(ctx.user.id) };
    let (owner, _) = ctx.app.store.resolve_address(addr)?.ok_or_else(|| EwsError::new("ErrorNonExistentMailbox", format!("No mailbox with such guid. ({addr})")))?;
    if !ctx.app.store.can_access(ctx.user.id, owner) {
        return Err(EwsError::new("ErrorAccessDenied", "The account does not have permission to access the mailbox."));
    }
    Ok(owner)
}

/// Folder from `FolderId` or `DistinguishedFolderId`.
pub fn resolve_folder(ctx: &Ctx, n: &Node) -> EwsResult<Folder> {
    match n.name.as_str() {
        "FolderId" => {
            let id: i64 = n.attr("Id").and_then(|i| i.strip_prefix("F.")).and_then(|i| i.parse().ok()).ok_or_else(EwsError::folder_not_found)?;
            let f = ctx.app.store.folder(id)?.ok_or_else(EwsError::folder_not_found)?;
            if !ctx.app.store.can_access(ctx.user.id, f.user_id) {
                return Err(EwsError::denied());
            }
            Ok(f)
        }
        "DistinguishedFolderId" => {
            let owner = mailbox_owner(ctx, n)?;
            let name = n.attr("Id").unwrap_or_default().to_ascii_lowercase();
            let role = match name.as_str() {
                "root" | "msgfolderroot" | "publicfoldersroot" => "msgfolderroot",
                "inbox" | "drafts" | "sentitems" | "deleteditems" | "junkemail" | "outbox" | "calendar" | "contacts" | "tasks" | "notes" | "archive" => name.as_str(),
                _ => return Err(EwsError::folder_not_found()),
            };
            ctx.app.store.folder_by_role(owner, role)?.ok_or_else(EwsError::folder_not_found)
        }
        _ => Err(EwsError::folder_not_found()),
    }
}

/// First folder reference inside `n` (e.g. `ParentFolderId`, `SavedItemFolderId`).
pub fn folder_in(ctx: &Ctx, n: Option<&Node>) -> Option<EwsResult<Folder>> {
    let n = n?;
    let f = n.children.iter().find(|c| c.name == "FolderId" || c.name == "DistinguishedFolderId")?;
    Some(resolve_folder(ctx, f))
}

pub fn class_element(c: FolderClass) -> &'static str {
    match c {
        FolderClass::Calendar => "CalendarFolder",
        FolderClass::Contacts => "ContactsFolder",
        FolderClass::Tasks => "TasksFolder",
        FolderClass::Notes => "Folder",
        _ => "Folder",
    }
}

/// The extended properties there are: PR_MESSAGE_FLAGS and PR_MESSAGE_SIZE.
pub const MESSAGE_FLAGS: u32 = 0x0E07;
pub const MESSAGE_SIZE: u32 = 0x0E08;

/// The number of an extended property as it is written (`0x0E07`, `3591`).
pub fn property_tag(tag: &str) -> Option<u32> {
    let t = tag.trim().to_ascii_lowercase();
    match t.strip_prefix("0x") {
        Some(h) => u32::from_str_radix(h, 16).ok(),
        None => t.parse().ok(),
    }
}

/// An extended property that is asked for, as the client writes it.
#[derive(Debug, Clone)]
pub struct Extended {
    pub number: u32,
    pub tag: String,
    pub kind: String,
}

/// Requested shape of items or folders.
#[derive(Debug, Clone, Default)]
pub struct Shape {
    /// `IdOnly`, `Default` or `AllProperties`.
    pub base: String,
    /// The fields asked for by name, without what comes before the colon.
    fields: HashSet<String>,
    pub extended: Vec<Extended>,
    pub include_mime: bool,
    /// `Best`, `HTML` or `Text`.
    pub body_type: String,
}

impl Shape {
    pub fn parse(n: Option<&Node>) -> Shape {
        let Some(n) = n else { return Shape { base: "Default".into(), body_type: "Best".into(), ..Default::default() } };
        let mut s = Shape {
            base: n.text_of("BaseShape").unwrap_or("Default").to_string(),
            include_mime: n.text_of("IncludeMimeContent").is_some_and(|v| v.eq_ignore_ascii_case("true")),
            body_type: n.text_of("BodyType").unwrap_or("Best").to_string(),
            ..Default::default()
        };
        if let Some(props) = n.child("AdditionalProperties") {
            for p in &props.children {
                match p.name.as_str() {
                    "FieldURI" | "IndexedFieldURI" => {
                        if let Some(f) = p.attr("FieldURI") {
                            s.fields.insert(local(f).to_string());
                        }
                    }
                    "ExtendedFieldURI" => {
                        let tag = p.attr("PropertyTag").unwrap_or_default();
                        // Each once: they are written for every item.
                        if let Some(number) = property_tag(tag).filter(|n| [MESSAGE_FLAGS, MESSAGE_SIZE].contains(n) && !s.extended.iter().any(|x| x.number == *n)) {
                            s.extended.push(Extended { number, tag: tag.to_string(), kind: p.attr("PropertyType").unwrap_or("String").to_string() });
                        }
                    }
                    _ => {}
                }
            }
        }
        s
    }

    /// Whether a field (by FieldURI or local name) is part of the shape.
    pub fn wants(&self, uri: &str, default: bool) -> bool {
        match self.base.as_str() {
            "AllProperties" => true,
            "Default" if default => true,
            _ => self.names(uri),
        }
    }

    /// Whether a field is asked for by its name.
    pub fn names(&self, uri: &str) -> bool {
        self.fields.contains(local(uri))
    }
}

/// A FieldURI without its namespace.
fn local(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or(uri)
}

pub fn bool_str(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

/// Append `<t:Name>value</t:Name>`.
pub fn push(s: &mut String, name: &str, value: &str) {
    let _ = write!(s, "<t:{name}>{}</t:{name}>", escape(value));
}
