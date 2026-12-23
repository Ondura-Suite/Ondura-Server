//! Fetching a URL a user gave (calendar subscriptions). HTTP/1.0 over TLS (or
//! plain HTTP), following a few redirects, with a size limit and timeouts.
//!
//! The server only connects to public addresses: a URL whose host resolves to
//! a loopback, private, link-local or otherwise internal address is refused,
//! so a user can't make the server reach into the local network. Its own
//! public addresses are reached on the web ports only: a firewall in front
//! of the machine doesn't see what the machine asks itself.

use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const TIMEOUT: Duration = Duration::from_secs(15);
const LONGEST: Duration = Duration::from_secs(120);
const MAX_REDIRECTS: usize = 3;

/// Whether an address is one the server may connect to on a user's behalf.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 shared address space
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 protocol assignments
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
                || o == [168, 63, 129, 16] // what Azure offers its virtual machines inside
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let v4 = |hi: u16, lo: u16| is_public(IpAddr::V4(((u32::from(hi) << 16) | u32::from(lo)).into()));
            match s {
                // An address that reaches an IPv4 address counts as that one:
                // IPv4-mapped (::ffff:a.b.c.d), NAT64 and 6to4.
                [0, 0, 0, 0, 0, 0xffff, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..] => v4(s[6], s[7]),
                [0x2002, ..] => v4(s[1], s[2]),
                // Protocol assignments (Teredo, benchmarking) and documentation.
                [0x2001, x, ..] => x >= 0x200 && x != 0xdb8,
                [0x3fff, x, ..] => x >= 0x1000,
                // What the internet uses is in 2000::/3. The rest is local,
                // reserved or multicast.
                _ => (s[0] & 0xe000) == 0x2000,
            }
        }
    }
}

/// Whether `ip` is an address of this machine. The system's list is kept for
/// a minute: calls ask for every packet they relay.
pub fn is_own(ip: IpAddr) -> bool {
    static KNOWN: Mutex<Option<(Instant, Vec<IpAddr>)>> = Mutex::new(None);
    let mut g = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let (_, own) = match g.take() {
        Some(k) if k.0.elapsed() < Duration::from_secs(60) => g.insert(k),
        _ => g.insert((Instant::now(), own_addresses())),
    };
    own.contains(&ip)
}

fn own_addresses() -> Vec<IpAddr> {
    let mut out = Vec::new();
    let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: the list belongs to this function until it is given back, an
    // address in it is of the kind its family says.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return out;
        }
        let mut at = first;
        while !at.is_null() {
            let addr = (*at).ifa_addr;
            if !addr.is_null() {
                match i32::from((*addr).sa_family) {
                    libc::AF_INET => out.push(IpAddr::V4(u32::from_be((*addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr).into())),
                    libc::AF_INET6 => out.push(IpAddr::V6((*addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr.into())),
                    _ => {}
                }
            }
            at = (*at).ifa_next;
        }
        libc::freeifaddrs(first);
    }
    out
}

/// Whether the server goes to this address for somebody else.
fn may_reach(to: SocketAddr, own: bool) -> bool {
    is_public(to.ip()) && (!own || matches!(to.port(), 80 | 443))
}

struct Url {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Url> {
    let url = url.trim();
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("webcal://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("only http, https and webcal addresses are supported");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        bail!("addresses with a user name are not supported");
    }
    let (host, port) = match authority.rsplit_once(':') {
        // Not a colon within an IPv6 address, `[2001:db8::1]`.
        Some((h, p)) if !p.contains(']') => (h, p.parse::<u16>().map_err(|_| anyhow!("invalid port"))?),
        _ => (authority, if https { 443 } else { 80 }),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if host.is_empty() || url.contains(|c: char| c.is_control() || c == ' ') {
        bail!("invalid address");
    }
    Ok(Url { https, host, port, path: path.split('#').next().unwrap_or("/").to_string() })
}

impl Url {
    /// The `Host` header: an IPv6 address in brackets, and the port when it
    /// isn't the usual one.
    fn host_line(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.https { 443 } else { 80 } { host } else { format!("{host}:{}", self.port) }
    }
}

async fn read_all<S: AsyncRead + Unpin>(s: &mut S, max: usize, cut: bool) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16384];
    loop {
        let n = tokio::time::timeout(TIMEOUT, s.read(&mut tmp)).await.map_err(|_| anyhow!("read timeout"))??;
        if n == 0 {
            return Ok(buf);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > max {
            if cut {
                buf.truncate(max);
                return Ok(buf);
            }
            bail!("the response is too large");
        }
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, u: &Url, max: usize, accept: &str, cut: bool) -> Result<Vec<u8>> {
    let req = format!("GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: Ondura\r\nAccept: {accept}\r\nConnection: close\r\n\r\n", u.path, u.host_line());
    s.write_all(req.as_bytes()).await?;
    read_all(s, max, cut).await
}

/// GET a URL and return the body as text, refusing internal addresses.
pub async fn get(url: &str, max_bytes: usize) -> Result<String> {
    Ok(String::from_utf8_lossy(&get_bytes(url, max_bytes, "text/calendar, */*").await?).into_owned())
}

/// GET a URL and return the body, refusing internal addresses.
pub async fn get_bytes(url: &str, max_bytes: usize, accept: &str) -> Result<Vec<u8>> {
    fetch(url, max_bytes, accept, false).await
}

/// The first `max_bytes` of a URL's body (a web page's head for a link
/// preview), refusing internal addresses.
pub async fn get_start(url: &str, max_bytes: usize, accept: &str) -> Result<Vec<u8>> {
    fetch(url, max_bytes, accept, true).await
}

/// A whole request ends in time, however slowly the other side sends: who
/// runs it decides that, and other work waits behind it.
async fn in_time<T>(longest: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(longest, work).await.map_err(|_| anyhow!("the server is too slow"))?
}

/// Connects to the first address of the host that answers.
async fn connect(u: &Url, public_only: bool) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((u.host.as_str(), u.port))).await.map_err(|_| anyhow!("lookup timeout"))??.collect();
    if public_only && addrs.iter().any(|a| !may_reach(*a, is_own(a.ip()))) {
        bail!("the address is not reachable from the internet");
    }
    let mut last = anyhow!("the address can't be resolved");
    for addr in addrs {
        match tokio::time::timeout(TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => last = e.into(),
            Err(_) => last = anyhow!("connect timeout"),
        }
    }
    Err(last)
}

async fn connect_tls(u: &Url, public_only: bool) -> Result<TlsStream<TcpStream>> {
    let tcp = connect(u, public_only).await?;
    let name = rustls::pki_types::ServerName::try_from(u.host.clone())?;
    Ok(tokio::time::timeout(TIMEOUT, TlsConnector::from(crate::tls::client_config(true)).connect(name, tcp)).await.map_err(|_| anyhow!("TLS timeout"))??)
}

/// Status, header lines and body of an answer.
fn answer(raw: &[u8]) -> Result<(u16, String, &[u8])> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("no response body"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    Ok((status(&head).unwrap_or(0), head, &raw[split + 4..]))
}

fn status(head: &str) -> Option<u16> {
    head.lines().next()?.split_whitespace().nth(1)?.parse().ok()
}

async fn fetch(url: &str, max_bytes: usize, accept: &str, cut: bool) -> Result<Vec<u8>> {
    in_time(LONGEST, async {
        let mut url = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let u = parse_url(&url)?;
            let raw = if u.https {
                exchange(&mut connect_tls(&u, true).await?, &u, max_bytes, accept, cut).await?
            } else {
                exchange(&mut connect(&u, true).await?, &u, max_bytes, accept, cut).await?
            };
            let (status, head, body) = answer(&raw)?;
            if (300..400).contains(&status) {
                let loc = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("location")).map(|(_, v)| v.trim().to_string()));
                let Some(loc) = loc else { bail!("redirect without a location") };
                url = if loc.starts_with('/') { format!("{}://{}{loc}", if u.https { "https" } else { "http" }, u.host_line()) } else { loc };
                continue;
            }
            if status != 200 {
                bail!("the server answered with status {status}");
            }
            return Ok(body.to_vec());
        }
        bail!("too many redirects")
    })
    .await
}

/// A request to a service the administrator configured, such as a sign-in
/// provider; it may sit on the local network. `https` only, no redirects.
/// Returns the status and the body.
pub async fn configured_request(method: &str, url: &str, headers: &[(&str, String)], body: &[u8], max: usize) -> Result<(u16, Vec<u8>)> {
    request(method, url, headers, body, max, false).await
}

/// Like [`configured_request`], for a server found on the internet (another
/// Ondura server, see `federation`): only public addresses.
pub async fn public_request(method: &str, url: &str, headers: &[(&str, String)], body: &[u8], max: usize) -> Result<(u16, Vec<u8>)> {
    request(method, url, headers, body, max, true).await
}

async fn request(method: &str, url: &str, headers: &[(&str, String)], body: &[u8], max: usize, public_only: bool) -> Result<(u16, Vec<u8>)> {
    let u = parse_https(url)?;
    in_time(LONGEST, async {
        let mut tls = connect_tls(&u, public_only).await?;
        send(&mut tls, "1.0", method, &u, headers, body).await?;
        let raw = read_all(&mut tls, max, false).await?;
        let (status, _, body) = answer(&raw)?;
        Ok((status, body.to_vec()))
    })
    .await
}

fn parse_https(url: &str) -> Result<Url> {
    if !url.trim().starts_with("https://") {
        bail!("only https addresses are supported");
    }
    parse_url(url)
}

async fn send(tls: &mut TlsStream<TcpStream>, version: &str, method: &str, u: &Url, headers: &[(&str, String)], body: &[u8]) -> Result<()> {
    let mut req = format!("{method} {} HTTP/{version}\r\nHost: {}\r\nUser-Agent: Ondura\r\nConnection: close\r\n", u.path, u.host_line());
    if !body.is_empty() || method == "POST" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in headers {
        if v.contains(['\r', '\n']) || k.contains(['\r', '\n', ':']) {
            bail!("invalid header");
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    tls.write_all(req.as_bytes()).await?;
    tls.write_all(body).await?;
    Ok(())
}

/// POST a body to an `https` URL on a public address (Web Push services).
/// Returns the HTTP status; redirects are not followed.
pub async fn post(url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<u16> {
    let u = parse_https(url)?;
    in_time(TIMEOUT * 2, async {
        let mut tls = connect_tls(&u, true).await?;
        send(&mut tls, "1.1", "POST", &u, headers, body).await?;
        // Only the status line matters.
        let mut head = Vec::new();
        let mut tmp = [0u8; 1024];
        while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 8192 {
            let n = tokio::time::timeout(TIMEOUT, tls.read(&mut tmp)).await.map_err(|_| anyhow!("read timeout"))??;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&tmp[..n]);
        }
        status(&String::from_utf8_lossy(&head)).ok_or_else(|| anyhow!("no HTTP status"))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        for ip in ["168.63.129.16", "127.0.0.1", "10.1.2.3", "192.168.1.1", "172.16.0.1", "169.254.1.1", "100.64.1.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1", "::127.0.0.1", "64:ff9b::a00:1", "fec0::1", "192.0.0.192", "::", "ff02::1", "64:ff9b:1::a00:1", "2002:a00:1::1", "2001::1", "2001:db8::1", "3fff:1::1", "100::1"] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "88.198.1.1", "2a01:4f8::1", "64:ff9b::808:808", "::ffff:8.8.8.8", "2001:470::1", "2001:4860:4860::8888", "2606:4700::1111", "2003::1", "2002:808:808::1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn own_addresses_on_web_ports_only() {
        assert!(is_own("127.0.0.1".parse().unwrap()) && !is_own("192.0.2.1".parse().unwrap()));
        let to = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(may_reach(to("88.198.1.1:443"), true) && may_reach(to("[2a01:4f8::1]:80"), true));
        assert!(!may_reach(to("88.198.1.1:5432"), true) && may_reach(to("88.198.1.1:8443"), false));
        assert!(!may_reach(to("10.0.0.1:443"), true) && !may_reach(to("10.0.0.1:443"), false));
    }

    #[test]
    fn urls() {
        let u = parse_url("webcal://calendar.example.org/feed.ics#x").unwrap();
        assert!(u.https && u.port == 443 && u.host == "calendar.example.org" && u.path == "/feed.ics");
        let u = parse_url("http://example.org:8080").unwrap();
        assert!(!u.https && u.port == 8080 && u.path == "/");
        assert_eq!(u.host_line(), "example.org:8080");
        assert_eq!(parse_url("https://example.org:443/x").unwrap().host_line(), "example.org");
        let u = parse_url("https://[2001:db8::1]:8443/x").unwrap();
        assert!(u.host == "2001:db8::1" && u.port == 8443 && u.host_line() == "[2001:db8::1]:8443");
        assert_eq!(parse_url("http://[2001:db8::1]/x").unwrap().host_line(), "[2001:db8::1]");
        assert!(parse_url("https://[2001:db8::1]:x/").is_err() && parse_url("https://a:b:1/").unwrap().host == "a:b");
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("https://user@example.org/").is_err());
        assert!(parse_url("http://example.org\r\nX: y/").is_err() && parse_url("http://exa mple.org/").is_err());
    }

    #[tokio::test]
    async fn refuses_internal_hosts() {
        assert!(get("http://127.0.0.1:1/x.ics", 1000).await.is_err());
        assert!(get("http://localhost/x.ics", 1000).await.unwrap_err().to_string().contains("not reachable"));
        assert!(post("https://127.0.0.1/push", &[], b"x").await.is_err());
        assert!(post("http://push.example.org/x", &[], b"x").await.unwrap_err().to_string().contains("https"));
        assert!(public_request("GET", "https://127.0.0.1/x", &[], &[], 1000).await.unwrap_err().to_string().contains("not reachable"));
    }

    /// A server that sends a little now and then doesn't keep others waiting
    /// for longer than the whole request may take.
    #[tokio::test]
    async fn slow_answers_end() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        let drip = tokio::spawn(async move {
            while s.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let e = in_time(Duration::from_millis(200), read_all(&mut c, 1 << 20, false)).await.unwrap_err();
        assert!(e.to_string().contains("too slow"), "{e}");
        drip.abort();
    }
}
