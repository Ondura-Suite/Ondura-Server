//! What a page's own content stream draws, taken out of it.
//!
//! A line of page text changed in the editor is replaced for real: the
//! glyphs drawn inside the line's box are removed from the text-showing
//! operators of the page's content (their advance kept as `TJ` spacing, so
//! the rest of the line stays where it was), and the new text is drawn in
//! its place. Positions follow the text and graphics state of the content
//! (`cm`, `q`/`Q`, `gs`, `Tm`, `Td`, `TD`, `T*`, `Tf`, `Tc`, `Tw`, `Tz`,
//! `TL`, `Ts`); widths come from the font's `Widths` (or `W` of a CID font
//! with two-byte Identity encoding or one written into the file), and from
//! [`metrics`] for the fonts every viewer has. Text inside form XObjects,
//! and text in fonts with other multi-byte encodings, is left alone.
//!
//! For a redaction ([`Take::Covered`]) nothing may be left alone: text in
//! fonts that can't be measured goes where its line could reach a mark, and
//! [`drop_drawn`] takes out pictures and drawings and looks into forms.

use std::borrow::Cow;
use std::rc::Rc;

use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct M([f64; 6]);

impl M {
    pub(super) const I: M = M([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    fn of(a: &[f64]) -> M {
        M([a[0], a[1], a[2], a[3], a[4], a[5]])
    }
    fn translate(x: f64, y: f64) -> M {
        M([1.0, 0.0, 0.0, 1.0, x, y])
    }
    /// `self` followed by `o` (row vectors, as in the PDF reference).
    fn mul(self, o: M) -> M {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = o.0;
        M([a * a2 + b * c2, a * b2 + b * d2, c * a2 + d * c2, c * b2 + d * d2, e * a2 + f * c2 + e2, e * b2 + f * d2 + f2])
    }
    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }
    /// The box around what a box becomes.
    fn area(self, b: [f64; 4]) -> [f64; 4] {
        around([(b[0], b[1]), (b[2], b[1]), (b[0], b[3]), (b[2], b[3])].map(|(x, y)| self.apply(x, y)))
    }
}

/// The box around some points.
fn around(points: impl IntoIterator<Item = (f64, f64)>) -> [f64; 4] {
    points.into_iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, (x, y)| [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)])
}

/// How a font's strings are cut into codes.
enum Codes {
    One,
    Two,
    Own(CMap),
}

/// An encoding written into the file: how long its codes are, and which
/// character of the font each one means.
#[derive(Default)]
struct CMap {
    /// The first and last code of each length and region.
    spaces: Vec<(Vec<u8>, Vec<u8>)>,
    /// By length and first code of a run: its last code and first character.
    runs: BTreeMap<(usize, u32), (u32, u32)>,
    down: bool,
}

impl CMap {
    fn read(data: &[u8]) -> Option<CMap> {
        let mut map = CMap::default();
        let mut whole = true;
        let code = |o: &Obj| match o {
            Obj::Str(s) if (1..=4).contains(&s.len()) => Some((s.len(), number(s))),
            _ => None,
        };
        each(data, |op| {
            match &*op.name {
                // Another encoding it adds to, by name.
                "usecmap" => whole = false,
                "def" => {
                    if let [Obj::Name(k), Obj::Int(v)] = &op.args[..]
                        && k == "WMode"
                    {
                        map.down = *v == 1;
                    }
                }
                "endcodespacerange" => {
                    for p in op.args.as_chunks::<2>().0 {
                        if let [Obj::Str(a), Obj::Str(b)] = p
                            && a.len() == b.len()
                            && (1..=4).contains(&a.len())
                        {
                            map.spaces.push((a.clone(), b.clone()));
                        }
                    }
                }
                "endcidrange" => {
                    for [a, b, cid] in op.args.as_chunks::<3>().0 {
                        if let (Some(a), Some((_, last)), Some(cid)) = (code(a), code(b), cid.num()) {
                            map.runs.insert(a, (last, cid as u32));
                        }
                    }
                }
                "endcidchar" => {
                    for [a, cid] in op.args.as_chunks::<2>().0 {
                        if let (Some(a), Some(cid)) = (code(a), cid.num()) {
                            map.runs.insert(a, (a.1, cid as u32));
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })
        .ok()?;
        (whole && (1..=100).contains(&map.spaces.len())).then_some(map)
    }

    /// The length of the code `s` begins with, and its character.
    fn first(&self, s: &[u8]) -> (usize, u32) {
        let fits = |n: usize| self.spaces.iter().any(|(a, b)| a.len() == n && s.iter().zip(a.iter().zip(b)).all(|(c, (a, b))| (a..=b).contains(&c)));
        let shortest = self.spaces.iter().map(|(a, _)| a.len()).min().unwrap_or(1);
        let len = (1..=s.len().min(4)).find(|n| fits(*n)).unwrap_or(shortest).min(s.len());
        let code = number(&s[..len]);
        let run = self.runs.range(..=(len, code)).next_back().filter(|((l, _), (last, _))| *l == len && code <= *last);
        (len, run.map_or(0, |((_, first), (_, cid))| cid.saturating_add(code - first)))
    }
}

fn number(code: &[u8]) -> u32 {
    code.iter().fold(0, |v, b| v << 8 | u32::from(*b))
}

/// How a font's codes and widths are read.
struct Font {
    codes: Codes,
    /// Width per code, in text space units for a size of 1.
    widths: HashMap<u32, f64>,
    default: f64,
    /// Codes can be split and measured.
    ok: bool,
    /// Its text runs down the page.
    down: bool,
}

/// Widths of a font the file states none for: it is one of those every
/// viewer has, or shown as the one most like it.
fn standard_widths(pdf: &Pdf, f: &Dict, base: &str, true_type: bool) -> HashMap<u32, f64> {
    let has = |names: &[&str]| names.iter().any(|n| base.contains(n));
    if has(&["Courier"]) {
        return (0..256).map(|c| (c, 0.6)).collect();
    }
    for (name, table) in [("Symbol", &metrics::SYMBOL), ("Dingbats", &metrics::DINGBATS)] {
        if has(&[name]) {
            return (32..256).zip(table).map(|(c, w)| (c, f64::from(*w) / 1000.0)).collect();
        }
    }
    let table = match (has(&["Times", "Serif", "Georgia", "Garamond"]), has(&["Bold", "Black", "Demi"]), has(&["Italic", "Oblique"])) {
        (true, false, false) => &metrics::TIMES,
        (true, true, false) => &metrics::TIMES_BOLD,
        (true, false, true) => &metrics::TIMES_ITALIC,
        (true, true, true) => &metrics::TIMES_BOLD_ITALIC,
        (false, true, _) => &metrics::HELVETICA_BOLD,
        (false, false, _) => &metrics::HELVETICA,
    };
    let widths: HashMap<&str, u16> = metrics::WIN.split_whitespace().chain(metrics::MORE.split_whitespace()).zip(table.iter().copied()).collect();
    let encoding = f.get("Encoding").map(|o| pdf.resolve(o)).unwrap_or(Obj::Null);
    let named = encoding.name().or_else(|| encoding.dict()?.get("BaseEncoding")?.name()).unwrap_or(if true_type { "WinAnsiEncoding" } else { "" });
    let mut names: HashMap<u32, String> = (32..).zip(metrics::WIN.split_whitespace().map(String::from)).collect();
    let others = match named {
        "WinAnsiEncoding" => "",
        "MacRomanEncoding" => metrics::MAC,
        _ => metrics::STANDARD,
    };
    names.extend(others.split_whitespace().filter_map(|e| e.split_once(':')).filter_map(|(c, name)| Some((c.parse().ok()?, name.to_string()))));
    let mut code = 0;
    for d in encoding.dict().and_then(|d| d.get("Differences")).map(|o| pdf.resolve(o)).as_ref().and_then(Obj::array).unwrap_or(&[]) {
        match pdf.resolve(d) {
            Obj::Name(name) => {
                names.insert(code, name);
                code += 1;
            }
            o => code = o.num().unwrap_or(0.0) as u32,
        }
    }
    (0..256).map(|c| (c, names.get(&c).and_then(|n| widths.get(n.as_str())).map_or(0.5, |w| f64::from(*w) / 1000.0))).collect()
}

fn font_of(pdf: &Pdf, f: &Dict) -> Font {
    let subtype = f.get("Subtype").and_then(Obj::name).unwrap_or("").to_string();
    let base = f.get("BaseFont").and_then(Obj::name).unwrap_or("").to_string();
    let nums = |o: Option<&Obj>| -> Vec<f64> { o.map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.iter().map(|x| pdf.resolve(x).num().unwrap_or(0.0)).collect())).unwrap_or_default() };
    if subtype == "Type0" {
        let encoding = f.get("Encoding").map(|o| pdf.resolve(o)).unwrap_or(Obj::Null);
        let (codes, down) = match &encoding {
            Obj::Name(n) => (matches!(n.as_str(), "Identity-H" | "Identity-V").then_some(Codes::Two), n.ends_with("-V")),
            Obj::Stream(d, raw) => {
                let map = if d.get("UseCMap").is_some() { None } else { decode(d, raw).ok().and_then(|c| CMap::read(&c)) };
                let down = map.as_ref().is_some_and(|m| m.down) || pdf.rnum(d.get("WMode")) == Some(1.0);
                (map.map(Codes::Own), down)
            }
            _ => (None, false),
        };
        let desc = f.get("DescendantFonts").map(|o| pdf.resolve(o)).and_then(|o| o.array().and_then(|a| a.first().cloned())).map(|o| pdf.resolve(&o)).and_then(|o| o.dict().cloned()).unwrap_or_default();
        let default = pdf.rnum(desc.get("DW")).unwrap_or(1000.0) / 1000.0;
        let mut widths = HashMap::new();
        let w = desc.get("W").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.to_vec())).unwrap_or_default();
        let mut i = 0;
        // Runs may lie over each other: a font has no more characters than this.
        let mut room = 1_000_000u32;
        while i < w.len() {
            let Some(first) = pdf.resolve(&w[i]).num() else { break };
            match w.get(i + 1).map(|o| pdf.resolve(o)) {
                Some(Obj::Array(list)) => {
                    for (k, x) in list.iter().enumerate() {
                        widths.insert((first as u32).saturating_add(k as u32), pdf.resolve(x).num().unwrap_or(0.0) / 1000.0);
                    }
                    i += 2;
                }
                Some(last) => {
                    let (Some(last), Some(width)) = (last.num(), w.get(i + 2).and_then(|o| pdf.resolve(o).num())) else { break };
                    for c in first as u32..=(last as u32).min(65_535) {
                        if room == 0 {
                            break;
                        }
                        room -= 1;
                        widths.insert(c, width / 1000.0);
                    }
                    i += 3;
                }
                None => break,
            }
        }
        let ok = codes.is_some() && !down;
        return Font { codes: codes.unwrap_or(Codes::Two), widths, default, ok, down };
    }
    let scale = if subtype == "Type3" { nums(f.get("FontMatrix")).first().copied().unwrap_or(0.001) } else { 0.001 };
    let first = pdf.rnum(f.get("FirstChar")).unwrap_or(0.0) as u32;
    let list = nums(f.get("Widths"));
    let missing = pdf.rnum(pdf.rdict(f.get("FontDescriptor")).get("MissingWidth")).unwrap_or(0.0) * scale;
    let widths = if list.is_empty() {
        standard_widths(pdf, f, &base, subtype == "TrueType")
    } else {
        list.iter().enumerate().map(|(k, w)| (first.saturating_add(k as u32), w * scale)).collect()
    };
    Font { codes: Codes::One, widths, default: missing, ok: true, down: false }
}

impl Font {
    /// One whose text can't be read at all.
    fn unknown() -> Font {
        Font { codes: Codes::One, widths: HashMap::new(), default: 1.0, ok: false, down: false }
    }
    fn split<'s>(&self, s: &'s [u8]) -> Vec<(&'s [u8], u32)> {
        match &self.codes {
            Codes::One => s.chunks(1).map(|c| (c, number(c))).collect(),
            Codes::Two => s.chunks(2).map(|c| (c, number(c))).collect(),
            Codes::Own(map) => {
                let (mut out, mut rest) = (Vec::new(), s);
                while !rest.is_empty() {
                    let (len, cid) = map.first(rest);
                    let (code, more) = rest.split_at(len.max(1));
                    out.push((code, cid));
                    rest = more;
                }
                out
            }
        }
    }
    fn width(&self, code: u32) -> f64 {
        self.widths.get(&code).copied().unwrap_or(self.default)
    }
    /// The widest a glyph can be.
    fn widest(&self) -> f64 {
        self.widths.values().fold(self.default.max(1.0), |a, b| a.max(*b))
    }
}

/// An operator with its operands and where it stands in the content.
pub(super) struct Op<'a> {
    start: usize,
    end: usize,
    pub(super) name: Cow<'a, str>,
    pub(super) args: Vec<Obj>,
}

impl Op<'_> {
    /// Its last `k` operands: viewers pass over ones too many.
    fn last(&self, k: usize) -> Option<&[Obj]> {
        self.args.len().checked_sub(k).map(|i| &self.args[i..])
    }
    fn nums(&self, k: usize) -> Option<Vec<f64>> {
        Some(self.last(k)?.iter().map(|o| o.num().unwrap_or(0.0)).collect())
    }
}

/// Calls `f` with every operator of a content stream.
pub(super) fn each(data: &[u8], mut f: impl FnMut(&Op) -> Result<()>) -> Result<()> {
    let mut lx = Lex::new(data, 0);
    let mut args = Vec::new();
    let mut start = 0;
    loop {
        lx.skip_ws();
        if args.is_empty() {
            start = lx.p;
        }
        let Some(c) = lx.peek() else { break };
        if is_regular(c) && !matches!(c, b'0'..=b'9' | b'+' | b'-' | b'.') {
            let at = lx.p;
            let w = lx.word();
            match w {
                b"true" | b"false" | b"null" => {
                    lx.p = at;
                    args.push(lx.obj(0)?);
                }
                _ => {
                    let name = String::from_utf8_lossy(w);
                    if name == "BI" {
                        // An inline image: its data runs from "ID" to "EI".
                        let id = find(data, b"ID", lx.p).ok_or_else(|| anyhow!("inline image without data"))?;
                        let mut p = id + 3;
                        loop {
                            let e = find(data, b"EI", p).ok_or_else(|| anyhow!("unterminated inline image"))?;
                            let before = e > 0 && is_ws(data[e - 1]);
                            let after = data.get(e + 2).is_none_or(|c| !is_regular(*c));
                            p = e + 2;
                            if before && after {
                                break;
                            }
                        }
                        lx.p = p;
                    }
                    f(&Op { start, end: lx.p, name, args: std::mem::take(&mut args) })?;
                }
            }
        } else if matches!(c, b'/' | b'(' | b'<' | b'[') || is_regular(c) {
            args.push(lx.obj(0)?);
        } else {
            // A stray delimiter.
            lx.p += 1;
        }
    }
    Ok(())
}

/// `content` with pieces of it (from, to) replaced.
fn spliced(content: &[u8], mut edits: Vec<(usize, usize, Vec<u8>)>) -> Vec<u8> {
    edits.sort_by_key(|e| e.0);
    let mut out = Vec::with_capacity(content.len());
    let mut at = 0;
    for (from, to, with) in edits {
        out.extend_from_slice(&content[at..from]);
        out.push(b' ');
        out.extend_from_slice(&with);
        at = to;
    }
    out.extend_from_slice(&content[at..]);
    out
}

fn hex(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'<');
    for b in bytes {
        out.extend_from_slice(format!("{b:02x}").as_bytes());
    }
    out.push(b'>');
}

#[derive(Clone)]
struct GState {
    ctm: M,
    tc: f64,
    tw: f64,
    th: f64,
    tl: f64,
    rise: f64,
    font: Option<Rc<Font>>,
    size: f64,
}

/// Which text in the boxes is meant.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Take {
    /// The line another text is put in place of.
    Line,
    /// All a redaction mark covers.
    Covered,
}

/// The box of the marks a glyph is in, by the matrix `glyph` puts it on the
/// page with. `end`: it may also stand further on, anywhere up to there.
fn marked(boxes: &[[f64; 4]], take: Take, glyph: M, width: f64, end: Option<M>) -> Option<usize> {
    let (x, y) = glyph.apply(width * 0.5, 0.3);
    let middle = |b: &[f64; 4]| x >= b[0] - 1.0 && x <= b[2] + 1.0 && y >= b[1] - 1.0 && y <= b[3] + 1.0;
    if take == Take::Line {
        return boxes.iter().position(middle);
    }
    let shape = [0.0, -0.15, width, 0.7];
    let here = glyph.area(shape);
    if let Some(end) = end {
        let there = end.area(shape);
        let reach = [here[0].min(there[0]), here[1].min(there[1]), here[2].max(there[2]), here[3].max(there[3])];
        return boxes.iter().position(|b| overlaps(reach, *b));
    }
    // Half of it covered, and more than the feet of the line above.
    let [a, b, ..] = glyph.0.map(f64::abs);
    let level = a.min(b) <= a.max(b) / 1000.0;
    boxes.iter().position(|m| middle(m) || (level && overlaps(here, *m) && share(here, *m, 0) >= 0.5 && share(here, *m, 1) >= 0.35))
}

/// How much of a box's width (0) or height (1) another one covers.
fn share(a: [f64; 4], b: [f64; 4], side: usize) -> f64 {
    let (from, to) = (a[side], a[side + 2]);
    if to > from {
        (to.min(b[side + 2]) - from.max(b[side])) / (to - from)
    } else {
        f64::from(from >= b[side] && from <= b[side + 2])
    }
}

/// Whether two boxes `[x0, y0, x1, y1]` overlap.
pub(super) fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// The content with the glyphs inside `boxes` taken out, and for each box
/// whether anything was taken out there. `at` is where the content stands on
/// the page.
pub(super) fn strip(pdf: &Pdf, content: &[u8], resources: &Dict, boxes: &[[f64; 4]], at: M, take: Take) -> Result<(Vec<u8>, Vec<bool>)> {
    let fonts = pdf.rdict(resources.get("Font"));
    let states = pdf.rdict(resources.get("ExtGState"));
    let mut cache: HashMap<String, Rc<Font>> = HashMap::new();
    let mut from_states: HashMap<String, Option<(Rc<Font>, f64)>> = HashMap::new();
    let mut g = GState { ctm: at, tc: 0.0, tw: 0.0, th: 1.0, tl: 0.0, rise: 0.0, font: None, size: 0.0 };
    let mut stack: Vec<GState> = Vec::new();
    let (mut tm, mut tlm) = (M::I, M::I);
    // How much further on than `tm` text may really stand: some before it
    // can't be measured.
    let mut loose = 0.0;
    let mut hits = vec![false; boxes.len()];
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    each(content, |op| {
        let mut prefix = Vec::new();
        let mut shown: Option<&[Obj]> = None;
        match &*op.name {
            "q" => stack.push(g.clone()),
            "Q" => {
                if let Some(s) = stack.pop() {
                    g = s;
                }
            }
            "cm" => {
                if let Some(v) = op.nums(6) {
                    g.ctm = M::of(&v).mul(g.ctm);
                }
            }
            "gs" => {
                if let Some(name) = op.args.last().and_then(Obj::name) {
                    let set = from_states.entry(name.to_string()).or_insert_with(|| {
                        let set = pdf.rdict(states.get(name)).get("Font").map(|o| pdf.resolve(o))?;
                        let [font, size] = set.array()? else { return None };
                        Some((Rc::new(font_of(pdf, &pdf.rdict(Some(font)))), pdf.rnum(Some(size)).unwrap_or(0.0)))
                    });
                    if let Some((font, size)) = set {
                        g.font = Some(font.clone());
                        g.size = *size;
                    }
                }
            }
            "BT" => {
                (tm, tlm, loose) = (M::I, M::I, 0.0);
            }
            "Tc" => g.tc = op.nums(1).map_or(g.tc, |v| v[0]),
            "Tw" => g.tw = op.nums(1).map_or(g.tw, |v| v[0]),
            "Tz" => g.th = op.nums(1).map_or(g.th, |v| v[0] / 100.0),
            "TL" => g.tl = op.nums(1).map_or(g.tl, |v| v[0]),
            "Ts" => g.rise = op.nums(1).map_or(g.rise, |v| v[0]),
            "Tf" => {
                if let Some([name, size]) = op.last(2) {
                    let name = name.name().unwrap_or("");
                    g.font = Some(cache.entry(name.to_string()).or_insert_with(|| Rc::new(font_of(pdf, &pdf.rdict(fonts.get(name))))).clone());
                    g.size = size.num().unwrap_or(0.0);
                }
            }
            "Td" | "TD" => {
                if let Some(v) = op.nums(2) {
                    if op.name == "TD" {
                        g.tl = -v[1];
                    }
                    tlm = M::translate(v[0], v[1]).mul(tlm);
                    (tm, loose) = (tlm, 0.0);
                }
            }
            "Tm" => {
                if let Some(v) = op.nums(6) {
                    tlm = M::of(&v);
                    (tm, loose) = (tlm, 0.0);
                }
            }
            "T*" | "'" | "\"" => {
                tlm = M::translate(0.0, -g.tl).mul(tlm);
                (tm, loose) = (tlm, 0.0);
                match (&*op.name, op.nums(3)) {
                    ("T*", _) => return Ok(()),
                    ("\"", Some(v)) => {
                        (g.tw, g.tc) = (v[0], v[1]);
                        prefix = format!("{} Tw {} Tc T* ", n(v[0]), n(v[1])).into_bytes();
                    }
                    _ => prefix = b"T* ".to_vec(),
                }
                shown = op.last(1);
            }
            "Tj" => shown = op.last(1),
            "TJ" => shown = op.args.last().and_then(Obj::array),
            _ => {}
        }
        let Some(parts) = shown else { return Ok(()) };
        let font = match (&g.font, take) {
            (Some(font), _) => font.clone(),
            (None, Take::Covered) => Rc::new(Font::unknown()),
            (None, Take::Line) => return Ok(()),
        };
        // To the right, or to the left when the text is mirrored.
        let way = (g.size * g.th).signum();
        if !font.ok {
            if take == Take::Line {
                return Ok(());
            }
            let long: usize = parts.iter().map(|p| if let Obj::Str(s) = p { s.len() } else { 0 }).sum();
            let gaps: f64 = parts.iter().filter_map(Obj::num).map(|k| k.abs() / 1000.0).sum();
            let size = g.size.abs();
            let far = long as f64 * (font.widest() * size + g.tc.abs() + g.tw.abs()) + gaps * size;
            let end = way * (loose + far * g.th.abs());
            let line = if font.down { [-size, -far, size, size] } else { [end.min(0.0), -0.3 * size, end.max(0.0), size] };
            let area = M::translate(0.0, g.rise).mul(tm).mul(g.ctm).area(line);
            if let Some(i) = boxes.iter().position(|b| overlaps(area, *b)) {
                hits[i] = true;
                // About as wide as what goes: most such codes have two bytes.
                prefix.extend_from_slice(format!("[{}] TJ", n(-(long as f64) / 2.0 * font.default * 1000.0)).as_bytes());
                edits.push((op.start, op.end, prefix));
            }
            if !font.down {
                loose += far * g.th.abs();
            }
            return Ok(());
        }
        // Each piece: kept bytes or a spacing number.
        let mut out: Vec<Result<Vec<u8>, f64>> = Vec::new();
        let mut removed_any = false;
        for part in parts {
            match part {
                Obj::Str(s) => {
                    for (bytes, code) in font.split(s) {
                        let w = font.width(code);
                        let space = if bytes == b" " { g.tw } else { 0.0 };
                        let glyph = M([g.size * g.th, 0.0, 0.0, g.size, 0.0, g.rise]);
                        let end = (loose > 0.0).then(|| glyph.mul(M::translate(way * loose, 0.0)).mul(tm).mul(g.ctm));
                        // Text without a size isn't seen, a redaction takes it all the same.
                        let hit = if g.size != 0.0 || take == Take::Covered { marked(boxes, take, glyph.mul(tm).mul(g.ctm), w, end) } else { None };
                        match hit {
                            Some(i) => {
                                hits[i] = true;
                                removed_any = true;
                                out.push(Err(if g.size != 0.0 { -(w * g.size + g.tc + space) / g.size * 1000.0 } else { 0.0 }));
                            }
                            None => match out.last_mut() {
                                Some(Ok(v)) => v.extend_from_slice(bytes),
                                _ => out.push(Ok(bytes.to_vec())),
                            },
                        }
                        let tx = (w * g.size + g.tc + space) * g.th;
                        tm = M::translate(tx, 0.0).mul(tm);
                    }
                }
                other => {
                    let k = other.num().unwrap_or(0.0);
                    out.push(Err(k));
                    tm = M::translate(-k / 1000.0 * g.size * g.th, 0.0).mul(tm);
                }
            }
        }
        if !removed_any {
            return Ok(());
        }
        let mut body = prefix;
        body.push(b'[');
        let mut pending = 0.0;
        for piece in out {
            match piece {
                Err(k) => pending += k,
                Ok(bytes) => {
                    if pending != 0.0 {
                        body.extend_from_slice(format!("{} ", n(pending)).as_bytes());
                        pending = 0.0;
                    }
                    hex(&mut body, &bytes);
                    body.push(b' ');
                }
            }
        }
        if pending != 0.0 {
            body.extend_from_slice(n(pending).as_bytes());
        }
        body.extend_from_slice(b"] TJ");
        edits.push((op.start, op.end, body));
        Ok(())
    })?;
    Ok((spliced(content, edits), hits))
}

/// What a property list may still say on a redacted page: how its content
/// belongs to the rest, not what is written or seen there.
pub(super) fn plain_properties(d: &Dict) -> Option<Dict> {
    let kept: Vec<_> = d.0.iter().filter(|(k, _)| matches!(k.as_str(), "MCID" | "Type" | "Subtype" | "BBox" | "Attached" | "Lang")).cloned().collect();
    (kept.len() < d.0.len()).then_some(Dict(kept))
}

/// A part of a path: where it stands in the content and on the page.
struct Shape {
    spans: Vec<(usize, usize)>,
    area: [f64; 4],
    bends: bool,
    steps: usize,
}

impl Shape {
    /// Whether it goes with a mark: it lies inside, or is more than a line or
    /// a box (text is often drawn as shapes) and mostly covered.
    fn goes(&self, boxes: &[[f64; 4]], clips: bool) -> bool {
        let a = self.area;
        boxes.iter().any(|b| a[0] >= b[0] - 1.5 && a[1] >= b[1] - 1.5 && a[2] <= b[2] + 1.5 && a[3] <= b[3] + 1.5)
            || (!clips && (self.bends || self.steps > 8) && boxes.iter().any(|b| share(a, *b, 0) >= 0.5 && share(a, *b, 1) >= 0.5))
    }
}

/// Makes a copy of a form (its dictionary, its data, where its content
/// stands on the page) without what the marks cover, and names it. `None`:
/// it goes as a whole.
pub(super) type Copied<'a> = dyn FnMut(&Dict, &[u8], M) -> Result<Option<String>> + 'a;

/// The content without the pictures that overlap `boxes` and the drawings
/// inside them; forms that overlap them are drawn from the copies `form`
/// makes. Texts that stand for the content (`ActualText`, `Alt`) go from
/// all of it. What it saves (`q`) it also restores.
pub(super) fn drop_drawn(pdf: &Pdf, content: &[u8], resources: &Dict, boxes: &[[f64; 4]], at: M, form: &mut Copied) -> Result<Vec<u8>> {
    #[derive(Clone)]
    struct State {
        ctm: M,
        /// Patterns it fills and draws lines with (in `chosen`).
        fill: Option<usize>,
        line: Option<usize>,
    }
    struct Chosen {
        pattern: String,
        /// The operator, and whether something left is painted with it.
        span: (usize, usize),
        used: bool,
    }
    let xobjects = pdf.rdict(resources.get("XObject"));
    let patterns = pdf.rdict(resources.get("Pattern"));
    let mut telling: HashMap<String, bool> = HashMap::new();
    let mut chosen: Vec<Chosen> = Vec::new();
    let mut g = State { ctm: at, fill: None, line: None };
    let mut stack: Vec<State> = Vec::new();
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut path: Vec<Shape> = Vec::new();
    let mut clips = false;
    let mut last_end = 0;
    let covered = |area: [f64; 4]| boxes.iter().any(|b| overlaps(area, *b));
    let unit = [0.0, 0.0, 1.0, 1.0];
    each(content, |op| {
        let before = std::mem::replace(&mut last_end, op.end);
        let cut = (op.start, op.end, Vec::new());
        // The points a path operator adds.
        let points = |k: usize| -> Vec<(f64, f64)> { op.nums(k).unwrap_or_default().as_chunks::<2>().0.iter().map(|p| g.ctm.apply(p[0], p[1])).collect() };
        let (starts, add) = match &*op.name {
            "m" => (true, points(2)),
            "re" => (true, op.nums(4).map(|v| [(v[0], v[1]), (v[0] + v[2], v[1]), (v[0], v[1] + v[3]), (v[0] + v[2], v[1] + v[3])].map(|(x, y)| g.ctm.apply(x, y)).to_vec()).unwrap_or_default()),
            "l" => (false, points(2)),
            "c" => (false, points(6)),
            "v" | "y" => (false, points(4)),
            "h" => (false, vec![]),
            "q" => {
                stack.push(g.clone());
                return Ok(());
            }
            "Q" => {
                match stack.pop() {
                    Some(s) => g = s,
                    // Viewers pass over it, but it would end what is put around the content.
                    None => edits.push(cut),
                }
                return Ok(());
            }
            "cm" => {
                if let Some(v) = op.nums(6) {
                    g.ctm = M::of(&v).mul(g.ctm);
                }
                return Ok(());
            }
            "scn" | "SCN" | "sc" | "SC" | "g" | "G" | "rg" | "RG" | "k" | "K" | "cs" | "CS" => {
                let pattern = op.args.last().and_then(Obj::name).filter(|_| op.name.ends_with(['n', 'N'])).map(|p| {
                    chosen.push(Chosen { pattern: p.to_string(), span: (op.start, op.end), used: false });
                    chosen.len() - 1
                });
                if op.name.starts_with(|c: char| c.is_ascii_lowercase()) { g.fill = pattern } else { g.line = pattern }
                return Ok(());
            }
            // Text is painted with them too, and so are pictures that are masks.
            "Tj" | "TJ" | "'" | "\"" => {
                for i in [g.fill, g.line].into_iter().flatten() {
                    chosen[i].used = true;
                }
                return Ok(());
            }
            "W" | "W*" => {
                clips = true;
                return Ok(());
            }
            "BDC" | "DP" => {
                if let Some([tag, Obj::Dict(d)]) = op.last(2)
                    && let Some(plain) = plain_properties(d)
                {
                    let mut with = Vec::new();
                    write_obj(&mut with, tag, ALL);
                    with.push(b' ');
                    write_dict(&mut with, &plain, ALL);
                    with.extend_from_slice(format!(" {}", op.name).as_bytes());
                    edits.push((op.start, op.end, with));
                }
                return Ok(());
            }
            "BI" => {
                if covered(g.ctm.area(unit)) {
                    edits.push(cut);
                } else if let Some(i) = g.fill {
                    chosen[i].used = true;
                }
                return Ok(());
            }
            "Do" => {
                if let Some(i) = g.fill {
                    chosen[i].used = true;
                }
                let Some(name) = op.args.last().and_then(Obj::name) else { return Ok(()) };
                let x = pdf.resolve(xobjects.get(name).unwrap_or(&Obj::Null));
                let Obj::Stream(d, raw) = &x else { return Ok(()) };
                if d.get("Subtype").and_then(Obj::name) != Some("Form") {
                    if covered(g.ctm.area(unit)) {
                        edits.push(cut);
                    }
                    return Ok(());
                }
                let matrix: Vec<f64> = d.get("Matrix").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.iter().filter_map(|x| pdf.resolve(x).num()).collect())).unwrap_or_default();
                let place = if matrix.len() == 6 { M::of(&matrix).mul(g.ctm) } else { g.ctm };
                // Without a box of its own it may draw anywhere.
                if pdf.rect(d.get("BBox")).is_none_or(|b| covered(place.area(b))) {
                    let with = form(d, raw, place)?.map(|name| {
                        let mut with = Vec::new();
                        write_name(&mut with, &name);
                        with.extend_from_slice(b" Do");
                        with
                    });
                    edits.push((op.start, op.end, with.unwrap_or_default()));
                }
                return Ok(());
            }
            paint @ ("S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n") => {
                let shapes = std::mem::take(&mut path);
                let clips = std::mem::take(&mut clips);
                if shapes.is_empty() {
                    return Ok(());
                }
                // Filled with a pattern that shows text or pictures: like a picture.
                let with = [g.fill.filter(|_| !matches!(paint, "S" | "s" | "n")), g.line.filter(|_| !matches!(paint, "f" | "F" | "f*" | "n"))];
                let shows = with.into_iter().flatten().any(|i| {
                    let p = &chosen[i].pattern;
                    *telling.entry(p.clone()).or_insert_with(|| match pdf.resolve(patterns.get(p).unwrap_or(&Obj::Null)) {
                        Obj::Stream(d, raw) => {
                            let mut any = false;
                            let read = decode(&d, &raw).and_then(|c| {
                                each(&c, |op| {
                                    any |= matches!(&*op.name, "Tj" | "TJ" | "'" | "\"" | "Do" | "BI");
                                    Ok(())
                                })
                            });
                            any || read.is_err()
                        }
                        _ => false,
                    })
                });
                if shows && shapes.iter().any(|s| covered(s.area)) {
                    if clips {
                        edits.push((op.start, op.end, b"n".to_vec()));
                    } else {
                        edits.extend(shapes.iter().flat_map(|s| &s.spans).map(|s| (s.0, s.1, Vec::new())));
                        edits.push(cut);
                    }
                    return Ok(());
                }
                let gone: Vec<&Shape> = shapes.iter().filter(|s| s.goes(boxes, clips)).collect();
                let all = gone.len() == shapes.len();
                let mut spans = gone.iter().flat_map(|s| &s.spans);
                // Nothing outside the mark was seen through it: now nothing at all.
                if all
                    && clips
                    && let Some(s) = spans.next()
                {
                    edits.push((s.0, s.1, b"0 0 0 0 re".to_vec()));
                }
                edits.extend(spans.map(|s| (s.0, s.1, Vec::new())));
                if all && !clips {
                    edits.push(cut);
                } else {
                    for i in with.into_iter().flatten() {
                        chosen[i].used = true;
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        if starts || path.is_empty() {
            path.push(Shape { spans: vec![], area: around([]), bends: false, steps: 0 });
        }
        if let Some(s) = path.last_mut() {
            match s.spans.last_mut() {
                Some(span) if span.1 == before => span.1 = op.end,
                _ => s.spans.push((op.start, op.end)),
            }
            s.bends |= matches!(&*op.name, "c" | "v" | "y");
            s.steps += 1;
            let more = around(add);
            s.area = [s.area[0].min(more[0]), s.area[1].min(more[1]), s.area[2].max(more[2]), s.area[3].max(more[3])];
        }
        Ok(())
    })?;
    // A pattern nothing is painted with any more isn't chosen either.
    edits.extend(chosen.iter().filter(|c| !c.used).map(|c| (c.span.0, c.span.1, Vec::new())));
    let mut out = spliced(content, edits);
    out.extend(b"\nQ".repeat(stack.len()));
    Ok(out)
}

/// The decoded content of a page (its streams joined).
pub(super) fn page_content(resolve: &dyn Fn(&Obj) -> Obj, page: &Dict) -> Result<Vec<u8>> {
    let list = match page.get("Contents").map(resolve) {
        Some(Obj::Array(a)) => a,
        Some(o) => vec![o],
        None => vec![],
    };
    let mut out = Vec::new();
    for c in list {
        match resolve(&c) {
            Obj::Stream(d, raw) => {
                out.extend_from_slice(&decode(&d, &raw)?);
                out.push(b'\n');
            }
            // Named, but not in the file.
            Obj::Null => {}
            _ => bail!("page content is not a stream"),
        }
    }
    Ok(out)
}

/// zlib data, for a `FlateDecode` stream.
pub(super) fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    out.extend(crate::zipread::deflate(data));
    let (mut a, mut b) = (1u32, 0u32);
    for x in data {
        a = (a + *x as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    out.extend_from_slice(&(b << 16 | a).to_be_bytes());
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn helv_pdf_parts() -> Dict {
        Dict::default().with("Font", Obj::Dict(Dict::default().with("F1", Obj::Dict(Dict::default().with("Subtype", Obj::name_of("Type1")).with("BaseFont", Obj::name_of("Helvetica"))))))
    }

    fn no_file() -> Pdf<'static> {
        Pdf { data: b"", xref: HashMap::new(), trailer: Dict::default(), startxref: 0, xref_stream: false, rebuilt: false, cache: RefCell::default(), streams: RefCell::default() }
    }

    /// How wide a font draws some text, for a size of 1.
    pub(crate) fn width(pdf: &Pdf, font: &Dict, text: &[u8]) -> f64 {
        let font = font_of(pdf, font);
        font.split(text).iter().map(|(_, c)| font.width(*c)).sum()
    }

    #[test]
    fn takes_out_only_the_glyphs_in_the_box() {
        let pdf = no_file();
        let content = b"q 1 0 0 1 0 0 cm BT /F1 10 Tf 100 700 Td (Hello World) Tj ET Q";
        // "Hello " is 0.556*... wide; the box covers only "World".
        let hello = text_width("Hello ", 10.0);
        for take in [Take::Line, Take::Covered] {
            let (out, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[100.0 + hello + 0.5, 698.0, 200.0, 710.0]], M::I, take).unwrap();
            assert_eq!(hits, vec![true]);
            let s = String::from_utf8(out).unwrap();
            assert!(s.contains("[<48656c6c6f20> -"), "{s}");
            assert!(s.ends_with("] TJ ET Q"), "{s}");
            assert!(!s.contains("576f726c64"), "{s}");
            // Nothing in a box elsewhere: unchanged.
            let (same, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[0.0, 0.0, 50.0, 50.0]], M::I, take).unwrap();
            assert_eq!(hits, vec![false]);
            assert_eq!(same, content.to_vec());
        }
    }

    #[test]
    fn follows_matrices_and_tj_spacing() {
        let pdf = no_file();
        // Scaled by 2 with cm, text at 50,300 → 100,600 on the page; the
        // second word starts after a -2000 spacing (20 units at size 10).
        let content = b"2 0 0 2 0 0 cm BT /F1 10 Tf 50 300 Td [(AB) -2000 (CD)] TJ ET";
        let ab = text_width("AB", 10.0);
        let cd_x = 100.0 + 2.0 * (ab + 20.0);
        let (out, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[cd_x - 1.0, 590.0, cd_x + 40.0, 630.0]], M::I, Take::Line).unwrap();
        assert_eq!(hits, vec![true]);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("<4142>") && !s.contains("4344"), "{s}");
    }

    #[test]
    fn standard_fonts_have_their_widths() {
        let pdf = no_file();
        let font = |name: &str| Dict::default().with("Subtype", Obj::name_of("Type1")).with("BaseFont", Obj::name_of(name));
        let win = |name: &str| font(name).with("Encoding", Obj::name_of("WinAnsiEncoding"));
        let mac = |name: &str| font(name).with("Encoding", Obj::name_of("MacRomanEncoding"));
        for (font, text, thousandths) in [
            (win("Helvetica"), &b"AW\xfc\x80"[..], 667 + 944 + 556 + 556),
            (win("Helvetica-BoldOblique"), b"AW\xfc", 722 + 944 + 611),
            (win("Times-Roman"), b"AW\xfc", 722 + 944 + 500),
            (win("ABCDEF+TimesNewRomanPS-BoldItalicMT"), b"AW\xfc", 667 + 889 + 556),
            (mac("Times-Roman"), b"\x9f\xa5", 500 + 350),
            (font("Times-Roman"), b"'\xae", 333 + 556),
            (font("Courier-Bold"), b"iW\xfc", 1800),
            (font("Symbol"), b"a\xb7", 631 + 460),
            (font("ZapfDingbats"), b"34", 755 + 846),
        ] {
            assert_eq!((width(&pdf, &font, text) * 1000.0).round() as i32, thousandths, "{font:?}");
        }
    }

    #[test]
    fn reads_inline_images_and_zlib() {
        let mut names = Vec::new();
        each(b"BI /W 1 /H 1 ID \x00EI\x01 EI Q", |op| {
            names.push(op.name.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, ["BI", "Q"]);
        let data = b"BT /F1 12 Tf (abc) Tj ET".repeat(20);
        assert_eq!(inflate_zlib(&zlib(&data)).unwrap(), data);
    }
}
