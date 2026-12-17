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

/// Starts a STUN/TURN server on `addr`, relaying as `relay`.
async fn start(addr: SocketAddr, relay: Ipv4Addr, ports: (u16, u16), secret: String) -> Result<turn::server::Server> {
    let conn = Arc::new(tokio::net::UdpSocket::bind(addr).await.with_context(|| format!("can't bind UDP {addr}"))?);
    turn::server::Server::new(turn::server::config::ServerConfig {
        conn_configs: vec![turn::server::config::ConnConfig {
            conn,
            relay_addr_generator: Box::new(turn::relay::relay_range::RelayAddressGeneratorRanges {
                relay_address: IpAddr::V4(relay),
                min_port: ports.0,
                max_port: ports.1,
                max_retries: 20,
                address: "0.0.0.0".into(),
                net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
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
    let server = start(addr, relay, (cfg.min_port, cfg.max_port), secret(&app)?).await?;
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

    /// A browser's credentials get a relay address in the port range, and
    /// expired or forged ones are turned away.
    #[tokio::test]
    async fn allocates_with_issued_credentials() {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let server = start(addr, Ipv4Addr::LOCALHOST, (49500, 49510), "s3cret".into()).await.unwrap();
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
