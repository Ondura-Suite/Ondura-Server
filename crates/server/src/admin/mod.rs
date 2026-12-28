//! Admin Center: web administration at `/admin` (login with an admin
//! mailbox) and its JSON API under `/admin/api`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Instant;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::app::Shared;
use crate::auth::{self, LoginError};
use crate::dns;
use crate::smtp::dkim;
use crate::store::{User, normalize_domain};

pub(crate) mod roles;
pub use roles::{Access, Level, Role};

const INDEX: &str = include_str!("index.html");
pub(crate) const LOGO: &str = include_str!("logo.svg");
/// The Ondura logo for the dark theme (same set as the desktop client).
pub(crate) const LOGO_DARK: &str = include_str!("logo-dark.svg");
const COOKIE: &str = "ondura_admin";
const SESSION_LIFETIME: i64 = 8 * 3600;

pub fn started() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

type ApiResult = Result<Value, (StatusCode, String)>;

fn bad(msg: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.into())
}

fn not_found() -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, "Not found".into())
}

/// Something went wrong. An administrator is told what, but not what the
/// database says: its errors name statements, and are in the log.
fn internal(e: anyhow::Error) -> (StatusCode, String) {
    if crate::db::failed(&e) { crate::webmail::internal(e) } else { (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")) }
}

/// What was asked for can't be done as it is.
fn refused(e: anyhow::Error) -> (StatusCode, String) {
    if crate::db::failed(&e) { crate::webmail::internal(e) } else { bad(e.to_string()) }
}

fn json_response(r: ApiResult) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err((code, msg)) => (code, axum::Json(json!({ "error": msg }))).into_response(),
    }
}

fn security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    // The page itself brings rules of its own.
    h.entry("Content-Security-Policy").or_insert(
        HeaderValue::from_static("default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

/// Who is signed in to the Admin Center, and what they may do there.
fn session_user(app: &Shared, headers: &HeaderMap) -> anyhow::Result<Option<(User, Access)>> {
    let Some(token) = session_token(headers) else { return Ok(None) };
    let Some(user) = app.store.admin_session_user(&token)?.filter(|u| u.enabled) else { return Ok(None) };
    let access = Access::read(&app.store, &user)?;
    // An administrator without two-step sign-in sets it up in the web app first.
    if !access.any() || app.store.must_set_up_two_step(user.id)? {
        return Ok(None);
    }
    crate::http::signed_in(user.id);
    Ok(Some((user, access)))
}

/// An Admin Center session ends after eight hours without use; using it
/// (at most once an hour) moves the end on.
pub async fn handle(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Response {
    let renew = path.starts_with("/admin/api") && matches!(session_user(&app, headers), Ok(Some(_)));
    let mut r = handle_inner(app.clone(), method, path, query, headers, body, ip).await;
    if renew
        && let Some(t) = session_token(headers)
        && app.store.renew_session(&t, SESSION_LIFETIME).unwrap_or(false)
    {
        r.headers_mut().append(header::SET_COOKIE, admin_cookie(&app, headers, &t));
    }
    r
}

fn admin_cookie(app: &Shared, headers: &HeaderMap, token: &str) -> HeaderValue {
    let plain = headers.get("X-Forwarded-Proto").is_some_and(|v| v.as_bytes() == b"http") || (!app.cfg.http.behind_proxy && app.https_tls.is_none());
    let secure = if plain { "" } else { " Secure;" };
    HeaderValue::from_str(&format!("{COOKIE}={token}; Path=/admin; HttpOnly;{secure} SameSite=Strict; Max-Age={SESSION_LIFETIME}")).expect("cookie")
}

async fn handle_inner(app: Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: IpAddr) -> Response {
    let _ = started();
    let rest = path.trim_start_matches("/admin");
    if !rest.starts_with("/api") {
        if rest.is_empty() {
            return security_headers(axum::response::Redirect::temporary("/admin/").into_response());
        }
        // The Admin Center as an installable app: manifest, icons and the
        // service worker (of the web app, here for /admin/ only).
        if let Some(file) = rest.strip_prefix("/pwa/")
            && let Some(r) = crate::pwa::response(&app, file, query, headers, Some("admin"))
        {
            let cache = r.headers().get(header::CACHE_CONTROL).cloned();
            let mut r = security_headers(r);
            if let Some(c) = cache {
                r.headers_mut().insert(header::CACHE_CONTROL, c);
            }
            return r;
        }
        if rest == "/sw.js" {
            let mut r = (StatusCode::OK, crate::webmail::SERVICE_WORKER).into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8"));
            return security_headers(r);
        }
        if rest == "/logo.svg" {
            return crate::branding::logo_response(&app, LOGO);
        }
        if rest == "/logo-dark.svg" {
            return crate::branding::logo_response(&app, LOGO_DARK);
        }
        if let Some(code) = rest.strip_prefix("/i18n/").and_then(|f| f.strip_suffix(".json")) {
            return security_headers(crate::i18n::pack_response(crate::i18n::Ui::Admin, code));
        }
        static PAGE: std::sync::LazyLock<crate::i18n::Page> = std::sync::LazyLock::new(|| crate::i18n::Page::new(INDEX));
        return security_headers(PAGE.answer(crate::branding::page(&app, &PAGE.head), "style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'"));
    }
    let api = rest.trim_start_matches("/api");
    // Mutating requests must come from the Admin Center itself.
    if method != Method::GET && headers.get("X-Ondura-Admin").is_none() {
        return json_response(Err((StatusCode::FORBIDDEN, "missing request header".into())));
    }
    if api == "/login" && method == Method::POST {
        return security_headers(login(&app, &body, ip, headers).await);
    }
    if api == "/passkey/begin" && method == Method::POST {
        return security_headers(json_response(crate::webmail::passkey_api::sign_in_begin(&app, headers)));
    }
    if api == "/passkey/finish" && method == Method::POST {
        return security_headers(passkey_login(&app, &body, ip, headers));
    }
    let (admin, access) = match session_user(&app, headers) {
        Ok(Some(found)) => found,
        Ok(None) => return json_response(Err((StatusCode::UNAUTHORIZED, "Not signed in".into()))),
        Err(e) => return json_response(Err(internal(e))),
    };
    let need = if method == Method::GET { Level::View } else { Level::Edit };
    let denied = || json_response(Err(forbidden()));
    // A mailbox avatar: binary download, raw upload or removal.
    if let Some(rest) = api.strip_prefix("/mailboxes/")
        && let Some(id) = rest.strip_suffix("/avatar")
    {
        return match find_user(&app, id) {
            Ok(u) if !(u.id == admin.id && method == Method::GET) && !may_mailbox(&app.store, &access, need, &u) => denied(),
            Ok(u) => match method {
                Method::GET => security_headers(crate::api::serve_avatar(&app, &u.id.to_string())),
                Method::PUT | Method::POST => security_headers(crate::api::set_avatar(&app, u.id, headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()), &body)),
                Method::DELETE => security_headers(crate::api::delete_avatar(&app, u.id)),
                _ => json_response(Err(not_found())),
            },
            Err(e) => json_response(Err(e)),
        };
    }
    // The organization's logo: raw upload or removal (Settings → Branding).
    if api == "/branding/logo" {
        if !access.global("settings", Level::Edit) {
            return denied();
        }
        return security_headers(json_response(match method {
            Method::PUT | Method::POST => match crate::branding::set_logo(&app, &body) {
                Ok(ty) => {
                    app.store.audit(&admin.email, "branding.logo", ty);
                    Ok(json!({}))
                }
                Err(e) => Err(refused(e)),
            },
            Method::DELETE => crate::branding::remove_logo(&app).map(|_| {
                app.store.audit(&admin.email, "branding.logo", "removed");
                json!({})
            }).map_err(internal),
            _ => Err(not_found()),
        }));
    }
    // The BIMI logo (Settings → Branding): raw SVG upload, the branding
    // logo taken over (`?from=logo`), or removal.
    if api == "/branding/bimi" {
        if !access.global("settings", Level::Edit) {
            return denied();
        }
        return security_headers(json_response(match method {
            Method::PUT | Method::POST => {
                let data = if query.split('&').any(|p| p == "from=logo") {
                    match crate::branding::logo(&app) {
                        Some((_, d)) => d,
                        None => return security_headers(json_response(Err((StatusCode::BAD_REQUEST, "No branding logo is set.".into())))),
                    }
                } else {
                    body.to_vec()
                };
                match crate::bimi::set(&app, &data, &crate::branding::name(&app)) {
                    Ok(()) => {
                        app.store.audit(&admin.email, "branding.bimi", "set");
                        Ok(json!({ "url": crate::bimi::url(&app.cfg.hostname) }))
                    }
                    Err(e) => Err(refused(e)),
                }
            }
            Method::DELETE => crate::bimi::remove(&app).map(|_| {
                app.store.audit(&admin.email, "branding.bimi", "removed");
                json!({})
            }).map_err(internal),
            _ => Err(not_found()),
        }));
    }
    // eDiscovery downloads: one message, all matches as mbox or as CSV. Like
    // the search itself they are reading everyone's mail, which a role that
    // may only look at the Admin Center's pages doesn't include.
    if method == Method::GET
        && let Some(file) = api.strip_prefix("/ediscovery/")
    {
        if !access.global("ediscovery", Level::Edit) {
            return denied();
        }
        return security_headers(ediscovery_download(&app, &admin, file, query));
    }
    // A quarantined message as a file.
    if method == Method::GET
        && let Some(id) = api.strip_prefix("/quarantine/").and_then(|f| f.strip_suffix(".eml")).and_then(|i| i.parse::<i64>().ok())
    {
        let Ok(Some((e, raw))) = app.store.quarantine_entry(id) else { return security_headers(StatusCode::NOT_FOUND.into_response()) };
        if !access.address_ok("quarantine", Level::View, &e.mailbox) {
            return denied();
        }
        app.store.audit(&admin.email, "quarantine.open", &format!("{} \"{}\"", e.mailbox, e.subject));
        let mut r = (StatusCode::OK, raw).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("message/rfc822"));
        r.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"quarantine-{id}.eml\"")).unwrap_or(HeaderValue::from_static("attachment")));
        return security_headers(r);
    }
    // Held items as files: one message, or all mail as one mbox. This is
    // reading someone's mail, so looking at mailboxes is not enough: it takes
    // the right to change this one (which a role never has for an admin's).
    if method == Method::GET
        && let Some(rest) = api.strip_prefix("/mailboxes/")
        && let Some((id, file)) = rest.split_once("/held/")
    {
        match find_user(&app, id) {
            Ok(u) if may_mailbox(&app.store, &access, Level::Edit, &u) => {}
            _ => return denied(),
        }
        return security_headers(held_download(&app, &admin, id, file));
    }
    let result = route(&app, &admin, &access, &method, api, query, &body, headers).await;
    security_headers(json_response(result))
}

fn ediscovery_download(app: &Shared, admin: &User, file: &str, query: &str) -> Response {
    let send = |body: Vec<u8>, name: &str, ctype: &'static str| {
        let mut r = (StatusCode::OK, body).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
            r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
        r
    };
    if let Some(id) = file.strip_prefix("item/").and_then(|f| f.strip_suffix(".eml")) {
        return match app.store.ediscovery_message(id) {
            Ok(Some((mailbox, _, raw))) => {
                app.store.audit(&admin.email, "ediscovery.open", &format!("{mailbox} {id}"));
                send(raw, &format!("{id}.eml"), "message/rfc822")
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        };
    }
    let q: crate::ediscovery::Query = crate::webmail::mail_api::query_param(query, "q").map(urldecode).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
    if q.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok((_, hits)) = app.store.ediscovery(&q, crate::ediscovery::MAX_EXPORT) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    let detail = format!("{} ({})", serde_json::to_string(&q).unwrap_or_default(), hits.len());
    match file {
        "export.mbox" => {
            app.store.audit(&admin.email, "ediscovery.export", &detail);
            let app = app.clone();
            crate::filebody::made(admin.id, "ediscovery.mbox", "application/mbox", move |put| crate::ediscovery::export_mbox(&app.store, &hits, put))
        }
        "export.csv" => {
            app.store.audit(&admin.email, "ediscovery.list", &detail);
            send(crate::ediscovery::to_csv(&hits).into_bytes(), "ediscovery.csv", "text/csv; charset=utf-8")
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn held_download(app: &Shared, admin: &User, id: &str, file: &str) -> Response {
    let Ok(u) = find_user(app, id) else { return StatusCode::NOT_FOUND.into_response() };
    let (body, name, ctype) = if file == "export.mbox" {
        let Ok(ids) = app.store.held_mail_ids(u.id) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
        app.store.audit(&admin.email, "mailbox.held.export", &u.email);
        let app = app.clone();
        return crate::filebody::made(admin.id, &format!("{}-held.mbox", u.email), "application/mbox", move |put| crate::compliance::held_mbox(&app.store, u.id, &ids, put));
    } else {
        let Some(hid) = file.strip_suffix(".eml").or_else(|| file.strip_suffix(".json")).and_then(|h| h.parse::<i64>().ok()) else { return StatusCode::NOT_FOUND.into_response() };
        let Ok(Some((it, raw))) = app.store.held_content(u.id, hid) else { return StatusCode::NOT_FOUND.into_response() };
        app.store.audit(&admin.email, "mailbox.held.open", &format!("{} #{hid}", u.email));
        if it.kind == "mail" { (raw, format!("held-{hid}.eml"), "message/rfc822") } else { (raw, format!("held-{hid}.json"), "application/json") }
    };
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "@.-_".contains(c) { c } else { '_' }).collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

#[derive(Deserialize)]
struct LoginBody {
    email: String,
    password: String,
    #[serde(default)]
    code: Option<String>,
}

async fn login(app: &Shared, body: &Bytes, ip: IpAddr, headers: &HeaderMap) -> Response {
    let Ok(req) = parse::<LoginBody>(body) else { return json_response(Err(bad("invalid request"))) };
    let store = app.store.clone();
    let email = req.email.clone();
    let res = tokio::task::spawn_blocking(move || auth::login(&store, &req.email, &req.password, Some(ip))).await;
    let user = match res {
        Ok(Ok(u)) => u,
        Ok(Err(LoginError::Network)) => {
            crate::audit::failed_sign_in(app, &email, "admin (network)", ip, false);
            return crate::webmail::sign_in_error(StatusCode::FORBIDDEN, "network", "This account can't sign in from this network.");
        }
        Ok(Err(LoginError::Locked)) => {
            crate::audit::failed_sign_in(app, &email, "admin", ip, true);
            return crate::webmail::sign_in_error(StatusCode::TOO_MANY_REQUESTS, "locked", "Too many failed sign-ins. Try again later.");
        }
        Ok(Err(LoginError::Internal(e))) => return crate::webmail::not_checked(&e),
        _ => {
            crate::audit::failed_sign_in(app, &email, "admin", ip, false);
            return crate::webmail::sign_in_error(StatusCode::UNAUTHORIZED, "badCredentials", "The e-mail address or password is incorrect.");
        }
    };
    match Access::read(&app.store, &user) {
        Ok(access) if access.any() => {}
        Ok(_) => return crate::webmail::sign_in_error(StatusCode::FORBIDDEN, "noAdmin", "This account has no administrator rights."),
        Err(e) => return crate::webmail::not_checked(&e),
    }
    match app.store.must_set_up_two_step(user.id) {
        Ok(false) => {}
        Ok(true) => return crate::webmail::sign_in_error(StatusCode::FORBIDDEN, "needsTwoStep", "This account needs two-step sign-in. Set it up in the web app first."),
        Err(e) => return crate::webmail::not_checked(&e),
    }
    if let Some(r) = crate::webmail::second_step(app, &user, req.code.as_deref(), "admin", ip) {
        return security_headers(r);
    }
    admin_session(app, &user, ip, headers, "admin.login", "")
}

/// `POST /admin/api/passkey/finish`: the Admin Center signed in with a
/// passkey (a challenge from `/admin/api/passkey/begin`). A passkey counts as
/// two-step sign-in, so it needs no code.
fn passkey_login(app: &Shared, body: &Bytes, ip: IpAddr, headers: &HeaderMap) -> Response {
    let (user, pk) = match crate::webmail::passkey_api::check_sign_in(app, body, headers, ip, "admin passkey") {
        Ok(v) => v,
        Err(r) => return r,
    };
    match Access::read(&app.store, &user) {
        Ok(access) if access.any() => {}
        Ok(_) => return crate::webmail::sign_in_error(StatusCode::FORBIDDEN, "noAdmin", "This account has no administrator rights."),
        Err(e) => return crate::webmail::not_checked(&e),
    }
    admin_session(app, &user, ip, headers, "admin.login.passkey", &format!(" ({})", pk.name))
}

fn admin_session(app: &Shared, user: &User, ip: IpAddr, headers: &HeaderMap, action: &str, note: &str) -> Response {
    let token = match app.store.create_session_from(user.id, SESSION_LIFETIME, &crate::webmail::session_origin(crate::store::ADMIN_SESSION, headers, ip)) {
        Ok(t) => t,
        Err(e) => return json_response(Err(internal(e))),
    };
    app.store.audit(&user.email, action, &format!("{ip}{note}"));
    info!(user = %user.email, %ip, "Admin Center sign-in{note}");
    let mut r = axum::Json(json!({ "email": user.email, "name": user.name })).into_response();
    r.headers_mut().insert(header::SET_COOKIE, admin_cookie(app, headers, &token));
    r
}

fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, (StatusCode, String)> {
    crate::http::json(body)
}

fn user_json(app: &Shared, u: &User, stats: Option<(i64, i64)>) -> Value {
    let (items, bytes) = stats.unwrap_or_else(|| app.store.used(u.id).unwrap_or_default());
    json!({
        "id": u.id, "email": u.email, "name": u.name, "kind": u.kind, "isAdmin": u.is_admin, "enabled": u.enabled,
        "mailbox": u.mailbox, "hidden": u.hidden,
        "twoStep": app.store.totp_enabled(u.id).unwrap_or(false),
        "passkeys": app.store.passkeys_of(u.id).map(|p| p.len()).unwrap_or(0),
        "quota": u.quota, "items": items, "used": bytes, "created": u.created,
        "aliases": app.store.aliases_of(u.id).unwrap_or_default(),
    })
}

fn forbidden() -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, "Your administrator role doesn't allow this.".into())
}

/// Whether a mailbox may be seen (`View`) or changed (`Edit`): its domain must
/// be one of the admin's, and only organization admins change the accounts
/// of admins (else an admin could take over a more powerful one's account).
fn may_mailbox(store: &crate::store::Store, access: &Access, need: Level, u: &User) -> bool {
    access.domain_ok("mailboxes", need, u.domain()) && (access.org || need == Level::View || !is_any_admin(store, u))
}

pub(crate) fn is_any_admin(store: &crate::store::Store, u: &User) -> bool {
    u.is_admin || store.admin_roles_of(u.id).map_or(true, |r| !r.is_empty())
}

/// Whether the admin may take `address` away from the account that has it as
/// an alias now. An administrator's addresses are for organization admins
/// only, like the account itself: whoever gets one gets the mail sent there
/// (a reset link, say) and may sign in with it.
fn may_take_alias(store: &crate::store::Store, access: &Access, address: &str) -> Result<bool, (StatusCode, String)> {
    Ok(access.org || store.alias_owner(address).map_err(internal)?.is_none_or(|u| !is_any_admin(store, &u)))
}

/// Whether `domain` is in `scope` (`None`: everything).
fn in_scope(scope: &Option<Vec<String>>, domain: &str) -> bool {
    scope.as_ref().is_none_or(|l| l.iter().any(|d| d.eq_ignore_ascii_case(domain)))
}

fn domain_of(address: &str) -> &str {
    address.rsplit_once('@').map(|(_, d)| d).unwrap_or_default()
}

fn find_user(app: &Shared, id: &str) -> Result<User, (StatusCode, String)> {
    let id: i64 = id.parse().map_err(|_| not_found())?;
    app.store.user(id).map_err(internal)?.ok_or_else(not_found)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewMailbox {
    email: String,
    #[serde(default)]
    name: String,
    password: Option<String>,
    #[serde(default = "default_kind")]
    kind: String,
    #[serde(default)]
    quota: i64,
    #[serde(default)]
    is_admin: bool,
    /// Provision a mailbox with the account. Defaults to true.
    #[serde(default = "crate::serde_true")]
    mailbox: bool,
    /// Hide the account from the address list.
    #[serde(default)]
    hidden: bool,
}

fn default_kind() -> String {
    "user".into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MailboxUpdate {
    name: Option<String>,
    quota: Option<i64>,
    is_admin: Option<bool>,
    enabled: Option<bool>,
    mailbox: Option<bool>,
    hidden: Option<bool>,
    forward_to: Option<String>,
    keep_forwarded_copy: Option<bool>,
    time_zone: Option<String>,
}

#[derive(Deserialize)]
struct PasswordBody {
    password: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupBody {
    #[serde(default)]
    address: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    who: String,
    #[serde(default)]
    members: Vec<String>,
}

fn group_json(app: &Shared, g: &crate::groups::Group) -> Result<Value, (StatusCode, String)> {
    let mut v = json!(g);
    v["members"] = json!(app.store.group_members(g.id).map_err(internal)?);
    Ok(v)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AliasBody {
    address: String,
    mailbox_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionBody {
    owner_id: i64,
    grantee_id: i64,
    full_access: bool,
    send_as: bool,
    #[serde(default)]
    send_on_behalf: bool,
}

#[derive(Deserialize)]
struct DomainBody {
    name: String,
}

#[derive(Deserialize)]
struct ClientUpdateBody {
    devices: Vec<String>,
    #[serde(default)]
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceBody {
    user_id: i64,
    device_id: String,
    /// With `remove`: sign it out of the account as well.
    #[serde(default)]
    sign_out: bool,
}

fn sign_out_device(store: &crate::store::Store, req: &DeviceBody, admin: &str) -> Result<usize, (StatusCode, String)> {
    let n = store.sign_out_device(req.user_id, &req.device_id).map_err(internal)?;
    if n > 0 {
        store.audit(admin, "device.signout", &req.device_id);
    }
    Ok(n)
}

#[allow(clippy::too_many_arguments)]
async fn route(app: &Shared, admin: &User, access: &Access, method: &Method, api: &str, query: &str, body: &Bytes, headers: &HeaderMap) -> ApiResult {
    let store = &app.store;
    let parts: Vec<&str> = api.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    let audit = |action: &str, detail: &str| store.audit(&admin.email, action, detail);
    // The admin's role decides: the area at the level asked for (reading for
    // GET and trying out rules, changing otherwise), and for areas whose
    // objects belong to a domain, which of them.
    let first = parts.first().copied().unwrap_or_default();
    let need = if method == Method::GET || first == "transport-rules-test" { Level::View } else { Level::Edit };
    match roles::area_of(first) {
        Some("roles") if !access.org => return Err(forbidden()),
        Some("roles") | None => {}
        Some(a) if roles::scoped_area(a) => {
            if !access.can(a, need) {
                return Err(forbidden());
            }
        }
        Some(a) => {
            if !access.global(a, need) {
                return Err(forbidden());
            }
        }
    }
    if first == "mailboxes"
        && let Some(id) = parts.get(1)
        && !may_mailbox(store, access, need, &find_user(app, id)?)
    {
        return Err(forbidden());
    }
    // What lists show: everything, or the admin's domains.
    let scope = |area: &str| access.domains(area, Level::View);
    let may = |area: &str, address: &str| access.address_ok(area, need, address);
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["me"]) => Ok(json!({ "email": admin.email, "name": admin.name, "hostname": app.cfg.hostname, "version": env!("CARGO_PKG_VERSION"), "access": access.to_json(), "id": admin.id, "avatar": store.avatar_updated(admin.id).map_err(internal)?, "webmail": app.cfg.http.webmail })),
        ("POST", ["logout"]) => {
            if let Some(t) = session_token(headers) {
                let _ = store.delete_session(&t);
            }
            Ok(json!({}))
        }
        ("GET", ["overview"]) => {
            let users = store.users().map_err(internal)?;
            let stats = store.user_stats().map_err(internal)?;
            let used: i64 = stats.values().map(|s| s.1).sum();
            let files = if app.cfg.cloud.enabled { Some(store.files_usage().map_err(internal)?) } else { None };
            let devices = store.devices(None).map_err(internal)?;
            let (queued, deferred) = store.queue_length().map_err(internal)?;
            let active_devices = devices.iter().filter(|d| crate::store::now() - d.last_seen < 7 * 86_400).count();
            Ok(json!({
                "hostname": app.cfg.hostname,
                "mailHostname": app.cfg.mail_host(),
                "version": env!("CARGO_PKG_VERSION"),
                "uptime": started().elapsed().as_secs(),
                "tls": app.https_tls.is_some() || app.cfg.http.behind_proxy,
                "mailboxes": users.iter().filter(|u| u.kind == "user").count(),
                "shared": users.iter().filter(|u| u.kind == "shared").count(),
                "rooms": users.iter().filter(|u| u.kind == "room").count(),
                "domains": store.domains().map_err(internal)?.len(),
                "storage": used,
                "files": files,
                "devices": devices.len(),
                "activeDevices": active_devices,
                "queue": queued,
                "queueDeferred": deferred,
                "spamFilter": app.spam().rspamd.is_some(),
                "spamBuiltin": app.spam().rspamd.is_none() && app.spam().builtin,
                "refusedLists": crate::antispam::refused_lists(),
                "endpoints": {
                    "activesync": format!("https://{}/Microsoft-Server-ActiveSync", app.cfg.hostname),
                    "ews": format!("https://{}/EWS/Exchange.asmx", app.cfg.hostname),
                    "autodiscover": format!("https://{}/autodiscover/autodiscover.xml", app.cfg.hostname),
                    "smtp": format!("{}:587 (STARTTLS), {}:465 (TLS)", app.cfg.mail_host(), app.cfg.mail_host()),
                }
            }))
        }

        ("GET", ["system"]) => {
            let mut v = crate::sysmon::snapshot();
            v["disks"] = json!(crate::health::disks(app));
            Ok(v)
        },
        ("GET", ["updates"]) => Ok(crate::updates::state()),
        ("POST", ["updates", "check"]) => Ok(crate::updates::check().await),
        ("GET", ["health"]) => Ok(json!({ "checks": crate::health::checks(app) })),

        // -------------------------------------------------------- mailboxes
        ("GET", ["mailboxes"]) => {
            let stats = store.user_stats().map_err(internal)?;
            let drives = store.drive_usage_by_owner().map_err(internal)?;
            let rooms = store.room_infos().map_err(internal)?;
            let avatars = store.avatars_updated().map_err(internal)?;
            let scope = scope("mailboxes");
            let list: Vec<Value> = store
                .users()
                .map_err(internal)?
                .iter()
                .filter(|u| in_scope(&scope, u.domain()))
                .map(|u| {
                    let mut v = user_json(app, u, Some(stats.get(&u.id).copied().unwrap_or((0, 0))));
                    v["driveUsed"] = json!(drives.get(&u.id).copied().unwrap_or(0));
                    v["avatar"] = json!(avatars.get(&u.id).copied());
                    if let Some(r) = rooms.get(&u.id) {
                        v["room"] = json!(r);
                    }
                    v
                })
                .collect();
            Ok(json!(list))
        }
        ("POST", ["mailboxes"]) => {
            let req: NewMailbox = parse(body)?;
            if !may("mailboxes", &req.email) || (req.is_admin && !access.org) {
                return Err(forbidden());
            }
            if !matches!(req.kind.as_str(), "user" | "shared" | "room") {
                return Err(bad("kind must be user, shared or room"));
            }
            let generated = req.password.as_deref().is_none_or(str::is_empty);
            let password = req.password.filter(|p| !p.is_empty()).unwrap_or_else(auth::random_password);
            let u = store.create_user(&req.email, &req.name, &password, &req.kind).map_err(refused)?;
            store.update_user(u.id, None, Some(req.quota), Some(req.is_admin && req.kind == "user"), None).map_err(internal)?;
            if !req.mailbox {
                store.set_mailbox(u.id, false).map_err(internal)?;
            }
            if req.hidden {
                store.set_hidden(u.id, true).map_err(internal)?;
            }
            audit("mailbox.create", &u.email);
            let u = store.user(u.id).map_err(internal)?.ok_or_else(not_found)?;
            let mut v = user_json(app, &u, None);
            if generated && req.kind == "user" {
                v["password"] = json!(password);
            }
            Ok(v)
        }
        ("GET", ["mailboxes", id]) => {
            let u = find_user(app, id)?;
            let mut v = user_json(app, &u, None);
            let settings = store.settings(u.id).map_err(internal)?;
            v["forwardTo"] = json!(settings.forward_to);
            v["keepForwardedCopy"] = json!(settings.keep_forwarded_copy);
            v["timeZone"] = json!(settings.time_zone);
            v["oof"] = json!({ "state": settings.oof.state, "internal": settings.oof.internal_reply, "external": settings.oof.external_reply });
            v["sendAs"] = json!(store.send_as_addresses(u.id).map_err(internal)?);
            v["profile"] = json!(store.profile(u.id).map_err(internal)?);
            if u.kind == "room" {
                v["room"] = json!(store.room_info(u.id).map_err(internal)?);
            }
            if u.kind == "shared" {
                v["signature"] = json!(store.signatures(u.id).map_err(internal)?.get("").cloned().unwrap_or_default());
                v["smime"] = json!(store.smime_certs_own(u.id).map_err(internal)?);
            }
            v["storage"] = json!(store.storage_usage(u.id, u.quota).map_err(internal)?);
            let users = store.users().map_err(internal)?;
            let name_of = |id: i64| users.iter().find(|x| x.id == id).map(|x| x.email.clone()).unwrap_or_default();
            // Rights per (owner, grantee): full access, send as, send on behalf.
            let mut rights: std::collections::BTreeMap<(i64, i64), (bool, bool, bool)> = std::collections::BTreeMap::new();
            for (o, g, full, send) in store.permissions().map_err(internal)? {
                rights.insert((o, g), (full, send, false));
            }
            for (o, g) in store.send_on_behalf_grants().map_err(internal)? {
                rights.entry((o, g)).or_insert((false, false, false)).2 = true;
            }
            let perms: Vec<Value> = rights
                .into_iter()
                .filter(|((o, g), _)| *o == u.id || *g == u.id)
                .map(|((o, g), (full, send, behalf))| json!({ "ownerId": o, "owner": name_of(o), "granteeId": g, "grantee": name_of(g), "fullAccess": full, "sendAs": send, "sendOnBehalf": behalf }))
                .collect();
            v["permissions"] = json!(perms);
            let folders: Vec<Value> = store
                .folders(u.id)
                .map_err(internal)?
                .into_iter()
                .filter(|f| f.class != crate::model::FolderClass::Root)
                .map(|f| {
                    let (total, unread) = store.unread_count(f.id).unwrap_or((0, 0));
                    json!({ "id": f.id, "name": f.name, "class": f.class.as_str(), "total": total, "unread": unread, "size": store.folder_size(f.id).unwrap_or(0) })
                })
                .collect();
            v["folders"] = json!(folders);
            v["devices"] = json!(store.devices(Some(u.id)).map_err(internal)?);
            v["avatar"] = json!(store.avatar_updated(u.id).map_err(internal)?);
            Ok(v)
        }
        ("PATCH", ["mailboxes", id]) => {
            let u = find_user(app, id)?;
            let req: MailboxUpdate = parse(body)?;
            if req.is_admin.is_some_and(|a| a != u.is_admin) && !access.org {
                return Err(forbidden());
            }
            if u.id == admin.id && (req.is_admin == Some(false) || req.enabled == Some(false)) {
                return Err(bad("You cannot remove your own administrator rights or disable your own mailbox."));
            }
            store.update_user(u.id, req.name.as_deref(), req.quota, req.is_admin.filter(|_| u.kind == "user"), req.enabled).map_err(internal)?;
            if let Some(m) = req.mailbox {
                store.set_mailbox(u.id, m).map_err(internal)?;
            }
            if let Some(h) = req.hidden {
                store.set_hidden(u.id, h).map_err(internal)?;
            }
            if req.forward_to.is_some() || req.keep_forwarded_copy.is_some() || req.time_zone.is_some() {
                let change = |s: &mut crate::store::UserSettings| {
                    if let Some(f) = req.forward_to {
                        s.forward(&f.to_ascii_lowercase())?;
                    }
                    if let Some(k) = req.keep_forwarded_copy {
                        s.keep_forwarded_copy = k;
                    }
                    if let Some(tz) = req.time_zone {
                        if !tz.is_empty() && tz.parse::<chrono_tz::Tz>().is_err() {
                            anyhow::bail!("unknown time zone");
                        }
                        s.time_zone = (!tz.is_empty()).then_some(tz);
                    }
                    Ok(())
                };
                store.change_settings(u.id, change).map_err(refused)?;
            }
            audit("mailbox.update", &u.email);
            Ok(user_json(app, &store.user(u.id).map_err(internal)?.ok_or_else(not_found)?, None))
        }
        ("POST", ["mailboxes", id, "password"]) => {
            let u = find_user(app, id)?;
            let req: PasswordBody = parse(body)?;
            let generated = req.password.as_deref().is_none_or(str::is_empty);
            let password = req.password.filter(|p| !p.is_empty()).unwrap_or_else(auth::random_password);
            if password.chars().count() < 8 && !generated {
                return Err(bad("The password must have at least 8 characters."));
            }
            store.set_password(u.id, &password).map_err(internal)?;
            // The account's sign-ins end (not the administrator's own, when
            // it is their account).
            let keep = if u.id == admin.id { session_token(headers).unwrap_or_default() } else { String::new() };
            store.end_other_sessions(u.id, &keep).map_err(internal)?;
            audit("mailbox.password", &u.email);
            Ok(if generated { json!({ "password": password }) } else { json!({}) })
        }
        ("POST", ["mailboxes", id, "profile"]) => {
            let u = find_user(app, id)?;
            let p: crate::directory::Profile = parse(body)?;
            if store.manager_account(&p).map_err(internal)? == Some(u.id) {
                return Err(bad("An account can't be its own manager."));
            }
            store.set_profile(u.id, &p.cleaned()).map_err(internal)?;
            audit("mailbox.profile", &u.email);
            Ok(json!(store.profile(u.id).map_err(internal)?))
        }
        ("POST", ["mailboxes", id, "signature"]) => {
            let u = find_user(app, id)?;
            if u.kind != "shared" {
                return Err(bad("Only shared mailboxes have a signature set here."));
            }
            #[derive(Deserialize)]
            struct B {
                #[serde(default)]
                html: String,
            }
            let b: B = parse(body)?;
            store.set_signature(u.id, "", &b.html).map_err(refused)?;
            audit("mailbox.signature", &u.email);
            Ok(json!({ "signature": store.signatures(u.id).map_err(internal)?.get("").cloned().unwrap_or_default() }))
        }
        ("POST", ["mailboxes", id, "smime"]) => {
            // A shared mailbox's own certificate: those with full access read
            // its encrypted mail, those who send as it sign with it.
            let u = find_user(app, id)?;
            if u.kind != "shared" {
                return Err(bad("People import their certificates themselves in the web app."));
            }
            #[derive(Deserialize)]
            struct B {
                data: String,
                #[serde(default)]
                password: String,
            }
            let b: B = parse(body)?;
            let imported = crate::webmail::smime_api::import_into(app, &u, &b.data, &b.password).map_err(refused)?;
            audit("mailbox.smime.import", &format!("{} {}", u.email, imported.cert.fingerprint()));
            Ok(json!({ "smime": store.smime_certs_own(u.id).map_err(internal)? }))
        }
        ("DELETE", ["mailboxes", id, "smime", cert]) => {
            let u = find_user(app, id)?;
            let cert: i64 = cert.parse().map_err(|_| not_found())?;
            store.delete_smime_identity(u.id, cert).map_err(internal)?;
            audit("mailbox.smime.delete", &u.email);
            Ok(json!({ "smime": store.smime_certs_own(u.id).map_err(internal)? }))
        }
        ("POST", ["mailboxes", id, "room"]) => {
            let u = find_user(app, id)?;
            if u.kind != "room" {
                return Err(bad("Only rooms have room details."));
            }
            let info: crate::rooms::RoomInfo = parse(body)?;
            store.set_room_info(u.id, &info.cleaned()).map_err(internal)?;
            audit("mailbox.room", &u.email);
            Ok(json!(store.room_info(u.id).map_err(internal)?))
        }
        ("POST", ["mailboxes", id, "2fa", "reset"]) => {
            // For a lost phone: turns two-step sign-in off and removes the
            // passkeys, so the person signs in with the password and sets
            // them up again.
            let u = find_user(app, id)?;
            store.totp_disable(u.id).map_err(internal)?;
            store.delete_passkeys_of(u.id).map_err(internal)?;
            audit("mailbox.2fa.reset", &u.email);
            Ok(json!({}))
        }
        ("DELETE", ["mailboxes", id]) => {
            let u = find_user(app, id)?;
            if u.id == admin.id {
                return Err(bad("You cannot delete your own mailbox."));
            }
            if store.hold(u.id).map_err(internal)?.is_some() {
                return Err(bad("The mailbox is on litigation hold; end the hold before deleting it."));
            }
            store.delete_user(u.id).map_err(internal)?;
            audit("mailbox.delete", &u.email);
            Ok(json!({}))
        }

        // ------------------------------------------------------- eDiscovery
        ("POST", ["ediscovery"]) => {
            let q: crate::ediscovery::Query = parse(body)?;
            if q.is_empty() {
                return Err(bad("Enter words, a sender, a recipient or a period."));
            }
            let store2 = store.clone();
            let q2 = q.clone();
            let (counts, hits) = tokio::task::spawn_blocking(move || store2.ediscovery(&q2, crate::ediscovery::MAX_LIST)).await.map_err(|e| internal(e.into()))?.map_err(internal)?;
            let total: i64 = counts.iter().map(|c| c.items).sum();
            audit("ediscovery.search", &format!("{} ({total})", serde_json::to_string(&q).unwrap_or_default()));
            Ok(json!({ "counts": counts, "hits": hits, "total": total }))
        }

        // ------------------------------------- online archive, litigation hold
        ("GET", ["mailboxes", id, "compliance"]) => {
            let u = find_user(app, id)?;
            let arch = store.online_archive(u.id).map_err(internal)?;
            let used = if arch.is_some() { store.archive_used(u.id).map_err(internal)? } else { 0 };
            let (_, held) = store.held_items(u.id, "", 0, 0).map_err(internal)?;
            Ok(json!({ "archive": arch, "archiveUsed": used, "hold": store.hold(u.id).map_err(internal)?, "held": held }))
        }
        ("PATCH", ["mailboxes", id, "compliance"]) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Arch {
                on: bool,
                #[serde(default = "year")]
                after_days: i64,
                #[serde(default)]
                quota_mb: i64,
            }
            fn year() -> i64 {
                365
            }
            #[derive(Deserialize)]
            struct HoldB {
                on: bool,
                #[serde(default)]
                note: String,
            }
            #[derive(Deserialize)]
            struct B {
                archive: Option<Arch>,
                hold: Option<HoldB>,
            }
            let u = find_user(app, id)?;
            let b: B = parse(body)?;
            if let Some(a) = b.archive {
                store.set_online_archive(u.id, a.on.then_some((a.after_days, a.quota_mb))).map_err(refused)?;
                audit(if a.on { "mailbox.archive.on" } else { "mailbox.archive.off" }, &format!("{} ({} days, {} MB)", u.email, a.after_days, a.quota_mb));
            }
            if let Some(h) = b.hold {
                let was = store.hold(u.id).map_err(internal)?.is_some();
                store.set_hold(u.id, h.on.then_some(h.note.as_str()), &admin.email).map_err(internal)?;
                if h.on != was {
                    audit(if h.on { "mailbox.hold.on" } else { "mailbox.hold.off" }, &format!("{} {}", u.email, h.note.trim()));
                }
            }
            let arch = store.online_archive(u.id).map_err(internal)?;
            let used = if arch.is_some() { store.archive_used(u.id).map_err(internal)? } else { 0 };
            let (_, held) = store.held_items(u.id, "", 0, 0).map_err(internal)?;
            Ok(json!({ "archive": arch, "archiveUsed": used, "hold": store.hold(u.id).map_err(internal)?, "held": held }))
        }
        ("POST", ["mailboxes", id, "archive", "run"]) => {
            let u = find_user(app, id)?;
            let store2 = store.clone();
            let n = tokio::task::spawn_blocking(move || store2.run_online_archive(Some(u.id), crate::store::now())).await.map_err(|e| internal(e.into()))?.map_err(internal)?;
            Ok(json!({ "moved": n }))
        }
        ("GET", ["mailboxes", id, "held"]) => {
            let u = find_user(app, id)?;
            // Subjects, senders and (as files) the mail itself: for those who
            // may change the mailbox, as with the downloads.
            if !may_mailbox(store, access, Level::Edit, &u) {
                return Err(forbidden());
            }
            let q = crate::webmail::mail_api::query_param(query, "q").map(urldecode).unwrap_or_default();
            let offset: i64 = crate::webmail::mail_api::query_param(query, "offset").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
            let (items, total) = store.held_items(u.id, &q, offset, 100).map_err(internal)?;
            Ok(json!({ "items": items, "total": total }))
        }
        ("POST", ["mailboxes", id, "held", "delete"]) => {
            let u = find_user(app, id)?;
            let n = store.delete_held_items(u.id).map_err(refused)?;
            audit("mailbox.held.delete", &format!("{} ({n})", u.email));
            Ok(json!({ "deleted": n }))
        }

        // ---------------------------------------------- aliases, permissions
        ("POST", ["aliases"]) => {
            let req: AliasBody = parse(body)?;
            let u = store.user(req.mailbox_id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("aliases", &req.address) || !may_mailbox(store, access, Level::Edit, &u) || !may_take_alias(store, access, &req.address)? {
                return Err(forbidden());
            }
            store.add_alias(&req.address, req.mailbox_id).map_err(refused)?;
            audit("alias.add", &req.address);
            Ok(json!({}))
        }
        ("DELETE", ["aliases", address]) => {
            let address = urldecode(address);
            if !may("aliases", &address) || !may_take_alias(store, access, &address)? {
                return Err(forbidden());
            }
            store.remove_alias(&address).map_err(internal)?;
            audit("alias.remove", &address);
            Ok(json!({}))
        }
        ("POST", ["aliases", "primary"]) => {
            let req: AliasBody = parse(body)?;
            let u = store.user(req.mailbox_id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("aliases", &req.address) || !may_mailbox(store, access, Level::Edit, &u) {
                return Err(forbidden());
            }
            store.set_primary_address(req.mailbox_id, &req.address).map_err(refused)?;
            audit("alias.primary", &req.address);
            Ok(json!({}))
        }
        // --------------------------------------------------------- groups
        ("GET", ["groups"]) => {
            let scope = scope("groups");
            let groups = store.groups().map_err(internal)?;
            let list: Result<Vec<Value>, _> = groups.iter().filter(|g| in_scope(&scope, domain_of(&g.address))).map(|g| group_json(app, g)).collect();
            Ok(json!(list?))
        }
        ("POST", ["groups"]) => {
            let req: GroupBody = parse(body)?;
            if !may("groups", req.address.trim()) {
                return Err(forbidden());
            }
            // (Before anything is made.)
            crate::groups::checked_members(&req.address, &req.members).map_err(refused)?;
            let g = if req.kind == "team" {
                // The team's own mailbox and library.
                let name = if req.name.trim().is_empty() { req.address.trim().to_string() } else { req.name.trim().to_string() };
                let mb = store.create_user(req.address.trim(), &name, &auth::random_password(), "shared").map_err(refused)?;
                let lib = store.create_library(admin.id, &name).map_err(internal)?;
                match store.add_group(&mb.email, &name, "team", &req.who, mb.id, lib) {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = store.delete_user(mb.id);
                        return Err(refused(e));
                    }
                }
            } else {
                store.add_group(&req.address, &req.name, "list", &req.who, 0, 0).map_err(refused)?
            };
            store.set_group_members(g.id, &req.members).map_err(refused)?;
            audit("group.create", &g.address);
            group_json(app, &g)
        }
        ("POST", ["groups", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let req: GroupBody = parse(body)?;
            let g = store.group(id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("groups", &g.address) {
                return Err(forbidden());
            }
            store.update_group(id, &req.name, &req.who).map_err(refused)?;
            store.set_group_members(id, &req.members).map_err(refused)?;
            audit("group.update", &g.address);
            group_json(app, &store.group(id).map_err(internal)?.ok_or_else(not_found)?)
        }
        ("DELETE", ["groups", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let g = store.group(id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("groups", &g.address) {
                return Err(forbidden());
            }
            store.delete_group(id).map_err(internal)?;
            audit("group.delete", &g.address);
            Ok(json!({}))
        }
        // ------------------------------------------------ sign-in rules
        ("GET", ["signin-rules"]) => Ok(json!({ "rule": store.signin_rule(0).map_err(internal)?.unwrap_or_default() })),
        ("POST", ["signin-rules"]) => {
            let r: crate::signin::Rule = parse(body)?;
            let r = r.clean().map_err(refused)?;
            store.set_signin_rule(0, Some(&r)).map_err(internal)?;
            audit("signin.rule", &format!("all: {} networks, two-step {}, app passwords {}", r.networks.len(), r.two_step, r.app_passwords));
            Ok(json!({ "rule": r }))
        }
        ("GET", ["mailboxes", id, "signin"]) => {
            let u = find_user(app, id)?;
            Ok(json!({ "own": store.signin_rule(u.id).map_err(internal)?, "all": store.signin_rule(0).map_err(internal)?.unwrap_or_default(), "hasTwoStep": store.has_two_step(u.id).map_err(internal)? }))
        }
        ("POST", ["mailboxes", id, "signin"]) => {
            #[derive(Deserialize)]
            struct B {
                own: Option<crate::signin::Rule>,
            }
            let u = find_user(app, id)?;
            let b: B = parse(body)?;
            let own = match b.own {
                Some(r) => Some(r.clean().map_err(refused)?),
                None => None,
            };
            store.set_signin_rule(u.id, own.as_ref()).map_err(internal)?;
            audit("signin.rule", &format!("{}: {}", u.email, own.as_ref().map_or("as for all".to_string(), |r| format!("{} networks, two-step {}, app passwords {}", r.networks.len(), r.two_step, r.app_passwords))));
            Ok(json!({ "own": own }))
        }
        // ------------------------------------------------ sensitivity labels
        ("GET", ["labels"]) => Ok(json!({ "labels": store.labels().map_err(internal)? })),
        ("POST", ["labels"]) => {
            let l: crate::labels::Label = parse(body)?;
            let id = store.save_label(&l).map_err(refused)?;
            audit(if l.id > 0 { "label.update" } else { "label.create" }, &l.name);
            Ok(json!({ "id": id }))
        }
        ("DELETE", ["labels", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let l = store.label(id).map_err(internal)?.ok_or_else(not_found)?;
            store.delete_label(id).map_err(internal)?;
            audit("label.delete", &l.name);
            Ok(json!({}))
        }
        // ----------------------------------------------------- mail traffic
        // Totals since `since` (the start of the period the admin picked, in
        // their time zone; 0 for everything kept) and per day from `from`
        // (default: the week up to `since`; days start at `offset` seconds
        // east of UTC).
        ("GET", ["mailflow", "stats"]) => {
            let qp = |k: &str| crate::webmail::mail_api::query_param(query, k).and_then(|v| v.parse::<i64>().ok());
            let now = crate::store::now();
            let since = qp("since").filter(|s| (0..=now).contains(s)).unwrap_or(now - now % 86_400);
            let offset = qp("offset").unwrap_or(0).clamp(-14 * 3600, 14 * 3600);
            let from = qp("from").filter(|f| (0..=now).contains(f)).unwrap_or(since - 6 * 86_400);
            let scope = scope("traffic");
            let totals = store.mail_counts(since, scope.as_deref()).map_err(internal)?;
            let mut days: Vec<Value> = Vec::new();
            for (day, outcome, n) in store.mail_daily(from, offset, scope.as_deref()).map_err(internal)? {
                if days.last().and_then(|d| d["day"].as_i64()) != Some(day) {
                    days.push(json!({ "day": day }));
                }
                if let Some(d) = days.last_mut() {
                    d[outcome] = json!(n);
                }
            }
            let oldest = store.mail_log_oldest(scope.as_deref()).map_err(internal)?;
            // `today` is the old name of `totals`, kept for older consoles.
            Ok(json!({ "totals": totals, "today": totals, "days": days, "keepDays": app.mail_log_days(), "oldest": oldest }))
        }
        ("GET", ["mailflow", "log"]) => {
            let qp = |k: &str| crate::webmail::mail_api::query_param(query, k).map(urldecode).unwrap_or_default();
            let pick = |v: String, allowed: &[&str]| if allowed.contains(&v.as_str()) { v } else { String::new() };
            let outcomes: Vec<&str> = crate::maillog::Outcome::ALL.iter().map(|o| o.as_str()).collect();
            let q = crate::maillog::Query {
                direction: pick(qp("direction"), &["in", "out"]),
                outcome: qp("outcome").split(',').filter(|o| outcomes.contains(o)).collect::<Vec<_>>().join(","),
                search: qp("q"),
                since: qp("since").parse().ok().filter(|s: &i64| *s > 0),
                before: qp("before").parse().ok(),
                limit: qp("limit").parse().unwrap_or(100),
                domains: scope("traffic"),
            };
            Ok(json!({ "items": store.mail_log(&q).map_err(internal)? }))
        }
        // ----------------------------------------------------- quarantine
        ("GET", ["quarantine"]) => {
            let q = crate::webmail::mail_api::query_param(query, "q").map(urldecode).unwrap_or_default();
            let scope = scope("quarantine");
            let items: Vec<_> = store.quarantine_list(None, &q).map_err(internal)?.into_iter().filter(|e| in_scope(&scope, domain_of(&e.mailbox))).collect();
            Ok(json!({ "items": items, "days": app.spam().quarantine_days.unwrap_or(crate::quarantine::DEFAULT_DAYS) }))
        }
        ("POST", ["quarantine", id, "release"]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let (e, _) = store.quarantine_entry(id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("quarantine", &e.mailbox) {
                return Err(forbidden());
            }
            let e = crate::quarantine::release(app, id).await.map_err(|_| not_found())?;
            audit("quarantine.release", &format!("{} \"{}\" from {}", e.mailbox, e.subject, e.sender));
            Ok(json!({}))
        }
        ("DELETE", ["quarantine", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let (e, _) = store.quarantine_entry(id).map_err(internal)?.ok_or_else(not_found)?;
            if !may("quarantine", &e.mailbox) {
                return Err(forbidden());
            }
            store.quarantine_delete(id).map_err(internal)?;
            audit("quarantine.delete", &format!("{} \"{}\" from {}", e.mailbox, e.subject, e.sender));
            Ok(json!({}))
        }
        ("GET", ["aliases"]) => {
            let users = store.users().map_err(internal)?;
            let scope = scope("aliases");
            let list: Vec<Value> = store
                .aliases()
                .map_err(internal)?
                .into_iter()
                .filter(|(a, _)| in_scope(&scope, domain_of(a)))
                .map(|(a, id)| json!({ "address": a, "mailboxId": id, "mailbox": users.iter().find(|u| u.id == id).map(|u| u.email.clone()).unwrap_or_default() }))
                .collect();
            Ok(json!(list))
        }
        ("POST", ["permissions"]) => {
            let req: PermissionBody = parse(body)?;
            for id in [req.owner_id, req.grantee_id] {
                let u = store.user(id).map_err(internal)?.ok_or_else(not_found)?;
                if !may_mailbox(store, access, Level::Edit, &u) {
                    return Err(forbidden());
                }
            }
            if req.owner_id == req.grantee_id {
                return Err(bad("A mailbox cannot be granted rights on itself."));
            }
            store.grant(req.owner_id, req.grantee_id, req.full_access, req.send_as).map_err(internal)?;
            store.set_send_on_behalf(req.owner_id, req.grantee_id, req.send_on_behalf).map_err(internal)?;
            audit("permission.set", &format!("{} -> {} full={} sendas={} onbehalf={}", req.grantee_id, req.owner_id, req.full_access, req.send_as, req.send_on_behalf));
            Ok(json!({}))
        }

        // --------------------------------------------------------- domains
        ("GET", ["domains"]) => {
            let users = store.users().map_err(internal)?;
            let scope = scope("domains");
            let list: Vec<Value> = store
                .domains()
                .map_err(internal)?
                .into_iter()
                .filter(|d| in_scope(&scope, d))
                .map(|d| {
                    let count = users.iter().filter(|u| u.domain() == d).count();
                    json!({ "name": d, "mailboxes": count, "dkim": store.dkim(&d).ok().flatten(), "records": dns::records(store, &app.cfg.hostname, app.cfg.mail_host(), &d) })
                })
                .collect();
            Ok(json!({ "domains": list, "hostHint": dns::host_hint(&app.cfg.hostname, app.cfg.mail_host()), "hostname": app.cfg.hostname, "mailHostname": app.cfg.mail_host(), "firewall": firewall(app), "proxy": proxy_hint(app) }))
        }
        ("POST", ["domains"]) => {
            // Adding and removing domains is for admins of all domains.
            if !access.global("domains", Level::Edit) {
                return Err(forbidden());
            }
            let req: DomainBody = parse(body)?;
            let name = normalize_domain(&req.name).map_err(refused)?;
            store.add_domain(&name).map_err(internal)?;
            if store.dkim(&name).map_err(internal)?.is_none() {
                dkim::generate(store, &name).map_err(internal)?;
            }
            audit("domain.add", &name);
            Ok(json!({ "name": name }))
        }
        ("POST", ["domains", name, "dkim"]) => {
            let name = urldecode(name);
            if !access.domain_ok("domains", Level::Edit, &name) {
                return Err(forbidden());
            }
            dkim::generate(store, &name).map_err(internal)?;
            audit("domain.dkim", &name);
            Ok(json!({}))
        }
        ("DELETE", ["domains", name]) => {
            let name = urldecode(name);
            if !access.global("domains", Level::Edit) {
                return Err(forbidden());
            }
            store.remove_domain(&name).map_err(refused)?;
            audit("domain.remove", &name);
            Ok(json!({}))
        }

        // ----------------------------------------------------------- queue
        // ------------------------------------------------- transport rules
        ("GET", ["transport-rules"]) => Ok(json!(store.transport_rules().map_err(internal)?)),
        ("POST", ["transport-rules"]) | ("PUT", ["transport-rules", _]) => {
            #[derive(Deserialize)]
            struct B {
                name: String,
                #[serde(default = "crate::serde_true")]
                enabled: bool,
                #[serde(default)]
                stop: bool,
                #[serde(default)]
                conditions: crate::transport::Conditions,
                #[serde(default)]
                actions: crate::transport::Actions,
            }
            let b: B = parse(body)?;
            let id = match parts.as_slice() {
                [_, id] => Some(id.parse::<i64>().map_err(|_| not_found())?),
                _ => None,
            };
            let id = store.save_transport_rule(id, &b.name, b.enabled, b.stop, &b.conditions, &b.actions).map_err(refused)?;
            audit("transport-rule.save", &b.name);
            Ok(json!({ "id": id }))
        }
        ("POST", ["transport-rules", id, "enabled"]) => {
            #[derive(Deserialize)]
            struct B {
                enabled: bool,
            }
            let b: B = parse(body)?;
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let name = store.transport_rule_name(id).map_err(internal)?.ok_or_else(not_found)?;
            store.set_transport_rule_enabled(id, b.enabled).map_err(internal)?;
            audit(if b.enabled { "transport-rule.enable" } else { "transport-rule.disable" }, &name);
            Ok(json!({}))
        }
        ("POST", ["transport-rules", id, "move"]) => {
            #[derive(Deserialize)]
            struct B {
                index: usize,
            }
            let b: B = parse(body)?;
            let id: i64 = id.parse().map_err(|_| not_found())?;
            store.move_transport_rule(id, b.index).map_err(internal)?;
            Ok(json!({}))
        }
        // ------------------------------------------------- S/MIME trust
        ("GET", ["smime-crls"]) => Ok(json!(store.smime_crl_list().map_err(internal)?)),
        ("GET", ["smime-ocsp"]) => Ok(json!(store.smime_ocsp_list().map_err(internal)?)),
        ("GET", ["smime-roots"]) => Ok(json!(store.smime_roots().map_err(internal)?.into_iter().map(|(i, _)| i).collect::<Vec<_>>())),
        ("POST", ["smime-roots"]) => {
            #[derive(serde::Deserialize)]
            struct B {
                data: String,
            }
            let b: B = parse(body)?;
            use base64::Engine;
            let raw = base64::engine::general_purpose::STANDARD.decode(b.data.trim()).map_err(|_| bad("invalid file"))?;
            if raw.len() > 512 * 1024 {
                return Err(bad("The file is too large."));
            }
            let n = store.add_smime_roots(&raw).map_err(refused)?;
            audit("smime-root.add", &n.to_string());
            Ok(json!({ "added": n }))
        }
        ("DELETE", ["smime-roots", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let name = store.smime_roots().map_err(internal)?.into_iter().find(|(i, _)| i.id == id).map(|(i, _)| i.subject).ok_or_else(not_found)?;
            store.delete_smime_root(id).map_err(internal)?;
            audit("smime-root.delete", &name);
            Ok(json!({}))
        }
        ("DELETE", ["transport-rules", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let name = store.transport_rule_name(id).map_err(internal)?.ok_or_else(not_found)?;
            store.delete_transport_rule(id).map_err(internal)?;
            audit("transport-rule.delete", &name);
            Ok(json!({}))
        }
        ("POST", ["transport-rules-test"]) => {
            // Which rules a message with these details would hit (no delivery).
            #[derive(Deserialize)]
            struct B {
                from: String,
                to: String,
                #[serde(default)]
                subject: String,
                #[serde(default)]
                direction: crate::transport::Direction,
                #[serde(default)]
                body: String,
                #[serde(default)]
                headers: String,
            }
            let b: B = parse(body)?;
            // Extra header lines as typed (`Name: value`, one per line).
            let extra: String = b
                .headers
                .lines()
                .filter_map(|l| l.split_once(':'))
                .filter(|(k, _)| !k.trim().is_empty() && k.trim().bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
                .take(20)
                .map(|(k, v)| format!("{}: {}\r\n", k.trim(), crate::mime::strip_crlf(v.trim())))
                .collect();
            let text: String = b.body.replace("\r\n", "\n").replace('\n', "\r\n");
            let to: Vec<String> = b.to.split([',', ';', ' ']).map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
            let raw = format!(
                "From: {}\r\nTo: {}\r\nSubject: {}\r\n{extra}Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{}\r\n",
                crate::mime::strip_crlf(&b.from),
                crate::mime::strip_crlf(&to.join(", ")),
                crate::mime::encode_word(&b.subject),
                if text.is_empty() { "." } else { text.as_str() }
            );
            let dir = if b.direction == crate::transport::Direction::Any { crate::transport::Direction::Incoming } else { b.direction };
            let o = store.apply_transport_rules(dir, b.from.trim(), &to, raw.as_bytes()).map_err(internal)?;
            Ok(json!({ "matched": o.matched, "reject": o.reject, "recipients": o.recipients, "junk": o.junk, "subject": crate::mime::parse_meta(&o.raw).subject }))
        }
        ("GET", ["queue"]) => {
            let scope = scope("queue");
            let mut list: Vec<Value> = Vec::new();
            store
                .each_queued(|m, size| {
                    if queued_in_scope(&scope, &m) {
                        let meta = crate::mime::parse_meta(&m.mime).for_lists();
                        list.push(json!({ "id": m.id, "sender": m.sender, "recipients": m.recipients, "subject": meta.subject, "size": size, "attempts": m.attempts, "nextAttempt": m.next_attempt, "created": m.created, "lastError": m.last_error }));
                    }
                    list.len() < MAX_QUEUE_SHOWN
                })
                .map_err(internal)?;
            Ok(json!(list))
        }
        ("POST", ["queue", id, "retry"]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            check_queued(store, access, id)?;
            store.retry_now(id).map_err(internal)?;
            app.queue_wake.notify_one();
            Ok(json!({}))
        }
        ("DELETE", ["queue", id]) => {
            check_queued(store, access, id.parse().map_err(|_| not_found())?)?;
            store.dequeue(id.parse().map_err(|_| not_found())?).map_err(internal)?;
            audit("queue.delete", id);
            Ok(json!({}))
        }

        // --------------------------------------------------------- devices
        // Ondura desktop clients: connected now, version, signed-in account.
        ("GET", ["clients"]) => {
            let users: HashMap<i64, User> = store.users().map_err(internal)?.into_iter().map(|u| (u.id, u)).collect();
            let avatars = store.avatars_updated().map_err(internal)?;
            let scope = scope("devices");
            let list: Vec<Value> = crate::clients::list(store)
                .map_err(internal)?
                .into_iter()
                .filter_map(|c| {
                    let u = users.get(&c.user_id).filter(|u| in_scope(&scope, u.domain()))?;
                    let mut v = json!(c);
                    v["email"] = json!(u.email);
                    v["userName"] = json!(u.name);
                    v["avatar"] = json!(avatars.get(&u.id));
                    Some(v)
                })
                .collect();
            Ok(json!({ "items": list, "connectedFor": crate::clients::CONNECTED_FOR }))
        }
        // Ask clients that allowed it to update to a version (fetched by
        // the client from Ondura's releases), or take the request back.
        ("POST", ["clients", "update"]) | ("POST", ["clients", "update", "cancel"]) => {
            let req: ClientUpdateBody = parse(body)?;
            let cancel = parts.len() == 3;
            let version = if cancel { String::new() } else { req.version.trim().trim_start_matches('v').to_string() };
            if !cancel && !crate::clients::valid_version(&version) {
                return Err(bad("invalid version"));
            }
            let all = crate::clients::list(store).map_err(internal)?;
            for d in &req.devices {
                let rows: Vec<_> = all.iter().filter(|c| &c.device == d).collect();
                if rows.is_empty() {
                    return Err(not_found());
                }
                for c in rows {
                    check_device_owner(store, access, c.user_id)?;
                }
            }
            let n = crate::clients::push(store, &req.devices, &version, &admin.email).map_err(internal)?;
            audit(if cancel { "client.update.cancel" } else { "client.update" }, &format!("{version} {}", req.devices.join(",")));
            Ok(json!({ "asked": n }))
        }
        ("GET", ["client-releases"]) => Ok(json!({ "versions": crate::updates::app_versions().await })),
        // Ask the computer's agent for its data again.
        ("POST", ["clients", "report"]) => {
            let req: DeviceBody = parse(body)?;
            check_device_owner(store, access, req.user_id)?;
            let managed = crate::agents::by_client(store).map_err(internal)?.remove(&(req.user_id, req.device_id)).ok_or_else(not_found)?;
            Ok(json!({ "asked": crate::agents::ask_report(&managed.id) }))
        }
        ("POST", ["clients", "remove"]) => {
            let req: DeviceBody = parse(body)?;
            check_device_owner(store, access, req.user_id)?;
            let n = if req.sign_out { sign_out_device(store, &req, &admin.email)? } else { 0 };
            store.remove_client(req.user_id, &req.device_id).map_err(internal)?;
            audit("client.remove", &req.device_id);
            Ok(json!({ "signedOut": n }))
        }
        ("GET", ["devices"]) => {
            let users: HashMap<i64, User> = store.users().map_err(internal)?.into_iter().map(|u| (u.id, u)).collect();
            let avatars = store.avatars_updated().map_err(internal)?;
            let scope = scope("devices");
            let list: Vec<Value> = store
                .devices(None)
                .map_err(internal)?
                .into_iter()
                .filter_map(|d| {
                    let u = users.get(&d.user_id).filter(|u| in_scope(&scope, u.domain()))?;
                    let mut v = json!(d);
                    v["user"] = json!(u.email);
                    v["userName"] = json!(u.name);
                    v["avatar"] = json!(avatars.get(&u.id));
                    Some(v)
                })
                .collect();
            Ok(json!(list))
        }
        // Sign a computer or phone out of the account: the app passwords it
        // signed in with stop working. Nothing on the device is touched.
        ("POST", ["clients" | "devices", "signout"]) => {
            let req: DeviceBody = parse(body)?;
            check_device_owner(store, access, req.user_id)?;
            // None: it signs in with the account's own password.
            let n = sign_out_device(store, &req, &admin.email)?;
            Ok(json!({ "signedOut": n }))
        }
        ("POST", ["devices", "block"]) => {
            let req: DeviceBody = parse(body)?;
            check_device_owner(store, access, req.user_id)?;
            let d = store.device(req.user_id, &req.device_id).map_err(internal)?.ok_or_else(not_found)?;
            store.set_blocked(req.user_id, &req.device_id, !d.blocked).map_err(internal)?;
            audit(if d.blocked { "device.unblock" } else { "device.block" }, &req.device_id);
            Ok(json!({ "blocked": !d.blocked }))
        }
        ("POST", ["devices", "remove"]) => {
            let req: DeviceBody = parse(body)?;
            check_device_owner(store, access, req.user_id)?;
            let n = if req.sign_out { sign_out_device(store, &req, &admin.email)? } else { 0 };
            store.remove_device(req.user_id, &req.device_id).map_err(internal)?;
            audit("device.remove", &req.device_id);
            Ok(json!({ "signedOut": n }))
        }

        ("GET", ["settings"]) => Ok(app.settings_json()),
        // Directory sync: try settings (not saved yet), or run now.
        ("POST", ["ldap", "test"]) => {
            let mut s: crate::dirsync::LdapSettings = parse(body)?;
            keep_ldap_password(&mut s, &app.ldap())?;
            s.enabled = true;
            s.validate().map_err(refused)?;
            let r = tokio::task::spawn_blocking(move || crate::dirsync::test(&s)).await.map_err(|e| internal(e.into()))?;
            Ok(match r {
                Ok((users, groups)) => json!({ "ok": true, "users": users, "groups": groups }),
                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
            })
        }
        ("POST", ["ldap", "sync"]) => {
            if !app.ldap().enabled {
                return Err(bad("Directory sync is off."));
            }
            let a = app.clone();
            let report = tokio::task::spawn_blocking(move || crate::dirsync::run(&a)).await.map_err(|e| internal(e.into()))?;
            Ok(json!(report))
        }
        // SCIM provisioning: on/off, and a new token (shown once).
        ("POST", ["scim"]) => {
            #[derive(Deserialize)]
            struct B {
                enabled: bool,
                #[serde(default)]
                new_token: bool,
            }
            let b: B = parse(body)?;
            let mut s = app.scim();
            s.enabled = b.enabled;
            let token = (b.new_token || s.token_hash.is_empty()).then(crate::scim::new_token);
            if let Some(t) = &token {
                s.token_hash = crate::scim::hash_token(t);
            }
            app.update_settings(&crate::app::SettingsOverrides { scim: Some(s), ..Default::default() }).map_err(internal)?;
            audit(if b.enabled { "scim.on" } else { "scim.off" }, if token.is_some() { "new token" } else { "" });
            Ok(json!({ "token": token, "settings": app.settings_json() }))
        }
        // Asks clamd for its version and has it scan the EICAR test file.
        ("POST", ["antivirus", "test"]) => {
            #[derive(Deserialize)]
            struct B {
                address: String,
            }
            let b: B = parse(body)?;
            let addr = b.address.trim().to_string();
            let r = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, Option<String>)> { Ok((crate::antivirus::version(&addr)?, crate::antivirus::scan(&addr, crate::antivirus::EICAR)?)) }).await.map_err(|e| internal(e.into()))?;
            match r {
                Ok((version, found)) => Ok(json!({ "ok": true, "version": version, "eicar": found })),
                Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("PATCH", ["settings"]) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Patch {
                activesync_provisioning: Option<bool>,
                activesync_require_password: Option<bool>,
                collab_enabled: Option<bool>,
                audit_retention_days: Option<u32>,
                mail_log_days: Option<u32>,
                brand_name: Option<String>,
                default_theme: Option<String>,
                default_accent: Option<String>,
                retention: Option<crate::retention::Retention>,
                oidc: Option<crate::oidc::OidcSettings>,
                saml: Option<crate::saml::SamlSettings>,
                ice: Option<crate::calls::IceSettings>,
                antivirus: Option<crate::antivirus::AntivirusSettings>,
                ldap: Option<crate::dirsync::LdapSettings>,
                spam: Option<crate::app::SpamOverrides>,
                share_links: Option<crate::cloud::LinkPolicy>,
                federation: Option<crate::federation::FederationSettings>,
                meet: Option<crate::chat::MeetSettings>,
                gifs: Option<crate::chat::GifSettings>,
            }
            let mut p: Patch = parse(body)?;
            if let Some(f) = p.federation.as_mut() {
                f.validate().map_err(refused)?;
                let own = app.store.local_domains().map_err(internal)?;
                if let Some(d) = f.trusted.iter().map(|t| &t.domain).chain(&f.blocked).find(|d| own.has(d)) {
                    return Err(bad(format!("{d} is a domain of this server.")));
                }
            }
            // Spam settings are a partial patch on top of the stored ones.
            let spam = match &p.spam {
                Some(patch) => {
                    let current = app.settings.read().unwrap_or_else(|e| e.into_inner()).spam.clone().unwrap_or_default();
                    let mut merged = current.merged(patch);
                    merged.validate().map_err(refused)?;
                    Some(merged)
                }
                None => None,
            };
            if let Some(l) = p.ldap.as_mut() {
                // An empty password keeps the stored one.
                keep_ldap_password(l, &app.ldap())?;
                l.validate().map_err(refused)?;
            }
            if let Some(a) = p.antivirus.as_mut() {
                a.address = a.address.trim().to_string();
                a.validate().map_err(refused)?;
            }
            if let Some(i) = p.ice.as_mut() {
                i.urls = i.urls.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
                // An empty password keeps the stored one.
                if i.credential.is_empty() {
                    i.credential = app.ice().credential;
                }
                i.validate().map_err(refused)?;
            }
            if let Some(o) = p.oidc.as_mut() {
                // An empty secret keeps the stored one, for the provider it
                // was entered for.
                if o.client_secret.trim().is_empty() {
                    let stored = app.oidc();
                    if !stored.client_secret.is_empty() && !o.issuer.trim().is_empty() && !same_place(&o.issuer, &stored.issuer) {
                        return Err(bad("Enter the client secret again: the provider's address changed."));
                    }
                    o.client_secret = stored.client_secret;
                }
                o.validate().map_err(refused)?;
            }
            if let Some(g) = p.gifs.as_mut() {
                // An empty key keeps the stored one; "-" removes it.
                if g.giphy_key.trim().is_empty() {
                    g.giphy_key = app.gifs().giphy_key;
                } else if g.giphy_key.trim() == "-" {
                    g.giphy_key.clear();
                }
                *g = g.clone().clean();
            }
            if let Some(l) = &p.share_links {
                l.validate().map_err(refused)?;
            }
            if let Some(sm) = p.saml.as_mut() {
                sm.validate().map_err(refused)?;
            }
            if let Some(r) = &p.retention {
                if [r.deleted_days, r.junk_days, r.mail_days, r.bin_days, r.version_days].iter().any(|d| *d > 36_500) {
                    return Err(bad("Keep mail and files for at most 36500 days."));
                }
                // A short limit for all mail is almost always a typo.
                if r.mail_days > 0 && r.mail_days < 30 {
                    return Err(bad("Mail in all folders is kept at least 30 days."));
                }
            }
            if p.audit_retention_days.is_some_and(|d| d > 3650) {
                return Err(bad("Keep audit entries for at most 3650 days."));
            }
            if let Some(n) = p.brand_name.as_mut() {
                *n = crate::branding::clean_name(n).map_err(refused)?;
            }
            if p.default_theme.as_deref().is_some_and(|v| !crate::branding::THEMES.contains(&v)) {
                return Err(bad("unknown theme"));
            }
            if p.default_accent.as_deref().is_some_and(|v| !crate::i18n::ACCENTS.contains(&v)) {
                return Err(bad("unknown accent colour"));
            }
            if p.mail_log_days.is_some_and(|d| d > 3650) {
                return Err(bad("Keep the mail traffic log for at most 3650 days."));
            }
            let patch = crate::app::SettingsOverrides {
                activesync_provisioning: p.activesync_provisioning,
                activesync_require_password: p.activesync_require_password,
                collab_enabled: p.collab_enabled,
                audit_retention_days: p.audit_retention_days,
                mail_log_days: p.mail_log_days,
                brand_name: p.brand_name,
                default_theme: p.default_theme,
                default_accent: p.default_accent,
                retention: p.retention,
                oidc: p.oidc,
                saml: p.saml,
                ice: p.ice,
                antivirus: p.antivirus,
                scim: None,
                ldap: p.ldap,
                spam,
                features: Default::default(),
                share_links: p.share_links,
                federation: p.federation,
                meet: p.meet.map(crate::chat::MeetSettings::clean),
                gifs: p.gifs,
            };
            // The client secret stays out of the audit log.
            let logged = match parse::<Value>(body) {
                Ok(mut v) => {
                    if let Some(o) = v.get_mut("oidc").and_then(|o| o.as_object_mut()) {
                        o.remove("clientSecret");
                    }
                    if let Some(o) = v.get_mut("ice").and_then(|o| o.as_object_mut()) {
                        o.remove("credential");
                    }
                    if let Some(o) = v.get_mut("ldap").and_then(|o| o.as_object_mut()) {
                        o.remove("bindPassword");
                    }
                    if let Some(o) = v.get_mut("gifs").and_then(|o| o.as_object_mut()) {
                        o.remove("giphyKey");
                    }
                    v.to_string()
                }
                Err(_) => String::new(),
            };
            audit("settings.change", &logged);
            app.update_settings(&patch).map_err(internal)?;
            Ok(app.settings_json())
        }
        ("GET", ["services"]) => Ok(crate::services::status_json(app)),
        ("GET", ["features"]) => Ok(crate::features::status_json(app)),
        // Switch features: `{"files": false, …}`; ids left out keep their state.
        ("PATCH", ["features"]) => {
            let changes: std::collections::BTreeMap<String, bool> = parse(body)?;
            crate::features::set(app, &changes).map_err(refused)?;
            audit("features.change", &serde_json::to_string(&changes).unwrap_or_default());
            Ok(crate::features::status_json(app))
        }
        // Back to the configuration file's values.
        ("POST", ["features", "reset"]) => {
            crate::features::reset(app).map_err(internal)?;
            audit("features.reset", "");
            Ok(crate::features::status_json(app))
        }
        ("POST", ["config", "reload"]) => {
            let report = app.reload_config().map_err(|e| bad(format!("{e:#}")))?;
            audit("config.reload", &serde_json::to_string(&report).unwrap_or_default());
            let mut v = crate::services::status_json(app);
            v["reload"] = serde_json::to_value(&report).map_err(|e| internal(e.into()))?;
            Ok(v)
        }
        ("POST", ["services", id, action]) => {
            let action = crate::services::Action::parse(action).ok_or_else(not_found)?;
            crate::services::control(app, id, action).map_err(refused)?;
            audit(&format!("service.{}", match action { crate::services::Action::Start => "start", crate::services::Action::Stop => "stop", crate::services::Action::Restart => "restart" }), id);
            Ok(crate::services::status_json(app))
        }
        ("POST", ["spam", "reset-learning"]) => {
            store.bayes_reset().map_err(internal)?;
            audit("spam.reset_learning", "");
            Ok(app.settings_json())
        }
        // ------------------------------------------------------ admin roles
        ("GET", ["roles"]) => {
            let list = store.admin_roles().map_err(internal)?;
            // Also the domains a role still names after they were removed:
            // the editor would leave them out otherwise, and saving the role
            // (a new member, say) would lift its limit.
            let mut domains = store.domains().map_err(internal)?;
            for d in list.iter().flat_map(|r| &r.domains) {
                if !domains.contains(d) {
                    domains.push(d.clone());
                }
            }
            Ok(json!({ "roles": list, "areas": roles::AREAS.iter().map(|(a, s)| json!({ "id": a, "domains": s })).collect::<Vec<_>>(), "domains": domains }))
        }
        ("POST", ["roles"]) | ("PUT", ["roles", _]) => {
            let mut r: Role = parse(body)?;
            r.id = match parts.get(1) {
                Some(id) => id.parse().map_err(|_| not_found())?,
                None => 0,
            };
            let created = r.id == 0;
            let r = store.save_admin_role(r).map_err(refused)?;
            let perms: Vec<String> = r.permissions.iter().map(|(a, l)| format!("{a}={l}")).collect();
            audit(
                if created { "admin-role.create" } else { "admin-role.update" },
                &format!("{}: {} · domains: {} · members: {}", r.name, perms.join(","), if r.domains.is_empty() { "all".into() } else { r.domains.join(",") }, r.members.join(",")),
            );
            Ok(json!(r))
        }
        ("DELETE", ["roles", id]) => {
            let id: i64 = id.parse().map_err(|_| not_found())?;
            let r = store.admin_roles().map_err(internal)?.into_iter().find(|r| r.id == id).ok_or_else(not_found)?;
            store.delete_admin_role(id).map_err(internal)?;
            audit("admin-role.delete", &r.name);
            Ok(json!({}))
        }
        ("GET", ["audit"]) => {
            let f = crate::audit::Filter::from_query(query);
            let list = store.audit_search(&f).map_err(internal)?;
            Ok(json!({ "entries": list, "actions": store.audit_actions().map_err(internal)? }))
        }
        ("GET", ["audit", "export.csv"]) => {
            let mut f = crate::audit::Filter::from_query(query);
            f.limit = 50_000;
            let list = store.audit_search(&f).map_err(internal)?;
            audit("audit.export", &list.len().to_string());
            Ok(json!({ "csv": crate::audit::to_csv(&list) }))
        }
        _ => Err(not_found()),
    }
}

/// Behind a reverse proxy: what the page needs to say how the certificate
/// for SMTP and IMAP, which don't go through the proxy, is set up.
fn proxy_hint(app: &Shared) -> Value {
    let cfg = &app.cfg;
    if !cfg.http.behind_proxy {
        return Value::Null;
    }
    let mut names = vec![cfg.hostname.clone()];
    for n in cfg.mail_hostname.iter().chain(cfg.http.apps.values()) {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    json!({
        "httpPort": cfg.http.http.first().map(|a| a.port()),
        "cert": cfg.tls.cert.as_ref().map(|p| p.display().to_string()),
        "key": cfg.tls.key.as_ref().map(|p| p.display().to_string()),
        "names": names,
        "mailHost": cfg.mail_host(),
    })
}

/// The ports the server needs open, from its listeners: incoming (what other
/// servers, mail programs and browsers reach) and outgoing. Listeners on the
/// loopback address need no rule. `key` names the purpose for the page.
fn firewall(app: &Shared) -> Vec<Value> {
    let cfg = &app.cfg;
    let mut out: Vec<Value> = Vec::new();
    let mut add = |dir: &str, proto: &str, port: u16, key: &str| {
        if !out.iter().any(|r| r["dir"] == dir && r["port"] == port && r["proto"] == proto) {
            out.push(json!({ "dir": dir, "proto": proto, "port": port, "key": key }));
        }
    };
    let public = |a: &std::net::SocketAddr| !a.ip().is_loopback();
    for (list, key) in [
        (&cfg.smtp.inbound, "fw_mx"),
        (&cfg.smtp.submission, "fw_submission"),
        (&cfg.smtp.submissions, "fw_submissions"),
        (&cfg.imap.imaps, "fw_imaps"),
        (&cfg.imap.imap, "fw_imap"),
        (&cfg.imap.pop3s, "fw_pop3s"),
        (&cfg.imap.pop3, "fw_pop3"),
        (&cfg.http.https, "fw_https"),
    ] {
        for a in list.iter().filter(|a| public(a)) {
            add("in", "TCP", a.port(), key);
        }
    }
    if cfg.http.behind_proxy {
        // The proxy takes HTTPS from the internet and passes it on.
        add("in", "TCP", 443, "fw_https_proxy");
        for a in cfg.http.http.iter() {
            add("proxy", "TCP", a.port(), "fw_http_proxy");
        }
    } else {
        for a in cfg.http.http.iter().filter(|a| public(a)) {
            add("in", "TCP", a.port(), "fw_http");
        }
    }
    match cfg.smtp.relay.as_deref().and_then(|r| r.rsplit_once(':')).and_then(|(_, p)| p.parse::<u16>().ok()) {
        Some(port) => add("out", "TCP", port, "fw_out_relay"),
        None => add("out", "TCP", 25, "fw_out_smtp"),
    }
    add("out", "TCP/UDP", 53, "fw_out_dns");
    add("out", "TCP", 443, "fw_out_https");
    out
}

/// How many messages of the queue the page shows, the oldest first.
const MAX_QUEUE_SHOWN: usize = 2000;

/// Whether a queued message's sender or a recipient is in `scope`.
fn queued_in_scope(scope: &Option<Vec<String>>, m: &crate::store::QueuedMessage) -> bool {
    in_scope(scope, domain_of(&m.sender)) || m.recipients.iter().any(|r| in_scope(scope, domain_of(r)))
}

/// Whether two server addresses are the same place.
fn same_place(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/').eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

/// A directory password left empty keeps the stored one, as long as it goes
/// to the server it was entered for. With another address it has to be
/// entered again: otherwise "test" or "save" with a server of one's own
/// would hand over the stored password.
fn keep_ldap_password(new: &mut crate::dirsync::LdapSettings, stored: &crate::dirsync::LdapSettings) -> Result<(), (StatusCode, String)> {
    if !new.bind_password.is_empty() {
        return Ok(());
    }
    if !stored.bind_password.is_empty() && !new.url.trim().is_empty() && !same_place(&new.url, &stored.url) {
        return Err(bad("Enter the password again: the directory server's address changed."));
    }
    new.bind_password = stored.bind_password.clone();
    Ok(())
}

fn check_queued(store: &crate::store::Store, access: &Access, id: i64) -> Result<(), (StatusCode, String)> {
    let m = store.queued(id).map_err(internal)?.ok_or_else(not_found)?;
    if queued_in_scope(&access.domains("queue", Level::Edit), &m) { Ok(()) } else { Err(forbidden()) }
}

fn check_device_owner(store: &crate::store::Store, access: &Access, user_id: i64) -> Result<(), (StatusCode, String)> {
    let u = store.user(user_id).map_err(internal)?.ok_or_else(not_found)?;
    if access.domain_ok("devices", Level::Edit, u.domain()) && (access.org || !is_any_admin(store, &u)) { Ok(()) } else { Err(forbidden()) }
}

pub(crate) fn urldecode(s: &str) -> String {
    crate::http::percent_decode(s, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn req(app: &Shared, method: &str, path: &str, cookie: Option<&str>, body: Value) -> (StatusCode, Value, Option<String>) {
        let mut r = Request::builder().method(method).uri(path).header("X-Ondura-Admin", "1").header("Content-Type", "application/json");
        if let Some(c) = cookie {
            r = r.header("Cookie", c);
        }
        let resp = crate::http::router(app.clone()).oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = resp.status();
        let cookie = resp.headers().get("set-cookie").map(|c| c.to_str().unwrap().split(';').next().unwrap().to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), cookie)
    }

    /// Sign an administrator in. They all need two-step sign-in, so it is
    /// turned on for the account and the code sent along.
    async fn sign_in(app: &Shared, email: &str, password: &str) -> (StatusCode, Value, Option<String>) {
        let user = app.store.user_for_login(email).unwrap().unwrap();
        let _ = app.store.totp_disable(user.id);
        let key = crate::totp::base32_decode(&app.store.totp_begin(user.id).unwrap()).unwrap();
        let step = crate::store::now() / 30;
        app.store.totp_enable(user.id, &format!("{:06}", crate::totp::code_at(&key, step))).unwrap();
        let code = format!("{:06}", crate::totp::code_at(&key, step + 1));
        req(app, "POST", "/admin/api/login", None, json!({ "email": email, "password": password, "code": code })).await
    }

    #[tokio::test]
    async fn administrators_need_two_step_sign_in() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        // Without a second step: not into the Admin Center, and mail apps
        // take app passwords only.
        let (s, v, _) = req(&app, "POST", "/admin/api/login", None, json!({ "email": "niklas@example.com", "password": "secret" })).await;
        assert_eq!((s, v["code"].clone()), (StatusCode::FORBIDDEN, json!("needsTwoStep")));
        assert!(app.store.must_set_up_two_step(user.id).unwrap());
        assert!(matches!(crate::auth::login_app(&app.store, "niklas@example.com", "secret", None), Err(crate::auth::LoginError::AppPasswordNeeded)));
        // A session from before the rule doesn't get in either.
        let admin_origin = crate::store::SessionOrigin { kind: crate::store::ADMIN_SESSION.into(), ..Default::default() };
        let old = app.store.create_session_from(user.id, 3600, &admin_origin).unwrap();
        let (s, _, _) = req(&app, "GET", "/admin/api/me", Some(&format!("{COOKIE}={old}")), Value::Null).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "GET", "/admin/api/me", cookie.as_deref(), Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        // The same session is in again now that the second step is set up,
        // but a session of the web app (single sign-on, two weeks) never is,
        // and the Admin Center's doesn't open the web app.
        let (s, _, _) = req(&app, "GET", "/admin/api/me", Some(&format!("{COOKIE}={old}")), Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let web = app.store.create_session_from(user.id, 3600, &crate::store::SessionOrigin { kind: "web".into(), ..Default::default() }).unwrap();
        let (s, _, _) = req(&app, "GET", "/admin/api/me", Some(&format!("{COOKIE}={web}")), Value::Null).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let cookie_of = |t: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::COOKIE, HeaderValue::from_str(&format!("ondura_webmail={t}")).unwrap());
            h
        };
        assert!(crate::webmail::session_user(&app, &cookie_of(&web)).unwrap().is_some());
        assert!(crate::webmail::session_user(&app, &cookie_of(&old)).unwrap().is_none());
        // Someone who is no administrator is left alone.
        let anna = app.store.create_user("anna@example.com", "Anna", "pw-anna", "user").unwrap();
        assert!(!app.store.must_set_up_two_step(anna.id).unwrap());
    }

    #[tokio::test]
    async fn limited_admins_leave_the_addresses_of_admins_alone() {
        let (app, niklas) = crate::app::App::test();
        let s = &app.store;
        s.update_user(niklas.id, None, None, Some(true), None).unwrap();
        s.add_alias("chef@example.com", niklas.id).unwrap();
        s.add_alias("@example.com", niklas.id).unwrap();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        s.add_alias("info@example.com", anna.id).unwrap();
        s.create_user("ben@example.com", "Ben", "pw-ben", "user").unwrap();
        let permissions = [("mailboxes".to_string(), "edit".to_string()), ("aliases".into(), "edit".into())].into();
        s.save_admin_role(roles::Role { name: "Helpdesk".into(), permissions, members: vec!["ben@example.com".into()], ..Default::default() }).unwrap();
        let (st, _, cookie) = sign_in(&app, "ben@example.com", "pw-ben").await;
        assert_eq!(st, StatusCode::OK);
        let helpdesk = cookie.as_deref();
        // Neither to another mailbox nor away.
        for address in ["chef@example.com", "Chef@Example.com ", "@example.com"] {
            let (st, _, _) = req(&app, "POST", "/admin/api/aliases", helpdesk, json!({ "address": address, "mailboxId": anna.id })).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{address}");
            let (st, _, _) = req(&app, "DELETE", &format!("/admin/api/aliases/{}", address.trim().replace('@', "%40")), helpdesk, Value::Null).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{address}");
        }
        // (In no fixed order: PostgreSQL sorts by the database's collation.)
        let mut left = s.aliases_of(niklas.id).unwrap();
        left.sort();
        assert_eq!(left, ["@example.com", "chef@example.com"]);
        // Those of other people as before.
        let carla = s.create_user("carla@example.com", "Carla", "pw", "user").unwrap();
        let (st, _, _) = req(&app, "POST", "/admin/api/aliases", helpdesk, json!({ "address": "info@example.com", "mailboxId": carla.id })).await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = req(&app, "DELETE", "/admin/api/aliases/info%40example.com", helpdesk, Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        // An organization admin may.
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let (st, _, _) = req(&app, "POST", "/admin/api/aliases", cookie.as_deref(), json!({ "address": "chef@example.com", "mailboxId": carla.id })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(s.aliases_of(carla.id).unwrap(), ["chef@example.com"]);
    }

    #[tokio::test]
    async fn looking_at_ediscovery_reads_no_mail() {
        let (app, niklas) = crate::app::App::test();
        let s = &app.store;
        let inbox = s.folder_by_role(niklas.id, "inbox").unwrap().unwrap();
        let mime = b"From: a@other.org\r\nTo: niklas@example.com\r\nSubject: Gehalt\r\n\r\nVertraulich\r\n";
        s.insert_mail(crate::store::NewMail { user_id: niklas.id, folder_id: inbox.id, mime, flags: 0, received: crate::store::now(), writer: "" }).unwrap();
        s.create_user("ben@example.com", "Ben", "pw-ben", "user").unwrap();
        let role = |level: &str| roles::Role { name: "R".into(), permissions: [("ediscovery".to_string(), level.to_string())].into(), members: vec!["ben@example.com".into()], ..Default::default() };
        let id = s.save_admin_role(role("view")).unwrap().id;
        let (st, _, cookie) = sign_in(&app, "ben@example.com", "pw-ben").await;
        assert_eq!(st, StatusCode::OK);
        let q = "q=%7B%22words%22%3A%22gehalt%22%7D";
        let all = [format!("/admin/api/ediscovery/export.mbox?{q}"), format!("/admin/api/ediscovery/export.csv?{q}"), "/admin/api/ediscovery/item/m1.eml".to_string()];
        for path in &all {
            let (st, _, _) = req(&app, "GET", path, cookie.as_deref(), Value::Null).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{path}");
        }
        s.save_admin_role(roles::Role { id, ..role("edit") }).unwrap();
        let (st, _, _) = req(&app, "GET", &all[0], cookie.as_deref(), Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        // The role editor shows a role's domain also when it was removed.
        s.add_domain("old.example").unwrap();
        s.save_admin_role(roles::Role { name: "Old".into(), domains: vec!["old.example".into()], ..Default::default() }).unwrap();
        s.remove_domain("old.example").unwrap();
        s.update_user(niklas.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let (_, v, _) = req(&app, "GET", "/admin/api/roles", cookie.as_deref(), Value::Null).await;
        assert_eq!(v["domains"], json!(["example.com", "old.example"]));
    }

    #[tokio::test]
    async fn admin_sign_in_needs_the_code_and_admins_can_reset_it() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let secret = app.store.totp_begin(user.id).unwrap();
        let key = crate::totp::base32_decode(&secret).unwrap();
        let step = crate::store::now() / 30;
        app.store.totp_enable(user.id, &format!("{:06}", crate::totp::code_at(&key, step))).unwrap();
        let (s, v, _) = req(&app, "POST", "/admin/api/login", None, json!({ "email": "niklas@example.com", "password": "secret" })).await;
        assert_eq!((s, v["mfa"].clone()), (StatusCode::UNAUTHORIZED, json!(true)));
        let code = format!("{:06}", crate::totp::code_at(&key, step + 1));
        let (s, _, cookie) = req(&app, "POST", "/admin/api/login", None, json!({ "email": "niklas@example.com", "password": "secret", "code": code })).await;
        assert_eq!(s, StatusCode::OK);
        let c = cookie.unwrap();
        // Another account's two-step sign-in is shown and can be reset.
        let s2 = app.store.totp_begin(anna.id).unwrap();
        let k2 = crate::totp::base32_decode(&s2).unwrap();
        app.store.totp_enable(anna.id, &format!("{:06}", crate::totp::code_at(&k2, step))).unwrap();
        let (_, v, _) = req(&app, "GET", &format!("/admin/api/mailboxes/{}", anna.id), Some(&c), json!(null)).await;
        assert_eq!(v["twoStep"], true);
        let (s, _, _) = req(&app, "POST", &format!("/admin/api/mailboxes/{}/2fa/reset", anna.id), Some(&c), json!({})).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!app.store.totp_enabled(anna.id).unwrap());
    }

    #[tokio::test]
    async fn spam_settings_can_be_changed() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let c = cookie.unwrap();
        let (_, v, _) = req(&app, "GET", "/admin/api/settings", Some(&c), json!(null)).await;
        assert_eq!(v["editable"]["spam"]["junkScore"], 5.0);
        assert_eq!(v["editable"]["spam"]["greylisting"], "suspicious");
        // A stronger detection, a quarantine and our own blocklist.
        let (s, v, _) = req(&app, "PATCH", "/admin/api/settings", Some(&c), json!({ "spam": { "junkScore": 3.5, "quarantineScore": 9, "dnsbl": [" Bl.Example.ORG. ", ""], "greylisting": "off" } })).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["editable"]["spam"]["junkScore"], 3.5);
        assert_eq!(v["editable"]["spam"]["dnsbl"], json!(["bl.example.org"]));
        let eff = app.spam();
        assert_eq!((eff.junk_score, eff.quarantine_score, eff.greylisting), (Some(3.5), Some(9.0), crate::config::Greylisting::Off));
        // A later patch keeps what it doesn't name; 0 turns the quarantine off.
        req(&app, "PATCH", "/admin/api/settings", Some(&c), json!({ "spam": { "quarantineScore": 0 } })).await;
        let eff = app.spam();
        assert_eq!((eff.junk_score, eff.quarantine_score, eff.dnsbl.len()), (Some(3.5), None, 1));
        // Nonsense is refused and changes nothing.
        for bad in [json!({ "junkScore": 0.2 }), json!({ "rejectScore": 2 }), json!({ "dnsbl": ["not a zone"] }), json!({ "greylistDelay": 5 })] {
            let (s, _, _) = req(&app, "PATCH", "/admin/api/settings", Some(&c), json!({ "spam": bad })).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(app.spam().junk_score, Some(3.5));
        // Learned data can be reset.
        app.store.bayes_learn(b"Subject: cheap pills\r\n\r\nbuy now", crate::antispam::bayes::Kind::Spam).unwrap();
        assert_eq!(app.store.bayes_counts().unwrap(), (1, 0));
        let (s, v, _) = req(&app, "POST", "/admin/api/spam/reset-learning", Some(&c), json!({})).await;
        assert_eq!((s, v["editable"]["spam"]["bayesSpam"].clone()), (StatusCode::OK, json!(0)));
    }

    #[tokio::test]
    async fn delegated_admin_roles() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let org = cookie.unwrap();
        let org = Some(org.as_str());
        req(&app, "POST", "/admin/api/domains", org, json!({ "name": "other.org" })).await;
        let anna = app.store.create_user("anna@example.com", "Anna", "pw-anna", "user").unwrap();
        app.store.create_user("max@other.org", "Max", "pw", "user").unwrap();
        // Without a role Anna can't sign in to the Admin Center.
        let (s, _, _) = req(&app, "POST", "/admin/api/login", None, json!({ "email": "anna@example.com", "password": "pw-anna" })).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, role, _) = req(&app, "POST", "/admin/api/roles", org, json!({ "name": "Other helpdesk", "domains": ["other.org"], "members": ["anna@example.com"], "permissions": { "mailboxes": "edit", "traffic": "view", "spam": "edit" } })).await;
        assert_eq!(s, StatusCode::OK, "{role}");
        assert!(role["permissions"].get("spam").is_none());

        let (s, _, cookie) = sign_in(&app, "anna@example.com", "pw-anna").await;
        assert_eq!(s, StatusCode::OK);
        let c = cookie.unwrap();
        let c = Some(c.as_str());
        let (_, me, _) = req(&app, "GET", "/admin/api/me", c, Value::Null).await;
        assert_eq!(me["access"]["orgAdmin"], json!(false));
        assert_eq!(me["access"]["areas"]["traffic"], json!("view"));
        assert_eq!(me["access"]["domains"], json!(["other.org"]));
        // Only her domain's mailboxes.
        let (_, list, _) = req(&app, "GET", "/admin/api/mailboxes", c, Value::Null).await;
        let emails: Vec<&str> = list.as_array().unwrap().iter().map(|m| m["email"].as_str().unwrap()).collect();
        assert_eq!(emails, vec!["max@other.org"]);
        let (s, _, _) = req(&app, "POST", "/admin/api/mailboxes", c, json!({ "email": "eva@other.org", "name": "Eva" })).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "POST", "/admin/api/mailboxes", c, json!({ "email": "eva@example.com", "name": "Eva" })).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "POST", "/admin/api/mailboxes", c, json!({ "email": "boss@other.org", "name": "Boss", "isAdmin": true })).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", &format!("/admin/api/mailboxes/{}", anna.id), c, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        // Read only, other areas, whole-server areas and roles: no.
        let (s, _, _) = req(&app, "GET", "/admin/api/mailflow/log", c, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "GET", "/admin/api/groups", c, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", "/admin/api/settings", c, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", "/admin/api/roles", c, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "POST", "/admin/api/domains", c, json!({ "name": "third.org" })).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        // The role taken away: signed out of the Admin Center.
        let id = role["id"].as_i64().unwrap();
        req(&app, "DELETE", &format!("/admin/api/roles/{id}"), org, Value::Null).await;
        let (s, _, _) = req(&app, "GET", "/admin/api/me", c, Value::Null).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_queue_lists_what_waits() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let org = cookie.unwrap();
        let org = Some(org.as_str());
        req(&app, "POST", "/admin/api/domains", org, json!({ "name": "other.org" })).await;
        app.store.create_user("anna@example.com", "Anna", "pw-anna", "user").unwrap();
        let raw = |n: usize| format!("Subject: Nr. {n}\r\n\r\n{}", "x".repeat(100_000 * n)).into_bytes();
        let ids: Vec<i64> = [("niklas@example.com", "a@far.example"), ("max@other.org", "b@far.example"), ("c@far.example", "max@other.org")]
            .into_iter()
            .enumerate()
            .map(|(n, (from, to))| app.store.enqueue(from, &[to.to_string()], &raw(n)).unwrap())
            .collect();
        app.store.start_attempt(ids[1], |_| 60).unwrap();
        app.store.defer(ids[1], &["b@far.example".into()], 1, "not now").unwrap();
        let (_, v, _) = req(&app, "GET", "/admin/api/overview", org, Value::Null).await;
        assert_eq!((v["queue"].as_i64(), v["queueDeferred"].as_i64()), (Some(3), Some(1)));
        let (_, v, _) = req(&app, "GET", "/admin/api/queue", org, Value::Null).await;
        let listed: Vec<_> = v.as_array().unwrap().iter().map(|m| (m["id"].as_i64().unwrap(), m["subject"].as_str().unwrap().to_string(), m["size"].as_u64().unwrap() as usize)).collect();
        assert_eq!(listed, (0..3).map(|n| (ids[n], format!("Nr. {n}"), raw(n).len())).collect::<Vec<_>>());
        assert_eq!((v[1]["lastError"].as_str(), v[1]["attempts"].as_i64()), (Some("not now"), Some(1)));
        // Whoever looks after one domain sees and changes only its mail.
        let (s, role, _) = req(&app, "POST", "/admin/api/roles", org, json!({ "name": "Other", "domains": ["other.org"], "members": ["anna@example.com"], "permissions": { "queue": "edit" } })).await;
        assert_eq!(s, StatusCode::OK, "{role}");
        let (_, _, cookie) = sign_in(&app, "anna@example.com", "pw-anna").await;
        let anna = cookie.unwrap();
        let anna = Some(anna.as_str());
        let (_, v, _) = req(&app, "GET", "/admin/api/queue", anna, Value::Null).await;
        assert_eq!(v.as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()).collect::<Vec<_>>(), ids[1..]);
        for (id, code) in [(ids[0], StatusCode::FORBIDDEN), (ids[2], StatusCode::OK), (ids[2], StatusCode::NOT_FOUND)] {
            assert_eq!(req(&app, "DELETE", &format!("/admin/api/queue/{id}"), anna, Value::Null).await.0, code);
        }
        assert_eq!(app.store.queue().unwrap().len(), 2);
    }

    /// Held mail is someone's mail: a role that only looks at mailboxes
    /// doesn't read it, and no role reads an administrator's.
    #[tokio::test]
    async fn held_mail_is_for_those_who_may_change_the_mailbox() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let org = cookie.unwrap();
        let org = Some(org.as_str());
        let max = app.store.create_user("max@example.com", "Max", "pw-max-123", "user").unwrap();
        for (who, level) in [("look@example.com", "view"), ("desk@example.com", "edit")] {
            app.store.create_user(who, who, "pw-role-123", "user").unwrap();
            let (s, _, _) = req(&app, "POST", "/admin/api/roles", org, json!({ "name": who, "members": [who], "permissions": { "mailboxes": level } })).await;
            assert_eq!(s, StatusCode::OK);
        }
        let (_, _, cookie) = sign_in(&app, "look@example.com", "pw-role-123").await;
        let look = cookie.unwrap();
        let look = Some(look.as_str());
        let (_, _, cookie) = sign_in(&app, "desk@example.com", "pw-role-123").await;
        let desk = cookie.unwrap();
        let desk = Some(desk.as_str());
        let held = |id: i64| format!("/admin/api/mailboxes/{id}/held");
        // Looking: the mailbox and how much is held, not what.
        let (s, _, _) = req(&app, "GET", &format!("/admin/api/mailboxes/{}/compliance", max.id), look, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "GET", &held(max.id), look, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", &format!("{}/export.mbox", held(max.id)), look, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        // Changing: yes, but never an administrator's.
        let (s, _, _) = req(&app, "GET", &held(max.id), desk, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "GET", &format!("{}/export.mbox", held(max.id)), desk, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _, _) = req(&app, "GET", &held(user.id), desk, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", &format!("{}/export.mbox", held(user.id)), desk, Value::Null).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = req(&app, "GET", &held(user.id), org, Value::Null).await;
        assert_eq!(s, StatusCode::OK);
    }

    /// A stored password or secret is used on for the server it was entered
    /// for; pointing the settings (or "test") at another one asks for it
    /// again instead of sending it there.
    #[tokio::test]
    async fn stored_secrets_stay_with_their_server() {
        let (app, user) = crate::app::App::test();
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (_, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        let c = cookie.unwrap();
        let c = Some(c.as_str());
        let ldap = |url: &str, pw: &str| json!({ "ldap": { "enabled": false, "url": url, "bindDn": "cn=sync,dc=example,dc=com", "bindPassword": pw, "baseDn": "dc=example,dc=com" } });
        let (s, b, _) = req(&app, "PATCH", "/admin/api/settings", c, ldap("ldaps://dc.example.com", "directory-pw")).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        // Same server, other things changed: the password stays.
        let (s, _, _) = req(&app, "PATCH", "/admin/api/settings", c, ldap("LDAPS://dc.example.com/", "")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(app.ldap().bind_password, "directory-pw");
        // Another server: not without entering it again, for saving and for trying out.
        let (s, b, _) = req(&app, "PATCH", "/admin/api/settings", c, ldap("ldap://collector.example.net", "")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
        let (s, _, _) = req(&app, "POST", "/admin/api/ldap/test", c, ldap("ldap://127.0.0.1:1", "")["ldap"].clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(same_place(&app.ldap().url, "ldaps://dc.example.com"), "{}", app.ldap().url);
        let (s, _, _) = req(&app, "PATCH", "/admin/api/settings", c, ldap("ldap://new.example.com", "new-pw")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(app.ldap().bind_password, "new-pw");

        let oidc = |issuer: &str, secret: &str| json!({ "oidc": { "enabled": false, "issuer": issuer, "clientId": "ondura", "clientSecret": secret } });
        let (s, b, _) = req(&app, "PATCH", "/admin/api/settings", c, oidc("https://login.example.com", "client-secret")).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let (s, _, _) = req(&app, "PATCH", "/admin/api/settings", c, oidc("https://login.example.com/", "")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(app.oidc().client_secret, "client-secret");
        let (s, _, _) = req(&app, "PATCH", "/admin/api/settings", c, oidc("https://collector.example.net", "")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(app.oidc().issuer, "https://login.example.com");
    }

    #[tokio::test]
    async fn admin_api() {
        let (app, user) = crate::app::App::test();
        let (s, _, _) = req(&app, "POST", "/admin/api/login", None, json!({ "email": "niklas@example.com", "password": "secret" })).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        app.store.update_user(user.id, None, None, Some(true), None).unwrap();
        let (s, _, cookie) = sign_in(&app, "niklas@example.com", "secret").await;
        assert_eq!(s, StatusCode::OK);
        let c = cookie.unwrap();
        let (_, v, _) = req(&app, "POST", "/admin/api/mailboxes", Some(&c), json!({ "email": "anna@example.com", "name": "Anna" })).await;
        assert_eq!(v["email"], "anna@example.com");
        assert!(v["password"].as_str().unwrap().len() >= 12);
        let id = v["id"].as_i64().unwrap();
        let (s, _, _) = req(&app, "POST", "/admin/api/aliases", Some(&c), json!({ "address": "info@example.com", "mailboxId": id })).await;
        assert_eq!(s, StatusCode::OK);
        // A team group: its own mailbox and library, the members given access.
        let (s, g, _) = req(&app, "POST", "/admin/api/groups", Some(&c), json!({ "address": "projekt@example.com", "name": "Projekt", "kind": "team", "who": "anyone", "members": ["anna@example.com"] })).await;
        assert_eq!(s, StatusCode::OK, "{g}");
        let mb = g["mailboxId"].as_i64().unwrap();
        assert!(app.store.permissions().unwrap().iter().any(|(o, gr, full, send)| *o == mb && *gr == id && *full && *send));
        let lib = g["libraryId"].as_i64().unwrap();
        assert!(app.store.drive_members(lib).unwrap().iter().any(|m| m.user_id == id));
        let (s, _, _) = req(&app, "POST", &format!("/admin/api/groups/{}", g["id"]), Some(&c), json!({ "name": "Projekt", "who": "org", "members": [] })).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!app.store.permissions().unwrap().iter().any(|(o, gr, _, _)| *o == mb && *gr == id));
        let (s, _, _) = req(&app, "POST", "/admin/api/groups", Some(&c), json!({ "address": "liste@example.com", "name": "Liste", "kind": "list", "members": ["x@other.org"] })).await;
        assert_eq!(s, StatusCode::OK);
        let (_, all, _) = req(&app, "GET", "/admin/api/groups", Some(&c), Value::Null).await;
        assert_eq!(all.as_array().unwrap().len(), 2);
        // Quarantine: listed, released into the inbox, deleted.
        let q1 = app.store.quarantine_add(id, b"From: x@spam.example\r\nSubject: Gewinn\r\n\r\nx", "spam 11.0").unwrap();
        let q2 = app.store.quarantine_add(id, b"From: y@spam.example\r\nSubject: Noch einer\r\n\r\nx", "rule Sperre").unwrap();
        let (_, v, _) = req(&app, "GET", "/admin/api/quarantine?q=gewinn", Some(&c), Value::Null).await;
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        let (s, _, _) = req(&app, "POST", &format!("/admin/api/quarantine/{q1}/release"), Some(&c), Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        let inbox = app.store.folder_by_role(id, "inbox").unwrap().unwrap();
        assert!(app.store.items(inbox.id, 0, 10).unwrap().iter().any(|i| i.subject == "Gewinn"));
        let (s, _, _) = req(&app, "DELETE", &format!("/admin/api/quarantine/{q2}"), Some(&c), Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(app.store.quarantine_count(id).unwrap(), 0);
        let (_, v, _) = req(&app, "GET", &format!("/admin/api/mailboxes/{id}"), Some(&c), Value::Null).await;
        assert_eq!(v["aliases"][0], "info@example.com");
        assert!(v["folders"].as_array().unwrap().len() >= 10);
        // The released mail counts, as it does in the list.
        assert_eq!(v["items"], 1);
        assert!(v["used"].as_i64().unwrap() > 0);
        let (_, all, _) = req(&app, "GET", "/admin/api/mailboxes", Some(&c), Value::Null).await;
        let listed = all.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap();
        assert_eq!((&listed["items"], &listed["used"]), (&v["items"], &v["used"]));
        let (_, v, _) = req(&app, "GET", "/admin/api/domains", Some(&c), Value::Null).await;
        assert_eq!(v["domains"][0]["name"], "example.com");
        let (_, v, _) = req(&app, "GET", "/admin/api/overview", Some(&c), Value::Null).await;
        assert_eq!(v["mailboxes"], 2);
        assert_eq!(v["files"], json!({ "drive": 0, "sites": 0 }));
        std::fs::create_dir_all(&app.cfg.data_dir).unwrap();
        let (_, v, _) = req(&app, "GET", "/admin/api/system", Some(&c), Value::Null).await;
        assert_eq!(v["disks"][0]["id"], "data");
        assert!(v["disks"][0]["total"].as_u64() > v["disks"][0]["free"].as_u64());
        let (s, _, _) = req(&app, "DELETE", &format!("/admin/api/mailboxes/{}", user.id), Some(&c), Value::Null).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _, _) = req(&app, "GET", "/admin/api/overview", None, Value::Null).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
}
