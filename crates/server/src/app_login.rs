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
    let token = crate::http::json::<serde_json::Value>(body).ok().and_then(|v| v["poll"].as_str().map(str::to_string)).unwrap_or_default();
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

fn page(heading: &str, body: &str) -> Response {
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], crate::cardpage::html(heading, body)).into_response();
    r.headers_mut().insert("Content-Security-Policy", header::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'"));
    r.headers_mut().insert("Cache-Control", header::HeaderValue::from_static("no-store"));
    r
}

fn done(de: bool) -> Response {
    if de {
        page("Angemeldet", "<p>Ondura ist mit Ihrem Konto verbunden. Sie können dieses Fenster schließen und zur App zurückkehren.</p>")
    } else {
        page("Signed in", "<p>Ondura is connected to your account. You can close this window and return to the app.</p>")
    }
}

/// The account needs two-step sign-in and the password alone can't give
/// it here: the way is through the web app.
fn needs_browser(de: bool) -> Response {
    if de {
        page("Zweistufige Anmeldung nötig", "<p>Dieses Konto braucht die zweistufige Anmeldung. Melden Sie sich zuerst <a href=\"/\" target=_blank>im Browser</a> an (mit Ihrem Passkey, oder richten Sie die zweistufige Anmeldung dort ein) und laden Sie diese Seite dann neu.</p>")
    } else {
        page("Two-step sign-in needed", "<p>This account needs two-step sign-in. First sign in <a href=\"/\" target=_blank>in the browser</a> (with your passkey, or set up two-step sign-in there), then reload this page.</p>")
    }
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
    page(t("Ondura-App anmelden", "Sign in the Ondura app"), &format!(
        "<p class=hint>{}</p><p class=box><b>{}</b></p>\
         <form method=post><input type=hidden name=confirm value=\"{}\"><button>{}</button></form>\
         <p class=fine>{}</p>",
        t("Die Ondura-App auf Ihrem Computer möchte sich mit diesem Konto anmelden:", "The Ondura app on your computer wants to sign in with this account:"),
        esc(email),
        esc(allow),
        t("Zulassen", "Allow"),
        t("Nur zulassen, wenn Sie die Anmeldung gerade selbst in der App gestartet haben.", "Only allow this if you just started the sign-in in the app yourself."),
    ))
}

fn expired(de: bool) -> Response {
    if de { page("Abgelaufen", "<p>Diese Anmeldung ist nicht mehr gültig. Bitte in der App neu starten.</p>") } else { page("Expired", "<p>This sign-in request is no longer valid. Please start again in the app.</p>") }
}

fn form_page(token: &str, de: bool, error: bool) -> Response {
    let t = |a: &'static str, b: &'static str| if de { a } else { b };
    let err = if error { format!("<p class=error>{}</p>", t("E-Mail, Kennwort oder Code ist falsch.", "Wrong e-mail, password or code.")) } else { String::new() };
    page(t("Ondura-App anmelden", "Sign in the Ondura app"), &format!(
        "<p class=hint>{}</p>{err}\
         <form method=post action=\"/app-login/{token}\">\
         <input name=user type=email placeholder=\"{}\" autocomplete=username>\
         <input name=password type=password placeholder=\"{}\" autocomplete=current-password>\
         <input name=code inputmode=numeric autocomplete=one-time-code placeholder=\"{}\">\
         <button>{}</button></form>\
         <p class=fine>{} <a href=\"/\" target=_blank>{}</a></p>",
        t("Melden Sie sich mit Ihrem Ondura-Konto an.", "Sign in with your Ondura account."),
        t("E-Mail", "E-mail"),
        t("Kennwort", "Password"),
        t("Code (bei zweistufiger Anmeldung)", "Code (with two-step sign-in)"),
        t("Anmelden", "Sign in"),
        t("Mit Single Sign-on: zuerst", "With single sign-on: first"),
        t("im Browser anmelden, dann diese Seite neu laden.", "sign in in the browser, then reload this page."),
    ))
}
