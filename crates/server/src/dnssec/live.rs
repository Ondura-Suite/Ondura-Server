//! What comes out for real domains, next to what Unbound says about them.
//! That takes the internet and an Unbound that checks signatures, so it only
//! runs when somebody asks for it (`.github/workflows/dnssec.yml`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::sync::Mutex;

use futures::StreamExt;
use hickory_resolver::proto::op::{Edns, Message};
use hickory_resolver::proto::rr::RData;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::testzone::name;
use super::*;

const DOMAINS: &str = include_str!("domains.txt");

fn domains() -> impl Iterator<Item = &'static str> {
    DOMAINS.lines().filter(|l| !l.starts_with('#')).flat_map(str::split_whitespace)
}

fn setting(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or(default.into())
}

/// An answer, without what is another one every time.
#[derive(Debug, PartialEq)]
struct Seen {
    secure: bool,
    exists: bool,
    records: BTreeSet<String>,
}

impl Seen {
    fn new(kind: RecordType, secure: bool, exists: bool, records: &[Record]) -> Seen {
        let address = matches!(kind, RecordType::A | RecordType::AAAA);
        let text = |r: &Record| if address { "an address".into() } else { r.data.to_string().to_lowercase() };
        Seen { secure, exists, records: records.iter().filter(|r| r.record_type() == kind).map(text).collect() }
    }
}

/// What Unbound says, or what it has heard if it isn't to check that. `None`
/// if it doesn't believe it, or has heard nothing.
async fn unbound(at: SocketAddr, name: &Name, kind: RecordType, check: bool) -> Result<Option<Seen>> {
    let mut m = Message::query();
    m.metadata.recursion_desired = true;
    m.metadata.checking_disabled = !check;
    m.add_query(Query::query(name.clone(), kind));
    m.edns.get_or_insert_with(Edns::new).set_dnssec_ok(true);
    let m = m.to_vec()?;
    let mut tcp = TcpStream::connect(at).await?;
    tcp.write_all(&[&(m.len() as u16).to_be_bytes()[..], &m].concat()).await?;
    let mut reply = vec![0; tcp.read_u16().await?.into()];
    tcp.read_exact(&mut reply).await?;
    let m = Message::from_vec(&reply)?;
    let code = m.metadata.response_code;
    let known = matches!(code, ResponseCode::NoError | ResponseCode::NXDomain);
    Ok(known.then(|| Seen::new(kind, m.metadata.authentic_data, code == ResponseCode::NoError, &m.answers)))
}

#[derive(Default)]
struct Notes {
    /// Mail servers that have had their turn.
    hosts: HashSet<String>,
    counts: BTreeMap<String, usize>,
    different: Vec<String>,
}

/// Looks something up both ways. A difference counts if it stays: one of the
/// two may have waited in vain.
async fn compare(lookups: &Lookups, judge: SocketAddr, name: &Name, kind: RecordType, notes: &Mutex<Notes>) -> Option<Answer> {
    let unbound = async |check| tokio::time::timeout(Duration::from_secs(60), unbound(judge, name, kind, check)).await.ok().and_then(Result::ok).flatten();
    let (mut last, mut alone) = (String::new(), false);
    for wait in [1, 3, 9, 0] {
        let (ours, theirs) = tokio::join!(lookups.ask(name, kind), unbound(true));
        let seen = ours.as_ref().ok().map(|a| Seen::new(kind, a.secure, a.exists, &a.records));
        if seen == theirs {
            let how = match &seen {
                None => "unknown",
                Some(s) if s.secure => "signed",
                Some(_) => "open",
            };
            *notes.lock().unwrap().counts.entry(format!("{kind} {how}")).or_default() += 1;
            return ours.ok();
        }
        // Unbound has no say where it doesn't get through to anybody.
        alone = seen.is_some() && theirs.is_none() && unbound(false).await.is_none();
        last = format!("{name} {kind}: {}, Unbound: {theirs:?}", ours.map_or_else(|e| format!("{e:#}"), |_| format!("{seen:?}")));
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    let mut notes = notes.lock().unwrap();
    if alone {
        *notes.counts.entry(format!("{kind} only here")).or_default() += 1;
    } else {
        notes.different.push(last);
    }
    None
}

async fn mail_of(domain: &str, lookups: &Lookups, judge: SocketAddr, notes: &Mutex<Notes>) {
    let domain = name(&format!("{domain}."));
    let Some(mx) = compare(lookups, judge, &domain, RecordType::MX, notes).await else { return };
    let mut hosts: Vec<Name> = mx.records.iter().filter_map(|r| if let RData::MX(m) = &r.data { Some(m.exchange.clone()) } else { None }).collect();
    if hosts.is_empty() {
        hosts.push(domain);
    }
    for host in hosts.iter().filter(|h| !h.is_root()).take(5) {
        if !notes.lock().unwrap().hosts.insert(host.to_ascii().to_lowercase()) {
            continue;
        }
        let (a, aaaa) = tokio::join!(compare(lookups, judge, host, RecordType::A, notes), compare(lookups, judge, host, RecordType::AAAA, notes));
        if a.or(aaaa).is_some_and(|a| a.secure) {
            compare(lookups, judge, &name("_25._tcp").append_domain(host).unwrap(), RecordType::TLSA, notes).await;
        }
    }
}

/// With the DNS servers of this machine, or the one in `DNS_SERVER`.
pub fn dnssec() -> Dnssec {
    let mut dnssec = Dnssec::system();
    if let Ok(server) = std::env::var("DNS_SERVER") {
        let server = NameServerConfig::udp_and_tcp(server.parse().unwrap());
        dnssec.source = Box::new(move || Ok((vec![server.clone()], ResolverOpts::default())));
    }
    dnssec
}

/// Shows where a reply didn't hold and somebody had to be asked again.
fn show_doubts() {
    let _ = tracing_subscriber::fmt().with_env_filter("ondura_server::dnssec=debug").with_test_writer().try_init();
}

#[tokio::test]
#[ignore = "needs the internet and Unbound"]
async fn live_like_unbound() {
    show_doubts();
    let judge = setting("UNBOUND", "127.0.0.1:53").parse().unwrap();
    let mut different = 0;
    // Mostly there are two of the same kind.
    for server in setting("DNS_SERVERS", "127.0.0.1 1.1.1.1,1.0.0.1 8.8.8.8,8.8.4.4 9.9.9.9,149.112.112.112").split_whitespace() {
        let configs: Vec<_> = server.split(',').map(|s| NameServerConfig::udp_and_tcp(s.parse().unwrap())).collect();
        for config in &configs {
            Dnssec::system().works(config.clone(), ResolverOpts::default()).await.unwrap();
        }
        let lookups = Lookups::new(configs, ResolverOpts::default(), Arc::default()).unwrap();
        let (notes, start) = (Mutex::<Notes>::default(), Instant::now());
        futures::stream::iter(domains()).for_each_concurrent(20, |d| mail_of(d, &lookups, judge, &notes)).await;
        let notes = notes.into_inner().unwrap();
        println!("\n{server} ({} s): {:?}", start.elapsed().as_secs(), notes.counts);
        notes.different.iter().for_each(|d| println!("  {d}"));
        different += notes.different.len();
    }
    assert_eq!(different, 0);
}

/// What the command says about them.
#[tokio::test]
#[ignore = "needs the internet"]
async fn live_report() {
    show_doubts();
    let (domains, dnssec): (Vec<String>, _) = (domains().map(String::from).collect(), dnssec());
    if let Err(e) = dnssec.open().await {
        return println!("no signatures here: {e:#}");
    }
    let (mut published, start) = (0, Instant::now());
    for some in domains.chunks(40) {
        let said = crate::smtp::outbound::dane_report(&Default::default(), &dnssec, some).await.unwrap();
        println!("{said}\n({} s)", start.elapsed().as_secs());
        published += said.matches("a certificate as published").count();
        assert!(said.contains("passes DNSSEC signatures on"));
    }
    assert!(published > 50, "{published}");
}
