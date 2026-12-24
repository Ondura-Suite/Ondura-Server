//! What the signatures in a reply prove, by RFC 4035, 5155, 6672 and 6840.
//!
//! Nothing in here asks anybody. A [`Proof`] is made of one reply and of the
//! zones whose keys are known, and says what follows from the two.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hickory_resolver::proto::dnssec::rdata::{DNSKEY, DNSSECRData, DS, NSEC, NSEC3, RRSIG};
use hickory_resolver::proto::dnssec::{Algorithm, DigestType, PublicKey, TrustAnchors, Verifier};
use hickory_resolver::proto::rr::rdata::{CNAME, MX, NS, NULL};
use hickory_resolver::proto::rr::{DNSClass, Name, RData, Record, RecordType, RecordTypeSet, SerialNumber};
use hickory_resolver::proto::serialize::binary::{BinDecodable, BinDecoder};

/// Signatures checked for one reply. A few are enough for each, but somebody
/// could send one that is full of them to keep the server busy.
const MOST_SIGNATURES: u32 = 64;
/// A zone that hashes its names more often than this counts as not signed as
/// far as names are concerned that aren't there (RFC 9276, 3.2).
const MOST_ROUNDS: u16 = 100;

/// The reply to one question.
pub struct Reply {
    pub name: Name,
    pub answers: Vec<Record>,
    pub authorities: Vec<Record>,
    /// Not NXDOMAIN.
    pub exists: bool,
}

/// What a name says about one type of record. Aliases aren't followed.
#[derive(Debug, PartialEq)]
pub enum Said {
    Records(Vec<Record>),
    Alias(Name),
    Nothing { exists: bool },
}

impl Reply {
    fn at_name(&self, kind: RecordType) -> impl Iterator<Item = &Record> {
        self.answers.iter().filter(move |r| r.record_type() == kind && r.name == self.name)
    }

    /// What the reply says, whether it's true or not.
    pub fn unchecked(&self, wanted: RecordType) -> Said {
        let records: Vec<Record> = self.at_name(wanted).cloned().collect();
        match self.at_name(RecordType::CNAME).find_map(target) {
            Some(to) if wanted == RecordType::CNAME || records.is_empty() => Said::Alias(to),
            _ if !records.is_empty() => Said::Records(records),
            _ => Said::Nothing { exists: self.exists },
        }
    }

    /// The types of the records in it, to tell what one looked like that
    /// didn't hold.
    pub fn kinds(&self) -> String {
        let [answers, beside] = [&self.answers, &self.authorities].map(|part| part.iter().map(|r| r.record_type().to_string()).collect::<Vec<_>>().join(" "));
        format!("{answers} | {beside}")
    }

    /// The zones that may have a say about the name and have signed something
    /// in the reply, as it claims.
    pub fn signers(&self) -> Vec<Name> {
        let all = self.answers.iter().chain(&self.authorities).filter_map(signature);
        let mut signers: Vec<Name> = all.map(|s| &s.input().signer_name).filter(|s| s.zone_of(&self.name)).cloned().collect();
        signers.sort();
        signers.dedup();
        signers
    }

    /// For how many seconds it may be kept.
    pub fn ttl(&self) -> u32 {
        self.answers.iter().chain(&self.authorities).map(|r| r.ttl).min().unwrap_or(0)
    }
}

/// The labels of a name without the star of a wildcard, as signatures count
/// them.
fn labels(name: &Name) -> usize {
    name.num_labels().into()
}

fn signature(r: &Record) -> Option<&RRSIG> {
    if let RData::DNSSEC(DNSSECRData::RRSIG(s)) = &r.data { Some(s) } else { None }
}

fn target(alias: &Record) -> Option<Name> {
    if let RData::CNAME(to) = &alias.data { Some(to.0.clone()) } else { None }
}

/// Whether a zone says at a name of its own that what is below is for another
/// zone to say.
fn handed_on(types: &RecordTypeSet) -> bool {
    types.contains(RecordType::NS) && !types.contains(RecordType::SOA)
}

/// A record in the form that is signed: the names in it in small letters,
/// which also decide about the order (RFC 4034, 6.2 and 6.3).
fn settled(r: &Record) -> Record {
    let data = match &r.data {
        RData::CNAME(to) => RData::CNAME(CNAME(to.0.to_lowercase())),
        RData::NS(at) => RData::NS(NS(at.0.to_lowercase())),
        RData::MX(mx) => RData::MX(MX::new(mx.preference, mx.exchange.to_lowercase())),
        // hickory doesn't know this type: the name as it is on the wire. Its
        // lengths are too small to be taken for letters.
        RData::Unknown { code: RecordType::DNAME, rdata } => RData::Unknown { code: RecordType::DNAME, rdata: NULL::with(rdata.anything.to_ascii_lowercase()) },
        other => other.clone(),
    };
    Record::from_rdata(r.name.clone(), 0, data)
}

/// By what a zone's own keys are known.
pub enum Known {
    /// The zone above has signed these hashes of them (DS).
    Hashes(Vec<DS>),
    /// They are part of this program (the root's).
    Anchors(Arc<TrustAnchors>),
}

impl Known {
    /// From the DS records of a zone. `None` if they're all of a kind that
    /// can't be checked here: the zone counts as not signed, then.
    pub fn from_above(records: Vec<Record>) -> Option<Known> {
        let hashes = records.into_iter().filter_map(|r| if let RData::DNSSEC(DNSSECRData::DS(ds)) = r.data { Some(ds) } else { None });
        let mut usable: Vec<DS> = hashes.filter(|ds| ds.algorithm().is_supported() && ds.digest_type().is_supported()).collect();
        // SHA-1 only counts where there is nothing better (RFC 4509, 3).
        if usable.iter().any(|ds| ds.digest_type() != DigestType::SHA1) {
            usable.retain(|ds| ds.digest_type() != DigestType::SHA1);
        }
        (!usable.is_empty()).then_some(Known::Hashes(usable))
    }

    fn names(&self, zone: &Name, key: &Key) -> bool {
        match self {
            Known::Hashes(all) => all.iter().any(|ds| ds.key_tag() == key.tag && ds.algorithm() == key.algorithm() && ds.covers(zone, &key.key).unwrap_or(false)),
            Known::Anchors(all) => all.contains(key.key.public_key()),
        }
    }
}

#[derive(Debug)]
struct Key {
    /// Which of the keys has made a signature: a sum of its bytes, so several
    /// can have the same.
    tag: u16,
    key: DNSKEY,
}

impl Key {
    fn all_in<'r>(records: impl Iterator<Item = &'r Record>) -> Vec<Key> {
        let keys = records.filter_map(|r| if let RData::DNSSEC(DNSSECRData::DNSKEY(k)) = &r.data { Some(k) } else { None });
        keys.filter(|k| k.zone_key() && !k.revoke()).filter_map(|k| Some(Key { tag: k.calculate_key_tag().ok()?, key: k.clone() })).collect()
    }

    fn algorithm(&self) -> Algorithm {
        self.key.public_key().algorithm()
    }
}

/// A signed zone and its keys.
#[derive(Debug)]
pub struct Zone {
    pub name: Name,
    keys: Vec<Key>,
}

impl Zone {
    /// The zone that the reply has the keys of.
    pub fn open(reply: &Reply, known: &Known) -> Result<Zone> {
        // The keys that are known vouch for all of them.
        let mut keys = Key::all_in(reply.at_name(RecordType::DNSKEY));
        keys.retain(|k| known.names(&reply.name, k));
        let zones = [Arc::new(Zone { name: reply.name.clone(), keys })];
        let proof = Proof::new(reply, &zones);
        let all = proof.signed(&reply.answers, &reply.name, RecordType::DNSKEY, &zones).with_context(|| format!("not signed with a key that is known for the zone ({})", proof.fault.get()))?;
        Ok(Zone { name: reply.name.clone(), keys: Key::all_in(all.records.iter()) })
    }
}

/// A reply, and the zones whose signatures count in it.
pub struct Proof<'a> {
    reply: &'a Reply,
    zones: &'a [Arc<Zone>],
    now: SerialNumber,
    left: Cell<u32>,
    /// What was wrong with the last signature that didn't count.
    fault: Cell<&'static str>,
}

/// Records with a good signature.
struct Signed<'a> {
    records: Vec<Record>,
    zone: &'a Arc<Zone>,
    /// How many labels their name has in the zone. If that is less than it
    /// has here, they come from a wildcard, and the signature is good for any
    /// name below it.
    labels: usize,
}

impl<'a> Proof<'a> {
    pub fn new(reply: &'a Reply, zones: &'a [Arc<Zone>]) -> Proof<'a> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs());
        Proof { reply, zones, now: SerialNumber::new(now as u32), left: Cell::new(MOST_SIGNATURES), fault: Cell::new("no proof in the reply") }
    }

    /// What the reply proves about one type of record. `None` if a zone says
    /// that the name is, or may be, in one that isn't signed.
    pub fn says(&self, wanted: RecordType) -> Result<Option<Said>> {
        let name = &self.reply.name;
        for kind in [wanted, RecordType::CNAME] {
            let Some(found) = self.signed(&self.reply.answers, name, kind, self.zones) else { continue };
            if found.labels < labels(name) {
                match self.denials(found.zone).stands_in(name, found.labels) {
                    Some(true) => {}
                    Some(false) => return Ok(None),
                    None => bail!("not proven that the wildcard stands in for the name"),
                }
            }
            return Ok(Some(match found.records.iter().find_map(target) {
                Some(to) => Said::Alias(to),
                None => Said::Records(found.records),
            }));
        }
        if let Some(to) = self.tree() {
            return Ok(Some(Said::Alias(to)));
        }
        if self.reply.at_name(wanted).chain(self.reply.at_name(RecordType::CNAME)).next().is_some() {
            bail!(self.fault.get());
        }
        let nothing = self.zones.iter().find_map(|z| self.denials(z).nothing(name, wanted));
        nothing.with_context(|| format!("not proven that there is no such record ({})", self.fault.get()))
    }

    /// The records of a type at a name, if one of the zones has signed them.
    fn signed<'z>(&self, section: &[Record], name: &Name, kind: RecordType, zones: &'z [Arc<Zone>]) -> Option<Signed<'z>> {
        let here = |r: &&Record| r.name == *name && r.dns_class == DNSClass::IN;
        let mut records: Vec<Record> = section.iter().filter(here).filter(|r| r.record_type() == kind).map(settled).collect();
        if records.is_empty() {
            return None;
        }
        records.sort();
        records.dedup();
        self.fault.set("the signature is missing");
        for signature in section.iter().filter(here).filter_map(signature) {
            let about = signature.input();
            if about.type_covered != kind {
                continue;
            }
            if !(about.sig_inception <= self.now && self.now <= about.sig_expiration) {
                self.fault.set(if about.sig_inception > self.now { "the signature isn't valid yet" } else { "the signature has run out" });
                continue;
            }
            self.fault.set("the signature is wrong");
            let Some(zone) = zones.iter().find(|z| z.name == about.signer_name && z.name.zone_of(name)) else { continue };
            for key in zone.keys.iter().filter(|k| k.tag == about.key_tag && k.algorithm() == about.algorithm) {
                self.left.set(self.left.get().checked_sub(1)?);
                if key.key.verify_rrsig(name, DNSClass::IN, signature, records.iter()).is_ok() {
                    return Some(Signed { records, zone, labels: about.num_labels.into() });
                }
            }
        }
        None
    }

    /// Where the name leads by an alias for a whole tree above it (DNAME). The
    /// server makes a CNAME of that for each name, which isn't signed.
    fn tree(&self) -> Option<Name> {
        let name = &self.reply.name;
        let tree = &self.reply.answers.iter().find(|r| r.record_type() == RecordType::DNAME && r.name != *name && r.name.zone_of(name))?.name;
        let found = self.signed(&self.reply.answers, tree, RecordType::DNAME, self.zones).filter(|f| f.labels == labels(tree))?;
        let RData::Unknown { rdata, .. } = &found.records.first()?.data else { return None };
        let to = Name::read(&mut BinDecoder::new(&rdata.anything)).ok()?;
        let below = name.iter().len() - tree.iter().len();
        Name::from_labels(name.iter().take(below)).ok()?.append_domain(&to).ok()
    }

    /// What a zone says in the reply about names that aren't there.
    fn denials(&self, zone: &'a Arc<Zone>) -> Denials<'a> {
        let mut denials = Denials { zone, plain: vec![], hashed: vec![], too_many_rounds: false };
        let mut seen: Vec<(&Name, RecordType)> = Vec::new();
        for r in &self.reply.authorities {
            let which = (&r.name, r.record_type());
            if !matches!(which.1, RecordType::NSEC | RecordType::NSEC3) || seen.contains(&which) {
                continue;
            }
            seen.push(which);
            let Some(found) = self.signed(&self.reply.authorities, which.0, which.1, std::slice::from_ref(zone)) else { continue };
            // Made from a wildcard it would speak for names that it isn't for.
            if found.labels != labels(&r.name) {
                continue;
            }
            for record in found.records {
                match record.data {
                    RData::DNSSEC(DNSSECRData::NSEC(gap)) => denials.plain.push((record.name, gap)),
                    RData::DNSSEC(DNSSECRData::NSEC3(gap)) if record.name.base_name() == zone.name => match record.name.iter().next().and_then(unhashed) {
                        _ if gap.iterations() > MOST_ROUNDS => denials.too_many_rounds = true,
                        Some(hash) => denials.hashed.push((hash, gap)),
                        None => {}
                    },
                    _ => {}
                }
            }
        }
        denials
    }
}

/// The signed statements of a zone about what there is: each is for one name
/// and for the gap up to the next one, by the names (NSEC) or by their hashes
/// (NSEC3).
struct Denials<'a> {
    zone: &'a Zone,
    plain: Vec<(Name, NSEC)>,
    hashed: Vec<(Vec<u8>, NSEC3)>,
    too_many_rounds: bool,
}

/// What a zone says about a name.
enum At<'a> {
    /// It has these types of records.
    There(&'a RecordTypeSet),
    /// It has no records, but there are names below it.
    Between,
    /// It isn't there, nor anything below it. If it's known: how many labels
    /// the nearest name above has that is there.
    Gone(Option<usize>),
    /// It isn't there, but may have been handed on to a zone that isn't
    /// signed: those are left out (opt-out).
    Unsaid,
}

impl Denials<'_> {
    fn at(&self, name: &Name) -> Option<At<'_>> {
        for (owner, gap) in &self.plain {
            let next = gap.next_domain_name();
            if owner == name {
                return Some(At::There(gap.type_set()));
            }
            // The last gap of a zone ends where the zone begins.
            let within = owner < name && (name < next || next <= owner);
            let not_ours = owner.zone_of(name) && (handed_on(gap.type_set()) || gap.type_set().contains(RecordType::DNAME));
            if within && !not_ours {
                let common = |other: &Name| name.iter().rev().zip(other.iter().rev()).take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count();
                return Some(if name.zone_of(next) { At::Between } else { At::Gone(Some(common(owner).max(common(next)))) });
            }
        }
        for (owner, gap) in &self.hashed {
            let Ok(hash) = gap.hash_algorithm().hash(gap.salt(), name, gap.iterations()) else { continue };
            let (owner, hash, next) = (owner.as_slice(), hash.as_ref(), gap.next_hashed_owner_name());
            if owner == hash {
                return Some(At::There(gap.type_set()));
            }
            if if owner < next { owner < hash && hash < next } else { owner < hash || hash < next } {
                return Some(if gap.opt_out() { At::Unsaid } else { At::Gone(None) });
            }
        }
        None
    }

    /// For a name that isn't there: the nearest one above that is, and whether
    /// it's sure that nothing between the two has been handed on.
    fn above(&self, name: &Name) -> Option<(Name, bool)> {
        if let Some(At::Gone(Some(labels))) = self.at(name) {
            return Some((name.trim_to(labels), true));
        }
        // Hashes don't tell what is above what, so it has to be looked for.
        for labels in (self.zone.name.iter().len()..name.iter().len()).rev() {
            let above = name.trim_to(labels);
            let Some(At::There(types)) = self.at(&above) else { continue };
            if handed_on(types) || types.contains(RecordType::DNAME) {
                return None;
            }
            return match self.at(&name.trim_to(labels + 1))? {
                At::Gone(_) => Some((above, true)),
                At::Unsaid => Some((above, false)),
                _ => None,
            };
        }
        None
    }

    /// That a name has no records of a type, nor an alias. The inner `None`
    /// is as in [`Proof::says`]. Asked for `CNAME`, a name without an address
    /// is as good as none.
    fn nothing(&self, name: &Name, wanted: RecordType) -> Option<Option<Said>> {
        let lacking = |at: &Name, types: &RecordTypeSet| {
            let has = types.contains(wanted) || types.contains(RecordType::CNAME);
            match wanted {
                // That is for the zone above to say, and not for the one that
                // begins here.
                RecordType::DS if types.contains(RecordType::SOA) && !at.is_root() => None,
                _ if has => None,
                RecordType::DS if handed_on(types) => Some(None),
                _ if handed_on(types) => None,
                RecordType::CNAME => Some(Some(Said::Nothing { exists: types.contains(RecordType::A) || types.contains(RecordType::AAAA) })),
                _ => Some(Some(Said::Nothing { exists: true })),
            }
        };
        let between = Some(Some(Said::Nothing { exists: wanted != RecordType::CNAME }));
        let proven = match self.at(name) {
            Some(At::There(types)) => lacking(name, types),
            Some(At::Between) => between,
            _ => self.above(name).and_then(|(above, sure)| {
                if !sure {
                    return Some(None);
                }
                // A wildcard could stand in for the name.
                let star = above.prepend_label("*").ok()?;
                match self.at(&star)? {
                    At::There(types) => lacking(&star, types),
                    At::Between => between,
                    At::Gone(_) | At::Unsaid => Some(Some(Said::Nothing { exists: false })),
                }
            }),
        };
        proven.or(self.too_many_rounds.then_some(None))
    }

    /// Whether nothing is there that keeps a wildcard with so many labels
    /// above its star from standing in for a name. `false` if there may be
    /// something that isn't signed.
    fn stands_in(&self, name: &Name, labels: usize) -> Option<bool> {
        match self.at(&name.trim_to(labels + 1)) {
            Some(At::Gone(_)) => Some(true),
            Some(At::Unsaid) => Some(false),
            _ => self.too_many_rounds.then_some(false),
        }
    }
}

/// The hash in the name of an NSEC3 record (base 32 with the digits first).
fn unhashed(label: &[u8]) -> Option<Vec<u8>> {
    let (mut bits, mut have) = (0u32, 0);
    let mut hash = Vec::new();
    for c in label.to_ascii_lowercase() {
        let digit = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'v' => c - b'a' + 10,
            _ => return None,
        };
        bits = bits << 5 | u32::from(digit);
        have += 5;
        if have >= 8 {
            have -= 8;
            hash.push((bits >> have) as u8);
        }
    }
    Some(hash)
}

#[cfg(test)]
mod tests {
    use hickory_resolver::proto::dnssec::PublicKeyBuf;

    use super::super::testzone::{Dns, Kind, name};
    use super::*;

    fn keys(r: &[Record]) -> Vec<Key> {
        Key::all_in(r.iter())
    }

    /// Which keys count for a zone.
    #[test]
    fn keys_of_a_zone() {
        let dns = Dns::new(&[(".", Kind::Nsec, ""), ("signed.", Kind::Nsec, "")]);
        let zone = name("signed.");
        let [ds, own] = [RecordType::DS, RecordType::DNSKEY].map(|k| dns.reply("signed.", k).answers);
        let known = Known::from_above(ds.clone()).unwrap();
        let key = &keys(&own)[0];
        assert!(known.names(&zone, key));
        // One with the same number, since that is only a sum of its bytes.
        let changed = |flags: u16, turn: usize| {
            let mut bytes = key.key.public_key().public_bytes().to_vec();
            bytes.rotate_left(turn);
            let key = DNSKEY::with_flags(flags, PublicKeyBuf::new(bytes, key.algorithm()));
            Record::from_rdata(zone.clone(), 1, RData::DNSSEC(DNSSECRData::DNSKEY(key)))
        };
        let other = &keys(&[changed(key.key.flags(), 2)])[0];
        assert_eq!(other.tag, key.tag);
        assert!(!known.names(&zone, other));
        // Those that are revoked or not meant for zones.
        assert_eq!([0x100, 0x101, 0x180, 0x000].map(|flags| keys(&[changed(flags, 0)]).len()), [1, 1, 0, 0]);
        // SHA-1 only counts by itself.
        let hash = |kind: DigestType| {
            let hash = DS::new(key.tag, key.algorithm(), kind, key.key.to_digest(&zone, kind).unwrap().as_ref().to_vec());
            Record::from_rdata(zone.clone(), 1, RData::DNSSEC(DNSSECRData::DS(hash)))
        };
        let (weak, strong) = (hash(DigestType::SHA1), hash(DigestType::SHA256));
        let kinds = |all: &[&Record]| match Known::from_above(all.iter().map(|r| (*r).clone()).collect()) {
            Some(Known::Hashes(all)) => all.iter().map(|ds| ds.digest_type()).collect::<Vec<_>>(),
            _ => vec![],
        };
        assert_eq!(kinds(&[&weak]), [DigestType::SHA1]);
        assert_eq!(kinds(&[&weak, &strong]), [DigestType::SHA256]);
        assert!(kinds(&[]).is_empty());
    }

    #[test]
    fn hashes_in_names() {
        assert_eq!(unhashed(b"0P9MHAVEQVM6T7VBL5LOP2U3T2RP3TOM").unwrap()[..4], [0x06, 0x53, 0x68, 0xab]);
        assert_eq!(unhashed(b"0p9mhaveqvm6t7vbl5lop2u3t2rp3tom").unwrap().len(), 20);
        assert!(unhashed(b"not-a-hash").is_none());
    }
}
