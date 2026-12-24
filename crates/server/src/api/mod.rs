//! Native Ondura client API (`/api/v1`).
//!
//! The Ondura client detects an Ondura server (via the identity document and
//! the `X-Ondura-Server` header) and then talks to this API instead of EWS or
//! ActiveSync. Other clients never use it and keep working over EWS/EAS, which
//! are unchanged.
//!
//! It is deliberately a thin layer: the mailbox operations reuse the same
//! handlers as the web front end (`webmail::dispatch`), so both speak one set of
//! endpoints. On top it adds what a sync client needs and the web app does not:
//! an incremental delta feed (`/sync`, by modseq) and a WebSocket that wakes the
//! client when something changes (`/ws`).
//!
//! Authentication is HTTP Basic (address and password), like EWS/ActiveSync, so
//! a native app needs no cookie. Every request must carry an `X-Ondura-Client`
//! header; without it the API responds with a hint to use EWS/ActiveSync, so
//! the native surface is reserved for Ondura clients.

use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;

use crate::app::Shared;
use crate::http::{Line, Peer};
use crate::model::flags;
use crate::store::{ChangeKind, MailboxChanges, Item, NewMail, User};
use crate::webmail::{self, ApiResult, bad, internal, own_item};
use crate::websocket::{Held, Next, Socket, too_many};

/// Writer tag of changes made through this API (see `webmail::WRITER`).
const WRITER: &str = "ondura-client";

/// The header an Ondura client sends to opt into the native API.
const CLIENT_HEADER: &str = "X-Ondura-Client";

/// The API version served under `/api/v1`.
pub const API_VERSION: &str = "v1";

/// Handle an `/api/...` request. `path` is the full request path.
pub async fn handle(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: std::net::IpAddr) -> Response {
    // Only versioned paths exist.
    let Some(rest) = path.strip_prefix("/api/v1") else {
        return (StatusCode::NOT_FOUND, "Unknown API version").into_response();
    };
    let rest = if rest.is_empty() { "/" } else { rest };

    // Identity is public so a client can discover the API before signing in.
    if rest == "/identity" || rest == "/" {
        return axum::Json(identity(&app)).into_response();
    }

    // Reserve the native API for Ondura clients.
    if !headers.contains_key(CLIENT_HEADER) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": "This endpoint is for the Ondura client. Other clients use EWS or ActiveSync.",
                "ews": "/EWS/Exchange.asmx",
                "activesync": "/Microsoft-Server-ActiveSync",
            })),
        )
            .into_response();
    }

    // Sign-in through the browser (app_login.rs): before there is a password.
    if method == Method::POST && rest == "/login/start" {
        return crate::app_login::start(ip);
    }
    if method == Method::POST && rest == "/login/poll" {
        return crate::app_login::poll(&app, &body);
    }

    // Authenticate with the account (HTTP Basic), like EWS/ActiveSync.
    let user = match crate::http::client_auth(&app, headers, ip).await {
        Ok(u) => u,
        Err(r) => return *r,
    };
    // For the Admin Center's overview: which client, which version.
    let hello = crate::clients::Hello::from_headers(headers, ip);
    if let Some(h) = &hello {
        crate::clients::seen(&app.store, user.id, h, ip);
        crate::clients::signed_in_with(&app.store, user.id, &h.device, headers);
    }
    let uid = user.id;
    let mut resp = route(app.clone(), user, method, rest, query, headers, body, ip).await;
    // An update an admin asked this client for (only when it allowed it).
    if let Some(v) = hello.as_ref().and_then(|h| crate::clients::update_for(&app.store, uid, h))
        && let Ok(v) = axum::http::HeaderValue::from_str(&v)
    {
        resp.headers_mut().insert("X-Ondura-Update", v);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
async fn route(app: Shared, user: User, method: Method, rest: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: std::net::IpAddr) -> Response {
    let by_app_password = if rest.starts_with("/security/") || rest.starts_with("/passkeys/") {
        match own_app_password(&app, &user, headers) {
            Ok(p) => p.is_some(),
            Err(e) => return crate::http::not_checked(&e),
        }
    } else {
        false
    };
    match (&method, rest) {
        // Who would manage this client's updates, for the question the
        // client asks once (see `clients`).
        (&Method::GET, "/client/updates") => axum::Json(crate::agents::offer(&app)).into_response(),
        // The computer as one this server manages (see `agents`).
        (&Method::POST, path) if path.starts_with("/device/") => webmail::json_response(crate::agents::device_api(&app, &user, &path["/device/".len()..], headers, &body, ip)),
        // Trade the account password the client signed in with for an app
        // password of its own, so the client keeps working when the account
        // password changes or failed guesses lock it. `password` is null when
        // the client already uses an app password.
        (&Method::POST, "/app-password") => webmail::json_response(client_app_password(&app, &user, headers, &body)),
        // The app password this request came with stops working: a client
        // that signed in again gives back the one it used before.
        (&Method::POST, "/app-password/revoke") => webmail::json_response(revoke_own_app_password(&app, &user, headers)),
        // An app password doesn't make further ones by itself: whoever got
        // hold of one could otherwise leave a second behind and stay in the
        // account after the first is revoked. That takes the account
        // password (or the web app, which has it and the second step).
        (&Method::POST, "/security/app-password") if by_app_password => webmail::json_response(confirmed_app_password(&app, &user, &body)),
        // The second step isn't switched off, or replaced by a passkey of
        // somebody else, with a password that is made to do without it:
        // together with the account password that would open the account.
        (&Method::POST, "/security/2fa/disable") if by_app_password => webmail::json_response(confirmed_two_step_disable(&app, &user, &body)),
        (&Method::POST, "/passkeys/begin" | "/passkeys/finish" | "/passkeys/delete") if by_app_password => {
            webmail::json_response(Err((StatusCode::FORBIDDEN, "Passkeys are added and removed in the web app.".into())))
        }
        // Avatars: set/remove the caller's own, fetch anyone's by id or email.
        (&Method::POST, "/avatar") => set_avatar(&app, user.id, content_type_header(headers), &body),
        (&Method::DELETE, "/avatar") => delete_avatar(&app, user.id),
        (&Method::GET, p) if p.starts_with("/avatar/") => serve_avatar(&app, p.trim_start_matches("/avatar/")),
        // BIMI logo of a sender domain (for mail with `SENDER_VERIFIED`).
        (&Method::GET, p) if p.starts_with("/bimi/") => crate::bimi::sender_response(&app, p.trim_start_matches("/bimi/")).await,
        // Incremental sync: changes across the mailbox since a modseq.
        (&Method::GET, "/sync") => {
            let since: i64 = query_value(query, "since").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
            match crate::blocking(|| feed(&app, &user, since)) {
                Ok(text) => ([(axum::http::header::CONTENT_TYPE, "application/json")], text).into_response(),
                Err(e) => {
                    let (status, text) = internal(e);
                    (status, axum::Json(json!({ "error": text }))).into_response()
                }
            }
        }
        // Raw message source (RFC 5322), so the client renders and files
        // exactly what the server stores (inline images, S/MIME, headers).
        (&Method::GET, p) if p.starts_with("/message/") && p.ends_with("/raw") => {
            let id = p.trim_start_matches("/message/").trim_end_matches("/raw");
            raw_message(&app, &user, id)
        }
        (&Method::GET, p) if p.starts_with("/message/") && p.contains("/attachment/") => {
            let (id, idx) = p.trim_start_matches("/message/").split_once("/attachment/").unwrap_or_default();
            webmail::attachment(&app, &user, id, idx)
        }
        (&Method::POST, "/submit") => webmail::json_response(submit(&app, &user, &body).await),
        (&Method::POST, "/import") => webmail::json_response(import(&app, &user, &body)),
        (&Method::POST, "/categories") => webmail::json_response(categories(&app, &user, &body)),
        (&Method::POST, "/destroy") => webmail::json_response(destroy(&app, &user, &body)),
        // Meeting rooms, as for a signed-in account of the web app.
        // (Webinars of one's own are listed and made by the signed-in routes below.)
        (_, p) if p.starts_with("/meet/") && p != "/meet/webinar" && p != "/meet/webinars" => webmail::json_response(webmail::meet_api::handle(&app, Some(user), &method, &p["/meet/".len()..], query, headers, &body).await),
        // Everything else is what the web app offers: folders, messages,
        // calendar, contacts, tasks, notes, files, sites, chat, calls, …
        _ => webmail::signed_in(app.clone(), user, &method, rest, query, headers, body).await,
    }
}

/// The app password of the account the request signed in with, if it was
/// one (and not the account password).
fn own_app_password(app: &Shared, user: &User, headers: &HeaderMap) -> anyhow::Result<Option<String>> {
    let presented = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(crate::auth::parse_basic).map(|(_, p)| crate::auth::normalize_app_password(&p));
    let Some(presented) = presented.filter(|p| p.len() >= 16) else { return Ok(None) };
    Ok((app.store.app_password_user(&presented)? == Some(user.id)).then_some(presented))
}

/// `POST /api/v1/app-password/revoke`: see the route.
fn revoke_own_app_password(app: &Shared, user: &User, headers: &HeaderMap) -> Result<Value, (StatusCode, String)> {
    let Some(presented) = own_app_password(app, user, headers).map_err(internal)? else {
        return Ok(json!({ "revoked": false }));
    };
    let id = crate::store::kept_id(&crate::store::kept_token(&presented), 12);
    let revoked = app.store.delete_app_password(user.id, &id).map_err(internal)?;
    crate::auth::forget(user.id);
    if revoked {
        app.store.audit(&user.email, "app-password.revoke", "by the app that used it");
    }
    Ok(json!({ "revoked": revoked }))
}

/// `POST /api/v1/security/app-password { name, password }` from a client
/// signed in with an app password: see the route.
fn confirmed_app_password(app: &Shared, user: &User, body: &Bytes) -> Result<Value, (StatusCode, String)> {
    let password = webmail::parse::<Value>(body).ok().and_then(|v| v["password"].as_str().map(str::to_string)).unwrap_or_default();
    if password.is_empty() {
        return Err((StatusCode::FORBIDDEN, "A new app password takes your account password here. You can also create it in the web app.".into()));
    }
    webmail::settings_api::check_password(app, user, &password)?;
    webmail::settings_api::create_app_password(app, user, body)
}

/// `POST /api/v1/security/2fa/disable { password, code }` from a client signed
/// in with an app password: see the route.
fn confirmed_two_step_disable(app: &Shared, user: &User, body: &Bytes) -> Result<Value, (StatusCode, String)> {
    use crate::totp::CodeCheck;
    let given: Value = webmail::parse(body).unwrap_or_default();
    let text = |k: &str| given[k].as_str().map(str::trim).unwrap_or_default().to_string();
    let refused = |m: &str| Err((StatusCode::FORBIDDEN, m.to_string()));
    webmail::settings_api::check_password(app, user, &text("password"))?;
    let code = text("code");
    if code.is_empty() {
        return refused("Enter a code from your authenticator app as well. Without a field for it, turn two-step sign-in off in the web app.");
    }
    match app.store.totp_check(user.id, &code).map_err(internal)? {
        CodeCheck::Ok => webmail::settings_api::two_step_disable(app, user, body),
        CodeCheck::Wrong => refused("The code is not correct."),
        CodeCheck::Used => refused("This code was used already. Wait for the next code in your app."),
        CodeCheck::Locked(_) => Err((StatusCode::TOO_MANY_REQUESTS, "Too many wrong codes. Try again later.".into())),
    }
}

/// `POST /api/v1/app-password { name }`: see the route.
fn client_app_password(app: &Shared, user: &User, headers: &HeaderMap, body: &Bytes) -> Result<Value, (StatusCode, String)> {
    if own_app_password(app, user, headers).map_err(internal)?.is_some() {
        return Ok(json!({ "password": Value::Null }));
    }
    let name = webmail::parse::<Value>(body).ok().and_then(|v| v["name"].as_str().map(str::to_string)).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Ondura".to_string());
    let name: String = name.trim().chars().take(80).collect();
    let pw = app.store.create_mail_app_password(user.id, &name).map_err(internal)?;
    app.store.audit(&user.email, "app-password.create", &name);
    Ok(json!({ "password": pw, "name": name }))
}

/// WebSocket push: notify the client whenever something in its mailbox changes,
/// so it can call `/sync`. Served at `/api/v1/ws`.
pub async fn ws_route(ws: WebSocketUpgrade, State(app): State<Shared>, Extension(peer): Extension<Peer>, Extension(line): Extension<Line>, headers: HeaderMap) -> Response {
    if !headers.contains_key(CLIENT_HEADER) {
        return (StatusCode::BAD_REQUEST, "This endpoint is for the Ondura client.").into_response();
    }
    // WebSocket upgrades carry the Basic credentials in the request headers.
    let ip = crate::http::client_ip(&app, peer.0, &headers);
    let signed_in = match crate::webmail::session(&app, &headers) {
        Ok(Some((u, token))) => {
            let standing = crate::auth::Standing::of_session(&u, token, Some(ip));
            Ok(Some((u, standing)))
        }
        Ok(None) => basic_user(&app, &headers, ip),
        Err(e) => Err(e),
    };
    let (user, standing) = match signed_in {
        Ok(Some(found)) => found,
        Ok(None) => return (StatusCode::UNAUTHORIZED, "Not signed in").into_response(),
        // The client asks again after an answer that says "later" only.
        Err(e) => return crate::http::not_checked(&e),
    };
    let Some(held) = Held::new(&app, line, ip, peer, Some(user.id)) else { return too_many() };
    // While the push socket is open the client counts as connected.
    let hello = crate::clients::Hello::from_headers(&headers, ip);
    if let Some(h) = &hello {
        crate::clients::seen(&app.store, user.id, h, ip);
        crate::clients::signed_in_with(&app.store, user.id, &h.device, &headers);
    }
    held.open(app.clone(), ws, 1 << 16, move |socket| async move {
        let device = hello.map(|h| h.device);
        if let Some(d) = &device {
            crate::clients::socket(user.id, d, true);
        }
        push_loop(app, socket, user.id, standing).await;
        if let Some(d) = &device {
            crate::clients::socket(user.id, d, false);
        }
    })
}

/// Resolve HTTP Basic credentials to a user (used on the WebSocket upgrade).
/// Returns None when absent or invalid.
fn basic_user(app: &Shared, headers: &HeaderMap, ip: std::net::IpAddr) -> anyhow::Result<Option<(crate::store::User, crate::auth::Standing)>> {
    let Some((login, password)) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(crate::auth::parse_basic) else { return Ok(None) };
    // The same check as the REST side: cached, rate limited, app passwords.
    let signed_in = crate::blocking(|| crate::auth::login_client(&app.store, &login, &password, Some(ip))).inspect_err(|e| crate::audit::app_sign_in_failed(app, "Ondura app", &login, e, ip));
    match signed_in {
        Ok(u) if u.mailbox => {
            let standing = crate::auth::Standing::of_password(&app.store, &u, &password, Some(ip))?;
            Ok(Some((u, standing)))
        }
        Err(crate::auth::LoginError::Internal(e)) => Err(e),
        _ => Ok(None),
    }
}

async fn push_loop(app: Shared, mut socket: Socket, user_id: i64, standing: crate::auth::Standing) {
    use tokio::sync::broadcast::error::RecvError;
    let mut rx = app.store.subscribe();
    // The socket ends with the sign-in it was opened with; the client then
    // connects again and learns that it has to sign in.
    let mut recheck = tokio::time::interval(crate::auth::Standing::RECHECK * 2);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await;
    // Tell the client to do an initial sync on connect.
    let sync = || json!({ "type": "sync" }).to_string();
    let mut news = Some(sync());
    loop {
        if let Some(text) = news.take()
            && !socket.send(text).await
        {
            return;
        }
        let other = async {
            loop {
                tokio::select! {
                    // A change somewhere in the server.
                    notice = rx.recv() => match notice {
                        Ok(n) if n.user_id == user_id => return Some(json!({ "type": "changed", "folder": n.folder_id }).to_string()),
                        Ok(_) => {}
                        // Lagged behind: tell the client to resync from scratch.
                        Err(RecvError::Lagged(_)) => return Some(sync()),
                        Err(RecvError::Closed) => return None,
                    },
                    _ = recheck.tick() => if matches!(standing.user(&app.store), Ok(None)) {
                        return None;
                    },
                }
            }
        };
        match socket.next(other).await {
            // No data is expected from the client.
            Next::Text(_) => {}
            Next::Other(Some(text)) => news = Some(text),
            Next::Other(None) | Next::End => return,
        }
    }
}

/// The API's own identity document (mirrors the server identity, API-focused).
fn identity(app: &Shared) -> Value {
    let host = &app.cfg.hostname;
    json!({
        "product": "Ondura Server",
        "api": "ondura-client",
        "version": API_VERSION,
        // Additions to v1 that clients check for before they rely on them.
        "features": ["sendAt"],
        "hostname": host,
        "auth": "basic",
        "clientHeader": CLIENT_HEADER,
        "endpoints": {
            "base": format!("https://{host}/api/v1"),
            "sync": format!("https://{host}/api/v1/sync"),
            "websocket": format!("wss://{host}/api/v1/ws"),
        },
    })
}

// ------------------------------------------------------------- avatars

/// Image types accepted for avatars.
const AVATAR_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Serve an avatar image for `target` (a numeric user id or an email address).
/// The caller has already authenticated the requester.
pub(crate) fn serve_avatar(app: &Shared, target: &str) -> Response {
    let user_id = match target.parse::<i64>() {
        Ok(id) => Some(id),
        // Any address that lands in a mailbox: primary, alias, plus address
        // or catch-all, so mail from someone's alias shows their picture too.
        Err(_) => app.store.resolve_address(target).ok().flatten().map(|(id, _)| id),
    };
    let Some(user_id) = user_id else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match app.store.avatar(user_id) {
        Ok(Some((content_type, data, updated))) => {
            let mut res = (StatusCode::OK, data).into_response();
            let h = res.headers_mut();
            if let Ok(v) = axum::http::HeaderValue::from_str(&content_type) {
                h.insert(axum::http::header::CONTENT_TYPE, v);
            }
            if let Ok(v) = axum::http::HeaderValue::from_str(&format!("\"{updated}\"")) {
                h.insert(axum::http::header::ETAG, v);
            }
            h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, max-age=86400"));
            res
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Store the authenticated user's avatar from a raw image upload.
pub(crate) fn set_avatar(app: &Shared, user_id: i64, content_type: Option<&str>, data: &[u8]) -> Response {
    let ct = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if !AVATAR_TYPES.contains(&ct.as_str()) {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, axum::Json(json!({ "error": "avatar must be a PNG, JPEG, WebP or GIF image" }))).into_response();
    }
    if data.is_empty() || data.len() > crate::store::MAX_AVATAR_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, axum::Json(json!({ "error": "avatar is empty or larger than 1 MiB" }))).into_response();
    }
    match app.store.set_avatar(user_id, &ct, data) {
        Ok(()) => axum::Json(json!({ "ok": true })).into_response(),
        Err(e) => webmail::json_response(Err(internal(e))),
    }
}

pub(crate) fn delete_avatar(app: &Shared, user_id: i64) -> Response {
    match app.store.delete_avatar(user_id) {
        Ok(()) => axum::Json(json!({ "ok": true })).into_response(),
        Err(e) => webmail::json_response(Err(internal(e))),
    }
}

/// GET /message/<id>/raw — the stored message source.
fn raw_message(app: &Shared, user: &User, id: &str) -> Response {
    let Ok(id) = id.parse::<i64>() else { return StatusCode::NOT_FOUND.into_response() };
    // Only what is really gone is told so: the client drops its copy.
    match own_item(app, user, id).and_then(|_| app.store.mime(id).map_err(internal)) {
        Ok(Some(raw)) => ([(axum::http::header::CONTENT_TYPE, "message/rfc822")], raw).into_response(),
        Ok(None) | Err((StatusCode::NOT_FOUND, _)) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => webmail::json_response(Err(e)),
    }
}

fn decode_mime(data: &str) -> Result<Vec<u8>, (StatusCode, String)> {
    B64.decode(data.as_bytes()).map_err(|_| bad("invalid base64 in mime"))
}

/// POST /submit — send a message the client built itself.
/// Body: `{ mime: base64, recipients?: [..], saveCopy?: true, sendAt? }`.
/// `recipients` is the envelope (it carries Bcc, which the message itself
/// does not). With `sendAt` (Unix seconds, later than in half a minute) the
/// server keeps the message and sends it then, also while the client is off;
/// it is listed and taken back like the web app's (`/scheduled`).
async fn submit(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        mime: String,
        #[serde(default)]
        recipients: Option<Vec<String>>,
        #[serde(default = "crate::serde_true")]
        save_copy: bool,
        #[serde(default)]
        send_at: Option<i64>,
    }
    let b: B = webmail::parse(body)?;
    let raw = decode_mime(&b.mime)?;
    let recipients = b.recipients.filter(|r| !r.is_empty());
    if let Some(at) = b.send_at.filter(|t| *t > crate::store::now() + 30) {
        if at > crate::store::now() + 366 * 86_400 {
            return Err(bad("That is too far ahead."));
        }
        let meta = crate::mime::parse_meta(&raw);
        let to = meta.to.iter().chain(&meta.cc).map(|p| p.email.clone()).collect::<Vec<_>>().join(", ");
        let n = webmail::mail_api::NativeScheduled { mime: raw, recipients, save_copy: b.save_copy };
        let id = app.store.schedule_mail(user.id, at, &meta.subject, &to, &n.to_json()).map_err(internal)?;
        return Ok(json!({ "ok": true, "scheduled": id }));
    }
    crate::smtp::submit::send(app, user, raw, crate::smtp::submit::Options { recipients, save_copy: b.save_copy, ..Default::default() })
        .await
        .map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /import — file a message into a folder (drafts, imports).
/// Body: `{ folder, mime: base64, read?, flagged?, draft?, received? }`.
fn import(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        folder: i64,
        mime: String,
        #[serde(default)]
        read: bool,
        #[serde(default)]
        flagged: bool,
        #[serde(default)]
        draft: bool,
        /// Arrival time (Unix seconds); default now.
        #[serde(default)]
        received: Option<i64>,
    }
    let b: B = webmail::parse(body)?;
    let folder = app.store.folder(b.folder).map_err(internal)?.filter(|f| f.user_id == user.id).ok_or_else(webmail::not_found)?;
    let raw = decode_mime(&b.mime)?;
    let raw = crate::mime::crlf(&raw);
    let mut bits = 0;
    if b.read {
        bits |= flags::READ;
    }
    if b.flagged {
        bits |= flags::FLAGGED;
    }
    if b.draft {
        bits |= flags::DRAFT;
    }
    crate::antivirus::check_stored_mail_now(app, &user.email, "import", &raw).map_err(|m| (axum::http::StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let id = app
        .store
        .insert_mail(NewMail { user_id: user.id, folder_id: folder.id, mime: &raw, flags: bits, received: b.received.unwrap_or_else(crate::store::now), writer: WRITER })
        .map_err(internal)?;
    Ok(json!({ "ok": true, "id": id }))
}

/// POST /categories — `{ id, categories: [..] }`.
fn categories(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        categories: Vec<String>,
    }
    let b: B = webmail::parse(body)?;
    let item = own_item(app, user, b.id)?;
    app.store.update_flags(item.id, 0, 0, Some(&b.categories), WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /destroy — delete a message permanently, wherever it is
/// (`/delete` moves it to Deleted Items first).
fn destroy(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = webmail::parse(body)?;
    let item = own_item(app, user, b.id)?;
    app.store.delete_item(item.id, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// How many changes are looked up for one answer of `/sync`, and about how
/// long it gets. A client that was away for long fetches the rest with
/// further requests.
const FEED_CHANGES: usize = 5_000;
const FEED_SIZE: usize = if cfg!(test) { 5_000 } else { 8 << 20 };

/// GET /sync — what happened in the mailbox after the change number `since`,
/// in that order.
fn feed(app: &Shared, user: &User, since: i64) -> anyhow::Result<String> {
    let store = &app.store;
    let forgotten = store.forgotten(user.id)?;
    let MailboxChanges { list: changes, mut upto, current } = store.mailbox_changes(user.id, since, FEED_CHANGES)?;
    let to_load = changes.iter().filter(|(_, c)| c.kind != ChangeKind::Delete).map(|(_, c)| (c.item_id, c.size)).collect();
    let mut items = store.items_by_number(to_load).peekable();
    let mut list = String::new();
    let mut last = since;
    for (at, c) in &changes {
        // What happened at once (a folder was emptied) is told at once.
        if list.len() >= FEED_SIZE && *at != last {
            upto = last;
            break;
        }
        last = *at;
        let change = if c.kind == ChangeKind::Delete {
            json!({ "type": "delete", "id": c.item_id, "modseq": at })
        } else {
            let item = match items.peek() {
                Some(Ok(i)) if i.id != c.item_id => None,
                _ => items.next().transpose()?,
            };
            // One deleted meanwhile is told of next time.
            let Some(i) = item else { continue };
            json!({ "type": if c.kind == ChangeKind::Add { "add" } else { "update" }, "folder": i.folder_id, "item": item_json(&i) })
        };
        if !list.is_empty() {
            list.push(',');
        }
        list.push_str(&change.to_string());
    }
    // It would never hear of what was deleted since then, or knows more than
    // there is (the server was set back to a backup).
    let reset = 0 < since && since < forgotten || current < since && since < i64::MAX;
    Ok(format!(r#"{{"modseq":{upto},"more":{},"reset":{reset},"changes":[{list}]}}"#, upto < current))
}

/// Compact wire form of an item for the sync feed.
fn item_json(i: &Item) -> Value {
    json!({
        "id": i.id,
        "folderId": i.folder_id,
        "kind": i.kind.as_str(),
        "uid": i.uid,
        "modseq": i.modseq,
        "received": i.received,
        "size": i.size,
        "flags": i.flags,
        "subject": i.subject,
        "from": i.sender,
        "to": i.recipients.to,
        "cc": i.recipients.cc,
        "categories": i.categories,
        "importance": i.importance,
        "messageId": i.message_id,
        "preview": i.preview,
        "hasAttachments": i.has_attachments,
        "messageClass": i.message_class,
        "data": i.data,
    })
}

fn content_type_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use axum::http::header::{AUTHORIZATION, HeaderValue};
    use base64::Engine;

    fn basic(email: &str, pw: &str) -> String {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{email}:{pw}")))
    }
    fn ip() -> std::net::IpAddr {
        std::net::IpAddr::from([127, 0, 0, 1])
    }

    #[tokio::test]
    async fn native_api_is_reserved_for_ondura_clients() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        // Without the X-Ondura-Client header the API is refused.
        let r = handle(app, Method::GET, "/api/v1/me", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_client_trades_its_password_for_an_app_password() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        let r = handle(app.clone(), Method::POST, "/api/v1/app-password", "", &h, Bytes::from_static(br#"{"name":"Ondura (PC)"}"#), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        let pw = v["password"].as_str().unwrap().to_string();
        // With the app password, nothing new is made.
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &pw)).unwrap());
        let r = handle(app.clone(), Method::POST, "/api/v1/app-password", "", &h, Bytes::from_static(b"{}"), ip()).await;
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert!(v["password"].is_null());
        assert_eq!(app.store.app_passwords(user.id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_app_password_makes_no_further_ones_by_itself() {
        let (app, user) = App::test();
        let pw = app.store.create_mail_app_password(user.id, "Ondura (PC)").unwrap();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &pw)).unwrap());
        let count = || app.store.app_passwords(user.id).unwrap().len();
        // Alone, with a wrong password, with another app password: refused.
        for body in [json!({ "name": "Second" }), json!({ "name": "Second", "password": "wrong" }), json!({ "name": "Second", "password": pw })] {
            let (st, _, _) = call(&app, &h, Method::POST, "/api/v1/security/app-password", "", body).await;
            assert_eq!(st, StatusCode::FORBIDDEN);
        }
        assert_eq!(count(), 1);
        // The rest of the account stays open to it, and it may revoke.
        let (st, v, _) = call(&app, &h, Method::GET, "/api/v1/security/app-passwords", "", Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        // With the account password it goes through.
        let (st, v, _) = call(&app, &h, Method::POST, "/api/v1/security/app-password", "", json!({ "name": "Phone", "password": "secret" })).await;
        assert_eq!(st, StatusCode::OK);
        assert!(v["password"].as_str().is_some_and(|p| p.len() == 19));
        assert_eq!(count(), 2);
        // A client signed in with the account password holds it already.
        let mut own = h.clone();
        own.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        let (st, _, _) = call(&app, &own, Method::POST, "/api/v1/security/app-password", "", json!({ "name": "Tablet" })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(count(), 3);
    }

    #[tokio::test]
    async fn an_app_password_leaves_the_second_step_alone() {
        let (app, user) = App::test();
        let secret = app.store.totp_begin(user.id).unwrap();
        let key = crate::totp::base32_decode(&secret).unwrap();
        let code = |steps: i64| format!("{:06}", crate::totp::code_at(&key, crate::store::now() / 30 + steps));
        let recovery = app.store.totp_enable(user.id, &code(0)).unwrap();
        let pw = app.store.create_mail_app_password(user.id, "Ondura (PC)").unwrap();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &pw)).unwrap());
        let off = "/api/v1/security/2fa/disable";
        // The account password alone, a wrong or used code, a code alone.
        for body in [json!({ "password": "secret" }), json!({ "password": "secret", "code": "12345" }), json!({ "password": "secret", "code": code(0) }), json!({ "password": "wrong", "code": code(1) })] {
            let (st, _, _) = call(&app, &h, Method::POST, off, "", body).await;
            assert_eq!(st, StatusCode::FORBIDDEN);
        }
        assert!(app.store.totp_enabled(user.id).unwrap());
        // Passkeys are the web app's: added here they would replace the code.
        for path in ["begin", "finish", "delete"] {
            let (st, _, _) = call(&app, &h, Method::POST, &format!("/api/v1/passkeys/{path}"), "", json!({ "password": "secret", "id": 1 })).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{path}");
        }
        let (st, _, _) = call(&app, &h, Method::GET, "/api/v1/passkeys", "", Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        // With both it goes through; a recovery code does as well.
        let (st, _, _) = call(&app, &h, Method::POST, off, "", json!({ "password": "secret", "code": recovery[0] })).await;
        assert_eq!(st, StatusCode::OK);
        assert!(!app.store.totp_enabled(user.id).unwrap());
    }

    /// The questions that guard the second step can't be answered: then it
    /// stays as it is.
    #[tokio::test]
    async fn guards_hold_while_the_database_is_away() {
        let (app, user) = App::test();
        let secret = app.store.totp_begin(user.id).unwrap();
        let key = crate::totp::base32_decode(&secret).unwrap();
        let recovery = app.store.totp_enable(user.id, &format!("{:06}", crate::totp::code_at(&key, crate::store::now() / 30))).unwrap();
        let pw = app.store.create_mail_app_password(user.id, "Ondura (PC)").unwrap();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &pw)).unwrap());
        let (st, _, _) = call(&app, &h, Method::GET, "/api/v1/me", "", Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        // The sign-in is known from before, so these reach the guards.
        for table in ["app_passwords", "totp", "users"] {
            let away = app.store.take_away(table);
            for (path, body) in [
                ("security/2fa/disable", json!({ "password": "secret" })),
                ("security/app-password", json!({ "name": "Second" })),
                ("passkeys/delete", json!({ "password": "secret", "id": 1 })),
            ] {
                let (st, v, _) = call(&app, &h, Method::POST, &format!("/api/v1/{path}"), "", body).await;
                assert!(st.is_server_error() || (st == StatusCode::FORBIDDEN && table != "app_passwords"), "{table} {path}: {st} {v}");
            }
            drop(away);
        }
        assert!(app.store.totp_enabled(user.id).unwrap());
        assert_eq!(app.store.app_passwords(user.id).unwrap().len(), 1);
        let (st, _, _) = call(&app, &h, Method::POST, "/api/v1/security/2fa/disable", "", json!({ "password": "secret", "code": recovery[0] })).await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_client_gives_its_app_password_back() {
        let (app, user) = App::test();
        let old = app.store.create_mail_app_password(user.id, "Ondura (PC)").unwrap();
        let new = app.store.create_mail_app_password(user.id, "Ondura (browser sign-in)").unwrap();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        // Signed in with the account password there is nothing to give back.
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        let (st, v, _) = call(&app, &h, Method::POST, "/api/v1/app-password/revoke", "", Value::Null).await;
        assert_eq!((st, v["revoked"].as_bool()), (StatusCode::OK, Some(false)));
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &old)).unwrap());
        let (st, v, _) = call(&app, &h, Method::POST, "/api/v1/app-password/revoke", "", Value::Null).await;
        assert_eq!((st, v["revoked"].as_bool()), (StatusCode::OK, Some(true)));
        // The old one is gone, the other still signs in.
        let (st, _, _) = call(&app, &h, Method::GET, "/api/v1/me", "", Value::Null).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, &new)).unwrap());
        let (st, _, _) = call(&app, &h, Method::GET, "/api/v1/me", "", Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        let left = app.store.app_passwords(user.id).unwrap();
        assert_eq!(left.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["Ondura (browser sign-in)"]);
    }

    #[tokio::test]
    async fn the_client_learns_when_to_sign_in_through_the_browser() {
        let (app, user) = App::test();
        let mut s = app.store.settings(user.id).unwrap();
        s.app_passwords_only = true;
        app.store.set_settings(user.id, &s).unwrap();
        let status = |pw: &'static str| {
            let app = app.clone();
            let email = user.email.clone();
            async move {
                let mut h = HeaderMap::new();
                h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&email, pw)).unwrap());
                h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
                let r = handle(app, Method::GET, "/api/v1/me", "", &h, Bytes::new(), ip()).await;
                let st = r.status();
                (st, serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null))
            }
        };
        // The right password: refused, with the reason; a wrong one says nothing.
        let (st, v) = status("secret").await;
        assert_eq!((st, v["appPassword"].as_bool()), (StatusCode::FORBIDDEN, Some(true)));
        let (st, v) = status("wrong").await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert!(v.get("appPassword").is_none());
    }

    #[tokio::test]
    async fn send_later_from_the_client() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        let json = |r: Response| async move { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        let mime = |subject: &str| B64.encode(format!("From: {0}\r\nTo: {0}\r\nSubject: {subject}\r\nMessage-ID: <{subject}@test>\r\n\r\nHallo", user.email));
        let at = crate::store::now() + 3600;
        for subject in ["Spaeter", "Zurueck"] {
            let body = serde_json::json!({ "mime": mime(subject), "sendAt": at }).to_string();
            let r = handle(app.clone(), Method::POST, "/api/v1/submit", "", &h, Bytes::from(body), ip()).await;
            assert!(json(r).await["scheduled"].as_i64().is_some());
        }
        let r = handle(app.clone(), Method::GET, "/api/v1/scheduled", "", &h, Bytes::new(), ip()).await;
        let items = json(r).await["items"].as_array().unwrap().clone();
        assert_eq!(items.iter().map(|i| i["subject"].as_str().unwrap()).collect::<Vec<_>>(), ["Spaeter", "Zurueck"]);
        // Taken back: a draft again.
        let back = serde_json::json!({ "id": items[1]["id"] }).to_string();
        let r = handle(app.clone(), Method::POST, "/api/v1/scheduled/cancel", "", &h, Bytes::from(back), ip()).await;
        let draft = json(r).await["draft"].as_i64().expect("draft id");
        assert!(app.store.item(draft).unwrap().is_some());
        // Due: sent by the server, a copy in Sent Items.
        app.store.db().execute("UPDATE scheduled_mail SET send_at = 0", crate::db::params![]).unwrap();
        crate::webmail::mail_api::send_due(&app).await;
        assert!(app.store.scheduled_mail(user.id).unwrap().is_empty());
        let sent = app.store.ensure_folder(user.id, "sentitems").unwrap();
        let subjects: Vec<String> = app.store.items(sent.id, 0, 50).unwrap().into_iter().map(|i| i.subject).collect();
        assert!(subjects.iter().any(|s| s == "Spaeter"), "{subjects:?}");
    }

    #[tokio::test]
    async fn identity_is_public() {
        let (app, _user) = App::test();
        let h = HeaderMap::new();
        let r = handle(app, Method::GET, "/api/v1/identity", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert!(v["features"].as_array().unwrap().iter().any(|f| f == "sendAt"));
    }

    #[tokio::test]
    async fn files_and_chat_over_the_native_api() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        let json = |r: Response| async move { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        // The personal drive, an upload and its download (binary endpoints).
        let r = handle(app.clone(), Method::GET, "/api/v1/cloud/drives", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let drives = json(r).await;
        let drive = drives["drives"].as_array().or(drives.as_array()).and_then(|d| d.first()).and_then(|d| d["id"].as_i64()).expect("personal drive");
        let r = handle(app.clone(), Method::POST, "/api/v1/cloud/upload", &format!("drive={drive}&name=a.txt"), &h, Bytes::from_static(b"hello"), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let item = json(r).await["id"].as_i64().expect("item id");
        let r = handle(app.clone(), Method::GET, &format!("/api/v1/cloud/download/{item}"), "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()[..], b"hello");
        // Ondura Meet.
        let r = handle(app.clone(), Method::GET, "/api/v1/chats", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        // Webinars of one's own: made and listed, then their Q&A by token.
        let now = crate::store::now();
        let body = serde_json::json!({ "title": "Einführung", "start": now + 3600, "end": now + 7200, "description": "", "presenters": [], "registration": true, "qa": true });
        let r = handle(app.clone(), Method::POST, "/api/v1/meet/webinar", "", &h, Bytes::from(body.to_string()), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let token = json(r).await["token"].as_str().expect("webinar token").to_string();
        let r = handle(app.clone(), Method::GET, "/api/v1/meet/webinars", "", &h, Bytes::new(), ip()).await;
        assert_eq!(json(r).await["webinars"][0]["token"], token.as_str());
        let r = handle(app.clone(), Method::GET, &format!("/api/v1/meet/{token}/qa"), "", &h, Bytes::new(), ip()).await;
        assert_eq!(json(r).await["presenter"], true);
    }

    #[tokio::test]
    async fn sign_in_through_the_browser() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        let json = |r: Response| async move { (r.status(), serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null)) };
        let (st, v) = json(handle(app.clone(), Method::POST, "/api/v1/login/start", "", &h, Bytes::new(), ip()).await).await;
        assert_eq!(st, StatusCode::OK);
        let (path, poll) = (v["path"].as_str().unwrap().to_string(), v["poll"].as_str().unwrap().to_string());
        let body = Bytes::from(json!({ "poll": poll }).to_string());
        let (st, _) = json(handle(app.clone(), Method::POST, "/api/v1/login/poll", "", &h, body.clone(), ip()).await).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "pending until granted");
        // A wrong password shows the form again; the right one grants.
        let form = |pw: &str| Bytes::from(format!("user={}&password={pw}&code=", user.email.replace('@', "%40")));
        crate::app_login::handle(&app, &Method::POST, &path, &HeaderMap::new(), &form("nope"));
        let (st, _) = json(handle(app.clone(), Method::POST, "/api/v1/login/poll", "", &h, body.clone(), ip()).await).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        crate::app_login::handle(&app, &Method::POST, &path, &HeaderMap::new(), &form("secret"));
        let (st, v) = json(handle(app.clone(), Method::POST, "/api/v1/login/poll", "", &h, body.clone(), ip()).await).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["email"], user.email);
        // The app password signs in; the request is used up.
        let pw = v["appPassword"].as_str().unwrap();
        let mut auth = h.clone();
        auth.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, pw)).unwrap());
        assert_eq!(handle(app.clone(), Method::GET, "/api/v1/me", "", &auth, Bytes::new(), ip()).await.status(), StatusCode::OK);
        let (st, _) = json(handle(app.clone(), Method::POST, "/api/v1/login/poll", "", &h, body, ip()).await).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Someone signed in to the web app allows an app with one click: only on
    /// the page itself, not through a form another site sends in their name.
    #[tokio::test]
    async fn allowing_an_app_takes_its_page() {
        let (app, user) = App::test();
        let cookie = |id: i64| {
            let token = app.store.create_session(id, 3600).unwrap();
            let mut h = HeaderMap::new();
            h.insert(axum::http::header::COOKIE, HeaderValue::from_str(&format!("ondura_webmail={token}")).unwrap());
            h
        };
        let text = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap() };
        let field = |page: &str| page.split("name=confirm value=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let start = || {
            let (page, poll) = crate::login_flows::start(ip());
            (format!("/app-login/{page}"), poll)
        };
        let me = cookie(user.id);
        let (path, poll) = start();
        let send = |path: &str, h: &HeaderMap, value: &str| crate::app_login::handle(&app, &Method::POST, path, h, &Bytes::from(format!("confirm={value}")));
        // What the page has for another request, or for another session, doesn't do.
        let (other_path, _) = start();
        let other_request = field(&text(crate::app_login::handle(&app, &Method::GET, &other_path, &me, &Bytes::new())).await);
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let other_session = field(&text(crate::app_login::handle(&app, &Method::GET, &path, &cookie(ben.id), &Bytes::new())).await);
        for forged in ["1", "", &other_request, &other_session] {
            let page = text(send(&path, &me, forged)).await;
            assert!(page.contains("name=confirm"), "asked again: {page}");
            assert!(crate::login_flows::fetch(&app.store, &poll).unwrap().is_none(), "{forged}");
        }
        assert!(app.store.app_passwords(user.id).unwrap().is_empty());
        // The page's own button does, once.
        let mine = field(&text(crate::app_login::handle(&app, &Method::GET, &path, &me, &Bytes::new())).await);
        assert!(!text(send(&path, &me, &mine)).await.contains("name=confirm"));
        let (email, password) = crate::login_flows::fetch(&app.store, &poll).unwrap().unwrap();
        assert_eq!(email, user.email);
        assert_eq!(app.store.app_password_user(&password).unwrap(), Some(user.id));
        send(&path, &me, &mine);
        assert!(crate::login_flows::fetch(&app.store, &poll).unwrap().is_none());
        assert_eq!(app.store.app_passwords(user.id).unwrap().len(), 1);
        // Without a session the button does nothing.
        let (path, poll) = start();
        send(&path, &HeaderMap::new(), "1");
        assert!(crate::login_flows::fetch(&app.store, &poll).unwrap().is_none());
    }

    #[tokio::test]
    async fn sync_clients_learn_about_changes() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura/test"));
        let json = |r: Response| async move { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        let drives = json(handle(app.clone(), Method::GET, "/api/v1/cloud/drives", "", &h, Bytes::new(), ip()).await).await;
        let drive = drives["drives"][0]["id"].as_i64().unwrap();
        let r = handle(app.clone(), Method::POST, "/api/v1/cloud/folder", "", &h, Bytes::from(format!("{{\"drive\":{drive},\"name\":\"A\"}}")), ip()).await;
        let folder = json(r).await["id"].as_i64().unwrap();
        handle(app.clone(), Method::POST, "/api/v1/cloud/upload", &format!("drive={drive}&parent={folder}&name=b.txt"), &h, Bytes::from_static(b"x"), ip()).await;
        // The whole tree in one answer.
        let tree = json(handle(app.clone(), Method::GET, "/api/v1/cloud/tree", &format!("drive={drive}"), &h, Bytes::new(), ip()).await).await;
        let names: Vec<&str> = tree["items"].as_array().unwrap().iter().filter_map(|i| i["name"].as_str()).collect();
        assert!(names.contains(&"A") && names.contains(&"b.txt"), "{names:?}");
        let seq = tree["seq"].as_u64().unwrap();
        // Nothing new: the wait returns the same number (shortened here by a change).
        let (app2, h2) = (app.clone(), h.clone());
        let waiter = tokio::spawn(async move { handle(app2, Method::GET, "/api/v1/cloud/wait", &format!("drives={drive}&known={drive}:{seq}"), &h2, Bytes::new(), ip()).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished());
        handle(app.clone(), Method::POST, "/api/v1/cloud/upload", &format!("drive={drive}&name=c.txt"), &h, Bytes::from_static(b"y"), ip()).await;
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.unwrap().unwrap();
        let now = json(r).await["seq"][drive.to_string()].as_u64().unwrap();
        assert_ne!(now, seq);
    }

    #[tokio::test]
    async fn avatar_upload_fetch_delete() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura-Mail/test"));

        // Wrong content type is refused.
        let mut bad = h.clone();
        bad.insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let r = handle(app.clone(), Method::POST, "/api/v1/avatar", "", &bad, Bytes::from_static(b"nope"), ip()).await;
        assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // Upload a PNG (content is not validated, only type and size).
        let mut up = h.clone();
        up.insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        let img = Bytes::from_static(b"\x89PNG\r\n\x1a\n fake image bytes");
        let r = handle(app.clone(), Method::POST, "/api/v1/avatar", "", &up, img.clone(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);

        // Fetch it back by id.
        let r = handle(app.clone(), Method::GET, &format!("/api/v1/avatar/{}", user.id), "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get(axum::http::header::CONTENT_TYPE).unwrap(), "image/png");
        let got = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        assert_eq!(got, img);

        // And by email.
        let r = handle(app.clone(), Method::GET, &format!("/api/v1/avatar/{}", user.email), "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);

        // By an alias, a plus address and a catch-all address of the mailbox.
        let domain = user.email.rsplit_once('@').unwrap().1.to_string();
        app.store.add_alias(&format!("other.name@{domain}"), user.id).unwrap();
        app.store.add_alias(&format!("@{domain}"), user.id).unwrap();
        let local = user.email.split('@').next().unwrap();
        for addr in [format!("other.name@{domain}"), format!("{local}+news@{domain}"), format!("anything@{domain}")] {
            let r = handle(app.clone(), Method::GET, &format!("/api/v1/avatar/{addr}"), "", &h, Bytes::new(), ip()).await;
            assert_eq!(r.status(), StatusCode::OK, "{addr}");
        }
        let r = handle(app.clone(), Method::GET, "/api/v1/avatar/someone@elsewhere.example", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        // Remove it.
        let r = handle(app.clone(), Method::DELETE, "/api/v1/avatar", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = handle(app.clone(), Method::GET, &format!("/api/v1/avatar/{}", user.id), "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn me_and_incremental_sync() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura-Mail/test"));

        // Reuses the shared handler: /me lists folders.
        let r = handle(app.clone(), Method::GET, "/api/v1/me", "", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);

        // A new mail must show up in the delta feed from modseq 0.
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        app.store
            .insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox.id, mime: b"From: a@b.de\r\nSubject: Hi\r\n\r\nx", flags: 0, received: crate::store::now(), writer: "test" })
            .unwrap();

        let r = handle(app.clone(), Method::GET, "/api/v1/sync", "since=0", &h, Bytes::new(), ip()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(v["modseq"].as_i64().unwrap() > 0);
        let changes = v["changes"].as_array().unwrap();
        assert!(changes.iter().any(|c| c["type"] == "add" && c["item"]["subject"] == "Hi"));
    }

    async fn call(app: &Shared, h: &HeaderMap, method: Method, path: &str, query: &str, body: Value) -> (StatusCode, Value, Vec<u8>) {
        let body = if body.is_null() { Bytes::new() } else { Bytes::from(body.to_string()) };
        let r = handle(app.clone(), method, path, query, h, body, ip()).await;
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap().to_vec();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), bytes)
    }

    /// A client gets a long list of changes piece by piece, each of them
    /// once, and hears when it has to start over.
    #[tokio::test]
    async fn sync_in_portions() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura-Mail/test"));
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap().id;
        let kept = app.store.create_folder(user.id, None, "Projekt", crate::model::FolderClass::Mail, "web").unwrap().id;
        let mail = |i: i64| {
            let mime = format!("From: a@b.de\r\nSubject: Nr. {i}\r\n\r\n{}", "x".repeat(300));
            app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox, mime: mime.as_bytes(), flags: 0, received: 1_800_000_000 + i, writer: "test" }).unwrap()
        };
        // Everything from `since` on: the changes, where that ends, and in
        // how many pieces it came.
        let all = async |since: i64| {
            let (mut changes, mut at, mut pieces) = (Vec::new(), since, 0);
            loop {
                let (status, v, _) = call(&app, &h, Method::GET, "/api/v1/sync", &format!("since={at}"), Value::Null).await;
                assert_eq!((status, &v["reset"]), (StatusCode::OK, &json!(false)));
                changes.extend(v["changes"].as_array().unwrap().iter().map(|c| (c["type"].as_str().unwrap().to_string(), c["item"]["id"].as_i64().or(c["id"].as_i64()).unwrap(), c["folder"].as_i64())));
                let next = v["modseq"].as_i64().unwrap();
                pieces += 1;
                if v["more"] == false {
                    return (changes, next, pieces);
                }
                assert!(next > at);
                at = next;
            }
        };
        let ids: Vec<i64> = (0..40).map(mail).collect();
        let (changes, at, pieces) = all(0).await;
        assert_eq!(changes, ids.iter().map(|id| ("add".to_string(), *id, Some(inbox))).collect::<Vec<_>>());
        assert!(pieces > 2, "{pieces}");
        // Read long after it came, moved, deleted.
        app.store.update_flags(ids[3], flags::READ, 0, None, "web").unwrap();
        app.store.move_item(ids[5], kept, "web").unwrap();
        app.store.delete_item(ids[7], "web").unwrap();
        let (changes, at, _) = all(at).await;
        let expected = [("update", ids[3], Some(inbox)), ("delete", ids[5], None), ("add", ids[5], Some(kept)), ("delete", ids[7], None)];
        assert_eq!(changes, expected.map(|(kind, id, folder)| (kind.to_string(), id, folder)));
        assert_eq!(all(at).await, (vec![], at, 1));
        // It knows more than there is, or misses what is forgotten.
        let reset = async |since: i64| call(&app, &h, Method::GET, "/api/v1/sync", &format!("since={since}"), Value::Null).await.1["reset"] == true;
        assert!(reset(at + 1).await);
        for i in 0..60 {
            app.store.delete_item(mail(100 + i), "web").unwrap();
        }
        app.store.prune(60).unwrap();
        assert!(reset(at).await);
        assert!(!reset(0).await);
    }

    #[tokio::test]
    async fn client_mail_operations() {
        let (app, user) = App::test();
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(&basic(&user.email, "secret")).unwrap());
        h.insert(CLIENT_HEADER, HeaderValue::from_static("Ondura-Mail/test"));
        let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let drafts = app.store.ensure_folder(user.id, "drafts").unwrap();
        let mime = "From: Niklas <niklas@example.com>\r\nTo: anna@example.com\r\nCc: max@example.com\r\nSubject: Import\r\nMessage-ID: <imp@x>\r\n\r\nHallo";

        // Import: filed with flags, listed in the feed with recipients.
        let (st, v, _) = call(&app, &h, Method::POST, "/api/v1/import", "", json!({ "folder": drafts.id, "mime": B64.encode(mime), "draft": true, "read": true })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let id = v["id"].as_i64().unwrap();
        let (_, feed, _) = call(&app, &h, Method::GET, "/api/v1/sync", "since=0", Value::Null).await;
        let item = feed["changes"].as_array().unwrap().iter().find(|c| c["item"]["id"] == id).unwrap()["item"].clone();
        assert_eq!(item["flags"].as_i64().unwrap() & (flags::READ | flags::DRAFT), flags::READ | flags::DRAFT);
        assert_eq!(item["to"][0]["email"], "anna@example.com");
        assert_eq!(item["cc"][0]["email"], "max@example.com");
        assert_eq!(item["messageId"], "<imp@x>");

        // Raw source comes back unchanged.
        let (st, _, raw) = call(&app, &h, Method::GET, &format!("/api/v1/message/{id}/raw"), "", Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        assert!(String::from_utf8_lossy(&raw).contains("Subject: Import"));

        // Categories.
        let (st, _, _) = call(&app, &h, Method::POST, "/api/v1/categories", "", json!({ "id": id, "categories": ["Rot"] })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(app.store.item(id).unwrap().unwrap().categories, vec!["Rot".to_string()]);

        // Destroy removes it permanently and the feed reports the deletion.
        let (_, before, _) = call(&app, &h, Method::GET, "/api/v1/sync", "since=999999999", Value::Null).await;
        let (st, _, _) = call(&app, &h, Method::POST, "/api/v1/destroy", "", json!({ "id": id })).await;
        assert_eq!(st, StatusCode::OK);
        assert!(app.store.item(id).unwrap().is_none());
        let (_, after, _) = call(&app, &h, Method::GET, "/api/v1/sync", &format!("since={}", before["modseq"]), Value::Null).await;
        assert!(after["changes"].as_array().unwrap().iter().any(|c| c["type"] == "delete" && c["id"] == id));

        // Submit: a local recipient gets it, Bcc only via the envelope, a copy lands in Sent.
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let send = format!("From: {}\r\nTo: max@other.org\r\nSubject: Senden\r\n\r\nText", user.email);
        let (st, v, _) = call(&app, &h, Method::POST, "/api/v1/submit", "", json!({ "mime": B64.encode(&send), "recipients": ["max@other.org", "anna@example.com"] })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let anna_inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        assert_eq!(app.store.items(anna_inbox.id, 0, 10).unwrap().len(), 1);
        let sent = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap();
        assert_eq!(app.store.items(sent.id, 0, 10).unwrap().len(), 1);
        // Sending as somebody else is refused.
        let (st, _, _) = call(&app, &h, Method::POST, "/api/v1/submit", "", json!({ "mime": B64.encode("From: boss@example.com\r\nTo: anna@example.com\r\n\r\nx") })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let _ = inbox;
    }
}
