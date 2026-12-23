//! Passkeys (see [`crate::webauthn`]).
//!
//! Signed in: `GET /passkeys`, `POST /passkeys/begin` (`{ password }`),
//! `POST /passkeys/finish` (`{ name, clientData, attestation }`), `POST
//! /passkeys/rename` (`{ id, name }`), `POST /passkeys/delete` (`{ id }`).
//! Signing in: `POST /passkey/begin`, `POST /passkey/finish` (`{ id,
//! clientData, authData, signature, userHandle? }`).

use std::net::IpAddr;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use super::{ApiResult, bad, internal, json_response, not_found, parse};
use crate::app::Shared;
use crate::store::User;
use crate::webauthn::{self, b64, unb64};

const TIMEOUT_MS: u64 = 120_000;

/// The RP id for this request: the host name in the address bar – or, on an
/// app's own host below the server's host name (`files.<hostname>`), the
/// host name, so the same passkeys work on every host.
fn rp_id(app: &Shared, headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok())?;
    let id = webauthn::rp_id_from_host(host)?;
    if app.cfg.app_of_host(&id).is_some() && id.ends_with(&format!(".{}", app.cfg.hostname)) {
        return Some(app.cfg.hostname.clone());
    }
    Some(id)
}

fn no_rp() -> (StatusCode, String) {
    bad("Passkeys need the server to be opened by its name, not by an IP address.")
}

pub fn handle(app: &Shared, user: &User, method: &axum::http::Method, api: &str, headers: &HeaderMap, body: &Bytes) -> ApiResult {
    use axum::http::Method;
    match (method, api) {
        (&Method::GET, "/passkeys") => {
            let list = app.store.passkeys_of(user.id).map_err(internal)?;
            Ok(json!({ "passkeys": list, "rpId": rp_id(app, headers) }))
        }
        (&Method::POST, "/passkeys/begin") => {
            #[derive(Deserialize)]
            struct B {
                password: String,
            }
            let b: B = parse(body)?;
            super::settings_api::check_password(app, user, &b.password)?;
            let rp = rp_id(app, headers).ok_or_else(no_rp)?;
            let exclude: Vec<_> = app.store.passkeys_of(user.id).map_err(internal)?.into_iter().filter(|p| p.rp_id == rp).map(|p| json!({ "type": "public-key", "id": p.cred_id })).collect();
            Ok(json!({
                "challenge": webauthn::new_challenge(Some(user.id), &rp),
                "rp": { "id": rp, "name": "Ondura" },
                "user": { "id": b64(&webauthn::user_handle(user.id)), "name": user.email, "displayName": if user.name.is_empty() { &user.email } else { &user.name } },
                "pubKeyCredParams": [{ "type": "public-key", "alg": webauthn::ES256 as i64 }, { "type": "public-key", "alg": webauthn::EDDSA as i64 }, { "type": "public-key", "alg": webauthn::RS256 as i64 }],
                "authenticatorSelection": { "residentKey": "required", "requireResidentKey": true, "userVerification": "required" },
                "attestation": "none",
                "timeout": TIMEOUT_MS,
                "excludeCredentials": exclude,
            }))
        }
        (&Method::POST, "/passkeys/finish") => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct B {
                #[serde(default)]
                name: String,
                client_data: String,
                attestation: String,
            }
            let b: B = parse(body)?;
            let rp = rp_id(app, headers).ok_or_else(no_rp)?;
            let cd = unb64(&b.client_data).map_err(internal)?;
            let att = unb64(&b.attestation).map_err(internal)?;
            let pk = webauthn::register(&app.store, user.id, &rp, &cd, &att, &b.name).map_err(internal)?;
            app.store.audit(&user.email, "passkey.add", &pk.name);
            Ok(json!(pk))
        }
        (&Method::POST, "/passkeys/rename") => {
            #[derive(Deserialize)]
            struct B {
                id: i64,
                name: String,
            }
            let b: B = parse(body)?;
            app.store.passkey(b.id).map_err(internal)?.filter(|p| p.user_id == user.id).ok_or_else(not_found)?;
            app.store.rename_passkey(b.id, &b.name).map_err(internal)?;
            Ok(json!({ "ok": true }))
        }
        (&Method::POST, "/passkeys/delete") => {
            #[derive(Deserialize)]
            struct B {
                id: i64,
            }
            let b: B = parse(body)?;
            let pk = app.store.passkey(b.id).map_err(internal)?.filter(|p| p.user_id == user.id).ok_or_else(not_found)?;
            app.store.delete_passkey(pk.id).map_err(internal)?;
            app.store.audit(&user.email, "passkey.delete", &pk.name);
            Ok(json!({ "ok": true }))
        }
        _ => Err(not_found()),
    }
}

/// `POST /passkey/begin`: a challenge for signing in with any passkey of
/// this site (the browser offers the ones it has).
pub fn sign_in_begin(app: &Shared, headers: &HeaderMap) -> ApiResult {
    let rp = rp_id(app, headers).ok_or_else(no_rp)?;
    Ok(json!({ "challenge": webauthn::new_challenge(None, &rp), "rpId": rp, "timeout": TIMEOUT_MS, "userVerification": "required" }))
}

/// `POST /passkey/finish`: checks the answer and signs the account in.
pub fn sign_in_finish(app: &Shared, body: &Bytes, headers: &HeaderMap, ip: IpAddr) -> Response {
    let (user, pk) = match check_sign_in(app, body, headers, ip, "passkey") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let token = match app.store.create_session_from(user.id, super::SESSION_LIFETIME, &super::session_origin("web", headers, ip)) {
        Ok(t) => t,
        Err(e) => return json_response(Err(internal(e))),
    };
    app.store.audit(&user.email, "webmail.login.passkey", &format!("{ip} ({})", pk.name));
    tracing::info!(user = %user.email, %ip, "Webmail sign-in (passkey)");
    let mut r = axum::Json(json!({ "email": user.email, "name": user.name })).into_response();
    super::set_session_cookie(r.headers_mut(), app, headers, &token);
    r
}

/// Checks a passkey answer to a challenge from [`sign_in_begin`]: the
/// account it opens, if it may sign in from `ip`. Failures are recorded as
/// failed sign-ins to `what` (the web app, the Admin Center).
#[allow(clippy::result_large_err)] // the error is the finished response
pub(crate) fn check_sign_in(app: &Shared, body: &Bytes, headers: &HeaderMap, ip: IpAddr, what: &str) -> Result<(User, webauthn::Passkey), Response> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        id: String,
        client_data: String,
        auth_data: String,
        signature: String,
        #[serde(default)]
        user_handle: Option<String>,
    }
    let b: B = parse(body).map_err(|e| json_response(Err(e)))?;
    let rp = rp_id(app, headers).ok_or_else(|| json_response(Err(no_rp())))?;
    let decoded = (|| -> anyhow::Result<_> {
        let handle = match b.user_handle.as_deref().filter(|h| !h.is_empty()) {
            Some(h) => Some(unb64(h)?),
            None => None,
        };
        Ok((unb64(&b.id)?, unb64(&b.client_data)?, unb64(&b.auth_data)?, unb64(&b.signature)?, handle))
    })();
    let (id, cd, ad, sig, handle) = decoded.map_err(|e| json_response(Err(internal(e))))?;
    let pk = match webauthn::authenticate(&app.store, &rp, &id, &cd, &ad, &sig, handle.as_deref()) {
        Ok(pk) => pk,
        Err(e) if crate::db::failed(&e) => {
            tracing::warn!("sign-in not checked: {e:#}");
            return Err(super::sign_in_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "The sign-in can't be checked right now. Try again later."));
        }
        Err(e) => {
            crate::audit::failed_sign_in(app, "(passkey)", what, ip, false);
            let why = super::for_people(&e).unwrap_or_else(|| "The passkey couldn't be checked.".into());
            return Err(super::sign_in_error(StatusCode::UNAUTHORIZED, "passkeyFailed", &why));
        }
    };
    let user = match app.store.user(pk.user_id) {
        Ok(Some(u)) if u.kind == "user" && u.enabled => u,
        _ => return Err(super::sign_in_error(StatusCode::FORBIDDEN, "noWebmail", "This account cannot sign in here.")),
    };
    if !crate::signin::allowed_from(&app.store, user.id, Some(ip)) {
        crate::audit::failed_sign_in(app, &user.email, &format!("{what} (network)"), ip, false);
        return Err(super::sign_in_error(StatusCode::FORBIDDEN, "network", "This account can't sign in from this network."));
    }
    Ok((user, pk))
}
