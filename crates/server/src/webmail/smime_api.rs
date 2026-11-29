//! S/MIME in the web app: own certificates (import, list, remove, download),
//! certificates collected from signed mail, defaults for new messages, and a
//! check which recipients can get encrypted mail.

use axum::body::Bytes;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use super::{ApiResult, bad, internal, parse};
use crate::app::Shared;
use crate::store::User;

/// Largest certificate file accepted.
const MAX_FILE: usize = 64 * 1024;

/// GET /smime
pub fn get(app: &Shared, user: &User) -> ApiResult {
    let s = app.store.settings(user.id).map_err(internal)?;
    Ok(json!({
        "certs": app.store.smime_certs_own(user.id).map_err(internal)?,
        "known": app.store.smime_known(user.id).map_err(internal)?,
        "signDefault": s.smime_sign,
        "encryptDefault": s.smime_encrypt,
    }))
}

/// POST /smime/import { data (base64 of a .p12/.pfx or PEM file), password }
pub fn import(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        data: String,
        #[serde(default)]
        password: String,
    }
    let b: B = parse(body)?;
    let data = STANDARD.decode(b.data.trim()).map_err(|_| bad("invalid file"))?;
    if data.len() > MAX_FILE {
        return Err(bad("The file is too large for a certificate."));
    }
    let id = crate::smime::import(&data, &b.password).map_err(|e| bad(e.to_string()))?;
    // Only addresses of this account may be used.
    let mine: Vec<String> = app.store.send_as_addresses(user.id).map_err(internal)?.into_iter().map(|a| a.to_ascii_lowercase()).collect();
    if !id.cert.emails.iter().any(|e| mine.contains(e)) {
        return Err(bad(format!("The certificate is for {}, not for one of your addresses.", id.cert.emails.join(", "))));
    }
    if id.cert.not_after < crate::store::now() {
        return Err(bad("The certificate has expired."));
    }
    if !crate::smime::key::usable(&id.cert) {
        return Err(bad("Only certificates with an RSA key or an EC key on P-256 or P-384 are supported."));
    }
    app.store.add_smime_identity(&app.cfg.data_dir, user.id, &id).map_err(|e| bad(e.to_string()))?;
    app.store.audit(&user.email, "smime.import", &format!("{} {}", id.cert.emails.join(","), id.cert.fingerprint()));
    get(app, user)
}

/// POST /smime/delete { id }
pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: super::site_api::Id = parse(body)?;
    app.store.delete_smime_identity(user.id, b.id).map_err(internal)?;
    app.store.audit(&user.email, "smime.delete", &b.id.to_string());
    get(app, user)
}

/// POST /smime/forget { email, fingerprint } — drop a collected certificate.
pub fn forget(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        email: String,
        fingerprint: String,
    }
    let b: B = parse(body)?;
    app.store.forget_smime_cert(user.id, &b.email, &b.fingerprint).map_err(internal)?;
    get(app, user)
}

/// POST /smime/settings { signDefault?, encryptDefault? }
pub fn settings(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct B {
        sign_default: Option<bool>,
        encrypt_default: Option<bool>,
    }
    let b: B = parse(body)?;
    let mut s = app.store.settings(user.id).map_err(internal)?;
    if let Some(v) = b.sign_default {
        s.smime_sign = v;
    }
    if let Some(v) = b.encrypt_default {
        s.smime_encrypt = v;
    }
    app.store.set_settings(user.id, &s).map_err(internal)?;
    get(app, user)
}

/// POST /smime/check { addresses: [...] } — which of them lack a certificate.
pub fn check(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        addresses: Vec<String>,
    }
    let b: B = parse(body)?;
    let mut missing = Vec::new();
    for a in b.addresses.iter().take(500) {
        let a = a.trim();
        if a.contains('@') && app.store.smime_recipient_cert(user.id, a).map_err(internal)?.is_none() {
            missing.push(a.to_string());
        }
    }
    Ok(json!({ "missing": missing }))
}

/// GET /smime/cert/<id> — one's own certificate as a .cer file to hand out.
pub fn download(app: &Shared, user: &User, id: &str) -> Response {
    let Ok(id) = id.parse::<i64>() else { return (axum::http::StatusCode::NOT_FOUND, "Not found").into_response() };
    let Ok(Some(der)) = app.store.smime_own_cert(user.id, id) else {
        return (axum::http::StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let mut r = crate::smime::cert::to_pem(&der).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-x509-user-cert"));
    let name: String = user.email.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '@').collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}.cer\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}
