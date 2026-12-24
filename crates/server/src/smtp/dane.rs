//! DANE for outgoing mail (RFC 6698, 7671 and 7672): a domain can name the
//! certificates of its mail servers in the DNS (TLSA records). It signs that
//! with DNSSEC, so it holds against somebody on the way who answers in the
//! server's place or keeps the two from encrypting.
//!
//! What isn't signed says nothing about a server, and mail goes as it would
//! without all this. What can't be found out, because there is no answer or
//! one with bad signatures, is an error: the mail waits.

use std::fmt;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use hickory_resolver::proto::rr::rdata::TLSA;
use hickory_resolver::proto::rr::rdata::tlsa::{CertUsage, Matching, Selector};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use rustls::RootCertStore;
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use sha2::{Digest, Sha256, Sha512};

use crate::config::Smtp;
use crate::dnssec::{Lookups, is_local};
use crate::smime::cert::Cert;
use crate::tls;

use super::mtasts::mx_match;

/// Records used of one name. There is one for the certificate and one for
/// the next, as a rule.
const MOST_RULES: usize = 50;

/// What a mail server has to show before it gets a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Demand {
    /// Nothing. It is encrypted if the server can, with any certificate.
    Nothing,
    /// Encryption with any certificate: the domain publishes something about
    /// it, but nothing that can be checked.
    Encryption,
    /// A certificate for its name from a CA that everybody knows.
    Authority,
    /// One of the certificates that the domain publishes.
    Published(Published),
}

impl Demand {
    /// The settings for an encrypted connection to a server that has to show
    /// this.
    pub fn tls(&self) -> Arc<rustls::ClientConfig> {
        match self {
            Demand::Nothing | Demand::Encryption => tls::client_config(false),
            Demand::Authority => tls::client_config(true),
            Demand::Published(p) => {
                let p = p.clone();
                tls::client_config_with(move |chain, now| p.check(chain, now).map_err(|e| rustls::Error::General(format!("{e:#}"))))
            }
        }
    }

    /// The name that the server is asked for a certificate for (SNI).
    pub fn name<'a>(&'a self, host: &'a str) -> &'a str {
        if let Demand::Published(p) = self { &p.name } else { host }
    }
}

impl fmt::Display for Demand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Demand::Nothing => write!(f, "nothing is published, so any certificate will do"),
            Demand::Encryption => write!(f, "has to encrypt, but what is published about the certificate can't be used"),
            Demand::Authority => write!(f, "has to show a certificate for its name from a known CA"),
            Demand::Published(p) => write!(f, "has to show a certificate as published for {} ({p})", p.name),
        }
    }
}

/// What a domain publishes about the certificates of a mail server.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    /// The name that it is published for. The server is asked for that one.
    pub name: String,
    /// The names that count in a certificate if only its issuer is published.
    names: Vec<String>,
    rules: Vec<Rule>,
}

/// One TLSA record.
#[derive(Debug, Clone, PartialEq)]
struct Rule {
    /// It is about the issuer of the server's certificate (DANE-TA), and not
    /// about that itself (DANE-EE).
    issuer: bool,
    /// Only the public key counts, so the certificate can be renewed.
    key_only: bool,
    kind: Matching,
    data: Vec<u8>,
}

impl Rule {
    /// `None` for one that can't be used for mail servers (RFC 7672, 3.1.3)
    /// or makes no sense.
    fn read(r: &TLSA) -> Option<Rule> {
        let issuer = match r.cert_usage {
            CertUsage::DaneTa => true,
            CertUsage::DaneEe => false,
            _ => return None,
        };
        let key_only = match r.selector {
            Selector::Full => false,
            Selector::Spki => true,
            _ => return None,
        };
        let sound = match r.matching {
            Matching::Raw if key_only => crate::smime::asn1::parse(&r.cert_data).is_ok(),
            Matching::Raw => ParsedCertificate::try_from(&CertificateDer::from(r.cert_data.as_slice())).is_ok(),
            Matching::Sha256 => r.cert_data.len() == 32,
            Matching::Sha512 => r.cert_data.len() == 64,
            _ => false,
        };
        sound.then(|| Rule { issuer, key_only, kind: r.matching, data: r.cert_data.clone() })
    }

    fn fits(&self, cert: &CertificateDer<'_>) -> bool {
        let part = match ParsedCertificate::try_from(cert) {
            _ if !self.key_only => cert.to_vec(),
            Ok(parsed) => parsed.subject_public_key_info().to_vec(),
            Err(_) => return false,
        };
        self.data
            == match self.kind {
                Matching::Sha256 => Sha256::digest(&part).to_vec(),
                Matching::Sha512 => Sha512::digest(&part).to_vec(),
                _ => part,
            }
    }
}

impl fmt::Display for Published {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, r) in self.rules.iter().enumerate() {
            let (usage, selector, mut data) = (if r.issuer { 2 } else { 3 }, u8::from(r.key_only), r.data.iter().take(8));
            write!(f, "{}{usage} {selector} {} ", if i > 0 { ", " } else { "" }, u8::from(r.kind))?;
            data.try_for_each(|b| write!(f, "{b:02x}"))?;
            write!(f, "…")?;
        }
        Ok(())
    }
}

impl Published {
    /// Whether a server's certificates (its own first) are what is published.
    pub fn check(&self, chain: &[CertificateDer<'_>], now: UnixTime) -> Result<()> {
        let (own, others) = chain.split_first().context("the server has no certificate")?;
        // It is good for that server whatever is in it, also a name or a date
        // (RFC 7672, 3.1.1).
        if self.rules.iter().any(|r| !r.issuer && r.fits(own)) {
            return Ok(());
        }
        let mut wrong = None;
        for rule in self.rules.iter().filter(|r| r.issuer) {
            // The issuer's certificate comes along, or is in the record.
            let whole = (rule.kind == Matching::Raw && !rule.key_only).then(|| CertificateDer::from(rule.data.as_slice()));
            for issuer in others.iter().filter(|c| rule.fits(c)).chain(whole.as_ref()) {
                match self.issued(own, others, issuer, now) {
                    Ok(()) => return Ok(()),
                    Err(e) => wrong = Some(e),
                }
            }
        }
        match wrong {
            Some(e) => Err(e.context(format!("the certificate isn't as {} publishes", self.name))),
            None => bail!("the certificate isn't one that {} publishes", self.name),
        }
    }

    fn issued(&self, own: &CertificateDer<'_>, others: &[CertificateDer<'_>], issuer: &CertificateDer<'_>, now: UnixTime) -> Result<()> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(issuer.as_ref()))?;
        let parsed = ParsedCertificate::try_from(own)?;
        verify_server_cert_signed_by_trust_anchor(&parsed, &roots, others, now, tls::provider().signature_verification_algorithms.all)?;
        let named = |n: &String| ServerName::try_from(n.as_str()).is_ok_and(|n| verify_server_name(&parsed, &n).is_ok());
        // Without any DNS name in it, the common name counts.
        let by_common_name = || Cert::parse(own).is_ok_and(|c| c.dns_names.is_empty() && c.common_names().iter().any(|p| self.names.iter().any(|n| mx_match(p, n))));
        if !self.names.iter().any(named) && !by_common_name() {
            bail!("it is for another name than {}", self.names.join(" or "));
        }
        Ok(())
    }
}

/// What a mail server has to show, as the DNS says. `signed_by` are the names
/// of the domain that the mail goes to if it has signed that this is its
/// server.
pub async fn demand(lookups: &Lookups, host: &str, signed_by: &[String]) -> Result<Demand> {
    let own: Name = format!("{}.", host.trim_end_matches('.')).parse()?;
    // What is said about a server counts only if its address is signed. Where
    // that isn't, the question alone is too much for some DNS servers.
    let mut address = lookups.ask(&own, RecordType::A).await;
    if address.as_ref().is_ok_and(|a| a.records.is_empty()) {
        address = lookups.ask(&own, RecordType::AAAA).await;
    }
    let address = match address {
        // That is signed, so an address that turned up now would be made up.
        // Domains may still name a server that is long gone.
        Ok(a) if a.records.is_empty() && a.secure => bail!("it has no address"),
        Ok(a) if a.records.is_empty() => return Ok(Demand::Nothing),
        Ok(a) => a,
        // Some DNS servers hand out an address as they came by it when they
        // asked for something else, and that is without a signature. What
        // counts here is only that the name is signed and has one, and where
        // it leads.
        Err(e) => match lookups.ask(&own, RecordType::CNAME).await {
            Ok(a) if a.exists => a,
            _ => return Err(e),
        },
    };
    let bases = match address.alias {
        None if address.secure => vec![own],
        Some(_) if address.secure => vec![address.name, own],
        Some(true) => vec![own],
        _ => vec![],
    };
    for base in bases {
        let Ok(place) = base.prepend_label("_tcp").and_then(|n| n.prepend_label("_25")) else { continue };
        let found = lookups.ask(&place, RecordType::TLSA).await?;
        if !found.secure || found.records.is_empty() {
            continue;
        }
        let rules: Vec<Rule> = found.records.iter().filter_map(tlsa).filter_map(Rule::read).take(MOST_RULES).collect();
        if rules.is_empty() {
            return Ok(Demand::Encryption);
        }
        let name = base.to_ascii().trim_end_matches('.').to_ascii_lowercase();
        let names = std::iter::once(&name).chain(signed_by).map(|n| n.to_ascii_lowercase()).collect();
        return Ok(Demand::Published(Published { name, names, rules }));
    }
    Ok(Demand::Nothing)
}

fn tlsa(r: &Record) -> Option<&TLSA> {
    if let RData::TLSA(t) = &r.data { Some(t) } else { None }
}

/// Whether signatures are looked at for a domain or a mail server: not if
/// that is switched off for it or altogether, nor for local names.
pub fn covers(cfg: &Smtp, name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let excepted = |e: &String| {
        let e = e.trim_matches('.').to_ascii_lowercase();
        name == e || name.strip_suffix(&e).is_some_and(|above| above.ends_with('.'))
    };
    cfg.dane && !is_local(&name) && !cfg.dane_exceptions.iter().any(excepted)
}

#[cfg(test)]
pub(super) mod tests {
    use rcgen::{BasicConstraints, Certificate, CertificateParams, DnType, IsCa, KeyPair};

    use super::super::conn::{Conn, Stream};
    use super::*;
    use crate::dnssec::testzone::{Dns, HASHED, Kind, without_signatures};

    /// A certificate and its key.
    pub struct Made {
        pub cert: Certificate,
        pub key: KeyPair,
    }

    impl Made {
        /// Signed by another one, or by itself.
        pub fn new(by: Option<&Made>, names: &[&str], change: impl Fn(&mut CertificateParams)) -> Made {
            let mut p = CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).unwrap();
            change(&mut p);
            let key = KeyPair::generate().unwrap();
            let cert = match by {
                Some(ca) => p.signed_by(&key, &ca.cert, &ca.key),
                None => p.self_signed(&key),
            };
            Made { cert: cert.unwrap(), key }
        }

        /// A TLSA record about it.
        pub fn record(&self, usage: u8, selector: u8, kind: u8) -> String {
            let part = if selector == 1 { self.key.public_key_der() } else { self.cert.der().to_vec() };
            let data = match kind {
                1 => Sha256::digest(&part).to_vec(),
                2 => Sha512::digest(&part).to_vec(),
                _ => part,
            };
            format!("{usage} {selector} {kind} {}", data.iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
    }

    fn ca(name: &'static str) -> impl Fn(&mut CertificateParams) {
        move |p| {
            p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            p.distinguished_name.push(DnType::CommonName, name);
        }
    }

    pub fn published(names: &[&str], records: &[String]) -> Published {
        let rule = |r: &String| Rule::read(tlsa(&Record::from_rdata(Name::root(), 1, RData::try_from_str(RecordType::TLSA, r).unwrap())).unwrap()).unwrap();
        Published { name: names[0].into(), names: names.iter().map(|n| n.to_string()).collect(), rules: records.iter().map(rule).collect() }
    }

    /// Which certificates pass for what is published.
    #[test]
    fn certificates() {
        let now = UnixTime::now();
        let nothing = |_: &mut CertificateParams| {};
        let root = Made::new(None, &[], ca("Root"));
        let middle = Made::new(Some(&root), &[], ca("Middle"));
        let own = Made::new(Some(&middle), &["mx.example.org"], nothing);
        let passes = |names: &[&str], records: &[String], chain: &[&Made]| {
            let chain: Vec<CertificateDer> = chain.iter().map(|m| m.cert.der().clone()).collect();
            published(names, records).check(&chain, now).is_ok()
        };
        let mx = ["mx.example.org"];
        let full = [&own, &middle, &root];
        for (selector, kind) in [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2)] {
            // The server's own certificate, or one that has issued it.
            assert!(passes(&mx, &[own.record(3, selector, kind)], &full), "3 {selector} {kind}");
            assert!(passes(&mx, &[middle.record(2, selector, kind)], &full), "2 {selector} {kind}");
            assert!(passes(&mx, &[root.record(2, selector, kind)], &full), "2 {selector} {kind}");
            // Not one for the other.
            assert!(!passes(&mx, &[own.record(2, selector, kind)], &full), "2 {selector} {kind}");
            assert!(!passes(&mx, &[middle.record(3, selector, kind)], &full), "3 {selector} {kind}");
        }
        assert!(!passes(&mx, &[own.record(3, 1, 1)], &[]));
        // Who has issued their own certificate is no issuer.
        let alone = Made::new(None, &mx, nothing);
        assert!(!passes(&mx, &[alone.record(2, 1, 1)], &[&alone]) && passes(&mx, &[alone.record(3, 1, 1)], &[&alone]));
        // One of several is enough.
        let next = Made::new(None, &["mx.example.org"], nothing);
        assert!(passes(&mx, &[next.record(3, 1, 1), own.record(3, 1, 1)], &full));
        assert!(!passes(&mx, &[next.record(3, 1, 1), next.record(2, 0, 1)], &full));
        // The issuer has to come along, unless it's published as a whole.
        assert!(!passes(&mx, &[root.record(2, 1, 1)], &[&own, &middle]));
        assert!(passes(&mx, &[root.record(2, 0, 0)], &[&own, &middle]));
        assert!(!passes(&mx, &[root.record(2, 0, 0)], &[&own]));

        // Anybody can send the right issuer's certificate along with their own.
        let fake_root = Made::new(None, &[], ca("Root"));
        let fake_middle = Made::new(Some(&fake_root), &[], ca("Middle"));
        for by in [None, Some(&fake_middle), Some(&own)] {
            let fake = Made::new(by, &["mx.example.org"], nothing);
            for chain in [vec![&fake, &middle, &root], vec![&fake, &own, &middle, &root], vec![&fake, &fake_middle, &middle, &root]] {
                for record in [middle.record(2, 1, 1), root.record(2, 0, 0), root.record(2, 0, 1), own.record(3, 1, 1)] {
                    assert!(!passes(&mx, &[record], &chain));
                }
            }
        }

        // If only the issuer is published, the name counts and the date.
        let both = ["mx.example.org", "example.org"];
        let issued = |names: &[&str], change: &dyn Fn(&mut CertificateParams)| Made::new(Some(&middle), names, change);
        let common = |name: &'static str| move |p: &mut CertificateParams| p.distinguished_name.push(DnType::CommonName, name);
        let old = |p: &mut CertificateParams| p.not_after = rcgen::date_time_ymd(2024, 1, 1);
        for (own, right) in [
            (issued(&["mx.example.org"], &nothing), true),
            (issued(&["other.org", "example.org"], &nothing), true),
            (issued(&["*.example.org"], &nothing), true),
            (issued(&["*.org"], &nothing), false),
            (issued(&["*.mx.example.org"], &nothing), false),
            (issued(&["other.org"], &nothing), false),
            (issued(&["other.org"], &common("mx.example.org")), false),
            (issued(&[], &common("mx.example.org")), true),
            (issued(&[], &common("*.example.org")), true),
            (issued(&[], &common("other.org")), false),
            (issued(&[], &nothing), false),
            (issued(&["mx.example.org"], &old), false),
        ] {
            let what = Cert::parse(own.cert.der()).unwrap();
            assert_eq!(passes(&both, &[middle.record(2, 1, 1)], &[&own, &middle]), right, "{:?} {}", what.dns_names, what.subject);
            assert!(passes(&both, &[own.record(3, 1, 1)], &[&own, &middle]));
        }
        assert!(!passes(&mx, &[middle.record(2, 1, 1)], &[&issued(&["example.org"], &nothing), &middle]));
    }

    /// Records that can't be used don't count.
    #[test]
    fn records() {
        let own = Made::new(None, &["mx.example.org"], |_| {});
        let hash = "ab".repeat(32);
        let long = "ab".repeat(64);
        for (record, counts) in [
            (own.record(3, 1, 1), true),
            (own.record(2, 0, 0), true),
            (own.record(3, 1, 0), true),
            (format!("3 1 2 {long}"), true),
            // Meant for the CAs that browsers know.
            (own.record(0, 0, 1), false),
            (own.record(1, 1, 1), false),
            // Not what it says it is.
            (format!("3 1 2 {hash}"), false),
            (format!("3 1 1 {long}"), false),
            (format!("3 0 0 {hash}"), false),
            (format!("3 1 0 {hash}"), false),
            // Not known.
            (format!("4 1 1 {hash}"), false),
            (format!("3 2 1 {hash}"), false),
            (format!("3 1 3 {hash}"), false),
        ] {
            let r = Record::from_rdata(Name::root(), 1, RData::try_from_str(RecordType::TLSA, &record).unwrap());
            assert_eq!(tlsa(&r).and_then(Rule::read).is_some(), counts, "{record}");
        }
    }

    /// What a mail server has to show, by what the DNS says about it.
    #[tokio::test]
    async fn demands() {
        let (one, two) = ("ab".repeat(32), "cd".repeat(32));
        let zone = format!(
            "mx A 192.0.2.1
            _25._tcp.mx TLSA 3 1 1 {one}
            six AAAA 2001:db8::1
            _25._tcp.six TLSA 3 1 1 {one}
            none A 192.0.2.1
            ca A 192.0.2.1
            _25._tcp.ca TLSA 1 1 1 {one}
            mixed A 192.0.2.1
            _25._tcp.mixed TLSA 0 0 1 {one}
            _25._tcp.mixed TLSA 3 1 1 {two}
            alias CNAME mx.signed.tld.
            _25._tcp.alias TLSA 3 1 1 {two}
            own CNAME none.signed.tld.
            _25._tcp.own TLSA 3 1 1 {two}
            bare CNAME none.signed.tld.
            out CNAME mx.plain.tld.
            _25._tcp.out TLSA 3 1 1 {two}
            led A 192.0.2.1
            _25._tcp.led CNAME _dane.signed.tld.
            _dane TLSA 3 1 1 {two}
            astray A 192.0.2.1
            _25._tcp.astray CNAME _25._tcp.mx.plain.tld.
            nowhere TXT x
            gone CNAME missing.signed.tld."
        );
        let plain = format!("mx A 192.0.2.9\n_25._tcp.mx TLSA 3 1 1 {one}\nin CNAME mx.signed.tld.\n_25._tcp.in TLSA 3 1 1 {two}");
        let dns = Dns::new(&[
            (".", Kind::Nsec, ""),
            ("tld.", HASHED, ""),
            ("signed.tld.", Kind::Nsec, &zone),
            ("plain.tld.", Kind::Unsigned, &plain),
            ("late.tld.", Kind::Expired, &plain.replace("signed", "late")),
        ]);
        let lookups = dns.lookups().await;
        let signed_by = ["Signed.tld".to_string()];
        let shown = async |host: &str| match demand(&lookups, host, &signed_by).await {
            Ok(Demand::Published(p)) => format!("{} {}", p.names.join(" "), p.rules.iter().map(|r| format!("{:02x}", r.data[0])).collect::<String>()),
            Ok(d) => format!("{d:?}"),
            Err(_) => "unknown".into(),
        };
        let expected = [
            ("mx.signed.tld", "mx.signed.tld signed.tld ab"),
            ("MX.signed.tld.", "mx.signed.tld signed.tld ab"),
            ("six.signed.tld", "six.signed.tld signed.tld ab"),
            ("none.signed.tld", "Nothing"),
            // Signed is also that there is no such server.
            ("nowhere.signed.tld", "unknown"),
            ("missing.signed.tld", "unknown"),
            ("gone.signed.tld", "unknown"),
            ("_dane.signed.tld", "unknown"),
            ("missing.plain.tld", "Nothing"),
            // Something is published, so it can encrypt at least.
            ("ca.signed.tld", "Encryption"),
            ("mixed.signed.tld", "mixed.signed.tld signed.tld cd"),
            // Where an alias leads comes first, then the alias itself.
            ("alias.signed.tld", "mx.signed.tld signed.tld ab"),
            ("own.signed.tld", "own.signed.tld signed.tld cd"),
            ("bare.signed.tld", "Nothing"),
            ("out.signed.tld", "out.signed.tld signed.tld cd"),
            ("led.signed.tld", "led.signed.tld signed.tld cd"),
            // What isn't signed doesn't count.
            ("astray.signed.tld", "Nothing"),
            ("mx.plain.tld", "Nothing"),
            ("in.plain.tld", "Nothing"),
            // This can't be told from an answer that somebody has changed.
            ("mx.late.tld", "unknown"),
        ];
        for (host, expected) in expected {
            assert_eq!(shown(host).await, expected, "{host}");
        }
        // The DNS server gives out addresses without their signatures, but
        // still tells where a name leads.
        let without = |kinds: &'static [RecordType]| {
            dns.lie(move |_, asked, m| {
                if kinds.contains(&asked.query_type()) {
                    without_signatures(m);
                }
            });
        };
        without(&[RecordType::A, RecordType::AAAA]);
        for (host, expected) in expected {
            assert_eq!(shown(host).await, expected, "{host} without a signed address");
        }
        // An address for a server that there isn't.
        dns.lie(|_, asked, m| {
            if asked.query_type() == RecordType::A {
                m.metadata.response_code = hickory_resolver::proto::op::ResponseCode::NoError;
                m.authorities.clear();
                m.answers = vec![Record::from_rdata(asked.name().clone(), 60, RData::A(std::net::Ipv4Addr::new(192, 0, 2, 66).into()))];
            }
        });
        for (host, expected) in expected {
            assert_eq!(shown(host).await, expected, "{host} with a wrong address");
        }
        without(&[RecordType::A, RecordType::AAAA, RecordType::CNAME]);
        assert_eq!(shown("alias.signed.tld").await, "unknown");
        assert_eq!(shown("mx.signed.tld").await, "unknown");
        assert_eq!(shown("mx.plain.tld").await, "Nothing");
        // Somebody hides what is published.
        for lie in 0..3 {
            dns.lie(move |dns, query, m| {
                if query.query_type() == RecordType::TLSA {
                    m.answers.clear();
                    match lie {
                        0 => {}
                        1 => m.metadata.response_code = hickory_resolver::proto::op::ResponseCode::ServFail,
                        _ => m.authorities = dns.reply("nowhere.signed.tld.", RecordType::A).authorities,
                    }
                }
            });
            assert_eq!(shown("mx.signed.tld").await, "unknown", "{lie}");
            assert_eq!(shown("mx.plain.tld").await, "Nothing", "{lie}");
        }
    }

    /// Certificates of real servers: web sites have TLSA records as well.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn live_certificates() {
        let hosts = "bugs.debian.org dane.sys4.de dougbarton.us fedoraproject.org freebsd.org getdnsapi.net good.dane.verisignlabs.com \
                     bad-hash.dane.verisignlabs.com bad-params.dane.verisignlabs.com bad-sig.dane.verisignlabs.com internet.nl lists.debian.org \
                     mail.sys4.de mailbox.org nlnetlabs.nl posteo.de ripe.net rob.sh torproject.org www.afnic.fr www.bsi.bund.de www.cloudns.net \
                     www.debian.org www.freebsd.org www.huque.com www.ietf.org www.internet.nl www.nlnetlabs.nl www.sidn.nl www.statdns.net www.torproject.org";
        let lookups = crate::dnssec::live::dnssec().open().await.unwrap();
        let mut good = 0;
        for host in hosts.split_whitespace() {
            let rules: Vec<Rule> = match lookups.ask(&format!("_443._tcp.{host}.").parse().unwrap(), RecordType::TLSA).await {
                Ok(found) if found.secure => found.records.iter().filter_map(tlsa).filter_map(Rule::read).collect(),
                Ok(_) => vec![],
                Err(e) => {
                    println!("{host}: {e:#}");
                    continue;
                }
            };
            if rules.is_empty() {
                println!("{host}: nothing published");
                continue;
            }
            let demand = Demand::Published(Published { name: host.into(), names: vec![host.into()], rules });
            let connect = async {
                let tcp = tokio::net::TcpStream::connect((host, 443)).await?;
                Conn::new(Stream::Plain(tcp)).connect_tls(demand.tls(), host).await
            };
            let got = tokio::time::timeout(std::time::Duration::from_secs(20), connect).await;
            println!("{host} {demand}: {got:?}");
            good += usize::from(matches!(got, Ok(Ok(_))));
        }
        assert!(good > 5);
    }

    #[test]
    fn exceptions() {
        let mut cfg = Smtp { dane: true, dane_exceptions: vec!["Split.org".into(), ".mx.example.org.".into()], ..Default::default() };
        for (name, covered) in [("example.org", true), ("split.org", false), ("SPLIT.org.", false), ("mx.split.org", false), ("nosplit.org", true), ("a.mx.example.org", false), ("mx.lan", false), ("10.0.0.5", false)] {
            assert_eq!(covers(&cfg, name), covered, "{name}");
        }
        cfg.dane = false;
        assert!(!covers(&cfg, "example.org"));
    }
}
