//! Signing in the Ondura desktop apps through the browser: the app starts a request, opens
//! `/app-login/<token>` in the browser and waits. There the person confirms
//! with their web session (so single sign-on and two-step sign-in work as
//! usual) or signs in with password and code. The app then receives an app
//! password of its own (listed and revocable in Settings like any other).
//!
//! - `POST /api/v1/login/start` → `{ "path": "/app-login/<token>", "poll": "<token>" }`
//! - `POST /api/v1/login/poll` `{ "poll": "<token>" }` → `{ "email", "appPassword" }`
//!   once granted, `404` until then.
//!
//! The requests themselves are kept by `login_flows`, which the Nextcloud
//! interface uses as well.

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::Shared;
use crate::login_flows::{self, Grant};

pub fn start(ip: std::net::IpAddr) -> Response {
    let (login, poll) = login_flows::start(ip);
    axum::Json(json!({ "path": format!("/app-login/{login}"), "poll": poll })).into_response()
}

pub fn poll(app: &Shared, body: &Bytes) -> Response {
    let token = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| v["poll"].as_str().map(str::to_string)).unwrap_or_default();
    match login_flows::fetch(&app.store, &token) {
        Ok(Some((email, pw))) => axum::Json(json!({ "email": email, "appPassword": pw })).into_response(),
        _ => (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "pending" }))).into_response(),
    }
}

fn form_value(form: &str, key: &str) -> Option<String> {
    form.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| crate::http::percent_decode(v, true))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page(body: &str) -> Response {
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Ondura</title>\
         <body style=\"font-family:system-ui,sans-serif;background:#f4f6fb;color:#1b1f2b;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0\">\
         <div style=\"max-width:380px;width:100%;padding:28px;border-radius:16px;background:#fff;box-shadow:0 8px 30px rgba(20,30,70,.12)\">{body}</div></body>"
    );
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    r.headers_mut().insert("Content-Security-Policy", header::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'"));
    r.headers_mut().insert("Cache-Control", header::HeaderValue::from_static("no-store"));
    r
}

const BUTTON: &str = "width:100%;padding:11px;border:0;border-radius:10px;background:linear-gradient(90deg,#5a75e1,#304bb4);color:#fff;font-weight:600;font-size:15px;cursor:pointer";
const INPUT: &str = "width:100%;box-sizing:border-box;margin:0 0 10px;padding:10px;border-radius:8px;border:1px solid #cfd5e3;font-size:15px";

fn done(de: bool) -> Response {
    page(if de { "<h2 style=\"margin:0 0 8px\">Angemeldet</h2><p>Ondura ist mit Ihrem Konto verbunden. Sie können dieses Fenster schließen und zur App zurückkehren.</p>" } else { "<h2 style=\"margin:0 0 8px\">Signed in</h2><p>Ondura is connected to your account. You can close this window and return to the app.</p>" })
}

/// The account needs two-step sign-in and the password alone can't give
/// it here: the way is through the web app.
fn needs_browser(de: bool) -> Response {
    page(if de {
        "<h2 style=\"margin:0 0 8px\">Zweistufige Anmeldung nötig</h2><p>Dieses Konto braucht die zweistufige Anmeldung. Melden Sie sich zuerst <a href=\"/\" target=_blank>im Browser</a> an (mit Ihrem Passkey, oder richten Sie die zweistufige Anmeldung dort ein) und laden Sie diese Seite dann neu.</p>"
    } else {
        "<h2 style=\"margin:0 0 8px\">Two-step sign-in needed</h2><p>This account needs two-step sign-in. First sign in <a href=\"/\" target=_blank>in the browser</a> (with your passkey, or set up two-step sign-in there), then reload this page.</p>"
    })
}

/// `/app-login/<token>`: confirm with the web session, or sign in here.
#[cfg(test)]
pub fn handle(app: &Shared, method: &Method, path: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    serve(app, method, path, headers, body, std::net::IpAddr::from([127, 0, 0, 1]))
}

pub fn serve(app: &Shared, method: &Method, path: &str, headers: &HeaderMap, body: &Bytes, ip: std::net::IpAddr) -> Response {
    let token = path.trim_start_matches("/app-login/").trim_end_matches('/');
    let de = headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).is_some_and(|l| l.trim_start().starts_with("de"));
    if login_flows::waiting(token).is_none() {
        return expired(de);
    }
    let session = match crate::webmail::session(app, headers) {
        Ok(found) => found,
        Err(e) => return crate::http::not_checked(&e),
    };
    // One that may only set up two-step sign-in so far allows nothing yet.
    if let Some((u, _)) = &session {
        match app.store.must_set_up_two_step(u.id) {
            Ok(false) => {}
            Ok(true) => return needs_browser(de),
            Err(e) => return crate::http::not_checked(&e),
        }
    }
    let grant = |user: &crate::store::User| -> Response {
        let name = if de { "Ondura (Anmeldung im Browser)" } else { "Ondura (browser sign-in)" };
        if !login_flows::answer(token, Some((user.id, Grant::NewShort(name.into())))) {
            return expired(de);
        }
        app.store.audit(&user.email, "app-password.create", &format!("{name} {ip}"));
        done(de)
    };
    // What the page's own form sends along to allow the request with the web
    // session. Only that page knows it, and only for this session and
    // request: a form on another site (or on another host of the same
    // domain, whose requests carry the cookie too) can't allow an app the
    // person hasn't started.
    let allow = |session: &str| crate::tickets::secret("allow app", &format!("{token} {session}"));
    if *method == Method::POST {
        let form = String::from_utf8_lossy(body);
        if let Some(given) = form_value(&form, "confirm") {
            return match &session {
                Some((u, s)) if crate::smime::ct_eq(given.as_bytes(), allow(s).as_bytes()) => grant(u),
                Some((u, s)) => confirm_page(&u.email, &allow(s), de),
                None => form_page(token, de, false),
            };
        }
        let email = form_value(&form, "user").unwrap_or_default();
        let password = form_value(&form, "password").unwrap_or_default();
        let code = form_value(&form, "code").unwrap_or_default();
        let signed_in = crate::blocking(|| crate::auth::login(&app.store, &email, &password, Some(ip)));
        if let Err(e) = &signed_in {
            crate::audit::app_sign_in_failed(app, "app sign-in page", &email, e, ip);
        }
        if let Err(crate::auth::LoginError::Internal(e)) = &signed_in {
            return crate::http::not_checked(e);
        }
        if let Ok(u) = signed_in
            && u.kind == "user"
            && u.enabled
        {
            use crate::signin::PasswordStep;
            let step = match app.store.password_step(u.id) {
                Ok(step) => step,
                Err(e) => return crate::http::not_checked(&e),
            };
            match step {
                PasswordStep::Enough => return grant(&u),
                PasswordStep::Code => match crate::audit::check_code(app, &u, &code, "app sign-in page", ip) {
                    Ok(crate::totp::CodeCheck::Ok) => return grant(&u),
                    Ok(_) => {}
                    Err(e) => return crate::http::not_checked(&e),
                },
                // Two-step sign-in is required and the password can't show
                // it here: through the web app (passkey, or setting it up).
                PasswordStep::Passkey | PasswordStep::SetUp => return needs_browser(de),
            }
        }
        return form_page(token, de, true);
    }
    match session {
        Some((u, s)) => confirm_page(&u.email, &allow(&s), de),
        None => form_page(token, de, false),
    }
}

/// Signed in to the web app already: allow the app or not.
fn confirm_page(email: &str, allow: &str, de: bool) -> Response {
    let t = |a: &'static str, b: &'static str| if de { a } else { b };
    page(&format!(
        "<h2 style=\"margin:0 0 6px\">{}</h2><p style=\"color:#555c70\">{}</p><p><b>{}</b></p>\
         <form method=post><input type=hidden name=confirm value=\"{}\"><button style=\"{BUTTON}\">{}</button></form>\
         <p style=\"color:#8a90a2;font-size:12px;margin-top:14px\">{}</p>",
        t("Ondura-App anmelden", "Sign in the Ondura app"),
        t("Die Ondura-App auf Ihrem Computer möchte sich mit diesem Konto anmelden:", "The Ondura app on your computer wants to sign in with this account:"),
        esc(email),
        esc(allow),
        t("Zulassen", "Allow"),
        t("Nur zulassen, wenn Sie die Anmeldung gerade selbst in der App gestartet haben.", "Only allow this if you just started the sign-in in the app yourself."),
    ))
}

fn expired(de: bool) -> Response {
    page(if de { "<h2>Abgelaufen</h2><p>Diese Anmeldung ist nicht mehr gültig. Bitte in der App neu starten.</p>" } else { "<h2>Expired</h2><p>This sign-in request is no longer valid. Please start again in the app.</p>" })
}

fn form_page(token: &str, de: bool, error: bool) -> Response {
    let t = |a: &'static str, b: &'static str| if de { a } else { b };
    let err = if error { format!("<p style=\"color:#c50f1f;font-size:13px\">{}</p>", t("E-Mail, Kennwort oder Code ist falsch.", "Wrong e-mail, password or code.")) } else { String::new() };
    page(&format!(
        "<h2 style=\"margin:0 0 6px\">{}</h2><p style=\"color:#555c70;font-size:14px\">{}</p>{err}\
         <form method=post action=\"/app-login/{token}\">\
         <input name=user type=email placeholder=\"{}\" autocomplete=username style=\"{INPUT}\">\
         <input name=password type=password placeholder=\"{}\" autocomplete=current-password style=\"{INPUT}\">\
         <input name=code inputmode=numeric autocomplete=one-time-code placeholder=\"{}\" style=\"{INPUT}\">\
         <button style=\"{BUTTON}\">{}</button></form>\
         <p style=\"color:#8a90a2;font-size:12px;margin-top:14px\">{} <a href=\"/\" target=_blank>{}</a></p>",
        t("Ondura-App anmelden", "Sign in the Ondura app"),
        t("Melden Sie sich mit Ihrem Ondura-Konto an.", "Sign in with your Ondura account."),
        t("E-Mail", "E-mail"),
        t("Kennwort", "Password"),
        t("Code (bei zweistufiger Anmeldung)", "Code (with two-step sign-in)"),
        t("Anmelden", "Sign in"),
        t("Mit Single Sign-on: zuerst", "With single sign-on: first"),
        t("im Browser anmelden, dann diese Seite neu laden.", "sign in in the browser, then reload this page."),
    ))
}
