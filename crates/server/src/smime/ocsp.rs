//! The Online Certificate Status Protocol (RFC 6960): requests for one
//! certificate and the basic responses to them.
//!
//! Requests go out as HTTP GET (appendix A.1) so responders and caches can
//! serve them like any other address. A response counts when it is signed by
//! the certificate's issuer, or by a responder certificate the issuer gave
//! the OCSPSigning purpose.

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::asn1::{self, Node};
use super::cert::{self, Cert};
use super::oids;

const BASIC_RESPONSE: &str = "1.3.6.1.5.5.7.48.1.1";
pub const EKU_OCSP_SIGNING: &str = "1.3.6.1.5.5.7.3.9";

/// The certificate's status as a response tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertStatus {
    Good,
    Revoked(i64),
    Unknown,
}

/// Only to name an issuer, never to prove anything.
fn sha1(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data).as_ref().to_vec()
}

/// The CertID of RFC 6960 with SHA-1 (what responders expect).
fn cert_id(c: &Cert, issuer: &Cert) -> Vec<u8> {
    let (name, key) = (sha1(&c.issuer_raw), sha1(&issuer.key_bits));
    asn1::seq(&[asn1::alg(oids::SHA1, Some(asn1::null())), asn1::octets(&name), asn1::octets(&key), asn1::tlv(asn1::INTEGER, &c.serial)])
}

/// A short key naming the certificate: issuer key hash and serial number.
pub fn cert_key(c: &Cert, issuer: &Cert) -> String {
    format!("{}:{}", hex(&sha1(&issuer.key_bits)), hex(&c.serial))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The DER request asking about `c` (no nonce, so answers can be cached).
pub fn request(c: &Cert, issuer: &Cert) -> Vec<u8> {
    let one = asn1::seq(&[cert_id(c, issuer)]);
    asn1::seq(&[asn1::seq(&[asn1::seq(&[one])])])
}

/// The GET address for a request: the responder's address, a slash and the
/// URL-encoded base64 of the request.
pub fn request_url(responder: &str, req: &[u8]) -> String {
    let b64 = STANDARD.encode(req);
    let enc: String = b64
        .chars()
        .map(|ch| match ch {
            '+' => "%2B".to_string(),
            '/' => "%2F".to_string(),
            '=' => "%3D".to_string(),
            c => c.to_string(),
        })
        .collect();
    format!("{}/{enc}", responder.trim_end_matches('/'))
}

#[derive(Debug)]
pub struct Response {
    tbs_raw: Vec<u8>,
    sig_alg: String,
    signature: Vec<u8>,
    /// Certificates that came with the response.
    pub certs: Vec<Cert>,
    /// (CertID as encoded, status, thisUpdate, nextUpdate)
    singles: Vec<(Vec<u8>, CertStatus, i64, Option<i64>)>,
}

/// What a response says about one certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    pub status: CertStatus,
    pub this_update: i64,
    pub next_update: Option<i64>,
}

impl Answer {
    /// Whether the answer is current at `at` (five minutes of slack for
    /// clocks). Answers without a next update count for a day.
    pub fn current_at(&self, at: i64) -> bool {
        self.this_update - 300 <= at && at <= self.next_update.unwrap_or(self.this_update + 86_400) + 300
    }
}

impl Response {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let r = asn1::parse(data)?;
        r.expect(asn1::SEQUENCE)?;
        let status = r.child(0)?;
        if status.tag != 0x0a {
            bail!("not an OCSP response");
        }
        match status.content.first().copied().unwrap_or(0xff) {
            0 => {}
            1 => bail!("the responder found the request malformed"),
            2 => bail!("the responder had an internal error"),
            3 => bail!("the responder is busy, try later"),
            5 => bail!("the responder wants signed requests"),
            6 => bail!("the responder doesn't serve this certificate"),
            n => bail!("the responder answered with status {n}"),
        }
        let bytes = r.find_context(0).ok_or_else(|| anyhow::anyhow!("the response is empty"))?.child(0)?;
        if bytes.child(0)?.oid()? != BASIC_RESPONSE {
            bail!("unsupported OCSP response type");
        }
        let inner = bytes.child(1)?.bytes();
        let basic = asn1::parse(&inner)?;
        let tbs = basic.child(0)?;
        let sig_alg = basic.child(1)?.child(0)?.oid()?;
        let signature = basic.child(2)?.bit_string()?;
        let mut certs = Vec::new();
        if let Some(list) = basic.find_context(0) {
            for c in list.child(0)?.children.iter().take(8) {
                certs.push(Cert::parse(c.raw)?);
            }
        }
        // An explicit [0] version comes first when present; then the
        // responder ID ([1] or [2]), producedAt and the responses.
        let off = usize::from(tbs.child(0)?.context() == Some(0));
        let responses = tbs.child(off + 2)?.expect(asn1::SEQUENCE)?;
        let mut singles = Vec::new();
        for s in &responses.children {
            singles.push(single(s)?);
        }
        Ok(Self { tbs_raw: tbs.raw.to_vec(), sig_alg, signature, certs, singles })
    }

    /// Status and dates of the first answer, for storing.
    pub fn summary(&self) -> (&'static str, i64, Option<i64>) {
        match self.singles.first() {
            Some((_, st, t, n)) => (
                match st {
                    CertStatus::Good => "good",
                    CertStatus::Revoked(_) => "revoked",
                    CertStatus::Unknown => "unknown",
                },
                *t,
                *n,
            ),
            None => ("unknown", crate::store::now(), None),
        }
    }

    /// Whether `issuer` stands behind the response: it signed it, or it
    /// issued an OCSP responder certificate (valid at `at`) that did.
    pub fn signed_for(&self, issuer: &Cert, at: i64) -> bool {
        if cert::verify_with(&issuer.key, &self.sig_alg, None, &self.tbs_raw, &self.signature) {
            return true;
        }
        self.certs.iter().any(|r| {
            r.valid_at(at)
                && r.signed_by(issuer)
                && r.eku.as_ref().is_some_and(|l| l.iter().any(|o| o == EKU_OCSP_SIGNING))
                && cert::verify_with(&r.key, &self.sig_alg, None, &self.tbs_raw, &self.signature)
        })
    }

    /// The answer about `c` issued by `issuer`, if the response has one and
    /// `issuer` stands behind it.
    pub fn answer(&self, c: &Cert, issuer: &Cert, at: i64) -> Option<Answer> {
        let want = cert_id(c, issuer);
        let (_, status, this_update, next_update) = self.singles.iter().find(|s| same_id(&s.0, &want))?;
        if !self.signed_for(issuer, at) {
            return None;
        }
        Some(Answer { status: *status, this_update: *this_update, next_update: *next_update })
    }
}

/// CertIDs match on hashes and serial; responders may leave out the NULL
/// parameter of the hash algorithm.
fn same_id(a: &[u8], b: &[u8]) -> bool {
    // Hash algorithm, name hash, key hash and serial.
    let parts = |d: &[u8]| -> Option<[Vec<u8>; 4]> {
        let n = asn1::parse(d).ok()?;
        Some([n.child(0).ok()?.child(0).ok()?.content.to_vec(), n.child(1).ok()?.bytes(), n.child(2).ok()?.bytes(), n.child(3).ok()?.uint_bytes().ok()?.to_vec()])
    };
    matches!((parts(a), parts(b)), (Some(x), Some(y)) if x == y)
}

fn single(s: &Node) -> Result<(Vec<u8>, CertStatus, i64, Option<i64>)> {
    let id = s.child(0)?.expect(asn1::SEQUENCE)?.raw.to_vec();
    let st = s.child(1)?;
    let status = match st.context() {
        Some(0) => CertStatus::Good,
        Some(1) => CertStatus::Revoked(st.child(0)?.time()?),
        _ => CertStatus::Unknown,
    };
    let this_update = s.child(2)?.time()?;
    // After thisUpdate: a "good" status is a [0] as well.
    let next_update = s.children.iter().skip(3).find(|n| n.context() == Some(0)).and_then(|n| n.child(0).ok()).and_then(|t| t.time().ok());
    Ok((id, status, this_update, next_update))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::testdata;

    fn leaf() -> Cert {
        let msg = testdata::OCSP_SIGNED.replace('\n', "\r\n");
        crate::smime::unwrap(msg.as_bytes(), &Vec::new, &crate::smime::Trust::roots(&[])).sender.unwrap().cert
    }

    #[test]
    fn requests_match_openssl() {
        let (c, int) = (leaf(), Cert::parse(&testdata::intermediate_der()).unwrap());
        assert_eq!(c.ocsp_urls, ["http://ocsp.example.com/"]);
        assert!(c.crl_urls.is_empty());
        assert_eq!(request(&c, &int), testdata::ocsp_request());
        let url = request_url("http://ocsp.example.com/", &testdata::ocsp_request());
        assert!(url.starts_with("http://ocsp.example.com/MEMw") && !url.contains(['+', '=']) && url.matches('/').count() == 3);
        assert_eq!(cert_key(&c, &int), cert_key(&c, &int));
        assert!(cert_key(&c, &int).ends_with(":6161"));
    }

    #[test]
    fn reads_and_checks_openssl_responses() {
        let (c, int) = (leaf(), Cert::parse(&testdata::intermediate_der()).unwrap());
        let root = Cert::parse(&testdata::root_der()).unwrap();
        let now = crate::store::now();
        let good = Response::parse(&testdata::ocsp_good()).unwrap().answer(&c, &int, now).unwrap();
        assert_eq!(good.status, CertStatus::Good);
        assert!(good.current_at(now) && !good.current_at(good.next_update.unwrap() + 3600));
        // The same response doesn't stand for another issuer.
        assert!(Response::parse(&testdata::ocsp_good()).unwrap().answer(&c, &root, now).is_none());
        // A delegated responder.
        let rev = Response::parse(&testdata::ocsp_revoked()).unwrap();
        assert_eq!(rev.answer(&c, &int, now).unwrap().status, CertStatus::Revoked(1_773_993_600));
        // A certificate of the issuer that isn't an OCSP responder.
        assert!(Response::parse(&testdata::ocsp_wrong_signer()).unwrap().answer(&c, &int, now).is_none());
        // A changed byte breaks the signature.
        let mut forged = testdata::ocsp_good();
        let i = forged.windows(4).position(|w| w == b"2026").unwrap();
        forged[i + 2] = b'3';
        assert!(Response::parse(&forged).unwrap().answer(&c, &int, now).is_none());
        assert!(Response::parse(b"nonsense").is_err());
        assert!(Response::parse(&[0x30, 0x03, 0x0a, 0x01, 0x06]).unwrap_err().to_string().contains("doesn't serve"));
    }
}
