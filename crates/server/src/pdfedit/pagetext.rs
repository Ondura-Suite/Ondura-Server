//! Text taken out of a page's own content stream.
//!
//! A line of page text changed in the editor is replaced for real: the
//! glyphs drawn inside the line's box are removed from the text-showing
//! operators of the page's content (their advance kept as `TJ` spacing, so
//! the rest of the line stays where it was), and the new text is drawn in
//! its place. Positions follow the text and graphics state of the content
//! (`cm`, `q`/`Q`, `Tm`, `Td`, `TD`, `T*`, `Tf`, `Tc`, `Tw`, `Tz`, `TL`,
//! `Ts`); widths come from the font's `Widths` (or `W` of a CID font with
//! two-byte Identity encoding). Text inside form XObjects, and text in
//! fonts with other multi-byte encodings, is left alone.

use super::*;

#[derive(Clone, Copy, Debug)]
struct M([f64; 6]);

impl M {
    const I: M = M([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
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
}

/// How a font's codes and widths are read.
struct Font {
    two_byte: bool,
    /// Width per code, in text space units for a size of 1.
    widths: HashMap<u32, f64>,
    default: f64,
    /// Codes can be split and measured.
    ok: bool,
}

fn standard_width(base: &str, code: u32) -> f64 {
    if base.contains("Courier") {
        return 0.6;
    }
    if (32..=126).contains(&code) { HELV[code as usize - 32] as f64 / 1000.0 } else { 0.5 }
}

fn font_of(pdf: &Pdf, fonts: &Dict, name: &str) -> Font {
    let f = pdf.rdict(fonts.get(name));
    let subtype = f.get("Subtype").and_then(Obj::name).unwrap_or("").to_string();
    let base = f.get("BaseFont").and_then(Obj::name).unwrap_or("").to_string();
    let nums = |o: Option<&Obj>| -> Vec<f64> { o.map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.iter().map(|x| pdf.resolve(x).num().unwrap_or(0.0)).collect())).unwrap_or_default() };
    if subtype == "Type0" {
        let enc = f.get("Encoding").and_then(Obj::name).unwrap_or("");
        let desc = f.get("DescendantFonts").map(|o| pdf.resolve(o)).and_then(|o| o.array().and_then(|a| a.first().cloned())).map(|o| pdf.resolve(&o)).and_then(|o| o.dict().cloned()).unwrap_or_default();
        let default = pdf.rnum(desc.get("DW")).unwrap_or(1000.0) / 1000.0;
        let mut widths = HashMap::new();
        let w = desc.get("W").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.to_vec())).unwrap_or_default();
        let mut i = 0;
        while i < w.len() {
            let Some(first) = pdf.resolve(&w[i]).num() else { break };
            match w.get(i + 1).map(|o| pdf.resolve(o)) {
                Some(Obj::Array(list)) => {
                    for (k, x) in list.iter().enumerate() {
                        widths.insert(first as u32 + k as u32, pdf.resolve(x).num().unwrap_or(0.0) / 1000.0);
                    }
                    i += 2;
                }
                Some(last) => {
                    let (Some(last), Some(width)) = (last.num(), w.get(i + 2).and_then(|o| pdf.resolve(o).num())) else { break };
                    for c in first as u32..=(last as u32).min(first as u32 + 65_535) {
                        widths.insert(c, width / 1000.0);
                    }
                    i += 3;
                }
                None => break,
            }
        }
        return Font { two_byte: true, widths, default, ok: enc == "Identity-H" };
    }
    let scale = if subtype == "Type3" { nums(f.get("FontMatrix")).first().copied().unwrap_or(0.001) } else { 0.001 };
    let first = pdf.rnum(f.get("FirstChar")).unwrap_or(0.0) as u32;
    let list = nums(f.get("Widths"));
    let missing = pdf.rnum(pdf.rdict(f.get("FontDescriptor")).get("MissingWidth")).unwrap_or(0.0) * scale;
    let mut widths = HashMap::new();
    if list.is_empty() {
        for c in 0..256 {
            widths.insert(c, standard_width(&base, c));
        }
    } else {
        for (k, w) in list.iter().enumerate() {
            widths.insert(first + k as u32, w * scale);
        }
    }
    Font { two_byte: false, widths, default: missing, ok: true }
}

impl Font {
    fn codes(&self, s: &[u8]) -> Vec<(Vec<u8>, u32)> {
        if self.two_byte {
            s.chunks(2).map(|c| (c.to_vec(), c.iter().fold(0u32, |v, b| v << 8 | *b as u32))).collect()
        } else {
            s.iter().map(|b| (vec![*b], *b as u32)).collect()
        }
    }
    fn width(&self, code: u32) -> f64 {
        self.widths.get(&code).copied().unwrap_or(self.default)
    }
}

/// An operator with its operands and where it stands in the content.
struct Op {
    start: usize,
    end: usize,
    name: String,
    args: Vec<Obj>,
}

fn operators(data: &[u8]) -> Result<Vec<Op>> {
    let mut out = Vec::new();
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
                    let name = String::from_utf8_lossy(w).into_owned();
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
                    out.push(Op { start, end: lx.p, name, args: std::mem::take(&mut args) });
                }
            }
        } else if matches!(c, b'/' | b'(' | b'<' | b'[') || is_regular(c) {
            args.push(lx.obj(0)?);
        } else {
            // A stray delimiter.
            lx.p += 1;
        }
    }
    Ok(out)
}

#[derive(Clone)]
struct GState {
    ctm: M,
    tc: f64,
    tw: f64,
    th: f64,
    tl: f64,
    rise: f64,
    font: Option<String>,
    size: f64,
}

fn hex(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'<');
    for b in bytes {
        out.extend_from_slice(format!("{b:02x}").as_bytes());
    }
    out.push(b'>');
}

/// The content with the glyphs inside `boxes` taken out, and for each box
/// whether anything was taken out there.
pub(super) fn strip(pdf: &Pdf, content: &[u8], resources: &Dict, boxes: &[[f64; 4]]) -> Result<(Vec<u8>, Vec<bool>)> {
    let ops = operators(content)?;
    let fonts = pdf.rdict(resources.get("Font"));
    let mut cache: HashMap<String, Font> = HashMap::new();
    let mut g = GState { ctm: M::I, tc: 0.0, tw: 0.0, th: 1.0, tl: 0.0, rise: 0.0, font: None, size: 0.0 };
    let mut stack: Vec<GState> = Vec::new();
    let (mut tm, mut tlm) = (M::I, M::I);
    let mut hits = vec![false; boxes.len()];
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let num = |o: &Obj| o.num().unwrap_or(0.0);
    for op in &ops {
        let a = &op.args;
        let nums: Vec<f64> = a.iter().map(num).collect();
        let mut shown: Option<(&[Obj], Vec<u8>)> = None;
        let single;
        match op.name.as_str() {
            "q" => stack.push(g.clone()),
            "Q" => {
                if let Some(s) = stack.pop() {
                    g = s;
                }
            }
            "cm" if nums.len() == 6 => g.ctm = M::of(&nums).mul(g.ctm),
            "BT" => {
                tm = M::I;
                tlm = M::I;
            }
            "Tc" if !nums.is_empty() => g.tc = nums[0],
            "Tw" if !nums.is_empty() => g.tw = nums[0],
            "Tz" if !nums.is_empty() => g.th = nums[0] / 100.0,
            "TL" if !nums.is_empty() => g.tl = nums[0],
            "Ts" if !nums.is_empty() => g.rise = nums[0],
            "Tf" if a.len() == 2 => {
                g.font = a[0].name().map(String::from);
                g.size = nums[1];
            }
            "Td" | "TD" if nums.len() == 2 => {
                if op.name == "TD" {
                    g.tl = -nums[1];
                }
                tlm = M::translate(nums[0], nums[1]).mul(tlm);
                tm = tlm;
            }
            "Tm" if nums.len() == 6 => {
                tlm = M::of(&nums);
                tm = tlm;
            }
            "T*" => {
                tlm = M::translate(0.0, -g.tl).mul(tlm);
                tm = tlm;
            }
            "Tj" if a.len() == 1 => {
                single = [a[0].clone()];
                shown = Some((&single[..], Vec::new()));
            }
            "'" if a.len() == 1 => {
                tlm = M::translate(0.0, -g.tl).mul(tlm);
                tm = tlm;
                single = [a[0].clone()];
                shown = Some((&single[..], b"T* ".to_vec()));
            }
            "\"" if a.len() == 3 => {
                g.tw = nums[0];
                g.tc = nums[1];
                tlm = M::translate(0.0, -g.tl).mul(tlm);
                tm = tlm;
                single = [a[2].clone()];
                shown = Some((&single[..], format!("{} Tw {} Tc T* ", n(nums[0]), n(nums[1])).into_bytes()));
            }
            "TJ" if a.len() == 1 => {
                if let Some(list) = a[0].array() {
                    shown = Some((list, Vec::new()));
                }
            }
            _ => {}
        }
        let Some((parts, prefix)) = shown else { continue };
        let Some(fname) = g.font.clone() else { continue };
        let font = cache.entry(fname.clone()).or_insert_with(|| font_of(pdf, &fonts, &fname));
        if !font.ok {
            continue;
        }
        // Each piece: kept bytes or a spacing number.
        let mut out: Vec<Result<Vec<u8>, f64>> = Vec::new();
        let mut removed_any = false;
        for part in parts {
            match part {
                Obj::Str(s) => {
                    for (bytes, code) in font.codes(s) {
                        let w = font.width(code);
                        let space = if !font.two_byte && code == 32 { g.tw } else { 0.0 };
                        let trm = M([g.size * g.th, 0.0, 0.0, g.size, 0.0, g.rise]).mul(tm).mul(g.ctm);
                        let (x, y) = trm.apply(w * 0.5, 0.3);
                        let hit = if g.size != 0.0 { boxes.iter().position(|b| x >= b[0] - 1.0 && x <= b[2] + 1.0 && y >= b[1] - 1.0 && y <= b[3] + 1.0) } else { None };
                        match hit {
                            Some(i) => {
                                hits[i] = true;
                                removed_any = true;
                                out.push(Err(-(w * g.size + g.tc + space) / g.size * 1000.0));
                            }
                            None => match out.last_mut() {
                                Some(Ok(v)) => v.extend_from_slice(&bytes),
                                _ => out.push(Ok(bytes)),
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
            continue;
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
        // The operands start the operator's span; keep what came before them.
        edits.push((op.start, op.end, body));
    }
    let mut result = Vec::with_capacity(content.len());
    let mut at = 0;
    for (s, e, body) in edits {
        result.extend_from_slice(&content[at..s]);
        result.extend_from_slice(&body);
        at = e;
    }
    result.extend_from_slice(&content[at..]);
    Ok((result, hits))
}

/// Whether two boxes `[x0, y0, x1, y1]` overlap.
pub(super) fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// The content without pictures and form XObjects (drawn things that may
/// hold text) that overlap `boxes`: their `Do` operators and inline images
/// are taken out. Returns the content and how many were taken out.
pub(super) fn drop_pictures(pdf: &Pdf, content: &[u8], resources: &Dict, boxes: &[[f64; 4]]) -> Result<(Vec<u8>, usize)> {
    let ops = operators(content)?;
    let xobjects = pdf.rdict(resources.get("XObject"));
    let mut ctm = M::I;
    let mut stack: Vec<M> = Vec::new();
    let mut cut: Vec<(usize, usize)> = Vec::new();
    let area = |m: M, b: [f64; 4]| {
        let pts = [m.apply(b[0], b[1]), m.apply(b[2], b[1]), m.apply(b[0], b[3]), m.apply(b[2], b[3])];
        let xs = pts.iter().map(|p| p.0);
        let ys = pts.iter().map(|p| p.1);
        [xs.clone().fold(f64::MAX, f64::min), ys.clone().fold(f64::MAX, f64::min), xs.fold(f64::MIN, f64::max), ys.fold(f64::MIN, f64::max)]
    };
    for op in &ops {
        let nums: Vec<f64> = op.args.iter().map(|o| o.num().unwrap_or(0.0)).collect();
        match op.name.as_str() {
            "q" => stack.push(ctm),
            "Q" => ctm = stack.pop().unwrap_or(M::I),
            "cm" if nums.len() == 6 => ctm = M::of(&nums).mul(ctm),
            "BI" => {
                if boxes.iter().any(|b| overlaps(area(ctm, [0.0, 0.0, 1.0, 1.0]), *b)) {
                    cut.push((op.start, op.end));
                }
            }
            "Do" => {
                let Some(name) = op.args.first().and_then(Obj::name) else { continue };
                let x = pdf.resolve(xobjects.get(name).unwrap_or(&Obj::Null));
                let Some(d) = x.dict() else { continue };
                let drawn = match d.get("Subtype").and_then(Obj::name) {
                    Some("Image") => area(ctm, [0.0, 0.0, 1.0, 1.0]),
                    Some("Form") => {
                        let bb = pdf.rect(d.get("BBox")).unwrap_or([0.0, 0.0, 0.0, 0.0]);
                        let mm: Vec<f64> = d.get("Matrix").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(|a| a.iter().filter_map(|x| pdf.resolve(x).num()).collect())).unwrap_or_default();
                        let m = if mm.len() == 6 { M::of(&mm).mul(ctm) } else { ctm };
                        area(m, bb)
                    }
                    _ => continue,
                };
                if boxes.iter().any(|b| overlaps(drawn, *b)) {
                    cut.push((op.start, op.end));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(content.len());
    let mut at = 0;
    for (s, e) in &cut {
        out.extend_from_slice(&content[at..*s]);
        out.push(b' ');
        at = *e;
    }
    out.extend_from_slice(&content[at..]);
    Ok((out, cut.len()))
}

/// The decoded content of a page (its streams joined).
pub(super) fn page_content(pdf: &Pdf, page: &Dict) -> Result<Vec<u8>> {
    let list = match page.get("Contents").map(|o| pdf.resolve(o)) {
        Some(Obj::Array(a)) => a,
        Some(o) => vec![o],
        None => vec![],
    };
    let mut out = Vec::new();
    for c in list {
        match pdf.resolve(&c) {
            Obj::Stream(d, raw) => {
                out.extend_from_slice(&decode(&d, &raw)?);
                out.push(b'\n');
            }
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
mod tests {
    use super::*;

    fn helv_pdf_parts() -> Dict {
        Dict::default().with("Font", Obj::Dict(Dict::default().with("F1", Obj::Dict(Dict::default().with("Subtype", Obj::name_of("Type1")).with("BaseFont", Obj::name_of("Helvetica"))))))
    }

    #[test]
    fn takes_out_only_the_glyphs_in_the_box() {
        let pdf = Pdf { data: b"", xref: HashMap::new(), trailer: Dict::default(), startxref: 0, xref_stream: false, rebuilt: false, cache: RefCell::default(), streams: RefCell::default() };
        let content = b"q 1 0 0 1 0 0 cm BT /F1 10 Tf 100 700 Td (Hello World) Tj ET Q";
        // "Hello " is 0.556*... wide; the box covers only "World".
        let hello = text_width("Hello ", 10.0);
        let (out, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[100.0 + hello + 0.5, 698.0, 200.0, 710.0]]).unwrap();
        assert_eq!(hits, vec![true]);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("[<48656c6c6f20> -"), "{s}");
        assert!(s.ends_with("] TJ ET Q"), "{s}");
        assert!(!s.contains("576f726c64"), "{s}");
        // Nothing in a box elsewhere: unchanged.
        let (same, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[0.0, 0.0, 50.0, 50.0]]).unwrap();
        assert_eq!(hits, vec![false]);
        assert_eq!(same, content.to_vec());
    }

    #[test]
    fn follows_matrices_and_tj_spacing() {
        let pdf = Pdf { data: b"", xref: HashMap::new(), trailer: Dict::default(), startxref: 0, xref_stream: false, rebuilt: false, cache: RefCell::default(), streams: RefCell::default() };
        // Scaled by 2 with cm, text at 50,300 → 100,600 on the page; the
        // second word starts after a -2000 spacing (20 units at size 10).
        let content = b"2 0 0 2 0 0 cm BT /F1 10 Tf 50 300 Td [(AB) -2000 (CD)] TJ ET";
        let ab = text_width("AB", 10.0);
        let cd_x = 100.0 + 2.0 * (ab + 20.0);
        let (out, hits) = strip(&pdf, content, &helv_pdf_parts(), &[[cd_x - 1.0, 590.0, cd_x + 40.0, 630.0]]).unwrap();
        assert_eq!(hits, vec![true]);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("<4142>") && !s.contains("4344"), "{s}");
    }

    #[test]
    fn reads_inline_images_and_zlib() {
        let ops = operators(b"BI /W 1 /H 1 ID \x00EI\x01 EI Q").unwrap();
        assert_eq!(ops.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["BI", "Q"]);
        let data = b"BT /F1 12 Tf (abc) Tj ET".repeat(20);
        assert_eq!(inflate_zlib(&zlib(&data)).unwrap(), data);
    }
}
