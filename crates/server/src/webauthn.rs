//! Passkeys (WebAuthn): signing in to the web app with a key kept on the
//! device (Windows Hello, Touch ID, Android, a security key …) instead of
//! the password.
//!
//! Registration takes the authenticator's answer without checking any
//! attestation (we ask for `none`): the credential id, the public key (COSE:
//! ES256 on P-256, RS256, EdDSA/Ed25519) and the signature counter come from
//! the authenticator data. Signing in checks the client data (type,
//! challenge, origin), the hash of the RP id, the user-present and
//! user-verified flags, the signature over authenticator data and client
//! data hash, and that the counter grew (when the authenticator keeps one).
//! The passkey stands for both factors, as the user was verified on the
//! device; two-step codes aren't asked then.
//!
//! The CBOR needed for this (attestation object, COSE keys) is read by a
//! small decoder here. Challenges are good for five minutes.

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest::{SHA256, digest};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};
use crate::tickets;

pub const MAX_PER_USER: i64 = 20;
const CHALLENGE_SECS: i64 = 300;

pub fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

pub fn unb64(s: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('=').replace('+', "-").replace('/', "_")).map_err(|_| anyhow!("bad base64"))
}

// --- CBOR -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Bool(bool),
    Null,
}

impl Cbor {
    pub fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn at(&self, key: i128) -> Option<&Cbor> {
        self.get(&Cbor::Int(key))
    }
    pub fn field(&self, key: &str) -> Option<&Cbor> {
        self.get(&Cbor::Text(key.into()))
    }
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Cbor::Bytes(b) => Some(b),
            _ => None,
        }
    }
    pub fn int(&self) -> Option<i128> {
        match self {
            Cbor::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// One CBOR item from the start of `b`, and how many bytes it took.
/// Definite lengths only (what authenticators send), nesting up to 16.
pub fn cbor_decode(b: &[u8]) -> Result<(Cbor, usize)> {
    fn item(b: &[u8], pos: &mut usize, depth: u32) -> Result<Cbor> {
        if depth > 16 {
            bail!("CBOR too deep");
        }
        let first = *b.get(*pos).ok_or_else(|| anyhow!("CBOR cut short"))?;
        *pos += 1;
        let (major, info) = (first >> 5, first & 0x1f);
        let arg = |pos: &mut usize| -> Result<u64> {
            let n = match info {
                0..=23 => return Ok(u64::from(info)),
                24 => 1,
                25 => 2,
                26 => 4,
                27 => 8,
                _ => bail!("CBOR length not supported"),
            };
            let s = b.get(*pos..*pos + n).ok_or_else(|| anyhow!("CBOR cut short"))?;
            *pos += n;
            Ok(s.iter().fold(0u64, |a, x| (a << 8) | u64::from(*x)))
        };
        Ok(match major {
            0 => Cbor::Int(i128::from(arg(pos)?)),
            1 => Cbor::Int(-1 - i128::from(arg(pos)?)),
            2 | 3 => {
                let n = usize::try_from(arg(pos)?)?;
                let s = b.get(*pos..pos.checked_add(n).ok_or_else(|| anyhow!("CBOR length"))?).ok_or_else(|| anyhow!("CBOR cut short"))?;
                *pos += n;
                if major == 2 { Cbor::Bytes(s.to_vec()) } else { Cbor::Text(String::from_utf8(s.to_vec())?) }
            }
            4 => {
                let n = arg(pos)?;
                if n > 1000 {
                    bail!("CBOR array too long");
                }
                let mut v = Vec::new();
                for _ in 0..n {
                    v.push(item(b, pos, depth + 1)?);
                }
                Cbor::Array(v)
            }
            5 => {
                let n = arg(pos)?;
                if n > 1000 {
                    bail!("CBOR map too long");
                }
                let mut v = Vec::new();
                for _ in 0..n {
                    let k = item(b, pos, depth + 1)?;
                    v.push((k, item(b, pos, depth + 1)?));
                }
                Cbor::Map(v)
            }
            6 => {
                arg(pos)?;
                item(b, pos, depth + 1)?
            }
            7 => match info {
                20 => Cbor::Bool(false),
                21 => Cbor::Bool(true),
                22 | 23 => Cbor::Null,
                _ => bail!("CBOR simple value not supported"),
            },
            _ => bail!("CBOR type not supported"),
        })
    }
    let mut pos = 0;
    let v = item(b, &mut pos, 0)?;
    Ok((v, pos))
}

// --- COSE keys and signatures ---------------------------------------------

/// COSE algorithm numbers we accept.
pub const ES256: i128 = -7;
pub const EDDSA: i128 = -8;
pub const RS256: i128 = -257;

/// Checks `sig` over `msg` with a COSE public key.
pub fn verify_cose(cose: &[u8], msg: &[u8], sig: &[u8]) -> Result<()> {
    use ring::signature::{ECDSA_P256_SHA256_ASN1, ED25519, RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents, UnparsedPublicKey};
    let (k, _) = cbor_decode(cose)?;
    let alg = k.at(3).and_then(Cbor::int).ok_or_else(|| anyhow!("key without algorithm"))?;
    let kty = k.at(1).and_then(Cbor::int);
    let ok = match (kty, alg) {
        (Some(2), ES256) => {
            let (x, y) = (k.at(-2).and_then(Cbor::bytes).unwrap_or_default(), k.at(-3).and_then(Cbor::bytes).unwrap_or_default());
            if k.at(-1).and_then(Cbor::int) != Some(1) || x.len() != 32 || y.len() != 32 {
                bail!("unsupported EC key");
            }
            let point = [&[4u8][..], x, y].concat();
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).verify(msg, sig).is_ok()
        }
        (Some(1), EDDSA) => {
            let x = k.at(-2).and_then(Cbor::bytes).unwrap_or_default();
            if k.at(-1).and_then(Cbor::int) != Some(6) || x.len() != 32 {
                bail!("unsupported OKP key");
            }
            UnparsedPublicKey::new(&ED25519, x).verify(msg, sig).is_ok()
        }
        (Some(3), RS256) => {
            let (n, e) = (k.at(-1).and_then(Cbor::bytes).unwrap_or_default(), k.at(-2).and_then(Cbor::bytes).unwrap_or_default());
            RsaPublicKeyComponents { n, e }.verify(&RSA_PKCS1_2048_8192_SHA256, msg, sig).is_ok()
        }
        _ => bail!("unsupported key type"),
    };
    if !ok {
        bail!("signature does not match");
    }
    Ok(())
}

/// Whether a COSE key is one we can check signatures with.
fn usable_key(cose: &[u8]) -> bool {
    let Ok((k, _)) = cbor_decode(cose) else { return false };
    matches!((k.at(1).and_then(Cbor::int), k.at(3).and_then(Cbor::int)), (Some(2), Some(ES256)) | (Some(1), Some(EDDSA)) | (Some(3), Some(RS256)))
}

// --- Authenticator data and client data -----------------------------------

pub struct AuthData {
    pub flags: u8,
    pub count: u32,
    /// Credential id and COSE key, when the authenticator added one.
    pub credential: Option<(Vec<u8>, Vec<u8>)>,
}

const UP: u8 = 0x01;
const UV: u8 = 0x04;
const AT: u8 = 0x40;

pub fn parse_auth_data(b: &[u8], rp_id: &str) -> Result<AuthData> {
    if b.len() < 37 {
        bail!("authenticator data too short");
    }
    if b[..32] != *digest(&SHA256, rp_id.as_bytes()).as_ref() {
        bail!("the passkey belongs to another site");
    }
    let flags = b[32];
    if flags & UP == 0 || flags & UV == 0 {
        bail!("the person wasn't verified on the device");
    }
    let count = u32::from_be_bytes([b[33], b[34], b[35], b[36]]);
    let mut credential = None;
    if flags & AT != 0 {
        let rest = b.get(37..).unwrap_or_default();
        if rest.len() < 18 {
            bail!("credential data too short");
        }
        let n = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
        let id = rest.get(18..18 + n).ok_or_else(|| anyhow!("credential id cut short"))?.to_vec();
        let key = rest.get(18 + n..).unwrap_or_default();
        let (_, used) = cbor_decode(key)?;
        credential = Some((id, key[..used].to_vec()));
    }
    Ok(AuthData { flags, count, credential })
}

/// Checks the browser's client data: what was asked, by this site, with our
/// challenge. Returns the challenge.
pub fn check_client_data(json: &[u8], kind: &str, rp_id: &str) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(json)?;
    if v.get("type").and_then(|t| t.as_str()) != Some(kind) {
        bail!("wrong kind of answer");
    }
    if v.get("crossOrigin").and_then(serde_json::Value::as_bool) == Some(true) {
        bail!("answer from a frame of another site");
    }
    let origin = v.get("origin").and_then(|o| o.as_str()).unwrap_or("");
    if !origin_matches(origin, rp_id) {
        bail!("answer from another site ({origin})");
    }
    v.get("challenge").and_then(|c| c.as_str()).map(str::to_string).ok_or_else(|| anyhow!("no challenge"))
}

/// `https://<rp id>[:port]` or a host below it (an app's own host name, see
/// `apphosts.rs`; the browser only offers an RP id that is the page's host or
/// a domain it belongs to), or plain http on localhost (for testing).
pub fn origin_matches(origin: &str, rp_id: &str) -> bool {
    let host_ok = |rest: &str| {
        let (host, port) = rest.split_once(':').unwrap_or((rest, "443"));
        let (host, rp) = (host.to_ascii_lowercase(), rp_id.to_ascii_lowercase());
        (host == rp || host.ends_with(&format!(".{rp}"))) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)) && port.parse::<u16>().is_ok()
    };
    if let Some(rest) = origin.strip_prefix("https://") {
        return host_ok(rest);
    }
    rp_id == "localhost" && origin.strip_prefix("http://").is_some_and(host_ok)
}

/// The RP id for a request: the host name the browser used.
pub fn rp_id_from_host(host: &str) -> Option<String> {
    let h = host.trim().to_ascii_lowercase();
    let h = if h.starts_with('[') { return None } else { h.split(':').next().unwrap_or("").to_string() };
    // IP addresses can't be RP ids.
    if h.is_empty() || h.parse::<std::net::IpAddr>().is_ok() || !h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        return None;
    }
    Some(h)
}

// --- Challenges -------------------------------------------------------------

/// What a challenge is good for: registering a passkey for an account, or
/// signing in, at one site.
fn challenge_purpose(user: Option<i64>, rp_id: &str) -> String {
    match user {
        Some(id) => format!("passkey for {id} at {rp_id}"),
        None => format!("passkey sign-in at {rp_id}"),
    }
}

/// A new challenge for registering (with the account) or signing in. Anyone
/// may ask for one, so it is a ticket and not kept (see `tickets`).
pub fn new_challenge(user: Option<i64>, rp_id: &str) -> String {
    tickets::issue(&challenge_purpose(user, rp_id), CHALLENGE_SECS, "")
}

/// The challenge must come from here, be fresh, and be for the same account
/// and site.
fn check_challenge(c: &str, user: Option<i64>, rp_id: &str) -> Result<()> {
    if tickets::open(&challenge_purpose(user, rp_id), c).is_none() {
        bail!("The request has expired. Please try again.");
    }
    Ok(())
}

/// Uses up the challenge of an answer that is right: each counts once.
fn spend_challenge(c: &str, user: Option<i64>, rp_id: &str) -> Result<()> {
    if !tickets::spend(&challenge_purpose(user, rp_id), c) {
        bail!("The request has expired. Please try again.");
    }
    Ok(())
}

// --- Stored passkeys --------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Passkey {
    pub id: i64,
    #[serde(skip)]
    pub user_id: i64,
    #[serde(skip)]
    pub cred_id: String,
    pub rp_id: String,
    #[serde(skip)]
    pub cose: Vec<u8>,
    #[serde(skip)]
    pub sign_count: i64,
    pub name: String,
    pub created: i64,
    pub last_used: i64,
}

const COLUMNS: &str = "id, user_id, cred_id, rp_id, cose, sign_count, name, created, last_used";

fn row(r: &crate::db::Row) -> Result<Passkey> {
    let cose: String = r.get(4)?;
    Ok(Passkey { id: r.get(0)?, user_id: r.get(1)?, cred_id: r.get(2)?, rp_id: r.get(3)?, cose: unb64(&cose).unwrap_or_default(), sign_count: r.get(5)?, name: r.get(6)?, created: r.get(7)?, last_used: r.get(8)? })
}

/// The account's id as the WebAuthn user handle.
pub fn user_handle(user: i64) -> Vec<u8> {
    user.to_be_bytes().to_vec()
}

impl Store {
    pub fn add_passkey(&self, user: i64, rp_id: &str, cred_id: &[u8], cose: &[u8], count: u32, name: &str) -> Result<Passkey> {
        if !usable_key(cose) {
            bail!("This kind of passkey isn't supported.");
        }
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM passkeys WHERE user_id = ?1", [user], |r| r.get(0))?;
        if n >= MAX_PER_USER {
            bail!("You have too many passkeys.");
        }
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(100).collect();
        let name = if name.is_empty() { "Passkey".to_string() } else { name };
        let id: i64 = self
            .db()
            .query_row(
                "INSERT INTO passkeys (user_id, cred_id, rp_id, cose, sign_count, name, created, last_used) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0) RETURNING id",
                params![user, b64(cred_id), rp_id, b64(cose), i64::from(count), name, now()],
                |r| r.get(0),
            )
            .map_err(|_| anyhow!("This passkey is registered already."))?;
        self.passkey(id)?.ok_or_else(|| anyhow!("passkey vanished"))
    }

    pub fn passkey(&self, id: i64) -> Result<Option<Passkey>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM passkeys WHERE id = ?1"), [id], row).optional()
    }

    pub fn passkey_by_cred(&self, cred_id: &[u8]) -> Result<Option<Passkey>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM passkeys WHERE cred_id = ?1"), [b64(cred_id)], row).optional()
    }

    pub fn passkeys_of(&self, user: i64) -> Result<Vec<Passkey>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLUMNS} FROM passkeys WHERE user_id = ?1 ORDER BY created, id"))?;
        st.query_map([user], row)
    }

    pub fn rename_passkey(&self, id: i64, name: &str) -> Result<()> {
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(100).collect();
        if name.is_empty() {
            bail!("A passkey needs a name.");
        }
        self.db().execute("UPDATE passkeys SET name = ?2 WHERE id = ?1", params![id, name])?;
        Ok(())
    }

    pub fn delete_passkey(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM passkeys WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn delete_passkeys_of(&self, user: i64) -> Result<u64> {
        self.db().execute("DELETE FROM passkeys WHERE user_id = ?1", [user])
    }

    fn passkey_used(&self, id: i64, count: u32) -> Result<()> {
        self.db().execute("UPDATE passkeys SET sign_count = ?2, last_used = ?3 WHERE id = ?1", params![id, i64::from(count), now()])?;
        Ok(())
    }
}

/// Registration: the browser's answer to `navigator.credentials.create`.
pub fn register(store: &Store, user: i64, rp_id: &str, client_data: &[u8], attestation: &[u8], name: &str) -> Result<Passkey> {
    let challenge = check_client_data(client_data, "webauthn.create", rp_id)?;
    check_challenge(&challenge, Some(user), rp_id)?;
    let (att, _) = cbor_decode(attestation)?;
    let auth = att.field("authData").and_then(Cbor::bytes).ok_or_else(|| anyhow!("no authenticator data"))?;
    let data = parse_auth_data(auth, rp_id)?;
    let (cred, key) = data.credential.ok_or_else(|| anyhow!("no credential in the answer"))?;
    if cred.is_empty() || cred.len() > 1023 {
        bail!("bad credential id");
    }
    spend_challenge(&challenge, Some(user), rp_id)?;
    store.add_passkey(user, rp_id, &cred, &key, data.count, name)
}

/// Signing in: the browser's answer to `navigator.credentials.get`.
/// Returns the passkey (and so the account) when everything checks out.
pub fn authenticate(store: &Store, rp_id: &str, cred_id: &[u8], client_data: &[u8], auth_data: &[u8], signature: &[u8], user_handle_in: Option<&[u8]>) -> Result<Passkey> {
    let challenge = check_client_data(client_data, "webauthn.get", rp_id)?;
    check_challenge(&challenge, None, rp_id)?;
    let pk = store.passkey_by_cred(cred_id)?.ok_or_else(|| anyhow!("This passkey isn't known here."))?;
    if pk.rp_id != rp_id {
        bail!("This passkey belongs to another address of the server.");
    }
    if let Some(h) = user_handle_in
        && !h.is_empty()
        && h != user_handle(pk.user_id).as_slice()
    {
        bail!("The passkey doesn't match its account.");
    }
    let data = parse_auth_data(auth_data, rp_id)?;
    let msg = [auth_data, digest(&SHA256, client_data).as_ref()].concat();
    verify_cose(&pk.cose, &msg, signature)?;
    if (data.count != 0 || pk.sign_count != 0) && i64::from(data.count) <= pk.sign_count {
        bail!("The passkey's counter went back; it may have been copied.");
    }
    spend_challenge(&challenge, None, rp_id)?;
    store.passkey_used(pk.id, data.count)?;
    Ok(pk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};

    fn cbor_bytes(b: &[u8]) -> Vec<u8> {
        let mut out = if b.len() < 24 { vec![0x40 | b.len() as u8] } else if b.len() < 256 { vec![0x58, b.len() as u8] } else { vec![0x59, (b.len() >> 8) as u8, b.len() as u8] };
        out.extend_from_slice(b);
        out
    }

    fn cose_ec(pubkey: &[u8]) -> Vec<u8> {
        // {1: 2, 3: -7, -1: 1, -2: x, -3: y}
        let mut k = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21];
        k.extend(cbor_bytes(&pubkey[1..33]));
        k.push(0x22);
        k.extend(cbor_bytes(&pubkey[33..65]));
        k
    }

    fn auth_data(rp: &str, flags: u8, count: u32, cred: Option<(&[u8], &[u8])>) -> Vec<u8> {
        let mut a = digest(&SHA256, rp.as_bytes()).as_ref().to_vec();
        a.push(flags);
        a.extend_from_slice(&count.to_be_bytes());
        if let Some((id, key)) = cred {
            a.extend_from_slice(&[0u8; 16]);
            a.extend_from_slice(&(id.len() as u16).to_be_bytes());
            a.extend_from_slice(id);
            a.extend_from_slice(key);
        }
        a
    }

    fn client(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "type": kind, "challenge": challenge, "origin": origin, "crossOrigin": false })).unwrap()
    }

    fn attestation(auth: &[u8]) -> Vec<u8> {
        // {"fmt": "none", "attStmt": {}, "authData": auth}
        let mut a = vec![0xa3, 0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e', 0x67];
        a.extend_from_slice(b"attStmt");
        a.push(0xa0);
        a.push(0x68);
        a.extend_from_slice(b"authData");
        a.extend(cbor_bytes(auth));
        a
    }

    #[test]
    fn cbor() {
        let (v, n) = cbor_decode(&[0xa2, 0x01, 0x02, 0x63, b'a', b'b', b'c', 0x82, 0x38, 0x18, 0xf5, 0xff]).unwrap();
        assert_eq!(n, 11);
        assert_eq!(v.at(1), Some(&Cbor::Int(2)));
        assert_eq!(v.field("abc"), Some(&Cbor::Array(vec![Cbor::Int(-25), Cbor::Bool(true)])));
        assert!(cbor_decode(&[0x5a, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(cbor_decode(&[0x9f]).is_err());
    }

    #[test]
    fn origins() {
        assert!(origin_matches("https://mail.example.com", "mail.example.com"));
        assert!(origin_matches("https://mail.example.com:8443", "mail.example.com"));
        assert!(origin_matches("http://localhost:8099", "localhost"));
        assert!(!origin_matches("http://mail.example.com", "mail.example.com"));
        assert!(!origin_matches("https://evil.example.com", "mail.example.com"));
        assert!(!origin_matches("https://mail.example.com.evil.net", "mail.example.com"));
        assert!(!origin_matches("https://mail.example.com:x", "mail.example.com"));
        assert!(!origin_matches("https://mail.example.com:1:2", "mail.example.com"));
        for other in ["evil.net/", "evil.net#", "evil.net?", "evil.net\\", "a@evil.net ", "evil.net\0"] {
            assert!(!origin_matches(&format!("https://{other}.mail.example.com"), "mail.example.com"), "{other:?}");
        }
        assert_eq!(rp_id_from_host("Mail.Example.com:443").as_deref(), Some("mail.example.com"));
        assert_eq!(rp_id_from_host("127.0.0.1:8099"), None);
        assert_eq!(rp_id_from_host("[::1]:80"), None);
    }

    #[test]
    fn register_and_sign_in() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let u = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let rp = "mail.example.com";
        let origin = "https://mail.example.com";
        let cred = b"credential-1".to_vec();

        // Registration.
        let ch = new_challenge(Some(u.id), rp);
        let att = attestation(&auth_data(rp, UP | UV | AT, 0, Some((&cred, &cose_ec(pair.public_key().as_ref())))));
        assert!(register(&s, u.id, rp, &client("webauthn.create", &ch, "https://evil.test"), &att, "Laptop").is_err());
        let ch = new_challenge(Some(u.id), rp);
        let pk = register(&s, u.id, rp, &client("webauthn.create", &ch, origin), &att, "Laptop").unwrap();
        assert_eq!(pk.name, "Laptop");
        // The challenge works once.
        assert!(register(&s, u.id, rp, &client("webauthn.create", &ch, origin), &att, "Again").is_err());

        // Signing in.
        let sign = |count: u32, flags: u8, rp_hash: &str| {
            let ch = new_challenge(None, rp);
            let cd = client("webauthn.get", &ch, origin);
            let ad = auth_data(rp_hash, flags, count, None);
            let sig = pair.sign(&rng, &[ad.as_slice(), digest(&SHA256, &cd).as_ref()].concat()).unwrap();
            (cd, ad, sig.as_ref().to_vec())
        };
        let (cd, ad, sig) = sign(5, UP | UV, rp);
        let got = authenticate(&s, rp, &cred, &cd, &ad, &sig, Some(&user_handle(u.id))).unwrap();
        assert_eq!(got.user_id, u.id);
        // Counter must grow; user verification is needed; the right site.
        let (cd, ad, sig) = sign(5, UP | UV, rp);
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, None).is_err());
        let (cd, ad, sig) = sign(6, UP, rp);
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, None).is_err());
        let (cd, ad, sig) = sign(7, UP | UV, "other.example.com");
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, None).is_err());
        // A wrong signature or user handle.
        let (cd, ad, mut sig) = sign(8, UP | UV, rp);
        let last = sig.len() - 1;
        sig[last] ^= 1;
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, None).is_err());
        let (cd, ad, sig) = sign(9, UP | UV, rp);
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, Some(&user_handle(u.id + 1))).is_err());
        let (cd, ad, sig) = sign(10, UP | UV, rp);
        assert!(authenticate(&s, rp, &cred, &cd, &ad, &sig, None).is_ok());

        // Ed25519 keys work too.
        let ed = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
        let mut cose = vec![0xa4, 0x01, 0x01, 0x03, 0x27, 0x20, 0x06, 0x21];
        cose.extend(cbor_bytes(ed.public_key().as_ref()));
        let ch = new_challenge(Some(u.id), rp);
        register(&s, u.id, rp, &client("webauthn.create", &ch, origin), &attestation(&auth_data(rp, UP | UV | AT, 0, Some((b"ed", &cose)))), "Key").unwrap();
        let ch = new_challenge(None, rp);
        let cd = client("webauthn.get", &ch, origin);
        let ad = auth_data(rp, UP | UV, 0, None);
        let sig = ed.sign(&[ad.as_slice(), digest(&SHA256, &cd).as_ref()].concat());
        assert!(authenticate(&s, rp, b"ed", &cd, &ad, sig.as_ref(), None).is_ok());
        assert_eq!(s.passkeys_of(u.id).unwrap().len(), 2);
    }
}
