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
use std::sync::{Arc, Mutex as Lock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hickory_resolver::config::{CLOUDFLARE, NameServerConfig, ProtocolConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::net::xfer::{FirstAnswer, RetryDnsHandle};
use hickory_resolver::net::{DnsError, DnsHandle, NetError};
use hickory_resolver::proto::dnssec::TrustAnchors;
use hickory_resolver::proto::op::{DnsRequestOptions, Query, ResponseCode};
use hickory_resolver::proto::rr::{Name, Record, RecordType};
use hickory_resolver::system_conf::{parse_resolv_conf, read_system_conf};
use hickory_resolver::{NameServerPool, PoolContext, TlsConfig};
use tokio::sync::Mutex;
use tracing::{info, warn};

use proof::{Known, Proof, Reply, Said, Zone};

#[cfg(test)]
mod live;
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
    /// Whether the name is there (NXDOMAIN if not).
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

struct Servers {
    ask: RetryDnsHandle<NameServerPool<TokioRuntimeProvider>>,
    options: DnsRequestOptions,
    anchors: Arc<TrustAnchors>,
    cuts: Lock<HashMap<Name, (Instant, Cut)>>,
}

impl Lookups {
    fn new(servers: Vec<NameServerConfig>, options: ResolverOpts, anchors: Arc<TrustAnchors>) -> Result<Lookups> {
        let mut asking = DnsRequestOptions::default();
        asking.edns_set_dnssec_ok = true;
        asking.edns_payload_len = options.edns_payload_len;
        let attempts = options.attempts;
        let context = PoolContext::new(options, TlsConfig::new()?);
        let pool = NameServerPool::from_config(servers, Arc::new(context), TokioRuntimeProvider::default());
        Ok(Lookups(Arc::new(Servers { ask: RetryDnsHandle::new(pool, attempts), options: asking, anchors, cuts: Default::default() })))
    }

    /// What a name says. An error means that nobody knows: there was no
    /// answer, or one with signatures missing or wrong.
    pub async fn ask(&self, name: &Name, wanted: RecordType) -> Result<Answer> {
        let answer = tokio::time::timeout(LONGEST, self.follow(name, wanted)).await.map_err(|_| anyhow!("no answer in time")).and_then(|a| a);
        answer.with_context(|| format!("DNSSEC check of {name} ({wanted})"))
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
        let reply = self.reply(name, wanted).await?;
        let mut zones = Vec::new();
        for signer in reply.signers() {
            // One that is out of reach doesn't count. If it would have been
            // needed, it is asked for once more below, which tells why.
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
        // Where nothing is signed, nothing can be wrong with it.
        match wrong {
            Some(e) if self.zone(name).await?.is_some() => Err(e),
            _ => Ok((reply.unchecked(wanted), false)),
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
                let reply = self.reply(name, RecordType::DS).await?;
                let said = Proof::new(&reply, std::slice::from_ref(above)).says(RecordType::DS)?;
                let known = match said {
                    Some(Said::Records(ds)) => Known::from_above(ds),
                    // No such top-level domain: the local network may have
                    // it, and there is nothing that it could go against.
                    Some(Said::Nothing { exists: false }) if above.name.is_root() => return Ok((Cut::Open, reply.ttl())),
                    Some(_) => return Ok((Cut::None, reply.ttl())),
                    None => None,
                };
                let Some(known) = known else { return Ok((Cut::Open, reply.ttl())) };
                (known, reply.ttl())
            }
        };
        let reply = self.reply(name, RecordType::DNSKEY).await?;
        Ok((Cut::Signed(Arc::new(Zone::open(&reply, &known)?)), ttl.min(reply.ttl())))
    }

    async fn reply(&self, name: &Name, wanted: RecordType) -> Result<Reply> {
        let asked = self.0.ask.lookup(Query::query(name.clone(), wanted), self.0.options).first_answer().await;
        let (code, answers, mut authorities) = match asked {
            Ok(m) => {
                let m = m.into_message();
                (m.metadata.response_code, m.answers, m.authorities)
            }
            Err(NetError::Dns(DnsError::NoRecordsFound(none))) => (none.response_code, vec![], none.authorities.map(|a| a.to_vec()).unwrap_or_default()),
            Err(e) => return Err(e.into()),
        };
        if !matches!(code, ResponseCode::NoError | ResponseCode::NXDomain) {
            bail!("the DNS server says {code}");
        }
        authorities.truncate(MOST_BESIDE);
        Ok(Reply { name: name.clone(), answers, authorities, exists: code != ResponseCode::NXDomain })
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
    /// The longest a try may take.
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
            let tried = tokio::time::timeout(self.times.longest, self.open()).await.unwrap_or_else(|_| Err(anyhow!("no answer in time")));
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
        Lookups::new(good, (self.source)()?.1, self.anchors.clone())
    }

    /// The DNS servers, each with what is wrong if signatures don't come
    /// through it.
    pub async fn servers(&self) -> Result<Vec<(NameServerConfig, Result<()>)>> {
        let (servers, options) = (self.source)()?;
        Ok(futures::future::join_all(servers.into_iter().map(|s| async { (s.clone(), self.works(s, options.clone()).await) })).await)
    }

    async fn works(&self, server: NameServerConfig, options: ResolverOpts) -> Result<()> {
        // Signed answers are often too long for anything but TCP. Without it
        // some domains would come out right and others never.
        let mut by_tcp = server.clone();
        by_tcp.connections.retain(|c| matches!(c.protocol, ProtocolConfig::Tcp));
        let lookups = Lookups::new(vec![server], options.clone(), self.anchors.clone())?;
        let by_tcp = Lookups::new(vec![by_tcp], options, self.anchors.clone())?;
        let (signed, unsigned, tcp) = tokio::join!(lookups.ask(&self.signed.0, self.signed.1), lookups.ask(&self.unsigned.0, self.unsigned.1), by_tcp.ask(&self.signed.0, self.signed.1));
        if !signed?.secure {
            bail!("{} isn't signed", self.signed.0);
        }
        unsigned?;
        tcp.context("over TCP").map(drop)
    }
}

/// The DNS servers from /etc/resolv.conf, or Cloudflare's if there are none
/// (as for all other look-ups, see `run`).
fn system_servers() -> Result<(Vec<NameServerConfig>, ResolverOpts)> {
    let taken = |(config, options): (ResolverConfig, ResolverOpts)| (config.name_servers().to_vec(), options);
    let Ok(system) = read_system_conf() else {
        return Ok(taken((ResolverConfig::udp_and_tcp(&CLOUDFLARE), ResolverOpts::default())));
    };
    // systemd-resolved doesn't pass signatures on. The DNS servers that it
    // asks are in a file made for programs like this one.
    let stub = |s: &NameServerConfig| matches!(s.ip.to_string().as_str(), "127.0.0.53" | "127.0.0.54");
    if system.0.name_servers().iter().all(stub)
        && let Ok(text) = std::fs::read("/run/systemd/resolve/resolv.conf")
        && let Ok(behind) = parse_resolv_conf(text)
    {
        return Ok(taken(behind));
    }
    Ok(taken(system))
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
