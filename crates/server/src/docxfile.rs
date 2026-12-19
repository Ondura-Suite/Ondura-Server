//! Word documents (docx) edited in the browser: the text form a document
//! takes while people edit it together, and writing it back onto the file.
//!
//! The text form has one line per paragraph, so edits in different
//! paragraphs merge cleanly:
//!
//! ```text
//! D <tab> 1                                     (format version)
//! G <tab> page width <tab> left <tab> right <tab> height <tab> top <tab> bottom margin <tab> landscape? <tab> columns  (twips)
//! Y <tab> style id <tab> name <tab> p|c <tab> look         (styles, read only)
//! N <tab> list id <tab> level <tab> format <tab> text <tab> indent px (lists, read only)
//! P <tab> id <tab> paragraph properties <tab> runs
//! B <tab> id <tab> properties <tab> label       (a part the editor shows but doesn't edit; `k=toc` new: a table of contents)
//! K <tab> id <tab> author <tab> date <tab> answers <tab> done <tab> text   (comments)
//! R <tab> h|f <tab> text [<tab> e]              (header and footer text; `e`: editable)
//! F <tab> id <tab> text                          (footnotes; new ones have ids that aren't numbers)
//! E <tab> id <tab> text                          (endnotes, the same way)
//! V <tab> page colour <tab> watermark text       (only when either is set)
//! ```
//!
//! The `G` line's tenth field is `1` when lines are numbered (`w:lnNumType`).
//! A `Z <tab> on` line hyphenates words automatically (`w:autoHyphenation`).
//!
//! Runs are separated by U+001E; a run is its properties, U+001F, and its
//! text (`\t`, `\n`, `\\` escaped). Properties are `;`-separated: `b`, `i`,
//! `u`, `s` (strike), `sup`, `sub`, `fg=RRGGBB`, `hl=RRGGBB`, `sz=<half
//! points>`, `f=<font>`, `x=<n>` (the run of the file it came from, whose
//! formatting it keeps), `h=k<n>` (inside the file's n-th link) or
//! `h=u:<address>` (a new link), and for things the editor shows but doesn't
//! edit (pictures, fields, bookmarks, breaks) `o=<n>` with the text U+FFFC.
//! Equations are objects `k=eq;m=<linear form>` (see `mathlin`); one with
//! `o=n` is new or changed and is written from its linear form.
//! Paragraph properties: `s=<style id>`, `a=l|c|r|j`, `n=<list id>:<level>`
//! (a list of the file), `l=b|n:<level>` (a bulleted or numbered list made
//! in the editor), `dc=d<lines>|m<lines>` (a drop cap: the paragraph is the
//! frame holding the large letter, in the text or in the margin), `t=<table>:<row>:<cell>` with `cs` (columns spanned) and
//! `vm=r|c` (rows merged: start, continued), `bp=<id>` (a new paragraph made
//! from that one, whose settings it takes), `lk=1` (tracked changes and the
//! like: shown, not edited).
//!
//! Comments are `K` lines (`answers` is the id of the comment a reply
//! belongs to, `done` is `1` for resolved ones); where they sit is marked in
//! the paragraphs by objects `k=cs;c=<id>` (start), `k=ce;c=<id>` (end) and
//! `k=cr;c=<id>` (the comment mark), kept ones with `o=<n>`, new ones with
//! `o=n`. New comments have ids that aren't numbers; they get file ids when
//! written. A reply without marks of its own is placed with the comment it
//! answers, as Word does.
//!
//! Writing back starts from the file as it was opened: paragraphs whose
//! line didn't change are copied as they were; changed ones are built from
//! their old settings with the changes applied; tables, sections, headers,
//! footers, comments, footnotes, pictures and everything else stay.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{anyhow, Result};

use crate::xlsxkeep::{close_of, events, get_attr, local, prefix_of, rels_of, tag, unescape, Attrs, Ev, EvKind};
use crate::xml::escape as x;
use crate::zipread::{write, Archive, OutEntry};

const RS: char = '\u{1e}';
const US: char = '\u{1f}';
const OBJ: char = '\u{fffc}';

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\r', "").replace('\n', "\\n")
}

fn unesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `k=v;flag` → map (flags map to "").
fn props(s: &str) -> BTreeMap<String, String> {
    s.split(';').filter(|p| !p.is_empty()).map(|p| match p.split_once('=') {
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (p.to_string(), String::new()),
    }).collect()
}

fn props_text(p: &BTreeMap<String, String>, order: &[&str]) -> String {
    let mut out: Vec<String> = Vec::new();
    for k in order {
        if let Some(v) = p.get(*k) {
            out.push(if v.is_empty() { k.to_string() } else { format!("{k}={v}") });
        }
    }
    for (k, v) in p {
        if !order.contains(&k.as_str()) {
            out.push(if v.is_empty() { k.clone() } else { format!("{k}={v}") });
        }
    }
    out.join(";")
}

const RUN_KEYS: [&str; 13] = ["b", "i", "u", "s", "sup", "sub", "fg", "hl", "sz", "f", "x", "h", "o"];
const PARA_KEYS: [&str; 19] = ["s", "a", "n", "l", "ls", "sb", "sa", "il", "ir", "fi", "bd", "dc", "t", "cs", "vm", "sh", "bp", "lk", "sx"];

const HIGHLIGHT: [(&str, &str); 16] = [
    ("yellow", "FFFF00"), ("green", "00FF00"), ("cyan", "00FFFF"), ("magenta", "FF00FF"), ("blue", "0000FF"), ("red", "FF0000"), ("darkBlue", "000080"), ("darkCyan", "008080"),
    ("darkGreen", "008000"), ("darkMagenta", "800080"), ("darkRed", "800000"), ("darkYellow", "808000"), ("darkGray", "808080"), ("lightGray", "C0C0C0"), ("black", "000000"), ("white", "FFFFFF"),
];

fn hex6(v: &str) -> Option<String> {
    (v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.to_ascii_uppercase())
}

fn on(attrs: &Attrs) -> bool {
    get_attr(attrs, "val").is_none_or(|v| !matches!(v, "0" | "false" | "off" | "none"))
}

// ------------------------------------------------------------ reading

/// What the file holds, read once for the text form and again for writing.
pub(crate) struct Parsed {
    pub lines: Vec<String>,
    /// Body parts in order.
    body: Vec<Body>,
    /// Paragraphs of the file by id.
    paras: HashMap<String, ParaSrc>,
    /// Run formatting (`<w:rPr>…`, may be empty) by run number.
    runs: Vec<String>,
    /// Things kept as they are, by number.
    objs: Vec<String>,
    /// Link start tags and element names, by number.
    links: Vec<(String, String)>,
    /// Parts the editor doesn't edit, by id.
    opaque: HashMap<String, String>,
    /// Tables by id.
    tables: HashMap<String, TableSrc>,
    /// The document part's text before and after the body content.
    head: String,
    tail: String,
    /// The `w:` prefix of the document.
    w: String,
    /// The final section settings.
    sect: String,
    /// Comments of the file in order, and the parts they live in.
    comments: Vec<CommentSrc>,
    comments_part: Option<CommentsPart>,
    /// The settings part: path and XML.
    settings: Option<(String, String)>,
    /// The default header and footer of the last section.
    hf: Vec<HfSrc>,
    /// The footnotes part: path and XML.
    footnotes: Option<(String, String)>,
    /// The endnotes part: path and XML.
    endnotes: Option<(String, String)>,
    /// The custom XML part with the bibliography's sources, and them.
    bib: Option<(String, Vec<crate::docxbib::Source>)>,
}

/// A comment as it is in the file.
struct CommentSrc {
    id: String,
    xml: String,
    line: String,
    para_id: Option<String>,
}

/// Where the comments are: their part (path, root start tag, the `w:`
/// prefix) and, when there is one, the part with replies and done marks.
struct CommentsPart {
    path: String,
    open: String,
    w: String,
    ext: Option<String>,
}

struct ParaSrc {
    xml: String,
    open: String,
    ppr: Option<String>,
    line: String,
}

enum Body {
    Para(String),
    Table(String),
    Opaque(String),
    Other(String),
}

struct TableSrc {
    open: String,
    pre: String,
    rows: Vec<RowSrc>,
    close: String,
}

struct RowSrc {
    open: String,
    pre: String,
    cells: Vec<CellSrc>,
    close: String,
}

struct CellSrc {
    open: String,
    tcpr: String,
    close: String,
}

struct Reader<'a> {
    xml: &'a str,
    evs: Vec<Ev>,
    rels: HashMap<String, String>,
    out: Parsed,
    next_p: usize,
    next_t: usize,
    next_b: usize,
}

fn name_of(e: &Ev) -> Option<(&str, &Attrs)> {
    match &e.kind {
        EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => Some((name.as_str(), attrs)),
        _ => None,
    }
}

impl Reader<'_> {
    fn end_of(&self, i: usize) -> usize {
        if matches!(self.evs[i].kind, EvKind::Open { .. }) { close_of(&self.evs, i) } else { i }
    }

    fn span(&self, i: usize, end: usize) -> &str {
        &self.xml[self.evs[i].start..self.evs[end].end]
    }

    /// Children of the element at `i`: (index, end index).
    fn children(&self, i: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        if !matches!(self.evs[i].kind, EvKind::Open { .. }) {
            return out;
        }
        let close = close_of(&self.evs, i);
        let mut k = i + 1;
        while k < close {
            if name_of(&self.evs[k]).is_some() {
                let e = self.end_of(k);
                out.push((k, e));
                k = e + 1;
            } else {
                k += 1;
            }
        }
        out
    }

    fn l(&self, i: usize) -> String {
        name_of(&self.evs[i]).map(|(n, _)| local(n.as_bytes())).unwrap_or_default()
    }

    fn text_of(&self, i: usize, end: usize) -> String {
        unescape(&self.xml[self.evs[i].end..self.evs[end].start])
    }

    /// All the text below an element (labels for kept parts).
    fn all_text(&self, i: usize, end: usize) -> String {
        let mut s = String::new();
        let mut k = i;
        while k <= end {
            if self.l(k) == "t" && matches!(self.evs[k].kind, EvKind::Open { .. }) {
                let e = close_of(&self.evs, k);
                s.push_str(&self.text_of(k, e));
                k = e;
            }
            k += 1;
        }
        s
    }

    fn obj(&mut self, xml: String, look: &str) -> String {
        self.out.objs.push(xml);
        let n = self.out.objs.len() - 1;
        format!("o={n}{}{look}{US}{OBJ}", if look.is_empty() { "" } else { ";" })
    }

    /// Run formatting as the editor knows it.
    fn run_look(&self, rpr: Option<(usize, usize)>) -> BTreeMap<String, String> {
        let mut p = BTreeMap::new();
        let Some((i, _)) = rpr else { return p };
        for (c, _) in self.children(i) {
            let Some((_, a)) = name_of(&self.evs[c]) else { continue };
            match self.l(c).as_str() {
                "b" if on(a) => {
                    p.insert("b".into(), String::new());
                }
                "i" if on(a) => {
                    p.insert("i".into(), String::new());
                }
                "u" if on(a) => {
                    p.insert("u".into(), String::new());
                }
                "strike" if on(a) => {
                    p.insert("s".into(), String::new());
                }
                "vertAlign" => match get_attr(a, "val") {
                    Some("superscript") => {
                        p.insert("sup".into(), String::new());
                    }
                    Some("subscript") => {
                        p.insert("sub".into(), String::new());
                    }
                    _ => {}
                },
                "color" => {
                    if let Some(c) = get_attr(a, "val").and_then(hex6) {
                        p.insert("fg".into(), c);
                    }
                }
                "highlight" => {
                    if let Some(h) = get_attr(a, "val").and_then(|v| HIGHLIGHT.iter().find(|(n, _)| *n == v)).map(|(_, h)| h.to_string()) {
                        p.insert("hl".into(), h);
                    }
                }
                "sz" => {
                    if let Some(v) = get_attr(a, "val").filter(|v| v.parse::<u32>().is_ok()) {
                        p.insert("sz".into(), v.to_string());
                    }
                }
                "rStyle" => {
                    if let Some(v) = get_attr(a, "val") {
                        p.insert("cs".into(), unescape(v).replace([';', '\t', '='], ""));
                    }
                }
                "rFonts" => {
                    if let Some(f) = get_attr(a, "ascii").or(get_attr(a, "hAnsi")) {
                        p.insert("f".into(), unescape(f).replace([';', '\t'], " "));
                    }
                }
                _ => {}
            }
        }
        p
    }

    /// A run: text pieces and things kept as they are. Returns encoded runs.
    fn run(&mut self, i: usize, link: Option<usize>, out: &mut Vec<String>) {
        let name = name_of(&self.evs[i]).map(|(n, a)| (n.to_string(), a.clone())).unwrap_or_default();
        let kids = self.children(i);
        let rpr = kids.iter().copied().find(|(c, _)| self.l(*c) == "rPr");
        let rpr_xml = rpr.map(|(a, b)| self.span(a, b).to_string()).unwrap_or_default();
        let mut look = self.run_look(rpr);
        self.out.runs.push(rpr_xml.clone());
        let x_idx = self.out.runs.len() - 1;
        look.insert("x".into(), x_idx.to_string());
        if let Some(k) = link {
            look.insert("h".into(), format!("k{k}"));
        }
        let mut text = String::new();
        let flush = |text: &mut String, out: &mut Vec<String>, look: &BTreeMap<String, String>| {
            if !text.is_empty() {
                out.push(format!("{}{US}{}", props_text(look, &RUN_KEYS), esc(text)));
                text.clear();
            }
        };
        for (c, e) in kids {
            let l = self.l(c);
            match l.as_str() {
                "rPr" => {}
                "t" => text.push_str(&self.text_of(c, e)),
                "tab" => text.push('\t'),
                "cr" => text.push('\n'),
                "br" if name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "type")).is_none_or(|t| t == "textWrapping") => text.push('\n'),
                "noBreakHyphen" => text.push('\u{2011}'),
                "softHyphen" => text.push('\u{ad}'),
                "lastRenderedPageBreak" => {}
                _ => {
                    flush(&mut text, out, &look);
                    let inner = self.span(c, e).to_string();
                    let kind = match l.as_str() {
                        "drawing" | "pict" | "object" => self.picture(c, e),
                        "br" if name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "type")) == Some("column") => "k=colbr".to_string(),
                        "br" => "k=page".to_string(),
                        "sym" => format!("k=sym;c={}", name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "char")).unwrap_or("")),
                        "footnoteReference" => format!("k=fn;fn={}", name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "id")).unwrap_or("").replace([';', '='], "")),
                        "endnoteReference" => format!("k=en;en={}", name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "id")).unwrap_or("").replace([';', '='], "")),
                        "commentReference" => format!("k=cr;c={}", name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "id")).unwrap_or("").replace([';', '='], "")),
                        // Index entries and citations: their field code.
                        "instrText" => {
                            let code = self.text_of(c, e);
                            let code = code.trim();
                            match field_arg(code, "XE").or_else(|| field_arg(code, "CITATION")) {
                                Some(arg) => format!("k={};c={}", if code.starts_with("XE") { "xe" } else { "cit" }, crate::mathlin::enc(&arg)),
                                None => "k=mark".to_string(),
                            }
                        }
                        "fldChar" | "annotationRef" | "footnoteRef" | "endnoteRef" | "separator" | "continuationSeparator" => "k=mark".to_string(),
                        _ => "k=obj".to_string(),
                    };
                    let mut look_o: BTreeMap<String, String> = props(&kind);
                    if let Some(k) = link {
                        look_o.insert("h".into(), format!("k{k}"));
                    }
                    let enc = self.obj(format!("{}{rpr_xml}{inner}</{}>", tag(&name.0, &name.1, false), name.0), &props_text(&look_o, &RUN_KEYS));
                    out.push(enc);
                }
            }
        }
        flush(&mut text, out, &look);
    }

    /// Label of a picture: its file in the package and its size.
    fn picture(&self, i: usize, end: usize) -> String {
        let mut src = String::new();
        let (mut w, mut h) = (0u64, 0u64);
        for k in i..=end {
            if let Some((_, a)) = name_of(&self.evs[k]) {
                match self.l(k).as_str() {
                    "blip" => {
                        if let Some(id) = get_attr(a, "embed")
                            && let Some(t) = self.rels.get(&unescape(id))
                        {
                            src = t.clone();
                        }
                    }
                    "imagedata" => {
                        if let Some(id) = get_attr(a, "id")
                            && let Some(t) = self.rels.get(&unescape(id))
                        {
                            src = t.clone();
                        }
                    }
                    "extent" if w == 0 => {
                        w = get_attr(a, "cx").and_then(|v| v.parse().ok()).unwrap_or(0);
                        h = get_attr(a, "cy").and_then(|v| v.parse().ok()).unwrap_or(0);
                    }
                    _ => {}
                }
            }
        }
        // A chart: its part, for drawing it from the values it keeps.
        if src.is_empty()
            && let Some(t) = (i..=end).find(|k| self.l(*k) == "chart").and_then(|k| name_of(&self.evs[k]).and_then(|(_, a)| get_attr(a, "id").map(unescape))).and_then(|id| self.rels.get(&id).cloned())
        {
            return format!("k=chart;src={};w={};hh={}", t.replace([';', '='], "_"), w / 9525, h / 9525);
        }
        if src.is_empty() {
            return "k=obj".into();
        }
        format!("k=img;src={};w={};hh={}", src.replace([';', '='], "_"), w / 9525, h / 9525)
    }

    /// A paragraph; `cell` is the table position for cell paragraphs.
    fn para(&mut self, i: usize, end: usize, cell: Option<&str>) -> String {
        self.next_p += 1;
        let pid = format!("p{}", self.next_p);
        let mut pp: BTreeMap<String, String> = BTreeMap::new();
        let mut runs: Vec<String> = Vec::new();
        let mut ppr = None;
        let mut locked = false;
        for (c, e) in self.children(i) {
            match self.l(c).as_str() {
                "pPr" => {
                    ppr = Some(self.span(c, e).to_string());
                    for (k, ke) in self.children(c) {
                        let Some((_, a)) = name_of(&self.evs[k]) else { continue };
                        match self.l(k).as_str() {
                            "pStyle" => {
                                if let Some(v) = get_attr(a, "val") {
                                    pp.insert("s".into(), unescape(v).replace([';', '\t'], ""));
                                }
                            }
                            "jc" => {
                                let v = match get_attr(a, "val").unwrap_or("") {
                                    "center" => "c",
                                    "right" | "end" => "r",
                                    "both" | "distribute" => "j",
                                    _ => "l",
                                };
                                if v != "l" {
                                    pp.insert("a".into(), v.into());
                                }
                            }
                            // Line spacing as a multiple (`ls`), when the paragraph sets one.
                            "spacing" => {
                                if let Some(l) = get_attr(a, "line").and_then(|v| v.parse::<f64>().ok())
                                    && get_attr(a, "lineRule").is_none_or(|r| r == "auto")
                                {
                                    pp.insert("ls".into(), ((l / 240.0 * 100.0).round() / 100.0).to_string());
                                }
                                // Space before and after (px), when the paragraph sets them.
                                for (k, key) in [("before", "sb"), ("after", "sa")] {
                                    if let Some(v) = get_attr(a, k).and_then(|v| v.parse::<i64>().ok()) {
                                        pp.insert(key.into(), (v.max(0) / 15).to_string());
                                    }
                                }
                            }
                            // Indents (px): left, right and first line (negative: hanging).
                            "ind" => {
                                let px = |k: &str| get_attr(a, k).and_then(|v| v.parse::<i64>().ok()).map(|v| v / 15);
                                if let Some(v) = px("left").or_else(|| px("start")) {
                                    pp.insert("il".into(), v.to_string());
                                }
                                if let Some(v) = px("right").or_else(|| px("end")) {
                                    pp.insert("ir".into(), v.to_string());
                                }
                                if let Some(v) = px("hanging").map(|v| -v).or_else(|| px("firstLine")) {
                                    pp.insert("fi".into(), v.to_string());
                                }
                            }
                            // A drop cap: `d<lines>` in the text, `m<lines>` in the margin.
                            "framePr" => {
                                if let Some(kind) = get_attr(a, "dropCap").and_then(|v| match v {
                                    "drop" => Some('d'),
                                    "margin" => Some('m'),
                                    _ => None,
                                }) {
                                    let lines = get_attr(a, "lines").and_then(|v| v.parse::<u32>().ok()).unwrap_or(3).clamp(1, 10);
                                    pp.insert("dc".into(), format!("{kind}{lines}"));
                                }
                            }
                            // Borders: the sides drawn (`box` for all four).
                            "pBdr" => {
                                let mut sides = String::new();
                                for (q, _) in self.children(k) {
                                    if let Some((_, qa)) = name_of(&self.evs[q])
                                        && !matches!(get_attr(qa, "val").unwrap_or("nil"), "nil" | "none")
                                    {
                                        match self.l(q).as_str() {
                                            "top" => sides.push('t'),
                                            "bottom" => sides.push('b'),
                                            "left" => sides.push('l'),
                                            "right" => sides.push('r'),
                                            _ => {}
                                        }
                                    }
                                }
                                if !sides.is_empty() {
                                    let all = ['t', 'b', 'l', 'r'].iter().all(|c| sides.contains(*c));
                                    pp.insert("bd".into(), if all { "box".into() } else { sides.chars().filter(|c| matches!(c, 't' | 'b')).collect() });
                                }
                            }
                            "numPr" => {
                                let mut id = None;
                                let mut lvl = "0".to_string();
                                for (q, _) in self.children(k) {
                                    if let Some((_, qa)) = name_of(&self.evs[q]) {
                                        match self.l(q).as_str() {
                                            "numId" => id = get_attr(qa, "val").map(str::to_string),
                                            "ilvl" => lvl = get_attr(qa, "val").unwrap_or("0").to_string(),
                                            _ => {}
                                        }
                                    }
                                }
                                if let Some(id) = id.filter(|v| v != "0") {
                                    pp.insert("n".into(), format!("{id}:{lvl}"));
                                }
                            }
                            _ => {}
                        }
                        let _ = ke;
                    }
                }
                "r" => self.run(c, None, &mut runs),
                "hyperlink" => {
                    let (n, a) = name_of(&self.evs[c]).map(|(n, a)| (n.to_string(), a.clone())).unwrap_or_default();
                    self.out.links.push((tag(&n, &a, false), n));
                    let k = self.out.links.len() - 1;
                    for (rc, _) in self.children(c) {
                        if self.l(rc) == "r" {
                            self.run(rc, Some(k), &mut runs);
                        } else {
                            let xml = self.span(rc, self.end_of(rc)).to_string();
                            let enc = self.obj(xml, &format!("k=mark;h=k{k}"));
                            runs.push(enc);
                        }
                    }
                }
                "proofErr" => {}
                "ins" | "del" | "moveFrom" | "moveTo" | "customXml" | "smartTag" | "sdt" | "dir" | "bdo" => {
                    locked = true;
                }
                "fldSimple" => {
                    let label = self.all_text(c, e);
                    let xml = self.span(c, e).to_string();
                    let enc = self.obj(xml, &format!("k=fld;c={}", esc(&label).replace([';', RS, US], " ")));
                    runs.push(enc);
                }
                "oMath" | "oMathPara" => {
                    let xml = self.span(c, e).to_string();
                    let m = crate::mathlin::enc(&crate::mathlin::linear(&xml));
                    let enc = self.obj(xml, &format!("k=eq;m={m}"));
                    runs.push(enc);
                }
                l @ ("commentRangeStart" | "commentRangeEnd") => {
                    let id = name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "id")).unwrap_or("").replace([';', '='], "");
                    let xml = self.span(c, e).to_string();
                    let enc = self.obj(xml, &format!("k={};c={id}", if l == "commentRangeStart" { "cs" } else { "ce" }));
                    runs.push(enc);
                }
                _ => {
                    let xml = self.span(c, e).to_string();
                    let enc = self.obj(xml, "k=mark");
                    runs.push(enc);
                }
            }
        }
        if let Some(c) = cell {
            for (k, v) in props(c) {
                pp.insert(k, v);
            }
        }
        if locked {
            pp.insert("lk".into(), "1".into());
            // Shown with its tracked changes: inserted text `rv=i`, deleted `rv=d`.
            let mut parts: Vec<(String, String)> = Vec::new();
            self.rev_text(i, "", &mut parts);
            let mut merged: Vec<(String, String)> = Vec::new();
            for (m, t) in parts {
                match merged.last_mut() {
                    Some((lm, lt)) if *lm == m => lt.push_str(&t),
                    _ => merged.push((m, t)),
                }
            }
            runs = merged.iter().filter(|(_, t)| !t.is_empty()).map(|(m, t)| format!("{m}{US}{}", esc(t))).collect();
            if runs.is_empty() {
                runs.push(US.to_string());
            }
        }
        let line = format!("P\t{pid}\t{}\t{}", props_text(&pp, &PARA_KEYS), runs.join(&RS.to_string()));
        let open = name_of(&self.evs[i]).map(|(n, a)| tag(n, a, false)).unwrap_or_default();
        self.out.paras.insert(pid.clone(), ParaSrc { xml: self.span(i, end).to_string(), open, ppr, line: line.clone() });
        self.out.lines.push(line);
        pid
    }

    /// The text below an element with its tracked changes: `i` inserted,
    /// `d` deleted, `` neither.
    fn rev_text(&self, i: usize, mode: &str, out: &mut Vec<(String, String)>) {
        for (c, e) in self.children(i) {
            match self.l(c).as_str() {
                "t" | "delText" | "instrText" if matches!(self.evs[c].kind, EvKind::Open { .. }) => {
                    if self.l(c) != "instrText" {
                        out.push((mode.to_string(), self.text_of(c, e)));
                    }
                }
                "tab" => out.push((mode.to_string(), "\t".into())),
                "br" | "cr" => out.push((mode.to_string(), "\n".into())),
                l @ ("ins" | "moveTo" | "del" | "moveFrom") => {
                    // The change's id, so it can be accepted or rejected on its own.
                    let id = name_of(&self.evs[c]).and_then(|(_, a)| get_attr(a, "id")).unwrap_or("").replace([';', '=', RS, US], "");
                    let kind = if matches!(l, "ins" | "moveTo") { "i" } else { "d" };
                    self.rev_text(c, &format!("rv={kind};rx={id}"), out);
                }
                "pPr" | "rPr" | "fldChar" => {}
                _ => self.rev_text(c, mode, out),
            }
        }
    }

    fn opaque(&mut self, i: usize, end: usize, look: &str) -> String {
        self.next_b += 1;
        let bid = format!("b{}", self.next_b);
        let label: String = self.all_text(i, end).chars().take(120).collect();
        self.out.opaque.insert(bid.clone(), self.span(i, end).to_string());
        self.out.lines.push(format!("B\t{bid}\t{look}\t{}", esc(&label)));
        bid
    }

    /// A table: rows of cells of paragraphs. Anything else inside (nested
    /// tables, content controls) makes that cell, or the table, kept whole.
    fn table(&mut self, i: usize, end: usize) -> Body {
        let rows: Vec<(usize, usize)> = self.children(i);
        if rows.iter().any(|(r, _)| !matches!(self.l(*r).as_str(), "tblPr" | "tblGrid" | "tr")) || rows.iter().filter(|(r, _)| self.l(*r) == "tr").any(|(r, _)| self.children(*r).iter().any(|(c, _)| !matches!(self.l(*c).as_str(), "trPr" | "tblPrEx" | "tc"))) {
            return Body::Opaque(self.opaque(i, end, "k=table"));
        }
        self.next_t += 1;
        let tid = format!("t{}", self.next_t);
        let mut src = TableSrc { open: name_of(&self.evs[i]).map(|(n, a)| tag(n, a, false)).unwrap_or_default(), pre: String::new(), rows: Vec::new(), close: self.xml[self.evs[end].start..self.evs[end].end].to_string() };
        let mut ri = 0;
        for (r, re) in rows {
            if self.l(r) != "tr" {
                src.pre.push_str(self.span(r, re));
                continue;
            }
            let mut row = RowSrc { open: name_of(&self.evs[r]).map(|(n, a)| tag(n, a, false)).unwrap_or_default(), pre: String::new(), cells: Vec::new(), close: self.xml[self.evs[re].start..self.evs[re].end].to_string() };
            let mut ci = 0;
            for (c, ce) in self.children(r) {
                if self.l(c) != "tc" {
                    row.pre.push_str(self.span(c, ce));
                    continue;
                }
                let kids = self.children(c);
                let mut tcpr = String::new();
                let mut look = format!("t={tid}:{ri}:{ci}");
                for (k, ke) in &kids {
                    if self.l(*k) == "tcPr" {
                        tcpr = self.span(*k, *ke).to_string();
                        for (q, _) in self.children(*k) {
                            if let Some((_, a)) = name_of(&self.evs[q]) {
                                match self.l(q).as_str() {
                                    "gridSpan" => {
                                        if let Some(v) = get_attr(a, "val").filter(|v| *v != "1") {
                                            look.push_str(&format!(";cs={v}"));
                                        }
                                    }
                                    "vMerge" => look.push_str(&format!(";vm={}", if get_attr(a, "val") == Some("restart") { "r" } else { "c" })),
                                    "shd" => {
                                        if let Some(f) = get_attr(a, "fill").filter(|f| f.len() == 6 && f.bytes().all(|b| b.is_ascii_hexdigit())) {
                                            look.push_str(&format!(";sh={}", f.to_ascii_uppercase()));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                let cell = CellSrc { open: name_of(&self.evs[c]).map(|(n, a)| tag(n, a, false)).unwrap_or_default(), tcpr, close: self.xml[self.evs[ce].start..self.evs[ce].end].to_string() };
                if kids.iter().any(|(k, _)| !matches!(self.l(*k).as_str(), "tcPr" | "p")) {
                    // The cell's content is kept whole.
                    let inner_start = kids.iter().find(|(k, _)| self.l(*k) != "tcPr").map(|(k, _)| *k).unwrap_or(c);
                    let last = kids.last().map(|(_, e)| *e).unwrap_or(ce);
                    self.next_b += 1;
                    let bid = format!("b{}", self.next_b);
                    let label: String = self.all_text(c, ce).chars().take(120).collect();
                    self.out.opaque.insert(bid.clone(), self.xml[self.evs[inner_start].start..self.evs[last].end].to_string());
                    self.out.lines.push(format!("B\t{bid}\t{look};k=cell\t{}", esc(&label)));
                } else {
                    for (k, ke) in kids {
                        if self.l(k) == "p" {
                            self.para(k, ke, Some(&look));
                        }
                    }
                }
                row.cells.push(cell);
                ci += 1;
            }
            src.rows.push(row);
            ri += 1;
        }
        self.out.tables.insert(tid.clone(), src);
        Body::Table(tid)
    }
}

/// Resolved look of a style: (name, type, look).
fn styles_lines(styles: Option<&str>) -> Vec<String> {
    let Some(xml) = styles else { return Vec::new() };
    let Ok(evs) = events(xml) else { return Vec::new() };
    struct St {
        name: String,
        kind: String,
        based: Option<String>,
        look: BTreeMap<String, String>,
        default: bool,
    }
    let mut out: Vec<(String, St)> = Vec::new();
    let mut defaults: BTreeMap<String, String> = BTreeMap::new();
    let r = Reader { xml, evs, rels: HashMap::new(), out: empty_parsed(), next_p: 0, next_t: 0, next_b: 0 };
    // Paragraph and run settings of a pPr/rPr pair.
    let look_of = |r: &Reader, i: usize| -> BTreeMap<String, String> {
        let mut look = BTreeMap::new();
        for (c, _) in r.children(i) {
            match r.l(c).as_str() {
                "rPr" => look.extend(r.run_look(Some((c, r.end_of(c))))),
                "pPr" => {
                    for (k, _) in r.children(c) {
                        let Some((_, a)) = name_of(&r.evs[k]) else { continue };
                        match r.l(k).as_str() {
                            "jc" => {
                                let v = match get_attr(a, "val").unwrap_or("") {
                                    "center" => "c",
                                    "right" | "end" => "r",
                                    "both" | "distribute" => "j",
                                    _ => "l",
                                };
                                look.insert("a".into(), v.into());
                            }
                            "spacing" => {
                                if let Some(v) = get_attr(a, "before").and_then(|v| v.parse::<u32>().ok()) {
                                    look.insert("sb".into(), (v / 15).to_string());
                                }
                                if let Some(v) = get_attr(a, "after").and_then(|v| v.parse::<u32>().ok()) {
                                    look.insert("sa".into(), (v / 15).to_string());
                                }
                            }
                            "ind" => {
                                if let Some(v) = get_attr(a, "left").or(get_attr(a, "start")).and_then(|v| v.parse::<i64>().ok()) {
                                    look.insert("ind".into(), (v / 15).to_string());
                                }
                            }
                            "outlineLvl" => {
                                if let Some(v) = get_attr(a, "val").and_then(|v| v.parse::<u32>().ok()).filter(|v| *v < 9) {
                                    look.insert("h".into(), (v + 1).to_string());
                                }
                            }
                            "shd" => {
                                if let Some(f) = get_attr(a, "fill").and_then(hex6) {
                                    look.insert("bg".into(), f);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        look
    };
    let root_kids = r.evs.iter().position(|e| name_of(e).is_some_and(|(n, _)| local(n.as_bytes()) == "styles")).map(|i| r.children(i)).unwrap_or_default();
    for (i, _) in root_kids {
        match r.l(i).as_str() {
            "docDefaults" => {
                // rPrDefault/rPr and pPrDefault/pPr read like a style.
                for (k, _) in r.children(i) {
                    defaults.extend(look_of(&r, k));
                }
            }
            "style" => {
                let Some((_, a)) = name_of(&r.evs[i]) else { continue };
                let id = unescape(get_attr(a, "styleId").unwrap_or(""));
                let kind = get_attr(a, "type").unwrap_or("paragraph").to_string();
                if id.is_empty() || !(kind == "paragraph" || kind == "character") {
                    continue;
                }
                let mut name = id.clone();
                let mut based = None;
                for (k, _) in r.children(i) {
                    if let Some((_, ka)) = name_of(&r.evs[k]) {
                        match r.l(k).as_str() {
                            "name" => name = unescape(get_attr(ka, "val").unwrap_or("")),
                            "basedOn" => based = get_attr(ka, "val").map(unescape),
                            _ => {}
                        }
                    }
                }
                let mut look = look_of(&r, i);
                // Headings by name, when the style has no outline level.
                let lower = name.to_lowercase();
                if !look.contains_key("h")
                    && let Some(n) = lower.strip_prefix("heading ").or(lower.strip_prefix("überschrift ")).and_then(|n| n.trim().parse::<u32>().ok())
                {
                    look.insert("h".into(), n.to_string());
                }
                if lower == "title" || lower == "titel" {
                    look.insert("h".into(), "0".into());
                }
                let default = get_attr(a, "default").is_some_and(|v| v == "1" || v == "true");
                out.push((id, St { name, kind, based, look, default }));
            }
            _ => {}
        }
    }
    let index: HashMap<String, usize> = out.iter().enumerate().map(|(i, (id, _))| (id.clone(), i)).collect();
    let resolve = |id: &str| -> BTreeMap<String, String> {
        let mut chain = Vec::new();
        let mut cur = index.get(id).copied();
        while let Some(k) = cur {
            if chain.contains(&k) || chain.len() > 20 {
                break;
            }
            chain.push(k);
            cur = out[k].1.based.as_deref().and_then(|b| index.get(b).copied());
        }
        let mut look = defaults.clone();
        for k in chain.iter().rev() {
            for (key, v) in &out[*k].1.look {
                look.insert(key.clone(), v.clone());
            }
        }
        look
    };
    let mut lines = vec![format!("Y\t\t\tp\t{}", props_text(&defaults, &[]))];
    for (id, st) in &out {
        let mut look = resolve(id);
        if st.default && st.kind == "paragraph" {
            look.insert("def".into(), String::new());
        }
        lines.push(format!("Y\t{}\t{}\t{}\t{}", id.replace('\t', " "), esc(&st.name), if st.kind == "paragraph" { "p" } else { "c" }, props_text(&look, &[])));
    }
    lines
}

/// List levels: (list id, level, format, text, indent px).
fn numbering_lines(xml: Option<&str>) -> Vec<String> {
    let Some(xml) = xml else { return Vec::new() };
    let Ok(evs) = events(xml) else { return Vec::new() };
    let r = Reader { xml, evs, rels: HashMap::new(), out: empty_parsed(), next_p: 0, next_t: 0, next_b: 0 };
    let mut abs: HashMap<String, Vec<(String, String, String, String)>> = HashMap::new();
    let mut nums: Vec<(String, String)> = Vec::new();
    let root = r.evs.iter().position(|e| name_of(e).is_some_and(|(n, _)| local(n.as_bytes()) == "numbering"));
    for (i, _) in root.map(|i| r.children(i)).unwrap_or_default() {
        let Some((_, a)) = name_of(&r.evs[i]) else { continue };
        match r.l(i).as_str() {
            "abstractNum" => {
                let id = get_attr(a, "abstractNumId").unwrap_or("").to_string();
                let mut lv = Vec::new();
                for (k, _) in r.children(i) {
                    if r.l(k) != "lvl" {
                        continue;
                    }
                    let ilvl = name_of(&r.evs[k]).and_then(|(_, a)| get_attr(a, "ilvl")).unwrap_or("0").to_string();
                    let (mut fmt, mut text, mut ind) = ("decimal".to_string(), "%1.".to_string(), "0".to_string());
                    for (q, _) in r.children(k) {
                        let Some((_, qa)) = name_of(&r.evs[q]) else { continue };
                        match r.l(q).as_str() {
                            "numFmt" => fmt = get_attr(qa, "val").unwrap_or("decimal").to_string(),
                            "lvlText" => text = unescape(get_attr(qa, "val").unwrap_or("")),
                            "pPr" => {
                                for (z, _) in r.children(q) {
                                    if r.l(z) == "ind"
                                        && let Some((_, za)) = name_of(&r.evs[z])
                                        && let Some(v) = get_attr(za, "left").or(get_attr(za, "start")).and_then(|v| v.parse::<i64>().ok())
                                    {
                                        ind = (v / 15).to_string();
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    lv.push((ilvl, fmt, text, ind));
                }
                abs.insert(id, lv);
            }
            "num" => {
                let id = get_attr(a, "numId").unwrap_or("").to_string();
                let ab = r.children(i).iter().find(|(k, _)| r.l(*k) == "abstractNumId").and_then(|(k, _)| name_of(&r.evs[*k]).and_then(|(_, a)| get_attr(a, "val").map(str::to_string))).unwrap_or_default();
                nums.push((id, ab));
            }
            _ => {}
        }
    }
    let mut lines = Vec::new();
    for (id, ab) in nums {
        for (lvl, fmt, text, ind) in abs.get(&ab).cloned().unwrap_or_default() {
            lines.push(format!("N\t{id}\t{lvl}\t{fmt}\t{}\t{ind}", esc(&text)));
        }
    }
    lines
}

fn empty_parsed() -> Parsed {
    Parsed { lines: Vec::new(), body: Vec::new(), paras: HashMap::new(), runs: Vec::new(), objs: Vec::new(), links: Vec::new(), opaque: HashMap::new(), tables: HashMap::new(), head: String::new(), tail: String::new(), w: "w:".into(), sect: String::new(), comments: Vec::new(), comments_part: None, settings: None, hf: Vec::new(), footnotes: None, endnotes: None, bib: None }
}

/// Read a docx file into its parts and the text form.
pub(crate) fn parse(data: &[u8]) -> Result<Parsed> {
    let zip = Archive::open(data)?;
    let main = main_part(&zip)?;
    let xml = zip.text(&main)?.ok_or_else(|| anyhow!("no document"))?;
    let rels: HashMap<String, String> = zip
        .text(&crate::xlsxkeep::rels_path(&main))?
        .map(|r| rels_of(&r).into_iter().map(|(id, _, t)| (id, crate::sheetfile::part_path(&main, &t))).collect())
        .unwrap_or_default();
    let evs = events(&xml)?;
    let mut r = Reader { xml: &xml, evs, rels, out: empty_parsed(), next_p: 0, next_t: 0, next_b: 0 };
    let body = r.evs.iter().position(|e| name_of(e).is_some_and(|(n, _)| local(n.as_bytes()) == "body")).ok_or_else(|| anyhow!("no body"))?;
    let body_end = close_of(&r.evs, body);
    r.out.w = name_of(&r.evs[body]).map(|(n, _)| prefix_of(n.as_bytes())).unwrap_or_default();
    r.out.head = xml[..r.evs[body].end].to_string();
    r.out.tail = xml[r.evs[body_end].start..].to_string();
    let mut blocks = Vec::new();
    for (i, e) in r.children(body) {
        match r.l(i).as_str() {
            "p" => blocks.push(Body::Para(r.para(i, e, None))),
            "tbl" => blocks.push(r.table(i, e)),
            "sectPr" => r.out.sect = r.span(i, e).to_string(),
            "sdt" | "altChunk" | "customXml" => {
                let span = r.span(i, e);
                let look = if span.contains("\"Table of Contents\"") {
                    "k=toc"
                } else if span.contains("\"Bibliographies\"") {
                    "k=bib"
                } else if span.contains("<w:tag w:val=\"Index\"/>") {
                    "k=idx"
                } else if r.all_text(i, e).is_empty() {
                    "k=obj"
                } else {
                    "k=block"
                };
                blocks.push(Body::Opaque(r.opaque(i, e, look)));
            }
            _ => blocks.push(Body::Other(r.span(i, e).to_string())),
        }
    }
    r.out.body = blocks;
    let mut out = r.out;
    // Header lines: page, styles, lists.
    let mut head = vec!["D\t1".to_string()];
    if let Ok(se) = events(&out.sect) {
        // Page: width, left and right margin, height, top and bottom margin,
        // orientation (twips), columns.
        let (mut w, mut l, mut rt, mut h, mut tp, mut bt, mut orient, mut cols) = (11906u32, 1417u32, 1417u32, 16838u32, 1417u32, 1134u32, String::new(), 1u32);
        let mut ln = false;
        for e in &se {
            if let Some((n, a)) = name_of(e) {
                match local(n.as_bytes()).as_str() {
                    "pgSz" => {
                        w = get_attr(a, "w").and_then(|v| v.parse().ok()).unwrap_or(w);
                        h = get_attr(a, "h").and_then(|v| v.parse().ok()).unwrap_or(h);
                        orient = get_attr(a, "orient").filter(|o| *o == "landscape").unwrap_or("").to_string();
                    }
                    "cols" => cols = get_attr(a, "num").and_then(|v| v.parse().ok()).unwrap_or(1),
                    "lnNumType" => ln = get_attr(a, "countBy").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1) > 0,
                    "pgMar" => {
                        l = get_attr(a, "left").and_then(|v| v.parse().ok()).unwrap_or(l);
                        rt = get_attr(a, "right").and_then(|v| v.parse().ok()).unwrap_or(rt);
                        tp = get_attr(a, "top").and_then(|v| v.parse::<i64>().ok()).map(|v| v.unsigned_abs() as u32).unwrap_or(tp);
                        bt = get_attr(a, "bottom").and_then(|v| v.parse::<i64>().ok()).map(|v| v.unsigned_abs() as u32).unwrap_or(bt);
                    }
                    _ => {}
                }
            }
        }
        head.push(format!("G\t{w}\t{l}\t{rt}\t{h}\t{tp}\t{bt}\t{orient}\t{cols}{}", if ln { "\t1" } else { "" }));
    }
    let dir = main.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default();
    head.extend(styles_lines(zip.text(&format!("{dir}styles.xml"))?.as_deref()));
    head.extend(numbering_lines(zip.text(&format!("{dir}numbering.xml"))?.as_deref()));
    let doc_rels = zip.text(&crate::xlsxkeep::rels_path(&main))?.map(|r| rels_of(&r)).unwrap_or_default();
    let mut watermark = String::new();
    // The header and footer of the last section (the default ones): `R`
    // lines with their text and `e` when they can be edited here (only text,
    // tabs and page fields; none yet counts too).
    if let Ok(se) = events(&out.sect) {
        for (kind, tag_name) in [("h", "headerReference"), ("f", "footerReference")] {
            let refs: Vec<(String, String)> = se.iter().filter_map(name_of).filter(|(n, _)| local(n.as_bytes()) == tag_name).filter_map(|(_, a)| Some((get_attr(a, "type").unwrap_or("default").to_string(), get_attr(a, "id")?.to_string()))).collect();
            let found = refs.iter().find(|(t, _)| t == "default").or(refs.first()).and_then(|(_, rid)| doc_rels.iter().find(|(id, _, _)| id == rid).map(|(_, _, t)| crate::sheetfile::part_path(&main, t)));
            let line = match &found {
                Some(target) => {
                    let Some(hx) = zip.text(target)? else { continue };
                    if kind == "h" {
                        watermark = watermark_of(&hx);
                    }
                    let bare = without_watermark(&hx);
                    let simple = simple_part(&bare);
                    let text = if simple { part_text_fields(&bare) } else { part_text(&bare) };
                    let text = text.trim_end().to_string();
                    out.hf.push(HfSrc { kind: kind.into(), path: Some(target.clone()), text: text.clone(), xml: hx, editable: simple });
                    format!("R\t{kind}\t{}{}", esc(&text), if simple { "\te" } else { "" })
                }
                None => {
                    out.hf.push(HfSrc { kind: kind.into(), path: None, text: String::new(), xml: String::new(), editable: true });
                    format!("R\t{kind}\t\te")
                }
            };
            head.push(line);
        }
    }
    // Page colour and watermark.
    let page_colour = background_of(&out.head);
    if !page_colour.is_empty() || !watermark.is_empty() {
        head.push(format!("V\t{page_colour}\t{}", esc(&watermark)));
    }
    let part_of = |kind: &str| doc_rels.iter().find(|(_, ty, _)| ty.ends_with(kind)).map(|(_, _, t)| crate::sheetfile::part_path(&main, t));
    // Sources of the bibliography: `C` lines (see `docxbib`).
    for (_, _, t) in doc_rels.iter().filter(|(_, ty, _)| ty.ends_with("/customXml")) {
        let path = crate::sheetfile::part_path(&main, t);
        if out.bib.is_none()
            && let Some(xml) = zip.text(&path)?
            && let Some(sources) = crate::docxbib::read(&xml)
        {
            head.extend(sources.iter().map(|s| s.line()));
            out.bib = Some((path, sources));
        }
    }
    if let Some(path) = part_of("/comments")
        && let Some(xml) = zip.text(&path)?
    {
        let ext_path = part_of("/commentsExtended");
        let ext = match &ext_path {
            Some(p) => zip.text(p)?,
            None => None,
        };
        let (comments, open, w) = read_comments(&xml, ext.as_deref())?;
        head.extend(comments.iter().map(|c| c.line.clone()));
        out.comments = comments;
        out.comments_part = Some(CommentsPart { path, open, w, ext: ext_path });
    }
    if let Some(path) = part_of("/settings")
        && let Some(xml) = zip.text(&path)?
    {
        // `T on`: new changes are recorded as tracked changes.
        if tracks(&xml) {
            head.push("T\ton".into());
        }
        // `Z on`: words are hyphenated automatically.
        if setting_on(&xml, "autoHyphenation") {
            head.push("Z\ton".into());
        }
        out.settings = Some((path, xml));
    }
    // Footnotes: `F <tab> id <tab> text` (those of the file are read only).
    if let Some(path) = part_of("/footnotes")
        && let Some(xml) = zip.text(&path)?
    {
        head.extend(read_notes(&xml, "footnote").into_iter().map(|(id, t)| format!("F\t{id}\t{}", esc(&t))));
        out.footnotes = Some((path, xml));
    }
    // Endnotes: `E <tab> id <tab> text`, the same way.
    if let Some(path) = part_of("/endnotes")
        && let Some(xml) = zip.text(&path)?
    {
        head.extend(read_notes(&xml, "endnote").into_iter().map(|(id, t)| format!("E\t{id}\t{}", esc(&t))));
        out.endnotes = Some((path, xml));
    }
    head.append(&mut out.lines);
    out.lines = head;
    Ok(out)
}

/// The notes of a footnotes or endnotes part (not the separators): id and text.
fn read_notes(xml: &str, kind: &str) -> Vec<(String, String)> {
    let Ok(evs) = events(xml) else { return Vec::new() };
    let mut out = Vec::new();
    for (k, e) in evs.iter().enumerate() {
        let Some((n, a)) = name_of(e) else { continue };
        if local(n.as_bytes()) != kind || !matches!(e.kind, EvKind::Open { .. }) || get_attr(a, "type").is_some_and(|t| t != "normal") {
            continue;
        }
        let Some(id) = get_attr(a, "id") else { continue };
        let c = close_of(&evs, k);
        out.push((id.to_string(), part_text(&xml[e.start..evs[c].end]).trim().to_string()));
    }
    out
}

/// A footnotes (or endnotes) part with new notes (made when the file has none).
fn with_notes(xml: Option<&str>, notes: &[(String, String)], kind: &str) -> Option<String> {
    let note = |w: &str, id: &str, t: &str| {
        let x = t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        format!("<{w}{kind} {w}id=\"{id}\"><{w}p><{w}r><{w}rPr><{w}vertAlign {w}val=\"superscript\"/></{w}rPr><{w}{kind}Ref/></{w}r><{w}r><{w}t xml:space=\"preserve\"> {x}</{w}t></{w}r></{w}p></{w}{kind}>")
    };
    match xml {
        Some(xml) => {
            let at = xml.rfind("</")?;
            let w = prefix_of(xml[at + 2..].trim_end_matches(['>', ' ', '\n', '\r']).as_bytes());
            let mut out = xml.to_string();
            out.insert_str(at, &notes.iter().map(|(id, t)| note(&w, id, t)).collect::<String>());
            Some(out)
        }
        None => Some(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:{kind}s xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:{kind} w:type=\"separator\" w:id=\"-1\"><w:p><w:r><w:separator/></w:r></w:p></w:{kind}><w:{kind} w:type=\"continuationSeparator\" w:id=\"0\"><w:p><w:r><w:continuationSeparator/></w:r></w:p></w:{kind}>{}</w:{kind}s>",
            notes.iter().map(|(id, t)| note("w:", id, t)).collect::<String>()
        )),
    }
}

/// The last section's settings with the page of a `G` line.
fn with_page(sect: &str, w: &str, g: &str) -> String {
    let f: Vec<&str> = g.split('\t').collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u32>().ok()).filter(|v| *v >= 100 && *v <= 50_000);
    let cols = f.get(8).and_then(|v| v.parse::<u32>().ok()).filter(|n| (1..=4).contains(n));
    let Ok(evs) = events(sect) else { return sect.to_string() };
    let mut out = String::new();
    let mut last = 0;
    let mut seen = (false, false, false);
    let mut skip_to: Option<usize> = None;
    for (k, e) in evs.iter().enumerate() {
        if skip_to.is_some_and(|s| k <= s) {
            continue;
        }
        let Some((n, a)) = name_of(e) else { continue };
        let l = local(n.as_bytes());
        if l == "cols" {
            seen.2 = true;
            let was = get_attr(a, "num").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
            let Some(c) = cols.filter(|c| *c != was) else { continue };
            // Equal columns replace the element (and any column widths in it).
            let end = match e.kind {
                EvKind::Open { .. } => evs.iter().enumerate().skip(k + 1).find(|(_, x)| matches!(&x.kind, EvKind::Close { name } if name == n)).map(|(ki, x)| (ki, x.end)),
                _ => Some((k, e.end)),
            };
            let Some((ki, end)) = end else { continue };
            let space = get_attr(a, "space").unwrap_or("708");
            out.push_str(&sect[last..e.start]);
            out.push_str(&format!("<{w}cols {w}space=\"{space}\" {w}num=\"{c}\"/>"));
            last = end;
            skip_to = Some(ki);
            continue;
        }
        if l != "pgSz" && l != "pgMar" {
            continue;
        }
        let mut attrs = a.clone();
        // A missing value keeps the file's; only orientation is cleared.
        let set = |attrs: &mut Attrs, k: &str, v: Option<String>| {
            if v.is_none() && k != "orient" {
                return;
            }
            attrs.retain(|(x, _)| local(x.as_bytes()) != k);
            if let Some(v) = v {
                attrs.push((format!("{w}{k}"), v));
            }
        };
        if l == "pgSz" {
            seen.0 = true;
            set(&mut attrs, "w", num(1).map(|v| v.to_string()));
            set(&mut attrs, "h", num(4).map(|v| v.to_string()));
            set(&mut attrs, "orient", f.get(7).filter(|o| **o == "landscape").map(|o| o.to_string()));
        } else {
            seen.1 = true;
            set(&mut attrs, "left", num(2).map(|v| v.to_string()));
            set(&mut attrs, "right", num(3).map(|v| v.to_string()));
            set(&mut attrs, "top", num(5).map(|v| v.to_string()));
            set(&mut attrs, "bottom", num(6).map(|v| v.to_string()));
        }
        out.push_str(&sect[last..e.start]);
        out.push_str(&tag(n, &attrs, matches!(e.kind, EvKind::Empty { .. })));
        last = e.end;
    }
    out.push_str(&sect[last..]);
    // A section without them gets them, where the schema puts them.
    let mut add_page = String::new();
    if !seen.0 && let (Some(pw), Some(ph)) = (num(1), num(4)) {
        add_page.push_str(&format!("<{w}pgSz {w}w=\"{pw}\" {w}h=\"{ph}\"{}/>", if f.get(7) == Some(&"landscape") { format!(" {w}orient=\"landscape\"") } else { String::new() }));
    }
    if !seen.1 && let (Some(l), Some(r), Some(t), Some(b)) = (num(2), num(3), num(5), num(6)) {
        add_page.push_str(&format!("<{w}pgMar {w}top=\"{t}\" {w}right=\"{r}\" {w}bottom=\"{b}\" {w}left=\"{l}\" {w}header=\"708\" {w}footer=\"708\" {w}gutter=\"0\"/>"));
    }
    const AFTER_COLS: [&str; 10] = ["formProt", "vAlign", "noEndnote", "titlePg", "textDirection", "bidi", "rtlGutter", "docGrid", "printerSettings", "sectPrChange"];
    if !add_page.is_empty() {
        let after: Vec<&str> = ["paperSrc", "pgBorders", "lnNumType", "pgNumType", "cols"].into_iter().chain(AFTER_COLS).collect();
        out = insert_in_sect(&out, &after, &add_page);
    }
    if !seen.2 && let Some(c) = cols.filter(|c| *c > 1) {
        out = insert_in_sect(&out, &AFTER_COLS, &format!("<{w}cols {w}space=\"708\" {w}num=\"{c}\"/>"));
    }
    // Line numbers: on (every line, counting through the document) or off.
    let ln_was = events(&out).is_ok_and(|evs| evs.iter().filter_map(name_of).any(|(n, _)| local(n.as_bytes()) == "lnNumType"));
    let ln_now = f.get(9) == Some(&"1");
    if ln_was != ln_now {
        out = strip_tag(&out, "lnNumType");
        if ln_now {
            let after: Vec<&str> = ["pgNumType", "cols"].into_iter().chain(AFTER_COLS).collect();
            out = insert_in_sect(&out, &after, &format!("<{w}lnNumType {w}countBy=\"1\" {w}restart=\"continuous\"/>"));
        }
    }
    out
}

/// The page colour the document part sets (`w:background`), as RRGGBB.
fn background_of(head: &str) -> String {
    let Ok(evs) = events(head) else { return String::new() };
    evs.iter().filter_map(name_of).find(|(n, _)| local(n.as_bytes()) == "background").and_then(|(_, a)| get_attr(a, "color")).filter(|c| c.len() == 6 && c.chars().all(|ch| ch.is_ascii_hexdigit())).map(|c| c.to_ascii_uppercase()).unwrap_or_default()
}

/// The document part's start with the page colour set (or removed).
fn with_background(head: &str, w: &str, colour: &str) -> String {
    let mut out = strip_tag(head, "background");
    if colour.len() == 6 && colour.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(evs) = events(&out)
        && let Some(root) = evs.iter().find(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "document"))
    {
        let at = root.end;
        out.insert_str(at, &format!("<{w}background {w}color=\"{}\"/>", colour.to_ascii_uppercase()));
    }
    out
}

/// Settings that show the page colour (Word hides it without this).
fn with_display_background(xml: &str) -> String {
    if xml.contains("displayBackgroundShape") {
        return xml.to_string();
    }
    let Ok(evs) = events(xml) else { return xml.to_string() };
    let w = evs.iter().filter_map(name_of).find(|(n, _)| local(n.as_bytes()) == "settings").map(|(n, _)| n.split_once(':').map(|(p, _)| format!("{p}:")).unwrap_or_default()).unwrap_or_else(|| "w:".into());
    // After the elements the schema puts first; else right after the start tag.
    let first = ["writeProtection", "view", "zoom", "removePersonalInformation", "removeDateAndTime", "doNotDisplayPageBoundaries"];
    let mut at = evs.iter().find(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "settings")).map(|e| e.end);
    for (k, e) in evs.iter().enumerate() {
        if let Some((n, _)) = name_of(e)
            && first.contains(&local(n.as_bytes()).as_str())
            && matches!(e.kind, EvKind::Open { .. } | EvKind::Empty { .. })
        {
            let c = if matches!(e.kind, EvKind::Open { .. }) { close_of(&evs, k) } else { k };
            at = Some(evs[c].end);
        }
    }
    let mut out = xml.to_string();
    if let Some(at) = at {
        out.insert_str(at, &format!("<{w}displayBackgroundShape/>"));
    }
    out
}

/// The text of a header's watermark (a text shape behind the page).
fn watermark_of(xml: &str) -> String {
    let Ok(evs) = events(xml) else { return String::new() };
    evs.iter().filter_map(name_of).find(|(n, a)| local(n.as_bytes()) == "textpath" && get_attr(a, "string").is_some()).and_then(|(_, a)| get_attr(a, "string")).map(unescape).unwrap_or_default()
}

/// A header without its watermark runs.
fn without_watermark(xml: &str) -> String {
    let Ok(evs) = events(xml) else { return xml.to_string() };
    let mut gone: Vec<(usize, usize)> = Vec::new();
    let mut k = 0;
    while k < evs.len() {
        if let EvKind::Open { name, .. } = &evs[k].kind
            && local(name.as_bytes()) == "r"
        {
            let c = close_of(&evs, k);
            let span = &xml[evs[k].start..evs[c].end];
            if span.contains("textpath") || span.contains("PowerPlusWaterMark") {
                gone.push((evs[k].start, evs[c].end));
            }
            k = c + 1;
            continue;
        }
        k += 1;
    }
    let mut out = xml.to_string();
    for (a, b) in gone.into_iter().rev() {
        out.replace_range(a..b, "");
    }
    out
}

/// A header with `text` as its watermark (diagonal, light grey, behind the
/// text), replacing any it had; none when `text` is empty.
fn with_watermark(xml: &str, text: &str) -> String {
    let mut out = without_watermark(xml);
    if text.trim().is_empty() {
        return out;
    }
    let Ok(evs) = events(&out) else { return out };
    let Some(root) = evs.iter().find(|e| matches!(&e.kind, EvKind::Open { name, .. } if matches!(local(name.as_bytes()).as_str(), "hdr" | "ftr"))) else { return out };
    let EvKind::Open { name, .. } = &root.kind else { return out };
    let w = name.split_once(':').map(|(p, _)| format!("{p}:")).unwrap_or_default();
    let root_tag = out[root.start..root.end].to_string();
    let first_p = evs.iter().enumerate().find(|(_, e)| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "p"));
    let at = match first_p {
        Some((k, e)) => {
            // After the paragraph's settings, if it has any.
            let ppr = evs.get(k + 1).filter(|n| name_of(n).is_some_and(|(n, _)| local(n.as_bytes()) == "pPr"));
            match ppr {
                Some(pe) if matches!(pe.kind, EvKind::Open { .. }) => evs[close_of(&evs, k + 1)].end,
                Some(pe) => pe.end,
                None => e.end,
            }
        }
        None => out.rfind("</").unwrap_or(out.len()),
    };
    let t = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let shape = format!(
        "<{w}r><{w}rPr><{w}noProof/></{w}rPr><{w}pict><v:shapetype id=\"_x0000_t136\" coordsize=\"21600,21600\" o:spt=\"136\" adj=\"10800\" path=\"m@7,l@8,m@5,21600l@6,21600e\"><v:formulas><v:f eqn=\"sum #0 0 10800\"/><v:f eqn=\"prod #0 2 1\"/><v:f eqn=\"sum 21600 0 @1\"/><v:f eqn=\"sum 0 0 @2\"/><v:f eqn=\"sum 21600 0 @3\"/><v:f eqn=\"if @0 @3 0\"/><v:f eqn=\"if @0 21600 @1\"/><v:f eqn=\"if @0 0 @2\"/><v:f eqn=\"if @0 @4 21600\"/><v:f eqn=\"mid @5 @6\"/><v:f eqn=\"mid @8 @5\"/><v:f eqn=\"mid @7 @8\"/><v:f eqn=\"mid @6 @7\"/><v:f eqn=\"sum @6 0 @5\"/></v:formulas><v:path textpathok=\"t\" o:connecttype=\"custom\" o:connectlocs=\"@9,0;@10,10800;@11,21600;@12,10800\" o:connectangles=\"270,180,90,0\"/><v:textpath on=\"t\" fitshape=\"t\"/><v:handles><v:h position=\"#0,bottomRight\" xrange=\"6629,14971\"/></v:handles><o:lock v:ext=\"edit\" text=\"t\" shapetype=\"t\"/></v:shapetype><v:shape id=\"PowerPlusWaterMarkObject1\" o:spid=\"_x0000_s2049\" type=\"#_x0000_t136\" style=\"position:absolute;margin-left:0;margin-top:0;width:440pt;height:110pt;rotation:315;z-index:-251657216;mso-position-horizontal:center;mso-position-horizontal-relative:margin;mso-position-vertical:center;mso-position-vertical-relative:margin\" o:allowincell=\"f\" fillcolor=\"silver\" stroked=\"f\"><v:fill opacity=\".5\"/><v:textpath style=\"font-family:&quot;Calibri&quot;;font-size:1pt\" string=\"{t}\"/></v:shape></{w}pict></{w}r>"
    );
    out.insert_str(at, &if first_p.is_some() { shape } else { format!("<{w}p>{shape}</{w}p>") });
    // The VML namespaces on the root, when it lacks them.
    let mut tag2 = root_tag.clone();
    for (p, ns) in [("v", "urn:schemas-microsoft-com:vml"), ("o", "urn:schemas-microsoft-com:office:office")] {
        if !tag2.contains(&format!("xmlns:{p}=")) {
            let close = tag2.rfind('>').unwrap_or(tag2.len());
            tag2.insert_str(close, &format!(" xmlns:{p}=\"{ns}\""));
        }
    }
    if tag2 != root_tag {
        out.replace_range(root.start..root.end, &tag2);
    }
    out
}

/// A section's settings with `add` before the first child named in `after`
/// (or at the end).
fn insert_in_sect(sect: &str, after: &[&str], add: &str) -> String {
    let Ok(evs) = events(sect) else { return sect.to_string() };
    let at = evs
        .iter()
        .skip(1)
        .find(|e| matches!(e.kind, EvKind::Open { .. } | EvKind::Empty { .. }) && name_of(e).is_some_and(|(n, _)| after.contains(&local(n.as_bytes()).as_str())))
        .map(|e| e.start)
        .or_else(|| sect.rfind("</"));
    let mut out = sect.to_string();
    if let Some(at) = at {
        out.insert_str(at, add);
    }
    out
}

/// Whether the settings ask for changes to be tracked.
fn tracks(settings: &str) -> bool {
    setting_on(settings, "trackRevisions")
}

/// Whether an on/off element of the settings is there and on.
fn setting_on(settings: &str, name: &str) -> bool {
    events(settings).is_ok_and(|evs| evs.iter().filter_map(name_of).any(|(n, a)| local(n.as_bytes()) == name && !matches!(get_attr(a, "val"), Some("false" | "0" | "off"))))
}

/// Settings elements that come after `trackRevisions` (schema order).
/// (`autoHyphenation` goes in the same list, after the ones before it.)
const AFTER_TRACK: [&str; 24] = ["doNotTrackMoves", "doNotTrackFormatting", "documentProtection", "autoFormatOverride", "styleLockTheme", "styleLockQFSet", "defaultTabStop", "autoHyphenation", "consecutiveHyphenLimit", "hyphenationZone", "doNotHyphenateCaps", "showEnvelope", "summaryLength", "clickAndTypeStyle", "defaultTableStyle", "evenAndOddHeaders", "characterSpacingControl", "hdrShapeDefaults", "footnotePr", "endnotePr", "compat", "rsids", "themeFontLang", "clrSchemeMapping"];

/// The settings with tracking turned on or off.
fn set_tracking(xml: &str, on: bool) -> String {
    set_setting(xml, "trackRevisions", on)
}

/// The settings with an on/off element added or taken away, in schema order.
fn set_setting(xml: &str, name: &str, on: bool) -> String {
    let w = events(xml).ok().and_then(|evs| evs.iter().filter_map(name_of).find(|(n, _)| local(n.as_bytes()) == "settings").map(|(n, _)| n.split_once(':').map(|(p, _)| format!("{p}:")).unwrap_or_default())).unwrap_or_else(|| "w:".into());
    let without = strip_tag(xml, name);
    if !on {
        return without;
    }
    let el = format!("<{w}{name}/>");
    let Some(open_end) = without.find(&format!("<{w}settings")).and_then(|i| without[i..].find('>').map(|j| i + j + 1)) else { return without };
    let after = AFTER_TRACK.iter().skip_while(|n| name != "trackRevisions" && **n != name).skip(usize::from(name != "trackRevisions"));
    let at = after.filter_map(|n| without[open_end..].find(&format!("<{w}{n}")).map(|i| open_end + i)).min().or_else(|| without.rfind(&format!("</{w}settings>"))).unwrap_or(open_end);
    format!("{}{el}{}", &without[..at], &without[at..])
}

/// A header or footer as read: kind (`h`, `f`), part (none when the
/// document has none), its text and XML, and whether it can be edited.
pub(crate) struct HfSrc {
    kind: String,
    path: Option<String>,
    text: String,
    xml: String,
    editable: bool,
}

/// Whether a header or footer holds only paragraphs of text, tabs, breaks
/// and fields (so writing it from its text loses nothing that matters).
fn simple_part(xml: &str) -> bool {
    let Ok(evs) = events(xml) else { return false };
    if evs.iter().filter_map(name_of).any(|(n, _)| matches!(local(n.as_bytes()).as_str(), "drawing" | "pict" | "object" | "tbl" | "sdt" | "txbxContent" | "AlternateContent" | "hyperlink" | "ins" | "del")) {
        return false;
    }
    // Only page fields: others (dates, file names, …) would become fixed text.
    let page_field = |i: &str| matches!(i.split_whitespace().next().unwrap_or("").to_ascii_uppercase().as_str(), "PAGE" | "NUMPAGES" | "SECTIONPAGES");
    for (k, e) in evs.iter().enumerate() {
        let Some((n, a)) = name_of(e) else { continue };
        match local(n.as_bytes()).as_str() {
            "fldSimple" if !page_field(&get_attr(a, "instr").map(unescape).unwrap_or_default()) => return false,
            "instrText" if matches!(e.kind, EvKind::Open { .. }) => {
                let c = close_of(&evs, k);
                if !page_field(&unescape(&xml[e.end..evs[c].start])) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// The text of a simple header or footer with page fields as `{PAGE}` and
/// `{NUMPAGES}`.
fn part_text_fields(xml: &str) -> String {
    let Ok(evs) = events(xml) else { return String::new() };
    let mut paras: Vec<String> = Vec::new();
    // Inside a complex field: before its result (`instr`) or in it.
    let mut instr = String::new();
    let mut depth = 0usize;
    let mut in_result = false;
    let mut k = 0;
    let token = |i: &str| -> Option<&'static str> {
        let w = i.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
        match w.as_str() {
            "PAGE" => Some("{PAGE}"),
            "NUMPAGES" | "SECTIONPAGES" => Some("{NUMPAGES}"),
            _ => None,
        }
    };
    while k < evs.len() {
        if let Some((n, a)) = name_of(&evs[k]) {
            match local(n.as_bytes()).as_str() {
                "p" if matches!(evs[k].kind, EvKind::Open { .. } | EvKind::Empty { .. }) => paras.push(String::new()),
                "fldSimple" => {
                    let i = get_attr(a, "instr").map(unescape).unwrap_or_default();
                    if let Some(tk) = token(&i) && let Some(p) = paras.last_mut() {
                        p.push_str(tk);
                        if matches!(evs[k].kind, EvKind::Open { .. }) {
                            k = close_of(&evs, k);
                        }
                    }
                }
                "fldChar" => match get_attr(a, "fldCharType") {
                    Some("begin") => {
                        depth += 1;
                        instr.clear();
                        in_result = false;
                    }
                    Some("separate") => {
                        in_result = true;
                        if let Some(tk) = token(&instr) && let Some(p) = paras.last_mut() {
                            p.push_str(tk);
                        }
                    }
                    Some("end") => {
                        depth = depth.saturating_sub(1);
                        in_result = false;
                    }
                    _ => {}
                },
                "instrText" if matches!(evs[k].kind, EvKind::Open { .. }) => {
                    let c = close_of(&evs, k);
                    instr.push_str(&unescape(&xml[evs[k].end..evs[c].start]));
                    k = c;
                }
                "t" if matches!(evs[k].kind, EvKind::Open { .. }) => {
                    let c = close_of(&evs, k);
                    // A page field's shown number is the token already.
                    let skip = depth > 0 && in_result && token(&instr).is_some();
                    if !skip && let Some(p) = paras.last_mut() {
                        p.push_str(&unescape(&xml[evs[k].end..evs[c].start]));
                    }
                    k = c;
                }
                "tab" => {
                    if let Some(p) = paras.last_mut() {
                        p.push('\t');
                    }
                }
                _ => {}
            }
        }
        k += 1;
    }
    paras.join("\n")
}

/// A header or footer part written from its text: each line a paragraph
/// with the settings of the part's first paragraph and run, `{PAGE}` and
/// `{NUMPAGES}` as fields.
fn hf_xml(kind: &str, old: &str, text: &str) -> String {
    let w = "w:";
    let (open, ppr, rpr) = match events(old) {
        Ok(evs) if !old.is_empty() => {
            let root = evs.iter().find(|e| matches!(&e.kind, EvKind::Open { name, .. } if matches!(local(name.as_bytes()).as_str(), "hdr" | "ftr")));
            let open = root.map(|e| old[e.start..e.end].to_string());
            let span = |l: &str| evs.iter().position(|e| name_of(e).is_some_and(|(n, _)| local(n.as_bytes()) == l)).map(|i| { let c = if matches!(evs[i].kind, EvKind::Open { .. }) { close_of(&evs, i) } else { i }; old[evs[i].start..evs[c].end].to_string() });
            (open, span("pPr").unwrap_or_default(), span("rPr").unwrap_or_default())
        }
        _ => (None, String::new(), String::new()),
    };
    let root = if kind == "h" { "hdr" } else { "ftr" };
    let open = open.filter(|o| o.contains("xmlns:w=")).unwrap_or_else(|| format!("<w:{root} xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">"));
    let close = format!("</{}>", open.trim_start_matches('<').split([' ', '>']).next().unwrap_or("w:hdr"));
    // The paragraph style of a new one.
    let ppr = if ppr.is_empty() && old.is_empty() { format!("<{w}pPr><{w}pStyle {w}val=\"{}\"/></{w}pPr>", if kind == "h" { "Header" } else { "Footer" }) } else { ppr };
    let mut body = String::new();
    for line in text.split('\n') {
        body.push_str(&format!("<{w}p>{ppr}"));
        let mut rest = line;
        while !rest.is_empty() {
            let next = [("{PAGE}", "PAGE"), ("{NUMPAGES}", "NUMPAGES")].iter().filter_map(|(tk, f)| rest.find(tk).map(|i| (i, *tk, *f))).min_by_key(|x| x.0);
            let (plain, field) = match next {
                Some((i, tk, f)) => (&rest[..i], Some((tk, f))),
                None => (rest, None),
            };
            for (j, part) in plain.split('\t').enumerate() {
                if j > 0 {
                    body.push_str(&format!("<{w}r>{rpr}<{w}tab/></{w}r>"));
                }
                if !part.is_empty() {
                    body.push_str(&format!("<{w}r>{rpr}<{w}t xml:space=\"preserve\">{}</{w}t></{w}r>", x(part)));
                }
            }
            match field {
                Some((tk, f)) => {
                    body.push_str(&format!("<{w}fldSimple {w}instr=\" {f} \"><{w}r>{rpr}<{w}t>1</{w}t></{w}r></{w}fldSimple>"));
                    rest = &rest[plain.len() + tk.len()..];
                }
                None => rest = "",
            }
        }
        body.push_str(&format!("</{w}p>"));
    }
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n{open}{body}{close}")
}

/// The text of a header or footer part, paragraph by paragraph (fields as
/// their last shown result).
fn part_text(xml: &str) -> String {
    let Ok(evs) = events(xml) else { return String::new() };
    let mut paras: Vec<String> = Vec::new();
    let mut k = 0;
    while k < evs.len() {
        if let Some((n, _)) = name_of(&evs[k]) {
            match local(n.as_bytes()).as_str() {
                "p" => paras.push(String::new()),
                "t" if matches!(evs[k].kind, EvKind::Open { .. }) => {
                    let c = close_of(&evs, k);
                    if let Some(p) = paras.last_mut() {
                        p.push_str(&unescape(&xml[evs[k].end..evs[c].start]));
                    }
                    k = c;
                }
                "tab" => {
                    if let Some(p) = paras.last_mut() {
                        p.push('\t');
                    }
                }
                _ => {}
            }
        }
        k += 1;
    }
    paras.join("\n")
}

/// The comments of a comments part (with replies and done marks from the
/// extended part): the comments, the root start tag and the `w:` prefix.
fn read_comments(xml: &str, ext: Option<&str>) -> Result<(Vec<CommentSrc>, String, String)> {
    let evs = events(xml)?;
    // paraId → (parent paraId, done) from the extended part.
    let mut extra: HashMap<String, (Option<String>, bool)> = HashMap::new();
    if let Some(ext) = ext {
        for e in events(ext)? {
            if let Some((n, a)) = name_of(&e)
                && local(n.as_bytes()) == "commentEx"
                && let Some(pid) = get_attr(a, "paraId")
            {
                extra.insert(pid.to_string(), (get_attr(a, "paraIdParent").map(str::to_string), get_attr(a, "done").is_some_and(|d| d == "1" || d == "true")));
            }
        }
    }
    let root = evs.iter().position(|e| name_of(e).is_some_and(|(n, _)| local(n.as_bytes()) == "comments")).ok_or_else(|| anyhow!("no comments"))?;
    let (rn, ra) = name_of(&evs[root]).ok_or_else(|| anyhow!("no comments"))?;
    let w = prefix_of(rn.as_bytes());
    let open = tag(rn, ra, false);
    let end = close_of(&evs, root);
    let mut raw: Vec<(String, String, String, String, Option<String>, String)> = Vec::new();
    let mut k = root + 1;
    while k < end {
        let Some((n, a)) = name_of(&evs[k]) else {
            k += 1;
            continue;
        };
        let e = if matches!(evs[k].kind, EvKind::Open { .. }) { close_of(&evs, k) } else { k };
        if local(n.as_bytes()) == "comment" {
            let id = get_attr(a, "id").unwrap_or("").to_string();
            let author = unescape(get_attr(a, "author").unwrap_or(""));
            let date = unescape(get_attr(a, "date").unwrap_or(""));
            // The text: paragraph by paragraph; the last paragraph's paraId names it.
            let mut paras: Vec<String> = Vec::new();
            let mut para_id = None;
            let mut q = k + 1;
            while q < e {
                if let Some((qn, qa)) = name_of(&evs[q]) {
                    match local(qn.as_bytes()).as_str() {
                        "p" => {
                            paras.push(String::new());
                            para_id = get_attr(qa, "paraId").map(str::to_string);
                        }
                        "t" if matches!(evs[q].kind, EvKind::Open { .. }) => {
                            let c = close_of(&evs, q);
                            if let Some(p) = paras.last_mut() {
                                p.push_str(&unescape(&xml[evs[q].end..evs[c].start]));
                            }
                            q = c;
                        }
                        "tab" => {
                            if let Some(p) = paras.last_mut() {
                                p.push('\t');
                            }
                        }
                        "br" | "cr" => {
                            if let Some(p) = paras.last_mut() {
                                p.push('\n');
                            }
                        }
                        _ => {}
                    }
                }
                q += 1;
            }
            raw.push((id, author, date, paras.join("\n"), para_id, xml[evs[k].start..evs[e].end].to_string()));
        }
        k = e + 1;
    }
    let by_para: HashMap<String, String> = raw.iter().filter_map(|r| Some((r.4.clone()?, r.0.clone()))).collect();
    let field = |s: &str| esc(s).replace(['\t'], " ");
    let out = raw
        .into_iter()
        .map(|(id, author, date, text, para_id, xml)| {
            let (parent, done) = para_id.as_ref().and_then(|p| extra.get(p)).cloned().unwrap_or((None, false));
            let parent = parent.and_then(|p| by_para.get(&p).cloned()).unwrap_or_default();
            let line = format!("K\t{}\t{}\t{}\t{}\t{}\t{}", field(&id), field(&author), field(&date), field(&parent), if done { "1" } else { "" }, esc(&text));
            CommentSrc { id, xml, line, para_id }
        })
        .collect();
    Ok((out, open, w))
}

/// Tracked changes of a Word file accepted (or rejected): inserted text
/// stays (goes), deleted text goes (stays), moves and formatting changes
/// are settled. In the document, its headers, footers and notes. Rejected
/// formatting changes keep the new formatting. With `only`, just the
/// insertion or deletion with that id.
pub fn resolve_revisions(data: &[u8], accept: bool, only: Option<&str>) -> Result<Vec<u8>> {
    let zip = Archive::open(data)?;
    let main = main_part(&zip)?;
    let dir = main.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default();
    let mut entries = Vec::new();
    for n in zip.names().map(str::to_string).collect::<Vec<_>>() {
        let part = n == main || (n.starts_with(&dir) && n.ends_with(".xml") && ["header", "footer", "footnotes", "endnotes"].iter().any(|k| n[dir.len()..].starts_with(k)));
        match (part, zip.text(&n)?) {
            (true, Some(xml)) => entries.push(OutEntry::new(&n, settle(&xml, accept, only)?.as_bytes())),
            _ => {
                if let Some(raw) = zip.raw(&n)? {
                    entries.push(raw);
                }
            }
        }
    }
    Ok(write(&entries))
}

fn settle(xml: &str, accept: bool, only: Option<&str>) -> Result<String> {
    let evs = events(xml)?;
    let (keep, drop) = if accept { (["ins", "moveTo"], ["del", "moveFrom"]) } else { (["del", "moveFrom"], ["ins", "moveTo"]) };
    let all_changes = ["pPrChange", "rPrChange", "sectPrChange", "tblPrChange", "trPrChange", "tcPrChange", "tblGridChange", "tblPrExChange", "numberingChange", "moveFromRangeStart", "moveFromRangeEnd", "moveToRangeStart", "moveToRangeEnd"];
    let changes: &[&str] = if only.is_some() { &[] } else { &all_changes };
    // With `only`, a change of another id is left as it is, and so is what's inside it.
    let mine = |attrs: &Attrs| only.is_none_or(|id| get_attr(attrs, "id") == Some(id));
    let mut inside_mine = 0usize;
    let mut mine_ends: Vec<usize> = Vec::new();
    let mut out = String::with_capacity(xml.len());
    let mut skip_close: HashSet<usize> = HashSet::new();
    let mut rename: HashMap<usize, String> = HashMap::new();
    let mut k = 0;
    while k < evs.len() {
        let e = &evs[k];
        match &e.kind {
            EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => {
                let l = local(name.as_bytes());
                let open = matches!(e.kind, EvKind::Open { .. });
                let end = if open { close_of(&evs, k) } else { k };
                let tracked = drop.contains(&l.as_str()) || keep.contains(&l.as_str());
                if (tracked && mine(attrs) && drop.contains(&l.as_str())) || changes.contains(&l.as_str()) {
                    k = end + 1;
                    continue;
                }
                if tracked && mine(attrs) {
                    // The change's content stays, without the change around it.
                    if open {
                        skip_close.insert(end);
                        if !accept {
                            inside_mine += 1;
                            mine_ends.push(end);
                        }
                    }
                    k += 1;
                    continue;
                }
                if !accept && (only.is_none() || inside_mine > 0) && (l == "delText" || l == "delInstrText") {
                    let new = format!("{}{}", prefix_of(name.as_bytes()), if l == "delText" { "t" } else { "instrText" });
                    out.push_str(&tag(&new, attrs, !open));
                    if open {
                        rename.insert(end, new);
                    }
                    k += 1;
                    continue;
                }
                out.push_str(&xml[e.start..e.end]);
            }
            EvKind::Close { .. } => {
                if mine_ends.last() == Some(&k) {
                    mine_ends.pop();
                    inside_mine = inside_mine.saturating_sub(1);
                }
                if skip_close.contains(&k) {
                } else if let Some(n) = rename.get(&k) {
                    out.push_str(&format!("</{n}>"));
                } else {
                    out.push_str(&xml[e.start..e.end]);
                }
            }
            EvKind::Other => out.push_str(&xml[e.start..e.end]),
        }
        k += 1;
    }
    Ok(out)
}

/// The main document part of a package.
fn main_part(zip: &Archive) -> Result<String> {
    let rels = zip.text("_rels/.rels")?.unwrap_or_default();
    Ok(rels_of(&rels).into_iter().find(|(_, ty, _)| ty.ends_with("/officeDocument")).map(|(_, _, t)| t.trim_start_matches('/').to_string()).unwrap_or_else(|| "word/document.xml".into()))
}

/// The text form of a docx file.
pub fn read_docx(data: &[u8]) -> Result<String> {
    let p = parse(data)?;
    Ok(p.lines.join("\n") + "\n")
}

// ------------------------------------------------------------ writing

/// A line of the text form being written.
struct Line {
    kind: char,
    id: String,
    props: BTreeMap<String, String>,
    content: String,
    raw: String,
}

fn lines_of(text: &str) -> Vec<Line> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            match f.as_slice() {
                ["P", id, p, rest @ ..] | ["B", id, p, rest @ ..] => Some(Line { kind: l.chars().next().unwrap_or('P'), id: id.to_string(), props: props(p), content: rest.first().unwrap_or(&"").to_string(), raw: l.to_string() }),
                _ => None,
            }
        })
        .collect()
}

/// Schema order of run properties.
const RPR_ORDER: [&str; 39] = [
    "rStyle", "rFonts", "b", "bCs", "i", "iCs", "caps", "smallCaps", "strike", "dstrike", "outline", "shadow", "emboss", "imprint", "noProof", "snapToGrid", "vanish", "webHidden", "color", "spacing", "w", "kern", "position",
    "sz", "szCs", "highlight", "u", "effect", "bdr", "shd", "fitText", "vertAlign", "rtl", "cs", "em", "lang", "eastAsianLayout", "specVanish", "oMath",
];
/// Schema order of paragraph properties.
const PPR_ORDER: [&str; 36] = [
    "pStyle", "keepNext", "keepLines", "pageBreakBefore", "framePr", "widowControl", "numPr", "suppressLineNumbers", "pBdr", "shd", "tabs", "suppressAutoHyphens", "kinsoku", "wordWrap", "overflowPunct", "topLinePunct",
    "autoSpaceDE", "autoSpaceDN", "bidi", "adjustRightInd", "snapToGrid", "spacing", "ind", "contextualSpacing", "mirrorIndents", "suppressOverlap", "jc", "textDirection", "textAlignment", "textboxTightWrap", "outlineLvl",
    "divId", "cnfStyle", "rPr", "sectPr", "pPrChange",
];

/// Children of a properties element as (local name, xml), and its tag name.
fn prop_children(xml: &str) -> (String, Vec<(String, String)>) {
    let Ok(evs) = events(xml) else { return (String::new(), Vec::new()) };
    let Some((name, _)) = evs.first().and_then(name_of) else { return (String::new(), Vec::new()) };
    let name = name.to_string();
    let mut out = Vec::new();
    if matches!(evs[0].kind, EvKind::Open { .. }) {
        let close = close_of(&evs, 0);
        let mut k = 1;
        while k < close {
            if let Some((n, _)) = name_of(&evs[k]) {
                let e = if matches!(evs[k].kind, EvKind::Open { .. }) { close_of(&evs, k) } else { k };
                out.push((local(n.as_bytes()), xml[evs[k].start..evs[e].end].to_string()));
                k = e + 1;
            } else {
                k += 1;
            }
        }
    }
    (name, out)
}

/// Properties element rebuilt: `drop` removed, `add` added, in schema order.
fn rebuild(xml: Option<&str>, w: &str, el: &str, drop: &[&str], add: Vec<(String, String)>, order: &[&str]) -> String {
    let (name, kids) = xml.map(prop_children).unwrap_or_else(|| (format!("{w}{el}"), Vec::new()));
    let name = if name.is_empty() { format!("{w}{el}") } else { name };
    let mut all: Vec<(String, String)> = kids.into_iter().filter(|(l, _)| !drop.contains(&l.as_str())).collect();
    all.extend(add);
    let pos = |l: &str| order.iter().position(|o| *o == l).unwrap_or(order.len());
    all.sort_by_key(|(l, _)| pos(l));
    if all.is_empty() {
        return String::new();
    }
    format!("<{name}>{}</{name}>", all.into_iter().map(|(_, x)| x).collect::<String>())
}

struct Writer<'a> {
    src: &'a Parsed,
    w: String,
    /// Terms marked for the index.
    index: Vec<String>,
    /// The sources of the text form (for citations and the bibliography).
    sources: Vec<crate::docxbib::Source>,
    /// New links: address → relationship id.
    new_links: Vec<(String, String)>,
    used_rids: HashSet<String>,
    /// numId for new bulleted and numbered lists, when needed.
    bullet_num: Option<String>,
    number_num: Option<String>,
    want_lists: (bool, bool),
    /// Pictures added in the editor: upload name → relationship id.
    new_images: Vec<(String, String)>,
    /// Comments: id in the text form → id in the file (those still there).
    comment_ids: HashMap<String, String>,
    /// Replies without marks of their own, by the file id of the comment they answer.
    replies: HashMap<String, Vec<String>>,
    /// Ids for tracked changes made in the editor.
    next_rev: u32,
    /// A table of contents put in by the editor, built from the headings.
    toc: String,
    /// Footnotes made in the editor: id in the text form → (file id, text);
    /// those whose mark is in the text.
    new_fns: HashMap<String, (String, String)>,
    used_fns: BTreeMap<u32, String>,
    /// The same for endnotes.
    new_ens: HashMap<String, (String, String)>,
    used_ens: BTreeMap<u32, String>,
}

/// A `K` line of the text form.
struct KLine {
    id: String,
    author: String,
    date: String,
    parent: String,
    done: bool,
    text: String,
    raw: String,
}

fn comment_lines(text: &str) -> Vec<KLine> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(7, '\t').collect();
            match f.as_slice() {
                ["K", id, author, date, parent, done, text] if !id.is_empty() => Some(KLine { id: id.to_string(), author: unesc(author), date: unesc(date), parent: parent.to_string(), done: *done == "1", text: unesc(text), raw: l.to_string() }),
                _ => None,
            }
        })
        .collect()
}

/// Comment marks in a paragraph's runs: (kind, id).
fn marks_in(content: &str) -> Vec<(String, String)> {
    content
        .split(RS)
        .filter_map(|r| {
            let look = props(r.split_once(US).map(|(p, _)| p).unwrap_or(""));
            let k = look.get("k").filter(|k| matches!(k.as_str(), "cs" | "ce" | "cr"))?;
            Some((k.clone(), look.get("c")?.clone()))
        })
        .collect()
}

/// Media added by the editor (`upload:<name>` sources), by name.
pub type Uploads<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

impl Writer<'_> {
    /// A picture added in the editor, `w` × `h` pixels.
    fn new_picture(&mut self, name: &str, w: f64, h: f64) -> String {
        let id = match self.new_images.iter().find(|(n, _)| n == name) {
            Some((_, id)) => id.clone(),
            None => {
                let mut n = self.new_images.len() + 1;
                while self.used_rids.contains(&format!("rIdOI{n}")) {
                    n += 1;
                }
                let id = format!("rIdOI{n}");
                self.used_rids.insert(id.clone());
                self.new_images.push((name.to_string(), id.clone()));
                id
            }
        };
        let (cx, cy) = ((w.max(1.0) * 9525.0).round() as i64, (h.max(1.0) * 9525.0).round() as i64);
        let doc_pr = 4000 + self.new_images.len();
        let w_ = &self.w;
        format!(
            "<{w_}r><{w_}drawing><wp:inline xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{doc_pr}\" name=\"Picture {doc_pr}\"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" noChangeAspect=\"1\"/></wp:cNvGraphicFramePr><a:graphic xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:nvPicPr><pic:cNvPr id=\"{doc_pr}\" name=\"{}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:embed=\"{id}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></{w_}drawing></{w_}r>",
            x(name)
        )
    }

    fn rid(&mut self, url: &str) -> String {
        if let Some((_, id)) = self.new_links.iter().find(|(u, _)| u == url) {
            return id.clone();
        }
        let mut n = self.new_links.len() + 1;
        while self.used_rids.contains(&format!("rIdOL{n}")) {
            n += 1;
        }
        let id = format!("rIdOL{n}");
        self.used_rids.insert(id.clone());
        self.new_links.push((url.to_string(), id.clone()));
        id
    }

    /// Run formatting: the run it came from with the editor's changes.
    fn rpr(&self, look: &BTreeMap<String, String>) -> String {
        let w = &self.w;
        let base = look.get("x").and_then(|v| v.parse::<usize>().ok()).and_then(|i| self.src.runs.get(i)).filter(|r| !r.is_empty());
        let had = match base {
            Some(b) => Reader::look_of_rpr(b),
            None => BTreeMap::new(),
        };
        let mut drop: Vec<&str> = Vec::new();
        let mut add: Vec<(String, String)> = Vec::new();
        let differs = |k: &str| look.get(k) != had.get(k);
        for (k, el) in [("b", "b"), ("i", "i"), ("u", "u"), ("s", "strike")] {
            if differs(k) {
                drop.push(el);
                if el == "b" {
                    drop.push("bCs");
                }
                if el == "i" {
                    drop.push("iCs");
                }
                match (look.contains_key(k), el) {
                    (true, "u") => add.push(("u".into(), format!("<{w}u {w}val=\"single\"/>"))),
                    (true, _) => add.push((el.into(), format!("<{w}{el}/>"))),
                    (false, _) if base.is_some() => add.push((el.into(), format!("<{w}{el} {w}val=\"{}\"/>", if el == "u" { "none" } else { "0" }))),
                    _ => {}
                }
            }
        }
        if differs("sup") || differs("sub") {
            drop.push("vertAlign");
            if look.contains_key("sup") {
                add.push(("vertAlign".into(), format!("<{w}vertAlign {w}val=\"superscript\"/>")));
            } else if look.contains_key("sub") {
                add.push(("vertAlign".into(), format!("<{w}vertAlign {w}val=\"subscript\"/>")));
            }
        }
        if differs("fg") {
            drop.push("color");
            if let Some(c) = look.get("fg").and_then(|c| hex6(c)) {
                add.push(("color".into(), format!("<{w}color {w}val=\"{c}\"/>")));
            }
        }
        if differs("hl") {
            drop.push("highlight");
            drop.push("shd");
            if let Some(h) = look.get("hl").and_then(|c| hex6(c)) {
                match HIGHLIGHT.iter().find(|(_, v)| *v == h) {
                    Some((name, _)) => add.push(("highlight".into(), format!("<{w}highlight {w}val=\"{name}\"/>"))),
                    None => add.push(("shd".into(), format!("<{w}shd {w}val=\"clear\" {w}color=\"auto\" {w}fill=\"{h}\"/>"))),
                }
            }
        }
        if differs("sz") {
            drop.push("sz");
            drop.push("szCs");
            if let Some(v) = look.get("sz").filter(|v| v.parse::<u32>().is_ok()) {
                add.push(("sz".into(), format!("<{w}sz {w}val=\"{v}\"/>")));
                add.push(("szCs".into(), format!("<{w}szCs {w}val=\"{v}\"/>")));
            }
        }
        if differs("f") {
            drop.push("rFonts");
            if let Some(f) = look.get("f") {
                let f = x(f);
                add.push(("rFonts".into(), format!("<{w}rFonts {w}ascii=\"{f}\" {w}hAnsi=\"{f}\" {w}cs=\"{f}\"/>")));
            }
        }
        if drop.is_empty() && add.is_empty() {
            return base.cloned().unwrap_or_default();
        }
        rebuild(base.map(String::as_str), w, "rPr", &drop, add, &RPR_ORDER)
    }

    /// Text as run content.
    fn text_xml(&self, t: &str) -> String {
        let w = &self.w;
        let mut out = String::new();
        let mut cur = String::new();
        let flush = |cur: &mut String, out: &mut String| {
            if !cur.is_empty() {
                out.push_str(&format!("<{w}t xml:space=\"preserve\">{}</{w}t>", x(cur)));
                cur.clear();
            }
        };
        for ch in t.chars() {
            match ch {
                '\t' => {
                    flush(&mut cur, &mut out);
                    out.push_str(&format!("<{w}tab/>"));
                }
                '\n' => {
                    flush(&mut cur, &mut out);
                    out.push_str(&format!("<{w}br/>"));
                }
                '\u{2011}' => {
                    flush(&mut cur, &mut out);
                    out.push_str(&format!("<{w}noBreakHyphen/>"));
                }
                '\u{ad}' => {
                    flush(&mut cur, &mut out);
                    out.push_str(&format!("<{w}softHyphen/>"));
                }
                c => cur.push(c),
            }
        }
        flush(&mut cur, &mut out);
        out
    }

    /// The XML of a comment mark (`cs`, `ce`, `cr`) for file id `id`.
    fn comment_mark(&self, kind: &str, id: &str) -> String {
        let w = &self.w;
        match kind {
            "cs" => format!("<{w}commentRangeStart {w}id=\"{}\"/>", x(id)),
            "ce" => format!("<{w}commentRangeEnd {w}id=\"{}\"/>", x(id)),
            _ => format!("<{w}r><{w}commentReference {w}id=\"{}\"/></{w}r>", x(id)),
        }
    }

    /// A paragraph from its line.
    fn para(&mut self, line: &Line) -> String {
        let w = self.w.clone();
        let src = self.src.paras.get(&line.id);
        // Unchanged, unless comments marked in it went or got replies.
        let marks_moved = marks_in(&line.content).iter().any(|(_, c)| self.comment_ids.get(c).is_none_or(|f| self.replies.contains_key(f)));
        if let Some(s) = src
            && s.line == line.raw
            && !marks_moved
        {
            return s.xml.clone();
        }
        // Settings: the paragraph's own, or those of the one it was made from.
        let base_ppr = match src {
            Some(s) => s.ppr.clone(),
            None => line.props.get("bp").and_then(|b| self.src.paras.get(b)).and_then(|s| s.ppr.clone()).map(|p| rebuild(Some(&p), &w, "pPr", &["sectPr", "pPrChange"], Vec::new(), &PPR_ORDER)).filter(|p| !p.is_empty()),
        };
        let had = base_ppr.as_deref().map(Reader::look_of_ppr).unwrap_or_default();
        let mut drop: Vec<&str> = Vec::new();
        let mut add: Vec<(String, String)> = Vec::new();
        if line.props.get("s") != had.get("s") {
            drop.push("pStyle");
            if let Some(s) = line.props.get("s") {
                add.push(("pStyle".into(), format!("<{w}pStyle {w}val=\"{}\"/>", x(s))));
            }
        }
        if line.props.get("a").map(String::as_str).unwrap_or("l") != had.get("a").map(String::as_str).unwrap_or("l") {
            drop.push("jc");
            let v = match line.props.get("a").map(String::as_str) {
                Some("c") => "center",
                Some("r") => "right",
                Some("j") => "both",
                _ => "left",
            };
            add.push(("jc".into(), format!("<{w}jc {w}val=\"{v}\"/>")));
        }
        let list = match (line.props.get("n"), line.props.get("l")) {
            (Some(n), _) => n.split_once(':').map(|(a, b)| (a.to_string(), b.to_string())),
            (None, Some(l)) => {
                let (kind, lvl) = l.split_once(':').unwrap_or((l.as_str(), "0"));
                let id = if kind == "n" {
                    self.want_lists.1 = true;
                    self.number_num.clone().unwrap_or_else(|| "@n".into())
                } else {
                    self.want_lists.0 = true;
                    self.bullet_num.clone().unwrap_or_else(|| "@b".into())
                };
                Some((id, lvl.to_string()))
            }
            _ => None,
        };
        let had_list = had.get("n").and_then(|n| n.split_once(':')).map(|(a, b)| (a.to_string(), b.to_string()));
        if list != had_list {
            drop.push("numPr");
            if let Some((id, lvl)) = &list {
                add.push(("numPr".into(), format!("<{w}numPr><{w}ilvl {w}val=\"{}\"/><{w}numId {w}val=\"{}\"/></{w}numPr>", x(lvl), x(id))));
            }
        }
        // The paragraph's spacing with a new line spacing or space before or
        // after; what the line doesn't give stays as the paragraph has it.
        let spacing = ["ls", "sb", "sa"];
        if spacing.iter().any(|k| line.props.contains_key(*k) && line.props.get(*k) != had.get(*k)) {
            let old = base_ppr.as_deref().map(prop_children).map(|(_, k)| k).unwrap_or_default().into_iter().find(|(n, _)| n == "spacing").map(|(_, x)| x);
            let mut attrs: Vec<(String, String)> = old.as_deref().and_then(|o| events(o).ok()).and_then(|e| e.first().and_then(|ev| name_of(ev).map(|(_, a)| a.clone()))).unwrap_or_default();
            if line.props.contains_key("ls") {
                attrs.retain(|(k, _)| !matches!(local(k.as_bytes()).as_str(), "line" | "lineRule"));
                if let Some(v) = line.props.get("ls").and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.2 && *v < 10.0) {
                    attrs.push((format!("{w}line"), ((v * 240.0).round() as i64).to_string()));
                    attrs.push((format!("{w}lineRule"), "auto".into()));
                }
            }
            for (key, attr) in [("sb", "before"), ("sa", "after")] {
                if let Some(v) = line.props.get(key).and_then(|v| v.parse::<i64>().ok()).filter(|v| (0..=400).contains(v)) {
                    attrs.retain(|(k, _)| !matches!(local(k.as_bytes()).as_str(), a if a == attr || a == format!("{attr}Autospacing") || a == format!("{attr}Lines")));
                    attrs.push((format!("{w}{attr}"), (v * 15).to_string()));
                }
            }
            drop.push("spacing");
            if !attrs.is_empty() {
                add.push(("spacing".into(), crate::xlsxkeep::tag(&format!("{w}spacing"), &attrs, true)));
            }
        }
        // Indents: a value the line gives replaces the paragraph's; what it
        // doesn't give stays (lines of older sessions have none).
        let inds = ["il", "ir", "fi"];
        if inds.iter().any(|k| line.props.contains_key(*k) && line.props.get(*k) != had.get(*k)) {
            let old = base_ppr.as_deref().map(prop_children).map(|(_, k)| k).unwrap_or_default().into_iter().find(|(n, _)| n == "ind").map(|(_, x)| x);
            let mut attrs: Vec<(String, String)> = old.as_deref().and_then(|o| events(o).ok()).and_then(|e| e.first().and_then(|ev| name_of(ev).map(|(_, a)| a.clone()))).unwrap_or_default();
            let num = |k: &str| line.props.get(k).and_then(|v| v.parse::<i64>().ok()).map(|v| v.clamp(-2000, 2000));
            for (key, names, attr) in [("il", ["left", "start"], "left"), ("ir", ["right", "end"], "right")] {
                if let Some(v) = num(key) {
                    attrs.retain(|(k, _)| {
                        let n = local(k.as_bytes());
                        !names.iter().any(|x| n == *x || n == format!("{x}Chars"))
                    });
                    attrs.push((format!("{w}{attr}"), (v * 15).to_string()));
                }
            }
            if let Some(v) = num("fi") {
                attrs.retain(|(k, _)| !matches!(local(k.as_bytes()).as_str(), "firstLine" | "hanging" | "firstLineChars" | "hangingChars"));
                if v < 0 {
                    attrs.push((format!("{w}hanging"), (-v * 15).to_string()));
                } else if v > 0 {
                    attrs.push((format!("{w}firstLine"), (v * 15).to_string()));
                }
            }
            drop.push("ind");
            if !attrs.is_empty() {
                add.push(("ind".into(), crate::xlsxkeep::tag(&format!("{w}ind"), &attrs, true)));
            }
        }
        // Borders: `t`, `b`, `tb` or `box`; `none` takes them away.
        let had_bd = had.get("bd").map(String::as_str).unwrap_or("none");
        if let Some(bd) = line.props.get("bd").filter(|v| v.as_str() != had_bd) {
            drop.push("pBdr");
            let side = |n: &str| format!("<{w}{n} {w}val=\"single\" {w}sz=\"6\" {w}space=\"1\" {w}color=\"auto\"/>");
            let sides: Vec<&str> = match bd.as_str() {
                "box" => vec!["top", "left", "bottom", "right"],
                "t" => vec!["top"],
                "b" => vec!["bottom"],
                "tb" => vec!["top", "bottom"],
                _ => vec![],
            };
            if !sides.is_empty() {
                add.push(("pBdr".into(), format!("<{w}pBdr>{}</{w}pBdr>", sides.iter().map(|n| side(n)).collect::<String>())));
            }
        }
        // A drop cap: the paragraph is a frame with the first letter(s),
        // as tall as the lines it drops by.
        let had_dc = had.get("dc").map(String::as_str).unwrap_or("");
        if let Some(dc) = line.props.get("dc").filter(|v| v.as_str() != had_dc) {
            drop.push("framePr");
            let lines = dc.get(1..).and_then(|v| v.parse::<u32>().ok()).unwrap_or(3).clamp(1, 10);
            if let Some(kind) = match dc.chars().next() {
                Some('d') => Some("drop"),
                Some('m') => Some("margin"),
                _ => None,
            } {
                add.push(("framePr".into(), format!("<{w}framePr {w}dropCap=\"{kind}\" {w}lines=\"{lines}\" {w}wrap=\"around\" {w}vAnchor=\"text\" {w}hAnchor=\"{}\"/>", if kind == "margin" { "page" } else { "text" })));
                if !add.iter().any(|(n, _)| n == "spacing") {
                    drop.push("spacing");
                    add.push(("spacing".into(), format!("<{w}spacing {w}before=\"0\" {w}after=\"0\" {w}line=\"{}\" {w}lineRule=\"exact\"/>", lines * 276)));
                }
            }
        }
        // A section break made in the editor ends its section here: the
        // section takes the document's page settings, from the next page
        // (`sx=n`) or on the same one (`sx=c`).
        if let Some(sx) = line.props.get("sx").filter(|v| matches!(v.as_str(), "n" | "c"))
            && !base_ppr.as_deref().is_some_and(|p| p.contains("sectPr"))
            && !self.src.sect.is_empty()
        {
            let sect = strip_tag(&self.src.sect, "type");
            let after: Vec<&str> = ["pgSz", "pgMar", "paperSrc", "pgBorders", "lnNumType", "pgNumType", "cols", "formProt", "vAlign", "noEndnote", "titlePg", "textDirection", "bidi", "rtlGutter", "docGrid", "printerSettings", "sectPrChange"].to_vec();
            let kind = if sx == "n" { "nextPage" } else { "continuous" };
            add.push(("sectPr".into(), insert_in_sect(&sect, &after, &format!("<{w}type {w}val=\"{kind}\"/>"))));
        }
        let ppr = if drop.is_empty() && add.is_empty() { base_ppr.clone().unwrap_or_default() } else { rebuild(base_ppr.as_deref(), &w, "pPr", &drop, add, &PPR_ORDER) };
        let open = src.map(|s| s.open.clone()).unwrap_or_else(|| format!("<{w}p>"));
        let close = format!("</{}>", open.trim_start_matches('<').split([' ', '>']).next().unwrap_or("w:p"));
        let mut out = format!("{open}{ppr}");
        if line.props.contains_key("lk")
            && let Some(s) = src
        {
            return s.xml.clone();
        }
        // Runs, grouped into links.
        let mut cur_link: Option<String> = None;
        let mut link_close = String::new();
        for run in line.content.split(RS).filter(|r| !r.is_empty()) {
            let (p, t) = run.split_once(US).unwrap_or(("", run));
            let look = props(p);
            let link = look.get("h").cloned();
            if link != cur_link {
                if cur_link.is_some() {
                    out.push_str(&link_close);
                }
                if let Some(h) = &link {
                    if let Some(k) = h.strip_prefix('k').and_then(|k| k.parse::<usize>().ok()).and_then(|k| self.src.links.get(k)) {
                        out.push_str(&k.0);
                        link_close = format!("</{}>", k.1);
                    } else if let Some(url) = h.strip_prefix("u:") {
                        let url = url.replace("%3B", ";").replace("%3D", "=");
                        let id = self.rid(&url);
                        out.push_str(&format!("<{w}hyperlink r:id=\"{id}\">"));
                        link_close = format!("</{w}hyperlink>");
                    } else {
                        out.push_str(&format!("<{w}hyperlink>"));
                        link_close = format!("</{w}hyperlink>");
                    }
                }
                cur_link = link;
            }
            if let Some(k) = look.get("k").filter(|k| matches!(k.as_str(), "cs" | "ce" | "cr")) {
                // Marks of comments that are gone go with them.
                let Some(id) = look.get("c").and_then(|c| self.comment_ids.get(c)).cloned() else { continue };
                match look.get("o").and_then(|o| o.parse::<usize>().ok()).and_then(|o| self.src.objs.get(o)) {
                    Some(o) => out.push_str(o),
                    None => out.push_str(&self.comment_mark(k, &id)),
                }
                for kid in self.replies.get(&id).cloned().unwrap_or_default() {
                    match k.as_str() {
                        "cs" => out.push_str(&self.comment_mark("cs", &kid)),
                        "cr" => {
                            out.push_str(&self.comment_mark("ce", &kid));
                            out.push_str(&self.comment_mark("cr", &kid));
                        }
                        _ => {}
                    }
                }
                continue;
            }
            if let Some(o) = look.get("o").and_then(|o| o.parse::<usize>().ok()).and_then(|o| self.src.objs.get(o)) {
                // A picture resized in the editor.
                let size = |k: &str| look.get(k).and_then(|v| v.parse::<u64>().ok()).filter(|v| (1..=5000).contains(v));
                match (look.get("k").map(String::as_str), size("w"), size("hh")) {
                    (Some("img"), Some(w), Some(h)) => out.push_str(&resized(o, w, h).unwrap_or_else(|| o.clone())),
                    _ => out.push_str(o),
                }
                continue;
            }
            // A footnote put in.
            if look.get("k").map(String::as_str) == Some("fn")
                && let Some((fid, _)) = look.get("fn").and_then(|f| self.new_fns.get(f))
            {
                let fid = fid.clone();
                if let Ok(n) = fid.parse::<u32>() {
                    self.used_fns.insert(n, fid.clone());
                }
                out.push_str(&format!("<{w}r><{w}rPr><{w}vertAlign {w}val=\"superscript\"/></{w}rPr><{w}footnoteReference {w}id=\"{fid}\"/></{w}r>"));
                continue;
            }
            // An endnote put in.
            if look.get("k").map(String::as_str) == Some("en")
                && let Some((eid, _)) = look.get("en").and_then(|f| self.new_ens.get(f))
            {
                let eid = eid.clone();
                if let Ok(n) = eid.parse::<u32>() {
                    self.used_ens.insert(n, eid.clone());
                }
                out.push_str(&format!("<{w}r><{w}rPr><{w}vertAlign {w}val=\"superscript\"/></{w}rPr><{w}endnoteReference {w}id=\"{eid}\"/></{w}r>"));
                continue;
            }
            // An index entry or a citation put in.
            if let Some(k @ ("xe" | "cit")) = look.get("k").map(String::as_str)
                && let Some(c) = look.get("c").map(|c| crate::mathlin::dec(c)).filter(|c| !c.trim().is_empty())
            {
                let w = self.w.clone();
                if k == "xe" {
                    out.push_str(&field_runs(&w, &format!("XE \"{}\"", c.replace('"', "")), None, false));
                } else {
                    let label = self.sources.iter().find(|s| s.tag() == c).map(|s| s.citation()).unwrap_or_else(|| format!("({c})"));
                    out.push_str(&field_runs(&w, &format!("CITATION {} ", c.replace(['"', ' '], "")), Some(&label), false));
                }
                continue;
            }
            // An equation written or changed in the editor (`m`: its linear form).
            if look.get("k").map(String::as_str) == Some("eq") {
                if let Some(m) = look.get("m").map(|m| crate::mathlin::dec(m)).filter(|m| !m.trim().is_empty()) {
                    out.push_str(&crate::mathlin::omml(&m));
                }
                continue;
            }
            // A page or column break put in.
            if look.get("k").map(String::as_str) == Some("page") {
                out.push_str(&format!("<{w}r><{w}br {w}type=\"page\"/></{w}r>"));
                continue;
            }
            if look.get("k").map(String::as_str) == Some("colbr") {
                out.push_str(&format!("<{w}r><{w}br {w}type=\"column\"/></{w}r>"));
                continue;
            }
            if look.get("k").map(String::as_str) == Some("img")
                && let Some(name) = look.get("src").and_then(|s| s.strip_prefix("upload:"))
            {
                let num = |k: &str| look.get(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(100.0);
                let pic = self.new_picture(name, num("w"), num("hh"));
                out.push_str(&pic);
                continue;
            }
            let text = unesc(t);
            if text.is_empty() {
                continue;
            }
            let mut look = look;
            if cur_link.as_deref().is_some_and(|h| h.starts_with("u:")) && !look.contains_key("x") {
                look.entry("fg".into()).or_insert_with(|| "0563C1".into());
                look.entry("u".into()).or_default();
            }
            let rpr = self.rpr(&look);
            let run = format!("<{w}r>{rpr}{}</{w}r>", self.text_xml(&text));
            // Changes recorded in the editor (those of the file carry `rx`).
            match look.get("rv").map(String::as_str).filter(|_| !look.contains_key("rx")) {
                Some(kind @ ("i" | "d")) => {
                    self.next_rev += 1;
                    let id = 90_000_000 + self.next_rev;
                    let author = look.get("ra").map(|a| a.replace("%3B", ";").replace("%3D", "=")).filter(|a| !a.trim().is_empty()).unwrap_or_else(|| "Ondura".into());
                    let date = look.get("rd").filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 'Z'))).map(|d| format!(" {w}date=\"{d}\"")).unwrap_or_default();
                    let attrs = format!(" {w}id=\"{id}\" {w}author=\"{}\"{date}", x(&author));
                    if kind == "i" {
                        out.push_str(&format!("<{w}ins{attrs}>{run}</{w}ins>"));
                    } else {
                        let del = run.replace(&format!("<{w}t "), &format!("<{w}delText ")).replace(&format!("</{w}t>"), &format!("</{w}delText>"));
                        out.push_str(&format!("<{w}del{attrs}>{del}</{w}del>"));
                    }
                }
                _ => out.push_str(&run),
            }
        }
        if cur_link.is_some() {
            out.push_str(&link_close);
        }
        out.push_str(&close);
        out
    }

    /// A cell's paragraphs or kept content; an empty cell gets an empty paragraph.
    /// A table of the file whose rows or columns changed: each row and cell
    /// keeps the settings of the one it came from; new ones copy their neighbours.
    fn restructured(&mut self, src: &TableSrc, by_cell: &BTreeMap<(usize, usize), Vec<&Line>>) -> String {
        let source = |ls: &[&Line]| -> Option<(usize, usize)> {
            ls.iter().find_map(|l| {
                let (r, c) = l.props.get("tc")?.split_once(':')?;
                Some((r.parse().ok()?, c.parse().ok()?))
            })
        };
        let rows = by_cell.keys().map(|(r, _)| r + 1).max().unwrap_or(0);
        let mut body = String::new();
        let mut prev_row = 0usize;
        // Columns of the widest row, by where they came from (for the grid).
        let mut grid_cols: Vec<Option<usize>> = Vec::new();
        for r in 0..rows {
            let cells: Vec<usize> = by_cell.keys().filter(|(rr, _)| *rr == r).map(|(_, c)| *c).collect();
            if cells.is_empty() || src.rows.is_empty() {
                continue;
            }
            let src_row = cells.iter().find_map(|c| source(&by_cell[&(r, *c)])).map(|(sr, _)| sr).filter(|sr| *sr < src.rows.len()).unwrap_or(prev_row.min(src.rows.len() - 1));
            prev_row = src_row;
            let row = &src.rows[src_row];
            body.push_str(&row.open);
            body.push_str(&row.pre);
            let spans = cells.iter().any(|c| by_cell[&(r, *c)].iter().any(|l| l.props.contains_key("cs")));
            if !spans && cells.len() > grid_cols.len() {
                grid_cols = cells.iter().map(|c| source(&by_cell[&(r, *c)]).map(|(_, sc)| sc)).collect();
            }
            for c in &cells {
                let ls = &by_cell[&(r, *c)];
                let from = source(ls);
                let cell = from.and_then(|(sr, sc)| src.rows.get(sr).and_then(|row| row.cells.get(sc))).or_else(|| row.cells.get(*c)).or(row.cells.last());
                let Some(cell) = cell else { continue };
                let mut tcpr = cell.tcpr.clone();
                if from.is_none() {
                    // A new cell doesn't continue a merge.
                    tcpr = strip_tag(&tcpr, "vMerge");
                }
                body.push_str(&cell.open);
                body.push_str(&with_shading(&tcpr, &self.w, ls));
                body.push_str(&self.cell_content(ls));
                body.push_str(&cell.close);
            }
            body.push_str(&row.close);
        }
        // The column grid follows the columns.
        let widths = grid_widths(&src.pre);
        let pre = if widths.is_empty() || grid_cols.is_empty() {
            src.pre.clone()
        } else {
            let mut last = widths[0].clone();
            let cols: String = grid_cols
                .iter()
                .map(|sc| {
                    if let Some(w) = sc.and_then(|i| widths.get(i)) {
                        last = w.clone();
                    }
                    format!("<{0}gridCol {0}w=\"{last}\"/>", self.w)
                })
                .collect();
            replace_grid(&src.pre, &format!("<{0}tblGrid>{cols}</{0}tblGrid>", self.w))
        };
        format!("{}{pre}{body}{}", src.open, src.close)
    }

    fn cell_content(&mut self, lines: &[&Line]) -> String {
        let mut out = String::new();
        let mut has_p = false;
        for l in lines {
            if l.kind == 'B' {
                if let Some(x) = self.src.opaque.get(&l.id) {
                    out.push_str(x);
                    has_p = has_p || x.contains("p>") || x.contains("tbl>");
                }
            } else {
                out.push_str(&self.para(l));
                has_p = true;
            }
        }
        if !has_p {
            out.push_str(&format!("<{0}p/>", self.w));
        }
        out
    }

    fn table(&mut self, tid: &str, lines: &[&Line]) -> String {
        let w = self.w.clone();
        let pos = |l: &Line| -> (usize, usize) {
            let t = l.props.get("t").map(String::as_str).unwrap_or("");
            let mut it = t.split(':').skip(1);
            (it.next().and_then(|v| v.parse().ok()).unwrap_or(0), it.next().and_then(|v| v.parse().ok()).unwrap_or(0))
        };
        let mut by_cell: BTreeMap<(usize, usize), Vec<&Line>> = BTreeMap::new();
        for l in lines {
            by_cell.entry(pos(l)).or_default().push(l);
        }
        // Rows or columns added or removed in the editor: cells say where they came from (`tc`).
        if let Some(src) = self.src.tables.get(tid)
            && lines.iter().any(|l| l.props.contains_key("tc"))
        {
            return self.restructured(src, &by_cell);
        }
        if let Some(src) = self.src.tables.get(tid) {
            let mut out = format!("{}{}", src.open, src.pre);
            for (ri, row) in src.rows.iter().enumerate() {
                out.push_str(&row.open);
                out.push_str(&row.pre);
                for (ci, cell) in row.cells.iter().enumerate() {
                    let ls = by_cell.get(&(ri, ci)).map(Vec::as_slice).unwrap_or(&[]);
                    out.push_str(&cell.open);
                    out.push_str(&with_shading(&cell.tcpr, &w, ls));
                    let content = self.cell_content(ls);
                    out.push_str(&content);
                    out.push_str(&cell.close);
                }
                out.push_str(&row.close);
            }
            out.push_str(&src.close);
            return out;
        }
        // A table made in the editor.
        let rows = by_cell.keys().map(|(r, _)| r + 1).max().unwrap_or(1);
        let cols = by_cell.keys().map(|(_, c)| c + 1).max().unwrap_or(1);
        let width = 9000 / cols.max(1);
        let border = |s: &str| format!("<{w}{s} {w}val=\"single\" {w}sz=\"4\" {w}space=\"0\" {w}color=\"auto\"/>");
        let mut out = format!(
            "<{w}tbl><{w}tblPr><{w}tblW {w}w=\"0\" {w}type=\"auto\"/><{w}tblBorders>{}{}{}{}{}{}</{w}tblBorders></{w}tblPr><{w}tblGrid>{}</{w}tblGrid>",
            border("top"), border("left"), border("bottom"), border("right"), border("insideH"), border("insideV"),
            (0..cols).map(|_| format!("<{w}gridCol {w}w=\"{width}\"/>")).collect::<String>()
        );
        for r in 0..rows {
            out.push_str(&format!("<{w}tr>"));
            for c in 0..cols {
                let ls = by_cell.get(&(r, c)).map(Vec::as_slice).unwrap_or(&[]);
                let content = self.cell_content(ls);
                let tcpr = with_shading(&format!("<{w}tcPr><{w}tcW {w}w=\"{width}\" {w}type=\"dxa\"/></{w}tcPr>"), &w, ls);
                out.push_str(&format!("<{w}tc>{tcpr}{content}</{w}tc>"));
            }
            out.push_str(&format!("</{w}tr>"));
        }
        out.push_str(&format!("</{w}tbl>"));
        out
    }
}

impl Reader<'_> {
    /// Editor formatting of a run properties element.
    fn look_of_rpr(xml: &str) -> BTreeMap<String, String> {
        let Ok(evs) = events(xml) else { return BTreeMap::new() };
        let r = Reader { xml, evs, rels: HashMap::new(), out: empty_parsed(), next_p: 0, next_t: 0, next_b: 0 };
        let end = r.end_of(0);
        r.run_look(Some((0, end)))
    }

    /// Paragraph properties as the text form has them (s, a, n).
    fn look_of_ppr(xml: &str) -> BTreeMap<String, String> {
        let wrapped = format!("<p>{xml}</p>");
        let Ok(evs) = events(&wrapped) else { return BTreeMap::new() };
        let mut r = Reader { xml: &wrapped, evs, rels: HashMap::new(), out: empty_parsed(), next_p: 0, next_t: 0, next_b: 0 };
        let end = r.end_of(0);
        r.para(0, end, None);
        let line = r.out.lines.pop().unwrap_or_default();
        props(line.split('\t').nth(2).unwrap_or(""))
    }
}

/// List definitions for new bulleted and numbered lists, added to the
/// numbering part (made when missing). Returns the part and the list ids.
fn add_lists(xml: Option<String>, w: &str, bullets: bool, numbers: bool) -> Result<(String, Option<String>, Option<String>)> {
    let mut xml = xml.unwrap_or_else(|| format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<{w}numbering xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"></{w}numbering>"));
    let evs = events(&xml)?;
    let mut max_abs = 0u32;
    let mut max_num = 0u32;
    let mut first_num = None;
    let mut close = None;
    for (i, e) in evs.iter().enumerate() {
        if let Some((n, a)) = name_of(e) {
            match local(n.as_bytes()).as_str() {
                "abstractNum" => max_abs = max_abs.max(get_attr(a, "abstractNumId").and_then(|v| v.parse().ok()).unwrap_or(0)),
                "num" => {
                    max_num = max_num.max(get_attr(a, "numId").and_then(|v| v.parse().ok()).unwrap_or(0));
                    first_num.get_or_insert(e.start);
                }
                _ => {}
            }
        }
        if let EvKind::Close { name } = &e.kind
            && local(name.as_bytes()) == "numbering"
        {
            close = Some(evs[i].start);
        }
    }
    let close = close.ok_or_else(|| anyhow!("no numbering"))?;
    let levels = |bullet: bool| -> String {
        (0..9)
            .map(|l| {
                let (fmt, text) = if bullet { ("bullet", ["•", "◦", "▪"][l % 3].to_string()) } else { (["decimal", "lowerLetter", "lowerRoman"][l % 3], format!("%{}.", l + 1)) };
                format!("<{w}lvl {w}ilvl=\"{l}\"><{w}start {w}val=\"1\"/><{w}numFmt {w}val=\"{fmt}\"/><{w}lvlText {w}val=\"{text}\"/><{w}lvlJc {w}val=\"left\"/><{w}pPr><{w}ind {w}left=\"{}\" {w}hanging=\"360\"/></{w}pPr></{w}lvl>", 720 * (l + 1))
            })
            .collect()
    };
    let mut abs = String::new();
    let mut nums = String::new();
    let (mut b_id, mut n_id) = (None, None);
    for (want, bullet) in [(bullets, true), (numbers, false)] {
        if !want {
            continue;
        }
        max_abs += 1;
        max_num += 1;
        abs.push_str(&format!("<{w}abstractNum {w}abstractNumId=\"{max_abs}\"><{w}multiLevelType {w}val=\"hybridMultilevel\"/>{}</{w}abstractNum>", levels(bullet)));
        nums.push_str(&format!("<{w}num {w}numId=\"{max_num}\"><{w}abstractNumId {w}val=\"{max_abs}\"/></{w}num>"));
        if bullet {
            b_id = Some(max_num.to_string());
        } else {
            n_id = Some(max_num.to_string());
        }
    }
    // abstractNum elements come before all num elements.
    xml.insert_str(close, &nums);
    xml.insert_str(first_num.unwrap_or(close), &abs);
    Ok((xml, b_id, n_id))
}

/// Write the text form onto the docx file it was read from.
pub fn write_onto(orig: &[u8], text: &str) -> Result<Vec<u8>> {
    write_with(orig, text, &|_| None)
}

/// A drawing with a new size (px), when it differs from its extent.
fn resized(obj: &str, w: u64, h: u64) -> Option<String> {
    let at = obj.find("extent ")?;
    let tag = &obj[at..at + obj[at..].find('>')?];
    let val = |k: &str| tag.split(&format!("{k}=\"")).nth(1).and_then(|r| r.split('"').next()).and_then(|v| v.parse::<u64>().ok());
    let (cx, cy) = (val("cx")?, val("cy")?);
    if (cx / 9525).abs_diff(w) <= 1 && (cy / 9525).abs_diff(h) <= 1 {
        return None;
    }
    let (nx, ny) = (w * 9525, h * 9525);
    Some(obj.replace(&format!("cx=\"{cx}\""), &format!("cx=\"{nx}\"")).replace(&format!("cy=\"{cy}\""), &format!("cy=\"{ny}\"")))
}

/// Footnotes of the text form that the file doesn't have, with the ids
/// they get in the file.
fn new_notes(part: Option<&(String, String)>, kind: &str, text: &str) -> HashMap<String, (String, String)> {
    let have: Vec<(String, String)> = part.map(|(_, x)| read_notes(x, kind)).unwrap_or_default();
    let prefix = if kind == "endnote" { "E\t" } else { "F\t" };
    let mut next = have.iter().filter_map(|(id, _)| id.parse::<u32>().ok()).max().unwrap_or(0).wrapping_add(1);
    let mut out = HashMap::new();
    for l in text.lines().filter_map(|l| l.strip_prefix(prefix)) {
        let (id, t) = l.split_once('\t').unwrap_or((l, ""));
        if id.is_empty() || have.iter().any(|(h, _)| h == id) {
            continue;
        }
        out.insert(id.to_string(), (next.to_string(), unesc(t)));
        next = next.wrapping_add(1);
    }
    out
}

/// A table of contents for the headings of the text form: a `TOC` field
/// (levels 1–3, marked dirty so Word fills in page numbers when it opens
/// the file) inside a content control, with the headings as its text.
fn toc_xml(w: &str, text: &str) -> String {
    // Style id → heading level, and the styles for the entries.
    let mut levels: HashMap<String, usize> = HashMap::new();
    let mut entry_style: HashMap<usize, String> = HashMap::new();
    for l in text.lines().filter_map(|l| l.strip_prefix("Y\t")) {
        let f: Vec<&str> = l.split('\t').collect();
        let (id, name) = (f.first().copied().unwrap_or(""), unesc(f.get(1).copied().unwrap_or("")).to_lowercase());
        let num = |p: &str| name.strip_prefix(p).and_then(|n| n.trim().parse::<usize>().ok()).filter(|n| (1..=3).contains(n));
        if let Some(n) = num("heading") {
            levels.insert(id.to_string(), n);
        } else if let Some(n) = num("toc") {
            entry_style.insert(n, id.to_string());
        }
    }
    let x = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut entries: Vec<(usize, String)> = Vec::new();
    for l in lines_of(text).iter().filter(|l| l.kind == 'P') {
        let Some(n) = l.props.get("s").and_then(|s| levels.get(s)) else { continue };
        let t: String = l.content.split(RS).filter_map(|r| r.split_once(US)).filter(|(p, _)| !props(p).contains_key("o")).map(|(_, t)| unesc(t)).collect();
        let t = t.replace(['\t', '\n'], " ").trim().to_string();
        if !t.is_empty() {
            entries.push((*n, t));
        }
    }
    let ppr = |n: usize| match entry_style.get(&n) {
        Some(id) => format!("<{w}pPr><{w}pStyle {w}val=\"{}\"/></{w}pPr>", x(id)),
        None => format!("<{w}pPr><{w}ind {w}left=\"{}\"/></{w}pPr>", (n - 1) * 220),
    };
    let field = format!("<{w}r><{w}fldChar {w}fldCharType=\"begin\" {w}dirty=\"true\"/></{w}r><{w}r><{w}instrText xml:space=\"preserve\"> TOC \\o \"1-3\" \\h \\z \\u </{w}instrText></{w}r><{w}r><{w}fldChar {w}fldCharType=\"separate\"/></{w}r>");
    let mut body = String::new();
    if entries.is_empty() {
        body.push_str(&format!("<{w}p>{field}<{w}r><{w}t>{}</{w}t></{w}r></{w}p>", x("No table of contents entries found.")));
    }
    for (i, (n, t)) in entries.iter().enumerate() {
        body.push_str(&format!("<{w}p>{}{}<{w}r><{w}t xml:space=\"preserve\">{}</{w}t></{w}r></{w}p>", ppr(*n), if i == 0 { field.as_str() } else { "" }, x(t)));
    }
    body.push_str(&format!("<{w}p><{w}r><{w}fldChar {w}fldCharType=\"end\"/></{w}r></{w}p>"));
    format!("<{w}sdt><{w}sdtPr><{w}docPartObj><{w}docPartGallery {w}val=\"Table of Contents\"/><{w}docPartUnique/></{w}docPartObj></{w}sdtPr><{w}sdtContent>{body}</{w}sdtContent></{w}sdt>")
}

/// The first argument of a field code like `XE "term"` or `CITATION tag \\l 1031`.
fn field_arg(code: &str, name: &str) -> Option<String> {
    let rest = code.strip_prefix(name)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let arg = match rest.strip_prefix('"') {
        Some(q) => q.split('"').next().unwrap_or(""),
        None => rest.split_whitespace().next().unwrap_or(""),
    };
    (!arg.is_empty()).then(|| arg.to_string())
}

/// The runs of a complex field: its code, and the result text when it has one.
fn field_runs(w: &str, code: &str, result: Option<&str>, dirty: bool) -> String {
    let x = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut out = format!("<{w}r><{w}fldChar {w}fldCharType=\"begin\"{}/></{w}r><{w}r><{w}instrText xml:space=\"preserve\"> {} </{w}instrText></{w}r>", if dirty { format!(" {w}dirty=\"true\"") } else { String::new() }, x(code));
    if let Some(r) = result {
        out.push_str(&format!("<{w}r><{w}fldChar {w}fldCharType=\"separate\"/></{w}r><{w}r><{w}t xml:space=\"preserve\">{}</{w}t></{w}r>", x(r)));
    }
    out.push_str(&format!("<{w}r><{w}fldChar {w}fldCharType=\"end\"/></{w}r>"));
    out
}

/// A field over whole paragraphs inside a content control: the field begins
/// in the first paragraph and ends after the last.
fn block_field(w: &str, sdt_pr: &str, code: &str, heading: Option<&str>, lines: &[String], empty: &str) -> String {
    let x = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let begin = format!("<{w}r><{w}fldChar {w}fldCharType=\"begin\" {w}dirty=\"true\"/></{w}r><{w}r><{w}instrText xml:space=\"preserve\"> {} </{w}instrText></{w}r><{w}r><{w}fldChar {w}fldCharType=\"separate\"/></{w}r>", x(code));
    let mut body = String::new();
    if let Some(h) = heading.filter(|h| !h.is_empty()) {
        body.push_str(&format!("<{w}p><{w}pPr><{w}pStyle {w}val=\"Heading1\"/></{w}pPr><{w}r><{w}t xml:space=\"preserve\">{}</{w}t></{w}r></{w}p>", x(h)));
    }
    let lines: Vec<String> = if lines.is_empty() { vec![empty.to_string()] } else { lines.to_vec() };
    for (i, l) in lines.iter().enumerate() {
        body.push_str(&format!("<{w}p>{}<{w}r><{w}t xml:space=\"preserve\">{}</{w}t></{w}r></{w}p>", if i == 0 { begin.as_str() } else { "" }, x(l)));
    }
    body.push_str(&format!("<{w}p><{w}r><{w}fldChar {w}fldCharType=\"end\"/></{w}r></{w}p>"));
    format!("<{w}sdt><{w}sdtPr>{sdt_pr}</{w}sdtPr><{w}sdtContent>{body}</{w}sdtContent></{w}sdt>")
}

/// The terms marked for the index (`k=xe` objects), sorted.
fn index_terms(text: &str) -> Vec<String> {
    let mut terms: Vec<String> = lines_of(text)
        .iter()
        .filter(|l| l.kind == 'P')
        .flat_map(|l| l.content.split(RS).map(str::to_string).collect::<Vec<_>>())
        .filter_map(|r| {
            let p = props(r.split_once(US).map(|(p, _)| p).unwrap_or(""));
            (p.get("k").map(String::as_str) == Some("xe")).then(|| p.get("c").map(|c| crate::mathlin::dec(c)).unwrap_or_default())
        })
        .filter(|t| !t.trim().is_empty())
        .collect();
    terms.sort_by_key(|t| t.to_lowercase());
    terms.dedup_by(|a, b| a.to_lowercase() == b.to_lowercase());
    terms
}

/// `write_onto`, with pictures the editor added.
pub fn write_with(orig: &[u8], text: &str, uploads: Uploads) -> Result<Vec<u8>> {
    let zip = Archive::open(orig)?;
    let src = parse(orig)?;
    let main = main_part(&zip)?;
    let rels_name = crate::xlsxkeep::rels_path(&main);
    let rels_xml = zip.text(&rels_name)?;
    let used: HashSet<String> = rels_xml.as_deref().map(rels_of).unwrap_or_default().into_iter().map(|(id, _, _)| id).collect();
    let lines = lines_of(text);
    let klines = comment_lines(text);
    let (comment_ids, replies) = comment_plan(&src, &klines, &lines);
    let mut wr = Writer { w: src.w.clone(), src: &src, new_links: Vec::new(), used_rids: used.clone(), bullet_num: None, number_num: None, want_lists: (false, false), new_images: Vec::new(), comment_ids, replies, next_rev: 0, toc: toc_xml(&src.w, text), new_fns: new_notes(src.footnotes.as_ref(), "footnote", text), used_fns: BTreeMap::new(), new_ens: new_notes(src.endnotes.as_ref(), "endnote", text), used_ens: BTreeMap::new(), index: index_terms(text), sources: crate::docxbib::of_text(text) };
    // Two passes when new lists need ids: the first finds out.
    let mut body = build_body(&mut wr, &lines);
    let dir = main.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default();
    let mut changed: BTreeMap<String, String> = BTreeMap::new();
    let mut new_numbering = false;
    if wr.want_lists.0 || wr.want_lists.1 {
        let path = format!("{dir}numbering.xml");
        let existing = zip.text(&path)?;
        new_numbering = existing.is_none();
        let (xml, b, n) = add_lists(existing, &src.w, wr.want_lists.0, wr.want_lists.1)?;
        changed.insert(path, xml);
        wr.bullet_num = b;
        wr.number_num = n;
        wr.new_links.clear();
        wr.new_images.clear();
        wr.used_rids = used;
        body = build_body(&mut wr, &lines);
    }
    // Headers and footers changed in the editor.
    let mut sect = src.sect.clone();
    // Page size, orientation and margins changed in the editor.
    if let Some(g) = text.lines().find(|l| l.starts_with("G\t"))
        && g.split('\t').count() >= 8
        && src.lines.iter().find(|l| l.starts_with("G\t")).is_some_and(|was| was != g)
    {
        sect = with_page(&sect, &src.w, g);
    }
    let mut new_hf: Vec<(String, String, String)> = Vec::new();
    // Page colour and watermark (`V` line).
    let v_of = |l: Option<&str>| {
        let f: Vec<String> = l.unwrap_or("V\t\t").split('\t').skip(1).map(unesc).collect();
        (f.first().cloned().unwrap_or_default(), f.get(1).cloned().unwrap_or_default())
    };
    let (colour_now, wm_now) = v_of(text.lines().find(|l| l.starts_with("V\t")));
    let (colour_was, wm_was) = v_of(src.lines.iter().find(|l| l.starts_with("V\t")).map(String::as_str));
    for l in text.lines().filter_map(|l| l.strip_prefix("R\t")) {
        let mut f = l.splitn(3, '\t');
        let (Some(kind), Some(t)) = (f.next(), f.next()) else { continue };
        let t = unesc(t);
        let Some(h) = src.hf.iter().find(|h| h.kind == kind) else { continue };
        let text_changed = h.editable && h.text != t.trim_end();
        let wm = kind == "h" && wm_now.trim() != wm_was.trim();
        if !text_changed && !wm {
            continue;
        }
        let finish = |xml: String| if kind == "h" { with_watermark(&xml, &wm_now) } else { xml };
        match &h.path {
            Some(p) => {
                let base = if text_changed { hf_xml(kind, &without_watermark(&h.xml), &t) } else { h.xml.clone() };
                changed.insert(p.clone(), finish(base));
            }
            None if !t.trim().is_empty() || (kind == "h" && !wm_now.trim().is_empty()) => {
                let name = if kind == "h" { "header" } else { "footer" };
                let path = format!("{dir}{name}O1.xml");
                changed.insert(path.clone(), finish(hf_xml(kind, "", &t)));
                let rid = format!("rIdO{name}");
                let w = &src.w;
                let reference = format!("<{w}{name}Reference {w}type=\"default\" r:id=\"{rid}\"/>");
                match sect.find('>') {
                    Some(i) if !sect.is_empty() && !sect[..i].ends_with('/') => sect.insert_str(i + 1, &reference),
                    _ => sect = format!("<{w}sectPr>{reference}</{w}sectPr>"),
                }
                new_hf.push((name.to_string(), path, rid));
            }
            None => {}
        }
    }
    let head = if colour_now != colour_was { with_background(&src.head, &src.w, &colour_now) } else { src.head.clone() };
    changed.insert(main.clone(), format!("{head}{body}{}{}", sect, src.tail));
    // Footnotes made in the editor whose marks are in the text.
    let mut new_comment_parts: Vec<(&str, String, &str)> = Vec::new();
    for (kind, used, new, part) in [("footnote", &wr.used_fns, &wr.new_fns, &src.footnotes), ("endnote", &wr.used_ens, &wr.new_ens, &src.endnotes)] {
        if used.is_empty() {
            continue;
        }
        let notes: Vec<(String, String)> = used.values().filter_map(|fid| new.values().find(|(f, _)| f == fid).cloned()).collect();
        let path = part.as_ref().map(|(p, _)| p.clone()).unwrap_or_else(|| format!("{dir}{kind}s.xml"));
        if let Some(xml) = with_notes(part.as_ref().map(|(_, x)| x.as_str()), &notes, kind) {
            if part.is_none() {
                let (name, ctype) = if kind == "endnote" { ("endnotes", "application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml") } else { ("footnotes", "application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml") };
                new_comment_parts.push((name, path.clone(), ctype));
            }
            changed.insert(path, xml);
        }
    }
    let want_track = text.lines().any(|l| l == "T\ton");
    let want_hy = text.lines().any(|l| l == "Z\ton");
    let mut new_settings = false;
    // A page colour needs the settings to show it.
    let want_bg = !colour_now.is_empty() && colour_now != colour_was;
    match &src.settings {
        Some((path, xml)) if tracks(xml) != want_track || setting_on(xml, "autoHyphenation") != want_hy || want_bg => {
            let mut xml = if tracks(xml) != want_track { set_tracking(xml, want_track) } else { xml.clone() };
            if setting_on(&xml, "autoHyphenation") != want_hy {
                xml = set_setting(&xml, "autoHyphenation", want_hy);
            }
            if want_bg {
                xml = with_display_background(&xml);
            }
            changed.insert(path.clone(), xml);
        }
        None if want_track || want_hy || want_bg => {
            new_settings = true;
            changed.insert(format!("{dir}settings.xml"), format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:settings xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">{}{}{}</w:settings>", if want_bg { "<w:displayBackgroundShape/>" } else { "" }, if want_track { "<w:trackRevisions/>" } else { "" }, if want_hy { "<w:autoHyphenation/>" } else { "" }));
        }
        _ => {}
    }
    // The bibliography's sources: their part, made when the file has none.
    let mut extra_types: Vec<(String, &str)> = Vec::new();
    let sources_now = crate::docxbib::of_text(text);
    let sources_was: &[crate::docxbib::Source] = src.bib.as_ref().map(|(_, s)| s.as_slice()).unwrap_or(&[]);
    if sources_now.iter().map(|s| &s.f).ne(sources_was.iter().map(|s| &s.f)) {
        let xml = crate::docxbib::part(&sources_now, sources_was);
        match &src.bib {
            Some((path, _)) => {
                changed.insert(path.clone(), xml);
            }
            None if !sources_now.is_empty() => {
                let mut n = 1;
                while zip.names().any(|p| p == format!("customXml/item{n}.xml") || p == format!("customXml/itemProps{n}.xml")) {
                    n += 1;
                }
                let path = format!("customXml/item{n}.xml");
                changed.insert(path.clone(), xml);
                changed.insert(format!("customXml/itemProps{n}.xml"), crate::docxbib::item_props());
                changed.insert(format!("customXml/_rels/item{n}.xml.rels"), format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXmlProps\" Target=\"itemProps{n}.xml\"/></Relationships>"));
                extra_types.push((format!("customXml/itemProps{n}.xml"), "application/vnd.openxmlformats-officedocument.customXmlProperties+xml"));
                new_comment_parts.push(("customXml", path, "application/xml"));
            }
            _ => {}
        }
    }
    // Comments that changed: their parts, made when the file had none.
    if let Some((cx, ex)) = comment_parts(&src, &klines, &wr.comment_ids) {
        let (cpath, epath) = match &src.comments_part {
            Some(p) => (p.path.clone(), p.ext.clone()),
            None => (format!("{dir}comments.xml"), None),
        };
        if src.comments_part.is_none() {
            new_comment_parts.push(("comments", cpath.clone(), "application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml"));
        }
        let epath = match epath {
            Some(e) => e,
            None => {
                let e = format!("{dir}commentsExtended.xml");
                new_comment_parts.push(("commentsExtended", e.clone(), "application/vnd.openxmlformats-officedocument.wordprocessingml.commentsExtended+xml"));
                e
            }
        };
        changed.insert(cpath, cx);
        changed.insert(epath, ex);
    }
    // Relationships for new links and a new numbering part.
    // Pictures added in the editor go into the media folder.
    let mut media: Vec<(String, Vec<u8>)> = Vec::new();
    let mut images: Vec<(String, String)> = Vec::new();
    for (name, id) in &wr.new_images {
        if name.contains(['/', '\\']) || name.starts_with('.') {
            continue;
        }
        if let Some(bytes) = uploads(name) {
            images.push((name.clone(), id.clone()));
            media.push((format!("{dir}media/{name}"), bytes));
        }
    }
    if !wr.new_links.is_empty() || new_numbering || new_settings || !new_hf.is_empty() || !images.is_empty() || !new_comment_parts.is_empty() {
        let mut rx = rels_xml.unwrap_or_else(|| "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"></Relationships>".into());
        let at = rx.rfind("</Relationships>").ok_or_else(|| anyhow!("broken relationships"))?;
        let mut add = String::new();
        for (url, id) in &wr.new_links {
            add.push_str(&format!("<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"{}\" TargetMode=\"External\"/>", x(url)));
        }
        for (name, id) in &images {
            add.push_str(&format!("<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" Target=\"media/{}\"/>", x(name)));
        }
        for (name, path, rid) in &new_hf {
            let target = path.strip_prefix(&dir).unwrap_or(path);
            add.push_str(&format!("<Relationship Id=\"{rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/{name}\" Target=\"{}\"/>", x(target)));
        }
        if new_settings {
            add.push_str("<Relationship Id=\"rIdOSet\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings\" Target=\"settings.xml\"/>");
        }
        if new_numbering {
            add.push_str("<Relationship Id=\"rIdONum\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering\" Target=\"numbering.xml\"/>");
        }
        for (kind, path, _) in &new_comment_parts {
            let ty = match *kind {
                "comments" => "http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments",
                "footnotes" => "http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes",
                "endnotes" => "http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes",
                "customXml" => "http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml",
                _ => "http://schemas.microsoft.com/office/2011/relationships/commentsExtended",
            };
            // Parts outside the document's folder (custom XML) are one up.
            let up = format!("../{path}");
            let target = path.strip_prefix(&dir).or_else(|| (!dir.is_empty()).then_some(up.as_str())).unwrap_or(path);
            add.push_str(&format!("<Relationship Id=\"rIdO{kind}\" Type=\"{ty}\" Target=\"{}\"/>", x(target)));
        }
        rx.insert_str(at, &add);
        changed.insert(rels_name, rx);
    }
    if (new_numbering || new_settings || !new_hf.is_empty() || !media.is_empty() || !new_comment_parts.is_empty())
        && let Some(mut ct) = zip.text("[Content_Types].xml")?
        && let Some(at) = ct.rfind("</Types>")
    {
        let mut add = String::new();
        if new_numbering {
            add.push_str(&format!("<Override PartName=\"/{dir}numbering.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml\"/>"));
        }
        for (name, path, _) in &new_hf {
            add.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.{name}+xml\"/>", x(path)));
        }
        if new_settings {
            add.push_str(&format!("<Override PartName=\"/{dir}settings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml\"/>"));
        }
        for (_, path, ctype) in &new_comment_parts {
            add.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"{ctype}\"/>", x(path)));
        }
        for (path, ctype) in &extra_types {
            add.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"{ctype}\"/>", x(path)));
        }
        let lower = ct.to_ascii_lowercase();
        let mut exts: Vec<String> = media.iter().filter_map(|(p, _)| p.rsplit('.').next().map(str::to_ascii_lowercase)).collect();
        exts.sort();
        exts.dedup();
        for e in exts {
            if !lower.contains(&format!("extension=\"{e}\"")) {
                let mime = match e.as_str() { "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", _ => "image/png" };
                add.push_str(&format!("<Default Extension=\"{e}\" ContentType=\"{mime}\"/>"));
            }
        }
        ct.insert_str(at, &add);
        changed.insert("[Content_Types].xml".into(), ct);
    }
    let mut entries = Vec::new();
    for n in zip.names().map(str::to_string).collect::<Vec<_>>() {
        match changed.remove(&n) {
            Some(c) => entries.push(OutEntry::new(&n, c.as_bytes())),
            None => {
                if let Some(raw) = zip.raw(&n)? {
                    entries.push(raw);
                }
            }
        }
    }
    for (n, c) in changed {
        entries.push(OutEntry::new(&n, c.as_bytes()));
    }
    for (n, b) in media {
        if !entries.iter().any(|e| e.name == n) {
            entries.push(OutEntry::new(&n, &b));
        }
    }
    Ok(write(&entries))
}

/// File ids for the comments of the text form, and the replies that have
/// no marks of their own (placed with the comment they answer).
fn comment_plan(src: &Parsed, klines: &[KLine], lines: &[Line]) -> (HashMap<String, String>, HashMap<String, Vec<String>>) {
    let mut next = src.comments.iter().filter_map(|c| c.id.parse::<u64>().ok()).chain(klines.iter().filter_map(|k| k.id.parse::<u64>().ok())).max().map_or(0, |m| m.wrapping_add(1));
    // A comment whose marked text was deleted goes too (with its replies);
    // one the file never marked in the body (in a header, say) stays.
    let marked: HashSet<String> = lines.iter().flat_map(|l| marks_in(&l.content)).map(|(_, c)| c).collect();
    let marked_before: HashSet<String> = src.lines.iter().filter_map(|l| l.strip_prefix("P\t")).flat_map(|l| marks_in(l.splitn(3, '\t').nth(2).unwrap_or(""))).map(|(_, c)| c).collect();
    let anchored = |k: &KLine| marked.contains(&k.id) || (src.comments.iter().any(|c| c.id == k.id) && !marked_before.contains(&k.id));
    let tops: HashSet<&str> = klines.iter().filter(|k| k.parent.is_empty() && anchored(k)).map(|k| k.id.as_str()).collect();
    let klines: Vec<&KLine> = klines.iter().filter(|k| tops.contains(k.id.as_str()) || (!k.parent.is_empty() && (tops.contains(k.parent.as_str()) || anchored(k)))).collect();
    let mut ids: HashMap<String, String> = HashMap::new();
    for k in &klines {
        let id = if k.id.parse::<u64>().is_ok() {
            k.id.clone()
        } else {
            next = next.wrapping_add(1);
            (next - 1).to_string()
        };
        ids.insert(k.id.clone(), id);
    }
    let mut replies: HashMap<String, Vec<String>> = HashMap::new();
    for k in klines.iter().filter(|k| !k.parent.is_empty() && !marked.contains(&k.id)) {
        if let (Some(p), Some(me)) = (ids.get(&k.parent), ids.get(&k.id)) {
            replies.entry(p.clone()).or_default().push(me.clone());
        }
    }
    (ids, replies)
}

/// A paraId for a new comment paragraph (below 0x80000000, as Word wants).
fn para_id_for(seed: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in seed.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    format!("{:08X}", (h & 0x7fff_ffff).max(1))
}

/// The comments part (and the part with replies and done marks) for the
/// `K` lines, when they changed: (comments xml, extended xml).
fn comment_parts(src: &Parsed, klines: &[KLine], ids: &HashMap<String, String>) -> Option<(String, String)> {
    let before: Vec<&str> = src.comments.iter().map(|c| c.line.as_str()).collect();
    let now: Vec<&str> = klines.iter().map(|k| k.raw.as_str()).collect();
    if before == now && klines.iter().all(|k| ids.contains_key(&k.id)) {
        return None;
    }
    let part = src.comments_part.as_ref();
    let w = part.map(|p| p.w.clone()).unwrap_or_else(|| "w:".into());
    let mut open = part.map(|p| p.open.clone()).unwrap_or_else(|| format!("<{w}comments xmlns:{}=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">", w.trim_end_matches(':')));
    if !open.contains("xmlns:w14=") {
        open.insert_str(open.len() - 1, " xmlns:w14=\"http://schemas.microsoft.com/office/word/2010/wordml\"");
    }
    let mut body = String::new();
    let mut para_ids: HashMap<String, String> = HashMap::new();
    for k in klines {
        let Some(id) = ids.get(&k.id) else { continue };
        let old = src.comments.iter().find(|c| c.id == k.id);
        let pid = old.and_then(|c| c.para_id.clone()).unwrap_or_else(|| para_id_for(&format!("{}:{}:{}", k.id, k.date, k.text)));
        para_ids.insert(k.id.clone(), pid.clone());
        // Unchanged text (and an existing paraId to hang replies and done marks on): as it was.
        let same_text = old.is_some_and(|c| {
            let f: Vec<&str> = c.line.splitn(7, '\t').collect();
            f.get(6).copied() == k.raw.splitn(7, '\t').nth(6) && c.para_id.is_some()
        });
        if let (true, Some(c)) = (same_text, old) {
            body.push_str(&c.xml);
            continue;
        }
        let initials: String = k.author.split_whitespace().filter_map(|p| p.chars().next()).collect();
        body.push_str(&format!("<{w}comment {w}id=\"{}\" {w}author=\"{}\" {w}date=\"{}\" {w}initials=\"{}\">", x(id), x(&k.author), x(&k.date), x(&initials)));
        let paras: Vec<&str> = k.text.split('\n').collect();
        for (i, p) in paras.iter().enumerate() {
            let pid_attr = if i + 1 == paras.len() { format!(" w14:paraId=\"{pid}\"") } else { String::new() };
            let mark = if i == 0 { format!("<{w}r><{w}annotationRef/></{w}r>") } else { String::new() };
            body.push_str(&format!("<{w}p{pid_attr}>{mark}<{w}r><{w}t xml:space=\"preserve\">{}</{w}t></{w}r></{w}p>", x(p)));
        }
        body.push_str(&format!("</{w}comment>"));
    }
    let close = format!("</{}>", open.trim_start_matches('<').split([' ', '>']).next().unwrap_or("w:comments"));
    let comments = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n{open}{body}{close}");
    let mut ext = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w15:commentsEx xmlns:w15=\"http://schemas.microsoft.com/office/word/2012/wordml\">");
    for k in klines.iter().filter(|k| ids.contains_key(&k.id)) {
        let Some(pid) = para_ids.get(&k.id) else { continue };
        let parent = para_ids.get(&k.parent).map(|p| format!(" w15:paraIdParent=\"{p}\"")).unwrap_or_default();
        ext.push_str(&format!("<w15:commentEx w15:paraId=\"{pid}\"{parent} w15:done=\"{}\"/>", if k.done { 1 } else { 0 }));
    }
    ext.push_str("</w15:commentsEx>");
    Some((comments, ext))
}

fn build_body(wr: &mut Writer, lines: &[Line]) -> String {
    let src = wr.src;
    // Body parts that aren't paragraphs or tables go before the block that followed them.
    let mut before: HashMap<String, Vec<&str>> = HashMap::new();
    let mut pending: Vec<&str> = Vec::new();
    for b in &src.body {
        match b {
            Body::Other(x) => pending.push(x),
            Body::Para(id) | Body::Table(id) | Body::Opaque(id) => {
                if !pending.is_empty() {
                    before.insert(id.clone(), std::mem::take(&mut pending));
                }
            }
        }
    }
    let mut out = String::new();
    let mut done_tables: HashSet<String> = HashSet::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (i, l) in lines.iter().enumerate() {
        let table = l.props.get("t").and_then(|t| t.split(':').next()).map(str::to_string);
        let key = table.clone().unwrap_or_else(|| l.id.clone());
        if let Some(b) = before.remove(&key) {
            out.push_str(&b.concat());
        }
        match table {
            Some(tid) => {
                if !done_tables.insert(tid.clone()) {
                    continue;
                }
                let group: Vec<&Line> = lines[i..].iter().filter(|x| x.props.get("t").and_then(|t| t.split(':').next()) == Some(tid.as_str())).collect();
                out.push_str(&wr.table(&tid, &group));
            }
            None if l.kind == 'B' => {
                if let Some(x) = src.opaque.get(&l.id) {
                    out.push_str(x);
                } else if l.props.get("k").is_some_and(|k| k == "toc") {
                    out.push_str(&wr.toc);
                } else if l.props.get("k").is_some_and(|k| k == "idx") {
                    let w = &wr.w;
                    out.push_str(&block_field(w, &format!("<{w}tag {w}val=\"Index\"/>"), "INDEX \\c \"2\"", l.props.get("h").map(|h| crate::mathlin::dec(h)).as_deref(), &wr.index, "No index entries found."));
                } else if l.props.get("k").is_some_and(|k| k == "bib") {
                    let w = &wr.w;
                    let entries: Vec<String> = { let mut s = wr.sources.clone(); s.sort_by_key(|s| s.entry().to_lowercase()); s.iter().map(|s| s.entry()).collect() };
                    out.push_str(&block_field(w, &format!("<{w}docPartObj><{w}docPartGallery {w}val=\"Bibliographies\"/><{w}docPartUnique/></{w}docPartObj>"), "BIBLIOGRAPHY", l.props.get("h").map(|h| crate::mathlin::dec(h)).as_deref(), &entries, "There are no sources in the current document."));
                }
            }
            None => {
                // A paragraph id seen twice (copied lines) is new the second time.
                if !seen.insert(l.id.as_str()) {
                    let mut copy = Line { kind: 'P', id: format!("{}-copy", l.id), props: l.props.clone(), content: l.content.clone(), raw: String::new() };
                    copy.props.insert("bp".into(), l.id.clone());
                    out.push_str(&wr.para(&copy));
                } else {
                    out.push_str(&wr.para(l));
                }
            }
        }
    }
    for rest in before.into_values() {
        out.push_str(&rest.concat());
    }
    out
}

/// Remove an element (with its content) from a piece of XML, by local name.
/// A cell's properties with the shading its paragraphs ask for (`sh` =
/// colour or `none`); without `sh`, or with the shading it has, unchanged.
fn with_shading(tcpr: &str, w: &str, lines: &[&Line]) -> String {
    let Some(want) = lines.iter().find_map(|l| l.props.get("sh")) else { return tcpr.to_string() };
    let want = want.to_ascii_uppercase();
    let valid = want.len() == 6 && want.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid && want != "NONE" {
        return tcpr.to_string();
    }
    let has = events(tcpr)
        .ok()
        .and_then(|evs| evs.iter().filter_map(name_of).find(|(n, _)| local(n.as_bytes()) == "shd").and_then(|(_, a)| get_attr(a, "fill").map(|f| f.to_ascii_uppercase())));
    if has.as_deref() == Some(want.as_str()) || (want == "NONE" && has.as_deref().is_none_or(|h| h == "AUTO")) {
        return tcpr.to_string();
    }
    let mut out = strip_tag(tcpr, "shd");
    if !valid {
        return out;
    }
    let shd = format!("<{w}shd {w}val=\"clear\" {w}color=\"auto\" {w}fill=\"{want}\"/>");
    if out.trim().is_empty() {
        return format!("<{w}tcPr>{shd}</{w}tcPr>");
    }
    const AFTER: [&str; 11] = ["noWrap", "tcMar", "textDirection", "tcFitText", "vAlign", "hideMark", "headers", "cellIns", "cellDel", "cellMerge", "tcPrChange"];
    let at = events(&out).ok().and_then(|evs| evs.iter().skip(1).find(|e| matches!(e.kind, EvKind::Open { .. } | EvKind::Empty { .. }) && name_of(e).is_some_and(|(n, _)| AFTER.contains(&local(n.as_bytes()).as_str()))).map(|e| e.start)).or_else(|| out.rfind("</"));
    match at {
        Some(at) => out.insert_str(at, &shd),
        None => return tcpr.to_string(),
    }
    out
}

fn strip_tag(xml: &str, local_name: &str) -> String {
    let Ok(evs) = events(xml) else { return xml.to_string() };
    let mut out = String::new();
    let mut skip_until: Option<usize> = None;
    for (i, e) in evs.iter().enumerate() {
        if let Some(end) = skip_until {
            if i <= end {
                continue;
            }
            skip_until = None;
        }
        match &e.kind {
            EvKind::Open { name, .. } if local(name.as_bytes()) == local_name => {
                skip_until = Some(close_of(&evs, i));
                continue;
            }
            EvKind::Empty { name, .. } if local(name.as_bytes()) == local_name => continue,
            _ => {}
        }
        out.push_str(&xml[e.start..e.end]);
    }
    out
}

/// Column widths of a table's grid (as written).
fn grid_widths(pre: &str) -> Vec<String> {
    let Ok(evs) = events(pre) else { return Vec::new() };
    evs.iter()
        .filter_map(|e| match &e.kind {
            EvKind::Empty { name, attrs } | EvKind::Open { name, attrs } if local(name.as_bytes()) == "gridCol" => Some(get_attr(attrs, "w").unwrap_or("0").to_string()),
            _ => None,
        })
        .collect()
}

/// A table's settings with its grid replaced.
fn replace_grid(pre: &str, grid: &str) -> String {
    let Ok(evs) = events(pre) else { return pre.to_string() };
    for (i, e) in evs.iter().enumerate() {
        match &e.kind {
            EvKind::Open { name, .. } if local(name.as_bytes()) == "tblGrid" => {
                let end = close_of(&evs, i);
                return format!("{}{grid}{}", &pre[..e.start], &pre[evs[end].end..]);
            }
            EvKind::Empty { name, .. } if local(name.as_bytes()) == "tblGrid" => return format!("{}{grid}{}", &pre[..e.start], &pre[e.end..]),
            _ => {}
        }
    }
    pre.to_string()
}

// ------------------------------------------------------------ new files

/// An empty Word document with headings, lists and link styles.
pub fn empty_docx() -> Vec<u8> {
    let styles = crate::collab::markdown::DOCX_STYLES.replace(
        "</w:styles>",
        "<w:style w:type=\"paragraph\" w:styleId=\"ListParagraph\"><w:name w:val=\"List Paragraph\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:ind w:left=\"720\"/><w:contextualSpacing/></w:pPr></w:style><w:style w:type=\"character\" w:styleId=\"Hyperlink\"><w:name w:val=\"Hyperlink\"/><w:rPr><w:color w:val=\"0563C1\"/><w:u w:val=\"single\"/></w:rPr></w:style></w:styles>",
    );
    let document = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><w:body><w:p/><w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1417\" w:right=\"1417\" w:bottom=\"1134\" w:left=\"1417\" w:header=\"708\" w:footer=\"708\" w:gutter=\"0\"/></w:sectPr></w:body></w:document>";
    let types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"png\" ContentType=\"image/png\"/><Default Extension=\"jpeg\" ContentType=\"image/jpeg\"/><Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/><Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/></Types>";
    let root = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdStyles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/></Relationships>";
    write(&[
        OutEntry::new("[Content_Types].xml", types.as_bytes()),
        OutEntry::new("_rels/.rels", root.as_bytes()),
        OutEntry::new("word/document.xml", document.as_bytes()),
        OutEntry::new("word/styles.xml", styles.as_bytes()),
        OutEntry::new("word/_rels/document.xml.rels", rels.as_bytes()),
    ])
}

/// A file inside the package (pictures for the editor): only media parts.
pub fn media(data: &[u8], path: &str) -> Option<(Vec<u8>, &'static str)> {
    // Word's media, or an OpenDocument file's pictures.
    if !(path.contains("/media/") || path.starts_with("Pictures/")) || path.contains("..") {
        return None;
    }
    let zip = Archive::open(data).ok()?;
    let bytes = zip.read(path).ok()??;
    let ct = match path.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        _ => return None,
    };
    Some((bytes, ct))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved by LibreOffice: a heading, bold and red text with a footnote, a
    /// list, a link, a picture, a 2×3 table and a header.
    const FILE: &[u8] = include_bytes!("testdata/libreoffice.docx");

    #[test]
    fn charts_are_labelled() {
        let text = read_docx(include_bytes!("testdata/chart.docx")).unwrap();
        assert!(text.contains("k=chart;src=word/charts/chart1.xml;w="), "{text}");
        let zip = Archive::open(include_bytes!("testdata/chart.docx")).unwrap();
        let c = crate::sheetlook::chart_cached(&zip.text("word/charts/chart1.xml").unwrap().unwrap()).unwrap();
        assert_eq!((c["kind"].as_str(), c["title"].as_str()), (Some("col"), Some("Quartal")));
        assert_eq!(c["series"][1]["vals"], serde_json::json!([20.0, 25.0, 40.0]));
    }

    #[test]
    fn line_spacing() {
        let text = read_docx(FILE).unwrap();
        let line = text.lines().find(|l| l.starts_with("P\tp2\t")).unwrap();
        let f: Vec<&str> = line.splitn(4, '\t').collect();
        let props = if f[2].is_empty() { "ls=1.5".to_string() } else { format!("{};ls=1.5", f[2]) };
        let edited = text.replace(line, &format!("P\tp2\t{props}\t{}", f[3]));
        let out = write_onto(FILE, &edited).unwrap();
        let doc = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("w:line=\"360\" w:lineRule=\"auto\""), "{doc}");
        let back = read_docx(&out).unwrap();
        assert!(back.lines().find(|l| l.starts_with("P\tp2\t")).unwrap().contains("ls=1.5"));
    }

    #[test]
    fn page_breaks_are_put_in() {
        let text = read_docx(FILE).unwrap();
        let line = text.lines().find(|l| l.starts_with("P\tp2\t")).unwrap();
        let edited = text.replace(line, &format!("{line}{RS}o=n;k=page{US}\u{fffc}"));
        let out = write_onto(FILE, &edited).unwrap();
        let doc = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("<w:br w:type=\"page\"/>"), "{doc}");
        let back = read_docx(&out).unwrap();
        assert!(back.lines().find(|l| l.starts_with("P\tp2\t")).unwrap().contains("k=page"));
    }

    #[test]
    fn headers_and_footers_are_edited() {
        let text = read_docx(FILE).unwrap();
        assert!(text.contains("R\th\tKopfzeile Ondura\te\n") && text.contains("R\tf\t\te\n"), "{text}");
        let edited = text.replace("R\th\tKopfzeile Ondura\te", "R\th\tMesse 2027\\tVertraulich\te").replace("R\tf\t\te", "R\tf\tSeite {PAGE} von {NUMPAGES}\te");
        let out = write_onto(FILE, &edited).unwrap();
        let back = read_docx(&out).unwrap();
        assert!(back.contains("R\th\tMesse 2027\\tVertraulich\te\n"), "{back}");
        assert!(back.contains("R\tf\tSeite {PAGE} von {NUMPAGES}\te\n"), "{back}");
        let zip = Archive::open(&out).unwrap();
        let doc = zip.text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("w:footerReference w:type=\"default\" r:id=\"rIdOfooter\""));
        assert!(zip.text("word/footerO1.xml").unwrap().unwrap().contains("w:instr=\" NUMPAGES \""));
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("footer+xml"));
        // Unchanged: written as it was.
        assert!(write_onto(&out, &back).is_ok());
    }

    #[test]
    fn text_form_of_a_word_file() {
        let text = read_docx(FILE).unwrap();
        if std::env::var("ONDURA_SHOW").is_ok() {
            println!("{text}");
        }
        assert!(text.starts_with("D\t1\nG\t"));
        assert!(text.lines().any(|l| l.starts_with("R\th\tKopfzeile Ondura")), "{text}");
        assert!(text.lines().any(|l| l.starts_with("Y\tHeading1\t")));
        assert!(text.lines().any(|l| l.starts_with("N\t2\t0\t")));
        let p: Vec<&str> = text.lines().filter(|l| l.starts_with("P\t")).collect();
        assert!(p[0].starts_with("P\tp1\ts=Heading1") && p[0].ends_with("Angebot Messestand"), "{}", p[0]);
        assert!(p[1].contains(&format!("b;x=2{US}fett")) && p[1].contains(&format!("fg=C00000;x=4{US}rot")) && p[1].contains("k=fn"));
        assert!(p[3].contains("n=2:0"));
        assert!(p[5].contains(&format!("h=k0{US}MirraNET")));
        assert!(p[6].contains("k=img;src=word/media/image1.png") && p[6].contains("w=75"));
        assert!(p.iter().any(|l| l.contains("t=t1:1:2") && l.ends_with("950")));
    }

    #[test]
    fn table_rows_and_columns_change() {
        let text = read_docx(FILE).unwrap();
        let mut out_lines = Vec::new();
        for l in text.lines() {
            // Column 1 goes; the others keep where they came from.
            if l.contains("t=t1:") {
                let (head, rest) = l.split_once("t=t1:").unwrap();
                let (pos, tail) = rest.split_once('\t').unwrap();
                let (r, c) = pos.split_once(':').unwrap();
                let c: usize = c.parse().unwrap();
                if c == 1 {
                    continue;
                }
                out_lines.push(format!("{head}t=t1:{r}:{};tc={r}:{c}\t{tail}", if c > 1 { c - 1 } else { c }));
                continue;
            }
            out_lines.push(l.to_string());
        }
        // A new third row after the second.
        let at = out_lines.iter().rposition(|l| l.contains("t=t1:1:")).unwrap();
        out_lines.insert(at + 1, "P\tn1\ts=TableContents;t=t1:2:0\t\u{1f}Messe".into());
        out_lines.insert(at + 2, "P\tn2\ts=TableContents;t=t1:2:1\t\u{1f}1200".into());
        let out = write_onto(FILE, &(out_lines.join("\n") + "\n")).unwrap();
        let back = read_docx(&out).unwrap();
        let cells: Vec<&str> = back.lines().filter(|l| l.contains("t=t1:")).collect();
        assert_eq!(cells.len(), 6, "{back}");
        assert!(cells[1].contains("t=t1:0:1") && cells[1].ends_with("Preis"));
        assert!(cells[4].contains("t=t1:2:0") && cells[4].ends_with("Messe"));
        assert!(cells[4].contains("s=TableContents"));
        let xml = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        let tbl = &xml[xml.find("<w:tbl>").unwrap()..];
        assert_eq!(tbl.matches("<w:gridCol").count(), 2, "the grid follows the columns");
        assert_eq!(tbl.matches("<w:tr").count() - tbl.matches("<w:trPr").count(), 3);
    }

    #[test]
    fn pictures_added_in_the_editor() {
        let text = read_docx(FILE).unwrap();
        let png = Archive::open(FILE).unwrap().read("word/media/image1.png").unwrap().unwrap();
        let line = format!("P\tn9\ts=Normal\to=n;k=img;src=upload:u1.png;w=120;hh=60{US}\u{fffc}");
        let text = text.replacen("\nP\tp3\t", &format!("\n{line}\nP\tp3\t"), 1);
        let png2 = png.clone();
        let out = write_with(FILE, &text, &move |n| (n == "u1.png").then(|| png2.clone())).unwrap();
        let zip = Archive::open(&out).unwrap();
        assert_eq!(zip.read("word/media/u1.png").unwrap().unwrap(), png);
        let doc = zip.text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("r:embed=\"rIdOI1\"") && doc.contains("cx=\"1143000\""));
        assert!(zip.text("word/_rels/document.xml.rels").unwrap().unwrap().contains("Target=\"media/u1.png\""));
        let back = read_docx(&out).unwrap();
        assert!(back.lines().any(|l| l.contains("k=img") && l.contains("src=word/media/u1.png")), "{back}");
    }

    #[test]
    fn unchanged_file_stays_the_same() {
        let text = read_docx(FILE).unwrap();
        let out = write_onto(FILE, &text).unwrap();
        let a = Archive::open(FILE).unwrap();
        let b = Archive::open(&out).unwrap();
        for n in a.names() {
            assert_eq!(a.read(n).unwrap(), b.read(n).unwrap(), "{n}");
        }
    }

    #[test]
    fn edits_are_written_and_the_rest_stays() {
        let text = read_docx(FILE).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let idx = |lines: &Vec<String>, pid: &str| lines.iter().position(|l| l.starts_with(&format!("P\t{pid}\t"))).unwrap();
        // p3: new text. p2: one run made italic and bigger, keeping its red.
        let i3 = idx(&lines, "p3");
        lines[i3] = format!("P\tp3\ts=Normal\tx=7{US}Geänderter Absatz mit \\t Tab");
        let i2 = idx(&lines, "p2");
        lines[i2] = lines[i2].replace(&format!("fg=C00000;x=4{US}rot"), &format!("fg=C00000;i;sz=32;x=4{US}rot"));
        // A new bulleted paragraph after p3, made from it, with a new link.
        lines.insert(i3 + 1, format!("P\tnew1\tbp=p3;l=b:0\tx=7{US}Neuer Punkt {RS}h=u:https://ondura.example/a%3Bb{US}Link"));
        // A table cell changes.
        let ic = lines.iter().position(|l| l.contains("t=t1:1:2")).unwrap();
        lines[ic] = lines[ic].replace("950", "1.200");
        // The second list item is deleted.
        let i5 = idx(&lines, "p5");
        lines.remove(i5);
        let edited = lines.join("\n") + "\n";
        let out = write_onto(FILE, &edited).unwrap();
        if let Ok(path) = std::env::var("ONDURA_DOCX_OUT") {
            std::fs::write(path, &out).unwrap();
        }
        let zip = Archive::open(&out).unwrap();
        for n in zip.names() {
            if n.ends_with(".xml") || n.ends_with(".rels") {
                crate::xml::Node::parse(&zip.text(n).unwrap().unwrap()).unwrap_or_else(|e| panic!("{n}: {e}"));
            }
        }
        for n in ["word/media/image1.png", "word/header1.xml", "word/footnotes.xml"] {
            assert_eq!(zip.read(n).unwrap(), Archive::open(FILE).unwrap().read(n).unwrap(), "{n} kept");
        }
        let doc = zip.text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("Geänderter Absatz mit </w:t><w:tab/><w:t xml:space=\"preserve\"> Tab"));
        assert!(doc.contains("<w:color w:val=\"C00000\"/><w:sz w:val=\"32\"/><w:szCs w:val=\"32\"/>") && doc.contains("<w:i/>"), "{doc}");
        assert!(doc.contains("1.200") && !doc.contains(">950<"));
        assert!(!doc.contains("Punkt zwei"));
        assert!(doc.contains("<w:footnoteReference w:id=\"2\"/>"));
        // The new list and link.
        let numbering = zip.text("word/numbering.xml").unwrap().unwrap();
        assert!(numbering.matches("<w:abstractNum ").count() >= 2 && numbering.find("<w:abstractNum ").unwrap() < numbering.find("<w:num ").unwrap());
        let rels = zip.text("word/_rels/document.xml.rels").unwrap().unwrap();
        assert!(rels.contains("Target=\"https://ondura.example/a;b\" TargetMode=\"External\""));
        assert!(doc.contains("<w:hyperlink r:id=\"rIdOL1\">"));
        // Unchanged paragraphs are copied as they were.
        let orig = Archive::open(FILE).unwrap().text("word/document.xml").unwrap().unwrap();
        let p1 = &orig[orig.find("<w:p>").unwrap()..orig.find("</w:p>").unwrap() + 6];
        assert!(doc.contains(p1));
        // Read again: the edits are there.
        let back = read_docx(&out).unwrap();
        assert!(back.contains("Neuer Punkt") && back.contains("1.200"));
    }

    /// Saved by LibreOffice: three comments on the first paragraph, one resolved.
    const COMMENTS: &[u8] = include_bytes!("testdata/comments.docx");

    #[test]
    fn comments_are_read_and_written() {
        let text = read_docx(COMMENTS).unwrap();
        if std::env::var("ONDURA_SHOW").is_ok() {
            println!("{text}");
        }
        let k: Vec<&str> = text.lines().filter(|l| l.starts_with("K\t")).collect();
        assert_eq!(k, ["K\t0\tNiklas\t0-00-00T00:00:00Z\t\t\tIst geprüft.", "K\t1\tAnna\t0-00-00T00:00:00Z\t\t\tPreis prüfen", "K\t2\tAnna\t0-00-00T00:00:00Z\t\t1\tErledigt"]);
        let p1 = text.lines().find(|l| l.starts_with("P\tp1\t")).unwrap();
        let marks = marks_in(p1.splitn(4, '\t').nth(3).unwrap());
        assert!(["cs", "ce", "cr"].iter().all(|k| marks.contains(&(k.to_string(), "1".to_string()))));
        // Unchanged: the same parts.
        let same = write_onto(COMMENTS, &text).unwrap();
        assert_eq!(Archive::open(&same).unwrap().text("word/comments.xml").unwrap(), Archive::open(COMMENTS).unwrap().text("word/comments.xml").unwrap());
        // Drop comment 0, answer comment 1, reopen comment 2, comment on the second paragraph.
        let p2 = text.lines().find(|l| l.starts_with("P\tp2\t")).unwrap();
        let (head, runs) = p2.rsplit_once('\t').unwrap();
        let new_p2 = format!("{head}\to=n;k=cs;c=nA{US}{OBJ}{RS}{runs}{RS}o=n;k=ce;c=nA{US}{OBJ}{RS}o=n;k=cr;c=nA{US}{OBJ}");
        let p1_without_0: String = p1.split(RS).filter(|r| !r.contains(";c=0")).collect::<Vec<_>>().join(&RS.to_string());
        let edited: String = text
            .lines()
            .filter(|l| !l.starts_with("K\t0\t"))
            .map(|l| match l {
                l if l.starts_with("K\t2\t") => l.replace("\t\t1\t", "\t\t\t"),
                l if l.starts_with("P\tp1\t") => p1_without_0.clone(),
                l if l.starts_with("P\tp2\t") => new_p2.clone(),
                l => l.to_string(),
            })
            .chain(["K\tnB\tNiklas\t2026-11-29T23:50:00Z\t1\t\tPasst so.".to_string(), "K\tnA\tNiklas\t2026-11-29T23:51:00Z\t\t\tZweiter Absatz\\nmit zwei Zeilen".to_string()])
            .collect::<Vec<_>>()
            .join("\n");
        let out = write_onto(COMMENTS, &edited).unwrap();
        let back = read_docx(&out).unwrap();
        let k: Vec<&str> = back.lines().filter(|l| l.starts_with("K\t")).collect();
        assert_eq!(k, ["K\t1\tAnna\t0-00-00T00:00:00Z\t\t\tPreis prüfen", "K\t2\tAnna\t0-00-00T00:00:00Z\t\t\tErledigt", "K\t3\tNiklas\t2026-11-29T23:50:00Z\t1\t\tPasst so.", "K\t4\tNiklas\t2026-11-29T23:51:00Z\t\t\tZweiter Absatz\\nmit zwei Zeilen"]);
        let doc = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(!doc.contains("w:id=\"0\""));
        // The reply sits with the comment it answers; the new comment around the second paragraph.
        assert!(doc.contains("<w:commentRangeStart w:id=\"1\"/><w:commentRangeStart w:id=\"3\"/>"));
        assert!(doc.contains("<w:commentReference w:id=\"1\"/></w:r><w:commentRangeEnd w:id=\"3\"/><w:r><w:commentReference w:id=\"3\"/></w:r>"));
        assert!(doc.contains("<w:commentRangeStart w:id=\"4\"/><w:r>") && doc.contains("<w:commentRangeEnd w:id=\"4\"/><w:r><w:commentReference w:id=\"4\"/></w:r>"));
        // Deleting the text a comment is about (with its marks) drops it and its replies.
        let p1_plain: String = p1.split(RS).filter(|r| !r.contains(";c=1") && !r.contains("c=1;")).collect::<Vec<_>>().join(&RS.to_string());
        let cut: String = edited.lines().map(|l| if l.starts_with("P\tp1\t") { p1_plain.clone() } else { l.to_string() }).collect::<Vec<_>>().join("\n");
        let k: Vec<String> = read_docx(&write_onto(COMMENTS, &cut).unwrap()).unwrap().lines().filter(|l| l.starts_with("K\t")).map(|l| l.split('\t').nth(6).unwrap_or("").to_string()).collect();
        assert_eq!(k, ["Erledigt", "Zweiter Absatz\\nmit zwei Zeilen"]);
        // A file without comments gets the parts.
        let d = empty_docx();
        let t = read_docx(&d).unwrap().replace("P\tp1\t\t", &format!("P\tp1\t\to=n;k=cs;c=n1{US}{OBJ}{RS}{US}Hallo{RS}o=n;k=ce;c=n1{US}{OBJ}{RS}o=n;k=cr;c=n1{US}{OBJ}")) + "K\tn1\tAnna\t2026-11-29T00:00:00Z\t\t\tGut\n";
        let out = write_onto(&d, &t).unwrap();
        let zip = Archive::open(&out).unwrap();
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("comments+xml"));
        assert!(zip.text("word/_rels/document.xml.rels").unwrap().unwrap().contains("relationships/comments\""));
        assert!(read_docx(&out).unwrap().contains("K\t0\tAnna\t2026-11-29T00:00:00Z\t\t\tGut"));
    }

    #[test]
    fn own_changes_are_tracked() {
        let empty = empty_docx();
        let base = read_docx(&empty).unwrap();
        assert!(!base.contains("T\ton"));
        let mut lines: Vec<String> = base.lines().filter(|l| !l.starts_with("P\t")).map(str::to_string).collect();
        lines.push("T\ton".into());
        lines.push(format!("P\tn1\t\t{US}Der Preis ist {RS}rv=d;ra=Anna B.;rd=2026-11-30T02:00:00Z{US}100{RS}rv=i;ra=Anna B.;rd=2026-11-30T02:00:00Z{US}120{RS}{US} Euro."));
        let out = write_onto(&empty, &lines.join("\n")).unwrap();
        let zip = Archive::open(&out).unwrap();
        let doc = zip.text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("w:author=\"Anna B.\" w:date=\"2026-11-30T02:00:00Z\""), "{doc}");
        assert!(doc.contains("<w:delText xml:space=\"preserve\">100</w:delText>"));
        assert!(zip.text("word/settings.xml").unwrap().unwrap().contains("<w:trackRevisions/>"));
        // Read back: the file's own tracked changes now, and the setting.
        let back = read_docx(&out).unwrap();
        assert!(back.contains("T\ton"));
        let p = back.lines().find(|l| l.starts_with("P\t")).unwrap();
        assert!(p.contains("lk=1") && p.contains(&format!("rv=d;rx=90000001{US}100")) && p.contains(&format!("rv=i;rx=90000002{US}120")), "{p}");
        let accepted = read_docx(&resolve_revisions(&out, true, None).unwrap()).unwrap();
        let p = accepted.lines().find(|l| l.starts_with("P\t")).unwrap();
        assert!(p.ends_with(&format!("{US}Der Preis ist 120 Euro.")) || (p.contains("120") && !p.contains("100")), "{p}");
        // Turned off again: the setting goes.
        let off = back.replace("T\ton\n", "");
        let out2 = write_onto(&out, &off).unwrap();
        assert!(!Archive::open(&out2).unwrap().text("word/settings.xml").unwrap().unwrap().contains("trackRevisions"));
    }

    /// Saved by LibreOffice with tracked changes: "100" replaced by "120" in
    /// the first paragraph, text added to the second.
    const REVISIONS: &[u8] = include_bytes!("testdata/revisions.docx");

    #[test]
    fn tracked_changes_are_shown_and_settled() {
        let text = read_docx(REVISIONS).unwrap();
        let p: Vec<&str> = text.lines().filter(|l| l.starts_with("P\t")).collect();
        assert_eq!(p[0], format!("P\tp1\ts=Normal;lk=1\t{US}Der Preis beträgt {RS}rv=i;rx=0{US}120{RS}rv=d;rx=1{US}100{RS}{US} Euro."));
        assert!(p[1].ends_with(&format!("{US}Unveränderter Absatz.{RS}rv=i;rx=2{US} Neu hinzugefügt.")));
        // One change at a time: rejecting the deletion of "100" keeps it, the rest stays tracked.
        let one = read_docx(&resolve_revisions(REVISIONS, false, Some("1")).unwrap()).unwrap();
        let p1: Vec<&str> = one.lines().filter(|l| l.starts_with("P\t")).collect();
        assert_eq!(p1[0], format!("P\tp1\ts=Normal;lk=1\t{US}Der Preis beträgt {RS}rv=i;rx=0{US}120{RS}{US}100 Euro."));
        assert!(p1[1].contains("rv=i;rx=2"));
        let accepted = read_docx(&resolve_revisions(REVISIONS, true, None).unwrap()).unwrap();
        let p: Vec<&str> = accepted.lines().filter(|l| l.starts_with("P\t")).collect();
        assert!(p[0].contains("Der Preis beträgt ") && p[0].contains("120") && !p[0].contains("100") && !p[0].contains("lk=1"), "{}", p[0]);
        assert!(p[1].contains(" Neu hinzugefügt."));
        let rejected = read_docx(&resolve_revisions(REVISIONS, false, None).unwrap()).unwrap();
        let p: Vec<&str> = rejected.lines().filter(|l| l.starts_with("P\t")).collect();
        assert!(p[0].contains("100") && !p[0].contains("120") && !p[0].contains("lk=1"), "{}", p[0]);
        assert!(!p[1].contains("Neu hinzugefügt"));
    }

    #[test]
    fn new_documents() {
        let d = empty_docx();
        let text = read_docx(&d).unwrap();
        assert!(text.contains("P\tp1\t\t"));
        let edited = text.replace("P\tp1\t\t", &format!("P\tp1\ts=Heading1\t{US}Titel\nP\tn2\tl=n:0\t{US}Eins"));
        let out = write_onto(&d, &edited).unwrap();
        let back = read_docx(&out).unwrap();
        assert!(back.contains(&format!("s=Heading1\t{US}Titel")) || back.contains("Titel"));
        let zip = Archive::open(&out).unwrap();
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("numbering.xml"));
        assert!(zip.text("word/_rels/document.xml.rels").unwrap().unwrap().contains("numbering.xml"));
        assert!(media(FILE, "word/media/image1.png").is_some_and(|(b, ct)| ct == "image/png" && b.starts_with(b"\x89PNG")));
        assert!(media(FILE, "word/document.xml").is_none());
    }

    #[test]
    fn page_setup_is_written() {
        let d = empty_docx();
        let text = read_docx(&d).unwrap();
        let g = text.lines().find(|l| l.starts_with("G\t")).unwrap().to_string();
        assert_eq!(g.split('\t').count(), 9, "{g}");
        // Landscape A4 with narrow margins and two columns.
        let edited = text.replace(&g, "G\t16838\t720\t720\t11906\t720\t720\tlandscape\t2");
        let out = write_onto(&d, &edited).unwrap();
        let back = read_docx(&out).unwrap();
        assert!(back.contains("G\t16838\t720\t720\t11906\t720\t720\tlandscape\t2"), "{back}");
        let xml = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        let sect = &xml[xml.rfind("<w:sectPr").unwrap()..];
        let order: Vec<usize> = ["<w:pgSz", "<w:pgMar", "<w:cols"].iter().map(|t| sect.find(t).unwrap()).collect();
        assert!(order.windows(2).all(|p| p[0] < p[1]), "{sect}");
        if let Some(grid) = sect.find("<w:docGrid") {
            assert!(order[2] < grid, "{sect}");
        }
        // Back to one column.
        let one = back.replace("landscape\t2", "landscape\t1");
        assert!(read_docx(&write_onto(&out, &one).unwrap()).unwrap().contains("landscape\t1"));
        // An old session line (three fields) keeps the page.
        let old = text.replace(&g, &g.split('\t').take(4).collect::<Vec<_>>().join("\t"));
        let kept = read_docx(&write_onto(&d, &old).unwrap()).unwrap();
        assert!(kept.contains(&g), "{kept}");
    }

    #[test]
    fn tables_of_contents() {
        let d = empty_docx();
        let text = read_docx(&d).unwrap();
        let edited = text.replace("P\tp1\t\t", &format!("B\tnt1\tk=toc\t\nP\tp1\ts=Heading1\t{US}Einleitung\nP\tn2\t\t{US}Text\nP\tn3\ts=Heading2\t{US}Teil <A>"));
        let out = write_onto(&d, &edited).unwrap();
        let xml = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(xml.contains("TOC \\o") && xml.contains("Table of Contents") && xml.contains("Teil &lt;A&gt;"), "{xml}");
        assert!(xml.find("<w:sdt>").unwrap() < xml.find("Einleitung").unwrap());
        let back = read_docx(&out).unwrap();
        let b = back.lines().find(|l| l.starts_with("B\t")).unwrap();
        assert!(b.contains("k=toc") && b.contains("Einleitung"), "{b}");
        // Kept as it is when written again.
        let again = write_onto(&out, &back).unwrap();
        assert!(Archive::open(&again).unwrap().text("word/document.xml").unwrap().unwrap().contains("TOC \\o"));
    }

    #[test]
    fn footnotes_are_added() {
        // A file with footnotes: the new one gets the next id.
        let text = read_docx(FILE).unwrap();
        assert!(text.lines().any(|l| l.starts_with("F\t") && l.len() > 4), "{text}");
        assert!(text.contains("fn=2;k=fn"), "{text}");
        let p = text.lines().find(|l| l.starts_with("P\t") && l.contains("Zweiter")).unwrap();
        let edited = text.replace(p, &format!("{p}{RS}o=n;k=fn;fn=nf1{US}\u{fffc}")) + "F\tnf1\tQuelle: <Messe>\nF\tnf2\tohne Zeichen\n";
        let out = write_onto(FILE, &edited).unwrap();
        let zip = Archive::open(&out).unwrap();
        let notes = zip.text("word/footnotes.xml").unwrap().unwrap();
        assert!(notes.contains("Quelle: &lt;Messe&gt;") && !notes.contains("ohne Zeichen"), "{notes}");
        let back = read_docx(&out).unwrap();
        assert!(back.lines().any(|l| l.starts_with("F\t") && l.ends_with("Quelle: <Messe>")), "{back}");
        // A file without: the part is made.
        let d = empty_docx();
        let t = read_docx(&d).unwrap();
        let e = t.replace("P\tp1\t\t", &format!("P\tp1\t\t{US}Text{RS}o=n;k=fn;fn=nf1{US}\u{fffc}")) + "F\tnf1\tErste\n";
        let out = write_onto(&d, &e).unwrap();
        let zip = Archive::open(&out).unwrap();
        assert!(zip.text("word/footnotes.xml").unwrap().unwrap().contains("Erste"));
        assert!(zip.text("word/_rels/document.xml.rels").unwrap().unwrap().contains("footnotes.xml"));
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("footnotes+xml"));
        assert!(read_docx(&out).unwrap().contains("F\t1\tErste"));
    }

    #[test]
    fn endnotes_line_numbers_page_colour_and_watermark() {
        for d in [empty_docx(), FILE.to_vec()] {
            let t = read_docx(&d).unwrap();
            assert!(!t.contains("\nV\t"));
            let g = t.lines().find(|l| l.starts_with("G\t")).unwrap();
            let p = t.lines().find(|l| l.starts_with("P\t")).unwrap();
            let e = t.replace(g, &format!("{g}\t1")).replace(p, &format!("{p}{RS}o=n;k=en;en=ne1{US}\u{fffc}{RS}o=n;k=colbr{US}\u{fffc}\nP\tnsx\tsx=n\t{US}Neu")) + "E\tne1\tAm Ende\nV\tFFF2CC\tENTWURF\n";
            let out = write_onto(&d, &e).unwrap();
            let zip = Archive::open(&out).unwrap();
            let doc = zip.text("word/document.xml").unwrap().unwrap();
            assert!(doc.contains("<w:background w:color=\"FFF2CC\"/>") && doc.contains("w:lnNumType") && doc.contains("w:endnoteReference"), "{doc}");
            assert!(zip.text("word/endnotes.xml").unwrap().unwrap().contains("Am Ende"));
            assert!(zip.text("word/settings.xml").unwrap().unwrap().contains("displayBackgroundShape"));
            let back = read_docx(&out).unwrap();
            assert!(back.contains("k=colbr"), "{back}");
            assert!(doc.contains("<w:type w:val=\"nextPage\"/>") && doc.contains("<w:br w:type=\"column\"/>"), "{doc}");
            assert!(back.contains("V\tFFF2CC\tENTWURF") && back.contains("E\t1\tAm Ende"), "{back}");
            assert!(back.lines().find(|l| l.starts_with("G\t")).unwrap().ends_with("\t1"));
            // The header stays editable with a watermark; both go again.
            let r = back.lines().find(|l| l.starts_with("R\th\t")).unwrap();
            assert!(r.ends_with("\te"), "{r}");
            let off = back.replace("V\tFFF2CC\tENTWURF\n", "").replace(r, "R\th\tKopf\te");
            let out2 = write_onto(&out, &off).unwrap();
            let b2 = read_docx(&out2).unwrap();
            assert!(!b2.contains("\nV\t") && b2.contains("R\th\tKopf\te"), "{b2}");
        }
    }

    #[test]
    fn drop_caps_and_hyphenation() {
        for d in [empty_docx(), FILE.to_vec()] {
            let t = read_docx(&d).unwrap();
            let p = t.lines().find(|l| l.starts_with("P\t")).unwrap();
            let e = t.replace(p, &format!("P\tndc\tdc=d3\tsz=66{US}D\n{p}")) + "Z\ton\n";
            let out = write_onto(&d, &e).unwrap();
            let zip = Archive::open(&out).unwrap();
            let doc = zip.text("word/document.xml").unwrap().unwrap();
            assert!(doc.contains("w:dropCap=\"drop\" w:lines=\"3\"") && doc.contains("w:lineRule=\"exact\""), "{doc}");
            let st = zip.text("word/settings.xml").unwrap().unwrap_or_default();
            assert!(setting_on(&st, "autoHyphenation"), "{st}");
            let back = read_docx(&out).unwrap();
            assert!(back.lines().any(|l| l.starts_with("P\t") && l.contains("dc=d3")), "{back}");
            assert!(back.lines().any(|l| l == "Z\ton"), "{back}");
            // Both go again.
            let dl = back.lines().find(|l| l.contains("dc=d3")).unwrap();
            let off = back.replace(dl, &dl.replace("dc=d3", "dc=")).replace("Z\ton\n", "");
            let out2 = write_onto(&out, &off).unwrap();
            let zip2 = Archive::open(&out2).unwrap();
            assert!(!zip2.text("word/document.xml").unwrap().unwrap().contains("dropCap"));
            assert!(!zip2.text("word/settings.xml").unwrap().unwrap().contains("autoHyphenation"));
        }
    }

    #[test]
    fn equations() {
        let t = read_docx(FILE).unwrap();
        let p = t.lines().find(|l| l.starts_with("P\t")).unwrap();
        let e = t.replace(p, &format!("{p}{RS}o=n;k=eq;m={}{US}\u{fffc}", crate::mathlin::enc("x=(a+b)/2")));
        let out = write_onto(FILE, &e).unwrap();
        let doc = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("<m:oMath xmlns:m=") && doc.contains("<m:f>"), "{doc}");
        let back = read_docx(&out).unwrap();
        assert!(back.contains("k=eq;m=x%3D(a+b)/2;o=") || back.contains(&format!("k=eq;m={}", crate::mathlin::enc("x=(a+b)/2"))), "{back}");
    }

    #[test]
    fn citations_bibliography_and_index() {
        for d in [empty_docx(), FILE.to_vec()] {
            let t = read_docx(&d).unwrap();
            let p = t.lines().find(|l| l.starts_with("P\t")).unwrap();
            let src = "C\tMül20\tBook\tMüller, Anna\tMessebau heute\t2020\tVerlag X\tBerlin\t\t\n";
            let e = t.replace(p, &format!("{p}{RS}o=n;k=cit;c=Mül20{US}\u{fffc}{RS}o=n;k=xe;c=Messe{US}\u{fffc}\nB\tnb1\tk=bib;h=Literatur\t\nB\tni1\tk=idx\t")) + src;
            let out = write_onto(&d, &e).unwrap();
            let zip = Archive::open(&out).unwrap();
            let doc = zip.text("word/document.xml").unwrap().unwrap();
            assert!(doc.contains("CITATION Mül20") && doc.contains("(Müller, 2020)") && doc.contains("XE &quot;Messe&quot;") || doc.contains("XE \"Messe\""), "{doc}");
            assert!(doc.contains("BIBLIOGRAPHY") && doc.contains("Müller, A. (2020). Messebau heute. Berlin: Verlag X.") && doc.contains("INDEX") && doc.contains(">Messe<"), "{doc}");
            assert!(zip.text("customXml/item1.xml").unwrap().unwrap().contains("<b:Tag>Mül20</b:Tag>"));
            assert!(zip.text("word/_rels/document.xml.rels").unwrap().unwrap().contains("Target=\"../customXml/item1.xml\""));
            assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("customXmlProperties"));
            let back = read_docx(&out).unwrap();
            assert!(back.contains(src.trim_end()), "{back}");
            assert!(back.contains("c=Mül20;k=cit") && back.contains("c=Messe;k=xe") && back.contains("k=bib") && back.contains("k=idx"), "{back}");
            // Another source later goes into the same part.
            let more = format!("{back}C\tWeb1\tInternetSite\tOndura\tHilfe\t\t\t\thttps://example.org\t\n");
            let out2 = write_onto(&out, &more).unwrap();
            let z2 = Archive::open(&out2).unwrap();
            assert!(z2.text("customXml/item1.xml").unwrap().unwrap().contains("Web1") && z2.text("customXml/item2.xml").unwrap().is_none());
            assert_eq!(read_docx(&out2).unwrap().lines().filter(|l| l.starts_with("C\t")).count(), 2);
        }
    }

    #[test]
    fn pictures_are_resized() {
        let text = read_docx(FILE).unwrap();
        let line = text.lines().find(|l| l.contains("k=img")).unwrap();
        let run = line.split(RS).find(|r| r.contains("k=img")).unwrap();
        let p = props(run.split(US).next().unwrap());
        let (w, h): (u64, u64) = (p["w"].parse().unwrap(), p["hh"].parse().unwrap());
        let mut q = p.clone();
        q.insert("w".into(), (w * 2).to_string());
        q.insert("hh".into(), (h * 2).to_string());
        let new_run = format!("{}{US}{}", props_text(&q, &RUN_KEYS), run.split(US).nth(1).unwrap());
        let edited = text.replace(line, &line.replace(run, &new_run));
        let back = read_docx(&write_onto(FILE, &edited).unwrap()).unwrap();
        let bp = props(back.lines().flat_map(|l| l.split(RS)).find(|r| r.contains("k=img")).unwrap().split(US).next().unwrap());
        assert_eq!((bp["w"].as_str(), bp["hh"].as_str()), ((w * 2).to_string().as_str(), (h * 2).to_string().as_str()));
    }

    #[test]
    fn paragraph_spacing() {
        let text = read_docx(FILE).unwrap();
        let line = text.lines().find(|l| l.starts_with("P\t") && l.contains("Zweiter")).unwrap();
        let (head, rest) = line.split_at(line.find("\t").unwrap() + 1);
        let mut f: Vec<&str> = rest.splitn(3, '\t').collect();
        let mut pp = props(f[1]);
        pp.insert("sb".into(), "24".into());
        pp.insert("sa".into(), "0".into());
        let np = props_text(&pp, &PARA_KEYS);
        f[1] = &np;
        let edited = text.replace(line, &format!("{head}{}", f.join("\t")));
        let out = write_onto(FILE, &edited).unwrap();
        let back = read_docx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("P\t") && l.contains("Zweiter")).unwrap();
        let bp = props(bl.split('\t').nth(2).unwrap());
        assert_eq!((bp.get("sb").map(String::as_str), bp.get("sa").map(String::as_str)), (Some("24"), Some("0")), "{bl}");
        assert!(Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap().contains("w:before=\"360\""));
    }

    #[test]
    fn paragraph_indents_and_borders() {
        let text = read_docx(FILE).unwrap();
        let line = text.lines().find(|l| l.starts_with("P\t") && l.contains("Zweiter")).unwrap();
        let (head, rest) = line.split_at(line.find("\t").unwrap() + 1);
        let mut f: Vec<&str> = rest.splitn(3, '\t').collect();
        let mut pp = props(f[1]);
        pp.insert("il".into(), "48".into());
        pp.insert("fi".into(), "-24".into());
        pp.insert("bd".into(), "box".into());
        let np = props_text(&pp, &PARA_KEYS);
        f[1] = &np;
        let edited = text.replace(line, &format!("{head}{}", f.join("\t")));
        let out = write_onto(FILE, &edited).unwrap();
        let doc = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(doc.contains("w:left=\"720\"") && doc.contains("w:hanging=\"360\"") && doc.contains("<w:pBdr>"), "{doc}");
        let back = read_docx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("P\t") && l.contains("Zweiter")).unwrap();
        let bp = props(bl.split('\t').nth(2).unwrap());
        assert_eq!((bp.get("il").map(String::as_str), bp.get("fi").map(String::as_str), bp.get("bd").map(String::as_str)), (Some("48"), Some("-24"), Some("box")), "{bl}");
        // Taking them away again; a line without the keys (an older session) leaves them.
        let mut pp2 = bp.clone();
        pp2.insert("bd".into(), "none".into());
        pp2.insert("il".into(), "0".into());
        pp2.remove("fi");
        let line2 = bl.to_string();
        let (h2, r2) = line2.split_at(line2.find("\t").unwrap() + 1);
        let mut f2: Vec<&str> = r2.splitn(3, '\t').collect();
        let np2 = props_text(&pp2, &PARA_KEYS);
        f2[1] = &np2;
        let out2 = write_onto(&out, &back.replace(&line2, &format!("{h2}{}", f2.join("\t")))).unwrap();
        let doc2 = Archive::open(&out2).unwrap().text("word/document.xml").unwrap().unwrap();
        assert!(!doc2.contains("<w:pBdr>") && doc2.contains("w:left=\"0\"") && doc2.contains("w:hanging=\"360\""), "{doc2}");
    }

    #[test]
    fn table_cells_are_shaded() {
        let text = read_docx(FILE).unwrap();
        let set = |text: &str, val: &str| -> String {
            text.lines()
                .map(|l| {
                    let f: Vec<&str> = l.splitn(4, '\t').collect();
                    if f.len() == 4 && f[0] == "P" && f[2].split(';').any(|p| p.starts_with("t=") && p.ends_with(":1:0")) {
                        let mut pp = props(f[2]);
                        pp.insert("sh".into(), val.into());
                        format!("P\t{}\t{}\t{}", f[1], props_text(&pp, &PARA_KEYS), f[3])
                    } else {
                        l.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let out = write_onto(FILE, &set(&text, "FFF2CC")).unwrap();
        let back = read_docx(&out).unwrap();
        assert!(back.lines().any(|l| l.contains(":1:0;") && l.contains("sh=FFF2CC") || l.contains(":1:0") && l.contains("sh=FFF2CC")), "{back}");
        let xml = Archive::open(&out).unwrap().text("word/document.xml").unwrap().unwrap();
        let shd = xml.find("w:fill=\"FFF2CC\"").unwrap();
        let tcpr_end = xml[shd..].find("</w:tcPr>").unwrap();
        assert!(!xml[shd..shd + tcpr_end].contains("tcW"), "shading after the width");
        let cleared = read_docx(&write_onto(&out, &set(&back, "none")).unwrap()).unwrap();
        assert!(!cleared.contains("sh=FFF2CC"));
    }
}
