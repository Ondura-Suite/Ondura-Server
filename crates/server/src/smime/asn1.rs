//! A small BER reader and DER writer, enough for X.509 certificates, CMS
//! (SignedData, EnvelopedData) and PKCS#12.
//!
//! The reader accepts indefinite lengths and constructed strings, which other
//! mail programs use for large messages; every element keeps its encoded bytes
//! so signatures over them can be checked.

use anyhow::{Result, bail};

pub const BOOLEAN: u8 = 0x01;
pub const INTEGER: u8 = 0x02;
pub const BIT_STRING: u8 = 0x03;
pub const OCTET_STRING: u8 = 0x04;
pub const NULL: u8 = 0x05;
pub const OID: u8 = 0x06;
pub const UTF8_STRING: u8 = 0x0c;
pub const PRINTABLE_STRING: u8 = 0x13;
pub const IA5_STRING: u8 = 0x16;
pub const UTC_TIME: u8 = 0x17;
pub const GENERALIZED_TIME: u8 = 0x18;
pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;

/// Deepest nesting the reader follows.
const MAX_DEPTH: usize = 40;

/// Elements read from one structure. An element of two bytes takes sixty to
/// keep, so a mail full of them would fill the memory. Certificates and
/// recipients need a few hundred each, long content comes in pieces of a
/// kilobyte or so.
const MAX_ELEMENTS: usize = 50_000;
const BYTES_PER_ELEMENT: usize = 64;

/// One decoded element.
#[derive(Debug, Clone)]
pub struct Node<'a> {
    /// The identifier octet (class, constructed bit and tag number < 31).
    pub tag: u8,
    /// The whole element as encoded (identifier, length and content).
    pub raw: &'a [u8],
    /// The content octets of a primitive element (empty when constructed).
    pub content: &'a [u8],
    pub children: Vec<Node<'a>>,
}

impl<'a> Node<'a> {
    pub fn constructed(&self) -> bool {
        self.tag & 0x20 != 0
    }

    /// The tag number of a context-specific element (`[n]`).
    pub fn context(&self) -> Option<u8> {
        (self.tag & 0xc0 == 0x80).then_some(self.tag & 0x1f)
    }

    pub fn child(&self, i: usize) -> Result<&Node<'a>> {
        match self.children.get(i) {
            Some(c) => Ok(c),
            None => bail!("malformed structure: element {i} missing"),
        }
    }

    /// The first child with the given context tag (`[n]`).
    pub fn find_context(&self, n: u8) -> Option<&Node<'a>> {
        self.children.iter().find(|c| c.context() == Some(n))
    }

    pub fn expect(&self, tag: u8) -> Result<&Self> {
        if self.tag != tag {
            bail!("malformed structure: tag {:#04x} where {tag:#04x} was expected", self.tag);
        }
        Ok(self)
    }

    /// The bytes of a string, joining the pieces of a constructed string.
    pub fn bytes(&self) -> Vec<u8> {
        if self.constructed() {
            self.children.iter().flat_map(|c| c.bytes()).collect()
        } else {
            self.content.to_vec()
        }
    }

    /// An OBJECT IDENTIFIER in dotted form.
    pub fn oid(&self) -> Result<String> {
        self.expect(OID)?;
        oid_to_string(self.content)
    }

    /// A small non-negative INTEGER.
    pub fn small_int(&self) -> Result<u64> {
        self.expect(INTEGER)?;
        if self.content.len() > 8 || self.content.first().is_some_and(|b| b & 0x80 != 0) {
            bail!("integer out of range");
        }
        Ok(self.content.iter().fold(0u64, |a, b| (a << 8) | *b as u64))
    }

    /// The magnitude of an INTEGER, without leading zero bytes.
    pub fn uint_bytes(&self) -> Result<&'a [u8]> {
        self.expect(INTEGER)?;
        let mut c = self.content;
        while c.len() > 1 && c[0] == 0 {
            c = &c[1..];
        }
        Ok(c)
    }

    /// The content of a BIT STRING without unused bits.
    pub fn bit_string(&self) -> Result<Vec<u8>> {
        self.expect(BIT_STRING)?;
        let b = self.bytes();
        match b.split_first() {
            Some((0, rest)) => Ok(rest.to_vec()),
            _ => bail!("unsupported bit string"),
        }
    }

    /// A text value (UTF8, Printable, IA5, T61 or BMP string).
    pub fn text(&self) -> String {
        let b = self.bytes();
        match self.tag {
            0x1e => {
                let units: Vec<u16> = b.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            }
            _ => String::from_utf8_lossy(&b).into_owned(),
        }
    }

    /// A UTCTime or GeneralizedTime as Unix seconds.
    pub fn time(&self) -> Result<i64> {
        let s = std::str::from_utf8(self.content)?.trim_end_matches('Z');
        if !s.is_ascii() {
            bail!("bad time");
        }
        let (y, rest) = match self.tag {
            UTC_TIME if s.len() >= 10 => {
                let yy: i64 = s[..2].parse()?;
                (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
            }
            GENERALIZED_TIME if s.len() >= 12 => (s[..4].parse()?, &s[4..]),
            _ => bail!("unsupported time"),
        };
        let num = |r: &str, i: usize| -> Result<i64> { Ok(r.get(i..i + 2).unwrap_or("00").parse().unwrap_or(0)) };
        let (mo, d, h, mi, se) = (num(rest, 0)?, num(rest, 2)?, num(rest, 4)?, num(rest, 6)?, num(rest, 8)?);
        let date = chrono::NaiveDate::from_ymd_opt(y as i32, mo as u32, d as u32).ok_or_else(|| anyhow::anyhow!("bad date"))?;
        Ok(date.and_hms_opt(h as u32, mi as u32, se as u32).ok_or_else(|| anyhow::anyhow!("bad time"))?.and_utc().timestamp())
    }
}

/// Parse one element that fills `data` (trailing bytes are ignored).
pub fn parse(data: &[u8]) -> Result<Node<'_>> {
    parse_up_to(data, MAX_ELEMENTS + data.len() / BYTES_PER_ELEMENT)
}

fn parse_up_to(data: &[u8], mut elements: usize) -> Result<Node<'_>> {
    let (node, _) = parse_at(data, 0, &mut elements)?;
    Ok(node)
}

/// The elements that follow each other in `data`, one at a time and none
/// taken apart (`content` is there for constructed ones as well). For
/// revocation lists: as a tree their entries, hundreds of thousands, would
/// take fifteen times their size.
pub fn flat(data: &[u8]) -> Flat<'_> {
    Flat(data)
}

pub struct Flat<'a>(&'a [u8]);

impl<'a> Flat<'a> {
    /// The next one, which has to be there.
    pub fn need(&mut self) -> Result<Node<'a>> {
        self.next().unwrap_or_else(|| bail!("malformed structure: it ends too early"))
    }

    /// How many bytes are still to come.
    pub fn left(&self) -> usize {
        self.0.len()
    }
}

impl<'a> Iterator for Flat<'a> {
    type Item = Result<Node<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let data = std::mem::take(&mut self.0);
        if data.is_empty() {
            return None;
        }
        Some(header(data).and_then(|(tag, len, hdr)| {
            let len = len.ok_or_else(|| anyhow::anyhow!("an element without a length"))?;
            let end = hdr.checked_add(len).filter(|e| *e <= data.len()).ok_or_else(|| anyhow::anyhow!("truncated element"))?;
            self.0 = &data[end..];
            Ok(Node { tag, raw: &data[..end], content: &data[hdr..end], children: Vec::new() })
        }))
    }
}

/// The identifier of the element `data` begins with, the length of its
/// content (none when an end mark follows it) and how many bytes both take.
fn header(data: &[u8]) -> Result<(u8, Option<usize>, usize)> {
    if data.len() < 2 {
        bail!("truncated element");
    }
    let tag = data[0];
    if tag & 0x1f == 0x1f {
        bail!("high tag numbers are not supported");
    }
    Ok(match data[1] {
        0x80 => (tag, None, 2),
        l if l < 0x80 => (tag, Some(l as usize), 2),
        l => {
            let n = (l & 0x7f) as usize;
            if n > 4 || data.len() < 2 + n {
                bail!("bad length");
            }
            (tag, Some(data[2..2 + n].iter().fold(0usize, |a, b| (a << 8) | *b as usize)), 2 + n)
        }
    })
}

/// `left`: how many more elements may be read.
fn parse_at<'a>(data: &'a [u8], depth: usize, left: &mut usize) -> Result<(Node<'a>, usize)> {
    if depth > MAX_DEPTH {
        bail!("structure nested too deeply");
    }
    *left = left.checked_sub(1).ok_or_else(|| anyhow::anyhow!("too many elements"))?;
    let (tag, len, hdr) = header(data)?;
    let constructed = tag & 0x20 != 0;
    match len {
        Some(len) => {
            let end = hdr.checked_add(len).filter(|e| *e <= data.len()).ok_or_else(|| anyhow::anyhow!("truncated element"))?;
            let body = &data[hdr..end];
            let mut children = Vec::new();
            if constructed {
                let mut pos = 0;
                while pos < body.len() {
                    let (c, used) = parse_at(&body[pos..], depth + 1, left)?;
                    children.push(c);
                    pos += used;
                }
            }
            Ok((Node { tag, raw: &data[..end], content: if constructed { &[] } else { body }, children }, end))
        }
        None => {
            if !constructed {
                bail!("indefinite length on a primitive element");
            }
            let mut pos = hdr;
            let mut children = Vec::new();
            loop {
                if data.len() < pos + 2 {
                    bail!("truncated element");
                }
                if data[pos] == 0 && data[pos + 1] == 0 {
                    pos += 2;
                    break;
                }
                let (c, used) = parse_at(&data[pos..], depth + 1, left)?;
                children.push(c);
                pos += used;
            }
            Ok((Node { tag, raw: &data[..pos], content: &[], children }, pos))
        }
    }
}

pub fn oid_to_string(b: &[u8]) -> Result<String> {
    if b.is_empty() {
        bail!("empty object identifier");
    }
    let mut parts: Vec<u64> = Vec::new();
    let mut v: u64 = 0;
    for (i, byte) in b.iter().enumerate() {
        v = (v << 7) | (byte & 0x7f) as u64;
        if byte & 0x80 == 0 {
            if parts.is_empty() {
                let first = (v / 40).min(2);
                parts.push(first);
                parts.push(v - first * 40);
            } else {
                parts.push(v);
            }
            v = 0;
        } else if i == b.len() - 1 || v > u64::MAX >> 8 {
            bail!("bad object identifier");
        }
    }
    Ok(parts.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("."))
}

// ------------------------------------------------------------------ writer

/// Encode an element with the given identifier and content (DER lengths).
pub fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let bytes: Vec<u8> = n.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }
    out.extend_from_slice(content);
    out
}

pub fn seq(items: &[Vec<u8>]) -> Vec<u8> {
    tlv(SEQUENCE, &items.concat())
}

/// A SET OF, sorted by encoding as DER requires.
pub fn set_of(items: &[Vec<u8>]) -> Vec<u8> {
    let mut v = items.to_vec();
    v.sort();
    tlv(SET, &v.concat())
}

/// `[n]` EXPLICIT (constructed, wrapping a whole element).
pub fn explicit(n: u8, inner: &[u8]) -> Vec<u8> {
    tlv(0xa0 | n, inner)
}

/// `[n]` IMPLICIT around content octets; `constructed` for SET/SEQUENCE.
pub fn implicit(n: u8, constructed: bool, content: &[u8]) -> Vec<u8> {
    tlv(if constructed { 0xa0 | n } else { 0x80 | n }, content)
}

pub fn octets(b: &[u8]) -> Vec<u8> {
    tlv(OCTET_STRING, b)
}

pub fn null() -> Vec<u8> {
    vec![NULL, 0]
}

pub fn small_uint(v: u64) -> Vec<u8> {
    uint(&v.to_be_bytes())
}

/// A non-negative INTEGER from big-endian magnitude bytes.
pub fn uint(b: &[u8]) -> Vec<u8> {
    let mut c: Vec<u8> = b.iter().copied().skip_while(|x| *x == 0).collect();
    if c.is_empty() || c[0] & 0x80 != 0 {
        c.insert(0, 0);
    }
    tlv(INTEGER, &c)
}

pub fn oid(dotted: &str) -> Vec<u8> {
    let parts: Vec<u64> = dotted.split('.').filter_map(|p| p.parse().ok()).collect();
    let mut body = Vec::new();
    let mut push = |mut v: u64| {
        let mut tmp = vec![(v & 0x7f) as u8];
        v >>= 7;
        while v > 0 {
            tmp.push(0x80 | (v & 0x7f) as u8);
            v >>= 7;
        }
        tmp.reverse();
        body.extend_from_slice(&tmp);
    };
    if parts.len() >= 2 {
        push(parts[0] * 40 + parts[1]);
        for p in &parts[2..] {
            push(*p);
        }
    }
    tlv(OID, &body)
}

/// AlgorithmIdentifier with optional parameters.
pub fn alg(dotted: &str, params: Option<Vec<u8>>) -> Vec<u8> {
    match params {
        Some(p) => seq(&[oid(dotted), p]),
        None => seq(&[oid(dotted)]),
    }
}

/// A UTCTime for Unix seconds (years 1950–2049).
pub fn utc_time(ts: i64) -> Vec<u8> {
    let t = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_default();
    tlv(UTC_TIME, t.format("%y%m%d%H%M%SZ").to_string().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oids_round_trip() {
        for o in ["1.2.840.113549.1.7.2", "2.16.840.1.101.3.4.2.1", "2.5.29.17", "1.3.14.3.2.26"] {
            let enc = oid(o);
            assert_eq!(parse(&enc).unwrap().oid().unwrap(), o);
        }
        assert_eq!(oid("1.2.840.113549"), vec![0x06, 0x06, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d]);
    }

    #[test]
    fn indefinite_lengths_and_constructed_strings() {
        // SEQUENCE (indefinite) { OCTET STRING constructed (indefinite) { "ab", "cd" }, INTEGER 5 }
        let ber = [0x30, 0x80, 0x24, 0x80, 0x04, 0x02, b'a', b'b', 0x04, 0x02, b'c', b'd', 0, 0, 0x02, 0x01, 0x05, 0, 0];
        let n = parse(&ber).unwrap();
        assert_eq!(n.raw.len(), ber.len());
        assert_eq!(n.child(0).unwrap().bytes(), b"abcd");
        assert_eq!(n.child(1).unwrap().small_int().unwrap(), 5);
        assert!(parse(&[0x30, 0x05, 0x02, 0x01]).is_err());
        assert!(parse(&[0x04, 0x80, 0, 0]).is_err());
    }

    #[test]
    fn long_lengths_and_integers() {
        let big = vec![7u8; 300];
        let enc = octets(&big);
        assert_eq!(&enc[..4], &[0x04, 0x82, 0x01, 0x2c]);
        assert_eq!(parse(&enc).unwrap().content.len(), 300);
        assert_eq!(uint(&[0x80]), vec![0x02, 0x02, 0x00, 0x80]);
        assert_eq!(parse(&uint(&[0, 0, 0x80, 1])).unwrap().uint_bytes().unwrap(), &[0x80, 1]);
        assert_eq!(small_uint(0), vec![0x02, 0x01, 0x00]);
    }

    #[test]
    fn times() {
        let enc = utc_time(1_700_000_000);
        let t = parse(&enc).unwrap();
        assert_eq!(t.time().unwrap(), 1_700_000_000);
        let g = tlv(GENERALIZED_TIME, b"20500101000000Z");
        assert_eq!(parse(&g).unwrap().time().unwrap(), 2_524_608_000);
    }
}
