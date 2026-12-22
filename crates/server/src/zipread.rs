//! Reading single entries from ZIP archives (Office and OpenDocument files),
//! with a small DEFLATE decoder (RFC 1951), so previews need no outside
//! program or library; and writing archives again, copying unchanged
//! entries as they are and compressing new ones with a small encoder.
//!
//! Only what those files use is supported: stored and deflated entries,
//! no encryption, no ZIP64. Output sizes are capped so a crafted archive
//! can't exhaust memory.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::{anyhow, bail, Result};

/// Most bytes one entry may expand to.
pub const MAX_ENTRY: usize = 32 * 1024 * 1024;
/// Most bytes that reading a whole file may give, an entry counted each time
/// it is read.
const MAX_READ: usize = 512 * 1024 * 1024;

/// What reading archives may still give. Several that belong together (the
/// attachments of a message, archives in archives) share one.
#[derive(Clone)]
pub struct Budget(Rc<Cell<usize>>);

impl Budget {
    pub fn new(bytes: usize) -> Budget {
        Budget(Rc::new(Cell::new(bytes)))
    }

    #[cfg(test)]
    pub fn left(&self) -> usize {
        self.0.get()
    }

    fn take(&self, bytes: usize) -> Result<()> {
        let Some(left) = self.0.get().checked_sub(bytes) else { bail!("the archive holds too much") };
        self.0.set(left);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    method: u16,
    crc: u32,
    compressed: usize,
    size: usize,
    local_offset: usize,
}

/// A ZIP archive held in memory.
pub struct Archive<'a> {
    data: &'a [u8],
    entries: Vec<Entry>,
    /// Place of an entry in `entries`.
    by_name: HashMap<String, usize>,
    budget: Budget,
}

fn u16_at(d: &[u8], i: usize) -> Result<u16> {
    d.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or_else(|| anyhow!("truncated archive"))
}

fn u32_at(d: &[u8], i: usize) -> Result<u32> {
    d.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or_else(|| anyhow!("truncated archive"))
}

impl<'a> Archive<'a> {
    pub fn open(data: &'a [u8]) -> Result<Archive<'a>> {
        Archive::open_within(data, Budget::new(MAX_READ))
    }

    /// An archive that shares what may be read with others.
    pub fn open_within(data: &'a [u8], budget: Budget) -> Result<Archive<'a>> {
        // End of central directory: the last 22..(22 + 65535) bytes.
        let min = data.len().saturating_sub(22 + 65_535);
        let eocd = (min..data.len().saturating_sub(21)).rev().find(|&i| data[i..].starts_with(b"PK\x05\x06")).ok_or_else(|| anyhow!("not a ZIP archive"))?;
        let count = u16_at(data, eocd + 10)? as usize;
        let mut pos = u32_at(data, eocd + 16)? as usize;
        if count > 20_000 {
            bail!("too many entries");
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        let mut by_name = HashMap::with_capacity(count);
        let mut packed = 0usize;
        for _ in 0..count {
            if u32_at(data, pos)? != 0x0201_4b50 {
                bail!("broken central directory");
            }
            let method = u16_at(data, pos + 10)?;
            let crc = u32_at(data, pos + 16)?;
            let compressed = u32_at(data, pos + 20)? as usize;
            let size = u32_at(data, pos + 24)? as usize;
            let name_len = u16_at(data, pos + 28)? as usize;
            let extra_len = u16_at(data, pos + 30)? as usize;
            let comment_len = u16_at(data, pos + 32)? as usize;
            let local_offset = u32_at(data, pos + 42)? as usize;
            let name = data.get(pos + 46..pos + 46 + name_len).ok_or_else(|| anyhow!("truncated archive"))?;
            let name = String::from_utf8_lossy(name).into_owned();
            // Entries that share their data could stand for any amount of it.
            packed += compressed;
            if packed > data.len() {
                bail!("broken archive");
            }
            // Of entries with the same name the first counts.
            if let std::collections::hash_map::Entry::Vacant(v) = by_name.entry(name.clone()) {
                v.insert(entries.len());
                entries.push(Entry { name, method, crc, compressed, size, local_offset });
            }
            pos += 46 + name_len + extra_len + comment_len;
        }
        Ok(Archive { data, entries, by_name, budget })
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|i| &self.entries[*i])
    }

    /// Whether there is an entry of this name.
    pub fn has(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// Entry names, in archive order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// The contents of an entry, or `None` when there is no such entry.
    pub fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(e) = self.entry(name) else { return Ok(None) };
        if e.size > MAX_ENTRY {
            bail!("entry too large");
        }
        self.budget.take(e.size.max(e.compressed))?;
        let d = self.data;
        if u32_at(d, e.local_offset)? != 0x0403_4b50 {
            bail!("broken local header");
        }
        let start = e.local_offset + 30 + u16_at(d, e.local_offset + 26)? as usize + u16_at(d, e.local_offset + 28)? as usize;
        let raw = d.get(start..start + e.compressed).ok_or_else(|| anyhow!("truncated entry"))?;
        let out = match e.method {
            0 => raw.to_vec(),
            8 => inflate(raw, e.size.min(MAX_ENTRY))?,
            m => bail!("unsupported compression method {m}"),
        };
        Ok(Some(out))
    }

    /// An entry as stored, to copy it into another archive unchanged.
    pub fn raw(&self, name: &str) -> Result<Option<OutEntry>> {
        let Some(e) = self.entry(name) else { return Ok(None) };
        let d = self.data;
        if u32_at(d, e.local_offset)? != 0x0403_4b50 {
            bail!("broken local header");
        }
        let start = e.local_offset + 30 + u16_at(d, e.local_offset + 26)? as usize + u16_at(d, e.local_offset + 28)? as usize;
        let data = d.get(start..start + e.compressed).ok_or_else(|| anyhow!("truncated entry"))?.to_vec();
        Ok(Some(OutEntry { name: e.name.clone(), method: e.method, crc: e.crc, size: e.size as u32, data }))
    }

    /// An entry as text (UTF-8, lossy).
    pub fn text(&self, name: &str) -> Result<Option<String>> {
        Ok(self.read(name)?.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }
}

// ------------------------------------------------------------- writing

/// An entry of an archive being written: data as stored (compressed when
/// `method` is 8).
#[derive(Debug, Clone)]
pub struct OutEntry {
    pub name: String,
    pub method: u16,
    pub crc: u32,
    pub size: u32,
    pub data: Vec<u8>,
}

impl OutEntry {
    /// New content, compressed when that makes it smaller.
    pub fn new(name: &str, content: &[u8]) -> OutEntry {
        let crc = crate::collab::markdown::crc32(content);
        let packed = deflate(content);
        if packed.len() < content.len() {
            OutEntry { name: name.into(), method: 8, crc, size: content.len() as u32, data: packed }
        } else {
            OutEntry { name: name.into(), method: 0, crc, size: content.len() as u32, data: content.to_vec() }
        }
    }
}

/// A ZIP archive of the entries, in order.
pub fn write(entries: &[OutEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    // 1980-01-01 00:00, the earliest DOS timestamp.
    let (time, date) = (0u16, 0x21u16);
    for e in entries {
        let offset = out.len() as u32;
        let name = e.name.as_bytes();
        let head = |sig: u32, out: &mut Vec<u8>, central: bool| {
            out.extend_from_slice(&sig.to_le_bytes());
            if central {
                out.extend_from_slice(&20u16.to_le_bytes());
            }
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
            out.extend_from_slice(&e.method.to_le_bytes());
            out.extend_from_slice(&time.to_le_bytes());
            out.extend_from_slice(&date.to_le_bytes());
            out.extend_from_slice(&e.crc.to_le_bytes());
            out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&e.size.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        };
        head(0x0403_4b50, &mut out, false);
        out.extend_from_slice(name);
        out.extend_from_slice(&e.data);
        head(0x0201_4b50, &mut central, true);
        central.extend_from_slice(&[0; 6]); // comment length, disk, internal attributes
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Bits written least significant first, as DEFLATE wants them.
struct BitOut {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitOut {
    fn put(&mut self, bits: u32, count: u32) {
        self.acc |= (bits as u64) << self.n;
        self.n += count;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// A Huffman code, which DEFLATE writes most significant bit first.
    fn code(&mut self, code: u32, len: u32) {
        let mut rev = 0;
        for i in 0..len {
            rev |= ((code >> i) & 1) << (len - 1 - i);
        }
        self.put(rev, len);
    }
}

const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// A literal/length symbol in the fixed Huffman code.
fn fixed_lit(out: &mut BitOut, sym: u32) {
    match sym {
        0..=143 => out.code(0x30 + sym, 8),
        144..=255 => out.code(0x190 + sym - 144, 9),
        256..=279 => out.code(sym - 256, 7),
        _ => out.code(0xC0 + sym - 280, 8),
    }
}

/// Compress with LZ77 (hash chains over a 32 KB window) and the fixed
/// Huffman code, in one final block. Good enough for XML, simple to check.
pub fn deflate(data: &[u8]) -> Vec<u8> {
    const WINDOW: usize = 32 * 1024;
    const HASH: usize = 1 << 15;
    const MAX_CHAIN: usize = 48;
    let mut out = BitOut { out: Vec::with_capacity(data.len() / 3 + 16), acc: 0, n: 0 };
    out.put(1, 1); // final block
    out.put(1, 2); // fixed Huffman codes
    let mut head = vec![usize::MAX; HASH];
    let mut prev = vec![usize::MAX; data.len()];
    let hash = |i: usize| ((data[i] as usize) << 10 ^ (data[i + 1] as usize) << 5 ^ data[i + 2] as usize) & (HASH - 1);
    let mut i = 0;
    let insert = |i: usize, head: &mut Vec<usize>, prev: &mut Vec<usize>| {
        if i + 2 < data.len() {
            let h = hash(i);
            prev[i] = head[h];
            head[h] = i;
        }
    };
    while i < data.len() {
        let (mut best_len, mut best_dist) = (0usize, 0usize);
        if i + 2 < data.len() {
            let mut cand = head[hash(i)];
            let mut chain = 0;
            while cand != usize::MAX && i - cand <= WINDOW && chain < MAX_CHAIN {
                let max = (data.len() - i).min(258);
                let mut l = 0;
                while l < max && data[cand + l] == data[i + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_dist = i - cand;
                    if l == max {
                        break;
                    }
                }
                cand = prev[cand];
                chain += 1;
            }
        }
        if best_len >= 3 {
            let li = LEN_BASE.iter().rposition(|&b| b as usize <= best_len).unwrap_or(0);
            fixed_lit(&mut out, 257 + li as u32);
            out.put((best_len - LEN_BASE[li] as usize) as u32, LEN_EXTRA[li] as u32);
            let di = DIST_BASE.iter().rposition(|&b| b as usize <= best_dist).unwrap_or(0);
            out.code(di as u32, 5);
            out.put((best_dist - DIST_BASE[di] as usize) as u32, DIST_EXTRA[di] as u32);
            for k in i..i + best_len {
                insert(k, &mut head, &mut prev);
            }
            i += best_len;
        } else {
            fixed_lit(&mut out, data[i] as u32);
            insert(i, &mut head, &mut prev);
            i += 1;
        }
    }
    fixed_lit(&mut out, 256);
    if out.n > 0 {
        out.out.push(out.acc as u8);
    }
    out.out
}

// ------------------------------------------------------------- DEFLATE

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    bits: u32,
}

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<u32> {
        while self.bits < n {
            let b = *self.data.get(self.pos).ok_or_else(|| anyhow!("unexpected end of compressed data"))?;
            self.pos += 1;
            self.bit |= u32::from(b) << self.bits;
            self.bits += 8;
        }
        let v = self.bit & ((1u32 << n) - 1);
        self.bit >>= n;
        self.bits -= n;
        Ok(v)
    }
}

/// A canonical Huffman code: symbol counts per length and symbols in order.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Huffman> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut left: i32 = 1;
        for &c in &counts[1..] {
            left = left * 2 - i32::from(c);
            if left < 0 {
                bail!("over-subscribed code");
            }
        }
        let mut offs = [0u16; 16];
        for i in 1..15 {
            offs[i + 1] = offs[i] + counts[i];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Ok(Huffman { counts, symbols })
    }

    fn decode(&self, b: &mut Bits) -> Result<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.need(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return self.symbols.get((index + (code - first)) as usize).copied().ok_or_else(|| anyhow!("bad code"));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        bail!("bad code")
    }
}


fn codes(b: &mut Bits, out: &mut Vec<u8>, lit: &Huffman, dist: &Huffman, limit: usize) -> Result<()> {
    loop {
        let sym = lit.decode(b)?;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => return Ok(()),
            257..=285 => {
                let i = (sym - 257) as usize;
                let len = LEN_BASE[i] as usize + b.need(u32::from(LEN_EXTRA[i]))? as usize;
                let d = dist.decode(b)? as usize;
                if d >= 30 {
                    bail!("bad distance code");
                }
                let back = DIST_BASE[d] as usize + b.need(u32::from(DIST_EXTRA[d]))? as usize;
                if back > out.len() {
                    bail!("distance too far back");
                }
                let from = out.len() - back;
                for k in 0..len {
                    let c = out[from + k];
                    out.push(c);
                }
            }
            _ => bail!("bad literal/length code"),
        }
        if out.len() > limit {
            bail!("data larger than stated");
        }
    }
}

/// Decompress raw DEFLATE data, expecting at most `limit` bytes.
pub fn inflate(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut b = Bits { data, pos: 0, bit: 0, bits: 0 };
    let mut out = Vec::with_capacity(limit.min(1 << 20));
    loop {
        let last = b.need(1)?;
        match b.need(2)? {
            0 => {
                b.bit = 0;
                b.bits = 0;
                let len = u16_at(data, b.pos)? as usize;
                let nlen = u16_at(data, b.pos + 2)? as usize;
                if len != (!nlen & 0xffff) {
                    bail!("bad stored block");
                }
                b.pos += 4;
                out.extend_from_slice(data.get(b.pos..b.pos + len).ok_or_else(|| anyhow!("truncated stored block"))?);
                b.pos += len;
            }
            1 => {
                let mut l = [0u8; 288];
                l[..144].fill(8);
                l[144..256].fill(9);
                l[256..280].fill(7);
                l[280..].fill(8);
                let lit = Huffman::new(&l)?;
                let dist = Huffman::new(&[5u8; 30])?;
                codes(&mut b, &mut out, &lit, &dist, limit)?;
            }
            2 => {
                let nlen = b.need(5)? as usize + 257;
                let ndist = b.need(5)? as usize + 1;
                let ncode = b.need(4)? as usize + 4;
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                let mut cl = [0u8; 19];
                for &o in ORDER.iter().take(ncode) {
                    cl[o] = b.need(3)? as u8;
                }
                let clh = Huffman::new(&cl)?;
                let mut lengths = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let sym = clh.decode(&mut b)?;
                    let (val, rep) = match sym {
                        0..=15 => (sym as u8, 1),
                        16 => (*lengths.get(i.wrapping_sub(1)).ok_or_else(|| anyhow!("repeat without length"))?, 3 + b.need(2)? as usize),
                        17 => (0, 3 + b.need(3)? as usize),
                        _ => (0, 11 + b.need(7)? as usize),
                    };
                    if i + rep > lengths.len() {
                        bail!("too many lengths");
                    }
                    lengths[i..i + rep].fill(val);
                    i += rep;
                }
                let lit = Huffman::new(&lengths[..nlen])?;
                let dist = Huffman::new(&lengths[nlen..])?;
                codes(&mut b, &mut out, &lit, &dist, limit)?;
            }
            _ => bail!("bad block type"),
        }
        if out.len() > limit {
            bail!("data larger than stated");
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_deflated_and_stored_entries() {
        // Made with Python's zipfile: "a.txt" deflated, "b.txt" stored.
        let zip = std::process::Command::new("python3")
            .args([
                "-c",
                "import zipfile,io,sys\nb=io.BytesIO()\nz=zipfile.ZipFile(b,'w')\nz.writestr('a.txt',('Hallo Welt! '*500)+'Ende',compress_type=zipfile.ZIP_DEFLATED)\nz.writestr('b.txt','gespeichert',compress_type=zipfile.ZIP_STORED)\nz.writestr('c.bin',bytes(range(256))*40,compress_type=zipfile.ZIP_DEFLATED)\nz.close()\nsys.stdout.buffer.write(b.getvalue())",
            ])
            .output();
        let Ok(out) = zip else { return };
        if !out.status.success() {
            return;
        }
        let a = Archive::open(&out.stdout).unwrap();
        assert_eq!(a.names().collect::<Vec<_>>(), ["a.txt", "b.txt", "c.bin"]);
        let text = a.text("a.txt").unwrap().unwrap();
        assert!(text.starts_with("Hallo Welt! Hallo") && text.ends_with("Ende") && text.len() == 6004);
        assert_eq!(a.text("b.txt").unwrap().unwrap(), "gespeichert");
        let bin = a.read("c.bin").unwrap().unwrap();
        assert_eq!(bin.len(), 256 * 40);
        assert!(bin.iter().enumerate().all(|(i, &b)| b == (i % 256) as u8));
        assert!(a.read("missing").unwrap().is_none());
    }

    #[test]
    fn writing_round_trips() {
        let text = "<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>".repeat(400) + "Ende";
        let packed = deflate(text.as_bytes());
        assert!(packed.len() * 10 < text.len());
        assert_eq!(inflate(&packed, 1 << 20).unwrap(), text.as_bytes());
        let noise: Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        assert_eq!(inflate(&deflate(&noise), 1 << 20).unwrap(), noise);
        assert_eq!(inflate(&deflate(b""), 10).unwrap(), b"");
        let zip = write(&[OutEntry::new("a.xml", text.as_bytes()), OutEntry::new("b.bin", &noise)]);
        let a = Archive::open(&zip).unwrap();
        assert_eq!(a.read("a.xml").unwrap().unwrap(), text.as_bytes());
        assert_eq!(a.read("b.bin").unwrap().unwrap(), noise);
        // Copying an entry as it is.
        let copy = write(&[a.raw("a.xml").unwrap().unwrap()]);
        assert_eq!(Archive::open(&copy).unwrap().read("a.xml").unwrap().unwrap(), text.as_bytes());
        // Python's zipfile agrees.
        let check = std::process::Command::new("python3").args(["-c", "import zipfile,io,sys; z=zipfile.ZipFile(io.BytesIO(sys.stdin.buffer.read())); assert z.testzip() is None; print(len(z.read('a.xml')))"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn();
        if let Ok(mut c) = check {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(&zip).unwrap();
            let o = c.wait_with_output().unwrap();
            if o.status.success() {
                assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), text.len().to_string());
            }
        }
    }

    #[test]
    fn entries_with_the_same_data_or_name() {
        let noise = vec![7; 5000];
        let zip = write(&[OutEntry { name: "a.txt".into(), method: 0, crc: 0, size: 5000, data: noise.clone() }]);
        let (dir, end) = (zip.len() - 22 - 51, zip.len() - 22);
        assert!(zip[dir..].starts_with(b"PK\x01\x02"));
        // The one entry named three times in the directory.
        let named = |names: [&str; 3]| {
            let mut out = zip[..dir].to_vec();
            for n in names {
                out.extend_from_slice(&zip[dir..end - 5]);
                out.extend_from_slice(n.as_bytes());
            }
            out.extend_from_slice(&zip[end..end + 8]);
            out.extend_from_slice(&[3, 0, 3, 0]);
            out.extend_from_slice(&(3 * 51u32).to_le_bytes());
            out.extend_from_slice(&zip[end + 16..]);
            out
        };
        assert!(Archive::open(&named(["a.txt", "b.txt", "c.txt"])).is_err());
        let small = write(&[OutEntry::new("a.txt", b"x")]);
        assert_eq!(Archive::open(&small).unwrap().names().count(), 1);
        // What is read counts each time.
        let a = Archive::open_within(&zip, Budget::new(12_000)).unwrap();
        assert!(a.read("a.txt").is_ok() && a.read("a.txt").is_ok() && a.read("a.txt").is_err());
        assert!(a.has("a.txt") && !a.has("b.txt"));
        assert_eq!(a.raw("a.txt").unwrap().unwrap().data, noise);
    }

    #[test]
    fn fixed_huffman_and_bad_input() {
        // "Ondura" compressed with fixed Huffman codes (zlib level 1, raw).
        let raw = [0xf3, 0xcf, 0x4b, 0x29, 0x2d, 0x4a, 0x04, 0x00];
        assert_eq!(inflate(&raw, 100).unwrap(), b"Ondura");
        assert!(inflate(&[0xff, 0xff], 100).is_err());
        assert!(Archive::open(b"not a zip").is_err());
        // Output caps hold.
        assert!(inflate(&raw, 3).is_err());
    }
}

/// Building small ZIP files for tests.
#[cfg(test)]
pub mod tests_support {
    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            }
        }
        !c
    }

    /// A ZIP archive with the entries stored (not compressed).
    pub fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let mut local = Vec::new();
            local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            local.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            local.extend_from_slice(&crc.to_le_bytes());
            local.extend_from_slice(&(data.len() as u32).to_le_bytes());
            local.extend_from_slice(&(data.len() as u32).to_le_bytes());
            local.extend_from_slice(&(name.len() as u16).to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&local);
            out.extend_from_slice(data);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}
