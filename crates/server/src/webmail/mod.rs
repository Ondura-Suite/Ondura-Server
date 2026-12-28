//! Webmail: browser access to a mailbox at `/mail`, for ordinary users.
//!
//! Any enabled mailbox can sign in (no administrator rights required) and read,
//! write and organise mail, calendar and contacts. The JSON API lives under
//! `/mail/api`; it reuses the same storage and submission paths as EWS and
//! ActiveSync, so changes made here show up in connected clients and vice
//! versa.

use std::net::IpAddr;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::info;

use crate::app::Shared;
use crate::auth::{self, LoginError};
use crate::model::flags;
use crate::store::{FolderRefused, Refused, User};

pub(crate) mod calendar_api;
mod contacts_api;
mod junk_api;
pub mod forms_api;
mod bookings_api;
pub(crate) mod passkey_api;
pub(crate) mod calls_api;
pub(crate) mod meet_api;
pub(crate) mod drive_api;
pub(crate) mod dms_api;
pub(crate) mod mail_api;
pub(crate) mod mailbox_io;
pub(crate) mod pim_api;
pub(crate) mod plan_api;
pub(crate) mod chat_api;
mod presence_api;
mod teams_api;
pub(crate) mod site_api;
pub(crate) mod smime_api;
mod notebook_api;
pub(crate) mod office_api;
pub(crate) mod settings_api;
#[cfg(test)]
mod tests;

const INDEX: &str = include_str!("index.html");
const LOGO: &str = include_str!("../admin/logo.svg");
const LOGO_DARK: &str = include_str!("../admin/logo-dark.svg");
macro_rules! symbols {
    ($($name:literal),*) => {
        /// The symbols of files, folders and kinds of content: name, light and
        /// dark drawing. Made by Ondura Core's `scripts/logos.py --server`.
        const SYMBOLS: &[(&str, &str, &str)] = &[$(
            ($name, include_str!(concat!("symbols/", $name, ".svg")), include_str!(concat!("symbols/dark/", $name, ".svg"))),
        )*];
    };
}
symbols!(
    "board", "calendar", "code", "contacts", "desktop", "diagram", "doc", "documents", "downloads", "file", "folder", "image", "mail", "music", "pdf", "pictures", "sheets", "sites",
    "slides", "sound", "text", "video", "videos", "zip"
);
pub(crate) const SERVICE_WORKER: &str = include_str!("sw.js");
/// Meet's sounds (incoming ring, ringback, joining, leaving, hanging up, new message), made by Ondura Core's
/// scripts/meet-sounds.py.
const RING: &[u8] = include_bytes!("sounds/ring.wav");
const RINGBACK: &[u8] = include_bytes!("sounds/ringback.wav");
const JOIN: &[u8] = include_bytes!("sounds/join.wav");
const JOINED: &[u8] = include_bytes!("sounds/joined.wav");
const LEFT: &[u8] = include_bytes!("sounds/left.wav");
const HANGUP: &[u8] = include_bytes!("sounds/hangup.wav");
const MESSAGE: &[u8] = include_bytes!("sounds/message.wav");
/// Noise suppression for the microphone in calls (DeepFilterNet3 and RNNoise
/// in AudioWorklets), built by Ondura Core's scripts/denoise-build.sh. The
/// DeepFilterNet wasm is kept gzip-compressed and sent that way.
const DENOISE: &[(&str, &[u8], &str, bool)] = &[
    ("df-worklet.js", include_bytes!("denoise/df-worklet.js"), "application/javascript; charset=utf-8", false),
    ("df.wasm", include_bytes!("denoise/df.wasm.gz"), "application/wasm", true),
    ("df-model.tar.gz", include_bytes!("denoise/df-model.tar.gz"), "application/octet-stream", false),
    ("rnnoise-worklet.js", include_bytes!("denoise/rnnoise-worklet.js"), "application/javascript; charset=utf-8", false),
    ("rnnoise.wasm", include_bytes!("denoise/rnnoise.wasm"), "application/wasm", false),
    ("rnnoise_simd.wasm", include_bytes!("denoise/rnnoise_simd.wasm"), "application/wasm", false),
    ("LICENSES.txt", include_bytes!("denoise/LICENSES.txt"), "text/plain; charset=utf-8", false),
];
const COOKIE: &str = "ondura_webmail";
/// A web app session ends after two weeks without use; every use (at most
/// once an hour) moves the end on, so people who keep working stay signed in.
const SESSION_LIFETIME: i64 = 14 * 24 * 3600;
/// Writer tag for changes made through webmail, so a user's own clients can tell
/// their echoes apart (same role as "ews" or an ActiveSync device id).
pub(crate) const WRITER: &str = "webmail";


pub(crate) type ApiResult = Result<Value, (StatusCode, String)>;

pub(crate) fn bad(msg: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.into())
}

pub(crate) fn not_found() -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, "Not found".into())
}

/// Why something wasn't done, when that is for the person: a refusal of the
/// server's own (`bail!("…")`, [`Refused`]). `None` for what the database, the
/// disk or a library says. That names statements, paths and addresses.
pub(crate) fn for_people(e: &anyhow::Error) -> Option<String> {
    let own_words = e.source().is_none() && (e.is::<&'static str>() || e.is::<String>());
    (own_words || e.is::<Refused>() || e.is::<FolderRefused>()).then(|| e.to_string())
}

/// The answer to something that wasn't done: the reason, or else that
/// something went wrong, and the log says what.
pub(crate) fn internal(e: anyhow::Error) -> (StatusCode, String) {
    match for_people(&e) {
        Some(why) if e.downcast_ref() == Some(&crate::cloud::GONE) => (StatusCode::GONE, why),
        Some(why) => bad(why),
        None if e.is::<crate::http::NoRoom>() => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        None if crate::filestore::is_full(&e) => (StatusCode::INSUFFICIENT_STORAGE, "There is no room left for this on the server.".into()),
        None => {
            tracing::warn!("a request failed: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on the server. Please try again later.".into())
        }
    }
}

pub(crate) fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, (StatusCode, String)> {
    crate::http::json(body)
}

/// Attachment download, shared with the client API.
pub(crate) fn attachment(app: &Shared, user: &User, id: &str, idx: &str) -> Response {
    security_headers(mail_api::attachment(app, user, id, idx, true))
}

pub(crate) fn json_response(r: ApiResult) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err((code, msg)) => (code, axum::Json(json!({ "error": msg }))).into_response(),
    }
}

/// The answer to a sign-in that couldn't be checked: nothing is wrong with
/// what was entered.
pub(crate) fn not_checked(e: &anyhow::Error) -> Response {
    tracing::warn!("sign-in not checked: {e:#}");
    sign_in_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "The sign-in can't be checked right now. Try again later.")
}

/// A sign-in error: the English text plus a stable `code` the pages use to
/// show it in the person's language (older pages just show the text).
pub(crate) fn sign_in_error(status: StatusCode, code: &str, msg: &str) -> Response {
    (status, axum::Json(json!({ "error": msg, "code": code }))).into_response()
}

/// Refused by the count per address of what needs no sign-in (see `netlimit::often`).
fn too_often() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "600")], axum::Json(json!({ "error": "Too many requests from your address. Please try again later." }))).into_response()
}

/// `security_headers`, keeping the caching header the response brought
/// (previews and page pictures).
fn keep_cache(r: Response) -> Response {
    let cache = r.headers().get(header::CACHE_CONTROL).cloned();
    let mut r = security_headers(r);
    if let Some(c) = cache {
        r.headers_mut().insert(header::CACHE_CONTROL, c);
    }
    r
}

fn security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    // A response may bring stricter or narrower rules of its own (stored
    // files); those are kept.
    let own_csp = h.contains_key("Content-Security-Policy");
    if !h.contains_key("X-Frame-Options") {
        h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    }
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    if !own_csp {
        h.insert(
        "Content-Security-Policy",
        // Everything but the page itself (see `shell`): nothing there runs script.
        HeaderValue::from_static("default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; frame-ancestors 'none'"),
        );
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The session cookies sent: usually one; with apps under host names of
/// their own a host-only cookie from before may come along with the shared one.
fn session_tokens(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .filter(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

pub(crate) fn session_user(app: &Shared, headers: &HeaderMap) -> anyhow::Result<Option<User>> {
    Ok(session(app, headers)?.map(|(user, _)| user))
}

/// Who is signed in to the web app, and the token of that session. An error
/// when that can't be looked up: nobody is signed out because of it.
pub(crate) fn session(app: &Shared, headers: &HeaderMap) -> anyhow::Result<Option<(User, String)>> {
    for token in session_tokens(headers) {
        // Any enabled mailbox may use webmail; room and shared mailboxes are
        // not meant for interactive sign-in.
        if let Some(user) = app.store.web_session_user(&token)?.filter(|u| u.enabled && u.kind == "user") {
            crate::http::signed_in(user.id);
            return Ok(Some((user, token)));
        }
    }
    Ok(None)
}

/// The token of the session `user` sent this request with, if there is one
/// (a client of the API signs in with a password instead).
fn own_session(app: &Shared, user: &User, headers: &HeaderMap) -> Result<Option<String>, (StatusCode, String)> {
    for token in session_tokens(headers) {
        if app.store.web_session_user(&token).map_err(internal)?.is_some_and(|u| u.id == user.id) {
            return Ok(Some(token));
        }
    }
    Ok(None)
}

/// The webmail single-page app shell (index.html). Served under `/mail` and the
/// other per-app paths (`/files`, `/sharepoint`, `/tasks`, `/notes`, `/`); the
/// SPA reads its path to decide which app to open. The JSON API and assets stay
/// under `/mail`.
/// The web app's page with the shared icon set put in.
static PAGE: std::sync::LazyLock<crate::i18n::Page> = std::sync::LazyLock::new(|| crate::i18n::Page::new(INDEX));

pub fn shell(app: &Shared, path: &str, headers: &HeaderMap) -> Response {
    let mut head = crate::pwa::page_for(app, &crate::branding::page(app, &PAGE.head), path, headers);
    // With apps under host names of their own the page learns them.
    if let Some(meta) = crate::apphosts::meta(&app.cfg) {
        head = head.replacen("<head>\n", &format!("<head>\n{meta}\n"), 1);
    }
    // The message pane renders sanitized HTML mail; images are allowed from
    // https and data: so remote and inline pictures display. WebAssembly
    // runs the noise suppression of calls.
    security_headers(PAGE.answer(head, "style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; frame-ancestors 'none'"))
}

pub async fn handle(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Response {
    let rest = path.trim_start_matches("/mail");
    if !rest.starts_with("/api") {
        if rest.is_empty() {
            return security_headers(Redirect::temporary("/mail/").into_response());
        }
        if rest == "/sw.js" {
            let mut r = (StatusCode::OK, SERVICE_WORKER).into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8"));
            // Notifications open any page of the app, so the worker covers the whole site.
            r.headers_mut().insert("Service-Worker-Allowed", HeaderValue::from_static("/"));
            return security_headers(r);
        }
        // Installable apps: manifests and home screen icons.
        if let Some(file) = rest.strip_prefix("/pwa/")
            && let Some(r) = crate::pwa::response(&app, file, query, headers, None)
        {
            return keep_cache(r);
        }
        if let Some(sound) = match rest {
            "/sounds/ring.wav" => Some(RING),
            "/sounds/ringback.wav" => Some(RINGBACK),
            "/sounds/join.wav" => Some(JOIN),
            "/sounds/joined.wav" => Some(JOINED),
            "/sounds/left.wav" => Some(LEFT),
            "/sounds/hangup.wav" => Some(HANGUP),
            "/sounds/message.wav" => Some(MESSAGE),
            _ => None,
        } {
            let mut r = crate::filebody::shared(vec![Bytes::from_static(sound)]);
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
            return keep_cache(r);
        }
        if let Some(name) = rest.strip_prefix("/denoise/")
            && let Some((_, data, kind, gzipped)) = DENOISE.iter().find(|(n, ..)| *n == name)
        {
            let mut r = crate::filebody::shared(vec![Bytes::from_static(data)]);
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
            if *gzipped {
                h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            }
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
            return keep_cache(r);
        }
        if rest == "/logo.svg" {
            return crate::branding::logo_response(&app, LOGO);
        }
        if rest == "/logo-dark.svg" {
            return crate::branding::logo_response(&app, LOGO_DARK);
        }
        if let Some(name) = rest.strip_prefix("/symbols/").and_then(|f| f.strip_suffix(".svg")) {
            let (name, dark) = name.strip_prefix("dark/").map_or((name, false), |n| (n, true));
            return match SYMBOLS.iter().find(|(n, ..)| *n == name) {
                Some((_, light, deep)) => keep_cache(crate::branding::picture_response("image/svg+xml", if dark { *deep } else { *light }, "public, max-age=86400")),
                None => StatusCode::NOT_FOUND.into_response(),
            };
        }
        // Release links of quarantine notices: no sign-in, the token is the key.
        if let Some(token) = rest.strip_prefix("/release/")
            && (method == Method::GET || method == Method::POST)
        {
            return crate::quarantine::release_page(&app, token, method == Method::POST, headers).await;
        }
        if let Some(code) = rest.strip_prefix("/i18n/").and_then(|f| f.strip_suffix(".json")) {
            return security_headers(crate::i18n::pack_response(crate::i18n::Ui::WebApp, code));
        }
        return shell(&app, path, headers);
    }
    let api = rest.trim_start_matches("/api");
    // The SAML provider posts its answer from its own site, as a plain form.
    if api == "/saml/acs" && method == Method::POST {
        return saml_acs(&app, &body, headers, ip);
    }
    // Mutating requests must carry the webmail header and, if a browser sends
    // one, a same-origin Origin; both block cross-site POSTs.
    if method != Method::GET && (headers.get("X-Ondura-Mail").is_none() || !crate::http::origin_ok(headers)) {
        return json_response(Err((StatusCode::FORBIDDEN, "missing request header".into())));
    }
    if api == "/login" && method == Method::POST {
        return security_headers(login(&app, &body, ip, headers).await);
    }
    if method == Method::POST && api == "/passkey/begin" {
        return security_headers(json_response(passkey_api::sign_in_begin(&app, headers)));
    }
    if method == Method::POST && api == "/passkey/finish" {
        return security_headers(passkey_api::sign_in_finish(&app, &body, headers, ip));
    }
    // Public cloud share links need no account: resolve, browse, download and —
    // for an edit link — upload.
    if crate::features::on(&app, "files") && let Some(rest) = api.strip_prefix("/cloud/shared/") {
        let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
        if method == Method::POST && sub == "unlock" {
            let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
            return security_headers(drive_api::unlock_link(&app, token, &body, !plain));
        }
        // A password-protected link only says that it is locked until the
        // password has been entered.
        if !drive_api::link_unlocked(&app, token, headers) {
            return security_headers((StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "This link is protected by a password.", "locked": true }))).into_response());
        }
        if method == Method::POST && sub == "upload" {
            return security_headers(drive_api::shared_upload(&app, token, query, headers, &body));
        }
        // Files opened in the browser's editors through the link.
        if let Some(op) = sub.strip_prefix("office/") {
            let who = office_api::Who::Guest(token);
            let _in = match office_api::enter(&who).await {
                Ok(entered) => entered,
                Err(e) => return security_headers(json_response(Err(e))),
            };
            return match (&method, op) {
                (&Method::POST, "open") => security_headers(json_response(crate::blocking(|| office_api::open(&app, &who, &body)))),
                (&Method::POST, "save") => security_headers(json_response(crate::blocking(|| office_api::save(&app, &who, &body)))),
                (&Method::POST, "upload") => security_headers(json_response(crate::blocking(|| office_api::upload(&app, &who, query, &body)))),
                (&Method::GET, "media") => security_headers(crate::blocking(|| office_api::media(&app, &who, query))),
                (&Method::GET, "sheetextras") => security_headers(json_response(crate::blocking(|| office_api::sheet_extras(&app, &who, query)))),
                (&Method::GET, "chart") => security_headers(json_response(crate::blocking(|| office_api::chart(&app, &who, query)))),
                (&Method::GET, "pdfpage") => keep_cache(office_api::pdf_page(&app, &who, query).await),
                (&Method::GET, "pdfwords") => keep_cache(office_api::pdf_words(&app, &who, query).await),
                _ => json_response(Err((StatusCode::NOT_FOUND, "Not found".into()))),
            };
        }
        if method == Method::GET {
            return match sub {
                "" => security_headers(json_response(drive_api::shared_meta(&app, token))),
                "items" => security_headers(json_response(drive_api::shared_items(&app, token, query))),
                "download" => security_headers(drive_api::shared_download(&app, token, query)),
                "zip" => security_headers(crate::blocking(|| drive_api::shared_zip(&app, token, query))),
                _ => json_response(Err((StatusCode::NOT_FOUND, "Not found".into()))),
            };
        }
    }
    // Single sign-on: whether it is offered, the way out to the provider and
    // the way back.
    if method == Method::GET && api == "/oidc" {
        let o = app.oidc();
        return security_headers(axum::Json(json!({ "enabled": o.ready(), "label": o.label })).into_response());
    }
    if method == Method::GET && api == "/oidc/start" {
        return match crate::oidc::start(&app).await {
            Ok((url, state)) => {
                let mut r = axum::response::Redirect::to(&url).into_response();
                // Lax, so it comes back with the provider's redirect.
                let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
                let secure = if plain { "" } else { " Secure;" };
                if let Ok(v) = HeaderValue::from_str(&format!("ondura_oidc={state}; Path=/mail/api/oidc; HttpOnly;{secure} SameSite=Lax; Max-Age=600")) {
                    r.headers_mut().insert(header::SET_COOKIE, v);
                }
                set_return_cookie(&app, &mut r, query, "Lax");
                r
            }
            Err(e) => {
                tracing::warn!("single sign-on could not start: {e:#}");
                axum::response::Redirect::to(&auth_page(&app, headers, "#sso-error=start")).into_response()
            }
        };
    }
    if method == Method::GET && api == "/oidc/callback" {
        return oidc_callback(&app, query, headers, ip).await;
    }
    // The same with SAML 2.0.
    if method == Method::GET && api == "/saml" {
        let s = app.saml();
        return security_headers(axum::Json(json!({ "enabled": s.ready(), "label": s.label })).into_response());
    }
    if method == Method::GET && api == "/saml/metadata" {
        let mut r = (StatusCode::OK, crate::saml::metadata(app.hostname())).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/samlmetadata+xml"));
        return security_headers(r);
    }
    if method == Method::GET && api == "/saml/start" {
        return match crate::saml::start(&app) {
            Ok((url, state)) => {
                let mut r = axum::response::Redirect::to(&url).into_response();
                // SameSite=None: it has to come along with the provider's cross-site POST.
                if let Ok(v) = HeaderValue::from_str(&format!("ondura_saml={state}; Path=/mail/api/saml; HttpOnly; Secure; SameSite=None; Max-Age=600")) {
                    r.headers_mut().insert(header::SET_COOKIE, v);
                }
                set_return_cookie(&app, &mut r, query, "None");
                r
            }
            Err(e) => {
                tracing::warn!("SAML sign-in could not start: {e:#}");
                axum::response::Redirect::to(&auth_page(&app, headers, "#sso-error=start")).into_response()
            }
        };
    }
    // Guests on a document's share link see the pictures that document shows.
    if method == Method::GET
        && let Some(token) = api.strip_prefix("/image/")
        && let Some(link) = mail_api::query_param(query, "link")
    {
        let shown = app.collab_enabled()
            && crate::collab::server::opened_by_link(&app, link).and_then(|(doc, _)| app.store.doc(doc).ok().flatten()).is_some_and(|d| d.content.contains(&format!("/mail/api/image/{token}")));
        return if shown { image_response(&app, token) } else { StatusCode::NOT_FOUND.into_response() };
    }
    // Site calendars for calendar apps, by their secret link.
    if method == Method::GET
        && let Some(token) = api.strip_prefix("/site/feed/")
    {
        return security_headers(site_api::feed_ics(&app, token));
    }
    // Everything below may be asked with a session.
    let session = match session(&app, headers) {
        Ok(found) => found,
        Err(e) => return security_headers(json_response(Err(internal(e)))),
    };
    let by = session.as_ref().map(|(user, _)| user.clone());
    // Forms answered through their link, signed in or not.
    if let Some(token) = api.strip_prefix("/form/") {
        let user = by;
        if user.is_none() && method == Method::POST && crate::netlimit::often("form", ip, 120, std::time::Duration::from_secs(3600)) {
            return security_headers(too_often());
        }
        if let Some(token) = token.strip_suffix("/upload") {
            return security_headers(json_response(forms_api::upload(&app, user, &method, token, query, &body)));
        }
        return security_headers(json_response(forms_api::handle_public(&app, user, &method, token, &body)));
    }
    // Booking pages: anyone with the link picks a free time.
    if let Some(rest) = api.strip_prefix("/book/") {
        let user = by;
        // A booking mails the address given: few per hour from one address.
        if user.is_none() && method == Method::POST && !rest.starts_with("c/") && crate::netlimit::often("booking", ip, 10, std::time::Duration::from_secs(3600)) {
            return security_headers(too_often());
        }
        return security_headers(json_response(bookings_api::handle_public(&app, user, &method, rest, query, &body).await));
    }
    // Meeting rooms: for accounts and for guests with the link.
    if let Some(rest) = api.strip_prefix("/meet/")
        && rest != "webinar"
        && rest != "webinars"
    {
        let user = by;
        // Registering for a webinar mails the address given.
        if user.is_none() && method == Method::POST && rest.ends_with("/register") && crate::netlimit::often("register", ip, 10, std::time::Duration::from_secs(3600)) {
            return security_headers(too_often());
        }
        // Every name given is a guest the server keeps for an hour. A whole
        // office may come from one address to a webinar.
        if user.is_none() && method == Method::POST && rest.ends_with("/guest") && crate::netlimit::often("guest", ip, 200, std::time::Duration::from_secs(3600)) {
            return security_headers(too_often());
        }
        // Pictures of the people in a meeting's call, also for its guests.
        if method == Method::GET
            && let Some((token, id)) = rest.split_once("/avatar/")
        {
            return security_headers(meet_api::avatar(&app, user, token, id, query));
        }
        return security_headers(json_response(meet_api::handle(&app, user, &method, rest, query, headers, &body).await));
    }
    let Some((user, token)) = session else {
        return json_response(Err((StatusCode::UNAUTHORIZED, "Not signed in".into())));
    };
    if api == "/logout" && method == Method::POST {
        for t in session_tokens(headers) {
            let _ = app.store.delete_session(&t);
        }
        crate::presence::leave(user.id);
        return security_headers(json_response(Ok(json!({ "ok": true }))));
    }
    // Two-step sign-in required but not set up: only setting it up works.
    if !crate::signin::setup_path(api) {
        match app.store.must_set_up_two_step(user.id) {
            Ok(false) => {}
            Ok(true) => return security_headers((StatusCode::FORBIDDEN, axum::Json(json!({ "error": "Set up two-step sign-in first.", "setup2fa": true }))).into_response()),
            Err(e) => return security_headers(json_response(Err(internal(e)))),
        }
    }
    // The account's own sign-ins and devices (need the session cookie).
    if api.starts_with("/security/session") || api == "/security/device/remove" {
        return security_headers(json_response(own_sessions(&app, &user, &method, api, headers, &body)));
    }
    let renewed = app.store.renew_session(&token, SESSION_LIFETIME).unwrap_or(false);
    let mut r = signed_in(app.clone(), user, &method, api, query, headers, body).await;
    if renewed {
        set_session_cookie(r.headers_mut(), &app, headers, &token);
    }
    r
}

/// Every API call of a signed-in account: the binary up- and downloads and
/// then the JSON router. Shared by the web app (session cookie) and the
/// native client API (`/api/v1`, HTTP Basic), so an Ondura client reaches
/// everything the web app does.
pub(crate) async fn signed_in(app: Shared, user: User, method: &Method, api: &str, query: &str, headers: &HeaderMap, body: Bytes) -> Response {
    let method = method.clone();
    let signed_in_email = user.email.clone();
    // Working in a shared mailbox (or another person's mailbox with full
    // access): mail calls name it in a header and then run as that mailbox.
    let (user, opened_by) = match delegated_mailbox(&app, &user, headers, query, &method, api) {
        Ok(Some(owner)) => (owner, Some(user)),
        Ok(None) => (user, None),
        Err(e) => return security_headers(json_response(Err(e))),
    };
    let delegated = opened_by.is_some();
    if let Some(by) = &opened_by {
        match (method.as_str(), api) {
            ("GET", "/me") => return security_headers(json_response(me_opened(&app, &user, by))),
            ("POST", "/send") => return security_headers(json_response(mail_api::send_opened(&app, &user, by, &body).await)),
            _ => {}
        }
    }
    // Attachment downloads return binary, handled before the JSON router.
    // S/MIME keys are used in one's own mailbox and, by those with full
    // access, in a shared mailbox (its own keys); never in another person's.
    let use_keys = !delegated || user.kind == "shared";
    if method == Method::GET
        && let Some(rest) = api.strip_prefix("/message/")
    {
        if let Some((id, idx)) = rest.split_once("/attachment/") {
            return security_headers(mail_api::attachment(&app, &user, id, idx, use_keys));
        }
        return security_headers(json_response(mail_api::message(&app, &user, rest, use_keys)));
    }
    // The whole mailbox out (a ZIP archive, streamed) and in (batches).
    if method == Method::GET && api == "/mailbox/export" {
        if delegated {
            app.store.audit(&signed_in_email, "delegate.mailbox.export", &user.email);
        }
        return security_headers(mailbox_io::export(&app, &user));
    }
    if method == Method::POST && api == "/mailbox/import" {
        if delegated {
            app.store.audit(&signed_in_email, "delegate.mailbox.import", &user.email);
        }
        return security_headers(json_response(crate::blocking(|| mailbox_io::import(&app, &user, &body))));
    }
    // A form's answers, as a list or a CSV file.
    if method == Method::GET
        && let Some((id, what)) = api.strip_prefix("/forms/").and_then(|r| r.split_once('/'))
        && let Ok(id) = id.parse::<i64>()
    {
        return match what {
            "csv" => security_headers(forms_api::csv(&app, &user, id, query).unwrap_or_else(|e| json_response(Err(e)))),
            "responses" => security_headers(json_response(forms_api::responses(&app, &user, id))),
            w if w.starts_with("file/") => security_headers(forms_api::file(&app, &user, id, &w[5..]).unwrap_or_else(|e| json_response(Err(e)))),
            _ => json_response(Err(not_found())),
        };
    }
    if method == Method::GET
        && let Some(id) = api.strip_prefix("/smime/cert/")
    {
        return security_headers(smime_api::download(&app, &user, id));
    }
    // Breakout rooms of a call.
    if api.starts_with("/call/rooms") || api == "/call/move" {
        return security_headers(json_response(calls_api::rooms(&app, &user, &method, api, query, &body)));
    }
    // Passkeys of the account (they need the host name the browser used).
    if api == "/passkeys" || api.starts_with("/passkeys/") {
        return security_headers(json_response(passkey_api::handle(&app, &user, &method, api, headers, &body)));
    }
    // Pictures in notes and documents (binary upload / download).
    if method == Method::POST && api == "/image" {
        return security_headers(match app.store.add_image(user.id, &body) {
            Ok(token) => axum::Json(json!({ "url": format!("/mail/api/image/{token}") })).into_response(),
            Err(e) => json_response(Err(internal(e))),
        });
    }
    if method == Method::GET
        && let Some(token) = api.strip_prefix("/image/")
    {
        return image_response(&app, token);
    }
    // BIMI logos of sender domains, shown for mail that passed DMARC.
    if method == Method::GET
        && let Some(domain) = api.strip_prefix("/bimi/")
    {
        return security_headers(crate::bimi::sender_response(&app, domain).await);
    }
    // Avatars (binary / upload), shared with the native client API.
    if let Some(target) = api.strip_prefix("/avatar/") {
        if method == Method::GET {
            return security_headers(crate::api::serve_avatar(&app, target));
        }
    } else if api == "/avatar" {
        let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
        match method {
            Method::POST => return security_headers(crate::api::set_avatar(&app, user.id, content_type, &body)),
            Method::DELETE => return security_headers(crate::api::delete_avatar(&app, user.id)),
            _ => {}
        }
    }
    // Files in chat conversations (binary upload / download).
    if crate::features::on(&app, "dms") {
        if method == Method::POST && api == "/dms/upload" {
            return security_headers(json_response(crate::blocking(|| dms_api::upload(&app, &user, query, headers, &body))));
        }
        if method == Method::GET && let Some(id) = api.strip_prefix("/dms/file/") {
            return dms_api::file(&app, &user, id, query);
        }
        if method == Method::GET && let Some(id) = api.strip_prefix("/dms/thumb/") {
            return dms_api::thumb(&app, &user, id).await;
        }
    }
    if method == Method::POST && api == "/chat/file" {
        return security_headers(json_response(chat_api::upload(&app, &user, query, headers, &body)));
    }
    if method == Method::GET && let Some(id) = api.strip_prefix("/chat/file/") {
        return security_headers(chat_api::download(&app, &user, id));
    }
    if method == Method::GET && let Some(id) = api.strip_prefix("/chat/thumb/") {
        return keep_cache(chat_api::thumb(&app, &user, id).await);
    }
    if method == Method::GET && let Some(id) = api.strip_prefix("/chat/gif/preview/") {
        return security_headers(chat_api::gif_preview(&app, id).await);
    }
    // Cloud file upload / download (binary), when the module is enabled.
    if crate::features::on(&app, "files") {
        if method == Method::POST && api == "/site/list/file" {
            return security_headers(json_response(site_api::upload_file(&app, &user, query, headers, &body)));
        }
        if method == Method::GET && let Some(id) = api.strip_prefix("/site/list/file/") {
            return security_headers(site_api::download_file(&app, &user, id));
        }
        if method == Method::POST && api == "/note/upload" {
            return security_headers(json_response(pim_api::upload_note_file(&app, &user, query, headers, &body)));
        }
        if method == Method::POST && api == "/cloud/upload" {
            return security_headers(drive_api::upload(&app, &user, query, headers, &body));
        }
        if method == Method::GET && let Some(id) = api.strip_prefix("/cloud/thumb/") {
            return keep_cache(drive_api::thumb(&app, &user, id).await);
        }
        if method == Method::GET && api == "/cloud/zip" {
            return security_headers(crate::blocking(|| drive_api::download_zip(&app, &user, query)));
        }
        if method == Method::GET && api == "/cloud/tree" {
            return security_headers(crate::blocking(|| drive_api::tree(&app, &user, query)));
        }
        if method == Method::GET && let Some(id) = api.strip_prefix("/cloud/download/") {
            return security_headers(drive_api::download(&app, &user, id));
        }
        if let Some(op) = api.strip_prefix("/cloud/office/") {
            let who = office_api::Who::User(&user);
            let _in = match office_api::enter(&who).await {
                Ok(entered) => entered,
                Err(e) => return security_headers(json_response(Err(e))),
            };
            return match (&method, op) {
                (&Method::POST, "upload") => security_headers(json_response(crate::blocking(|| office_api::upload(&app, &who, query, &body)))),
                (&Method::GET, "media") => security_headers(crate::blocking(|| office_api::media(&app, &who, query))),
                (&Method::GET, "chart") => security_headers(json_response(crate::blocking(|| office_api::chart(&app, &who, query)))),
                (&Method::GET, "sheetextras") => security_headers(json_response(crate::blocking(|| office_api::sheet_extras(&app, &who, query)))),
                (&Method::GET, "pdfpage") => keep_cache(office_api::pdf_page(&app, &who, query).await),
                (&Method::GET, "pdfwords") => keep_cache(office_api::pdf_words(&app, &who, query).await),
                _ => security_headers(json_response(route(&app, &user, &method, api, query, &body).await)),
            };
        }
        if method == Method::GET && api == "/cloud/version/download" {
            return security_headers(drive_api::download_version(&app, &user, query));
        }
    }
    if method == Method::GET && api == "/contacts/export.vcf" {
        return security_headers(contacts_api::export(&app, &user));
    }
    if method == Method::GET && api == "/calendar/export.ics" {
        return security_headers(calendar_api::export(&app, &user, query));
    }
    // A new password signs every other browser out (the one asking stays).
    if method == Method::POST && api == "/password" {
        let changed = own_session(&app, &user, headers).and_then(|keep| settings_api::password(&app, &user, &body, &keep.unwrap_or_default()));
        return security_headers(json_response(changed));
    }
    // Notifications belong to a browser's sign-in and end with it, so only a
    // browser can ask for them (not a client with an app password).
    if method == Method::POST && api == "/push/subscribe" {
        return security_headers(json_response(own_session(&app, &user, headers).and_then(|session| match session {
            Some(session) => settings_api::push_subscribe(&app, &user, &body, &session),
            None => Err((StatusCode::FORBIDDEN, "Notifications are for browsers signed in to the web app.".into())),
        })));
    }
    let result = route(&app, &user, &method, api, query, &body).await;
    security_headers(json_response(result))
}

/// The mail calls that can run in a mailbox opened with full access. Anything
/// else (settings, calendar, files, …) stays with the signed-in account.
fn delegable(method: &Method, api: &str) -> bool {
    if *method == Method::GET {
        return matches!(api, "/me" | "/messages" | "/categories" | "/snoozed" | "/mailbox/export") || api.starts_with("/message/");
    }
    matches!(
        api,
        "/draft" | "/send" | "/scheduled/cancel" | "/flag" | "/categorize" | "/move" | "/junk" | "/delete" | "/empty" | "/sweep" | "/bulk" | "/snooze" | "/unsnooze"
            | "/folder" | "/folder/rename" | "/folder/delete" | "/folder/read" | "/folder/read-all" | "/mailbox/import"
    )
}

/// Resolve `X-Ondura-Mailbox: <account id>` (or `?mailbox=<id>` on plain
/// links such as attachment downloads): the mailbox to act in, when it isn't
/// the caller's own. Requires full access; sending also requires send-as.
fn delegated_mailbox(app: &Shared, user: &User, headers: &HeaderMap, query: &str, method: &Method, api: &str) -> Result<Option<User>, (StatusCode, String)> {
    let from_header = headers.get("X-Ondura-Mailbox").and_then(|v| v.to_str().ok()).map(str::to_string);
    let from_query = (*method == Method::GET).then(|| mail_api::query_param(query, "mailbox").map(str::to_string)).flatten();
    let Some(id) = from_header.or(from_query).and_then(|v| v.trim().parse::<i64>().ok()) else {
        return Ok(None);
    };
    if id == user.id || !delegable(method, api) {
        return Ok(None);
    }
    let owner = app.store.user(id).map_err(internal)?.filter(|o| o.mailbox);
    let Some(owner) = owner.filter(|o| app.store.can_access(user.id, o.id)) else {
        return Err((StatusCode::FORBIDDEN, "You don't have access to that mailbox.".into()));
    };
    if api == "/send" && !app.store.can_send_as(user.id, owner.id) {
        // On behalf: the message goes out from the signed-in account with the
        // mailbox's address as From (and the account as Sender).
        if app.store.can_send_on_behalf(user.id, owner.id) {
            app.store.audit(&user.email, "delegate.send", &format!("{} (on behalf)", owner.email));
            return Ok(None);
        }
        return Err((StatusCode::FORBIDDEN, "You can read this mailbox but not send from it. Ask an administrator for send-as or send-on-behalf permission.".into()));
    }
    if matches!(api, "/send" | "/delete" | "/empty" | "/move" | "/sweep") {
        app.store.audit(&user.email, &format!("delegate.{}", api.trim_start_matches('/')), &owner.email);
    }
    Ok(Some(owner))
}

async fn route(app: &Shared, user: &User, method: &Method, api: &str, query: &str, body: &Bytes) -> ApiResult {
    // Shared plans and sites keep their data in the file store (the rest of
    // each feature is checked before, see `features`).
    if (api.starts_with("/cloud") || api.starts_with("/plan") || api.starts_with("/site") || api.starts_with("/team")) && !crate::features::on(app, "files") {
        return Err(not_found());
    }
    match (method, api) {
        (&Method::GET, "/cloud/drives") => drive_api::drives(app, user),
        (&Method::POST, "/cloud/library") => drive_api::create_library(app, user, body),
        (&Method::POST, "/cloud/library/rename") => drive_api::rename_drive(app, user, body),
        (&Method::POST, "/cloud/library/delete") => drive_api::delete_library(app, user, body),
        (&Method::GET, "/cloud/items") => drive_api::items(app, user, query),
        (&Method::GET, "/cloud/wait") => drive_api::wait(app, user, query).await,
        (&Method::POST, "/cloud/folder") => drive_api::create_folder(app, user, body),
        (&Method::POST, "/cloud/doc") => drive_api::create_doc(app, user, body),
        (&Method::POST, "/cloud/office/open") => crate::blocking(|| office_api::open(app, &office_api::Who::User(user), body)),
        (&Method::POST, "/cloud/office/save") => crate::blocking(|| office_api::save(app, &office_api::Who::User(user), body)),
        (&Method::POST, "/cloud/office/new") => crate::blocking(|| office_api::create(app, user, body)),
        (&Method::POST, "/cloud/office/convert") => crate::blocking(|| office_api::convert(app, user, body)),
        (&Method::POST, "/cloud/office/topdf") => crate::blocking(|| office_api::to_pdf(app, user, body)),
        (&Method::POST, "/cloud/office/extract") => crate::blocking(|| office_api::extract(app, user, body)),
        (&Method::POST, "/cloud/office/redact") => crate::blocking(|| office_api::redact(app, user, body)),
        (&Method::POST, "/cloud/office/sign") => crate::blocking(|| office_api::sign(app, user, body)),
        (&Method::GET, "/cloud/office/signatures") => crate::blocking(|| office_api::signatures(app, user, query)),
        (&Method::POST, "/cloud/office/mention") => office_api::mention(app, user, body),
        (&Method::GET, "/cloud/office/item") => office_api::item_info(app, user, query),
        (&Method::GET, "/cloud/office/odf") => crate::blocking(|| office_api::odf_info(app, user, query)),
        (&Method::POST, "/cloud/office/revisions") => crate::blocking(|| office_api::revisions(app, user, body)),
        (&Method::POST, "/cloud/rename") => drive_api::rename_item(app, user, body),
        (&Method::POST, "/cloud/move") => drive_api::move_item(app, user, body),
        (&Method::POST, "/cloud/delete") => drive_api::delete_item(app, user, body),
        (&Method::GET, "/cloud/trash") => drive_api::trash(app, user, query),
        (&Method::POST, "/cloud/trash/restore") => drive_api::restore_item(app, user, body),
        (&Method::POST, "/cloud/trash/delete") => drive_api::trash_delete(app, user, body),
        (&Method::POST, "/cloud/trash/empty") => drive_api::trash_empty(app, user, body),
        (&Method::GET, "/cloud/members") => drive_api::members(app, user, query),
        (&Method::POST, "/cloud/member") => drive_api::set_member(app, user, body),
        (&Method::POST, "/cloud/member/delete") => drive_api::remove_member(app, user, body),
        (&Method::GET, "/cloud/recent") => drive_api::recent(app, user, query),
        (&Method::POST, "/cloud/alive") => drive_api::alive(app, user, body),
        (&Method::GET, "/cloud/shared-with-me") => drive_api::shared_with_me(app, user),
        (&Method::GET, "/cloud/shared-by-me") => drive_api::shared_by_me(app, user),
        (&Method::GET, "/cloud/search") => crate::blocking(|| drive_api::search(app, user, query)),
        (&Method::GET, "/cloud/versions") => drive_api::versions(app, user, query),
        (&Method::POST, "/cloud/version/restore") => drive_api::restore_version(app, user, body),
        (&Method::GET, "/cloud/links") => drive_api::item_links(app, user, query),
        (&Method::POST, "/cloud/link") => drive_api::create_item_link(app, user, body),
        (&Method::POST, "/cloud/label") => drive_api::set_label(app, user, body),
        (&Method::GET, "/labels") => drive_api::labels(app),
        (&Method::POST, "/cloud/link/update") => drive_api::update_item_link(app, user, body),
        (&Method::POST, "/cloud/link/revoke") => drive_api::revoke_item_link(app, user, body),
        (&Method::GET, "/cloud/library/links") => drive_api::library_links(app, user, query),
        (&Method::POST, "/cloud/library/link") => drive_api::create_library_link(app, user, body),
        (&Method::GET, "/cloud/permissions") => drive_api::permissions(app, user, query),
        (&Method::POST, "/cloud/permissions/restrict") => drive_api::set_restricted(app, user, body),
        (&Method::POST, "/cloud/permissions/set") => drive_api::set_permission(app, user, body),
        (&Method::POST, "/cloud/permissions/remove") => drive_api::remove_permission(app, user, body),
        (&Method::POST, "/cloud/checkout") => drive_api::check_out(app, user, body),
        (&Method::POST, "/cloud/checkin") => drive_api::check_in(app, user, body),
        (&Method::POST, "/cloud/column") => drive_api::add_column(app, user, body),
        (&Method::POST, "/cloud/column/delete") => drive_api::delete_column(app, user, body),
        (&Method::POST, "/cloud/field") => drive_api::set_field(app, user, body),
        (&Method::POST, "/cloud/favorite") => drive_api::set_favorite(app, user, body),
        (&Method::POST, "/cloud/profile-folder") => drive_api::set_profile_folder(app, user, body),
        (&Method::POST, "/cloud/dates") => crate::blocking(|| drive_api::date_items(app, user, body)),
        (&Method::GET, p) if p.starts_with("/cloud/digest/") => crate::blocking(|| drive_api::digest(app, user, &p["/cloud/digest/".len()..])),
        (&Method::GET, "/cloud/favorites") => drive_api::favorites(app, user),
        (&Method::POST, "/cloud/library/settings") => drive_api::library_settings(app, user, body),
        (&Method::POST, "/cloud/review") => drive_api::review(app, user, body),
        (&Method::GET, "/cloud/views") => drive_api::views(app, user, query),
        (&Method::POST, "/cloud/view") => drive_api::save_view(app, user, body),
        (&Method::POST, "/cloud/view/delete") => drive_api::delete_view(app, user, body),
        (&Method::GET, "/dms/archives") => dms_api::archives(app, user),
        (&Method::GET, "/dms/docs") => dms_api::docs(app, user, query),
        (&Method::GET, "/dms/doc") => dms_api::doc(app, user, query),
        (&Method::POST, "/dms/doc") => dms_api::save_doc(app, user, body),
        (&Method::POST, "/dms/doc/delete") => dms_api::delete_doc(app, user, body),
        (&Method::POST, "/dms/doc/restore") => dms_api::restore_doc(app, user, body),
        (&Method::POST, "/dms/doc/purge") => dms_api::purge_doc(app, user, body),
        (&Method::POST, "/dms/doc/reassign") => crate::blocking(|| dms_api::reassign(app, user, body)),
        (&Method::POST, "/dms/trash/empty") => crate::blocking(|| dms_api::empty_trash(app, user, body)),
        (&Method::POST, "/dms/bulk") => crate::blocking(|| dms_api::bulk(app, user, body)),
        (&Method::POST, "/dms/duplicates/delete") => dms_api::delete_duplicates(app, user, body),
        (&Method::GET, "/dms/labels") => dms_api::labels(app, user, query),
        (&Method::POST, "/dms/label") => dms_api::save_label(app, user, body),
        (&Method::POST, "/dms/defaults") => dms_api::defaults(app, user, body),
        (&Method::POST, "/dms/label/delete") => dms_api::delete_label(app, user, body),
        (&Method::GET, "/dms/shares") => dms_api::shares(app, user, query),
        (&Method::POST, "/dms/share") => dms_api::share(app, user, body),
        (&Method::POST, "/dms/share/delete") => dms_api::unshare(app, user, body),
        (&Method::GET, "/dms/learning") => dms_api::learning(app, user, query),
        (&Method::POST, "/dms/learn") => crate::blocking(|| dms_api::learn(app, user, body)),
        (&Method::GET, "/dms/next-asn") => dms_api::next_asn(app, user, query),
        (&Method::POST, "/dms/from-drive") => crate::blocking(|| dms_api::from_drive(app, user, body)),
        (&Method::POST, "/dms/from-mail") => crate::blocking(|| dms_api::from_mail(app, user, body)),
        (&Method::GET, "/sites") => site_api::list(app, user),
        (&Method::GET, "/site/page") => site_api::get_page(app, user, query),
        (&Method::GET, "/site/documents") => site_api::documents(app, user, query),
        (&Method::GET, "/site/document") => site_api::document(app, user, query),
        (&Method::POST, "/site/page") => site_api::save_page(app, user, body),
        (&Method::POST, "/site/page/delete") => site_api::delete_page(app, user, body),
        (&Method::GET, "/site") => site_api::get(app, user, query),
        (&Method::POST, "/site") => site_api::save(app, user, body),
        (&Method::POST, "/site/delete") => site_api::delete(app, user, body),
        (&Method::POST, "/site/from-template") => site_api::from_template(app, user, body),
        (&Method::GET, "/site/templates") => site_api::saved_templates(app, user),
        (&Method::POST, "/site/save-template") => site_api::save_template(app, user, body),
        (&Method::POST, "/site/template/delete") => site_api::delete_template(app, user, body),
        (&Method::POST, "/site/member") => site_api::set_member(app, user, body),
        (&Method::POST, "/site/member/delete") => site_api::remove_member(app, user, body),
        (&Method::POST, "/site/library") => site_api::add_library(app, user, body),
        (&Method::POST, "/site/library/remove") => site_api::remove_library(app, user, body),
        (&Method::POST, "/site/list") => site_api::save_list(app, user, body),
        (&Method::POST, "/site/list/delete") => site_api::delete_list(app, user, body),
        (&Method::GET, "/site/list") => site_api::get_list(app, user, query),
        (&Method::POST, "/site/list/item") => site_api::save_item(app, user, body),
        (&Method::POST, "/site/list/item/delete") => site_api::delete_item(app, user, body),
        (&Method::GET, "/site/list/item") => site_api::get_item(app, user, query),
        (&Method::GET, "/site/events") => site_api::events(app, user, query),
        (&Method::POST, "/site/list/view") => site_api::save_view(app, user, body),
        (&Method::POST, "/site/list/view/delete") => site_api::delete_view(app, user, body),
        (&Method::POST, "/site/event") => site_api::save_event(app, user, body).await,
        (&Method::POST, "/site/event/delete") => site_api::delete_event(app, user, body).await,
        (&Method::POST, "/site/event/occurrence") => site_api::save_occurrence(app, user, body).await,
        (&Method::GET, "/site/event") => site_api::get_event(app, user, query),
        (&Method::POST, "/site/feed") => site_api::feed(app, user, body),
        (&Method::POST, "/site/list/item/comment") => site_api::add_comment(app, user, body),
        (&Method::POST, "/site/list/file/delete") => site_api::delete_file(app, user, body),
        (&Method::POST, "/site/list/item/comment/delete") => site_api::delete_comment(app, user, body),
        (&Method::GET, "/plans") => plan_api::list(app, user),
        (&Method::GET, "/plan") => plan_api::get(app, user, query),
        (&Method::POST, "/plan") => plan_api::create(app, user, body),
        (&Method::GET, "/plan/templates") => plan_api::templates(app, user),
        (&Method::POST, "/plan/template") => plan_api::save_template(app, user, body),
        (&Method::POST, "/plan/template/delete") => plan_api::delete_template(app, user, body),
        (&Method::POST, "/plan/update") => plan_api::update(app, user, body),
        (&Method::POST, "/plan/delete") => plan_api::delete(app, user, body),
        (&Method::POST, "/plan/bucket") => plan_api::save_bucket(app, user, body),
        (&Method::POST, "/plan/bucket/move") => plan_api::move_bucket(app, user, body),
        (&Method::POST, "/plan/bucket/delete") => plan_api::delete_bucket(app, user, body),
        (&Method::POST, "/plan/card") => plan_api::save_card(app, user, body),
        (&Method::POST, "/plan/card/move") => plan_api::move_card(app, user, body),
        (&Method::POST, "/plan/card/delete") => plan_api::delete_card(app, user, body),
        (&Method::GET, "/plan/card/detail") => plan_api::card_detail(app, user, query),
        (&Method::POST, "/plan/card/comment") => plan_api::add_comment(app, user, body),
        (&Method::POST, "/plan/card/comment/delete") => plan_api::delete_comment(app, user, body),
        (&Method::POST, "/plan/card/attach") => plan_api::attach(app, user, body),
        (&Method::POST, "/plan/card/attach/delete") => plan_api::detach(app, user, body),
        (&Method::GET, "/activity") => activity_list(app, user),
        (&Method::POST, "/activity/read") => activity_read(app, user, body),
        (&Method::GET, "/calendar/subscriptions") => calendar_api::subscriptions(app, user),
        (&Method::POST, "/calendar/subscription") => calendar_api::subscribe(app, user, body).await,
        (&Method::POST, "/calendar/subscription/delete") => calendar_api::unsubscribe(app, user, body),
        (&Method::GET, "/calendar/subscription/events") => calendar_api::subscription_events(app, user, query),
        (&Method::GET, "/calendar/rooms") => calendar_api::rooms(app, user, query),
        (&Method::GET, "/calendar/room-requests") => calendar_api::room_requests(app, user),
        (&Method::POST, "/calendar/room-request") => calendar_api::decide_room_request(app, user, body).await,
        (&Method::GET, "/security/app-passwords") => settings_api::app_passwords(app, user),
        (&Method::POST, "/security/app-password") => settings_api::create_app_password(app, user, body),
        (&Method::POST, "/security/app-password/delete") => settings_api::delete_app_password(app, user, body),
        (&Method::POST, "/security/app-passwords-only") => settings_api::set_app_passwords_only(app, user, body),
        (&Method::GET, "/security/2fa") => settings_api::two_step_status(app, user),
        (&Method::POST, "/security/2fa/begin") => settings_api::two_step_begin(app, user, body),
        (&Method::POST, "/security/2fa/enable") => settings_api::two_step_enable(app, user, body),
        (&Method::POST, "/security/2fa/disable") => settings_api::two_step_disable(app, user, body),
        (&Method::GET, "/me") => me(app, user),
        (&Method::GET, "/directory") => Ok(json!(crate::directory::listing(app, user.id))),
        (&Method::GET, "/directory/groups") => Ok(json!(app.store.groups().map_err(internal)?.iter().filter(|g| g.kind == "list").map(|g| json!({ "name": g.name, "email": g.address })).collect::<Vec<_>>())),
        (&Method::GET, "/profile") => Ok(json!(app.store.profile(user.id).map_err(internal)?)),
        (&Method::POST, "/profile") => settings_api::save_profile(app, user, body),
        (&Method::GET, "/storage") => Ok(json!(app.store.storage_usage(user.id, user.quota).map_err(internal)?)),
        (&Method::GET, "/messages") => mail_api::messages(app, user, query),
        (&Method::GET, "/quick-steps") => settings_api::quick_steps(app, user),
        (&Method::POST, "/quick-step") => settings_api::save_quick_step(app, user, body),
        (&Method::POST, "/quick-step/delete") => settings_api::delete_quick_step(app, user, body),
        (&Method::POST, "/focused/move") => settings_api::focused_move(app, user, body),
        (&Method::GET, "/focused/senders") => settings_api::focused_senders(app, user),
        (&Method::POST, "/focused/sender") => settings_api::focused_sender(app, user, body),
        (&Method::GET, "/calendar") => calendar_api::list(app, user, query),
        (&Method::GET, "/contacts") => contacts_api::list(app, user),
        (&Method::POST, "/send") => mail_api::send(app, user, body).await,
        (&Method::POST, "/merge") => mail_api::merge(app, user, body),
        (&Method::GET, "/scheduled") => mail_api::scheduled(app, user),
        (&Method::POST, "/snooze") => mail_api::snooze(app, user, body),
        (&Method::POST, "/unsnooze") => mail_api::unsnooze(app, user, body),
        (&Method::GET, "/snoozed") => mail_api::snoozed(app, user),
        (&Method::GET, "/templates") => mail_api::templates(app, user),
        (&Method::POST, "/template") => mail_api::save_template(app, user, body),
        (&Method::POST, "/template/delete") => mail_api::delete_template(app, user, body),
        (&Method::POST, "/signature") => settings_api::save_signature(app, user, body),
        (&Method::GET, "/push/key") => Ok(json!({ "key": crate::webpush::public_key(app) })),
        (&Method::POST, "/push/unsubscribe") => settings_api::push_unsubscribe(app, user, body),
        (&Method::GET, "/mailbox-signatures") => settings_api::mailbox_signatures(app, user),
        (&Method::POST, "/mailbox-signature") => settings_api::save_mailbox_signature(app, user, body),
        (&Method::POST, "/scheduled/cancel") => mail_api::cancel_scheduled(app, user, body),
        (&Method::POST, "/draft") => mail_api::draft(app, user, body),
        (&Method::POST, "/flag") => mail_api::flag(app, user, body),
        (&Method::GET, "/categories") => mail_api::categories(app, user),
        (&Method::POST, "/category") => mail_api::save_category(app, user, body),
        (&Method::POST, "/category/delete") => mail_api::delete_category(app, user, body),
        (&Method::POST, "/categorize") => mail_api::categorize(app, user, body),
        (&Method::GET, "/rules") => mail_api::rules(app, user),
        (&Method::POST, "/rule") => mail_api::save_rule(app, user, body),
        (&Method::POST, "/rule/delete") => mail_api::delete_rule(app, user, body),
        (&Method::POST, "/sweep") => mail_api::sweep(app, user, body),
        (&Method::POST, "/move") => mail_api::move_message(app, user, body),
        (&Method::POST, "/junk") => junk_api::mark(app, user, body),
        (&Method::GET, "/junk/senders") => junk_api::senders(app, user),
        (&Method::POST, "/junk/sender") => junk_api::set_sender(app, user, body),
        (&Method::POST, "/delete") => mail_api::delete(app, user, body),
        (&Method::POST, "/empty") => mail_api::empty(app, user, body),
        (&Method::POST, "/event") => calendar_api::save(app, user, body).await,
        (&Method::POST, "/event/delete") => calendar_api::delete(app, user, body).await,
        (&Method::GET, "/event") => calendar_api::get(app, user, query),
        (&Method::GET, "/calendar/freebusy") => calendar_api::freebusy(app, user, query).await,
        (&Method::GET, "/calendar/shares") => calendar_api::shares(app, user),
        (&Method::POST, "/calendar/import") => crate::blocking(|| calendar_api::import(app, user, body)),
        (&Method::POST, "/calendar/share") => calendar_api::share(app, user, body),
        (&Method::POST, "/event/occurrence") => calendar_api::occurrence(app, user, body).await,
        (&Method::POST, "/event/respond") => calendar_api::respond(app, user, body).await,
        (&Method::GET, "/quarantine") => mail_api::quarantine(app, user),
        (&Method::POST, "/quarantine/release") => mail_api::quarantine_act(app, user, body, true).await,
        (&Method::POST, "/quarantine/delete") => mail_api::quarantine_act(app, user, body, false).await,
        (&Method::GET, _) if api.starts_with("/quarantine/") => mail_api::quarantined(app, user, api.trim_start_matches("/quarantine/")),
        (&Method::POST, "/message/receipt") => mail_api::answer_receipt(app, user, body).await,
        (&Method::POST, "/message/recall") => mail_api::recall(app, user, body).await,
        (&Method::POST, "/message/meeting") => mail_api::answer_meeting(app, user, body).await,
        (&Method::POST, "/message/meeting/remove") => mail_api::remove_cancelled_meeting(app, user, body),
        (&Method::POST, "/message/meeting/propose") => mail_api::propose_meeting_time(app, user, body).await,
        (&Method::POST, "/message/meeting/accept-proposal") => mail_api::accept_meeting_proposal(app, user, body).await,
        (&Method::POST, "/message/meeting/decline-proposal") => mail_api::decline_meeting_proposal(app, user, body).await,
        (&Method::POST, "/contact") => contacts_api::save(app, user, body),
        (&Method::POST, "/contact/delete") => contacts_api::delete(app, user, body),
        (&Method::POST, "/contacts/import") => crate::blocking(|| contacts_api::import(app, user, body)),
        (&Method::GET, "/contact-groups") => contacts_api::groups(app, user),
        (&Method::POST, "/contact-group") => contacts_api::save_group(app, user, body),
        (&Method::POST, "/contact-group/delete") => contacts_api::delete_group(app, user, body),
        (&Method::GET, "/tasks") => pim_api::tasks(app, user),
        (&Method::POST, "/task") => pim_api::save_task(app, user, body),
        (&Method::POST, "/task/delete") => pim_api::delete_task(app, user, body),
        (&Method::GET, "/notes") => pim_api::notes(app, user),
        (&Method::POST, "/note") => pim_api::save_note(app, user, body),
        (&Method::POST, "/note/to-document") => pim_api::note_to_document(app, user, body),
        (&Method::POST, "/note/delete") => pim_api::delete_note(app, user, body),
        (&Method::POST, "/note/to-notebook") => notebook_api::note_to_notebook(app, user, body),
        (&Method::GET, "/notebooks") => notebook_api::list(app, user),
        (&Method::GET, "/notebook") => notebook_api::get(app, user, query),
        (&Method::POST, "/notebook") => notebook_api::save(app, user, body),
        (&Method::POST, "/notebook/delete") => notebook_api::delete(app, user, body),
        (&Method::POST, "/notebook/member") => notebook_api::set_member(app, user, body),
        (&Method::POST, "/notebook/member/delete") => notebook_api::remove_member(app, user, body),
        (&Method::POST, "/notebook/page") => notebook_api::save_page(app, user, body),
        (&Method::POST, "/notebook/page/delete") => notebook_api::delete_page(app, user, body),
        (&Method::POST, "/meet") => meet_api::create(app, user, body),
        (&Method::POST, "/meet/webinar") => meet_api::create_webinar(app, user, body),
        (&Method::GET, "/meet/webinars") => meet_api::webinars(app, user),
        (&Method::GET, "/forms") => forms_api::list(app, user),
        (&Method::GET, "/bookings") => bookings_api::list(app, user),
        (&Method::POST, "/bookings") => bookings_api::save(app, user, body),
        (&Method::POST, "/bookings/delete") => bookings_api::delete(app, user, body),
        (&Method::POST, "/bookings/cancel") => bookings_api::cancel(app, user, body).await,
        (&Method::POST, "/bookings/team") => bookings_api::answer(app, user, body),
        (&Method::POST, "/forms") => forms_api::save(app, user, body),
        (&Method::POST, "/forms/delete") => forms_api::delete(app, user, body),
        (&Method::POST, "/forms/responses/delete") => forms_api::delete_responses(app, user, body),
        (&Method::GET, "/call/ice") => calls_api::ice(app, user),
        (&Method::GET, "/call/history") => calls_api::history(app, user, query),
        (&Method::POST, "/call/history/delete") => calls_api::forget(app, user, body),
        (&Method::GET, "/call/speeddial") => calls_api::speed_dial(app, user),
        (&Method::POST, "/call/speeddial") => calls_api::set_speed_dial(app, user, body),
        (&Method::GET, "/call/wait") => calls_api::wait(app, user, query).await,
        (&Method::GET, "/call") => calls_api::active(app, user, query),
        (&Method::POST, "/call/start") => calls_api::start(app, user, body).await,
        (&Method::POST, "/call/join") => calls_api::join(app, user, body),
        (&Method::POST, "/call/invite") => calls_api::invite(app, user, body).await,
        (&Method::POST, "/call/decline") => calls_api::decline(app, user, body),
        (&Method::POST, "/call/leave") => calls_api::leave(app, user, body),
        (&Method::POST, "/call/remove") => calls_api::remove(app, user, body),
        (&Method::GET, "/call/attendance") => calls_api::attendance(app, user, query),
        (&Method::POST, "/call/signal") => calls_api::signal(app, user, body),
        (&Method::GET, "/presence") => presence_api::get(app, user, query),
        (&Method::POST, "/presence") => presence_api::post(app, user, body),
        (&Method::GET, "/chats") => chat_api::list(app, user),
        (&Method::GET, "/chat/unread") => chat_api::unread(app, user),
        (&Method::GET, "/chat/wait") => chat_api::wait(app, user, query).await,
        (&Method::GET, "/chat") => chat_api::get(app, user, query),
        (&Method::POST, "/chat") => chat_api::open(app, user, body).await,
        (&Method::GET, "/federation/lookup") => chat_api::fed_lookup(app, user, query).await,
        (&Method::GET, "/federation/contacts") => chat_api::fed_contacts(app, user),
        (&Method::POST, "/federation/contact") => chat_api::fed_contact(app, user, body),
        (&Method::POST, "/chat/message") => chat_api::post(app, user, body),
        (&Method::POST, "/chat/message/edit") => chat_api::edit(app, user, body, false),
        (&Method::POST, "/chat/message/delete") => chat_api::edit(app, user, body, true),
        (&Method::POST, "/chat/message/restore") => chat_api::restore(app, user, body),
        (&Method::POST, "/chat/save") => chat_api::save(app, user, body),
        (&Method::GET, "/chat/saved") => chat_api::saved(app, user),
        (&Method::POST, "/chat/pin") => chat_api::pin(app, user, body),
        (&Method::POST, "/chat/forward") => chat_api::forward(app, user, body),
        (&Method::POST, "/chat/read") => chat_api::read(app, user, body),
        (&Method::POST, "/chat/typing") => chat_api::typing(app, user, body),
        (&Method::GET, "/teams") => teams_api::list(app, user),
        (&Method::POST, "/team") => teams_api::create(app, user, body),
        (&Method::POST, "/team/enable") => teams_api::enable(app, user, body),
        (&Method::POST, "/team/leave") => teams_api::leave(app, user, body),
        (&Method::GET, "/team/files") => teams_api::files(app, user, query),
        (&Method::GET, "/site/channels") => chat_api::site_channels(app, user, query),
        (&Method::POST, "/site/channel") => chat_api::create_channel(app, user, body),
        (&Method::POST, "/site/channel/delete") => chat_api::delete_channel(app, user, body),
        (&Method::POST, "/chat/react") => chat_api::react(app, user, body),
        (&Method::POST, "/chat/poll") => chat_api::poll(app, user, body),
        (&Method::POST, "/chat/vote") => chat_api::vote(app, user, body, false),
        (&Method::POST, "/chat/poll/close") => chat_api::vote(app, user, body, true),
        (&Method::POST, "/chat/member") => chat_api::add_member(app, user, body),
        (&Method::POST, "/chat/member/remove") => chat_api::remove_member(app, user, body),
        (&Method::POST, "/chat/picture") => chat_api::picture(app, user, body),
        (&Method::POST, "/chat/schedule") => chat_api::schedule(app, user, body),
        (&Method::GET, "/chat/scheduled") => chat_api::scheduled(app, user, query),
        (&Method::POST, "/chat/scheduled") => chat_api::reschedule(app, user, body),
        (&Method::POST, "/chat/block") => chat_api::block(app, user, body),
        (&Method::GET, "/chat/notes") => chat_api::notes(app, user, query),
        (&Method::POST, "/chat/notes") => chat_api::set_notes(app, user, body),
        (&Method::GET, "/chat/preview") => chat_api::preview(app, query).await,
        (&Method::POST, "/chat/leave") => chat_api::leave(app, user, body),
        (&Method::POST, "/chat/rename") => chat_api::rename(app, user, body),
        (&Method::POST, "/chat/settings") => chat_api::settings(app, user, body),
        (&Method::POST, "/chat/clear") => chat_api::clear(app, user, body),
        (&Method::GET, "/chat/files") => chat_api::files(app, user, query),
        (&Method::GET, "/chat/gif/search") => chat_api::gif_search(app, query).await,
        (&Method::POST, "/chat/gif") => chat_api::gif_send(app, user, body).await,
        (&Method::GET, "/page-templates") => notebook_api::page_templates(app, user, query),
        (&Method::POST, "/page-template") => notebook_api::save_page_template(app, user, body),
        (&Method::POST, "/page-template/delete") => notebook_api::delete_page_template(app, user, body),
        (&Method::POST, "/notebook/section") => notebook_api::rename_section(app, user, body),
        (&Method::POST, "/notebook/from-notes") => notebook_api::from_notes(app, user, body),
        (&Method::GET, "/settings") => settings_api::get(app, user),
        (&Method::GET, "/look") => settings_api::look(app, user),
        (&Method::POST, "/settings") => settings_api::save(app, user, body),
        (&Method::POST, "/folder") => pim_api::create_folder(app, user, body),
        (&Method::POST, "/folder/rename") => pim_api::rename_folder(app, user, body),
        (&Method::POST, "/folder/delete") => pim_api::delete_folder(app, user, body),
        (&Method::POST, "/folder/read") => pim_api::mark_folder_read(app, user, body),
        (&Method::POST, "/folder/read-all") => pim_api::mark_mailbox_read(app, user),
        (&Method::POST, "/bulk") => pim_api::bulk(app, user, body),
        (&Method::GET, _) if api.starts_with("/message/") => mail_api::message(app, user, api.trim_start_matches("/message/"), true),
        (&Method::GET, "/smime") => smime_api::get(app, user),
        (&Method::POST, "/smime/import") => smime_api::import(app, user, body),
        (&Method::POST, "/smime/delete") => smime_api::delete(app, user, body),
        (&Method::POST, "/smime/forget") => smime_api::forget(app, user, body),
        (&Method::POST, "/smime/settings") => smime_api::settings(app, user, body),
        (&Method::POST, "/smime/check") => smime_api::check(app, user, body),
        _ => Err(not_found()),
    }
}

#[derive(Deserialize)]
struct LoginBody {
    email: String,
    password: String,
    /// The code from an authenticator app (or a recovery code), for accounts
    /// with two-step sign-in.
    #[serde(default)]
    code: Option<String>,
}

/// The second step of a browser sign-in. `None` lets the sign-in continue;
/// otherwise the response to send: `401` with `"mfa": true` asks the page for
/// a code (none given, or a wrong one), `429` after too many wrong codes.
pub(crate) fn second_step(app: &Shared, user: &User, code: Option<&str>, surface: &str, ip: IpAddr) -> Option<Response> {
    let ask = |code: &str, msg: &str| Some((StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": msg, "code": code, "mfa": true }))).into_response());
    use crate::signin::PasswordStep;
    let step = match app.store.password_step(user.id) {
        Ok(step) => step,
        Err(e) => return Some(not_checked(&e)),
    };
    match step {
        // Not set up yet: the session that follows only reaches the setup.
        PasswordStep::Enough | PasswordStep::SetUp => None,
        PasswordStep::Passkey => Some(sign_in_error(StatusCode::FORBIDDEN, "passkeyNeeded", "This account needs two-step sign-in: sign in with your passkey. For a sign-in with the password, add an authenticator app in the web app.")),
        PasswordStep::Code => match code.map(str::trim).filter(|c| !c.is_empty()) {
            None => ask("codeNeeded", "Enter the code from your authenticator app."),
            Some(c) => match crate::audit::check_code(app, user, c, surface, ip) {
                Ok(crate::totp::CodeCheck::Ok) => None,
                Ok(crate::totp::CodeCheck::Wrong) => ask("codeWrong", "The code is not correct."),
                Ok(crate::totp::CodeCheck::Used) => ask("codeUsed", "This code was used already. Wait for the next code in your app."),
                Ok(crate::totp::CodeCheck::Locked(secs)) => {
                    let minutes = secs.div_ceil(60);
                    let mut r = (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({ "error": "Too many wrong codes. Try again later.", "code": "codeLocked", "minutes": minutes }))).into_response();
                    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                        r.headers_mut().insert(header::RETRY_AFTER, v);
                    }
                    Some(r)
                }
                Err(e) => Some(json_response(Err(internal(e)))),
            },
        },
    }
}

async fn login(app: &Shared, body: &Bytes, ip: IpAddr, headers: &HeaderMap) -> Response {
    let Ok(req) = parse::<LoginBody>(body) else { return json_response(Err(bad("invalid request"))) };
    let store = app.store.clone();
    let email = req.email.clone();
    let res = tokio::task::spawn_blocking(move || auth::login(&store, &req.email, &req.password, Some(ip))).await;
    let user = match res {
        Ok(Ok(u)) => u,
        Ok(Err(LoginError::Locked)) => {
            crate::audit::failed_sign_in(app, &email, "webmail", ip, true);
            return sign_in_error(StatusCode::TOO_MANY_REQUESTS, "locked", "Too many failed sign-ins. Try again later.");
        }
        Ok(Err(LoginError::Network)) => {
            crate::audit::failed_sign_in(app, &email, "webmail (network)", ip, false);
            return sign_in_error(StatusCode::FORBIDDEN, "network", "This account can't sign in from this network.");
        }
        Ok(Err(LoginError::Internal(e))) => return not_checked(&e),
        _ => {
            crate::audit::failed_sign_in(app, &email, "webmail", ip, false);
            return sign_in_error(StatusCode::UNAUTHORIZED, "badCredentials", "The e-mail address or password is incorrect.");
        }
    };
    if user.kind != "user" || !user.enabled {
        return sign_in_error(StatusCode::FORBIDDEN, "noWebmail", "This mailbox cannot be used for webmail sign-in.");
    }
    if let Some(r) = second_step(app, &user, req.code.as_deref(), "webmail", ip) {
        return r;
    }
    let token = match app.store.create_session_from(user.id, SESSION_LIFETIME, &session_origin("web", headers, ip)) {
        Ok(t) => t,
        Err(e) => return json_response(Err(internal(e))),
    };
    app.store.audit(&user.email, "webmail.login", &ip.to_string());
    info!(user = %user.email, %ip, "Webmail sign-in");
    let mut r = axum::Json(json!({ "email": user.email, "name": user.name })).into_response();
    set_session_cookie(r.headers_mut(), app, headers, &token);
    r
}

/// The account's sign-ins (web app and Admin Center sessions) and its
/// phones and tablets, which it can sign out or forget:
/// `GET /security/sessions`, `POST /security/session/end { id }`,
/// `POST /security/sessions/end-others`, `POST /security/device/remove { deviceId }`.
fn own_sessions(app: &Shared, user: &User, method: &Method, api: &str, headers: &HeaderMap, body: &Bytes) -> ApiResult {
    let current: Vec<String> = session_tokens(headers).map(|t| crate::store::session_id(&t)).collect();
    match (method, api) {
        (&Method::GET, "/security/sessions") => {
            let sessions: Vec<Value> = app
                .store
                .sessions_of(user.id)
                .map_err(internal)?
                .into_iter()
                .map(|s| {
                    let mut v = json!(s);
                    v["current"] = json!(current.contains(&s.id));
                    v
                })
                .collect();
            Ok(json!({ "sessions": sessions, "devices": app.store.devices(Some(user.id)).map_err(internal)? }))
        }
        (&Method::POST, "/security/session/end") => {
            let b: Value = parse(body)?;
            let id = b["id"].as_str().unwrap_or_default();
            if !app.store.end_session(user.id, id).map_err(internal)? {
                return Err(not_found());
            }
            app.store.audit(&user.email, "session.end", id);
            Ok(json!({ "ok": true }))
        }
        (&Method::POST, "/security/sessions/end-others") => {
            let keep = own_session(app, user, headers)?.unwrap_or_default();
            let n = app.store.end_other_sessions(user.id, &keep).map_err(internal)?;
            app.store.audit(&user.email, "session.end_others", &n.to_string());
            Ok(json!({ "ended": n }))
        }
        (&Method::POST, "/security/device/remove") => {
            let b: Value = parse(body)?;
            let id = b["deviceId"].as_str().unwrap_or_default();
            let d = app.store.device(user.id, id).map_err(internal)?.ok_or_else(not_found)?;
            // Forgotten, it would come back as a new one that may sync.
            if d.blocked {
                return Err((StatusCode::FORBIDDEN, "An administrator has blocked this device, so only an administrator can remove it.".into()));
            }
            app.store.remove_device(user.id, id).map_err(internal)?;
            app.store.audit(&user.email, "device.remove", id);
            Ok(json!({ "ok": true }))
        }
        _ => Err(not_found()),
    }
}

/// Where a sign-in comes from, kept with its session.
pub(crate) fn session_origin(kind: &str, headers: &HeaderMap, ip: std::net::IpAddr) -> crate::store::SessionOrigin {
    let agent = headers.get(axum::http::header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    crate::store::SessionOrigin { kind: kind.into(), agent: agent.into(), ip: ip.to_canonical().to_string() }
}

/// The session cookie. Path=/ so the same session also authorises the
/// collab endpoints (/collab) that the webmail UI calls, not just /mail.
/// Sets the session cookie. With apps under host names of their own it
/// counts for all of them ([`Config::cookie_domain`](crate::config::Config::cookie_domain)),
/// and a host-only cookie from before is removed.
pub(crate) fn set_session_cookie(h: &mut HeaderMap, app: &Shared, headers: &HeaderMap, token: &str) {
    let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
    let secure = if plain { "" } else { " Secure;" };
    // Asked for under an address that isn't one of the server's names (an IP, localhost): host-only.
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let domain = app.cfg.cookie_domain().filter(|_| app.cfg.is_own_host(host));
    if let Some(d) = &domain {
        h.append(header::SET_COOKIE, HeaderValue::from_str(&format!("{COOKIE}=; Path=/; HttpOnly;{secure} SameSite=Strict; Max-Age=0")).expect("cookie"));
        h.append(header::SET_COOKIE, HeaderValue::from_str(&format!("{COOKIE}={token}; Domain={d}; Path=/; HttpOnly;{secure} SameSite=Strict; Max-Age={SESSION_LIFETIME}")).expect("cookie"));
    } else {
        h.append(header::SET_COOKIE, HeaderValue::from_str(&format!("{COOKIE}={token}; Path=/; HttpOnly;{secure} SameSite=Strict; Max-Age={SESSION_LIFETIME}")).expect("cookie"));
    }
}

/// GET /activity — the account's newest notices and how many are unread.
fn activity_list(app: &Shared, user: &User) -> ApiResult {
    let items = app.store.activities(user.id, 50).map_err(internal)?;
    let unread = app.store.unread_activities(user.id).map_err(internal)?;
    Ok(serde_json::json!({ "items": items, "unread": unread }))
}

/// POST /activity/read { id? } — mark one notice, or all of them, as read.
fn activity_read(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(serde::Deserialize)]
    struct B {
        id: Option<i64>,
    }
    let b: B = if body.is_empty() { B { id: None } } else { parse(body)? };
    app.store.mark_activity_read(user.id, b.id).map_err(internal)?;
    Ok(serde_json::json!({ "ok": true }))
}

/// Identity plus the folder tree with unread counts.
/// Mailboxes the account may open besides its own, with unread counts.
/// Addresses that can sign: the account's own certificates, and those of
/// shared mailboxes it may send as.
fn smime_addresses(app: &Shared, user: &User) -> Vec<String> {
    let now = crate::store::now();
    let of = |id: i64| -> Vec<String> {
        app.store.smime_certs_own(id).unwrap_or_default().iter().filter(|c| c.not_after > now).flat_map(|c| c.email.split(',').map(str::to_string).collect::<Vec<_>>()).collect()
    };
    let mut out = of(user.id);
    for addr in app.store.send_as_addresses(user.id).unwrap_or_default() {
        if let Ok(Some((owner, _))) = app.store.resolve_address(&addr)
            && owner != user.id
            && app.store.user(owner).ok().flatten().is_some_and(|o| o.kind == "shared")
        {
            out.extend(of(owner).into_iter().filter(|a| a.eq_ignore_ascii_case(&addr)));
        }
    }
    out.sort();
    out.dedup();
    out
}

fn delegated_list(app: &Shared, user: &User) -> Vec<Value> {
    let mut out: Vec<Value> = app
        .store
        .full_access_owners(user.id)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| app.store.user(id).ok().flatten())
        .filter(|o| o.enabled && o.mailbox && o.kind != "room")
        .map(|o| {
            let unread = app.store.folder_by_role(o.id, "inbox").ok().flatten().and_then(|f| app.store.unread_count(f.id).ok()).map(|c| c.1).unwrap_or(0);
            json!({ "id": o.id, "email": o.email, "name": o.name, "kind": o.kind, "sendAs": app.store.can_send_as(user.id, o.id), "onBehalf": app.store.can_send_on_behalf(user.id, o.id), "unread": unread })
        })
        .collect();
    out.sort_by_key(|v| v["name"].as_str().unwrap_or("").to_lowercase());
    out
}

fn me(app: &Shared, user: &User) -> ApiResult {
    let folders = app.store.folders(user.id).map_err(internal)?;
    let mut list = Vec::new();
    for f in &folders {
        let (total, unread) = app.store.unread_count(f.id).unwrap_or((0, 0));
        list.push(json!({
            "id": f.id,
            "name": f.name,
            "role": f.role,
            "class": format!("{:?}", f.class).to_ascii_lowercase(),
            "parent": f.parent_id,
            "total": total,
            "unread": unread,
        }));
    }
    let settings = app.store.settings(user.id).unwrap_or_default();
    let signature = settings.signature.clone();
    let mut addresses = app.store.send_as_addresses(user.id).unwrap_or_default();
    for a in app.store.on_behalf_addresses(user.id).unwrap_or_default() {
        if !addresses.iter().any(|x| x.eq_ignore_ascii_case(&a)) {
            addresses.push(a);
        }
    }
    // Signatures of the other mailboxes this account sends from (set in the
    // Admin Center); the composer uses them when no own one is set for the
    // address.
    let mut mailbox_signatures = serde_json::Map::new();
    for a in &addresses {
        if let Ok(Some((owner, _))) = app.store.resolve_address(a)
            && owner != user.id
            && let Some(html) = app.store.signatures(owner).ok().and_then(|m| m.get("").cloned())
        {
            mailbox_signatures.insert(a.to_ascii_lowercase(), json!(html));
        }
    }
    Ok(json!({
        "mailboxSignatures": mailbox_signatures,
        "email": user.email,
        "name": user.name,
        "quota": user.quota,
        "used": app.store.used_bytes(user.id).unwrap_or(0),
        "signature": signature,
        "focusedInbox": settings.focused_inbox,
        "undoSend": settings.undo_send,
        "signatureNewOnly": settings.signature_new_only,
        "theme": settings.theme,
        "accent": settings.accent,
        "look": settings_api::look_json(app),
        "language": settings.language,
        // S/MIME addresses with a usable certificate, and the defaults.
        "smime": {
            "addresses": smime_addresses(app, user),
            "sign": settings.smime_sign,
            "encrypt": settings.smime_encrypt,
        },
        "signatures": app.store.signatures(user.id).unwrap_or_default(),
        "addresses": addresses,
        // Domains with a catch-all alias: any free address there can be
        // typed as the sender.
        "catchAll": app.store.catch_all_domains(user.id).unwrap_or_default(),
        // Domains this server hosts: only their addresses can have a picture here.
        "localDomains": app.store.domains().unwrap_or_default(),
        "collab": app.collab_enabled(),
        "cloud": crate::features::on(app, "files"),
        // The apps switched on in the Admin Center (see `features`).
        "features": crate::features::active_json(app),
        // Chat with people on other Ondura servers (see `federation`).
        "federation": crate::federation::enabled(app),
        "plans": crate::features::plans_on(app),
        "previews": drive_api::thumb_support(app),
        "mail": user.mailbox,
        "admin": app.cfg.http.admin_center && crate::admin::Access::of(&app.store, user).any(),
        "avatar": app.store.avatar_updated(user.id).ok().flatten(),
        "id": user.id,
        "folders": list,
        "mailboxes": delegated_list(app, user),
    }))
}

/// `/me` of a mailbox that `by` opened with full access: its folders and what
/// `by` can write from it, not what its owner may open and send as in turn.
fn me_opened(app: &Shared, owner: &User, by: &User) -> ApiResult {
    let mut v = me(app, owner)?;
    let addresses: Vec<String> = v["addresses"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    v["addresses"] = json!(addresses.into_iter().filter(|a| mail_api::writes_from(app, owner, by, a).unwrap_or(false)).collect::<Vec<_>>());
    v["mailboxes"] = json!([]);
    if owner.kind != "shared" {
        v["smime"]["sign"] = json!(false);
    }
    Ok(v)
}

/// Shared helper: confirm an item id belongs to this user and load it.
pub(crate) fn own_item(app: &Shared, user: &User, id: i64) -> Result<crate::store::Item, (StatusCode, String)> {
    app.store
        .item(id)
        .map_err(internal)?
        .filter(|i| i.user_id == user.id)
        .ok_or_else(not_found)
}

/// Mark unread/flagged state handled here so webmail and flag share the mapping.
pub(crate) fn flag_bits(read: Option<bool>, flagged: Option<bool>) -> (i64, i64) {
    let mut set = 0;
    let mut clear = 0;
    if let Some(r) = read {
        if r {
            set |= flags::READ;
        } else {
            clear |= flags::READ;
        }
    }
    if let Some(f) = flagged {
        if f {
            set |= flags::FLAGGED;
        } else {
            clear |= flags::FLAGGED;
        }
    }
    (set, clear)
}

/// Resolve a well-known destination folder, creating it if missing.
pub(crate) fn role_folder(app: &Shared, user: &User, role: &str) -> Result<crate::store::Folder, (StatusCode, String)> {
    app.store.ensure_folder(user.id, role).map_err(internal)
}

/// A stored picture with long caching (its address never changes).
fn image_response(app: &Shared, token: &str) -> Response {
    match app.store.image(token) {
        Ok(Some((ct, data))) => {
            let mut r = security_headers((StatusCode::OK, data).into_response());
            let h = r.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&ct) {
                h.insert(header::CONTENT_TYPE, v);
            }
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable"));
            r
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The sign-in page of this request's server, with `fragment` (e.g.
/// `#sso-error=failed`).
fn auth_page(app: &Shared, headers: &HeaderMap, fragment: &str) -> String {
    let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let port = &host[crate::config::strip_port(host).len()..];
    format!("{}{fragment}", crate::apphosts::auth_url(&app.cfg, if plain { "http" } else { "https" }, port))
}

/// The cookie that keeps where to go after a sign-in with a provider.
const RETURN_COOKIE: &str = "ondura_return";

fn return_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| c.trim().strip_prefix(&format!("{RETURN_COOKIE}=")).map(mail_api::decode))
}

/// Remember `?return=` of a provider sign-in's start (SameSite as the
/// provider's answer needs: Lax for a redirect, None for SAML's form post).
fn set_return_cookie(app: &Shared, r: &mut Response, query: &str, same_site: &str) {
    let Some(to) = mail_api::query_param(query, "return").map(mail_api::decode).and_then(|u| crate::apphosts::safe_return(&app.cfg, &u)) else { return };
    let enc: String = to.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let secure = if same_site == "None" { " Secure;" } else { "" };
    if let Ok(v) = HeaderValue::from_str(&format!("{RETURN_COOKIE}={enc}; Path=/mail/api; HttpOnly;{secure} SameSite={same_site}; Max-Age=600")) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// The provider sent the person back: sign them in when the provider vouches
/// for the address of an account here.
async fn oidc_callback(app: &Shared, query: &str, headers: &HeaderMap, ip: IpAddr) -> Response {
    let fail = |why: &str| {
        let mut r = axum::response::Redirect::to(&auth_page(app, headers, &format!("#sso-error={why}"))).into_response();
        r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static("ondura_oidc=; Path=/mail/api/oidc; HttpOnly; SameSite=Lax; Max-Age=0"));
        r
    };
    if mail_api::query_param(query, "error").is_some() {
        return fail("denied");
    }
    let (Some(code), Some(state)) = (mail_api::query_param(query, "code"), mail_api::query_param(query, "state")) else { return fail("failed") };
    let code = mail_api::decode(code);
    let cookie_state = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| c.trim().strip_prefix("ondura_oidc=").map(str::to_string));
    let email = match crate::oidc::finish(app, state, cookie_state.as_deref(), &code).await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(%ip, "single sign-on failed: {e:#}");
            return fail("failed");
        }
    };
    sso_sign_in(app, &email, headers, ip, "ondura_oidc=; Path=/mail/api/oidc; HttpOnly; SameSite=Lax; Max-Age=0")
}

/// Sign in the account of an address a single sign-on provider vouched for;
/// `clear` removes the cookie of the attempt.
fn sso_sign_in(app: &Shared, email: &str, headers: &HeaderMap, ip: IpAddr, clear: &'static str) -> Response {
    let fail = |why: &str| {
        let mut r = axum::response::Redirect::to(&auth_page(app, headers, &format!("#sso-error={why}"))).into_response();
        r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static(clear));
        r
    };
    // The address itself, never where mail to it would go: with a catch-all
    // alias every address of the domain would otherwise open its owner's
    // account.
    let later = |e: anyhow::Error| {
        tracing::warn!("sign-in not checked: {e:#}");
        fail("failed")
    };
    let user = match app.store.user_of_address(email) {
        Ok(Some(u)) if u.kind == "user" && u.enabled => u,
        Ok(_) => {
            crate::audit::failed_sign_in(app, email, "sso", ip, false);
            return fail("unknown");
        }
        Err(e) => return later(e),
    };
    match crate::signin::allowed_from(&app.store, user.id, Some(ip)) {
        Ok(true) => {}
        Ok(false) => {
            crate::audit::failed_sign_in(app, email, "sso (network)", ip, false);
            return fail("network");
        }
        Err(e) => return later(e),
    }
    let token = match app.store.create_session_from(user.id, SESSION_LIFETIME, &session_origin("web", headers, ip)) {
        Ok(t) => t,
        Err(_) => return fail("failed"),
    };
    app.store.audit(&user.email, "webmail.login.sso", &ip.to_string());
    info!(user = %user.email, %ip, "Webmail sign-in (single sign-on)");
    // A page that moves on by itself: a cookie set on a redirect that started
    // at another site would not count as first-party for SameSite=Strict.
    // Back where the person was going before the sign-in page (only an address of this server).
    let to = return_cookie(headers).and_then(|u| crate::apphosts::safe_return(&app.cfg, &u)).unwrap_or_else(|| "/".into());
    let attr = to.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    let mut r = axum::response::Html(format!("<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"refresh\" content=\"0;url={attr}\"><a href=\"{attr}\">Ondura</a>")).into_response();
    let h = r.headers_mut();
    set_session_cookie(h, app, headers, &token);
    h.append(header::SET_COOKIE, HeaderValue::from_static(clear));
    h.append(header::SET_COOKIE, HeaderValue::from_static("ondura_return=; Path=/mail/api; HttpOnly; SameSite=Lax; Max-Age=0"));
    security_headers(r)
}

/// The SAML provider posted its answer: sign the person in when it vouches
/// for the address of an account here.
fn saml_acs(app: &Shared, body: &Bytes, headers: &HeaderMap, ip: IpAddr) -> Response {
    const CLEAR: &str = "ondura_saml=; Path=/mail/api/saml; HttpOnly; Secure; SameSite=None; Max-Age=0";
    let form = String::from_utf8_lossy(body);
    let field = |k: &str| form.split('&').filter_map(|p| p.split_once('=')).find(|(n, _)| *n == k).map(|(_, v)| mail_api::decode(&v.replace('+', " ")));
    let cookie_state = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| c.trim().strip_prefix("ondura_saml=").map(str::to_string));
    let (Some(resp), Some(relay)) = (field("SAMLResponse"), field("RelayState")) else {
        return security_headers(axum::response::Redirect::to(&auth_page(app, headers, "#sso-error=failed")).into_response());
    };
    match crate::saml::finish(app, &resp, &relay, cookie_state.as_deref()) {
        Ok(email) => sso_sign_in(app, &email, headers, ip, CLEAR),
        Err(e) => {
            tracing::warn!(%ip, "SAML sign-in failed: {e:#}");
            let mut r = axum::response::Redirect::to(&auth_page(app, headers, "#sso-error=failed")).into_response();
            r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_static(CLEAR));
            security_headers(r)
        }
    }
}
