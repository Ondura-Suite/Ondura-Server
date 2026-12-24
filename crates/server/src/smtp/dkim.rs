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

/// What the private key of a domain is sealed as (see [`crate::secrets`]).
pub(crate) fn about(domain: &str) -> String {
    format!("dkim/{domain}")
}

/// Create (or replace) the DKIM key of a domain.
pub fn generate(store: &Store, domain: &str) -> Result<DkimKey> {
    let failed = |_| anyhow!("DKIM key generation failed");
    let pair = KeyPair::generate(KeySize::Rsa2048).map_err(failed)?;
    let private: Pkcs8V1Der = pair.as_der().map_err(failed)?;
    let public: PublicKeyX509Der = pair.public_key().as_der().map_err(failed)?;
    // Without its PKCS#8 wrapping, which is how `sign` reads it.
    let private = B64.encode(asn1::parse(private.as_ref())?.child(2)?.expect(asn1::OCTET_STRING)?.bytes());
    let domain = domain.to_ascii_lowercase();
    let key = DkimKey {
        selector: format!("ondura{}", chrono::Utc::now().format("%Y%m")),
        private_key: store.seal(&about(&domain), &private)?,
        public_key: B64.encode(public.as_ref()),
        domain,
    };
    store.set_dkim(&key)?;
    Ok(key)
}

/// Value of the TXT record `<selector>._domainkey.<domain>`.
pub fn dns_record(key: &DkimKey) -> String {
    format!("v=DKIM1; k=rsa; p={}", subject_public_key_info(&key.public_key).unwrap_or_else(|| key.public_key.clone()))
}

/// The whole record, as a line for the DNS.
pub fn dns_line(key: &DkimKey) -> String {
    format!("{}._domainkey.{}. TXT \"{}\"", key.selector, key.domain, dns_record(key))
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
    // Each name once more than the message has it. A second `Subject`, `From`
    // or `Content-Type` put in front of it later would otherwise leave the
    // signature valid, and many programs show the first one.
    let twice: Vec<&str> = SIGNED_HEADERS.iter().flat_map(|name| [*name, *name]).collect();
    sign_fields(store, domain, &twice, raw)
}

pub(super) fn sign_fields(store: &Store, domain: &str, fields: &[&str], raw: &[u8]) -> Result<Option<String>> {
    let Some(key) = store.dkim(domain)? else { return Ok(None) };
    let der = B64.decode(store.unseal(&about(&key.domain), &key.private_key)?)?;
    let rsa = RsaKey::<Sha256>::from_key_der(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der))).map_err(|e| anyhow!("DKIM key: {e}"))?;
    let signature = DkimSigner::from_key(rsa)
        .domain(key.domain.clone())
        .selector(key.selector.clone())
        .headers(fields.iter().copied())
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

    /// Answers every question with the same record.
    struct Known<T>(Option<T>);

    impl<K, T: Clone> mail_auth::ResolverCache<K, T> for Known<T> {
        fn get<Q: std::hash::Hash + Eq + ?Sized>(&self, _: &Q) -> Option<T>
        where
            K: std::borrow::Borrow<Q>,
        {
            self.0.clone()
        }
        fn remove<Q: std::hash::Hash + Eq + ?Sized>(&self, _: &Q) -> Option<T>
        where
            K: std::borrow::Borrow<Q>,
        {
            None
        }
        fn insert(&self, _: K, _: T, _: std::time::Instant) {}
    }

    async fn passes(key: &DkimKey, raw: &[u8]) -> bool {
        use mail_auth::common::{parse::TxtRecordParser, verify::DomainKey};
        use mail_auth::{AuthenticatedMessage, DkimResult, MessageAuthenticator, Parameters, Txt};
        let record = Known(Some(Txt::DomainKey(std::sync::Arc::new(DomainKey::parse(dns_record(key).as_bytes()).unwrap()))));
        let message = AuthenticatedMessage::parse(raw).unwrap();
        let params = Parameters { params: &message, cache_txt: Some(&record), cache_mx: Some(&Known(None)), cache_ptr: Some(&Known(None)), cache_ipv4: Some(&Known(None)), cache_ipv6: Some(&Known(None)) };
        let found = MessageAuthenticator::new_cloudflare().unwrap().verify_dkim(params).await;
        found.len() == 1 && *found[0].result() == DkimResult::Pass
    }

    #[tokio::test]
    async fn headers_added_later_break_the_signature() {
        let (s, _) = crate::store::test_store();
        let key = generate(&s, "example.com").unwrap();
        let mail = b"From: a@example.com\r\nTo: b@other.org\r\nSubject: Test\r\nDate: Wed, 23 Dec 2026 07:00:00 +0100\r\nContent-Type: text/plain\r\n\r\nHallo\r\n";
        let signed = [sign(&s, "example.com", mail).unwrap().unwrap().as_bytes(), mail].concat();
        assert!(passes(&key, &signed).await);
        // On the way, a list or a virus scanner may add its own.
        assert!(passes(&key, &[b"List-Id: <list.other.org>\r\n", &signed[..]].concat()).await);
        for added in ["From: boss@example.com", "To: everybody@other.org", "Cc: c@other.org", "Subject: Something else", "Date: Thu, 24 Dec 2026 07:00:00 +0100", "Reply-To: x@evil.example", "Content-Type: text/html", "MIME-Version: 1.0"] {
            assert!(!passes(&key, &[added.as_bytes(), b"\r\n", &signed[..]].concat()).await, "{added}");
        }
    }
}
