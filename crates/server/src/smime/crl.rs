//! Certificate revocation lists (RFC 5280, section 5): parsing, checking the
//! issuer's signature and looking up a serial number.

use anyhow::{bail, Result};

use super::asn1::{self, Node};
use super::cert::{self, Cert};

pub struct Crl {
    pub issuer_raw: Vec<u8>,
    pub this_update: i64,
    /// When the next list is due; lists without one never go stale.
    pub next_update: Option<i64>,
    /// Revoked serial numbers (DER integer content) with their dates.
    pub revoked: Vec<(Vec<u8>, i64)>,
    tbs_raw: Vec<u8>,
    sig_alg: String,
    signature: Vec<u8>,
}

impl Crl {
    /// From DER or PEM ("X509 CRL").
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.starts_with(b"-----") {
            let text = String::from_utf8_lossy(data);
            let Some(der) = cert::pem_blocks(&text, "X509 CRL").into_iter().next() else { bail!("no CRL in the PEM text") };
            return Self::parse(&der);
        }
        let c = asn1::parse_list(data)?;
        c.expect(asn1::SEQUENCE)?;
        let tbs = c.child(0)?;
        let sig_alg = c.child(1)?.child(0)?.oid()?;
        let signature = c.child(2)?.bit_string()?;
        // An optional version comes first.
        let off = usize::from(tbs.child(0)?.tag == asn1::INTEGER);
        let issuer = tbs.child(off + 1)?;
        let this_update = tbs.child(off + 2)?.time()?;
        let mut next_update = None;
        let mut revoked = Vec::new();
        for n in tbs.children.iter().skip(off + 3) {
            match n.tag {
                asn1::UTC_TIME | asn1::GENERALIZED_TIME => next_update = Some(n.time()?),
                asn1::SEQUENCE => {
                    for e in &n.children {
                        revoked.push(entry(e)?);
                    }
                }
                _ => {}
            }
        }
        Ok(Self { issuer_raw: issuer.raw.to_vec(), this_update, next_update, revoked, tbs_raw: tbs.raw.to_vec(), sig_alg, signature })
    }

    /// Whether `issuer` made this list.
    pub fn signed_by(&self, issuer: &Cert) -> bool {
        self.issuer_raw == issuer.subject_raw && cert::verify_with(&issuer.key, &self.sig_alg, None, &self.tbs_raw, &self.signature)
    }

    /// Whether the list is current at `at` (with five minutes of slack for
    /// clocks).
    pub fn current_at(&self, at: i64) -> bool {
        self.this_update - 300 <= at && self.next_update.is_none_or(|n| at <= n + 300)
    }

    /// When the certificate with this serial number was revoked.
    pub fn revoked_at(&self, serial: &[u8]) -> Option<i64> {
        self.revoked.iter().find(|(s, _)| s == serial).map(|(_, t)| *t)
    }
}

fn entry(e: &Node) -> Result<(Vec<u8>, i64)> {
    Ok((e.child(0)?.expect(asn1::INTEGER)?.content.to_vec(), e.child(1)?.time()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::testdata;

    #[test]
    fn reads_and_checks_openssl_crls() {
        let int = Cert::parse(&testdata::intermediate_der()).unwrap();
        let root = Cert::parse(&testdata::root_der()).unwrap();
        let good = Crl::parse(&testdata::crl_good()).unwrap();
        assert!(good.signed_by(&int) && !good.signed_by(&root));
        assert_eq!(good.revoked.len(), 1);
        assert_eq!(good.revoked_at(&[0x51, 0x51]), None);
        assert_eq!(good.revoked_at(&[0x77, 0x77]), Some(1_767_225_600));
        assert!(good.current_at(good.this_update) && good.next_update.is_some_and(|n| !good.current_at(n + 3600)));
        let revoked = Crl::parse(&testdata::crl_revoked()).unwrap();
        assert_eq!(revoked.revoked_at(&[0x51, 0x51]), Some(1_773_576_000));
        // A changed byte breaks the signature.
        let mut forged = testdata::crl_revoked();
        let n = forged.len() - 3;
        forged[n] ^= 1;
        assert!(!Crl::parse(&forged).unwrap().signed_by(&int));
        // PEM works too.
        let pem = format!("-----BEGIN X509 CRL-----\n{}\n-----END X509 CRL-----\n", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, testdata::crl_good()));
        assert_eq!(Crl::parse(pem.as_bytes()).unwrap().revoked.len(), 1);
        assert!(Crl::parse(b"nonsense").is_err());
    }
}
