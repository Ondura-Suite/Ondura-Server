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

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::Shared;
use crate::db::{params, OptionalExtension};
use crate::login_flows::{self, Grant};
use crate::store::{now, Store, User};
use crate::xml::escape;

pub mod chunks;
pub mod notes;
mod preview;
mod search;
mod shares;
#[cfg(test)]
mod sync_tests;
mod trashbin;
mod versions;
mod webdav;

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

    /// Notes that an app password was used, to the minute: apps send it with
    /// every request.
    pub fn touch_app_password(&self, token: &str) {
        let (token, now) = (crate::store::kept_token(token), now());
        let due = self.db_read().query_opt("SELECT user_id FROM app_passwords WHERE token = ?1 AND last_used < ?2", params![&token, now - 60], |r| r.get::<_, i64>(0));
        if matches!(due, Ok(Some(_))) {
            let _ = self.db().execute("UPDATE app_passwords SET last_used = ?1 WHERE token = ?2", params![now, &token]);
        }
    }
}

// --------------------------------------------------------------- helpers

/// Whether the Nextcloud interface is enabled for a mailbox (off by default).
fn nextcloud_on(app: &Shared, user_id: i64) -> anyhow::Result<bool> {
    Ok(app.store.settings(user_id)?.nextcloud)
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
    let on = nextcloud_on(app, user.id).map_err(|e| Box::new(crate::http::not_checked(&e)))?;
    if user.kind != "user" || !user.enabled || !on {
        return Err(fail());
    }
    crate::http::signed_in(user.id);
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

// ------------------------------------------------------------- dispatch

#[cfg(test)]
pub async fn handle(app: Shared, method: Method, raw_path: &str, query: &str, headers: &HeaderMap, body: Bytes) -> Response {
    serve(app, method, raw_path, query, headers, body, std::net::IpAddr::from([127, 0, 0, 1])).await
}

/// Whether a request stores a file under its own address, in one piece.
pub fn stores_file(method: &Method, path: &str) -> bool {
    method == Method::PUT && (path.starts_with(DAV_FILES) || path.strip_prefix(DAV_WEBDAV).is_some_and(|rest| rest.starts_with('/')))
}

/// Such a file that is too large to be read into memory first.
pub async fn store_large(app: &Shared, path: &str, headers: &HeaderMap, body: crate::http::Incoming<'_>, ip: std::net::IpAddr) -> Response {
    match authenticate(app, headers, ip) {
        Ok(user) => webdav::told(webdav::put_large(app, &user, path, headers, body).await),
        Err(r) => *r,
    }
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
        return crate::blocking(|| ocs(&app, &method, path, query, headers, &body, ip));
    }
    if let Some(rest) = path.strip_prefix(NOTES_API) {
        if !notes {
            return crate::features::off_response("notes");
        }
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return crate::blocking(|| notes::handle(&app, &user, &method, rest, query, headers, &body));
    }
    if let Some(rest) = path.strip_prefix(AVATAR) {
        if let Err(r) = authenticate(&app, headers, ip) {
            return *r;
        }
        // `<account>/<size>[/dark]`: the size is left to the client.
        let account = pct_decode(rest.split('/').next().unwrap_or(""));
        return crate::blocking(|| crate::api::serve_avatar(&app, &account));
    }
    if !files {
        return crate::features::off_response("files");
    }
    if preview::is_preview_path(path) {
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return webdav::told(preview::handle(&app, &user, path, query).await);
    }
    if path.starts_with("/remote.php/dav") || path.starts_with(DAV_WEBDAV) {
        let user = match authenticate(&app, headers, ip) {
            Ok(u) => u,
            Err(r) => return *r,
        };
        return crate::blocking(|| webdav::handle(&app, &user, &method, path, headers, &body));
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
        return webdav::told(shares::handle(app, &user, method, path, query, headers, body));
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
        let used = match app.store.ensure_personal_drive(user.id).and_then(|d| app.store.drive_total_size(d)) {
            Ok(used) => used,
            Err(e) => return webdav::told(Err(e.into())),
        };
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
            let by_app_password = match app.store.app_password_user(&app_pw) {
                Ok(owner) => app_pw.len() >= 16 && owner.is_some(),
                Err(e) => return crate::http::not_checked(&e),
            };
            let signed_in = if by_app_password { crate::blocking(|| crate::auth::login_app(&app.store, &email, &password, Some(ip))) } else { crate::blocking(|| crate::auth::login(&app.store, &email, &password, Some(ip))) };
            match signed_in {
                Ok(u) if u.kind == "user" && u.enabled && !nextcloud_on(app, u.id).unwrap_or(false) => {
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html_page("Nextcloud access is turned off for this account. Enable it in Ondura webmail settings, then try again.")).into_response();
                }
                Ok(u) if u.kind == "user" && u.enabled => {
                    // Accounts with two-step sign-in also enter a code here.
                    // Where it is required and the password can't show it
                    // (a passkey, or nothing set up yet), the app gets an app
                    // password made in the web app instead.
                    use crate::signin::PasswordStep;
                    let code = form_value(&form, "code").unwrap_or_default();
                    let step = match app.store.password_step(u.id) {
                        Ok(step) => step,
                        Err(e) => return crate::http::not_checked(&e),
                    };
                    match step {
                        _ if by_app_password => {}
                        PasswordStep::Enough => {}
                        PasswordStep::Code => match crate::audit::check_code(app, &u, &code, "Nextcloud sign-in page", ip) {
                            Ok(crate::totp::CodeCheck::Ok) => {}
                            Ok(_) => return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], grant_page_error(login_token)).into_response(),
                            Err(e) => return crate::http::not_checked(&e),
                        },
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
                Err(crate::auth::LoginError::Internal(e)) => return crate::http::not_checked(&e),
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
    crate::cardpage::html("Ondura Cloud", &format!("<p>{}</p>", escape(msg)))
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
            "<p>{msg}</p><a href=\"{href}\" id=back class=button>{btn}</a><script>{BACK_SCRIPT}</script>",
            msg = escape(mobile), btn = escape(button), href = escape(&link)
        )
    } else {
        format!("<p>{}</p>", escape(desktop))
    };
    crate::cardpage::html(title, &body)
}

fn grant_page(token: &str) -> String {
    grant_page_inner(token, "")
}
fn grant_page_error(token: &str) -> String {
    grant_page_inner(token, "<p class=error>Wrong e-mail, password or code.</p>")
}
fn grant_page_inner(token: &str, err: &str) -> String {
    crate::cardpage::html(
        "Connect app",
        &format!(
            "<p class=hint>Sign in to grant the app access to your files.</p>{err}\
             <form method=post action=\"/index.php/login/v2/flow/{token}\">\
             <input name=user type=email placeholder=\"E-mail\" autocomplete=username>\
             <input name=password type=password placeholder=\"Password\" autocomplete=current-password>\
             <input name=code inputmode=numeric autocomplete=one-time-code placeholder=\"Code (with two-step sign-in)\">\
             <button type=submit>Grant access</button></form>"
        ),
    )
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

    /// Files too large for the memory, and those that don't say how large they are.
    #[tokio::test]
    async fn files_in_one_piece_go_to_the_disk() {
        use axum::body::Body;
        use tower::ServiceExt;
        let (app, user) = App::test();
        let auth = nc_auth(&app, &user);
        let put = |auth: &HeaderMap, path: &str, pieces: Vec<Vec<u8>>, length: Option<usize>| {
            let mut r = axum::http::Request::put(path).header("Host", "mail.example.com");
            for (k, v) in auth {
                r = r.header(k, v);
            }
            if let Some(n) = length {
                r = r.header("Content-Length", n);
            }
            let body = Body::from_stream(futures::stream::iter(pieces.into_iter().map(std::io::Result::Ok)));
            let router = crate::http::router(app.clone());
            async move { router.oneshot(r.body(body).unwrap()).await.unwrap().status().as_u16() }
        };
        let dir = app.cfg.cloud.files_dir(&app.cfg.data_dir);
        let leftovers = || {
            let dirs = std::fs::read_dir(&dir).into_iter().flatten().flatten();
            dirs.flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten()).filter(|f| f.file_name().to_string_lossy().starts_with(".new-")).count()
        };
        let mb = || vec![7u8; 1 << 20];
        let large = app.largest_request() + 1;
        let pieces = large.div_ceil(1 << 20);
        let whole = || {
            let mut all = vec![mb(); pieces - 1];
            all.push(vec![7; large - ((pieces - 1) << 20)]);
            all
        };
        let file = "/remote.php/webdav/big.bin";
        assert_eq!(put(&auth, file, whole(), Some(large)).await, 201);
        assert_eq!(put(&auth, file, vec![b"ab".to_vec(), b"cd".to_vec()], None).await, 204);
        let r = handle(app.clone(), Method::GET, file, "", &auth, Bytes::new()).await;
        assert_eq!(body_string(r).await, "abcd");
        // Not what isn't complete, for nobody, or in the folder of the libraries.
        assert_ne!(put(&auth, file, vec![mb()], Some(large)).await / 100, 2);
        assert_eq!(put(&HeaderMap::new(), file, vec![mb()], Some(large)).await, 401);
        assert_eq!(put(&auth, "/remote.php/webdav/Ondura%20Sites/x", vec![mb()], None).await, 403);
        // What the client knows is no longer there.
        let mut known = auth.clone();
        known.insert("If-Match", HeaderValue::from_static("\"1-1\""));
        assert_eq!(put(&known, file, vec![mb()], None).await, 412);
        // The storage limit, said before or found out on the way.
        app.store.db().execute("UPDATE users SET quota = ?1 WHERE id = ?2", params![(3 << 20) as i64, user.id]).unwrap();
        assert_eq!(put(&auth, file, vec![mb()], Some(large)).await, 507);
        assert_eq!(put(&auth, file, vec![mb(); 4], None).await, 507);
        assert_eq!(put(&auth, file, vec![mb(); 2], None).await, 204);
        assert_eq!(leftovers(), 0);
        // Turned off for the account.
        let mut st = app.store.settings(user.id).unwrap();
        st.nextcloud = false;
        app.store.set_settings(user.id, &st).unwrap();
        assert_eq!(put(&auth, file, vec![mb()], Some(large)).await, 401);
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
        // Held on to, it stays the same lock.
        let token = r.headers()["Lock-Token"].clone();
        let mut again = auth.clone();
        again.insert("If", HeaderValue::from_str(&format!("({})", token.to_str().unwrap())).unwrap());
        let r = handle(app.clone(), m("LOCK"), &format!("{home}A/x.txt"), "", &again, Bytes::new()).await;
        assert_eq!(r.headers()["Lock-Token"], token);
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
