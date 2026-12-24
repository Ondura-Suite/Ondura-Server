//! The DNS, believed as far as it is signed (DNSSEC).
//!
//! A domain can sign what it says in the DNS. The signatures lead down to it
//! from the root, whose keys are part of this program, so nobody on the way
//! can make up an answer. They are checked here and not left to the DNS
//! server that is asked: that it has checked them is something it says over
//! the same network as everything else.
//!
//! What a name says is one of three things:
//! - signed, also that there is no such record;
//! - not signed, and proven to come from a zone that doesn't sign;
//! - anything else, which is no answer: somebody may have changed it.
//!
//! hickory fetches the replies and does the arithmetic. What they prove is
//! decided in [`proof`].

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex as Lock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hickory_resolver::config::{CLOUDFLARE, NameServerConfig, ProtocolConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::net::xfer::{FirstAnswer, RetryDnsHandle};
use hickory_resolver::net::{DnsError, DnsHandle, NetError};
use hickory_resolver::proto::dnssec::TrustAnchors;
use hickory_resolver::proto::op::{DnsRequestOptions, Query, ResponseCode};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use hickory_resolver::system_conf::{parse_resolv_conf, read_system_conf};
use hickory_resolver::{NameServerPool, PoolContext, TlsConfig};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use proof::{Known, Proof, Reply, Said, Zone};

#[cfg(test)]
pub(crate) mod live;
mod proof;
#[cfg(test)]
pub(crate) mod testzone;
#[cfg(test)]
mod tests;

/// The longest one name may take. Its proof can need a dozen questions.
const LONGEST: Duration = Duration::from_secs(40);
/// Aliases followed for one name.
const MOST_ALIASES: usize = 8;
/// Records that a reply may have beside the answers. The proofs in them come
/// first and are a few at most.
const MOST_BESIDE: usize = 200;
/// DNS servers of a zone that are asked themselves.
const MOST_OWN: usize = 4;
/// Names remembered with the zone that they are in.
const MOST_NAMES: usize = 10_000;
/// The longest, in seconds, that it is remembered.
const REMEMBER: u32 = 3600;

/// What a name says about one type of record, after its aliases.
#[derive(Debug, Clone)]
pub struct Answer {
    /// None at all: there is no such record.
    pub records: Vec<Record>,
    /// Whose records they are: the end of the aliases, or the name itself.
    pub name: Name,
    /// Whether the first alias is signed; `None` without aliases.
    pub alias: Option<bool>,
    /// Whether everything on the way is signed, also that there is nothing.
    pub secure: bool,
    /// Whether the name is there (NXDOMAIN if not), or for a question about
    /// `CNAME` whether it has an address.
    pub exists: bool,
}

/// What there is at a name as far as zones go.
#[derive(Clone)]
enum Cut {
    /// A signed zone begins there.
    Signed(Arc<Zone>),
    /// One that isn't signed begins there, or may do so.
    Open,
    /// Nothing: the name belongs to the zone above.
    None,
}

/// Asks DNS servers and checks the signatures.
#[derive(Clone)]
pub struct Lookups(Arc<Servers>);

type Ask = RetryDnsHandle<NameServerPool<TokioRuntimeProvider>>;

/// How a DNS server on the internet is asked, by its address. `None` if it
/// isn't on the internet.
type Reach = Arc<dyn Fn(IpAddr) -> Option<NameServerConfig> + Send + Sync>;

struct Servers {
    /// All DNS servers together, then each by itself over TCP.
    ask: Vec<Ask>,
    /// For the DNS servers of the zones themselves, if those may be asked.
    reach: Option<Reach>,
    context: Arc<PoolContext>,
    options: DnsRequestOptions,
    anchors: Arc<TrustAnchors>,
    cuts: Lock<HashMap<Name, (Instant, Cut)>>,
}

impl Lookups {
    fn new(servers: Vec<NameServerConfig>, options: ResolverOpts, anchors: Arc<TrustAnchors>) -> Result<Lookups> {
        let options = one_at_a_time(options);
        let mut asking = DnsRequestOptions::default();
        asking.edns_set_dnssec_ok = true;
        asking.edns_payload_len = options.edns_payload_len;
        let context = Arc::new(PoolContext::new(options, TlsConfig::new()?));
        let one_by_one: Vec<_> = servers.iter().map(|s| vec![by_tcp(s)]).collect();
        let ask = std::iter::once(servers).chain(one_by_one).map(|s| asking_all(s, &context)).collect();
        Ok(Lookups(Arc::new(Servers { ask, reach: None, context, options: asking, anchors, cuts: Default::default() })))
    }

    /// Asks the DNS servers of the zones themselves as well where the others
    /// don't pass on what is needed.
    fn and_at_first_hand(mut self, reach: Reach) -> Lookups {
        Arc::get_mut(&mut self.0).expect("nobody else has it yet").reach = Some(reach);
        self
    }

    /// What a name says. An error means that nobody knows: there was no
    /// answer, or one with signatures missing or wrong. Asked for `CNAME` it
    /// only tells where the aliases end and whether there is an address.
    pub async fn ask(&self, name: &Name, wanted: RecordType) -> Result<Answer> {
        let answer = tokio::time::timeout(LONGEST, self.follow(name, wanted)).await.map_err(|_| anyhow!("no answer in time")).and_then(|a| a);
        answer.with_context(|| format!("DNSSEC check of {name} ({wanted})"))
    }

    /// Whether signatures come through that are there. Some DNS servers
    /// remember answers as the first one wanted them who asked, mostly a
    /// program that doesn't care for signatures. So it is asked like that
    /// first, and both a few times: behind one address there may be many.
    async fn keeps_signatures(&self, name: &Name, wanted: RecordType) -> Result<()> {
        let mut plain = self.0.options;
        plain.edns_set_dnssec_ok = false;
        for _ in 0..3 {
            match self.0.ask[0].lookup(Query::query(name.clone(), wanted), plain).first_answer().await {
                Ok(_) | Err(NetError::Dns(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        for _ in 0..3 {
            if !self.ask(name, wanted).await?.secure {
                bail!("{name} doesn't come out as signed");
            }
        }
        Ok(())
    }

    async fn follow(&self, name: &Name, wanted: RecordType) -> Result<Answer> {
        let mut answer = Answer { records: vec![], name: name.clone(), alias: None, secure: true, exists: true };
        answer.name.set_fqdn(true);
        for _ in 0..=MOST_ALIASES {
            let (said, secure) = self.step(&answer.name, wanted).await?;
            answer.secure &= secure;
            match said {
                Said::Alias(to) => {
                    answer.alias.get_or_insert(secure);
                    answer.name = to;
                    continue;
                }
                Said::Records(records) => answer.records = records,
                Said::Nothing { exists } => answer.exists = exists,
            }
            return Ok(answer);
        }
        bail!("too many aliases")
    }

    /// What one name says itself, and whether that is signed. What a reply
    /// has beyond an alias is left aside: that name is asked by itself.
    async fn step(&self, name: &Name, wanted: RecordType) -> Result<(Said, bool)> {
        let mut replies = self.replies(name, wanted);
        let mut within: Option<Arc<Zone>> = None;
        loop {
            let reply = replies.next(within.as_ref().map(|z| &z.name)).await?;
            let mut zones = Vec::new();
            for signer in reply.signers() {
                // One that is out of reach doesn't count. If it would have
                // been needed, it is asked for once more below, which tells
                // why.
                if let Ok(Some(zone)) = self.zone(&signer).await
                    && zone.name == signer
                {
                    zones.push(zone);
                }
            }
            let wrong = match Proof::new(&reply, &zones).says(wanted) {
                Ok(Some(said)) => return Ok((said, true)),
                Ok(None) => None,
                Err(e) => Some(e),
            };
            let Some(wrong) = wrong else { return Ok((reply.unchecked(wanted), false)) };
            match self.zone(name).await {
                // Where nothing is signed, nothing can be wrong with it.
                Ok(None) => return Ok((reply.unchecked(wanted), false)),
                Err(e) if e.is::<NetError>() => return Err(e),
                Err(e) => {
                    replies.reject(&reply, e);
                    // Whoever has signed something there knows more.
                    within = zones.into_iter().filter(|z| z.name.zone_of(name)).max_by_key(|z| z.name.iter().len());
                }
                Ok(zone) => {
                    replies.reject(&reply, wrong);
                    within = zone;
                }
            }
        }
    }

    /// The signed zone that a name is in, or `None` if there is one that
    /// isn't signed on the way to it from the root.
    async fn zone(&self, name: &Name) -> Result<Option<Arc<Zone>>> {
        let mut zone = None;
        for labels in 0..=name.iter().len() {
            match self.cut(&name.trim_to(labels), zone.as_ref()).await? {
                Cut::Signed(next) => zone = Some(next),
                Cut::Open => return Ok(None),
                Cut::None => {}
            }
        }
        Ok(zone)
    }

    /// What there is at a name, by the word of the zone above.
    async fn cut(&self, name: &Name, above: Option<&Arc<Zone>>) -> Result<Cut> {
        let name = name.to_lowercase();
        let known = self.0.cuts.lock().unwrap().get(&name).filter(|(until, _)| Instant::now() < *until).map(|(_, cut)| cut.clone());
        if let Some(cut) = known {
            return Ok(cut);
        }
        let (cut, ttl) = self.find_cut(&name, above).await.with_context(|| format!("the zone of {name}"))?;
        let mut cuts = self.0.cuts.lock().unwrap();
        if cuts.len() >= MOST_NAMES {
            cuts.retain(|_, (until, _)| Instant::now() < *until);
            if cuts.len() >= MOST_NAMES {
                cuts.clear();
            }
        }
        cuts.insert(name, (Instant::now() + Duration::from_secs(ttl.min(REMEMBER).into()), cut.clone()));
        Ok(cut)
    }

    async fn find_cut(&self, name: &Name, above: Option<&Arc<Zone>>) -> Result<(Cut, u32)> {
        let (known, ttl) = match above {
            None => (Known::Anchors(self.0.anchors.clone()), u32::MAX),
            Some(above) => {
                let (said, ttl) = self.settle(name, RecordType::DS, &above.name, |reply| Proof::new(reply, std::slice::from_ref(above)).says(RecordType::DS)).await?;
                let known = match said {
                    Some(Said::Records(ds)) => Known::from_above(ds),
                    // No such top-level domain: the local network may have
                    // it, and there is nothing that it could go against.
                    Some(Said::Nothing { exists: false }) if above.name.is_root() => return Ok((Cut::Open, ttl)),
                    Some(_) => return Ok((Cut::None, ttl)),
                    None => None,
                };
                let Some(known) = known else { return Ok((Cut::Open, ttl)) };
                (known, ttl)
            }
        };
        let (zone, own) = self.settle(name, RecordType::DNSKEY, name, |reply| Zone::open(reply, &known)).await?;
        Ok((Cut::Signed(Arc::new(zone)), ttl.min(own)))
    }

    /// What follows from a reply that holds, and for how many seconds. It is
    /// for the zone to say.
    async fn settle<T>(&self, name: &Name, wanted: RecordType, zone: &Name, judge: impl Fn(&Reply) -> Result<T>) -> Result<(T, u32)> {
        let mut replies = self.replies(name, wanted);
        loop {
            let reply = replies.next(Some(zone)).await?;
            match judge(&reply) {
                Ok(said) => return Ok((said, reply.ttl())),
                Err(e) => replies.reject(&reply, e),
            }
        }
    }

    fn replies<'a>(&'a self, name: &'a Name, wanted: RecordType) -> Replies<'a> {
        Replies { name, wanted, servers: &self.0, asked: 0, wrong: None }
    }
}

impl Servers {
    /// Those of a zone, if they may be asked and can be found.
    async fn of_zone(&self, zone: &Name) -> Option<Ask> {
        let reach = self.reach.as_ref()?;
        let records = async |name: &Name, kind: RecordType| {
            let asked = self.ask[0].lookup(Query::query(name.clone(), kind), self.options).first_answer().await;
            asked.map(|m| m.into_message().answers).unwrap_or_default()
        };
        let names = records(zone, RecordType::NS).await.into_iter().filter_map(|r| if let RData::NS(at) = r.data { Some(at.0) } else { None });
        let names: Vec<Name> = names.take(MOST_OWN).collect();
        for kind in [RecordType::A, RecordType::AAAA] {
            let found = futures::future::join_all(names.iter().map(|n| records(n, kind))).await;
            let servers: Vec<_> = found.iter().flatten().filter_map(|r| reach(r.data.ip_addr()?)).take(MOST_OWN).collect();
            if !servers.is_empty() {
                return Some(asking_all(servers, &self.context));
            }
        }
        None
    }
}

/// All of these DNS servers together, as hickory sees fit.
fn asking_all(servers: Vec<NameServerConfig>, context: &Arc<PoolContext>) -> Ask {
    let pool = NameServerPool::from_config(servers, context.clone(), TokioRuntimeProvider::default());
    RetryDnsHandle::new(pool, context.options.attempts)
}

/// The replies to one question, for as long as they don't hold: first that of
/// all DNS servers together, then that of each by itself over TCP. One may
/// have lost the signatures where another hasn't. At last whoever has it at
/// first hand is asked.
struct Replies<'a> {
    name: &'a Name,
    wanted: RecordType,
    servers: &'a Servers,
    asked: usize,
    /// What was wrong with the first one.
    wrong: Option<anyhow::Error>,
}

impl Replies<'_> {
    /// `zone` is the one that knows, as far as that is known.
    async fn next(&mut self, zone: Option<&Name>) -> Result<Reply> {
        while let Some(ask) = self.servers.ask.get(self.asked) {
            self.asked += 1;
            match self.reply(ask).await {
                Ok(reply) => return Ok(reply),
                // If nobody answers, that has been tried a few times already.
                Err(e) if self.wrong.is_none() && e.is::<NetError>() => return Err(e),
                Err(e) => self.none(e),
            }
        }
        // Where mail goes is only for the DNS servers of this machine to say:
        // they may have an answer of their own for the local network.
        let anywhere = matches!(self.wanted, RecordType::DS | RecordType::DNSKEY | RecordType::CNAME | RecordType::TLSA);
        if let Some(zone) = zone.filter(|_| anywhere && self.asked == self.servers.ask.len()) {
            self.asked += 1;
            if let Some(ask) = self.servers.of_zone(zone).await {
                match self.reply(&ask).await {
                    Ok(reply) => return Ok(reply),
                    Err(e) => self.none(e),
                }
            }
        }
        Err(self.wrong.take().unwrap_or_else(|| anyhow!("no DNS server")))
    }

    fn none(&mut self, why: anyhow::Error) {
        debug!("DNSSEC: {} {} has no reply at try {}: {why:#}", self.name, self.wanted, self.asked);
        self.wrong.get_or_insert(why);
    }

    fn reject(&mut self, reply: &Reply, why: anyhow::Error) {
        debug!("DNSSEC: {} {} doesn't hold at try {}: {why:#} ({})", self.name, self.wanted, self.asked, reply.kinds());
        self.wrong.get_or_insert(why);
    }

    async fn reply(&self, ask: &Ask) -> Result<Reply> {
        let asked = ask.lookup(Query::query(self.name.clone(), self.wanted), self.servers.options).first_answer().await;
        let (code, answers, mut authorities) = match asked {
            Ok(m) => {
                let m = m.into_message();
                (m.metadata.response_code, m.answers, m.authorities)
            }
            Err(NetError::Dns(DnsError::NoRecordsFound(none))) => (none.response_code, vec![], none.authorities.map(|a| a.to_vec()).unwrap_or_default()),
            Err(NetError::Dns(DnsError::ResponseCode(code))) => (code, vec![], vec![]),
            Err(e) => return Err(e.into()),
        };
        if !matches!(code, ResponseCode::NoError | ResponseCode::NXDomain) {
            bail!("the DNS server says {code}");
        }
        authorities.truncate(MOST_BESIDE);
        Ok(Reply { name: self.name.clone(), answers, authorities, exists: code != ResponseCode::NXDomain })
    }
}

/// Whether signatures can be checked here at the moment.
pub enum Ready {
    Yes(Lookups),
    /// It worked until a moment ago. Nobody knows yet whether that is over
    /// (another DNS server, say) or somebody is holding the signatures back.
    Wait,
    /// The DNS servers don't pass signatures on.
    No,
}

/// When it is tried out whether signatures come through.
pub(crate) struct Times {
    /// Again while all is well. The DNS servers may have changed, and what
    /// has been checked is forgotten.
    keep: Duration,
    /// Again after a look-up has failed.
    soon: Duration,
    /// Again while it doesn't work.
    later: Duration,
    /// How long it is waited for when it no longer works.
    patience: Duration,
    /// The longest a try may take with one DNS server.
    longest: Duration,
}

pub(crate) const TIMES: Times = Times {
    keep: Duration::from_secs(3600),
    soon: Duration::from_secs(60),
    later: Duration::from_secs(900),
    patience: Duration::from_secs(3600),
    longest: Duration::from_secs(30),
};

/// Where the DNS servers are read from.
type Source = Box<dyn Fn() -> Result<(Vec<NameServerConfig>, ResolverOpts)> + Send + Sync>;

/// The DNS servers of this machine, and whether signatures come through them.
/// Many a router and provider drops them: every signed domain would look as
/// if somebody had changed its answers.
pub struct Dnssec {
    source: Source,
    reach: Reach,
    anchors: Arc<TrustAnchors>,
    /// A signed name and one that isn't: both have to come out right.
    signed: (Name, RecordType),
    unsigned: (Name, RecordType),
    times: Times,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    lookups: Option<Lookups>,
    tried: Option<Instant>,
    /// A look-up has failed since.
    doubt: bool,
    /// Since when it doesn't work any more, after it did.
    lost: Option<Instant>,
}

impl Dnssec {
    /// With the DNS servers of this machine.
    pub fn system() -> Dnssec {
        let name = |n: &str| Name::from_ascii(n).expect("a name");
        Dnssec {
            source: Box::new(system_servers),
            reach: Arc::new(|ip| crate::fetch::is_public(ip).then(|| NameServerConfig::udp_and_tcp(ip))),
            anchors: Arc::new(TrustAnchors::default()),
            signed: (name("com."), RecordType::SOA),
            unsigned: (name("gmail.com."), RecordType::MX),
            times: TIMES,
            state: Default::default(),
        }
    }

    pub async fn ready(&self) -> Ready {
        let mut state = self.state.lock().await;
        let waiting = |s: &State| s.lost.is_some_and(|t| t.elapsed() < self.times.patience);
        let due = match state.tried.map(|t| t.elapsed()) {
            None => true,
            Some(age) if state.lookups.is_some() => age >= self.times.keep || (state.doubt && age >= self.times.soon),
            Some(age) => age >= if waiting(&state) { self.times.soon } else { self.times.later },
        };
        if due {
            let before = state.tried.is_none() || state.lookups.is_some();
            let tried = self.open().await;
            state.tried = Some(Instant::now());
            state.doubt = false;
            match tried {
                Ok(lookups) => {
                    if state.lookups.replace(lookups).is_none() {
                        info!("DNSSEC: signatures come through, so outgoing mail uses DANE");
                    }
                    state.lost = None;
                }
                Err(e) => {
                    if state.lookups.take().is_some() {
                        state.lost = Some(Instant::now());
                        warn!("DNSSEC: signatures no longer come through, so outgoing mail waits for up to {} minutes: {e:#}", self.times.patience.as_secs() / 60);
                    } else if before {
                        warn!("DNSSEC: the DNS servers of this machine don't pass on signatures, so outgoing mail goes without DANE: {e:#}");
                    } else if state.lost.is_some() && !waiting(&state) {
                        state.lost = None;
                        warn!("DNSSEC: signatures still don't come through, so outgoing mail goes without DANE from now on: {e:#}");
                    }
                }
            }
        }
        match &state.lookups {
            Some(lookups) => Ready::Yes(lookups.clone()),
            None if waiting(&state) => Ready::Wait,
            None => Ready::No,
        }
    }

    /// Tells that a look-up has failed: it may be due to the DNS server.
    pub async fn doubt(&self) {
        self.state.lock().await.doubt = true;
    }

    /// Look-ups by those of the DNS servers that pass signatures on.
    pub async fn open(&self) -> Result<Lookups> {
        let mut good = Vec::new();
        let mut last = anyhow!("no DNS server");
        for (server, result) in self.servers().await? {
            match result {
                Ok(()) => good.push(server),
                Err(e) => last = e.context(format!("DNS server {}", server.ip)),
            }
        }
        if good.is_empty() {
            return Err(last);
        }
        Ok(Lookups::new(good, (self.source)()?.1, self.anchors.clone())?.and_at_first_hand(self.reach.clone()))
    }

    /// The DNS servers, each with what is wrong if signatures don't come
    /// through it.
    pub async fn servers(&self) -> Result<Vec<(NameServerConfig, Result<()>)>> {
        let (servers, options) = (self.source)()?;
        let tries = servers.into_iter().map(|s| async {
            let works = tokio::time::timeout(self.times.longest, self.works(s.clone(), options.clone())).await;
            (s, works.unwrap_or_else(|_| Err(anyhow!("no answer in time"))))
        });
        Ok(futures::future::join_all(tries).await)
    }

    async fn works(&self, server: NameServerConfig, options: ResolverOpts) -> Result<()> {
        // Signed answers are often too long for anything but TCP. Without it
        // some domains would come out right and others never.
        let by_tcp = Lookups::new(vec![by_tcp(&server)], options.clone(), self.anchors.clone())?;
        let lookups = Lookups::new(vec![server], options, self.anchors.clone())?;
        let (known, kind) = (&self.signed.0, self.signed.1);
        // A name that isn't there, and that nobody has asked for before.
        let new = Name::from_ascii(format!("mail.{:016x}.", rand::random::<u64>()))?;
        let (signed, nothing, unsigned, tcp) = tokio::join!(
            lookups.keeps_signatures(known, kind),
            lookups.keeps_signatures(&new, RecordType::MX),
            lookups.ask(&self.unsigned.0, self.unsigned.1),
            by_tcp.ask(known, kind)
        );
        signed.and(nothing)?;
        unsigned?;
        tcp.context("over TCP").map(drop)
    }
}

/// A DNS server to be asked over TCP only.
fn by_tcp(server: &NameServerConfig) -> NameServerConfig {
    let mut server = server.clone();
    server.connections.retain(|c| matches!(c.protocol, ProtocolConfig::Tcp));
    server
}

/// The DNS servers from /etc/resolv.conf, or Cloudflare's if there are none.
pub fn system_dns() -> (ResolverConfig, ResolverOpts) {
    read_system_conf().unwrap_or_else(|_| (ResolverConfig::udp_and_tcp(&CLOUDFLARE), ResolverOpts::default()))
}

/// Of several DNS servers hickory asks two at the same time. If both have a
/// reply that is too long for UDP, it gives up without having tried TCP
/// (0.26.3). One after the other it does try.
pub fn one_at_a_time(mut options: ResolverOpts) -> ResolverOpts {
    options.num_concurrent_reqs = 1;
    options
}

fn system_servers() -> Result<(Vec<NameServerConfig>, ResolverOpts)> {
    let (mut config, mut options) = system_dns();
    // systemd-resolved doesn't pass signatures on. The DNS servers that it
    // asks are in a file made for programs like this one.
    let stub = |s: &NameServerConfig| matches!(s.ip.to_string().as_str(), "127.0.0.53" | "127.0.0.54");
    if config.name_servers().iter().all(stub)
        && let Ok(text) = std::fs::read("/run/systemd/resolve/resolv.conf")
        && let Ok(behind) = parse_resolv_conf(text)
    {
        (config, options) = behind;
    }
    Ok((config.name_servers().to_vec(), options))
}

/// Names that are known in a local network at most. The DNS proper can only
/// say that they don't exist, and what the local DNS server says isn't
/// signed.
pub fn is_local(name: &str) -> bool {
    const LOCAL: [&str; 18] = [
        "alt", "corp", "domain", "example", "home", "internal", "intra", "intranet", "invalid", "lan", "local", "localdomain", "localhost", "mail", "onion", "private", "test", "workgroup",
    ];
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    match name.rsplit_once('.') {
        Some((_, top)) => LOCAL.contains(&top) || name.ends_with(".home.arpa") || name.parse::<std::net::IpAddr>().is_ok(),
        None => true,
    }
}
