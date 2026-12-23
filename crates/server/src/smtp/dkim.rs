//! DKIM keys per domain and signing of outgoing mail.

use anyhow::{Result, anyhow};
use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::KeyPair as _;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use mail_auth::common::crypto::{RsaKey, Sha256};
use mail_auth::common::headers::HeaderWriter;
use mail_auth::dkim::DkimSigner;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs1KeyDer};

use crate::smime::{asn1, oids};
use crate::store::{DkimKey, Store};

/// Create (or replace) the DKIM key of a domain.
pub fn generate(store: &Store, domain: &str) -> Result<DkimKey> {
    let failed = |_| anyhow!("DKIM key generation failed");
    let pair = KeyPair::generate(KeySize::Rsa2048).map_err(failed)?;
    let private: Pkcs8V1Der = pair.as_der().map_err(failed)?;
    let public: PublicKeyX509Der = pair.public_key().as_der().map_err(failed)?;
    let key = DkimKey {
        domain: domain.to_ascii_lowercase(),
        selector: format!("ondura{}", chrono::Utc::now().format("%Y%m")),
        // Without its PKCS#8 wrapping, which is how `sign` reads it.
        private_key: B64.encode(asn1::parse(private.as_ref())?.child(2)?.expect(asn1::OCTET_STRING)?.bytes()),
        public_key: B64.encode(public.as_ref()),
    };
    store.set_dkim(&key)?;
    Ok(key)
}

/// Value of the TXT record `<selector>._domainkey.<domain>`.
pub fn dns_record(key: &DkimKey) -> String {
    format!("v=DKIM1; k=rsa; p={}", subject_public_key_info(&key.public_key).unwrap_or_else(|| key.public_key.clone()))
}

/// Up to 1.1.100 the public key was kept, and shown for the DNS, as a bare
/// RSAPublicKey. That is what the text of RFC 6376 asks for, but its example
/// and everybody else have a SubjectPublicKeyInfo (`openssl rsa -pubout`), and
/// OpenDKIM and SpamAssassin read nothing else: to them every signature was
/// broken. Such a key gets the wrapping here; it is still the same key.
fn subject_public_key_info(public_key: &str) -> Option<String> {
    let der = B64.decode(public_key).ok()?;
    if asn1::parse(&der).ok()?.child(0).ok()?.tag != asn1::INTEGER {
        return None;
    }
    let info = asn1::seq(&[asn1::alg(oids::RSA, Some(asn1::null())), asn1::tlv(asn1::BIT_STRING, &[&[0], der.as_slice()].concat())]);
    Some(B64.encode(info))
}

const SIGNED_HEADERS: &[&str] = &["From", "To", "Cc", "Subject", "Date", "Message-ID", "Reply-To", "In-Reply-To", "References", "MIME-Version", "Content-Type"];

/// DKIM-Signature header line (with CRLF) for a message, if the domain has a key.
pub fn sign(store: &Store, domain: &str, raw: &[u8]) -> Result<Option<String>> {
    let Some(key) = store.dkim(domain)? else { return Ok(None) };
    let der = B64.decode(&key.private_key)?;
    let rsa = RsaKey::<Sha256>::from_key_der(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der))).map_err(|e| anyhow!("DKIM key: {e}"))?;
    let signature = DkimSigner::from_key(rsa)
        .domain(key.domain.clone())
        .selector(key.selector.clone())
        .headers(SIGNED_HEADERS.iter().copied())
        .sign(raw)
        .map_err(|e| anyhow!("DKIM signing failed: {e}"))?;
    Ok(Some(signature.to_header()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_messages() {
        let (s, _) = crate::store::test_store();
        assert!(sign(&s, "example.com", b"From: a@example.com\r\n\r\nx").unwrap().is_none());
        let key = generate(&s, "example.com").unwrap();
        // SubjectPublicKeyInfo with rsaEncryption, 2048 bits.
        assert!(dns_record(&key).starts_with("v=DKIM1; k=rsa; p=MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA"));
        // A key from before that was kept without the wrapping.
        let info = B64.decode(&key.public_key).unwrap();
        let bare = asn1::parse(&info).unwrap().child(1).unwrap().bit_string().unwrap();
        let old = DkimKey { public_key: B64.encode(bare), ..key.clone() };
        assert!(old.public_key.starts_with("MIIBCgKCAQEA"));
        assert_eq!(dns_record(&old), dns_record(&key));
        let h = sign(&s, "example.com", b"From: a@example.com\r\nSubject: Test\r\n\r\nHallo\r\n").unwrap().unwrap();
        assert!(h.starts_with("DKIM-Signature: v=1; a=rsa-sha256;"));
        assert!(h.contains("d=example.com"));
    }
}
