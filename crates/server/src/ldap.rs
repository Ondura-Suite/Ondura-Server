//! A small LDAP v3 client (RFC 4511): simple bind, subtree search with
//! paged results (as Active Directory needs above 1000 entries) and the
//! string filters of RFC 4515. Blocking, over TCP (`ldap://`) or TLS
//! (`ldaps://`); used by the directory sync and for sign-in against the
//! directory. BER comes from the S/MIME code's reader and writer.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::{CertificateDer, pem::PemObject};

use crate::smime::asn1::{self, Node};

const TIMEOUT: Duration = Duration::from_secs(15);
/// Largest single message read (an entry with many values, a big page).
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const PAGED_RESULTS: &str = "1.2.840.113556.1.4.319";
const ENUMERATED: u8 = 0x0a;

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// One entry of a search result.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub dn: String,
    pub attrs: Vec<(String, Vec<Vec<u8>>)>,
}

impl Entry {
    /// All values of an attribute (by name, case-insensitive).
    pub fn values(&self, name: &str) -> Vec<&[u8]> {
        self.attrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).flat_map(|(_, v)| v.iter().map(Vec::as_slice)).collect()
    }

    /// The first value as text.
    pub fn text(&self, name: &str) -> Option<String> {
        self.values(name).first().map(|v| String::from_utf8_lossy(v).trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn texts(&self, name: &str) -> Vec<String> {
        self.values(name).iter().map(|v| String::from_utf8_lossy(v).trim().to_string()).filter(|s| !s.is_empty()).collect()
    }
}

/// Where and how to connect.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: String,
    /// Check the server's certificate (against the Mozilla roots, or `ca_pem`
    /// when given).
    pub verify: bool,
    pub ca_pem: String,
}

pub struct Conn {
    stream: Box<dyn Stream>,
    next_id: i64,
}

fn tls_config(t: &Target) -> Result<Arc<rustls::ClientConfig>> {
    if !t.verify {
        return Ok(crate::tls::client_config(false));
    }
    if t.ca_pem.trim().is_empty() {
        return Ok(crate::tls::client_config(true));
    }
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(t.ca_pem.as_bytes()) {
        roots.add(c.context("CA certificate")?).context("CA certificate")?;
    }
    if roots.is_empty() {
        bail!("no certificate in the CA field");
    }
    let cfg = rustls::ClientConfig::builder_with_provider(crate::tls::provider()).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
    Ok(Arc::new(cfg))
}

impl Conn {
    pub fn connect(t: &Target) -> Result<Conn> {
        let url = t.url.trim();
        let (tls, rest) = if let Some(r) = url.strip_prefix("ldaps://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("ldap://") {
            (false, r)
        } else {
            bail!("The address must start with ldap:// or ldaps://");
        };
        let hostport = rest.split('/').next().unwrap_or_default();
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || hostport.starts_with('[') => (h.trim_matches(['[', ']']).to_string(), p.parse::<u16>().context("port")?),
            _ => (hostport.trim_matches(['[', ']']).to_string(), if tls { 636 } else { 389 }),
        };
        if host.is_empty() {
            bail!("no host in the address");
        }
        let addr = (host.as_str(), port).to_socket_addrs()?.next().ok_or_else(|| anyhow!("{host} not found"))?;
        let tcp = TcpStream::connect_timeout(&addr, TIMEOUT).with_context(|| format!("connecting to {host}:{port}"))?;
        tcp.set_read_timeout(Some(TIMEOUT))?;
        tcp.set_write_timeout(Some(TIMEOUT))?;
        let stream: Box<dyn Stream> = if tls {
            let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|_| anyhow!("invalid host name"))?;
            let conn = rustls::ClientConnection::new(tls_config(t)?, name)?;
            Box::new(rustls::StreamOwned::new(conn, tcp))
        } else {
            Box::new(tcp)
        };
        Ok(Conn { stream, next_id: 1 })
    }

    fn send(&mut self, op: Vec<u8>, controls: Option<Vec<u8>>) -> Result<i64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut parts = vec![asn1::small_uint(id as u64), op];
        if let Some(c) = controls {
            parts.push(asn1::tlv(0xa0, &c));
        }
        self.stream.write_all(&asn1::seq(&parts))?;
        self.stream.flush()?;
        Ok(id)
    }

    /// One whole LDAPMessage.
    fn read(&mut self) -> Result<Vec<u8>> {
        let mut head = [0u8; 2];
        self.stream.read_exact(&mut head).context("reading from the directory")?;
        let mut msg = head.to_vec();
        let len = if head[1] & 0x80 == 0 {
            head[1] as usize
        } else {
            let n = (head[1] & 0x7f) as usize;
            if n == 0 || n > 4 {
                bail!("unsupported length encoding");
            }
            let mut b = vec![0u8; n];
            self.stream.read_exact(&mut b)?;
            msg.extend_from_slice(&b);
            b.iter().fold(0usize, |a, x| (a << 8) | *x as usize)
        };
        if len > MAX_MESSAGE {
            bail!("directory answer too large");
        }
        let start = msg.len();
        msg.resize(start + len, 0);
        self.stream.read_exact(&mut msg[start..])?;
        Ok(msg)
    }

    /// Simple bind. An empty password is refused here: servers treat it as
    /// an anonymous bind and say yes.
    pub fn bind(&mut self, dn: &str, password: &str) -> Result<()> {
        if password.is_empty() && !dn.is_empty() {
            bail!("empty password");
        }
        let op = asn1::tlv(0x60, &[asn1::small_uint(3), asn1::octets(dn.as_bytes()), asn1::tlv(0x80, password.as_bytes())].concat());
        self.send(op, None)?;
        let msg = self.read()?;
        let node = asn1::parse(&msg)?;
        let op = node.child(1)?;
        if op.tag != 0x61 {
            bail!("unexpected answer to bind");
        }
        check_result(op)
    }

    /// Subtree search under `base`, page by page.
    pub fn search(&mut self, base: &str, filter: &str, attrs: &[&str], limit: usize) -> Result<Vec<Entry>> {
        let filter = parse_filter(filter)?;
        let mut out = Vec::new();
        let mut cookie: Vec<u8> = Vec::new();
        loop {
            let op = asn1::tlv(
                0x63,
                &[
                    asn1::octets(base.as_bytes()),
                    asn1::tlv(ENUMERATED, &[2]),
                    asn1::tlv(ENUMERATED, &[0]),
                    asn1::small_uint(0),
                    asn1::small_uint(0),
                    asn1::tlv(asn1::BOOLEAN, &[0]),
                    filter.clone(),
                    asn1::seq(&attrs.iter().map(|a| asn1::octets(a.as_bytes())).collect::<Vec<_>>()),
                ]
                .concat(),
            );
            let paging = asn1::seq(&[asn1::small_uint(500), asn1::octets(&cookie)]);
            let control = asn1::seq(&[asn1::octets(PAGED_RESULTS.as_bytes()), asn1::octets(&paging)]);
            let id = self.send(op, Some(control))?;
            cookie.clear();
            loop {
                let msg = self.read()?;
                let node = asn1::parse(&msg)?;
                if node.child(0)?.small_int()? as i64 != id {
                    continue;
                }
                let op = node.child(1)?;
                match op.tag {
                    0x64 => {
                        out.push(entry(op)?);
                        if out.len() > limit {
                            bail!("more than {limit} entries; narrow the filter or base");
                        }
                    }
                    0x73 => {} // referral to elsewhere
                    0x65 => {
                        check_result(op)?;
                        if let Some(ctrls) = node.find_context(0) {
                            for c in &ctrls.children {
                                if c.children.first().map(|o| o.bytes()) == Some(PAGED_RESULTS.as_bytes().to_vec())
                                    && let Some(v) = c.children.last()
                                    && let Ok(inner) = asn1::parse(v.content)
                                    && let Some(ck) = inner.children.get(1)
                                {
                                    cookie = ck.bytes();
                                }
                            }
                        }
                        break;
                    }
                    t => bail!("unexpected answer {t:#04x} to search"),
                }
            }
            if cookie.is_empty() {
                return Ok(out);
            }
        }
    }

    pub fn unbind(mut self) {
        let _ = self.send(asn1::tlv(0x42, &[]), None);
    }
}

/// The directory's "no": it was asked and refused. Every other error means
/// that it couldn't be asked, which says nothing about a password.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Refused(String);

fn check_result(op: &Node) -> Result<()> {
    let code = op.children.first().filter(|c| c.tag == ENUMERATED).map(|c| c.content.iter().fold(0u32, |a, b| (a << 8) | *b as u32)).ok_or_else(|| anyhow!("malformed result"))?;
    if code == 0 {
        return Ok(());
    }
    let msg = op.children.get(2).map(|m| String::from_utf8_lossy(&m.bytes()).trim().to_string()).unwrap_or_default();
    let name = match code {
        32 => "no such object",
        34 => "invalid DN syntax",
        49 => "invalid credentials",
        50 => "insufficient access rights",
        53 => "unwilling to perform",
        4 => "size limit exceeded",
        _ => "error",
    };
    let text = format!("{name} ({code}){}", if msg.is_empty() { String::new() } else { format!(": {msg}") });
    // operationsError, protocolError, timeLimitExceeded, busy, unavailable, other
    if matches!(code, 1 | 2 | 3 | 51 | 52 | 80) { bail!(text) } else { Err(Refused(text).into()) }
}

fn entry(op: &Node) -> Result<Entry> {
    let dn = String::from_utf8_lossy(&op.child(0)?.bytes()).into_owned();
    let mut attrs = Vec::new();
    for a in &op.child(1)?.children {
        let name = String::from_utf8_lossy(&a.child(0)?.bytes()).into_owned();
        let vals = a.child(1)?.children.iter().map(|v| v.bytes()).collect();
        attrs.push((name, vals));
    }
    Ok(Entry { dn, attrs })
}

// ------------------------------------------------------------ filters

/// An RFC 4515 filter string as BER.
pub fn parse_filter(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    let s = if s.starts_with('(') { s.to_string() } else { format!("({s})") };
    let (f, rest) = filter(s.as_bytes(), 0)?;
    if !rest.iter().all(u8::is_ascii_whitespace) {
        bail!("text after the filter");
    }
    Ok(f)
}

fn filter(s: &[u8], depth: usize) -> Result<(Vec<u8>, &[u8])> {
    if depth > 50 {
        bail!("filter nested too deeply");
    }
    let s = s.strip_prefix(b"(").ok_or_else(|| anyhow!("filter must start with ("))?;
    match s.first() {
        Some(b'&') | Some(b'|') => {
            let tag = if s[0] == b'&' { 0xa0 } else { 0xa1 };
            let mut rest = &s[1..];
            let mut parts = Vec::new();
            while rest.first() == Some(&b'(') {
                let (f, r) = filter(rest, depth + 1)?;
                parts.push(f);
                rest = r;
            }
            let rest = rest.strip_prefix(b")").ok_or_else(|| anyhow!("missing )"))?;
            Ok((asn1::tlv(tag, &parts.concat()), rest))
        }
        Some(b'!') => {
            let (f, r) = filter(&s[1..], depth + 1)?;
            let r = r.strip_prefix(b")").ok_or_else(|| anyhow!("missing )"))?;
            Ok((asn1::tlv(0xa2, &f), r))
        }
        _ => {
            let end = s.iter().position(|c| *c == b')').ok_or_else(|| anyhow!("missing )"))?;
            Ok((item(std::str::from_utf8(&s[..end])?)?, &s[end + 1..]))
        }
    }
}

/// `\XX` escapes of a filter value.
fn unescape(v: &str) -> Result<Vec<u8>> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            let h = v.get(i + 1..i + 3).ok_or_else(|| anyhow!("bad escape"))?;
            out.push(u8::from_str_radix(h, 16).map_err(|_| anyhow!("bad escape"))?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Escape a value for use inside a filter.
pub fn escape(v: &str) -> String {
    let mut out = String::new();
    for c in v.chars() {
        match c {
            '*' | '(' | ')' | '\\' | '\0' => out.push_str(&format!("\\{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn item(s: &str) -> Result<Vec<u8>> {
    // The first `=` ends the attribute's name, and what stands before it says
    // how to compare. In the value the same signs are text: `(cn=a<=b)`.
    let Some((name, value)) = s.split_once('=') else { bail!("no comparison in ({s})") };
    let (lhs, op) = [(":", ":="), (">", ">="), ("<", "<="), ("~", "~=")]
        .into_iter()
        .find_map(|(sign, op)| name.strip_suffix(sign).map(|l| (l, op)))
        .unwrap_or((name, "="));
    let attr = lhs.trim();
    match op {
        ":=" => {
            // attr[:dn][:rule]:=value
            let mut parts = attr.split(':');
            let ty = parts.next().unwrap_or_default();
            let mut rule = None;
            let mut dn = false;
            for p in parts {
                if p.eq_ignore_ascii_case("dn") {
                    dn = true;
                } else if !p.is_empty() {
                    rule = Some(p);
                }
            }
            let mut c = Vec::new();
            if let Some(r) = rule {
                c.extend(asn1::tlv(0x81, r.as_bytes()));
            }
            if !ty.is_empty() {
                c.extend(asn1::tlv(0x82, ty.as_bytes()));
            }
            c.extend(asn1::tlv(0x83, &unescape(value)?));
            if dn {
                c.extend(asn1::tlv(0x84, &[0xff]));
            }
            Ok(asn1::tlv(0xa9, &c))
        }
        ">=" | "<=" | "~=" => {
            let tag = match op {
                ">=" => 0xa5,
                "<=" => 0xa6,
                _ => 0xa8,
            };
            Ok(asn1::tlv(tag, &[asn1::octets(attr.as_bytes()), asn1::octets(&unescape(value)?)].concat()))
        }
        _ if value == "*" => Ok(asn1::tlv(0x87, attr.as_bytes())),
        _ if value.contains('*') => {
            let pieces: Vec<&str> = value.split('*').collect();
            let mut subs = Vec::new();
            for (i, p) in pieces.iter().enumerate() {
                if p.is_empty() {
                    continue;
                }
                let tag = if i == 0 {
                    0x80
                } else if i == pieces.len() - 1 {
                    0x82
                } else {
                    0x81
                };
                subs.push(asn1::tlv(tag, &unescape(p)?));
            }
            Ok(asn1::tlv(0xa4, &[asn1::octets(attr.as_bytes()), asn1::seq(&subs)].concat()))
        }
        _ => Ok(asn1::tlv(0xa3, &[asn1::octets(attr.as_bytes()), asn1::octets(&unescape(value)?)].concat())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn filters_encode_as_rfc_4511() {
        // (cn=Babs Jensen) from RFC 4511's examples.
        assert_eq!(hex(&parse_filter("(cn=Babs Jensen)").unwrap()), "a3110402636e040b42616273204a656e73656e");
        assert_eq!(hex(&parse_filter("mail=*").unwrap()), "87046d61696c");
        let f = parse_filter("(&(objectClass=user)(!(userAccountControl:1.2.840.113556.1.4.803:=2))(mail=*@example.com))").unwrap();
        let n = asn1::parse(&f).unwrap();
        assert_eq!(n.tag, 0xa0);
        assert_eq!(n.children.len(), 3);
        assert_eq!(n.children[1].tag, 0xa2);
        assert_eq!(n.children[1].children[0].tag, 0xa9);
        assert_eq!(n.children[2].tag, 0xa4);
        assert_eq!(hex(&parse_filter("(o=a\\2ab)").unwrap()), "a30804016f0403612a62");
        assert!(parse_filter("(&(a=b)").is_err());
        assert!(parse_filter(&format!("{}(a=b){}", "(!".repeat(100_000), ")".repeat(100_000))).is_err());
        assert_eq!(escape("a*(b)"), "a\\2a\\28b\\29");
        // Signs of a comparison in a value are part of it.
        for v in ["a<=b", "a>=b", "a~=b", "a:=b", "a=b", "=", "<="] {
            assert_eq!(parse_filter(&format!("(cn={v})")).unwrap(), asn1::tlv(0xa3, &[asn1::octets(b"cn"), asn1::octets(v.as_bytes())].concat()));
        }
        assert_eq!(hex(&parse_filter("(age>=5)").unwrap()), "a5080403616765040135");
        assert_eq!(hex(&parse_filter("(age<=5)").unwrap()), "a6080403616765040135");
        assert_eq!(hex(&parse_filter("(cn~=b)").unwrap()), "a8070402636e040162");
    }
}
