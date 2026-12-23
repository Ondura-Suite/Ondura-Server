//! The built-in STUN/TURN server for Meet calls.
//!
//! Browsers in a call connect to each other directly (WebRTC). Across
//! routers they first need to learn their public address (STUN), and when
//! neither side can reach the other – mobile networks, strict firewalls,
//! carrier-grade NAT – the media goes through a relay (TURN). Without either
//! both sides wait for each other forever.
//!
//! The server listens on UDP `[turn] listen` (3478 by default) and relays on
//! the ports `min_port`–`max_port`, announced under `public_ip` or the address
//! the host name resolves to. Signed-in browsers and meeting guests get
//! time-limited credentials (the "TURN REST API" scheme: the user name is the
//! expiry time and whose they are, the password its HMAC with a secret kept
//! in `meta`), so no password ever has to be configured.
//!
//! The `turn` crate speaks the protocol; what gets to it is decided by
//! [`Relay`].

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ring::hmac;
use serde_json::{Value, json};
use stun::attributes::{ATTR_EVEN_PORT, ATTR_MESSAGE_INTEGRITY, ATTR_MESSAGE_INTEGRITY_SHA256, ATTR_NONCE, ATTR_PASSWORD_ALGORITHMS, ATTR_REALM, ATTR_RESERVATION_TOKEN, ATTR_USERNAME, ATTR_XOR_PEER_ADDRESS};
use stun::error_code::{CODE_STALE_NONCE, CODE_UNAUTHORIZED, ErrorCode, ErrorCodeAttribute};
use stun::message::{CLASS_ERROR_RESPONSE, CLASS_INDICATION, CLASS_REQUEST, METHOD_ALLOCATE, METHOD_BINDING, METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION, METHOD_REFRESH, METHOD_SEND, Message, MessageType};
use stun::textattrs::{Nonce, Realm};
use tracing::{debug, info, warn};
use turn::allocation::allocation_manager::{Manager, ManagerConfig};
use turn::allocation::five_tuple::FiveTuple;
use turn::proto::chandata::ChannelData;

use crate::app::Shared;
use crate::fetch::is_own;
use crate::store::now;

/// Key in `meta` with the secret that signs the credentials.
pub(crate) const SECRET_KEY: &str = "turn_secret";
/// How long credentials handed to a browser stay valid.
const VALID_FOR: Duration = Duration::from_secs(24 * 3600);
const REALM: &str = "ondura";

/// The address the relay announces while the service runs.
static RUNNING: Mutex<Option<(Ipv4Addr, u16)>> = Mutex::new(None);

fn running() -> Option<(Ipv4Addr, u16)> {
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_running(v: Option<(Ipv4Addr, u16)>) {
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = v;
}

fn secret(app: &Shared) -> Result<String> {
    if let Some(s) = app.store.meta_secret(SECRET_KEY)?.filter(|s| s.len() >= 32) {
        return Ok(s);
    }
    let mut b = [0u8; 32];
    rand::fill(&mut b);
    let s = hex::encode(b);
    app.store.set_meta_secret(SECRET_KEY, &s)?;
    Ok(s)
}

/// Whether an address can be reached from the internet.
fn is_public(ip: Ipv4Addr) -> bool {
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_documentation() || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64))
}

/// The address the relay announces: `public_ip`, or what the host name
/// resolves to.
async fn public_ip(app: &Shared) -> Result<Ipv4Addr> {
    if let Some(ip) = app.cfg.turn.public_ip {
        return Ok(ip);
    }
    let found: Vec<Ipv4Addr> = tokio::net::lookup_host((app.cfg.hostname.as_str(), 3478))
        .await
        .with_context(|| format!("can't resolve {} for the relay address; set [turn] public_ip", app.cfg.hostname))?
        .filter_map(|a| match a.ip() {
            IpAddr::V4(v) => Some(v),
            IpAddr::V6(_) => None,
        })
        .collect();
    if let Some(ip) = found.iter().copied().find(|ip| is_public(*ip)) {
        return Ok(ip);
    }
    match found.first() {
        Some(ip) => {
            warn!("{} resolves to {ip} here, which the internet can't reach; calls relayed by this server only work in that network. Set [turn] public_ip to the public address", app.cfg.hostname);
            Ok(*ip)
        }
        None => bail!("{} has no IPv4 address for the relay; set [turn] public_ip", app.cfg.hostname),
    }
}

/// Clears the announced address when the service ends or is stopped.
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        set_running(None);
    }
}

/// What kind of address a caller asks the relay to send to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    /// The machine itself, or not the address of a single other machine.
    Never,
    /// A private network, usually the one around the server.
    Private,
    Public,
}

/// Where an address is. Whoever is in a call (a guest of a meeting too) names
/// the addresses, so without a rule the relay is a way into whatever the
/// server can reach over UDP: its own services and the network behind it.
///
/// Never the machine itself (loopback, and its own addresses other than the
/// relay ports, where the other side of a call may be relayed as well),
/// nor link-local, multicast or broadcast addresses.
fn place(to: SocketAddr, relay: Ipv4Addr, ports: (u16, u16), own: &dyn Fn(Ipv4Addr) -> bool) -> Place {
    let ip = match to.ip() {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v) => v,
            // The relay is IPv4 only.
            None => return Place::Never,
        },
    };
    let first = ip.octets()[0];
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_link_local() || first == 0 || first >= 240 {
        return Place::Never;
    }
    if ip == relay || own(ip) {
        return if (ports.0..=ports.1).contains(&to.port()) { Place::Public } else { Place::Never };
    }
    if is_public(ip) { Place::Public } else { Place::Private }
}

/// Whether the relay sends to an address for a caller: to private networks
/// only with `[turn] private_peers`, and for a guest only to where someone
/// signed in waits for them.
fn may_send(to: SocketAddr, guest: bool, relay: Ipv4Addr, ports: (u16, u16), private: bool, own: &dyn Fn(Ipv4Addr) -> bool) -> bool {
    match place(to, relay, ports, own) {
        Place::Never => false,
        Place::Private => private && (!guest || waits_there(to)),
        Place::Public => true,
    }
}

/// Private addresses signed-in people wait at in their calls, by whom, and
/// when each was last named or used.
static NAMED: Mutex<Option<HashMap<SocketAddr, (i64, Instant)>>> = Mutex::new(None);
/// How long after its last use a named address is forgotten.
const KEEP_NAMED: Duration = Duration::from_secs(3600);
/// Addresses kept for one person: a few for everyone in a large call.
const NAMED_EACH: usize = 200;

/// Takes the private addresses out of a connection message that `id` sent to
/// someone in a call (`{ ice: { candidate } }` or `{ sdp: { sdp } }`), see
/// [`reachable`]. Guests' addresses are not taken.
pub fn heard(id: i64, data: &Value) {
    if id <= 0 {
        return;
    }
    let lines = [&data["ice"]["candidate"], &data["sdp"]["sdp"]].into_iter().filter_map(Value::as_str).flat_map(str::lines);
    let found: Vec<SocketAddr> = lines.filter_map(candidate).filter(|a| matches!(a.ip(), IpAddr::V4(ip) if !is_public(ip))).take(NAMED_EACH).collect();
    if found.is_empty() {
        return;
    }
    let mut g = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    let named = g.get_or_insert_default();
    named.retain(|_, (_, at)| at.elapsed() < KEEP_NAMED);
    for a in found {
        if !named.contains_key(&a) {
            let theirs = || named.iter().filter(|(_, (by, _))| *by == id);
            if theirs().count() >= NAMED_EACH
                && let Some(oldest) = theirs().min_by_key(|(_, (_, at))| *at).map(|(a, _)| *a)
            {
                named.remove(&oldest);
            }
        }
        named.insert(a, (id, Instant::now()));
    }
}

/// The address in a candidate line (RFC 8839, 5.1):
/// `candidate:1 1 udp 2122260223 192.168.1.5 50000 typ host …`.
fn candidate(line: &str) -> Option<SocketAddr> {
    let mut words = line.split_once("candidate:")?.1.split_ascii_whitespace();
    let transport = words.nth(2)?;
    let ip: IpAddr = words.nth(1)?.parse().ok()?;
    let port = words.next()?.parse().ok()?;
    transport.eq_ignore_ascii_case("udp").then(|| SocketAddr::new(ip.to_canonical(), port))
}

/// Whether someone signed in waits at this private address for the other side
/// of a call. A guest's relay sends to no other: they get to the person they
/// talk to, and not to the printers and routers next to them.
fn waits_there(to: SocketAddr) -> bool {
    let to = SocketAddr::new(to.ip().to_canonical(), to.port());
    let mut g = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, at)) = g.as_mut().and_then(|n| n.get_mut(&to)) else { return false };
    if at.elapsed() >= KEEP_NAMED {
        return false;
    }
    *at = Instant::now();
    true
}

/// Whether the relay sends to an address for a caller (`true`: for a guest).
type PeerRule = Arc<dyn Fn(SocketAddr, bool) -> bool + Send + Sync>;

/// A relay socket that sends only where the rule allows; anything else is
/// dropped as a network would drop it.
struct Guarded {
    inner: Arc<dyn webrtc_util::Conn + Send + Sync>,
    allowed: PeerRule,
    guest: bool,
}

type ConnResult<T> = std::result::Result<T, webrtc_util::Error>;

#[async_trait::async_trait]
impl webrtc_util::Conn for Guarded {
    async fn connect(&self, addr: SocketAddr) -> ConnResult<()> {
        self.inner.connect(addr).await
    }
    async fn recv(&self, buf: &mut [u8]) -> ConnResult<usize> {
        self.inner.recv(buf).await
    }
    async fn recv_from(&self, buf: &mut [u8]) -> ConnResult<(usize, SocketAddr)> {
        self.inner.recv_from(buf).await
    }
    async fn send(&self, buf: &[u8]) -> ConnResult<usize> {
        self.inner.send(buf).await
    }
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> ConnResult<usize> {
        if !(self.allowed)(target, self.guest) {
            return Ok(buf.len());
        }
        self.inner.send_to(buf, target).await
    }
    fn local_addr(&self) -> ConnResult<SocketAddr> {
        self.inner.local_addr()
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }
    async fn close(&self) -> ConnResult<()> {
        self.inner.close().await
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Who the request being handled comes from, for [`Relays`].
#[derive(Clone, Copy)]
struct Asking {
    guest: bool,
    /// Whether they can have one more port.
    more: bool,
}

/// Relay sockets from the port range, each behind the peer rule.
struct Relays {
    range: turn::relay::relay_range::RelayAddressGeneratorRanges,
    allowed: PeerRule,
    asking: Arc<Mutex<Asking>>,
}

#[async_trait::async_trait]
impl turn::relay::RelayAddressGenerator for Relays {
    fn validate(&self) -> std::result::Result<(), turn::Error> {
        self.range.validate()
    }
    fn supports_family(&self, use_ipv4: bool) -> bool {
        self.range.supports_family(use_ipv4)
    }
    async fn allocate_conn(&self, use_ipv4: bool, requested_port: u16) -> std::result::Result<(Arc<dyn webrtc_util::Conn + Send + Sync>, SocketAddr), turn::Error> {
        let asking = *self.asking.lock().unwrap_or_else(|e| e.into_inner());
        if !asking.more {
            return Err(turn::Error::Other("no more relay ports for this caller".into()));
        }
        // Any free port, from a random one on.
        let ports = u32::from(self.range.max_port - self.range.min_port) + 1;
        let first = rand::random_range(0..ports);
        let mut found = Err(turn::Error::ErrMaxRetriesExceeded);
        for i in 0..if requested_port == 0 { ports.min(1000) } else { 1 } {
            let port = if requested_port == 0 { self.range.min_port + ((first + i) % ports) as u16 } else { requested_port };
            found = self.range.allocate_conn(use_ipv4, port).await;
            if found.is_ok() {
                break;
            }
        }
        let (inner, addr) = found?;
        Ok((Arc::new(Guarded { inner, allowed: self.allowed.clone(), guest: asking.guest }), addr))
    }
}

/// Makes and checks the credentials. The user name is `<end>:<whose>`, with
/// the numbers people have in calls: accounts above zero, guests below.
#[derive(Clone)]
struct Credentials {
    secret: String,
}

impl Credentials {
    fn issue(&self, id: i64, valid: Duration) -> (String, String) {
        let username = format!("{}:{id}", now() + valid.as_secs() as i64);
        let password = self.password(&username);
        (username, password)
    }

    fn password(&self, username: &str) -> String {
        B64.encode(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, self.secret.as_bytes()), username.as_bytes()))
    }

    /// Whose a user name is; 0, a guest nobody knows, for one from before
    /// they said so.
    fn whose(username: &str) -> i64 {
        username.split_once(':').and_then(|(_, id)| id.parse().ok()).unwrap_or(0)
    }
}

impl turn::auth::AuthHandler for Credentials {
    fn password_algorithms(&self) -> Vec<u16> {
        vec![2, 1]
    }
    fn auth_handle_algorithm(&self, username: &str, realm: &str, from: SocketAddr, algorithm: u16) -> std::result::Result<Vec<u8>, turn::Error> {
        let Some((end, _)) = username.split_once(':') else {
            // Handed out up to version 1.1.100, for a day.
            return turn::auth::LongTermAuthHandler::new(self.secret.clone()).auth_handle_algorithm(username, realm, from, algorithm);
        };
        if !end.parse::<i64>().is_ok_and(|end| end > now()) {
            return Err(turn::Error::Other("credentials have ended".into()));
        }
        turn::auth::generate_auth_key_algorithm(username, realm, &self.password(username), algorithm)
    }
    fn auth_handle(&self, username: &str, realm: &str, from: SocketAddr) -> std::result::Result<Vec<u8>, turn::Error> {
        self.auth_handle_algorithm(username, realm, from, 1)
    }
}

/// Requests answered in a second at one address that has no relay port yet.
/// A whole office joining a call stays below it, and the answers can't flood
/// somebody whose address a stranger puts on requests.
const STRANGER_REQUESTS: u16 = 500;
/// A nonce is good for as long as this and at most twice as long.
const NONCE_SECONDS: u64 = 1800;
/// Peers a relay port can have within [`PEERS_FOR`], and in one request. A
/// browser names the addresses of the one other browser it talks to.
const MOST_PEERS: usize = 100;
const PEERS_AT_ONCE: usize = 16;
/// How long the relay remembers a peer at most (a channel, RFC 8656, 12).
const PEERS_FOR: Duration = Duration::from_secs(600);
/// The longest request read; only relayed data is longer.
const MOST_REQUEST: usize = 2048;

/// Counts requests per address and second in a table of fixed size.
struct Strangers {
    second: u64,
    seen: Vec<u16>,
    hash: RandomState,
}

impl Strangers {
    fn may(&mut self, ip: IpAddr, second: u64) -> bool {
        if self.second != second {
            self.second = second;
            self.seen.fill(0);
        }
        let at = self.hash.hash_one(crate::auth::limit_address(ip)) as usize % self.seen.len();
        self.seen[at] = self.seen[at].saturating_add(1);
        self.seen[at] <= STRANGER_REQUESTS
    }
}

/// The peers one relay port was asked to have since a moment.
struct Peers {
    since: Instant,
    known: HashSet<Vec<u8>>,
}

/// The STUN/TURN server on one UDP address.
///
/// It has its own loop in front of the `turn` crate instead of that crate's
/// `Server`, which keeps a nonce for an hour for every request without
/// credentials and goes through all of them each time (with little traffic a
/// stranger could bring the relayed calls to a halt), gives one person every
/// port and any number of peers, and logs each bad datagram as an error.
struct Relay {
    conn: Arc<dyn webrtc_util::Conn + Send + Sync>,
    manager: Arc<Manager>,
    credentials: Arc<Credentials>,
    /// The nonces the `turn` crate takes: that of the request at hand.
    nonces: Arc<tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>>,
    /// Key of the nonces, a new one with every start.
    key: hmac::Key,
    began: Instant,
    strangers: Strangers,
    peers: HashMap<SocketAddr, Peers>,
    asking: Arc<Mutex<Asking>>,
    ports: usize,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let manager = self.manager.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { manager.close().await.ok() });
        }
    }
}

impl Relay {
    /// Listens on `addr`, relaying as `relay` to the peers `allowed` lets
    /// through.
    async fn bind(addr: SocketAddr, relay: Ipv4Addr, ports: (u16, u16), secret: String, allowed: PeerRule) -> Result<Relay> {
        if ports.0 == 0 || ports.1 < ports.0 {
            bail!("[turn] min_port and max_port name no range");
        }
        let conn = Arc::new(tokio::net::UdpSocket::bind(addr).await.with_context(|| format!("can't bind UDP {addr}"))?);
        let asking = Arc::new(Mutex::new(Asking { guest: true, more: false }));
        let relays = Relays {
            range: turn::relay::relay_range::RelayAddressGeneratorRanges {
                relay_address: IpAddr::V4(relay),
                min_port: ports.0,
                max_port: ports.1,
                max_retries: 1,
                address: "0.0.0.0".into(),
                net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
            },
            allowed,
            asking: asking.clone(),
        };
        let mut key = [0u8; 32];
        rand::fill(&mut key);
        Ok(Relay {
            conn,
            manager: Arc::new(Manager::new(ManagerConfig { relay_addr_generator: Box::new(relays), alloc_close_notify: None })),
            credentials: Arc::new(Credentials { secret }),
            nonces: Arc::default(),
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            began: Instant::now(),
            strangers: Strangers { second: 0, seen: vec![0; 4096], hash: RandomState::new() },
            peers: HashMap::new(),
            asking,
            ports: usize::from(ports.1 - ports.0) + 1,
        })
    }

    /// Answers and relays until it is dropped.
    async fn run(mut self) {
        let mut buf = vec![0u8; 65_535];
        loop {
            let read = self.conn.recv_from(&mut buf).await;
            let done = match read {
                Ok((n, from)) => self.datagram(&buf[..n], from).await,
                // Nothing that arrives ends the service.
                Err(e) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Err(e.into())
                }
            };
            if let Err(e) = done {
                debug!("relay: {e}");
            }
        }
    }

    async fn datagram(&mut self, raw: &[u8], from: SocketAddr) -> std::result::Result<(), turn::Error> {
        if ChannelData::is_channel_data(raw) {
            return self.pass(raw, from).await;
        }
        if !turn::server::request::is_stun_datagram(raw) {
            return Ok(());
        }
        let mut m = Message::new();
        m.write(raw)?;
        if m.typ.class == CLASS_INDICATION && m.typ.method == METHOD_SEND {
            return self.pass(raw, from).await;
        }
        if m.typ.class != CLASS_REQUEST || raw.len() > MOST_REQUEST {
            return Ok(());
        }
        let known = self.manager.get_allocation(&FiveTuple { src_addr: from, dst_addr: self.conn.local_addr()?, ..Default::default() }).await.is_some();
        if !known && !self.strangers.may(from.ip(), self.began.elapsed().as_secs()) {
            return Ok(());
        }
        match m.typ.method {
            METHOD_BINDING => return self.pass(raw, from).await,
            METHOD_ALLOCATE | METHOD_REFRESH | METHOD_CREATE_PERMISSION | METHOD_CHANNEL_BIND => {}
            _ => return Ok(()),
        }
        if !m.contains(ATTR_MESSAGE_INTEGRITY) && !m.contains(ATTR_MESSAGE_INTEGRITY_SHA256) {
            return self.refuse(&m, CODE_UNAUTHORIZED, from).await;
        }
        let given = Nonce::get_from_as(&m, ATTR_NONCE).map(|n| n.text).unwrap_or_default();
        if !self.is_mine(&given, from) {
            return self.refuse(&m, CODE_STALE_NONCE, from).await;
        }
        match m.typ.method {
            // Ports kept for a later request: browsers have no use for them.
            METHOD_ALLOCATE if m.contains(ATTR_EVEN_PORT) || m.contains(ATTR_RESERVATION_TOKEN) => return Ok(()),
            METHOD_ALLOCATE => {
                let id = Credentials::whose(&Nonce::get_from_as(&m, ATTR_USERNAME).map(|n| n.text).unwrap_or_default());
                *self.asking.lock().unwrap_or_else(|e| e.into_inner()) = Asking { guest: id <= 0, more: self.has_more(id).await };
            }
            _ if known && !self.may_have_peers(&m, from).await => return Ok(()),
            _ => {}
        }
        self.nonces.lock().await.insert(given, tokio::time::Instant::now());
        let done = self.pass(raw, from).await;
        self.nonces.lock().await.clear();
        done
    }

    /// Gives a datagram to the `turn` crate.
    async fn pass(&self, raw: &[u8], from: SocketAddr) -> std::result::Result<(), turn::Error> {
        turn::server::request::Request {
            conn: self.conn.clone(),
            src_addr: from,
            buff: raw.to_vec(),
            allocation_manager: self.manager.clone(),
            nonces: self.nonces.clone(),
            auth_handler: self.credentials.clone(),
            realm: REALM.into(),
            channel_bind_timeout: PEERS_FOR,
        }
        .handle_request()
        .await
    }

    /// Asks for credentials, with a nonce to send along.
    async fn refuse(&self, m: &Message, code: ErrorCode, to: SocketAddr) -> std::result::Result<(), turn::Error> {
        let mut answer = Message::new();
        answer.build(&[
            Box::new(m.transaction_id),
            Box::new(MessageType::new(m.typ.method, CLASS_ERROR_RESPONSE)),
            Box::new(ErrorCodeAttribute { code, reason: vec![] }),
            Box::new(Nonce::new(ATTR_NONCE, self.nonce(to, 0))),
            Box::new(Realm::new(ATTR_REALM, REALM.into())),
        ])?;
        // SHA-256 or MD5 for the key (RFC 8489, 14.11), as `Credentials` says.
        answer.add(ATTR_PASSWORD_ALGORITHMS, &[0, 2, 0, 0, 0, 1, 0, 0]);
        self.conn.send_to(&answer.raw, to).await?;
        Ok(())
    }

    /// The nonce for an address, now or `ago` half hours back. It is worked
    /// out and not kept, and good for that address only. Its beginning says
    /// that the answer names password algorithms (RFC 8489, 9.2).
    fn nonce(&self, to: SocketAddr, ago: u64) -> String {
        let half_hour = (self.began.elapsed().as_secs() / NONCE_SECONDS).wrapping_sub(ago);
        let tag = hmac::sign(&self.key, format!("{half_hour} {to}").as_bytes());
        format!("obMatJos2gAAA{}", hex::encode(&tag.as_ref()[..16]))
    }

    fn is_mine(&self, nonce: &str, from: SocketAddr) -> bool {
        nonce == self.nonce(from, 0) || nonce == self.nonce(from, 1)
    }

    /// Whether someone can have one more port: a third of them each, at least
    /// four, and two thirds for all guests together.
    async fn has_more(&self, id: i64) -> bool {
        let open = self.manager.get_allocations_info(None).await;
        let of = |theirs: &dyn Fn(i64) -> bool| open.values().filter(|a| theirs(Credentials::whose(&a.username))).count();
        of(&|i| i == id) < (self.ports / 3).max(4) && (id > 0 || of(&|i| i <= 0) < (self.ports * 2 / 3).max(4))
    }

    /// Whether the peers a request names stay below what one port can have:
    /// the `turn` crate keeps each, with a timer of its own.
    async fn may_have_peers(&mut self, m: &Message, from: SocketAddr) -> bool {
        let asked: Vec<&[u8]> = m.attributes.0.iter().filter(|a| a.typ == ATTR_XOR_PEER_ADDRESS).map(|a| a.value.as_slice()).collect();
        if asked.len() > PEERS_AT_ONCE {
            return false;
        }
        if !self.peers.contains_key(&from) {
            let open: HashSet<SocketAddr> = self.manager.get_allocations_info(None).await.into_keys().map(|t| t.src_addr).collect();
            self.peers.retain(|a, _| open.contains(a));
        }
        let have = self.peers.entry(from).or_insert_with(|| Peers { since: Instant::now(), known: HashSet::new() });
        if have.since.elapsed() >= PEERS_FOR {
            *have = Peers { since: Instant::now(), known: HashSet::new() };
        }
        let new = asked.iter().filter(|a| !have.known.contains(**a)).count();
        if have.known.len() + new > MOST_PEERS {
            return false;
        }
        have.known.extend(asked.into_iter().map(<[u8]>::to_vec));
        true
    }
}

/// Runs the STUN/TURN server on one UDP address until it is stopped.
pub async fn serve(app: Shared, addr: SocketAddr) -> Result<()> {
    let cfg = app.cfg.turn.clone();
    let relay = public_ip(&app).await?;
    let (ports, private) = ((cfg.min_port, cfg.max_port), cfg.private_peers);
    let allowed: PeerRule = Arc::new(move |to, guest| may_send(to, guest, relay, ports, private, &|ip| is_own(ip.into())));
    let server = Relay::bind(addr, relay, ports, secret(&app)?, allowed).await?;
    set_running(Some((relay, addr.port())));
    let _guard = Running;
    info!("STUN/TURN on UDP {addr}, relaying as {relay} on ports {}-{}", cfg.min_port, cfg.max_port);
    server.run().await;
    Ok(())
}

/// The built-in server's entries for `RTCConfiguration.iceServers`, with
/// fresh credentials for `id` (their number in calls: below zero for a
/// guest); none while it isn't running.
pub fn ice_servers(app: &Shared, id: i64) -> Vec<Value> {
    let Some((ip, port)) = running() else { return Vec::new() };
    let Ok(secret) = secret(app) else { return Vec::new() };
    let (username, credential) = Credentials { secret }.issue(id, VALID_FOR);
    vec![
        json!({ "urls": [format!("stun:{ip}:{port}")] }),
        json!({ "urls": [format!("turn:{ip}:{port}?transport=udp")], "username": username, "credential": credential }),
    ]
}

/// Every server browsers get for a call: the built-in one first, then those
/// set in the Admin Center.
pub fn all_ice_servers(app: &Shared, id: i64) -> Value {
    let mut v = ice_servers(app, id);
    if let Value::Array(more) = app.ice().ice_servers() {
        v.extend(more);
    }
    Value::Array(v)
}

/// What the Admin Center shows about the built-in server.
pub fn status() -> Value {
    match running() {
        Some((ip, port)) => json!({ "running": true, "address": format!("{ip}:{port}") }),
        None => json!({ "running": false }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        assert!(is_public(Ipv4Addr::new(188, 245, 40, 242)));
        assert!(!is_public(Ipv4Addr::new(192, 168, 1, 5)));
        assert!(!is_public(Ipv4Addr::new(10, 8, 0, 2)));
        assert!(!is_public(Ipv4Addr::new(100, 64, 1, 1)));
        assert!(is_public(Ipv4Addr::new(100, 128, 1, 1)));
    }

    #[test]
    fn where_the_relay_sends() {
        let relay = Ipv4Addr::new(203, 0, 113, 10);
        let own = |ip: Ipv4Addr| ip == Ipv4Addr::new(10, 55, 0, 5);
        let ok = |to: &str, private: bool| may_send(to.parse().unwrap(), false, relay, (49160, 49260), private, &own);
        let guest = |to: &str| may_send(to.parse().unwrap(), true, relay, (49160, 49260), true, &own);
        // People somewhere on the internet.
        assert!(ok("188.245.40.242:50000", false) && guest("188.245.40.242:50000"));
        // Never the machine itself, by any of its names.
        for to in ["127.0.0.1:53", "127.0.0.53:53", "0.0.0.0:53", "[::ffff:127.0.0.1]:53", "[::1]:53", "10.55.0.5:53", "203.0.113.10:53", "169.254.169.254:80", "224.0.0.251:5353", "255.255.255.255:67"] {
            assert!(!ok(to, true) && !guest(to), "{to}");
        }
        // The other side of a call relayed here as well.
        assert!(ok("203.0.113.10:49200", false) && ok("10.55.0.5:49200", false) && guest("203.0.113.10:49200"));
        // The network around the server: only when the setting says so, and
        // for a guest only to where someone in a call waits.
        for to in ["192.168.1.50:40000", "10.0.0.7:161", "172.16.3.3:53", "100.64.1.1:53"] {
            assert!(ok(to, true) && !ok(to, false) && !guest(to), "{to}");
        }
        heard(7, &json!({ "ice": { "candidate": "candidate:842163049 1 udp 2122260223 192.168.77.50 40000 typ host generation 0 ufrag x", "sdpMid": "0" } }));
        heard(7, &json!({ "sdp": { "type": "offer", "sdp": "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=candidate:1 1 UDP 1 192.168.77.51 40001 typ srflx raddr 10.1.1.1 rport 9\r\na=candidate:2 1 tcp 1 192.168.77.52 9 typ host tcptype active\r\na=candidate:3 1 udp 1 aaaa.local 9 typ host\r\na=candidate:\r\n" }, "state": {} }));
        // What another guest says opens nothing.
        heard(-4, &json!({ "ice": { "candidate": "candidate:1 1 udp 1 192.168.77.53 161 typ host" } }));
        assert!(guest("192.168.77.50:40000") && guest("192.168.77.51:40001") && guest("[::ffff:192.168.77.50]:40000"));
        for to in ["192.168.77.50:161", "192.168.77.52:9", "192.168.77.53:161", "10.1.1.1:9"] {
            assert!(!guest(to), "{to}");
        }
    }

    /// One person can't fill the list, and naming more drops their oldest.
    #[test]
    fn named_addresses_are_limited() {
        for i in 0..500u32 {
            heard(8, &json!({ "ice": { "candidate": format!("candidate:1 1 udp 1 10.77.{}.{} 5000 typ host", i / 250, i % 250) } }));
        }
        let theirs = NAMED.lock().unwrap().as_ref().unwrap().values().filter(|(by, _)| *by == 8).count();
        assert_eq!(theirs, NAMED_EACH);
        assert!(waits_there("10.77.1.249:5000".parse().unwrap()) && !waits_there("10.77.0.0:5000".parse().unwrap()));
    }

    const TEST_SECRET: &str = "s3cret";

    fn credentials() -> Credentials {
        Credentials { secret: TEST_SECRET.into() }
    }

    /// A relay on this machine, running until its task is stopped.
    async fn relay(ports: (u16, u16), rule: PeerRule) -> (SocketAddr, tokio::task::JoinHandle<()>, Arc<tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>>) {
        let relay = Relay::bind("127.0.0.1:0".parse().unwrap(), Ipv4Addr::LOCALHOST, ports, TEST_SECRET.into(), rule).await.unwrap();
        let (addr, nonces) = (relay.conn.local_addr().unwrap(), relay.nonces.clone());
        (addr, tokio::spawn(relay.run()), nonces)
    }

    async fn client(addr: SocketAddr, (username, password): (String, String)) -> turn::client::Client {
        let conn = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let config = turn::client::ClientConfig { stun_serv_addr: addr.to_string(), turn_serv_addr: addr.to_string(), username, password, realm: REALM.into(), software: String::new(), rto_in_ms: 200, conn, vnet: None };
        let client = turn::client::Client::new(config).await.unwrap();
        client.listen().await.unwrap();
        client
    }

    /// Someone with credentials asks the relay to send to a service that
    /// listens on the machine only: the packet arrives without the rule and
    /// is dropped with it.
    #[tokio::test]
    async fn the_relay_does_not_reach_the_machine_itself() {
        use webrtc_util::Conn;
        let service = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = service.local_addr().unwrap();
        for (guarded, ports) in [(false, (49520, 49524)), (true, (49525, 49529))] {
            let rule: PeerRule = if guarded { Arc::new(move |to, guest| may_send(to, guest, Ipv4Addr::LOCALHOST, ports, true, &|ip| is_own(ip.into()))) } else { Arc::new(|_, _| true) };
            let (addr, running, _) = relay(ports, rule).await;
            let client = client(addr, credentials().issue(7, VALID_FOR)).await;
            let relayed = tokio::time::timeout(Duration::from_secs(10), client.allocate()).await.unwrap().unwrap();
            relayed.send_to(b"hello from outside", target).await.unwrap();
            let mut buf = [0u8; 64];
            let got = tokio::time::timeout(Duration::from_millis(1500), service.recv_from(&mut buf)).await;
            assert_eq!(got.is_ok(), !guarded, "guarded: {guarded}");
            client.close().await.unwrap();
            running.abort();
        }
    }

    /// A browser's credentials get a relay address in the port range, and
    /// expired or forged ones are turned away.
    #[tokio::test]
    async fn allocates_with_issued_credentials() {
        let (addr, running, _) = relay((49500, 49510), Arc::new(|_, _| true)).await;
        let alloc = |given: (String, String)| async move {
            let client = client(addr, given).await;
            let r = tokio::time::timeout(Duration::from_secs(10), client.allocate()).await.unwrap();
            let out = r.map(|c| webrtc_util::Conn::local_addr(&c).unwrap());
            let mapped = client.send_binding_request().await;
            client.close().await.unwrap();
            (out, mapped)
        };
        let (user, pass) = credentials().issue(7, VALID_FOR);
        let (relayed, mapped) = alloc((user.clone(), pass.clone())).await;
        let relayed = relayed.unwrap();
        assert_eq!(relayed.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!((49500..=49510).contains(&relayed.port()));
        assert_eq!(mapped.unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(alloc((user.clone(), "forged".into())).await.0.is_err());
        // Someone else's name, or a later end, needs another password.
        assert!(alloc((user.replace(":7", ":8"), pass.clone())).await.0.is_err());
        assert!(alloc((format!("9{user}"), pass)).await.0.is_err());
        assert!(alloc(credentials().issue(7, Duration::ZERO)).await.0.is_err());
        // Those from before the user name said whose they are.
        assert!(alloc(turn::auth::generate_long_term_credentials(TEST_SECRET, VALID_FOR).unwrap()).await.0.is_ok());
        running.abort();
    }

    /// Someone who speaks the protocol by hand.
    struct Hand {
        socket: tokio::net::UdpSocket,
        given: Option<(String, String)>,
        nonce: String,
    }

    impl Hand {
        async fn new(addr: SocketAddr, given: Option<(String, String)>) -> Hand {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            socket.connect(addr).await.unwrap();
            Hand { socket, given, nonce: String::new() }
        }

        async fn send(&self, method: stun::message::Method, more: Vec<Box<dyn stun::message::Setter>>) {
            let mut parts: Vec<Box<dyn stun::message::Setter>> = vec![Box::new(stun::agent::TransactionId::new()), Box::new(MessageType::new(method, CLASS_REQUEST))];
            parts.extend(more);
            if let Some((user, pass)) = &self.given {
                parts.push(Box::new(stun::textattrs::Username::new(ATTR_USERNAME, user.clone())));
                parts.push(Box::new(Realm::new(ATTR_REALM, REALM.into())));
                parts.push(Box::new(Nonce::new(ATTR_NONCE, self.nonce.clone())));
                parts.push(Box::new(stun::integrity::MessageIntegrity::new_long_term_integrity(user.clone(), REALM.into(), pass.clone())));
            }
            let mut m = Message::new();
            m.build(&parts).unwrap();
            self.socket.send(&m.raw).await.unwrap();
        }

        /// The error code of the next answer (0: it went well), if one comes.
        async fn answer(&mut self) -> Option<u16> {
            let mut buf = [0u8; 2000];
            let n = tokio::time::timeout(Duration::from_millis(300), self.socket.recv(&mut buf)).await.ok()?.unwrap();
            let mut m = Message::new();
            m.write(&buf[..n]).unwrap();
            if let Ok(nonce) = Nonce::get_from_as(&m, ATTR_NONCE) {
                self.nonce = nonce.text;
            }
            let mut code = ErrorCodeAttribute::default();
            Some(stun::message::Getter::get_from(&mut code, &m).map_or(0, |()| code.code.0))
        }

        async fn ask(&mut self, method: stun::message::Method, more: impl Fn() -> Vec<Box<dyn stun::message::Setter>>) -> Option<u16> {
            self.send(method, more()).await;
            match self.answer().await {
                Some(438) => {
                    self.send(method, more()).await;
                    self.answer().await
                }
                other => other,
            }
        }

        async fn allocate(&mut self) -> Option<u16> {
            self.ask(METHOD_ALLOCATE, || vec![Box::new(turn::proto::reqtrans::RequestedTransport { protocol: turn::proto::PROTO_UDP })]).await
        }
    }

    /// Requests without credentials leave nothing behind, their answers
    /// don't flood the address they name, and calls go on.
    #[tokio::test]
    async fn strangers_do_not_hold_up_the_relay() {
        let (addr, running, nonces) = relay((49530, 49539), Arc::new(|_, _| true)).await;
        let mut stranger = Hand::new(addr, None).await;
        let begun = Instant::now();
        let mut answers = 0;
        for i in 0..3_000 {
            stranger.send(METHOD_ALLOCATE, vec![]).await;
            if i % 100 == 99 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        while let Some(code) = stranger.answer().await {
            assert_eq!(code, 401);
            answers += 1;
        }
        let seconds = begun.elapsed().as_secs() as u32 + 2;
        assert!(answers >= 100 && answers <= u32::from(STRANGER_REQUESTS) * seconds, "{answers} answers in {seconds} s");
        assert!(nonces.lock().await.is_empty());
        tokio::time::sleep(Duration::from_millis(1000)).await;
        // A nonce is good for the address it was made for.
        let mut someone = Hand::new(addr, Some(credentials().issue(7, VALID_FOR))).await;
        someone.nonce = stranger.nonce.clone();
        someone.send(METHOD_ALLOCATE, vec![]).await;
        assert_eq!(someone.answer().await, Some(438));
        assert_eq!(someone.allocate().await, Some(0));
        assert!(nonces.lock().await.is_empty());
        running.abort();
    }

    /// One person gets a third of the ports, guests two thirds together.
    #[tokio::test]
    async fn nobody_takes_every_port() {
        let (addr, running, _) = relay((49540, 49557), Arc::new(|_, _| true)).await;
        let mut hands = Vec::new();
        for (id, got) in [(-1, 6), (-2, 6), (-3, 0), (7, 4)] {
            for i in 0..got + usize::from(id != 7) {
                let mut h = Hand::new(addr, Some(credentials().issue(id, VALID_FOR))).await;
                assert_eq!(h.allocate().await, Some(if i < got { 0 } else { 508 }), "{id}, port {i}");
                hands.push(h);
            }
        }
        // A port given back is there for the next.
        assert_eq!(hands[0].ask(METHOD_REFRESH, || vec![Box::new(turn::proto::lifetime::Lifetime(Duration::ZERO))]).await, Some(0));
        let mut next = Hand::new(addr, Some(credentials().issue(-3, VALID_FOR))).await;
        assert_eq!(next.allocate().await, Some(0));
        // Ports kept for later are not given.
        let mut h = Hand::new(addr, Some(credentials().issue(8, VALID_FOR))).await;
        assert_eq!(h.ask(METHOD_ALLOCATE, || vec![Box::new(turn::proto::reqtrans::RequestedTransport { protocol: turn::proto::PROTO_UDP }), Box::new(turn::proto::evenport::EvenPort { reserve_port: true })]).await, None);
        running.abort();
    }

    /// The peers of one port are limited; those it has can be renewed.
    #[tokio::test]
    async fn a_port_has_a_limited_number_of_peers() {
        let (addr, running, _) = relay((49560, 49564), Arc::new(|_, _| true)).await;
        let mut h = Hand::new(addr, Some(credentials().issue(7, VALID_FOR))).await;
        assert_eq!(h.allocate().await, Some(0));
        let peers = |from: u32, n: u32| {
            move || -> Vec<Box<dyn stun::message::Setter>> {
                (from..from + n).map(|i| Box::new(turn::proto::peeraddr::PeerAddress { ip: Ipv4Addr::from(0x0808_0000 + i).into(), port: 5000 }) as Box<dyn stun::message::Setter>).collect()
            }
        };
        assert_eq!(h.ask(METHOD_CREATE_PERMISSION, peers(0, 17)).await, None);
        for i in 0..6 {
            assert_eq!(h.ask(METHOD_CREATE_PERMISSION, peers(i * 16, 16)).await, Some(0));
        }
        assert_eq!(h.ask(METHOD_CREATE_PERMISSION, peers(96, 16)).await, None);
        assert_eq!(h.ask(METHOD_CREATE_PERMISSION, peers(80, 16)).await, Some(0));
        assert_eq!(h.ask(METHOD_CREATE_PERMISSION, peers(96, 4)).await, Some(0));
        running.abort();
    }
}
