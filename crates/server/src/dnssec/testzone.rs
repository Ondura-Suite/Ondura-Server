//! A small DNS of its own for tests: zones from the root down, signed or not,
//! and a server that answers for all of them as the one of a provider does.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hickory_resolver::config::{NameServerConfig, ResolverOpts};
use hickory_resolver::proto::dnssec::crypto::EcdsaSigningKey;
use hickory_resolver::proto::dnssec::rdata::{DNSKEY, DNSSECRData, DS, NSEC, NSEC3, RRSIG, SigInput};
use hickory_resolver::proto::dnssec::{Algorithm, DigestType, DnssecSigner, Nsec3HashAlgorithm, SigningKey, TBS, TrustAnchors};
use hickory_resolver::proto::op::{Message, OpCode, Query, ResponseCode};
use hickory_resolver::proto::rr::rdata::{CNAME, MX, NS, NULL, SOA};
use hickory_resolver::proto::rr::{DNSClass, Name, RData, Record, RecordType, SerialNumber};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

use super::{Dnssec, Lookups, Times};

const TTL: u32 = 300;

pub fn name(n: &str) -> Name {
    Name::from_ascii(n).expect("a name")
}

/// How a zone proves that something isn't there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Unsigned,
    Nsec,
    Nsec3 { rounds: u16, opt_out: bool },
    /// Signed, but some time ago.
    Expired,
    /// Signed, but the zone above doesn't know about it.
    Island,
    /// Not signed, and only known in the local network: the zone above says
    /// that it isn't there.
    Local,
    /// Signed in a way that nobody here knows.
    Strange,
}

pub const HASHED: Kind = Kind::Nsec3 { rounds: 0, opt_out: false };

struct Zone {
    origin: Name,
    kind: Kind,
    signer: Option<DnssecSigner>,
    records: BTreeMap<Name, BTreeMap<RecordType, Vec<Record>>>,
}

type Lie = Box<dyn Fn(&Dns, &Asked, &mut Message) + Send + Sync>;

/// What a server is asked.
pub struct Asked {
    pub query: Query,
    /// Whether signatures are wanted.
    pub signed: bool,
}

impl std::ops::Deref for Asked {
    type Target = Query;

    fn deref(&self) -> &Query {
        &self.query
    }
}

/// The whole DNS.
pub struct Dns {
    zones: Arc<Vec<Zone>>,
    lie: RwLock<Option<Lie>>,
}

impl Dns {
    /// Zones with their records, a line each: `name type data`. Names without
    /// a dot at the end are below the zone, `@` is the zone itself.
    pub fn new(zones: &[(&str, Kind, &str)]) -> Arc<Dns> {
        let mut all: Vec<Zone> = zones.iter().map(|(origin, kind, text)| Zone::new(name(origin), *kind, text)).collect();
        // Each zone is delegated from the one above it.
        for i in 0..all.len() {
            let origin = all[i].origin.clone();
            let ds = all[i].signer.as_ref().filter(|_| all[i].kind != Kind::Island).map(|s| {
                let ds = DS::from_key(&s.key().to_public_key().unwrap(), &origin, DigestType::SHA256).unwrap();
                if all[i].kind == Kind::Strange { DS::new(ds.key_tag(), Algorithm::Unknown(16), ds.digest_type(), ds.digest().to_vec()) } else { ds }
            });
            if all[i].kind == Kind::Local {
                continue;
            }
            let Some(above) = all.iter_mut().filter(|z| z.origin != origin && z.origin.zone_of(&origin)).max_by_key(|z| z.origin.num_labels()) else { continue };
            above.add(&origin, RData::NS(NS(name("ns.").append_domain(&origin).unwrap())));
            if let Some(ds) = ds {
                above.add(&origin, RData::DNSSEC(DNSSECRData::DS(ds)));
            }
        }
        Arc::new(Dns { zones: Arc::new(all), lie: Default::default() })
    }

    /// The same zones, for a server with lies of its own.
    pub fn twin(&self) -> Arc<Dns> {
        Arc::new(Dns { zones: self.zones.clone(), lie: Default::default() })
    }

    /// Changes every reply from now on.
    pub fn lie(&self, lie: impl Fn(&Dns, &Asked, &mut Message) + Send + Sync + 'static) {
        *self.lie.write().unwrap() = Some(Box::new(lie));
    }

    pub fn anchors(&self) -> Arc<TrustAnchors> {
        let mut anchors = TrustAnchors::empty();
        let root = self.zones.iter().find(|z| z.origin.is_root()).and_then(|z| z.signer.as_ref()).expect("a signed root");
        anchors.insert(&root.key().to_public_key().unwrap());
        Arc::new(anchors)
    }

    /// The honest reply to a question.
    pub fn reply(&self, asked: &str, kind: RecordType) -> Message {
        let mut m = Message::response(0, OpCode::Query);
        self.fill(&mut m, name(asked), kind);
        m
    }

    fn fill(&self, m: &mut Message, asked: Name, kind: RecordType) {
        let mut at = asked;
        for _ in 0..8 {
            let within = |z: &&Zone| z.origin.zone_of(&at) && !(kind == RecordType::DS && z.origin == at && !at.is_root());
            let zone = self.zones.iter().filter(within).max_by_key(|z| z.origin.num_labels()).expect("a zone");
            if let Some((owner, target)) = zone.tree(&at) {
                let to = Name::from_labels(at.iter().take(at.iter().len() - owner.iter().len())).unwrap().append_domain(&target).unwrap();
                m.add_answers(zone.set(&owner, RecordType::DNAME, &owner));
                m.add_answer(Record::from_rdata(at, TTL, RData::CNAME(CNAME(to.clone()))));
                at = to;
                continue;
            }
            let star = zone.closest(&at).prepend_label("*").unwrap();
            let expanded = !zone.exists(&at);
            let node = if expanded { star.clone() } else { at.clone() };
            let types = zone.records.get(&node);
            if expanded && types.is_none() {
                m.metadata.response_code = ResponseCode::NXDomain;
                m.add_authorities(zone.set(&zone.origin, RecordType::SOA, &zone.origin));
                m.add_authorities(zone.denial(&at, true));
                return;
            }
            let has = |k: RecordType| types.is_some_and(|t| t.contains_key(&k));
            if has(kind) || has(RecordType::CNAME) {
                if expanded {
                    m.add_authorities(zone.denial(&at, false));
                }
                if has(kind) {
                    m.add_answers(zone.set(&node, kind, &at));
                    return;
                }
                let alias = zone.set(&node, RecordType::CNAME, &at);
                let to = alias.iter().find_map(|r| if let RData::CNAME(c) = &r.data { Some(c.0.clone()) } else { None }).unwrap();
                m.add_answers(alias);
                at = to;
                continue;
            }
            m.add_authorities(zone.set(&zone.origin, RecordType::SOA, &zone.origin));
            m.add_authorities(zone.denial(&at, true));
            return;
        }
    }

    /// What has to come out for a question, as the tests write it, and
    /// whether it is signed.
    pub fn truth(&self, asked: &str, kind: RecordType) -> (String, bool) {
        let mut m = self.reply(asked, kind);
        let mut at = name(asked);
        let mut signed = true;
        for _ in 0..8 {
            let zone = self.zones.iter().filter(|z| z.origin.zone_of(&at)).max_by_key(|z| z.origin.num_labels()).unwrap();
            // Below an unsigned zone nothing counts as signed.
            let below = self.zones.iter().any(|z| z.origin.zone_of(&zone.origin) && matches!(z.kind, Kind::Unsigned | Kind::Local | Kind::Island | Kind::Strange));
            // Where unsigned parts are left out, any name could be one.
            let here = !below && (!matches!(zone.kind, Kind::Nsec3 { opt_out: true, .. }) || zone.exists(&at) || zone.tree(&at).is_some());
            signed &= here;
            let of = |k: RecordType| m.answers.iter().find(|r| r.name == at && r.record_type() == k).map(|r| r.data.clone());
            let how = if signed { "signed" } else { "open" };
            let what = match (of(kind).filter(|_| kind != RecordType::CNAME), of(RecordType::CNAME)) {
                (Some(data), _) => data.to_string(),
                (None, Some(RData::CNAME(to))) => {
                    at = to.0;
                    // This reply ends with the first alias.
                    if kind == RecordType::CNAME {
                        m = self.reply(&at.to_string(), kind);
                    }
                    continue;
                }
                _ if m.metadata.response_code == ResponseCode::NXDomain => "no such name".into(),
                // What is asked for then is where there is an address.
                _ if here && kind == RecordType::CNAME && ![RecordType::A, RecordType::AAAA].iter().any(|k| self.has(&at, *k)) => "no such name".into(),
                _ => "nothing".into(),
            };
            return (format!("{how} {what}"), signed);
        }
        ("refused".into(), signed)
    }

    fn has(&self, at: &Name, kind: RecordType) -> bool {
        self.reply(&at.to_string(), kind).answers.iter().any(|r| r.name == *at && r.record_type() == kind)
    }

    /// Everything that is there, with its signature.
    pub fn sets(&self) -> Vec<Vec<Record>> {
        self.zones.iter().flat_map(|z| z.records.iter().flat_map(move |(owner, types)| types.keys().map(move |k| z.set(owner, *k, owner)))).collect()
    }

    /// All that the zones have signed about a name and those above it, and
    /// about the wildcards there: what is there and what isn't.
    pub fn proofs(&self, about: &Name) -> Vec<Vec<Record>> {
        let mut all = Vec::new();
        for zone in self.zones.iter().filter(|z| z.signer.is_some() && z.origin.zone_of(about)) {
            let above = (zone.origin.iter().len()..=about.iter().len()).map(|n| about.trim_to(n));
            let names = above.flat_map(|n| [n.prepend_label("*").unwrap(), n]);
            let proofs: BTreeSet<Record> = names.map(|n| zone.proof(&n)).collect();
            all.extend(proofs.into_iter().map(|r| zone.sign(&r.name.clone(), vec![r.clone()], &r.name)));
        }
        all
    }

    fn respond(&self, request: &[u8], limit: usize) -> Option<Vec<u8>> {
        let request = Message::from_vec(request).ok()?;
        let signed = request.edns.as_ref().is_some_and(|e| e.flags().dnssec_ok);
        let asked = Asked { query: request.queries.first()?.clone(), signed };
        let mut m = Message::response(request.metadata.id, OpCode::Query);
        m.metadata.recursion_desired = true;
        m.metadata.recursion_available = true;
        m.add_query(asked.query.clone());
        self.fill(&mut m, asked.name().clone(), asked.query_type());
        if !signed {
            without_signatures(&mut m);
        }
        if let Some(lie) = &*self.lie.read().unwrap() {
            lie(self, &asked, &mut m);
        }
        let bytes = m.to_vec().ok()?;
        if bytes.len() <= limit { Some(bytes) } else { m.truncate().to_vec().ok() }
    }

    /// Answers on a port of this machine as long as the test runs.
    pub async fn serve(self: &Arc<Self>) -> NameServerConfig {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (tcp, udp) = loop {
            let tcp = TcpListener::bind((ip, 0)).await.unwrap();
            if let Ok(udp) = UdpSocket::bind(tcp.local_addr().unwrap()).await {
                break (tcp, udp);
            }
        };
        let mut server = NameServerConfig::udp_and_tcp(ip);
        server.connections.iter_mut().for_each(|c| c.port = tcp.local_addr().unwrap().port());
        let dns = self.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; 4096];
            while let Ok((n, from)) = udp.recv_from(&mut buf).await {
                if let Some(reply) = dns.respond(&buf[..n], 1232) {
                    let _ = udp.send_to(&reply, from).await;
                }
            }
        });
        let dns = self.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = tcp.accept().await {
                let dns = dns.clone();
                tokio::spawn(async move {
                    while let Ok(n) = stream.read_u16().await {
                        let mut request = vec![0; n.into()];
                        stream.read_exact(&mut request).await.ok()?;
                        let reply = dns.respond(&request, 65_000)?;
                        stream.write_all(&[&(reply.len() as u16).to_be_bytes()[..], &reply].concat()).await.ok()?;
                    }
                    Some(())
                });
            }
        });
        server
    }

    /// The server is also the one of every zone itself.
    pub async fn lookups(self: &Arc<Self>) -> Lookups {
        let server = self.serve().await;
        let lookups = Lookups::new(vec![server.clone()], options(), self.anchors()).unwrap();
        lookups.and_at_first_hand(Arc::new(move |_| Some(server.clone())))
    }

    /// The same for a whole program: it finds these servers in its settings.
    /// There have to be `tld.`, which is signed, and `plain.tld.`, which isn't.
    pub fn found_at(self: &Arc<Self>, servers: Vec<NameServerConfig>, times: Times) -> Dnssec {
        Dnssec {
            source: Box::new(move || Ok((servers.clone(), options()))),
            reach: Arc::new(|_| None),
            anchors: self.anchors(),
            signed: (name("tld."), RecordType::SOA),
            unsigned: (name("plain.tld."), RecordType::MX),
            times,
            state: Default::default(),
        }
    }
}

/// Drops everything from a reply that has to do with signatures.
pub fn without_signatures(m: &mut Message) {
    for part in [&mut m.answers, &mut m.authorities] {
        part.retain(|r| !matches!(r.record_type(), RecordType::RRSIG | RecordType::NSEC | RecordType::NSEC3 | RecordType::DNSKEY | RecordType::DS));
    }
}

/// Tried again as soon as a look-up has failed, and given up soon after.
pub const QUICK: Times = Times {
    keep: Duration::from_secs(60),
    soon: Duration::ZERO,
    later: Duration::ZERO,
    patience: Duration::from_millis(500),
    longest: Duration::from_secs(3),
};

/// A server that doesn't answer isn't waited for that long in tests.
pub fn options() -> ResolverOpts {
    let mut o = ResolverOpts::default();
    o.timeout = Duration::from_millis(500);
    o.attempts = 1;
    o
}

impl Zone {
    fn new(origin: Name, kind: Kind, text: &str) -> Zone {
        let signer = (!matches!(kind, Kind::Unsigned | Kind::Local)).then(|| {
            let der = EcdsaSigningKey::generate_pkcs8(Algorithm::ECDSAP256SHA256).unwrap();
            let key = EcdsaSigningKey::from_pkcs8(&der, Algorithm::ECDSAP256SHA256).unwrap();
            let dnskey = DNSKEY::from_key(&key.to_public_key().unwrap());
            DnssecSigner::new(dnskey, Box::new(key), origin.clone(), Duration::from_secs(3600))
        });
        let mut zone = Zone { origin: origin.clone(), kind, signer, records: BTreeMap::new() };
        let ns = name("ns.").append_domain(&origin).unwrap();
        zone.add(&origin, RData::SOA(SOA::new(ns.clone(), ns.clone(), 1, 3600, 600, 86_400, TTL)));
        zone.add(&origin, RData::NS(NS(ns.clone())));
        zone.add(&ns, RData::A(Ipv4Addr::new(198, 51, 100, 53).into()));
        if let Some(key) = zone.signer.as_ref().map(|s| s.to_dnskey()) {
            zone.add(&origin, RData::DNSSEC(DNSSECRData::DNSKEY(key)));
        }
        let full = |n: &str| if n == "@" { origin.clone() } else { Name::parse(n, Some(&origin)).unwrap() };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let (owner, rest) = line.split_once(' ').unwrap();
            let (kind, data) = rest.trim().split_once(' ').unwrap();
            let data = match kind {
                // Not known to hickory: the target as it is on the wire.
                "DNAME" => {
                    let wire = full(data).iter().flat_map(|l| [&[l.len() as u8][..], l].concat()).chain([0]).collect::<Vec<u8>>();
                    RData::Unknown { code: RecordType::DNAME, rdata: NULL::with(wire) }
                }
                // Capital letters stay as they are here.
                "MX" => {
                    let (preference, host) = data.split_once(' ').unwrap();
                    RData::MX(MX::new(preference.parse().unwrap(), name(host)))
                }
                _ => RData::try_from_str(kind.parse().unwrap(), data).unwrap(),
            };
            zone.add(&full(owner), data);
        }
        zone
    }

    fn add(&mut self, owner: &Name, data: RData) {
        self.records.entry(owner.clone()).or_default().entry(data.record_type()).or_default().push(Record::from_rdata(owner.clone(), TTL, data));
    }

    /// The alias for a whole tree that a name is in.
    fn tree(&self, at: &Name) -> Option<(Name, Name)> {
        self.records.iter().filter(|(owner, _)| *owner != at && owner.zone_of(at)).find_map(|(owner, types)| {
            let RData::Unknown { rdata, .. } = &types.get(&RecordType::DNAME)?.first()?.data else { return None };
            let mut labels = Vec::new();
            let mut wire = rdata.anything.as_slice();
            while let Some((&n, rest)) = wire.split_first().filter(|(n, _)| **n > 0) {
                labels.push(rest[..n as usize].to_vec());
                wire = &rest[n as usize..];
            }
            Some((owner.clone(), Name::from_labels(labels.iter().map(|l| l.as_slice())).unwrap()))
        })
    }

    /// Whether a name is there, with records or only above others.
    fn exists(&self, at: &Name) -> bool {
        self.records.keys().any(|owner| at.zone_of(owner))
    }

    /// The name itself or the next one above it that is there.
    fn closest(&self, at: &Name) -> Name {
        let mut closest = at.clone();
        while !self.exists(&closest) {
            closest = closest.base_name();
        }
        closest
    }

    /// Records with their signature, under the name that was asked for.
    fn set(&self, owner: &Name, kind: RecordType, shown: &Name) -> Vec<Record> {
        let records = self.records.get(owner).and_then(|t| t.get(&kind)).cloned().unwrap_or_default();
        self.sign(owner, records, shown)
    }

    fn sign(&self, owner: &Name, mut records: Vec<Record>, shown: &Name) -> Vec<Record> {
        // Whom a part is handed on to isn't for this zone to sign.
        let handed_on = |r: &Record| r.record_type() == RecordType::NS && r.name != self.origin;
        if let Some(signer) = self.signer.as_ref().filter(|_| !records.is_empty() && !records.iter().any(handed_on)) {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as u32;
            let end = if self.kind == Kind::Expired { now - 60 } else { now + 3600 };
            let input = SigInput {
                type_covered: records[0].record_type(),
                algorithm: signer.key().algorithm(),
                num_labels: owner.num_labels(),
                original_ttl: TTL,
                sig_expiration: SerialNumber::new(end),
                sig_inception: SerialNumber::new(now - 86_400),
                key_tag: signer.calculate_key_tag().unwrap(),
                signer_name: self.origin.clone(),
            };
            // Signed is the form with small letters (RFC 4034, 6.2).
            let small = |r: &Record| match &r.data {
                RData::MX(mx) => Record::from_rdata(owner.clone(), TTL, RData::MX(MX::new(mx.preference, mx.exchange.to_lowercase()))),
                _ => r.clone(),
            };
            let tbs = TBS::from_input(owner, DNSClass::IN, &input, records.iter().map(small).collect::<Vec<_>>().iter()).unwrap();
            let signature = signer.sign(&tbs).unwrap();
            records.push(Record::from_rdata(owner.clone(), TTL, RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(input, signature)))));
        }
        records.iter_mut().for_each(|r| r.name = shown.clone());
        records
    }

    /// The proof that a name isn't there, or (`all`) that it hasn't what was
    /// asked for and no wildcard has it either.
    fn denial(&self, at: &Name, all: bool) -> Vec<Record> {
        if self.signer.is_none() {
            return vec![];
        }
        // The nearest name above that has a record of its own: unsigned parts
        // may be left out.
        let mut closest = self.closest(at);
        if let Kind::Nsec3 { .. } = self.kind {
            let chain = self.chain();
            while !chain.values().any(|n| *n == closest) {
                closest = closest.base_name();
            }
        }
        let star = closest.prepend_label("*").unwrap();
        let next = at.trim_to(closest.iter().len() + 1);
        let there = closest == *at;
        let names = match self.kind {
            Kind::Nsec3 { .. } if there => vec![closest],
            Kind::Nsec3 { .. } if all && self.exists(at) => vec![closest, next],
            Kind::Nsec3 { .. } if all => vec![closest, next, star],
            Kind::Nsec3 { .. } => vec![next],
            _ if there || !all => vec![at.clone()],
            _ => vec![at.clone(), star],
        };
        let proofs: BTreeSet<Record> = names.iter().map(|n| self.proof(n)).collect();
        proofs.into_iter().flat_map(|r| self.sign(&r.name.clone(), vec![r.clone()], &r.name)).collect()
    }

    fn hash(&self, n: &Name) -> Vec<u8> {
        let Kind::Nsec3 { rounds, .. } = self.kind else { panic!("no hashes here") };
        Nsec3HashAlgorithm::SHA1.hash(&[], n, rounds).unwrap().as_ref().to_vec()
    }

    /// The names that there are, in the order of their hashes.
    fn chain(&self) -> BTreeMap<Vec<u8>, Name> {
        let mut hashed = BTreeMap::new();
        for (owner, t) in &self.records {
            if matches!(self.kind, Kind::Nsec3 { opt_out: true, .. }) && *owner != self.origin && t.contains_key(&RecordType::NS) && !t.contains_key(&RecordType::DS) {
                continue;
            }
            let mut n = owner.clone();
            while self.origin.zone_of(&n) {
                hashed.insert(self.hash(&n), n.clone());
                if n == self.origin {
                    break;
                }
                n = n.base_name();
            }
        }
        hashed
    }

    /// The record that says what there is at a name, or what comes before and
    /// after it.
    fn proof(&self, at: &Name) -> Record {
        let types = |n: &Name| {
            let own: Vec<RecordType> = self.records.get(n).map(|t| t.keys().copied().collect()).unwrap_or_default();
            let sealed = own.iter().any(|t| *t != RecordType::NS);
            own.into_iter().chain(sealed.then_some(RecordType::RRSIG))
        };
        let Kind::Nsec3 { rounds, opt_out } = self.kind else {
            let owners: Vec<&Name> = self.records.keys().collect();
            let i = owners.iter().rposition(|o| *o <= at).unwrap();
            let next = owners[(i + 1) % owners.len()].clone();
            return Record::from_rdata(owners[i].clone(), TTL, RData::DNSSEC(DNSSECRData::NSEC(NSEC::new_cover_self(next, types(owners[i])))));
        };
        let hashed = self.chain();
        let hashes: Vec<&Vec<u8>> = hashed.keys().collect();
        let i = hashes.iter().rposition(|h| **h <= self.hash(at)).unwrap_or(hashes.len() - 1);
        let record = |next: &[u8], types: Vec<RecordType>| NSEC3::new(Nsec3HashAlgorithm::SHA1, opt_out, rounds, vec![], next.to_vec(), types);
        let label = record(hashes[i], vec![]).next_hashed_owner_name_base32().unwrap().clone();
        let owner = self.origin.prepend_label(label).unwrap();
        Record::from_rdata(owner, TTL, RData::DNSSEC(DNSSECRData::NSEC3(record(hashes[(i + 1) % hashes.len()], types(&hashed[hashes[i]]).collect()))))
    }
}
