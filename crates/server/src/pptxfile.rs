//! PowerPoint presentations (pptx) edited in the browser.
//!
//! While a presentation is open its slides live in a collaborative document
//! as text, one JSON line per entry (see `read_pptx`):
//!
//! - `F {"w","h"}` — slide size in points.
//! - `L {"id","name","bg","items","ph"}` — a slide layout (read only): its
//!   background, what it and its master draw on every slide (`items`), and
//!   its placeholders (`ph`, for new slides).
//! - `M {"id","bg","fh","fb"}` — a slide master: its background colour
//!   and its theme's heading (`fh`) and body (`fb`) fonts. Changed values
//!   are written into the master and its theme. Layouts that draw the
//!   master's background say so with `"mbg": true`.
//! - `S {"id","o","from","l","bg","hide","nm","notes","nz","tr","adv"}` — a slide,
//!   in the order shown: `o` its part in the file (none for new slides),
//!   `from` the slide a new one was copied from, `l` its layout, `hide`
//!   hidden in the show, `nm` without the master's drawings, `notes` the
//!   speaker notes (`nz`: the file has a notes page for it; one is made
//!   when notes are written), `tr` its transition, `adv` seconds after
//!   which it moves on by itself.
//! - `E {"id","s","k",...}` — an element of slide `s`, in drawing order: `k`
//!   is `sp` (shape or text box), `pic`, `line` or `obj` (groups, tables,
//!   charts and other things kept as they are); position and size `x`, `y`,
//!   `w`, `h` in points, `rot` degrees, `fh`/`fv` flips; for shapes `geom`,
//!   `fill`, `line`, `lw`, text `paras` with runs; `src` of a picture; `ref`
//!   the element's id on the slide it came from; `ph`/`phi` placeholder type
//!   and index; `va` the text's own vertical anchor (`t`, `ctr`, `b`);
//!   `def` the text look it inherits (read only, for showing).
//!
//! Text keeps only what the file states: a run's `b`, `i`, `u`, `s`, `sz`
//! (points), `c` (colour), `f` (font), `hl` (highlight), `bl` (baseline
//! shift in percent), `sp` (character spacing, points) and `cap` (`all`,
//! `small`) are set when the file sets them, as are a paragraph's `ls`
//! (line spacing, multiple), `sb`/`sa` (space before/after, points);
//! `x` is the run (or paragraph) of the file it came from, whose other
//! settings are kept when writing back.
//!
//! Writing back starts from the original package: unchanged elements keep
//! their XML, changed ones get their position, fill, outline and text
//! replaced in place, new ones are added; slides are added, copied, removed
//! and reordered in the presentation part. Masters, layouts, themes,
//! transitions, animations, charts and everything else stay.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::sheetfile::part_path;
use crate::xlsxkeep::{events, rels_of, rels_path, unescape, EvKind};
use crate::zipread::{write, Archive, OutEntry};

const EMU: f64 = 12700.0;

fn pt(emu: f64) -> f64 {
    (emu / EMU * 100.0).round() / 100.0
}

fn emu(points: f64) -> i64 {
    (points * EMU).round() as i64
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

// ---------------------------------------------------------------------------
// A small XML tree over the event list (with byte positions, for patching).

#[derive(Debug, Clone, Default)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    kids: Vec<Node>,
    text: String,
    start: usize,
    end: usize,
}

impl Node {
    fn local(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }
    fn attr(&self, l: &str) -> Option<String> {
        self.attrs.iter().find(|(k, _)| k.rsplit(':').next() == Some(l) && !(l != "id" && k.starts_with("xmlns"))).map(|(_, v)| unescape(v))
    }
    fn child(&self, l: &str) -> Option<&Node> {
        self.kids.iter().find(|k| k.local() == l)
    }
    fn children<'a>(&'a self, l: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.kids.iter().filter(move |k| k.local() == l)
    }
    fn path(&self, p: &[&str]) -> Option<&Node> {
        let mut n = self;
        for s in p {
            n = n.child(s)?;
        }
        Some(n)
    }
    /// All text below (a:t elements).
    fn all_text(&self) -> String {
        if self.local() == "t" {
            return self.text.clone();
        }
        self.kids.iter().map(Node::all_text).collect()
    }
    fn num(&self, l: &str) -> Option<f64> {
        self.attr(l)?.parse().ok()
    }
    /// Whether an element of that local name is anywhere below.
    fn find_local(&self, l: &str) -> bool {
        self.kids.iter().any(|k| k.local() == l || k.find_local(l))
    }
}

fn tree(xml: &str) -> Result<Node> {
    let evs = events(xml)?;
    let mut stack: Vec<Node> = vec![Node { name: "#doc".into(), start: 0, end: xml.len(), ..Default::default() }];
    for e in &evs {
        match &e.kind {
            EvKind::Open { name, attrs } => stack.push(Node { name: name.clone(), attrs: attrs.clone(), start: e.start, ..Default::default() }),
            EvKind::Empty { name, attrs } => {
                let n = Node { name: name.clone(), attrs: attrs.clone(), start: e.start, end: e.end, ..Default::default() };
                if let Some(top) = stack.last_mut() {
                    top.kids.push(n);
                }
            }
            EvKind::Close { .. } => {
                if stack.len() > 1 {
                    let mut n = stack.pop().unwrap_or_default();
                    n.end = e.end;
                    if let Some(top) = stack.last_mut() {
                        top.kids.push(n);
                    }
                }
            }
            EvKind::Other => {
                let raw = &xml[e.start..e.end];
                if !raw.starts_with('<')
                    && let Some(top) = stack.last_mut()
                {
                    top.text.push_str(&unescape(raw));
                }
            }
        }
    }
    let mut doc = stack.into_iter().next().unwrap_or_default();
    doc.end = xml.len();
    Ok(doc)
}

fn x(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// The text form

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Size {
    w: f64,
    h: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub(crate) struct Bg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    c: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    img: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Run {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<usize>,
    #[serde(default)]
    t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    b: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    u: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    c: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    f: Option<String>,
    /// Highlight colour behind the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hl: Option<String>,
    /// Baseline shift in percent: positive raises (superscript), negative lowers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bl: Option<f64>,
    /// Extra space between characters, in points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sp: Option<f64>,
    /// Capitals: `all` or `small`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cap: Option<String>,
    /// A field (slide number, date): its text is filled in by the viewer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fld: bool,
    /// The field's kind (`slidenum`, `datetime1`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ft: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Para {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<usize>,
    /// Alignment `l`, `c`, `r`, `j` when the paragraph sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    lvl: u8,
    /// Bullet when the paragraph sets one: "" none, a character, or "1." numbered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bu: Option<String>,
    /// Line spacing as a multiple of single lines, when the paragraph sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ls: Option<f64>,
    /// Space before and after the paragraph, in points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sa: Option<f64>,
    #[serde(default)]
    runs: Vec<Run>,
}

fn is_zero(v: &u8) -> bool {
    *v == 0
}

/// What text in an element looks like unless it says otherwise, per level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Def {
    sz: Vec<f64>,
    a: Vec<String>,
    bu: Vec<String>,
    #[serde(default)]
    c: String,
    #[serde(default)]
    f: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    b: bool,
    /// Vertical anchor `t`, `ctr`, `b`, and insets (left, top, right, bottom).
    #[serde(default)]
    anchor: String,
    #[serde(default)]
    ins: [f64; 4],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Cell {
    #[serde(default)]
    paras: Vec<Para>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fill: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Table {
    cols: Vec<f64>,
    rows: Vec<f64>,
    cells: Vec<Vec<Cell>>,
    /// The file's row each row stands for (`null` = a new row looking like
    /// the row before it). Empty while the rows are the file's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ro: Vec<Option<usize>>,
    /// The same for columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    co: Vec<Option<usize>>,
    /// Merged cells: rows and columns stay as they are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fixed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Elem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    s: String,
    k: String,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    reference: Option<u32>,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    w: f64,
    #[serde(default)]
    h: f64,
    #[serde(default, skip_serializing_if = "is_zero_f")]
    rot: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fh: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fv: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    geom: Option<String>,
    /// "none" or a colour; unset when the element doesn't say (inherited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ph: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paras: Option<Vec<Para>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    def: Option<Def>,
    /// The element's own vertical text anchor (`t`, `ctr`, `b`), when it sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    va: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    src: Option<String>,
    /// What a kept object is (group, table, chart, …), for showing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    what: Option<String>,
    /// Fill and outline colours from the shape's theme style (read only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sl: Option<String>,
    /// Drawings inside a group (read only, slide coordinates).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kids: Vec<Elem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tbl: Option<Table>,
    /// A chart's kind, title and cached values, for drawing it (read only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chart: Option<serde_json::Value>,
}

fn is_zero_f(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Placeholder {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idx: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    def: Def,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Layout {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    bg: Bg,
    /// The background is the master's (the layout has none of its own).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mbg: bool,
    #[serde(default)]
    items: Vec<Elem>,
    #[serde(default)]
    master: Vec<Elem>,
    #[serde(default)]
    ph: Vec<Placeholder>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Slide {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    o: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default)]
    l: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bg: Option<Bg>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hide: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    nm: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    notes: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    nz: bool,
    /// Transition to the slide: `fade`, `push`, `wipe`, `cover`, `split`,
    /// `zoom`, `dissolve`, `cut` or another kind the file names.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    tr: String,
    /// Moves on by itself after this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adv: Option<f64>,
    /// Effects in order: entrance (`appear`, `fade`, `fly`, `wipe`, `zoom`,
    /// `float`; others the file names `e<preset>`), emphasis (`pulse`,
    /// `spin`; others `m<preset>`), exit (`out`: fade out, `vanish`; others
    /// `x<preset>`), `play` (a sound starts) and motion paths (`path:<ms>:<path>`, the path in
    /// fractions of the slide as PowerPoint writes it). Effects of the file
    /// this editor doesn't write (`ae` false) are shown and played only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    an: Vec<Anim>,
    /// The file's animations are simple enough to be changed here.
    #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
    ae: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct Anim {
    /// The element.
    e: String,
    k: String,
    /// Starts `with` the previous effect or `after` it; on a click otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    w: String,
}

/// An effect as read and written: shape id, kind, trigger.
type Effect = (u32, String, String);

/// Kind → (preset class, preset id, subtype).
fn preset_of(kind: &str) -> (&'static str, u32, u32) {
    match kind {
        "appear" => ("entr", 1, 0),
        "fly" => ("entr", 2, 4),
        "wipe" => ("entr", 22, 8),
        "zoom" => ("entr", 53, 16),
        "float" => ("entr", 42, 0),
        "pulse" => ("emph", 26, 0),
        "spin" => ("emph", 8, 0),
        "out" => ("exit", 10, 0),
        "vanish" => ("exit", 1, 0),
        "play" => ("mediacall", 1, 0),
        _ => ("entr", 10, 0),
    }
}

fn kind_of(class: &str, preset: &str) -> Option<String> {
    Some(match (class, preset) {
        ("entr", "1") => "appear".into(),
        ("entr", "10") => "fade".into(),
        ("entr", "2") => "fly".into(),
        ("entr", "22") => "wipe".into(),
        ("entr", "53") => "zoom".into(),
        ("entr", "42") => "float".into(),
        ("emph", "26") => "pulse".into(),
        ("emph", "8") => "spin".into(),
        ("exit", "10") => "out".into(),
        ("exit", "1") => "vanish".into(),
        ("mediacall", "1") => "play".into(),
        _ => return None,
    })
}

/// A slide master's settings the editor can change (see the `M` line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
struct MasterLine {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bg: Option<String>,
    #[serde(default)]
    fh: String,
    #[serde(default)]
    fb: String,
}

#[derive(Debug, Default)]
struct State {
    size: Size,
    masters: Vec<MasterLine>,
    layouts: Vec<Layout>,
    slides: Vec<Slide>,
    elems: Vec<Elem>,
}

impl State {
    fn parse(text: &str) -> State {
        let mut s = State::default();
        for line in text.lines() {
            let Some((tag, rest)) = line.split_once(' ') else { continue };
            match tag {
                "F" => s.size = serde_json::from_str(rest).unwrap_or_default(),
                "L" => s.layouts.extend(serde_json::from_str::<Layout>(rest).ok()),
                "M" => s.masters.extend(serde_json::from_str::<MasterLine>(rest).ok()),
                "S" => s.slides.extend(serde_json::from_str::<Slide>(rest).ok()),
                "E" => s.elems.extend(serde_json::from_str::<Elem>(rest).ok()),
                _ => {}
            }
        }
        s
    }
    fn text(&self) -> String {
        let mut out = format!("F {}\n", j(&self.size));
        for m in &self.masters {
            out.push_str(&format!("M {}\n", j(m)));
        }
        for l in &self.layouts {
            out.push_str(&format!("L {}\n", j(l)));
        }
        for sl in &self.slides {
            out.push_str(&format!("S {}\n", j(sl)));
        }
        for e in &self.elems {
            out.push_str(&format!("E {}\n", j(e)));
        }
        out
    }
}

fn j<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Colours, fonts and inherited text looks

#[derive(Debug, Clone, Default)]
struct Theme {
    scheme: HashMap<String, String>,
    major: String,
    minor: String,
}

/// A master's colour map applied to its theme.
#[derive(Debug, Clone, Default)]
struct Colors {
    theme: Theme,
    map: HashMap<String, String>,
}

fn read_theme(xml: Option<String>) -> Theme {
    let mut t = Theme { major: "Calibri".into(), minor: "Calibri".into(), ..Default::default() };
    let Some(root) = xml.and_then(|x| tree(&x).ok()) else { return t };
    let Some(th) = root.child("theme") else { return t };
    if let Some(cs) = th.path(&["themeElements", "clrScheme"]) {
        for k in &cs.kids {
            if let Some(c) = k.kids.first().and_then(|c| base_color(c, &Colors::default())) {
                t.scheme.insert(k.local().to_string(), c);
            }
        }
    }
    if let Some(fs) = th.path(&["themeElements", "fontScheme"]) {
        if let Some(f) = fs.path(&["majorFont", "latin"]).and_then(|l| l.attr("typeface")) {
            t.major = f;
        }
        if let Some(f) = fs.path(&["minorFont", "latin"]).and_then(|l| l.attr("typeface")) {
            t.minor = f;
        }
    }
    t
}

impl Colors {
    fn scheme(&self, name: &str) -> Option<String> {
        let mapped = self.map.get(name).cloned().unwrap_or_else(|| match name {
            "bg1" => "lt1".into(),
            "bg2" => "lt2".into(),
            "tx1" => "dk1".into(),
            "tx2" => "dk2".into(),
            other => other.into(),
        });
        self.theme.scheme.get(&mapped).cloned()
    }
    fn font(&self, f: &str) -> String {
        match f {
            "+mj-lt" | "+mj-ea" | "+mj-cs" => self.theme.major.clone(),
            "+mn-lt" | "+mn-ea" | "+mn-cs" => self.theme.minor.clone(),
            other => other.to_string(),
        }
    }
}

const PRESET: &[(&str, &str)] = &[("black", "000000"), ("white", "ffffff"), ("red", "ff0000"), ("green", "008000"), ("blue", "0000ff"), ("yellow", "ffff00"), ("gray", "808080"), ("grey", "808080"), ("orange", "ffa500"), ("darkBlue", "00008b"), ("darkRed", "8b0000"), ("darkGray", "a9a9a9"), ("lightGray", "d3d3d3")];

/// A colour element (`srgbClr`, `schemeClr`, …) with its modifiers, as "#rrggbb".
fn base_color(c: &Node, cx: &Colors) -> Option<String> {
    let hex = match c.local() {
        "srgbClr" => c.attr("val")?,
        "schemeClr" => cx.scheme(&c.attr("val")?)?.trim_start_matches('#').to_string(),
        "sysClr" => c.attr("lastClr").unwrap_or_else(|| if c.attr("val").as_deref() == Some("window") { "ffffff".into() } else { "000000".into() }),
        "prstClr" => PRESET.iter().find(|(n, _)| Some(*n) == c.attr("val").as_deref()).map(|(_, v)| v.to_string())?,
        "scrgbClr" => {
            let p = |k: &str| ((c.num(k).unwrap_or(0.0) / 100000.0).clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round() as u8;
            format!("{:02x}{:02x}{:02x}", p("r"), p("g"), p("b"))
        }
        _ => return None,
    };
    let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()?;
    let mut rgb = [((v >> 16) & 255) as f64 / 255.0, ((v >> 8) & 255) as f64 / 255.0, (v & 255) as f64 / 255.0];
    for m in &c.kids {
        let val = m.num("val").unwrap_or(100000.0) / 100000.0;
        match m.local() {
            "lumMod" | "lumOff" => {
                let (h, s, mut l) = to_hsl(rgb);
                if m.local() == "lumMod" { l *= val } else { l += val }
                rgb = from_hsl(h, s, l.clamp(0.0, 1.0));
            }
            "tint" => rgb = rgb.map(|x| x * val + (1.0 - val)),
            "shade" => rgb = rgb.map(|x| x * val),
            _ => {}
        }
    }
    let b = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!("#{:02x}{:02x}{:02x}", b(rgb[0]), b(rgb[1]), b(rgb[2])))
}

fn to_hsl([r, g, b]: [f64; 3]) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r { (g - b) / d + if g < b { 6.0 } else { 0.0 } } else if max == g { (b - r) / d + 2.0 } else { (r - g) / d + 4.0 };
    (h / 6.0, s, l)
}

fn from_hsl(h: f64, s: f64, l: f64) -> [f64; 3] {
    if s == 0.0 {
        return [l; 3];
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f64| {
        if t < 0.0 { t += 1.0 }
        if t > 1.0 { t -= 1.0 }
        if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t } else if t < 0.5 { q } else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 } else { p }
    };
    [f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0)]
}

const FILLS: [&str; 6] = ["noFill", "solidFill", "gradFill", "blipFill", "pattFill", "grpFill"];

/// The fill a node states: "none", a colour, or None when it says nothing.
fn fill_of(n: &Node, cx: &Colors) -> Option<String> {
    let f = n.kids.iter().find(|k| FILLS.contains(&k.local()))?;
    match f.local() {
        "noFill" => Some("none".into()),
        "solidFill" => f.kids.first().and_then(|c| base_color(c, cx)),
        "gradFill" => f.path(&["gsLst"]).and_then(|g| g.kids.first()).and_then(|gs| gs.kids.first()).and_then(|c| base_color(c, cx)),
        "pattFill" => f.child("fgClr").and_then(|g| g.kids.first()).and_then(|c| base_color(c, cx)),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct Lvl {
    algn: Option<String>,
    sz: Option<f64>,
    b: Option<bool>,
    c: Option<String>,
    f: Option<String>,
    bu: Option<String>,
}

type Lvls = Vec<Lvl>;

fn bullet_of(p: &Node) -> Option<String> {
    if p.child("buNone").is_some() {
        Some(String::new())
    } else if let Some(c) = p.child("buChar") {
        Some(c.attr("char").unwrap_or_else(|| "•".into()))
    } else if p.child("buAutoNum").is_some() {
        Some("1.".into())
    } else {
        None
    }
}

fn algn_of(p: &Node) -> Option<String> {
    p.attr("algn").map(|a| match a.as_str() {
        "ctr" => "c".into(),
        "r" => "r".into(),
        "just" | "dist" => "j".into(),
        _ => "l".into(),
    })
}

fn bool_attr(n: &Node, k: &str) -> Option<bool> {
    n.attr(k).map(|v| v == "1" || v == "true")
}

fn read_lvl(p: &Node, cx: &Colors) -> Lvl {
    let r = p.child("defRPr");
    Lvl {
        algn: algn_of(p),
        sz: r.and_then(|r| r.num("sz")).map(|s| s / 100.0),
        b: r.and_then(|r| bool_attr(r, "b")),
        c: r.and_then(|r| fill_of(r, cx)).filter(|c| c != "none"),
        f: r.and_then(|r| r.child("latin")).and_then(|l| l.attr("typeface")).map(|f| cx.font(&f)),
        bu: bullet_of(p),
    }
}

/// Levels of a list style (`lstStyle`, `titleStyle`, `defaultTextStyle`).
fn read_lvls(n: Option<&Node>, cx: &Colors) -> Lvls {
    let mut out = vec![Lvl::default(); 9];
    let Some(n) = n else { return out };
    let base = n.child("defPPr").map(|d| read_lvl(d, cx));
    for (i, l) in out.iter_mut().enumerate() {
        if let Some(b) = &base {
            overlay_one(l, b);
        }
        if let Some(p) = n.child(&format!("lvl{}pPr", i + 1)) {
            overlay_one(l, &read_lvl(p, cx));
        }
    }
    out
}

fn overlay_one(base: &mut Lvl, top: &Lvl) {
    if top.algn.is_some() {
        base.algn = top.algn.clone();
    }
    if top.sz.is_some() {
        base.sz = top.sz;
    }
    if top.b.is_some() {
        base.b = top.b;
    }
    if top.c.is_some() {
        base.c = top.c.clone();
    }
    if top.f.is_some() {
        base.f = top.f.clone();
    }
    if top.bu.is_some() {
        base.bu = top.bu.clone();
    }
}

fn overlay(base: &Lvls, top: &Lvls) -> Lvls {
    let mut out = base.clone();
    for (b, t) in out.iter_mut().zip(top) {
        overlay_one(b, t);
    }
    out
}

#[derive(Debug, Clone, Default)]
struct BodyLook {
    anchor: Option<String>,
    ins: [Option<f64>; 4],
}

fn body_look(b: Option<&Node>) -> BodyLook {
    let Some(b) = b else { return BodyLook::default() };
    BodyLook { anchor: b.attr("anchor"), ins: [b.num("lIns").map(pt), b.num("tIns").map(pt), b.num("rIns").map(pt), b.num("bIns").map(pt)] }
}

fn body_over(base: &BodyLook, top: &BodyLook) -> BodyLook {
    let mut o = base.clone();
    if top.anchor.is_some() {
        o.anchor = top.anchor.clone();
    }
    for i in 0..4 {
        if top.ins[i].is_some() {
            o.ins[i] = top.ins[i];
        }
    }
    o
}

fn def_of(lv: &Lvls, body: &BodyLook, cx: &Colors, color: Option<String>) -> Def {
    let n = 5;
    Def {
        sz: lv.iter().take(n).map(|l| l.sz.unwrap_or(18.0)).collect(),
        a: lv.iter().take(n).map(|l| l.algn.clone().unwrap_or_else(|| "l".into())).collect(),
        bu: lv.iter().take(n).map(|l| l.bu.clone().unwrap_or_default()).collect(),
        c: lv[0].c.clone().or(color).unwrap_or_else(|| cx.scheme("tx1").unwrap_or_else(|| "#000000".into())),
        f: lv[0].f.clone().unwrap_or_else(|| cx.theme.minor.clone()),
        b: lv[0].b.unwrap_or(false),
        anchor: body.anchor.clone().unwrap_or_else(|| "t".into()),
        ins: [body.ins[0].unwrap_or(7.2), body.ins[1].unwrap_or(3.6), body.ins[2].unwrap_or(7.2), body.ins[3].unwrap_or(3.6)],
    }
}

// ---------------------------------------------------------------------------
// Reading the package

#[derive(Debug, Clone, Default)]
struct PhInfo {
    kind: String,
    idx: Option<String>,
    xfrm: Option<[f64; 4]>,
    lvls: Lvls,
    body: BodyLook,
}

#[derive(Debug, Clone, Default)]
struct Master {
    colors: Colors,
    title: Lvls,
    body: Lvls,
    other: Lvls,
    ph: Vec<PhInfo>,
    bg: Bg,
    items: Vec<Elem>,
}

#[derive(Debug, Clone, Default)]
struct LayoutInfo {
    part: String,
    name: String,
    master: String,
    ph: Vec<PhInfo>,
    bg: Option<Bg>,
    items: Vec<Elem>,
    show_master: bool,
}

/// Placeholder types that share a look ("obj" and no type are body text).
fn ph_class(kind: &str) -> &str {
    match kind {
        "title" | "ctrTitle" => "title",
        "dt" | "ftr" | "sldNum" | "hdr" => kind,
        _ => "body",
    }
}

fn find_ph<'a>(list: &'a [PhInfo], kind: &str, idx: Option<&str>) -> Option<&'a PhInfo> {
    if let Some(i) = idx
        && let Some(p) = list.iter().find(|p| p.idx.as_deref() == Some(i))
    {
        return Some(p);
    }
    list.iter().find(|p| p.kind == kind).or_else(|| list.iter().find(|p| ph_class(&p.kind) == ph_class(kind)))
}

fn ph_of(sp: &Node) -> Option<(String, Option<String>)> {
    let nv = sp.kids.iter().find(|k| k.local().starts_with("nv"))?;
    let ph = nv.path(&["nvPr", "ph"])?;
    Some((ph.attr("type").unwrap_or_else(|| "obj".into()), ph.attr("idx")))
}

fn xfrm_of(x: Option<&Node>) -> Option<[f64; 4]> {
    let x = x?;
    let off = x.child("off")?;
    let ext = x.child("ext")?;
    Some([pt(off.num("x")?), pt(off.num("y")?), pt(ext.num("cx")?), pt(ext.num("cy")?)])
}

fn sp_pr(n: &Node) -> Option<&Node> {
    n.child("spPr").or_else(|| n.child("grpSpPr"))
}

struct Ctx<'a> {
    part: String,
    rels: HashMap<String, String>,
    colors: &'a Colors,
    /// Placeholders to inherit from (layout, then master), and the master.
    layout_ph: &'a [PhInfo],
    master: Option<&'a Master>,
    default_text: &'a Lvls,
}

impl Ctx<'_> {
    /// The inherited look of a placeholder (or of free text when `ph` is None).
    fn inherited(&self, ph: Option<&(String, Option<String>)>) -> (Option<[f64; 4]>, Lvls, BodyLook) {
        let Some(m) = self.master else { return (None, self.default_text.clone(), BodyLook::default()) };
        let Some((kind, idx)) = ph else {
            return (None, overlay(self.default_text, &m.other), BodyLook::default());
        };
        let style = match ph_class(kind) {
            "title" => &m.title,
            "body" => &m.body,
            _ => &m.other,
        };
        let mut lv = overlay(self.default_text, style);
        let mut body = BodyLook::default();
        let lay = find_ph(self.layout_ph, kind, idx.as_deref());
        let mph = find_ph(&m.ph, lay.map(|l| l.kind.as_str()).unwrap_or(kind), None);
        let mut xf = None;
        for p in [mph, lay].into_iter().flatten() {
            lv = overlay(&lv, &p.lvls);
            body = body_over(&body, &p.body);
            if p.xfrm.is_some() {
                xf = p.xfrm;
            }
        }
        (xf, lv, body)
    }
}

fn read_paras(tx: &Node, cx: &Colors) -> Vec<Para> {
    let mut paras = Vec::new();
    let mut run_no = 0usize;
    for (pi, p) in tx.children("p").enumerate() {
        let ppr = p.child("pPr");
        let spc = |k: &str| ppr.and_then(|q| q.child(k)).and_then(|c| c.child("spcPts")).and_then(|v| v.num("val")).map(|v| v / 100.0);
        let mut para = Para {
            x: Some(pi),
            a: ppr.and_then(algn_of),
            lvl: ppr.and_then(|q| q.num("lvl")).unwrap_or(0.0) as u8,
            bu: ppr.and_then(bullet_of),
            ls: ppr.and_then(|q| q.child("lnSpc")).and_then(|c| c.child("spcPct")).and_then(|v| v.num("val")).map(|v| r2(v / 100000.0)),
            sb: spc("spcBef"),
            sa: spc("spcAft"),
            runs: vec![],
        };
        for r in &p.kids {
            let (t, fld) = match r.local() {
                "r" => (r.child("t").map(|t| t.text.clone()).unwrap_or_default(), false),
                "fld" => (r.child("t").map(|t| t.text.clone()).unwrap_or_default(), true),
                "br" => ("\n".to_string(), false),
                _ => continue,
            };
            let rp = r.child("rPr");
            let u = rp.and_then(|q| q.attr("u")).map(|u| u != "none");
            let s = rp.and_then(|q| q.attr("strike")).map(|s| s != "noStrike");
            para.runs.push(Run {
                x: Some(run_no),
                t,
                b: rp.and_then(|q| bool_attr(q, "b")),
                i: rp.and_then(|q| bool_attr(q, "i")),
                u,
                s,
                sz: rp.and_then(|q| q.num("sz")).map(|v| v / 100.0),
                c: rp.and_then(|q| fill_of(q, cx)).filter(|c| c != "none"),
                f: rp.and_then(|q| q.child("latin")).and_then(|l| l.attr("typeface")).map(|f| cx.font(&f)),
                hl: rp.and_then(|q| q.child("highlight")).and_then(|h| h.kids.first()).and_then(|c| base_color(c, cx)),
                bl: rp.and_then(|q| q.num("baseline")).filter(|v| *v != 0.0).map(|v| v / 1000.0),
                sp: rp.and_then(|q| q.num("spc")).filter(|v| *v != 0.0).map(|v| v / 100.0),
                cap: rp.and_then(|q| q.attr("cap")).filter(|c| c == "all" || c == "small"),
                fld,
                ft: if fld { r.attr("type") } else { None },
            });
            run_no += 1;
        }
        paras.push(para);
    }
    paras
}

/// The colour a shape's style gives its text, fill and outline.
fn style_colors(n: &Node, cx: &Colors) -> (Option<String>, Option<String>, Option<String>) {
    let Some(st) = n.child("style") else { return (None, None, None) };
    let c = |k: &str| st.child(k).filter(|r| k == "fontRef" || r.num("idx").unwrap_or(0.0) > 0.0).and_then(|r| r.kids.first()).and_then(|c| base_color(c, cx));
    (c("fontRef"), c("fillRef"), c("lnRef"))
}

fn read_elem(n: &Node, cx: &Ctx, slide: &str) -> Option<Elem> {
    // Markup compatibility: what an older reader would use is drawn; the whole is kept.
    if n.local() == "AlternateContent" {
        let inner = n.child("Choice").and_then(|c| c.kids.first()).or_else(|| n.child("Fallback").and_then(|c| c.kids.first()))?;
        let shown = n.child("Fallback").and_then(|c| c.kids.first()).unwrap_or(inner);
        let mut e = read_elem(shown, cx, slide)?;
        let id = read_elem(inner, cx, slide).and_then(|i| i.reference).or(e.reference);
        e.reference = id;
        e.id = format!("{slide}-{}", id.unwrap_or(0));
        if e.k != "pic" {
            e.k = "obj".into();
            e.paras = None;
        }
        e.what = e.what.or(Some("object".into()));
        return Some(e);
    }
    let kind = n.local();
    if !matches!(kind, "sp" | "pic" | "cxnSp" | "grpSp" | "graphicFrame") {
        return None;
    }
    let nv = n.kids.iter().find(|k| k.local().starts_with("nv"))?;
    let id: u32 = nv.child("cNvPr").and_then(|c| c.num("id")).unwrap_or(0.0) as u32;
    let ph = ph_of(n);
    let (inh_xf, lvls, inh_body) = cx.inherited(ph.as_ref());
    let pr = sp_pr(n);
    let xf_node = if kind == "graphicFrame" { n.child("xfrm") } else { pr.and_then(|p| p.child("xfrm")) };
    let xf = xfrm_of(xf_node).or(inh_xf).unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let mut e = Elem {
        id: format!("{slide}-{id}"),
        s: slide.to_string(),
        k: "sp".into(),
        reference: Some(id),
        x: xf[0],
        y: xf[1],
        w: xf[2],
        h: xf[3],
        rot: xf_node.and_then(|x| x.num("rot")).map(|r| r2(r / 60000.0)).unwrap_or(0.0),
        fh: xf_node.and_then(|x| bool_attr(x, "flipH")).unwrap_or(false),
        fv: xf_node.and_then(|x| bool_attr(x, "flipV")).unwrap_or(false),
        ph: ph.as_ref().map(|p| p.0.clone()),
        phi: ph.as_ref().and_then(|p| p.1.clone()),
        ..Default::default()
    };
    let (font_c, fill_c, line_c) = style_colors(n, cx.colors);
    match kind {
        "sp" => {
            e.geom = pr.and_then(|p| p.child("prstGeom")).and_then(|g| g.attr("prst")).or_else(|| pr.and_then(|p| p.child("custGeom")).map(|_| "custom".into()));
            e.fill = pr.and_then(|p| fill_of(p, cx.colors));
            let ln = pr.and_then(|p| p.child("ln"));
            e.line = ln.and_then(|l| fill_of(l, cx.colors));
            e.lw = ln.and_then(|l| l.num("w")).map(pt);
            if let Some(tx) = n.child("txBody") {
                let own = read_lvls(tx.child("lstStyle"), cx.colors);
                let lv = overlay(&lvls, &own);
                let body = body_over(&inh_body, &body_look(tx.child("bodyPr")));
                e.def = Some(def_of(&lv, &body, cx.colors, font_c));
                e.va = tx.child("bodyPr").and_then(|b| b.attr("anchor"));
                e.paras = Some(read_paras(tx, cx.colors));
            }
            // Fill and outline from the shape's style, for showing.
            e.sf = fill_c;
            e.sl = line_c;
        }
        "pic" => {
            e.k = "pic".into();
            let rid = n.path(&["blipFill", "blip"]).and_then(|b| b.attr("embed"));
            e.src = rid.and_then(|r| cx.rels.get(&r)).map(|t| part_path(&cx.part, t));
            // A sound: the media part (the embedded one, else the linked one).
            let nvpr = nv.child("nvPr");
            if let Some(af) = nvpr.and_then(|p| p.child("audioFile")) {
                let mut embeds = Vec::new();
                if let Some(p) = nvpr {
                    collect_local(p, "media", &mut embeds);
                }
                let rid = embeds.first().and_then(|m| m.attr("embed")).or_else(|| af.attr("link"));
                if let Some(t) = rid.and_then(|r| cx.rels.get(&r)).filter(|t| !t.contains("://")) {
                    e.k = "audio".into();
                    e.src = Some(part_path(&cx.part, t));
                }
            }
        }
        "cxnSp" => {
            e.k = "line".into();
            let ln = pr.and_then(|p| p.child("ln"));
            e.line = ln.and_then(|l| fill_of(l, cx.colors)).or(line_c);
            e.lw = ln.and_then(|l| l.num("w")).map(pt);
        }
        "grpSp" => {
            e.k = "obj".into();
            e.what = Some("group".into());
            let gx = pr.and_then(|p| p.child("xfrm"));
            let ch = gx.and_then(|g| Some([pt(g.child("chOff")?.num("x")?), pt(g.child("chOff")?.num("y")?), pt(g.child("chExt")?.num("cx")?), pt(g.child("chExt")?.num("cy")?)])).unwrap_or([xf[0], xf[1], xf[2], xf[3]]);
            let sx = if ch[2] > 0.0 { xf[2] / ch[2] } else { 1.0 };
            let sy = if ch[3] > 0.0 { xf[3] / ch[3] } else { 1.0 };
            for k in &n.kids {
                if let Some(mut c) = read_elem(k, cx, slide) {
                    let map = |c: &mut Elem| {
                        c.x = r2(xf[0] + (c.x - ch[0]) * sx);
                        c.y = r2(xf[1] + (c.y - ch[1]) * sy);
                        c.w = r2(c.w * sx);
                        c.h = r2(c.h * sy);
                    };
                    map(&mut c);
                    for g in &mut c.kids {
                        map(g);
                    }
                    c.reference = None;
                    e.kids.push(c);
                }
            }
        }
        _ => {
            e.k = "obj".into();
            let gd = n.path(&["graphic", "graphicData"]);
            let uri = gd.and_then(|g| g.attr("uri")).unwrap_or_default();
            e.what = Some(if uri.ends_with("/table") { "table" } else if uri.contains("chart") { "chart" } else if uri.contains("diagram") { "diagram" } else { "object" }.into());
            // The chart part, read by the slide (see `read_slide`).
            if uri.contains("chart")
                && let Some(rid) = gd.and_then(|g| g.child("chart")).and_then(|c| c.attr("id"))
                && let Some(t) = cx.rels.get(&rid)
            {
                e.chart = Some(serde_json::Value::String(part_path(&cx.part, t)));
            }
            if let Some(tbl) = gd.and_then(|g| g.child("tbl")) {
                let cols = tbl.path(&["tblGrid"]).map(|g| g.children("gridCol").map(|c| pt(c.num("w").unwrap_or(0.0))).collect()).unwrap_or_default();
                let mut t = Table { cols, ..Default::default() };
                for tr in tbl.children("tr") {
                    t.fixed |= tr.children("tc").any(|tc| ["gridSpan", "rowSpan", "hMerge", "vMerge"].iter().any(|a| tc.attr(a).is_some()));
                    t.rows.push(pt(tr.num("h").unwrap_or(0.0)));
                    t.cells.push(tr.children("tc").map(|tc| Cell { paras: tc.child("txBody").map(|b| read_paras(b, cx.colors)).unwrap_or_default(), fill: tc.child("tcPr").and_then(|p| fill_of(p, cx.colors)) }).collect());
                }
                e.tbl = Some(t);
                e.def = Some(def_of(&lvls, &inh_body, cx.colors, None));
            }
        }
    }
    Some(e)
}

fn sp_tree(root: &Node) -> Option<&Node> {
    root.kids.first()?.path(&["cSld", "spTree"])
}

/// A slide with its own background colour, or none (the layout's shows).
fn with_bg(xml: &str, bg: Option<&Bg>) -> Option<String> {
    let t = tree(xml).ok()?;
    let root = t.kids.first()?;
    let csld = root.child("cSld")?;
    let p = csld.name.strip_suffix("cSld").unwrap_or("");
    let a = root.attrs.iter().find(|(_, v)| v == "http://schemas.openxmlformats.org/drawingml/2006/main").and_then(|(k, _)| k.strip_prefix("xmlns:")).map(|k| format!("{k}:")).unwrap_or_default();
    let new = match bg {
        Some(Bg { c: Some(c), img: None }) => {
            let hex = c.trim_start_matches('#');
            if hex.len() != 6 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) || a.is_empty() && !root.attrs.iter().any(|(k, _)| k == "xmlns") {
                return None;
            }
            format!("<{p}bg><{p}bgPr><{a}solidFill><{a}srgbClr val=\"{}\"/></{a}solidFill><{a}effectLst/></{p}bgPr></{p}bg>", hex.to_ascii_uppercase())
        }
        None => String::new(),
        _ => return None,
    };
    let mut out = xml.to_string();
    match csld.child("bg") {
        Some(old) => out.replace_range(old.start..old.end, &new),
        None => {
            let at = csld.start + xml[csld.start..].find('>')? + 1;
            if xml[..at].ends_with("/>") {
                return None;
            }
            out.insert_str(at, &new);
        }
    }
    Some(out)
}

fn bg_of(root: &Node, cx: &Colors, part: &str, rels: &HashMap<String, String>) -> Option<Bg> {
    let bg = root.kids.first()?.path(&["cSld", "bg"])?;
    if let Some(pr) = bg.child("bgPr") {
        if let Some(b) = pr.child("blipFill").and_then(|f| f.child("blip")).and_then(|b| b.attr("embed")) {
            return Some(Bg { img: rels.get(&b).map(|t| part_path(part, t)), c: None });
        }
        return fill_of(pr, cx).map(|c| Bg { c: Some(if c == "none" { "#ffffff".into() } else { c }), img: None });
    }
    let r = bg.child("bgRef")?;
    r.kids.first().and_then(|c| base_color(c, cx)).map(|c| Bg { c: Some(c), img: None })
}

fn rel_map(zip: &Archive, part: &str) -> HashMap<String, String> {
    zip.text(&rels_path(part)).ok().flatten().map(|x| rels_of(&x).into_iter().map(|(id, _, t)| (id, t)).collect()).unwrap_or_default()
}

fn rel_of_type(zip: &Archive, part: &str, kind: &str) -> Option<String> {
    let x = zip.text(&rels_path(part)).ok()??;
    rels_of(&x).into_iter().find(|(_, t, _)| t.ends_with(kind)).map(|(_, _, target)| part_path(part, &target))
}

fn read_phs(tree: &Node, cx: &Colors) -> Vec<PhInfo> {
    let mut out = Vec::new();
    for n in &tree.kids {
        let Some((kind, idx)) = ph_of(n) else { continue };
        let tx = n.child("txBody");
        out.push(PhInfo { kind, idx, xfrm: xfrm_of(sp_pr(n).and_then(|p| p.child("xfrm"))), lvls: read_lvls(tx.and_then(|t| t.child("lstStyle")), cx), body: body_look(tx.and_then(|t| t.child("bodyPr"))) });
    }
    out
}

/// Everything the slides inherit from: masters and layouts.
struct Package<'a> {
    zip: &'a Archive<'a>,
    pres: String,
    size: Size,
    /// Slide parts in order, with their relationship ids and slide ids.
    slides: Vec<(String, String, u32)>,
    default_text: Lvls,
    masters: HashMap<String, Master>,
    layouts: Vec<LayoutInfo>,
}

fn main_part(zip: &Archive) -> Result<String> {
    let rels = zip.text("_rels/.rels")?.ok_or_else(|| anyhow!("not a presentation"))?;
    rels_of(&rels).into_iter().find(|(_, t, _)| t.ends_with("/officeDocument")).map(|(_, _, t)| t.trim_start_matches('/').to_string()).ok_or_else(|| anyhow!("not a presentation"))
}

impl<'a> Package<'a> {
    fn read(zip: &'a Archive<'a>) -> Result<Package<'a>> {
        let pres = main_part(zip)?;
        let xml = zip.text(&pres)?.ok_or_else(|| anyhow!("not a presentation"))?;
        let root = tree(&xml)?;
        let p = root.child("presentation").ok_or_else(|| anyhow!("not a presentation"))?;
        let sz = p.child("sldSz");
        let size = Size { w: pt(sz.and_then(|s| s.num("cx")).unwrap_or(9144000.0)), h: pt(sz.and_then(|s| s.num("cy")).unwrap_or(6858000.0)) };
        let rels = rel_map(zip, &pres);
        let mut slides = Vec::new();
        if let Some(list) = p.child("sldIdLst") {
            for s in list.children("sldId") {
                let rid = s.attr("id").filter(|_| false).or_else(|| s.attrs.iter().find(|(k, _)| k.ends_with(":id")).map(|(_, v)| v.clone())).unwrap_or_default();
                if let Some(t) = rels.get(&rid) {
                    slides.push((part_path(&pres, t), rid, s.num("id").unwrap_or(0.0) as u32));
                }
            }
        }
        let first_theme = zip.text(&rels_path(&pres)).ok().flatten().and_then(|x| rels_of(&x).into_iter().find(|(_, t, _)| t.ends_with("/theme")).map(|(_, _, t)| part_path(&pres, &t)));
        let base_colors = Colors { theme: read_theme(first_theme.and_then(|t| zip.text(&t).ok().flatten())), map: HashMap::new() };
        let default_text = read_lvls(p.child("defaultTextStyle"), &base_colors);
        let mut pk = Package { zip, pres, size, slides, default_text, masters: HashMap::new(), layouts: Vec::new() };
        let master_parts: Vec<String> = p.child("sldMasterIdLst").map(|l| l.children("sldMasterId").filter_map(|m| m.attrs.iter().find(|(k, _)| k.ends_with(":id")).and_then(|(_, v)| rels.get(v)).map(|t| part_path(&pk.pres, t))).collect()).unwrap_or_default();
        for mp in master_parts {
            pk.read_master(&mp)?;
        }
        Ok(pk)
    }

    fn read_master(&mut self, part: &str) -> Result<()> {
        let Some(xml) = self.zip.text(part)? else { return Ok(()) };
        let root = tree(&xml)?;
        let m = root.child("sldMaster").ok_or_else(|| anyhow!("bad slide master"))?;
        let theme = read_theme(rel_of_type(self.zip, part, "/theme").and_then(|t| self.zip.text(&t).ok().flatten()));
        let map: HashMap<String, String> = m.child("clrMap").map(|c| c.attrs.iter().map(|(k, v)| (k.clone(), unescape(v))).collect()).unwrap_or_default();
        let colors = Colors { theme, map };
        let st = m.child("txStyles");
        let rels = rel_map(self.zip, part);
        let mut master = Master {
            title: read_lvls(st.and_then(|s| s.child("titleStyle")), &colors),
            body: read_lvls(st.and_then(|s| s.child("bodyStyle")), &colors),
            other: read_lvls(st.and_then(|s| s.child("otherStyle")), &colors),
            ph: sp_tree(&root).map(|t| read_phs(t, &colors)).unwrap_or_default(),
            bg: bg_of(&root, &colors, part, &rels).unwrap_or(Bg { c: Some("#ffffff".into()), img: None }),
            colors,
            items: vec![],
        };
        {
            let dt = self.default_text.clone();
            let cx = Ctx { part: part.to_string(), rels: rels.clone(), colors: &master.colors, layout_ph: &[], master: Some(&master), default_text: &dt };
            let items: Vec<Elem> = sp_tree(&root).map(|t| t.kids.iter().filter(|k| ph_of(k).is_none()).filter_map(|k| read_elem(k, &cx, "m")).collect()).unwrap_or_default();
            master.items = items;
        }
        // Its layouts.
        let layout_parts: Vec<String> = rels_of(&self.zip.text(&rels_path(part))?.unwrap_or_default()).into_iter().filter(|(_, t, _)| t.ends_with("/slideLayout")).map(|(_, _, t)| part_path(part, &t)).collect();
        for lp in layout_parts {
            let Some(lx) = self.zip.text(&lp)? else { continue };
            let lroot = tree(&lx)?;
            let Some(l) = lroot.child("sldLayout") else { continue };
            let lrels = rel_map(self.zip, &lp);
            let ph = sp_tree(&lroot).map(|t| read_phs(t, &master.colors)).unwrap_or_default();
            let dt = self.default_text.clone();
            let cx = Ctx { part: lp.clone(), rels: lrels.clone(), colors: &master.colors, layout_ph: &[], master: Some(&master), default_text: &dt };
            let items = sp_tree(&lroot).map(|t| t.kids.iter().filter(|k| ph_of(k).is_none()).filter_map(|k| read_elem(k, &cx, "l")).collect()).unwrap_or_default();
            self.layouts.push(LayoutInfo {
                name: l.child("cSld").and_then(|c| c.attr("name")).unwrap_or_default(),
                bg: bg_of(&lroot, &master.colors, &lp, &lrels),
                show_master: l.attr("showMasterSp").is_none_or(|v| v != "0"),
                part: lp,
                master: part.to_string(),
                ph,
                items,
            });
        }
        self.masters.insert(part.to_string(), master);
        Ok(())
    }

    /// The `M` lines: masters in the order of their layouts.
    fn master_lines(&self) -> Vec<MasterLine> {
        let mut out: Vec<MasterLine> = Vec::new();
        for l in &self.layouts {
            if out.iter().any(|m| m.id == l.master) {
                continue;
            }
            let Some(m) = self.masters.get(&l.master) else { continue };
            out.push(MasterLine { id: l.master.clone(), bg: m.bg.c.clone().filter(|_| m.bg.img.is_none()), fh: m.colors.theme.major.clone(), fb: m.colors.theme.minor.clone() });
        }
        out
    }

    fn layout(&self, part: &str) -> Option<&LayoutInfo> {
        self.layouts.iter().find(|l| l.part == part)
    }

    fn layout_line(&self, l: &LayoutInfo) -> Layout {
        let m = self.masters.get(&l.master);
        let mut ph = Vec::new();
        if let Some(m) = m {
            let dt = &self.default_text;
            let cx = Ctx { part: l.part.clone(), rels: HashMap::new(), colors: &m.colors, layout_ph: &l.ph, master: Some(m), default_text: dt };
            for p in &l.ph {
                let (xf, lv, body) = cx.inherited(Some(&(p.kind.clone(), p.idx.clone())));
                let xf = p.xfrm.or(xf).unwrap_or_default();
                ph.push(Placeholder { kind: p.kind.clone(), idx: p.idx.clone(), x: xf[0], y: xf[1], w: xf[2], h: xf[3], def: def_of(&lv, &body, &m.colors, None) });
            }
        }
        Layout {
            id: l.part.clone(),
            name: l.name.clone(),
            bg: l.bg.clone().or_else(|| m.map(|m| m.bg.clone())).unwrap_or_default(),
            mbg: l.bg.is_none(),
            items: l.items.clone(),
            master: if l.show_master { m.map(|m| m.items.clone()).unwrap_or_default() } else { vec![] },
            ph,
        }
    }

    /// The elements and settings of a slide part.
    fn read_slide(&self, part: &str, id: &str) -> Result<(Slide, Vec<Elem>)> {
        let xml = self.zip.text(part)?.ok_or_else(|| anyhow!("slide {part} missing"))?;
        let root = tree(&xml)?;
        let s = root.child("sld").ok_or_else(|| anyhow!("bad slide {part}"))?;
        let rels = rel_map(self.zip, part);
        let layout = rel_of_type(self.zip, part, "/slideLayout").unwrap_or_default();
        let li = self.layout(&layout);
        let master = li.and_then(|l| self.masters.get(&l.master));
        let fallback = Colors::default();
        let colors = master.map(|m| &m.colors).unwrap_or(&fallback);
        let cx = Ctx { part: part.to_string(), rels: rels.clone(), colors, layout_ph: li.map(|l| l.ph.as_slice()).unwrap_or(&[]), master, default_text: &self.default_text };
        let mut elems: Vec<Elem> = sp_tree(&root).map(|t| t.kids.iter().filter_map(|k| read_elem(k, &cx, id)).collect()).unwrap_or_default();
        for e in elems.iter_mut() {
            if let Some(serde_json::Value::String(path)) = &e.chart {
                e.chart = self.zip.text(path).ok().flatten().and_then(|x| crate::sheetlook::chart_cached(&x));
            }
        }
        let (notes, nz) = match rel_of_type(self.zip, part, "/notesSlide").and_then(|n| self.zip.text(&n).ok().flatten()) {
            Some(nx) => (notes_text(&nx), true),
            None => (String::new(), false),
        };
        let slide = Slide {
            id: id.to_string(),
            o: Some(part.to_string()),
            from: None,
            l: layout,
            bg: bg_of(&root, colors, part, &rels),
            hide: s.attr("show").is_some_and(|v| v == "0"),
            nm: s.attr("showMasterSp").is_some_and(|v| v == "0"),
            notes,
            nz,
            tr: transition_of(s),
            adv: advance_of(s),
            an: Vec::new(),
            ae: true,
        };
        let (anims, ae) = anims_of(s);
        let mut slide = slide;
        slide.ae = ae;
        slide.an = anims.into_iter().filter_map(|(spid, k, w)| elems.iter().find(|e| e.reference == Some(spid)).map(|e| Anim { e: e.id.clone(), k, w })).collect();
        Ok((slide, elems))
    }
}

/// A chart part with new values in its caches: title, series names,
/// categories and values from `{ title, cats, series: [{ name, vals }] }`.
/// Series stay as many as the chart has; the formulas stay as they are.
fn chart_with_values(xml: &str, c: &serde_json::Value) -> Option<String> {
    let t = tree(xml).ok()?;
    let space = t.kids.first()?;
    let chart = space.child("chart")?;
    let group = chart.child("plotArea")?.kids.iter().find(|k| k.local().ends_with("Chart"))?;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let pts = |v: &[String]| -> String { v.iter().enumerate().map(|(i, s)| format!("<c:pt idx=\"{i}\"><c:v>{}</c:v></c:pt>", x(s))).collect() };
    let strs = |v: &[String]| format!("<c:strCache><c:ptCount val=\"{}\"/>{}</c:strCache>", v.len(), pts(v));
    let nums = |v: &[String]| format!("<c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>{}</c:numCache>", v.len(), pts(v));
    let f_of = |n: &Node| n.kids.iter().find_map(|r| r.child("f")).map(|f| format!("<c:f>{}</c:f>", x(&f.text))).unwrap_or_default();
    // Title: the first text run gets the title, other runs are emptied.
    if let Some(title) = c.get("title").and_then(|v| v.as_str())
        && let Some(tn) = chart.child("title")
    {
        let mut ts = Vec::new();
        collect_local(tn, "t", &mut ts);
        for (i, tt) in ts.iter().enumerate() {
            let open_end = tt.start + xml[tt.start..].find('>')? + 1;
            if tt.end > open_end {
                let inner_end = xml[..tt.end].rfind("</")?;
                edits.push((open_end, inner_end, if i == 0 { x(title) } else { String::new() }));
            }
        }
    }
    let cats: Vec<String> = c.get("cats").and_then(|v| v.as_array()).map(|a| a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default();
    let series = c.get("series").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    for (i, ser) in group.children("ser").enumerate() {
        let Some(sv) = series.get(i) else { break };
        if let Some(name) = sv.get("name").and_then(|v| v.as_str())
            && let Some(tx) = ser.child("tx")
        {
            let inner = match tx.child("strRef") {
                Some(_) => format!("<c:strRef>{}{}</c:strRef>", f_of(tx), strs(&[name.to_string()])),
                None => format!("<c:v>{}</c:v>", x(name)),
            };
            edits.push((tx.start, tx.end, format!("<{0}>{inner}</{0}>", tx.name)));
        }
        let cat_el = ser.child("cat").or_else(|| ser.child("xVal"));
        if !cats.is_empty() && let Some(cat) = cat_el {
            let numeric = cats.iter().all(|v| v.trim().parse::<f64>().is_ok());
            let f = f_of(cat);
            let inner = match (numeric, f.is_empty()) {
                (true, false) => format!("<c:numRef>{f}{}</c:numRef>", nums(&cats)),
                (false, false) => format!("<c:strRef>{f}{}</c:strRef>", strs(&cats)),
                // Data kept in the chart itself.
                (true, true) => nums(&cats).replace("c:numCache>", "c:numLit>"),
                (false, true) => strs(&cats).replace("c:strCache>", "c:strLit>"),
            };
            let name = cat.name.clone();
            edits.push((cat.start, cat.end, format!("<{name}>{inner}</{name}>")));
        }
        if let Some(vals) = sv.get("vals").and_then(|v| v.as_array())
            && let Some(val) = ser.child("val").or_else(|| ser.child("yVal"))
        {
            let v: Vec<String> = vals.iter().map(|n| n.as_f64().map(|f| f.to_string()).unwrap_or_default()).collect();
            let name = val.name.clone();
            let f = f_of(val);
            let inner = if f.is_empty() { nums(&v).replace("c:numCache>", "c:numLit>") } else { format!("<c:numRef>{f}{}</c:numRef>", nums(&v)) };
            edits.push((val.start, val.end, format!("<{name}>{inner}</{name}>")));
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = xml.to_string();
    for (a, b, r) in edits {
        out.replace_range(a..b, &r);
    }
    Some(out)
}

/// Elements of a local name anywhere below.
fn collect_local<'a>(n: &'a Node, l: &str, out: &mut Vec<&'a Node>) {
    for k in &n.kids {
        if k.local() == l {
            out.push(k);
        } else {
            collect_local(k, l, out);
        }
    }
}

/// A slide's effects in order (shape id, kind, trigger) and whether its
/// animations can be rewritten: only the effects this editor knows (see
/// `preset_of`), on whole shapes, one per shape.
fn anims_of(sld: &Node) -> (Vec<Effect>, bool) {
    let Some(timing) = sld.child("timing").or_else(|| sld.children("AlternateContent").find_map(|a| a.child("Fallback").and_then(|f| f.child("timing")).or_else(|| a.child("Choice").and_then(|c| c.child("timing"))))) else { return (Vec::new(), true) };
    let mut out = Vec::new();
    let mut simple = true;
    fn walk(n: &Node, out: &mut Vec<Effect>, simple: &mut bool) {
        if n.local() == "cTn"
            && let Some(class) = n.attr("presetClass")
        {
            let preset = n.attr("presetID").unwrap_or_default();
            let mut ts = Vec::new();
            collect_local(n, "spTgt", &mut ts);
            let spid = ts.first().and_then(|t| t.attr("spid")).and_then(|v| v.parse::<u32>().ok());
            let w = match n.attr("nodeType").as_deref() {
                Some("clickEffect") => Some(""),
                Some("withEffect") => Some("with"),
                Some("afterEffect") => Some("after"),
                _ => None,
            };
            let kind = kind_of(&class, &preset);
            if kind.is_none() || w.is_none() || ts.iter().any(|t| !t.kids.is_empty()) {
                *simple = false;
            }
            if let Some(id) = spid {
                let k = match kind {
                    Some(k) => Some(k),
                    None if class == "entr" => Some(format!("e{preset}")),
                    // Motion paths: their length and path (fractions of the slide).
                    None if class == "path" => {
                        let mut motion = Vec::new();
                        collect_local(n, "animMotion", &mut motion);
                        motion.first().and_then(|m| m.attr("path").map(|p| (m, p))).map(|(m, path)| {
                            let mut tns = Vec::new();
                            collect_local(m, "cTn", &mut tns);
                            let dur = tns.first().and_then(|c| c.attr("dur")).and_then(|d| d.parse::<u32>().ok()).unwrap_or(2000).clamp(100, 20_000);
                            let clean: String = path.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '+')).take(2000).collect();
                            format!("path:{dur}:{clean}")
                        })
                    }
                    None if class == "emph" => Some(format!("m{preset}")),
                    None if class == "exit" => Some(format!("x{preset}")),
                    None => None,
                };
                if let Some(k) = k {
                    if out.iter().any(|(s, _, _)| *s == id) {
                        *simple = false;
                    } else {
                        out.push((id, k, w.unwrap_or_default().to_string()));
                    }
                }
            }
            return;
        }
        // A sound's media node goes with its play effect.
        if n.local() == "audio" && n.find_local("spTgt") {
            return;
        }
        if matches!(n.local(), "iterate" | "audio" | "video" | "cmd") {
            *simple = false;
        }
        for k in &n.kids {
            walk(k, out, simple);
        }
    }
    walk(timing, &mut out, &mut simple);
    (out, simple)
}

/// The behaviours of one effect (duration 500 ms).
fn effect_xml(kind: &str, spid: u32, next: &mut impl FnMut() -> u32) -> String {
    let tgt = format!("<p:tgtEl><p:spTgt spid=\"{spid}\"/></p:tgtEl>");
    let vis = |id: u32, delay: u32, val: &str| format!("<p:set><p:cBhvr><p:cTn id=\"{id}\" dur=\"1\" fill=\"hold\"><p:stCondLst><p:cond delay=\"{delay}\"/></p:stCondLst></p:cTn>{tgt}<p:attrNameLst><p:attrName>style.visibility</p:attrName></p:attrNameLst></p:cBhvr><p:to><p:strVal val=\"{val}\"/></p:to></p:set>");
    let anim = |id: u32, attr: &str, from: &str, to: &str| format!("<p:anim calcmode=\"lin\" valueType=\"num\"><p:cBhvr additive=\"base\"><p:cTn id=\"{id}\" dur=\"500\" fill=\"hold\"/>{tgt}<p:attrNameLst><p:attrName>{attr}</p:attrName></p:attrNameLst></p:cBhvr><p:tavLst><p:tav tm=\"0\"><p:val><p:strVal val=\"{from}\"/></p:val></p:tav><p:tav tm=\"100000\"><p:val><p:strVal val=\"{to}\"/></p:val></p:tav></p:tavLst></p:anim>");
    let filter = |id: u32, tr: &str, f: &str| format!("<p:animEffect transition=\"{tr}\" filter=\"{f}\"><p:cBhvr><p:cTn id=\"{id}\" dur=\"500\"/>{tgt}</p:cBhvr></p:animEffect>");
    match kind {
        "appear" => vis(next(), 0, "visible"),
        "fly" => vis(next(), 0, "visible") + &anim(next(), "ppt_y", "1+#ppt_h/2", "#ppt_y"),
        "wipe" => vis(next(), 0, "visible") + &filter(next(), "in", "wipe(left)"),
        "zoom" => vis(next(), 0, "visible") + &anim(next(), "ppt_w", "0", "#ppt_w") + &anim(next(), "ppt_h", "0", "#ppt_h") + &filter(next(), "in", "fade"),
        "float" => vis(next(), 0, "visible") + &filter(next(), "in", "fade") + &anim(next(), "ppt_y", "#ppt_y+.1", "#ppt_y"),
        "pulse" => format!("<p:animScale><p:cBhvr><p:cTn id=\"{}\" dur=\"250\" autoRev=\"1\" fill=\"hold\"/>{tgt}</p:cBhvr><p:by x=\"105000\" y=\"105000\"/></p:animScale>", next()),
        "spin" => format!("<p:animRot by=\"21600000\"><p:cBhvr><p:cTn id=\"{}\" dur=\"500\" fill=\"hold\"/>{tgt}<p:attrNameLst><p:attrName>r</p:attrName></p:attrNameLst></p:cBhvr></p:animRot>", next()),
        "out" => filter(next(), "out", "fade") + &vis(next(), 499, "hidden"),
        "vanish" => vis(next(), 0, "hidden"),
        "play" => format!("<p:cmd type=\"call\" cmd=\"playFrom(0.0)\"><p:cBhvr><p:cTn id=\"{}\" dur=\"1\" fill=\"hold\"/>{tgt}</p:cBhvr></p:cmd>", next()),
        _ => vis(next(), 0, "visible") + &filter(next(), "in", "fade"),
    }
}

/// Timing for the effects: each click starts a group, effects `with` the
/// previous one run alongside it and those `after` it follow it. Effects at
/// the start that don't wait for a click run when the slide comes up.
fn timing_xml(anims: &[Effect]) -> String {
    let mut counter = 2;
    let mut next = move || {
        counter += 1;
        counter
    };
    // Groups of steps of effects: click groups → steps (one after the other) → effects.
    let mut groups: Vec<(bool, Vec<Vec<&Effect>>)> = Vec::new();
    for (i, a) in anims.iter().enumerate() {
        match a.2.as_str() {
            "with" if i > 0 => groups.last_mut().and_then(|g| g.1.last_mut()).into_iter().for_each(|s| s.push(a)),
            "after" if i > 0 => groups.last_mut().into_iter().for_each(|g| g.1.push(vec![a])),
            w => groups.push((w.is_empty(), vec![vec![a]])),
        }
    }
    let mut clicks = String::new();
    for (click, steps) in groups {
        let outer = next();
        let cond = if click { "<p:cond delay=\"indefinite\"/>".to_string() } else { "<p:cond delay=\"indefinite\"/><p:cond evt=\"onBegin\" delay=\"0\"><p:tn val=\"2\"/></p:cond>".to_string() };
        let mut inner = String::new();
        for (si, step) in steps.iter().enumerate() {
            let id = next();
            let mut effects = String::new();
            for (ei, (spid, k, _)) in step.iter().enumerate() {
                let (class, preset, sub) = preset_of(k);
                let node = if si == 0 && ei == 0 { if click { "clickEffect" } else { "withEffect" } } else if ei == 0 { "afterEffect" } else { "withEffect" };
                let cid = next();
                let body = effect_xml(k, *spid, &mut next);
                effects.push_str(&format!("<p:par><p:cTn id=\"{cid}\" presetID=\"{preset}\" presetClass=\"{class}\" presetSubtype=\"{sub}\" fill=\"hold\" nodeType=\"{node}\"><p:stCondLst><p:cond delay=\"0\"/></p:stCondLst><p:childTnLst>{body}</p:childTnLst></p:cTn></p:par>"));
            }
            inner.push_str(&format!("<p:par><p:cTn id=\"{id}\" fill=\"hold\"><p:stCondLst><p:cond delay=\"{}\"/></p:stCondLst><p:childTnLst>{effects}</p:childTnLst></p:cTn></p:par>", si * 500));
        }
        clicks.push_str(&format!("<p:par><p:cTn id=\"{outer}\" fill=\"hold\"><p:stCondLst>{cond}</p:stCondLst><p:childTnLst>{inner}</p:childTnLst></p:cTn></p:par>"));
    }
    // Each sound that is played has its media node beside the sequence.
    let mut media = String::new();
    let mut played: Vec<u32> = Vec::new();
    for (spid, k, _) in anims {
        if k == "play" && !played.contains(spid) {
            played.push(*spid);
            media.push_str(&format!("<p:audio><p:cMediaNode vol=\"80000\"><p:cTn id=\"{}\" fill=\"hold\" display=\"0\"><p:stCondLst><p:cond delay=\"indefinite\"/></p:stCondLst><p:endCondLst><p:cond evt=\"onStopAudio\" delay=\"0\"><p:tgtEl><p:sldTgt/></p:tgtEl></p:cond></p:endCondLst></p:cTn><p:tgtEl><p:spTgt spid=\"{spid}\"/></p:tgtEl></p:cMediaNode></p:audio>", next()));
        }
    }
    format!("<p:timing><p:tnLst><p:par><p:cTn id=\"1\" dur=\"indefinite\" restart=\"never\" nodeType=\"tmRoot\"><p:childTnLst><p:seq concurrent=\"1\" nextAc=\"seek\"><p:cTn id=\"2\" dur=\"indefinite\" nodeType=\"mainSeq\"><p:childTnLst>{clicks}</p:childTnLst></p:cTn><p:prevCondLst><p:cond evt=\"onPrev\" delay=\"0\"><p:tgtEl><p:sldTgt/></p:tgtEl></p:cond></p:prevCondLst><p:nextCondLst><p:cond evt=\"onNext\" delay=\"0\"><p:tgtEl><p:sldTgt/></p:tgtEl></p:cond></p:nextCondLst></p:seq>{media}</p:childTnLst></p:cTn></p:par></p:tnLst></p:timing>")
}

/// A slide's XML with its timing replaced (or removed when there are no effects).
fn with_timing(xml: &str, anims: &[Effect]) -> String {
    let Ok(t) = tree(xml) else { return xml.to_string() };
    let Some(sld) = t.kids.first() else { return xml.to_string() };
    let mut out = xml.to_string();
    let mut gone: Vec<(usize, usize)> = sld.kids.iter().filter(|k| k.local() == "timing" || (k.local() == "AlternateContent" && k.find_local("timing"))).map(|k| (k.start, k.end)).collect();
    gone.sort_by_key(|g| std::cmp::Reverse(g.0));
    for (a, b) in &gone {
        out.replace_range(*a..*b, "");
    }
    if anims.is_empty() {
        return out;
    }
    let Ok(t) = tree(&out) else { return out };
    let Some(sld) = t.kids.first() else { return out };
    let at = sld.child("extLst").map(|k| k.start).unwrap_or_else(|| out.rfind("</").unwrap_or(out.len()));
    out.insert_str(at, &timing_xml(anims));
    out
}

/// The kind of a slide's transition (also inside `mc:AlternateContent`).
fn transition_of(sld: &Node) -> String {
    // Morph only lives in the `Choice` branch; its fallback is a fade.
    let morph = sld.children("AlternateContent").any(|a| a.child("Choice").and_then(|c| c.child("transition")).is_some_and(|t| t.kids.iter().any(|k| k.local() == "morph")));
    if morph {
        return "morph".into();
    }
    let tr = sld.child("transition").or_else(|| sld.children("AlternateContent").find_map(|a| a.child("Fallback").and_then(|f| f.child("transition")).or_else(|| a.child("Choice").and_then(|c| c.child("transition")))));
    tr.and_then(|t| t.kids.iter().find(|k| !matches!(k.local(), "sndAc" | "extLst")).map(|k| k.local().to_string())).unwrap_or_default()
}

/// Seconds after which a slide moves on by itself (`advTm`, in ms).
fn advance_of(sld: &Node) -> Option<f64> {
    let tr = sld.child("transition").or_else(|| sld.children("AlternateContent").find_map(|a| a.child("Fallback").and_then(|f| f.child("transition"))));
    tr.and_then(|t| t.num("advTm")).map(|ms| r2(ms / 1000.0))
}

/// The `advTm` attribute set (or removed) on every transition of a slide,
/// or a transition holding only it when the slide has none.
fn with_advance(xml: &str, adv: Option<f64>) -> String {
    let Ok(t) = tree(xml) else { return xml.to_string() };
    let Some(sld) = t.kids.first() else { return xml.to_string() };
    let ms = adv.map(|a| ((a * 1000.0).round() as i64).to_string());
    let mut tags: Vec<(usize, usize)> = Vec::new();
    fn walk(n: &Node, out: &mut Vec<(usize, usize)>) {
        for k in &n.kids {
            if k.local() == "transition" {
                out.push((k.start, k.end));
            } else if matches!(k.local(), "AlternateContent" | "Choice" | "Fallback") {
                walk(k, out);
            }
        }
    }
    walk(sld, &mut tags);
    let mut out = xml.to_string();
    if tags.is_empty() {
        let Some(ms) = ms else { return out };
        let at = sld.child("clrMapOvr").or_else(|| sld.child("cSld")).map(|k| k.end).unwrap_or(out.len());
        out.insert_str(at, &format!("<p:transition spd=\"med\" advTm=\"{ms}\"/>"));
        return out;
    }
    tags.sort_by_key(|g| std::cmp::Reverse(g.0));
    for (a, b) in tags {
        if let Some(mut e) = Elt::parse(&out[a..b]) {
            e.set("advTm", ms.clone());
            out.replace_range(a..b, &e.write());
        }
    }
    out
}

/// Transitions the editor sets.
const TRANSITIONS: [&str; 9] = ["fade", "push", "wipe", "cover", "split", "zoom", "dissolve", "cut", "morph"];

/// A slide's XML with its transition replaced (or removed when empty).
fn with_transition(xml: &str, tr: &str, adv: Option<f64>) -> String {
    let Ok(t) = tree(xml) else { return xml.to_string() };
    let Some(sld) = t.kids.first() else { return xml.to_string() };
    let mut out = xml.to_string();
    // Old ones go, last first so the places stay right.
    let mut gone: Vec<(usize, usize)> = sld.kids.iter().filter(|k| k.local() == "transition" || (k.local() == "AlternateContent" && k.find_local("transition"))).map(|k| (k.start, k.end)).collect();
    gone.sort_by_key(|g| std::cmp::Reverse(g.0));
    for (a, b) in &gone {
        out.replace_range(*a..*b, "");
    }
    if tr.is_empty() || !TRANSITIONS.contains(&tr) {
        return if adv.is_some() { with_advance(&out, adv) } else { out };
    }
    let Ok(t) = tree(&out) else { return out };
    let Some(sld) = t.kids.first() else { return out };
    let at = sld.child("clrMapOvr").or_else(|| sld.child("cSld")).map(|k| k.end).unwrap_or(out.len());
    let el = match tr {
        "push" | "wipe" | "cover" => format!("<p:{tr} dir=\"l\"/>"),
        "split" => "<p:split orient=\"vert\" dir=\"out\"/>".to_string(),
        "zoom" => "<p:zoom/>".to_string(),
        k => format!("<p:{k}/>"),
    };
    let adv = adv.map(|a| format!(" advTm=\"{}\"", (a * 1000.0).round() as i64)).unwrap_or_default();
    if tr == "morph" {
        // Apps without morph fall back to a fade.
        out.insert_str(at, &format!("<mc:AlternateContent xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\"><mc:Choice xmlns:p159=\"http://schemas.microsoft.com/office/powerpoint/2015/09/main\" Requires=\"p159\"><p:transition spd=\"slow\"{adv}><p159:morph option=\"byObject\"/></p:transition></mc:Choice><mc:Fallback><p:transition spd=\"slow\"{adv}><p:fade/></p:transition></mc:Fallback></mc:AlternateContent>"));
        return out;
    }
    out.insert_str(at, &format!("<p:transition spd=\"med\"{adv}>{el}</p:transition>"));
    out
}

/// `#rrggbb` → `RRGGBB`.
fn hex_color(c: &str) -> Option<String> {
    let h = c.strip_prefix('#')?;
    (h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_ascii_uppercase())
}

/// A slide master with a plain background colour.
fn with_master_bg(xml: &str, rgb: &str) -> Result<String> {
    let root = tree(xml)?;
    let m = root.child("sldMaster").ok_or_else(|| anyhow!("bad slide master"))?;
    let csld = m.child("cSld").ok_or_else(|| anyhow!("bad slide master"))?;
    let p = csld.name.strip_suffix("cSld").unwrap_or("p:").to_string();
    let a = m.attrs.iter().find(|(_, v)| v == "http://schemas.openxmlformats.org/drawingml/2006/main").and_then(|(k, _)| k.strip_prefix("xmlns:")).map(|k| format!("{k}:")).unwrap_or_else(|| "a:".into());
    let bg = format!("<{p}bg><{p}bgPr><{a}solidFill><{a}srgbClr val=\"{rgb}\"/></{a}solidFill><{a}effectLst/></{p}bgPr></{p}bg>");
    let mut out = xml.to_string();
    match csld.child("bg") {
        Some(b) => out.replace_range(b.start..b.end, &bg),
        None => {
            let at = csld.start + xml[csld.start..].find('>').ok_or_else(|| anyhow!("bad slide master"))? + 1;
            out.insert_str(at, &bg);
        }
    }
    Ok(out)
}

/// A theme with other heading and body fonts (their latin typeface).
fn with_theme_fonts(xml: &str, major: &str, minor: &str) -> Result<String> {
    let root = tree(xml)?;
    let fs = root.child("theme").and_then(|t| t.path(&["themeElements", "fontScheme"])).ok_or_else(|| anyhow!("theme without fonts"))?;
    let mut spots: Vec<(usize, usize, &str)> = Vec::new();
    for (k, f) in [("majorFont", major), ("minorFont", minor)] {
        if let Some(l) = fs.path(&[k, "latin"]) {
            spots.push((l.start, l.end, f));
        }
    }
    spots.sort_by_key(|s| std::cmp::Reverse(s.0));
    let mut out = xml.to_string();
    for (a, b, f) in spots {
        let el = &xml[a..b];
        let new = match el.find("typeface=\"") {
            Some(i) => {
                let j = el[i + 10..].find('"').map(|j| i + 10 + j).unwrap_or(el.len());
                format!("{}{}{}", &el[..i + 10], crate::xml::escape(f), &el[j..])
            }
            None => el.replacen("latin", &format!("latin typeface=\"{}\"", crate::xml::escape(f)), 1),
        };
        out.replace_range(a..b, &new);
    }
    Ok(out)
}

/// The text of a notes page's body placeholder.
fn notes_text(xml: &str) -> String {
    let Ok(root) = tree(xml) else { return String::new() };
    let Some(t) = sp_tree(&root) else { return String::new() };
    for n in &t.kids {
        if ph_of(n).is_some_and(|(k, _)| ph_class(&k) == "body")
            && let Some(tx) = n.child("txBody")
        {
            return tx.children("p").map(|p| p.all_text()).collect::<Vec<_>>().join("\n");
        }
    }
    String::new()
}

/// The text form of a presentation (see the module comment).
pub fn read_pptx(data: &[u8]) -> Result<String> {
    let zip = Archive::open(data)?;
    let pk = Package::read(&zip)?;
    let mut st = State { size: pk.size.clone(), ..Default::default() };
    st.masters = pk.master_lines();
    for l in &pk.layouts {
        st.layouts.push(pk.layout_line(l));
    }
    for (i, (part, _, _)) in pk.slides.iter().enumerate() {
        let (s, e) = pk.read_slide(part, &format!("s{}", i + 1))?;
        st.slides.push(s);
        st.elems.extend(e);
    }
    Ok(st.text())
}

// ---------------------------------------------------------------------------
// Editing XML in place

/// An element as written: tag name, attributes (still escaped) and children as text.
struct Elt {
    name: String,
    attrs: Vec<(String, String)>,
    kids: Vec<(String, String)>,
}

impl Elt {
    fn parse(raw: &str) -> Option<Elt> {
        let t = tree(raw).ok()?;
        let n = t.kids.first()?;
        Some(Elt { name: n.name.clone(), attrs: n.attrs.clone(), kids: n.kids.iter().map(|k| (k.local().to_string(), raw[k.start..k.end].to_string())).collect() })
    }
    fn new(name: &str) -> Elt {
        Elt { name: name.into(), attrs: vec![], kids: vec![] }
    }
    fn set(&mut self, k: &str, v: Option<String>) {
        self.attrs.retain(|(n, _)| n != k);
        if let Some(v) = v {
            self.attrs.push((k.to_string(), x(&v)));
        }
    }
    fn get(&self, k: &str) -> Option<String> {
        self.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| unescape(v))
    }
    fn remove_kids(&mut self, names: &[&str]) {
        self.kids.retain(|(n, _)| !names.contains(&n.as_str()));
    }
    /// Add a child, keeping the schema order given.
    fn insert(&mut self, local: &str, raw: String, order: &[&str]) {
        let rank = |n: &str| order.iter().position(|o| *o == n).unwrap_or(order.len());
        let r = rank(local);
        let at = self.kids.iter().position(|(n, _)| rank(n) > r).unwrap_or(self.kids.len());
        self.kids.insert(at, (local.to_string(), raw));
    }
    fn write(&self) -> String {
        let mut s = format!("<{}", self.name);
        for (k, v) in &self.attrs {
            s.push_str(&format!(" {k}=\"{v}\""));
        }
        if self.kids.is_empty() {
            s.push_str("/>");
            return s;
        }
        s.push('>');
        for (_, k) in &self.kids {
            s.push_str(k);
        }
        s.push_str(&format!("</{}>", self.name));
        s
    }
}

const RPR_ORDER: &[&str] = &["ln", "noFill", "solidFill", "gradFill", "blipFill", "pattFill", "grpFill", "effectLst", "effectDag", "highlight", "uLnTx", "uLn", "uFillTx", "uFill", "latin", "ea", "cs", "sym", "hlinkClick", "hlinkMouseOver", "rtl", "extLst"];
const PPR_ORDER: &[&str] = &["lnSpc", "spcBef", "spcAft", "buClrTx", "buClr", "buSzTx", "buSzPct", "buSzPts", "buFontTx", "buFont", "buNone", "buAutoNum", "buChar", "buBlip", "tabLst", "defRPr", "extLst"];
const SPPR_ORDER: &[&str] = &["xfrm", "custGeom", "prstGeom", "noFill", "solidFill", "gradFill", "blipFill", "pattFill", "grpFill", "ln", "effectLst", "effectDag", "scene3d", "sp3d", "extLst"];

fn solid(c: &str) -> String {
    format!("<a:solidFill><a:srgbClr val=\"{}\"/></a:solidFill>", x(c.trim_start_matches('#')))
}

fn fill_xml(f: &str) -> String {
    if f == "none" { "<a:noFill/>".into() } else { solid(f) }
}

/// Run settings: the original's, with what changed from `was` to `now` applied.
fn rpr_xml(orig: Option<&str>, was: &Run, now: &Run, tag: &str) -> String {
    let mut e = orig.and_then(Elt::parse).unwrap_or_else(|| {
        let mut e = Elt::new("a:rPr");
        e.set("lang", Some("de-DE".into()));
        e.set("dirty", Some("0".into()));
        e
    });
    e.name = tag.to_string();
    let flag = |v: Option<bool>| v.map(|b| if b { "1".to_string() } else { "0".to_string() });
    if now.b != was.b {
        e.set("b", flag(now.b));
    }
    if now.i != was.i {
        e.set("i", flag(now.i));
    }
    if now.u != was.u {
        e.set("u", now.u.map(|u| if u { "sng".into() } else { "none".into() }));
    }
    if now.s != was.s {
        e.set("strike", now.s.map(|s| if s { "sngStrike".into() } else { "noStrike".into() }));
    }
    if now.sz != was.sz {
        e.set("sz", now.sz.map(|s| ((s * 100.0).round() as i64).to_string()));
    }
    if now.c != was.c {
        e.remove_kids(&FILLS);
        if let Some(c) = &now.c {
            e.insert("solidFill", solid(c), RPR_ORDER);
        }
    }
    if now.f != was.f {
        e.remove_kids(&["latin"]);
        if let Some(f) = &now.f {
            e.insert("latin", format!("<a:latin typeface=\"{}\"/>", x(f)), RPR_ORDER);
        }
    }
    if now.hl != was.hl {
        e.remove_kids(&["highlight"]);
        if let Some(c) = &now.hl {
            e.insert("highlight", format!("<a:highlight><a:srgbClr val=\"{}\"/></a:highlight>", x(c.trim_start_matches('#'))), RPR_ORDER);
        }
    }
    if now.bl != was.bl {
        e.set("baseline", now.bl.map(|v| ((v * 1000.0).round() as i64).to_string()));
    }
    if now.sp != was.sp {
        e.set("spc", now.sp.map(|v| ((v * 100.0).round() as i64).to_string()));
    }
    if now.cap != was.cap {
        e.set("cap", now.cap.clone());
    }
    // Attributes before children is what the schema wants; order of attributes is free.
    e.write()
}

/// The parts of an original text body: paragraph settings and runs, by index.
#[derive(Default)]
struct OrigText {
    ppr: Vec<Option<String>>,
    end: Vec<Option<String>>,
    /// Run kind (r, fld, br), its whole XML, and its settings.
    runs: Vec<(String, String, Option<String>)>,
    other: Vec<String>,
}

fn orig_text(raw: &str, tx: &Node) -> OrigText {
    let mut o = OrigText::default();
    let sl = |n: &Node| raw[n.start..n.end].to_string();
    for k in &tx.kids {
        if k.local() != "p" {
            o.other.push(sl(k));
            continue;
        }
        o.ppr.push(k.child("pPr").map(sl));
        o.end.push(k.child("endParaRPr").map(sl));
        for r in &k.kids {
            if matches!(r.local(), "r" | "fld" | "br") {
                o.runs.push((r.local().to_string(), sl(r), r.child("rPr").map(sl)));
            }
        }
    }
    o
}

fn paras_xml(paras: &[Para], orig: &OrigText, was: &[Para]) -> String {
    let was_runs: HashMap<usize, &Run> = was.iter().flat_map(|p| p.runs.iter()).filter_map(|r| r.x.map(|x| (x, r))).collect();
    let was_paras: HashMap<usize, &Para> = was.iter().filter_map(|p| p.x.map(|x| (x, p))).collect();
    let none = Run::default();
    let mut out = String::new();
    for p in paras {
        out.push_str("<a:p>");
        let wp = p.x.and_then(|i| was_paras.get(&i)).copied();
        let base = p.x.and_then(|i| orig.ppr.get(i).cloned().flatten());
        let changed = wp.is_none_or(|w| w.a != p.a || w.lvl != p.lvl || w.bu != p.bu || w.ls != p.ls || w.sb != p.sb || w.sa != p.sa);
        if changed || base.is_some() {
            let mut e = base.as_deref().and_then(Elt::parse).unwrap_or_else(|| Elt::new("a:pPr"));
            if changed {
                if wp.is_none_or(|w| w.a != p.a) {
                    e.set("algn", p.a.as_ref().map(|a| match a.as_str() { "c" => "ctr", "r" => "r", "j" => "just", _ => "l" }.to_string()));
                }
                if wp.is_none_or(|w| w.lvl != p.lvl) {
                    e.set("lvl", (p.lvl > 0).then(|| p.lvl.to_string()));
                }
                if wp.is_none_or(|w| w.ls != p.ls) {
                    e.remove_kids(&["lnSpc"]);
                    if let Some(v) = p.ls {
                        e.insert("lnSpc", format!("<a:lnSpc><a:spcPct val=\"{}\"/></a:lnSpc>", (v * 100000.0).round() as i64), PPR_ORDER);
                    }
                }
                for (k, was_v, now_v) in [("spcBef", wp.and_then(|w| w.sb), p.sb), ("spcAft", wp.and_then(|w| w.sa), p.sa)] {
                    if wp.is_none() || was_v != now_v {
                        e.remove_kids(&[k]);
                        if let Some(v) = now_v {
                            e.insert(k, format!("<a:{k}><a:spcPts val=\"{}\"/></a:{k}>", (v * 100.0).round() as i64), PPR_ORDER);
                        }
                    }
                }
                if wp.is_none_or(|w| w.bu != p.bu) {
                    e.remove_kids(&["buNone", "buAutoNum", "buChar", "buBlip"]);
                    match p.bu.as_deref() {
                        None => {}
                        Some("") => e.insert("buNone", "<a:buNone/>".into(), PPR_ORDER),
                        Some("1.") => e.insert("buAutoNum", "<a:buAutoNum type=\"arabicPeriod\"/>".into(), PPR_ORDER),
                        Some(c) => e.insert("buChar", format!("<a:buChar char=\"{}\"/>", x(c)), PPR_ORDER),
                    }
                    if p.bu.as_deref().is_some_and(|b| !b.is_empty()) && e.get("marL").is_none() {
                        let m = 342900 + 457200 * p.lvl as i64;
                        e.set("marL", Some(m.to_string()));
                        e.set("indent", Some("-342900".into()));
                    }
                }
            }
            if !(e.attrs.is_empty() && e.kids.is_empty()) || base.is_some() {
                out.push_str(&e.write());
            }
        }
        for r in &p.runs {
            let o = r.x.and_then(|i| orig.runs.get(i));
            let was = r.x.and_then(|i| was_runs.get(&i).copied()).unwrap_or(&none);
            let rpr = || rpr_xml(o.and_then(|o| o.2.as_deref()), was, r, "a:rPr");
            if r.t == "\n" {
                if let Some((k, raw, _)) = o
                    && k == "br"
                    && was == r
                {
                    out.push_str(raw);
                } else {
                    out.push_str(&format!("<a:br>{}</a:br>", rpr()));
                }
                continue;
            }
            match o {
                Some((k, raw, _)) if was == r && k != "br" => out.push_str(raw),
                Some((k, raw, _)) if k == "fld" => {
                    let e = Elt::parse(raw);
                    let attrs: String = e.map(|e| e.attrs.iter().map(|(k, v)| format!(" {k}=\"{v}\"")).collect()).unwrap_or_default();
                    out.push_str(&format!("<a:fld{attrs}>{}<a:t>{}</a:t></a:fld>", rpr(), x(&r.t)));
                }
                // A new field: slide number or date, filled in by the viewer.
                _ if r.fld && r.ft.as_deref().is_some_and(|f| f == "slidenum" || f.starts_with("datetime")) => {
                    let n = out.len() as u64 * 2654435761 % 0xFFFF_FFFF;
                    out.push_str(&format!("<a:fld id=\"{{{n:08X}-1D2C-4C6B-9F2E-{:012X}}}\" type=\"{}\">{}<a:t>{}</a:t></a:fld>", r.t.len() as u64 + n, x(r.ft.as_deref().unwrap_or("slidenum")), rpr(), x(&r.t)));
                }
                _ => out.push_str(&format!("<a:r>{}<a:t>{}</a:t></a:r>", rpr(), x(&r.t))),
            }
        }
        let end = p.x.and_then(|i| orig.end.get(i).cloned().flatten());
        match end {
            Some(e) => out.push_str(&e),
            None => {
                if let Some(r) = p.runs.iter().rev().find(|r| r.t != "\n") {
                    let o = r.x.and_then(|i| orig.runs.get(i)).and_then(|o| o.2.as_deref());
                    let was = r.x.and_then(|i| was_runs.get(&i).copied()).unwrap_or(&none);
                    out.push_str(&rpr_xml(o, was, r, "a:endParaRPr"));
                } else {
                    out.push_str("<a:endParaRPr lang=\"de-DE\" dirty=\"0\"/>");
                }
            }
        }
        out.push_str("</a:p>");
    }
    out
}

fn xfrm_xml(tag: &str, e: &Elem, child_box: Option<&str>) -> String {
    let mut a = String::new();
    if e.rot != 0.0 {
        a.push_str(&format!(" rot=\"{}\"", (e.rot * 60000.0).round() as i64));
    }
    if e.fh {
        a.push_str(" flipH=\"1\"");
    }
    if e.fv {
        a.push_str(" flipV=\"1\"");
    }
    format!("<{tag}{a}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/>{}</{tag}>", emu(e.x), emu(e.y), emu(e.w.max(0.0)), emu(e.h.max(0.0)), child_box.unwrap_or(""))
}

/// One element of the original slide, changed to match `now`.
fn patch_shape(raw: &str, was: &Elem, now: &Elem) -> String {
    let mut raw = raw.to_string();
    let geo = (was.x, was.y, was.w, was.h, was.rot, was.fh, was.fv) != (now.x, now.y, now.w, now.h, now.rot, now.fh, now.fv);
    // Markup compatibility blocks: change every alternative alike.
    if let Ok(t) = tree(&raw)
        && let Some(root) = t.kids.first()
        && root.local() == "AlternateContent"
    {
        let mut out = raw.clone();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for alt in &root.kids {
            if let Some(inner) = alt.kids.first() {
                spans.push((inner.start, inner.end));
            }
        }
        for (s, e) in spans.into_iter().rev() {
            let piece = patch_shape(&raw[s..e], was, now);
            out.replace_range(s..e, &piece);
        }
        return out;
    }
    if geo && let Ok(t) = tree(&raw) && let Some(root) = t.kids.first() {
        let edit = match root.local() {
            "graphicFrame" => root.child("xfrm").map(|xf| (xf.start, xf.end, xfrm_xml(&xf.name, now, None))),
            "grpSp" => root.child("grpSpPr").and_then(|p| p.child("xfrm")).map(|xf| {
                let ch: String = xf.kids.iter().filter(|k| k.local().starts_with("ch")).map(|k| raw[k.start..k.end].to_string()).collect();
                (xf.start, xf.end, xfrm_xml(&xf.name, now, Some(&ch)))
            }),
            _ => sp_pr(root).map(|p| match p.child("xfrm") {
                Some(xf) => (xf.start, xf.end, xfrm_xml(&xf.name, now, None)),
                None => {
                    let inner = raw[p.start..p.end].to_string();
                    if inner.ends_with("/>") {
                        (p.start, p.end, format!("<{0}>{1}</{0}>", p.name, xfrm_xml("a:xfrm", now, None)))
                    } else {
                        let open_end = p.start + inner.find('>').unwrap_or(0) + 1;
                        (open_end, open_end, xfrm_xml("a:xfrm", now, None))
                    }
                }
            }),
        };
        if let Some((s, e, r)) = edit {
            raw.replace_range(s..e, &r);
        }
    }
    let style = (&was.geom, &was.fill, &was.line, was.lw) != (&now.geom, &now.fill, &now.line, now.lw);
    if style && now.k == "sp" && let Ok(t) = tree(&raw) && let Some(root) = t.kids.first() && let Some(p) = root.child("spPr") {
        let mut e = Elt::parse(&raw[p.start..p.end]).unwrap_or_else(|| Elt::new(&p.name));
        if was.geom != now.geom && let Some(g) = &now.geom && g != "custom" {
            e.remove_kids(&["prstGeom", "custGeom"]);
            e.insert("prstGeom", format!("<a:prstGeom prst=\"{}\"><a:avLst/></a:prstGeom>", x(g)), SPPR_ORDER);
        }
        if was.fill != now.fill {
            e.remove_kids(&FILLS);
            if let Some(f) = &now.fill {
                e.insert("solidFill", fill_xml(f), SPPR_ORDER);
            }
        }
        if was.line != now.line || was.lw != now.lw {
            let old = e.kids.iter().find(|(n, _)| n == "ln").map(|(_, r)| r.clone());
            let mut ln = old.as_deref().and_then(Elt::parse).unwrap_or_else(|| Elt::new("a:ln"));
            if was.lw != now.lw {
                ln.set("w", now.lw.map(|w| emu(w).to_string()));
            }
            if was.line != now.line {
                ln.remove_kids(&FILLS);
                if let Some(l) = &now.line {
                    ln.insert("solidFill", fill_xml(l), &["noFill", "solidFill", "gradFill", "pattFill", "prstDash", "custDash", "round", "bevel", "miter", "headEnd", "tailEnd", "extLst"]);
                }
            }
            e.remove_kids(&["ln"]);
            e.insert("ln", ln.write(), SPPR_ORDER);
        }
        raw.replace_range(p.start..p.end, &e.write());
    }
    // Rows or columns added, removed or moved: the table is rebuilt from the
    // file's rows, cells and grid columns.
    if was.tbl != now.tbl
        && let (Some(wt), Some(nt)) = (&was.tbl, &now.tbl)
        && !wt.fixed
        && let Ok(t) = tree(&raw)
        && let Some(root) = t.kids.first()
        && let Some(tbl) = root.path(&["graphic", "graphicData", "tbl"])
        && let Some(rebuilt) = rebuild_table(&raw, tbl, wt, nt)
    {
        raw.replace_range(tbl.start..tbl.end, &rebuilt);
    }
    // Table cells whose text changed.
    else if was.tbl != now.tbl
        && let (Some(wt), Some(nt)) = (&was.tbl, &now.tbl)
        && let Ok(t) = tree(&raw)
        && let Some(root) = t.kids.first()
        && let Some(tbl) = root.path(&["graphic", "graphicData", "tbl"])
    {
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        for (ri, tr) in tbl.children("tr").enumerate() {
            for (ci, tc) in tr.children("tc").enumerate() {
                let (Some(w), Some(n)) = (wt.cells.get(ri).and_then(|r| r.get(ci)), nt.cells.get(ri).and_then(|r| r.get(ci))) else { continue };
                if w.paras == n.paras {
                    continue;
                }
                match tc.child("txBody") {
                    Some(tx) => {
                        let o = orig_text(&raw, tx);
                        edits.push((tx.start, tx.end, format!("<{0}>{1}{2}</{0}>", tx.name, o.other.concat(), paras_xml(&n.paras, &o, &w.paras))));
                    }
                    None => {
                        let at = tc.child("tcPr").map(|p| p.start).unwrap_or_else(|| raw[..tc.end].rfind("</").unwrap_or(tc.end));
                        edits.push((at, at, format!("<a:txBody><a:bodyPr/><a:lstStyle/>{}</a:txBody>", paras_xml(&n.paras, &OrigText::default(), &[]))));
                    }
                }
            }
        }
        edits.sort_by_key(|e| std::cmp::Reverse(e.0));
        for (s, e, r) in edits {
            raw.replace_range(s..e, &r);
        }
    }
    if was.paras != now.paras && let Some(paras) = &now.paras && let Ok(t) = tree(&raw) && let Some(root) = t.kids.first() {
        let empty = Vec::new();
        let was_p = was.paras.as_ref().unwrap_or(&empty);
        match root.child("txBody") {
            Some(tx) => {
                let o = orig_text(&raw, tx);
                let body = format!("<{0}>{1}{2}</{0}>", tx.name, o.other.concat(), paras_xml(paras, &o, was_p));
                raw.replace_range(tx.start..tx.end, &body);
            }
            None if root.local() == "sp" => {
                let body = format!("<p:txBody><a:bodyPr/><a:lstStyle/>{}</p:txBody>", paras_xml(paras, &OrigText::default(), &[]));
                let at = root.child("extLst").map(|e| e.start).unwrap_or_else(|| raw.rfind("</").unwrap_or(raw.len()));
                raw.insert_str(at, &body);
            }
            None => {}
        }
    }
    // The vertical anchor of the element's text.
    if was.va != now.va
        && let Ok(t) = tree(&raw)
        && let Some(root) = t.kids.first()
        && let Some(bp) = root.child("txBody").and_then(|tx| tx.child("bodyPr"))
        && let Some(mut e) = Elt::parse(&raw[bp.start..bp.end])
    {
        e.set("anchor", now.va.clone().filter(|v| matches!(v.as_str(), "t" | "ctr" | "b")));
        raw.replace_range(bp.start..bp.end, &e.write());
    }
    raw
}

/// A table whose rows or columns changed, built from the file's XML: each
/// row and column copies the one it stands for (or, when new, the one before
/// it). `None` while the rows and columns are the file's own.
fn rebuild_table(raw: &str, tbl: &Node, wt: &Table, nt: &Table) -> Option<String> {
    let trs: Vec<&Node> = tbl.children("tr").collect();
    let grid: Vec<&Node> = tbl.path(&["tblGrid"]).map(|g| g.children("gridCol").collect()).unwrap_or_default();
    let ro: Vec<Option<usize>> = if nt.ro.is_empty() { (0..nt.rows.len()).map(Some).collect() } else { nt.ro.clone() };
    let co: Vec<Option<usize>> = if nt.co.is_empty() { (0..nt.cols.len()).map(Some).collect() } else { nt.co.clone() };
    let same = |o: &[Option<usize>], n: usize| o.len() == n && o.iter().enumerate().all(|(i, v)| *v == Some(i));
    if (same(&ro, trs.len()) && same(&co, grid.len())) || ro.len() != nt.rows.len() || co.len() != nt.cols.len() || nt.cells.len() != ro.len() || trs.is_empty() || grid.is_empty() {
        return None;
    }
    // The file's row/column a position copies, and whether it is that one itself.
    let pick = |o: &[Option<usize>], i: usize, n: usize| -> (usize, bool) {
        if let Some(k) = o[i] {
            return (k.min(n - 1), k < n);
        }
        let k = o[..i].iter().rev().flatten().next().or_else(|| o[i..].iter().flatten().next()).copied().unwrap_or(0);
        (k.min(n - 1), false)
    };
    let mut used_rows = HashSet::new();
    let mut used_cols = HashSet::new();
    let col_own: Vec<(usize, bool)> = (0..co.len()).map(|j| {
        let (l, own) = pick(&co, j, grid.len());
        (l, own && used_cols.insert(l))
    }).collect();
    let sl = |n: &Node| raw[n.start..n.end].to_string();
    let mut out = format!("<{}>", tbl.name);
    if let Some(p) = tbl.child("tblPr") {
        out.push_str(&sl(p));
    }
    out.push_str("<a:tblGrid>");
    for (j, (l, own)) in col_own.iter().enumerate() {
        let mut g = Elt::parse(&sl(grid[*l]))?;
        g.set("w", Some(emu(nt.cols[j]).to_string()));
        if !own {
            g.remove_kids(&["extLst"]);
        }
        out.push_str(&g.write());
    }
    out.push_str("</a:tblGrid>");
    for (i, row) in nt.cells.iter().enumerate() {
        let (k, own) = pick(&ro, i, trs.len());
        let own = own && used_rows.insert(k);
        let tr = trs[k];
        let tcs: Vec<&Node> = tr.children("tc").collect();
        out.push_str(&format!("<{} h=\"{}\">", tr.name, emu(nt.rows.get(i).copied().unwrap_or(30.0))));
        for (j, (l, col_is_own)) in col_own.iter().enumerate() {
            let cell = row.get(j).cloned().unwrap_or_default();
            let Some(tc) = tcs.get(*l).or(tcs.last()) else { continue };
            let was = wt.cells.get(k).and_then(|r| r.get(*l));
            let kept = own && *col_is_own;
            if kept && was.is_some_and(|w| w.paras == cell.paras) {
                out.push_str(&sl(tc));
                continue;
            }
            let mut e = Elt::parse(&sl(tc))?;
            let o = tc.child("txBody").map(|tx| orig_text(raw, tx)).unwrap_or_default();
            let paras = if cell.paras.is_empty() {
                format!("<a:p>{}</a:p>", o.end.first().cloned().flatten().unwrap_or_else(|| "<a:endParaRPr lang=\"de-DE\" dirty=\"0\"/>".into()))
            } else if kept {
                paras_xml(&cell.paras, &o, was.map(|w| w.paras.as_slice()).unwrap_or(&[]))
            } else {
                // A copied cell keeps the look of the copied paragraphs, not their runs.
                let fresh: Vec<Para> = cell.paras.iter().map(|p| Para { x: None, runs: p.runs.iter().map(|r| Run { x: None, ..r.clone() }).collect(), ..p.clone() }).collect();
                paras_xml(&fresh, &OrigText::default(), &[])
            };
            let body = format!("<a:txBody>{}{paras}</a:txBody>", if o.other.is_empty() { "<a:bodyPr/><a:lstStyle/>".to_string() } else { o.other.concat() });
            e.remove_kids(&["txBody"]);
            e.kids.insert(0, ("txBody".into(), body));
            out.push_str(&e.write());
        }
        if own && let Some(x) = tr.child("extLst") {
            out.push_str(&sl(x));
        }
        out.push_str(&format!("</{}>", tr.name));
    }
    if let Some(x) = tbl.child("extLst") {
        out.push_str(&sl(x));
    }
    out.push_str(&format!("</{}>", tbl.name));
    Some(out)
}

/// A new element's XML.
fn new_shape(e: &Elem, id: u32, rid: Option<&str>, layout_xf: Option<[f64; 4]>) -> String {
    let xf = xfrm_xml("a:xfrm", e, None);
    match e.k.as_str() {
        // `rid` holds the icon's, the sound's link and its embedding ids.
        "audio" => {
            let mut ids = rid.unwrap_or("").split(' ');
            let (icon, link, embed) = (ids.next().unwrap_or(""), ids.next().unwrap_or(""), ids.next().unwrap_or(""));
            format!(
                "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"Audio {id}\"><a:hlinkClick r:id=\"\" action=\"ppaction://media\"/></p:cNvPr><p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr><p:nvPr><a:audioFile r:link=\"{link}\"/><p:extLst><p:ext uri=\"{{DAA4B4D4-6D71-4841-9C94-3DE7FCFB9230}}\"><p14:media xmlns:p14=\"http://schemas.microsoft.com/office/powerpoint/2010/main\" r:embed=\"{embed}\"/></p:ext></p:extLst></p:nvPr></p:nvPicPr><p:blipFill><a:blip r:embed=\"{icon}\"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr>{xf}<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>"
            )
        }
        "pic" => format!(
            "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"Picture {id}\"/><p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed=\"{}\"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr>{xf}<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>",
            rid.unwrap_or("")
        ),
        // A new table: its grid from the element's columns and rows, cells with their text.
        "obj" if e.chart.is_some() && e.tbl.is_none() && rid.is_some() => {
            let pxf = xfrm_xml("p:xfrm", e, None);
            format!(
                "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{id}\" name=\"Chart {id}\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>{pxf}<a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"{}\"/></a:graphicData></a:graphic></p:graphicFrame>",
                rid.unwrap_or_default()
            )
        }
        "obj" if e.tbl.is_some() => {
            let t = e.tbl.clone().unwrap_or_default();
            let cols: String = t.cols.iter().map(|w| format!("<a:gridCol w=\"{}\"/>", emu(*w))).collect();
            let mut rows = String::new();
            for (ri, row) in t.cells.iter().enumerate() {
                rows.push_str(&format!("<a:tr h=\"{}\">", emu(t.rows.get(ri).copied().unwrap_or(30.0))));
                for c in row {
                    let body = if c.paras.is_empty() { "<a:p><a:endParaRPr lang=\"de-DE\" dirty=\"0\"/></a:p>".to_string() } else { paras_xml(&c.paras, &OrigText::default(), &[]) };
                    // A new table has no table style, so each cell carries a thin grid line.
                    let edge = |n: &str| format!("<a:{n} w=\"12700\"><a:solidFill><a:srgbClr val=\"B8BFCC\"/></a:solidFill></a:{n}>");
                    let lines: String = ["lnL", "lnR", "lnT", "lnB"].iter().map(|n| edge(n)).collect();
                    let fill = format!("<a:tcPr>{lines}{}</a:tcPr>", c.fill.as_deref().filter(|f| *f != "none").map(solid).unwrap_or_default());
                    rows.push_str(&format!("<a:tc><a:txBody><a:bodyPr/><a:lstStyle/>{body}</a:txBody>{fill}</a:tc>"));
                }
                rows.push_str("</a:tr>");
            }
            let pxf = xfrm_xml("p:xfrm", e, None);
            format!(
                "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{id}\" name=\"Table {id}\"/><p:cNvGraphicFramePr><a:graphicFrameLocks noGrp=\"1\"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr>{pxf}<a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\"><a:tbl><a:tblPr firstRow=\"1\" bandRow=\"1\"/><a:tblGrid>{cols}</a:tblGrid>{rows}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"
            )
        }
        "line" => format!(
            "<p:cxnSp><p:nvCxnSpPr><p:cNvPr id=\"{id}\" name=\"Line {id}\"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr><p:spPr>{xf}<a:prstGeom prst=\"line\"><a:avLst/></a:prstGeom><a:ln w=\"{}\">{}</a:ln></p:spPr></p:cxnSp>",
            emu(e.lw.unwrap_or(1.5)),
            fill_xml(e.line.as_deref().unwrap_or("#000000"))
        ),
        _ => {
            let empty = Vec::new();
            let paras = e.paras.as_ref().unwrap_or(&empty);
            let body = if paras.is_empty() { "<a:p><a:endParaRPr lang=\"de-DE\" dirty=\"0\"/></a:p>".to_string() } else { paras_xml(paras, &OrigText::default(), &[]) };
            if let Some(ph) = &e.ph {
                let idx = e.phi.as_ref().map(|i| format!(" idx=\"{}\"", x(i))).unwrap_or_default();
                let kind = if ph == "obj" { String::new() } else { format!(" type=\"{}\"", x(ph)) };
                let same = layout_xf.is_some_and(|l| (l[0] - e.x).abs() < 0.5 && (l[1] - e.y).abs() < 0.5 && (l[2] - e.w).abs() < 0.5 && (l[3] - e.h).abs() < 0.5);
                let sppr = if same { "<p:spPr/>".to_string() } else { format!("<p:spPr>{xf}</p:spPr>") };
                return format!("<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"Placeholder {id}\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph{kind}{idx}/></p:nvPr></p:nvSpPr>{sppr}<p:txBody>{}<a:lstStyle/>{body}</p:txBody></p:sp>", e.va.as_deref().filter(|v| matches!(*v, "t" | "ctr" | "b")).map(|v| format!("<a:bodyPr anchor=\"{v}\"/>")).unwrap_or_else(|| "<a:bodyPr/>".into()));
            }
            let text_box = e.fill.as_deref().is_none_or(|f| f == "none") && e.geom.as_deref().is_none_or(|g| g == "rect") && e.line.as_deref().is_none_or(|l| l == "none");
            let fill = fill_xml(e.fill.as_deref().unwrap_or("none"));
            let ln = match &e.line {
                Some(l) if l != "none" => format!("<a:ln w=\"{}\">{}</a:ln>", emu(e.lw.unwrap_or(1.0)), solid(l)),
                _ => "<a:ln><a:noFill/></a:ln>".into(),
            };
            let anchor = e.va.as_deref().filter(|v| matches!(*v, "t" | "ctr" | "b")).unwrap_or(if text_box { "t" } else { "ctr" });
            format!(
                "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{} {id}\"/><p:cNvSpPr{}/><p:nvPr/></p:nvSpPr><p:spPr>{xf}<a:prstGeom prst=\"{}\"><a:avLst/></a:prstGeom>{fill}{ln}</p:spPr><p:txBody><a:bodyPr wrap=\"square\" rtlCol=\"0\" anchor=\"{anchor}\"/><a:lstStyle/>{body}</p:txBody></p:sp>",
                if text_box { "TextBox" } else { "Shape" },
                if text_box { " txBox=\"1\"" } else { "" },
                // A free-form geometry of the file has no preset: a rectangle stands in.
                x(e.geom.as_deref().filter(|g| *g != "custom" && !g.is_empty()).unwrap_or("rect"))
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Writing the package

const SLIDE_TYPE: &str = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const REL_SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
const REL_LAYOUT: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout";
const REL_IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const REL_AUDIO: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/audio";
const REL_MEDIA: &str = "http://schemas.microsoft.com/office/2007/relationships/media";
/// The speaker shown for sounds added in the editor.
const AUDIO_ICON: &[u8] = include_bytes!("pptx_audio.png");
const EMPTY_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"></Relationships>";
const BLANK_SLIDE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:sld xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/><a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>";

/// Media added by the editor (`upload:<name>` sources), by name.
pub type Uploads<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

fn shape_id(n: &Node) -> Option<u32> {
    let target = if n.local() == "AlternateContent" { n.child("Choice").and_then(|c| c.kids.first())? } else { n };
    let nv = target.kids.iter().find(|k| k.local().starts_with("nv"))?;
    nv.child("cNvPr").and_then(|c| c.num("id")).map(|v| v as u32)
}

fn max_id(n: &Node) -> u32 {
    let own = if n.local() == "cNvPr" { n.num("id").unwrap_or(0.0) as u32 } else { 0 };
    n.kids.iter().map(max_id).max().unwrap_or(0).max(own)
}

fn add_rel(rels: &mut String, id: &str, kind: &str, target: &str) {
    if let Some(at) = rels.rfind("</Relationships>") {
        rels.insert_str(at, &format!("<Relationship Id=\"{id}\" Type=\"{kind}\" Target=\"{}\"/>", x(target)));
    }
}

fn rel_ids(rels: &str) -> HashSet<String> {
    rels_of(rels).into_iter().map(|(i, _, _)| i).collect()
}

fn free_rid(used: &mut HashSet<String>, stem: &str) -> String {
    let mut n = 1;
    loop {
        let id = format!("{stem}{n}");
        if used.insert(id.clone()) {
            return id;
        }
        n += 1;
    }
}

struct Out {
    changed: BTreeMap<String, Vec<u8>>,
    removed: HashSet<String>,
    types: Vec<(String, String)>,
    exts: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
fn write_slide(pk: &Package, slide: &Slide, part: &str, base: &str, elems: &[&Elem], orig: &HashMap<u32, Elem>, uploads: Uploads, out: &mut Out) -> Result<()> {
    let copy = base != part;
    let base_xml = if base.is_empty() { BLANK_SLIDE.to_string() } else { pk.zip.text(base)?.ok_or_else(|| anyhow!("slide {base} missing"))? };
    let mut rels = if base.is_empty() { EMPTY_RELS.to_string() } else { pk.zip.text(&rels_path(base))?.unwrap_or_else(|| EMPTY_RELS.to_string()) };
    if copy && !base.is_empty() {
        // A copy points at the same things, but not at the original's notes page.
        let keep: Vec<(String, String, String)> = rels_of(&rels).into_iter().filter(|(_, t, _)| !t.ends_with("/notesSlide")).collect();
        let mut r = EMPTY_RELS.to_string();
        let ext = rels_of_raw(&rels);
        for (id, t, target) in keep {
            let mode = ext.get(&id).cloned().unwrap_or_default();
            if let Some(at) = r.rfind("</Relationships>") {
                r.insert_str(at, &format!("<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>", x(&id), x(&t), x(&target)));
            }
        }
        rels = r;
    }
    let mut used = rel_ids(&rels);
    // The layout.
    let cur_layout = rels_of(&rels).into_iter().find(|(_, t, _)| t.ends_with("/slideLayout"));
    let want = pk.layout(&slide.l).map(|l| l.part.clone()).or_else(|| cur_layout.as_ref().map(|(_, _, t)| part_path(part, t))).or_else(|| pk.layouts.first().map(|l| l.part.clone()));
    let rel_target = |p: &str| relative(part, p);
    match (&cur_layout, &want) {
        (Some((id, _, t)), Some(w)) if part_path(part, t) != *w => {
            rels = rels.replace(&format!("Target=\"{}\"", x(t)), &format!("Target=\"{}\"", x(&rel_target(w))));
            let _ = id;
        }
        (None, Some(w)) => {
            let id = free_rid(&mut used, "rIdL");
            add_rel(&mut rels, &id, REL_LAYOUT, &rel_target(w));
        }
        _ => {}
    }
    let layout_ph: Vec<Placeholder> = pk.layout(want.as_deref().unwrap_or("")).map(|l| pk.layout_line(l).ph).unwrap_or_default();

    let root = tree(&base_xml)?;
    let sld = root.kids.first().ok_or_else(|| anyhow!("empty slide"))?;
    let tree_node = sp_tree(&root).ok_or_else(|| anyhow!("slide without shapes"))?;
    let mut next_id = max_id(tree_node).max(1).saturating_add(1);
    let shapes: HashMap<u32, &Node> = tree_node.kids.iter().filter_map(|k| shape_id(k).filter(|_| !k.local().starts_with("nvGrp") && k.local() != "grpSpPr").map(|i| (i, k))).collect();
    let mut body = String::new();
    let mut tail = String::new();
    for k in &tree_node.kids {
        match k.local() {
            "nvGrpSpPr" | "grpSpPr" => body.push_str(&base_xml[k.start..k.end]),
            "extLst" => tail.push_str(&base_xml[k.start..k.end]),
            _ => {}
        }
    }
    let shape_order: Vec<u32> = tree_node.kids.iter().filter(|k| shapes.values().any(|n| std::ptr::eq(*n, *k))).filter_map(shape_id).collect();
    let mut kept_order: Vec<u32> = Vec::new();
    let mut pristine = true;
    // Shape ids of the elements, for the animations.
    let mut spids: HashMap<String, u32> = HashMap::new();
    for e in elems {
        let raw_of = |id: u32| shapes.get(&id).map(|n| &base_xml[n.start..n.end]);
        match e.reference.and_then(|r| raw_of(r).map(|raw| (r, raw))) {
            Some((r, raw)) => {
                kept_order.push(r);
                spids.insert(e.id.clone(), r);
                match orig.get(&r) {
                    Some(was) if strip(was) == strip(e) => body.push_str(raw),
                    Some(was) => {
                        pristine = false;
                        body.push_str(&patch_shape(raw, was, e));
                        // Chart data changed: the chart part's values (not for copies,
                        // which share the part with their original).
                        if !copy
                            && was.chart != e.chart
                            && let Some(c) = &e.chart
                            && let Ok(t) = tree(raw)
                            && let Some(rid) = t.kids.first().and_then(|n| n.path(&["graphic", "graphicData", "chart"])).and_then(|c| c.attr("id"))
                            && let Some((_, _, target)) = rels_of(&rels).into_iter().find(|(id, _, _)| *id == rid)
                        {
                            let path = part_path(part, &target);
                            if let Some(xml) = pk.zip.text(&path)?
                                && let Some(new) = chart_with_values(&xml, c)
                            {
                                out.changed.insert(path, new.into_bytes());
                            }
                        }
                    }
                    None => body.push_str(raw),
                }
            }
            None if e.reference.is_some() => {}
            None => {
                pristine = false;
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                let mut rid = None;
                if e.k == "pic" {
                    let Some(src) = &e.src else { continue };
                    let target = if let Some(name) = src.strip_prefix("upload:") {
                        let Some(bytes) = uploads(name) else { continue };
                        let ext = name.rsplit('.').next().unwrap_or("png").to_ascii_lowercase();
                        let media = format!("ppt/media/{}", name.replace(['/', '\\'], ""));
                        out.exts.insert(ext);
                        out.changed.insert(media.clone(), bytes);
                        media
                    } else {
                        src.clone()
                    };
                    let r = free_rid(&mut used, "rIdOI");
                    add_rel(&mut rels, &r, REL_IMAGE, &rel_target(&target));
                    rid = Some(r);
                }
                // A sound: its media part, linked and embedded, and the speaker icon.
                if e.k == "audio" {
                    let Some(src) = &e.src else { continue };
                    let target = if let Some(name) = src.strip_prefix("upload:") {
                        let Some(bytes) = uploads(name) else { continue };
                        let ext = name.rsplit('.').next().unwrap_or("wav").to_ascii_lowercase();
                        let media = format!("ppt/media/{}", name.replace(['/', '\\'], ""));
                        out.exts.insert(ext);
                        out.changed.insert(media.clone(), bytes);
                        media
                    } else {
                        src.clone()
                    };
                    let icon = "ppt/media/ondura-audio.png".to_string();
                    out.changed.entry(icon.clone()).or_insert_with(|| AUDIO_ICON.to_vec());
                    out.exts.insert("png".into());
                    let (ri, ra, rm) = (free_rid(&mut used, "rIdOI"), free_rid(&mut used, "rIdOA"), free_rid(&mut used, "rIdOM"));
                    add_rel(&mut rels, &ri, REL_IMAGE, &rel_target(&icon));
                    add_rel(&mut rels, &ra, REL_AUDIO, &rel_target(&target));
                    add_rel(&mut rels, &rm, REL_MEDIA, &rel_target(&target));
                    rid = Some(format!("{ri} {ra} {rm}"));
                }
                // A new chart: its own chart part with the data in it.
                if e.k == "obj" && e.tbl.is_none() && let Some(c) = &e.chart {
                    let mut n = 1;
                    let taken = |p: &str| pk.zip.names().any(|x| x == p) || out.changed.contains_key(p);
                    while taken(&format!("ppt/charts/chartO{n}.xml")) {
                        n += 1;
                    }
                    let path = format!("ppt/charts/chartO{n}.xml");
                    out.changed.insert(path.clone(), crate::sheetchart::chart_xml_values(c).into_bytes());
                    out.types.push((format!("/{path}"), "application/vnd.openxmlformats-officedocument.drawingml.chart+xml".into()));
                    let r = free_rid(&mut used, "rIdOC");
                    add_rel(&mut rels, &r, "http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart", &rel_target(&path));
                    rid = Some(r);
                }
                spids.insert(e.id.clone(), id);
                let lxf = e.ph.as_ref().and_then(|k| layout_ph.iter().find(|p| e.phi.is_some() && p.idx == e.phi).or_else(|| layout_ph.iter().find(|p| p.kind == *k))).map(|p| [p.x, p.y, p.w, p.h]);
                body.push_str(&new_shape(e, id, rid.as_deref(), lxf));
            }
        }
    }
    body.push_str(&tail);
    let mut xml = String::with_capacity(base_xml.len() + body.len());
    if pristine && kept_order == shape_order {
        xml.push_str(&base_xml);
    } else {
    xml.push_str(&base_xml[..tree_node.start]);
    let open_end = tree_node.start + base_xml[tree_node.start..].find('>').unwrap_or(0) + 1;
    xml.push_str(&base_xml[tree_node.start..open_end]);
    xml.push_str(&body);
    xml.push_str(&format!("</{}>", tree_node.name));
    xml.push_str(&base_xml[tree_node.end..]);
    }
    // Slide settings on the root tag.
    let open = &xml[sld.start..sld.start + xml[sld.start..].find('>').unwrap_or(0) + 1];
    let self_closing = open.ends_with("/>");
    let flags_now = (slide.hide, slide.nm);
    let flags_was = (sld.attr("show").is_some_and(|v| v == "0"), sld.attr("showMasterSp").is_some_and(|v| v == "0"));
    if flags_now != flags_was && let Some(mut e) = Elt::parse(&format!("{}{}", open.trim_end_matches("/>").trim_end_matches('>'), "/>")) {
        e.set("show", slide.hide.then(|| "0".to_string()));
        e.set("showMasterSp", slide.nm.then(|| "0".to_string()));
        let mut tag = e.write();
        if !self_closing {
            tag = tag.trim_end_matches("/>").to_string() + ">";
        }
        let len = open.len();
        xml.replace_range(sld.start..sld.start + len, &tag);
    }
    if let Ok(t) = tree(&base_xml)
        && let Some(root) = t.kids.first()
        && (transition_of(root) != slide.tr || advance_of(root) != slide.adv)
    {
        xml = if transition_of(root) != slide.tr { with_transition(&xml, &slide.tr, slide.adv) } else { with_advance(&xml, slide.adv) };
    }
    // Animations: rewritten when they changed and the file's were simple.
    if let Ok(t) = tree(&base_xml)
        && let Some(root) = t.kids.first()
    {
        let (was, simple) = anims_of(root);
        let now: Vec<Effect> = slide.an.iter().filter_map(|a| spids.get(&a.e).map(|id| (*id, a.k.clone(), a.w.clone()))).collect();
        if simple && was != now {
            xml = with_timing(&xml, &now);
        }
    }
    if xml != base_xml || copy {
        out.changed.insert(part.to_string(), xml.into_bytes());
    }
    let rels_name = rels_path(part);
    let base_rels = if base.is_empty() { None } else { pk.zip.text(&rels_path(base))? };
    if copy || base_rels.as_deref() != Some(rels.as_str()) {
        out.changed.insert(rels_name, rels.into_bytes());
    }
    Ok(())
}

/// TargetMode attributes of relationships (for external links), by id.
fn rels_of_raw(xml: &str) -> HashMap<String, String> {
    let Ok(t) = tree(xml) else { return HashMap::new() };
    t.kids.first().map(|r| r.kids.iter().filter_map(|k| Some((k.attr("Id")?, k.attr("TargetMode").map(|m| format!(" TargetMode=\"{}\"", x(&m))).unwrap_or_default()))).collect()).unwrap_or_default()
}

/// A path from one part to another, for relationship targets.
fn relative(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from.split('/').collect::<Vec<_>>()[..from.split('/').count().saturating_sub(1)].to_vec();
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir.iter().zip(&to_parts).take_while(|(a, b)| a == b).count();
    let mut out: Vec<String> = vec!["..".to_string(); from_dir.len() - common];
    out.extend(to_parts[common..].iter().map(|s| s.to_string()));
    out.join("/")
}

/// What decides whether an element changed (not its id or slide).
fn strip(e: &Elem) -> Elem {
    Elem { id: String::new(), s: String::new(), ..e.clone() }
}

fn notes_part(pk: &Package, slide: &str) -> Option<String> {
    rel_of_type(pk.zip, slide, "/notesSlide")
}

const REL_NOTES_MASTER: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesMaster";

/// The body paragraphs of notes text.
fn notes_paras(text: &str) -> String {
    text.split('\n').map(|l| if l.is_empty() { "<a:p><a:endParaRPr lang=\"de-DE\" dirty=\"0\"/></a:p>".to_string() } else { format!("<a:p><a:r><a:rPr lang=\"de-DE\" dirty=\"0\"/><a:t>{}</a:t></a:r></a:p>", x(l)) }).collect()
}

/// A new notes page: the slide picture and the notes.
fn notes_page(text: &str) -> String {
    format!(
        "{HEAD}<p:notes {NS}><p:cSld><p:spTree>{GROUP}<p:sp><p:nvSpPr><p:cNvPr id=\"2\" name=\"Slide Image Placeholder 1\"/><p:cNvSpPr><a:spLocks noGrp=\"1\" noRot=\"1\" noChangeAspect=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"sldImg\"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp><p:sp><p:nvSpPr><p:cNvPr id=\"3\" name=\"Notes Placeholder 2\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"body\" idx=\"1\"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{}</p:txBody></p:sp></p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:notes>",
        notes_paras(text)
    )
}

/// A notes master for a file that has none, with its own copy of the
/// presentation's theme; answers its part.
fn add_notes_master(zip: &Archive, pk: &Package, names: &mut HashSet<String>, out: &mut Out) -> Result<String> {
    let theme_src = zip.text(&rels_path(&pk.pres))?.and_then(|r| rels_of(&r).into_iter().find(|(_, t, _)| t.ends_with("/theme")).map(|(_, _, t)| part_path(&pk.pres, &t)));
    let theme = theme_src.and_then(|t| zip.text(&t).ok().flatten()).ok_or_else(|| anyhow!("no theme for the notes master"))?;
    let mut k = 1;
    while names.contains(&format!("ppt/theme/themeO{k}.xml")) {
        k += 1;
    }
    let tp = format!("ppt/theme/themeO{k}.xml");
    let mp = "ppt/notesMasters/notesMasterO1.xml".to_string();
    names.insert(tp.clone());
    names.insert(mp.clone());
    let ph = |id: u32, name: &str, kind: &str, xf: (i64, i64, i64, i64), body: &str| {
        format!("<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{name}\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph {kind}/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr>{body}</p:sp>", xf.0, xf.1, xf.2, xf.3)
    };
    let master = format!(
        "{HEAD}<p:notesMaster {NS}><p:cSld><p:bg><p:bgRef idx=\"1001\"><a:schemeClr val=\"bg1\"/></p:bgRef></p:bg><p:spTree>{GROUP}{}{}</p:spTree></p:cSld><p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/><p:notesStyle><a:lvl1pPr marL=\"0\" algn=\"l\"><a:defRPr sz=\"1200\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill><a:latin typeface=\"+mn-lt\"/></a:defRPr></a:lvl1pPr></p:notesStyle></p:notesMaster>",
        ph(2, "Slide Image Placeholder 1", "type=\"sldImg\" idx=\"2\"", (381000, 685800, 6096000, 3429000), ""),
        ph(3, "Notes Placeholder 2", "type=\"body\" idx=\"3\"", (685800, 4400550, 5486400, 3600450), "<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:endParaRPr lang=\"de-DE\"/></a:p></p:txBody>")
    );
    out.changed.insert(tp.clone(), theme.into_bytes());
    out.changed.insert(mp.clone(), master.into_bytes());
    let mut mrels = EMPTY_RELS.to_string();
    add_rel(&mut mrels, "rId1", "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme", &relative(&mp, &tp));
    out.changed.insert(rels_path(&mp), mrels.into_bytes());
    out.types.push((format!("/{tp}"), "application/vnd.openxmlformats-officedocument.theme+xml".into()));
    out.types.push((format!("/{mp}"), "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml".into()));
    Ok(mp)
}

/// The notes page with its body text replaced.
fn write_notes(xml: &str, text: &str) -> Option<String> {
    let root = tree(xml).ok()?;
    let t = sp_tree(&root)?;
    // The body placeholder (not the slide picture, which some files put first).
    let sp = t.kids.iter().find(|n| ph_of(n).is_some_and(|(k, _)| ph_class(&k) == "body" && k != "sldImg") && n.child("txBody").is_some())?;
    let tx = sp.child("txBody")?;
    let keep: String = tx.kids.iter().filter(|k| k.local() != "p").map(|k| &xml[k.start..k.end]).collect();
    let paras = notes_paras(text);
    let mut out = xml.to_string();
    out.replace_range(tx.start..tx.end, &format!("<{0}>{keep}{paras}</{0}>", tx.name));
    Some(out)
}

/// Write the edited state (text form) onto the original presentation.
pub fn write_onto(orig: &[u8], text: &str, uploads: Uploads) -> Result<Vec<u8>> {
    let zip = Archive::open(orig)?;
    let pk = Package::read(&zip)?;
    let st = State::parse(text);
    if st.slides.is_empty() {
        bail!("a presentation needs at least one slide");
    }
    let mut out = Out { changed: BTreeMap::new(), removed: HashSet::new(), types: vec![], exts: HashSet::new() };
    let existing: HashSet<String> = pk.slides.iter().map(|(p, _, _)| p.clone()).collect();
    let mut names: HashSet<String> = zip.names().map(str::to_string).collect();
    // The original elements of every slide that is a base for one in the state.
    let mut orig_elems: HashMap<String, HashMap<u32, Elem>> = HashMap::new();
    let mut orig_slides: HashMap<String, Slide> = HashMap::new();
    for s in &st.slides {
        for b in [&s.o, &s.from].into_iter().flatten() {
            if existing.contains(b) && !orig_elems.contains_key(b) {
                let (sl, el) = pk.read_slide(b, "x")?;
                orig_elems.insert(b.clone(), el.into_iter().filter_map(|e| e.reference.map(|r| (r, e))).collect());
                orig_slides.insert(b.clone(), sl);
            }
        }
    }
    let mut by_slide: HashMap<&str, Vec<&Elem>> = HashMap::new();
    for e in &st.elems {
        by_slide.entry(e.s.as_str()).or_default().push(e);
    }
    // The notes master, when the file has one; one made for new notes pages.
    let pres_rels_xml = zip.text(&rels_path(&pk.pres))?.unwrap_or_default();
    let mut notes_master: Option<String> = rels_of(&pres_rels_xml).into_iter().find(|(_, t, _)| t.ends_with("/notesMaster")).map(|(_, _, t)| part_path(&pk.pres, &t));
    let mut made_master: Option<String> = None;
    // Slides in order: kept, copied and new ones.
    let mut order: Vec<(String, Option<String>)> = Vec::new();
    let mut seen = HashSet::new();
    let mut n = 1;
    for s in &st.slides {
        let (part, base) = match &s.o {
            Some(o) if existing.contains(o) && seen.insert(o.clone()) => (o.clone(), o.clone()),
            _ => {
                let base = s.from.clone().filter(|f| existing.contains(f)).or_else(|| s.o.clone().filter(|o| existing.contains(o))).unwrap_or_default();
                while names.contains(&format!("ppt/slides/slide{n}.xml")) {
                    n += 1;
                }
                let part = format!("ppt/slides/slide{n}.xml");
                names.insert(part.clone());
                out.types.push((format!("/{part}"), SLIDE_TYPE.into()));
                (part, base)
            }
        };
        let empty = HashMap::new();
        let orig = orig_elems.get(&base).unwrap_or(&empty);
        let elems = by_slide.get(s.id.as_str()).cloned().unwrap_or_default();
        write_slide(&pk, s, &part, &base, &elems, orig, uploads, &mut out)?;
        // A background colour set in the editor (pictures stay as they are).
        let bg_was = orig_slides.get(&base).and_then(|o| o.bg.clone());
        if s.bg != bg_was && s.bg.as_ref().is_none_or(|b| b.img.is_none()) {
            let xml = match out.changed.get(&part) {
                Some(b) => Some(String::from_utf8_lossy(b).into_owned()),
                None => zip.text(&part)?,
            };
            if let Some(xml) = xml
                && let Some(new) = with_bg(&xml, s.bg.as_ref())
            {
                out.changed.insert(part.clone(), new.into_bytes());
            }
        }
        if s.o.as_deref() == Some(part.as_str())
            && let Some(was) = orig_slides.get(&part)
            && was.notes != s.notes
            && let Some(np) = notes_part(&pk, &part)
            && let Some(nx) = zip.text(&np)?
            && let Some(new) = write_notes(&nx, &s.notes)
        {
            out.changed.insert(np, new.into_bytes());
        }
        // Notes on a slide without a notes page: one is made.
        let rels_name = rels_path(&part);
        let slide_rels = match out.changed.get(&rels_name) {
            Some(b) => String::from_utf8_lossy(b).into_owned(),
            None => zip.text(&rels_name)?.unwrap_or_else(|| EMPTY_RELS.to_string()),
        };
        if !s.notes.trim().is_empty() && !rels_of(&slide_rels).iter().any(|(_, t, _)| t.ends_with("/notesSlide")) {
            let master = match &notes_master {
                Some(m) => m.clone(),
                None => {
                    let m = add_notes_master(&zip, &pk, &mut names, &mut out)?;
                    made_master = Some(m.clone());
                    notes_master = Some(m.clone());
                    m
                }
            };
            let mut k = 1;
            while names.contains(&format!("ppt/notesSlides/notesSlideO{k}.xml")) {
                k += 1;
            }
            let np = format!("ppt/notesSlides/notesSlideO{k}.xml");
            names.insert(np.clone());
            out.changed.insert(np.clone(), notes_page(&s.notes).into_bytes());
            let mut nrels = EMPTY_RELS.to_string();
            add_rel(&mut nrels, "rId1", REL_NOTES_MASTER, &relative(&np, &master));
            add_rel(&mut nrels, "rId2", REL_SLIDE, &relative(&np, &part));
            out.changed.insert(rels_path(&np), nrels.into_bytes());
            out.types.push((format!("/{np}"), "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml".into()));
            let mut srels = slide_rels;
            let mut used = rel_ids(&srels);
            let rid = free_rid(&mut used, "rIdON");
            add_rel(&mut srels, &rid, "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide", &relative(&part, &np));
            out.changed.insert(rels_name, srels.into_bytes());
        }
        order.push((part.clone(), s.o.clone().filter(|o| *o == part)));
    }
    // Slides no longer there go, with their notes pages.
    let kept: HashSet<&str> = order.iter().map(|(p, _)| p.as_str()).collect();
    for (p, _, _) in &pk.slides {
        if !kept.contains(p.as_str()) {
            if let Some(np) = notes_part(&pk, p) {
                out.removed.insert(rels_path(&np));
                out.removed.insert(np);
            }
            out.removed.insert(rels_path(p));
            out.removed.insert(p.clone());
        }
    }
    // The presentation part: slide list and relationships.
    let pres_xml = zip.text(&pk.pres)?.ok_or_else(|| anyhow!("presentation part missing"))?;
    let mut pres_rels = zip.text(&rels_path(&pk.pres))?.unwrap_or_else(|| EMPTY_RELS.to_string());
    let mut used = rel_ids(&pres_rels);
    let by_part: HashMap<&str, (&str, u32)> = pk.slides.iter().map(|(p, r, i)| (p.as_str(), (r.as_str(), *i))).collect();
    let mut next_sid = pk.slides.iter().map(|(_, _, i)| *i).max().unwrap_or(255).max(255).wrapping_add(1);
    let mut list = String::new();
    for (part, kept) in &order {
        match kept.as_deref().and_then(|k| by_part.get(k)) {
            Some((rid, sid)) => list.push_str(&format!("<p:sldId id=\"{sid}\" r:id=\"{}\"/>", x(rid))),
            None => {
                let rid = free_rid(&mut used, "rIdOS");
                add_rel(&mut pres_rels, &rid, REL_SLIDE, &relative(&pk.pres, part));
                list.push_str(&format!("<p:sldId id=\"{next_sid}\" r:id=\"{rid}\"/>"));
                next_sid = next_sid.wrapping_add(1);
            }
        }
    }
    // Relationships to removed slides go.
    for (p, rid, _) in &pk.slides {
        if !kept.contains(p.as_str())
            && let Ok(t) = tree(&pres_rels)
            && let Some(r) = t.kids.first().and_then(|r| r.kids.iter().find(|k| k.attr("Id").as_deref() == Some(rid.as_str())))
        {
            pres_rels.replace_range(r.start..r.end, "");
        }
    }
    let proot = tree(&pres_xml)?;
    let pnode = proot.child("presentation").ok_or_else(|| anyhow!("not a presentation"))?;
    let mut new_pres = pres_xml.clone();
    match pnode.child("sldIdLst") {
        Some(l) => new_pres.replace_range(l.start..l.end, &format!("<p:sldIdLst>{list}</p:sldIdLst>")),
        None => {
            let at = pnode.child("sldMasterIdLst").map(|m| m.end).or_else(|| pnode.child("notesMasterIdLst").map(|m| m.end)).unwrap_or(pnode.start + pres_xml[pnode.start..].find('>').unwrap_or(0) + 1);
            new_pres.insert_str(at, &format!("<p:sldIdLst>{list}</p:sldIdLst>"));
        }
    }
    if let Some(m) = &made_master {
        let rid = free_rid(&mut used, "rIdONM");
        add_rel(&mut pres_rels, &rid, REL_NOTES_MASTER, &relative(&pk.pres, m));
        let t = tree(&new_pres)?;
        let pn = t.child("presentation").ok_or_else(|| anyhow!("not a presentation"))?;
        let at = pn.child("sldMasterIdLst").map(|m| m.end).unwrap_or(pn.start + new_pres[pn.start..].find('>').unwrap_or(0) + 1);
        new_pres.insert_str(at, &format!("<p:notesMasterIdLst><p:notesMasterId r:id=\"{rid}\"/></p:notesMasterIdLst>"));
    }
    if new_pres != pres_xml {
        out.changed.insert(pk.pres.clone(), new_pres.into_bytes());
    }
    if zip.text(&rels_path(&pk.pres))?.as_deref() != Some(pres_rels.as_str()) {
        out.changed.insert(rels_path(&pk.pres), pres_rels.into_bytes());
    }
    // Masters: background and theme fonts the editor changed.
    let read_masters = pk.master_lines();
    for m in &st.masters {
        let Some(was) = read_masters.iter().find(|r| r.id == m.id) else { continue };
        if m.bg != was.bg
            && let Some(c) = m.bg.as_deref().and_then(hex_color)
            && let Some(xml) = zip.text(&m.id)?
        {
            out.changed.insert(m.id.clone(), with_master_bg(&xml, &c)?.into_bytes());
        }
        let fonts = |s: &str| !s.trim().is_empty() && s.len() <= 100;
        if (m.fh != was.fh || m.fb != was.fb) && fonts(&m.fh) && fonts(&m.fb)
            && let Some(theme) = rel_of_type(&zip, &m.id, "/theme")
            && let Some(xml) = zip.text(&theme)?
        {
            out.changed.insert(theme, with_theme_fonts(&xml, &m.fh, &m.fb)?.into_bytes());
        }
    }
    // Content types.
    let mut ct = zip.text("[Content_Types].xml")?.unwrap_or_default();
    let before = ct.clone();
    for r in &out.removed {
        let tag_start = ct.find(&format!("PartName=\"/{r}\"")).and_then(|i| ct[..i].rfind('<'));
        if let Some(s) = tag_start
            && let Some(e) = ct[s..].find("/>")
        {
            ct.replace_range(s..s + e + 2, "");
        }
    }
    if let Some(at) = ct.rfind("</Types>") {
        let mut add = String::new();
        for (p, t) in &out.types {
            if !ct.contains(&format!("PartName=\"{p}\"")) {
                add.push_str(&format!("<Override PartName=\"{p}\" ContentType=\"{t}\"/>"));
            }
        }
        for e in &out.exts {
            if !ct.to_ascii_lowercase().contains(&format!("extension=\"{e}\"")) {
                let mime = match e.as_str() { "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp", "wav" => "audio/wav", "mp3" => "audio/mpeg", "m4a" => "audio/mp4", _ => "image/png" };
                add.push_str(&format!("<Default Extension=\"{e}\" ContentType=\"{mime}\"/>"));
            }
        }
        ct.insert_str(at, &add);
    }
    if ct != before {
        out.changed.insert("[Content_Types].xml".into(), ct.into_bytes());
    }
    // The package.
    let mut entries = Vec::new();
    for name in zip.names().map(str::to_string).collect::<Vec<_>>() {
        if out.removed.contains(&name) {
            continue;
        }
        match out.changed.remove(&name) {
            Some(c) => entries.push(OutEntry::new(&name, &c)),
            None => {
                if let Some(raw) = zip.raw(&name)? {
                    entries.push(raw);
                }
            }
        }
    }
    for (name, c) in out.changed {
        if !out.removed.contains(&name) {
            entries.push(OutEntry::new(&name, &c));
        }
    }
    Ok(write(&entries))
}

/// A picture inside the package (for the editor).
pub fn media(data: &[u8], path: &str) -> Option<(Vec<u8>, &'static str)> {
    crate::docxfile::media(data, path)
}

// ---------------------------------------------------------------------------
// New presentations

const NS: &str = "xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"";
const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const GROUP: &str = "<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>";

fn ph_sp(id: u32, name: &str, ph: &str, xf: Option<(i64, i64, i64, i64)>, body: &str) -> String {
    let sppr = match xf {
        Some((x0, y0, w, h)) => format!("<p:spPr><a:xfrm><a:off x=\"{x0}\" y=\"{y0}\"/><a:ext cx=\"{w}\" cy=\"{h}\"/></a:xfrm></p:spPr>"),
        None => "<p:spPr/>".into(),
    };
    format!("<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{name}\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr>{ph}</p:nvPr></p:nvSpPr>{sppr}<p:txBody>{body}<a:lstStyle/><a:p><a:endParaRPr lang=\"de-DE\"/></a:p></p:txBody></p:sp>")
}

fn level(n: u32, sz: u32, bullet: bool) -> String {
    let mar = if bullet { 228600 + 457200 * (n as i64 - 1) } else { 0 };
    let bu = if bullet { "<a:buFont typeface=\"Arial\"/><a:buChar char=\"•\"/>" } else { "<a:buNone/>" };
    format!("<a:lvl{n}pPr marL=\"{mar}\" indent=\"{}\" algn=\"l\"><a:spcBef><a:spcPts val=\"1000\"/></a:spcBef>{bu}<a:defRPr sz=\"{sz}\" kern=\"1200\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill><a:latin typeface=\"+mn-lt\"/></a:defRPr></a:lvl{n}pPr>", if bullet { -228600 } else { 0 })
}

/// An empty 16:9 presentation with a title slide and the usual layouts.
pub fn empty_pptx() -> Vec<u8> {
    empty_pptx_sized(12192000, 6858000)
}

/// The same with another slide size (EMU).
pub fn empty_pptx_sized(cx: i64, cy: i64) -> Vec<u8> {
    let theme = format!("{HEAD}<a:theme xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" name=\"Ondura\"><a:themeElements><a:clrScheme name=\"Ondura\"><a:dk1><a:sysClr val=\"windowText\" lastClr=\"000000\"/></a:dk1><a:lt1><a:sysClr val=\"window\" lastClr=\"FFFFFF\"/></a:lt1><a:dk2><a:srgbClr val=\"1F2A44\"/></a:dk2><a:lt2><a:srgbClr val=\"E8EBF4\"/></a:lt2><a:accent1><a:srgbClr val=\"4A62D2\"/></a:accent1><a:accent2><a:srgbClr val=\"E07B39\"/></a:accent2><a:accent3><a:srgbClr val=\"2E9E6A\"/></a:accent3><a:accent4><a:srgbClr val=\"C43C5C\"/></a:accent4><a:accent5><a:srgbClr val=\"2A9DC4\"/></a:accent5><a:accent6><a:srgbClr val=\"8A5CC4\"/></a:accent6><a:hlink><a:srgbClr val=\"304BB4\"/></a:hlink><a:folHlink><a:srgbClr val=\"7A4BA0\"/></a:folHlink></a:clrScheme><a:fontScheme name=\"Ondura\"><a:majorFont><a:latin typeface=\"Calibri Light\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:majorFont><a:minorFont><a:latin typeface=\"Calibri\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:minorFont></a:fontScheme><a:fmtScheme name=\"Ondura\"><a:fillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:fillStyleLst><a:lnStyleLst><a:ln w=\"6350\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln><a:ln w=\"12700\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln><a:ln w=\"19050\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln></a:lnStyleLst><a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst><a:bgFillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>");
    let title_ph = "<p:ph type=\"title\"/>";
    let body = "<a:bodyPr/>";
    let master = format!(
        "{HEAD}<p:sldMaster {NS}><p:cSld><p:bg><p:bgRef idx=\"1001\"><a:schemeClr val=\"bg1\"/></p:bgRef></p:bg><p:spTree>{GROUP}{}{}</p:spTree></p:cSld><p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/><p:sldLayoutIdLst><p:sldLayoutId id=\"2147483649\" r:id=\"rId1\"/><p:sldLayoutId id=\"2147483650\" r:id=\"rId2\"/><p:sldLayoutId id=\"2147483651\" r:id=\"rId3\"/><p:sldLayoutId id=\"2147483652\" r:id=\"rId4\"/></p:sldLayoutIdLst><p:txStyles><p:titleStyle><a:lvl1pPr algn=\"l\"><a:buNone/><a:defRPr sz=\"4400\" kern=\"1200\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill><a:latin typeface=\"+mj-lt\"/></a:defRPr></a:lvl1pPr></p:titleStyle><p:bodyStyle>{}{}{}{}{}</p:bodyStyle><p:otherStyle><a:defPPr><a:defRPr lang=\"de-DE\"/></a:defPPr><a:lvl1pPr><a:defRPr sz=\"1800\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill><a:latin typeface=\"+mn-lt\"/></a:defRPr></a:lvl1pPr></p:otherStyle></p:txStyles></p:sldMaster>",
        ph_sp(2, "Title 1", title_ph, Some((838200, 365125, 10515600, 1325563)), "<a:bodyPr anchor=\"ctr\"/>"),
        ph_sp(3, "Text 2", "<p:ph type=\"body\" idx=\"1\"/>", Some((838200, 1825625, 10515600, 4351338)), body),
        level(1, 2800, true),
        level(2, 2400, true),
        level(3, 2000, true),
        level(4, 1800, true),
        level(5, 1800, true)
    );
    let layout = |name: &str, kind: &str, shapes: String| format!("{HEAD}<p:sldLayout {NS} type=\"{kind}\" preserve=\"1\"><p:cSld name=\"{name}\"><p:spTree>{GROUP}{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>");
    let l1 = layout(
        "Titelfolie",
        "title",
        ph_sp(2, "Title 1", "<p:ph type=\"ctrTitle\"/>", Some((1524000, 1122363, 9144000, 2387600)), "<a:bodyPr anchor=\"b\"/>").replace("<a:lstStyle/>", "<a:lstStyle><a:lvl1pPr algn=\"ctr\"><a:defRPr sz=\"6000\"/></a:lvl1pPr></a:lstStyle>")
            + &ph_sp(3, "Subtitle 2", "<p:ph type=\"subTitle\" idx=\"1\"/>", Some((1524000, 3602038, 9144000, 1655762)), body).replace("<a:lstStyle/>", "<a:lstStyle><a:lvl1pPr marL=\"0\" indent=\"0\" algn=\"ctr\"><a:buNone/><a:defRPr sz=\"2400\"/></a:lvl1pPr></a:lstStyle>"),
    );
    let l2 = layout("Titel und Inhalt", "obj", ph_sp(2, "Title 1", title_ph, None, body) + &ph_sp(3, "Content 2", "<p:ph idx=\"1\"/>", None, body));
    let l3 = layout("Nur Titel", "titleOnly", ph_sp(2, "Title 1", title_ph, None, body));
    let l4 = layout("Leer", "blank", String::new());
    let slide = format!(
        "{HEAD}<p:sld {NS}><p:cSld><p:spTree>{GROUP}{}{}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>",
        ph_sp(2, "Title 1", "<p:ph type=\"ctrTitle\"/>", None, "<a:bodyPr/>"),
        ph_sp(3, "Subtitle 2", "<p:ph type=\"subTitle\" idx=\"1\"/>", None, "<a:bodyPr/>")
    );
    let pres = format!("{HEAD}<p:presentation {NS} saveSubsetFonts=\"1\"><p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rId1\"/></p:sldMasterIdLst><p:sldIdLst><p:sldId id=\"256\" r:id=\"rId2\"/></p:sldIdLst><p:sldSz cx=\"{cx}\" cy=\"{cy}\"/><p:notesSz cx=\"6858000\" cy=\"9144000\"/><p:defaultTextStyle><a:defPPr><a:defRPr lang=\"de-DE\"/></a:defPPr></p:defaultTextStyle></p:presentation>");
    let rel = |items: &[(&str, &str, &str)]| {
        let mut s = format!("{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">");
        for (id, t, target) in items {
            s.push_str(&format!("<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/{t}\" Target=\"{target}\"/>"));
        }
        s + "</Relationships>"
    };
    let ov = |p: &str, t: &str| format!("<Override PartName=\"/ppt/{p}\" ContentType=\"application/vnd.openxmlformats-officedocument.{t}+xml\"/>");
    let types = format!(
        "{HEAD}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"png\" ContentType=\"image/png\"/><Default Extension=\"jpeg\" ContentType=\"image/jpeg\"/>{}{}{}{}{}{}{}{}</Types>",
        ov("presentation.xml", "presentationml.presentation.main"),
        ov("slideMasters/slideMaster1.xml", "presentationml.slideMaster"),
        ov("slideLayouts/slideLayout1.xml", "presentationml.slideLayout"),
        ov("slideLayouts/slideLayout2.xml", "presentationml.slideLayout"),
        ov("slideLayouts/slideLayout3.xml", "presentationml.slideLayout"),
        ov("slideLayouts/slideLayout4.xml", "presentationml.slideLayout"),
        ov("slides/slide1.xml", "presentationml.slide"),
        ov("theme/theme1.xml", "theme")
    );
    let to_master = [("rId1", "slideMaster", "../slideMasters/slideMaster1.xml")];
    write(&[
        OutEntry::new("[Content_Types].xml", types.as_bytes()),
        OutEntry::new("_rels/.rels", rel(&[("rId1", "officeDocument", "ppt/presentation.xml")]).as_bytes()),
        OutEntry::new("ppt/presentation.xml", pres.as_bytes()),
        OutEntry::new("ppt/_rels/presentation.xml.rels", rel(&[("rId1", "slideMaster", "slideMasters/slideMaster1.xml"), ("rId2", "slide", "slides/slide1.xml"), ("rId3", "theme", "theme/theme1.xml")]).as_bytes()),
        OutEntry::new("ppt/slideMasters/slideMaster1.xml", master.as_bytes()),
        OutEntry::new("ppt/slideMasters/_rels/slideMaster1.xml.rels", rel(&[("rId1", "slideLayout", "../slideLayouts/slideLayout1.xml"), ("rId2", "slideLayout", "../slideLayouts/slideLayout2.xml"), ("rId3", "slideLayout", "../slideLayouts/slideLayout3.xml"), ("rId4", "slideLayout", "../slideLayouts/slideLayout4.xml"), ("rId5", "theme", "../theme/theme1.xml")]).as_bytes()),
        OutEntry::new("ppt/slideLayouts/slideLayout1.xml", l1.as_bytes()),
        OutEntry::new("ppt/slideLayouts/slideLayout2.xml", l2.as_bytes()),
        OutEntry::new("ppt/slideLayouts/slideLayout3.xml", l3.as_bytes()),
        OutEntry::new("ppt/slideLayouts/slideLayout4.xml", l4.as_bytes()),
        OutEntry::new("ppt/slideLayouts/_rels/slideLayout1.xml.rels", rel(&to_master).as_bytes()),
        OutEntry::new("ppt/slideLayouts/_rels/slideLayout2.xml.rels", rel(&to_master).as_bytes()),
        OutEntry::new("ppt/slideLayouts/_rels/slideLayout3.xml.rels", rel(&to_master).as_bytes()),
        OutEntry::new("ppt/slideLayouts/_rels/slideLayout4.xml.rels", rel(&to_master).as_bytes()),
        OutEntry::new("ppt/slides/slide1.xml", slide.as_bytes()),
        OutEntry::new("ppt/slides/_rels/slide1.xml.rels", rel(&[("rId1", "slideLayout", "../slideLayouts/slideLayout1.xml")]).as_bytes()),
        OutEntry::new("ppt/theme/theme1.xml", theme.as_bytes()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved by LibreOffice Impress: a title slide; a slide with title,
    /// three paragraphs, a filled rectangle with text and a picture; a slide
    /// with an ellipse.
    const DECK: &[u8] = include_bytes!("testdata/libreoffice.pptx");

    fn no_uploads(_: &str) -> Option<Vec<u8>> {
        None
    }

    fn texts(st: &State, slide: &str) -> Vec<String> {
        st.elems.iter().filter(|e| e.s == slide).filter_map(|e| e.paras.as_ref()).map(|p| p.iter().map(|p| p.runs.iter().map(|r| r.t.as_str()).collect::<String>()).collect::<Vec<_>>().join("|")).collect()
    }

    #[test]
    fn charts_carry_their_values() {
        let text = read_pptx(include_bytes!("testdata/chart.pptx")).unwrap();
        let e: Elem = text.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).find(|e| e.what.as_deref() == Some("chart")).unwrap();
        let c = e.chart.unwrap();
        assert_eq!((c["kind"].as_str(), c["title"].as_str()), (Some("col"), Some("Quartal")));
        assert_eq!(c["cats"], serde_json::json!(["Jan", "Feb", "Mär"]));
        assert_eq!(c["series"][0]["name"], "Umsatz");
        assert_eq!(c["series"][1]["vals"], serde_json::json!([20.0, 25.0, 40.0]));
        assert_eq!(c["series"][0]["color"], "#004586");
    }

    #[test]
    fn chart_values_are_written() {
        let data: &[u8] = include_bytes!("testdata/chart.pptx");
        let text = read_pptx(data).unwrap();
        let line = text.lines().find(|l| l.starts_with("E ") && l.contains("\"chart\"")).unwrap();
        let mut e: Elem = serde_json::from_str(&line[2..]).unwrap();
        let c = e.chart.as_mut().unwrap();
        c["title"] = "Halbjahr".into();
        c["cats"] = serde_json::json!(["Jan", "Feb", "Mär", "Apr"]);
        c["series"][0]["name"] = "Erlös".into();
        c["series"][0]["vals"] = serde_json::json!([11.0, 31.0, 16.0, 50.0]);
        c["series"][1]["vals"] = serde_json::json!([1.0, 2.0, 3.0, 4.0]);
        let out = write_onto(data, &text.replace(line, &format!("E {}", serde_json::to_string(&e).unwrap())), &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let be: Elem = back.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).find(|e| e.chart.is_some()).unwrap();
        let bc = be.chart.unwrap();
        assert_eq!(bc["title"], "Halbjahr");
        assert_eq!(bc["cats"], serde_json::json!(["Jan", "Feb", "Mär", "Apr"]));
        assert_eq!(bc["series"][0]["name"], "Erlös");
        assert_eq!(bc["series"][0]["vals"], serde_json::json!([11.0, 31.0, 16.0, 50.0]));
        assert_eq!(bc["series"][1]["vals"][3], 4.0);
    }

    #[test]
    fn new_charts() {
        let text = read_pptx(DECK).unwrap();
        let slide = text.lines().find(|l| l.starts_with("S ")).map(|l| serde_json::from_str::<serde_json::Value>(&l[2..]).unwrap()["id"].as_str().unwrap().to_string()).unwrap();
        for kind in ["col", "line", "pie"] {
            let chart = serde_json::json!({ "kind": kind, "title": "Neu", "cats": ["A", "B", "C"], "series": [{ "name": "Reihe 1", "vals": [1.0, 2.5, 3.0] }, { "name": "Reihe 2", "vals": [2.0, 1.0, 4.0] }] });
            let e = Elem { id: "nc1".into(), s: slide.clone(), k: "obj".into(), what: Some("chart".into()), x: 50.0, y: 60.0, w: 400.0, h: 250.0, chart: Some(chart), ..Default::default() };
            let out = write_onto(DECK, &format!("{text}E {}\n", serde_json::to_string(&e).unwrap()), &no_uploads).unwrap();
            let back = read_pptx(&out).unwrap();
            let be: Elem = back.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).find(|e| e.chart.is_some()).expect("chart read back");
            let c = be.chart.unwrap();
            assert_eq!((c["kind"].as_str(), c["title"].as_str()), (Some(kind), Some("Neu")));
            assert_eq!(c["cats"], serde_json::json!(["A", "B", "C"]));
            assert_eq!(c["series"][0]["vals"], serde_json::json!([1.0, 2.5, 3.0]));
            let zip = crate::zipread::Archive::open(&out).unwrap();
            assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("/ppt/charts/chartO1.xml"));
            // Its data changed later stays in the chart (literals, no formulas).
            let line = back.lines().find(|l| l.starts_with("E ") && l.contains("\"chart\"")).unwrap();
            let mut e2: Elem = serde_json::from_str(&line[2..]).unwrap();
            e2.chart.as_mut().unwrap()["series"][0]["vals"] = serde_json::json!([9.0, 8.0, 7.0]);
            let out2 = write_onto(&out, &back.replace(line, &format!("E {}", serde_json::to_string(&e2).unwrap())), &no_uploads).unwrap();
            let again = read_pptx(&out2).unwrap();
            let c2 = again.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).find_map(|e| e.chart).unwrap();
            assert_eq!(c2["series"][0]["vals"], serde_json::json!([9.0, 8.0, 7.0]));
            assert_eq!(c2["cats"], serde_json::json!(["A", "B", "C"]));
            assert!(!crate::zipread::Archive::open(&out2).unwrap().text("ppt/charts/chartO1.xml").unwrap().unwrap().contains("Ref>"));
        }
    }

    #[test]
    fn notes_pages_are_made() {
        let data = empty_pptx();
        let text = read_pptx(&data).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        assert!(!sl.nz);
        sl.notes = "Begrüßung\nZweite Zeile".into();
        let mut second = sl.clone();
        second.id = "s9".into();
        second.o = None;
        second.notes = "Für die neue Folie".into();
        let edited = text.replace(line, &format!("S {}\nS {}", serde_json::to_string(&sl).unwrap(), serde_json::to_string(&second).unwrap()));
        let out = write_onto(&data, &edited, &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let slides: Vec<Slide> = back.lines().filter_map(|l| l.strip_prefix("S ")).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(slides.len(), 2);
        assert_eq!((slides[0].notes.as_str(), slides[0].nz), ("Begrüßung\nZweite Zeile", true));
        assert_eq!(slides[1].notes, "Für die neue Folie");
        let zip = crate::zipread::Archive::open(&out).unwrap();
        let pres = zip.text("ppt/presentation.xml").unwrap().unwrap();
        assert!(pres.find("<p:notesMasterIdLst>").unwrap() < pres.find("<p:sldIdLst>").unwrap());
        let ct = zip.text("[Content_Types].xml").unwrap().unwrap();
        assert!(ct.contains("notesMaster+xml") && ct.contains("notesSlide+xml"));
        // Changed again: the page made before is written over.
        let l0 = back.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut s0: Slide = serde_json::from_str(&l0[2..]).unwrap();
        s0.notes = "Neu".into();
        let out2 = write_onto(&out, &back.replace(l0, &format!("S {}", serde_json::to_string(&s0).unwrap())), &no_uploads).unwrap();
        let again = read_pptx(&out2).unwrap();
        assert!(again.contains("\"notes\":\"Neu\""), "{again}");
        assert_eq!(crate::zipread::Archive::open(&out2).unwrap().names().filter(|n| n.contains("notesMaster") && n.ends_with(".xml") && !n.contains("_rels")).count(), 1);
    }

    #[test]
    fn animations_are_written_and_read() {
        let text = read_pptx(DECK).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        assert!(sl.ae && sl.an.is_empty());
        let ids: Vec<String> = text.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).filter(|e| e.s == sl.id && e.reference.is_some()).map(|e| e.id).take(2).collect();
        assert_eq!(ids.len(), 2);
        sl.an = vec![Anim { e: ids[1].clone(), k: "fade".into(), w: String::new() }, Anim { e: ids[0].clone(), k: "fly".into(), w: String::new() }];
        let out = write_onto(DECK, &text.replace(line, &format!("S {}", serde_json::to_string(&sl).unwrap())), &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("S ")).unwrap();
        let bs: Slide = serde_json::from_str(&bl[2..]).unwrap();
        assert!(bs.ae);
        assert_eq!(bs.an.iter().map(|a| (a.e.as_str(), a.k.as_str())).collect::<Vec<_>>(), vec![(ids[1].as_str(), "fade"), (ids[0].as_str(), "fly")]);
        // Taken out again.
        let mut none = bs.clone();
        none.an.clear();
        let out2 = write_onto(&out, &back.replace(bl, &format!("S {}", serde_json::to_string(&none).unwrap())), &no_uploads).unwrap();
        let part = bs.o.clone().unwrap();
        assert!(!crate::zipread::Archive::open(&out2).unwrap().text(&part).unwrap().unwrap().contains("p:timing"));
    }

    #[test]
    fn more_effects_and_triggers_round_trip() {
        let text = read_pptx(DECK).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        let ids: Vec<String> = text.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str::<Elem>(l).unwrap()).filter(|e| e.s == sl.id && e.reference.is_some()).map(|e| e.id).take(2).collect();
        let a = |e: &str, k: &str, w: &str| Anim { e: e.to_string(), k: k.into(), w: w.into() };
        // Starts by itself, then a click with something after it.
        sl.an = vec![a(&ids[0], "zoom", "with"), a(&ids[1], "pulse", "")];
        let mut sl2 = sl.clone();
        sl2.an = vec![a(&ids[0], "wipe", ""), a(&ids[1], "out", "after")];
        for slide in [sl, sl2] {
            let out = write_onto(DECK, &text.replace(line, &format!("S {}", serde_json::to_string(&slide).unwrap())), &no_uploads).unwrap();
            let back = read_pptx(&out).unwrap();
            let bs: Slide = serde_json::from_str(&back.lines().find(|l| l.starts_with("S ")).unwrap()[2..]).unwrap();
            assert!(bs.ae);
            assert_eq!(bs.an, slide.an);
        }
        for k in ["appear", "fade", "fly", "wipe", "zoom", "float", "pulse", "spin", "out", "vanish"] {
            let (class, preset, _) = preset_of(k);
            assert_eq!(kind_of(class, &preset.to_string()).as_deref(), Some(k));
            assert!(tree(&timing_xml(&[(2, k.into(), String::new())]).replace("p:", "")).is_ok());
        }
    }

    #[test]
    fn motion_paths_and_other_effects_are_read() {
        let eff = |id: u32, class: &str, preset: &str, spid: u32, inner: &str| format!("<par><cTn id=\"{id}\" presetID=\"{preset}\" presetClass=\"{class}\" nodeType=\"clickEffect\"><childTnLst>{inner}<set><cBhvr><cTn id=\"9{id}\"/><tgtEl><spTgt spid=\"{spid}\"/></tgtEl></cBhvr></set></childTnLst></cTn></par>");
        let motion = "<animMotion origin=\"layout\" path=\"M 0 0 L 0.25 0.1 E\" pathEditMode=\"relative\"><cBhvr><cTn id=\"8\" dur=\"1500\" fill=\"hold\"/><tgtEl><spTgt spid=\"4\"/></tgtEl></cBhvr></animMotion>";
        let xml = format!("<sld><timing><tnLst><par><cTn id=\"1\"><childTnLst>{}{}{}</childTnLst></cTn></par></tnLst></timing></sld>", eff(2, "path", "0", 4, motion), eff(3, "emph", "3", 5, ""), eff(4, "exit", "2", 6, ""));
        let root = tree(&xml).unwrap();
        let (an, simple) = anims_of(root.child("sld").unwrap_or(&root));
        assert!(!simple);
        assert_eq!(an.iter().map(|(_, k, _)| k.as_str()).collect::<Vec<_>>(), ["path:1500:M 0 0 L 0.25 0.1 E", "m3", "x2"]);
    }

    #[test]
    fn transitions_are_written_and_read() {
        let text = read_pptx(DECK).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        assert_eq!(sl.tr, "");
        sl.tr = "push".into();
        let out = write_onto(DECK, &text.replace(line, &format!("S {}", serde_json::to_string(&sl).unwrap())), &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("S ")).unwrap();
        let bs: Slide = serde_json::from_str(&bl[2..]).unwrap();
        assert_eq!(bs.tr, "push");
        let part = bs.o.clone().unwrap();
        let xml = crate::zipread::Archive::open(&out).unwrap().text(&part).unwrap().unwrap();
        let (tr, map) = (xml.find("<p:transition").unwrap(), xml.find("<p:clrMapOvr").unwrap_or(0));
        assert!(tr > map, "after clrMapOvr: {xml}");
        // Taken out again.
        let mut none = bs.clone();
        none.tr = String::new();
        let out2 = write_onto(&out, &back.replace(bl, &format!("S {}", serde_json::to_string(&none).unwrap())), &no_uploads).unwrap();
        assert!(!crate::zipread::Archive::open(&out2).unwrap().text(&part).unwrap().unwrap().contains("transition"));
    }

    #[test]
    fn sounds_are_added_and_played() {
        let mut st = State::parse(&read_pptx(DECK).unwrap());
        let sid = st.slides[0].id.clone();
        st.elems.push(Elem { id: "rec1".into(), s: sid.clone(), k: "audio".into(), x: 700.0, y: 500.0, w: 24.0, h: 24.0, src: Some("upload:u1.wav".into()), ..Default::default() });
        st.slides[0].an.insert(0, Anim { e: "rec1".into(), k: "play".into(), w: "with".into() });
        st.slides[0].adv = Some(4.0);
        let mut wav = b"RIFF\x24\0\0\0WAVEfmt ".to_vec();
        wav.extend_from_slice(&[0; 32]);
        let bytes = wav.clone();
        let up = move |n: &str| (n == "u1.wav").then(|| bytes.clone());
        let out = write_onto(DECK, &st.text(), &up).unwrap();
        let back = State::parse(&read_pptx(&out).unwrap());
        let snd = back.elems.iter().find(|e| e.s == sid && e.k == "audio").expect("sound read back");
        assert_eq!(snd.src.as_deref(), Some("ppt/media/u1.wav"));
        let sl = back.slides.iter().find(|s| s.id == sid).unwrap();
        assert_eq!(sl.an.first().map(|a| (a.e.as_str(), a.k.as_str(), a.w.as_str())), Some((snd.id.as_str(), "play", "with")));
        assert!(sl.ae, "the timing stays editable");
        let zip = Archive::open(&out).unwrap();
        assert_eq!(zip.read("ppt/media/u1.wav").unwrap().unwrap(), wav);
        assert!(zip.read("ppt/media/ondura-audio.png").unwrap().is_some());
        let xml = zip.text(sl.o.as_deref().unwrap()).unwrap().unwrap();
        assert!(xml.contains("<a:audioFile r:link=") && xml.contains("cmd=\"playFrom(0.0)\"") && xml.contains("<p:cMediaNode"), "{xml}");
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("Extension=\"wav\" ContentType=\"audio/wav\""));
    }

    #[test]
    fn morph_is_written_with_a_fade_fallback() {
        let text = read_pptx(DECK).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        sl.tr = "morph".into();
        sl.adv = Some(3.0);
        let out = write_onto(DECK, &text.replace(line, &format!("S {}", serde_json::to_string(&sl).unwrap())), &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("S ")).unwrap();
        let bs: Slide = serde_json::from_str(&bl[2..]).unwrap();
        assert_eq!((bs.tr.as_str(), bs.adv), ("morph", Some(3.0)));
        let xml = crate::zipread::Archive::open(&out).unwrap().text(&bs.o.clone().unwrap()).unwrap().unwrap();
        assert!(xml.contains("<p159:morph option=\"byObject\"/>") && xml.contains("<mc:Fallback><p:transition spd=\"slow\" advTm=\"3000\"><p:fade/>"), "{xml}");
        // Another transition replaces both branches.
        let mut push = bs.clone();
        push.tr = "push".into();
        let out2 = write_onto(&out, &back.replace(bl, &format!("S {}", serde_json::to_string(&push).unwrap())), &no_uploads).unwrap();
        let xml2 = crate::zipread::Archive::open(&out2).unwrap().text(&bs.o.unwrap()).unwrap().unwrap();
        assert!(!xml2.contains("morph") && xml2.matches("<p:transition").count() == 1, "{xml2}");
    }

    #[test]
    fn auto_advance_and_text_settings_are_written_and_read() {
        let text = read_pptx(DECK).unwrap();
        let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
        let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
        sl.adv = Some(4.5);
        let mut changed = text.replace(line, &format!("S {}", serde_json::to_string(&sl).unwrap()));
        // The first element with text: highlight, raised, spaced, capitals;
        // its paragraph gets line spacing and space after; anchored at the bottom.
        let el = changed.lines().find(|l| l.starts_with("E ") && l.contains("\"paras\"") && l.contains("\"t\":\"")).unwrap().to_string();
        let mut e: Elem = serde_json::from_str(&el[2..]).unwrap();
        let p = &mut e.paras.as_mut().unwrap()[0];
        p.ls = Some(1.5);
        p.sa = Some(6.0);
        let r = p.runs.iter_mut().find(|r| !r.t.is_empty()).unwrap();
        r.hl = Some("#ffff00".into());
        r.bl = Some(30.0);
        r.sp = Some(1.5);
        r.cap = Some("small".into());
        e.va = Some("b".into());
        e.paras.as_mut().unwrap().push(Para { runs: vec![Run { t: "2".into(), fld: true, ft: Some("slidenum".into()), ..Default::default() }], ..Default::default() });
        changed = changed.replace(&el, &format!("E {}", serde_json::to_string(&e).unwrap()));
        let out = write_onto(DECK, &changed, &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let bs: Slide = serde_json::from_str(&back.lines().find(|l| l.starts_with("S ")).unwrap()[2..]).unwrap();
        assert_eq!(bs.adv, Some(4.5));
        assert_eq!(bs.tr, "");
        let be: Elem = serde_json::from_str(&back.lines().find(|l| l.starts_with(&format!("E {{\"id\":\"{}\"", e.id))).unwrap()[2..]).unwrap();
        assert_eq!(be.va.as_deref(), Some("b"));
        let bp = &be.paras.as_ref().unwrap()[0];
        assert_eq!((bp.ls, bp.sa), (Some(1.5), Some(6.0)));
        let br = bp.runs.iter().find(|r| !r.t.is_empty()).unwrap();
        assert_eq!((br.hl.as_deref(), br.bl, br.sp, br.cap.as_deref()), (Some("#ffff00"), Some(30.0), Some(1.5), Some("small")));
        let field = &be.paras.as_ref().unwrap().last().unwrap().runs[0];
        assert!(field.fld && field.ft.as_deref() == Some("slidenum") && field.t == "2");
        // Auto-advance kept when a transition is set, and dropped again.
        let mut tr = bs.clone();
        tr.tr = "fade".into();
        let bl = back.lines().find(|l| l.starts_with("S ")).unwrap();
        let out2 = write_onto(&out, &back.replace(bl, &format!("S {}", serde_json::to_string(&tr).unwrap())), &no_uploads).unwrap();
        let b2 = read_pptx(&out2).unwrap();
        let s2: Slide = serde_json::from_str(&b2.lines().find(|l| l.starts_with("S ")).unwrap()[2..]).unwrap();
        assert_eq!((s2.tr.as_str(), s2.adv), ("fade", Some(4.5)));
        let mut off = s2.clone();
        off.adv = None;
        let l2 = b2.lines().find(|l| l.starts_with("S ")).unwrap();
        let out3 = write_onto(&out2, &b2.replace(l2, &format!("S {}", serde_json::to_string(&off).unwrap())), &no_uploads).unwrap();
        let s3: Slide = serde_json::from_str(&read_pptx(&out3).unwrap().lines().find(|l| l.starts_with("S ")).unwrap()[2..]).unwrap();
        assert_eq!((s3.tr.as_str(), s3.adv), ("fade", None));
    }

    #[test]
    fn slide_backgrounds_are_written() {
        for deck in [DECK.to_vec(), empty_pptx()] {
            let text = read_pptx(&deck).unwrap();
            let line = text.lines().find(|l| l.starts_with("S ")).unwrap();
            let mut sl: Slide = serde_json::from_str(&line[2..]).unwrap();
            sl.bg = Some(Bg { c: Some("#1f4e79".into()), img: None });
            let out = write_onto(&deck, &text.replace(line, &format!("S {}", serde_json::to_string(&sl).unwrap())), &no_uploads).unwrap();
            let back = read_pptx(&out).unwrap();
            let bl = back.lines().find(|l| l.starts_with("S ")).unwrap();
            let bs: Slide = serde_json::from_str(&bl[2..]).unwrap();
            assert_eq!(bs.bg.as_ref().and_then(|b| b.c.as_deref()), Some("#1f4e79"), "{bl}");
            // Back to the layout's.
            let mut none = bs.clone();
            none.bg = None;
            let out2 = write_onto(&out, &back.replace(bl, &format!("S {}", serde_json::to_string(&none).unwrap())), &no_uploads).unwrap();
            let part = bs.o.clone().unwrap();
            assert!(!crate::zipread::Archive::open(&out2).unwrap().text(&part).unwrap().unwrap().contains("bgPr"));
        }
    }

    #[test]
    fn new_tables() {
        let text = read_pptx(DECK).unwrap();
        let slide = text.lines().find(|l| l.starts_with("S ")).map(|l| serde_json::from_str::<serde_json::Value>(&l[2..]).unwrap()["id"].as_str().unwrap().to_string()).unwrap();
        let cell = |t: &str| Cell { paras: vec![Para { runs: vec![Run { t: t.into(), ..Default::default() }], ..Default::default() }], fill: None };
        let e = Elem { id: "nt1".into(), s: slide, k: "obj".into(), x: 50.0, y: 100.0, w: 300.0, h: 60.0, tbl: Some(Table { cols: vec![150.0, 150.0], rows: vec![30.0, 30.0], cells: vec![vec![cell("A"), cell("B")], vec![cell("1"), cell("2")]], ..Default::default() }), ..Default::default() };
        let edited = format!("{text}E {}\n", serde_json::to_string(&e).unwrap());
        let out = write_onto(DECK, &edited, &no_uploads).unwrap();
        let back = read_pptx(&out).unwrap();
        let line = back.lines().find(|l| l.starts_with("E ") && l.contains("\"tbl\"")).unwrap();
        let be: Elem = serde_json::from_str(&line[2..]).unwrap();
        let t = be.tbl.unwrap();
        assert_eq!((t.cols.len(), t.rows.len()), (2, 2));
        assert_eq!(t.cells[1][1].paras[0].runs[0].t, "2");
        assert_eq!((be.x, be.w), (50.0, 300.0));
    }

    #[test]
    fn table_cells_are_written() {
        let data: &[u8] = include_bytes!("testdata/table.pptx");
        let text = read_pptx(data).unwrap();
        let line = text.lines().find(|l| l.starts_with("E ") && l.contains("\"tbl\"")).unwrap();
        let mut e: Elem = serde_json::from_str(&line[2..]).unwrap();
        let tbl = e.tbl.as_mut().unwrap();
        assert_eq!(tbl.cells[1][1].paras[0].runs[0].t, "120");
        tbl.cells[1][1].paras[0].runs[0].t = "135".into();
        tbl.cells[0][0].paras.push(Para { runs: vec![Run { t: "zweite Zeile".into(), ..Default::default() }], ..Default::default() });
        let edited = text.replace(line, &format!("E {}", serde_json::to_string(&e).unwrap()));
        let out = write_onto(data, &edited, &|_: &str| None).unwrap();
        let back = read_pptx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("E ") && l.contains("\"tbl\"")).unwrap();
        let be: Elem = serde_json::from_str(&bl[2..]).unwrap();
        let bt = be.tbl.unwrap();
        assert_eq!(bt.cells[1][1].paras[0].runs[0].t, "135");
        // The cell keeps its look (the run it came from).
        assert_eq!(bt.cells[1][1].paras[0].runs[0].sz, Some(18.0));
        assert_eq!(bt.cells[0][0].paras.len(), 2);
        assert_eq!(bt.cells[1][0].paras[0].runs[0].t, "Nord");
    }

    #[test]
    fn table_rows_and_columns_change() {
        let data: &[u8] = include_bytes!("testdata/table.pptx");
        let text = read_pptx(data).unwrap();
        let line = text.lines().find(|l| l.starts_with("E ") && l.contains("\"tbl\"")).unwrap();
        let mut e: Elem = serde_json::from_str(&line[2..]).unwrap();
        let t = e.tbl.as_mut().unwrap();
        assert!(!t.fixed);
        // A new row between the two, and the first column removed.
        let new_cell = Cell { paras: vec![Para { runs: vec![Run { t: "neu".into(), ..Default::default() }], ..Default::default() }], fill: None };
        t.cells.insert(1, vec![Cell::default(), new_cell]);
        for r in t.cells.iter_mut() {
            r.remove(0);
        }
        t.rows.insert(1, 25.0);
        t.cols.remove(0);
        t.ro = vec![Some(0), None, Some(1)];
        t.co = vec![Some(1)];
        let edited = text.replace(line, &format!("E {}", serde_json::to_string(&e).unwrap()));
        let out = write_onto(data, &edited, &|_: &str| None).unwrap();
        let back = read_pptx(&out).unwrap();
        let bl = back.lines().find(|l| l.starts_with("E ") && l.contains("\"tbl\"")).unwrap();
        let bt: Elem = serde_json::from_str(&bl[2..]).unwrap();
        let bt = bt.tbl.unwrap();
        assert_eq!((bt.rows.len(), bt.cols.len()), (3, 1));
        assert_eq!(bt.cells[0][0].paras[0].runs[0].t, "Umsatz");
        assert_eq!(bt.cells[1][0].paras[0].runs[0].t, "neu");
        assert_eq!(bt.cells[2][0].paras[0].runs[0].t, "120");
        // The kept cell keeps its run's look.
        assert_eq!(bt.cells[2][0].paras[0].runs[0].sz, Some(18.0));
        assert_eq!(bt.rows[1], 25.0);
    }

    #[test]
    fn reads_slides_and_elements() {
        let st = State::parse(&read_pptx(DECK).unwrap());
        assert_eq!((st.size.w, st.size.h), (793.75, 446.5));
        assert_eq!(st.slides.len(), 3);
        assert_eq!(texts(&st, "s2"), vec!["Umsatz", "Plus 12 Prozent|Neue Kunden: 40|Marge stabil", "Kasten"]);
        let rect = st.elems.iter().find(|e| texts(&State { elems: vec![(*e).clone()], ..Default::default() }, &e.s) == vec!["Kasten"]).unwrap();
        assert_eq!((rect.fill.as_deref(), rect.geom.as_deref(), rect.x, rect.y), (Some("#2b5797"), Some("rect"), 510.24, 340.16));
        let pic = st.elems.iter().find(|e| e.k == "pic").unwrap();
        assert_eq!(pic.src.as_deref(), Some("ppt/media/image1.png"));
        assert_eq!(st.elems.iter().find(|e| e.s == "s3" && e.geom.as_deref() == Some("ellipse")).unwrap().fill.as_deref(), Some("#e0a000"));
    }

    #[test]
    fn unchanged_state_keeps_every_part() {
        let out = write_onto(DECK, &read_pptx(DECK).unwrap(), &no_uploads).unwrap();
        let (a, b) = (Archive::open(DECK).unwrap(), Archive::open(&out).unwrap());
        for n in a.names() {
            assert!(a.read(n).unwrap() == b.read(n).unwrap(), "{n} changed");
        }
        assert_eq!(a.names().count(), b.names().count());
    }

    #[test]
    fn edits_are_written_back() {
        let mut st = State::parse(&read_pptx(DECK).unwrap());
        // Title text and a bold word.
        let title = st.elems.iter_mut().find(|e| e.s == "s2" && e.ph.as_deref() == Some("title")).unwrap();
        let p = &mut title.paras.as_mut().unwrap()[0];
        p.runs[0].t = "Umsatz 2026".into();
        p.runs.push(Run { t: " stark".into(), b: Some(true), sz: Some(40.0), c: Some("#c00000".into()), ..Default::default() });
        // The rectangle moves and turns green; the picture goes.
        let rect = st.elems.iter_mut().find(|e| e.s == "s2" && e.fill.as_deref() == Some("#2b5797")).unwrap();
        rect.x = 100.0;
        rect.fill = Some("#00a000".into());
        st.elems.retain(|e| e.k != "pic");
        // A new text box and an uploaded picture.
        st.elems.push(Elem { id: "n1".into(), s: "s2".into(), k: "sp".into(), x: 50.0, y: 380.0, w: 300.0, h: 40.0, fill: Some("none".into()), paras: Some(vec![Para { runs: vec![Run { t: "Neu im Browser".into(), sz: Some(20.0), ..Default::default() }], ..Default::default() }]), ..Default::default() });
        st.elems.push(Elem { id: "n2".into(), s: "s1".into(), k: "pic".into(), x: 10.0, y: 10.0, w: 40.0, h: 20.0, src: Some("upload:logo.png".into()), ..Default::default() });
        // Slides: the third goes, the second is copied to the end, a new one from a layout comes first.
        let layout = st.layouts[0].id.clone();
        st.slides.retain(|s| s.id != "s3");
        st.elems.retain(|e| e.s != "s3");
        let mut copy = st.slides[1].clone();
        copy.id = "c1".into();
        copy.from = copy.o.take();
        st.slides.push(copy);
        let copied: Vec<Elem> = st.elems.iter().filter(|e| e.s == "s2").cloned().map(|mut e| { e.s = "c1".into(); e }).collect();
        st.elems.extend(copied);
        st.slides.insert(0, Slide { id: "n".into(), l: layout, ..Default::default() });
        st.elems.push(Elem { id: "t".into(), s: "n".into(), k: "sp".into(), ph: Some("title".into()), x: 39.69, y: 17.8, w: 714.3, h: 74.52, paras: Some(vec![Para { runs: vec![Run { t: "Neue Folie".into(), ..Default::default() }], ..Default::default() }]), ..Default::default() });
        let png = std::fs::read("src/testdata/libreoffice.pptx").ok().and_then(|d| Archive::open(&d).ok()?.read("ppt/media/image1.png").ok()?).unwrap();
        let up = move |n: &str| (n == "logo.png").then(|| png.clone());
        let out = write_onto(DECK, &st.text(), &up).unwrap();
        let back = State::parse(&read_pptx(&out).unwrap());
        assert_eq!(back.slides.len(), 4);
        assert_eq!(texts(&back, "s1"), vec!["Neue Folie"]);
        assert_eq!(texts(&back, "s3")[0], "Umsatz 2026 stark");
        assert_eq!(texts(&back, "s3"), texts(&back, "s4"), "copied slide");
        let t = back.elems.iter().find(|e| e.s == "s3" && e.ph.as_deref() == Some("title")).unwrap();
        let r = &t.paras.as_ref().unwrap()[0].runs[1];
        assert_eq!((r.b, r.sz, r.c.as_deref()), (Some(true), Some(40.0), Some("#c00000")));
        // The first run kept its settings (Arial, 44 pt).
        assert_eq!(t.paras.as_ref().unwrap()[0].runs[0].sz, Some(44.0));
        let rect = back.elems.iter().find(|e| e.s == "s3" && e.fill.as_deref() == Some("#00a000")).unwrap();
        assert_eq!((rect.x, rect.y), (100.0, 340.16));
        assert!(back.elems.iter().any(|e| e.s == "s3" && texts(&State { elems: vec![e.clone()], ..Default::default() }, "s3") == vec!["Neu im Browser"]));
        assert!(!back.elems.iter().any(|e| e.s == "s3" && e.k == "pic"));
        let logo = back.elems.iter().find(|e| e.s == "s2" && e.k == "pic").unwrap();
        assert!(Archive::open(&out).unwrap().read(logo.src.as_deref().unwrap()).unwrap().is_some());
        let zip = Archive::open(&out).unwrap();
        assert!(zip.read("ppt/slides/slide3.xml").unwrap().is_none(), "removed slides go");
        assert!(zip.read("ppt/slides/slide4.xml").unwrap().is_some() && zip.read("ppt/slides/slide5.xml").unwrap().is_some());
        let ct = zip.text("[Content_Types].xml").unwrap().unwrap();
        assert!(ct.matches("presentationml.slide+xml").count() == 4, "{ct}");
        // Writing the state read back changes nothing.
        let again = write_onto(&out, &back.text(), &no_uploads).unwrap();
        assert_eq!(read_pptx(&again).unwrap(), read_pptx(&out).unwrap());
    }

    #[test]
    fn new_presentations_inherit_their_looks() {
        let data = empty_pptx();
        let st = State::parse(&read_pptx(&data).unwrap());
        assert_eq!((st.size.w, st.size.h), (960.0, 540.0));
        assert_eq!(st.layouts.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["Titelfolie", "Titel und Inhalt", "Nur Titel", "Leer"]);
        let title = st.elems.iter().find(|e| e.ph.as_deref() == Some("ctrTitle")).unwrap();
        // Position from the layout, size and alignment from its list style, font from the theme.
        assert_eq!((title.x, title.y, title.w), (120.0, 88.38, 720.0));
        let d = title.def.as_ref().unwrap();
        assert_eq!((d.sz[0], d.a[0].as_str(), d.f.as_str(), d.anchor.as_str(), d.c.as_str()), (60.0, "c", "Calibri Light", "b", "#000000"));
        let content = &st.layouts[1].ph[1];
        assert_eq!((content.def.sz[0], content.def.sz[1], content.def.bu[0].as_str()), (28.0, 24.0, "•"));
        assert_eq!(st.layouts[0].bg.c.as_deref(), Some("#ffffff"));
        // Typing into the placeholders and adding a content slide.
        let mut st = st;
        for e in &mut st.elems {
            e.paras = Some(vec![Para { runs: vec![Run { t: format!("Text {}", e.ph.clone().unwrap_or_default()), ..Default::default() }], ..Default::default() }]);
        }
        st.slides.push(Slide { id: "n".into(), l: st.layouts[1].id.clone(), ..Default::default() });
        let ph = st.layouts[1].ph.clone();
        for (i, p) in ph.iter().enumerate() {
            st.elems.push(Elem { id: format!("p{i}"), s: "n".into(), k: "sp".into(), ph: Some(p.kind.clone()), phi: p.idx.clone(), x: p.x, y: p.y, w: p.w, h: p.h, paras: Some(vec![Para { runs: vec![Run { t: "Punkt".into(), ..Default::default() }], ..Default::default() }]), ..Default::default() });
        }
        let out = write_onto(&data, &st.text(), &no_uploads).unwrap();
        let back = State::parse(&read_pptx(&out).unwrap());
        assert_eq!(texts(&back, "s1"), vec!["Text ctrTitle", "Text subTitle"]);
        assert_eq!(texts(&back, "s2"), vec!["Punkt", "Punkt"]);
        let body = back.elems.iter().find(|e| e.s == "s2" && e.ph.as_deref() == Some("obj")).unwrap();
        assert_eq!(body.def.as_ref().unwrap().bu[0], "•");
        assert!(Archive::open(&out).unwrap().text("ppt/slides/slide2.xml").unwrap().unwrap().contains("<p:spPr/>"), "placeholders at the layout's place inherit it");
    }

    #[test]
    fn colours_and_relative_paths() {
        let cx = Colors { theme: Theme { scheme: [("dk1".to_string(), "#000000".to_string()), ("lt1".into(), "#ffffff".into()), ("accent1".into(), "#4472c4".into())].into_iter().collect(), ..Default::default() }, map: HashMap::new() };
        let t = tree("<a:schemeClr val=\"tx1\"><a:lumMod val=\"75000\"/><a:lumOff val=\"25000\"/></a:schemeClr>").unwrap();
        assert_eq!(base_color(&t.kids[0], &cx).as_deref(), Some("#404040"));
        let t = tree("<a:schemeClr val=\"accent1\"/>").unwrap();
        assert_eq!(base_color(&t.kids[0], &cx).as_deref(), Some("#4472c4"));
        assert_eq!(relative("ppt/slides/slide1.xml", "ppt/media/a.png"), "../media/a.png");
        assert_eq!(relative("ppt/presentation.xml", "ppt/slides/slide9.xml"), "slides/slide9.xml");
        assert!(write_onto(DECK, "F {\"w\":1,\"h\":1}\n", &no_uploads).is_err(), "a presentation keeps a slide");
    }

    #[test]
    fn slide_master_and_layout_change() {
        for data in [empty_pptx(), DECK.to_vec()] {
            let mut st = State::parse(&read_pptx(&data).unwrap());
            assert!(!st.masters.is_empty() && !st.masters[0].fh.is_empty(), "{:?}", st.masters);
            assert!(st.layouts.iter().any(|l| l.mbg));
            // Nothing changed: master and theme stay as they are.
            let same = write_onto(&data, &st.text(), &|_: &str| None).unwrap();
            let mid = st.masters[0].id.clone();
            assert_eq!(Archive::open(&same).unwrap().text(&mid).unwrap(), Archive::open(&data).unwrap().text(&mid).unwrap());
            st.masters[0].bg = Some("#102030".into());
            st.masters[0].fh = "Georgia".into();
            st.masters[0].fb = "Verdana".into();
            // The first slide gets the last layout.
            let last = st.layouts.last().unwrap().id.clone();
            st.slides[0].l = last.clone();
            let out = write_onto(&data, &st.text(), &|_: &str| None).unwrap();
            let back = State::parse(&read_pptx(&out).unwrap());
            assert_eq!(back.masters[0].bg.as_deref(), Some("#102030"));
            assert_eq!((back.masters[0].fh.as_str(), back.masters[0].fb.as_str()), ("Georgia", "Verdana"));
            assert_eq!(back.slides[0].l, last);
            let z = Archive::open(&out).unwrap();
            assert!(z.text(&mid).unwrap().unwrap().contains("val=\"102030\""));
        }
    }
}
