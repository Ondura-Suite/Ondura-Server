//! PDF files edited in the browser: pages turned, reordered and removed,
//! annotations (highlight, underline, strike-through, ink, text boxes,
//! notes, drawn signatures) and form fields filled in.
//!
//! While a PDF is open its editable state lives in a collaborative document
//! as text (see `read_pdf`); the pages themselves stay in the file and the
//! browser shows them as pictures made by poppler.
//!
//! Text form, one line per entry, each a JSON object after a one-letter tag:
//!
//! - `F {"signed":bool}` — about the file (it holds a filled signature field).
//! - `P {"o":i,"r":deg,"b":[x0,y0,x1,y1]}` — a page, in the order shown: `o`
//!   is its index in the file, `r` its rotation, `b` its visible box. A page
//!   without a line is removed. Pages put in from elsewhere have an `o`
//!   past the file's pages (any number not in use) and `s`: the name of a
//!   PDF added in the editor (see `write_with`) with `i`, the page there,
//!   or `"blank"` for an empty page of size `b`.
//! - `V {"n":name,"t":"tx|cb|rb|ch","v":value,...}` — a form field with its
//!   widgets (`w`: page and box, `on` the checked state), choices `o`,
//!   `ml` (several lines), `ro` (read-only) and `fs` (font size).
//! - `A {"id":..,"p":i,"k":kind,...}` — an annotation on page `i` (index in
//!   the file): `k` is `highlight`, `underline`, `strike`, `ink`, `text` or
//!   `note`; `q` quads, `ink` paths, `r` box, `c` colour, `w` line width,
//!   `t` text, `fs` font size, `au` author, `op` opacity, `bg` a text box's
//!   background (written as its `C`), `rp` the box of page text a text
//!   box replaces (see below). Annotations read
//!   from the file carry `ref`, the object they came from.
//!
//! Coordinates are PDF points on the page as stored (before its rotation),
//! with the origin at the bottom left.
//!
//! A new text box with `rp` (and `bg`) replaces the page text in that box
//! for real: the glyphs there are taken out of the page's content stream
//! and the box's text is drawn into the page instead (see `pagetext`); no
//! annotation is written. Where the content can't be read, or nothing was
//! found to take out, the background is painted over the old text. In a
//! signed file the text box stays an annotation, so the signature holds.
//!
//! Writing back appends the changes to the file as an incremental update:
//! everything already in it stays byte for byte, so signatures stay intact.
//! Removing pages writes the file anew instead, so the removed pages are
//! really gone.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

mod clean;
pub mod create;
mod metrics;
mod pagetext;
mod redact;
mod sign;

pub use redact::redact;
pub use sign::{Place, SignatureInfo, sign, signatures};

// ---------------------------------------------------------------------------
// Objects

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Obj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(Vec<u8>),
    /// Names hold their bytes as Latin-1 characters.
    Name(String),
    Array(Vec<Obj>),
    Dict(Dict),
    Ref(u32, u16),
    /// Dictionary and raw (still encoded) data.
    Stream(Dict, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Dict(Vec<(String, Obj)>);

impl Dict {
    fn get(&self, k: &str) -> Option<&Obj> {
        self.0.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    fn set(&mut self, k: &str, v: Obj) {
        match self.0.iter_mut().find(|(n, _)| n == k) {
            Some(e) => e.1 = v,
            None => self.0.push((k.to_string(), v)),
        }
    }
    fn remove(&mut self, k: &str) {
        self.0.retain(|(n, _)| n != k);
    }
    fn with(mut self, k: &str, v: Obj) -> Dict {
        self.set(k, v);
        self
    }
}

impl Obj {
    fn dict(&self) -> Option<&Dict> {
        match self {
            Obj::Dict(d) | Obj::Stream(d, _) => Some(d),
            _ => None,
        }
    }
    fn num(&self) -> Option<f64> {
        match self {
            Obj::Int(i) => Some(*i as f64),
            Obj::Real(r) => Some(*r),
            _ => None,
        }
    }
    fn name(&self) -> Option<&str> {
        match self {
            Obj::Name(n) => Some(n),
            _ => None,
        }
    }
    fn name_of(s: &str) -> Obj {
        Obj::Name(s.to_string())
    }
    fn array(&self) -> Option<&[Obj]> {
        match self {
            Obj::Array(a) => Some(a),
            _ => None,
        }
    }
    fn reals(v: &[f64]) -> Obj {
        Obj::Array(v.iter().map(|x| real(*x)).collect())
    }
}

fn real(x: f64) -> Obj {
    let r = (x * 1000.0).round() / 1000.0;
    if r.fract() == 0.0 && r.abs() < 1e15 { Obj::Int(r as i64) } else { Obj::Real(r) }
}

// ---------------------------------------------------------------------------
// Reading objects

fn is_ws(c: u8) -> bool {
    matches!(c, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delim(c: u8) -> bool {
    b"()<>[]{}/%".contains(&c)
}

fn is_regular(c: u8) -> bool {
    !is_ws(c) && !is_delim(c)
}

struct Lex<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Lex<'a> {
    fn new(d: &'a [u8], p: usize) -> Self {
        Lex { d, p }
    }
    fn peek(&self) -> Option<u8> {
        self.d.get(self.p).copied()
    }
    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if is_ws(c) {
                self.p += 1;
            } else if c == b'%' {
                while let Some(c) = self.peek() {
                    if c == b'\n' || c == b'\r' {
                        break;
                    }
                    self.p += 1;
                }
            } else {
                break;
            }
        }
    }
    fn starts(&self, s: &[u8]) -> bool {
        self.d.get(self.p..self.p + s.len()) == Some(s)
    }
    /// A keyword (followed by a delimiter or the end).
    fn keyword(&mut self, s: &[u8]) -> bool {
        if self.starts(s) && self.d.get(self.p + s.len()).is_none_or(|c| !is_regular(*c)) {
            self.p += s.len();
            true
        } else {
            false
        }
    }
    fn word(&mut self) -> &'a [u8] {
        let s = self.p;
        while self.peek().is_some_and(is_regular) {
            self.p += 1;
        }
        &self.d[s..self.p]
    }
    fn uint(&mut self) -> Option<u64> {
        self.skip_ws();
        let s = self.p;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.p += 1;
        }
        if s == self.p || self.peek().is_some_and(is_regular) {
            self.p = s;
            return None;
        }
        std::str::from_utf8(&self.d[s..self.p]).ok()?.parse().ok()
    }

    fn obj(&mut self, depth: usize) -> Result<Obj> {
        if depth > 64 {
            bail!("nested too deeply");
        }
        self.skip_ws();
        let Some(c) = self.peek() else { bail!("unexpected end") };
        match c {
            b'/' => {
                self.p += 1;
                let raw = self.word();
                let mut out = String::new();
                let mut i = 0;
                while i < raw.len() {
                    if raw[i] == b'#'
                        && let Some(h) = raw.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())
                    {
                        out.push(h as char);
                        i += 3;
                    } else {
                        out.push(raw[i] as char);
                        i += 1;
                    }
                }
                Ok(Obj::Name(out))
            }
            b'(' => {
                self.p += 1;
                let mut out = Vec::new();
                let mut depth = 1;
                loop {
                    let Some(c) = self.peek() else { bail!("unterminated string") };
                    self.p += 1;
                    match c {
                        b'(' => {
                            depth += 1;
                            out.push(c);
                        }
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            out.push(c);
                        }
                        b'\r' => {
                            if self.peek() == Some(b'\n') {
                                self.p += 1;
                            }
                            out.push(b'\n');
                        }
                        b'\\' => {
                            let Some(e) = self.peek() else { bail!("unterminated string") };
                            self.p += 1;
                            match e {
                                b'n' => out.push(b'\n'),
                                b'r' => out.push(b'\r'),
                                b't' => out.push(b'\t'),
                                b'b' => out.push(8),
                                b'f' => out.push(12),
                                b'0'..=b'7' => {
                                    let mut v = (e - b'0') as u32;
                                    for _ in 0..2 {
                                        match self.peek() {
                                            Some(d @ b'0'..=b'7') => {
                                                v = v * 8 + (d - b'0') as u32;
                                                self.p += 1;
                                            }
                                            _ => break,
                                        }
                                    }
                                    out.push(v as u8);
                                }
                                b'\r' => {
                                    if self.peek() == Some(b'\n') {
                                        self.p += 1;
                                    }
                                }
                                b'\n' => {}
                                other => out.push(other),
                            }
                        }
                        _ => out.push(c),
                    }
                }
                Ok(Obj::Str(out))
            }
            b'<' if self.d.get(self.p + 1) == Some(&b'<') => {
                self.p += 2;
                let mut d = Dict::default();
                loop {
                    self.skip_ws();
                    if self.starts(b">>") {
                        self.p += 2;
                        break;
                    }
                    match self.obj(depth + 1)? {
                        Obj::Name(k) => {
                            self.skip_ws();
                            if self.starts(b">>") {
                                break;
                            }
                            let v = self.obj(depth + 1)?;
                            if !matches!(v, Obj::Null) {
                                d.set(&k, v);
                            }
                        }
                        _ => bail!("dictionary key is not a name"),
                    }
                }
                Ok(Obj::Dict(d))
            }
            b'<' => {
                self.p += 1;
                let mut hex = Vec::new();
                loop {
                    let Some(c) = self.peek() else { bail!("unterminated hex string") };
                    self.p += 1;
                    if c == b'>' {
                        break;
                    }
                    if c.is_ascii_hexdigit() {
                        hex.push((c as char).to_digit(16).unwrap_or(0) as u8);
                    }
                }
                if hex.len() % 2 == 1 {
                    hex.push(0);
                }
                Ok(Obj::Str(hex.chunks(2).map(|p| p[0] << 4 | p[1]).collect()))
            }
            b'[' => {
                self.p += 1;
                let mut a = Vec::new();
                loop {
                    self.skip_ws();
                    match self.peek() {
                        Some(b']') => {
                            self.p += 1;
                            break;
                        }
                        None => bail!("unterminated array"),
                        _ => a.push(self.obj(depth + 1)?),
                    }
                }
                Ok(Obj::Array(a))
            }
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                let w = self.word();
                let s = std::str::from_utf8(w).unwrap_or("0");
                if let Ok(i) = s.parse::<i64>() {
                    // "n g R"
                    if i >= 0 && w[0].is_ascii_digit() {
                        let save = self.p;
                        if let Some(g) = self.uint() {
                            self.skip_ws();
                            if self.keyword(b"R") {
                                return Ok(Obj::Ref(i as u32, g as u16));
                            }
                        }
                        self.p = save;
                    }
                    return Ok(Obj::Int(i));
                }
                if let Some(r) = s.parse::<f64>().ok().filter(|r| r.is_finite()) {
                    return Ok(Obj::Real(r));
                }
                // Lenient: "--1", "1.2.3", "0.-5" and the like read as far as they go.
                let digits = s.trim_start_matches(['+', '-']);
                let mut dot = false;
                let end = digits.find(|c: char| !c.is_ascii_digit() && (c != '.' || std::mem::replace(&mut dot, true))).unwrap_or(digits.len());
                let r: f64 = digits[..end].parse().unwrap_or(0.0);
                Ok(Obj::Real(if s.starts_with('-') { -r } else { r }))
            }
            _ => {
                if self.keyword(b"true") {
                    Ok(Obj::Bool(true))
                } else if self.keyword(b"false") {
                    Ok(Obj::Bool(false))
                } else if self.keyword(b"null") {
                    Ok(Obj::Null)
                } else {
                    bail!("unexpected {:?} at {}", c as char, self.p)
                }
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from >= hay.len() {
        return None;
    }
    hay[from..].windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Streams

/// The most a stream unpacks to.
const LIMIT: usize = 256 << 20;

/// zlib (or raw DEFLATE) data.
fn inflate_zlib(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() >= 2 && data[0] & 0x0f == 8 && (u16::from(data[0]) << 8 | u16::from(data[1])) % 31 == 0 {
        crate::zipread::inflate(&data[2..], LIMIT)
    } else {
        crate::zipread::inflate(data, LIMIT)
    }
}

/// Bytes written as text, five characters for four of them.
fn from_ascii85(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 5 * 4);
    let mut group: Vec<u32> = Vec::with_capacity(5);
    let mut put = |group: &mut Vec<u32>| {
        let have = group.len();
        group.resize(5, 84);
        let v = group.drain(..).fold(0u32, |v, d| v.wrapping_mul(85).wrapping_add(d));
        out.extend_from_slice(&v.to_be_bytes()[..have - 1]);
    };
    for &c in data.strip_prefix(b"<~").unwrap_or(data) {
        match c {
            b'!'..=b'u' => {
                group.push(u32::from(c - b'!'));
                if group.len() == 5 {
                    put(&mut group);
                }
            }
            b'z' if group.is_empty() => put(&mut vec![0; 5]),
            b'~' => break,
            c if is_ws(c) => {}
            _ => bail!("bad ASCII85 data"),
        }
    }
    if group.len() > 1 {
        put(&mut group);
    }
    Ok(out)
}

/// Runs of equal bytes, and of different ones.
fn from_runs(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some((&n, rest)) = data.split_first().filter(|(n, _)| **n != 128) {
        if n < 128 {
            let (copied, more) = rest.split_at_checked(usize::from(n) + 1).ok_or_else(|| anyhow!("run-length data ends too early"))?;
            out.extend_from_slice(copied);
            data = more;
        } else {
            let (&byte, more) = rest.split_first().ok_or_else(|| anyhow!("run-length data ends too early"))?;
            out.extend(std::iter::repeat_n(byte, 257 - usize::from(n)));
            data = more;
        }
        if out.len() > LIMIT {
            bail!("the stream unpacks to too much");
        }
    }
    Ok(out)
}

/// LZW data, as older programs packed it. `early`: codes get longer one
/// code before they have to.
fn from_lzw(data: &[u8], early: bool) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    // Codes from 258 on: where in the output what they stand for is.
    let mut table: Vec<(usize, usize)> = Vec::new();
    let mut last: Option<(usize, usize)> = None;
    let (mut bits, mut have, mut wide) = (0u32, 0, 9);
    for &b in data {
        bits = bits << 8 | u32::from(b);
        have += 8;
        if have < wide {
            continue;
        }
        have -= wide;
        let code = (bits >> have & ((1 << wide) - 1)) as usize;
        match code {
            256 => {
                table.clear();
                (last, wide) = (None, 9);
                continue;
            }
            257 => break,
            _ => {}
        }
        let at = out.len();
        let next = last.map(|(from, n)| (from, n + 1));
        if code < 256 {
            out.push(code as u8);
        } else {
            // The one being made right now is what came last and its first byte.
            let (from, n) = table.get(code - 258).copied().or(next.filter(|_| code - 258 == table.len())).ok_or_else(|| anyhow!("bad LZW data"))?;
            for i in from..from + n {
                out.push(out[i]);
            }
        }
        if let Some(next) = next.filter(|_| table.len() < 4096 - 258) {
            table.push(next);
        }
        last = Some((at, out.len() - at));
        wide = match 258 + table.len() + usize::from(early) {
            ..512 => 9,
            512..1024 => 10,
            1024..2048 => 11,
            _ => 12,
        };
        if out.len() > LIMIT {
            bail!("the stream unpacks to too much");
        }
    }
    Ok(out)
}

/// The decoded data of a stream: packed, written as text, or neither.
fn decode(dict: &Dict, raw: &[u8]) -> Result<Vec<u8>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let filters: Vec<String> = match dict.get("Filter") {
        None => vec![],
        Some(Obj::Name(n)) => vec![n.clone()],
        Some(Obj::Array(a)) => a.iter().filter_map(|f| f.name().map(String::from)).collect(),
        _ => bail!("bad filter"),
    };
    let parms: Vec<Option<&Dict>> = match dict.get("DecodeParms").or_else(|| dict.get("DP")) {
        Some(Obj::Dict(d)) => vec![Some(d)],
        Some(Obj::Array(a)) => a.iter().map(|p| p.dict()).collect(),
        Some(Obj::Ref(..)) => bail!("the stream says elsewhere how it is packed"),
        _ => vec![],
    };
    let mut data = raw.to_vec();
    for (i, f) in filters.iter().enumerate() {
        let p = parms.get(i).copied().flatten();
        data = match f.as_str() {
            "FlateDecode" | "Fl" => inflate_zlib(&data)?,
            "LZWDecode" | "LZW" => from_lzw(&data, p.and_then(|p| p.get("EarlyChange")?.num()) != Some(0.0))?,
            "ASCII85Decode" | "A85" => from_ascii85(&data)?,
            "ASCIIHexDecode" | "AHx" => {
                data.insert(0, b'<');
                data.push(b'>');
                match Lex::new(&data, 0).obj(0)? {
                    Obj::Str(s) => s,
                    _ => bail!("bad hex data"),
                }
            }
            "RunLengthDecode" | "RL" => from_runs(&data)?,
            other => bail!("unsupported filter {other}"),
        };
        if let Some(p) = p {
            data = unpredict(p, data)?;
        }
    }
    Ok(data)
}

fn unpredict(p: &Dict, data: Vec<u8>) -> Result<Vec<u8>> {
    let pred = p.get("Predictor").and_then(Obj::num).unwrap_or(1.0) as i64;
    if pred < 10 {
        if pred > 1 {
            bail!("unsupported predictor");
        }
        return Ok(data);
    }
    let colors = p.get("Colors").and_then(Obj::num).unwrap_or(1.0).max(1.0) as usize;
    let bpc = p.get("BitsPerComponent").and_then(Obj::num).unwrap_or(8.0).max(1.0) as usize;
    let cols = p.get("Columns").and_then(Obj::num).unwrap_or(1.0).max(1.0) as usize;
    let bpp = (colors * bpc).div_ceil(8).max(1);
    // The file names these numbers: a row longer than the data is no row,
    // and room for it must not be set aside (it could be all memory).
    let row = colors.checked_mul(bpc).and_then(|n| n.checked_mul(cols)).map(|n| n.div_ceil(8)).filter(|n| *n <= data.len()).ok_or_else(|| anyhow!("predictor row too long"))?;
    let mut out = Vec::with_capacity(data.len());
    let mut prev = vec![0u8; row];
    for chunk in data.chunks(row + 1) {
        if chunk.len() < 2 {
            break;
        }
        let kind = chunk[0];
        let mut cur = chunk[1..].to_vec();
        cur.resize(row, 0);
        for i in 0..row {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let add = match kind {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                4 => {
                    let pa = (b as i16 - c as i16).abs();
                    let pb = (a as i16 - c as i16).abs();
                    let pc = (a as i16 + b as i16 - 2 * c as i16).abs();
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => bail!("bad PNG predictor"),
            };
            cur[i] = cur[i].wrapping_add(add);
        }
        out.extend_from_slice(&cur);
        prev = cur;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// The file

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loc {
    At(usize, u16),
    InStream(u32, u32),
    Free,
}

/// A decoded object stream and where its objects start in it.
type ObjStream = (Vec<u8>, Vec<(u32, usize)>);

pub(crate) struct Pdf<'a> {
    data: &'a [u8],
    xref: HashMap<u32, Loc>,
    trailer: Dict,
    /// Where the newest cross-reference section starts.
    startxref: usize,
    /// The newest section is a cross-reference stream.
    xref_stream: bool,
    /// The cross-reference data was broken; objects were found by scanning.
    rebuilt: bool,
    cache: RefCell<HashMap<u32, Obj>>,
    streams: RefCell<HashMap<u32, ObjStream>>,
}

impl<'a> Pdf<'a> {
    pub(crate) fn load(data: &'a [u8]) -> Result<Pdf<'a>> {
        if find(&data[..data.len().min(1024)], b"%PDF-", 0).is_none() {
            bail!("not a PDF file");
        }
        let mut pdf = Pdf { data, xref: HashMap::new(), trailer: Dict::default(), startxref: 0, xref_stream: false, rebuilt: false, cache: RefCell::default(), streams: RefCell::default() };
        let tail = data.len().saturating_sub(2048);
        let chain = rfind(&data[tail..], b"startxref")
            .and_then(|p| Lex::new(data, tail + p + 9).uint())
            .ok_or_else(|| anyhow!("no startxref"))
            .and_then(|off| pdf.read_chain(off as usize));
        if chain.is_err() || !pdf.root_ok() {
            pdf.rebuild()?;
        }
        // Writing sets aside room per object number, and the file names
        // its numbers itself: one object called four thousand million
        // would take all the server's memory.
        if pdf.xref.keys().any(|n| *n > MAX_OBJECT) {
            bail!("the file numbers its objects too high to be edited here");
        }
        if pdf.trailer.get("Encrypt").is_some() {
            bail!("the file is encrypted");
        }
        Ok(pdf)
    }

    fn root_ok(&self) -> bool {
        let root = self.resolve(self.trailer.get("Root").unwrap_or(&Obj::Null));
        root.dict().is_some_and(|d| self.resolve(d.get("Pages").unwrap_or(&Obj::Null)).dict().is_some())
    }

    fn read_chain(&mut self, first: usize) -> Result<()> {
        let mut off = first;
        let mut seen = HashSet::new();
        let mut newest = true;
        while seen.insert(off) {
            let mut lx = Lex::new(self.data, off);
            lx.skip_ws();
            let trailer = if lx.keyword(b"xref") {
                let t = self.read_table(&mut lx)?;
                if let Some(x) = t.get("XRefStm").and_then(Obj::num) {
                    let _ = self.read_xref_stream(x as usize);
                }
                if newest {
                    self.xref_stream = false;
                }
                t
            } else {
                let t = self.read_xref_stream(off)?;
                if newest {
                    self.xref_stream = true;
                }
                t
            };
            if newest {
                self.startxref = first;
                self.trailer = trailer.clone();
                for k in ["Prev", "XRefStm", "Type", "W", "Index", "Length", "Filter", "DecodeParms"] {
                    self.trailer.remove(k);
                }
                newest = false;
            }
            match trailer.get("Prev").and_then(Obj::num) {
                Some(p) => off = p as usize,
                None => break,
            }
        }
        if self.trailer.get("Root").is_none() {
            bail!("no document catalog");
        }
        Ok(())
    }

    fn read_table(&mut self, lx: &mut Lex) -> Result<Dict> {
        loop {
            lx.skip_ws();
            if lx.keyword(b"trailer") {
                return match lx.obj(0)? {
                    Obj::Dict(d) => Ok(d),
                    _ => bail!("bad trailer"),
                };
            }
            let start = lx.uint().ok_or_else(|| anyhow!("bad xref table"))? as u32;
            let count = lx.uint().ok_or_else(|| anyhow!("bad xref table"))? as u32;
            for i in 0..count {
                let off = lx.uint().ok_or_else(|| anyhow!("bad xref entry"))?;
                let generation = lx.uint().ok_or_else(|| anyhow!("bad xref entry"))?;
                lx.skip_ws();
                let kind = lx.word();
                let loc = if kind == b"n" && off > 0 { Loc::At(off as usize, generation as u16) } else { Loc::Free };
                self.xref.entry(start + i).or_insert(loc);
            }
        }
    }

    fn read_xref_stream(&mut self, off: usize) -> Result<Dict> {
        let (_, _, obj) = self.parse_at(off)?;
        let Obj::Stream(d, raw) = obj else { bail!("no cross-reference stream") };
        if d.get("Type").and_then(Obj::name) != Some("XRef") {
            bail!("no cross-reference stream");
        }
        let data = decode(&d, &raw)?;
        let w: Vec<usize> = d.get("W").and_then(Obj::array).ok_or_else(|| anyhow!("no W"))?.iter().map(|x| x.num().unwrap_or(0.0).max(0.0) as usize).collect();
        if w.len() < 3 || w.iter().any(|x| *x > 8) {
            bail!("bad W");
        }
        let size = d.get("Size").and_then(Obj::num).unwrap_or(0.0) as u32;
        let index: Vec<u32> = match d.get("Index").and_then(Obj::array) {
            Some(a) => a.iter().map(|x| x.num().unwrap_or(0.0) as u32).collect(),
            None => vec![0, size],
        };
        let width: usize = w.iter().sum();
        if width == 0 {
            bail!("bad W");
        }
        let field = |row: &[u8], from: usize, n: usize| row[from..from + n].iter().fold(0u64, |a, b| a << 8 | *b as u64);
        let mut rows = data.chunks_exact(width);
        for pair in index.chunks(2) {
            let [start, count] = pair else { break };
            for i in 0..*count {
                let Some(row) = rows.next() else { break };
                let kind = if w[0] == 0 { 1 } else { field(row, 0, w[0]) };
                let a = field(row, w[0], w[1]);
                let b = field(row, w[0] + w[1], w[2]);
                let loc = match kind {
                    0 => Loc::Free,
                    1 => Loc::At(a as usize, b as u16),
                    2 => Loc::InStream(a as u32, b as u32),
                    _ => continue,
                };
                self.xref.entry(start + i).or_insert(loc);
            }
        }
        Ok(d)
    }

    /// Find the objects by scanning the file (for broken cross-references).
    fn rebuild(&mut self) -> Result<()> {
        self.rebuilt = true;
        self.xref.clear();
        self.cache.borrow_mut().clear();
        let d = self.data;
        let mut trailer = Dict::default();
        let mut i = 0;
        while let Some(p) = find(d, b"obj", i) {
            i = p + 3;
            if d.get(p + 3).is_some_and(|c| is_regular(*c)) {
                continue;
            }
            // Back over "num gen ".
            let mut s = p;
            let mut nums = 0;
            while nums < 2 {
                while s > 0 && is_ws(d[s - 1]) {
                    s -= 1;
                }
                let e = s;
                while s > 0 && d[s - 1].is_ascii_digit() {
                    s -= 1;
                }
                if s == e {
                    break;
                }
                nums += 1;
            }
            if nums < 2 || (s > 0 && is_regular(d[s - 1])) {
                continue;
            }
            let mut lx = Lex::new(d, s);
            let (Some(n), Some(g)) = (lx.uint(), lx.uint()) else { continue };
            self.xref.insert(n as u32, Loc::At(s, g as u16));
        }
        let mut t = 0;
        while let Some(p) = find(d, b"trailer", t) {
            t = p + 7;
            if let Ok(Obj::Dict(td)) = Lex::new(d, p + 7).obj(0) {
                for (k, v) in td.0 {
                    trailer.set(&k, v);
                }
            }
        }
        let nums: Vec<u32> = self.xref.keys().copied().collect();
        for n in &nums {
            if let Obj::Stream(sd, _) = self.get(*n) {
                match sd.get("Type").and_then(Obj::name) {
                    Some("XRef") => {
                        for k in ["Root", "Info", "ID"] {
                            if let Some(v) = sd.get(k).filter(|_| trailer.get(k).is_none()) {
                                trailer.set(k, v.clone());
                            }
                        }
                    }
                    Some("ObjStm") => {
                        if let Ok(list) = self.stream_index(*n) {
                            for (i, (num, _)) in list.iter().enumerate() {
                                self.xref.entry(*num).or_insert(Loc::InStream(*n, i as u32));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.cache.borrow_mut().clear();
        if !self.root_ok() {
            let catalog = nums.iter().find(|n| self.get(**n).dict().is_some_and(|d| d.get("Type").and_then(Obj::name) == Some("Catalog")));
            match catalog {
                Some(n) => trailer.set("Root", Obj::Ref(*n, 0)),
                None => bail!("the file is damaged (no document catalog)"),
            }
        }
        for k in ["Prev", "XRefStm", "Size"] {
            trailer.remove(k);
        }
        self.trailer = trailer;
        if !self.root_ok() {
            bail!("the file is damaged (no pages)");
        }
        Ok(())
    }

    /// "num gen obj ..." at an offset.
    fn parse_at(&self, off: usize) -> Result<(u32, u16, Obj)> {
        let mut lx = Lex::new(self.data, off);
        let n = lx.uint().ok_or_else(|| anyhow!("no object at {off}"))?;
        let g = lx.uint().ok_or_else(|| anyhow!("no object at {off}"))?;
        lx.skip_ws();
        if !lx.keyword(b"obj") {
            bail!("no object at {off}");
        }
        let o = lx.obj(0)?;
        lx.skip_ws();
        if let Obj::Dict(d) = &o
            && lx.keyword(b"stream")
        {
            if lx.peek() == Some(b'\r') {
                lx.p += 1;
            }
            if lx.peek() == Some(b'\n') {
                lx.p += 1;
            }
            let start = lx.p;
            let len = match d.get("Length") {
                Some(Obj::Int(l)) => Some(*l as usize),
                Some(Obj::Ref(r, _)) if *r != n as u32 => self.get(*r).num().map(|l| l as usize),
                _ => None,
            };
            let fits = len.filter(|l| {
                let mut e = Lex::new(self.data, start.saturating_add(*l));
                e.skip_ws();
                start.saturating_add(*l) <= self.data.len() && e.starts(b"endstream")
            });
            let end = match fits {
                Some(l) => start + l,
                None => {
                    let e = find(self.data, b"endstream", start).ok_or_else(|| anyhow!("unterminated stream"))?;
                    let mut e2 = e;
                    if e2 > start && self.data[e2 - 1] == b'\n' {
                        e2 -= 1;
                    }
                    if e2 > start && self.data[e2 - 1] == b'\r' {
                        e2 -= 1;
                    }
                    e2
                }
            };
            return Ok((n as u32, g as u16, Obj::Stream(d.clone(), self.data[start..end].to_vec())));
        }
        Ok((n as u32, g as u16, o))
    }

    fn stream_index(&self, num: u32) -> Result<Vec<(u32, usize)>> {
        if let Some((_, idx)) = self.streams.borrow().get(&num) {
            return Ok(idx.clone());
        }
        let Obj::Stream(d, raw) = self.get(num) else { bail!("object stream {num} missing") };
        let data = decode(&d, &raw)?;
        let n = d.get("N").and_then(Obj::num).unwrap_or(0.0) as usize;
        let first = d.get("First").and_then(Obj::num).unwrap_or(0.0) as usize;
        let mut lx = Lex::new(&data, 0);
        let mut idx = Vec::new();
        for _ in 0..n {
            let (Some(o), Some(at)) = (lx.uint(), lx.uint()) else { break };
            idx.push((o as u32, first.saturating_add(at as usize)));
        }
        self.streams.borrow_mut().insert(num, (data, idx.clone()));
        Ok(idx)
    }

    fn load_obj(&self, num: u32) -> Result<Obj> {
        match self.xref.get(&num) {
            Some(Loc::At(off, _)) => {
                let (n, _, o) = self.parse_at(*off)?;
                if n != num {
                    bail!("object {num} not where the file says");
                }
                Ok(o)
            }
            Some(Loc::InStream(s, i)) => {
                if *s == num {
                    bail!("object stream contains itself");
                }
                let idx = self.stream_index(*s)?;
                let (n, at) = *idx.get(*i as usize).ok_or_else(|| anyhow!("object {num} missing"))?;
                if n != num {
                    bail!("object {num} not where the file says");
                }
                let streams = self.streams.borrow();
                let (data, _) = streams.get(s).ok_or_else(|| anyhow!("object stream missing"))?;
                Lex::new(data, at).obj(0)
            }
            _ => Ok(Obj::Null),
        }
    }

    /// An object by number (`Null` when missing or unreadable).
    pub(crate) fn get(&self, num: u32) -> Obj {
        if let Some(o) = self.cache.borrow().get(&num) {
            return o.clone();
        }
        // Guard against an object needing itself (stream lengths).
        self.cache.borrow_mut().insert(num, Obj::Null);
        let o = self.load_obj(num).unwrap_or(Obj::Null);
        self.cache.borrow_mut().insert(num, o.clone());
        o
    }

    fn generation(&self, num: u32) -> u16 {
        match self.xref.get(&num) {
            Some(Loc::At(_, g)) => *g,
            _ => 0,
        }
    }

    pub(crate) fn resolve(&self, o: &Obj) -> Obj {
        match o {
            Obj::Ref(n, _) => self.get(*n),
            other => other.clone(),
        }
    }

    fn rdict(&self, o: Option<&Obj>) -> Dict {
        o.map(|o| self.resolve(o)).and_then(|o| o.dict().cloned()).unwrap_or_default()
    }

    fn rnum(&self, o: Option<&Obj>) -> Option<f64> {
        o.map(|o| self.resolve(o)).and_then(|o| o.num())
    }

    fn rect(&self, o: Option<&Obj>) -> Option<[f64; 4]> {
        let a = o.map(|o| self.resolve(o))?;
        let v: Vec<f64> = a.array()?.iter().map(|x| self.resolve(x).num().unwrap_or(0.0)).collect();
        if v.len() < 4 {
            return None;
        }
        Some([v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
    }

    /// The first object number that is free. The file's own word for it
    /// counts only close above the objects it has (see `MAX_OBJECT`).
    fn size(&self) -> u32 {
        let declared = self.trailer.get("Size").and_then(Obj::num).unwrap_or(0.0) as u32;
        let top = self.xref.keys().max().map_or(0, |m| m + 1);
        if declared > top && declared - top <= 4096 { declared } else { top }
    }
}

// ---------------------------------------------------------------------------
// Writing objects

fn fmt_num(x: f64) -> String {
    let s = format!("{:.4}", (x * 10000.0).round() / 10000.0);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() { "0".into() } else { s.to_string() }
}

/// Serialize an object; references for which `keep` says no become `null`.
fn write_obj(out: &mut Vec<u8>, o: &Obj, keep: &dyn Fn(u32) -> bool) {
    match o {
        Obj::Null => out.extend_from_slice(b"null"),
        Obj::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Obj::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Obj::Real(r) => out.extend_from_slice(fmt_num(*r).as_bytes()),
        Obj::Str(s) => write_str(out, s),
        Obj::Name(n) => write_name(out, n),
        Obj::Array(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                write_obj(out, x, keep);
            }
            out.push(b']');
        }
        Obj::Dict(d) => write_dict(out, d, keep),
        Obj::Ref(n, g) => {
            if keep(*n) {
                out.extend_from_slice(format!("{n} {g} R").as_bytes());
            } else {
                out.extend_from_slice(b"null");
            }
        }
        Obj::Stream(d, data) => {
            let mut d = d.clone();
            d.set("Length", Obj::Int(data.len() as i64));
            write_dict(out, &d, keep);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream");
        }
    }
}

fn write_dict(out: &mut Vec<u8>, d: &Dict, keep: &dyn Fn(u32) -> bool) {
    out.extend_from_slice(b"<<");
    for (k, v) in &d.0 {
        write_name(out, k);
        out.push(b' ');
        write_obj(out, v, keep);
    }
    out.extend_from_slice(b">>");
}

fn write_name(out: &mut Vec<u8>, n: &str) {
    out.push(b'/');
    for c in n.chars() {
        let b = c as u32;
        if b > 0xff {
            continue;
        }
        let b = b as u8;
        if (0x21..=0x7e).contains(&b) && !is_delim(b) && b != b'#' {
            out.push(b);
        } else {
            out.extend_from_slice(format!("#{b:02X}").as_bytes());
        }
    }
}

fn write_str(out: &mut Vec<u8>, s: &[u8]) {
    out.push(b'(');
    for &b in s {
        match b {
            b'(' | b')' | b'\\' => {
                out.push(b'\\');
                out.push(b);
            }
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            0x20..=0x7e => out.push(b),
            _ => out.extend_from_slice(format!("\\{b:03o}").as_bytes()),
        }
    }
    out.push(b')');
}

const ALL: &dyn Fn(u32) -> bool = &|_| true;

// ---------------------------------------------------------------------------
// Text

/// PDFDocEncoding characters 0x80–0xA0 (other bytes are Latin-1).
const PDFDOC_HIGH: [u16; 33] = [
    0x2022, 0x2020, 0x2021, 0x2026, 0x2014, 0x2013, 0x0192, 0x2044, 0x2039, 0x203A, 0x2212, 0x2030, 0x201E, 0x201C, 0x201D, 0x2018, 0x2019, 0x201A, 0x2122, 0xFB01, 0xFB02, 0x0141,
    0x0152, 0x0160, 0x0178, 0x017D, 0x0131, 0x0142, 0x0153, 0x0161, 0x017E, 0xFFFD, 0x20AC,
];

/// A text string (UTF-16 with byte order mark, UTF-8 with mark, or PDFDocEncoding).
fn text_of(s: &[u8]) -> String {
    if s.starts_with(&[0xfe, 0xff]) {
        let u: Vec<u16> = s[2..].as_chunks::<2>().0.iter().map(|p| u16::from_be_bytes([p[0], p[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if s.starts_with(&[0xff, 0xfe]) {
        let u: Vec<u16> = s[2..].as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if let Some(rest) = s.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    s.iter()
        .map(|&b| match b {
            0x80..=0xa0 => char::from_u32(PDFDOC_HIGH[(b - 0x80) as usize] as u32).unwrap_or('\u{fffd}'),
            _ => b as char,
        })
        .collect()
}

/// A text string to store: plain ASCII as is, anything else as UTF-16.
fn text_obj(s: &str) -> Obj {
    if s.chars().all(|c| c == '\n' || c == '\r' || c == '\t' || (' '..='~').contains(&c)) {
        return Obj::Str(s.as_bytes().to_vec());
    }
    let mut b = vec![0xfe, 0xff];
    for u in s.encode_utf16() {
        b.extend_from_slice(&u.to_be_bytes());
    }
    Obj::Str(b)
}

fn text_at(pdf: &Pdf, d: &Dict, k: &str) -> String {
    match d.get(k).map(|o| pdf.resolve(o)) {
        Some(Obj::Str(s)) => text_of(&s),
        Some(Obj::Name(n)) => n,
        _ => String::new(),
    }
}

/// Windows-1252 bytes 0x80–0x9F (0 = unused).
const WIN_HIGH: [u16; 32] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC,
    0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
];

/// Text in WinAnsiEncoding, for Helvetica; other characters become "?".
fn win_ansi(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| {
            let u = c as u32;
            if (0x20..0x7f).contains(&u) || (0xa0..=0xff).contains(&u) {
                u as u8
            } else {
                WIN_HIGH.iter().position(|w| *w as u32 == u && u != 0).map(|i| 0x80 + i as u8).unwrap_or(b'?')
            }
        })
        .collect()
}

/// Helvetica widths of ASCII 32–126 (thousandths of the font size).
const HELV: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
    722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
    556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

fn text_width(s: &str, size: f64) -> f64 {
    s.chars().map(|c| if (' '..='~').contains(&c) { HELV[c as usize - 32] as f64 } else { 556.0 }).sum::<f64>() * size / 1000.0
}

/// Lines of text fitting a width (breaking at spaces, or anywhere in long words).
fn wrap(text: &str, size: f64, width: f64) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let cand = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if text_width(&cand, size) <= width || line.is_empty() && text_width(word, size) <= width {
                line = cand;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            for c in word.chars() {
                if !line.is_empty() && text_width(&format!("{line}{c}"), size) > width {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(c);
            }
        }
        lines.push(line);
    }
    lines
}

fn pdf_string(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    write_str(&mut out, &win_ansi(s));
    out
}

// ---------------------------------------------------------------------------
// Colours

fn hex_color(c: &str) -> Option<[f64; 3]> {
    let h = c.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([((v >> 16) & 255) as f64 / 255.0, ((v >> 8) & 255) as f64 / 255.0, (v & 255) as f64 / 255.0])
}

fn color_hex(v: &[f64]) -> Option<String> {
    let rgb = match v.len() {
        1 => [v[0]; 3],
        3 => [v[0], v[1], v[2]],
        4 => [(1.0 - v[0]) * (1.0 - v[3]), (1.0 - v[1]) * (1.0 - v[3]), (1.0 - v[2]) * (1.0 - v[3])],
        _ => return None,
    };
    let b = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!("#{:02x}{:02x}{:02x}", b(rgb[0]), b(rgb[1]), b(rgb[2])))
}

/// Font size and colour in a default-appearance string ("/Helv 12 Tf 1 0 0 rg").
fn parse_da(da: &str) -> (f64, Option<String>) {
    let toks: Vec<&str> = da.split_whitespace().collect();
    let mut size = 0.0;
    let mut color = None;
    for (i, t) in toks.iter().enumerate() {
        let nums = |n: usize| -> Option<Vec<f64>> { (i >= n).then(|| toks[i - n..i].iter().map(|x| x.parse().ok()).collect::<Option<Vec<f64>>>()).flatten() };
        match *t {
            "Tf" => size = nums(1).map(|v| v[0]).unwrap_or(0.0),
            "g" => color = nums(1).and_then(|v| color_hex(&v)),
            "rg" => color = nums(3).and_then(|v| color_hex(&v)),
            "k" => color = nums(4).and_then(|v| color_hex(&v)),
            _ => {}
        }
    }
    (size, color)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

// ---------------------------------------------------------------------------
// The text form

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct FileLine {
    #[serde(default)]
    signed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PageLine {
    o: usize,
    #[serde(default)]
    r: i64,
    #[serde(default)]
    b: [f64; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Annot {
    #[serde(default)]
    id: String,
    p: usize,
    k: String,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    c: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    q: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    r: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ink: Vec<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    w: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fs: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    au: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    op: Option<f64>,
    /// Background of a text box (one covering page text it replaces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bg: Option<String>,
    /// Box of the page text this text box replaces in the page itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rp: Option<[f64; 4]>,
}

impl Annot {
    fn rounded(mut self) -> Annot {
        self.q = self.q.iter().map(|x| round2(*x)).collect();
        self.r = self.r.map(|r| r.map(round2));
        self.ink = self.ink.iter().map(|p| p.iter().map(|x| round2(*x)).collect()).collect();
        self.w = self.w.map(round2);
        self.fs = self.fs.map(round2);
        self.op = self.op.map(round2);
        self.rp = self.rp.map(|r| r.map(round2));
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Widget {
    p: usize,
    r: [f64; 4],
    #[serde(default, skip_serializing_if = "String::is_empty")]
    on: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Field {
    n: String,
    t: String,
    #[serde(default)]
    v: String,
    #[serde(default)]
    w: Vec<Widget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    o: Vec<[String; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ml: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ro: bool,
    #[serde(default)]
    fs: f64,
}

/// What the editor holds, parsed from the text form.
#[derive(Debug, Default)]
struct State {
    file: FileLine,
    pages: Vec<PageLine>,
    fields: Vec<Field>,
    annots: Vec<Annot>,
}

impl State {
    fn parse(text: &str) -> State {
        let mut s = State::default();
        for line in text.lines() {
            let Some((tag, rest)) = line.split_once(' ') else { continue };
            match tag {
                "F" => s.file = serde_json::from_str(rest).unwrap_or_default(),
                "P" => s.pages.extend(serde_json::from_str::<PageLine>(rest).ok()),
                "V" => s.fields.extend(serde_json::from_str::<Field>(rest).ok()),
                "A" => s.annots.extend(serde_json::from_str::<Annot>(rest).ok()),
                _ => {}
            }
        }
        s
    }

    fn text(&self) -> String {
        let mut out = format!("F {}\n", serde_json::to_string(&self.file).unwrap_or_default());
        for p in &self.pages {
            out.push_str(&format!("P {}\n", serde_json::to_string(p).unwrap_or_default()));
        }
        for f in &self.fields {
            out.push_str(&format!("V {}\n", serde_json::to_string(f).unwrap_or_default()));
        }
        for a in &self.annots {
            out.push_str(&format!("A {}\n", serde_json::to_string(a).unwrap_or_default()));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// The document's structure

struct Page {
    num: u32,
    dict: Dict,
    /// Inherited attributes, resolved.
    resources: Option<Obj>,
    media: [f64; 4],
    crop: [f64; 4],
    rotate: i64,
    /// The /Annots entries.
    annots: Vec<Obj>,
}

struct FieldNode {
    num: u32,
    field: Field,
    /// Widget annotation objects, with the same order as `field.w`.
    widgets: Vec<u32>,
}

struct Model {
    pages: Vec<Page>,
    pages_root: u32,
    fields: Vec<FieldNode>,
    /// Editable annotations: object number → annotation.
    annots: BTreeMap<u32, Annot>,
    signed: bool,
}

const MAX_PAGES: usize = 10_000;

/// The highest object number of a file that can be edited.
const MAX_OBJECT: u32 = 2_000_000;

fn kind_of(subtype: &str) -> Option<&'static str> {
    Some(match subtype {
        "Highlight" => "highlight",
        "Underline" => "underline",
        "StrikeOut" => "strike",
        "Ink" => "ink",
        "FreeText" => "text",
        "Text" => "note",
        "Redact" => "redact",
        _ => return None,
    })
}

fn subtype_of(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "highlight" => "Highlight",
        "underline" => "Underline",
        "strike" => "StrikeOut",
        "ink" => "Ink",
        "text" => "FreeText",
        "note" => "Text",
        "redact" => "Redact",
        _ => return None,
    })
}

impl Model {
    fn read(pdf: &Pdf) -> Result<Model> {
        let root = pdf.rdict(pdf.trailer.get("Root"));
        let Some(Obj::Ref(pages_root, _)) = root.get("Pages").cloned() else { bail!("the page tree is missing") };
        let mut pages = Vec::new();
        let mut seen = HashSet::new();
        walk_pages(pdf, pages_root, None, [0.0, 0.0, 612.0, 792.0], None, 0, &mut seen, &mut pages, 0)?;
        if pages.is_empty() {
            bail!("the file has no pages");
        }
        let mut page_of: HashMap<u32, usize> = HashMap::new();
        for (i, p) in pages.iter().enumerate() {
            page_of.insert(p.num, i);
        }
        let mut annot_page: HashMap<u32, usize> = HashMap::new();
        let mut annots = BTreeMap::new();
        for (i, p) in pages.iter().enumerate() {
            for a in &p.annots {
                let Obj::Ref(n, g) = a else { continue };
                annot_page.entry(*n).or_insert(i);
                let d = pdf.rdict(Some(a));
                let Some(kind) = d.get("Subtype").and_then(Obj::name).and_then(kind_of) else { continue };
                if let Some(an) = read_annot(pdf, &d, kind, i) {
                    annots.insert(*n, Annot { id: format!("r{n}"), reference: Some(format!("{n} {g}")), ..an }.rounded());
                }
            }
        }
        let form = pdf.rdict(root.get("AcroForm"));
        let default_da = text_at(pdf, &form, "DA");
        let mut fields = Vec::new();
        let mut signed = false;
        let mut names = HashSet::new();
        let mut seen = HashSet::new();
        for f in form.get("Fields").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(<[Obj]>::to_vec)).unwrap_or_default() {
            walk_field(pdf, &f, "", &Inherit { da: default_da.clone(), ..Default::default() }, &mut seen, &mut |num, field, widgets, kind| {
                if kind == "Sig" {
                    signed |= !field.v.is_empty();
                    return;
                }
                let mut field = field;
                let mut ws = Vec::new();
                let mut wnums = Vec::new();
                for (wn, wd) in widgets {
                    if wd.get("F").and_then(Obj::num).is_some_and(|f| (f as i64) & 2 != 0) {
                        continue;
                    }
                    let page = annot_page.get(&wn).copied().or_else(|| match wd.get("P") {
                        Some(Obj::Ref(p, _)) => page_of.get(p).copied(),
                        _ => None,
                    });
                    let (Some(page), Some(r)) = (page, pdf.rect(wd.get("Rect"))) else { continue };
                    let on = pdf.rdict(pdf.rdict(wd.get("AP")).get("N")).0.iter().map(|(k, _)| k.clone()).find(|k| k != "Off").unwrap_or_default();
                    ws.push(Widget { p: page, r: r.map(round2), on });
                    wnums.push(wn);
                }
                if ws.is_empty() || !names.insert(field.n.clone()) {
                    return;
                }
                field.w = ws;
                fields.push(FieldNode { num, field, widgets: wnums });
            });
        }
        signed |= root.get("Perms").is_some();
        Ok(Model { pages, pages_root, fields, annots, signed })
    }

    fn state(&self) -> State {
        let mut s = State { file: FileLine { signed: self.signed }, ..Default::default() };
        for (i, p) in self.pages.iter().enumerate() {
            s.pages.push(PageLine { o: i, r: p.rotate, b: p.crop.map(round2), s: None, i: None });
        }
        s.fields = self.fields.iter().map(|f| f.field.clone()).collect();
        s.annots = self.annots.values().cloned().collect();
        s
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_pages(pdf: &Pdf, num: u32, resources: Option<Obj>, media: [f64; 4], crop: Option<[f64; 4]>, rotate: i64, seen: &mut HashSet<u32>, out: &mut Vec<Page>, depth: usize) -> Result<()> {
    if depth > 64 || !seen.insert(num) || out.len() >= MAX_PAGES {
        return Ok(());
    }
    let node = pdf.get(num);
    let Some(d) = node.dict() else { return Ok(()) };
    let resources = d.get("Resources").cloned().or(resources);
    let media = pdf.rect(d.get("MediaBox")).unwrap_or(media);
    let crop = pdf.rect(d.get("CropBox")).or(crop);
    let rotate = pdf.rnum(d.get("Rotate")).map(|r| r as i64).unwrap_or(rotate);
    let kids = d.get("Kids").map(|k| pdf.resolve(k));
    let is_pages = d.get("Type").and_then(Obj::name) == Some("Pages") || (kids.is_some() && d.get("Type").and_then(Obj::name) != Some("Page"));
    if is_pages {
        for k in kids.as_ref().and_then(Obj::array).unwrap_or(&[]) {
            if let Obj::Ref(n, _) = k {
                walk_pages(pdf, *n, resources.clone(), media, crop, rotate, seen, out, depth + 1)?;
            }
        }
        return Ok(());
    }
    let c = crop.unwrap_or(media);
    let crop = [c[0].max(media[0]), c[1].max(media[1]), c[2].min(media[2]), c[3].min(media[3])];
    let crop = if crop[2] > crop[0] && crop[3] > crop[1] { crop } else { media };
    let annots = d.get("Annots").map(|a| pdf.resolve(a)).and_then(|a| a.array().map(<[Obj]>::to_vec)).unwrap_or_default();
    out.push(Page { num, dict: d.clone(), resources, media, crop, rotate: rotate.rem_euclid(360) / 90 * 90, annots });
    Ok(())
}

fn read_annot(pdf: &Pdf, d: &Dict, kind: &str, page: usize) -> Option<Annot> {
    let nums = |k: &str| -> Vec<f64> { d.get(k).map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.iter().filter_map(|x| pdf.resolve(x).num()).collect())).unwrap_or_default() };
    let rect = pdf.rect(d.get("Rect"))?;
    let da = text_at(pdf, d, "DA");
    let (fs, da_color) = parse_da(&da);
    let c = color_hex(&nums("C"));
    let w = pdf.rdict(d.get("BS")).get("W").and_then(|w| pdf.resolve(w).num()).or_else(|| nums("Border").get(2).copied());
    let mut a = Annot { id: String::new(), p: page, k: kind.to_string(), t: text_at(pdf, d, "Contents"), au: text_at(pdf, d, "T"), op: pdf.rnum(d.get("CA")).filter(|o| *o < 1.0), ..Default::default() };
    match kind {
        "highlight" | "underline" | "strike" | "redact" => {
            let q = nums("QuadPoints");
            a.q = if q.len() >= 8 { q[..q.len() / 8 * 8].to_vec() } else { vec![rect[0], rect[3], rect[2], rect[3], rect[0], rect[1], rect[2], rect[1]] };
            a.c = c;
        }
        "ink" => {
            let list = d.get("InkList").map(|o| pdf.resolve(o))?;
            a.ink = list.array()?.iter().map(|p| pdf.resolve(p).array().map(|v| v.iter().filter_map(|x| pdf.resolve(x).num()).collect()).unwrap_or_default()).filter(|p: &Vec<f64>| p.len() >= 2).collect();
            a.c = c;
            a.w = Some(w.unwrap_or(1.0));
        }
        "text" => {
            a.r = Some(rect);
            // With a text colour of its own, `C` is the box's background.
            if da_color.is_some() {
                a.bg = c;
                a.c = da_color;
            } else {
                a.c = c;
            }
            a.fs = Some(if fs > 0.0 { fs } else { 12.0 });
        }
        _ => {
            a.r = Some(rect);
            a.c = c;
        }
    }
    Some(a)
}

#[derive(Default, Clone)]
struct Inherit {
    ft: String,
    ff: i64,
    v: Option<Obj>,
    da: String,
    opt: Option<Obj>,
}

type FieldSink<'a> = dyn FnMut(u32, Field, Vec<(u32, Dict)>, &str) + 'a;

fn walk_field(pdf: &Pdf, node: &Obj, parent: &str, inh: &Inherit, seen: &mut HashSet<u32>, sink: &mut FieldSink) {
    let Obj::Ref(num, _) = node else { return };
    if !seen.insert(*num) || seen.len() > 20_000 {
        return;
    }
    let d = pdf.rdict(Some(node));
    let part = text_at(pdf, &d, "T");
    let name = match (parent.is_empty(), part.is_empty()) {
        (true, _) => part.clone(),
        (false, true) => parent.to_string(),
        (false, false) => format!("{parent}.{part}"),
    };
    let mut inh = inh.clone();
    if let Some(ft) = d.get("FT").and_then(Obj::name) {
        inh.ft = ft.to_string();
    }
    if let Some(ff) = pdf.rnum(d.get("Ff")) {
        inh.ff = ff as i64;
    }
    if let Some(v) = d.get("V") {
        inh.v = Some(pdf.resolve(v));
    }
    if d.get("DA").is_some() {
        inh.da = text_at(pdf, &d, "DA");
    }
    if let Some(o) = d.get("Opt") {
        inh.opt = Some(pdf.resolve(o));
    }
    let kids: Vec<Obj> = d.get("Kids").map(|k| pdf.resolve(k)).and_then(|k| k.array().map(<[Obj]>::to_vec)).unwrap_or_default();
    let named_kids: Vec<&Obj> = kids.iter().filter(|k| pdf.rdict(Some(k)).get("T").is_some()).collect();
    if !named_kids.is_empty() {
        for k in named_kids {
            walk_field(pdf, k, &name, &inh, seen, sink);
        }
        return;
    }
    if name.is_empty() {
        return;
    }
    let widgets: Vec<(u32, Dict)> = if kids.is_empty() {
        vec![(*num, d.clone())]
    } else {
        kids.iter().filter_map(|k| if let Obj::Ref(n, _) = k { Some((*n, pdf.rdict(Some(k)))) } else { None }).collect()
    };
    let (fs, _) = parse_da(&inh.da);
    let ro = inh.ff & 1 != 0;
    let value = |v: &Option<Obj>| match v {
        Some(Obj::Str(s)) => text_of(s),
        Some(Obj::Name(n)) => n.clone(),
        Some(Obj::Array(a)) => a.first().map(|x| match pdf.resolve(x) {
            Obj::Str(s) => text_of(&s),
            _ => String::new(),
        }).unwrap_or_default(),
        _ => String::new(),
    };
    let (t, v, o) = match inh.ft.as_str() {
        "Tx" => ("tx", value(&inh.v), vec![]),
        "Btn" if inh.ff & 65536 != 0 => return,
        "Btn" => {
            let mut v = value(&inh.v);
            if v.is_empty() {
                // Checkboxes without a value: the widget's state tells.
                v = widgets.iter().filter_map(|(_, w)| w.get("AS").and_then(Obj::name).map(String::from)).find(|s| s != "Off").unwrap_or_else(|| "Off".into());
            }
            (if inh.ff & 32768 != 0 || widgets.len() > 1 { "rb" } else { "cb" }, v, vec![])
        }
        "Ch" if inh.ff & 131072 != 0 => {
            let opts: Vec<[String; 2]> = inh
                .opt
                .as_ref()
                .and_then(Obj::array)
                .unwrap_or(&[])
                .iter()
                .filter_map(|o| match pdf.resolve(o) {
                    Obj::Str(s) => Some([text_of(&s), text_of(&s)]),
                    Obj::Array(p) if p.len() >= 2 => match (pdf.resolve(&p[0]), pdf.resolve(&p[1])) {
                        (Obj::Str(a), Obj::Str(b)) => Some([text_of(&a), text_of(&b)]),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            ("ch", value(&inh.v), opts)
        }
        "Sig" => {
            sink(*num, Field { n: name, t: "sig".into(), v: if inh.v.is_some() { "1".into() } else { String::new() }, w: vec![], o: vec![], ml: false, ro: true, fs: 0.0 }, vec![], "Sig");
            return;
        }
        _ => return,
    };
    let field = Field { n: name, t: t.into(), v, w: vec![], o, ml: t == "tx" && inh.ff & 4096 != 0, ro, fs: round2(fs) };
    sink(*num, field, widgets, &inh.ft);
}

/// The text form of a PDF file (see the module comment).
pub fn read_pdf(data: &[u8]) -> Result<String> {
    let pdf = Pdf::load(data)?;
    Ok(Model::read(&pdf)?.state().text())
}

// ---------------------------------------------------------------------------
// Writing

/// Objects to write: changed ones keep their number, new ones get fresh ones.
struct Changes {
    objects: BTreeMap<u32, (u16, Obj)>,
    next: u32,
    font: Option<Obj>,
}

impl Changes {
    fn new(pdf: &Pdf) -> Changes {
        Changes { objects: BTreeMap::new(), next: pdf.size().max(1), font: None }
    }
    /// Changes an object the file has, or one made here. The number may come
    /// from the file: one it has no object for stays without.
    fn set(&mut self, pdf: &Pdf, num: u32, o: Obj) {
        if pdf.xref.contains_key(&num) || self.objects.contains_key(&num) {
            self.objects.insert(num, (pdf.generation(num), o));
        }
    }
    fn add(&mut self, o: Obj) -> Obj {
        let n = self.next;
        self.next += 1;
        self.objects.insert(n, (0, o));
        Obj::Ref(n, 0)
    }
    /// Helvetica, for the appearances this writer makes.
    fn helvetica(&mut self) -> Obj {
        if let Some(f) = &self.font {
            return f.clone();
        }
        let d = Dict::default()
            .with("Type", Obj::name_of("Font"))
            .with("Subtype", Obj::name_of("Type1"))
            .with("BaseFont", Obj::name_of("Helvetica"))
            .with("Encoding", Obj::name_of("WinAnsiEncoding"));
        let r = self.add(Obj::Dict(d));
        self.font = Some(r.clone());
        r
    }
    fn current(&self, pdf: &Pdf, num: u32) -> Obj {
        self.objects.get(&num).map(|(_, o)| o.clone()).unwrap_or_else(|| pdf.get(num))
    }
}

fn form_xobject(bbox: [f64; 4], resources: Dict, content: Vec<u8>) -> Obj {
    let d = Dict::default()
        .with("Type", Obj::name_of("XObject"))
        .with("Subtype", Obj::name_of("Form"))
        .with("BBox", Obj::reals(&bbox))
        .with("Resources", Obj::Dict(resources));
    Obj::Stream(d, content)
}

fn n(x: f64) -> String {
    fmt_num(x)
}

fn rgb(c: &Option<String>, default: [f64; 3]) -> [f64; 3] {
    c.as_deref().and_then(hex_color).unwrap_or(default)
}

fn bbox_of(points: impl Iterator<Item = (f64, f64)>, pad: f64) -> Option<[f64; 4]> {
    let mut b: Option<[f64; 4]> = None;
    for (x, y) in points {
        b = Some(match b {
            None => [x, y, x, y],
            Some(r) => [r[0].min(x), r[1].min(y), r[2].max(x), r[3].max(y)],
        });
    }
    b.map(|r| [r[0] - pad, r[1] - pad, r[2] + pad, r[3] + pad])
}

/// Quads as (upper left, upper right, lower left, lower right) corners.
fn quads(q: &[f64]) -> Vec<[(f64, f64); 4]> {
    q.as_chunks::<8>().0.iter().map(|c| [(c[0], c[1]), (c[2], c[3]), (c[4], c[5]), (c[6], c[7])]).collect()
}

/// The annotation's box and its appearance stream.
fn appearance(a: &Annot, ch: &mut Changes) -> Option<([f64; 4], Obj)> {
    let mut s = String::new();
    let mut gs = Dict::default();
    match a.k.as_str() {
        "highlight" | "underline" | "strike" => {
            let qs = quads(&a.q);
            let rect = bbox_of(a.q.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])), 1.0)?;
            let [r, g, b] = rgb(&a.c, if a.k == "highlight" { [1.0, 0.92, 0.23] } else { [0.85, 0.1, 0.1] });
            if a.k == "highlight" {
                gs.set("GS0", Obj::Dict(Dict::default().with("BM", Obj::name_of("Multiply")).with("ca", real(a.op.unwrap_or(1.0)))));
                s.push_str(&format!("/GS0 gs {} {} {} rg\n", n(r), n(g), n(b)));
                for [ul, ur, ll, lr] in &qs {
                    s.push_str(&format!("{} {} m {} {} l {} {} l {} {} l h f\n", n(ul.0), n(ul.1), n(ur.0), n(ur.1), n(lr.0), n(lr.1), n(ll.0), n(ll.1)));
                }
            } else {
                s.push_str(&format!("{} {} {} RG\n", n(r), n(g), n(b)));
                for [ul, ur, ll, lr] in &qs {
                    let h = ((ul.0 - ll.0).powi(2) + (ul.1 - ll.1).powi(2)).sqrt();
                    let t = if a.k == "strike" { 0.5 } else { 0.08 };
                    let (x0, y0) = (ll.0 + (ul.0 - ll.0) * t, ll.1 + (ul.1 - ll.1) * t);
                    let (x1, y1) = (lr.0 + (ur.0 - lr.0) * t, lr.1 + (ur.1 - lr.1) * t);
                    s.push_str(&format!("{} w {} {} m {} {} l S\n", n((h * 0.07).max(0.5)), n(x0), n(y0), n(x1), n(y1)));
                }
            }
            Some((rect, form_xobject(rect, Dict::default().with("ExtGState", Obj::Dict(gs)), s.into_bytes())))
        }
        "redact" => {
            // Marked, not yet applied: a red frame around each area.
            let rect = bbox_of(a.q.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])), 1.0)?;
            s.push_str("0.85 0.1 0.1 RG 1 w\n");
            for [ul, ur, ll, lr] in &quads(&a.q) {
                s.push_str(&format!("{} {} m {} {} l {} {} l {} {} l h S\n", n(ul.0), n(ul.1), n(ur.0), n(ur.1), n(lr.0), n(lr.1), n(ll.0), n(ll.1)));
            }
            Some((rect, form_xobject(rect, Dict::default(), s.into_bytes())))
        }
        "ink" => {
            let w = a.w.unwrap_or(1.0).max(0.1);
            let rect = bbox_of(a.ink.iter().flat_map(|p| p.as_chunks::<2>().0.iter().map(|c| (c[0], c[1]))), w + 1.0)?;
            let [r, g, b] = rgb(&a.c, [0.0, 0.0, 0.0]);
            if let Some(op) = a.op {
                gs.set("GS0", Obj::Dict(Dict::default().with("CA", real(op))));
                s.push_str("/GS0 gs\n");
            }
            s.push_str(&format!("{} {} {} RG {} w 1 J 1 j\n", n(r), n(g), n(b), n(w)));
            for p in &a.ink {
                let pts: Vec<(f64, f64)> = p.as_chunks::<2>().0.iter().map(|c| (c[0], c[1])).collect();
                let Some(first) = pts.first() else { continue };
                s.push_str(&format!("{} {} m", n(first.0), n(first.1)));
                if pts.len() == 1 {
                    s.push_str(&format!(" {} {} l", n(first.0 + 0.01), n(first.1)));
                }
                for q in &pts[1..] {
                    s.push_str(&format!(" {} {} l", n(q.0), n(q.1)));
                }
                s.push_str(" S\n");
            }
            Some((rect, form_xobject(rect, Dict::default().with("ExtGState", Obj::Dict(gs)), s.into_bytes())))
        }
        "text" => {
            let rect = a.r?;
            let font = ch.helvetica();
            let mut body = Vec::new();
            if a.bg.is_some() {
                body.extend(background(a, rect));
            }
            body.extend(text_body(a, rect, "OHelv"));
            Some((rect, form_xobject(rect, Dict::default().with("Font", Obj::Dict(Dict::default().with("OHelv", font))), body)))
        }
        "note" => {
            let r0 = a.r?;
            let rect = [r0[0], r0[3] - 20.0, r0[0] + 20.0, r0[3]];
            let [r, g, b] = rgb(&a.c, [1.0, 0.85, 0.2]);
            let (x, y) = (rect[0], rect[1]);
            s.push_str(&format!("{} {} {} rg 0.3 0.3 0.3 RG 1 w {} {} 19 19 re B\n", n(r), n(g), n(b), n(x + 0.5), n(y + 0.5)));
            for i in 0..3 {
                let ly = y + 14.0 - i as f64 * 4.0;
                s.push_str(&format!("{} {} m {} {} l S\n", n(x + 4.0), n(ly), n(x + 16.0), n(ly)));
            }
            Some((rect, form_xobject(rect, Dict::default(), s.into_bytes())))
        }
        _ => None,
    }
}

/// A text box's background, filling its box.
fn background(a: &Annot, rect: [f64; 4]) -> Vec<u8> {
    let [br, bg, bb] = rgb(&a.bg, [1.0, 1.0, 1.0]);
    format!("q {} {} {} rg {} {} {} {} re f Q\n", n(br), n(bg), n(bb), n(rect[0]), n(rect[1]), n(rect[2] - rect[0]), n(rect[3] - rect[1])).into_bytes()
}

/// A text box's text, wrapped to its box, in Helvetica under `font`.
fn text_body(a: &Annot, rect: [f64; 4], font: &str) -> Vec<u8> {
    let fs = a.fs.unwrap_or(12.0).clamp(4.0, 144.0);
    let [r, g, b] = rgb(&a.c, [0.0, 0.0, 0.0]);
    let mut body = format!("q {} {} {} {} re W n BT /{font} {} Tf {} {} {} rg {} TL {} {} Td\n", n(rect[0]), n(rect[1]), n(rect[2] - rect[0]), n(rect[3] - rect[1]), n(fs), n(r), n(g), n(b), n(fs * 1.15), n(rect[0] + 2.0), n(rect[3] - 2.0 - fs * 0.9)).into_bytes();
    for (i, line) in wrap(&a.t, fs, rect[2] - rect[0] - 4.0).iter().enumerate() {
        if i > 0 {
            body.extend_from_slice(b"T*\n");
        }
        body.extend_from_slice(&pdf_string(line));
        body.extend_from_slice(b" Tj\n");
    }
    body.extend_from_slice(b"ET Q\n");
    body
}

/// Page text replaced in the page's content: the glyphs in each box's `rp`
/// taken out, the boxes' text drawn in. The page's new contents and
/// resources, or `None` where its content can't be read.
fn bake_text(pdf: &Pdf, page: &Page, boxes: &[&Annot], ch: &mut Changes) -> Option<(Obj, Dict)> {
    let mut res = pdf.rdict(page.resources.as_ref());
    let content = pagetext::page_content(&|o| pdf.resolve(o), &page.dict).ok()?;
    let areas: Vec<[f64; 4]> = boxes.iter().map(|a| a.rp.unwrap_or_default()).collect();
    let (stripped, hits) = pagetext::strip(pdf, &content, &res, &areas, pagetext::M::I, pagetext::Take::Line).ok()?;
    let mut out = b"q\n".to_vec();
    out.extend_from_slice(&stripped);
    out.extend_from_slice(b"\nQ\n");
    for (a, hit) in boxes.iter().zip(&hits) {
        let rect = a.r?;
        if !hit {
            out.extend(background(a, rect));
        }
        out.extend(text_body(a, rect, "OEdit"));
    }
    let font = ch.helvetica();
    let mut fonts = pdf.rdict(res.get("Font"));
    fonts.set("OEdit", font);
    res.set("Font", Obj::Dict(fonts));
    let stream = ch.add(Obj::Stream(Dict::default().with("Filter", Obj::name_of("FlateDecode")), pagetext::zlib(&out)));
    Some((stream, res))
}

fn pdf_date(t: i64) -> String {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    // Civil date from days since 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("D:{y:04}{m:02}{d:02}{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// The annotation object for `a` (on top of what the file had, `base`).
fn annot_dict(a: &Annot, base: Option<Dict>, page: Obj, ch: &mut Changes) -> Option<Dict> {
    let subtype = subtype_of(&a.k)?;
    let (rect, ap) = appearance(a, ch)?;
    let mut d = base.unwrap_or_else(|| Dict::default().with("Type", Obj::name_of("Annot")));
    for k in ["AP", "AS", "RC", "DS", "RD", "QuadPoints", "InkList", "IC", "CA"] {
        d.remove(k);
    }
    d.set("Subtype", Obj::name_of(subtype));
    d.set("Rect", Obj::reals(&rect));
    d.set("P", page);
    d.set("F", Obj::Int(4));
    d.set("M", Obj::Str(pdf_date(crate::store::now()).into_bytes()));
    if d.get("NM").is_none() && !a.id.is_empty() {
        d.set("NM", text_obj(&a.id));
    }
    if a.t.is_empty() {
        d.remove("Contents");
    } else {
        d.set("Contents", text_obj(&a.t));
    }
    if !a.au.is_empty() {
        d.set("T", text_obj(&a.au));
    }
    if let Some(op) = a.op.filter(|o| *o < 1.0) {
        d.set("CA", real(op));
    }
    match a.k.as_str() {
        "redact" => {
            d.set("QuadPoints", Obj::reals(&a.q));
            d.set("C", Obj::reals(&[0.85, 0.1, 0.1]));
            d.set("IC", Obj::reals(&[0.0, 0.0, 0.0]));
        }
        "highlight" | "underline" | "strike" => {
            d.set("QuadPoints", Obj::reals(&a.q));
            d.set("C", Obj::reals(&rgb(&a.c, if a.k == "highlight" { [1.0, 0.92, 0.23] } else { [0.85, 0.1, 0.1] })));
        }
        "ink" => {
            d.set("InkList", Obj::Array(a.ink.iter().map(|p| Obj::reals(p)).collect()));
            d.set("C", Obj::reals(&rgb(&a.c, [0.0, 0.0, 0.0])));
            d.set("BS", Obj::Dict(Dict::default().with("W", real(a.w.unwrap_or(1.0)))));
        }
        "text" => {
            let [r, g, b] = rgb(&a.c, [0.0, 0.0, 0.0]);
            d.set("DA", Obj::Str(format!("/Helv {} Tf {} {} {} rg", n(a.fs.unwrap_or(12.0)), n(r), n(g), n(b)).into_bytes()));
            d.set("BS", Obj::Dict(Dict::default().with("W", Obj::Int(0))));
            match &a.bg {
                Some(_) => d.set("C", Obj::reals(&rgb(&a.bg, [1.0, 1.0, 1.0]))),
                None => d.remove("C"),
            }
        }
        _ => {
            d.set("C", Obj::reals(&rgb(&a.c, [1.0, 0.85, 0.2])));
            d.set("Name", Obj::name_of("Comment"));
        }
    }
    let ap = ch.add(ap);
    d.set("AP", Obj::Dict(Dict::default().with("N", ap)));
    Some(d)
}

/// The appearance of a text or choice field's widget showing `text`.
fn field_appearance(f: &Field, w: &Widget, text: &str, ch: &mut Changes) -> Obj {
    let (wd, ht) = (w.r[2] - w.r[0], w.r[3] - w.r[1]);
    let fs = if f.fs > 0.0 { f.fs } else if f.ml { 10.0 } else { ((ht - 4.0) * 0.75).clamp(4.0, 12.0) };
    let font = ch.helvetica();
    let mut body = format!("/Tx BMC q 1 1 {} {} re W n BT /OHelv {} Tf 0 g {} TL\n", n(wd - 2.0), n(ht - 2.0), n(fs), n(fs * 1.15)).into_bytes();
    if f.ml {
        body.extend_from_slice(format!("2 {} Td\n", n(ht - 2.0 - fs)).as_bytes());
        for (i, line) in wrap(text, fs, wd - 4.0).iter().enumerate() {
            if i > 0 {
                body.extend_from_slice(b"T*\n");
            }
            body.extend_from_slice(&pdf_string(line));
            body.extend_from_slice(b" Tj\n");
        }
    } else {
        body.extend_from_slice(format!("2 {} Td\n", n((ht - fs * 0.78) / 2.0)).as_bytes());
        body.extend_from_slice(&pdf_string(&text.replace(['\n', '\r'], " ")));
        body.extend_from_slice(b" Tj\n");
    }
    body.extend_from_slice(b"ET Q EMC\n");
    ch.add(form_xobject([0.0, 0.0, wd, ht], Dict::default().with("Font", Obj::Dict(Dict::default().with("OHelv", font))), body))
}

fn parse_ref(s: &str) -> Option<u32> {
    s.split_whitespace().next()?.parse().ok()
}

/// What to change in the file for an edited state.
/// Copy a page of another file into this one with everything it uses: its
/// content, resources and annotations (not form fields, which belong to that
/// file's form, nor links to its other pages). `map` takes the other file's
/// object numbers to new ones here, so what several pages share is copied
/// once. Answers the new page's number and its annotations.
fn import_page(src: &Pdf, page: &Page, ch: &mut Changes, map: &mut HashMap<u32, u32>) -> (u32, Vec<Obj>) {
    let num = *map.entry(page.num).or_insert_with(|| {
        ch.next += 1;
        ch.next - 1
    });
    let mut d = page.dict.clone();
    if let Some(r) = &page.resources {
        d.set("Resources", r.clone());
    }
    if let Obj::Dict(own) = clean::alone(src, Obj::Dict(d.clone())) {
        d = own;
    }
    for k in ["Parent", "Annots", "B", "StructParents", "Thumb", "PieceInfo"] {
        d.remove(k);
    }
    d.set("MediaBox", Obj::reals(&page.media));
    if page.crop != page.media {
        d.set("CropBox", Obj::reals(&page.crop));
    }
    let annots: Vec<Obj> = page.annots.iter().filter(|a| src.rdict(Some(a)).get("Subtype").and_then(Obj::name) != Some("Widget")).cloned().collect();
    let mut queue: Vec<u32> = Vec::new();
    let skip = |n: u32| -> bool {
        n != page.num && matches!(src.get(n).dict().and_then(|d| d.get("Type")).and_then(Obj::name), Some("Page" | "Pages" | "Catalog"))
    };
    fn remap(o: &Obj, map: &mut HashMap<u32, u32>, ch: &mut Changes, queue: &mut Vec<u32>, skip: &dyn Fn(u32) -> bool) -> Obj {
        match o {
            Obj::Ref(n, _) => {
                if skip(*n) {
                    return Obj::Null;
                }
                let k = *map.entry(*n).or_insert_with(|| {
                    queue.push(*n);
                    ch.next += 1;
                    ch.next - 1
                });
                Obj::Ref(k, 0)
            }
            Obj::Array(a) => Obj::Array(a.iter().map(|x| remap(x, map, ch, queue, skip)).collect()),
            Obj::Dict(d) => Obj::Dict(Dict(d.0.iter().map(|(k, v)| (k.clone(), remap(v, map, ch, queue, skip))).collect())),
            Obj::Stream(d, data) => Obj::Stream(Dict(d.0.iter().map(|(k, v)| (k.clone(), remap(v, map, ch, queue, skip))).collect()), data.clone()),
            other => other.clone(),
        }
    }
    let page_obj = remap(&Obj::Dict(d), map, ch, &mut queue, &skip);
    let annots: Vec<Obj> = annots.iter().map(|a| remap(a, map, ch, &mut queue, &skip)).collect();
    ch.objects.insert(num, (0, page_obj));
    let mut copied = 0usize;
    while let Some(n) = queue.pop() {
        copied += 1;
        if copied > 200_000 {
            break;
        }
        let o = remap(&clean::alone(src, src.get(n)), map, ch, &mut queue, &skip);
        if let Some(k) = map.get(&n) {
            ch.objects.insert(*k, (0, o));
        }
    }
    (num, annots)
}

/// A PDF pages are put in from: its bytes and its objects already copied.
type Source = (Vec<u8>, HashMap<u32, u32>);

struct Plan {
    changes: Changes,
    /// Pages left out (for writing the file anew).
    dropped: HashSet<u32>,
}

fn plan(pdf: &Pdf, model: &Model, state: &State, view: bool, sources: Sources) -> Result<Plan> {
    let mut ch = Changes::new(pdf);
    let npages = model.pages.len();
    // Pages in their new order (each page once); pages put in from elsewhere
    // become objects of this file first.
    let mut order: Vec<(usize, i64)> = Vec::new();
    let mut used = HashSet::new();
    let mut added: HashMap<usize, (u32, Vec<Obj>)> = HashMap::new();
    if view {
        order = (0..npages).map(|i| (i, 0)).collect();
    } else {
        let mut loaded: HashMap<String, Option<Source>> = HashMap::new();
        for p in &state.pages {
            if !used.insert(p.o) {
                continue;
            }
            let rot = p.r.rem_euclid(360) / 90 * 90;
            match p.s.as_deref() {
                None if p.o < npages => order.push((p.o, rot)),
                None => {}
                Some("blank") => {
                    let b = if p.b[2] > p.b[0] && p.b[3] > p.b[1] { p.b } else { [0.0, 0.0, 595.28, 841.89] };
                    let contents = ch.add(Obj::Stream(Dict::default(), Vec::new()));
                    let d = Dict::default().with("Type", Obj::name_of("Page")).with("MediaBox", Obj::reals(&b)).with("Resources", Obj::Dict(Dict::default())).with("Contents", contents);
                    let Obj::Ref(num, _) = ch.add(Obj::Dict(d)) else { continue };
                    added.insert(p.o, (num, Vec::new()));
                    order.push((p.o, rot));
                }
                Some(name) => {
                    let entry = loaded.entry(name.to_string()).or_insert_with(|| sources(name).map(|d| (d, HashMap::new())));
                    let Some((data, map)) = entry else { continue };
                    let Ok(src) = Pdf::load(data) else { continue };
                    let Ok(sm) = Model::read(&src) else { continue };
                    let Some(page) = p.i.and_then(|i| sm.pages.get(i)) else { continue };
                    let (num, annots) = import_page(&src, page, &mut ch, map);
                    added.insert(p.o, (num, annots));
                    order.push((p.o, rot));
                }
            }
        }
        if order.is_empty() {
            bail!("a PDF needs at least one page");
        }
    }
    let kept: HashSet<usize> = order.iter().map(|(o, _)| *o).collect();
    let dropped: HashSet<u32> = (0..npages).filter(|i| !kept.contains(i)).map(|i| model.pages[i].num).collect();
    let reordered = order.iter().enumerate().any(|(i, (o, _))| i != *o) || order.len() != npages;
    // The page object a page of the text form is now.
    let page_num = |o: usize| -> Option<u32> { if o < npages { Some(model.pages[o].num) } else { added.get(&o).map(|(n, _)| *n) } };

    // Annotations: what stays, changes, goes and comes, by page.
    let mut new_annots: HashMap<usize, Vec<Obj>> = HashMap::new();
    let mut removed: HashSet<u32> = HashSet::new();
    let mut touched_pages: HashSet<usize> = HashSet::new();
    let mut baked: HashMap<usize, (Obj, Dict)> = HashMap::new();
    if view {
        removed.extend(model.annots.keys());
        for f in &model.fields {
            removed.extend(&f.widgets);
        }
        touched_pages.extend((0..npages).filter(|i| model.pages[*i].annots.iter().any(|a| matches!(a, Obj::Ref(n, _) if removed.contains(n)))));
    } else {
        let mut present: HashSet<u32> = HashSet::new();
        // New text boxes replacing page text, by page.
        let mut bake: BTreeMap<usize, Vec<&Annot>> = BTreeMap::new();
        for a in &state.annots {
            if a.k == "text" && a.rp.is_some() && a.r.is_some() && a.reference.is_none() && a.p < npages && kept.contains(&a.p) && !model.signed {
                bake.entry(a.p).or_default().push(a);
                continue;
            }
            let Some(pnum) = page_num(a.p).filter(|_| subtype_of(&a.k).is_some()) else { continue };
            let page_ref = Obj::Ref(pnum, if a.p < npages { pdf.generation(pnum) } else { 0 });
            let existing = a.reference.as_deref().and_then(parse_ref).filter(|n| model.annots.contains_key(n));
            match existing {
                Some(num) => {
                    present.insert(num);
                    let orig = &model.annots[&num];
                    let a = a.clone().rounded();
                    if *orig != a {
                        if orig.p != a.p {
                            // Moved to another page: written as a new one there.
                            removed.insert(num);
                            touched_pages.insert(orig.p);
                            let base = pdf.get(num).dict().cloned();
                            if let Some(d) = annot_dict(&a, base, page_ref, &mut ch) {
                                let r = ch.add(Obj::Dict(d));
                                new_annots.entry(a.p).or_default().push(r);
                                touched_pages.insert(a.p);
                            }
                        } else if let Some(d) = annot_dict(&a, pdf.get(num).dict().cloned(), page_ref, &mut ch) {
                            ch.set(pdf, num, Obj::Dict(d));
                        }
                    }
                }
                None => {
                    if let Some(d) = annot_dict(a, None, page_ref, &mut ch) {
                        let r = ch.add(Obj::Dict(d));
                        new_annots.entry(a.p).or_default().push(r);
                        touched_pages.insert(a.p);
                    }
                }
            }
        }
        for (p, boxes) in bake {
            match bake_text(pdf, &model.pages[p], &boxes, &mut ch) {
                Some(done) => {
                    baked.insert(p, done);
                }
                None => {
                    // Not readable: the text boxes cover the old text instead.
                    let page_ref = Obj::Ref(model.pages[p].num, pdf.generation(model.pages[p].num));
                    for a in boxes {
                        if let Some(d) = annot_dict(a, None, page_ref.clone(), &mut ch) {
                            let r = ch.add(Obj::Dict(d));
                            new_annots.entry(p).or_default().push(r);
                            touched_pages.insert(p);
                        }
                    }
                }
            }
        }
        for (num, a) in &model.annots {
            if !present.contains(num) {
                removed.insert(*num);
                touched_pages.insert(a.p);
            }
        }
        // Form fields.
        let current: HashMap<&str, &Field> = state.fields.iter().map(|f| (f.n.as_str(), f)).collect();
        for node in &model.fields {
            let f = &node.field;
            let Some(now) = current.get(f.n.as_str()) else { continue };
            if now.v == f.v || f.ro {
                continue;
            }
            let v = &now.v;
            let mut field = ch.current(pdf, node.num).dict().cloned().unwrap_or_default();
            match f.t.as_str() {
                "tx" | "ch" => {
                    field.set("V", text_obj(v));
                    let shown = f.o.iter().find(|o| &o[0] == v).map(|o| o[1].clone()).unwrap_or_else(|| v.clone());
                    for (wn, w) in node.widgets.iter().zip(&f.w) {
                        let ap = field_appearance(f, w, &shown, &mut ch);
                        let mut wd = if *wn == node.num { field.clone() } else { ch.current(pdf, *wn).dict().cloned().unwrap_or_default() };
                        wd.set("AP", Obj::Dict(Dict::default().with("N", ap)));
                        if *wn == node.num {
                            field = wd;
                        } else {
                            ch.set(pdf, *wn, Obj::Dict(wd));
                        }
                    }
                }
                _ => {
                    let on = if v.is_empty() { "Off" } else { v.as_str() };
                    field.set("V", Obj::name_of(on));
                    for (wn, w) in node.widgets.iter().zip(&f.w) {
                        let state = if w.on == on { on } else { "Off" };
                        if *wn == node.num {
                            field.set("AS", Obj::name_of(state));
                        } else {
                            let mut wd = ch.current(pdf, *wn).dict().cloned().unwrap_or_default();
                            wd.set("AS", Obj::name_of(state));
                            ch.set(pdf, *wn, Obj::Dict(wd));
                        }
                    }
                }
            }
            ch.set(pdf, node.num, Obj::Dict(field));
        }
    }

    // Pages.
    let root_ref = Obj::Ref(model.pages_root, pdf.generation(model.pages_root));
    let flat = model.pages.iter().all(|p| matches!(p.dict.get("Parent"), Some(Obj::Ref(n, _)) if *n == model.pages_root));
    // A flat page tree only needs its list of pages changed; deeper trees
    // become flat, each page taking along what it inherited.
    let restructure = (reordered && !flat) || (!added.is_empty() && !flat);
    for (o, rot) in &order {
        if let Some((num, annots)) = added.get(o) {
            // A page put in: in the flat tree, with its annotations and the new ones.
            let mut d = ch.current(pdf, *num).dict().cloned().unwrap_or_default();
            d.set("Parent", root_ref.clone());
            d.set("Rotate", Obj::Int(*rot));
            let mut list = annots.clone();
            list.extend(new_annots.remove(o).unwrap_or_default());
            if list.is_empty() {
                d.remove("Annots");
            } else {
                d.set("Annots", Obj::Array(list));
            }
            ch.objects.insert(*num, (0, Obj::Dict(d)));
            continue;
        }
        let page = &model.pages[*o];
        let rotate_changed = *rot != page.rotate;
        if !(restructure || rotate_changed || touched_pages.contains(o) || baked.contains_key(o)) {
            continue;
        }
        let mut d = match ch.current(pdf, page.num) {
            Obj::Dict(d) => d,
            _ => page.dict.clone(),
        };
        d.set("Rotate", Obj::Int(*rot));
        if restructure {
            d.set("Parent", root_ref.clone());
            if let Some(r) = &page.resources {
                d.set("Resources", r.clone());
            }
            d.set("MediaBox", Obj::reals(&page.media));
            if page.crop != page.media {
                d.set("CropBox", Obj::reals(&page.crop));
            }
        }
        if let Some((contents, res)) = baked.remove(o) {
            d.set("Contents", contents);
            d.set("Resources", Obj::Dict(res));
        }
        if touched_pages.contains(o) {
            let mut list: Vec<Obj> = page.annots.iter().filter(|a| !matches!(a, Obj::Ref(n, _) if removed.contains(n))).cloned().collect();
            list.extend(new_annots.remove(o).unwrap_or_default());
            if list.is_empty() {
                d.remove("Annots");
            } else {
                d.set("Annots", Obj::Array(list));
            }
        }
        if !matches!(pdf.get(page.num), Obj::Dict(ref od) if *od == d) {
            ch.set(pdf, page.num, Obj::Dict(d));
        }
    }
    if reordered {
        let mut root = pdf.get(model.pages_root).dict().cloned().unwrap_or_default();
        if restructure {
            root = Dict::default().with("Type", Obj::name_of("Pages"));
        }
        root.set("Kids", Obj::Array(order.iter().filter_map(|(o, _)| page_num(*o).map(|n| Obj::Ref(n, if *o < npages { pdf.generation(n) } else { 0 }))).collect()));
        root.set("Count", Obj::Int(order.len() as i64));
        ch.set(pdf, model.pages_root, Obj::Dict(root));
    }
    Ok(Plan { changes: ch, dropped })
}

/// Append the changes to the file as an incremental update.
fn incremental(pdf: &Pdf, ch: &Changes) -> Vec<u8> {
    let mut out = pdf.data.to_vec();
    if ch.objects.is_empty() {
        return out;
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    let mut offsets: BTreeMap<u32, (usize, u16)> = BTreeMap::new();
    for (num, (g, o)) in &ch.objects {
        offsets.insert(*num, (out.len(), *g));
        out.extend_from_slice(format!("{num} {g} obj\n").as_bytes());
        write_obj(&mut out, o, ALL);
        out.extend_from_slice(b"\nendobj\n");
    }
    let mut trailer = Dict::default();
    for k in ["Root", "Info", "ID"] {
        if let Some(v) = pdf.trailer.get(k) {
            trailer.set(k, v.clone());
        }
    }
    trailer.set("Prev", Obj::Int(pdf.startxref as i64));
    let start = out.len();
    if pdf.xref_stream {
        let me = ch.next.max(pdf.size());
        offsets.insert(me, (start, 0));
        let mut rows = Vec::new();
        let mut index = Vec::new();
        for (from, nums) in runs(&offsets) {
            index.push(Obj::Int(from as i64));
            index.push(Obj::Int(nums.len() as i64));
            for (off, g) in nums {
                rows.push(1u8);
                rows.extend_from_slice(&(off as u32).to_be_bytes());
                rows.extend_from_slice(&g.to_be_bytes());
            }
        }
        let mut d = trailer.with("Type", Obj::name_of("XRef")).with("Size", Obj::Int(me as i64 + 1));
        d.set("W", Obj::Array(vec![Obj::Int(1), Obj::Int(4), Obj::Int(2)]));
        d.set("Index", Obj::Array(index));
        out.extend_from_slice(format!("{me} 0 obj\n").as_bytes());
        write_obj(&mut out, &Obj::Stream(d, rows), ALL);
        out.extend_from_slice(b"\nendobj\n");
    } else {
        out.extend_from_slice(b"xref\n");
        for (from, nums) in runs(&offsets) {
            out.extend_from_slice(format!("{from} {}\n", nums.len()).as_bytes());
            for (off, g) in nums {
                out.extend_from_slice(format!("{off:010} {g:05} n\r\n").as_bytes());
            }
        }
        let t = trailer.with("Size", Obj::Int(ch.next.max(pdf.size()) as i64));
        out.extend_from_slice(b"trailer\n");
        write_obj(&mut out, &Obj::Dict(t), ALL);
        out.push(b'\n');
    }
    out.extend_from_slice(format!("startxref\n{start}\n%%EOF\n").as_bytes());
    out
}

/// Consecutive object numbers grouped, for cross-reference sections.
fn runs(offsets: &BTreeMap<u32, (usize, u16)>) -> Vec<(u32, Vec<(usize, u16)>)> {
    let mut out: Vec<(u32, Vec<(usize, u16)>)> = Vec::new();
    let mut last = None;
    for (num, v) in offsets {
        match (last, out.last_mut()) {
            (Some(l), Some(run)) if l + 1 == *num => run.1.push(*v),
            _ => out.push((*num, vec![*v])),
        }
        last = Some(*num);
    }
    out
}

/// Write the file anew with only what is still reachable.
fn rewrite(pdf: &Pdf, ch: &Changes, dropped: &HashSet<u32>) -> Vec<u8> {
    let keep = |n: u32| !dropped.contains(&n);
    let objects = clean::reachable(pdf, ch, dropped);
    let version = std::str::from_utf8(&pdf.data[..pdf.data.len().min(1024)])
        .ok()
        .and_then(|h| h.find("%PDF-").map(|i| h[i + 5..].chars().take(3).collect::<String>()))
        .filter(|v| v.len() == 3 && v.chars().nth(1) == Some('.'))
        .unwrap_or_else(|| "1.7".into());
    let mut out = format!("%PDF-{version}\n").into_bytes();
    out.extend_from_slice(&[b'%', 0xe2, 0xe3, 0xcf, 0xd3, b'\n']);
    let size = objects.last().map_or(1, |m| m + 1);
    let mut offsets = vec![None; size as usize];
    for num in &objects {
        offsets[*num as usize] = Some(out.len());
        let g = ch.objects.get(num).map(|(g, _)| *g).unwrap_or_else(|| pdf.generation(*num));
        out.extend_from_slice(format!("{num} {g} obj\n").as_bytes());
        write_obj(&mut out, &ch.current(pdf, *num), &keep);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    // For each number the next free one above it (0: none), found in one
    // pass from the top; looking it up per entry takes for ever in a file
    // with many gaps.
    let mut next_free = vec![0usize; size as usize];
    let mut above = 0usize;
    for i in (0..size as usize).rev() {
        next_free[i] = above;
        if offsets[i].is_none() && i > 0 {
            above = i;
        }
    }
    for (i, off) in offsets.iter().enumerate() {
        match off {
            Some(o) => {
                let g = ch.objects.get(&(i as u32)).map(|(g, _)| *g).unwrap_or_else(|| pdf.generation(i as u32));
                out.extend_from_slice(format!("{o:010} {g:05} n\r\n").as_bytes());
            }
            None => {
                let next = next_free[i];
                let g = if i == 0 { 65535 } else { 0 };
                out.extend_from_slice(format!("{next:010} {g:05} f\r\n").as_bytes());
            }
        }
    }
    let mut t = Dict::default().with("Size", Obj::Int(size as i64));
    for k in ["Root", "Info", "ID"] {
        if let Some(v) = pdf.trailer.get(k) {
            t.set(k, v.clone());
        }
    }
    out.extend_from_slice(b"trailer\n");
    write_obj(&mut out, &Obj::Dict(t), &keep);
    out.extend_from_slice(format!("\nstartxref\n{xref}\n%%EOF\n").as_bytes());
    out
}

fn refs_in(o: &Obj, out: &mut Vec<u32>) {
    match o {
        Obj::Ref(n, _) => out.push(*n),
        Obj::Array(a) => a.iter().for_each(|x| refs_in(x, out)),
        Obj::Dict(d) | Obj::Stream(d, _) => d.0.iter().for_each(|(_, v)| refs_in(v, out)),
        _ => {}
    }
}

/// PDF files added in the editor (pages to put in), by name.
pub type Sources<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

fn no_sources(_: &str) -> Option<Vec<u8>> {
    None
}

/// Write the edited state (text form) onto the original file.
pub fn write_onto(orig: &[u8], text: &str) -> Result<Vec<u8>> {
    write_with(orig, text, &no_sources)
}

/// Write the edited state onto the original file, with pages from the PDF
/// files `sources` gives by name.
pub fn write_with(orig: &[u8], text: &str, sources: Sources) -> Result<Vec<u8>> {
    let pdf = Pdf::load(orig).context("reading the PDF")?;
    let model = Model::read(&pdf)?;
    let state = State::parse(text);
    let mut p = plan(&pdf, &model, &state, false, sources)?;
    if !p.dropped.is_empty() {
        clean::detach(&pdf, &model, &mut p.changes, &mut p.dropped)?;
    }
    if p.dropped.is_empty() && !pdf.rebuilt {
        Ok(incremental(&pdf, &p.changes))
    } else {
        Ok(rewrite(&pdf, &p.changes, &p.dropped))
    }
}

/// The pages of a PDF file: visible box (PDF points) and rotation, for
/// putting them into another one.
pub fn page_boxes(data: &[u8]) -> Result<Vec<([f64; 4], i64)>> {
    let pdf = Pdf::load(data)?;
    let model = Model::read(&pdf)?;
    Ok(model.pages.iter().map(|p| (p.crop.map(round2), p.rotate)).collect())
}

/// The file as the editor shows it underneath its own drawing: without the
/// annotations and form fields the editor draws itself, and unrotated.
pub fn view_copy(orig: &[u8]) -> Result<Vec<u8>> {
    let pdf = Pdf::load(orig)?;
    let model = Model::read(&pdf)?;
    let ch = plan(&pdf, &model, &model.state(), true, &no_sources)?.changes;
    Ok(if pdf.rebuilt { rewrite(&pdf, &ch, &HashSet::new()) } else { incremental(&pdf, &ch) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMS: &[u8] = include_bytes!("testdata/forms.pdf");
    const FORMS_OBJSTM: &[u8] = include_bytes!("testdata/forms-objstm.pdf");

    fn state(data: &[u8]) -> State {
        State::parse(&read_pdf(data).unwrap())
    }

    #[test]
    fn pages_put_in_from_other_files_and_blank_ones() {
        for (orig, other) in [(FORMS, FORMS_OBJSTM), (FORMS_OBJSTM, FORMS)] {
            let mut st = state(orig);
            let n = st.pages.len();
            let other_pages = page_boxes(other).unwrap();
            assert!(other_pages.len() >= 2);
            // The other file's second page first, a blank page last; a note on the blank page.
            st.pages.insert(0, PageLine { o: 100_000, r: 0, b: other_pages[1].0, s: Some("other.pdf".into()), i: Some(1) });
            st.pages.push(PageLine { o: 100_001, r: 90, b: [0.0, 0.0, 300.0, 200.0], s: Some("blank".into()), i: None });
            st.annots.push(Annot { id: "n1".into(), p: 100_001, k: "note".into(), r: Some([10.0, 10.0, 30.0, 30.0]), t: "Neu".into(), ..Default::default() });
            let sources = |name: &str| (name == "other.pdf").then(|| other.to_vec());
            let out = write_with(orig, &st.text(), &sources).unwrap();
            let back = state(&out);
            assert_eq!(back.pages.len(), n + 2);
            assert_eq!(back.pages[n + 1].b, [0.0, 0.0, 300.0, 200.0]);
            assert_eq!(back.pages[n + 1].r, 90);
            assert!(back.annots.iter().any(|a| a.p == n + 1 && a.t == "Neu"));
            // The page came with its content, but without the other file's form.
            let pdf = Pdf::load(&out).unwrap();
            let model = Model::read(&pdf).unwrap();
            assert!(model.pages[0].dict.get("Contents").is_some());
            assert_eq!(model.fields.len(), Model::read(&Pdf::load(orig).unwrap()).unwrap().fields.len());
            // Only the other file's one page came along.
            let kids = pdf.rdict(Some(&Obj::Ref(model.pages_root, 0))).get("Kids").and_then(Obj::array).map(<[Obj]>::len);
            assert_eq!(kids, Some(n + 2));
            // Unknown files and pages are left out.
            let mut bad = state(orig);
            bad.pages.push(PageLine { o: 100_000, r: 0, b: [0.0; 4], s: Some("missing.pdf".into()), i: Some(0) });
            assert_eq!(state(&write_with(orig, &bad.text(), &sources).unwrap()).pages.len(), n);
        }
    }

    #[test]
    fn reads_pages_fields_and_annotations() {
        for data in [FORMS, FORMS_OBJSTM] {
            let s = state(data);
            assert_eq!(s.pages.len(), 3);
            assert_eq!(s.pages[0].b, [0.0, 0.0, 595.0, 842.0]);
            assert_eq!((s.pages[1].r, s.pages[2].r), (90, 0));
            assert_eq!(s.pages[2].b, [0.0, 0.0, 400.0, 300.0]);
            let f: HashMap<&str, &Field> = s.fields.iter().map(|f| (f.n.as_str(), f)).collect();
            assert_eq!((f["name"].t.as_str(), f["name"].v.as_str(), f["name"].fs), ("tx", "Anna", 12.0));
            assert_eq!((f["agree"].t.as_str(), f["agree"].v.as_str(), f["agree"].w[0].on.as_str()), ("cb", "Off", "Yes"));
            assert_eq!((f["size"].t.as_str(), f["size"].v.as_str(), f["size"].w.len()), ("rb", "M", 2));
            assert_eq!(f["color"].v, "Grün");
            assert_eq!(f["color"].o[2], ["bl".to_string(), "Blau".to_string()]);
            assert_eq!(s.annots.len(), 1);
            let a = &s.annots[0];
            assert_eq!((a.k.as_str(), a.p, a.t.as_str(), a.au.as_str(), a.c.as_deref()), ("highlight", 2, "old note", "Bob", Some("#ffff00")));
            assert!(a.reference.is_some());
        }
    }

    #[test]
    fn unchanged_state_leaves_the_file_alone() {
        for data in [FORMS, FORMS_OBJSTM] {
            assert_eq!(write_onto(data, &read_pdf(data).unwrap()).unwrap(), data);
        }
    }

    fn edited(data: &[u8]) -> State {
        let mut s = state(data);
        s.pages.swap(0, 1);
        s.pages[0].r = 180;
        for f in &mut s.fields {
            match f.n.as_str() {
                "name" => f.v = "Jörg Müller".into(),
                "agree" => f.v = "Yes".into(),
                "size" => f.v = "S".into(),
                "color" => f.v = "bl".into(),
                _ => {}
            }
        }
        s.annots[0].c = Some("#00ff00".into());
        s.annots.push(Annot { id: "n1".into(), p: 0, k: "text".into(), r: Some([72.0, 400.0, 300.0, 460.0]), t: "Ondura box text".into(), fs: Some(14.0), c: Some("#cc0000".into()), au: "Niklas".into(), bg: Some("#ffffff".into()), ..Default::default() });
        s.annots.push(Annot { id: "n2".into(), p: 0, k: "ink".into(), ink: vec![vec![100.0, 300.0, 150.0, 320.0, 200.0, 300.0]], w: Some(2.0), ..Default::default() });
        s.annots.push(Annot { id: "n3".into(), p: 0, k: "underline".into(), q: vec![72.0, 785.0, 280.0, 785.0, 72.0, 755.0, 280.0, 755.0], ..Default::default() });
        s.annots.push(Annot { id: "n4".into(), p: 1, k: "note".into(), r: Some([500.0, 780.0, 520.0, 800.0]), t: "Look here".into(), ..Default::default() });
        s
    }

    #[test]
    fn edits_are_appended_and_read_back() {
        for data in [FORMS, FORMS_OBJSTM] {
            let s = edited(data);
            let out = write_onto(data, &s.text()).unwrap();
            assert!(out.starts_with(data), "incremental update keeps the original bytes");
            let back = state(&out);
            assert_eq!(back.pages.iter().map(|p| (p.o, p.r)).collect::<Vec<_>>(), vec![(0, 180), (1, 0), (2, 0)]);
            // Page order in the file changed: page "1" of the file is now the turned one.
            let before = Pdf::load(data).unwrap();
            let before = Model::read(&before).unwrap();
            let pdf = Pdf::load(&out).unwrap();
            let m = Model::read(&pdf).unwrap();
            assert_eq!((m.pages[0].num, m.pages[1].num), (before.pages[1].num, before.pages[0].num));
            assert_eq!(m.pages[0].rotate, 180);
            let f: HashMap<&str, &Field> = back.fields.iter().map(|f| (f.n.as_str(), f)).collect();
            assert_eq!(f["name"].v, "Jörg Müller");
            assert_eq!(f["agree"].v, "Yes");
            assert_eq!(f["size"].v, "S");
            assert_eq!(f["color"].v, "bl");
            assert_eq!(back.annots.len(), 5);
            let kinds: Vec<(&str, usize)> = back.annots.iter().map(|a| (a.k.as_str(), a.p)).collect();
            assert!(kinds.contains(&("highlight", 2)) && kinds.contains(&("text", 1)) && kinds.contains(&("ink", 1)) && kinds.contains(&("note", 0)));
            let text = back.annots.iter().find(|a| a.k == "text").unwrap();
            assert_eq!((text.t.as_str(), text.au.as_str(), text.fs, text.c.as_deref(), text.bg.as_deref()), ("Ondura box text", "Niklas", Some(14.0), Some("#cc0000"), Some("#ffffff")));
            assert_eq!(back.annots.iter().find(|a| a.k == "highlight").unwrap().c.as_deref(), Some("#00ff00"));
            // Writing the read-back state onto the new file changes nothing.
            assert_eq!(write_onto(&out, &back.text()).unwrap(), out);
        }
    }

    #[test]
    fn removing_pages_writes_the_file_anew() {
        for data in [FORMS, FORMS_OBJSTM] {
            let mut s = state(data);
            s.pages.remove(1);
            s.annots.clear();
            let out = write_onto(data, &s.text()).unwrap();
            assert!(!out.starts_with(data));
            assert!(find(&out, b"Second page turned", 0).is_none() || data == FORMS_OBJSTM);
            let back = state(&out);
            assert_eq!(back.pages.len(), 2);
            assert!(back.annots.is_empty());
            assert_eq!(back.fields.len(), 4);
            assert!(write_onto(data, "F {}\n").is_err(), "a PDF keeps a page");
        }
    }

    #[test]
    fn view_copy_leaves_out_what_the_editor_draws() {
        let v = view_copy(FORMS).unwrap();
        let pdf = Pdf::load(&v).unwrap();
        let m = Model::read(&pdf).unwrap();
        assert!(m.annots.is_empty() && m.pages.iter().all(|p| p.annots.is_empty()));
        assert!(m.pages.iter().all(|p| p.rotate == 0));
        // The fields themselves are still there in the original.
        assert_eq!(state(FORMS).fields.len(), 4);
    }

    #[test]
    fn broken_cross_references_are_rebuilt() {
        let mut bad = FORMS.to_vec();
        let x = rfind(&bad, b"startxref").unwrap();
        bad.truncate(x);
        bad.extend_from_slice(b"startxref\n12\n%%EOF\n");
        let s = state(&bad);
        assert_eq!(s.pages.len(), 3);
        let out = write_onto(&bad, &edited(&bad).text()).unwrap();
        assert_eq!(state(&out).annots.len(), 5);
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        assert!(read_pdf(b"hello").is_err());
        let enc = String::from_utf8_lossy(FORMS).replace("/Root 1 0 R", "/Root 1 0 R /Encrypt 40 0 R");
        assert!(read_pdf(enc.as_bytes()).unwrap_err().to_string().contains("encrypted"));
    }

    #[test]
    fn values_and_text() {
        assert_eq!(text_of(&[0xfe, 0xff, 0, b'A', 0, 0xfc]), "Aü");
        assert_eq!(text_of(b"Gr\xfcn"), "Grün");
        assert_eq!(text_obj("abc"), Obj::Str(b"abc".to_vec()));
        assert_eq!(text_of(match &text_obj("€ und ü") { Obj::Str(s) => s, _ => unreachable!() }), "€ und ü");
        assert_eq!(win_ansi("€ü→"), vec![0x80, 0xfc, b'?']);
        assert_eq!(wrap("one two three", 10.0, 40.0), vec!["one two", "three"]);
        assert_eq!(pdf_date(0), "D:19700101000000Z");
        assert_eq!(pdf_date(1_764_442_800), "D:20251129190000Z");
        assert_eq!(parse_da("/Helv 9 Tf 1 0 0 rg"), (9.0, Some("#ff0000".into())));
        for (written, read) in [("+1", 1.0), ("-.5", -0.5), ("--7", -7.0), ("1.2.3", 1.2), ("0.-5", 0.0), ("4.5-6", 4.5), ("1.5e-05", 1.5e-5), ("-", 0.0), (".", 0.0), ("-inf", 0.0), ("9999999999999999999999", 1e22)] {
            assert_eq!(Lex::new(written.as_bytes(), 0).obj(0).unwrap().num(), Some(read), "{written}");
        }
        let mut out = Vec::new();
        write_obj(&mut out, &Lex::new(b"<</A#20b (x\\(y) /C [1 2.5 -3 0 0 R] /D <414243>>>", 0).obj(0).unwrap(), ALL);
        assert_eq!(String::from_utf8_lossy(&out), "<</A#20b (x\\(y)/C [1 2.5 -3 0 0 R]/D (ABC)>>");
    }

    #[test]
    fn older_ways_to_pack_streams() {
        let read = |filter: &str, data: &[u8]| {
            let Obj::Dict(d) = Lex::new(filter.as_bytes(), 0).obj(0).unwrap() else { unreachable!() };
            decode(&d, data)
        };
        assert_eq!(read("<< /Filter /ASCIIHexDecode >>", b"48 65 6C6c 6F>").unwrap(), b"Hello");
        assert_eq!(read("<< /Filter /ASCII85Decode >>", b"<~87cURD]i,\"Ebo80~>").unwrap(), b"Hello World!");
        assert_eq!(read("<< /Filter [/A85] >>", b"z!!\n~>").unwrap(), [0, 0, 0, 0, 0]);
        assert_eq!(read("<< /Filter /RunLengthDecode >>", &[2, b'a', b'b', b'c', 254, b'x', 128, 9]).unwrap(), b"abcxxx");
        assert!(read("<< /Filter /RunLengthDecode >>", &[5, b'a']).is_err());
        assert!(read("<< /Filter /JBIG2Decode >>", b"x").is_err());
        // The example of the PDF reference, and all lengths of codes both ways.
        assert_eq!(read("<< /Filter /LZWDecode >>", &[0x80, 0x0b, 0x60, 0x50, 0x22, 0x0c, 0x0c, 0x85, 0x01]).unwrap(), [45, 45, 45, 45, 45, 65, 45, 45, 45, 66]);
        let text: Vec<u8> = (0..60_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8 & 31).collect();
        for early in [0, 1] {
            let mut known: HashMap<Vec<u8>, usize> = HashMap::new();
            let (mut packed, mut bits, mut have, mut wide) = (Vec::new(), 0u64, 0, 9);
            let mut put = |code: usize, wide: u32| {
                bits = bits << wide | code as u64;
                have += wide;
                while have >= 8 {
                    have -= 8;
                    packed.push((bits >> have) as u8);
                }
            };
            put(256, wide);
            let mut word: Vec<u8> = Vec::new();
            let code = |known: &HashMap<Vec<u8>, usize>, w: &[u8]| known.get(w).copied().unwrap_or(w[0] as usize);
            for b in &text {
                word.push(*b);
                if word.len() == 1 || known.contains_key(&word) {
                    continue;
                }
                word.pop();
                put(code(&known, &word), wide);
                word.push(*b);
                known.insert(std::mem::replace(&mut word, vec![*b]), 258 + known.len());
                // A reader knows each word one code later than this writer.
                let next = 258 + known.len();
                wide = (next - 1 + early).ilog2() + 1;
                if next == 4094 {
                    put(256, wide.min(12));
                    known.clear();
                    wide = 9;
                }
            }
            put(code(&known, &word), wide);
            wide = (258 + known.len() + early).ilog2() + 1;
            put(257, wide.min(12));
            put(0, 8);
            assert_eq!(read(&format!("<< /Filter /LZWDecode /DecodeParms << /EarlyChange {early} >> >>"), &packed).unwrap(), text);
        }
    }

    /// The written files check out with qpdf, and poppler shows the edits.
    #[test]
    fn replaced_page_text_is_gone_from_the_page() {
        if std::process::Command::new("pdftotext").arg("-v").output().is_err() {
            return;
        }
        let mut s = state(FORMS);
        // "Ondura" in the first line of the first page becomes "Server".
        s.annots.push(Annot { id: "e1".into(), p: 0, k: "text".into(), r: Some([131.0, 753.0, 260.0, 779.0]), rp: Some([133.0, 755.0, 214.0, 777.0]), bg: Some("#ffffff".into()), fs: Some(18.0), t: "Server".into(), ..Default::default() });
        let out = write_onto(FORMS, &s.text()).unwrap();
        // No annotation for it: it is part of the page now.
        assert!(!read_pdf(&out).unwrap().contains("Server"));
        let dir = std::env::temp_dir().join(format!("ondura-pdftext-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.pdf");
        std::fs::write(&p, &out).unwrap();
        let txt = std::process::Command::new("pdftotext").args(["-f", "1", "-l", "1"]).arg(&p).arg("-").output().unwrap();
        let txt = String::from_utf8_lossy(&txt.stdout);
        assert!(txt.contains("Hello") && txt.contains("PDF") && !txt.contains("Ondura"), "{txt}");
        assert!(txt.contains("Server"), "{txt}");
        // A signed file keeps it as an annotation over the text.
        let model = Model::read(&Pdf::load(FORMS).unwrap()).unwrap();
        assert!(!model.signed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn written_files_pass_qpdf_and_render() {
        let have = |c: &str| std::process::Command::new(c).arg("--version").output().is_ok();
        if !have("qpdf") || !have("pdftotext") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ondura-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, data) in [FORMS, FORMS_OBJSTM].iter().enumerate() {
            let out = write_onto(data, &edited(data).text()).unwrap();
            let mut s = edited(data);
            s.pages.remove(2);
            let compact = write_onto(data, &s.text()).unwrap();
            for (j, f) in [out, compact, view_copy(data).unwrap()].iter().enumerate() {
                let p = dir.join(format!("{i}-{j}.pdf"));
                std::fs::write(&p, f).unwrap();
                let check = std::process::Command::new("qpdf").arg("--check").arg(&p).output().unwrap();
                let msg = String::from_utf8_lossy(&check.stdout).to_string() + &String::from_utf8_lossy(&check.stderr);
                assert!(check.status.success() && !msg.contains("WARNING"), "{i}-{j}: {msg}");
            }
            let txt = std::process::Command::new("pdftotext").arg(dir.join(format!("{i}-0.pdf"))).arg("-").output().unwrap();
            let txt = String::from_utf8_lossy(&txt.stdout);
            // FreeText annotations show through their appearance.
            assert!(txt.find("Second page turned").unwrap() < txt.find("Hello Ondura PDF").unwrap(), "{txt}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
