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
    /// How many more CAs may follow below this one.
    path_len: Option<u64>,
    /// The first eight key usages (None when the extension is missing).
    usage: Option<u8>,
    /// Extended key usages (None when the extension is missing).
    pub eku: Option<Vec<String>>,
    /// Whom a CA may vouch for (None: anybody).
    limits: Option<NameLimits>,
    /// It has a rule that isn't known here and mustn't be passed over.
    unknown_rule: bool,
    /// It has no extensions at all, as roots of old.
    plain: bool,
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
        let (mut ca, mut path_len, mut usage, mut limits, mut unknown_rule) = (None, None, None, None, false);
        let mut eku = None;
        let mut crl_urls = Vec::new();
        let mut ocsp_urls = Vec::new();
        let extensions = tbs.find_context(3);
        if let Some(ext) = extensions {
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
                    oids::BASIC_CONSTRAINTS => match asn1::parse(&value) {
                        Ok(bc) => {
                            ca = Some(bc.children.first().is_some_and(yes));
                            path_len = bc.children.iter().find(|n| n.tag == asn1::INTEGER).map(|n| n.small_int().unwrap_or(0));
                        }
                        Err(_) => unknown_rule = true,
                    },
                    // A bit string: the number of unused bits, then the bits.
                    oids::KEY_USAGE => usage = Some(asn1::parse(&value).ok().and_then(|b| b.bytes().get(1).copied()).unwrap_or(0)),
                    oids::NAME_CONSTRAINTS => match asn1::parse(&value) {
                        Ok(n) => limits = Some(NameLimits::read(&n)),
                        Err(_) => unknown_rule = true,
                    },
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
                        eku = Some(asn1::parse(&value).map(|list| list.children.iter().filter_map(|o| o.oid().ok()).collect()).unwrap_or_default());
                    }
                    other => unknown_rule |= !HARMLESS.contains(&other) && e.children.iter().any(yes),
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
            path_len,
            usage,
            eku,
            limits,
            unknown_rule,
            plain: extensions.is_none(),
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

    /// Whether `issuer`'s key made this certificate's signature. One over a
    /// SHA-1 hash doesn't count: a second certificate with the same hash can
    /// be made.
    pub fn signed_by(&self, issuer: &Cert) -> bool {
        if self.issuer_raw != issuer.subject_raw || self.sig_alg == oids::SHA1_RSA {
            return false;
        }
        verify_with(&issuer.key, &self.sig_alg, None, &self.tbs_raw, &self.signature)
    }

    /// Whether the certificate may sign mail (no EKU, or e-mail protection
    /// or any purpose).
    pub fn for_email(&self) -> bool {
        self.eku.as_ref().is_none_or(|l| l.iter().any(|o| o == oids::EKU_EMAIL || o == oids::EKU_ANY))
    }

    /// Whether the key may sign messages (digitalSignature, nonRepudiation).
    fn may_sign(&self) -> bool {
        self.usage.is_none_or(|u| u & 0xc0 != 0)
    }

    /// Whether the certificate is one of a CA. Without that anybody with an
    /// ordinary certificate could issue one in somebody else's name.
    fn may_issue(&self) -> bool {
        self.ca == Some(true) && self.usage.is_none_or(|u| u & KEY_CERT_SIGN != 0)
    }

    /// The same for a certificate the administrator added: a root of old
    /// doesn't say that it is one.
    fn may_issue_as_root(&self) -> bool {
        self.may_issue() || self.ca.is_none() && (self.plain || self.usage.is_some_and(|u| u & KEY_CERT_SIGN != 0))
    }

    /// Whether a CA may vouch for the names in `c`.
    fn covers(&self, c: &Cert) -> bool {
        self.limits.as_ref().is_none_or(|l| l.cover(c))
    }

    pub fn is_rsa(&self) -> bool {
        matches!(self.key, Key::Rsa(_))
    }
}

/// The key usage of a CA, among the first eight.
const KEY_CERT_SIGN: u8 = 0x04;

/// Extensions that may be marked as critical, but don't change whom a
/// certificate speaks for: policies, key ids, the issuer's other names and
/// statements about qualified certificates.
const HARMLESS: [&str; 8] = ["2.5.29.16", "2.5.29.18", "2.5.29.32", "2.5.29.33", "2.5.29.35", "2.5.29.36", "2.5.29.54", "1.3.6.1.5.5.7.1.3"];

/// A BOOLEAN that says yes.
fn yes(n: &Node) -> bool {
    n.tag == asn1::BOOLEAN && n.content.iter().any(|v| *v != 0)
}

/// Whom a CA may vouch for (name constraints, RFC 5280, 4.2.1.10): mail
/// addresses and names of people, permitted and excluded. Limits on the
/// names of websites and the like say nothing about mail.
#[derive(Debug, Clone, Default)]
struct NameLimits {
    mail: [Vec<String>; 2],
    people: [Vec<Vec<Rdn>>; 2],
}

/// One part of a name: its attributes, written alike so they can be compared.
type Rdn = Vec<(String, String)>;

fn rdns(name: &Node) -> Vec<Rdn> {
    let part = |rdn: &Node| {
        let attribute = |a: &Node| Some((a.child(0).ok()?.oid().ok()?, a.child(1).ok()?.text().split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()));
        let mut l: Rdn = rdn.children.iter().filter_map(attribute).collect();
        l.sort();
        l
    };
    name.children.iter().map(part).collect()
}

impl NameLimits {
    fn read(n: &Node) -> Self {
        let mut l = Self::default();
        for kind in 0..2 {
            let trees = n.find_context(kind).map(|t| t.children.as_slice()).unwrap_or_default();
            for base in trees.iter().filter_map(|t| t.children.first()) {
                match base.context() {
                    Some(1) => l.mail[kind as usize].push(String::from_utf8_lossy(base.content).trim().to_ascii_lowercase()),
                    Some(4) => l.people[kind as usize].extend(base.children.first().map(rdns)),
                    _ => {}
                }
            }
        }
        l
    }

    fn cover(&self, c: &Cert) -> bool {
        fn within<T>([permitted, excluded]: &[Vec<T>; 2], hit: impl Fn(&T) -> bool) -> bool {
            (permitted.is_empty() || permitted.iter().any(&hit)) && !excluded.iter().any(&hit)
        }
        let subject = asn1::parse(&c.subject_raw).map(|n| rdns(&n)).unwrap_or_default();
        c.emails.iter().all(|e| within(&self.mail, |rule| mail_within(e, rule))) && (subject.is_empty() || within(&self.people, |base| subject.starts_with(base)))
    }
}

/// Whether an address falls under a rule: an address, a host, or, with a dot
/// in front, everything below a domain.
fn mail_within(mail: &str, rule: &str) -> bool {
    let domain = mail.rsplit_once('@').map_or("", |(_, d)| d);
    if rule.contains('@') { mail == rule } else if rule.starts_with('.') { domain.ends_with(rule) } else { rule.is_empty() || domain == rule }
}

/// Whether `leaf` leads to one of the `roots` at time `at`, through
/// intermediate CA certificates from `pool` (those that came with the
/// message). A root counts when the leaf or an intermediate is the root
/// itself or was signed by it. Every issuer has to be a CA, valid then, made
/// for mail and allowed to vouch for the names in the leaf.
pub fn chains_to(leaf: &Cert, pool: &[Cert], roots: &[Cert], at: i64) -> bool {
    chain_path(leaf, pool, roots, at).is_some()
}

/// The path [`chains_to`] found: the leaf, its intermediates and the
/// trusted root, each followed by its issuer (a trusted leaf or intermediate
/// is the last one).
pub fn chain_path(leaf: &Cert, pool: &[Cert], roots: &[Cert], at: i64) -> Option<Vec<Cert>> {
    path_with(leaf, pool, roots, at, &|c, issuer| c.signed_by(issuer))
}

/// How many of a message's certificates are looked at for a path. They are
/// the sender's to choose: without a limit, and without remembering what
/// was tried, a few hundred certificates that all vouch for each other keep
/// the search busy for years.
const MAX_POOL: usize = 32;

/// The longest path: this many intermediates between leaf and root.
const MAX_DEPTH: usize = 6;

/// [`chain_path`] with the signature check given, so tests can count it.
fn path_with(leaf: &Cert, pool: &[Cert], roots: &[Cert], at: i64, signed: &dyn Fn(&Cert, &Cert) -> bool) -> Option<Vec<Cert>> {
    if !leaf.valid_at(at) || !leaf.for_email() {
        return None;
    }
    if roots.iter().any(|r| r.der == leaf.der) {
        return Some(vec![leaf.clone()]);
    }
    if leaf.unknown_rule || !leaf.may_sign() {
        return None;
    }
    struct Walk<'a> {
        pool: &'a [&'a Cert],
        roots: &'a [&'a Cert],
        signed: &'a dyn Fn(&Cert, &Cert) -> bool,
        /// The depth at which a certificate of the pool was found to lead
        /// nowhere; deeper down it can't do better.
        failed: Vec<usize>,
        /// Signature checks done: (certificate, issuer) as places in the
        /// pool, the leaf counting as the place after the last.
        checked: std::collections::HashMap<(usize, usize), bool>,
    }
    // The leaf has depth 0, so `depth` is also the number of CAs that follow
    // below an issuer of `cur`.
    fn walk(w: &mut Walk, cur: &Cert, cur_at: usize, depth: usize, path: &mut Vec<Cert>) -> bool {
        path.push(cur.clone());
        if w.roots.iter().any(|r| r.der == cur.der) {
            return true;
        }
        let long_enough = |c: &Cert| c.path_len.is_none_or(|n| n >= depth as u64);
        if let Some(r) = w.roots.iter().find(|r| long_enough(r) && (w.signed)(cur, r)) {
            path.push((*r).clone());
            return true;
        }
        if depth < MAX_DEPTH {
            for idx in 0..w.pool.len() {
                let i = w.pool[idx];
                if w.failed[idx] <= depth + 1 || !long_enough(i) || path.iter().any(|p| p.der == i.der) {
                    continue;
                }
                let signed = match w.checked.get(&(cur_at, idx)) {
                    Some(known) => *known,
                    None => {
                        let found = (w.signed)(cur, i);
                        w.checked.insert((cur_at, idx), found);
                        found
                    }
                };
                if !signed {
                    continue;
                }
                if walk(w, i, idx, depth + 1, path) {
                    return true;
                }
                w.failed[idx] = w.failed[idx].min(depth + 1);
            }
        }
        path.pop();
        false
    }
    let pool: Vec<&Cert> = pool.iter().filter(|c| c.may_issue() && !c.unknown_rule && c.valid_at(at) && c.for_email() && c.covers(leaf)).take(MAX_POOL).collect();
    let roots: Vec<&Cert> = roots.iter().filter(|c| c.may_issue_as_root() && c.valid_at(at) && c.covers(leaf)).collect();
    let mut w = Walk { pool: &pool, roots: &roots, signed, failed: vec![usize::MAX; pool.len()], checked: std::collections::HashMap::new() };
    let mut path = Vec::new();
    walk(&mut w, leaf, pool.len(), 0, &mut path).then_some(path)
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

    #[test]
    fn only_authorities_issue_certificates() {
        use testdata::{Draft, draft};
        const WEB: &str = "1.3.6.1.5.5.7.3.1";
        let now = crate::store::now();
        let trusted = |leaf: Draft, between: Vec<Draft>, root: Draft| chains_to(&leaf.sign(), &between.into_iter().map(Draft::sign).collect::<Vec<_>>(), &[root.sign()], now);
        let root = || draft("Root", "Root").ca(None);
        let between = || draft("Stelle", "Root");
        let person = || draft("Chef", "Stelle").mail(&["chef@example.com"]);
        let mail = |leaf: Draft, between: Vec<Draft>| trusted(leaf, between, root());

        assert!(mail(draft("Chef", "Root"), vec![]));
        assert!(mail(person(), vec![between().ca(None)]));
        assert!(mail(person(), vec![between().ca(Some(0)).purpose(oids::EKU_EMAIL)]));
        assert!(mail(person(), vec![draft("Stelle", "Oberstelle").ca(None), draft("Oberstelle", "Root").ca(Some(1))]));
        // keyCertSign and cRLSign for the CA, digitalSignature for the person.
        let usage = |bits: u8| vec![asn1::BIT_STRING, 2, 0, bits];
        assert!(mail(person().with(oids::KEY_USAGE, true, usage(0x80)), vec![between().ca(None).with(oids::KEY_USAGE, true, usage(0x06))]));

        // An ordinary certificate doesn't vouch for another person.
        assert!(!mail(person(), vec![between()]));
        assert!(!mail(person(), vec![between().with(oids::BASIC_CONSTRAINTS, true, asn1::seq(&[]))]));
        // Nor one of a CA whose key may only sign data.
        assert!(!mail(person(), vec![between().ca(None).with(oids::KEY_USAGE, true, usage(0x80))]));
        // A key only for encrypting doesn't sign.
        assert!(!mail(person().with(oids::KEY_USAGE, true, usage(0x20)), vec![between().ca(None)]));
        // One CA too many below another.
        assert!(!mail(person(), vec![draft("Stelle", "Oberstelle").ca(None), draft("Oberstelle", "Root").ca(Some(0))]));
        assert!(!trusted(person(), vec![between().ca(None)], draft("Root", "Root").ca(Some(0))));
        // Made for websites.
        assert!(!mail(person(), vec![between().ca(None).purpose(WEB)]));
        assert!(!mail(person().purpose(WEB), vec![between().ca(None)]));
        // Expired, a rule nobody knows, SHA-1.
        assert!(!mail(person(), vec![Draft { until: now - 86_400, ..between().ca(None) }]));
        assert!(!mail(person().with("1.2.3.4", true, asn1::null()), vec![between().ca(None)]));
        assert!(mail(person().with("1.2.3.4", false, asn1::null()), vec![between().ca(None)]));
        assert!(!mail(Draft { sha1: true, ..person() }, vec![between().ca(None)]));

        // What the administrator added may be a root of old, or the
        // certificate of one person, who doesn't vouch for others.
        assert!(trusted(draft("Chef", "Root"), vec![], draft("Root", "Root")));
        assert!(!trusted(draft("Chef", "Anna"), vec![], draft("Anna", "Anna").mail(&["anna@example.com"])));
        let anna = draft("Anna", "Anna").mail(&["anna@example.com"]).sign();
        assert!(chains_to(&anna, &[], std::slice::from_ref(&anna), now));
    }

    #[test]
    fn a_ca_may_be_limited_to_names() {
        use testdata::{Draft, draft, name};
        let limits = |kind: u8, bases: &[Vec<u8>]| asn1::seq(&[asn1::implicit(kind, true, &bases.iter().map(|b| asn1::seq(std::slice::from_ref(b))).collect::<Vec<_>>().concat())]);
        let address = |a: &str| asn1::implicit(1, false, a.as_bytes());
        let ok = |leaf: Draft, value: Vec<u8>| {
            let (root, between) = (draft("Root", "Root").ca(None).sign(), draft("Stelle", "Root").ca(None).with(oids::NAME_CONSTRAINTS, true, value).sign());
            chains_to(&leaf.sign(), &[between], &[root], crate::store::now())
        };
        let person = |mail: &str| draft("Chef", "Stelle").mail(&[mail]);
        // Permitted: one host, everything below a domain, one address.
        let permitted = || limits(0, &[address("example.com"), address(".Firma.example"), address("eva@example.org")]);
        for good in ["chef@example.com", "Chef@post.firma.example", "eva@example.org"] {
            assert!(ok(person(good), permitted()), "{good}");
        }
        for bad in ["chef@other.example", "chef@sub.example.com", "chef@firma.example", "chef@example.org", "chef@badexample.com"] {
            assert!(!ok(person(bad), permitted()), "{bad}");
        }
        // Every address in the certificate counts.
        assert!(!ok(draft("Chef", "Stelle").mail(&["chef@example.com", "chef@other.example"]), permitted()));
        // Excluded ones, names of people, and limits on websites.
        assert!(!ok(person("chef@example.com"), limits(1, &[address("example.com")])));
        assert!(ok(person("chef@example.org"), limits(1, &[address("example.com")])));
        assert!(ok(person("chef@example.com"), limits(0, &[asn1::explicit(4, &name("CHEF"))])));
        assert!(!ok(person("chef@example.com"), limits(0, &[asn1::explicit(4, &name("Anna"))])));
        assert!(!ok(person("chef@example.com"), limits(1, &[asn1::explicit(4, &asn1::seq(&[]))])));
        assert!(ok(person("chef@example.com"), limits(0, &[asn1::implicit(2, false, b"www.example.com")])));
    }

    #[test]
    fn a_crowd_of_certificates_vouching_for_each_other_is_searched_quickly() {
        // 200 CA certificates under one name, each "signed" by every other,
        // and no root among them: the worst case for the path search.
        let at = crate::store::now();
        let ca = Cert::parse(&testdata::root_der()).unwrap();
        let pool: Vec<Cert> = (0..200u32)
            .map(|n| {
                let mut c = ca.clone();
                c.der.extend_from_slice(&n.to_be_bytes());
                c
            })
            .collect();
        let leaf = Cert::parse(&testdata::cert_der()).unwrap();
        let checks = std::cell::Cell::new(0usize);
        let found = path_with(&leaf, &pool, &[], at, &|_, _| {
            checks.set(checks.get() + 1);
            true
        });
        assert!(found.is_none());
        assert!(checks.get() <= (MAX_POOL + 1) * MAX_POOL, "{} signature checks", checks.get());
        // A real root at the far end of such a crowd is still found.
        let root = Cert::parse(&testdata::cert2_der()).unwrap();
        let checks = std::cell::Cell::new(0usize);
        let path = path_with(&leaf, &pool[..8], std::slice::from_ref(&root), at, &|c, issuer| {
            checks.set(checks.get() + 1);
            issuer.der != root.der || c.der == pool[7].der
        })
        .unwrap();
        assert_eq!(path.last().unwrap().der, root.der);
        assert!(path.len() <= MAX_DEPTH + 2 && checks.get() < 2000, "{} checks, {} long", checks.get(), path.len());
    }
}
