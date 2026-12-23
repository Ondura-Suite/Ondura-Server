//! HTTP surface for collaborative documents: a REST API for managing documents
//! and sharing, and a WebSocket for real-time editing.
//!
//! Clients authenticate with the account (webmail session cookie, or HTTP Basic
//! for native clients such as the Ondura Mail app). The WebSocket carries the
//! document's current text on join and then a stream of operations; the server
//! reconciles concurrent edits (see `docstore::apply_op`) and fans the resulting
//! operations out to the other participants.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{Utf8Bytes, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::app::Shared;
use crate::auth;
use crate::http::{Line, Peer};
use crate::netlimit::Pool;
use crate::store::User;
use crate::webmail::internal;
use crate::websocket::{self, Held, Next, Socket};

// -------------------------------------------------------------- realtime hub

/// How many people may have one document open.
const MOST_PEOPLE: usize = 300;

/// How many documents one account may have open, or the guests of one address.
const MOST_OPEN: usize = 100;
static OPEN: LazyLock<Arc<Pool>> = LazyLock::new(|| Pool::connections(4096, MOST_OPEN));

/// Memory for the messages of a guest, on their way in and out.
const GUESTS_ROOM: usize = 2 << 20;

/// The largest message from an editor. Operations are small, a large paste
/// fits in as well.
const MOST_IN: usize = 1 << 20;

/// What may wait for someone who doesn't fetch it (it is the same text for
/// everyone in the document, kept once).
const MOST_WAITING: usize = 4 << 20;

/// Something everyone in a document is told, or one of them.
#[derive(Clone, Copy)]
enum Target {
    All,
    Others(u64),
    Only(u64),
}

/// The people who have a document open.
struct Room {
    doc_id: i64,
    people: Mutex<HashMap<u64, Person>>,
    /// Held while a change is stored and passed on: everyone gets the changes
    /// in the order in which they were made.
    order: Mutex<()>,
    /// Whose change is next, see [`change`].
    turn: Arc<tokio::sync::Mutex<()>>,
}

struct Person {
    name: String,
    color: String,
    waiting: Arc<Waiting>,
}

/// What still has to be sent to someone.
#[derive(Default)]
struct Waiting {
    /// Each with the revision it makes of the text (0: it leaves the text),
    /// and the size of all.
    texts: Mutex<(VecDeque<(i64, Utf8Bytes)>, usize)>,
    more: tokio::sync::Notify,
}

static ROOMS: LazyLock<Mutex<HashMap<i64, Weak<Room>>>> = LazyLock::new(Default::default);
static CONN_SEQ: AtomicU64 = AtomicU64::new(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Waiting {
    fn push(&self, rev: i64, text: &Utf8Bytes) {
        let mut waiting = lock(&self.texts);
        let (texts, size) = &mut *waiting;
        if *size + text.len() > MOST_WAITING || texts.len() >= 1024 {
            // Too far behind. With changes missing the texts would differ,
            // so the client loads the document again.
            texts.clear();
            *size = 0;
            texts.push_back((0, RESET.into()));
        } else {
            *size += text.len();
            texts.push_back((rev, text.clone()));
        }
        drop(waiting);
        self.more.notify_one();
    }

    /// The next one, as soon as there is one.
    async fn next(&self) -> (i64, Utf8Bytes) {
        loop {
            {
                let mut waiting = lock(&self.texts);
                if let Some((rev, text)) = waiting.0.pop_front() {
                    waiting.1 = waiting.1.saturating_sub(text.len());
                    return (rev, text);
                }
            }
            self.more.notified().await;
        }
    }
}

const RESET: &str = r#"{"type":"reset"}"#;

impl Room {
    /// The room of a document, also when nobody is there yet.
    fn of(doc_id: i64) -> Arc<Room> {
        let mut rooms = lock(&ROOMS);
        if let Some(room) = rooms.get(&doc_id).and_then(Weak::upgrade) {
            return room;
        }
        let room = Arc::new(Room { doc_id, people: Default::default(), order: Default::default(), turn: Default::default() });
        rooms.insert(doc_id, Arc::downgrade(&room));
        room
    }

    /// `rev`: see [`Waiting`].
    fn tell(&self, target: Target, rev: i64, text: &Value) {
        let text = Utf8Bytes::from(text.to_string());
        for (conn_id, person) in lock(&self.people).iter() {
            let meant = match target {
                Target::All => true,
                Target::Others(from) => from != *conn_id,
                Target::Only(to) => to == *conn_id,
            };
            if meant {
                person.waiting.push(rev, &text);
            }
        }
    }

    /// Tells everyone who is here.
    fn tell_presence(&self) {
        let users: Vec<Value> = lock(&self.people).values().map(|p| json!({ "name": p.name, "color": p.color })).collect();
        self.tell(Target::All, 0, &json!({ "type": "presence", "users": users }));
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let mut rooms = lock(&ROOMS);
        // Unless there is a new one already.
        if rooms.get(&self.doc_id).is_some_and(|r| r.strong_count() == 0) {
            rooms.remove(&self.doc_id);
        }
    }
}

/// Tell everyone in a document's room (if anyone is there) that something
/// besides the text changed.
fn notify(doc_id: i64, kind: &str) {
    let room = lock(&ROOMS).get(&doc_id).and_then(Weak::upgrade);
    if let Some(room) = room {
        room.tell(Target::All, 0, &json!({ "type": kind }));
    }
}

/// Someone being in a room, until this is dropped.
struct Here {
    room: Arc<Room>,
    conn_id: u64,
    waiting: Arc<Waiting>,
}

impl Here {
    /// `None` when the room is full.
    fn enter(doc_id: i64, name: &str, color: &str) -> Option<Here> {
        let here = Here { room: Room::of(doc_id), conn_id: CONN_SEQ.fetch_add(1, Ordering::Relaxed), waiting: Default::default() };
        let mut people = lock(&here.room.people);
        if people.len() >= MOST_PEOPLE {
            return None;
        }
        people.insert(here.conn_id, Person { name: name.into(), color: color.into(), waiting: here.waiting.clone() });
        drop(people);
        Some(here)
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        let was_here = lock(&self.room.people).remove(&self.conn_id).is_some();
        if was_here {
            self.room.tell_presence();
        }
    }
}

const PALETTE: [&str; 8] = ["#3b5bdb", "#2f9e44", "#e8590c", "#9c36b5", "#1098ad", "#c2255c", "#f08c00", "#495057"];

fn color_for(id: i64) -> String {
    PALETTE[(id.unsigned_abs() as usize) % PALETTE.len()].to_string()
}

// -------------------------------------------------------------- auth

fn collab_user(app: &Shared, headers: &HeaderMap, ip: std::net::IpAddr) -> anyhow::Result<Option<User>> {
    if let Some(u) = crate::webmail::session_user(app, headers)? {
        // As in the web app: first the second step the account has to have.
        return Ok((!app.store.must_set_up_two_step(u.id)?).then_some(u));
    }
    let Some((email, pass)) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(auth::parse_basic) else { return Ok(None) };
    match crate::blocking(|| auth::login_client(&app.store, &email, &pass, Some(ip))) {
        Ok(u) => {
            crate::http::signed_in(u.id);
            Ok(Some(u))
        }
        Err(e) => {
            crate::audit::app_sign_in_failed(app, "Ondura app", &email, &e, ip);
            if let auth::LoginError::Internal(e) = e { Err(e) } else { Ok(None) }
        }
    }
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
pub async fn ws_route(ws: WebSocketUpgrade, State(app): State<Shared>, Extension(peer): Extension<Peer>, Extension(line): Extension<Line>, headers: HeaderMap, Query(q): Query<WsQuery>) -> Response {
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
    let ip = crate::http::client_ip(&app, peer.0, &headers);
    let entry = Entry { app, headers, ip, q };
    // From before the first look, so that nothing is missed.
    let rights = entry.app.store.rights();
    let seat = match entry.seat() {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let account = seat.account();
    let held = Held::new(&entry.app, line, ip, peer, account).and_then(|h| h.count(&entry.app, &OPEN, ip, peer, account, MOST_OPEN));
    let Some(held) = held else { return websocket::too_many() };
    let Some(here) = Here::enter(seat.doc_id, &seat.name, &seat.color) else { return websocket::too_many() };
    held.open(entry.app.clone(), ws, MOST_IN, move |socket| handle_socket(entry, seat, here, rights, socket))
}

/// Whether its reader may still be there an open document asks when somebody's
/// rights changed (see `Store::rights`), before it takes or passes on anything
/// more, and this often in any case: a link or a session ends by itself, and
/// the command line changes the database without a word.
const RECHECK: Duration = if cfg!(test) { Duration::from_secs(3600) } else { auth::Standing::RECHECK };

/// When nothing happens in the document, one look within this time is enough
/// for however many changes of rights.
const LOOK_PAUSE: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(1) };

/// Who has a document open, and what they may do there.
struct Seat {
    doc_id: i64,
    write: bool,
    author_id: i64,
    name: String,
    color: String,
}

impl Seat {
    /// `None`: a guest.
    fn account(&self) -> Option<i64> {
        (self.author_id != 0).then_some(self.author_id)
    }
}

/// What a document was opened with. A document stays open for hours, so this
/// is looked at again in between (see [`RECHECK`]): a revoked link, a share
/// taken back or an ended session closes it.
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
        if !app.collab_enabled() {
            return Err((StatusCode::NOT_FOUND, "Not found"));
        }
        let later = |e: anyhow::Error| {
            tracing::warn!("access to a document not checked: {e:#}");
            (StatusCode::SERVICE_UNAVAILABLE, "Try again later")
        };
        let user = collab_user(app, headers, *ip).map_err(later)?;
        let seat = |doc_id: i64, write: bool, u: &User| Seat { doc_id, write, author_id: u.id, name: display_name(u), color: color_for(u.id) };
        // A guest joins with the link's permission under a guest identity.
        let guest = |doc_id: i64, write: bool, token: &str| Seat { doc_id, write, author_id: 0, name: guest_name(token), color: guest_color(token) };
        // A signed-in user keeps their own (possibly higher) access.
        let own_write = |u: &User, doc_id: i64| app.store.doc_access(u.id, doc_id).map(|a| a.is_some_and(|a| a.write)).map_err(later);
        if let Some(token) = q.link.as_deref() {
            let Some((doc_id, link_write)) = opened_by_link(app, token) else {
                return Err((StatusCode::NOT_FOUND, "Invalid or revoked link"));
            };
            return Ok(match &user {
                Some(u) => seat(doc_id, link_write || own_write(u, doc_id)?, u),
                None => guest(doc_id, link_write, token),
            });
        }
        if let Some(token) = q.share.as_deref() {
            // A file opened through a share link: the link must reach it (and be
            // unlocked, for a link with a password).
            let item = app.store.office_item_for_doc(q.doc).map_err(later)?;
            let access = item.filter(|_| crate::webmail::drive_api::link_unlocked(app, token, headers)).and_then(|i| crate::webmail::drive_api::link_file_access(app, token, i));
            let Some((link_write, _)) = access else {
                return Err((StatusCode::NOT_FOUND, "Invalid or revoked link"));
            };
            return Ok(match &user {
                Some(u) => seat(q.doc, link_write || own_write(u, q.doc)?, u),
                None => guest(q.doc, link_write, token),
            });
        }
        let Some(u) = &user else {
            return Err((StatusCode::UNAUTHORIZED, "Not signed in"));
        };
        match app.store.doc_access(u.id, q.doc).map_err(later)? {
            Some(a) => Ok(seat(q.doc, a.write, u)),
            None => Err((StatusCode::NOT_FOUND, "No such document")),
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

async fn handle_socket(entry: Entry, seat: Seat, here: Here, rights: watch::Receiver<u64>, mut socket: Socket) {
    let app = &entry.app;
    let mut rights = rights;
    let mut me = Me { doc_id: seat.doc_id, write: seat.write, author_id: seat.author_id, name: seat.name, color: seat.color, cursor: None, told: Instant::now() };

    // Send the current document state before anything else. Changes made
    // meanwhile wait: this one is in the room already.
    let Ok(Some(doc)) = app.store.doc(me.doc_id) else {
        socket.send(json!({ "type": "error", "message": "document not found" }).to_string()).await;
        return;
    };
    let init = json!({ "type": "init", "rev": doc.revision, "content": doc.content, "write": me.write, "name": me.name, "color": me.color }).to_string();
    let rev = doc.revision;
    drop(doc);
    // Counted until it has been fetched, like the answers of the web server.
    if !socket.room().set(2 * init.len()) || !socket.send(init).await || !socket.room().set(if me.author_id == 0 { GUESTS_ROOM } else { 0 }) {
        return;
    }
    here.room.tell_presence();

    let mut recheck = tokio::time::interval(RECHECK);
    // Checks that take long don't follow each other without a break.
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await;
    let mut looked = Instant::now();
    loop {
        let pause = CURSOR_PAUSE.saturating_sub(me.told.elapsed());
        let look = LOOK_PAUSE.saturating_sub(looked.elapsed());
        let other = async {
            let changed = async {
                tokio::time::sleep(look).await;
                let _ = rights.changed().await;
            };
            tokio::select! {
                _ = recheck.tick() => Due::Access,
                _ = changed => Due::Access,
                _ = tokio::time::sleep(pause), if me.cursor.is_some() => Due::Cursor,
                (made, text) = here.waiting.next() => Due::News(made, text),
            }
        };
        let next = socket.next(other).await;
        if matches!(next, Next::Other(Due::Access)) || rights.has_changed().unwrap_or(false) {
            // What changes from here on is for the next look.
            rights.mark_unchanged();
            looked = Instant::now();
            match entry.seat() {
                Ok(s) if s.doc_id == me.doc_id => me.write = s.write,
                // Nobody has lost access because the database starts again.
                Err(_) if app.store.is_away() => {}
                _ => break,
            }
        }
        match next {
            Next::Text(text) => me.said(&entry, &here, &rights, &text).await,
            Next::End => break,
            // What the text sent at the beginning has in it already.
            Next::Other(Due::News(made, _)) if made > 0 && made <= rev => {}
            Next::Other(Due::News(_, text)) => {
                if !socket.send(text).await {
                    break;
                }
            }
            Next::Other(Due::Cursor) => {
                if let Some(place) = me.cursor.take() {
                    here.room.tell(Target::Others(here.conn_id), 0, &place);
                    me.told = Instant::now();
                }
            }
            Next::Other(Due::Access) => {}
        }
    }
}

/// Stores a change of a document and tells everyone who has it open.
#[allow(clippy::too_many_arguments)]
fn commit(store: &crate::store::Store, room: &Room, author: i64, base: i64, op: &Value, by: &str, from: Option<u64>) -> anyhow::Result<()> {
    let _order = lock(&room.order);
    let (rev, op) = store.apply_op(room.doc_id, author, base, op)?;
    let news = json!({ "type": "op", "rev": rev, "op": op, "by": by });
    let Some(from) = from else {
        room.tell(Target::All, rev, &news);
        return Ok(());
    };
    // The sender gets it back as it was stored.
    room.tell(Target::Only(from), 0, &json!({ "type": "ack", "rev": rev, "op": op }));
    room.tell(Target::Others(from), rev, &news);
    Ok(())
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
    commit(store, &Room::of(doc_id), user_id, doc.revision, &Value::Array(op), by, None)
}

/// What a connection has to do besides listening.
enum Due {
    /// See whether they may still have the document open.
    Access,
    /// Tell where their cursor went.
    Cursor,
    /// Send what happened in the document.
    News(i64, Utf8Bytes),
}

/// Of the places a cursor goes to within this time only the last is told.
const CURSOR_PAUSE: Duration = Duration::from_millis(30);

/// Someone who has a document open.
struct Me {
    doc_id: i64,
    write: bool,
    author_id: i64,
    name: String,
    color: String,
    /// Where their cursor went, until everyone else is told.
    cursor: Option<Value>,
    /// When they were told last.
    told: Instant,
}

impl Me {
    /// A message from their editor.
    async fn said(&mut self, entry: &Entry, here: &Here, rights: &watch::Receiver<u64>, text: &str) {
        let app = &entry.app;
        let Ok(v) = crate::http::json::<Value>(text.as_bytes()) else { return };
        match v["type"].as_str() {
            Some("op") => {
                let refused = if self.write { change(entry, self, here, rights, &v).await } else { Err(anyhow::anyhow!("read-only")) };
                if let Err(e) = refused {
                    let rev = app.store.doc_revision(self.doc_id).ok().flatten();
                    here.room.tell(Target::Only(here.conn_id), 0, &json!({ "type": "error", "message": internal(e).1, "rev": rev }));
                    // Their text has the change and this one doesn't.
                    here.room.tell(Target::Only(here.conn_id), 0, &json!({ "type": "reset" }));
                }
            }
            // Everyone else hears of it, so it is short.
            Some("cursor") if text.len() <= 4096 => {
                self.cursor = Some(json!({ "type": "cursor", "by": here.conn_id, "name": self.name, "color": self.color, "pos": v["pos"], "anchor": v["anchor"] }));
            }
            _ => {}
        }
    }
}

/// Makes a change. Of one document only one is made at a time, and after one
/// that took long (each stores the whole text again) the next waits twice as
/// long: whatever people do in a document, also a guest, the server gets to
/// store other things.
async fn change(entry: &Entry, me: &Me, here: &Here, rights: &watch::Receiver<u64>, v: &Value) -> anyhow::Result<()> {
    let turn = here.room.turn.clone().lock_owned().await;
    // Until then others had theirs, and a right may be gone.
    if rights.has_changed().unwrap_or(false) && !entry.seat().is_ok_and(|s| s.write && s.doc_id == me.doc_id) {
        anyhow::bail!("read-only");
    }
    let begun = Instant::now();
    let done = crate::blocking(|| commit(&entry.app.store, &here.room, me.author_id, v["rev"].as_i64().unwrap_or(-1), &v["op"], &me.name, Some(here.conn_id)));
    let rest = (begun.elapsed().saturating_sub(Duration::from_millis(5)) * 2).min(Duration::from_secs(5));
    if !rest.is_zero() {
        tokio::spawn(async move {
            tokio::time::sleep(rest).await;
            drop(turn);
        });
    }
    done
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
    let signed_in = || match collab_user(&app, headers, ip) {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(Box::new((StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "Not signed in" }))).into_response())),
        Err(e) => Err(Box::new(crate::http::not_checked(&e))),
    };
    // Rendering the Markdown preview needs no stored data: signed-in users and
    // holders of a valid share link may use it.
    if method == Method::POST && api.trim_matches('/') == "render" {
        let link = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "link").map(|(_, t)| t).filter(|t| opened_by_link(&app, t).is_some());
        if link.is_none()
            && let Err(refused) = signed_in()
        {
            return *refused;
        }
        return render(&body, link);
    }
    let user = match signed_in() {
        Ok(user) => user,
        Err(refused) => return *refused,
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
    crate::http::json(body)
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
    if app.store.notebook_for_doc(id).map_err(internal)?.is_some() {
        return Err((StatusCode::FORBIDDEN, "This page belongs to a notebook; it is shared, renamed and deleted there.".into()));
    }
    if app.store.office_item_for_doc(id).map_err(internal)?.is_some() {
        return Err((StatusCode::FORBIDDEN, "This is an opened file; it is shared, renamed and deleted in Files.".into()));
    }
    let doc = app.store.doc(id).map_err(internal)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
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
        return Ok(app.store.doc_access(user.id, doc.id).map_err(internal)?.is_some_and(|a| a.write));
    }
    let Some(item) = app.store.drive_item_for_doc(doc.id).map_err(internal)? else { return Ok(false) };
    Ok(app.store.item_role(user.id, item.drive_id, Some(item.id)).map_err(internal)?.is_some_and(|r| r.can_admin()))
}

// ------------------------------------------------------- preview and export

/// POST /render { text } — the text rendered as HTML, for the preview. For
/// a guest on a share link, pictures are fetched through that link.
fn render(body: &Bytes, link: Option<&str>) -> Response {
    #[derive(Deserialize)]
    struct Body {
        text: String,
    }
    let Ok(b) = crate::http::json::<Body>(body) else { return (StatusCode::BAD_REQUEST, "invalid request").into_response() };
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
    let comments = app.store.doc_comments(id).map_err(internal)?;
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
    let cid = app.store.add_comment(id, user.id, b.parent, b.start, b.end, &b.body).map_err(internal)?;
    notify(id, "comments");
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
    let c = app.store.doc_comment(id, cid).map_err(internal)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let can_write = app.store.doc_access(user.id, id).map_err(internal)?.is_some_and(|a| a.write);
    if c.user_id != user.id && !can_write {
        return Err((StatusCode::FORBIDDEN, "You can't do that.".into()));
    }
    app.store.set_comment_resolved(cid, b.resolved).map_err(internal)?;
    notify(id, "comments");
    Ok(json!({ "ok": true }))
}

/// Delete a comment: its author, or the document's owner.
fn delete_comment(app: &Shared, user: &User, id: &str, cid: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let cid: i64 = cid.parse().map_err(|_| (StatusCode::NOT_FOUND, "Not found".to_string()))?;
    let c = app.store.doc_comment(id, cid).map_err(internal)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let owner = match app.store.doc(id).map_err(internal)? {
        Some(d) => manages(app, user, &d)?,
        None => false,
    };
    if c.user_id != user.id && !owner {
        return Err((StatusCode::FORBIDDEN, "You can't do that.".into()));
    }
    app.store.delete_comment(cid).map_err(internal)?;
    notify(id, "comments");
    Ok(json!({ "ok": true }))
}

/// The accounts mentioned as `@address` in a comment (not the author): those
/// who can open the document, and those who can't.
fn mentioned(app: &Shared, author: &User, doc_id: i64, text: &str) -> (Vec<User>, Vec<User>) {
    let (mut can, mut cannot): (Vec<User>, Vec<User>) = (Vec::new(), Vec::new());
    for word in text.split_whitespace().filter_map(|w| w.strip_prefix('@')).take(200) {
        let addr = word.trim_end_matches(|c: char| !c.is_alphanumeric());
        if !addr.contains('@') {
            continue;
        }
        let Some(u) = app.store.user_of_address(addr).ok().flatten() else { continue };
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
    let doc = app.store.doc(id).map_err(internal)?.ok_or((StatusCode::NOT_FOUND, "Not found".into()))?;
    let access = app.store.doc_access(user.id, id).map_err(internal)?.unwrap();
    let shares: Vec<Value> = app
        .store
        .doc_shares(id)
        .map_err(internal)?
        .iter()
        .map(|(_, email, name, w)| json!({ "email": email, "name": name, "canWrite": w }))
        .collect();
    let notebook = app.store.notebook_for_doc(id).map_err(internal)?;
    let file = app.store.office_item_for_doc(id).map_err(internal)?;
    let owned = notebook.is_none() && file.is_none() && manages(app, user, &doc)?;
    // Only the owner manages and sees the share links.
    let links: Vec<Value> = if owned {
        app.store.doc_links(id).map_err(internal)?.iter().map(|(token, w, expires)| json!({ "token": token, "canWrite": w, "expires": expires })).collect()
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
    app.store.delete_doc(id).map_err(internal)?;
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
    if let Some(item) = app.store.drive_item_for_doc(id).map_err(internal)?
        && let Some(l) = app.store.kept_inside(item.id).map_err(internal)?
    {
        return Err((StatusCode::BAD_REQUEST, format!("This is labelled \u{201c}{}\u{201d} and stays inside the organisation; it can't get a share link.", l.name)));
    }
    let policy = app.link_policy();
    if policy.enabled && policy.require_password {
        return Err((StatusCode::BAD_REQUEST, "Links on this server need a password, which links to documents don't have. Share the document with people, or share an exported file.".into()));
    }
    let expires = crate::webmail::drive_api::check_link(app, false, b.can_write, false, None, None)?;
    let token = app.store.create_link(id, b.can_write, expires).map_err(internal)?;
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
    if app.store.link_doc(&b.token).map_err(internal)? != Some(id) {
        return Err((StatusCode::NOT_FOUND, "Unknown link".into()));
    }
    let policy = app.link_policy();
    if b.can_write && !(policy.enabled && policy.allow_upload) {
        return Err((StatusCode::FORBIDDEN, "Links on this server can only let people view.".into()));
    }
    app.store.set_link_write(&b.token, b.can_write).map_err(internal)?;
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
    if app.store.link_doc(&b.token).map_err(internal)? != Some(id) {
        return Err((StatusCode::NOT_FOUND, "Unknown link".into()));
    }
    app.store.revoke_link(&b.token).map_err(internal)?;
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
    app.store.rename_doc(id, &b.name).map_err(internal)?;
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
    let target = app.store.user_by_email(&b.email).map_err(internal)?.ok_or((StatusCode::NOT_FOUND, "No such user".into()))?;
    if target.id == user.id {
        return Err((StatusCode::BAD_REQUEST, "The document already belongs to you.".into()));
    }
    let had_access = app.store.doc_access(target.id, id).map_err(internal)?.is_some();
    app.store.share_doc(id, target.id, b.can_write).map_err(internal)?;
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
    if let Some(target) = app.store.user_by_email(&b.email).map_err(internal)? {
        app.store.unshare_doc(id, target.id).map_err(internal)?;
        app.store.audit(&user.email, "share.document.remove", &format!("document #{id} {}", target.email));
    }
    Ok(json!({ "ok": true }))
}

fn history(app: &Shared, user: &User, id: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let rows = app.store.doc_history(id, 200).map_err(internal)?;
    let list: Vec<Value> = rows
        .into_iter()
        .map(|(rev, email, name, ts, added, removed)| json!({ "rev": rev, "email": email, "name": name, "ts": ts, "added": added, "removed": removed }))
        .collect();
    Ok(json!({ "history": list }))
}

fn content_at(app: &Shared, user: &User, id: &str, rev: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let rev: i64 = rev.parse().map_err(|_| (StatusCode::BAD_REQUEST, "bad revision".into()))?;
    let content = crate::blocking(|| app.store.doc_content_at(id, rev)).map_err(internal)?;
    Ok(json!({ "rev": rev, "content": content }))
}

fn ops_since(app: &Shared, user: &User, id: &str, query: &str) -> ApiResult {
    let id = owned_or_shared(app, user, id)?;
    let since: i64 = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "since").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let ops = app.store.ops_since(id, since).map_err(internal)?;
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

    /// Whatever the decision about a seat reads is told when it changes, so
    /// that an open document closes at once and not with the next look.
    #[test]
    fn all_that_decides_about_access_is_told() {
        use crate::cloud::Role;
        let (app, niklas) = App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let session = s.create_session(anna.id, 3600).unwrap();
        let cookie = format!("ondura_webmail={session}");
        let basic = "Basic YW5uYUBleGFtcGxlLmNvbTpwdw==".to_string();
        let entry = |header: Option<(header::HeaderName, &str)>, q: WsQuery| {
            let headers = header.map(|(name, value)| (name, value.parse().unwrap())).into_iter().collect();
            Entry { app: app.clone(), headers, ip: "203.0.113.9".parse().unwrap(), q }
        };
        let own = |doc: i64| WsQuery { doc, link: None, share: None };

        let single = s.create_doc(niklas.id, "Plan").unwrap();
        s.share_doc(single, anna.id, true).unwrap();
        let lib = s.create_library(niklas.id, "Team").unwrap();
        s.set_drive_member(lib, anna.id, Role::Editor).unwrap();
        let folder = s.create_drive_folder(lib, None, "Projekt", niklas.id).unwrap();
        let (_, stored) = s.create_drive_doc(lib, Some(folder), "Plan", niklas.id).unwrap();
        let file = s.create_drive_file(lib, Some(folder), "Budget.xlsx", 10, "application/octet-stream", niklas.id).unwrap();
        let sheet = s.start_office_session(file, niklas.id, "Budget.xlsx", "{}", "1-0").unwrap();
        let notebook = s.create_notebook(anna.id, "Notizen", 0).unwrap();
        let page = s.add_notebook_page(notebook, "", "Seite", "", anna.id).unwrap().doc_id;
        let link = s.create_link(stored, true, None).unwrap();
        let share = s.create_item_link(folder, true, None, niklas.id).unwrap();

        let mut read = std::collections::BTreeSet::new();
        for (what, e) in [
            ("a share", entry(Some((header::COOKIE, &cookie)), own(single))),
            ("a library", entry(Some((header::COOKIE, &cookie)), own(stored))),
            ("an open file", entry(Some((header::COOKIE, &cookie)), own(sheet))),
            ("a notebook", entry(Some((header::COOKIE, &cookie)), own(page))),
            ("an app", entry(Some((header::AUTHORIZATION, &basic)), own(single))),
            ("a link", entry(None, WsQuery { doc: 0, link: Some(link), share: None })),
            ("a link to a folder", entry(None, WsQuery { doc: sheet, link: None, share: Some(share) })),
        ] {
            read.append(&mut crate::db::asked::by(|| assert!(e.seat().is_ok_and(|s| s.write), "{what}")));
        }
        assert!(read.len() > 15, "{read:?}");
        // (Two aren't tables, but parts of a query.)
        let missing: Vec<&String> = read.iter().filter(|t| !["sub", "up"].contains(&t.as_str()) && !crate::db::asked::is_told(t)).collect();
        assert!(missing.is_empty(), "add to RIGHTS in db.rs: {missing:?} of {read:?}");

        // It is told by whatever takes a right away, and by nothing else.
        let mut rights = s.rights();
        let mut told = || std::mem::replace(&mut rights, s.rights()).has_changed().unwrap();
        told();
        s.apply_op(single, anna.id, 0, &json!(["Hallo"])).unwrap();
        s.rename_doc(single, "Plan B").unwrap();
        s.renew_session(&session, 100_000).unwrap();
        s.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        s.unshare_doc(single, niklas.id).unwrap(); // (there was none)
        assert!(!told());
        s.unshare_doc(single, anna.id).unwrap();
        assert!(told());
        s.set_drive_member(lib, anna.id, Role::Viewer).unwrap();
        assert!(told());
        s.trash_item(folder, niklas.id).unwrap();
        assert!(told());
        s.delete_session(&session).unwrap();
        assert!(told());
        s.set_password(anna.id, "other").unwrap();
        assert!(told());
        s.update_user(anna.id, None, None, None, Some(false)).unwrap();
        assert!(told());
        app.update_settings(&crate::app::SettingsOverrides { collab_enabled: Some(false), ..Default::default() }).unwrap();
        assert!(told());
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
mod socket_tests {
    use super::*;
    use crate::app::App;
    use crate::websocket::tests::Client;

    /// A document of the test account, opened by two guests.
    async fn two(write: bool) -> (Shared, i64, String, Arc<Pool>, Client, Client) {
        let (app, user) = App::test();
        // The rooms are the same for all tests, the documents aren't.
        static NEXT: AtomicU64 = AtomicU64::new(1000);
        let doc = NEXT.fetch_add(1, Ordering::Relaxed) as i64;
        app.store.db().execute("INSERT INTO collab_docs (id, owner_id, name, created, updated) VALUES (?1, ?2, 'Plan', 0, 0)", [doc, user.id]).unwrap();
        app.store.apply_op(doc, user.id, 0, &json!(["Hallo"])).unwrap();
        let link = format!("/collab/ws?link={}", app.store.create_link(doc, write, None).unwrap());
        let pool = Pool::connections(1000, 1000);
        let mut a = Client::open(&app, &pool, &link, "").await.ok().unwrap();
        let init = a.next("init").await.unwrap();
        assert_eq!((&init["content"], &init["rev"], &init["write"]), (&json!("Hallo"), &json!(1), &json!(write)));
        let mut b = Client::open(&app, &pool, &link, "").await.ok().unwrap();
        b.next("init").await.unwrap();
        assert_eq!(b.next("presence").await.unwrap()["users"].as_array().unwrap().len(), 2);
        (app, doc, link, pool, a, b)
    }

    #[tokio::test]
    async fn changes_reach_everyone_in_order() {
        let (app, doc, link, pool, mut a, mut b) = two(true).await;
        a.say(json!({ "type": "op", "rev": 1, "op": [5, " Welt"] })).await;
        assert_eq!(a.next("ack").await.unwrap()["rev"], 2);
        assert_eq!(b.next("op").await.unwrap()["op"], json!([5, " Welt"]));
        // Behind by one: fitted in.
        b.say(json!({ "type": "op", "rev": 1, "op": ["O, ", 5] })).await;
        assert_eq!(b.next("ack").await.unwrap()["op"], json!(["O, ", 10]));
        assert_eq!(a.next("op").await.unwrap()["rev"], 3);
        // From outside the editor, to both.
        replace_text(&app.store, doc, 0, "Mail", "O, Hallo Welt!").unwrap();
        assert_eq!((a.next("op").await.unwrap()["rev"].clone(), b.next("op").await.unwrap()["rev"].clone()), (json!(4), json!(4)));
        // What can't be done is said, and the text comes again.
        a.say(json!({ "type": "op", "rev": 4, "op": [99] })).await;
        assert_eq!(a.next("error").await.unwrap()["rev"], 4);
        assert!(a.next("reset").await.is_some());
        // Who comes later gets the text with all that, and nothing twice.
        let mut c = Client::open(&app, &pool, &link, "").await.ok().unwrap();
        assert_eq!(c.next("init").await.unwrap()["content"], "O, Hallo Welt!");
        a.say(json!({ "type": "op", "rev": 4, "op": [14, "!"] })).await;
        assert_eq!(c.next("op").await.unwrap()["rev"], 5);
        // Everyone gone: so are the room and what was counted.
        drop((a, b, c));
        while pool.used() > 0 || lock(&ROOMS).contains_key(&doc) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(app.web_room().used(), 0);
    }

    #[tokio::test]
    async fn a_guest_who_may_only_read_changes_nothing() {
        let (app, doc, _, _, mut a, mut b) = two(false).await;
        a.say(json!({ "type": "op", "rev": 1, "op": [5, "!"] })).await;
        assert_eq!(a.next("error").await.unwrap()["message"], "read-only");
        assert_eq!(app.store.doc(doc).unwrap().unwrap().content, "Hallo");
        // A cursor is short, and isn't told each time it moves; but where it
        // stays is.
        for n in 0..200 {
            a.say(json!({ "type": "cursor", "pos": n, "anchor": n })).await;
        }
        a.say(json!({ "type": "cursor", "pos": "x".repeat(10_000) })).await;
        let begun = Instant::now();
        let mut seen = Vec::new();
        while seen.last() != Some(&json!(199)) {
            seen.push(b.next("cursor").await.unwrap()["pos"].clone());
        }
        assert!(seen.len() as u128 <= begun.elapsed().as_millis() / 30 + 3, "{seen:?}");
    }

    /// Nobody waits for the next look: who may no longer is out before
    /// anything more is taken from them or shown to them.
    #[tokio::test]
    async fn who_is_taken_off_is_out_at_once() {
        let (app, doc, link, _, mut a, mut b) = two(true).await;
        let token = link.split_once('=').unwrap().1;
        // From now on they only read, which closes nothing.
        app.store.set_link_write(token, false).unwrap();
        a.say(json!({ "type": "op", "rev": 1, "op": [5, "!"] })).await;
        assert_eq!(a.next("error").await.unwrap()["message"], "read-only");
        app.store.set_link_write(token, true).unwrap();
        a.say(json!({ "type": "op", "rev": 1, "op": [5, "!"] })).await;
        assert_eq!((a.next("ack").await.unwrap()["rev"].clone(), b.next("op").await.unwrap()["rev"].clone()), (json!(2), json!(2)));
        // Out: a change right after isn't made, and none is shown.
        app.store.revoke_link(token).unwrap();
        a.say(json!({ "type": "op", "rev": 2, "op": [6, " Geheim"] })).await;
        replace_text(&app.store, doc, 0, "Mail", "Hallo! Intern").unwrap();
        assert!(a.next("ack").await.is_none());
        assert!(b.next("op").await.is_none());
        assert_eq!(app.store.doc(doc).unwrap().unwrap().content, "Hallo! Intern");
    }

    /// Also somebody who just looks at it.
    #[tokio::test]
    async fn an_idle_document_closes_as_well() {
        let (app, _, link, _, mut a, mut b) = two(false).await;
        let begun = Instant::now();
        // Many changes, one after the other, are one look.
        for n in 0..200 {
            app.store.set_link_write(link.split_once('=').unwrap().1, n % 2 == 0).unwrap();
        }
        app.store.revoke_link(link.split_once('=').unwrap().1).unwrap();
        assert!(a.next("never").await.is_none() && b.next("never").await.is_none());
        assert!(begun.elapsed() < Duration::from_secs(15), "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn guests_give_way_and_count() {
        let (app, _, link, pool, mut a, _b) = two(true).await;
        // Two of them, each with its messages.
        assert_eq!((app.web_room().used(), pool.used()), (2 * GUESTS_ROOM, 2));
        // Their connection is given to someone else.
        let few = Pool::connections(1, 1);
        let mut c = Client::open(&app, &few, &link, "").await.ok().unwrap();
        assert!(c.next("init").await.is_some());
        let _next = few.admit("203.0.113.1".parse().unwrap()).unwrap();
        assert!(c.next("never").await.is_none());
        a.say(json!({ "type": "op", "rev": 1, "op": [5, "!"] })).await;
        assert!(a.next("ack").await.is_some());
    }

    #[tokio::test]
    async fn who_fetches_nothing_starts_again() {
        let waiting = Waiting::default();
        let text = |n: usize| Utf8Bytes::from("x".repeat(n));
        (1..=3).for_each(|n| waiting.push(n, &text(10)));
        assert_eq!((waiting.next().await.0, waiting.next().await.0), (1, 2));
        // Too much to keep: only that, then what follows.
        (4..=9).for_each(|n| waiting.push(n, &text(1 << 20)));
        waiting.push(10, &text(5));
        let mut left = Vec::new();
        while !lock(&waiting.texts).0.is_empty() {
            let (rev, text) = waiting.next().await;
            left.push((rev, text.len()));
        }
        assert_eq!(left, [(0, RESET.len()), (8, 1 << 20), (9, 1 << 20), (10, 5)]);
        assert_eq!(lock(&waiting.texts).1, 0);
        // Many small ones as well.
        (0..5000).for_each(|n| waiting.push(n, &text(1)));
        assert!(lock(&waiting.texts).0.len() <= 1024);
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
