//! Single sign-on for the web app with OpenID Connect (authorization code
//! flow with PKCE). The administrator names the provider (issuer), the
//! client ID and secret; people whose verified e-mail address belongs to an
//! account here are signed in. No accounts are created.
//!
//! ID tokens are checked by the server itself: signature (RS256/384/512 or
//! ES256/384 with a key from the provider's JWKS), issuer, audience, expiry
//! and nonce.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::Shared;
use crate::tickets;

/// Settings kept in the server settings (Admin Center → Settings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OidcSettings {
    pub enabled: bool,
    /// The provider's issuer URL (`https://…`), as in its discovery document.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// Text on the sign-in button ("Sign in with …").
    pub label: String,
}

impl OidcSettings {
    pub fn ready(&self) -> bool {
        self.enabled && !self.issuer.is_empty() && !self.client_id.is_empty()
    }

    /// Check settings entered in the Admin Center.
    pub fn validate(&mut self) -> Result<()> {
        self.issuer = self.issuer.trim().trim_end_matches('/').to_string();
        self.client_id = self.client_id.trim().to_string();
        self.client_secret = self.client_secret.trim().to_string();
        self.label = self.label.trim().chars().take(40).collect();
        if !self.issuer.is_empty() && !self.issuer.to_ascii_lowercase().starts_with("https://") {
            bail!("The issuer must be an https address.");
        }
        if self.issuer.len() > 300 || self.client_id.len() > 300 || self.client_secret.len() > 500 {
            bail!("A value is too long.");
        }
        if self.enabled && (self.issuer.is_empty() || self.client_id.is_empty()) {
            bail!("Single sign-on needs the issuer and the client ID.");
        }
        Ok(())
    }
}

/// The provider's endpoints from its discovery document.
#[derive(Debug, Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

const MAX_DOC: usize = 256 * 1024;
/// Seconds a person has to sign in at the provider.
const PENDING_FOR: i64 = 600;

/// The `state` of a sign-in is a ticket for this; its nonce and code
/// verifier are worked out from it, so nothing is kept while the person is
/// at the provider.
const SIGN_IN: &str = "openid connect sign-in";

fn nonce_of(state: &str) -> String {
    tickets::secret("openid connect nonce", state)
}

fn verifier_of(state: &str) -> String {
    tickets::secret("openid connect verifier", state)
}

fn form_encode(s: &str) -> String {
    s.bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (c as char).to_string(),
            _ => format!("%{c:02X}"),
        })
        .collect()
}

async fn get_json(url: &str) -> Result<Value> {
    let (status, body) = crate::fetch::configured_request("GET", url, &[("Accept", "application/json".into())], &[], MAX_DOC).await?;
    if status != 200 {
        bail!("{url} answered with status {status}");
    }
    Ok(serde_json::from_slice(&body)?)
}

/// How long the provider's discovery document is kept. Starting a sign-in
/// needs no account, so without this anyone could make the server ask the
/// provider as often as they like.
const DISCOVERY_FOR: Duration = Duration::from_secs(600);

async fn discover(issuer: &str) -> Result<Discovery> {
    static KNOWN: Mutex<Option<(String, Discovery, Instant)>> = Mutex::new(None);
    if let Some((of, d, at)) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && of == issuer
        && at.elapsed() < DISCOVERY_FOR
    {
        return Ok(d.clone());
    }
    let d: Discovery = serde_json::from_value(get_json(&format!("{issuer}/.well-known/openid-configuration")).await?)?;
    if d.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
        bail!("the provider names another issuer ({})", d.issuer);
    }
    *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = Some((issuer.to_string(), d.clone(), Instant::now()));
    Ok(d)
}

/// Where the provider sends people back.
pub fn redirect_uri(app: &Shared) -> String {
    redirect_uri_for(app.hostname())
}

pub fn redirect_uri_for(host: &str) -> String {
    format!("https://{host}/mail/api/oidc/callback")
}

/// The provider's sign-in address for a new attempt; `state` also goes into
/// a cookie so the answer can only finish the attempt in the same browser.
pub async fn start(app: &Shared) -> Result<(String, String)> {
    let s = app.oidc();
    if !s.ready() {
        bail!("Single sign-on is not set up.");
    }
    let d = discover(&s.issuer).await?;
    let state = tickets::issue(SIGN_IN, PENDING_FOR, "");
    let nonce = nonce_of(&state);
    let challenge = B64URL.encode(ring::digest::digest(&ring::digest::SHA256, verifier_of(&state).as_bytes()));
    let sep = if d.authorization_endpoint.contains('?') { '&' } else { '?' };
    let url = format!(
        "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope=openid%20email%20profile&state={state}&nonce={nonce}&code_challenge={challenge}&code_challenge_method=S256",
        d.authorization_endpoint,
        form_encode(&s.client_id),
        form_encode(&redirect_uri(app)),
    );
    Ok((url, state))
}

/// Finish a sign-in: the e-mail address the provider vouches for.
pub async fn finish(app: &Shared, state: &str, cookie_state: Option<&str>, code: &str) -> Result<String> {
    if cookie_state != Some(state) {
        bail!("The sign-in was started in another browser or has expired.");
    }
    if tickets::open(SIGN_IN, state).is_none() {
        bail!("The sign-in has expired; please start again.");
    }
    let s = app.oidc();
    if !s.ready() {
        bail!("Single sign-on is not set up.");
    }
    let d = discover(&s.issuer).await?;
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&client_secret={}&code_verifier={}",
        form_encode(code),
        form_encode(&redirect_uri(app)),
        form_encode(&s.client_id),
        form_encode(&s.client_secret),
        form_encode(&verifier_of(state))
    );
    let (status, body) = crate::fetch::configured_request(
        "POST",
        &d.token_endpoint,
        &[("Content-Type", "application/x-www-form-urlencoded".into()), ("Accept", "application/json".into())],
        form.as_bytes(),
        MAX_DOC,
    )
    .await?;
    let tokens: Value = serde_json::from_slice(&body).map_err(|_| anyhow!("the provider's token answer is not JSON (status {status})"))?;
    if status != 200 {
        bail!("the provider refused the code: {}", tokens["error_description"].as_str().or(tokens["error"].as_str()).unwrap_or("unknown error"));
    }
    let id_token = tokens["id_token"].as_str().ok_or_else(|| anyhow!("the provider sent no ID token"))?;
    let jwks = get_json(&d.jwks_uri).await?;
    let claims = verify(id_token, &jwks, &d.issuer, &s.client_id, &nonce_of(state), crate::store::now())?;
    let email = email_of(&claims)?;
    if !tickets::spend(SIGN_IN, state) {
        bail!("The sign-in has been used before; please start again.");
    }
    Ok(email)
}

/// The e-mail address in an ID token's claims, unless the provider says it
/// isn't checked. A provider that doesn't tell is taken at its word (its
/// administrator sets the addresses). Some send the answer as text, and
/// Microsoft Entra ID says in `xms_edov` whether the address's domain is the
/// tenant's own: elsewhere anybody can enter any address for themselves.
fn email_of(claims: &Value) -> Result<String> {
    let denied = |v: &Value| match v {
        Value::Null => false,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_i64() != Some(1),
        Value::String(s) => !matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1"),
        _ => true,
    };
    if denied(&claims["email_verified"]) || denied(&claims["xms_edov"]) {
        bail!("The provider hasn't verified this e-mail address.");
    }
    let email = claims["email"].as_str().unwrap_or_default().trim().to_ascii_lowercase();
    if !email.contains('@') {
        bail!("The provider sent no e-mail address.");
    }
    Ok(email)
}

/// Check an ID token and return its claims.
pub fn verify(token: &str, jwks: &Value, issuer: &str, client_id: &str, nonce: &str, now: i64) -> Result<Value> {
    let mut parts = token.split('.');
    let (Some(h), Some(c), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { bail!("malformed ID token") };
    let header: Value = serde_json::from_slice(&B64URL.decode(h)?)?;
    let claims: Value = serde_json::from_slice(&B64URL.decode(c)?)?;
    let sig = B64URL.decode(sig)?;
    let alg = header["alg"].as_str().unwrap_or("");
    let kid = header["kid"].as_str();
    let signed = format!("{h}.{c}");
    let keys = jwks["keys"].as_array().ok_or_else(|| anyhow!("the provider's key list is empty"))?;
    let ok = keys
        .iter()
        .filter(|k| kid.is_none_or(|kid| k["kid"].as_str() == Some(kid)))
        .filter(|k| k["use"].as_str().is_none_or(|u| u == "sig"))
        .any(|k| check_sig(alg, k, signed.as_bytes(), &sig));
    if !ok {
        bail!("the ID token's signature doesn't match the provider's keys");
    }
    if claims["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(issuer.trim_end_matches('/')) {
        bail!("the ID token comes from another issuer");
    }
    let aud_ok = match &claims["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(list) => list.iter().any(|a| a.as_str() == Some(client_id)) && claims["azp"].as_str().is_none_or(|azp| azp == client_id),
        _ => false,
    };
    if !aud_ok {
        bail!("the ID token is meant for another client");
    }
    let exp = claims["exp"].as_i64().ok_or_else(|| anyhow!("the ID token has no expiry"))?;
    if exp + 120 < now {
        bail!("the ID token has expired");
    }
    if claims["iat"].as_i64().is_some_and(|iat| iat > now + 300) {
        bail!("the ID token is from the future");
    }
    if claims["nonce"].as_str() != Some(nonce) {
        bail!("the ID token belongs to another sign-in");
    }
    Ok(claims)
}

fn check_sig(alg: &str, key: &Value, msg: &[u8], sig: &[u8]) -> bool {
    use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
    let b = |k: &str| key[k].as_str().and_then(|v| B64URL.decode(v).ok());
    match (alg, key["kty"].as_str()) {
        ("RS256" | "RS384" | "RS512", Some("RSA")) => {
            let (Some(n), Some(e)) = (b("n"), b("e")) else { return false };
            let params = match alg {
                "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
                "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
                _ => &signature::RSA_PKCS1_2048_8192_SHA512,
            };
            RsaPublicKeyComponents { n: &n, e: &e }.verify(params, msg, sig).is_ok()
        }
        ("ES256" | "ES384", Some("EC")) => {
            let (Some(x), Some(y)) = (b("x"), b("y")) else { return false };
            let (params, crv, len) = if alg == "ES256" { (&signature::ECDSA_P256_SHA256_FIXED, "P-256", 32) } else { (&signature::ECDSA_P384_SHA384_FIXED, "P-384", 48) };
            if key["crv"].as_str() != Some(crv) || x.len() != len || y.len() != len {
                return false;
            }
            let mut point = vec![4u8];
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            UnparsedPublicKey::new(params, &point).verify(msg, sig).is_ok()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::json;

    fn sign(kp: &EcdsaKeyPair, header: &Value, claims: &Value) -> String {
        let h = B64URL.encode(header.to_string());
        let c = B64URL.encode(claims.to_string());
        let sig = kp.sign(&ring::rand::SystemRandom::new(), format!("{h}.{c}").as_bytes()).unwrap();
        format!("{h}.{c}.{}", B64URL.encode(sig.as_ref()))
    }

    #[test]
    fn a_sign_in_is_recognized_by_its_state() {
        let state = tickets::issue(SIGN_IN, PENDING_FOR, "");
        assert!(tickets::open(SIGN_IN, &state).is_some());
        assert_ne!(nonce_of(&state), verifier_of(&state));
        assert_eq!(nonce_of(&state), nonce_of(&state));
        // Goes into addresses, a cookie and a code verifier (RFC 7636) as it is.
        for v in [&state, &nonce_of(&state), &verifier_of(&state)] {
            assert!(v.len() >= 43 && v.len() <= 128 && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')), "{v}");
        }
    }

    #[test]
    fn id_tokens_are_checked() {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let pt = kp.public_key().as_ref();
        let jwks = json!({ "keys": [{ "kty": "EC", "crv": "P-256", "kid": "k1", "use": "sig", "x": B64URL.encode(&pt[1..33]), "y": B64URL.encode(&pt[33..65]) }] });
        let now = 2_000_000_000;
        let claims = json!({ "iss": "https://id.example.com/realms/ondura", "aud": "ondura", "exp": now + 300, "iat": now, "nonce": "n1", "email": "Niklas@Example.com", "email_verified": true });
        let header = json!({ "alg": "ES256", "kid": "k1" });
        let tok = sign(&kp, &header, &claims);
        let c = verify(&tok, &jwks, "https://id.example.com/realms/ondura/", "ondura", "n1", now).unwrap();
        assert_eq!(c["email"], "Niklas@Example.com");
        // Wrong audience, nonce, issuer or an expired token.
        assert!(verify(&tok, &jwks, "https://id.example.com/realms/ondura", "other", "n1", now).is_err());
        assert!(verify(&tok, &jwks, "https://id.example.com/realms/ondura", "ondura", "n2", now).is_err());
        assert!(verify(&tok, &jwks, "https://evil.example.com", "ondura", "n1", now).is_err());
        assert!(verify(&tok, &jwks, "https://id.example.com/realms/ondura", "ondura", "n1", now + 3600).is_err());
        // A changed claim breaks the signature; so do another key and "none".
        let mut parts: Vec<String> = tok.split('.').map(String::from).collect();
        parts[1] = B64URL.encode(json!({ "iss": "https://id.example.com/realms/ondura", "aud": "ondura", "exp": now + 300, "nonce": "n1", "email": "chef@example.com" }).to_string());
        assert!(verify(&parts.join("."), &jwks, "https://id.example.com/realms/ondura", "ondura", "n1", now).is_err());
        let other = json!({ "keys": [{ "kty": "EC", "crv": "P-256", "kid": "k1", "x": B64URL.encode([1u8; 32]), "y": B64URL.encode([2u8; 32]) }] });
        assert!(verify(&tok, &other, "https://id.example.com/realms/ondura", "ondura", "n1", now).is_err());
        let none = format!("{}.{}.", B64URL.encode(json!({ "alg": "none" }).to_string()), B64URL.encode(claims.to_string()));
        assert!(verify(&none, &jwks, "https://id.example.com/realms/ondura", "ondura", "n1", now).is_err());
        // An audience list must hold the client.
        let multi = sign(&kp, &header, &json!({ "iss": "https://id.example.com/realms/ondura", "aud": ["x", "ondura"], "exp": now + 300, "nonce": "n1" }));
        assert!(verify(&multi, &jwks, "https://id.example.com/realms/ondura", "ondura", "n1", now).is_ok());
    }

    #[test]
    fn unverified_addresses_are_refused() {
        let ok = |v: Value| email_of(&v);
        assert_eq!(ok(json!({ "email": " Niklas@Example.com" })).unwrap(), "niklas@example.com");
        for yes in [json!(true), json!("true"), json!("True"), json!(1)] {
            assert!(ok(json!({ "email": "a@example.com", "email_verified": yes })).is_ok(), "{yes}");
        }
        for no in [json!(false), json!("false"), json!(""), json!(0), json!([])] {
            assert!(ok(json!({ "email": "a@example.com", "email_verified": no })).is_err(), "{no}");
            assert!(ok(json!({ "email": "a@example.com", "email_verified": true, "xms_edov": no })).is_err(), "{no}");
        }
        assert!(ok(json!({ "email": "a" })).is_err() && ok(json!({})).is_err());
    }

    #[test]
    fn settings_are_checked() {
        let mut s = OidcSettings { enabled: true, issuer: "http://id.example.com".into(), client_id: "x".into(), ..Default::default() };
        assert!(s.validate().is_err());
        s.issuer = "https://id.example.com/".into();
        s.validate().unwrap();
        assert_eq!(s.issuer, "https://id.example.com");
        assert!(OidcSettings { enabled: true, issuer: "https://id.example.com".into(), ..Default::default() }.validate().is_err());
        assert!(!OidcSettings::default().ready());
    }
}
