//! HTTP surface for collaborative documents: a REST API for managing documents
//! and sharing, and a WebSocket for real-time editing.
//!
//! Clients authenticate with the account (webmail session cookie, or HTTP Basic
//! for native clients such as the Ondura Mail app). The WebSocket carries the
//! document's current text on join and then a stream of operations; the server
//! reconciles concurrent edits (see `docstore::apply_op`) and fans the resulting
//! operations out to the other participants.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::app::Shared;
use crate::auth;
use crate::store::User;

// -------------------------------------------------------------- realtime hub

#[derive(Clone)]
enum Target {
    All,
    Others(u64),
    Only(u64),
}

#[derive(Clone)]
struct Frame {
    target: Target,
    text: Arc<str>,
}

struct Room {
    tx: broadcast::Sender<Frame>,
    participants: Mutex<HashMap<u64, (String, String)>>, // conn_id -> (name, color)
}

struct Hub {
    rooms: Mutex<HashMap<i64, Arc<Room>>>,
}

static HUB: LazyLock<Hub> = LazyLock::new(|| Hub { rooms: Mutex::new(HashMap::new()) });
static CONN_SEQ: AtomicU64 = AtomicU64::new(1);

impl Hub {
    fn room(&self, doc_id: i64) -> Arc<Room> {
        let mut rooms = self.rooms.lock().expect("hub");
        rooms
            .entry(doc_id)
            .or_insert_with(|| {
                let (tx, _) = broadcast::channel(1024);
                Arc::new(Room { tx, participants: Mutex::new(HashMap::new()) })
            })
            .clone()
    }

    /// Tell everyone in a document's room (if anyone is there) that something
    /// besides the text changed, without creating a room for nobody.
    fn notify(&self, doc_id: i64, kind: &str) {
        let room = self.rooms.lock().expect("hub").get(&doc_id).cloned();
        if let Some(room) = room {
            let _ = room.tx.send(Frame { target: Target::All, text: Arc::from(json!({ "type": kind }).to_string().as_str()) });
        }
    }

    fn drop_if_empty(&self, doc_id: i64) {
        let mut rooms = self.rooms.lock().expect("hub");
        if let Some(room) = rooms.get(&doc_id)
            && room.participants.lock().expect("participants").is_empty()
        {
            rooms.remove(&doc_id);
        }
    }
}

fn presence_frame(room: &Room) -> Frame {
    let parts = room.participants.lock().expect("participants");
    let users: Vec<Value> = parts.values().map(|(name, color)| json!({ "name": name, "color": color })).collect();
    Frame { target: Target::All, text: Arc::from(json!({ "type": "presence", "users": users }).to_string().as_str()) }
}

const PALETTE: [&str; 8] = ["#3b5bdb", "#2f9e44", "#e8590c", "#9c36b5", "#1098ad", "#c2255c", "#f08c00", "#495057"];

fn color_for(id: i64) -> String {
    PALETTE[(id.unsigned_abs() as usize) % PALETTE.len()].to_string()
}

// -------------------------------------------------------------- auth

fn collab_user(app: &Shared, headers: &HeaderMap, ip: std::net::IpAddr) -> Option<User> {
    if let Some(u) = crate::webmail::session_user(app, headers) {
        // As in the web app: first the second step the account has to have.
        return (!app.store.must_set_up_two_step(u.id)).then_some(u);
    }
    let auth_header = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())?;
    let (email, pass) = auth::parse_basic(auth_header)?;
    crate::blocking(|| auth::login_client(&app.store, &email, &pass, Some(ip))).inspect_err(|e| crate::audit::app_sign_in_failed(app, "Ondura app", &email, e, ip)).ok()
}

// -------------------------------------------------------------- WebSocket

#[derive(Deserialize)]
pub struct WsQuery {
    #[serde(default)]
    doc: i64,
    /// Optional share-link token; lets a guest (or any holder) join a document.
    #[serde(default)]
    link: Option<String>,
    /// A file or folder share link through which `doc` (a file opened in the
    /// browser) is reached.
    #[serde(default)]
    share: Option<String>,
}

/// Axum route handler for `GET /collab/ws?doc=<id>` or `?link=<token>`.
pub async fn ws_route(ws: WebSocketUpgrade, State(app): State<Shared>, peer: Option<axum::Extension<crate::http::Peer>>, headers: HeaderMap, Query(q): Query<WsQuery>) -> Response {
    if !app.collab_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    // A page of another origin may open a WebSocket anywhere, and the
    // browser sends the session cookie along when that page is on the same
    // site (another port or sub-domain of the server's). Nothing else would
    // keep it from reading and changing the reader's documents.
    if !crate::http::origin_ok(&headers) {
        return (StatusCode::FORBIDDEN, "Not from this page").into_response();
    }
    let ip = crate::http::client_ip(&app, peer.map_or(std::net::IpAddr::from([127, 0, 0, 1]), |p| p.0.0), &headers);
    let entry = Entry { app, headers, ip, q };
    let seat = match entry.seat() {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    // Bound per-message memory: operations are small; a 1 MiB cap still allows a
    // large paste but stops a hostile client allocating huge frames.
    ws.max_message_size(1 << 20).max_frame_size(1 << 20).on_upgrade(move |socket| handle_socket(entry, seat, socket))
}

/// How often an open document asks again whether its reader may still be there.
const RECHECK: std::time::Duration = auth::Standing::RECHECK;

/// Who has a document open, and what they may do there.
struct Seat {
    doc_id: i64,
    write: bool,
    author_id: i64,
    name: String,
    color: String,
}

/// What a document was opened with. A document stays open for hours, so this
/// is looked at again in between: a revoked link, a share taken back or an
/// ended session closes it.
struct Entry {
    app: Shared,
    headers: HeaderMap,
    ip: std::net::IpAddr,
    q: WsQuery,
}

impl Entry {
    /// Resolve the document, the write permission, and the author identity from
    /// either a signed-in user's access or a share link (which guests may use).
    fn seat(&self) -> Result<Seat, (StatusCode, &'static str)> {
        let Entry { app, headers, ip, q } = self;
        let user = collab_user(app, headers, *ip);
        let seat = |doc_id: i64, write: bool, u: &User| Seat { doc_id, write, author_id: u.id, name: display_name(u), color: color_for(u.id) };
        // A guest joins with the link's permission under a guest identity.
        let guest = |doc_id: i64, write: bool, token: &str| Seat { doc_id, write, author_id: 0, name: guest_name(token), color: guest_color(token) };
        // A signed-in user keeps their own (possibly higher) access.
        let own_write = |u: &User, doc_id: i64| app.store.doc_access(u.id, doc_id).ok().flatten().is_some_and(|a| a.write);
        if let Some(token) = q.link.as_deref() {
            let Some((doc_id, link_write)) = opened_by_link(app, token) else {
                return Err((StatusCode::NOT_FOUND, "Invalid or revoked link"));
            };
            return Ok(match &user {
                Some(u) => seat(doc_id, link_write || own_write(u, doc_id), u),
                None => guest(doc_id, link_write, token),
            });
        }
        if let Some(token) = q.share.as_deref() {
            // A file opened through a share link: the link must reach it (and be
            // unlocked, for a link with a password).
            let item = app.store.office_item_for_doc(q.doc).ok().flatten();
            let access = item.filter(|_| crate::webmail::drive_api::link_unlocked(app, token, headers)).and_then(|i| crate::webmail::drive_api::link_file_access(app, token, i));
            let Some((link_write, _)) = access else {
                return Err((StatusCode::NOT_FOUND, "Invalid or revoked link"));
            };
            return Ok(match &user {
                Some(u) => seat(q.doc, link_write || own_write(u, q.doc), u),
                None => guest(q.doc, link_write, token),
            });
        }
        let Some(u) = &user else {
            return Err((StatusCode::UNAUTHORIZED, "Not signed in"));
        };
        match app.store.doc_access(u.id, q.doc) {
            Ok(Some(a)) => Ok(seat(q.doc, a.write, u)),
            _ => Err((StatusCode::NOT_FOUND, "No such document")),
        }
    }
}

/// The document a share link opens, and whether it may be changed through it.
/// The organisation's rules for public links count here as for links in Files:
/// nothing opens while links are turned off, nor does a document in the
/// recycle bin or one labelled to stay inside. What can't be looked up right
/// now doesn't open either.
pub(crate) fn opened_by_link(app: &Shared, token: &str) -> Option<(i64, bool)> {
    if !app.link_policy().enabled {
        return None;
    }
    let (doc, write) = app.store.link(token).ok()??;
    if let Some(item) = app.store.drive_item_for_doc(doc).ok()?
        && (app.store.is_trashed(item.id).ok()? || app.store.kept_inside(item.id).ok()?.is_some())
    {
        return None;
    }
    Some((doc, write))
}

fn display_name(u: &User) -> String {
    if u.name.trim().is_empty() { u.email.clone() } else { u.name.clone() }
}

fn guest_name(token: &str) -> String {
    // A short, stable label per link so two guests on the same link are distinct
    // enough without exposing anything.
    let n = token.bytes().map(|b| b as u32).sum::<u32>() % 1000;
    format!("Gast {n}")
}

fn guest_color(token: &str) -> String {
    let sum: usize = token.bytes().map(|b| b as usize).sum();
    PALETTE[sum % PALETTE.len()].to_string()
}

async fn handle_socket(entry: Entry, seat: Seat, socket: WebSocket) {
    let app = entry.app.clone();
    let Seat { doc_id, write: mut can_write, author_id, name, color } = seat;
    let conn_id = CONN_SEQ.fetch_add(1, Ordering::Relaxed);
    let room = HUB.room(doc_id);
    let mut rx = room.tx.subscribe();

    let (mut sender, mut receiver) = socket.split();

    // Send the current document state before anything else.
    let init = match app.store.doc(doc_id) {
        Ok(Some(d)) => json!({ "type": "init", "rev": d.revision, "content": d.content, "write": can_write, "name": name, "color": color }),
        _ => {
            let _ = sender.send(Message::Text(json!({ "type": "error", "message": "document not found" }).to_string().into())).await;
            return;
        }
    };
    if sender.send(Message::Text(init.to_string().into())).await.is_err() {
        return;
    }

    // Register and announce presence.
    room.participants.lock().expect("participants").insert(conn_id, (name.clone(), color.clone()));
    let _ = room.tx.send(presence_frame(&room));

    // Forward room frames to this socket.
    let forward_room = room.clone();
    let mut forward = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let deliver = match frame.target {
                        Target::All => true,
                        Target::Others(src) => src != conn_id,
                        Target::Only(c) => c == conn_id,
                    };
                    if deliver && sender.send(Message::Text(frame.text.as_ref().to_string().into())).await.is_err() {
                        break;
                    }
                }
                // The client fell too far behind and missed broadcasts; tell it to
                // reload so it does not diverge, instead of dropping it.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let reset = json!({ "type": "reset" }).to_string();
                    if sender.send(Message::Text(reset.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        let _ = forward_room; // keep the room alive for the task's lifetime
    });

    // Read client messages until the socket closes.
    let mut recheck = tokio::time::interval(RECHECK);
    recheck.tick().await;
    loop {
        tokio::select! {
            _ = recheck.tick() => match entry.seat() {
                Ok(s) if s.doc_id == doc_id => can_write = s.write,
                _ => break,
            },
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => handle_client_frame(&app, &room, conn_id, author_id, doc_id, can_write, &name, &color, t.as_str()),
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            _ = &mut forward => break,
        }
    }

    forward.abort();
    room.participants.lock().expect("participants").remove(&conn_id);
    let _ = room.tx.send(presence_frame(&room));
    HUB.drop_if_empty(doc_id);
}

/// Replace a document's text from outside the editor (a page changed in a
/// mail app) as one edit: stored like any other and sent to everyone who has
/// the document open.
pub fn replace_text(store: &crate::store::Store, doc_id: i64, user_id: i64, by: &str, text: &str) -> anyhow::Result<()> {
    use crate::collab::ot::to_u16;
    let Some(doc) = store.doc(doc_id)? else { anyhow::bail!("no such document") };
    if doc.content == text {
        return Ok(());
    }
    let (old, new) = (to_u16(&doc.content), to_u16(text));
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let mut op = Vec::new();
    if prefix > 0 {
        op.push(json!(prefix));
    }
    if old.len() - prefix - suffix > 0 {
        op.push(json!(-((old.len() - prefix - suffix) as i64)));
    }
    if new.len() - prefix - suffix > 0 {
        op.push(json!(crate::collab::ot::from_u16(&new[prefix..new.len() - suffix])));
    }
    if suffix > 0 {
        op.push(json!(suffix));
    }
    let (rev, transformed) = store.apply_op(doc_id, user_id, doc.revision, &Value::Array(op))?;
    let room = HUB.rooms.lock().expect("hub").get(&doc_id).cloned();
    if let Some(room) = room {
        let frame = json!({ "type": "op", "rev": rev, "op": transformed, "by": by });
        let _ = room.tx.send(Frame { target: Target::All, text: Arc::from(frame.to_string().as_str()) });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_client_frame(app: &Shared, room: &Room, conn_id: u64, author_id: i64, doc_id: i64, can_write: bool, name: &str, color: &str, text: &str) {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("op") => {
            if !can_write {
                let _ = room.tx.send(Frame { target: Target::Only(conn_id), text: Arc::from(json!({ "type": "error", "message": "read-only" }).to_string().as_str()) });
                return;
            }
            let base = v.get("rev").and_then(|r| r.as_i64()).unwrap_or(-1);
            let op = v.get("op").cloned().unwrap_or(Value::Null);
            match app.store.apply_op(doc_id, author_id, base, &op) {
                Ok((rev, transformed)) => {
                    // Acknowledge to the sender with the committed (transformed) op.
                    let ack = json!({ "type": "ack", "rev": rev, "op": transformed });
                    let _ = room.tx.send(Frame { target: Target::Only(conn_id), text: Arc::from(ack.to_string().as_str()) });
                    // Broadcast to the other participants.
                    let frame = json!({ "type": "op", "rev": rev, "op": transformed, "by": name });
                    let _ = room.tx.send(Frame { target: Target::Others(conn_id), text: Arc::from(frame.to_string().as_str()) });
                }
                Err(e) => {
                    let _ = room.tx.send(Frame { target: Target::Only(conn_id), text: Arc::from(json!({ "type": "error", "message": e.to_string(), "rev": app.store.doc(doc_id).ok().flatten().map(|d| d.revision) }).to_string().as_str()) });
                }
            }
        }
        Some("cursor") => {
            let frame = json!({ "type": "cursor", "by": conn_id, "name": name, "color": color, "pos": v.get("pos"), "anchor": v.get("anchor") });
            let _ = room.tx.send(Frame { target: Target::Others(conn_id), text: Arc::from(frame.to_string().as_str()) });
        }
        _ => {}
    }
}

// -------------------------------------------------------------- REST API

pub async fn handle(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: std::net::IpAddr) -> Response {
    if !app.collab_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let api = path.trim_start_matches("/collab/api");
    // Public: resolve a share link so a guest can open the document without an
    // account. Returns only the title and whether the link grants editing.
    if method == Method::GET {
        let seg: Vec<&str> = api.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        if let ["link", token] = seg.as_slice() {
            return match opened_by_link(&app, token) {
                Some((doc_id, can_write)) => {
                    let title = app.store.doc(doc_id).ok().flatten().map(|d| d.name).unwrap_or_default();
                    axum::Json(json!({ "docId": doc_id, "title": title, "canWrite": can_write })).into_response()
                }
                None => (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "Invalid or revoked link" }))).into_response(),
            };
        }
    }
    if method != Method::GET && (headers.get("X-Ondura-Collab").is_none() || !crate::http::origin_ok(headers)) {
        return (StatusCode::FORBIDDEN, "missing request header").into_response();
    }
    // Rendering the Markdown preview needs no stored data: signed-in users and
    // holders of a valid share link may use it.
    if method == Method::POST && api.trim_matches('/') == "render" {
        let link = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "link").map(|(_, t)| t).filter(|t| opened_by_link(&app, t).is_some());
        if link.is_none() && collab_user(&app, headers, ip).is_none() {
            return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "Not signed in" }))).into_response();
        }
        return render(&body, link);
    }
    let Some(user) = collab_user(&app, headers, ip) else {
        return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "Not signed in" }))).into_response();
    };
    if method == Method::GET {
        let seg: Vec<&str> = api.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        if let ["docs", id, "export"] = seg.as_slice() {
            return export(&app, &user, id, query);
        }
    }
    let r = route(&app, &user, &method, api, query, &body);
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err((code, msg)) => (code, axum::Json(json!({ "error": msg }))).into_response(),
    }
}

type ApiResult = Result<Value, (StatusCode, String)>;

fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, (StatusCode, String)> {
    serde_json::from_slice(body).map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid request: {e}")))
}

fn route(app: &Shared, user: &User, method: &Method, api: &str, _query: &str, body: &Bytes) -> ApiResult {
    let seg: Vec<&str> = api.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    match (method, seg.as_slice()) {
        // Documents live only in the cloud now; they are created via
        // /mail/api/cloud/doc and opened here by id. There is no standalone
        // list or create endpoint.
        (&Method::GET, ["docs", id]) => get_doc(app, user, id),
        (&Method::DELETE, ["docs", id]) => delete_doc(app, user, id),
        (&Method::POST, ["docs", id, "rename"]) => rename_doc(app, user, id, body),
        (&Method::POST, ["docs", id, "share"]) => share_doc(app, user, id, body),
        (&Method::POST, ["docs", id, "unshare"]) => unshare_doc(app, user, id, body),
        (&Method::POST, ["docs", id, "link"]) => create_link(app, user, id, body),
        (&Method::POST, ["docs", id, "link", "update"]) => update_link(app, user, id, body),
        (&Method::POST, ["docs", id, "link", "revoke"]) => revoke_link(app, user, id, body),
        (&Method::GET, ["docs", id, "ops"]) => ops_since(app, user, id, _query),
        (&Method::GET, ["docs", id, "history"]) => history(app, user, id),
        (&Method::GET, ["docs", id, "at", rev]) => content_at(app, user, id, rev),
        (&Method::GET, ["docs", id, "comments"]) => list_comments(app, user, id),
        (&Method::POST, ["docs", id, "comments"]) => add_comment(app, user, id, body),
        (&Method::POST, ["docs", id, "comments", cid, "resolve"]) => resolve_comment(app, user, id, cid, body),
        (&Method::DELETE, ["docs", id, "comments", cid]) => delete_comment(app, user, id, cid),
        _ => Err((StatusCode::NOT_FOUND, "Not found".into())),
    }
}

fn owned_or_shared(app: &Shared, user: &User, id: &str) -> Result<i64, (StatusCode, String)> {
    let id: i64 = id.parse().map_err(|_| (StatusCode::NOT_FOUND, "Not found".into()))?;
    match app.store.doc_access(user.id, id) {
        Ok(Some(_)) => Ok(id),
        _ => Err((StatusCode::NOT_FOUND, "Not found".into())),
    }
}

fn require_owner(app: &Shared, user: &User, id: i64) -> Result<(), (StatusCode, String)> {
    // A notebook page is managed through its notebook, not by whoever made it.
    if app.store.notebook_for_doc(id).map_err(ise)?.is_some() {
        return Err((StatusCode::FORBIDDEN, "This page belongs to a notebook; it is shared, renamed and deleted there.".into()));
    }
    if app.store.office_item_for_doc(id).map_err(ise)?.is_some() {
        return Err((StatusCode::FORBIDDEN, "This is an opened file; it is shared, renamed and deleted in Files.".into()));
    }
    let doc = app.store.doc(id).map_err(ise)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    if !manages(app, user, &doc)? {
        return Err((StatusCode::FORBIDDEN, "Only the owner can do that.".into()));
    }
    Ok(())
}

/// Who shares, renames and deletes a document: whoever made it, as long as
/// they may still change it where it is kept, and the owners of that library
/// or drive (they also see and take back the links others made).
fn manages(app: &Shared, user: &User, doc: &super::docstore::Doc) -> Result<bool, (StatusCode, String)> {
    if doc.owner_id == user.id {
        return Ok(app.store.doc_access(user.id, doc.id).map_err(ise)?.is_some_and(|a| a.write));
    }
    let Some(item) = app.store.drive_item_for_doc(doc.id).map_err(ise)? else { return Ok(false) };
    Ok(app.store.item_role(user.id, item.drive_id, Some(item.id)).map_err(ise)?.is_some_and(|r| r.can_admin()))
}

fn ise(e: anyhow::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

// ------------------------------------------------------- preview and export

/// POST /render { text } — the text rendered as HTML, for the preview. For
/// a guest on a share link, pictures are fetched through that link.
fn render(body: &Bytes, link: Option<&str>) -> Response {
    #[derive(Deserialize)]
    struct Body {
        text: String,
    }
    let Ok(b) = serde_json::from_slice::<Body>(body) else { return (StatusCode::BAD_REQUEST, "invalid request").into_response() };
    if b.text.len() > 4 * 1024 * 1024 {
        return (StatusCode::PAYLOAD_TOO_LARGE, "too large").into_response();
    }
    let mut html = super::markdown::to_html(&super::markdown::parse(&b.text));
    if let Some(l) = link.filter(|l| l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')) {
        html = with_link(&html, l);
    }
    axum::Json(json!({ "html": html })).into_response()
}

/// Add `?link=` to the picture addresses in rendered HTML.
fn with_link(html: &str, link: &str) -> String {
    const SRC: &str = "src=\"/mail/api/image/";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find(SRC) {
        let after = &rest[i + SRC.len()..];
        let n = after.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        out.push_str(&rest[..i + SRC.len() + n]);
        out.push_str("?link=");
        out.push_str(link);
        rest = &after[n..];
    }
    out.push_str(rest);
    out
}

/// GET /docs/{id}/export?format=md|txt|html|docx — download the document.
fn export(app: &Shared, user: &User, id: &str, query: &str) -> Response {
    use axum::http::HeaderValue;
    let Ok(id) = owned_or_shared(app, user, id) else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(Some(doc)) = app.store.doc(id) else { return StatusCode::NOT_FOUND.into_response() };
    let format = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "format").map(|(_, v)| v).unwrap_or("md");
    let blocks = || super::markdown::parse(&doc.content);
    let (bytes, ctype, ext): (Vec<u8>, &str, &str) = match format {
        "txt" => (doc.content.clone().into_bytes(), "text/plain; charset=utf-8", "txt"),
        "html" => (super::markdown::to_html_page(&doc.name, &blocks()).into_bytes(), "text/html; charset=utf-8", "html"),
        "docx" => (super::markdown::to_docx(&doc.name, &blocks()), "application/vnd.openxmlformats-officedocument.wordprocessingml.document", "docx"),
        _ => (doc.content.clone().into_bytes(), "text/markdown; charset=utf-8", "md"),
    };
    let stem: String = doc.name.chars().filter(|c| !c.is_control() && !"\\/:*?\"<>|".contains(*c)).collect::<String>().trim().to_string();
    let stem = if stem.is_empty() { "document".to_string() } else { stem };
    // ASCII fallback plus the UTF-8 name (RFC 6266).
    let ascii: String = stem.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
    let utf8: String = format!("{stem}.{ext}").bytes().map(|b| if b.is_ascii_alphanumeric() || b".-_".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let mut r = bytes.into_response();
    let h = r.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{ascii}.{ext}\"; filename*=UTF-8''{utf8}")) {
        h.insert(axum::http::header::CONTENT_DISPOSITION, v);
    }
    r
}

// ---------------------------------------------------------------- comments

fn list_comments(app: &Shared, user: &User, id: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let comments = app.store.doc_comments(id).map_err(ise)?;
    Ok(json!({ "comments": comments }))
}

/// Anyone who can open a document can comment on it; @address mentions of
/// accounts that can open it too send them an e-mail with a link.
fn add_comment(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        start: u32,
        #[serde(default)]
        end: u32,
        body: String,
        #[serde(default)]
        parent: Option<i64>,
    }
    let id = owned_or_shared(app, user, id)?;
    let b: Body = parse(body)?;
    let cid = app.store.add_comment(id, user.id, b.parent, b.start, b.end, &b.body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    HUB.notify(id, "comments");
    let no_access = notify_mentions(app, user, id, &b.body);
    Ok(json!({ "id": cid, "noAccess": no_access }))
}

/// Resolve or reopen a thread: its author, or anyone who may edit the document.
fn resolve_comment(app: &Shared, user: &User, id: &str, cid: &str, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct Body {
        resolved: bool,
    }
    let id = owned_or_shared(app, user, id)?;
    let cid: i64 = cid.parse().map_err(|_| (StatusCode::NOT_FOUND, "Not found".to_string()))?;
    let b: Body = parse(body)?;
    let c = app.store.doc_comment(id, cid).map_err(ise)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let can_write = app.store.doc_access(user.id, id).map_err(ise)?.is_some_and(|a| a.write);
    if c.user_id != user.id && !can_write {
        return Err((StatusCode::FORBIDDEN, "You can't do that.".into()));
    }
    app.store.set_comment_resolved(cid, b.resolved).map_err(ise)?;
    HUB.notify(id, "comments");
    Ok(json!({ "ok": true }))
}

/// Delete a comment: its author, or the document's owner.
fn delete_comment(app: &Shared, user: &User, id: &str, cid: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let cid: i64 = cid.parse().map_err(|_| (StatusCode::NOT_FOUND, "Not found".to_string()))?;
    let c = app.store.doc_comment(id, cid).map_err(ise)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let owner = match app.store.doc(id).map_err(ise)? {
        Some(d) => manages(app, user, &d)?,
        None => false,
    };
    if c.user_id != user.id && !owner {
        return Err((StatusCode::FORBIDDEN, "You can't do that.".into()));
    }
    app.store.delete_comment(cid).map_err(ise)?;
    HUB.notify(id, "comments");
    Ok(json!({ "ok": true }))
}

/// The accounts mentioned as `@address` in a comment (not the author): those
/// who can open the document, and those who can't.
fn mentioned(app: &Shared, author: &User, doc_id: i64, text: &str) -> (Vec<User>, Vec<User>) {
    let (mut can, mut cannot): (Vec<User>, Vec<User>) = (Vec::new(), Vec::new());
    for word in text.split_whitespace().filter_map(|w| w.strip_prefix('@')) {
        let addr = word.trim_end_matches(|c: char| !c.is_alphanumeric());
        if !addr.contains('@') {
            continue;
        }
        let Some(u) = app.store.resolve_address(addr).ok().flatten().and_then(|(uid, _)| app.store.user(uid).ok().flatten()) else { continue };
        if u.id == author.id || !u.enabled || can.iter().chain(cannot.iter()).any(|x| x.id == u.id) {
            continue;
        }
        if app.store.doc_access(u.id, doc_id).ok().flatten().is_some() {
            can.push(u);
        } else {
            cannot.push(u);
        }
    }
    (can, cannot)
}

/// E-mail the mentioned accounts that can open the document; return the
/// addresses of those who can't, so the author can share it with them.
fn notify_mentions(app: &Shared, author: &User, doc_id: i64, text: &str) -> Vec<String> {
    let (can, cannot) = mentioned(app, author, doc_id, text);
    let missing = cannot.iter().map(|u| u.email.clone()).collect();
    // Everyone mentioned who can open the document gets a notice; those with a
    // mailbox also get an e-mail.
    let doc_name = app.store.doc(doc_id).ok().flatten().map(|d| d.name).unwrap_or_default();
    for u in &can {
        let _ = app.store.add_activity(u.id, (author.id, &display_name(author)), "mention", &doc_name, text.trim(), &format!("/files#doc={doc_id}"));
    }
    let people: Vec<User> = can.into_iter().filter(|u| u.mailbox).collect();
    if people.is_empty() {
        return missing;
    }
    let name = app.store.doc(doc_id).ok().flatten().map(|d| d.name).unwrap_or_default();
    let link = format!("https://{}/files#doc={doc_id}", app.cfg.hostname);
    let who = if author.name.is_empty() { author.email.clone() } else { author.name.clone() };
    let text = format!("{who} mentioned you in a comment on \"{name}\":\n\n{}\n\nOpen the document: {link}\n", text.trim());
    let out = crate::mime::Outgoing {
        from: author.person(),
        to: people.iter().map(|u| u.person()).collect(),
        subject: format!("{who} mentioned you in \"{name}\""),
        html: Some(crate::mime::text_to_html(&text)),
        text,
        ..Default::default()
    };
    let (app, author) = (app.clone(), author.clone());
    tokio::spawn(async move {
        if let Err(e) = crate::smtp::submit::send_generated(&app, &author, &out, false).await {
            tracing::warn!("mention notification failed: {e:#}");
        }
    });
    missing
}

fn get_doc(app: &Shared, user: &User, id: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let doc = app.store.doc(id).map_err(ise)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let access = app.store.doc_access(user.id, id).map_err(ise)?.unwrap();
    let shares: Vec<Value> = app
        .store
        .doc_shares(id)
        .map_err(ise)?
        .iter()
        .map(|(_, email, name, w)| json!({ "email": email, "name": name, "canWrite": w }))
        .collect();
    let notebook = app.store.notebook_for_doc(id).map_err(ise)?;
    let file = app.store.office_item_for_doc(id).map_err(ise)?;
    let owned = notebook.is_none() && file.is_none() && manages(app, user, &doc)?;
    // Only the owner manages and sees the share links.
    let links: Vec<Value> = if owned {
        app.store.doc_links(id).map_err(ise)?.iter().map(|(token, w, expires)| json!({ "token": token, "canWrite": w, "expires": expires })).collect()
    } else {
        Vec::new()
    };
    Ok(json!({
        "id": doc.id, "name": doc.name, "revision": doc.revision, "content": doc.content,
        "owned": owned, "canWrite": access.write, "shares": shares, "links": links, "notebook": notebook
    }))
}

fn delete_doc(app: &Shared, user: &User, id: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    app.store.delete_doc(id).map_err(ise)?;
    Ok(json!({ "ok": true }))
}

/// Create a shareable link (owner only), within the organisation's rules for
/// public links.
fn create_link(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        #[serde(default)]
        can_write: bool,
    }
    let b: B = parse(body)?;
    if let Some(item) = app.store.drive_item_for_doc(id).map_err(ise)?
        && let Some(l) = app.store.kept_inside(item.id).map_err(ise)?
    {
        return Err((StatusCode::BAD_REQUEST, format!("This is labelled \u{201c}{}\u{201d} and stays inside the organisation; it can't get a share link.", l.name)));
    }
    let policy = app.link_policy();
    if policy.enabled && policy.require_password {
        return Err((StatusCode::BAD_REQUEST, "Links on this server need a password, which links to documents don't have. Share the document with people, or share an exported file.".into()));
    }
    let expires = crate::webmail::drive_api::check_link(app, false, b.can_write, false, None, None)?;
    let token = app.store.create_link(id, b.can_write, expires).map_err(ise)?;
    app.store.audit(&user.email, "share.link.create", &format!("document #{id} {}", if b.can_write { "edit" } else { "view" }));
    Ok(json!({ "ok": true, "token": token, "canWrite": b.can_write }))
}

/// Change a link's permission (owner only).
fn update_link(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        token: String,
        #[serde(default)]
        can_write: bool,
    }
    let b: B = parse(body)?;
    if app.store.link_doc(&b.token).map_err(ise)? != Some(id) {
        return Err((StatusCode::NOT_FOUND, "Unknown link".into()));
    }
    let policy = app.link_policy();
    if b.can_write && !(policy.enabled && policy.allow_upload) {
        return Err((StatusCode::FORBIDDEN, "Links on this server can only let people view.".into()));
    }
    app.store.set_link_write(&b.token, b.can_write).map_err(ise)?;
    Ok(json!({ "ok": true }))
}

/// Revoke a link (owner only).
fn revoke_link(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    struct B {
        token: String,
    }
    let b: B = parse(body)?;
    if app.store.link_doc(&b.token).map_err(ise)? != Some(id) {
        return Err((StatusCode::NOT_FOUND, "Unknown link".into()));
    }
    app.store.revoke_link(&b.token).map_err(ise)?;
    Ok(json!({ "ok": true }))
}

fn rename_doc(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    struct B {
        name: String,
    }
    let b: B = parse(body)?;
    app.store.rename_doc(id, &b.name).map_err(ise)?;
    Ok(json!({ "ok": true }))
}

fn share_doc(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        email: String,
        #[serde(default = "crate::serde_true")]
        can_write: bool,
    }
    let b: B = parse(body)?;
    let target = app.store.user_by_email(&b.email).map_err(ise)?.ok_or((StatusCode::NOT_FOUND, "No such user".into()))?;
    if target.id == user.id {
        return Err((StatusCode::BAD_REQUEST, "The document already belongs to you.".into()));
    }
    let had_access = app.store.doc_access(target.id, id).map_err(ise)?.is_some();
    app.store.share_doc(id, target.id, b.can_write).map_err(ise)?;
    app.store.audit(&user.email, "share.document", &format!("document #{id} {} {}", target.email, if b.can_write { "edit" } else { "view" }));
    if !had_access {
        let name = app.store.doc(id).ok().flatten().map(|d| d.name).unwrap_or_default();
        let _ = app.store.add_activity(target.id, (user.id, &display_name(user)), "doc_shared", &name, "", &format!("/files#doc={id}"));
    }
    Ok(json!({ "ok": true }))
}

fn unshare_doc(app: &Shared, user: &User, id: &str, body: &Bytes) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    require_owner(app, user, id)?;
    #[derive(Deserialize)]
    struct B {
        email: String,
    }
    let b: B = parse(body)?;
    if let Some(target) = app.store.user_by_email(&b.email).map_err(ise)? {
        app.store.unshare_doc(id, target.id).map_err(ise)?;
        app.store.audit(&user.email, "share.document.remove", &format!("document #{id} {}", target.email));
    }
    Ok(json!({ "ok": true }))
}

fn history(app: &Shared, user: &User, id: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let rows = app.store.doc_history(id, 200).map_err(ise)?;
    let list: Vec<Value> = rows
        .into_iter()
        .map(|(rev, email, name, ts, added, removed)| json!({ "rev": rev, "email": email, "name": name, "ts": ts, "added": added, "removed": removed }))
        .collect();
    Ok(json!({ "history": list }))
}

fn content_at(app: &Shared, user: &User, id: &str, rev: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let rev: i64 = rev.parse().map_err(|_| (StatusCode::BAD_REQUEST, "bad revision".into()))?;
    let content = app.store.doc_content_at(id, rev).map_err(ise)?;
    Ok(json!({ "rev": rev, "content": content }))
}

fn ops_since(app: &Shared, user: &User, id: &str, query: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let since: i64 = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "since").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let ops = app.store.ops_since(id, since).map_err(ise)?;
    let list: Vec<Value> = ops.into_iter().map(|(rev, op)| json!({ "rev": rev, "op": op })).collect();
    Ok(json!({ "ops": list }))
}

#[cfg(test)]
mod mention_tests {
    use super::mentioned;
    use crate::app::App;

    #[test]
    fn mentions_only_people_who_can_open_the_document() {
        let (app, user) = App::test();
        let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
        let doc = app.store.create_doc(user.id, "Plan").unwrap();
        app.store.share_doc(doc, bob.id, false).unwrap();
        let text = "@bob@example.com, please look; @eve@example.com too. And @niklas@example.com.";
        let (can, cannot) = mentioned(&app, &user, doc, text);
        // Eve has no access, and the author is never notified.
        assert_eq!(can.iter().map(|u| u.email.as_str()).collect::<Vec<_>>(), vec!["bob@example.com"]);
        assert_eq!(cannot.iter().map(|u| u.email.as_str()).collect::<Vec<_>>(), vec!["eve@example.com"]);
    }
}

#[cfg(test)]
mod entry_tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn a_document_stays_open_only_while_access_lasts() {
        let (app, niklas) = App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let doc = app.store.create_doc(niklas.id, "Plan").unwrap();
        let entry = |session: Option<&str>, q: WsQuery| {
            let mut headers = HeaderMap::new();
            if let Some(t) = session {
                headers.insert(header::COOKIE, format!("ondura_webmail={t}").parse().unwrap());
            }
            Entry { app: app.clone(), headers, ip: "203.0.113.9".parse().unwrap(), q }
        };
        let own = |doc: i64| WsQuery { doc, link: None, share: None };
        let write = |e: &Entry| e.seat().ok().map(|s| s.write);

        // A share: changed to reading, taken back.
        let session = app.store.create_session(anna.id, 3600).unwrap();
        let e = entry(Some(&session), own(doc));
        assert_eq!(write(&e), None);
        app.store.share_doc(doc, anna.id, true).unwrap();
        assert_eq!(write(&e), Some(true));
        app.store.share_doc(doc, anna.id, false).unwrap();
        assert_eq!(write(&e), Some(false));
        app.store.unshare_doc(doc, anna.id).unwrap();
        assert_eq!(write(&e), None);

        // A link, for a guest: changed, revoked.
        let token = app.store.create_link(doc, true, None).unwrap();
        let guest = entry(None, WsQuery { doc: 0, link: Some(token.clone()), share: None });
        assert_eq!(guest.seat().ok().map(|s| (s.doc_id, s.write, s.author_id)), Some((doc, true, 0)));
        app.store.set_link_write(&token, false).unwrap();
        assert_eq!(write(&guest), Some(false));
        app.store.revoke_link(&token).unwrap();
        assert_eq!(write(&guest), None);

        // The session ends.
        app.store.share_doc(doc, anna.id, true).unwrap();
        assert_eq!(write(&e), Some(true));
        app.store.delete_session(&session).unwrap();
        assert_eq!(write(&e), None);
    }

    fn body(v: Value) -> Bytes {
        Bytes::from(v.to_string())
    }

    #[test]
    fn links_to_documents_follow_the_organisations_rules() {
        use crate::cloud::LinkPolicy;
        let (app, niklas) = App::test();
        let drive = app.store.ensure_personal_drive(niklas.id).unwrap();
        let folder = app.store.create_drive_folder(drive, None, "Projekt", niklas.id).unwrap();
        let (item, doc) = app.store.create_drive_doc(drive, Some(folder), "Plan", niklas.id).unwrap();
        let id = doc.to_string();
        let set = |p: LinkPolicy| app.update_settings(&crate::app::SettingsOverrides { share_links: Some(p), ..Default::default() }).unwrap();
        let make = |write: bool| create_link(&app, &niklas, &id, &body(json!({ "canWrite": write }))).map(|v| v["token"].as_str().unwrap().to_string());
        let old = make(true).unwrap();
        assert_eq!(opened_by_link(&app, &old), Some((doc, true)));

        // Turned off: none opens, none can be made.
        set(LinkPolicy { enabled: false, ..Default::default() });
        assert_eq!(opened_by_link(&app, &old), None);
        assert!(make(false).is_err());
        // Links to view only, for a week at most.
        set(LinkPolicy { allow_upload: false, max_expiry_days: 7, ..Default::default() });
        assert!(make(true).is_err());
        let week = make(false).unwrap();
        assert!(update_link(&app, &niklas, &id, &body(json!({ "token": week, "canWrite": true }))).is_err());
        let until = app.store.doc_links(doc).unwrap().into_iter().find(|l| l.0 == week).unwrap().2.unwrap();
        assert!(until <= crate::store::now() + 7 * 86_400);
        // Links need a password, which these can't have.
        set(LinkPolicy { require_password: true, ..Default::default() });
        assert!(make(false).is_err());
        set(LinkPolicy::default());
        assert_eq!(opened_by_link(&app, &old), Some((doc, true)));

        // A folder above it goes to the recycle bin and comes back.
        app.store.trash_item(folder, niklas.id).unwrap();
        assert_eq!(opened_by_link(&app, &old), None);
        app.store.restore_item(folder).unwrap();
        assert_eq!(opened_by_link(&app, &old), Some((doc, true)));
        // Labelled to stay inside.
        let intern = app.store.save_label(&crate::labels::Label { name: "Intern".into(), internal_only: true, ..Default::default() }).unwrap();
        app.store.set_item_label(item, Some(intern), niklas.id).unwrap();
        assert_eq!(opened_by_link(&app, &old), None);
        assert!(make(false).is_err());
        // Taking a link back works all the same.
        revoke_link(&app, &niklas, &id, &body(json!({ "token": old }))).unwrap();
        app.store.set_item_label(item, None, niklas.id).unwrap();
        assert_eq!(opened_by_link(&app, &old), None);
        assert_eq!(app.store.link_doc(&old).unwrap(), None);
    }

    #[test]
    fn who_leaves_a_library_leaves_their_documents() {
        use crate::cloud::Role;
        let (app, niklas) = App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let lib = app.store.create_library(niklas.id, "Team").unwrap();
        app.store.set_drive_member(lib, anna.id, Role::Editor).unwrap();
        app.store.set_drive_member(lib, ben.id, Role::Editor).unwrap();
        let (_, doc) = app.store.create_drive_doc(lib, None, "Plan", anna.id).unwrap();
        let id = doc.to_string();
        let shares = |u: &User| get_doc(&app, u, &id).map(|v| (v["owned"] == true, v["links"].as_array().unwrap().len())).ok();
        let token = create_link(&app, &anna, &id, &body(json!({ "canWrite": true }))).unwrap()["token"].as_str().unwrap().to_string();
        // Whoever made it and the library's owners manage it, other editors don't.
        assert_eq!((shares(&anna), shares(&niklas), shares(&ben)), (Some((true, 1)), Some((true, 1)), Some((false, 0))));
        assert!(create_link(&app, &ben, &id, &body(json!({}))).is_err());

        // Only reading from now on: no longer hers to share or delete.
        app.store.set_drive_member(lib, anna.id, Role::Viewer).unwrap();
        assert_eq!(shares(&anna), Some((false, 0)));
        assert!(create_link(&app, &anna, &id, &body(json!({}))).is_err() && delete_doc(&app, &anna, &id).is_err());
        // Gone from the library: nothing at all.
        app.store.remove_drive_member(lib, anna.id).unwrap();
        assert!(app.store.doc_access(anna.id, doc).unwrap().is_none());
        assert_eq!(shares(&anna), None);
        assert!(revoke_link(&app, &anna, &id, &body(json!({ "token": token }))).is_err());
        // The library's owner takes the link back.
        revoke_link(&app, &niklas, &id, &body(json!({ "token": token }))).unwrap();
        assert_eq!(opened_by_link(&app, &token), None);
        // Shared with her in person, she sees it again.
        share_doc(&app, &niklas, &id, &body(json!({ "email": "anna@example.com", "canWrite": false }))).unwrap();
        assert!(app.store.doc_access(anna.id, doc).unwrap().is_some_and(|a| a.read && !a.write));
    }
}

#[cfg(test)]
mod link_tests {
    #[test]
    fn pictures_go_through_the_link() {
        let html = "<p><img src=\"/mail/api/image/0123abcd0123abcd\" alt=\"a\"> und <img src=\"/mail/api/image/ffff0000ffff0000\" alt=\"b\"></p>";
        assert_eq!(super::with_link(html, "tok"), "<p><img src=\"/mail/api/image/0123abcd0123abcd?link=tok\" alt=\"a\"> und <img src=\"/mail/api/image/ffff0000ffff0000?link=tok\" alt=\"b\"></p>");
        assert_eq!(super::with_link("<p>kein Bild</p>", "tok"), "<p>kein Bild</p>");
    }
}
