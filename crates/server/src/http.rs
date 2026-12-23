//! HTTPS front end: ActiveSync, EWS, Autodiscover and the Admin Center.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;
use tracing::{debug, info, warn};

use crate::app::Shared;
use crate::auth::{self, LoginError};
use crate::store::User;
use crate::{admin, autodiscover, eas, ews, webmail};

/// Address of the client (after trusted proxies).
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub IpAddr);

/// Identifies the product and version. The Ondura Mail app uses this header to
/// recognise that it is talking to an Ondura Server rather than Exchange.
/// A page, picture or the search index of the documentation.
fn docs_response(rest: &str) -> Response {
    use axum::http::{HeaderValue, header};
    let version = env!("CARGO_PKG_VERSION");
    let (body, ctype): (Vec<u8>, &'static str) = if rest.is_empty() || rest == "index" {
        (crate::docs::html_page(&crate::docs::PAGES[0], crate::docs::Links::Server, version).into_bytes(), "text/html; charset=utf-8")
    } else if rest == "search.json" {
        static INDEX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        (INDEX.get_or_init(|| crate::docs::search_index(crate::docs::Links::Server)).clone().into_bytes(), "application/json")
    } else if let Some(name) = rest.strip_prefix("screenshots/") {
        match crate::docs::picture(name) {
            Some(b) => (b.to_vec(), "image/png"),
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    } else {
        match crate::docs::page(rest.trim_end_matches(".html").trim_end_matches('/')) {
            Some(p) => (crate::docs::html_page(p, crate::docs::Links::Server, version).into_bytes(), "text/html; charset=utf-8"),
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    };
    let mut r = (StatusCode::OK, body).into_response();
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

pub const SERVER_ID: &str = concat!("Ondura-Server/", env!("CARGO_PKG_VERSION"));

pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/collab/ws", axum::routing::get(crate::collab::server::ws_route))
        .route("/api/v1/ws", axum::routing::get(crate::api::ws_route))
        .fallback(dispatch)
        .layer(axum::middleware::from_fn_with_state(app.clone(), known_host))
        .layer(axum::middleware::map_response(stamp_server))
        .with_state(app)
}

/// `[http] only_known_hosts`: requests for a name that isn't one of the
/// server's are refused before anything else looks at them.
async fn known_host(State(app): State<Shared>, req: Request, next: axum::middleware::Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).or_else(|| req.uri().authority().map(|a| a.as_str())).unwrap_or("").to_string();
    if !app.cfg.host_allowed(&host, |d| app.store.is_local_domain(d)) {
        debug!(%host, "HTTP request for an unknown host name refused");
        return (StatusCode::MISDIRECTED_REQUEST, "This server does not serve this host name.\n").into_response();
    }
    next.run(req).await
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

/// `429` for a locked sign-in, with the time until a new try makes sense.
/// The sign-in couldn't be checked (the database, the directory an account's
/// password is kept in): temporary, says nothing about the password.
pub(crate) fn not_checked(e: &anyhow::Error) -> Response {
    warn!("sign-in not checked: {e:#}");
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "30")], "The sign-in can't be checked right now").into_response()
}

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
        Ok(Ok(u)) if u.mailbox => Ok(u),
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
        Ok(Ok(u)) => Ok(u),
        Ok(Err(LoginError::Locked)) => Err(Box::new(locked_response())),
        Ok(Err(LoginError::Internal(e))) => {
            Err(Box::new(not_checked(&e)))
        }
        _ => Err(Box::new(unauthorized())),
    }
}

/// Request bodies are read whole before a request is handled (also before
/// its sign-in is checked), so the bytes being received are bounded: for
/// each client address and in all. Without that a stranger could fill the
/// server's memory with a few dozen large uploads that are never finished.
struct BodyHold {
    address: Option<IpAddr>,
    /// The largest body taken.
    limit: usize,
    /// Bytes received, and those of them counted.
    seen: usize,
    counted: usize,
}

/// Bodies being received: bytes in all, and per client address.
static BODIES: std::sync::Mutex<(usize, Option<std::collections::HashMap<IpAddr, usize>>)> = std::sync::Mutex::new((0, None));

/// The start of every body is free, so ordinary requests are never held up.
const BODY_FREE: usize = 256 * 1024;

impl BodyHold {
    /// For a body from `address` (`None`: the address is a proxy's that
    /// many people share, only the total counts).
    fn new(address: Option<IpAddr>, limit: usize) -> BodyHold {
        BodyHold { address: address.map(auth::limit_address), limit, seen: 0, counted: 0 }
    }

    /// `n` more bytes arrived; `false` when there is no room for them now.
    fn grow(&mut self, n: usize) -> bool {
        self.seen += n;
        let more = self.seen.saturating_sub(BODY_FREE) - self.counted;
        if more == 0 {
            return true;
        }
        let (all, each) = ((8 * self.limit).max(1 << 30), (2 * self.limit + self.limit / 2).max(256 << 20));
        let mut g = BODIES.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 + more > all {
            return false;
        }
        if let Some(a) = self.address {
            let used = g.1.get_or_insert_with(Default::default).entry(a).or_insert(0);
            if *used + more > each {
                return false;
            }
            *used += more;
        }
        g.0 += more;
        self.counted += more;
        true
    }
}

impl Drop for BodyHold {
    fn drop(&mut self) {
        if self.counted == 0 {
            return;
        }
        let mut g = BODIES.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = g.0.saturating_sub(self.counted);
        if let (Some(a), Some(map)) = (self.address, g.1.as_mut())
            && let Some(used) = map.get_mut(&a)
        {
            *used = used.saturating_sub(self.counted);
            if *used == 0 {
                map.remove(&a);
            }
        }
    }
}

/// The script files of the server itself: the service worker, the audio
/// worklets of calls and the documentation's search.
fn own_script(path: &str) -> bool {
    path == "/mail/sw.js" || path == "/admin/sw.js" || (path.starts_with("/mail/denoise/") && path.ends_with(".js")) || path.starts_with("/docs/")
}

async fn dispatch(State(app): State<Shared>, req: Request) -> Response {
    let peer = req.extensions().get::<Peer>().map(|p| p.0).unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let ip = client_ip(&app, peer, req.headers());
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
    let limit = app.cfg.smtp.max_message_size * 2 + 1024 * 1024;
    if req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<usize>().ok()).is_some_and(|n| n > limit) {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Request too large").into_response();
    }
    // Behind a proxy that doesn't pass the client's address on, everyone
    // shares the proxy's: only the total counts then.
    let mut hold = BodyHold::new((!(app.cfg.http.behind_proxy && ip == peer)).then_some(ip), limit);
    let mut received: Vec<u8> = Vec::new();
    let mut stream = req.into_body().into_data_stream();
    while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
        let Ok(chunk) = chunk else { return (StatusCode::BAD_REQUEST, "Request cut short").into_response() };
        if received.len() + chunk.len() > limit {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Request too large").into_response();
        }
        if !hold.grow(chunk.len()) {
            debug!(%ip, "request refused: too many large uploads at once");
            return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "5")], "Too many large uploads at once, try again shortly").into_response();
        }
        received.extend_from_slice(&chunk);
    }
    let body = axum::body::Bytes::from(received);
    
    // Parts of the web server an administrator stopped (see `services`).
    if let Some(part) = crate::services::web_part(&path)
        && !app.services.is_on(part)
    {
        return crate::services::stopped_response();
    }
    // Features an administrator switched off (see `features`).
    if let Some(feature) = crate::features::feature_of(&path)
        && !crate::features::on(&app, feature)
    {
        return crate::features::off_response(feature);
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
                Ok(user) => eas::handle(app.clone(), user, method, &query, &headers, body).await,
                Err(r) => *r,
            }
        }
        "/ews/exchange.asmx" | "/ews/services.wsdl" => match basic_auth(&app, &headers, ip).await {
            Ok(user) => ews::handle(app.clone(), user, &headers, body).await,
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
        p if p.starts_with("/app-login/") => crate::app_login::serve(&app, &method, &path, &headers, &body, ip),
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

async fn serve_conn<S>(router: Router, io: S, peer: SocketAddr)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = tower::service_fn(move |mut req: Request<hyper::body::Incoming>| {
        let router = router.clone();
        req.extensions_mut().insert(Peer(peer.ip()));
        async move { router.oneshot(req.map(Body::new)).await }
    });
    // A connection that sends no request for a minute is closed (also one
    // kept open between requests; browsers and apps open a new one), and an
    // HTTP/2 connection that no longer answers pings: otherwise a few
    // addresses could hold every connection of the listener open for nothing.
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(std::time::Duration::from_secs(60));
    builder.http2().timer(hyper_util::rt::TokioTimer::new()).keep_alive_interval(Some(std::time::Duration::from_secs(60))).keep_alive_timeout(std::time::Duration::from_secs(20));
    if let Err(e) = builder.serve_connection_with_upgrades(TokioIo::new(io), TowerToHyperService::new(svc)).await {
        debug!(%peer, "HTTP connection: {e}");
    }
}

/// Maximum simultaneous HTTP(S) connections across all clients.
const MAX_CONNECTIONS: usize = 1024;
/// Maximum simultaneous HTTP(S) connections from a single remote IP.
const MAX_CONNECTIONS_PER_IP: usize = 64;

pub async fn serve_https(app: Shared, addr: SocketAddr) -> Result<()> {
    let Some(tls) = app.https_tls.clone() else {
        warn!(%addr, "no TLS certificate configured, HTTPS listener disabled");
        return Ok(());
    };
    let listener = TcpListener::bind(addr).await.map_err(|e| anyhow::anyhow!("bind HTTPS {addr}: {e}"))?;
    info!(%addr, "HTTPS listening");
    let acceptor = TlsAcceptor::from(tls);
    let router = if app.cfg.http.hsts { router(app).layer(axum::middleware::map_response(hsts)) } else { router(app) };
    let limiter = crate::netlimit::ConnLimiter::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_IP);
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                warn!("HTTPS accept: {e}");
                continue;
            }
        };
        let Some(guard) = limiter.admit(peer.ip()) else {
            debug!(%peer, "HTTPS connection refused: limit reached");
            continue;
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(std::time::Duration::from_secs(20), acceptor.accept(tcp)).await {
                Ok(Ok(stream)) => serve_conn(router, stream, peer).await,
                Ok(Err(e)) => debug!(%peer, "TLS handshake failed: {e}"),
                Err(_) => debug!(%peer, "TLS handshake timeout"),
            }
            drop(guard);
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
    let limiter = crate::netlimit::ConnLimiter::new(MAX_CONNECTIONS, per_ip);
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                warn!("HTTP accept: {e}");
                continue;
            }
        };
        let Some(guard) = limiter.admit(peer.ip()) else {
            debug!(%peer, "HTTP connection refused: limit reached");
            continue;
        };
        let router = router.clone();
        tokio::spawn(async move {
            serve_conn(router, tcp, peer).await;
            drop(guard);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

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
    fn large_bodies_in_flight_are_bounded() {
        let limit = 100 << 20;
        let a: IpAddr = "203.0.113.50".parse().unwrap();
        let b: IpAddr = "203.0.113.51".parse().unwrap();
        let full = |ip: IpAddr| {
            let mut h = BodyHold::new(Some(ip), limit);
            h.grow(limit).then_some(h)
        };
        // Small bodies always pass and count for nothing.
        let mut small = BodyHold::new(Some(a), limit);
        assert!(small.grow(1000) && small.counted == 0);
        // One address gets two and a half of the largest body at once …
        let (h1, h2) = (full(a).unwrap(), full(a).unwrap());
        assert!(full(a).is_none());
        // … another address isn't held up by it, and room comes back.
        assert!(full(b).is_some());
        drop(h1);
        assert!(full(a).is_some());
        drop(h2);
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
