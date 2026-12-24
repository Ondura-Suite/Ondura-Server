use std::collections::HashSet;

use hickory_resolver::proto::op::{Message, OpCode};
use hickory_resolver::proto::rr::RData;

use super::testzone::*;
use super::*;

const RECORDS: &str = "
    @ MX 10 mx.signed.tld.
    mx A 192.0.2.1
    alias CNAME mx.signed.tld.
    away CNAME mx.hashed.tld.
    open CNAME mx.plain.tld.
    empty CNAME signed.tld.
    lost CNAME nothing.hashed.tld.
    below.gap A 192.0.2.4
    *.any A 192.0.2.2
    there.any A 192.0.2.3
    *.wild CNAME mx.signed.tld.
    *.void CNAME signed.tld.
    old DNAME hashed.tld.
    round CNAME round.signed.tld.
";

/// Two signed domains with either way to prove that something isn't there,
/// one that isn't signed, one that counts as not signed since it hashes its
/// names 150 times, one whose signatures have run out, and local ones.
fn world() -> Arc<Dns> {
    let hashed = RECORDS.replace("signed.tld.", "hashed.tld.");
    let rounds = Kind::Nsec3 { rounds: 150, opt_out: false };
    Dns::new(&[
        (".", Kind::Nsec, ""),
        ("tld.", Kind::Nsec3 { rounds: 0, opt_out: true }, ""),
        ("signed.tld.", Kind::Nsec, RECORDS),
        ("hashed.tld.", HASHED, &hashed),
        ("plain.tld.", Kind::Unsigned, "@ MX 10 mx.plain.tld.\nmx A 192.0.2.9\nin CNAME mx.signed.tld.\n*.any A 192.0.2.8\n*.wild CNAME mx.signed.tld."),
        ("rounds.tld.", rounds, "@ MX 10 mx.rounds.tld.\nmx A 192.0.2.7\n*.any A 192.0.2.6"),
        ("late.tld.", Kind::Expired, "@ MX 10 mx.late.tld."),
        // Signed domains that nobody vouches for: the one above isn't signed
        // itself, or doesn't say that they are.
        ("known.plain.tld.", Kind::Nsec, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("strange.tld.", Kind::Strange, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("strange.signed.tld.", Kind::Strange, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("island.plain.tld.", Kind::Island, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("island.tld.", Kind::Island, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("island.signed.tld.", Kind::Island, "@ MX 10 mx.plain.tld.\n*.any A 192.0.2.5"),
        ("sub.signed.tld.", Kind::Unsigned, "@ MX 10 mx.signed.tld."),
        ("firm.intranet.", Kind::Local, "@ MX 10 mx.firm.intranet.\nmx A 192.0.2.10"),
        ("firm.signed.tld.", Kind::Local, "@ MX 10 mx.firm.intranet."),
    ])
}

fn told(a: Result<Answer>) -> String {
    match a {
        Err(_) => "refused".into(),
        Ok(a) => {
            let what = match (a.records.first(), a.exists) {
                (Some(r), _) => r.data.to_string(),
                (None, there) => if there { "nothing" } else { "no such name" }.into(),
            };
            format!("{} {what}", if a.secure { "signed" } else { "open" })
        }
    }
}

async fn check(lookups: &Lookups, cases: &[(&str, RecordType, &str)]) {
    let asked = cases.iter().map(|(n, kind, _)| async { told(lookups.ask(&name(n), *kind).await) });
    let got = futures::future::join_all(asked).await;
    let wrong: Vec<_> = cases.iter().zip(got).filter(|((_, _, expected), got)| expected != got).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn what_a_domain_says() {
    use RecordType::{A, AAAA, CNAME, MX, TLSA};
    let lookups = world().lookups().await;
    for zone in ["signed", "hashed"] {
        let cases = [
            ("ZONE", MX, "signed 10 mx.ZONE"),
            ("mx.ZONE", A, "signed 192.0.2.1"),
            ("MX.Zone", A, "signed 192.0.2.1"),
            // Nothing there, in each of the ways there are.
            ("ZONE", TLSA, "signed nothing"),
            ("mx.ZONE", AAAA, "signed nothing"),
            ("gap.ZONE", A, "signed nothing"),
            ("none.ZONE", A, "signed no such name"),
            ("_25._tcp.mx.ZONE", TLSA, "signed no such name"),
            // Aliases, also to where nothing is, to other domains and to one
            // that isn't signed.
            ("alias.ZONE", A, "signed 192.0.2.1"),
            ("alias.ZONE", AAAA, "signed nothing"),
            ("away.ZONE", A, "signed 192.0.2.1"),
            ("away.ZONE", AAAA, "signed nothing"),
            ("open.ZONE", A, "open 192.0.2.9"),
            ("open.ZONE", AAAA, "open nothing"),
            ("empty.ZONE", MX, "signed 10 mx.ZONE"),
            ("empty.ZONE", A, "signed nothing"),
            ("lost.ZONE", A, "signed no such name"),
            ("round.ZONE", A, "refused"),
            // Only where they lead.
            ("alias.ZONE", CNAME, "signed nothing"),
            ("open.ZONE", CNAME, "open nothing"),
            ("lost.ZONE", CNAME, "signed no such name"),
            ("x.wild.ZONE", CNAME, "signed nothing"),
            ("mx.old.ZONE", CNAME, "signed nothing"),
            ("mx.ZONE", CNAME, "signed nothing"),
            ("none.ZONE", CNAME, "signed no such name"),
            ("round.ZONE", CNAME, "refused"),
            // Wildcards, with an alias as well.
            ("x.any.ZONE", A, "signed 192.0.2.2"),
            ("x.y.any.ZONE", A, "signed 192.0.2.2"),
            ("there.any.ZONE", A, "signed 192.0.2.3"),
            ("x.any.ZONE", TLSA, "signed nothing"),
            ("x.wild.ZONE", A, "signed 192.0.2.1"),
            ("_25._tcp.x.wild.ZONE", TLSA, "signed nothing"),
            ("x.void.ZONE", A, "signed nothing"),
            // An alias for a whole tree.
            ("mx.old.ZONE", A, "signed 192.0.2.1"),
            ("mx.old.ZONE", AAAA, "signed nothing"),
            ("none.old.ZONE", A, "signed no such name"),
        ];
        let full = format!("{zone}.tld.");
        // The first of the two leads into the second.
        let cases: Vec<(String, RecordType, String)> = cases.iter().map(|(n, k, e)| (n.replace("ZONE", &full).replace("Zone", &full), *k, e.replace("ZONE", &full))).collect();
        check(&lookups, &cases.iter().map(|(n, k, e)| (n.as_str(), *k, e.as_str())).collect::<Vec<_>>()).await;
    }
    for zone in ["known.plain", "island.plain", "island", "island.signed", "strange", "strange.signed"] {
        let [zone, any, none] = ["", "x.any.", "none."].map(|n| format!("{n}{zone}.tld."));
        check(&lookups, &[(&zone, MX, "open 10 mx.plain.tld."), (&zone, TLSA, "open nothing"), (&any, A, "open 192.0.2.5"), (&any, MX, "open nothing"), (&none, A, "open no such name")]).await;
    }
    check(
        &lookups,
        &[
            ("plain.tld.", MX, "open 10 mx.plain.tld."),
            ("plain.tld.", A, "open nothing"),
            ("x.any.plain.tld.", A, "open 192.0.2.8"),
            ("x.wild.plain.tld.", A, "open 192.0.2.1"),
            ("x.wild.plain.tld.", AAAA, "open nothing"),
            ("_25._tcp.x.wild.plain.tld.", TLSA, "open nothing"),
            ("none.plain.tld.", A, "open no such name"),
            ("in.plain.tld.", A, "open 192.0.2.1"),
            ("in.plain.tld.", CNAME, "open nothing"),
            ("mx.plain.tld.", CNAME, "open nothing"),
            ("sub.signed.tld.", MX, "open 10 mx.signed.tld."),
            ("sub.signed.tld.", A, "open nothing"),
            ("rounds.tld.", MX, "signed 10 mx.rounds.tld."),
            ("rounds.tld.", A, "open nothing"),
            ("x.any.rounds.tld.", A, "open 192.0.2.6"),
            ("_25._tcp.mx.rounds.tld.", TLSA, "open no such name"),
            ("late.tld.", MX, "refused"),
            ("late.tld.", A, "refused"),
            // What isn't signed is left out up there, so this could be.
            ("nobody.tld.", MX, "open no such name"),
            ("nobody.", MX, "signed no such name"),
            // There is no such top-level domain, so nothing there is signed.
            // But a part of a signed domain can't be local without a word.
            ("firm.intranet.", MX, "open 10 mx.firm.intranet."),
            ("mx.firm.intranet.", A, "open 192.0.2.10"),
            ("mx.firm.intranet.", AAAA, "open nothing"),
            ("none.firm.intranet.", A, "open no such name"),
            ("firm.signed.tld.", MX, "refused"),
        ],
    )
    .await;
}

/// Random numbers that are the same in every run.
struct Dice(u64);

impl Dice {
    fn new() -> Dice {
        Dice(std::env::var("SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1))
    }

    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % sides
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.roll(from.len())]
    }
}

fn rounds(few: usize) -> usize {
    std::env::var("ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(few)
}

/// Any domain with a few names, and maybe parts handed on to other zones.
struct World {
    dns: Arc<Dns>,
    /// The same with other addresses and keys: what somebody can make up who
    /// answers for every zone themselves.
    fake: Arc<Dns>,
    /// Names to ask for.
    names: Vec<String>,
    look: String,
}

fn any_world(dice: &mut Dice) -> World {
    let kinds = [Kind::Nsec, HASHED, Kind::Nsec3 { rounds: 1, opt_out: true }, Kind::Unsigned, Kind::Island];
    let kind = kinds[dice.roll(kinds.len())];
    let labels = ["a", "b", "m", "z"];
    let cuts: Vec<&str> = ["m", "z"].into_iter().filter(|_| dice.roll(2) == 0).collect();
    let (mut owners, mut trees): (Vec<String>, Vec<String>) = Default::default();
    let mut text = String::new();
    for _ in 0..1 + dice.roll(6) {
        let mut owner: Vec<&str> = (0..1 + dice.roll(3)).map(|_| dice.pick(&labels)).collect();
        if dice.roll(3) == 0 {
            owner[0] = "*";
        }
        let owner = owner.join(".");
        // Nothing can be below an alias for a whole tree.
        let below = |a: &String, b: &String| a.ends_with(&format!(".{b}"));
        let cut = cuts.iter().any(|c| owner == *c || below(&owner, &c.to_string()));
        if !cut && !owners.contains(&owner) && !trees.iter().any(|t| below(&owner, t)) {
            text += &match dice.roll(5) {
                0 => format!("{owner} CNAME {}.zone.tld.\n", dice.pick(&labels)),
                1 => format!("{owner} MX 10 a.zone.tld.\n"),
                2 if !owner.starts_with('*') && !owners.iter().any(|o| below(o, &owner)) => {
                    trees.push(owner.clone());
                    format!("{owner} DNAME {}.a.evil.tld.\n", dice.pick(&labels))
                }
                _ => format!("{owner} A 192.0.2.{}\n", dice.roll(200)),
            };
            owners.push(owner);
        }
    }
    let mut zones = vec![(".", Kind::Nsec, ""), ("tld.", HASHED, ""), ("zone.tld.", kind, text.as_str())];
    for cut in cuts {
        let (zone, kind) = if cut == "m" { ("m.zone.tld.", Kind::Nsec) } else { ("z.zone.tld.", Kind::Unsigned) };
        zones.push((zone, kind, "@ A 192.0.2.250\n*.a MX 10 a.zone.tld."));
    }
    // Domains of somebody who means ill.
    zones.push(("evil.tld.", Kind::Nsec, "*.a A 192.0.2.66\n*.zone A 192.0.2.67"));
    zones.push(("plain.tld.", Kind::Unsigned, "*.a A 192.0.2.68"));
    zones.push(("rounds.tld.", Kind::Nsec3 { rounds: 150, opt_out: true }, "*.a A 192.0.2.69"));
    let mut names = vec!["zone.tld.".to_string()];
    for a in ["a", "b", "m", "z", "k"] {
        names.push(format!("{a}.zone.tld."));
        for b in ["a", "m", "zz"] {
            names.push(format!("{b}.{a}.zone.tld."));
            names.push(format!("b.{b}.{a}.zone.tld."));
        }
    }
    let look = format!("{:?}\n{text}", zones.iter().skip(2).map(|z| (z.0, z.1)).collect::<Vec<_>>());
    let others: Vec<String> = zones.iter().map(|z| z.2.replace("192.0.2.", "198.51.100.")).collect();
    let fake: Vec<(&str, Kind, &str)> = zones.iter().zip(&others).map(|(z, text)| (z.0, z.1, text.as_str())).collect();
    World { dns: Dns::new(&zones), fake: Dns::new(&fake), names, look }
}

/// What there is comes out right, whatever a zone looks like.
#[tokio::test]
async fn any_zone() {
    let mut dice = Dice::new();
    for round in 0..rounds(8) {
        let World { dns, names, look, .. } = any_world(&mut dice);
        let lookups = dns.lookups().await;
        let questions: Vec<(&String, RecordType)> = names.iter().flat_map(|n| [RecordType::A, RecordType::MX, RecordType::CNAME].map(|k| (n, k))).collect();
        let got = futures::future::join_all(questions.iter().map(|(n, k)| async { told(lookups.ask(&name(n), *k).await) })).await;
        for ((n, k), got) in questions.iter().zip(got) {
            let (truth, _) = dns.truth(n, *k);
            assert!(got == truth, "round {round}: {n} {k}: {got}, but {truth} in {look}");
        }
    }
}

/// What somebody on the way can answer with: everything that is signed in a
/// world, all proofs that something isn't there, and the same of their own.
struct Loot<'a> {
    world: &'a World,
    sets: Vec<Vec<Record>>,
}

impl Loot<'_> {
    /// A reply that somebody has put together to a question.
    fn reply(&self, dice: &mut Dice, asked: &Name, kind: RecordType) -> Message {
        let World { dns, fake, names, .. } = self.world;
        let renamed = |mut set: Vec<Record>, to: &Name| {
            set.iter_mut().for_each(|r| r.name = to.clone());
            set
        };
        let own = |owner: &Name, line: &str| {
            let (kind, data) = line.split_once(' ').unwrap();
            Record::from_rdata(owner.clone(), 300, RData::try_from_str(kind.parse().unwrap(), data).unwrap())
        };
        let any = |dice: &mut Dice, from: &[Vec<Record>]| from[dice.roll(from.len())].clone();
        let other = name(&names[dice.roll(names.len())]);
        let mut m = Message::response(0, OpCode::Query);
        // Often it begins with a reply that is right for another name, or for
        // this one in the world that is made up.
        match dice.roll(6) {
            0 => m = fake.reply(&asked.to_string(), kind),
            1 | 2 => {
                m = dns.reply(&[asked, &other][dice.roll(2)].to_string(), kind);
                if dice.roll(2) == 0 {
                    m.answers.iter_mut().chain(&mut m.authorities).filter(|r| r.name == other).for_each(|r| r.name = asked.clone());
                }
            }
            _ => {}
        }
        if dice.roll(4) == 0 {
            m.metadata.response_code = [ResponseCode::NXDomain, ResponseCode::NoError][dice.roll(2)];
        }
        let wildcards: Vec<&Vec<Record>> = self.sets.iter().filter(|s| s[0].name.is_wildcard() && s[0].name.base_name().zone_of(asked)).collect();
        match dice.roll(12) {
            0..=2 => m.answers.clear(),
            3..=5 if !wildcards.is_empty() => m.answers = renamed(dice.pick(&wildcards).clone(), asked),
            6 => m.answers = any(dice, &self.sets),
            7 => m.answers = renamed(any(dice, &self.sets), asked),
            8 => _ = m.add_answer(own(asked, dice.pick(&["A 192.0.2.99", "MX 10 a.evil.tld.", "CNAME a.a.evil.tld.", "CNAME x.a.plain.tld."]))),
            _ => {}
        }
        if dice.roll(4) == 0 {
            m.authorities.clear();
        }
        // Then proofs: mostly true ones that are about this name, but don't
        // prove what the reply says.
        let (about, elsewhere) = (dns.proofs(asked), [dns, fake][dice.roll(2)].proofs(&other));
        for _ in 0..dice.roll(6) {
            let above = asked.trim_to(dice.roll(asked.iter().len() + 1));
            let more = match dice.roll(12) {
                0 => vec![own(&above, dice.pick(&["SOA a.evil.tld. a.evil.tld. 1 1 1 1 1", "NS a.evil.tld."]))],
                1 => any(dice, &self.sets),
                2 if !elsewhere.is_empty() => any(dice, &elsewhere),
                3 if !elsewhere.is_empty() => renamed(any(dice, &elsewhere), &above),
                4 | 5 if !about.is_empty() => renamed(any(dice, &about), &above),
                _ if !about.is_empty() => any(dice, &about),
                _ => vec![],
            };
            m.add_authorities(more);
        }
        m
    }
}

/// Somebody on the way answers with signed records and proofs from anywhere
/// and with records of their own, also when it's asked for zones and keys.
/// Nothing may come out as signed that isn't true, and nothing as unsigned
/// where there are signatures.
#[tokio::test]
async fn made_up_replies() {
    let mut dice = Dice::new();
    let (mut tried, mut believed) = (0, 0);
    for round in 0..rounds(1) {
        let world = any_world(&mut dice);
        let (World { dns, fake, names, look }, lookups) = (&world, world.dns.lookups().await);
        let loot = Loot { world: &world, sets: dns.sets().into_iter().chain(fake.sets()).collect() };
        for n in names {
            let kind = [RecordType::A, RecordType::MX, RecordType::CNAME][dice.roll(3)];
            let ((truth, signed), asked) = (dns.truth(n, kind), name(n));
            for _ in 0..20 {
                let mut lies = vec![(asked.clone(), kind)];
                // Below this many labels everything comes from the world that
                // is made up.
                let mut all_from = usize::MAX;
                if dice.roll(2) == 0 {
                    lookups.0.cuts.lock().unwrap().clear();
                    let above = (0..=asked.iter().len()).flat_map(|n| [(asked.trim_to(n), RecordType::DS), (asked.trim_to(n), RecordType::DNSKEY)]);
                    lies.extend(above.filter(|_| dice.roll(4) == 0));
                    if dice.roll(4) == 0 {
                        all_from = dice.roll(4);
                        lies.clear();
                    }
                }
                let lies: Vec<(Name, RecordType, Message)> = lies.into_iter().map(|(n, k)| (n.clone(), k, loot.reply(&mut dice, &n, k))).collect();
                let shown = lies.iter().map(|(n, k, m)| format!("{n} {k}?\n{m}")).collect::<String>();
                let made_up = fake.clone();
                dns.lie(move |_, query, m| {
                    let whole = (query.name().iter().len() >= all_from).then(|| made_up.reply(&query.name().to_string(), query.query_type()));
                    let lie = lies.iter().find(|(n, k, _)| n == query.name() && *k == query.query_type()).map(|(_, _, lie)| lie);
                    if let Some(lie) = whole.as_ref().or(lie) {
                        (m.answers, m.authorities) = (lie.answers.clone(), lie.authorities.clone());
                        m.metadata.response_code = lie.metadata.response_code;
                    }
                });
                let got = told(lookups.ask(&asked, kind).await);
                tried += 1;
                believed += usize::from(got != "refused");
                let harmless = got == "refused" || got == truth || !signed;
                assert!(harmless, "round {round}: {n} {kind}: {got}, but {truth} (made up from {all_from})\n{look}\n{shown}");
            }
        }
    }
    println!("{tried} replies, {believed} believed");
}

/// What chance won't come upon.
#[tokio::test]
async fn special_cases() {
    let dns = Dns::new(&[
        (".", Kind::Nsec, ""),
        ("tld.", HASHED, ""),
        ("signed.tld.", Kind::Nsec, "*.trees DNAME a.evil.tld.\nm.x A 192.0.2.1\nalias CNAME m.x.signed.tld.\n@ MX 10 b.signed.tld.\n@ MX 10 A.signed.tld.\n@ MX 10 C.signed.tld."),
        ("sub.signed.tld.", Kind::Nsec, "@ A 192.0.2.2"),
        ("open.signed.tld.", Kind::Unsigned, "@ A 192.0.2.3"),
        ("evil.tld.", Kind::Nsec, "*.a A 192.0.2.66"),
    ]);
    let lookups = dns.lookups().await;
    let zone = async |n: &str| lookups.zone(&name(n)).await.unwrap().unwrap();
    let (above, below) = (zone("tld.").await, zone("signed.tld.").await);
    assert_eq!((&above.name, &below.name), (&name("tld."), &name("signed.tld.")));
    // Capital letters count for nothing, also not for the order.
    let mx = lookups.ask(&name("signed.tld."), RecordType::MX).await.unwrap();
    assert_eq!((mx.records.len(), mx.secure), (3, true));
    // An alias for a tree can't be made from a wildcard for any other tree.
    let trees = dns.sets().into_iter().find(|s| s[0].name == name("*.trees.signed.tld.") && s[0].record_type() == RecordType::DNAME).unwrap();
    for (tree, good) in [("*.trees.signed.tld.", true), ("b.trees.signed.tld.", false)] {
        let answers = trees.iter().cloned().map(|mut r| { r.name = name(tree); r }).collect();
        let reply = Reply { name: name("x").append_domain(&name(tree)).unwrap(), answers, authorities: vec![], exists: true };
        let said = Proof::new(&reply, std::slice::from_ref(&below)).says(RecordType::A);
        assert_eq!(said.ok().flatten(), good.then(|| Said::Alias(name("x.a.evil.tld."))), "{tree}");
    }
    // Whether a zone has keys is for the one above to say.
    let says = |n: &str, kind: RecordType, zones: &[Arc<Zone>]| {
        // Only what the zone says about the name itself.
        let authorities = dns.proofs(&name(n)).into_iter().rfind(|p| p[0].name == name(n) && zones.iter().any(|z| p[1].data.to_string().contains(&format!(" {} ", z.name)))).unwrap();
        Proof::new(&Reply { name: name(n), answers: vec![], authorities, exists: true }, zones).says(kind).ok()
    };
    let both = [above, below.clone()];
    assert_eq!(says("signed.tld.", RecordType::DS, &both), None);
    assert_eq!(says("signed.tld.", RecordType::A, &both), Some(Some(Said::Nothing { exists: true })));
    // The one above doesn't know what else there is in a zone.
    let above = [below];
    assert_eq!(says("sub.signed.tld.", RecordType::A, &above), None);
    assert_eq!(says("open.signed.tld.", RecordType::A, &above), None);
    assert_eq!(says("open.signed.tld.", RecordType::DS, &above), Some(None));
    // With an alias there is more than nothing.
    assert_eq!(says("alias.signed.tld.", RecordType::A, &above), None);
    assert_eq!(says("m.x.signed.tld.", RecordType::MX, &above), Some(Some(Said::Nothing { exists: true })));
}

/// Where a reply doesn't hold, the DNS servers are asked again one by one.
#[tokio::test]
async fn asked_again() {
    use RecordType::{A, MX, TLSA};
    let cases = [
        ("signed.tld.", MX, "signed 10 mx.signed.tld."),
        ("mx.hashed.tld.", TLSA, "signed nothing"),
        ("away.signed.tld.", A, "signed 192.0.2.1"),
        ("x.any.hashed.tld.", A, "signed 192.0.2.2"),
        ("mx.old.signed.tld.", A, "signed 192.0.2.1"),
        ("none.signed.tld.", A, "signed no such name"),
        ("plain.tld.", MX, "open 10 mx.plain.tld."),
        ("late.tld.", MX, "refused"),
    ];
    let dns = world();
    let good = dns.serve().await;
    let with = |servers: &[&NameServerConfig]| Lookups::new(servers.iter().map(|s| (*s).clone()).collect(), options(), dns.anchors()).unwrap();
    // The first reply to every question has lost its signatures.
    let known = Lock::new(HashSet::new());
    dns.lie(move |_, asked, m| {
        if known.lock().unwrap().insert((asked.name().clone(), asked.query_type())) {
            without_signatures(m);
        }
    });
    let lookups = with(&[&good]);
    for case in &cases {
        lookups.0.cuts.lock().unwrap().clear();
        check(&lookups, std::slice::from_ref(case)).await;
    }
    // One of two always drops them, or never has an answer, or is gone. The
    // others have the same zones.
    let other = dns.twin();
    let bad = other.serve().await;
    dns.lie(|_, _, _| {});
    other.lie(|_, _, m| without_signatures(m));
    check(&with(&[&bad, &good]), &cases).await;
    other.lie(|_, _, m| {
        m.answers.clear();
        m.authorities.clear();
        m.metadata.response_code = ResponseCode::ServFail;
    });
    check(&with(&[&bad, &good]), &cases).await;
    let mut gone = bad.clone();
    gone.connections.iter_mut().for_each(|c| c.port = 1);
    check(&with(&[&gone, &good]), &cases).await;
    // What is told is what was wrong at first.
    let why = async |servers: &[&NameServerConfig], n: &str, kind| format!("{:#}", with(servers).ask(&name(n), kind).await.unwrap_err());
    assert_eq!(why(&[&good, &gone], "late.tld.", MX).await, "DNSSEC check of late.tld. (MX): the zone of late.tld.: not signed with a key that is known for the zone (the signature has run out)");
    assert_eq!(why(&[&bad, &gone], "signed.tld.", MX).await, "DNSSEC check of signed.tld. (MX): the DNS server says Server Failure");
    let from = |kind: RecordType, change: fn(&mut Message)| {
        dns.lie(move |_, asked, m| {
            if asked.query_type() == kind {
                change(m);
            }
        });
    };
    from(MX, without_signatures);
    assert_eq!(why(&[&good], "signed.tld.", MX).await, "DNSSEC check of signed.tld. (MX): the signature is missing");
    from(MX, |m| m.answers.retain(|r| r.record_type() != MX));
    assert_eq!(why(&[&good], "signed.tld.", MX).await, "DNSSEC check of signed.tld. (MX): not proven that there is no such record (no proof in the reply)");
    from(MX, |m| m.answers[0].data = RData::MX(hickory_resolver::proto::rr::rdata::MX::new(10, name("mx.evil.tld."))));
    assert_eq!(why(&[&good], "signed.tld.", MX).await, "DNSSEC check of signed.tld. (MX): the signature is wrong");
}

/// What is too long for UDP comes over TCP, also from two DNS servers that
/// are both there.
#[tokio::test]
async fn long_replies() {
    let many: String = (0..80).map(|n| format!("@ MX 10 mail{n}.signed.tld.\n")).collect();
    let dns = Dns::new(&[(".", Kind::Nsec, ""), ("tld.", Kind::Nsec, ""), ("signed.tld.", Kind::Nsec, &many)]);
    for servers in 1..4 {
        let servers = futures::future::join_all((0..servers).map(|_| dns.serve())).await;
        let lookups = Lookups::new(servers, options(), dns.anchors()).unwrap();
        let got = lookups.ask(&name("signed.tld."), RecordType::MX).await.unwrap();
        assert_eq!((got.records.len(), got.secure), (80, true));
    }
}

/// What the DNS servers of this machine don't pass on, the zones' own know.
#[tokio::test]
async fn at_first_hand() {
    use RecordType::{A, AAAA, CNAME, DNSKEY, DS, MX, TLSA};
    let dns = world();
    let twin = dns.twin();
    let (passed_on, own) = (dns.serve().await, twin.serve().await);
    let lookups = |own: Option<NameServerConfig>| {
        let l = Lookups::new(vec![passed_on.clone()], options(), dns.anchors()).unwrap();
        l.and_at_first_hand(Arc::new(move |ip| own.clone().filter(|_| ip.to_string() == "198.51.100.53")))
    };
    let refused = |cases: &[(&'static str, RecordType, &str)]| cases.iter().map(|(n, k, _)| (*n, *k, "refused")).collect::<Vec<_>>();
    // Proofs beside an answer are missing: that nothing else is there when a
    // wildcard stands in for a name. Some questions are too much for it.
    let too_much = |asked: &Asked, m: &mut Message| {
        if asked.query_type() == DS && asked.name().iter().any(|l| l.starts_with(b"_")) {
            m.metadata.response_code = ResponseCode::ServFail;
        }
    };
    dns.lie(move |_, asked, m| {
        if !m.answers.is_empty() {
            m.authorities.clear();
        }
        too_much(asked, m);
    });
    let cases = [("x.wild.signed.tld.", CNAME, "signed nothing"), ("_25._tcp.x.wild.signed.tld.", TLSA, "signed nothing"), ("_25._tcp.x.wild.hashed.tld.", TLSA, "signed nothing")];
    check(&lookups(Some(own.clone())), &cases).await;
    check(&lookups(None), &refused(&cases)).await;
    // They may be too much for those of the zone as well. Then it counts who
    // has signed what is there.
    twin.lie(move |_, asked, m| too_much(asked, m));
    check(&lookups(Some(own.clone())), &cases).await;
    // Where mail goes isn't asked elsewhere.
    check(&lookups(Some(own.clone())), &[("x.wild.signed.tld.", A, "refused"), ("x.any.hashed.tld.", A, "refused"), ("signed.tld.", MX, "signed 10 mx.signed.tld.")]).await;
    // Keys and their hashes are missing.
    for lost in [DS, DNSKEY] {
        dns.lie(move |_, asked, m| {
            if asked.query_type() == lost {
                without_signatures(m);
            }
        });
        let cases = [("signed.tld.", MX, "signed 10 mx.signed.tld."), ("mx.hashed.tld.", TLSA, "signed nothing"), ("alias.signed.tld.", AAAA, "signed nothing"), ("plain.tld.", MX, "open 10 mx.plain.tld.")];
        check(&lookups(Some(own.clone())), &cases).await;
        check(&lookups(None), &refused(&cases)).await;
    }
    // Who owns a domain says where its DNS servers are, but not that this one
    // should ask around in its own network.
    let reach = Dnssec::system().reach;
    for (ip, asked) in [("127.0.0.1", false), ("10.0.0.1", false), ("::1", false), ("fd00::1", false), ("9.9.9.9", true), ("2620:fe::fe", true)] {
        assert_eq!(reach(ip.parse().unwrap()).is_some(), asked, "{ip}");
    }
}

/// Whether signatures come through is found out by trying: with every DNS
/// server, and again when that changes.
#[tokio::test]
async fn whether_it_works() {
    let zones: [(&str, Kind, &str); 3] = [(".", Kind::Nsec, ""), ("tld.", HASHED, ""), ("plain.tld.", Kind::Unsigned, "@ MX 10 mx.plain.tld.")];
    let dns = Dns::new(&zones);
    // This one drops everything that has to do with signatures.
    let without = |_: &Dns, _: &Asked, m: &mut Message| without_signatures(m);
    let ms = Duration::from_millis;
    let times = || Times { keep: ms(0), soon: ms(0), later: ms(0), patience: ms(300), longest: ms(3000) };
    let how = async |d: &Dnssec| match d.ready().await {
        Ready::Yes(lookups) => told(lookups.ask(&name("plain.tld."), RecordType::MX).await),
        Ready::Wait => "wait".into(),
        Ready::No => "no".into(),
    };
    let good = dns.serve().await;
    let known = dns.found_at(vec![good.clone()], times());
    assert_eq!(how(&known).await, "open 10 mx.plain.tld.");
    // It stops: mail waits for a while and then goes without.
    dns.lie(without);
    assert_eq!(how(&known).await, "wait");
    assert_eq!(how(&known).await, "wait");
    tokio::time::sleep(ms(300)).await;
    assert_eq!(how(&known).await, "no");
    assert_eq!(how(&known).await, "no");
    // Where it has never worked, nothing waits.
    let never = dns.found_at(vec![good.clone()], times());
    assert_eq!(how(&never).await, "no");
    // It's back, or another server takes over.
    let other = {
        let dns = Dns::new(&zones);
        let both = dns.found_at(vec![good.clone(), dns.serve().await], times());
        assert_eq!(both.servers().await.unwrap().iter().map(|(_, r)| r.is_ok()).collect::<Vec<_>>(), [false, true]);
        both
    };
    assert_eq!(how(&other).await, "open 10 mx.plain.tld.");
    dns.lie(|_, _, _| {});
    assert_eq!(how(&known).await, "open 10 mx.plain.tld.");
    assert_eq!(how(&never).await, "open 10 mx.plain.tld.");
    // One that never answers doesn't keep the others from being used.
    let (tcp, udp) = (tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(), tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let mut silent = good.clone();
    silent.connections[0].port = udp.local_addr().unwrap().port();
    silent.connections[1].port = tcp.local_addr().unwrap().port();
    assert_eq!(how(&dns.found_at(vec![silent, good.clone()], times())).await, "open 10 mx.plain.tld.");
    // Long answers wouldn't come through this one.
    let mut short = good.clone();
    short.connections.last_mut().unwrap().port = 1;
    assert_eq!(how(&dns.found_at(vec![short], times())).await, "no");
    // This one remembers answers as they were wanted first, either all or
    // only those that there is no such name.
    for only_nothing in [false, true] {
        let first = Lock::new(HashMap::new());
        dns.lie(move |_, asked, m| {
            let signed = *first.lock().unwrap().entry((asked.name().clone(), asked.query_type())).or_insert(asked.signed);
            if !signed && (!only_nothing || m.metadata.response_code == ResponseCode::NXDomain) {
                without_signatures(m);
            }
        });
        assert_eq!(how(&dns.found_at(vec![good.clone()], times())).await, "no");
    }
    dns.lie(|_, _, _| {});
    // While all is well it's tried again only after a look-up has failed.
    let calm = dns.found_at(vec![good], Times { keep: ms(60_000), later: ms(60_000), ..times() });
    assert_eq!(how(&calm).await, "open 10 mx.plain.tld.");
    dns.lie(without);
    let Ready::Yes(lookups) = calm.ready().await else { panic!("tried again") };
    assert!(lookups.ask(&name("tld."), RecordType::SOA).await.is_err());
    calm.doubt().await;
    assert_eq!(how(&calm).await, "wait");
}

#[test]
fn names_at_home() {
    for n in ["localhost", "mail", "mx.fritz.box.lan", "srv.local", "a.home.arpa", "10.0.0.5", "fd00::5", "Mail.Corp.", "x.example"] {
        assert!(is_local(n), "{n}");
    }
    for n in ["example.org", "gmx.de.", "local.de", "home.arpa.de", "mail.tld"] {
        assert!(!is_local(n), "{n}");
    }
}
