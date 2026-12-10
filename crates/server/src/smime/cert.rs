//! X.509 certificates: the fields S/MIME needs (names, e-mail addresses,
//! validity, public key) and checking one certificate's signature with
//! another's key.

use anyhow::Result;

use super::asn1::{self, Node};
use super::oids;
use super::rsa::PublicKey;

#[derive(Debug, Clone)]
pub enum Key {
    Rsa(PublicKey),
    /// Named curve OID and the uncompressed point.
    Ec(String, Vec<u8>),
    Other(String),
}

#[derive(Debug, Clone)]
pub struct Cert {
    pub der: Vec<u8>,
    /// Content octets of the serial number INTEGER.
    pub serial: Vec<u8>,
    /// The encoded issuer and subject Names.
    pub issuer_raw: Vec<u8>,
    pub subject_raw: Vec<u8>,
    pub subject: String,
    pub issuer: String,
    pub emails: Vec<String>,
    /// DNS names from the subject alternative name (server certificates).
    pub dns_names: Vec<String>,
    pub not_before: i64,
    pub not_after: i64,
    pub key: Key,
    pub key_id: Option<Vec<u8>>,
    /// basicConstraints cA (None when the extension is missing).
    pub ca: Option<bool>,
    /// Extended key usages (None when the extension is missing).
    pub eku: Option<Vec<String>>,
    /// http(s) addresses of the issuer's revocation list.
    pub crl_urls: Vec<String>,
    /// http(s) addresses of OCSP responders (authority information access).
    pub ocsp_urls: Vec<String>,
    /// The subjectPublicKey bits, as OCSP hashes them.
    pub key_bits: Vec<u8>,
    tbs_raw: Vec<u8>,
    sig_alg: String,
    signature: Vec<u8>,
}

impl Cert {
    pub fn parse(der: &[u8]) -> Result<Self> {
        let c = asn1::parse(der)?;
        c.expect(asn1::SEQUENCE)?;
        let der = c.raw.to_vec();
        let tbs = c.child(0)?;
        let sig_alg = c.child(1)?.child(0)?.oid()?;
        let signature = c.child(2)?.bit_string()?;
        // An explicit [0] version comes first when present.
        let off = usize::from(tbs.child(0)?.context() == Some(0));
        let serial = tbs.child(off)?.expect(asn1::INTEGER)?.content.to_vec();
        let issuer = tbs.child(off + 2)?;
        let validity = tbs.child(off + 3)?;
        let subject = tbs.child(off + 4)?;
        let spki = tbs.child(off + 5)?;
        let alg = spki.child(0)?;
        let key_bits = spki.child(1)?.bit_string()?;
        let key = match alg.child(0)?.oid()?.as_str() {
            oids::RSA => Key::Rsa(PublicKey::from_pkcs1(&key_bits)?),
            oids::EC_PUBLIC_KEY => Key::Ec(alg.child(1).and_then(|p| p.oid()).unwrap_or_default(), key_bits.clone()),
            other => Key::Other(other.to_string()),
        };
        let mut emails: Vec<String> = name_values(subject, oids::EMAIL_ADDRESS);
        let mut dns_names: Vec<String> = Vec::new();
        let mut key_id = None;
        let mut ca = None;
        let mut eku = None;
        let mut crl_urls = Vec::new();
        let mut ocsp_urls = Vec::new();
        if let Some(ext) = tbs.find_context(3) {
            for e in &ext.child(0)?.children {
                let id = e.child(0)?.oid()?;
                let value = e.children.last().map(|v| v.bytes()).unwrap_or_default();
                match id.as_str() {
                    oids::SUBJECT_ALT_NAME => {
                        if let Ok(names) = asn1::parse(&value) {
                            for n in &names.children {
                                if n.context() == Some(1) {
                                    emails.push(String::from_utf8_lossy(n.content).into_owned());
                                } else if n.context() == Some(2) {
                                    dns_names.push(String::from_utf8_lossy(n.content).to_ascii_lowercase());
                                }
                            }
                        }
                    }
                    oids::SUBJECT_KEY_ID => {
                        if let Ok(k) = asn1::parse(&value) {
                            key_id = Some(k.bytes());
                        }
                    }
                    oids::BASIC_CONSTRAINTS => {
                        if let Ok(bc) = asn1::parse(&value) {
                            ca = Some(bc.children.first().is_some_and(|b| b.tag == asn1::BOOLEAN && b.content.first().is_some_and(|v| *v != 0)));
                        }
                    }
                    oids::CRL_DISTRIBUTION_POINTS => {
                        // DistributionPoint { [0] { [0] fullName: [6] URI } }
                        if let Ok(points) = asn1::parse(&value) {
                            for name in points.children.iter().filter_map(|p| p.find_context(0)).filter_map(|d| d.find_context(0)) {
                                for g in name.children.iter().filter(|g| g.context() == Some(6)) {
                                    let url = String::from_utf8_lossy(g.content).into_owned();
                                    let lower = url.to_ascii_lowercase();
                                    if (lower.starts_with("http://") || lower.starts_with("https://")) && crl_urls.len() < 4 {
                                        crl_urls.push(url);
                                    }
                                }
                            }
                        }
                    }
                    oids::AUTHORITY_INFO_ACCESS => {
                        // AccessDescription { accessMethod, [6] URI }
                        if let Ok(list) = asn1::parse(&value) {
                            for d in &list.children {
                                let (Ok(m), Ok(loc)) = (d.child(0).and_then(|m| m.oid()), d.child(1)) else { continue };
                                if m == oids::AD_OCSP && loc.context() == Some(6) {
                                    let url = String::from_utf8_lossy(loc.content).into_owned();
                                    let lower = url.to_ascii_lowercase();
                                    if (lower.starts_with("http://") || lower.starts_with("https://")) && ocsp_urls.len() < 4 {
                                        ocsp_urls.push(url);
                                    }
                                }
                            }
                        }
                    }
                    oids::EXT_KEY_USAGE => {
                        if let Ok(list) = asn1::parse(&value) {
                            eku = Some(list.children.iter().filter_map(|o| o.oid().ok()).collect());
                        }
                    }
                    _ => {}
                }
            }
        }
        for e in emails.iter_mut() {
            *e = e.trim().to_ascii_lowercase();
        }
        emails.sort();
        emails.dedup();
        Ok(Self {
            serial,
            issuer_raw: issuer.raw.to_vec(),
            subject_raw: subject.raw.to_vec(),
            subject: display_name(subject),
            issuer: display_name(issuer),
            emails,
            dns_names,
            not_before: validity.child(0)?.time()?,
            not_after: validity.child(1)?.time()?,
            key,
            key_id,
            ca,
            eku,
            crl_urls,
            ocsp_urls,
            key_bits,
            tbs_raw: tbs.raw.to_vec(),
            sig_alg,
            signature,
            der,
        })
    }

    /// From PEM text (the first CERTIFICATE block).
    pub fn all_from_pem(text: &str) -> Vec<Self> {
        pem_blocks(text, "CERTIFICATE").into_iter().filter_map(|d| Self::parse(&d).ok()).collect()
    }

    pub fn fingerprint(&self) -> String {
        hex::encode(ring::digest::digest(&ring::digest::SHA256, &self.der))
    }

    pub fn self_issued(&self) -> bool {
        self.issuer_raw == self.subject_raw
    }

    pub fn valid_at(&self, t: i64) -> bool {
        self.not_before - 300 <= t && t <= self.not_after
    }

    /// The DER IssuerAndSerialNumber identifying this certificate in CMS.
    pub fn issuer_and_serial(&self) -> Vec<u8> {
        asn1::seq(&[self.issuer_raw.clone(), asn1::tlv(asn1::INTEGER, &self.serial)])
    }

    /// Whether `issuer`'s key made this certificate's signature.
    pub fn signed_by(&self, issuer: &Cert) -> bool {
        if self.issuer_raw != issuer.subject_raw {
            return false;
        }
        verify_with(&issuer.key, &self.sig_alg, None, &self.tbs_raw, &self.signature)
    }

    /// Whether the certificate may sign mail (no EKU, or e-mail protection
    /// or any purpose).
    pub fn for_email(&self) -> bool {
        self.eku.as_ref().is_none_or(|l| l.iter().any(|o| o == oids::EKU_EMAIL || o == oids::EKU_ANY))
    }

    pub fn is_rsa(&self) -> bool {
        matches!(self.key, Key::Rsa(_))
    }
}

/// Whether `leaf` leads to one of the `roots` at time `at`, through
/// intermediate CA certificates from `pool` (those that came with the
/// message). A root counts when the leaf or an intermediate is the root
/// itself or was signed by it.
pub fn chains_to(leaf: &Cert, pool: &[Cert], roots: &[Cert], at: i64) -> bool {
    chain_path(leaf, pool, roots, at).is_some()
}

/// The path [`chains_to`] found: the leaf, its intermediates and the
/// trusted root, each followed by its issuer (a trusted leaf or intermediate
/// is the last one).
pub fn chain_path(leaf: &Cert, pool: &[Cert], roots: &[Cert], at: i64) -> Option<Vec<Cert>> {
    if !leaf.valid_at(at) || !leaf.for_email() {
        return None;
    }
    fn walk(cur: &Cert, pool: &[Cert], roots: &[Cert], at: i64, depth: usize, path: &mut Vec<Cert>) -> bool {
        path.push(cur.clone());
        if roots.iter().any(|r| r.der == cur.der) {
            return true;
        }
        if let Some(r) = roots.iter().find(|r| r.valid_at(at) && r.ca != Some(false) && cur.signed_by(r)) {
            path.push(r.clone());
            return true;
        }
        if depth < 6 {
            for i in pool.iter().filter(|i| i.der != cur.der && i.ca == Some(true) && i.valid_at(at) && cur.signed_by(i)) {
                if walk(i, pool, roots, at, depth + 1, path) {
                    return true;
                }
            }
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    walk(leaf, pool, roots, at, 0, &mut path).then_some(path)
}

/// Check a signature over `data` with `key`. `sig_alg` is a signature
/// algorithm or `rsaEncryption`, in which case `hash_alg` names the hash.
pub fn verify_with(key: &Key, sig_alg: &str, hash_alg: Option<&str>, data: &[u8], sig: &[u8]) -> bool {
    match key {
        Key::Rsa(k) => {
            let hash = match sig_alg {
                oids::SHA256_RSA => oids::SHA256,
                oids::SHA384_RSA => oids::SHA384,
                oids::SHA512_RSA => oids::SHA512,
                oids::SHA1_RSA => oids::SHA1,
                oids::RSA => match hash_alg {
                    Some(h) => h,
                    None => return false,
                },
                _ => return false,
            };
            let Some(d) = digest(hash, data) else { return false };
            k.verify(&super::rsa::digest_info(hash, &d), sig)
        }
        Key::Ec(curve, point) => {
            use ring::signature::{ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA384_ASN1, ECDSA_P384_SHA256_ASN1, ECDSA_P384_SHA384_ASN1, UnparsedPublicKey};
            let alg = match (curve.as_str(), sig_alg) {
                (oids::P256, oids::ECDSA_SHA256) => &ECDSA_P256_SHA256_ASN1,
                (oids::P256, oids::ECDSA_SHA384) => &ECDSA_P256_SHA384_ASN1,
                (oids::P384, oids::ECDSA_SHA256) => &ECDSA_P384_SHA256_ASN1,
                (oids::P384, oids::ECDSA_SHA384) => &ECDSA_P384_SHA384_ASN1,
                _ => return false,
            };
            UnparsedPublicKey::new(alg, point).verify(data, sig).is_ok()
        }
        Key::Other(_) => false,
    }
}

/// Hash `data` with the algorithm named by its OID.
pub fn digest(hash_oid: &str, data: &[u8]) -> Option<Vec<u8>> {
    let alg = match hash_oid {
        oids::SHA256 => &ring::digest::SHA256,
        oids::SHA384 => &ring::digest::SHA384,
        oids::SHA512 => &ring::digest::SHA512,
        oids::SHA1 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        _ => return None,
    };
    Some(ring::digest::digest(alg, data).as_ref().to_vec())
}

fn name_values(name: &Node, oid: &str) -> Vec<String> {
    let mut out = Vec::new();
    for rdn in &name.children {
        for atv in &rdn.children {
            if atv.child(0).and_then(|o| o.oid()).is_ok_and(|o| o == oid)
                && let Ok(v) = atv.child(1)
            {
                out.push(v.text());
            }
        }
    }
    out
}

/// "Common name (Organization)", or the e-mail address.
pub(crate) fn display_name(name: &Node) -> String {
    let cn = name_values(name, oids::COMMON_NAME).pop();
    let org = name_values(name, oids::ORGANIZATION).pop();
    match (cn, org) {
        (Some(c), Some(o)) if c != o => format!("{c} ({o})"),
        (Some(c), _) => c,
        (None, Some(o)) => o,
        (None, None) => name_values(name, oids::EMAIL_ADDRESS).pop().unwrap_or_default(),
    }
}

/// The base64 payloads of all `-----BEGIN <label>-----` blocks.
pub fn pem_blocks(text: &str, label: &str) -> Vec<Vec<u8>> {
    use base64::Engine;
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(&begin) {
        let after = &rest[i + begin.len()..];
        let Some(j) = after.find(&end) else { break };
        let b64: String = after[..j].chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(d) = base64::engine::general_purpose::STANDARD.decode(b64) {
            out.push(d);
        }
        rest = &after[j + end.len()..];
    }
    out
}

/// The certificate as PEM text.
pub fn to_pem(der: &[u8]) -> String {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::testdata;

    #[test]
    fn parses_an_openssl_certificate() {
        let c = Cert::parse(&testdata::cert_der()).unwrap();
        assert_eq!(c.subject, "Niklas Linz");
        assert_eq!(c.emails, vec!["niklas@example.com".to_string()]);
        assert!(c.self_issued() && c.signed_by(&c));
        assert!(c.valid_at(crate::store::now()) && !c.valid_at(0));
        assert!(c.is_rsa() && c.key_id.is_some());
        let anna = Cert::parse(&testdata::cert2_der()).unwrap();
        assert_eq!(anna.emails, vec!["anna@example.com".to_string()]);
        assert!(!anna.signed_by(&c));
        let pem = to_pem(&c.der);
        assert_eq!(Cert::all_from_pem(&pem)[0].fingerprint(), c.fingerprint());
    }
}
