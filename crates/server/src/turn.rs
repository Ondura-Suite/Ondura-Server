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
//! expiry time, the password its HMAC with a secret kept in `meta`), so no
//! password ever has to be configured.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::app::Shared;

/// Key in `meta` with the secret that signs the credentials.
const SECRET_KEY: &str = "turn_secret";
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
    if let Some(s) = app.store.get_meta(SECRET_KEY)?.filter(|s| s.len() >= 32) {
        return Ok(s);
    }
    let mut b = [0u8; 32];
    rand::fill(&mut b);
    let s = hex::encode(b);
    app.store.set_meta(SECRET_KEY, &s)?;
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

/// Clears the announced address (and shuts the server) when the service
/// ends or is stopped.
struct Running(Option<turn::server::Server>);

impl Drop for Running {
    fn drop(&mut self) {
        set_running(None);
        if let Some(s) = self.0.take() {
            tokio::spawn(async move {
                let _ = s.close().await;
            });
        }
    }
}

/// Where the relay sends for a caller. Whoever is in a call (a guest of a
/// meeting too) names the addresses, so without a rule the relay is a way
/// into whatever the server can reach over UDP: its own services and the
/// network behind it.
///
/// Never the machine itself (loopback, and its own addresses other than the
/// relay ports, where the other side of a call may be relayed as well),
/// nor link-local, multicast or broadcast addresses; private networks only
/// with `[turn] private_peers`.
fn peer_ok(to: SocketAddr, relay: Ipv4Addr, ports: (u16, u16), private: bool, own: &dyn Fn(Ipv4Addr) -> bool) -> bool {
    let ip = match to.ip() {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v) => v,
            // The relay is IPv4 only.
            None => return false,
        },
    };
    let first = ip.octets()[0];
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || ip.is_link_local() || first == 0 || first >= 240 {
        return false;
    }
    if ip == relay || own(ip) {
        return (ports.0..=ports.1).contains(&to.port());
    }
    private || is_public(ip)
}

/// Whether `ip` is an address of this machine: only then a socket can be
/// bound to it. Asked for every relayed packet, so the answer is kept for a
/// few minutes.
fn own_address(ip: Ipv4Addr) -> bool {
    use std::collections::HashMap;
    use std::time::Instant;
    static KNOWN: Mutex<Option<HashMap<Ipv4Addr, (Instant, bool)>>> = Mutex::new(None);
    let mut g = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = g.get_or_insert_with(HashMap::new);
    if let Some((at, own)) = known.get(&ip)
        && at.elapsed() < Duration::from_secs(300)
    {
        return *own;
    }
    if known.len() >= 4096 {
        known.clear();
    }
    let own = std::net::UdpSocket::bind((ip, 0)).is_ok();
    known.insert(ip, (Instant::now(), own));
    own
}

type PeerRule = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

/// A relay socket that sends only where the rule allows; anything else is
/// dropped as a network would drop it.
struct Guarded {
    inner: Arc<dyn webrtc_util::Conn + Send + Sync>,
    allowed: PeerRule,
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
        if !(self.allowed)(target) {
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

/// Relay sockets from the port range, each behind the peer rule.
struct Relays {
    range: turn::relay::relay_range::RelayAddressGeneratorRanges,
    allowed: PeerRule,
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
        let (inner, addr) = self.range.allocate_conn(use_ipv4, requested_port).await?;
        Ok((Arc::new(Guarded { inner, allowed: self.allowed.clone() }), addr))
    }
}

/// Starts a STUN/TURN server on `addr`, relaying as `relay` to the peers
/// `allowed` lets through.
async fn start(addr: SocketAddr, relay: Ipv4Addr, ports: (u16, u16), secret: String, allowed: PeerRule) -> Result<turn::server::Server> {
    let conn = Arc::new(tokio::net::UdpSocket::bind(addr).await.with_context(|| format!("can't bind UDP {addr}"))?);
    turn::server::Server::new(turn::server::config::ServerConfig {
        conn_configs: vec![turn::server::config::ConnConfig {
            conn,
            relay_addr_generator: Box::new(Relays {
                range: turn::relay::relay_range::RelayAddressGeneratorRanges {
                    relay_address: IpAddr::V4(relay),
                    min_port: ports.0,
                    max_port: ports.1,
                    max_retries: 20,
                    address: "0.0.0.0".into(),
                    net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                },
                allowed,
            }),
        }],
        realm: REALM.into(),
        auth_handler: Arc::new(turn::auth::LongTermAuthHandler::new(secret)),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await
    .map_err(|e| anyhow!("TURN server: {e}"))
}

/// Runs the STUN/TURN server on one UDP address until it is stopped.
pub async fn serve(app: Shared, addr: SocketAddr) -> Result<()> {
    let cfg = app.cfg.turn.clone();
    let relay = public_ip(&app).await?;
    let (ports, private) = ((cfg.min_port, cfg.max_port), cfg.private_peers);
    let allowed: PeerRule = Arc::new(move |to| peer_ok(to, relay, ports, private, &own_address));
    let server = start(addr, relay, ports, secret(&app)?, allowed).await?;
    let _guard = Running(Some(server));
    set_running(Some((relay, addr.port())));
    info!("STUN/TURN on UDP {addr}, relaying as {relay} on ports {}-{}", cfg.min_port, cfg.max_port);
    std::future::pending::<()>().await;
    Ok(())
}

/// The built-in server's entries for `RTCConfiguration.iceServers`, with
/// fresh credentials; none while it isn't running.
pub fn ice_servers(app: &Shared) -> Vec<Value> {
    let Some((ip, port)) = running() else { return Vec::new() };
    let Ok(secret) = secret(app) else { return Vec::new() };
    let Ok((username, credential)) = turn::auth::generate_long_term_credentials(&secret, VALID_FOR) else { return Vec::new() };
    vec![
        json!({ "urls": [format!("stun:{ip}:{port}")] }),
        json!({ "urls": [format!("turn:{ip}:{port}?transport=udp")], "username": username, "credential": credential }),
    ]
}

/// Every server browsers get for a call: the built-in one first, then those
/// set in the Admin Center.
pub fn all_ice_servers(app: &Shared) -> Value {
    let mut v = ice_servers(app);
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
        let ok = |to: &str, private: bool| peer_ok(to.parse().unwrap(), relay, (49160, 49260), private, &own);
        // People somewhere on the internet.
        assert!(ok("188.245.40.242:50000", false));
        // Never the machine itself, by any of its names.
        for to in ["127.0.0.1:53", "127.0.0.53:53", "0.0.0.0:53", "[::ffff:127.0.0.1]:53", "[::1]:53", "10.55.0.5:53", "203.0.113.10:53", "169.254.169.254:80", "224.0.0.251:5353", "255.255.255.255:67"] {
            assert!(!ok(to, true), "{to}");
        }
        // The other side of a call relayed here as well.
        assert!(ok("203.0.113.10:49200", false) && ok("10.55.0.5:49200", false));
        // The network around the server: only when the setting says so.
        for to in ["192.168.1.50:40000", "10.0.0.7:161", "172.16.3.3:53", "100.64.1.1:53"] {
            assert!(ok(to, true) && !ok(to, false), "{to}");
        }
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
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = probe.local_addr().unwrap();
            drop(probe);
            let rule: PeerRule = if guarded { Arc::new(move |to| peer_ok(to, Ipv4Addr::LOCALHOST, ports, true, &own_address)) } else { Arc::new(|_| true) };
            let server = start(addr, Ipv4Addr::LOCALHOST, ports, "s3cret".into(), rule).await.unwrap();
            let (username, password) = turn::auth::generate_long_term_credentials("s3cret", VALID_FOR).unwrap();
            let conn = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let client = turn::client::Client::new(turn::client::ClientConfig {
                stun_serv_addr: addr.to_string(),
                turn_serv_addr: addr.to_string(),
                username,
                password,
                realm: REALM.into(),
                software: String::new(),
                rto_in_ms: 200,
                conn,
                vnet: None,
            })
            .await
            .unwrap();
            client.listen().await.unwrap();
            let relayed = tokio::time::timeout(Duration::from_secs(10), client.allocate()).await.unwrap().unwrap();
            relayed.send_to(b"hello from outside", target).await.unwrap();
            let mut buf = [0u8; 64];
            let got = tokio::time::timeout(Duration::from_millis(1500), service.recv_from(&mut buf)).await;
            assert_eq!(got.is_ok(), !guarded, "guarded: {guarded}");
            client.close().await.unwrap();
            server.close().await.unwrap();
        }
    }

    /// A browser's credentials get a relay address in the port range, and
    /// expired or forged ones are turned away.
    #[tokio::test]
    async fn allocates_with_issued_credentials() {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let server = start(addr, Ipv4Addr::LOCALHOST, (49500, 49510), "s3cret".into(), Arc::new(|_| true)).await.unwrap();
        let alloc = |user: String, pass: String| async move {
            let conn = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let client = turn::client::Client::new(turn::client::ClientConfig {
                stun_serv_addr: addr.to_string(),
                turn_serv_addr: addr.to_string(),
                username: user,
                password: pass,
                realm: REALM.into(),
                software: String::new(),
                rto_in_ms: 200,
                conn,
                vnet: None,
            })
            .await
            .unwrap();
            client.listen().await.unwrap();
            let r = tokio::time::timeout(Duration::from_secs(10), client.allocate()).await.unwrap();
            let out = r.map(|c| webrtc_util::Conn::local_addr(&c).unwrap());
            let mapped = client.send_binding_request().await;
            client.close().await.unwrap();
            (out, mapped)
        };
        let (user, pass) = turn::auth::generate_long_term_credentials("s3cret", VALID_FOR).unwrap();
        let (relayed, mapped) = alloc(user.clone(), pass).await;
        let relayed = relayed.unwrap();
        assert_eq!(relayed.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!((49500..=49510).contains(&relayed.port()));
        assert_eq!(mapped.unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(alloc(user, "forged".into()).await.0.is_err());
        let (old, old_pass) = turn::auth::generate_long_term_credentials("s3cret", Duration::ZERO).unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(alloc(old, old_pass).await.0.is_err());
        server.close().await.unwrap();
    }
}
