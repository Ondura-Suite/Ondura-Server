//! Nextcloud-compatible surface so the official Nextcloud mobile/desktop clients
//! can connect to the Ondura cloud and, in particular, auto-upload photos.
//!
//! It exposes just enough of the Nextcloud protocol on top of the cloud storage
//! ([`crate::cloud`]): `status.php` for discovery, Login Flow v2 to obtain an app
//! password, a slice of the OCS API (capabilities and user), and a WebDAV
//! endpoint mapped onto each user's personal drive — including chunked uploads
//! for large media. The file access is gated behind the Files feature.
//!
//! The Nextcloud Notes API ([`notes`]) lets the Nextcloud Notes apps work
//! with the personal notes; it is there while the Notes feature is on.
//! Discovery, the login flow and OCS serve both and are there while either
//! feature is on.

use std::io::Write as _;
use std::path::PathBuf;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::Shared;
use crate::cloud::Item;
use crate::db::{params, OptionalExtension};
use crate::login_flows::{self, Grant};
use crate::store::{now, Store};
use crate::store::User;
use crate::webmail::drive_api::ensure_nothing_closed;

pub mod notes;
mod preview;
mod search;
mod shares;
mod trashbin;
mod versions;

/// Most app passwords one account keeps.
const MAX_APP_PASSWORDS: i64 = 100;
const DAV_FILES: &str = "/remote.php/dav/files/";
const DAV_UPLOADS: &str = "/remote.php/dav/uploads/";
const DAV_WEBDAV: &str = "/remote.php/webdav";
const DAV_TRASHBIN: &str = "/remote.php/dav/trashbin/";
const DAV_VERSIONS: &str = "/remote.php/dav/versions/";
/// Base of the Nextcloud Notes API.
pub const NOTES_API: &str = "/index.php/apps/notes/api/";
const AVATAR: &str = "/index.php/avatar/";

/// Whether a request path belongs to the Nextcloud-compatible surface.
pub fn claims(p: &str) -> bool {
    p == "/status.php"
        || p.starts_with("/remote.php")
        || p.starts_with("/ocs/")
        || p.starts_with("/index.php/login")
        || p.starts_with(NOTES_API)
        || p.starts_with(AVATAR)
        || preview::is_preview_path(p)
}

fn token() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    hex::encode(bytes)
}

// ---------------------------------------------------------------- storage

impl Store {
    /// Issue an app password (a long-lived token the Nextcloud client uses for
    /// Basic auth); returns the token.
    pub fn create_app_password(&self, user_id: i64, name: &str) -> anyhow::Result<String> {
        let t = token();
        self.db().execute(
            "INSERT INTO app_passwords (token, user_id, name, created, last_used) VALUES (?1, ?2, ?3, ?4, 0)",
            params![crate::store::kept_token(&t), user_id, name, now()],
        )?;
        self.trim_app_passwords(user_id)?;
        Ok(t)
    }

    /// An account keeps its `MAX_APP_PASSWORDS` most recently used app
    /// passwords: apps that sign in with the account password get a new one
    /// every time, and nothing else would ever remove those.
    fn trim_app_passwords(&self, user_id: i64) -> anyhow::Result<()> {
        self.db().execute(
            "DELETE FROM app_passwords WHERE user_id = ?1 AND token NOT IN (SELECT token FROM app_passwords WHERE user_id = ?1 ORDER BY CASE WHEN last_used > created THEN last_used ELSE created END DESC, token LIMIT ?2)",
            params![user_id, MAX_APP_PASSWORDS],
        )?;
        Ok(())
    }

    /// An app password for mail and sync apps, named by the person (e.g. the
    /// device). Sixteen letters, shown once in four groups; stored without the
    /// spaces.
    pub fn create_mail_app_password(&self, user_id: i64, name: &str) -> anyhow::Result<String> {
        const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
        // Bytes at or above the largest multiple of 26 are drawn again, so
        // every letter is equally likely.
        let mut pw = String::with_capacity(16);
        while pw.len() < 16 {
            let mut raw = [0u8; 32];
            rand::fill(&mut raw);
            pw.extend(raw.iter().filter(|b| **b < 234).map(|b| LETTERS[*b as usize % LETTERS.len()] as char).take(16 - pw.len()));
        }
        let name = name.trim();
        let name = if name.is_empty() { "App" } else { name };
        self.db().execute(
            "INSERT INTO app_passwords (token, user_id, name, created, last_used) VALUES (?1, ?2, ?3, ?4, 0)",
            params![crate::store::kept_token(&pw), user_id, name.chars().take(80).collect::<String>(), now()],
        )?;
        self.trim_app_passwords(user_id)?;
        Ok(format!("{} {} {} {}", &pw[..4], &pw[4..8], &pw[8..12], &pw[12..]))
    }

    /// The account's app passwords: `(id, name, created, last_used)`. The id
    /// is derived from the password, which itself isn't shown again.
    pub fn app_passwords(&self, user_id: i64) -> anyhow::Result<Vec<(String, String, i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT token, name, created, last_used FROM app_passwords WHERE user_id = ?1 ORDER BY created")?;
        st.query_map([user_id], |r| {
            let t: String = r.get(0)?;
            Ok((crate::store::kept_id(&t, 12), r.get(1)?, r.get(2)?, r.get(3)?))
        })
    }

    pub fn delete_app_password(&self, user_id: i64, id: &str) -> anyhow::Result<bool> {
        let tokens: Vec<String> = {
            let db = self.db();
            let st = db.prepare("SELECT token FROM app_passwords WHERE user_id = ?1")?;
            st.query_map([user_id], |r| r.get(0))?
        };
        let Some(t) = tokens.iter().find(|t| crate::store::kept_id(t, 12) == id) else { return Ok(false) };
        self.db().execute("DELETE FROM app_passwords WHERE token = ?1 AND user_id = ?2", params![t, user_id])?;
        Ok(true)
    }

    pub fn app_password_user(&self, token: &str) -> anyhow::Result<Option<i64>> {
        self.db_read().query_row("SELECT user_id FROM app_passwords WHERE token = ?1", [crate::store::kept_token(token)], |r| r.get(0)).optional()
    }

    pub fn touch_app_password(&self, token: &str) {
        let _ = self.db().execute("UPDATE app_passwords SET last_used = ?1 WHERE token = ?2", params![now(), crate::store::kept_token(token)]);
    }
}

// --------------------------------------------------------------- helpers

/// Whether the Nextcloud interface is enabled for a mailbox (off by default).
fn nextcloud_on(app: &Shared, user_id: i64) -> bool {
    app.store.settings(user_id).map(|s| s.nextcloud).unwrap_or(false)
}

/// Whether storing `new` bytes (replacing `old`) in a drive would exceed its
/// quota. Personal drives are metered by their owner's quota (0 = unlimited);
/// libraries are not metered.
fn over_quota(app: &Shared, drive: i64, old: i64, new: i64) -> bool {
    match app.store.drive_quota(drive) {
        Ok(Some(q)) if q > 0 => app.store.drive_total_size(drive).unwrap_or(0) - old + new > q,
        _ => false,
    }
}

fn unauthorized() -> Response {
    let mut r = (StatusCode::UNAUTHORIZED, "").into_response();
    r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Ondura\""));
    r
}

/// HTTP Basic sign-in of the Nextcloud clients: an app password of the
/// account, or the account password where the account allows it there. The
/// same check as for mail apps: rate limited, cached for a while (WebDAV
/// sends the password with every request), the sign-in rules (network,
/// two-step) and the directory for accounts synced from LDAP.
fn authenticate(app: &Shared, headers: &HeaderMap, ip: std::net::IpAddr) -> Result<User, Box<Response>> {
    let fail = || Box::new(unauthorized());
    let h = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).ok_or_else(fail)?;
    let (login, secret) = crate::auth::parse_basic(h).ok_or_else(fail)?;
    let user = crate::blocking(|| crate::auth::login_app(&app.store, &login, &secret, Some(ip))).map_err(|e| {
        crate::audit::app_sign_in_failed(app, "Nextcloud", &login, &e, ip);
        // Told that the password is wrong, the apps would sign out.
        if let crate::auth::LoginError::Internal(e) = e { Box::new(crate::http::not_checked(&e)) } else { fail() }
    })?;
    if user.kind != "user" || !user.enabled || !nextcloud_on(app, user.id) {
        return Err(fail());
    }
    Ok(user)
}

fn base_url(app: &Shared) -> String {
    format!("https://{}", app.cfg.hostname)
}

/// Minimal percent-decoding for a single path segment.
fn pct_decode(s: &str) -> String {
    crate::http::percent_decode(s, false)
}

/// Percent-encode a path, keeping `/` separators.
fn pct_encode_path(s: &str) -> String {
    let mut out = String::new();
    for ch in s.bytes() {
        match ch {
            b'/' | b'-' | b'_' | b'.' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => out.push(ch as char),
            _ => out.push_str(&format!("%{ch:02X}")),
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn http_date(ts: i64) -> String {
    use chrono::{TimeZone, Utc};
    Utc.timestamp_opt(ts, 0).single().map(|d| d.format("%a, %d %b %Y %H:%M:%S GMT").to_string()).unwrap_or_default()
}

fn files_root(app: &Shared) -> PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir)
}

fn item_file(app: &Shared, drive_id: i64, item_id: i64) -> PathBuf {
    files_root(app).join(drive_id.to_string()).join(item_id.to_string())
}

// ------------------------------------------------------------- dispatch

#[cfg(test)]
pub async fn handle(app: Shared, method: Method, raw_path: &str, query: &str, headers: &HeaderMap, body: Bytes) -> Response {
    serve(app, method, raw_path, query, headers, body, std::net::IpAddr::from([127, 0, 0, 1])).await
}

pub async fn serve(app: Shared, method: Method, raw_path: &str, query: &str, headers: &HeaderMap, body: Bytes, ip: std::net::IpAddr) -> Response {
    let files = crate::features::on(&app, "files");
    let notes = crate::features::on(&app, "notes");
    if !files && !notes {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = raw_path;
    if path == "/status.php" {
        return status(&app);
    }
    if let Some(rest) = path.strip_prefix("/index.php/login/v2") {
        // The pages take a password and show an app password: never in a
        // frame of another page, never kept.
        let mut r = login_flow(&app, &method, rest, query, headers, &body, ip).await;
        let h = r.headers_mut();
        h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
        let csp = format!("default-src 'none'; style-src 'unsafe-inline'; script-src {}; base-uri 'none'; form-action 'self'; frame-ancestors 'none'", crate::i18n::script_hash(BACK_SCRIPT));
        h.insert("Content-Security-Policy", HeaderValue::from_str(&csp).unwrap_or(HeaderValue::from_static("default-src 'none'")));
        h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
        h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return r;
    }
    if path.starts_with("/ocs/") {
        return ocs(&app, &method, path, query, headers, &body, ip);
    }
    if let Some(rest) = path.strip_prefix(NOTES_API) {
        if !notes {
            return crate::features::off_response("notes");
        }
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return notes::handle(&app, &user, &method, rest, query, headers, &body);
    }
    if let Some(rest) = path.strip_prefix(AVATAR) {
        if let Err(r) = authenticate(&app, headers, ip) {
            return *r;
        }
        // `<account>/<size>[/dark]`: the size is left to the client.
        let account = pct_decode(rest.split('/').next().unwrap_or(""));
        return crate::api::serve_avatar(&app, &account);
    }
    if !files {
        return crate::features::off_response("files");
    }
    if preview::is_preview_path(path) {
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return preview::handle(&app, &user, path, query).await;
    }
    if path.starts_with("/remote.php/dav") || path.starts_with(DAV_WEBDAV) {
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return webdav(&app, &user, &method, path, headers, body).await;
    }
    StatusCode::NOT_FOUND.into_response()
}

// --------------------------------------------------------------- status

fn status(app: &Shared) -> Response {
    let body = json!({
        "installed": true,
        "maintenance": false,
        "needsDbUpgrade": false,
        "version": "28.0.0.0",
        "versionstring": "28.0.0",
        "edition": "",
        "productname": format!("{} Cloud", app.cfg.hostname),
        "extendedSupport": false,
    });
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

// ------------------------------------------------------------------ OCS

/// An OCS JSON envelope.
fn ocs_body(status: StatusCode, code: i64, message: &str, data: serde_json::Value) -> Response {
    let ok = (100..300).contains(&code);
    let meta = json!({ "status": if ok { "ok" } else { "failure" }, "statuscode": code, "message": message });
    let body = json!({ "ocs": { "meta": meta, "data": data } });
    (status, [(header::CONTENT_TYPE, "application/json; charset=utf-8")], body.to_string()).into_response()
}

fn ocs(app: &Shared, method: &Method, path: &str, query: &str, headers: &HeaderMap, body: &Bytes, ip: std::net::IpAddr) -> Response {
    let user = match authenticate(app, headers, ip) {
        Ok(u) => u,
        Err(r) => return *r,
    };
    if path.contains("/apps/files_sharing/api/v1/shares") {
        if !crate::features::on(app, "files") {
            return crate::features::off_response("files");
        }
        return shares::handle(app, &user, method, path, query, headers, body);
    }
    let meta = json!({ "status": "ok", "statuscode": 200, "message": "OK" });
    let data = if path.contains("/capabilities") {
        let policy = app.link_policy();
        let mut caps = serde_json::Map::new();
        caps.insert("core".into(), json!({ "pollinterval": 60, "webdav-root": "remote.php/webdav" }));
        if crate::features::on(app, "files") {
            caps.insert("dav".into(), json!({ "chunking": "1.0" }));
            caps.insert("files".into(), json!({
                "bigfilechunking": true,
                "undelete": true,
                "versioning": true,
                "version_labeling": false,
                "version_deletion": false,
                "blacklisted_files": [".htaccess"],
                "forbidden_filename_characters": ["/", "\\"],
            }));
            // Public links only: sharing with accounts happens in the web app.
            caps.insert("files_sharing".into(), json!({
                "api_enabled": true,
                "public": {
                    "enabled": policy.enabled,
                    "password": { "enforced": policy.require_password, "askForOptionalPassword": false },
                    "expire_date": { "enabled": policy.max_expiry_days > 0, "days": policy.max_expiry_days, "enforced": policy.max_expiry_days > 0 },
                    "multiple_links": true,
                    "send_mail": false,
                    "upload": policy.allow_upload,
                    "upload_files_drop": policy.allow_upload,
                },
                "resharing": false,
                "group_sharing": false,
                "user": { "send_mail": false, "expire_date": { "enabled": false } },
                "default_permissions": 1,
                "sharebymail": { "enabled": false },
                "federation": { "outgoing": false, "incoming": false },
            }));
        }
        if crate::features::on(app, "notes") {
            caps.insert("notes".into(), notes::capability(app));
        }
        json!({
            "version": { "major": 28, "minor": 0, "micro": 0, "string": "28.0.0", "edition": "", "extendedSupport": false },
            "capabilities": caps
        })
    } else if path.ends_with("/cloud/user") || path.contains("/cloud/users/") {
        let used = app.store.ensure_personal_drive(user.id).ok().and_then(|d| drive_used(app, d)).unwrap_or(0);
        let total = if user.quota > 0 { user.quota } else { -3 };
        json!({
            "id": user.email,
            "display-name": user.name,
            "email": user.email,
            "quota": { "free": if user.quota > 0 { (user.quota - used).max(0) } else { -3 }, "used": used, "total": total, "relative": 0, "quota": if user.quota > 0 { user.quota } else { -3 } }
        })
    } else {
        return (StatusCode::NOT_FOUND, "").into_response();
    };
    let body = json!({ "ocs": { "meta": meta, "data": data } });
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

fn drive_used(app: &Shared, drive_id: i64) -> Option<i64> {
    app.store.drive_total_size(drive_id).ok()
}

// ------------------------------------------------------------ login flow

async fn login_flow(app: &Shared, method: &Method, rest: &str, query: &str, headers: &HeaderMap, body: &Bytes, ip: std::net::IpAddr) -> Response {
    // POST /index.php/login/v2  -> start a flow.
    if rest.is_empty() && method == Method::POST {
        let (login, poll) = login_flows::start(ip);
        let base = base_url(app);
        let out = json!({
            "poll": { "token": poll, "endpoint": format!("{base}/index.php/login/v2/poll") },
            "login": format!("{base}/index.php/login/v2/flow/{login}")
        });
        return (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], out.to_string()).into_response();
    }
    // POST /index.php/login/v2/poll -> result once granted. The token comes
    // in the form body (desktop, Android) or in the query string (iOS app).
    if rest == "/poll" && method == Method::POST {
        let form = String::from_utf8_lossy(body);
        let poll = form_value(&form, "token").filter(|t| !t.is_empty()).or_else(|| form_value(query, "token")).unwrap_or_default();
        return match login_flows::fetch(&app.store, &poll) {
            Ok(Some((login_name, app_password))) => {
                let out = json!({ "server": base_url(app), "loginName": login_name, "appPassword": app_password });
                (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], out.to_string()).into_response()
            }
            _ => (StatusCode::NOT_FOUND, "").into_response(),
        };
    }
    // The browser grant page: GET shows a form, POST verifies and grants.
    if let Some(login_token) = rest.strip_prefix("/flow/") {
        let login_token = login_token.trim_end_matches('/');
        if login_flows::waiting(login_token).is_none() {
            return (StatusCode::GONE, axum::response::Html(html_page("This login request is no longer valid."))).into_response();
        }
        if method == Method::GET {
            return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], grant_page(login_token)).into_response();
        }
        if method == Method::POST {
            let form = String::from_utf8_lossy(body);
            let email = form_value(&form, "user").unwrap_or_default();
            let password = form_value(&form, "password").unwrap_or_default();
            // An app password of the account in place of its password (for
            // accounts whose password alone doesn't sign in, see below).
            let app_pw = crate::auth::normalize_app_password(&password);
            let by_app_password = app_pw.len() >= 16 && app.store.app_password_user(&app_pw).ok().flatten().is_some();
            let signed_in = if by_app_password { crate::blocking(|| crate::auth::login_app(&app.store, &email, &password, Some(ip))) } else { crate::blocking(|| crate::auth::login(&app.store, &email, &password, Some(ip))) };
            match signed_in {
                Ok(u) if u.kind == "user" && u.enabled && !nextcloud_on(app, u.id) => {
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html_page("Nextcloud access is turned off for this account. Enable it in Ondura webmail settings, then try again.")).into_response();
                }
                Ok(u) if u.kind == "user" && u.enabled => {
                    // Accounts with two-step sign-in also enter a code here.
                    // Where it is required and the password can't show it
                    // (a passkey, or nothing set up yet), the app gets an app
                    // password made in the web app instead.
                    use crate::signin::PasswordStep;
                    let code = form_value(&form, "code").unwrap_or_default();
                    match app.store.password_step(u.id) {
                        _ if by_app_password => {}
                        PasswordStep::Enough => {}
                        PasswordStep::Code if crate::audit::check_code(app, &u, &code, "Nextcloud sign-in page", ip).ok() == Some(crate::totp::CodeCheck::Ok) => {}
                        PasswordStep::Code => return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], grant_page_error(login_token)).into_response(),
                        PasswordStep::Passkey | PasswordStep::SetUp => {
                            return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html_page("This account needs two-step sign-in, so the password alone doesn't connect an app. Sign in to the Ondura web app, make an app password under Settings, Security, and enter it here in place of your password.")).into_response();
                        }
                    }
                    let grant = if by_app_password { Grant::Given(app_pw) } else { Grant::New("Nextcloud client".into()) };
                    // The Android app gets the sign-in through the link back to it
                    // (see `connected_page`); it would otherwise also fetch it by
                    // polling and add the account twice.
                    let android = is_android(headers);
                    if !login_flows::answer(login_token, (!android).then(|| (u.id, grant.clone()))) {
                        return (StatusCode::GONE, axum::response::Html(html_page("This login request is no longer valid."))).into_response();
                    }
                    let link_password = if android {
                        match grant.redeem(&app.store, u.id) {
                            Ok(pw) => pw,
                            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        }
                    } else {
                        String::new()
                    };
                    if !by_app_password {
                        app.store.audit(&u.email, "app-password.create", &format!("Nextcloud client {ip}"));
                    }
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], connected_page(app, headers, &u.email, &link_password)).into_response();
                }
                r => {
                    if let Err(e) = &r {
                        crate::audit::app_sign_in_failed(app, "app sign-in page", &email, e, ip);
                    }
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], grant_page_error(login_token)).into_response();
                }
            }
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

fn form_value(form: &str, key: &str) -> Option<String> {
    form.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| crate::http::percent_decode(v, true))
}

fn html_page(msg: &str) -> String {
    format!("<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Ondura</title><body style=\"font-family:system-ui;background:#0b0d12;color:#e7e9ee;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"max-width:360px;padding:28px;border:1px solid #232733;border-radius:14px;background:#141824\"><h2 style=\"margin:0 0 8px\">Ondura Cloud</h2><p style=\"color:#9aa3b2\">{}</p></div></body>", xml_escape(msg))
}

/// The only script of these pages (named in their Content-Security-Policy).
const BACK_SCRIPT: &str = "location.href=document.getElementById('back').href";

/// Whether the browser runs on Android.
fn is_android(headers: &HeaderMap) -> bool {
    headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).is_some_and(|ua| ua.to_ascii_lowercase().contains("android"))
}

/// The page after access was granted. The desktop client and the iPhone app
/// pick the account up by themselves (they poll). The Android app only polls
/// once it is in front again, so on Android the page sends the browser back
/// to it with the sign-in in a `nc://login/` link, which the app takes
/// directly.
fn connected_page(app: &Shared, headers: &HeaderMap, login: &str, app_password: &str) -> String {
    let phone = is_android(headers);
    let german = headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).is_some_and(|l| l.trim_start().to_ascii_lowercase().starts_with("de"));
    let (title, desktop, mobile, button) = if german {
        ("Konto verbunden", "Die App ist jetzt verbunden und macht von selbst weiter. Du kannst dieses Fenster schließen und zur App zurückkehren.", "Die App ist jetzt verbunden. Falls sie sich nicht von selbst öffnet, tippe auf den Knopf.", "Zurück zur App")
    } else {
        ("Account connected", "The app is connected now and carries on by itself. You can close this window and go back to the app.", "The app is connected now. If it doesn't open by itself, tap the button.", "Back to the app")
    };
    let enc = |v: &str| v.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    let link = format!("nc://login/server:{}&user:{}&password:{}", enc(&base_url(app)), enc(login), enc(app_password));
    let body = if phone {
        format!(
            "<p style=\"color:#9aa3b2\">{msg}</p><a href=\"{href}\" id=back style=\"display:block;text-align:center;padding:10px;border-radius:8px;background:#4f6ef7;color:#fff;font-weight:600;text-decoration:none\">{btn}</a><script>{BACK_SCRIPT}</script>",
            msg = xml_escape(mobile), btn = xml_escape(button), href = xml_escape(&link)
        )
    } else {
        format!("<p style=\"color:#9aa3b2\">{}</p>", xml_escape(desktop))
    };
    format!("<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><meta name=referrer content=no-referrer><title>{t}</title><body style=\"font-family:system-ui;background:#0b0d12;color:#e7e9ee;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"max-width:360px;padding:28px;border:1px solid #232733;border-radius:14px;background:#141824\"><h2 style=\"margin:0 0 8px\">{t}</h2>{body}</div></body>", t = xml_escape(title))
}

fn grant_page(token: &str) -> String {
    grant_page_inner(token, "")
}
fn grant_page_error(token: &str) -> String {
    grant_page_inner(token, "<p style=\"color:#ef4444;font-size:13px;margin:0 0 10px\">Wrong e-mail, password or code.</p>")
}
fn grant_page_inner(token: &str, err: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Connect app</title>\
         <body style=\"font-family:system-ui;background:#0b0d12;color:#e7e9ee;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\">\
         <form method=post action=\"/index.php/login/v2/flow/{token}\" style=\"max-width:340px;width:100%;padding:28px;border:1px solid #232733;border-radius:14px;background:#141824\">\
         <h2 style=\"margin:0 0 4px\">Connect app</h2><p style=\"color:#9aa3b2;margin:0 0 16px;font-size:13px\">Sign in to grant the app access to your files.</p>{err}\
         <input name=user type=email placeholder=\"E-mail\" autocomplete=username style=\"width:100%;box-sizing:border-box;margin:0 0 10px;padding:10px;border-radius:8px;border:1px solid #232733;background:#0b0d12;color:#e7e9ee\">\
         <input name=password type=password placeholder=\"Password\" autocomplete=current-password style=\"width:100%;box-sizing:border-box;margin:0 0 10px;padding:10px;border-radius:8px;border:1px solid #232733;background:#0b0d12;color:#e7e9ee\">\
         <input name=code inputmode=numeric autocomplete=one-time-code placeholder=\"Code (with two-step sign-in)\" style=\"width:100%;box-sizing:border-box;margin:0 0 16px;padding:10px;border-radius:8px;border:1px solid #232733;background:#0b0d12;color:#e7e9ee\">\
         <button type=submit style=\"width:100%;padding:10px;border:0;border-radius:8px;background:#4f6ef7;color:#fff;font-weight:600;cursor:pointer\">Grant access</button></form></body>"
    )
}

// --------------------------------------------------------------- WebDAV

/// Name of the virtual folder at the WebDAV home root that holds one folder per
/// shared library (Sites) the account belongs to. A personal item with this
/// name at the drive root is not reachable over WebDAV.
const LIBRARIES_DIR: &str = "Ondura Sites";
/// The folder's name before 1.0.112. Requests under it still reach the
/// libraries (a client that hasn't listed the home again yet); listings
/// show only the new name.
const OLD_LIBRARIES_DIR: &str = "SharePoint";

/// Where a WebDAV path points.
enum Loc {
    /// The virtual folder that lists the account's libraries.
    Libraries,
    /// A path inside a drive.
    Drive(Target),
}

/// A path inside a drive: the drive, the path relative to the drive root,
/// whether the account may write there, and the DAV path of the drive root.
struct Target {
    drive: i64,
    rel: String,
    writable: bool,
    base: String,
    /// The drive path the DAV folder starts at: empty for a whole drive,
    /// the folder's path for a restricted folder shared on its own.
    root: String,
}

impl Target {
    /// The DAV-relative path (for hrefs) of `rel` inside this drive.
    fn href(&self, rel: &str) -> String {
        let inner = if self.root.is_empty() { rel } else { rel.strip_prefix(self.root.as_str()).map(|r| r.trim_start_matches('/')).unwrap_or("") };
        join(&self.base, inner)
    }

    /// Whether this is the top of what the DAV folder shows (a drive root or
    /// a shared folder itself), which can't be moved or deleted.
    fn at_root(&self) -> bool {
        self.rel == self.root
    }
    /// The personal drive root, which is also the WebDAV home.
    fn is_home(&self) -> bool {
        self.base.is_empty() && self.rel.is_empty()
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

/// The account's libraries as WebDAV folder names, each with its drive and
/// whether the account may write there. Clashing names get the library id
/// appended so every library has a distinct folder.
fn library_dirs(app: &Shared, user: &User) -> Vec<(String, i64, bool)> {
    let libs: Vec<_> = app.store.list_drives(user.id).unwrap_or_default().into_iter().filter(|d| d.kind == "library").collect();
    let clean = |n: &str| {
        let s: String = n.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '-' } else { c }).collect();
        let s = s.trim().to_string();
        if s.is_empty() || s == "." || s == ".." { "Library".to_string() } else { s }
    };
    let names: Vec<String> = libs.iter().map(|d| clean(&d.name)).collect();
    libs.iter()
        .zip(names.iter())
        .map(|(d, n)| {
            let clash = names.iter().filter(|x| x.eq_ignore_ascii_case(n)).count() > 1;
            let name = if clash { format!("{n} ({})", d.id) } else { n.clone() };
            (name, d.id, crate::cloud::Role::parse(&d.role).can_write())
        })
        .collect()
}

/// A folder under the virtual `Ondura Sites` folder: a library, or a
/// restricted folder of a library the account was given access to without
/// being a member (`root` its path in the library).
struct DavDir {
    name: String,
    drive: i64,
    writable: bool,
    root: String,
    item: Option<i64>,
}

fn dav_dirs(app: &Shared, user: &User) -> Vec<DavDir> {
    let mut out: Vec<DavDir> = library_dirs(app, user).into_iter().map(|(name, drive, writable)| DavDir { name, drive, writable, root: String::new(), item: None }).collect();
    for g in app.store.folders_granted_to(user.id).unwrap_or_default() {
        let path: Vec<String> = app.store.drive_item_path(g.item_id).unwrap_or_default().into_iter().map(|(_, n)| n).collect();
        if path.is_empty() {
            continue;
        }
        let clean = |n: &str| n.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '-' } else { c }).collect::<String>();
        let mut name = format!("{} ({})", clean(&g.name), clean(&g.drive_name));
        if out.iter().any(|d| d.name.eq_ignore_ascii_case(&name)) {
            name = format!("{name} {}", g.item_id);
        }
        out.push(DavDir { name, drive: g.drive_id, writable: crate::cloud::Role::parse(&g.role).can_write(), root: path.join("/"), item: Some(g.item_id) });
    }
    out
}

/// Resolve a DAV-relative path: the personal drive by default, or a library
/// under the virtual `Ondura Sites` folder. `None` for an unknown library.
fn locate(app: &Shared, user: &User, personal: i64, rel: &str) -> Option<Loc> {
    let (first, rest) = rel.split_once('/').unwrap_or((rel, ""));
    if first != LIBRARIES_DIR && first != OLD_LIBRARIES_DIR {
        return Some(Loc::Drive(Target { drive: personal, rel: rel.to_string(), writable: true, base: String::new(), root: String::new() }));
    }
    if rest.is_empty() {
        return Some(Loc::Libraries);
    }
    let (lib, inner) = rest.split_once('/').unwrap_or((rest, ""));
    let dir = dav_dirs(app, user).into_iter().find(|d| d.name == lib)?;
    let rel = join(&dir.root, inner);
    // Inside a library the access can differ per folder: decide by the deepest
    // existing item on the path. A restricted folder the account isn't on the
    // access list of is treated as if it didn't exist.
    let role = app.store.item_role(user.id, dir.drive, deepest_item(app, dir.drive, &rel)).ok().flatten()?;
    Some(Loc::Drive(Target { drive: dir.drive, rel, writable: role.can_write(), base: format!("{LIBRARIES_DIR}/{}", dir.name), root: dir.root }))
}

/// The DAV-relative path of an item as the account reaches it: from the
/// home in the personal drive, under the virtual libraries folder in a
/// library (or in a folder shared on its own). `None` when it can't be
/// reached over WebDAV.
fn dav_path_of(app: &Shared, user: &User, it: &Item) -> Option<String> {
    let names: Vec<String> = app.store.drive_item_path(it.id).ok()?.into_iter().map(|(_, n)| n).collect();
    let inner = names.join("/");
    let personal = app.store.ensure_personal_drive(user.id).ok()?;
    if it.drive_id == personal {
        return Some(inner);
    }
    for d in dav_dirs(app, user).into_iter().filter(|d| d.drive == it.drive_id) {
        if d.root.is_empty() {
            return Some(join(&format!("{LIBRARIES_DIR}/{}", d.name), &inner));
        }
        if inner == d.root || inner.starts_with(&format!("{}/", d.root)) {
            let below = inner[d.root.len()..].trim_start_matches('/');
            return Some(join(&format!("{LIBRARIES_DIR}/{}", d.name), below));
        }
    }
    None
}

/// The deepest existing item on a drive-relative path: the item itself, or the
/// nearest folder above a path that doesn't exist yet (`None`: the drive root).
fn deepest_item(app: &Shared, drive: i64, rel: &str) -> Option<i64> {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    (1..=parts.len()).rev().find_map(|n| app.store.resolve_path(drive, &parts[..n].join("/")).ok().flatten().map(|it| it.id))
}

/// 423 Locked when someone else has the item (or something below it) checked out.
fn locked(app: &Shared, user: &User, item: i64) -> bool {
    app.store.locked_for(item, Some(user.id)).unwrap_or(true)
}

async fn webdav(app: &Shared, user: &User, method: &Method, path: &str, headers: &HeaderMap, body: Bytes) -> Response {
    let personal = match app.store.ensure_personal_drive(user.id) {
        Ok(d) => d,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    // Chunked uploads, the recycle bin and file versions live under their
    // own path spaces.
    if let Some(rest) = path.strip_prefix(DAV_UPLOADS) {
        return uploads(app, user, personal, method, rest, headers, body).await;
    }
    if let Some(rest) = path.strip_prefix(DAV_TRASHBIN) {
        return trashbin::handle(app, user, personal, method, rest, headers);
    }
    if let Some(rest) = path.strip_prefix(DAV_VERSIONS) {
        return versions::handle(app, user, method, rest, headers);
    }
    let m = method.as_str();
    // SEARCH goes to the DAV root and names its scope in the body.
    if m == "SEARCH" {
        return search::search(app, user, personal, &body);
    }
    if !path.starts_with(DAV_FILES) && !path.starts_with(DAV_WEBDAV) {
        return match m {
            "OPTIONS" => dav_options(),
            "PROPFIND" if path.trim_end_matches('/') == "/remote.php/dav" => dav_root(user),
            _ => (StatusCode::NOT_FOUND, "").into_response(),
        };
    }

    let rel = dav_rel(path);
    if m == "OPTIONS" {
        return dav_options();
    }
    let prefix = if path.starts_with(DAV_WEBDAV) { DAV_WEBDAV } else { DAV_FILES };
    let props = Props::new(app, user, personal, prefix);
    // Locks are only pretended, as in Nextcloud, for clients (Finder,
    // Office over a mounted drive) that won't write without taking one.
    match m {
        "LOCK" => return dav_lock(&props, &rel, headers),
        "UNLOCK" => return (StatusCode::NO_CONTENT, "").into_response(),
        "REPORT" => return search::report(&props, &rel, &body),
        _ => {}
    }
    let Some(loc) = locate(app, user, personal, &rel) else {
        // Not one of the account's libraries: nothing to read, and nothing may be
        // created in the virtual folder.
        return match m {
            "PUT" | "MKCOL" | "DELETE" | "MOVE" | "COPY" => (StatusCode::FORBIDDEN, "").into_response(),
            _ => (StatusCode::NOT_FOUND, "").into_response(),
        };
    };
    match (m, loc) {
        ("PROPFIND", Loc::Libraries) => propfind_libraries(&props, headers),
        ("PROPFIND", Loc::Drive(t)) => propfind(&props, &t, headers),
        ("PROPPATCH", Loc::Drive(t)) => proppatch(&props, &rel, &t, &body),
        ("PROPPATCH", Loc::Libraries) => proppatch_none(&props, &rel, &body),
        ("GET" | "HEAD", Loc::Drive(t)) => dav_get(app, &t, headers, m == "HEAD"),
        ("GET" | "HEAD", Loc::Libraries) => (StatusCode::NOT_FOUND, "").into_response(),
        ("COPY", Loc::Drive(t)) => dav_copy(app, user, personal, &t, headers),
        // Nothing can be created in, or removed from, the virtual libraries folder.
        (_, Loc::Libraries) => (StatusCode::FORBIDDEN, "").into_response(),
        (_, Loc::Drive(t)) if !t.writable => (StatusCode::FORBIDDEN, "").into_response(),
        ("PUT", Loc::Drive(t)) => dav_put(app, user, &t, headers, &body),
        ("MKCOL", Loc::Drive(t)) => dav_mkcol(app, user, &t),
        ("DELETE", Loc::Drive(t)) => dav_delete(app, user, &t),
        ("MOVE", Loc::Drive(t)) => dav_move(app, user, personal, &t, headers),
        _ => (StatusCode::METHOD_NOT_ALLOWED, "").into_response(),
    }
}

/// PROPFIND of `/remote.php/dav/` itself: the collections a client can go on to.
fn dav_root(user: &User) -> Response {
    let acct = pct_encode_path(&user.email);
    let mut body = String::from(MULTISTATUS_OPEN);
    for href in ["/remote.php/dav/".to_string(), format!("{DAV_FILES}{acct}/"), format!("{DAV_TRASHBIN}{acct}/"), format!("{DAV_VERSIONS}{acct}/")] {
        body.push_str(&format!(
            "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            xml_escape(&href)
        ));
    }
    body.push_str("</d:multistatus>");
    multistatus(body)
}

/// A pretended LOCK: the answer a WebDAV client expects, with a fresh token,
/// but nothing is held (Ondura's check-out in the web app is the real lock).
fn dav_lock(p: &Props, rel: &str, headers: &HeaderMap) -> Response {
    let token = format!("opaquelocktoken:{}", uuid::Uuid::new_v4());
    let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("infinity");
    let timeout = headers.get("Timeout").and_then(|v| v.to_str().ok()).unwrap_or("Second-3600");
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:prop xmlns:d=\"DAV:\"><d:lockdiscovery><d:activelock><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:depth>{}</d:depth><d:owner>{}</d:owner><d:timeout>{}</d:timeout><d:locktoken><d:href>{token}</d:href></d:locktoken><d:lockroot><d:href>{}</d:href></d:lockroot></d:activelock></d:lockdiscovery></d:prop>",
        xml_escape(depth),
        xml_escape(&p.user.email),
        xml_escape(timeout),
        xml_escape(&p.href(rel, false)),
    );
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("<{token}>")) {
        r.headers_mut().insert("Lock-Token", v);
    }
    r
}

/// Strip the WebDAV prefix and the user segment, returning the DAV-relative
/// path with decoded segments.
fn dav_rel(path: &str) -> String {
    let after = if let Some(r) = path.strip_prefix(DAV_FILES) {
        // Drop the first segment (the account name).
        r.split_once('/').map(|(_, rest)| rest).unwrap_or("")
    } else if let Some(r) = path.strip_prefix(DAV_WEBDAV) {
        r.trim_start_matches('/')
    } else {
        ""
    };
    after.split('/').filter(|s| !s.is_empty()).map(pct_decode).collect::<Vec<_>>().join("/")
}

fn split_parent(rel: &str) -> (&str, &str) {
    match rel.rsplit_once('/') {
        Some((dir, name)) => (dir, name),
        None => ("", rel),
    }
}

fn dav_options() -> Response {
    let mut r = (StatusCode::OK, "").into_response();
    let h = r.headers_mut();
    h.insert("DAV", HeaderValue::from_static("1, 2, 3"));
    h.insert(header::ALLOW, HeaderValue::from_static("OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, MOVE, COPY, LOCK, UNLOCK, REPORT, SEARCH"));
    h.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    r
}

fn etag(it: &Item) -> String {
    format!("\"{}-{}\"", it.id, it.updated)
}

/// The ETag of a folder (or a drive root when `folder` is `None`). It folds in
/// the newest change and item count below it, so it changes whenever anything
/// inside the folder does — sync clients rely on that to find changes.
fn collection_tag(app: &Shared, drive: i64, folder: Option<&Item>) -> String {
    let (newest, count) = app.store.subtree_state(drive, folder.map(|f| f.id)).unwrap_or((0, 0));
    match folder {
        Some(f) => format!("\"{}-{}-{count}\"", f.id, newest.max(f.updated)),
        None => format!("\"root-{drive}-{newest}-{count}\""),
    }
}

/// A combined ETag over several drive roots (the home and the libraries).
fn drives_tag(app: &Shared, label: &str, drives: &[i64]) -> String {
    let (mut newest, mut count) = (0, 0);
    for d in drives {
        let (n, c) = app.store.subtree_state(*d, None).unwrap_or((0, 0));
        newest = newest.max(n);
        count += c;
    }
    format!("\"{label}-{newest}-{count}-{}\"", drives.len())
}

const MULTISTATUS_OPEN: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\" xmlns:nc=\"http://nextcloud.org/ns\">";

fn multistatus(body: String) -> Response {
    (StatusCode::MULTI_STATUS, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response()
}

/// The ETag and permissions of a listed item, or `None` when the account
/// can't see it (a restricted folder it isn't on, a file waiting for
/// approval in a read-only place).
fn entry_state(app: &Shared, user: &User, t: &Target, it: &Item) -> Option<(String, &'static str)> {
    if it.kind == "folder" {
        // A restricted subfolder has its own audience and access.
        let writable = if app.store.is_restricted(it.id).unwrap_or(false) {
            app.store.item_role(user.id, t.drive, Some(it.id)).ok().flatten()?.can_write()
        } else {
            t.writable
        };
        Some((collection_tag(app, t.drive, Some(it)), folder_perms(writable)))
    } else {
        if !t.writable && app.store.hidden_until_approved(it, crate::cloud::Role::Viewer).unwrap_or(true) {
            return None;
        }
        Some((etag(it), file_perms(t.writable)))
    }
}

fn propfind(p: &Props, t: &Target, headers: &HeaderMap) -> Response {
    let (app, user) = (p.app, p.user);
    let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1");
    let target = if t.rel.is_empty() {
        None // the drive root
    } else {
        match app.store.resolve_path(t.drive, &t.rel) {
            Ok(Some(it)) => Some(it),
            Ok(None) => return (StatusCode::NOT_FOUND, "").into_response(),
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    let libs = if t.is_home() { library_dirs(app, user) } else { Vec::new() };
    let is_collection = target.as_ref().map(|it| it.kind == "folder").unwrap_or(true);
    let mut body = String::from(MULTISTATUS_OPEN);
    // The target itself.
    let (tag, perms) = match &target {
        Some(it) if it.kind == "folder" => (collection_tag(app, t.drive, Some(it)), folder_perms(t.writable)),
        Some(it) => (etag(it), file_perms(t.writable)),
        None if t.is_home() => {
            let mut drives = vec![t.drive];
            drives.extend(libs.iter().map(|(_, d, _)| *d));
            (drives_tag(app, "home", &drives), "RGDNVCK")
        }
        None => (collection_tag(app, t.drive, None), if t.writable { "GCKM" } else { "GM" }),
    };
    body.push_str(&response_xml(p, &t.href(&t.rel), target.as_ref(), Some(t.drive), &tag, perms));
    // Its children, when it is a collection and Depth: 1.
    if is_collection && depth != "0" {
        let parent_id = target.as_ref().map(|it| it.id);
        if let Ok(items) = app.store.drive_items(t.drive, parent_id) {
            for it in items.iter().filter(|it| !(t.is_home() && (it.name == LIBRARIES_DIR || it.name == OLD_LIBRARIES_DIR))) {
                let Some((tag, perms)) = entry_state(app, user, t, it) else { continue };
                body.push_str(&response_xml(p, &t.href(&join(&t.rel, &it.name)), Some(it), Some(t.drive), &tag, perms));
            }
        }
        if !libs.is_empty() {
            let drives: Vec<i64> = libs.iter().map(|(_, d, _)| *d).collect();
            body.push_str(&response_xml(p, LIBRARIES_DIR, None, None, &drives_tag(app, "libs", &drives), "GM"));
        }
    }
    body.push_str("</d:multistatus>");
    multistatus(body)
}

/// PROPFIND of the virtual `Ondura Sites` folder: one entry per library.
fn propfind_libraries(p: &Props, headers: &HeaderMap) -> Response {
    let (app, user) = (p.app, p.user);
    let depth = headers.get("Depth").and_then(|v| v.to_str().ok()).unwrap_or("1");
    let libs = dav_dirs(app, user);
    let drives: Vec<i64> = libs.iter().map(|d| d.drive).collect();
    let mut body = String::from(MULTISTATUS_OPEN);
    body.push_str(&response_xml(p, LIBRARIES_DIR, None, None, &drives_tag(app, "libs", &drives), "GM"));
    if depth != "0" {
        for d in &libs {
            let href = format!("{LIBRARIES_DIR}/{}", d.name);
            let folder = d.item.and_then(|i| app.store.drive_item(i).ok().flatten());
            body.push_str(&response_xml(p, &href, None, Some(d.drive), &collection_tag(app, d.drive, folder.as_ref()), if d.writable { "GCKM" } else { "GM" }));
        }
    }
    body.push_str("</d:multistatus>");
    multistatus(body)
}

fn folder_perms(writable: bool) -> &'static str {
    if writable { "RGDNVCK" } else { "G" }
}

fn file_perms(writable: bool) -> &'static str {
    if writable { "RGDNVW" } else { "G" }
}

/// What every `<d:response>` of one answer needs besides the item: where the
/// hrefs start, the account (owner and favorites), and the personal drive's
/// free space.
struct Props<'a> {
    app: &'a Shared,
    user: &'a User,
    prefix: &'static str,
    personal: i64,
    favorites: std::collections::HashSet<i64>,
    /// Items with a working share link, per drive (filled as drives are listed).
    linked: std::cell::RefCell<std::collections::HashMap<i64, std::collections::HashSet<i64>>>,
    /// Bytes left in the personal drive, `-3` for no quota (as Nextcloud).
    free: i64,
}

impl<'a> Props<'a> {
    fn new(app: &'a Shared, user: &'a User, personal: i64, prefix: &'static str) -> Self {
        let favorites = app.store.favorite_ids(user.id).unwrap_or_default().into_iter().collect();
        let free = if user.quota > 0 { (user.quota - app.store.drive_total_size(personal).unwrap_or(0)).max(0) } else { -3 };
        Props { app, user, prefix, personal, favorites, linked: Default::default(), free }
    }

    /// The full href of a DAV-relative path.
    fn href(&self, rel: &str, collection: bool) -> String {
        let mut href = if self.prefix == DAV_WEBDAV { DAV_WEBDAV.to_string() } else { format!("{}{}", self.prefix, pct_encode_path(&self.user.email)) };
        if !rel.is_empty() {
            href.push('/');
            href.push_str(&pct_encode_path(rel));
        }
        if collection && !href.ends_with('/') {
            href.push('/');
        }
        href
    }
}

/// The type a file is reported with: what it was stored with, or by its name
/// when a client stored it without one.
fn item_type(it: &Item) -> String {
    crate::cloud::effective_type(&it.name, it.content_type.clone())
}

/// One `<d:response>`. `it` is `None` for a drive root or a virtual folder;
/// `drive` is the drive the entry is in (`None` for the virtual folder).
/// Besides what WebDAV defines it carries the Nextcloud properties the
/// clients look at: ids, permissions, size, favorite, preview, owner.
fn response_xml(p: &Props, rel: &str, it: Option<&Item>, drive: Option<i64>, tag: &str, perms: &str) -> String {
    let collection = it.map(|i| i.kind == "folder").unwrap_or(true);
    let href = p.href(rel, collection);
    let modified = http_date(it.map(|i| i.updated).unwrap_or_else(now));
    let mut props = String::new();
    if collection {
        props.push_str("<d:resourcetype><d:collection/></d:resourcetype>");
        let size = match (it, drive) {
            (Some(i), _) => p.app.store.subtree_file_size(i.id).ok(),
            (None, Some(d)) => p.app.store.drive_total_size(d).ok(),
            (None, None) => None,
        };
        if let Some(size) = size {
            props.push_str(&format!("<oc:size>{size}</oc:size>"));
            let free = if drive == Some(p.personal) { p.free } else { -3 };
            props.push_str(&format!("<d:quota-used-bytes>{size}</d:quota-used-bytes><d:quota-available-bytes>{free}</d:quota-available-bytes>"));
        }
    } else {
        let i = it.unwrap();
        props.push_str("<d:resourcetype/>");
        props.push_str(&format!("<d:getcontentlength>{}</d:getcontentlength>", i.size));
        props.push_str(&format!("<d:getcontenttype>{}</d:getcontenttype>", xml_escape(&item_type(i))));
        props.push_str(&format!("<oc:size>{}</oc:size>", i.size));
    }
    props.push_str(&format!("<oc:permissions>{perms}</oc:permissions>"));
    if let Some(i) = it {
        props.push_str(&format!("<oc:id>{}</oc:id><oc:fileid>{}</oc:fileid>", i.id, i.id));
        props.push_str(&format!("<d:displayname>{}</d:displayname>", xml_escape(&i.name)));
        props.push_str(&format!("<oc:favorite>{}</oc:favorite>", u8::from(p.favorites.contains(&i.id))));
        props.push_str(&format!("<nc:has-preview>{}</nc:has-preview>", crate::thumbs::has_preview(p.app, i)));
    } else {
        props.push_str("<oc:favorite>0</oc:favorite><nc:has-preview>false</nc:has-preview>");
    }
    props.push_str(&format!(
        "<oc:owner-id>{}</oc:owner-id><oc:owner-display-name>{}</oc:owner-display-name><oc:share-types/>",
        xml_escape(&p.user.email),
        xml_escape(&p.user.name)
    ));
    // Shared by a public link (Nextcloud's share type 3): the apps show the share icon.
    if let Some(i) = it {
        let shared = p.linked.borrow_mut().entry(i.drive_id).or_insert_with(|| p.app.store.linked_items(i.drive_id).unwrap_or_default()).contains(&i.id);
        if shared {
            props = props.replacen("<oc:share-types/>", "<oc:share-types><oc:share-type>3</oc:share-type></oc:share-types>", 1);
        }
    }
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:getlastmodified>{}</d:getlastmodified><d:getetag>{}</d:getetag>{}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        xml_escape(&href), modified, xml_escape(tag), props
    )
}

/// The properties a PROPPATCH sets (`true`) or removes (`false`), with the
/// value sent.
fn patched_props(body: &[u8]) -> Vec<(String, String, bool)> {
    let Ok(doc) = crate::xml::Node::parse(&String::from_utf8_lossy(body)) else { return Vec::new() };
    let Some(update) = doc.find("propertyupdate") else { return Vec::new() };
    let mut out = Vec::new();
    for op in &update.children {
        let set = match op.name.as_str() {
            "set" => true,
            "remove" => false,
            _ => continue,
        };
        for prop in op.children_named("prop") {
            for c in &prop.children {
                out.push((c.name.clone(), c.text.trim().to_string(), set));
            }
        }
    }
    out
}

fn prop_tag(name: &str) -> String {
    let ns = match name {
        "favorite" | "tags" => "oc",
        "creation_time" | "upload_time" | "hidden" => "nc",
        _ => "d",
    };
    format!("<{ns}:{name}/>")
}

/// The multistatus answer of a PROPPATCH: each property with its status.
fn proppatch_answer(p: &Props, rel: &str, results: &[(String, u16)]) -> Response {
    let mut body = String::from(MULTISTATUS_OPEN);
    body.push_str(&format!("<d:response><d:href>{}</d:href>", xml_escape(&p.href(rel, false))));
    for code in [200u16, 403] {
        let props: String = results.iter().filter(|(_, c)| *c == code).map(|(n, _)| prop_tag(n)).collect();
        if !props.is_empty() {
            let text = if code == 200 { "200 OK" } else { "403 Forbidden" };
            body.push_str(&format!("<d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 {text}</d:status></d:propstat>"));
        }
    }
    body.push_str("</d:response></d:multistatus>");
    multistatus(body)
}

/// A time a client sends for `lastmodified`: Unix seconds or an HTTP date.
fn parse_time(v: &str) -> Option<i64> {
    v.parse()
        .ok()
        .or_else(|| chrono::DateTime::parse_from_rfc2822(v).ok().map(|d| d.timestamp()))
        .or_else(|| chrono::DateTime::parse_from_rfc3339(v).ok().map(|d| d.timestamp()))
}

/// PROPPATCH: marking an item as a favorite (as the apps' star does) and
/// setting its modification time are kept; other properties are accepted
/// and ignored.
fn proppatch(p: &Props, rel: &str, t: &Target, body: &[u8]) -> Response {
    let item = if t.rel.is_empty() { None } else { p.app.store.resolve_path(t.drive, &t.rel).ok().flatten() };
    if item.is_none() && !t.rel.is_empty() {
        return (StatusCode::NOT_FOUND, "").into_response();
    }
    let mut results = Vec::new();
    for (name, value, set) in patched_props(body) {
        let code = match (name.as_str(), &item) {
            ("favorite", Some(it)) => {
                let on = set && value != "0" && !value.is_empty();
                if p.app.store.set_favorite(p.user.id, it.id, on).is_ok() { 200 } else { 403 }
            }
            ("lastmodified" | "getlastmodified", Some(it)) if set => match parse_time(&value) {
                Some(ts) if t.writable && p.app.store.set_item_mtime(it.id, ts).is_ok() => 200,
                _ => 403,
            },
            _ => 200,
        };
        results.push((name, code));
    }
    proppatch_answer(p, rel, &results)
}

/// PROPPATCH where nothing can be kept (the virtual libraries folder).
fn proppatch_none(p: &Props, rel: &str, body: &[u8]) -> Response {
    let results: Vec<(String, u16)> = patched_props(body).into_iter().map(|(n, _, _)| (n, 200)).collect();
    proppatch_answer(p, rel, &results)
}

/// The byte range a `Range` header asks for, as `(start, end)` inclusive,
/// within a file of `len` bytes: `None` for no (usable) range header, an
/// error for a range outside the file. One range only, as clients send it.
fn byte_range(headers: &HeaderMap, len: u64) -> Option<Result<(u64, u64), ()>> {
    let v = headers.get(header::RANGE)?.to_str().ok()?.trim();
    let spec = v.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let range = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(Err(()));
        }
        (len.saturating_sub(n), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len.saturating_sub(1) } else { b.parse::<u64>().ok()?.min(len.saturating_sub(1)) };
        if start >= len || end < start {
            return Some(Err(()));
        }
        (start, end)
    };
    Some(Ok(range))
}

fn dav_get(app: &Shared, t: &Target, headers: &HeaderMap, head_only: bool) -> Response {
    let drive = t.drive;
    let it = match app.store.resolve_path(drive, &t.rel) {
        Ok(Some(it)) if it.kind == "file" && (t.writable || !app.store.hidden_until_approved(&it, crate::cloud::Role::Viewer).unwrap_or(true)) => it,
        Ok(_) => return (StatusCode::NOT_FOUND, "").into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let path = item_file(app, drive, it.id);
    let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let ct = HeaderValue::from_str(&item_type(&it)).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let tag = HeaderValue::from_str(&etag(&it)).unwrap();
    let common = |r: &mut Response| {
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, ct.clone());
        h.insert(header::ETAG, tag.clone());
        h.insert("OC-ETag", tag.clone());
        h.insert("OC-FileId", HeaderValue::from(it.id as u64));
        h.insert(header::LAST_MODIFIED, HeaderValue::from_str(&http_date(it.updated)).unwrap());
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        // A file opened in a browser never runs script in this origin.
        h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'"));
        h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    };
    if head_only {
        let mut r = StatusCode::OK.into_response();
        common(&mut r);
        r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        return r;
    }
    // A part of the file: media players seek this way, and interrupted
    // downloads resume.
    match byte_range(headers, len) {
        Some(Ok((start, end))) => {
            // Read while it is sent: a part can be as large as the file.
            let Ok(body) = crate::filebody::part(&path, start, end - start + 1) else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            let mut r = (StatusCode::PARTIAL_CONTENT, body).into_response();
            common(&mut r);
            r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
            r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")).unwrap());
            return r;
        }
        Some(Err(())) => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{len}")).unwrap());
            return r;
        }
        None => {}
    }
    let mut r = crate::filebody::answer(&path).unwrap_or_else(|| Vec::new().into_response());
    common(&mut r);
    r
}

fn oc_mtime(headers: &HeaderMap) -> Option<i64> {
    headers.get("X-OC-Mtime").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok())
}

fn dav_put(app: &Shared, user: &User, t: &Target, headers: &HeaderMap, body: &Bytes) -> Response {
    let drive = t.drive;
    if t.at_root() {
        return (StatusCode::CONFLICT, "").into_response();
    }
    let (dir, name) = split_parent(&t.rel);
    let parent = match app.store.ensure_folders(drive, dir, user.id) {
        Ok(p) => p,
        Err(_) => return (StatusCode::CONFLICT, "").into_response(),
    };
    let existing = app.store.child_by_name(drive, parent, name).ok().flatten();
    if existing.as_ref().map(|e| e.kind != "file").unwrap_or(false) {
        return (StatusCode::METHOD_NOT_ALLOWED, "").into_response();
    }
    if existing.as_ref().is_some_and(|e| locked(app, user, e.id)) {
        return (StatusCode::LOCKED, "").into_response();
    }
    if over_quota(app, drive, existing.as_ref().map(|e| e.size).unwrap_or(0), body.len() as i64) {
        return (StatusCode::INSUFFICIENT_STORAGE, "").into_response();
    }
    if let Err(msg) = crate::antivirus::check_file(app, &user.email, name, body) {
        return (StatusCode::FORBIDDEN, msg).into_response();
    }
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()).unwrap_or("application/octet-stream");
    let (id, created) = match &existing {
        Some(e) => {
            crate::webmail::drive_api::snapshot_version(app, drive, e.id, user.id);
            if app.store.set_file_meta(e.id, body.len() as i64, ct, user.id).is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (e.id, false)
        }
        None => match app.store.create_drive_file(drive, parent, name, body.len() as i64, ct, user.id) {
            Ok(id) => (id, true),
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        },
    };
    let file_path = item_file(app, drive, id);
    if std::fs::create_dir_all(file_path.parent().unwrap()).and_then(|_| std::fs::write(&file_path, body)).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(mt) = oc_mtime(headers) {
        let _ = app.store.set_item_mtime(id, mt);
    }
    crate::webmail::drive_api::file_changed(app, id, Some(user));
    let it = app.store.drive_item(id).ok().flatten();
    let mut r = (if created { StatusCode::CREATED } else { StatusCode::NO_CONTENT }, "").into_response();
    let h = r.headers_mut();
    if let Some(it) = &it {
        h.insert(header::ETAG, HeaderValue::from_str(&etag(it)).unwrap());
        h.insert("OC-ETag", HeaderValue::from_str(&etag(it)).unwrap());
        h.insert("OC-FileId", HeaderValue::from(it.id as u64));
    }
    if oc_mtime(headers).is_some() {
        h.insert("X-OC-MTime", HeaderValue::from_static("accepted"));
    }
    r
}

fn dav_mkcol(app: &Shared, user: &User, t: &Target) -> Response {
    if t.at_root() {
        return (StatusCode::METHOD_NOT_ALLOWED, "").into_response();
    }
    let (dir, name) = split_parent(&t.rel);
    let parent = match app.store.ensure_folders(t.drive, dir, user.id) {
        Ok(p) => p,
        Err(_) => return (StatusCode::CONFLICT, "").into_response(),
    };
    if app.store.child_by_name(t.drive, parent, name).ok().flatten().is_some() {
        return (StatusCode::METHOD_NOT_ALLOWED, "").into_response();
    }
    match app.store.create_drive_folder(t.drive, parent, name, user.id) {
        Ok(_) => (StatusCode::CREATED, "").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

/// DELETE moves the item to the drive's recycle bin, like the webmail does, so
/// a deletion made on a synced device can be undone.
fn dav_delete(app: &Shared, user: &User, t: &Target) -> Response {
    if t.at_root() {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let it = match app.store.resolve_path(t.drive, &t.rel) {
        Ok(Some(it)) => it,
        Ok(None) => return (StatusCode::NOT_FOUND, "").into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if locked(app, user, it.id) {
        return (StatusCode::LOCKED, "").into_response();
    }
    if let Err((code, msg)) = ensure_nothing_closed(app, user, &it) {
        return (code, msg).into_response();
    }
    match app.store.trash_item(it.id, user.id) {
        Ok(()) => (StatusCode::NO_CONTENT, "").into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn dest_rel(headers: &HeaderMap) -> Option<String> {
    let d = headers.get("Destination").and_then(|v| v.to_str().ok())?;
    // Destination is an absolute URL or an absolute path; reduce to the DAV rel.
    let path = if let Some(rest) = d.strip_prefix("https://").or_else(|| d.strip_prefix("http://")) {
        rest.split_once('/').map(|(_, p)| format!("/{p}")).unwrap_or_else(|| "/".to_string())
    } else {
        d.to_string()
    };
    let path = path.split('?').next().unwrap_or("");
    Some(dav_rel(path))
}

/// Moves what a MOVE or COPY replaces to the recycle bin, under the same
/// rules as deleting it.
fn replace(app: &Shared, user: &User, it: &Item) -> Result<(), (StatusCode, String)> {
    if locked(app, user, it.id) {
        return Err((StatusCode::LOCKED, String::new()));
    }
    ensure_nothing_closed(app, user, it)?;
    app.store.trash_item(it.id, user.id).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))
}

/// MOVE within a drive, or between drives (the personal drive and a library, or
/// two libraries). A replaced destination goes to its drive's recycle bin.
fn dav_move(app: &Shared, user: &User, personal: i64, src: &Target, headers: &HeaderMap) -> Response {
    if src.at_root() {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let item = match app.store.resolve_path(src.drive, &src.rel) {
        Ok(Some(it)) => it,
        Ok(None) => return (StatusCode::NOT_FOUND, "").into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if locked(app, user, item.id) {
        return (StatusCode::LOCKED, "").into_response();
    }
    let Some(dest) = dest_rel(headers) else { return (StatusCode::BAD_REQUEST, "").into_response() };
    let dst = match locate(app, user, personal, &dest) {
        Some(Loc::Drive(t)) if t.writable && !t.at_root() => t,
        Some(_) => return (StatusCode::FORBIDDEN, "").into_response(),
        None => return (StatusCode::CONFLICT, "").into_response(),
    };
    let (dir, name) = split_parent(&dst.rel);
    let parent = match app.store.ensure_folders(dst.drive, dir, user.id) {
        Ok(p) => p,
        Err(_) => return (StatusCode::CONFLICT, "").into_response(),
    };
    let overwrite = headers.get("Overwrite").and_then(|v| v.to_str().ok()) != Some("F");
    // Another drive doesn't keep the permissions of the folders in it.
    if dst.drive != src.drive
        && let Err((code, msg)) = ensure_nothing_closed(app, user, &item)
    {
        return (code, msg).into_response();
    }
    let existing = app.store.child_by_name(dst.drive, parent, name).ok().flatten().filter(|e| e.id != item.id);
    let replaced = existing.is_some();
    if let Some(e) = existing {
        if !overwrite {
            return (StatusCode::PRECONDITION_FAILED, "").into_response();
        }
        if let Err((code, msg)) = replace(app, user, &e) {
            return (code, msg).into_response();
        }
    }
    let moved = if dst.drive == src.drive {
        app.store.relocate_item(item.id, parent, name, user.id)
    } else {
        let size = app.store.subtree_file_size(item.id).unwrap_or(0);
        if over_quota(app, dst.drive, 0, size) {
            return (StatusCode::INSUFFICIENT_STORAGE, "").into_response();
        }
        app.store.move_to_drive(item.id, dst.drive, parent, name, user.id).map(|files| {
            for f in files {
                crate::webmail::drive_api::move_item_disk(app, src.drive, dst.drive, f);
            }
        })
    };
    match moved {
        Ok(()) => (if replaced { StatusCode::NO_CONTENT } else { StatusCode::CREATED }, "").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

/// COPY a file, or a folder with everything in it, within a drive or to
/// another one. A replaced destination goes to its drive's recycle bin, as
/// with MOVE. Online documents and what the account can't see are left out.
fn dav_copy(app: &Shared, user: &User, personal: i64, src: &Target, headers: &HeaderMap) -> Response {
    if src.rel.is_empty() {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let item = match app.store.resolve_path(src.drive, &src.rel) {
        Ok(Some(it)) => it,
        Ok(None) => return (StatusCode::NOT_FOUND, "").into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if item.kind == "doc" {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let Some(dest) = dest_rel(headers) else { return (StatusCode::BAD_REQUEST, "").into_response() };
    let dst = match locate(app, user, personal, &dest) {
        Some(Loc::Drive(t)) if t.writable && !t.at_root() => t,
        Some(_) => return (StatusCode::FORBIDDEN, "").into_response(),
        None => return (StatusCode::CONFLICT, "").into_response(),
    };
    let (dir, name) = split_parent(&dst.rel);
    let parent = match app.store.ensure_folders(dst.drive, dir, user.id) {
        Ok(p) => p,
        Err(_) => return (StatusCode::CONFLICT, "").into_response(),
    };
    // A folder can't be copied into itself.
    if dst.drive == src.drive && item.kind == "folder" && app.store.is_within(item.id, parent).unwrap_or(true) {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let overwrite = headers.get("Overwrite").and_then(|v| v.to_str().ok()) != Some("F");
    let existing = app.store.child_by_name(dst.drive, parent, name).ok().flatten();
    if existing.as_ref().is_some_and(|e| e.id == item.id) {
        return (StatusCode::FORBIDDEN, "").into_response();
    }
    let size = app.store.subtree_file_size(item.id).unwrap_or(0);
    if over_quota(app, dst.drive, 0, size) {
        return (StatusCode::INSUFFICIENT_STORAGE, "").into_response();
    }
    let replaced = existing.is_some();
    if let Some(e) = existing {
        if !overwrite {
            return (StatusCode::PRECONDITION_FAILED, "").into_response();
        }
        if let Err((code, msg)) = replace(app, user, &e) {
            return (code, msg).into_response();
        }
    }
    match copy_tree(app, user, src, &item, dst.drive, parent, name) {
        Ok(_) => (if replaced { StatusCode::NO_CONTENT } else { StatusCode::CREATED }, "").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

/// Copy `it` (from the drive `src` is in) as `name` under `parent` of
/// `drive`, folders with their contents. Returns the new item's id.
fn copy_tree(app: &Shared, user: &User, src: &Target, it: &Item, drive: i64, parent: Option<i64>, name: &str) -> anyhow::Result<i64> {
    if it.kind == "folder" {
        // Folder by folder from a list, not by a call for each level:
        // nothing limits how deep someone nests folders.
        let top = app.store.create_drive_folder(drive, parent, name, user.id)?;
        let mut todo = vec![(it.id, top, src.writable)];
        while let Some((from, to, writable)) = todo.pop() {
            // What a folder with its own permissions shows goes by those.
            let here = Target { drive: src.drive, rel: src.rel.clone(), writable, base: src.base.clone(), root: src.root.clone() };
            for child in app.store.drive_items(src.drive, Some(from))? {
                if child.kind == "doc" {
                    continue;
                }
                let Some((_, perms)) = entry_state(app, user, &here, &child) else { continue };
                let name = crate::cloud::clean_name(&child.name);
                if child.kind == "folder" {
                    let id = app.store.create_drive_folder(drive, Some(to), &name, user.id)?;
                    todo.push((child.id, id, perms.contains('C')));
                } else {
                    copy_tree(app, user, src, &child, drive, Some(to), &name)?;
                }
            }
        }
        return Ok(top);
    }
    let id = app.store.create_drive_file(drive, parent, name, it.size, &it.content_type, user.id)?;
    let to = item_file(app, drive, id);
    std::fs::create_dir_all(to.parent().unwrap())?;
    std::fs::copy(item_file(app, src.drive, it.id), &to)?;
    let _ = app.store.set_item_mtime(id, it.updated);
    crate::webmail::drive_api::file_changed(app, id, Some(user));
    Ok(id)
}

// ------------------------------------------------------- chunked uploads

/// The bytes of all files below a folder.
fn dir_size(dir: &std::path::Path) -> i64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries.flatten().map(|e| match e.metadata() {
        Ok(m) if m.is_dir() => dir_size(&e.path()),
        Ok(m) => m.len() as i64,
        Err(_) => 0,
    }).sum()
}

/// Remove chunked uploads that were started but not touched for two days:
/// a client that gave up leaves them behind.
pub fn purge_stale_uploads(app: &Shared) {
    let old = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 2 * 86_400);
    let Ok(users) = std::fs::read_dir(files_root(app).join("_chunks")) else { return };
    for user in users.flatten() {
        let Ok(transfers) = std::fs::read_dir(user.path()) else { continue };
        for t in transfers.flatten() {
            let path = t.path();
            let newest_old = std::fs::read_dir(&path).map(|c| c.flatten().all(|e| old(&e.path()))).unwrap_or(true);
            if old(&path) && newest_old {
                let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            }
        }
    }
}

fn chunk_dir(app: &Shared, user_id: i64, transfer: &str) -> PathBuf {
    files_root(app).join("_chunks").join(user_id.to_string()).join(transfer)
}

/// Handle the `/remote.php/dav/uploads/<user>/...` chunking-v2 namespace.
async fn uploads(app: &Shared, user: &User, drive: i64, method: &Method, rest: &str, headers: &HeaderMap, body: Bytes) -> Response {
    // rest = "<user>/<transfer>[/<chunk>]"
    let decoded: Vec<String> = rest.split('/').filter(|s| !s.is_empty()).map(pct_decode).collect();
    if decoded.len() < 2 {
        // "<user>" only — accept OPTIONS/PROPFIND trivially.
        return match method.as_str() {
            "OPTIONS" => dav_options(),
            _ => (StatusCode::NOT_FOUND, "").into_response(),
        };
    }
    let transfer = sanitize_transfer(&decoded[1]);
    let dir = chunk_dir(app, user.id, &transfer);
    match method.as_str() {
        "OPTIONS" => dav_options(),
        "MKCOL" => {
            if std::fs::create_dir_all(&dir).is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (StatusCode::CREATED, "").into_response()
        }
        "PUT" => {
            // decoded[2..] is the chunk name.
            let Some(chunk) = decoded.get(2) else { return (StatusCode::BAD_REQUEST, "").into_response() };
            let name = sanitize_transfer(chunk);
            // Unfinished uploads take room too: they count against the
            // account's storage, or the limit could be passed by never
            // finishing them.
            let waiting = dir_size(&files_root(app).join("_chunks").join(user.id.to_string()));
            if over_quota(app, drive, 0, waiting + body.len() as i64) {
                return (StatusCode::INSUFFICIENT_STORAGE, "").into_response();
            }
            if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(&name), &body)).is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            (StatusCode::CREATED, "").into_response()
        }
        "MOVE" => {
            // MOVE <uploads>/<transfer>/.file -> Destination in the user's files.
            let Some(dest) = dest_rel(headers) else { return (StatusCode::BAD_REQUEST, "").into_response() };
            match locate(app, user, drive, &dest) {
                Some(Loc::Drive(t)) if t.writable && !t.at_root() => assemble_upload(app, user, &t, &dir, headers),
                Some(_) => (StatusCode::FORBIDDEN, "").into_response(),
                None => (StatusCode::CONFLICT, "").into_response(),
            }
        }
        "DELETE" => {
            let _ = std::fs::remove_dir_all(&dir);
            (StatusCode::NO_CONTENT, "").into_response()
        }
        "PROPFIND" => {
            // Report the chunks already stored, so the client can resume.
            let acct = &user.email;
            let mut b = String::from("<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\">");
            b.push_str(&format!("<d:response><d:href>{}{}/{}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", DAV_UPLOADS, pct_encode_path(acct), pct_encode_path(&transfer)));
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                    let nm = e.file_name().to_string_lossy().into_owned();
                    b.push_str(&format!("<d:response><d:href>{}{}/{}/{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", DAV_UPLOADS, pct_encode_path(acct), pct_encode_path(&transfer), pct_encode_path(&nm), len));
                }
            }
            b.push_str("</d:multistatus>");
            (StatusCode::MULTI_STATUS, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], b).into_response()
        }
        _ => (StatusCode::METHOD_NOT_ALLOWED, "").into_response(),
    }
}

/// A transfer or chunk name as one safe path segment. A name of dots only
/// (`.`, `..`) would point at the folder itself or the one above, which
/// holds everyone's unfinished uploads.
fn sanitize_transfer(s: &str) -> String {
    let name: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.').take(128).collect();
    if name.chars().all(|c| c == '.') { "_".repeat(name.len().max(1)) } else { name }
}

fn assemble_upload(app: &Shared, user: &User, t: &Target, dir: &std::path::Path, headers: &HeaderMap) -> Response {
    let (drive, dest) = (t.drive, t.rel.as_str());
    // Collect chunk files, excluding the ".file" marker, sorted numerically.
    let mut chunks: Vec<(u64, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return (StatusCode::NOT_FOUND, "").into_response() };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == ".file" {
            continue;
        }
        let key: u64 = name.parse().unwrap_or(0);
        chunks.push((key, e.path()));
    }
    chunks.sort_by_key(|(k, _)| *k);
    let assembled: i64 = chunks.iter().map(|(_, p)| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) as i64).sum();

    let (parent_dir, fname) = split_parent(dest);
    let parent = match app.store.ensure_folders(drive, parent_dir, user.id) {
        Ok(p) => p,
        Err(_) => return (StatusCode::CONFLICT, "").into_response(),
    };
    let existing = app.store.child_by_name(drive, parent, fname).ok().flatten();
    if existing.as_ref().is_some_and(|e| locked(app, user, e.id)) {
        return (StatusCode::LOCKED, "").into_response();
    }
    if over_quota(app, drive, existing.as_ref().map(|e| e.size).unwrap_or(0), assembled) {
        let _ = std::fs::remove_dir_all(dir);
        return (StatusCode::INSUFFICIENT_STORAGE, "").into_response();
    }
    // The whole file is checked for viruses when it isn't too large for that.
    if assembled as u64 <= u64::from(app.antivirus().max_mb) * 1024 * 1024 {
        let whole: Vec<u8> = chunks.iter().flat_map(|(_, p)| std::fs::read(p).unwrap_or_default()).collect();
        if let Err(msg) = crate::antivirus::check_file(app, &user.email, fname, &whole) {
            let _ = std::fs::remove_dir_all(dir);
            return (StatusCode::FORBIDDEN, msg).into_response();
        }
    }
    // Chunks come without a type: the name decides, as in Nextcloud.
    let ct = crate::cloud::type_for_name(fname).unwrap_or("application/octet-stream");
    let id = match &existing {
        Some(e) if e.kind == "file" => {
            // Keep the previous contents as a version before overwriting.
            crate::webmail::drive_api::snapshot_version(app, drive, e.id, user.id);
            e.id
        }
        Some(_) => return (StatusCode::METHOD_NOT_ALLOWED, "").into_response(),
        None => match app.store.create_drive_file(drive, parent, fname, 0, ct, user.id) {
            Ok(id) => id,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        },
    };
    let out_path = item_file(app, drive, id);
    let _ = std::fs::create_dir_all(out_path.parent().unwrap());
    let Ok(mut out) = std::fs::File::create(&out_path) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    let mut total: i64 = 0;
    for (_, p) in &chunks {
        let data = std::fs::read(p).unwrap_or_default();
        total += data.len() as i64;
        if out.write_all(&data).is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let created = existing.is_none();
    let _ = app.store.set_file_meta(id, total, ct, user.id);
    if let Some(mt) = oc_mtime(headers) {
        let _ = app.store.set_item_mtime(id, mt);
    }
    let _ = std::fs::remove_dir_all(dir);
    crate::webmail::drive_api::file_changed(app, id, Some(user));
    let it = app.store.drive_item(id).ok().flatten();
    let mut r = (if created { StatusCode::CREATED } else { StatusCode::NO_CONTENT }, "").into_response();
    let h = r.headers_mut();
    if let Some(it) = &it {
        h.insert(header::ETAG, HeaderValue::from_str(&etag(it)).unwrap());
        h.insert("OC-ETag", HeaderValue::from_str(&etag(it)).unwrap());
        h.insert("OC-FileId", HeaderValue::from(it.id as u64));
    }
    if oc_mtime(headers).is_some() {
        h.insert("X-OC-MTime", HeaderValue::from_static("accepted"));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use axum::body::Bytes;
    use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
    use base64::Engine;

    fn basic(email: &str, secret: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        let enc = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{secret}"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Basic {enc}")).unwrap());
        h
    }

    async fn body_string(r: Response) -> String {
        let b = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&b).into_owned()
    }

    fn m(s: &str) -> Method {
        Method::from_bytes(s.as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn status_reports_installed() {
        let (app, _u) = App::test();
        let r = handle(app, Method::GET, "/status.php", "", &HeaderMap::new(), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(body_string(r).await.contains("\"installed\":true"));
    }

    #[test]
    fn an_account_keeps_a_bounded_number_of_app_passwords() {
        let (app, user) = App::test();
        let s = &app.store;
        // One that is in use, then far more than an account keeps.
        let used = s.create_app_password(user.id, "Phone").unwrap();
        s.db().execute("UPDATE app_passwords SET created = created - 500, last_used = ?1 WHERE user_id = ?2", params![now() + 5, user.id]).unwrap();
        let mut made = Vec::new();
        for n in 0..(MAX_APP_PASSWORDS + 20) {
            made.push(s.create_app_password(user.id, "Paperless").unwrap());
            // Each a little newer than the one before.
            s.db().execute("UPDATE app_passwords SET created = created - 400 + ?1 WHERE token = ?2", params![n, crate::store::kept_token(made.last().unwrap())]).unwrap();
        }
        assert_eq!(s.app_passwords(user.id).unwrap().len() as i64, MAX_APP_PASSWORDS);
        // The one in use and the newest stay; the oldest unused ones went.
        assert_eq!(s.app_password_user(&used).unwrap(), Some(user.id));
        assert_eq!(s.app_password_user(made.last().unwrap()).unwrap(), Some(user.id));
        assert_eq!(s.app_password_user(&made[0]).unwrap(), None);
        // Other accounts are not touched.
        let other = s.create_user("other@example.com", "Other", "pw-Other-123", "user").unwrap().id;
        let theirs = s.create_app_password(other, "Phone").unwrap();
        s.create_mail_app_password(user.id, "Outlook").unwrap();
        assert_eq!(s.app_password_user(&theirs).unwrap(), Some(other));
        assert_eq!(s.app_passwords(user.id).unwrap().len() as i64, MAX_APP_PASSWORDS);
    }

    /// Granting in the browser: the desktop client gets the account by
    /// polling; on Android the page leads back to the app with it.
    #[tokio::test]
    async fn login_flow_grant_in_the_browser() {
        let (app, user) = App::test();
        let mut st = app.store.settings(user.id).unwrap();
        st.nextcloud = true;
        app.store.set_settings(user.id, &st).unwrap();
        let start = |app: Shared| async move {
            let v: serde_json::Value = serde_json::from_str(&body_string(handle(app, Method::POST, "/index.php/login/v2", "", &HeaderMap::new(), Bytes::new()).await).await).unwrap();
            let login = v["login"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
            (login, v["poll"]["token"].as_str().unwrap().to_string())
        };
        let form = Bytes::from(format!("user={}&password=secret&code=", user.email.replace('@', "%40")));
        let browser = |ua: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::USER_AGENT, HeaderValue::from_str(ua).unwrap());
            h.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("de-DE,de;q=0.9"));
            h
        };
        // Desktop: the page says so, the poll brings the account.
        let (login, poll) = start(app.clone()).await;
        let page = body_string(handle(app.clone(), Method::POST, &format!("/index.php/login/v2/flow/{login}"), "", &browser("Mozilla/5.0 (Windows NT 10.0) Firefox/133.0"), form.clone()).await).await;
        assert!(page.contains("Konto verbunden") && !page.contains("nc://"), "{page}");
        let r = body_string(handle(app.clone(), Method::POST, "/index.php/login/v2/poll", "", &HeaderMap::new(), Bytes::from(format!("token={poll}"))).await).await;
        assert!(r.contains("appPassword"), "{r}");
        // Android: back to the app with the sign-in; polling gets nothing (no second account).
        let (login, poll) = start(app.clone()).await;
        let r = handle(app.clone(), Method::POST, &format!("/index.php/login/v2/flow/{login}"), "", &browser("Mozilla/5.0 (Linux; Android 14) Chrome/131.0 Mobile"), form.clone()).await;
        let csp = r.headers()["content-security-policy"].to_str().unwrap().to_string();
        let page = body_string(r).await;
        // The browser runs the page's own script and no other.
        let script = page.split("<script>").nth(1).and_then(|x| x.split("</script>").next()).unwrap();
        assert!(csp.contains(&format!("script-src {};", crate::i18n::script_hash(script))), "{csp}");
        let link = page.split("href=\"").nth(1).unwrap().split('"').next().unwrap().replace("&amp;", "&");
        assert!(link.starts_with("nc://login/server:https%3A%2F%2F") && link.contains(&format!("&user:{}", user.email.replace('@', "%40"))) && link.contains("&password:"), "{link}");
        let pw = link.rsplit("password:").next().unwrap();
        assert_eq!(app.store.app_password_user(pw).unwrap(), Some(user.id));
        let r = handle(app.clone(), Method::POST, "/index.php/login/v2/poll", "", &HeaderMap::new(), Bytes::from(format!("token={poll}"))).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // iOS: the app polls with the token in the query string and an empty body.
        let (login, poll) = start(app.clone()).await;
        let page = body_string(handle(app.clone(), Method::POST, &format!("/index.php/login/v2/flow/{login}"), "", &browser("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) Version/18.1 Mobile/15E148 Safari/604.1"), form.clone()).await).await;
        assert!(page.contains("Konto verbunden"), "{page}");
        let r = body_string(handle(app.clone(), Method::POST, "/index.php/login/v2/poll", &format!("token={poll}"), &HeaderMap::new(), Bytes::new()).await).await;
        assert!(r.contains("appPassword"), "{r}");
        // Signed in with an app password made in the web app: the client
        // keeps that one, no further one is made.
        let made = app.store.create_mail_app_password(user.id, "Laptop").unwrap();
        let before = app.store.app_passwords(user.id).unwrap().len();
        let (login, poll) = start(app.clone()).await;
        let form = Bytes::from(format!("user={}&password={}&code=", user.email.replace('@', "%40"), made.replace(' ', "+")));
        let page = body_string(handle(app.clone(), Method::POST, &format!("/index.php/login/v2/flow/{login}"), "", &browser("Mozilla/5.0 (Windows NT 10.0) Firefox/133.0"), form).await).await;
        assert!(page.contains("Konto verbunden"), "{page}");
        let r: serde_json::Value = serde_json::from_str(&body_string(handle(app.clone(), Method::POST, "/index.php/login/v2/poll", "", &HeaderMap::new(), Bytes::from(format!("token={poll}"))).await).await).unwrap();
        assert_eq!(r["appPassword"].as_str(), Some(made.replace(' ', "").as_str()));
        assert_eq!(app.store.app_passwords(user.id).unwrap().len(), before);
    }

    #[tokio::test]
    async fn webdav_requires_auth() {
        let (app, _u) = App::test();
        let r = handle(app, m("PROPFIND"), "/remote.php/dav/files/x/", "", &HeaderMap::new(), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn webdav_mkcol_propfind_and_put_get() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        // The Nextcloud interface is off by default; enable it for this user.
        let mut st = app.store.settings(user.id).unwrap();
        st.nextcloud = true;
        app.store.set_settings(user.id, &st).unwrap();
        let pw = app.store.create_app_password(user.id, "t").unwrap();
        let auth = basic(&user.email, &pw);
        let root = format!("/remote.php/dav/files/{}/", user.email);

        // Create a folder, then it shows up in a PROPFIND of the root.
        let mkcol = format!("/remote.php/dav/files/{}/Photos", user.email);
        let r = handle(app.clone(), m("MKCOL"), &mkcol, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let drive = app.store.ensure_personal_drive(user.id).unwrap();
        assert!(app.store.resolve_path(drive, "Photos").unwrap().is_some());

        let mut pf = auth.clone();
        pf.insert("Depth", HeaderValue::from_static("1"));
        let r = handle(app.clone(), m("PROPFIND"), &root, "", &pf, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::MULTI_STATUS);
        assert!(body_string(r).await.contains("Photos"));

        // Upload a file and read it back.
        let put = format!("/remote.php/dav/files/{}/Photos/a.txt", user.email);
        let r = handle(app.clone(), m("PUT"), &put, "", &auth, Bytes::from_static(b"hello")).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let r = handle(app.clone(), Method::GET, &put, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_string(r).await, "hello");

        // Delete removes it from the tree and puts it in the recycle bin.
        let r = handle(app.clone(), m("DELETE"), &put, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(app.store.resolve_path(drive, "Photos/a.txt").unwrap().is_none());
        assert_eq!(app.store.trashed_items(drive).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn ocs_json(r: Response) -> serde_json::Value {
        serde_json::from_str(&body_string(r).await).unwrap()
    }

    #[tokio::test]
    async fn share_links_through_the_nextcloud_share_api() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let drive = app.store.ensure_personal_drive(user.id).unwrap();
        let folder = app.store.create_drive_folder(drive, None, "Fotos", user.id).unwrap();
        let api = "/ocs/v2.php/apps/files_sharing/api/v1/shares";

        // The capabilities announce public links.
        let caps = ocs_json(handle(app.clone(), Method::GET, "/ocs/v1.php/cloud/capabilities", "format=json", &auth, Bytes::new()).await).await;
        assert_eq!(caps["ocs"]["data"]["capabilities"]["files_sharing"]["public"]["enabled"], true);

        // A file drop with a password and an expiry date, as the app sends it.
        let mut form = auth.clone();
        form.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
        let r = handle(app.clone(), Method::POST, api, "format=json", &form, Bytes::from_static(b"path=%2FFotos&shareType=3&permissions=4&password=geheim123&expireDate=2099-05-01&label=Upload")).await;
        assert_eq!(r.status(), StatusCode::OK);
        let v = ocs_json(r).await;
        let share = &v["ocs"]["data"];
        assert_eq!(share["permissions"], 4);
        assert_eq!(share["path"], "/Fotos");
        assert_eq!(share["label"], "Upload");
        assert_eq!(share["expiration"], "2099-05-01 00:00:00");
        assert!(share["share_with"].is_string());
        let id = share["id"].as_str().unwrap().to_string();
        let token = share["token"].as_str().unwrap().to_string();
        assert!(app.store.link_options(&token).unwrap().upload_only);
        assert!(app.store.link_password_hash(&token).unwrap().is_some());

        // The folder shows as shared by link in the apps.
        let r = handle(app.clone(), m("PROPFIND"), &format!("/remote.php/dav/files/{}/", user.email), "", &with_depth(&auth, "1"), Bytes::new()).await;
        assert!(body_string(r).await.contains("<oc:share-type>3</oc:share-type>"));

        // Listed for the folder, and for nothing else.
        let v = ocs_json(handle(app.clone(), Method::GET, api, "format=json&path=%2FFotos", &auth, Bytes::new()).await).await;
        assert_eq!(v["ocs"]["data"].as_array().unwrap().len(), 1);
        let v = ocs_json(handle(app.clone(), Method::GET, api, "format=json&path=%2FFotos&subfiles=true", &auth, Bytes::new()).await).await;
        assert!(v["ocs"]["data"].as_array().unwrap().is_empty());

        // Made view-only, without a password and an expiry.
        let one = format!("{api}/{id}");
        let r = handle(app.clone(), Method::PUT, &one, "format=json", &form, Bytes::from_static(b"permissions=1")).await;
        assert_eq!(ocs_json(r).await["ocs"]["data"]["permissions"], 1);
        handle(app.clone(), Method::PUT, &one, "", &form, Bytes::from_static(b"password=")).await;
        let r = handle(app.clone(), Method::PUT, &one, "", &form, Bytes::from_static(b"expireDate=")).await;
        let v = ocs_json(r).await;
        assert!(v["ocs"]["data"]["expiration"].is_null() && v["ocs"]["data"]["share_with"].is_null());

        // Other accounts don't see it; revoking removes it.
        let other = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let r = handle(app.clone(), Method::GET, &one, "", &nc_auth(&app, &other), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = handle(app.clone(), Method::DELETE, &one, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(app.store.item_links(folder).unwrap().is_empty());

        // Sharing with people isn't offered here.
        let r = handle(app.clone(), Method::POST, api, "", &form, Bytes::from_static(b"path=%2FFotos&shareType=0&shareWith=bob")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Turn on the Nextcloud interface for a user and return Basic auth headers.
    fn nc_auth(app: &crate::app::Shared, user: &crate::store::User) -> HeaderMap {
        let mut st = app.store.settings(user.id).unwrap();
        st.nextcloud = true;
        app.store.set_settings(user.id, &st).unwrap();
        let pw = app.store.create_app_password(user.id, "t").unwrap();
        basic(&user.email, &pw)
    }

    fn with_depth(h: &HeaderMap, d: &'static str) -> HeaderMap {
        let mut h = h.clone();
        h.insert("Depth", HeaderValue::from_static(d));
        h
    }

    #[tokio::test]
    async fn restricted_folder_shared_with_a_non_member() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, owner) = App::test_in(dir.clone());
        let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
        let lib = app.store.create_library(owner.id, "Team").unwrap();
        let owner_auth = nc_auth(&app, &owner);
        let auth = nc_auth(&app, &eve);
        let ohome = format!("/remote.php/dav/files/{}/", owner.email);
        let home = format!("/remote.php/dav/files/{}/", eve.email);
        for p in ["Projekte/Alpha/plan.txt", "Projekte/Beta/geheim.txt"] {
            let r = handle(app.clone(), m("PUT"), &format!("{ohome}Ondura%20Sites/Team/{p}"), "", &owner_auth, Bytes::from_static(b"x")).await;
            assert_eq!(r.status(), StatusCode::CREATED);
        }
        let alpha = app.store.resolve_path(lib, "Projekte/Alpha").unwrap().unwrap().id;
        app.store.set_restricted(alpha, true).unwrap();
        app.store.set_item_acl(alpha, eve.id, crate::cloud::Role::Editor).unwrap();
        // Eve isn't in the library, but its folder Alpha shows under Ondura Sites.
        let r = handle(app.clone(), m("PROPFIND"), &format!("{home}Ondura%20Sites/"), "", &with_depth(&auth, "1"), Bytes::new()).await;
        let listing = body_string(r).await;
        assert!(listing.contains("Alpha%20%28Team%29") && !listing.contains("Ondura%20Sites/Team/"), "{listing}");
        let base = format!("{home}Ondura%20Sites/Alpha%20%28Team%29/");
        let r = handle(app.clone(), m("PROPFIND"), &base, "", &with_depth(&auth, "1"), Bytes::new()).await;
        let listing = body_string(r).await;
        assert!(listing.contains("Alpha%20%28Team%29/plan.txt") && !listing.contains("Projekte"), "{listing}");
        let r = handle(app.clone(), Method::GET, &format!("{base}plan.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "x");
        let r = handle(app.clone(), m("PUT"), &format!("{base}neu.txt"), "", &auth, Bytes::from_static(b"n")).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert!(app.store.resolve_path(lib, "Projekte/Alpha/neu.txt").unwrap().is_some());
        // The folder itself can't go, and nothing beside it is reachable.
        let r = handle(app.clone(), m("DELETE"), &base, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = handle(app.clone(), Method::GET, &format!("{base}../Beta/geheim.txt"), "", &auth, Bytes::new()).await;
        assert_ne!(r.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restricted_folders_and_checkouts_apply_over_webdav() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, owner) = App::test_in(dir.clone());
        let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let lib = app.store.create_library(owner.id, "Team").unwrap();
        app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
        let owner_auth = nc_auth(&app, &owner);
        let auth = nc_auth(&app, &bob);
        let ohome = format!("/remote.php/dav/files/{}/", owner.email);
        let home = format!("/remote.php/dav/files/{}/", bob.email);

        let r = handle(app.clone(), m("PUT"), &format!("{ohome}Ondura%20Sites/Team/HR/salaries.txt"), "", &owner_auth, Bytes::from_static(b"x")).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let r = handle(app.clone(), m("PUT"), &format!("{ohome}Ondura%20Sites/Team/Open/spec.txt"), "", &owner_auth, Bytes::from_static(b"v1")).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let hr = app.store.resolve_path(lib, "HR").unwrap().unwrap().id;
        app.store.set_restricted(hr, true).unwrap();
        app.store.remove_item_acl(hr, bob.id).unwrap();

        // Bob doesn't see HR at all, but still sees and edits the rest.
        let r = handle(app.clone(), m("PROPFIND"), &format!("{home}Ondura%20Sites/Team/"), "", &with_depth(&auth, "1"), Bytes::new()).await;
        let listing = body_string(r).await;
        assert!(listing.contains("/Open/") && !listing.contains("/HR/"));
        let r = handle(app.clone(), Method::GET, &format!("{home}Ondura%20Sites/Team/HR/salaries.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = handle(app.clone(), m("PUT"), &format!("{home}Ondura%20Sites/Team/HR/new.txt"), "", &auth, Bytes::from_static(b"x")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        // Read-only on the folder: listed, readable, not writable.
        app.store.set_item_acl(hr, bob.id, crate::cloud::Role::Viewer).unwrap();
        let r = handle(app.clone(), Method::GET, &format!("{home}Ondura%20Sites/Team/HR/salaries.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "x");
        let r = handle(app.clone(), m("DELETE"), &format!("{home}Ondura%20Sites/Team/HR/salaries.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        // A file checked out by the owner can't be changed by Bob until it's checked in.
        let spec = app.store.resolve_path(lib, "Open/spec.txt").unwrap().unwrap().id;
        app.store.check_out(spec, owner.id).unwrap();
        let put = format!("{home}Ondura%20Sites/Team/Open/spec.txt");
        let r = handle(app.clone(), m("PUT"), &put, "", &auth, Bytes::from_static(b"v2")).await;
        assert_eq!(r.status(), StatusCode::LOCKED);
        let r = handle(app.clone(), m("DELETE"), &format!("{home}Ondura%20Sites/Team/Open"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::LOCKED);
        let r = handle(app.clone(), m("PUT"), &format!("{ohome}Ondura%20Sites/Team/Open/spec.txt"), "", &owner_auth, Bytes::from_static(b"v2")).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        app.store.check_in(spec).unwrap();
        let r = handle(app.clone(), m("PUT"), &put, "", &auth, Bytes::from_static(b"v3")).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn libraries_appear_under_ondura_sites_and_are_writable() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);

        // Without libraries there is no Ondura Sites folder in the home.
        let r = handle(app.clone(), m("PROPFIND"), &home, "", &with_depth(&auth, "1"), Bytes::new()).await;
        let b = body_string(r).await;
        assert!(!b.contains("Ondura Sites") && !b.contains("Ondura%20Sites"));

        let lib = app.store.create_library(user.id, "Team").unwrap();
        let r = handle(app.clone(), m("PROPFIND"), &home, "", &with_depth(&auth, "1"), Bytes::new()).await;
        assert!(body_string(r).await.contains("/Ondura%20Sites/"));
        let libs = format!("{home}Ondura%20Sites/");
        let r = handle(app.clone(), m("PROPFIND"), &libs, "", &with_depth(&auth, "1"), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::MULTI_STATUS);
        assert!(body_string(r).await.contains("/Ondura%20Sites/Team/"));

        // Write into the library and read it back; it lands in the library drive.
        let put = format!("{home}Ondura%20Sites/Team/Docs/plan.txt");
        let r = handle(app.clone(), m("PUT"), &put, "", &auth, Bytes::from_static(b"plan")).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert!(app.store.resolve_path(lib, "Docs/plan.txt").unwrap().is_some());
        let r = handle(app.clone(), Method::GET, &put, "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "plan");
        // The folder's old name still reaches the libraries, but isn't listed.
        let r = handle(app.clone(), Method::GET, &format!("{home}SharePoint/Team/Docs/plan.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "plan");
        let r = handle(app.clone(), m("PROPFIND"), &home, "", &with_depth(&auth, "1"), Bytes::new()).await;
        assert!(!body_string(r).await.contains("SharePoint"));

        // Nothing can be created directly in the virtual folder, and an unknown
        // library is not found.
        let r = handle(app.clone(), m("MKCOL"), &format!("{home}Ondura%20Sites/New"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = handle(app.clone(), m("PROPFIND"), &format!("{home}Ondura%20Sites/Nope/"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn viewers_can_read_but_not_write_a_library() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, owner) = App::test_in(dir.clone());
        let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let lib = app.store.create_library(owner.id, "Team").unwrap();
        app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Viewer).unwrap();
        let owner_auth = nc_auth(&app, &owner);
        let bob_auth = nc_auth(&app, &bob);

        let put = format!("/remote.php/dav/files/{}/Ondura%20Sites/Team/a.txt", owner.email);
        let r = handle(app.clone(), m("PUT"), &put, "", &owner_auth, Bytes::from_static(b"hi")).await;
        assert_eq!(r.status(), StatusCode::CREATED);

        let bob_file = format!("/remote.php/dav/files/{}/Ondura%20Sites/Team/a.txt", bob.email);
        let r = handle(app.clone(), Method::GET, &bob_file, "", &bob_auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "hi");
        for method in ["PUT", "DELETE", "MKCOL"] {
            let r = handle(app.clone(), m(method), &bob_file, "", &bob_auth, Bytes::from_static(b"x")).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method}");
        }
        // The listing advertises read-only permissions.
        let r = handle(app.clone(), m("PROPFIND"), &format!("/remote.php/dav/files/{}/Ondura%20Sites/Team/", bob.email), "", &with_depth(&bob_auth, "1"), Bytes::new()).await;
        assert!(body_string(r).await.contains("<oc:permissions>G</oc:permissions>"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A library folder with its own permissions stays closed to an editor
    /// of the library who isn't on them, whatever they do to the folder
    /// above it.
    #[tokio::test]
    async fn closed_folders_are_not_taken_along() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, owner) = App::test_in(dir.clone());
        let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let lib = app.store.create_library(owner.id, "Team").unwrap();
        app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
        let (owner_auth, bob_auth) = (nc_auth(&app, &owner), nc_auth(&app, &bob));
        let theirs = |u: &User| format!("/remote.php/dav/files/{}/Ondura%20Sites/Team", u.email);
        for (path, text) in [("Open/a.txt", "open"), ("Open/Closed/b.txt", "secret"), ("Other/c.txt", "other")] {
            let r = handle(app.clone(), m("PUT"), &format!("{}/{path}", theirs(&owner)), "", &owner_auth, Bytes::from_static(text.as_bytes())).await;
            assert_eq!(r.status(), StatusCode::CREATED);
        }
        let at = |p: &str| app.store.resolve_path(lib, p).unwrap();
        let (open, closed, file) = (at("Open").unwrap(), at("Open/Closed").unwrap(), at("Open/Closed/b.txt").unwrap());
        app.store.set_restricted(closed.id, true).unwrap();
        app.store.remove_item_acl(closed.id, bob.id).unwrap();

        let to = |auth: &HeaderMap, dest: String| {
            let mut h = auth.clone();
            h.insert("Destination", HeaderValue::from_str(&dest).unwrap());
            h
        };
        let home = format!("/remote.php/dav/files/{}", bob.email);
        let src = format!("{}/Open", theirs(&bob));
        // Not into the own files, where the permissions would be gone …
        let r = handle(app.clone(), m("MOVE"), &src, "", &to(&bob_auth, format!("{home}/Mine")), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // … not into the bin, by deleting or by replacing it …
        assert_eq!(handle(app.clone(), m("DELETE"), &src, "", &bob_auth, Bytes::new()).await.status(), StatusCode::FORBIDDEN);
        for method in ["MOVE", "COPY"] {
            let r = handle(app.clone(), m(method), &format!("{}/Other", theirs(&bob)), "", &to(&bob_auth, src.clone()), Bytes::new()).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method}");
        }
        let del = |item: i64| Bytes::from(serde_json::json!({ "item": item }).to_string());
        assert_eq!(crate::webmail::drive_api::delete_item(&app, &bob, &del(open.id)).unwrap_err().0, StatusCode::FORBIDDEN);
        assert!(at("Open/Closed/b.txt").is_some());
        // … and a copy has only what Bob sees.
        let r = handle(app.clone(), m("COPY"), &src, "", &to(&bob_auth, format!("{home}/Copy")), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let mine = app.store.ensure_personal_drive(bob.id).unwrap();
        assert!(app.store.resolve_path(mine, "Copy/a.txt").unwrap().is_some() && app.store.resolve_path(mine, "Copy/Closed").unwrap().is_none());
        // Within the library it keeps its permissions, so it may move there.
        let r = handle(app.clone(), m("MOVE"), &src, "", &to(&bob_auth, format!("{}/Moved", theirs(&bob))), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert!(app.store.is_restricted(closed.id).unwrap() && app.store.item_role(bob.id, lib, Some(file.id)).unwrap().is_none());

        // Emptying the bin leaves what Bob doesn't see there, and what the
        // owner deleted with a closed folder in it.
        let drive = Bytes::from(serde_json::json!({ "drive": lib }).to_string());
        app.store.trash_item(file.id, owner.id).unwrap();
        app.store.trash_item(open.id, owner.id).unwrap();
        app.store.trash_item(at("Other").unwrap().id, bob.id).unwrap();
        assert_eq!(crate::webmail::drive_api::trash_delete(&app, &bob, &del(open.id)).unwrap_err().0, StatusCode::FORBIDDEN);
        crate::webmail::drive_api::trash_empty(&app, &bob, &drive).unwrap();
        let mut left: Vec<String> = app.store.trashed_items(lib).unwrap().into_iter().map(|i| i.name).collect();
        left.sort();
        assert_eq!(left, ["Moved", "b.txt"]);
        // A file of a closed folder doesn't come back outside of it.
        app.store.trash_item(closed.id, owner.id).unwrap();
        app.store.restore_item(open.id).unwrap();
        assert_eq!(crate::webmail::drive_api::restore_item(&app, &owner, &del(file.id)).unwrap_err().0, StatusCode::CONFLICT);
        crate::webmail::drive_api::restore_item(&app, &owner, &del(closed.id)).unwrap();
        crate::webmail::drive_api::restore_item(&app, &owner, &del(file.id)).unwrap();
        assert_eq!(app.store.drive_item(file.id).unwrap().unwrap().parent_id, Some(closed.id));
        // The owner empties all of it.
        app.store.trash_item(open.id, owner.id).unwrap();
        crate::webmail::drive_api::trash_empty(&app, &owner, &drive).unwrap();
        assert!(app.store.trashed_items(lib).unwrap().is_empty() && app.store.drive_item(file.id).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn move_between_personal_drive_and_library() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let lib = app.store.create_library(user.id, "Team").unwrap();
        let personal = app.store.ensure_personal_drive(user.id).unwrap();
        let home = format!("/remote.php/dav/files/{}/", user.email);

        let src = format!("{home}Old/report.txt");
        handle(app.clone(), m("PUT"), &src, "", &auth, Bytes::from_static(b"v1")).await;
        // Overwrite once so the file carries a version that has to move too.
        handle(app.clone(), m("PUT"), &src, "", &auth, Bytes::from_static(b"v2")).await;
        let id = app.store.resolve_path(personal, "Old/report.txt").unwrap().unwrap().id;
        assert_eq!(app.store.item_versions(id).unwrap().len(), 1);

        // Move the whole folder into the library under a new name.
        let mut h = auth.clone();
        h.insert("Destination", HeaderValue::from_str(&format!("https://mail.example.com{home}Ondura%20Sites/Team/Archive")).unwrap());
        let r = handle(app.clone(), m("MOVE"), &format!("{home}Old"), "", &h, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert!(app.store.resolve_path(personal, "Old").unwrap().is_none());
        assert!(app.store.resolve_path(lib, "Archive/report.txt").unwrap().is_some());

        // The contents (and its version) followed the item to the library.
        let r = handle(app.clone(), Method::GET, &format!("{home}Ondura%20Sites/Team/Archive/report.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "v2");
        let item = app.store.drive_item(id).unwrap().unwrap();
        assert_eq!(item.drive_id, lib);
        assert_eq!(app.store.item_versions(id).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn folder_etag_changes_when_its_contents_change() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        handle(app.clone(), m("MKCOL"), &format!("{home}A"), "", &auth, Bytes::new()).await;
        handle(app.clone(), m("MKCOL"), &format!("{home}A/B"), "", &auth, Bytes::new()).await;

        let tag_of = |body: String| -> String {
            // The first response is the folder itself.
            let s = body.split("<d:getetag>").nth(1).unwrap();
            s.split("</d:getetag>").next().unwrap().to_string()
        };
        let a = format!("{home}A/");
        let before = tag_of(body_string(handle(app.clone(), m("PROPFIND"), &a, "", &with_depth(&auth, "0"), Bytes::new()).await).await);
        // A change two levels down must change A's ETag.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        handle(app.clone(), m("PUT"), &format!("{home}A/B/new.txt"), "", &auth, Bytes::from_static(b"x")).await;
        let after = tag_of(body_string(handle(app.clone(), m("PROPFIND"), &a, "", &with_depth(&auth, "0"), Bytes::new()).await).await);
        assert_ne!(before, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn chunked_upload_into_a_library() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let lib = app.store.create_library(user.id, "Team").unwrap();
        let up = format!("/remote.php/dav/uploads/{}/tx1", user.email);
        assert_eq!(handle(app.clone(), m("MKCOL"), &up, "", &auth, Bytes::new()).await.status(), StatusCode::CREATED);
        handle(app.clone(), m("PUT"), &format!("{up}/00001"), "", &auth, Bytes::from_static(b"hello ")).await;
        handle(app.clone(), m("PUT"), &format!("{up}/00002"), "", &auth, Bytes::from_static(b"world")).await;
        let mut h = auth.clone();
        h.insert("Destination", HeaderValue::from_str(&format!("/remote.php/dav/files/{}/Ondura%20Sites/Team/big.bin", user.email)).unwrap());
        let r = handle(app.clone(), m("MOVE"), &format!("{up}/.file"), "", &h, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let it = app.store.resolve_path(lib, "big.bin").unwrap().unwrap();
        assert_eq!(it.size, 11);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn with_dest(h: &HeaderMap, dest: &str) -> HeaderMap {
        let mut h = h.clone();
        h.insert("Destination", HeaderValue::from_str(dest).unwrap());
        h
    }

    #[tokio::test]
    async fn favorites_properties_and_filter_report() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        handle(app.clone(), m("MKCOL"), &format!("{home}Docs"), "", &auth, Bytes::new()).await;
        handle(app.clone(), m("PUT"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::from_static(b"a")).await;
        let patch = r#"<?xml version="1.0"?><d:propertyupdate xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:set><d:prop><oc:favorite>1</oc:favorite></d:prop></d:set></d:propertyupdate>"#;
        let r = handle(app.clone(), m("PROPPATCH"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::from_static(patch.as_bytes())).await;
        assert_eq!(r.status(), StatusCode::MULTI_STATUS);
        assert!(body_string(r).await.contains("<oc:favorite/>"));

        let body = body_string(handle(app.clone(), m("PROPFIND"), &format!("{home}Docs/"), "", &with_depth(&auth, "1"), Bytes::new()).await).await;
        assert!(body.contains("<oc:favorite>1</oc:favorite>"));
        assert!(body.contains("<oc:fileid>"));
        assert!(body.contains("<d:getcontenttype>text/plain</d:getcontenttype>"));
        assert!(body.contains("<oc:size>1</oc:size>"));

        let report = r#"<?xml version="1.0"?><oc:filter-files xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getetag/></d:prop><oc:filter-rules><oc:favorite>1</oc:favorite></oc:filter-rules></oc:filter-files>"#;
        let body = body_string(handle(app.clone(), m("REPORT"), &home, "", &auth, Bytes::from_static(report.as_bytes())).await).await;
        assert!(body.contains("/Docs/a.txt</d:href>"));
        // Below another folder it isn't found.
        let body = body_string(handle(app.clone(), m("REPORT"), &format!("{home}Other/"), "", &auth, Bytes::from_static(report.as_bytes())).await).await;
        assert!(!body.contains("a.txt"));

        // Taking the star off.
        let unpatch = patch.replace("<d:set>", "<d:remove>").replace("</d:set>", "</d:remove>");
        handle(app.clone(), m("PROPPATCH"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::from(unpatch)).await;
        assert!(app.store.favorite_ids(user.id).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn search_for_media_and_names() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        handle(app.clone(), m("MKCOL"), &format!("{home}Camera"), "", &auth, Bytes::new()).await;
        handle(app.clone(), m("PUT"), &format!("{home}Camera/IMG_1.jpg"), "", &auth, Bytes::from_static(b"jpg")).await;
        handle(app.clone(), m("PUT"), &format!("{home}Camera/notes.txt"), "", &auth, Bytes::from_static(b"txt")).await;
        let lib = app.store.create_library(user.id, "Team").unwrap();
        let f = app.store.create_drive_file(lib, None, "team.png", 3, "image/png", user.id).unwrap();
        let _ = f;
        let q = |cond: &str| {
            format!(
                r#"<?xml version="1.0"?><d:searchrequest xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:basicsearch><d:select><d:prop><d:getetag/></d:prop></d:select><d:from><d:scope><d:href>/files/{}</d:href><d:depth>infinity</d:depth></d:scope></d:from><d:where>{cond}</d:where><d:orderby><d:order><d:prop><d:displayname/></d:prop><d:ascending/></d:order></d:orderby><d:limit><d:nresults>10</d:nresults></d:limit></d:basicsearch></d:searchrequest>"#,
                user.email
            )
        };
        let media = q("<d:or><d:like><d:prop><d:getcontenttype/></d:prop><d:literal>image/%</d:literal></d:like><d:like><d:prop><d:getcontenttype/></d:prop><d:literal>video/%</d:literal></d:like></d:or>");
        let r = handle(app.clone(), m("SEARCH"), "/remote.php/dav/", "", &auth, Bytes::from(media)).await;
        assert_eq!(r.status(), StatusCode::MULTI_STATUS);
        let body = body_string(r).await;
        assert!(body.contains("Camera/IMG_1.jpg"));
        assert!(body.contains("Ondura%20Sites/Team/team.png"));
        assert!(!body.contains("notes.txt"));
        assert!(body.find("IMG_1.jpg").unwrap() < body.find("team.png").unwrap());

        let named = q("<d:like><d:prop><d:displayname/></d:prop><d:literal>%NOTE%</d:literal></d:like>");
        let body = body_string(handle(app.clone(), m("SEARCH"), "/remote.php/dav/", "", &auth, Bytes::from(named)).await).await;
        assert!(body.contains("notes.txt") && !body.contains("IMG_1"));
        let folders = q("<d:is-collection/>");
        let body = body_string(handle(app.clone(), m("SEARCH"), "/remote.php/dav/", "", &auth, Bytes::from(folders)).await).await;
        assert!(body.contains("/Camera/</d:href>") && !body.contains("notes.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn trashbin_lists_restores_and_deletes() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        let trash = format!("/remote.php/dav/trashbin/{}/trash", user.email);
        handle(app.clone(), m("MKCOL"), &format!("{home}Docs"), "", &auth, Bytes::new()).await;
        handle(app.clone(), m("PUT"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::from_static(b"a")).await;
        handle(app.clone(), m("DELETE"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::new()).await;

        let body = body_string(handle(app.clone(), m("PROPFIND"), &trash, "", &with_depth(&auth, "1"), Bytes::new()).await).await;
        assert!(body.contains("<nc:trashbin-filename>a.txt</nc:trashbin-filename>"));
        assert!(body.contains("<nc:trashbin-original-location>Docs/a.txt</nc:trashbin-original-location>"));
        let entry = body.split("<d:href>").filter_map(|s| s.split_once("</d:href>")).map(|(h, _)| h.to_string()).find(|h| h.contains("a.txt.d")).unwrap();

        let r = handle(app.clone(), m("MOVE"), &entry, "", &with_dest(&auth, &format!("/remote.php/dav/trashbin/{}/restore/a.txt", user.email)), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let drive = app.store.ensure_personal_drive(user.id).unwrap();
        assert!(app.store.resolve_path(drive, "Docs/a.txt").unwrap().is_some());

        handle(app.clone(), m("DELETE"), &format!("{home}Docs/a.txt"), "", &auth, Bytes::new()).await;
        let r = handle(app.clone(), m("DELETE"), &entry, "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(app.store.trashed_items(drive).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn versions_list_download_and_restore() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let file = format!("/remote.php/dav/files/{}/a.txt", user.email);
        handle(app.clone(), m("PUT"), &file, "", &auth, Bytes::from_static(b"one")).await;
        handle(app.clone(), m("PUT"), &file, "", &auth, Bytes::from_static(b"two")).await;
        let drive = app.store.ensure_personal_drive(user.id).unwrap();
        let id = app.store.resolve_path(drive, "a.txt").unwrap().unwrap().id;

        let base = format!("/remote.php/dav/versions/{}/versions/{id}", user.email);
        let body = body_string(handle(app.clone(), m("PROPFIND"), &base, "", &with_depth(&auth, "1"), Bytes::new()).await).await;
        let vid = app.store.item_versions(id).unwrap()[0].id;
        assert!(body.contains(&format!("/versions/{id}/{vid}</d:href>")));
        let r = handle(app.clone(), Method::GET, &format!("{base}/{vid}"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "one");

        let r = handle(app.clone(), m("MOVE"), &format!("{base}/{vid}"), "", &with_dest(&auth, &format!("/remote.php/dav/versions/{}/restore/target", user.email)), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert_eq!(body_string(handle(app.clone(), Method::GET, &file, "", &auth, Bytes::new()).await).await, "one");
        // Someone else's file id finds nothing.
        let r = handle(app.clone(), m("PROPFIND"), &format!("/remote.php/dav/versions/{}/versions/999999", user.email), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn copy_ranges_and_locks() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        handle(app.clone(), m("MKCOL"), &format!("{home}A"), "", &auth, Bytes::new()).await;
        handle(app.clone(), m("PUT"), &format!("{home}A/x.txt"), "", &auth, Bytes::from_static(b"0123456789")).await;

        let r = handle(app.clone(), m("COPY"), &format!("{home}A"), "", &with_dest(&auth, &format!("{home}B")), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let r = handle(app.clone(), Method::GET, &format!("{home}B/x.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "0123456789");
        // Into itself: refused.
        let r = handle(app.clone(), m("COPY"), &format!("{home}A"), "", &with_dest(&auth, &format!("{home}A/inner")), Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // No overwrite asked for.
        let mut h = with_dest(&auth, &format!("{home}B/x.txt"));
        h.insert("Overwrite", HeaderValue::from_static("F"));
        let r = handle(app.clone(), m("COPY"), &format!("{home}A/x.txt"), "", &h, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::PRECONDITION_FAILED);

        let mut h = auth.clone();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=2-4"));
        let r = handle(app.clone(), Method::GET, &format!("{home}A/x.txt"), "", &h, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(body_string(r).await, "234");
        h.insert(header::RANGE, HeaderValue::from_static("bytes=-3"));
        assert_eq!(body_string(handle(app.clone(), Method::GET, &format!("{home}A/x.txt"), "", &h, Bytes::new()).await).await, "789");
        h.insert(header::RANGE, HeaderValue::from_static("bytes=20-"));
        assert_eq!(handle(app.clone(), Method::GET, &format!("{home}A/x.txt"), "", &h, Bytes::new()).await.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let r = handle(app.clone(), m("LOCK"), &format!("{home}A/x.txt"), "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers().get("Lock-Token").is_some());
        assert_eq!(handle(app.clone(), m("UNLOCK"), &format!("{home}A/x.txt"), "", &auth, Bytes::new()).await.status(), StatusCode::NO_CONTENT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn previews_of_pictures() {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", token()));
        let (app, user) = App::test_in(dir.clone());
        let auth = nc_auth(&app, &user);
        let home = format!("/remote.php/dav/files/{}/", user.email);
        let img = image::RgbImage::from_fn(600, 300, |x, _| image::Rgb([(x % 256) as u8, 80, 160]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
        handle(app.clone(), m("PUT"), &format!("{home}pic.png"), "", &auth, Bytes::from(png.into_inner())).await;
        handle(app.clone(), m("PUT"), &format!("{home}t.txt"), "", &auth, Bytes::from_static(b"x")).await;
        let drive = app.store.ensure_personal_drive(user.id).unwrap();
        let id = app.store.resolve_path(drive, "pic.png").unwrap().unwrap().id;

        let body = body_string(handle(app.clone(), m("PROPFIND"), &home, "", &with_depth(&auth, "1"), Bytes::new()).await).await;
        assert!(body.contains("<nc:has-preview>true</nc:has-preview>"));
        let r = handle(app.clone(), Method::GET, "/index.php/core/preview", &format!("fileId={id}&x=64&y=64&a=1"), &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "image/jpeg");
        let pic = image::load_from_memory(&axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!((pic.width(), pic.height()), (256, 128));
        let r = handle(app.clone(), Method::GET, "/index.php/core/preview.png", "file=%2Fpic.png&x=1200&y=1200", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = handle(app.clone(), Method::GET, "/index.php/apps/files/api/v1/thumbnail/64/64/pic.png", "", &auth, Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::OK);
        // No preview of a text file, and none without signing in.
        let tid = app.store.resolve_path(drive, "t.txt").unwrap().unwrap().id;
        assert_eq!(handle(app.clone(), Method::GET, "/index.php/core/preview", &format!("fileId={tid}"), &auth, Bytes::new()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(handle(app.clone(), Method::GET, "/index.php/core/preview", &format!("fileId={id}"), &HeaderMap::new(), Bytes::new()).await.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
