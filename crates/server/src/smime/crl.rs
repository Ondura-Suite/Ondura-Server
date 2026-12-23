//! Certificate revocation lists (RFC 5280, section 5): parsing, checking the
//! issuer's signature and looking up a serial number.

use std::ops::Range;

use anyhow::{Result, bail};

use super::asn1::{self, Node};
use super::cert::{self, Cert};
use super::oids;

/// A list. Real ones have up to a million entries, so these stay where they
/// are in the encoded list.
pub struct Crl {
    pub issuer_raw: Vec<u8>,
    pub this_update: i64,
    /// When the next list is due; lists without one never go stale.
    pub next_update: Option<i64>,
    /// How many certificates are revoked.
    pub entries: usize,
    /// Where they are in `tbs_raw`.
    revoked: Range<usize>,
    scope: Scope,
    tbs_raw: Vec<u8>,
    sig_alg: String,
    signature: Vec<u8>,
}

/// What a list says about a certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Nothing: its issuer didn't make this list, or it is about others.
    Nothing,
    /// It is the one to look at. `revoked`: since when the certificate is.
    Listed { this_update: i64, next_update: Option<i64>, revoked: Option<i64> },
}

impl Crl {
    /// From DER or PEM ("X509 CRL").
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.starts_with(b"-----") {
            let text = String::from_utf8_lossy(data);
            let Some(der) = cert::pem_blocks(&text, "X509 CRL").into_iter().next() else { bail!("no CRL in the PEM text") };
            return Self::parse(&der);
        }
        let list = asn1::flat(data).need()?;
        let mut parts = asn1::flat(list.expect(asn1::SEQUENCE)?.content);
        let tbs = parts.need()?;
        let sig_alg = asn1::parse(parts.need()?.raw)?.child(0)?.oid()?;
        let signature = parts.need()?.bit_string()?;
        let mut fields = asn1::flat(tbs.expect(asn1::SEQUENCE)?.content);
        // The algorithm once more, and before it an optional version.
        if fields.need()?.tag == asn1::INTEGER {
            fields.need()?;
        }
        let issuer_raw = fields.need()?.raw.to_vec();
        let this_update = fields.need()?.time()?;
        let (mut next_update, mut entries, mut revoked, mut scope) = (None, 0, 0..0, Scope::default());
        while let Some(f) = fields.next().transpose()? {
            match f.tag {
                asn1::UTC_TIME | asn1::GENERALIZED_TIME => next_update = Some(f.time()?),
                asn1::SEQUENCE => {
                    let end = tbs.raw.len() - fields.left();
                    revoked = end - f.content.len()..end;
                    entries = 0;
                    for e in asn1::flat(f.content) {
                        entry(&e?)?;
                        entries += 1;
                    }
                }
                _ if f.context() == Some(0) => scope = Scope::read(&asn1::parse(f.raw)?)?,
                _ => {}
            }
        }
        Ok(Self { issuer_raw, this_update, next_update, entries, revoked, scope, tbs_raw: tbs.raw.to_vec(), sig_alg, signature })
    }

    /// Whether `issuer` made this list.
    pub fn signed_by(&self, issuer: &Cert) -> bool {
        self.issuer_raw == issuer.subject_raw && cert::verify_with(&issuer.key, &self.sig_alg, None, &self.tbs_raw, &self.signature)
    }

    /// When the certificate with this serial number was revoked.
    pub fn revoked_at(&self, serial: &[u8]) -> Option<i64> {
        asn1::flat(&self.tbs_raw[self.revoked.clone()]).filter_map(|e| entry(&e.ok()?).ok()).find(|(s, _)| *s == serial).map(|(_, t)| t)
    }

    /// What it says about a certificate made by `issuer`.
    pub fn answer(&self, c: &Cert, issuer: &Cert) -> Answer {
        if self.issuer_raw != c.issuer_raw || !self.scope.covers(c) || !self.signed_by(issuer) {
            return Answer::Nothing;
        }
        Answer::Listed { this_update: self.this_update, next_update: self.next_update, revoked: self.revoked_at(&c.serial) }
    }
}

/// Whether a list with these dates is current at `at` (with five minutes of
/// slack for clocks).
pub fn is_current(this_update: i64, next_update: Option<i64>, at: i64) -> bool {
    this_update - 300 <= at && next_update.is_none_or(|n| at <= n + 300)
}

/// The serial number (content of the INTEGER) and the date of an entry.
fn entry<'a>(e: &Node<'a>) -> Result<(&'a [u8], i64)> {
    let mut parts = asn1::flat(e.expect(asn1::SEQUENCE)?.content);
    Ok((parts.need()?.expect(asn1::INTEGER)?.content, parts.need()?.time()?))
}

/// Which certificates a list is about. An issuer with many has several lists
/// and signs them all, and lists are fetched without encryption: whoever is in
/// between could otherwise answer with one that a revoked certificate isn't
/// on.
#[derive(Default)]
struct Scope {
    /// The web addresses it says it is published at. A certificate names the
    /// one of its own list.
    places: Vec<String>,
    only_users: bool,
    only_cas: bool,
    /// Its silence means nothing: only changes, only some reasons, other
    /// things than certificates, or a rule that isn't known here.
    partial: bool,
}

impl Scope {
    fn read(extensions: &Node) -> Result<Self> {
        let mut scope = Self::default();
        for e in &extensions.child(0)?.children {
            let critical = e.children.get(1).is_some_and(yes);
            let value = e.children.last().map(|v| v.bytes()).unwrap_or_default();
            match e.child(0)?.oid()?.as_str() {
                oids::ISSUING_DISTRIBUTION_POINT => {
                    for n in &asn1::parse(&value)?.children {
                        match n.context() {
                            Some(0) => scope.places = n.find_context(0).map(web_addresses).unwrap_or_default(),
                            Some(1) => scope.only_users = yes(n),
                            Some(2) => scope.only_cas = yes(n),
                            Some(3) => scope.partial = true,
                            _ => scope.partial |= yes(n),
                        }
                    }
                }
                oids::DELTA_CRL_INDICATOR => scope.partial = true,
                oids::AUTHORITY_KEY_ID | oids::CRL_NUMBER => {}
                _ => scope.partial |= critical,
            }
        }
        Ok(scope)
    }

    fn covers(&self, c: &Cert) -> bool {
        let is_ca = c.ca == Some(true);
        let here = self.places.is_empty() || self.places.iter().any(|p| c.crl_urls.iter().any(|u| u.eq_ignore_ascii_case(p)));
        here && !self.partial && !(self.only_users && is_ca) && !(self.only_cas && !is_ca)
    }
}

/// Whether a BOOLEAN (or one under a tag of its own) is true.
fn yes(n: &Node) -> bool {
    (n.tag == asn1::BOOLEAN || n.context().is_some()) && n.content.first().is_some_and(|b| *b != 0)
}

/// The http(s) addresses among GeneralNames.
pub(super) fn web_addresses(names: &Node) -> Vec<String> {
    let web = |u: &String| u.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) || u.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    names.children.iter().filter(|g| g.context() == Some(6)).map(|g| String::from_utf8_lossy(g.content).into_owned()).filter(web).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::testdata;

    #[test]
    fn a_list_counts_only_for_its_certificates() {
        let at = |url: &str| asn1::explicit(0, &asn1::explicit(0, &asn1::implicit(6, false, url.as_bytes())));
        let (here, there) = ("http://crl.example.com/1.crl", "http://crl.example.com/2.crl");
        let ca = testdata::draft("Aussteller", "Aussteller").ca(None).sign();
        let user = testdata::draft("Anna", "Aussteller").with(oids::CRL_DISTRIBUTION_POINTS, false, asn1::seq(&[asn1::seq(&[at(here)])])).sign();
        assert_eq!(user.crl_urls, [here]);
        // Whether a list with these extensions says something about it, and
        // whether that is "revoked". Every certificate here has the number 7.
        let ask = |c: &Cert, serials, extensions: &[Vec<u8>]| match Crl::parse(&testdata::crl("Aussteller", serials, extensions)).unwrap().answer(c, &ca) {
            Answer::Listed { revoked, .. } => Some(revoked.is_some()),
            Answer::Nothing => None,
        };
        assert_eq!((ask(&user, 5..9, &[]), ask(&user, 8..9, &[]), ask(&user, 0..0, &[])), (Some(true), Some(false), Some(false)));
        let other = testdata::crl("Jemand", 5..9, &[]);
        assert_eq!(Crl::parse(&other).unwrap().answer(&user, &ca), Answer::Nothing);
        let with = |id: &str, critical: bool, value: Vec<u8>| testdata::draft("", "").with(id, critical, value).extensions;
        let point = |parts: &[Vec<u8>]| with(oids::ISSUING_DISTRIBUTION_POINT, true, asn1::seq(parts));
        let only = |n: u8| point(&[asn1::implicit(n, false, &[0xff])]);
        // The issuer's list for others, as somebody on the way could send it.
        assert_eq!((ask(&user, 0..0, &point(&[at(here)])), ask(&user, 0..0, &point(&[at(there)]))), (Some(false), None));
        // Lists of the users, the CAs, some reasons, others and attributes.
        assert_eq!((1..6).map(|n| ask(&user, 0..0, &only(n))).collect::<Vec<_>>(), [Some(false), None, None, None, None]);
        assert_eq!((1..3).map(|n| ask(&ca, 0..0, &only(n))).collect::<Vec<_>>(), [None, Some(false)]);
        // Only what changed, and rules nobody here knows.
        assert_eq!(ask(&user, 0..0, &with(oids::DELTA_CRL_INDICATOR, true, asn1::small_uint(1))), None);
        assert_eq!([true, false].map(|critical| ask(&user, 0..0, &with("1.2.3.4", critical, asn1::null()))), [None, Some(false)]);
        assert_eq!(ask(&user, 0..0, &with(oids::CRL_NUMBER, true, asn1::small_uint(1))), Some(false));
    }

    #[test]
    fn reads_and_checks_openssl_crls() {
        let int = Cert::parse(&testdata::intermediate_der()).unwrap();
        let root = Cert::parse(&testdata::root_der()).unwrap();
        let good = Crl::parse(&testdata::crl_good()).unwrap();
        assert!(good.signed_by(&int) && !good.signed_by(&root));
        assert_eq!(good.entries, 1);
        assert_eq!(good.revoked_at(&[0x51, 0x51]), None);
        assert_eq!(good.revoked_at(&[0x77, 0x77]), Some(1_767_225_600));
        let current = |at| is_current(good.this_update, good.next_update, at);
        assert!(current(good.this_update) && !current(good.next_update.unwrap() + 3600));
        let revoked = Crl::parse(&testdata::crl_revoked()).unwrap();
        assert_eq!(revoked.revoked_at(&[0x51, 0x51]), Some(1_773_576_000));
        // A changed byte breaks the signature.
        let mut forged = testdata::crl_revoked();
        let n = forged.len() - 3;
        forged[n] ^= 1;
        assert!(!Crl::parse(&forged).unwrap().signed_by(&int));
        // PEM works too.
        let pem = format!("-----BEGIN X509 CRL-----\n{}\n-----END X509 CRL-----\n", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, testdata::crl_good()));
        assert_eq!(Crl::parse(pem.as_bytes()).unwrap().entries, 1);
        assert!(Crl::parse(b"nonsense").is_err());
    }
}
