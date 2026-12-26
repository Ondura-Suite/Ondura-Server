//! HTTPS front end: ActiveSync, EWS, Autodiscover and the Admin Center.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use hyper::body::{Frame, SizeHint};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;
use tracing::{debug, info, warn};

use crate::app::Shared;
use crate::auth::{self, LoginError};
use crate::netlimit::{self, Hold, Pace, Pool};
use crate::store::User;
use crate::{admin, autodiscover, eas, ews, webmail};

/// Address of the client (after trusted proxies).
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub IpAddr);

/// The connection a request came over (see [`Pool`]). A WebSocket keeps it.
#[derive(Clone)]
pub struct Line(pub Arc<Hold>);

/// A page, picture or the search index of the documentation. Anyone can ask
/// for them: each is made once.
fn docs_response(rest: &str) -> Response {
    type Pages = std::collections::HashMap<&'static str, Bytes>;
    static PAGES: std::sync::LazyLock<Pages> = std::sync::LazyLock::new(|| {
        let page = |p: &crate::docs::Page| crate::docs::html_page(p, crate::docs::Links::Server, env!("CARGO_PKG_VERSION"));
        crate::docs::PAGES.iter().map(|p| (p.slug, Bytes::from(page(p)))).collect()
    });
    static INDEX: std::sync::LazyLock<Bytes> = std::sync::LazyLock::new(|| crate::docs::search_index(crate::docs::Links::Server).into());
    let (body, ctype) = if rest == "search.json" {
        (Some(INDEX.clone()), "application/json")
    } else if let Some(name) = rest.strip_prefix("screenshots/") {
        (crate::docs::picture(name).map(Bytes::from_static), "image/png")
    } else {
        let slug = if rest.is_empty() { "index" } else { rest.trim_end_matches(".html").trim_end_matches('/') };
        (PAGES.get(slug).cloned(), "text/html; charset=utf-8")
    };
    let Some(body) = body else { return StatusCode::NOT_FOUND.into_response() };
    let mut r = crate::filebody::shared(vec![body]);
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    static CSP: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!("default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; script-src {}; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'", crate::i18n::script_hash(crate::docs::SCRIPT))
    });
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(&CSP).unwrap_or(HeaderValue::from_static("default-src 'none'")));
    r
}

/// Identifies the product and version. The Ondura Mail app uses this header to
/// recognise that it is talking to an Ondura Server rather than Exchange.
pub const SERVER_ID: &str = concat!("Ondura-Server/", env!("CARGO_PKG_VERSION"));

pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/collab/ws", axum::routing::get(crate::collab::server::ws_route))
        .route("/api/v1/ws", axum::routing::get(crate::api::ws_route))
        .route("/api/v1/agent/ws", axum::routing::get(crate::agents::ws_route))
        .fallback(dispatch)
        .layer(axum::middleware::from_fn_with_state(app.clone(), known_host))
        .layer(axum::middleware::map_response(stamp_server))
        .with_state(app)
}

/// `[http] only_known_hosts`: requests for a name that isn't one of the
/// server's are refused before anything else looks at them.
async fn known_host(State(app): State<Shared>, req: Request, next: axum::middleware::Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).or_else(|| req.uri().authority().map(|a| a.as_str())).unwrap_or("").to_string();
    match app.cfg.host_allowed(&host, |d| app.store.is_local_domain(d)) {
        Ok(true) => next.run(req).await,
        Ok(false) => {
            debug!(%host, "HTTP request for an unknown host name refused");
            (StatusCode::MISDIRECTED_REQUEST, "This server does not serve this host name.\n").into_response()
        }
        Err(e) => not_checked(&e),
    }
}

/// `[http] hsts`: browsers use only HTTPS for the host name for a year.
async fn hsts(mut res: Response) -> Response {
    res.headers_mut().insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    res
}

/// Add the Ondura identification header to every response.
async fn stamp_server(mut res: Response) -> Response {
    res.headers_mut().insert("X-Ondura-Server", HeaderValue::from_static(SERVER_ID));
    res
}

/// A challenge file certbot left in `<data_dir>/acme` (see `certificate.rs`).
fn acme_challenge(app: &Shared, path: &str) -> Response {
    match crate::certificate::challenge_file(&app.cfg.data_dir, path).and_then(|f| std::fs::read(f).ok()) {
        Some(body) => ([(header::CONTENT_TYPE, "text/plain")], body).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Unauthenticated server-identification document, so a client can confirm this
/// is an Ondura Server and learn its endpoints before signing in.
fn ondura_identity(app: &Shared) -> Response {
    let host = &app.cfg.hostname;
    // "OnduraClient" is the native API this server offers to the Ondura client;
    // other clients use EWS/ActiveSync.
    let mut protocols = vec!["OnduraClient", "EWS", "ActiveSync", "Autodiscover", "SMTP"];
    if app.collab_enabled() {
        protocols.push("Collab");
    }
    let body = serde_json::json!({
        "product": "Ondura Server",
        "vendor": "Ondura",
        "identifier": "ondura-server",
        "version": env!("CARGO_PKG_VERSION"),
        "hostname": host,
        "protocols": protocols,
        "features": {
            "webmail": app.cfg.http.webmail,
            "adminCenter": app.cfg.http.admin_center,
            "collab": app.collab_enabled(),
            // The apps switched on (see `features`).
            "apps": crate::features::active_json(app),
        },
        "endpoints": {
            "clientApi": format!("https://{host}/api/{}", crate::api::API_VERSION),
            "clientApiWebsocket": format!("wss://{host}/api/{}/ws", crate::api::API_VERSION),
            "ews": format!("https://{host}/EWS/Exchange.asmx"),
            "activesync": format!("https://{host}/Microsoft-Server-ActiveSync"),
            "autodiscover": format!("https://{host}/autodiscover/autodiscover.xml"),
            "webmail": if app.cfg.http.webmail { Some(format!("https://{host}/mail")) } else { None },
            "collab": if app.collab_enabled() { Some(format!("https://{host}/collab")) } else { None },
            "collabWebsocket": if app.collab_enabled() { Some(format!("wss://{host}/collab/ws")) } else { None },
        },
    });
    axum::Json(body).into_response()
}

pub(crate) fn client_ip(app: &Shared, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let trusted = app.cfg.http.trusted_proxies.contains(&peer) || (app.cfg.http.behind_proxy && peer.is_loopback());
    if headers.contains_key("X-Forwarded-For") {
        let https = headers.get("X-Forwarded-Proto").and_then(|v| v.to_str().ok()).is_some_and(|v| v.trim().eq_ignore_ascii_case("https"));
        crate::health::note_forwarded(peer, trusted, https);
    }
    if trusted
        && let Some(ip) = headers
            .get("X-Forwarded-For")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next_back())
            .and_then(|v| v.trim().parse().ok())
        {
            return ip;
        }
    peer
}

pub fn unauthorized() -> Response {
    let mut r = (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Ondura Server\""));
    r
}

/// HTTP Basic authentication of a request.
/// Defence-in-depth CSRF check: when a browser sends an `Origin` on a mutating
/// request, require it to match the `Host`. Absent `Origin` (native clients,
/// same-origin GETs) passes, since those are already guarded by the custom
/// request header and the `SameSite=Strict` session cookie.
/// HTTP/2 carries the authority in the `:authority` pseudo-header instead of a
/// `Host` header. Copy it into `Host` so handlers that read `Host` (notably the
/// CSRF Origin check) behave the same on HTTP/2 and HTTP/1.1.
fn normalize_host(headers: &mut HeaderMap, uri: &axum::http::Uri) {
    if headers.contains_key(header::HOST) {
        return;
    }
    if let Some(value) = uri.authority().and_then(|a| HeaderValue::from_str(a.as_str()).ok()) {
        headers.insert(header::HOST, value);
    }
}

pub fn origin_ok(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("Origin").and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let origin_host = origin.split("://").nth(1).unwrap_or("");
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    !host.is_empty() && origin_host.eq_ignore_ascii_case(host)
}

/// Percent-decoding (`%C3%A4`); in a query or a form (`form`) `+` is a
/// space. A `%` that isn't followed by two hex digits stays as it is.
pub fn percent_decode(s: &str, form: bool) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16)).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(i + 1), hex(i + 2))
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(if form && b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The sign-in couldn't be checked (the database, the directory an account's
/// password is kept in): temporary, says nothing about the password.
pub(crate) fn not_checked(e: &anyhow::Error) -> Response {
    warn!("sign-in not checked: {e:#}");
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "30")], "The sign-in can't be checked right now").into_response()
}

/// `429` for a locked sign-in, with the time until a new try makes sense.
fn locked_response() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "900")], "Too many failed logins").into_response()
}

pub async fn basic_auth(app: &Shared, headers: &HeaderMap, ip: IpAddr) -> std::result::Result<User, Box<Response>> {
    basic_login(app, headers, ip, true).await
}

/// HTTP Basic sign-in of the Ondura client (`/api/v1`): like [`basic_auth`],
/// but a sign-in refused for a reason the client can act on says so (`403`
/// with `appPassword`: sign in through the browser; `network`: not from here).
pub async fn client_auth(app: &Shared, headers: &HeaderMap, ip: IpAddr) -> std::result::Result<User, Box<Response>> {
    let Some((login, password)) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(auth::parse_basic) else {
        return Err(Box::new(unauthorized()));
    };
    let store = app.store.clone();
    let name = login.clone();
    let res = tokio::task::spawn_blocking(move || auth::login_client(&store, &login, &password, Some(ip))).await;
    if let Ok(Err(e)) = &res {
        crate::audit::app_sign_in_failed(app, "Ondura app", &name, e, ip);
    }
    match res {
        Ok(Err(LoginError::AppPasswordNeeded)) => Err(Box::new((StatusCode::FORBIDDEN, axum::Json(serde_json::json!({ "error": "This account signs in to apps with app passwords only.", "appPassword": true }))).into_response())),
        Ok(Err(LoginError::Network)) => Err(Box::new((StatusCode::FORBIDDEN, axum::Json(serde_json::json!({ "error": "Sign-in from this network is not allowed for this account.", "network": true }))).into_response())),
        Ok(Ok(u)) if u.mailbox => {
            signed_in(u.id);
            Ok(u)
        }
        Ok(Err(LoginError::Locked)) => Err(Box::new(locked_response())),
        Ok(Err(LoginError::Internal(e))) => {
            Err(Box::new(not_checked(&e)))
        }
        _ => Err(Box::new(unauthorized())),
    }
}

/// HTTP Basic sign-in with the account or an app password; `mailbox` asks
/// for an account with a mailbox.
pub async fn basic_login(app: &Shared, headers: &HeaderMap, ip: IpAddr, mailbox: bool) -> std::result::Result<User, Box<Response>> {
    let Some((login, password)) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(auth::parse_basic) else {
        return Err(Box::new(unauthorized()));
    };
    let store = app.store.clone();
    let name = login.clone();
    let res = tokio::task::spawn_blocking(move || auth::login_app(&store, &login, &password, Some(ip))).await;
    if let Ok(Err(e)) = &res {
        crate::audit::app_sign_in_failed(app, "apps", &name, e, ip);
    }
    match res {
        // EWS, ActiveSync and Autodiscover are mail/PIM protocols, so an account
        // without a mailbox cannot use them even though its credentials are valid.
        Ok(Ok(u)) if mailbox && !u.mailbox => Err(Box::new(unauthorized())),
        Ok(Ok(u)) => {
            signed_in(u.id);
            Ok(u)
        }
        Ok(Err(LoginError::Locked)) => Err(Box::new(locked_response())),
        Ok(Err(LoginError::Internal(e))) => {
            Err(Box::new(not_checked(&e)))
        }
        _ => Err(Box::new(unauthorized())),
    }
}

/// The request being handled.
struct Handled {
    /// Its connection; none when that is a proxy's, with the requests of many.
    line: Option<Arc<Hold>>,
    /// What it keeps in memory.
    room: Arc<Hold>,
    /// How much of that is for reading it as JSON.
    json: AtomicUsize,
}

tokio::task_local! {
    static HANDLED: Handled;
}

/// The request being handled is from someone signed in: its connection and
/// memory count for the account and stay when others need room.
pub fn signed_in(account: i64) {
    let _ = HANDLED.try_with(|h| {
        if let Some(line) = &h.line {
            line.signed_in(account, MAX_CONNECTIONS_PER_ACCOUNT);
        }
        h.room.belongs_to(account);
    });
}

/// How much one request of a phone or mail program may read, and how long
/// its answer gets. They ask for hundreds of messages at once, in any number
/// of folders and as often as they like, and each can have fifty megabytes.
/// What is left over they get with their next request.
pub struct Room {
    read: AtomicUsize,
    told: AtomicUsize,
}

impl Room {
    pub fn new(read: usize, told: usize) -> Room {
        Room { read: AtomicUsize::new(read), told: AtomicUsize::new(told) }
    }

    /// Whether there is room for more. There always is for the first.
    pub fn is_left(&self) -> bool {
        self.read.load(Ordering::Relaxed) > 0 && self.told.load(Ordering::Relaxed) > 0
    }

    /// Runs `make`, which reads something of `size` bytes, with that counted
    /// as the memory it needs meanwhile. `None` when there is no room for it.
    pub fn read<T>(&self, size: i64, make: impl FnOnce() -> T) -> Option<T> {
        if !self.is_left() {
            return None;
        }
        let taken = Taken::of(size)?;
        let made = make();
        drop(taken);
        self.spend(size);
        Some(made)
    }

    /// Counts `size` bytes that are gone through one after the other, so that
    /// only the time they take matters.
    pub fn spend(&self, size: i64) {
        self.read.store(self.read.load(Ordering::Relaxed).saturating_sub(usize::try_from(size).unwrap_or(0)), Ordering::Relaxed);
    }

    /// Counts a piece of the answer, which is kept until the client has
    /// fetched all of it.
    pub fn tell(&self, size: usize) {
        let left = if HANDLED.try_with(|h| h.room.grow(size)).unwrap_or(true) { self.told.load(Ordering::Relaxed).saturating_sub(size) } else { 0 };
        self.told.store(left, Ordering::Relaxed);
    }
}

/// Memory that something takes while the request is handled, counted until
/// this is dropped.
pub struct Taken(usize);

impl Taken {
    /// `None` when there is no room for it.
    pub fn of(size: i64) -> Option<Taken> {
        let size = usize::try_from(size).unwrap_or(0);
        HANDLED.try_with(|h| h.room.grow(size)).unwrap_or(true).then_some(Taken(size))
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let _ = HANDLED.try_with(|h| h.room.shrink(self.0));
    }
}

/// There is no memory for something right now.
#[derive(Debug)]
pub struct NoRoom;

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Too many large requests at once. Please try again shortly.")
    }
}

impl std::error::Error for NoRoom {}

/// Room for a list that is `size` bytes of text in the database: read, taken
/// apart, put together for the answer and written, it takes several times that.
pub fn room_for_list(size: i64) -> anyhow::Result<Taken> {
    Taken::of(size.saturating_mul(8)).ok_or_else(|| NoRoom.into())
}

/// What a request in JSON may take in memory once it has been read.
const MOST_JSON: usize = 64 << 20;

/// Read a request in JSON. Small values take many times their text: 100 MB of
/// `{"":0},{"":0},…` would be 10 GB, and some requests are read before anybody
/// has signed in. So what it is going to take is worked out first, and counted
/// while the request is handled.
pub fn json<'a, T: serde::Deserialize<'a>>(body: &'a [u8]) -> std::result::Result<T, (StatusCode, String)> {
    // A short text can't have many values.
    if body.len() >= 64 * 1024 {
        let size = json_size(body);
        if size > MOST_JSON {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "invalid request: too many parts".into()));
        }
        // Its strings are copied. Several steps may read the same request, one
        // after the other: it is counted once.
        let size = size + body.len();
        let fits = |h: &Handled| {
            let counted = h.json.load(Ordering::Relaxed);
            let fits = size <= counted || h.room.grow(size - counted);
            if fits {
                h.json.store(size.max(counted), Ordering::Relaxed);
            }
            fits
        };
        if !HANDLED.try_with(fits).unwrap_or(true) {
            return Err((StatusCode::SERVICE_UNAVAILABLE, NoRoom.to_string()));
        }
    }
    serde_json::from_slice(body).map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid request: {e}")))
}

/// About what the values of a text in JSON take besides its strings. More
/// than `MOST_JSON` isn't counted to the end.
fn json_size(text: &[u8]) -> usize {
    let ends = |b: u8| (b == b'"') | (b == b'\\');
    let (mut size, mut at) = (0, 0);
    while at < text.len() && size <= MOST_JSON {
        size += match text[at] {
            b'{' => 700,
            b'[' => 130,
            b':' => 64,
            b',' => 40,
            b'"' => {
                at += 1;
                while at < text.len() && text[at] != b'"' {
                    // Attached files are strings of many megabytes.
                    let plain = text[at..].as_chunks::<64>().0.iter().take_while(|c| !c.iter().fold(false, |found, b| found | ends(*b))).count();
                    at += 64 * plain;
                    while at < text.len() && !ends(text[at]) {
                        at += 1;
                    }
                    if text.get(at) == Some(&b'\\') {
                        at += 2;
                    }
                }
                32
            }
            _ => 0,
        };
        at += 1;
    }
    size
}

/// How long a client may take for the next piece of an upload.
const UPLOAD_STALL: Duration = Duration::from_secs(60);

/// The body of a request. It is read whole before the request is handled
/// (also before its sign-in is checked), so `room` counts its memory: for
/// each client address and in all. Without that a stranger could fill the
/// server's memory with a few dozen large uploads that are never finished.
async fn receive(req: Request, limit: usize, room: &Hold) -> std::result::Result<Bytes, Box<Response>> {
    let too_large = || Box::new((StatusCode::PAYLOAD_TOO_LARGE, "Request too large").into_response());
    let length = content_length(req.headers());
    if length.is_some_and(|n| n > limit) {
        return Err(too_large());
    }
    let mut received: Vec<u8> = Vec::new();
    let mut body = Pieces::of(req);
    while let Some(chunk) = body.next(room).await? {
        let len = received.len() + chunk.len();
        if len > limit {
            return Err(too_large());
        }
        if len > received.capacity() {
            // As much as has come, not as much as was announced.
            let size = length.filter(|n| (len..=2 * len).contains(n)).unwrap_or((2 * len).min(limit));
            if !room.set(size) {
                return Err(Box::new(no_room()));
            }
            received.reserve_exact(size - received.len());
        }
        received.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(received))
}

/// How much a request says it brings.
fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok())
}

/// The body of a request as it comes.
struct Pieces {
    stream: axum::body::BodyDataStream,
    pace: Pace,
}

impl Pieces {
    fn of(req: Request) -> Pieces {
        Pieces { stream: req.into_body().into_data_stream(), pace: Pace::start() }
    }

    /// The next piece, `None` after the last. An error when the client is too
    /// slow or `room` is needed for others.
    async fn next(&mut self, room: &Hold) -> std::result::Result<Option<Bytes>, Box<Response>> {
        let too_slow = || Box::new((StatusCode::REQUEST_TIMEOUT, "The upload takes too long").into_response());
        let next = tokio::select! {
            next = tokio::time::timeout(UPLOAD_STALL, futures::StreamExt::next(&mut self.stream)) => next,
            _ = room.ended() => return Err(Box::new(no_room())),
        };
        let chunk = match next {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(_))) => return Err(Box::new((StatusCode::BAD_REQUEST, "Request cut short").into_response())),
            Ok(None) => return Ok(None),
            Err(_) => return Err(too_slow()),
        };
        if self.pace.keeps_up(chunk.len()).is_err() {
            return Err(too_slow());
        }
        Ok(Some(chunk))
    }
}

/// The body of a request that is handled while it comes, for files that go to
/// the disk and not into memory.
pub struct Incoming<'a> {
    pieces: Pieces,
    length: Option<usize>,
    line: Option<Arc<Hold>>,
    room: &'a Arc<Hold>,
}

impl Incoming<'_> {
    /// How much there will be, where the client says it.
    pub fn length(&self) -> Option<usize> {
        self.length
    }

    pub async fn next(&mut self) -> std::result::Result<Option<Bytes>, Box<Response>> {
        self.pieces.next(self.room).await
    }

    /// Everything has come: from here on the request is seen through while
    /// this lives. `None` when its room was given to others.
    pub fn busy(&self) -> Option<impl Sized + use<>> {
        Some((self.line.as_ref().map(|l| l.busy()), self.room.busy()?))
    }
}

/// Too much is being received or waits to be fetched, by this client or in all.
pub fn no_room() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "5")], "Too many large transfers at once, try again shortly").into_response()
}

/// What an answer keeps in memory that is made while it is sent, such as a
/// file read from the disk.
const PIECE: usize = 128 * 1024;

/// The answer with its memory counted until the client has fetched it.
/// Nothing makes a client do that: with a few connections that ask and read
/// nothing, all the memory would soon be full of answers.
async fn on_its_way(res: Response, room: Arc<Hold>) -> Response {
    let (parts, body) = res.into_parts();
    let size = body.size_hint().exact();
    if size == Some(0) {
        return Response::from_parts(parts, body);
    }
    if !room.set(size.map_or(PIECE, |n| usize::try_from(n).unwrap_or(usize::MAX))) {
        return no_room();
    }
    if size.is_none() {
        return Response::from_parts(parts, Body::new(Sending { body, _room: room }));
    }
    match axum::body::to_bytes(body, usize::MAX).await {
        Ok(data) => Response::from_parts(parts, Body::from(Bytes::from_owner(Kept { data, _room: room }))),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// An answer in memory. The web server lets go of it when the last of it has
/// been sent.
struct Kept {
    data: Bytes,
    _room: Arc<Hold>,
}

impl AsRef<[u8]> for Kept {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// An answer that is made while it is sent.
struct Sending {
    body: Body,
    _room: Arc<Hold>,
}

impl HttpBody for Sending {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<std::result::Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The script files of the server itself: the service worker, the audio
/// worklets of calls and the documentation's search.
fn own_script(path: &str) -> bool {
    path == "/mail/sw.js" || path == "/admin/sw.js" || (path.starts_with("/mail/denoise/") && path.ends_with(".js")) || path.starts_with("/docs/")
}

/// Whether `ip` is one client's. Behind a proxy that doesn't pass the
/// client's address on, everyone shares the proxy's: only the total counts
/// then.
pub fn one_client(app: &Shared, ip: IpAddr, peer: IpAddr) -> bool {
    !(app.cfg.http.behind_proxy && ip == peer)
}

async fn dispatch(State(app): State<Shared>, req: Request) -> Response {
    let peer = req.extensions().get::<Peer>().map(|p| p.0).unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let ip = client_ip(&app, peer, req.headers());
    let line = req.extensions().get::<Line>().map(|l| l.0.clone()).filter(|_| ip == peer);
    let room = app.web_room().begin(ip, one_client(&app, ip, peer), line.as_deref());
    if let Some(account) = line.as_ref().and_then(|l| l.account()) {
        room.belongs_to(account);
    }
    let work = app.rooms.web_turns.run(Some(&room), answer(app.clone(), req, ip, line.clone(), &room));
    let res = HANDLED.scope(Handled { line, room: room.clone(), json: AtomicUsize::new(0) }, work).await;
    on_its_way(res, room).await
}

/// The answer for what an administrator turned off.
fn switched_off(app: &Shared, path: &str) -> Option<Response> {
    // Parts of the web server that were stopped (see `services`).
    if crate::services::web_part(path).is_some_and(|part| !app.services.is_on(part)) {
        return Some(crate::services::stopped_response());
    }
    // Features that were switched off (see `features`).
    crate::features::feature_of(path).filter(|f| !crate::features::on(app, f)).map(crate::features::off_response)
}

async fn answer(app: Shared, req: Request, ip: IpAddr, line: Option<Arc<Hold>>, room: &Arc<Hold>) -> Response {
    let raw_path = req.uri().path().to_string();
    let path = req.uri().path().to_ascii_lowercase();
    let query = req.uri().query().unwrap_or_default().to_string();
    let method = req.method().clone();
    let mut headers = req.headers().clone();
    normalize_host(&mut headers, req.uri());
    debug!(%method, %path, %ip, "HTTP request");
    // Only the server's own script files are given out as script. A stored
    // file (an upload, an attachment) asked for as one is refused, so it
    // can't be run in a page of this site.
    if req.headers().get("Sec-Fetch-Dest").and_then(|v| v.to_str().ok()).is_some_and(|d| matches!(d, "script" | "worker" | "sharedworker" | "serviceworker" | "audioworklet" | "paintworklet"))
        && !own_script(&path)
    {
        return (StatusCode::FORBIDDEN, "Not a script").into_response();
    }
    let length = content_length(&headers);
    if crate::nextcloud::stores_file(&method, &raw_path) && length.is_none_or(|n| n > app.largest_request()) {
        if let Some(off) = switched_off(&app, &path) {
            return off;
        }
        let body = Incoming { pieces: Pieces::of(req), length, line, room };
        return crate::nextcloud::store_large(&app, &raw_path, &headers, body, ip).await;
    }
    let body = match receive(req, app.largest_request(), room).await {
        Ok(b) => b,
        Err(refused) => return *refused,
    };
    // From here on the request is seen through.
    let (_line, Some(_room)) = (line.as_ref().map(|l| l.busy()), room.busy()) else { return no_room() };

    if let Some(off) = switched_off(&app, &path) {
        return off;
    }

    // Apps under host names of their own (`[http.apps]`).
    if !app.cfg.http.apps.is_empty() && (method == axum::http::Method::GET || method == axum::http::Method::HEAD) {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
        if let Some(to) = crate::apphosts::redirect(&app.cfg, if plain { "http" } else { "https" }, host, &raw_path, &query) {
            return Redirect::temporary(&to).into_response();
        }
        if app.cfg.http.webmail && crate::apphosts::serves_app(&app.cfg, host, &path) {
            return webmail::shell(&app, &path, &headers);
        }
    }
    match path.trim_end_matches('/') {
        "/microsoft-server-activesync" => {
            if method == axum::http::Method::OPTIONS && !headers.contains_key(header::AUTHORIZATION) {
                return unauthorized();
            }
            match basic_auth(&app, &headers, ip).await {
                Ok(user) => eas::handle(app.clone(), user, method, &query, &headers, body, ip).await,
                Err(r) => *r,
            }
        }
        "/ews/exchange.asmx" | "/ews/services.wsdl" => match basic_auth(&app, &headers, ip).await {
            Ok(user) => ews::handle(app.clone(), user, &headers, body, ip).await,
            Err(r) => *r,
        },
        p if p.starts_with("/autodiscover/autodiscover.json") => autodiscover::json(&app, &path, &query),
        "/autodiscover/autodiscover.xml" => autodiscover::xml(&app, &headers, &body, ip).await,
        p if p.starts_with("/.well-known/acme-challenge/") => acme_challenge(&app, &raw_path),
        "/.well-known/ondura-server" | "/ondura-server" => ondura_identity(&app),
        "/.well-known/ondura-federation" => match crate::federation::discovery(&app) {
            Some(doc) => axum::Json(doc).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        p if p.starts_with("/federation/v1/") => crate::federation::handle(&app, &method, p, &headers, &body, ip).await,
        // The BIMI logo: fetched by mail providers, so without signing in.
        crate::bimi::PATH => crate::bimi::response(&app.store),
        "/.well-known/caldav" => Redirect::permanent("/caldav/").into_response(),
        "/.well-known/carddav" => Redirect::permanent("/carddav/").into_response(),
        p if p == "/carddav" || p.starts_with("/carddav/") => match basic_login(&app, &headers, ip, false).await {
            Ok(user) => crate::dav_pim::carddav(app.clone(), user, method, &raw_path, &headers, body).await,
            Err(r) => *r,
        },
        p if p == "/caldav" || p.starts_with("/caldav/") => match basic_login(&app, &headers, ip, false).await {
            Ok(user) => crate::caldav::handle(app.clone(), user, method, &raw_path, &headers, body).await,
            Err(r) => *r,
        },
        "" => {
            if app.cfg.http.webmail {
                webmail::shell(&app, &path, &headers)
            } else {
                Redirect::temporary("/admin/").into_response()
            }
        }
        // Each app has its own URL; all serve the same SPA shell, which reads the
        // path to decide which app to open. The API and assets stay under /mail.
        p if p == "/files" || p.starts_with("/files/") || p == "/sites" || p.starts_with("/sites/") || p == "/sharepoint" || p.starts_with("/sharepoint/") || p == "/tasks" || p.starts_with("/tasks/") || p == "/notes" || p.starts_with("/notes/") || p == "/chat" || p.starts_with("/chat/") || p == "/meet" || p.starts_with("/meet/") || p == "/forms" || p.starts_with("/forms/") || p.starts_with("/book/") || p == "/bookings" || p == "/dms" || p.starts_with("/dms/") || p == "/auth" || p.starts_with("/auth/") => {
            if app.cfg.http.webmail && method == axum::http::Method::GET {
                webmail::shell(&app, &path, &headers)
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        // The documentation of this version.
        "/docs" if path.ends_with('/') => docs_response(""),
        "/docs" => Redirect::permanent("/docs/").into_response(),
        p if p.starts_with("/docs/") && method == axum::http::Method::GET => docs_response(&p["/docs/".len()..]),
        p if p == "/scim/v2" || p.starts_with("/scim/v2/") => crate::scim::handle(&app, &method, &raw_path, &query, &headers, &body).await,
        // The token in the address has capital letters.
        p if p.starts_with("/app-login/") => crate::app_login::serve(&app, &method, &raw_path, &headers, &body, ip),
        p if p.starts_with("/admin") => {
            if !app.cfg.http.admin_center {
                return StatusCode::NOT_FOUND.into_response();
            }
            admin::handle(app.clone(), method, &path, &query, &headers, body, ip).await
        }
        p if p.starts_with("/mail") => {
            if !app.cfg.http.webmail {
                return StatusCode::NOT_FOUND.into_response();
            }
            webmail::handle(app.clone(), method, &path, &query, &headers, body, ip).await
        }
        p if p.starts_with("/collab/api") => crate::collab::server::handle(app.clone(), method, &path, &query, &headers, body, ip).await,
        // The document archive for Paperless-ngx apps (every /api/ path but Ondura's own /api/v1).
        p if crate::dms::paperless::claims(p) => crate::dms::paperless::handle(app.clone(), method, &path, &query, &headers, body, ip).await,
        // Nextcloud-compatible surface (status.php, OCS, Login Flow v2, WebDAV, previews, avatars, Notes API).
        p if crate::nextcloud::claims(p) => {
            crate::nextcloud::serve(app.clone(), method, &raw_path, &query, &headers, body, ip).await
        }
        p if p == "/api" || p.starts_with("/api/") => crate::api::handle(app.clone(), method, &path, &query, &headers, body, ip).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn serve_conn<S>(router: Router, io: S, peer: SocketAddr, hold: Arc<Hold>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let line = Line(hold.clone());
    let svc = tower::service_fn(move |mut req: Request<hyper::body::Incoming>| {
        let router = router.clone();
        req.extensions_mut().insert(Peer(peer.ip()));
        req.extensions_mut().insert(line.clone());
        async move { router.oneshot(req.map(Body::new)).await }
    });
    // A connection that sends no request for a minute is closed (also one
    // kept open between requests; browsers and apps open a new one), and an
    // HTTP/2 connection that no longer answers pings: otherwise a few
    // addresses could hold every connection of the listener open for nothing.
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(60)).max_buf_size(64 * 1024);
    builder.http2().timer(hyper_util::rt::TokioTimer::new()).keep_alive_interval(Some(Duration::from_secs(60))).keep_alive_timeout(Duration::from_secs(20)).max_concurrent_streams(100);
    let served = builder.serve_connection_with_upgrades(TokioIo::new(io), TowerToHyperService::new(svc));
    tokio::select! {
        r = served => if let Err(e) = r {
            debug!(%peer, "HTTP connection: {e}");
        },
        _ = hold.ended() => debug!(%peer, "HTTP connection ended to make room for others"),
    }
}

/// Maximum simultaneous HTTP(S) connections across all clients.
const MAX_CONNECTIONS: usize = 4096;
/// Maximum simultaneous HTTP(S) connections from a single remote IP, and of
/// an account once it has signed in.
const MAX_CONNECTIONS_PER_IP: usize = 256;
pub const MAX_CONNECTIONS_PER_ACCOUNT: usize = 300;

pub async fn serve_https(app: Shared, addr: SocketAddr) -> Result<()> {
    let Some(tls) = app.https_tls.clone() else {
        warn!(%addr, "no TLS certificate configured, HTTPS listener disabled");
        return Ok(());
    };
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind HTTPS {addr}: {e}"))?;
    info!(%addr, "HTTPS listening");
    let acceptor = TlsAcceptor::from(tls);
    let router = if app.cfg.http.hsts { router(app).layer(axum::middleware::map_response(hsts)) } else { router(app) };
    let pool = Pool::connections(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_IP);
    loop {
        let (tcp, peer) = netlimit::accept(&listener, "HTTPS").await;
        let Some(hold) = pool.admit(peer.ip()) else {
            debug!(%peer, "HTTPS connection refused: limit reached");
            continue;
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            let handshake = tokio::time::timeout(Duration::from_secs(20), acceptor.accept(tcp));
            match tokio::select! { r = handshake => r, _ = hold.ended() => return } {
                Ok(Ok(stream)) => serve_conn(router, stream, peer, hold).await,
                Ok(Err(e)) => debug!(%peer, "TLS handshake failed: {e}"),
                Err(_) => debug!(%peer, "TLS handshake timeout"),
            }
        });
    }
}

/// Plain HTTP: the full service behind a reverse proxy, otherwise only a
/// redirect to HTTPS.
pub async fn serve_http(app: Shared, addr: SocketAddr) -> Result<()> {
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind HTTP {addr}: {e}"))?;
    info!(%addr, behind_proxy = app.cfg.http.behind_proxy, "HTTP listening");
    let router = if app.cfg.http.behind_proxy {
        router(app.clone())
    } else {
        let acme = app.clone();
        Router::new().fallback(move |req: Request| {
            let acme = acme.clone();
            async move {
                // The host name asked for, if it is one of the server's (an app's own host stays).
                let asked = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).map(crate::config::strip_port).filter(|h| acme.cfg.is_own_host(h));
                let host = asked.map(str::to_ascii_lowercase).unwrap_or_else(|| acme.cfg.hostname.clone());
                // Let's Encrypt's HTTP-01 check (`ondura-server certificate`) is answered here, not redirected.
                if req.uri().path().starts_with("/.well-known/acme-challenge/") {
                    return acme_challenge(&acme, req.uri().path());
                }
                // [http] redirect_http = false: the web app (and everything
                // else) not over plain HTTP. What clients look up on port 80
                // – Autodiscover, the server's identity, CalDAV/CardDAV – is
                // still sent on to HTTPS.
                let lookup = {
                    let p = req.uri().path().to_ascii_lowercase();
                    p.starts_with("/autodiscover/") || p.starts_with("/.well-known/")
                };
                if !acme.cfg.http.redirect_http && !lookup {
                    return (StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], format!("This server only answers over HTTPS: https://{host}/\n")).into_response();
                }
                let pq = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
                Redirect::permanent(&format!("https://{host}{pq}")).into_response()
            }
        })
        .layer(axum::middleware::from_fn_with_state(app.clone(), known_host))
    };
    let _ = Arc::strong_count(&app);
    // Behind a reverse proxy every connection shares the proxy's IP, so a
    // per-IP cap would throttle all users together; fall back to the global cap.
    let per_ip = if app.cfg.http.behind_proxy { MAX_CONNECTIONS } else { MAX_CONNECTIONS_PER_IP };
    let pool = Pool::connections(MAX_CONNECTIONS, per_ip);
    loop {
        let (tcp, peer) = netlimit::accept(&listener, "HTTP").await;
        let Some(hold) = pool.admit(peer.ip()) else {
            debug!(%peer, "HTTP connection refused: limit reached");
            continue;
        };
        let router = router.clone();
        tokio::spawn(serve_conn(router, tcp, peer, hold));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    /// Asks over a connection that keeps nothing on its way.
    async fn ask(app: &Shared, pool: &Arc<Pool>, request: &str) -> tokio::io::DuplexStream {
        use tokio::io::AsyncWriteExt;
        let (mut c, s) = tokio::io::duplex(4096);
        let peer: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        tokio::spawn(serve_conn(router(app.clone()), s, peer, pool.admit(peer.ip()).unwrap()));
        c.write_all(request.as_bytes()).await.unwrap();
        c
    }

    /// The head of the answer.
    async fn head(c: &mut tokio::io::DuplexStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(c.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    #[tokio::test]
    async fn an_answer_counts_until_it_is_fetched() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (app, user) = crate::app::App::test();
        let pool = Pool::connections(10, 10);
        let used = || app.web_room().used();
        let picture = [&b"\x89PNG\r\n\x1a\n"[..], &vec![7; 3 << 20]].concat();
        let token = app.store.add_image(user.id, &picture).unwrap();
        let session = app.store.create_session(user.id, 3600).unwrap();
        let mut c = ask(&app, &pool, &format!("GET /mail/api/image/{token} HTTP/1.1\r\nHost: x\r\nCookie: ondura_webmail={session}\r\n\r\n")).await;
        assert!(head(&mut c).await.starts_with("HTTP/1.1 200"));
        assert_eq!(used(), picture.len());
        let mut got = vec![0; picture.len()];
        c.read_exact(&mut got[..1000]).await.unwrap();
        assert_eq!(used(), picture.len());
        c.read_exact(&mut got[1000..]).await.unwrap();
        assert!(got == picture);
        // The connection is the account's from now on; the answer is gone.
        c.write_all(b"GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        assert!(head(&mut c).await.starts_with("HTTP/1.1 404"));
        assert_eq!(used(), 0);

        // The pages that are the same for everyone are there once, whoever
        // asks for them; only the piece being sent counts.
        for page in ["/", "/admin/", "/docs/", "/mail/i18n/fr.json"] {
            let mut c = ask(&app, &pool, &format!("GET {page} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
            let head = head(&mut c).await;
            assert!(head.starts_with("HTTP/1.1 200") && head.to_ascii_lowercase().contains("content-length: "), "{page}: {head}");
            assert!(used() <= PIECE, "{page}");
            drop(c);
            while used() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    #[tokio::test]
    async fn an_upload_counts_from_its_first_byte() {
        use tokio::io::AsyncWriteExt;
        let (app, _) = crate::app::App::test();
        let pool = Pool::connections(10, 10);
        let used = || app.web_room().used();
        let post = |length: usize| format!("POST /mail/api/login HTTP/1.1\r\nHost: x\r\nContent-Length: {length}\r\n\r\n");
        let mut c = ask(&app, &pool, &post(1_000_000)).await;
        c.write_all(&[b'x'; 300_000]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!((290_000..700_000).contains(&used()), "{}", used());
        drop(c);
        while used() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // More than there can be isn't even read.
        let mut c = ask(&app, &pool, &post(app.largest_request() + 1)).await;
        assert!(head(&mut c).await.starts_with("HTTP/1.1 413"));
    }

    #[tokio::test]
    async fn a_body_has_its_limits() {
        let pool = netlimit::tests::memory(1 << 20, 10_000);
        let room = || pool.begin("203.0.113.5".parse().unwrap(), true, None);
        let request = |pieces: Vec<Vec<u8>>, length: Option<usize>| {
            let body = Body::from_stream(futures::stream::iter(pieces.into_iter().map(std::io::Result::Ok)));
            let r = Request::builder();
            length.map_or(r, |n| Request::builder().header("Content-Length", n)).body(body).unwrap()
        };
        let code = |r: std::result::Result<Bytes, Box<Response>>| r.map_or_else(|r| r.status().as_u16(), |_| 200);
        for (pieces, length, limit, answer) in [
            (vec![vec![1; 500], vec![2; 500]], None, 1000, 200),
            (vec![vec![1; 500], vec![2; 501]], None, 1000, 413),
            (vec![], Some(1001), 1000, 413),
            (vec![], Some(0), 1000, 200),
            // What was announced is taken only when it comes.
            (vec![vec![1; 10]], Some(900_000), 1 << 20, 200),
            // One address gets 10,000.
            (vec![vec![1; 5000], vec![2; 5000]], None, 1 << 20, 200),
            (vec![vec![1; 5000], vec![2; 5001]], None, 1 << 20, 503),
        ] {
            let sent: usize = pieces.iter().map(Vec::len).sum();
            let hold = room();
            let got = receive(request(pieces, length), limit, &hold).await;
            assert!(got.as_ref().map_or(true, |b| b.len() == sent && pool.used() >= sent), "{sent}");
            assert_eq!(code(got), answer, "{sent} {length:?} {limit}");
        }
        assert_eq!(pool.used(), 0);
        let broken = Body::from_stream(futures::stream::iter([Ok(vec![1u8; 10]), Err(std::io::Error::other("gone"))]));
        assert_eq!(code(receive(Request::new(broken), 1000, &room()).await), 400);
    }

    /// A few MB can stand for gigabytes of tiny values.
    #[test]
    fn a_request_in_json_has_its_limits() {
        let read = |body: &str| json::<serde_json::Value>(body.as_bytes());
        for one in ["{\"\":0}", "[]", "0", "\"\""] {
            let of = |n: usize| format!("[{}]", vec![one; n].join(","));
            assert_eq!(read(&of(20_000)).unwrap().as_array().unwrap().len(), 20_000, "{one}");
            assert_eq!(read(&of(2_000_000)).unwrap_err().0, StatusCode::PAYLOAD_TOO_LARGE, "{one}");
        }
        assert_eq!(read("{").unwrap_err().0, StatusCode::BAD_REQUEST);
        // What stands in a string is no value, however long the string is.
        for odd in ["x", "\\\"", "\\\\", "{[,:", "\\u00fc"] {
            for shift in 0..66 {
                let text = format!("{{\"data\":\"{}{}\",\"n\":1}}", "x".repeat(shift), odd.repeat(40_000));
                assert_eq!(json_size(text.as_bytes()), 700 + 2 * 64 + 40 + 3 * 32, "{odd} {shift}");
                assert_eq!(read(&text).unwrap()["n"], 1);
            }
        }
        assert_eq!(json_size(b"{\"a\\"), 700 + 32);
    }

    #[tokio::test]
    async fn a_request_in_json_is_counted_once() {
        let pool = Pool::memory();
        pool.fit(16 << 20);
        let begin = || pool.begin("203.0.113.5".parse().unwrap(), true, None);
        let body = format!("[{}]", vec!["0"; 100_000].join(","));
        let handled = Handled { line: None, room: begin(), json: AtomicUsize::new(0) };
        HANDLED
            .scope(handled, async {
                let read = || json::<Vec<u8>>(body.as_bytes()).map(|v| v.len()).map_err(|e| e.0);
                assert_eq!(read(), Ok(100_000));
                let used = pool.used();
                assert!(used > 4_000_000);
                assert_eq!((read(), pool.used()), (Ok(100_000), used));
            })
            .await;
        assert_eq!(pool.used(), 0);
        // Somebody else at the same address has taken what there is.
        let other = begin();
        while other.grow(1 << 20) {}
        let handled = Handled { line: None, room: begin(), json: AtomicUsize::new(0) };
        let got = HANDLED.scope(handled, async { json::<Vec<u8>>(body.as_bytes()).map(|v| v.len()).map_err(|e| e.0) }).await;
        assert_eq!(got, Err(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[tokio::test]
    async fn every_page_runs_its_own_scripts_only() {
        let (app, _) = crate::app::App::test();
        let mut nonces = std::collections::HashSet::new();
        for page in ["/", "/admin/", "/meet", "/"] {
            let res = router(app.clone()).oneshot(Request::builder().uri(page).body(Body::empty()).unwrap()).await.unwrap();
            let h = res.headers().clone();
            let csp = h["content-security-policy"].to_str().unwrap().to_string();
            assert_eq!(h.get_all("content-security-policy").iter().count(), 1);
            let nonce = csp.split("'nonce-").nth(1).and_then(|n| n.split('\'').next()).unwrap().to_string();
            assert!(!csp.contains("script-src 'self' 'unsafe-inline'") && csp.contains("frame-ancestors 'none'"), "{page}: {csp}");
            let body = String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
            assert_eq!(h["content-length"], body.len().to_string());
            assert!(body.contains(&format!("<script nonce=\"{nonce}\">")) && !body.contains("<script>") && body.trim_end().ends_with("</html>"), "{page}");
            assert!(nonce.len() >= 20 && nonces.insert(nonce), "a new one each time");
        }
    }

    #[tokio::test]
    async fn a_guide_runs_only_its_own_script() {
        for page in ["", "admin", "webmail.html"] {
            let r = docs_response(page);
            let csp = r.headers()["content-security-policy"].to_str().unwrap().to_string();
            let html = String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
            let script = html.split("<script>").nth(1).and_then(|x| x.split("</script>").next()).unwrap();
            assert!(csp.contains(&format!("script-src {};", crate::i18n::script_hash(script))), "{page}: {csp}");
        }
    }

    #[test]
    fn percent_decoding_takes_any_text() {
        for (given, plain, form) in [
            ("a%20b+c", "a b+c", "a b c"),
            ("%C3%A4", "ä", "ä"),
            // Cut off, not hex, in the middle of a character.
            ("%", "%", "%"),
            ("%4", "%4", "%4"),
            ("%zz%+1", "%zz%+1", "%zz% 1"),
            ("%ä%€x", "%ä%€x", "%ä%€x"),
            ("%41", "A", "A"),
        ] {
            assert_eq!(percent_decode(given, false), plain, "{given}");
            assert_eq!(percent_decode(given, true), form, "{given}");
        }
    }

    #[test]
    fn origin_check() {
        fn mk(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(axum::http::HeaderName::from_static(k), HeaderValue::from_str(v).unwrap());
            }
            h
        }
        // No Origin (native client) passes.
        assert!(origin_ok(&mk(&[("host", "mail.example.com")])));
        // Same-origin passes.
        assert!(origin_ok(&mk(&[("host", "mail.example.com"), ("origin", "https://mail.example.com")])));
        // Cross-origin is rejected.
        assert!(!origin_ok(&mk(&[("host", "mail.example.com"), ("origin", "https://evil.test")])));
        // Opaque origin is rejected.
        assert!(!origin_ok(&mk(&[("host", "mail.example.com"), ("origin", "null")])));
    }

    #[test]
    fn http2_authority_becomes_host() {
        // HTTP/2 requests have no Host header; the authority stands in for it,
        // so the Origin check sees a host and same-origin requests pass.
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::HeaderName::from_static("origin"), HeaderValue::from_static("https://mail.example.com"));
        assert!(!origin_ok(&headers)); // without a host the check can't match
        let uri: axum::http::Uri = "https://mail.example.com/mail/api/login".parse().unwrap();
        normalize_host(&mut headers, &uri);
        assert_eq!(headers.get(header::HOST).unwrap(), "mail.example.com");
        assert!(origin_ok(&headers));
        // An existing Host header (HTTP/1.1) is left untouched.
        let mut h1 = HeaderMap::new();
        h1.insert(header::HOST, HeaderValue::from_static("real.example.com"));
        normalize_host(&mut h1, &uri);
        assert_eq!(h1.get(header::HOST).unwrap(), "real.example.com");
    }

    #[tokio::test]
    async fn identifies_as_ondura() {
        let (app, _u) = crate::app::App::test();
        let res = router(app)
            .oneshot(Request::builder().uri("/.well-known/ondura-server").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("X-Ondura-Server").unwrap(), SERVER_ID);
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["identifier"], "ondura-server");
        assert_eq!(v["product"], "Ondura Server");
    }

    #[tokio::test]
    async fn bimi_logo_without_signing_in() {
        let (app, _u) = crate::app::App::test();
        let res = router(app).oneshot(Request::builder().uri("/.well-known/bimi.svg").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get(header::CONTENT_TYPE).unwrap(), "image/svg+xml");
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains("baseProfile=\"tiny-ps\""));
    }

    #[tokio::test]
    async fn the_app_sign_in_page_opens_by_its_address() {
        let (app, _u) = crate::app::App::test();
        let (page, _) = crate::login_flows::start(IpAddr::from([127, 0, 0, 1]));
        let res = router(app).oneshot(Request::builder().uri(format!("/app-login/{page}")).body(Body::empty()).unwrap()).await.unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains("name=password"), "the token was recognised");
    }

    #[tokio::test]
    async fn server_header_on_every_response() {
        let (app, _u) = crate::app::App::test();
        // Even an unknown path (404) carries the identification header.
        let res = router(app)
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.headers().get("X-Ondura-Server").unwrap(), SERVER_ID);
    }

    #[tokio::test]
    async fn switched_off_features_answer_403() {
        let (app, _u) = crate::app::App::test();
        crate::features::set(&app, &std::collections::BTreeMap::from([("files".to_string(), false), ("meet".to_string(), false)])).unwrap();
        for uri in ["/mail/api/cloud/drives", "/mail/api/site/page", "/mail/api/chats", "/api/v1/meet/webinars", "/remote.php/dav/files/x"] {
            let res = router(app.clone()).oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        // Sites is still switched on but waits for Files.
        let bytes = axum::body::to_bytes(router(app.clone()).oneshot(Request::builder().uri("/mail/api/sites").body(Body::empty()).unwrap()).await.unwrap().into_body(), 4096).await.unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["feature"], "sites");
        // The Ondura apps learn which apps are on.
        let res = router(app.clone()).oneshot(Request::builder().uri("/.well-known/ondura-server").body(Body::empty()).unwrap()).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(v["features"]["apps"]["files"], false);
        assert_eq!(v["features"]["apps"]["sites"], false);
        assert_eq!(v["features"]["apps"]["forms"], true);
        // Mail is untouched (401: not signed in, not 403).
        let res = router(app).oneshot(Request::builder().uri("/mail/api/messages").body(Body::empty()).unwrap()).await.unwrap();
        assert_ne!(res.status(), StatusCode::FORBIDDEN);
    }
}
