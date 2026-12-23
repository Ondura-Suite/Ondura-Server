//! S/MIME: signing and encrypting mail sent from the web app, and checking
//! and decrypting S/MIME mail when it is shown.
//!
//! Keys are imported from PKCS#12 or PEM and kept on the server, sealed with
//! a server key (`<data_dir>/smime.key`, AES-256-GCM). The crypto is our own
//! where `ring` has no API for it: ASN.1, RSA key transport, AES-CBC/3DES and
//! PKCS#12 (see the sub-modules). Mail programs (Outlook, Thunderbird, phones)
//! keep doing S/MIME themselves; the server stores their messages unchanged.

pub mod aes;
pub mod asn1;
pub mod cert;
pub mod cms;
pub mod crl;
pub mod ocsp;
pub mod ec;
pub mod key;
pub mod pkcs12;
pub mod rsa;
#[cfg(test)]
pub mod testdata;

use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;

pub use cert::Cert;
pub use key::PrivateKey;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

pub mod oids {
    pub const DATA: &str = "1.2.840.113549.1.7.1";
    pub const SIGNED_DATA: &str = "1.2.840.113549.1.7.2";
    pub const ENVELOPED_DATA: &str = "1.2.840.113549.1.7.3";
    pub const ENCRYPTED_DATA: &str = "1.2.840.113549.1.7.6";
    pub const AUTH_ENVELOPED_DATA: &str = "1.2.840.113549.1.9.16.1.23";
    pub const RSA: &str = "1.2.840.113549.1.1.1";
    pub const SHA1_RSA: &str = "1.2.840.113549.1.1.5";
    pub const SHA256_RSA: &str = "1.2.840.113549.1.1.11";
    pub const SHA384_RSA: &str = "1.2.840.113549.1.1.12";
    pub const SHA512_RSA: &str = "1.2.840.113549.1.1.13";
    pub const EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
    pub const ECDSA_SHA256: &str = "1.2.840.10045.4.3.2";
    pub const ECDSA_SHA384: &str = "1.2.840.10045.4.3.3";
    pub const P256: &str = "1.2.840.10045.3.1.7";
    pub const P384: &str = "1.3.132.0.34";
    pub const SHA1: &str = "1.3.14.3.2.26";
    pub const MD5: &str = "1.2.840.113549.2.5";
    pub const SHA256: &str = "2.16.840.1.101.3.4.2.1";
    pub const SHA384: &str = "2.16.840.1.101.3.4.2.2";
    pub const SHA512: &str = "2.16.840.1.101.3.4.2.3";
    pub const AES128_CBC: &str = "2.16.840.1.101.3.4.1.2";
    pub const AES192_CBC: &str = "2.16.840.1.101.3.4.1.22";
    pub const AES256_CBC: &str = "2.16.840.1.101.3.4.1.42";
    pub const AES128_GCM: &str = "2.16.840.1.101.3.4.1.6";
    pub const AES256_GCM: &str = "2.16.840.1.101.3.4.1.46";
    pub const DES_EDE3_CBC: &str = "1.2.840.113549.3.7";
    pub const CONTENT_TYPE: &str = "1.2.840.113549.1.9.3";
    pub const MESSAGE_DIGEST: &str = "1.2.840.113549.1.9.4";
    pub const SIGNING_TIME: &str = "1.2.840.113549.1.9.5";
    pub const SMIME_CAPABILITIES: &str = "1.2.840.113549.1.9.15";
    pub const EMAIL_ADDRESS: &str = "1.2.840.113549.1.9.1";
    pub const COMMON_NAME: &str = "2.5.4.3";
    pub const ORGANIZATION: &str = "2.5.4.10";
    pub const SUBJECT_ALT_NAME: &str = "2.5.29.17";
    pub const SUBJECT_KEY_ID: &str = "2.5.29.14";
    pub const KEY_USAGE: &str = "2.5.29.15";
    pub const BASIC_CONSTRAINTS: &str = "2.5.29.19";
    pub const NAME_CONSTRAINTS: &str = "2.5.29.30";
    pub const EXT_KEY_USAGE: &str = "2.5.29.37";
    pub const CRL_DISTRIBUTION_POINTS: &str = "2.5.29.31";
    pub const AUTHORITY_KEY_ID: &str = "2.5.29.35";
    pub const CRL_NUMBER: &str = "2.5.29.20";
    pub const DELTA_CRL_INDICATOR: &str = "2.5.29.27";
    pub const ISSUING_DISTRIBUTION_POINT: &str = "2.5.29.28";
    pub const AUTHORITY_INFO_ACCESS: &str = "1.3.6.1.5.5.7.1.1";
    pub const AD_OCSP: &str = "1.3.6.1.5.5.7.48.1";
    pub const ECDH_SHA1_KDF: &str = "1.3.133.16.840.63.0.2";
    pub const ECDH_SHA256_KDF: &str = "1.3.132.1.11.1";
    pub const ECDH_SHA384_KDF: &str = "1.3.132.1.11.2";
    pub const ECDH_SHA512_KDF: &str = "1.3.132.1.11.3";
    pub const AES128_WRAP: &str = "2.16.840.1.101.3.4.1.5";
    pub const AES192_WRAP: &str = "2.16.840.1.101.3.4.1.25";
    pub const AES256_WRAP: &str = "2.16.840.1.101.3.4.1.45";
    pub const EKU_EMAIL: &str = "1.3.6.1.5.5.7.3.4";
    pub const EKU_ANY: &str = "2.5.29.37.0";
    pub const PBES2: &str = "1.2.840.113549.1.5.13";
    pub const PBKDF2: &str = "1.2.840.113549.1.5.12";
    pub const HMAC_SHA1: &str = "1.2.840.113549.2.7";
    pub const HMAC_SHA256: &str = "1.2.840.113549.2.9";
    pub const HMAC_SHA512: &str = "1.2.840.113549.2.11";
    pub const PBE_SHA1_3DES: &str = "1.2.840.113549.1.12.1.3";
    pub const PBE_SHA1_RC2_128: &str = "1.2.840.113549.1.12.1.5";
    pub const PBE_SHA1_RC2_40: &str = "1.2.840.113549.1.12.1.6";
    pub const KEY_BAG: &str = "1.2.840.113549.1.12.10.1.1";
    pub const SHROUDED_KEY_BAG: &str = "1.2.840.113549.1.12.10.1.2";
    pub const CERT_BAG: &str = "1.2.840.113549.1.12.10.1.3";
    pub const X509_CERT: &str = "1.2.840.113549.1.9.22.1";
}

/// Compare two byte strings in time that depends only on their lengths.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ------------------------------------------------------------- importing

/// A key with its certificate (and the chain that came with it).
pub struct Identity {
    pub cert: Cert,
    pub chain: Vec<Cert>,
    /// PKCS#8 or PKCS#1 DER.
    pub key_der: Vec<u8>,
}

impl Identity {
    pub fn key(&self) -> Result<PrivateKey> {
        PrivateKey::from_der(&self.key_der)
    }
}

/// Read a PKCS#12 file or PEM text (certificate + unencrypted key).
pub fn import(data: &[u8], password: &str) -> Result<Identity> {
    let (keys, certs): (Vec<Vec<u8>>, Vec<Cert>) = if data.starts_with(b"-----") || data.windows(11).any(|w| w == b"-----BEGIN ") {
        let text = String::from_utf8_lossy(data);
        if text.contains("ENCRYPTED PRIVATE KEY") {
            bail!("Encrypted PEM keys aren't supported; use a PKCS#12 (.p12/.pfx) file.");
        }
        let mut keys = cert::pem_blocks(&text, "PRIVATE KEY");
        keys.extend(cert::pem_blocks(&text, "RSA PRIVATE KEY"));
        keys.extend(cert::pem_blocks(&text, "EC PRIVATE KEY"));
        (keys, Cert::all_from_pem(&text))
    } else {
        let c = pkcs12::parse(data, password)?;
        (c.keys, c.certs.iter().filter_map(|d| Cert::parse(d).ok()).collect())
    };
    let key_der = keys.into_iter().next().ok_or_else(|| anyhow!("No private key found."))?;
    let key = PrivateKey::from_der(&key_der)?;
    let pos = certs.iter().position(|c| key.matches(c)).ok_or_else(|| anyhow!("No certificate matches the private key."))?;
    let mut chain = certs;
    let cert = chain.remove(pos);
    if cert.emails.is_empty() {
        bail!("The certificate has no e-mail address.");
    }
    Ok(Identity { cert, chain, key_der })
}

// --------------------------------------------------------------- sealing

/// The server key that seals stored private keys.
fn seal_key(dir: &Path) -> Result<&'static ring::aead::LessSafeKey> {
    static K: OnceLock<ring::aead::LessSafeKey> = OnceLock::new();
    if let Some(k) = K.get() {
        return Ok(k);
    }
    let read = || -> Result<ring::aead::LessSafeKey> {
        let text = crate::keyfile::load_or_make(&dir.join("smime.key"), || {
            let mut k = [0u8; 32];
            rand::fill(&mut k);
            Ok(STANDARD.encode(k))
        })?;
        let unbound = ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, &STANDARD.decode(text)?).map_err(|_| anyhow!("smime.key is damaged"))?;
        Ok(ring::aead::LessSafeKey::new(unbound))
    };
    let key = read().context("S/MIME key store unavailable")?;
    Ok(K.get_or_init(|| key))
}

fn seal(dir: &Path, plain: &[u8], user_id: i64) -> Result<String> {
    let key = seal_key(dir)?;
    let mut nonce = [0u8; 12];
    rand::fill(&mut nonce);
    let mut buf = plain.to_vec();
    key.seal_in_place_append_tag(ring::aead::Nonce::assume_unique_for_key(nonce), ring::aead::Aad::from(user_id.to_be_bytes()), &mut buf)
        .map_err(|_| anyhow!("sealing failed"))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&buf);
    Ok(STANDARD.encode(out))
}

fn unseal(dir: &Path, sealed: &str, user_id: i64) -> Result<Vec<u8>> {
    let key = seal_key(dir)?;
    let raw = STANDARD.decode(sealed)?;
    if raw.len() < 28 {
        bail!("bad sealed key");
    }
    let nonce: [u8; 12] = raw[..12].try_into()?;
    let mut buf = raw[12..].to_vec();
    let plain = key
        .open_in_place(ring::aead::Nonce::assume_unique_for_key(nonce), ring::aead::Aad::from(user_id.to_be_bytes()), &mut buf)
        .map_err(|_| anyhow!("The stored key can't be opened (was smime.key replaced?)."))?;
    Ok(plain.to_vec())
}

// --------------------------------------------------------------- storage

/// A stored own certificate (without the key).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnCert {
    pub id: i64,
    pub email: String,
    pub subject: String,
    pub issuer: String,
    pub not_after: i64,
    pub fingerprint: String,
    pub created: i64,
}

/// A certificate of someone else, collected from signed mail.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownCert {
    pub email: String,
    pub subject: String,
    pub issuer: String,
    pub not_after: i64,
    pub fingerprint: String,
    pub seen: i64,
}

/// Own certificates kept per account, and others' certificates per account.
pub const MAX_OWN: i64 = 10;
pub const MAX_KNOWN: i64 = 2000;

fn b64_list(certs: &[Cert]) -> String {
    certs.iter().map(|c| STANDARD.encode(&c.der)).collect::<Vec<_>>().join(",")
}

fn certs_from_list(s: &str) -> Vec<Cert> {
    s.split(',').filter(|p| !p.is_empty()).filter_map(|p| STANDARD.decode(p).ok()).filter_map(|d| Cert::parse(&d).ok()).collect()
}

impl Store {
    pub fn add_smime_identity(&self, dir: &Path, user_id: i64, id: &Identity) -> Result<i64> {
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM smime_keys WHERE user_id = ?1", [user_id], |r| r.get(0))?;
        if n >= MAX_OWN {
            bail!("Remove an old certificate first.");
        }
        let fp = id.cert.fingerprint();
        let exists: Option<i64> = db.query_row("SELECT id FROM smime_keys WHERE user_id = ?1 AND fingerprint = ?2", params![user_id, &fp], |r| r.get(0)).optional()?;
        if let Some(e) = exists {
            return Ok(e);
        }
        let sealed = seal(dir, &id.key_der, user_id)?;
        db.query_row(
            "INSERT INTO smime_keys (user_id, email, cert, chain, key, subject, issuer, not_after, fingerprint, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
            params![
                user_id,
                id.cert.emails.join(","),
                STANDARD.encode(&id.cert.der),
                b64_list(&id.chain),
                sealed,
                &id.cert.subject,
                &id.cert.issuer,
                id.cert.not_after,
                &fp,
                now()
            ],
            |r| r.get(0),
        )
    }

    pub fn smime_certs_own(&self, user_id: i64) -> Result<Vec<OwnCert>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, email, subject, issuer, not_after, fingerprint, created FROM smime_keys WHERE user_id = ?1 ORDER BY not_after DESC, id DESC")?;
        st.query_map([user_id], |r| {
            Ok(OwnCert { id: r.get(0)?, email: r.get(1)?, subject: r.get(2)?, issuer: r.get(3)?, not_after: r.get(4)?, fingerprint: r.get(5)?, created: r.get(6)? })
        })
    }

    /// The DER of one of the account's own certificates.
    pub fn smime_own_cert(&self, user_id: i64, id: i64) -> Result<Option<Vec<u8>>> {
        let c: Option<String> = self.db_read().query_row("SELECT cert FROM smime_keys WHERE id = ?1 AND user_id = ?2", params![id, user_id], |r| r.get(0)).optional()?;
        Ok(c.and_then(|c| STANDARD.decode(c).ok()))
    }

    pub fn delete_smime_identity(&self, user_id: i64, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM smime_keys WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
        Ok(())
    }

    /// The account's keys, newest first (for decrypting).
    pub fn smime_identities(&self, dir: &Path, user_id: i64) -> Result<Vec<Identity>> {
        let db = self.db_read();
        let st = db.prepare("SELECT cert, chain, key FROM smime_keys WHERE user_id = ?1 ORDER BY not_after DESC, id DESC")?;
        let rows: Vec<(String, String, String)> = st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut out = Vec::new();
        for (c, chain, k) in rows {
            let Ok(cert) = STANDARD.decode(&c).map_err(anyhow::Error::from).and_then(|d| Cert::parse(&d)) else { continue };
            out.push(Identity { cert, chain: certs_from_list(&chain), key_der: unseal(dir, &k, user_id)? });
        }
        Ok(out)
    }

    /// The identity to sign mail from `email` with: valid now, newest first.
    pub fn smime_signer(&self, dir: &Path, user_id: i64, email: &str) -> Result<Option<Identity>> {
        let t = now();
        Ok(self.smime_identities(dir, user_id)?.into_iter().find(|i| i.cert.valid_at(t) && i.cert.emails.iter().any(|e| e.eq_ignore_ascii_case(email))))
    }

    /// Remember the certificate a valid signature came with. Anybody can make
    /// one that names somebody else: without a trusted issuer it stands for
    /// the sender of the message alone.
    pub fn remember_smime_cert(&self, user_id: i64, s: &SenderCert) -> Result<()> {
        let db = self.db();
        let c = &s.cert;
        let fp = c.fingerprint();
        for email in c.emails.iter().filter(|e| s.trusted || **e == s.email) {
            let updated = db.execute(
                "UPDATE smime_known SET seen = ?3, trusted = CASE WHEN ?5 = 1 THEN 1 ELSE trusted END WHERE user_id = ?1 AND fingerprint = ?2 AND email = ?4",
                params![user_id, &fp, now(), email, i64::from(s.trusted)],
            )?;
            if updated == 0 {
                let n: i64 = db.query_row("SELECT COUNT(*) FROM smime_known WHERE user_id = ?1", [user_id], |r| r.get(0))?;
                if n >= MAX_KNOWN {
                    db.execute("DELETE FROM smime_known WHERE id = (SELECT id FROM smime_known WHERE user_id = ?1 ORDER BY trusted, seen LIMIT 1)", [user_id])?;
                }
                db.execute(
                    "INSERT INTO smime_known (user_id, email, cert, subject, issuer, not_after, fingerprint, seen, trusted) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![user_id, email, STANDARD.encode(&c.der), &c.subject, &c.issuer, c.not_after, &fp, now(), i64::from(s.trusted)],
                )?;
            }
        }
        Ok(())
    }

    pub fn smime_known(&self, user_id: i64) -> Result<Vec<KnownCert>> {
        let db = self.db_read();
        let st = db.prepare("SELECT email, subject, issuer, not_after, fingerprint, seen FROM smime_known WHERE user_id = ?1 ORDER BY email, seen DESC")?;
        st.query_map([user_id], |r| Ok(KnownCert { email: r.get(0)?, subject: r.get(1)?, issuer: r.get(2)?, not_after: r.get(3)?, fingerprint: r.get(4)?, seen: r.get(5)? }))
    }

    pub fn forget_smime_cert(&self, user_id: i64, email: &str, fingerprint: &str) -> Result<()> {
        self.db().execute("DELETE FROM smime_known WHERE user_id = ?1 AND email = ?2 AND fingerprint = ?3", params![user_id, email, fingerprint])?;
        Ok(())
    }

    /// The certificate to encrypt for `email`: an account on this server uses
    /// its own newest certificate. Of the ones seen in signed mail the newest
    /// from a trusted issuer counts, otherwise the first: a later one could be
    /// from somebody who only calls themselves that.
    pub fn smime_recipient_cert(&self, user_id: i64, email: &str) -> Result<Option<Cert>> {
        let t = now();
        let email = email.trim().to_ascii_lowercase();
        if let Some((owner, _)) = self.resolve_address(&email)? {
            let db = self.db_read();
            let st = db.prepare("SELECT cert FROM smime_keys WHERE user_id = ?1 ORDER BY not_after DESC, id DESC")?;
            let rows: Vec<String> = st.query_map([owner], |r| r.get(0))?;
            let found = rows.iter().filter_map(|c| STANDARD.decode(c).ok()).filter_map(|d| Cert::parse(&d).ok()).find(|c| c.valid_at(t) && key::usable(c));
            if found.is_some() {
                return Ok(found);
            }
        }
        let db = self.db_read();
        let st = db.prepare("SELECT cert FROM smime_known WHERE user_id = ?1 AND email = ?2 ORDER BY trusted DESC, CASE WHEN trusted = 1 THEN -seen ELSE id END")?;
        let rows: Vec<String> = st.query_map(params![user_id, &email], |r| r.get(0))?;
        Ok(rows.iter().filter_map(|c| STANDARD.decode(c).ok()).filter_map(|d| Cert::parse(&d).ok()).find(|c| c.valid_at(t) && key::usable(c)))
    }
}

/// A root (or intermediate) certificate the administrator trusts.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RootInfo {
    pub id: i64,
    pub subject: String,
    pub issuer: String,
    pub not_after: i64,
    pub fingerprint: String,
    pub ca: bool,
}

/// Trusted certificates kept at most.
pub const MAX_ROOTS: i64 = 200;

impl Store {
    pub fn smime_roots(&self) -> Result<Vec<(RootInfo, Cert)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, cert FROM smime_roots ORDER BY LOWER(subject), id")?;
        let rows: Vec<(i64, String)> = st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, c)| {
                let cert = Cert::parse(&STANDARD.decode(c).ok()?).ok()?;
                Some((RootInfo { id, subject: cert.subject.clone(), issuer: cert.issuer.clone(), not_after: cert.not_after, fingerprint: cert.fingerprint(), ca: cert.ca == Some(true) }, cert))
            })
            .collect())
    }

    /// Only the certificates (for checking signatures).
    pub fn smime_root_certs(&self) -> Vec<Cert> {
        self.smime_roots().map(|v| v.into_iter().map(|(_, c)| c).collect()).unwrap_or_default()
    }

    /// Add certificates from PEM text or DER; returns how many were new.
    pub fn add_smime_roots(&self, data: &[u8]) -> Result<usize> {
        let certs: Vec<Cert> = if data.windows(11).any(|w| w == b"-----BEGIN ") {
            Cert::all_from_pem(&String::from_utf8_lossy(data))
        } else {
            Cert::parse(data).into_iter().collect()
        };
        if certs.is_empty() {
            bail!("No certificate found in the file.");
        }
        let db = self.db();
        let mut added = 0;
        for c in certs {
            let fp = c.fingerprint();
            let exists: Option<i64> = db.query_row("SELECT id FROM smime_roots WHERE fingerprint = ?1", [&fp], |r| r.get(0)).optional()?;
            if exists.is_some() {
                continue;
            }
            let n: i64 = db.query_row("SELECT COUNT(*) FROM smime_roots", params![], |r| r.get(0))?;
            if n >= MAX_ROOTS {
                bail!("Too many trusted certificates.");
            }
            db.execute(
                "INSERT INTO smime_roots (cert, subject, not_after, fingerprint, created) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![STANDARD.encode(&c.der), &c.subject, c.not_after, &fp, now()],
            )?;
            added += 1;
        }
        Ok(added)
    }

    /// Take a trusted certificate away; the ones it vouched for have to be
    /// shown to be trusted again.
    pub fn delete_smime_root(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM smime_roots WHERE id = ?1", [id])?;
        db.execute("UPDATE smime_known SET trusted = 0 WHERE trusted <> 0", params![])?;
        Ok(())
    }
}

// ------------------------------------------------------ revocation lists

/// A stored revocation list, for the Admin Center.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrlInfo {
    pub url: String,
    pub issuer: String,
    /// None for one fetched before they were counted (at most a day ago).
    pub entries: Option<usize>,
    pub this_update: i64,
    pub next_update: i64,
    pub fetched: i64,
    pub error: String,
}

/// The largest revocation list fetched.
pub const MAX_CRL_BYTES: usize = 20 * 1024 * 1024;
/// Lists nobody needed for this long are dropped.
const CRL_UNUSED: i64 = 60 * 86_400;
/// Lists are fetched again after a day even when not yet due, and a failed
/// fetch is retried after 15 minutes.
const CRL_MAX_AGE: i64 = 86_400;
const CRL_RETRY: i64 = 900;

/// What the lists said about certificates, by the list's address, the
/// issuer's certificate and the serial number, with the time the list was
/// fetched. Lists have up to 20 MB, and a signed message asks for them
/// whenever somebody opens it.
pub(crate) type Looked = std::collections::HashMap<(String, String, Vec<u8>), (i64, Option<crl::Answer>)>;
/// As many are kept.
const MOST_LOOKED: usize = 10_000;

impl Store {
    /// The stored list for an address (DER).
    pub fn smime_crl(&self, url: &str) -> Option<Vec<u8>> {
        let data: String = self.db_read().query_row("SELECT data FROM smime_crls WHERE url = ?1", [url], |r| r.get(0)).optional().ok()??;
        if data.is_empty() { None } else { STANDARD.decode(data).ok() }
    }

    /// What the stored list for an address says about a certificate made by
    /// `issuer`; nothing without a list that can be read. A list is read once
    /// for each certificate, and only one at a time.
    pub fn smime_crl_says(&self, url: &str, c: &Cert, issuer: &Cert) -> Option<crl::Answer> {
        let (fetched, used): (i64, i64) = self.db_read().query_row("SELECT fetched, used FROM smime_crls WHERE url = ?1", [url], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok()??;
        if used < now() - 86_400 {
            let _ = self.db().execute("UPDATE smime_crls SET used = ?2 WHERE url = ?1", params![url, now()]);
        }
        if fetched == 0 {
            return None;
        }
        let key = (url.to_string(), issuer.fingerprint(), c.serial.clone());
        crate::blocking(|| {
            let mut looked = self.looked.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, answer)) = looked.get(&key).filter(|(at, _)| *at == fetched) {
                return *answer;
            }
            let answer = self.smime_crl(url).and_then(|d| crl::Crl::parse(&d).ok()).map(|l| l.answer(c, issuer));
            if looked.len() >= MOST_LOOKED {
                looked.clear();
            }
            looked.insert(key, (fetched, answer));
            answer
        })
    }

    /// Note addresses whose list is needed (fetched by [`refresh_crls`]).
    pub fn want_smime_crls(&self, urls: &[String]) -> Result<()> {
        let db = self.db();
        for url in urls.iter().take(8) {
            db.execute(
                "INSERT INTO smime_crls (url, data, issuer, this_update, next_update, fetched, tried, error, used) VALUES (?1, '', '', 0, 0, 0, 0, '', ?2) ON CONFLICT (url) DO UPDATE SET used = excluded.used",
                params![url, now()],
            )?;
        }
        Ok(())
    }

    /// Addresses due for a fetch: never fetched, out of date soon, or older
    /// than a day; not tried in the last 15 minutes.
    pub fn smime_crls_due(&self, at: i64) -> Result<Vec<String>> {
        let db = self.db();
        db.execute("DELETE FROM smime_crls WHERE used < ?1", [at - CRL_UNUSED])?;
        let st = db.prepare("SELECT url FROM smime_crls WHERE tried < ?1 AND (fetched = 0 OR next_update < ?2 OR fetched < ?3) ORDER BY tried LIMIT 20")?;
        st.query_map(params![at - CRL_RETRY, at + 3600, at - CRL_MAX_AGE], |r| r.get(0))
    }

    pub fn save_smime_crl(&self, url: &str, der: &[u8], list: &crl::Crl) -> Result<()> {
        let issuer = asn1::parse(&list.issuer_raw).map(|n| cert::display_name(&n)).unwrap_or_default();
        let t = now();
        self.db().execute(
            "UPDATE smime_crls SET data = ?2, issuer = ?3, this_update = ?4, next_update = ?5, fetched = ?6, tried = ?6, error = '', entries = ?7 WHERE url = ?1",
            params![url, STANDARD.encode(der), issuer, list.this_update, list.next_update.unwrap_or(t + 7 * 86_400), t, list.entries as i64],
        )?;
        self.looked.lock().unwrap_or_else(|e| e.into_inner()).retain(|(of, ..), _| of != url);
        Ok(())
    }

    /// A failed fetch keeps the previous list.
    pub fn smime_crl_failed(&self, url: &str, error: &str) -> Result<()> {
        let error: String = error.chars().take(300).collect();
        self.db().execute("UPDATE smime_crls SET tried = ?2, error = ?3 WHERE url = ?1", params![url, now(), error])?;
        Ok(())
    }

    pub fn smime_crl_list(&self) -> Result<Vec<CrlInfo>> {
        let db = self.db_read();
        let st = db.prepare("SELECT url, issuer, entries, this_update, next_update, fetched, error FROM smime_crls ORDER BY LOWER(issuer), url")?;
        st.query_map(params![], |r| {
            let entries: i64 = r.get(2)?;
            Ok(CrlInfo { url: r.get(0)?, issuer: r.get(1)?, entries: usize::try_from(entries).ok(), this_update: r.get(3)?, next_update: r.get(4)?, fetched: r.get(5)?, error: r.get(6)? })
        })
    }
}

// ------------------------------------------------------------- OCSP answers

/// A stored OCSP answer, for the Admin Center.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcspInfo {
    pub responder: String,
    pub subject: String,
    /// `good`, `revoked`, `unknown` or empty before the first answer.
    pub status: String,
    pub this_update: i64,
    pub next_update: i64,
    pub fetched: i64,
    pub error: String,
}

/// The largest OCSP response fetched.
pub const MAX_OCSP_BYTES: usize = 64 * 1024;

impl Store {
    /// The stored response for a request address (DER).
    pub fn smime_ocsp(&self, url: &str) -> Option<Vec<u8>> {
        let (data, used): (String, i64) = self.db_read().query_row("SELECT data, used FROM smime_ocsp WHERE url = ?1", [url], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok()??;
        if used < now() - 86_400 {
            let _ = self.db().execute("UPDATE smime_ocsp SET used = ?2 WHERE url = ?1", params![url, now()]);
        }
        if data.is_empty() { None } else { STANDARD.decode(data).ok() }
    }

    /// Note request addresses whose answer is needed (fetched by
    /// [`refresh_crls`]); `subject` names the certificate for the Admin Center.
    pub fn want_smime_ocsp(&self, urls: &[(String, String)]) -> Result<()> {
        let db = self.db();
        for (url, subject) in urls.iter().take(8) {
            if url.len() > 2000 {
                continue;
            }
            db.execute(
                "INSERT INTO smime_ocsp (url, subject, data, status, this_update, next_update, fetched, tried, error, used) VALUES (?1, ?2, '', '', 0, 0, 0, 0, '', ?3) ON CONFLICT (url) DO UPDATE SET used = excluded.used",
                params![url, subject, now()],
            )?;
        }
        Ok(())
    }

    /// Request addresses due for a fetch, like revocation lists.
    pub fn smime_ocsp_due(&self, at: i64) -> Result<Vec<String>> {
        let db = self.db();
        db.execute("DELETE FROM smime_ocsp WHERE used < ?1", [at - CRL_UNUSED])?;
        let st = db.prepare("SELECT url FROM smime_ocsp WHERE tried < ?1 AND (fetched = 0 OR next_update < ?2 OR fetched < ?3) ORDER BY tried LIMIT 20")?;
        st.query_map(params![at - CRL_RETRY, at + 3600, at - CRL_MAX_AGE], |r| r.get(0))
    }

    pub fn save_smime_ocsp(&self, url: &str, der: &[u8], status: &str, this_update: i64, next_update: Option<i64>) -> Result<()> {
        self.db().execute(
            "UPDATE smime_ocsp SET data = ?2, status = ?3, this_update = ?4, next_update = ?5, fetched = ?6, tried = ?6, error = '' WHERE url = ?1",
            params![url, STANDARD.encode(der), status, this_update, next_update.unwrap_or(this_update + 86_400), now()],
        )?;
        Ok(())
    }

    /// A failed fetch keeps the previous answer.
    pub fn smime_ocsp_failed(&self, url: &str, error: &str) -> Result<()> {
        let error: String = error.chars().take(300).collect();
        self.db().execute("UPDATE smime_ocsp SET tried = ?2, error = ?3 WHERE url = ?1", params![url, now(), error])?;
        Ok(())
    }

    pub fn smime_ocsp_list(&self) -> Result<Vec<OcspInfo>> {
        let db = self.db_read();
        let st = db.prepare("SELECT url, subject, status, this_update, next_update, fetched, error FROM smime_ocsp ORDER BY LOWER(subject), url")?;
        st.query_map(params![], |r| {
            let url: String = r.get(0)?;
            // The responder is the address without the encoded request.
            let responder = url.rsplit_once('/').map_or(url.clone(), |(b, _)| format!("{b}/"));
            Ok(OcspInfo { responder, subject: r.get(1)?, status: r.get(2)?, this_update: r.get(3)?, next_update: r.get(4)?, fetched: r.get(5)?, error: r.get(6)? })
        })
    }
}

/// Has the lists and answers fetched that were missing in a check, so the
/// next one has them.
pub fn fetch_wanted(app: &crate::app::Shared, w: &Wanted) {
    let noted = (!w.crls.is_empty() && app.store.want_smime_crls(&w.crls).is_ok()) | (!w.ocsp.is_empty() && app.store.want_smime_ocsp(&w.ocsp).is_ok());
    if noted && let Ok(rt) = tokio::runtime::Handle::try_current() {
        let app = app.clone();
        rt.spawn(async move { refresh_crls(&app.store).await });
    }
}

/// Fetch the revocation lists and OCSP answers that are due. Runs one at a
/// time.
pub async fn refresh_crls(store: &Store) {
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_running) = RUNNING.try_lock() else { return };
    // One that can't be read is noted like one that can't be fetched, or it
    // would come first every time and the others never.
    fn read<T>(parse: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::services::held("reading a revocation answer", parse).unwrap_or_else(|| Err(anyhow!("it can't be read")))
    }
    for url in store.smime_crls_due(now()).unwrap_or_default() {
        let got = crate::fetch::get_bytes(&url, MAX_CRL_BYTES, "application/pkix-crl, */*").await.and_then(|d| read(|| crl::Crl::parse(&d)).map(|l| (d, l)));
        let r = match got {
            Ok((data, list)) => {
                // Keep DER, also for lists served as PEM.
                let der = if data.starts_with(b"-----") { cert::pem_blocks(&String::from_utf8_lossy(&data), "X509 CRL").into_iter().next().unwrap_or_default() } else { data };
                store.save_smime_crl(&url, &der, &list)
            }
            Err(e) => {
                tracing::info!(url, "revocation list not fetched: {e:#}");
                store.smime_crl_failed(&url, &format!("{e:#}"))
            }
        };
        if let Err(e) = r {
            tracing::warn!("storing a revocation list failed: {e:#}");
        }
    }
    for url in store.smime_ocsp_due(now()).unwrap_or_default() {
        let got = crate::fetch::get_bytes(&url, MAX_OCSP_BYTES, "application/ocsp-response").await.and_then(|d| read(|| ocsp::Response::parse(&d)).map(|r| (d, r)));
        let r = match got {
            Ok((der, resp)) => {
                let (status, this_update, next_update) = resp.summary();
                store.save_smime_ocsp(&url, &der, status, this_update, next_update)
            }
            Err(e) => {
                tracing::info!(url, "OCSP answer not fetched: {e:#}");
                store.smime_ocsp_failed(&url, &format!("{e:#}"))
            }
        };
        if let Err(e) = r {
            tracing::warn!("storing an OCSP answer failed: {e:#}");
        }
    }
}

// --------------------------------------------------------- message level

/// Split a message into its header block (without the blank line) and body.
fn split(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(body) = raw.strip_prefix(b"\r\n") {
        return (&[], body);
    }
    match raw.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => (&raw[..i + 2], &raw[i + 4..]),
        None => (raw, &[]),
    }
}

/// Header fields as (name, full field bytes including folded lines).
fn fields(head: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for line in head.split_inclusive(|b| *b == b'\n') {
        if (line.starts_with(b" ") || line.starts_with(b"\t")) && !out.is_empty() {
            if let Some(last) = out.last_mut() {
                last.1.extend_from_slice(line);
            }
            continue;
        }
        if line == b"\r\n" || line.is_empty() {
            continue;
        }
        let name = line.iter().position(|b| *b == b':').map(|i| String::from_utf8_lossy(&line[..i]).trim().to_ascii_lowercase()).unwrap_or_default();
        out.push((name, line.to_vec()));
    }
    out
}

fn field_value(f: &[u8]) -> String {
    let s = String::from_utf8_lossy(f);
    s.split_once(':').map(|(_, v)| v.replace("\r\n", "").replace('\n', "").trim().to_string()).unwrap_or_default()
}

fn header(head: &[u8], name: &str) -> Option<String> {
    fields(head).into_iter().find(|(n, _)| n == name).map(|(_, f)| field_value(&f))
}

/// A parameter of a structured header value (`boundary`, `protocol`, …).
fn param(value: &str, name: &str) -> Option<String> {
    for part in value.split(';').skip(1) {
        let Some((k, v)) = part.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// Message headers without the Content-* fields, and the body entity (the
/// Content-* fields with the body).
fn entity_of(raw: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (head, body) = split(raw);
    let mut outer = Vec::new();
    let mut inner = Vec::new();
    for (name, f) in fields(head) {
        if name.starts_with("content-") {
            inner.extend_from_slice(&f);
        } else {
            outer.extend_from_slice(&f);
        }
    }
    if inner.is_empty() {
        inner.extend_from_slice(b"Content-Type: text/plain; charset=us-ascii\r\n");
    }
    inner.extend_from_slice(b"\r\n");
    inner.extend_from_slice(body);
    (outer, inner)
}

/// A message with the part that was signed or encrypted in it. Of the
/// part's headers only those about its content count: a second From or
/// Subject in there mustn't stand beside the message's own.
fn with_part(message: &[u8], part: &[u8]) -> Vec<u8> {
    let (mut out, _) = entity_of(message);
    out.extend_from_slice(&entity_of(part).1);
    out
}

fn wrap64(data: &[u8]) -> String {
    let b = STANDARD.encode(data);
    let mut out = String::with_capacity(b.len() + b.len() / 76 * 2 + 2);
    for chunk in b.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\r\n");
    }
    out
}

/// Sign a message (multipart/signed, detached signature with SHA-256, or
/// SHA-384 for P-384 keys).
pub fn sign_message(raw: &[u8], id: &Identity) -> Result<Vec<u8>> {
    let raw = crate::mime::crlf(raw);
    let (outer, entity) = entity_of(&raw);
    let key = id.key()?;
    let micalg = if key.digest_oid() == oids::SHA384 { "sha-384" } else { "sha-256" };
    let p7 = cms::sign(&entity, &id.cert, &id.chain, &key, now())?;
    let b = format!("sig-{}", uuid::Uuid::new_v4().simple());
    let mut out = outer;
    out.extend_from_slice(
        format!("Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; micalg={micalg}; boundary=\"{b}\"\r\n\r\nThis is a cryptographically signed message in MIME format.\r\n\r\n--{b}\r\n").as_bytes(),
    );
    out.extend_from_slice(&entity);
    out.extend_from_slice(
        format!(
            "\r\n--{b}\r\nContent-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7s\"\r\nContent-Description: S/MIME Cryptographic Signature\r\n\r\n{}\r\n--{b}--\r\n",
            wrap64(&p7)
        )
        .as_bytes(),
    );
    Ok(out)
}

/// Encrypt a message (possibly signed already) for the given certificates.
pub fn encrypt_message(raw: &[u8], recipients: &[Cert]) -> Result<Vec<u8>> {
    let raw = crate::mime::crlf(raw);
    let (outer, entity) = entity_of(&raw);
    let p7 = cms::encrypt(&entity, recipients)?;
    let mut out = outer;
    out.extend_from_slice(
        format!(
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7m\"\r\n\r\n{}",
            wrap64(&p7)
        )
        .as_bytes(),
    );
    Ok(out)
}

/// What the S/MIME layers of a message said.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub encrypted: bool,
    pub signed: bool,
    /// The signature matches (and the signer's certificate was included).
    pub valid: bool,
    pub signer: Option<SignerInfo>,
    /// Why the signature or decryption failed.
    pub problem: Option<String>,
    /// Trusted root certificates are set up, so `trusted` means something.
    pub roots_checked: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignerInfo {
    pub subject: String,
    pub emails: Vec<String>,
    pub issuer: String,
    pub not_before: i64,
    pub not_after: i64,
    pub fingerprint: String,
    pub self_signed: bool,
    /// The certificate was issued by one that came with the message.
    pub issued_by_included: bool,
    /// One of the certificate's addresses is the From address.
    pub matches_from: bool,
    /// The certificate was valid when the message was signed.
    pub valid_then: bool,
    /// The certificate leads to a root certificate the administrator
    /// trusts and isn't revoked.
    pub trusted: bool,
    pub signing_time: Option<i64>,
    /// What the revocation lists say about the trusted path.
    pub revocation: Revocation,
    pub revoked_at: Option<i64>,
}

/// Revocation status of a signer's certificate and its intermediates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Revocation {
    /// Not checked: no trusted path.
    #[default]
    Unchecked,
    /// The certificates name no revocation list.
    NoList,
    /// A list is still being fetched, is out of date or couldn't be read.
    Pending,
    Good,
    Revoked,
}

/// What signatures are checked against.
pub struct Trust<'a> {
    /// Root certificates the administrator trusts.
    pub roots: &'a [Cert],
    /// What the stored revocation list for an address says about a
    /// certificate and its issuer, if there is one.
    pub crl: &'a dyn Fn(&str, &Cert, &Cert) -> Option<crl::Answer>,
    /// The stored OCSP response (DER) for a request address, if there is one.
    pub ocsp: &'a dyn Fn(&str) -> Option<Vec<u8>>,
    pub now: i64,
}

fn no_list(_: &str, _: &Cert, _: &Cert) -> Option<crl::Answer> {
    None
}

fn nothing(_: &str) -> Option<Vec<u8>> {
    None
}

impl<'a> Trust<'a> {
    /// Roots only, without revocation lists or OCSP.
    pub fn roots(roots: &'a [Cert]) -> Self {
        Self { roots, crl: &no_list, ocsp: &nothing, now: now() }
    }
}

/// Addresses whose answer is missing or out of date.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// Revocation lists.
    pub crls: Vec<String>,
    /// OCSP requests (GET addresses) with the certificate's subject.
    pub ocsp: Vec<(String, String)>,
}

/// Check each certificate of a trusted path (see [`cert::chain_path`])
/// against its issuer's revocation list, or, when it names none, with its
/// OCSP responder. Addresses whose answer is missing or out of date go to
/// `wanted`.
pub fn check_revocation(path: &[Cert], trust: &Trust, wanted: &mut Wanted) -> (Revocation, Option<i64>) {
    let mut result = Revocation::NoList;
    for pair in path.windows(2) {
        let (c, issuer) = (&pair[0], &pair[1]);
        let state = if !c.crl_urls.is_empty() {
            match crl_state(c, issuer, trust, &mut wanted.crls) {
                Err(at) => return (Revocation::Revoked, Some(at)),
                Ok(s) => s,
            }
        } else if !c.ocsp_urls.is_empty() {
            match ocsp_state(c, issuer, trust, &mut wanted.ocsp) {
                Err(at) => return (Revocation::Revoked, Some(at)),
                Ok(s) => s,
            }
        } else {
            continue;
        };
        result = match (result, state) {
            (Revocation::Pending, _) | (_, Revocation::Pending) => Revocation::Pending,
            _ => Revocation::Good,
        };
    }
    (result, None)
}

/// Good or pending by the issuer's revocation list; `Err` with the date when
/// the certificate is revoked.
fn crl_state(c: &Cert, issuer: &Cert, trust: &Trust, wanted: &mut Vec<String>) -> Result<Revocation, i64> {
    for url in &c.crl_urls {
        match (trust.crl)(url, c, issuer) {
            Some(crl::Answer::Listed { this_update, next_update, revoked }) if crl::is_current(this_update, next_update, trust.now) => return revoked.map_or(Ok(Revocation::Good), Err),
            Some(crl::Answer::Nothing) => {}
            _ => wanted.push(url.clone()),
        }
    }
    Ok(Revocation::Pending)
}

/// The same by the certificate's OCSP responders.
fn ocsp_state(c: &Cert, issuer: &Cert, trust: &Trust, wanted: &mut Vec<(String, String)>) -> Result<Revocation, i64> {
    let req = ocsp::request(c, issuer);
    for base in &c.ocsp_urls {
        let url = ocsp::request_url(base, &req);
        let Some(data) = (trust.ocsp)(&url) else {
            wanted.push((url, c.subject.clone()));
            continue;
        };
        // An answer the issuer doesn't stand behind decides nothing.
        let Some(a) = ocsp::Response::parse(&data).ok().and_then(|r| r.answer(c, issuer, trust.now)) else { continue };
        if !a.current_at(trust.now) {
            wanted.push((url, c.subject.clone()));
            continue;
        }
        match a.status {
            ocsp::CertStatus::Revoked(at) => return Err(at),
            ocsp::CertStatus::Good => return Ok(Revocation::Good),
            ocsp::CertStatus::Unknown => {}
        }
    }
    Ok(Revocation::Pending)
}

pub struct Unwrapped {
    /// The message with S/MIME layers removed (headers kept).
    pub raw: Vec<u8>,
    pub status: Status,
    /// The sender's certificate, if the signature is valid and theirs.
    pub sender: Option<SenderCert>,
    /// Revocation lists and OCSP answers to fetch (missing or out of date).
    pub wanted: Wanted,
}

/// The certificate a sender signed with.
pub struct SenderCert {
    pub cert: Cert,
    /// The From address, one of those in the certificate.
    pub email: String,
    /// It leads to a certificate the administrator trusts.
    pub trusted: bool,
    pub revoked: bool,
}

/// Remove signing and encryption layers so the message can be shown.
/// `keys` is only used (and only needs to be loaded) for encrypted mail.
pub fn unwrap(raw: &[u8], keys: &dyn Fn() -> Vec<(Cert, PrivateKey)>, trust: &Trust) -> Unwrapped {
    let from = crate::mime::parse_meta(raw).from.map(|p| p.email.to_ascii_lowercase());
    let mut cur = raw.to_vec();
    let mut status = Status { roots_checked: !trust.roots.is_empty(), ..Default::default() };
    let mut sender = None;
    let mut wanted = Wanted::default();
    let mut key_cache: Option<Vec<(Cert, PrivateKey)>> = None;
    for _ in 0..4 {
        let (head, body) = split(&cur);
        let ct = header(head, "content-type").unwrap_or_default();
        let lower = ct.to_ascii_lowercase();
        let step: Result<Option<Vec<u8>>> = if lower.starts_with("multipart/signed") && param(&ct, "protocol").is_some_and(|p| p.to_ascii_lowercase().contains("pkcs7-signature")) {
            (|| {
                let b = param(&ct, "boundary").ok_or_else(|| anyhow!("no boundary"))?;
                let (content, p7) = signed_parts(body, &b)?;
                let v = cms::verify(&p7, Some(content))?;
                record(&mut status, &mut sender, &mut wanted, &v, from.as_deref(), trust);
                Ok(Some(with_part(&cur, content)))
            })()
        } else if lower.starts_with("application/pkcs7-mime") || lower.starts_with("application/x-pkcs7-mime") {
            (|| {
                let cleaned: Vec<u8> = body.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
                let p7 = STANDARD.decode(&cleaned).map_err(|_| anyhow!("bad S/MIME data"))?;
                let inner = match cms::content_type(&p7).as_deref() {
                    Some(oids::SIGNED_DATA) => {
                        let v = cms::verify(&p7, None)?;
                        record(&mut status, &mut sender, &mut wanted, &v, from.as_deref(), trust);
                        v.content
                    }
                    Some(oids::ENVELOPED_DATA | oids::AUTH_ENVELOPED_DATA) => {
                        status.encrypted = true;
                        let k = key_cache.get_or_insert_with(keys);
                        if k.is_empty() {
                            bail!("This message is encrypted. Add your S/MIME certificate in Settings to read it.");
                        }
                        cms::decrypt(&p7, k)?
                    }
                    _ => bail!("unknown S/MIME content"),
                };
                Ok(Some(with_part(&cur, &crate::mime::crlf(&inner))))
            })()
        } else {
            Ok(None)
        };
        match step {
            Ok(Some(next)) => cur = next,
            Ok(None) => break,
            Err(e) => {
                status.problem = Some(e.to_string());
                break;
            }
        }
    }
    wanted.crls.sort();
    wanted.crls.dedup();
    wanted.ocsp.sort();
    wanted.ocsp.dedup();
    Unwrapped { raw: cur, status, sender, wanted }
}

fn record(status: &mut Status, keep: &mut Option<SenderCert>, wanted: &mut Wanted, v: &cms::Verified, from: Option<&str>, trust: &Trust) {
    status.signed = true;
    status.valid = v.valid;
    if v.problem.is_some() {
        status.problem = v.problem.clone();
    }
    if let Some(c) = &v.signer {
        let at = v.signing_time.unwrap_or(trust.now);
        let matches_from = from.is_some_and(|f| c.emails.iter().any(|e| e == f));
        let path = if v.valid { cert::chain_path(c, &v.certs, trust.roots, at) } else { None };
        let (revocation, revoked_at) = match &path {
            Some(p) => check_revocation(p, trust, wanted),
            None => (Revocation::Unchecked, None),
        };
        let revoked = revocation == Revocation::Revoked;
        let trusted = path.is_some() && !revoked;
        status.signer = Some(SignerInfo {
            subject: c.subject.clone(),
            emails: c.emails.clone(),
            issuer: c.issuer.clone(),
            not_before: c.not_before,
            not_after: c.not_after,
            fingerprint: c.fingerprint(),
            self_signed: c.self_issued(),
            issued_by_included: v.certs.iter().any(|i| i.der != c.der && c.signed_by(i)),
            matches_from,
            valid_then: c.valid_at(at),
            trusted,
            signing_time: v.signing_time,
            revocation,
            revoked_at,
        });
        if let Some(from) = from
            && v.valid
            && matches_from
            && key::usable(c)
        {
            *keep = Some(SenderCert { cert: c.clone(), email: from.to_string(), trusted, revoked });
        }
    }
}

/// The longest boundary looked for (RFC 2046 allows 70 characters).
const MAX_BOUNDARY: usize = 200;

/// The signed content (exact bytes) and the decoded signature of a
/// multipart/signed body.
fn signed_parts<'a>(body: &'a [u8], boundary: &str) -> Result<(&'a [u8], Vec<u8>)> {
    if boundary.is_empty() || boundary.len() > MAX_BOUNDARY {
        bail!("malformed signed message");
    }
    let delim = format!("--{boundary}");
    let d = delim.as_bytes();
    // `from` is the start of a line, and only those are looked at.
    let find = |from: usize| -> Option<usize> {
        let mut at = from;
        while at + d.len() <= body.len() {
            if body[at..].starts_with(d) {
                return Some(at);
            }
            at += body[at..].iter().position(|b| *b == b'\n')? + 1;
        }
        None
    };
    let first = find(0).ok_or_else(|| anyhow!("malformed signed message"))?;
    let start = body[first..].iter().position(|b| *b == b'\n').map(|p| first + p + 1).ok_or_else(|| anyhow!("malformed signed message"))?;
    let second = find(start).ok_or_else(|| anyhow!("malformed signed message"))?;
    // The line break before a delimiter belongs to the delimiter.
    let end = if second >= 2 && &body[second - 2..second] == b"\r\n" { second - 2 } else { second - 1 };
    let content = &body[start..end.max(start)];
    let sig_start = body[second..].iter().position(|b| *b == b'\n').map(|p| second + p + 1).ok_or_else(|| anyhow!("malformed signed message"))?;
    let sig_end = find(sig_start).unwrap_or(body.len());
    let part = &body[sig_start..sig_end];
    let (phead, pbody) = split(part);
    let cte = header(phead, "content-transfer-encoding").unwrap_or_default().to_ascii_lowercase();
    let p7 = if cte == "base64" || cte.is_empty() {
        let cleaned: Vec<u8> = pbody.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
        STANDARD.decode(&cleaned).map_err(|_| anyhow!("bad signature data"))?
    } else {
        pbody.to_vec()
    };
    Ok((content, p7))
}

/// Whether a message has an S/MIME layer on top.
pub fn is_smime(raw: &[u8]) -> bool {
    let (head, _) = split(raw);
    let ct = header(head, "content-type").unwrap_or_default().to_ascii_lowercase();
    ct.starts_with("application/pkcs7-mime") || ct.starts_with("application/x-pkcs7-mime") || (ct.starts_with("multipart/signed") && ct.contains("pkcs7-signature"))
}

/// Whether a message is S/MIME encrypted. The type also stands for signed,
/// compressed and certificate-only messages, which anyone can read.
pub fn is_encrypted(raw: &[u8]) -> bool {
    let (head, _) = split(raw);
    let ct = header(head, "content-type").unwrap_or_default().to_ascii_lowercase();
    let mut fields = ct.split(';').map(str::trim);
    if !matches!(fields.next(), Some("application/pkcs7-mime" | "application/x-pkcs7-mime")) {
        return false;
    }
    let kind = fields.find_map(|f| f.split_once('=').filter(|(name, _)| name.trim_end() == "smime-type"));
    kind.is_none_or(|(_, v)| v.trim().trim_matches('"').ends_with("enveloped-data"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Identity {
        Identity { cert: Cert::parse(&testdata::cert_der()).unwrap(), chain: vec![], key_der: testdata::key_der() }
    }

    fn keys() -> Vec<(Cert, PrivateKey)> {
        vec![(Cert::parse(&testdata::cert_der()).unwrap(), PrivateKey::from_der(&testdata::key_der()).unwrap())]
    }

    const MSG: &[u8] = b"From: Niklas <niklas@example.com>\r\nTo: anna@example.com\r\nSubject: Hallo\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\nGr\xc3\xbc\xc3\x9fe\r\n";

    #[test]
    fn signs_and_reads_back() {
        let signed = sign_message(MSG, &me()).unwrap();
        let text = String::from_utf8_lossy(&signed);
        assert!(text.contains("Subject: Hallo\r\n") && text.contains("multipart/signed"));
        let u = unwrap(&signed, &Vec::new, &Trust::roots(&[]));
        assert!(u.status.signed && u.status.valid && !u.status.encrypted, "{:?}", u.status.problem);
        assert!(u.status.signer.as_ref().unwrap().matches_from);
        assert!(u.sender.is_some());
        assert_eq!(crate::mime::bodies(&u.raw).0.unwrap().trim(), "Grüße");
        // Tampering is noticed.
        let forged = text.replace("Gr\u{fc}\u{df}e", "Hallo").into_bytes();
        let f = unwrap(&forged, &Vec::new, &Trust::roots(&[]));
        assert!(f.status.signed && !f.status.valid && f.sender.is_none());
    }

    #[test]
    fn signs_encrypts_and_reads_back() {
        let anna = Cert::parse(&testdata::cert2_der()).unwrap();
        let signed = sign_message(MSG, &me()).unwrap();
        let enc = encrypt_message(&signed, &[me().cert, anna]).unwrap();
        assert!(is_encrypted(&enc));
        assert!(!enc.windows(4).any(|w| w == "Grü".as_bytes()), "content must not show");
        let u = unwrap(&enc, &keys, &Trust::roots(&[]));
        assert!(u.status.encrypted && u.status.signed && u.status.valid, "{:?}", u.status.problem);
        assert_eq!(crate::mime::parse_meta(&u.raw).subject, "Hallo");
        let none = unwrap(&enc, &Vec::new, &Trust::roots(&[]));
        assert!(none.status.encrypted && none.status.problem.unwrap().contains("Settings"));
    }

    #[test]
    fn reads_openssl_messages() {
        let crlf = |s: &str| s.replace('\n', "\r\n").into_bytes();
        let s = unwrap(&crlf(testdata::SIGNED), &Vec::new, &Trust::roots(&[]));
        assert!(s.status.signed && s.status.valid, "{:?}", s.status.problem);
        assert!(crate::mime::bodies(&s.raw).0.unwrap().contains("geheim"));
        let o = unwrap(&crlf(testdata::OPAQUE), &Vec::new, &Trust::roots(&[]));
        assert!(o.status.signed && o.status.valid, "{:?}", o.status.problem);
        assert!(crate::mime::bodies(&o.raw).0.unwrap().contains("geheim"));
        for m in [testdata::ENC_AES, testdata::ENC_3DES, testdata::ENC_GCM, testdata::ENC_GCM128] {
            let e = unwrap(&crlf(m), &keys, &Trust::roots(&[]));
            assert!(e.status.encrypted && e.status.problem.is_none(), "{:?}", e.status.problem);
            assert!(crate::mime::bodies(&e.raw).0.unwrap().contains("geheim"));
        }
    }

    #[test]
    fn signatures_are_trusted_through_a_chain() {
        let crlf = |s: &str| s.replace('\n', "\r\n").into_bytes();
        let root = Cert::parse(&testdata::root_der()).unwrap();
        let inter = Cert::parse(&testdata::intermediate_der()).unwrap();
        assert_eq!((root.ca, inter.ca), (Some(true), Some(true)));
        // Without trusted roots nothing is trusted, but the signature is fine.
        let u = unwrap(&crlf(testdata::CHAIN_SIGNED), &Vec::new, &Trust::roots(&[]));
        assert!(u.status.valid && !u.status.roots_checked && !u.status.signer.as_ref().unwrap().trusted);
        // The root makes it trusted, via the intermediate that came along.
        let u = unwrap(&crlf(testdata::CHAIN_SIGNED), &Vec::new, &Trust::roots(std::slice::from_ref(&root)));
        assert!(u.status.roots_checked && u.status.signer.as_ref().unwrap().trusted, "{:?}", u.status);
        // Trusting only the intermediate works as well; another root doesn't.
        assert!(unwrap(&crlf(testdata::CHAIN_SIGNED), &Vec::new, &Trust::roots(std::slice::from_ref(&inter))).status.signer.unwrap().trusted);
        let other = Cert::parse(&testdata::cert_der()).unwrap();
        assert!(!unwrap(&crlf(testdata::CHAIN_SIGNED), &Vec::new, &Trust::roots(std::slice::from_ref(&other))).status.signer.unwrap().trusted);
        // A certificate not meant for e-mail is never trusted.
        let w = unwrap(&crlf(testdata::WRONG_EKU_SIGNED), &Vec::new, &Trust::roots(std::slice::from_ref(&root)));
        assert!(w.status.valid && !w.status.signer.unwrap().trusted);
        // A self-signed certificate is trusted when it is pinned itself.
        let s = unwrap(&crlf(testdata::SIGNED), &Vec::new, &Trust::roots(std::slice::from_ref(&other)));
        assert!(s.status.signer.unwrap().trusted);
    }

    #[test]
    fn an_ordinary_certificate_vouches_for_nobody() {
        // The holder of a certificate from a trusted CA issues one in
        // somebody else's name and sends it all along.
        let root = testdata::draft("Root", "Root").ca(None).sign();
        let eve = testdata::draft("Eve", "Root").mail(&["eve@example.com"]).sign();
        let chef = testdata::draft("Chef", "Eve").mail(&["chef@example.com"]).sign();
        let id = Identity { cert: chef, chain: vec![eve, root.clone()], key_der: testdata::key_der() };
        let signed = sign_message(b"From: Chef <chef@example.com>\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nHallo\r\n", &id).unwrap();
        let u = unwrap(&signed, &Vec::new, &Trust::roots(std::slice::from_ref(&root)));
        assert!(u.status.valid && !u.status.signer.unwrap().trusted);
        assert!(!u.sender.unwrap().trusted);
    }

    #[test]
    fn headers_of_the_signed_part_do_not_count() {
        let key = PrivateKey::from_der(&testdata::key_der()).unwrap();
        let read = |part: &str| {
            let p7 = cms::sign(part.as_bytes(), &me().cert, &[], &key, now()).unwrap();
            let raw = format!(
                "From: niklas@example.com\r\nSubject: Test\r\nContent-Type: multipart/signed; x; protocol=\"application/pkcs7-signature\"; boundary=b\r\n\r\n--b\r\n{part}\r\n--b\r\nContent-Type: application/pkcs7-signature\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--b--\r\n",
                wrap64(&p7)
            );
            let u = unwrap(raw.as_bytes(), &Vec::new, &Trust::roots(&[]));
            assert!(u.status.valid, "{:?}", u.status.problem);
            String::from_utf8(u.raw).unwrap()
        };
        const OUTER: &str = "From: niklas@example.com\r\nSubject: Test\r\n";
        assert_eq!(read("From: chef@example.com\r\nSubject: anders\r\nContent-Type: text/plain\r\n\r\nHallo\r\n"), format!("{OUTER}Content-Type: text/plain\r\n\r\nHallo\r\n"));
        // A line that would continue the last header, and no headers at all.
        assert_eq!(read(" und mehr\r\nContent-Type: text/html\r\n\r\nHallo\r\n"), format!("{OUTER}Content-Type: text/html\r\n\r\nHallo\r\n"));
        assert_eq!(read("\r\nHallo\r\n\r\nWelt\r\n"), format!("{OUTER}Content-Type: text/plain; charset=us-ascii\r\n\r\nHallo\r\n\r\nWelt\r\n"));
    }

    #[test]
    fn huge_structures_do_not_hold_up() {
        let from = std::time::Instant::now();
        // A boundary of dashes in a body of dashes.
        let body = format!("{}\r\n", "-".repeat(1000)).repeat(2000);
        let raw = format!("Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"{}\"\r\n\r\n{body}", "-".repeat(500_000));
        assert!(unwrap(raw.as_bytes(), &Vec::new, &Trust::roots(&[])).status.problem.is_some());
        // Millions of empty elements, plain and inside each other.
        for unit in [&[5u8, 0][..], &[0x30, 0], &[0x30, 0x80]] {
            assert!(asn1::parse(&asn1::tlv(asn1::SEQUENCE, &unit.repeat(5_000_000))).is_err());
        }
        // Long content in pieces is fine, and a long revocation list.
        let pieces = asn1::tlv(0x24, &asn1::octets(&[7u8; 1000]).repeat(20_000));
        assert_eq!(asn1::parse(&pieces).unwrap().bytes().len(), 20_000_000);
        let list = testdata::crl("Anna", 1000..501_000, &[]);
        assert_eq!(crl::Crl::parse(&list).unwrap().entries, 500_000);
        assert!(from.elapsed() < std::time::Duration::from_secs(20), "{:?}", from.elapsed());
    }

    #[test]
    fn certificates_of_others_are_learned_with_care() {
        let (s, u) = crate::store::test_store();
        let certs = ["Anna", "Eve", "Anna CA"].map(|cn| (cn, testdata::draft(cn, "Eve").mail(&["anna@example.net", "chef@example.net"]).sign()));
        let made = |cn: &str, trusted: bool| {
            let cert = certs.iter().find(|(n, _)| *n == cn).unwrap().1.clone();
            SenderCert { cert, email: "anna@example.net".into(), trusted, revoked: false }
        };
        let known = |email: &str| s.smime_recipient_cert(u.id, email).unwrap().map(|c| c.subject);
        // Made by anyone: it stands for the sender alone, and a later one
        // doesn't take its place.
        s.remember_smime_cert(u.id, &made("Anna", false)).unwrap();
        s.remember_smime_cert(u.id, &made("Eve", false)).unwrap();
        s.remember_smime_cert(u.id, &made("Eve", false)).unwrap();
        assert_eq!((known("anna@example.net").as_deref(), known("chef@example.net")), (Some("Anna"), None));
        // Taken out in the settings, the next one counts.
        s.forget_smime_cert(u.id, "anna@example.net", &made("Anna", false).cert.fingerprint()).unwrap();
        assert_eq!(known("anna@example.net").as_deref(), Some("Eve"));
        // One from a trusted issuer goes first, for all its addresses, and
        // stays trusted when it is seen without its issuers.
        s.remember_smime_cert(u.id, &made("Anna CA", true)).unwrap();
        s.remember_smime_cert(u.id, &made("Eve", false)).unwrap();
        s.remember_smime_cert(u.id, &made("Anna CA", false)).unwrap();
        assert_eq!((known("anna@example.net").as_deref(), known("chef@example.net").as_deref()), (Some("Anna CA"), Some("Anna CA")));
        // Without the administrator's certificate it is one like the others.
        s.add_smime_roots(&testdata::root_der()).unwrap();
        s.delete_smime_root(s.smime_roots().unwrap()[0].0.id).unwrap();
        assert_eq!(known("anna@example.net").as_deref(), Some("Eve"));
    }

    #[test]
    fn revocation_lists_are_stored() {
        let (s, _) = crate::store::test_store();
        let url = "http://crl.example.com/int.crl".to_string();
        assert_eq!(s.smime_crl(&url), None);
        s.want_smime_crls(std::slice::from_ref(&url)).unwrap();
        let t = now();
        assert_eq!(s.smime_crls_due(t).unwrap(), vec![url.clone()]);
        // A failed fetch waits 15 minutes and keeps nothing.
        s.smime_crl_failed(&url, "connect timeout").unwrap();
        assert!(s.smime_crls_due(t).unwrap().is_empty());
        assert_eq!(s.smime_crls_due(t + CRL_RETRY + 1).unwrap(), vec![url.clone()]);
        assert_eq!(s.smime_crl(&url), None);
        let der = testdata::crl_revoked();
        let list = crl::Crl::parse(&der).unwrap();
        s.save_smime_crl(&url, &der, &list).unwrap();
        assert_eq!(s.smime_crl(&url), Some(der));
        let info = &s.smime_crl_list().unwrap()[0];
        assert_eq!((info.issuer.as_str(), info.entries, info.error.as_str()), ("Ondura Test Mail CA (Ondura Test)", Some(2), ""));
        // Due again after a day, or when the list runs out.
        assert!(s.smime_crls_due(t + CRL_RETRY + 1).unwrap().is_empty());
        assert_eq!(s.smime_crls_due(t + CRL_MAX_AGE + 60).unwrap().len(), 1);
        // Lists nobody needs any more go away.
        assert!(s.smime_crls_due(t + CRL_UNUSED + 1).unwrap().is_empty());
        assert!(s.smime_crl_list().unwrap().is_empty());
    }

    #[test]
    fn a_list_is_read_once_for_a_certificate() {
        let (s, _) = crate::store::test_store();
        let url = "http://crl.example.com/anna.crl";
        let (issuer, c) = (testdata::draft("Aussteller", "Aussteller").ca(None).sign(), testdata::draft("Anna", "Aussteller").sign());
        assert_eq!(s.smime_crl_says(url, &c, &issuer), None);
        s.want_smime_crls(&[url.to_string()]).unwrap();
        assert_eq!(s.smime_crl_says(url, &c, &issuer), None);
        let revoked = || match s.smime_crl_says(url, &c, &issuer) {
            Some(crl::Answer::Listed { revoked, .. }) => Some(revoked.is_some()),
            _ => None,
        };
        let save = |serials| {
            let der = testdata::crl("Aussteller", serials, &[]);
            s.save_smime_crl(url, &der, &crl::Crl::parse(&der).unwrap()).unwrap();
        };
        save(8..20);
        assert_eq!(revoked(), Some(false));
        // Not from the database again, until the next list is there.
        s.db().execute("UPDATE smime_crls SET data = ''", params![]).unwrap();
        assert_eq!(revoked(), Some(false));
        save(5..20);
        assert_eq!(revoked(), Some(true));
        // A list that is gone says nothing any more.
        s.db().execute("DELETE FROM smime_crls", params![]).unwrap();
        assert_eq!(revoked(), None);
    }

    #[test]
    fn revocation_lists_are_checked() {
        let crlf = |s: &str| s.replace('\n', "\r\n").into_bytes();
        let msg = crlf(testdata::REVOKABLE_SIGNED);
        let roots = [Cert::parse(&testdata::root_der()).unwrap()];
        const URL: &str = "http://crl.example.com/int.crl";
        let run = |list: Option<Vec<u8>>, now: i64| {
            let lookup = move |u: &str, c: &Cert, issuer: &Cert| list.as_ref().filter(|_| u == URL).map(|d| crl::Crl::parse(d).unwrap().answer(c, issuer));
            let u = unwrap(&msg, &Vec::new, &Trust { roots: &roots, crl: &lookup, ocsp: &nothing, now });
            let s = u.status.signer.unwrap();
            (s.trusted, s.revocation, s.revoked_at, u.wanted.crls)
        };
        let now = now();
        // No list yet: still trusted, the list is asked for.
        assert_eq!(run(None, now), (true, Revocation::Pending, None, vec![URL.to_string()]));
        assert_eq!(run(Some(testdata::crl_good()), now), (true, Revocation::Good, None, vec![]));
        assert_eq!(run(Some(testdata::crl_revoked()), now), (false, Revocation::Revoked, Some(1_773_576_000), vec![]));
        // An out-of-date list is fetched again and decides nothing.
        let stale = crl::Crl::parse(&testdata::crl_good()).unwrap().next_update.unwrap() + 86_400;
        assert_eq!(run(Some(testdata::crl_revoked()), stale).1, Revocation::Pending);
        // A list the issuer didn't sign is ignored.
        let mut forged = testdata::crl_revoked();
        let n = forged.len() - 3;
        forged[n] ^= 1;
        let r = run(Some(forged), now);
        assert_eq!((r.0, r.1), (true, Revocation::Pending));
        // Without trusted roots there is nothing to check.
        let u = unwrap(&msg, &Vec::new, &Trust::roots(&[]));
        assert_eq!(u.status.signer.unwrap().revocation, Revocation::Unchecked);
        assert_eq!(u.wanted, Wanted::default());
        // Certificates without a list address.
        let u = unwrap(&crlf(testdata::CHAIN_SIGNED), &Vec::new, &Trust::roots(&roots));
        assert_eq!(u.status.signer.unwrap().revocation, Revocation::NoList);
    }

    #[test]
    fn ocsp_answers_are_checked() {
        let msg = testdata::OCSP_SIGNED.replace('\n', "\r\n").into_bytes();
        let roots = [Cert::parse(&testdata::root_der()).unwrap()];
        let url = ocsp::request_url("http://ocsp.example.com/", &testdata::ocsp_request());
        let run = |answer: Option<Vec<u8>>, now: i64| {
            let u0 = url.clone();
            let lookup = move |u: &str| if u == u0 { answer.clone() } else { None };
            let u = unwrap(&msg, &Vec::new, &Trust { roots: &roots, crl: &no_list, ocsp: &lookup, now });
            let s = u.status.signer.unwrap();
            (s.trusted, s.revocation, s.revoked_at, u.wanted)
        };
        let now = now();
        let asked = Wanted { crls: vec![], ocsp: vec![(url.clone(), "Ocsp Tester".into())] };
        // No answer yet: still trusted, the answer is asked for.
        assert_eq!(run(None, now), (true, Revocation::Pending, None, asked.clone()));
        assert_eq!(run(Some(testdata::ocsp_good()), now), (true, Revocation::Good, None, Wanted::default()));
        assert_eq!(run(Some(testdata::ocsp_revoked()), now), (false, Revocation::Revoked, Some(1_773_993_600), Wanted::default()));
        // Out of date: asked for again, decides nothing.
        let later = now + 11 * 365 * 86_400;
        let r = run(Some(testdata::ocsp_revoked()), later);
        assert_eq!((r.1, r.3), (Revocation::Pending, asked));
        // An answer the issuer doesn't stand behind is ignored.
        let r = run(Some(testdata::ocsp_wrong_signer()), now);
        assert_eq!((r.0, r.1), (true, Revocation::Pending));
    }

    #[test]
    fn ocsp_answers_are_stored() {
        let (s, _) = crate::store::test_store();
        let url = "http://ocsp.example.com/MEMw".to_string();
        assert_eq!(s.smime_ocsp(&url), None);
        s.want_smime_ocsp(&[(url.clone(), "Ocsp Tester".into())]).unwrap();
        let t = now();
        assert_eq!(s.smime_ocsp_due(t).unwrap(), vec![url.clone()]);
        s.smime_ocsp_failed(&url, "connect timeout").unwrap();
        assert!(s.smime_ocsp_due(t).unwrap().is_empty());
        let der = testdata::ocsp_revoked();
        let (status, this, next) = ocsp::Response::parse(&der).unwrap().summary();
        s.save_smime_ocsp(&url, &der, status, this, next).unwrap();
        assert_eq!(s.smime_ocsp(&url), Some(der));
        let info = &s.smime_ocsp_list().unwrap()[0];
        assert_eq!((info.responder.as_str(), info.subject.as_str(), info.status.as_str(), info.error.as_str()), ("http://ocsp.example.com/", "Ocsp Tester", "revoked", ""));
        // A minute of slack: the answer is stored with the clock read again, which may have moved on.
        assert_eq!(s.smime_ocsp_due(t + CRL_MAX_AGE + 60).unwrap().len(), 1);
        assert!(s.smime_ocsp_due(t + CRL_UNUSED + 1).unwrap().is_empty());
        assert!(s.smime_ocsp_list().unwrap().is_empty());
    }

    #[test]
    fn imports_pkcs12_and_pem() {
        let id = import(&testdata::p12_aes(), "geheim").unwrap();
        assert_eq!(id.cert.emails, vec!["niklas@example.com".to_string()]);
        let pem = format!(
            "{}-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            cert::to_pem(&testdata::cert_der()),
            STANDARD.encode(testdata::key_der())
        );
        assert!(import(pem.as_bytes(), "").is_ok());
        let wrong = format!("{}-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", cert::to_pem(&testdata::cert2_der()), STANDARD.encode(testdata::key_der()));
        assert!(import(wrong.as_bytes(), "").is_err());
    }
}


#[cfg(test)]
mod ec_tests {
    use super::*;

    fn ec_identity() -> Identity {
        import(&testdata::ec_p12(), "demo123").unwrap()
    }

    #[test]
    fn ec_keys_read_openssl_mail() {
        let id = ec_identity();
        assert!(matches!(id.cert.key, cert::Key::Ec(ref c, _) if c == oids::P256));
        let keys = || vec![(id.cert.clone(), id.key().unwrap())];
        let crlf = |s: &str| s.replace('\n', "\r\n").into_bytes();
        for m in [testdata::EC_ENC_SHA1, testdata::EC_ENC_SHA256] {
            let u = unwrap(&crlf(m), &keys, &Trust::roots(&[]));
            assert!(u.status.encrypted && u.status.problem.is_none(), "{:?}", u.status.problem);
            assert!(crate::mime::bodies(&u.raw).0.unwrap().contains("Geheim per EC"));
        }
        // An RSA key doesn't open it.
        let rsa = || vec![(Cert::parse(&testdata::cert_der()).unwrap(), PrivateKey::from_der(&testdata::key_der()).unwrap())];
        assert!(unwrap(&crlf(testdata::EC_ENC_SHA256), &rsa, &Trust::roots(&[])).status.problem.is_some());
    }

    #[test]
    fn ec_keys_encrypt_and_sign() {
        let id = ec_identity();
        let rsa_cert = Cert::parse(&testdata::cert_der()).unwrap();
        // Encrypted for an EC and an RSA recipient: both can read it.
        let p7 = cms::encrypt(b"Content-Type: text/plain\r\n\r\nHallo\r\n", &[id.cert.clone(), rsa_cert.clone()]).unwrap();
        assert!(cms::decrypt(&p7, &[(id.cert.clone(), id.key().unwrap())]).unwrap().ends_with(b"Hallo\r\n"));
        assert!(cms::decrypt(&p7, &[(rsa_cert, PrivateKey::from_der(&testdata::key_der()).unwrap())]).unwrap().ends_with(b"Hallo\r\n"));
        // Signed with ECDSA, verified like any other signature.
        let signed = sign_message(b"From: ec@example.com\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nGruss\r\n", &id).unwrap();
        let u = unwrap(&signed, &Vec::new, &Trust::roots(&[]));
        assert!(u.status.signed && u.status.valid, "{:?}", u.status.problem);
        assert!(u.sender.is_some());
    }
}

