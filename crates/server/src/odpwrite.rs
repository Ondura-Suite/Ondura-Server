//! OpenDocument presentations (odp) written from the slide editor's text
//! form, so an odp file is edited and saved as itself.
//!
//! Only files the editor can hold completely are edited this way (see
//! `odp_keeps`): on the slides text boxes, shapes the editor knows, lines,
//! pictures and tables, slide colours, hidden slides and speaker notes.
//! Master pages with their designs (backgrounds, drawings, pictures) are
//! shown as the slides' layouts and written back as they were, from the
//! styles part kept with the session. Files with charts or other objects,
//! animations, transitions, table designs, custom drawings or connectors on
//! the slides are edited as a pptx copy instead.
//!
//! Written: the page size, slides in order (hidden ones marked), each
//! slide's own colour, its elements in their order — text boxes and shapes
//! (preset geometry, fill, outline and its width, rotation, vertical text
//! anchoring) with paragraphs (alignment, bullets and numbering with
//! levels) and runs (bold, italic, underline, strike-through, size, colour,
//! font), lines, pictures (from the presentation as opened or put in) and
//! tables (column widths, row heights, cell fills, cell text) — and the
//! notes.

use std::collections::HashMap;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::xml::escape as x;
use crate::zipread::{Archive, OutEntry, write};

/// Whether the slide editor can hold everything of an odp file.
pub fn odp_keeps(data: &[u8]) -> bool {
    let Ok(zip) = Archive::open(data) else { return false };
    let (Ok(Some(content)), Ok(Some(styles))) = (zip.text("content.xml"), zip.text("styles.xml")) else { return false };
    if !content.contains("<office:presentation") {
        return false;
    }
    const LOST: [&str; 11] = ["table:template-name=", "<draw:applet", "<draw:plugin", "<draw:path", "<draw:polygon", "<draw:polyline", "<draw:regular-polygon", "<draw:measure", "<draw:caption", "<draw:control", "<dr3d:"];
    if LOST.iter().any(|t| content.contains(t)) || !crate::odf::odp_motion_kept(data) {
        return false;
    }
    // Embedded objects only when they are charts.
    for t in content.split("<draw:object ").skip(1) {
        let href = t.split("xlink:href=\"").nth(1).and_then(|h| h.split('"').next()).unwrap_or("");
        let path = format!("{}/content.xml", href.trim_start_matches("./").trim_end_matches('/'));
        if !zip.text(&path).ok().flatten().is_some_and(|x| crate::odf::odf_chart(&x).is_some()) {
            return false;
        }
    }
    if content.contains("<draw:object-ole") {
        return false;
    }
    // Custom shapes only of the kinds the editor draws.
    for t in content.split("draw:type=\"").skip(1) {
        let kind = t.split('"').next().unwrap_or("");
        if !KNOWN.contains(&kind) {
            return false;
        }
    }
    // Master pages are kept as they are; only what can't be shown is refused.
    !["<draw:object", "<draw:applet", "<draw:plugin", "<draw:control", "<dr3d:", "<anim:par"].iter().any(|t| styles.contains(t))
}

/// Custom shape kinds that come in and go out as the editor's presets.
const KNOWN: [&str; 24] = ["rectangle", "ellipse", "circle", "round-rectangle", "isosceles-triangle", "right-triangle", "diamond", "pentagon", "hexagon", "right-arrow", "left-arrow", "up-arrow", "down-arrow", "star5", "chevron", "pentagon-right", "parallelogram", "trapezoid", "cross", "cloud", "heart", "ring", "round-square", "square"];

fn shape_kind(geom: &str) -> &'static str {
    match geom {
        "ellipse" => "ellipse",
        "roundRect" => "round-rectangle",
        "triangle" => "isosceles-triangle",
        "rtTriangle" => "right-triangle",
        "diamond" => "diamond",
        "pentagon" => "pentagon",
        "hexagon" => "hexagon",
        "rightArrow" => "right-arrow",
        "leftArrow" => "left-arrow",
        "upArrow" => "up-arrow",
        "downArrow" => "down-arrow",
        "star5" => "star5",
        "chevron" => "chevron",
        "homePlate" => "pentagon-right",
        "parallelogram" => "parallelogram",
        "trapezoid" => "trapezoid",
        "plus" => "cross",
        "cloud" => "cloud",
        "heart" => "heart",
        _ => "rectangle",
    }
}

fn pt(v: f64) -> String {
    format!("{:.3}cm", v / 72.0 * 2.54)
}

fn colour(c: &str) -> Option<String> {
    let c = c.trim_start_matches('#');
    (c.len() == 6 && c.chars().all(|d| d.is_ascii_hexdigit())).then(|| format!("#{}", c.to_ascii_lowercase()))
}

fn num(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Automatic styles, made once per distinct look.
#[derive(Default)]
struct Auto {
    by: HashMap<String, String>,
    xml: String,
    lists: HashMap<String, String>,
    /// Charts written as embedded objects (`Object <n>/content.xml`).
    objects: Vec<String>,
}

impl Auto {
    fn style(&mut self, family: &str, prefix: &str, props: &str) -> String {
        let key = format!("{family}|{props}");
        if let Some(n) = self.by.get(&key) {
            return n.clone();
        }
        let n = format!("{prefix}{}", self.by.len() + 1);
        self.xml.push_str(&format!("<style:style style:name=\"{n}\" style:family=\"{family}\">{props}</style:style>"));
        self.by.insert(key, n.clone());
        n
    }

    /// A list style with the bullet (or numbering) at every level.
    fn list(&mut self, bullet: &str) -> String {
        if let Some(n) = self.lists.get(bullet) {
            return n.clone();
        }
        let n = format!("L{}", self.lists.len() + 1);
        let mut levels = String::new();
        for l in 1..=10 {
            let props = format!("<style:list-level-properties text:space-before=\"{:.2}cm\" text:min-label-width=\"0.6cm\"/>", 0.6 * (l - 1) as f64);
            if bullet.ends_with('.') {
                levels.push_str(&format!("<text:list-level-style-number text:level=\"{l}\" style:num-suffix=\".\" style:num-format=\"1\">{props}</text:list-level-style-number>"));
            } else {
                levels.push_str(&format!("<text:list-level-style-bullet text:level=\"{l}\" text:bullet-char=\"{}\">{props}</text:list-level-style-bullet>", x(bullet)));
            }
        }
        self.xml.push_str(&format!("<text:list-style style:name=\"{n}\">{levels}</text:list-style>"));
        self.lists.insert(bullet.to_string(), n.clone());
        n
    }
}

/// What text in an element looks like unless a run says otherwise.
struct Look {
    sz: Vec<f64>,
    a: Vec<String>,
    bu: Vec<String>,
    c: String,
    f: String,
    b: bool,
}

fn look_of(e: &Value) -> Look {
    let d = e.get("def").cloned().unwrap_or(Value::Null);
    let list = |k: &str| d.get(k).and_then(Value::as_array).map(|a| a.to_vec()).unwrap_or_default();
    Look {
        sz: list("sz").iter().filter_map(Value::as_f64).collect(),
        a: list("a").iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        bu: list("bu").iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        c: d.get("c").and_then(Value::as_str).unwrap_or("#000000").to_string(),
        f: d.get("f").and_then(Value::as_str).unwrap_or("").to_string(),
        b: d.get("b").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn text_xml(t: &str, out: &mut String) {
    let mut spaces = 0usize;
    let flush = |out: &mut String, n: &mut usize| {
        if *n > 0 {
            out.push(' ');
            if *n > 1 {
                out.push_str(&format!("<text:s text:c=\"{}\"/>", *n - 1));
            }
            *n = 0;
        }
    };
    for c in t.chars() {
        match c {
            ' ' => spaces += 1,
            '\t' => {
                flush(out, &mut spaces);
                out.push_str("<text:tab/>");
            }
            '\n' => {
                flush(out, &mut spaces);
                out.push_str("<text:line-break/>");
            }
            _ => {
                flush(out, &mut spaces);
                out.push_str(&x(&c.to_string()));
            }
        }
    }
    flush(out, &mut spaces);
}

/// Paragraphs of a text box: bulleted ones in lists, nested by level.
fn paras_xml(paras: &[Value], look: &Look, auto: &mut Auto, out: &mut String) {
    let mut i = 0;
    while i < paras.len() {
        let p = &paras[i];
        let lvl = p.get("lvl").and_then(Value::as_u64).unwrap_or(0).min(8) as usize;
        let bu = p.get("bu").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| look.bu.get(lvl).cloned().unwrap_or_default());
        if bu.is_empty() {
            para_xml(p, lvl, look, auto, out);
            i += 1;
            continue;
        }
        // A run of bulleted paragraphs with the same bullet: one list.
        let mut j = i;
        while j < paras.len() {
            let pj = &paras[j];
            let lj = pj.get("lvl").and_then(Value::as_u64).unwrap_or(0).min(8) as usize;
            let bj = pj.get("bu").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| look.bu.get(lj).cloned().unwrap_or_default());
            if bj != bu {
                break;
            }
            j += 1;
        }
        let name = auto.list(&bu);
        out.push_str(&format!("<text:list text:style-name=\"{name}\">"));
        let mut depth = 0usize;
        let mut item_open = false;
        for p in &paras[i..j] {
            let lvl = p.get("lvl").and_then(Value::as_u64).unwrap_or(0).min(8) as usize;
            while depth > lvl {
                out.push_str("</text:list-item></text:list>");
                depth -= 1;
                item_open = true;
            }
            while depth < lvl {
                if !item_open {
                    out.push_str("<text:list-item>");
                }
                out.push_str("<text:list>");
                depth += 1;
                item_open = false;
            }
            if item_open {
                out.push_str("</text:list-item>");
            }
            out.push_str("<text:list-item>");
            para_xml(p, lvl, look, auto, out);
            item_open = true;
        }
        if item_open {
            out.push_str("</text:list-item>");
        }
        while depth > 0 {
            out.push_str("</text:list></text:list-item>");
            depth -= 1;
        }
        out.push_str("</text:list>");
        i = j;
    }
}

fn para_xml(p: &Value, lvl: usize, look: &Look, auto: &mut Auto, out: &mut String) {
    let align = p.get("a").and_then(Value::as_str).map(str::to_string).or_else(|| look.a.get(lvl).cloned()).unwrap_or_default();
    let a = match align.as_str() {
        "c" => "center",
        "r" => "end",
        "j" => "justify",
        _ => "start",
    };
    let ps = auto.style("paragraph", "P", &format!("<style:paragraph-properties fo:text-align=\"{a}\"/>"));
    out.push_str(&format!("<text:p text:style-name=\"{ps}\">"));
    let size = look.sz.get(lvl).copied().unwrap_or(18.0);
    for r in p.get("runs").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let t = r.get("t").and_then(Value::as_str).unwrap_or("");
        if t.is_empty() {
            continue;
        }
        let mut props = String::new();
        if r.get("b").and_then(Value::as_bool).unwrap_or(look.b) {
            props.push_str(" fo:font-weight=\"bold\"");
        }
        if r.get("i").and_then(Value::as_bool) == Some(true) {
            props.push_str(" fo:font-style=\"italic\"");
        }
        if r.get("u").and_then(Value::as_bool) == Some(true) {
            props.push_str(" style:text-underline-style=\"solid\" style:text-underline-width=\"auto\" style:text-underline-color=\"font-color\"");
        }
        if r.get("s").and_then(Value::as_bool) == Some(true) {
            props.push_str(" style:text-line-through-style=\"solid\"");
        }
        props.push_str(&format!(" fo:font-size=\"{}pt\"", r.get("sz").and_then(Value::as_f64).unwrap_or(size)));
        if let Some(c) = colour(r.get("c").and_then(Value::as_str).unwrap_or(&look.c)) {
            props.push_str(&format!(" fo:color=\"{c}\""));
        }
        let font = r.get("f").and_then(Value::as_str).unwrap_or(&look.f);
        if !font.is_empty() {
            props.push_str(&format!(" fo:font-family=\"{}\"", x(font)));
        }
        let ts = auto.style("text", "T", &format!("<style:text-properties{props}/>"));
        let mut body = String::new();
        text_xml(t, &mut body);
        out.push_str(&format!("<text:span text:style-name=\"{ts}\">{body}</text:span>"));
    }
    out.push_str("</text:p>");
}

/// Placement: position and size, or a transform when rotated.
/// The id a drawing is written with, so effects can name it.
fn draw_id(e: &Value) -> String {
    let id: String = e.get("id").and_then(Value::as_str).unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    format!("e{id}")
}

fn place(e: &Value) -> String {
    let (x0, y0, w, h, rot) = (num(e, "x"), num(e, "y"), num(e, "w").max(0.0), num(e, "h").max(0.0), num(e, "rot"));
    let id = draw_id(e);
    let size = format!("draw:id=\"{id}\" xml:id=\"{id}\" svg:width=\"{}\" svg:height=\"{}\"", pt(w), pt(h));
    if rot.abs() < 0.01 {
        return format!("svg:x=\"{}\" svg:y=\"{}\" {size}", pt(x0), pt(y0));
    }
    // Turned about its centre: ODF turns counter-clockwise about the origin, then moves.
    let r = -rot.to_radians();
    let (cx, cy) = (x0 + w / 2.0, y0 + h / 2.0);
    let (hw, hh) = (w / 2.0, h / 2.0);
    let tx = cx - (hw * r.cos() + hh * r.sin());
    let ty = cy - (-hw * r.sin() + hh * r.cos());
    format!("{size} draw:transform=\"rotate ({r:.6}) translate ({} {})\"", pt(tx), pt(ty))
}

fn graphic(e: &Value, auto: &mut Auto, text: bool) -> String {
    let mut p = String::new();
    match e.get("fill").and_then(Value::as_str) {
        Some(c) if c != "none" => match colour(c) {
            Some(c) => p.push_str(&format!(" draw:fill=\"solid\" draw:fill-color=\"{c}\"")),
            None => p.push_str(" draw:fill=\"none\""),
        },
        _ => p.push_str(" draw:fill=\"none\""),
    }
    match e.get("line").and_then(Value::as_str) {
        Some(c) if c != "none" => {
            let c = colour(c).unwrap_or_else(|| "#000000".into());
            p.push_str(&format!(" draw:stroke=\"solid\" svg:stroke-color=\"{c}\" svg:stroke-width=\"{}\"", pt(e.get("lw").and_then(Value::as_f64).unwrap_or(0.75))));
        }
        _ => p.push_str(" draw:stroke=\"none\""),
    }
    if text {
        let anchor = e.get("def").and_then(|d| d.get("anchor")).and_then(Value::as_str).unwrap_or("t");
        p.push_str(&format!(" draw:textarea-vertical-align=\"{}\"", match anchor {
            "ctr" => "middle",
            "b" => "bottom",
            _ => "top",
        }));
        let ins = e.get("def").and_then(|d| d.get("ins")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).filter(|a| a.len() == 4).unwrap_or(vec![7.2, 3.6, 7.2, 3.6]);
        p.push_str(&format!(" fo:padding-left=\"{}\" fo:padding-top=\"{}\" fo:padding-right=\"{}\" fo:padding-bottom=\"{}\" draw:auto-grow-height=\"false\"", pt(ins[0]), pt(ins[1]), pt(ins[2]), pt(ins[3])));
    }
    auto.style("graphic", "gr", &format!("<style:graphic-properties{p}/>"))
}

/// The bytes of a picture of the deck: from the file as opened or put in.
pub type Picture<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

fn element(e: &Value, auto: &mut Auto, picture: Picture, pictures: &mut Vec<(String, Vec<u8>)>, out: &mut String) {
    let look = look_of(e);
    let empty = Vec::new();
    let paras = e.get("paras").and_then(Value::as_array).unwrap_or(&empty);
    match e.get("k").and_then(Value::as_str).unwrap_or("") {
        "sp" => {
            let geom = e.get("geom").and_then(Value::as_str).unwrap_or("rect");
            let gs = graphic(e, auto, true);
            let mut text = String::new();
            paras_xml(paras, &look, auto, &mut text);
            let plain = geom == "rect" && e.get("fill").and_then(Value::as_str).is_none_or(|f| f == "none") && e.get("line").and_then(Value::as_str).is_none_or(|l| l == "none");
            if plain {
                out.push_str(&format!("<draw:frame draw:style-name=\"{gs}\" {}><draw:text-box>{text}</draw:text-box></draw:frame>", place(e)));
            } else {
                let mirror = format!("{}{}", if e.get("fh").and_then(Value::as_bool) == Some(true) { " draw:mirror-horizontal=\"true\"" } else { "" }, if e.get("fv").and_then(Value::as_bool) == Some(true) { " draw:mirror-vertical=\"true\"" } else { "" });
                out.push_str(&format!("<draw:custom-shape draw:style-name=\"{gs}\" {}>{text}<draw:enhanced-geometry svg:viewBox=\"0 0 21600 21600\" draw:type=\"{}\"{mirror}/></draw:custom-shape>", place(e), shape_kind(geom)));
            }
        }
        "line" => {
            let (x0, y0, w, h) = (num(e, "x"), num(e, "y"), num(e, "w"), num(e, "h"));
            let (fh, fv) = (e.get("fh").and_then(Value::as_bool) == Some(true), e.get("fv").and_then(Value::as_bool) == Some(true));
            let (x1, x2) = if fh { (x0 + w, x0) } else { (x0, x0 + w) };
            let (y1, y2) = if fv { (y0 + h, y0) } else { (y0, y0 + h) };
            let gs = graphic(&serde_json::json!({ "fill": "none", "line": e.get("line").cloned().unwrap_or(Value::from("#000000")), "lw": e.get("lw").cloned().unwrap_or(Value::from(1.0)) }), auto, false);
            let id = draw_id(e);
            out.push_str(&format!("<draw:line draw:id=\"{id}\" xml:id=\"{id}\" draw:style-name=\"{gs}\" svg:x1=\"{}\" svg:y1=\"{}\" svg:x2=\"{}\" svg:y2=\"{}\"/>", pt(x1), pt(y1), pt(x2), pt(y2)));
        }
        "pic" => {
            let Some(src) = e.get("src").and_then(Value::as_str) else { return };
            let Some(bytes) = picture(src) else { return };
            let ext = match bytes.get(..4) {
                Some([0x89, b'P', b'N', b'G']) => "png",
                Some([0xff, 0xd8, ..]) => "jpg",
                Some([b'G', b'I', b'F', _]) => "gif",
                _ => return,
            };
            let name = format!("Pictures/picture{}.{ext}", pictures.len() + 1);
            pictures.push((name.clone(), bytes));
            let gs = auto.style("graphic", "gr", "<style:graphic-properties draw:fill=\"none\" draw:stroke=\"none\"/>");
            out.push_str(&format!("<draw:frame draw:style-name=\"{gs}\" {}><draw:image xlink:href=\"{name}\" xlink:type=\"simple\" xlink:show=\"embed\" xlink:actuate=\"onLoad\"/></draw:frame>", place(e)));
        }
        "obj" if e.get("what").and_then(Value::as_str) == Some("chart") => {
            let Some(chart) = e.get("chart").filter(|c| c.get("series").and_then(Value::as_array).is_some_and(|s| !s.is_empty())) else { return };
            auto.objects.push(chart_content(chart, num(e, "w"), num(e, "h")));
            let n = auto.objects.len();
            let gs = auto.style("graphic", "gr", "<style:graphic-properties draw:fill=\"none\" draw:stroke=\"none\"/>");
            out.push_str(&format!("<draw:frame draw:style-name=\"{gs}\" {}><draw:object xlink:href=\"./Object {n}\" xlink:type=\"simple\" xlink:show=\"embed\" xlink:actuate=\"onLoad\"/></draw:frame>", place(e)));
        }
        "obj" if e.get("what").and_then(Value::as_str) == Some("table") => {
            let Some(t) = e.get("tbl") else { return };
            let cols: Vec<f64> = t.get("cols").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
            let rows: Vec<f64> = t.get("rows").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
            let mut body = String::new();
            for w in &cols {
                let cs = auto.style("table-column", "co", &format!("<style:table-column-properties style:column-width=\"{}\"/>", pt(*w)));
                body.push_str(&format!("<table:table-column table:style-name=\"{cs}\"/>"));
            }
            let cells = t.get("cells").and_then(Value::as_array).cloned().unwrap_or_default();
            for (r, row) in cells.iter().enumerate() {
                let rs = auto.style("table-row", "ro", &format!("<style:table-row-properties style:row-height=\"{}\"/>", pt(rows.get(r).copied().unwrap_or(30.0))));
                body.push_str(&format!("<table:table-row table:style-name=\"{rs}\">"));
                for c in row.as_array().map(Vec::as_slice).unwrap_or_default() {
                    let fill = c.get("fill").and_then(Value::as_str).and_then(colour);
                    let cs = auto.style("table-cell", "ce", &format!("<style:graphic-properties draw:fill=\"{}\"{}/>", if fill.is_some() { "solid" } else { "none" }, fill.map(|f| format!(" draw:fill-color=\"{f}\"")).unwrap_or_default()));
                    let mut text = String::new();
                    paras_xml(c.get("paras").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default(), &look, auto, &mut text);
                    body.push_str(&format!("<table:table-cell table:style-name=\"{cs}\" office:value-type=\"string\">{text}</table:table-cell>"));
                }
                body.push_str("</table:table-row>");
            }
            let gs = auto.style("graphic", "gr", "<style:graphic-properties draw:fill=\"none\" draw:stroke=\"none\"/>");
            out.push_str(&format!("<draw:frame draw:style-name=\"{gs}\" {}><table:table>{body}</table:table></draw:frame>", place(e)));
        }
        _ => {}
    }
}

/// A slide's effects as ODF animations: a main sequence with a step per
/// click; within one, effects `with` the previous run alongside and those
/// `after` it follow it (0.5 s apart), as the editor plays them.
fn anim_xml(slide: &Value, elems: &[&Value]) -> String {
    let Some(an) = slide.get("an").and_then(Value::as_array).filter(|a| !a.is_empty()) else { return String::new() };
    let mut groups: Vec<String> = Vec::new();
    let mut delay = 0.0f64;
    for (i, a) in an.iter().enumerate() {
        let (Some(e), Some(k)) = (a.get("e").and_then(Value::as_str), a.get("k").and_then(Value::as_str)) else { continue };
        let Some(el) = elems.iter().find(|x| x.get("id").and_then(Value::as_str) == Some(e)) else { continue };
        let t = draw_id(el);
        let w = a.get("w").and_then(Value::as_str).unwrap_or("");
        if w.is_empty() || groups.is_empty() {
            // A click starts a step (effects before the first click start with the slide).
            groups.push(String::new());
            delay = 0.0;
        } else if w == "after" {
            delay += 0.5;
        }
        let base = if k.starts_with("path:") { "path" } else { k };
        let (_, class, preset) = crate::odf::EFFECTS.iter().find(|(n, _, _)| *n == base).copied().unwrap_or(("fade", "entrance", "ooo-entrance-fade-in"));
        let node = match w {
            "with" => "with-previous",
            "after" => "after-previous",
            _ => "on-click",
        };
        let set = |val: &str, begin: &str| format!("<anim:set smil:begin=\"{begin}\" smil:dur=\"0.001s\" smil:fill=\"hold\" smil:targetElement=\"{t}\" smil:attributeName=\"visibility\" smil:to=\"{val}\"/>");
        let filter = |ty: &str, sub: &str, mode: &str| format!("<anim:transitionFilter smil:dur=\"0.5s\" smil:targetElement=\"{t}\" smil:type=\"{ty}\" smil:subtype=\"{sub}\"{mode}/>");
        let animate = |attr: &str, values: &str| format!("<anim:animate smil:dur=\"0.5s\" smil:fill=\"hold\" smil:targetElement=\"{t}\" smil:attributeName=\"{attr}\" smil:values=\"{values}\" smil:keyTimes=\"0;1\" presentation:additive=\"base\"/>");
        let body = match base {
            "appear" => set("visible", "0s"),
            "fly" => set("visible", "0s") + &animate("x", "x;x") + &animate("y", "1+height/2;y"),
            "wipe" => set("visible", "0s") + &filter("barWipe", "leftToRight", ""),
            "zoom" => set("visible", "0s") + &animate("width", "0;width") + &animate("height", "0;height"),
            "float" => set("visible", "0s") + &filter("fade", "crossfade", "") + &animate("y", "y+0.1;y"),
            "pulse" => format!("<anim:animateTransform smil:dur=\"0.25s\" smil:autoReverse=\"true\" smil:fill=\"hold\" smil:targetElement=\"{t}\" smil:by=\"1.05,1.05\" svg:type=\"scale\"/>"),
            "spin" => format!("<anim:animateTransform smil:dur=\"0.5s\" smil:fill=\"hold\" smil:targetElement=\"{t}\" smil:by=\"360\" svg:type=\"rotate\"/>"),
            "out" => filter("fade", "crossfade", " smil:mode=\"out\"") + &set("hidden", "0.499s"),
            "vanish" => set("hidden", "0s"),
            "path" => {
                let mut parts = k.splitn(3, ':').skip(1);
                let ms = parts.next().and_then(|d| d.parse::<f64>().ok()).unwrap_or(2000.0);
                let path: String = parts.next().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '+')).collect();
                format!("<anim:animateMotion smil:dur=\"{}s\" smil:fill=\"hold\" smil:targetElement=\"{t}\" svg:path=\"{path}\" presentation:additive=\"sum\"/>", ms / 1000.0)
            }
            _ => set("visible", "0s") + &filter("fade", "crossfade", ""),
        };
        let fill = if class == "exit" { "remove" } else { "hold" };
        groups.last_mut().expect("a step").push_str(&format!(
            "<anim:par smil:begin=\"{delay}s\"><anim:par smil:begin=\"0s\" smil:fill=\"{fill}\" presentation:node-type=\"{node}\" presentation:preset-class=\"{class}\" presentation:preset-id=\"{preset}\" presentation:group-id=\"{i}\">{body}</anim:par></anim:par>"
        ));
    }
    if groups.is_empty() {
        return String::new();
    }
    let auto = an.first().and_then(|a| a.get("w")).and_then(Value::as_str).is_some_and(|w| !w.is_empty());
    let steps: String = groups.iter().enumerate().map(|(i, g)| format!("<anim:par smil:begin=\"{}\">{g}</anim:par>", if i == 0 && auto { "0s" } else { "next" })).collect();
    format!("<anim:par presentation:node-type=\"timing-root\"><anim:seq presentation:node-type=\"main-sequence\">{steps}</anim:seq></anim:par>")
}

/// An OpenDocument chart of the editor's chart (kind, title, categories,
/// series with values and colours): its own data table, the series reading
/// from it, a legend; the size of the frame.
fn chart_content(chart: &Value, w: f64, h: f64) -> String {
    let kind = chart.get("kind").and_then(Value::as_str).unwrap_or("col");
    let class = match kind {
        "line" => "chart:line",
        "area" => "chart:area",
        "pie" => "chart:circle",
        "doughnut" => "chart:ring",
        "scatter" => "chart:scatter",
        _ => "chart:bar",
    };
    let cats: Vec<String> = chart.get("cats").and_then(Value::as_array).map(|a| a.iter().map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).collect()).unwrap_or_default();
    let series: Vec<&Value> = chart.get("series").and_then(Value::as_array).map(|a| a.iter().take(50).collect()).unwrap_or_default();
    let rows = series.iter().filter_map(|s| s.get("vals").and_then(Value::as_array).map(Vec::len)).max().unwrap_or(0).max(cats.len()).min(1000);
    let stacked = chart.get("stacked").and_then(Value::as_bool) == Some(true);
    let plot_props = format!("{}{}", if kind == "bar" { " chart:vertical=\"true\"" } else { "" }, if stacked { " chart:stacked=\"true\"" } else { "" });
    let col = |i: usize| crate::sheetfile::col_name(i as u32);
    let mut styles = format!("<style:style style:name=\"pa\" style:family=\"chart\"><style:chart-properties{plot_props}/></style:style>");
    let mut ser = String::new();
    for (k, s) in series.iter().enumerate() {
        let c = col(k + 1);
        let fill = s.get("color").and_then(Value::as_str).and_then(colour);
        if let Some(f) = &fill {
            styles.push_str(&format!("<style:style style:name=\"s{k}\" style:family=\"chart\"><style:graphic-properties draw:fill=\"solid\" draw:fill-color=\"{f}\" svg:stroke-color=\"{f}\"/></style:style>"));
        }
        ser.push_str(&format!(
            "<chart:series{} chart:class=\"{class}\" chart:values-cell-range-address=\"local-table.${c}$2:.${c}${}\" chart:label-cell-address=\"local-table.${c}$1\"/>",
            if fill.is_some() { format!(" chart:style-name=\"s{k}\"") } else { String::new() },
            rows + 1
        ));
    }
    let cell_s = |t: &str| {
        let mut x = String::new();
        text_xml(t, &mut x);
        format!("<table:table-cell office:value-type=\"string\"><text:p>{x}</text:p></table:table-cell>")
    };
    let mut table = format!("<table:table table:name=\"local-table\"><table:table-header-columns><table:table-column/></table:table-header-columns><table:table-columns><table:table-column table:number-columns-repeated=\"{}\"/></table:table-columns><table:table-header-rows><table:table-row><table:table-cell/>", series.len().max(1));
    for s in &series {
        table.push_str(&cell_s(s.get("name").and_then(Value::as_str).unwrap_or("")));
    }
    table.push_str("</table:table-row></table:table-header-rows><table:table-rows>");
    for r in 0..rows {
        table.push_str("<table:table-row>");
        table.push_str(&cell_s(cats.get(r).map(String::as_str).unwrap_or("")));
        for s in &series {
            let v = s.get("vals").and_then(Value::as_array).and_then(|a| a.get(r)).and_then(Value::as_f64).unwrap_or(0.0);
            table.push_str(&format!("<table:table-cell office:value-type=\"float\" office:value=\"{v}\"><text:p>{v}</text:p></table:table-cell>"));
        }
        table.push_str("</table:table-row>");
    }
    table.push_str("</table:table-rows></table:table>");
    let title = chart.get("title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(|t| {
        let mut x = String::new();
        text_xml(t, &mut x);
        format!("<chart:title><text:p>{x}</text:p></chart:title>")
    }).unwrap_or_default();
    let last = col(series.len().max(1));
    let axes = if matches!(kind, "pie" | "doughnut") {
        format!("<chart:axis chart:dimension=\"x\" chart:name=\"primary-x\"><chart:categories table:cell-range-address=\"local-table.$A$2:.$A${}\"/></chart:axis>", rows + 1)
    } else {
        format!("<chart:axis chart:dimension=\"x\" chart:name=\"primary-x\"><chart:categories table:cell-range-address=\"local-table.$A$2:.$A${}\"/></chart:axis><chart:axis chart:dimension=\"y\" chart:name=\"primary-y\"><chart:grid chart:class=\"major\"/></chart:axis>", rows + 1)
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-content {NS} xmlns:chart=\"urn:oasis:names:tc:opendocument:xmlns:chart:1.0\" office:version=\"1.3\"><office:automatic-styles>{styles}</office:automatic-styles><office:body><office:chart><chart:chart chart:class=\"{class}\" svg:width=\"{}\" svg:height=\"{}\">{title}<chart:legend chart:legend-position=\"end\" svg:x=\"0cm\" svg:y=\"0cm\"/><chart:plot-area chart:style-name=\"pa\" table:cell-range-address=\"local-table.$A$1:.${last}${}\" chart:data-source-has-labels=\"both\">{axes}{ser}</chart:plot-area>{table}</chart:chart></office:chart></office:body></office:document-content>",
        pt(w),
        pt(h),
        rows + 1
    )
}

const NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" xmlns:presentation=\"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0\" xmlns:loext=\"urn:org:documentfoundation:names:experimental:office:xmlns:loext:1.0\" xmlns:anim=\"urn:oasis:names:tc:opendocument:xmlns:animation:1.0\" xmlns:smil=\"urn:oasis:names:tc:opendocument:xmlns:smil-compatible:1.0\"";

/// An odp file of the slide editor's text form; `picture` gives the bytes
/// of pictures by their `src`.
pub fn write_odp(text: &str, picture: Picture) -> Result<Vec<u8>> {
    let mut size = (793.7, 446.46);
    let mut slides: Vec<Value> = Vec::new();
    let mut elems: Vec<Value> = Vec::new();
    for line in text.lines() {
        let Some((tag, rest)) = line.split_once(' ') else { continue };
        let Ok(v) = serde_json::from_str::<Value>(rest) else { continue };
        match tag {
            "F" => size = (num(&v, "w").max(10.0), num(&v, "h").max(10.0)),
            "S" => slides.push(v),
            "E" => elems.push(v),
            _ => {}
        }
    }
    if slides.is_empty() {
        bail!("a presentation needs at least one slide");
    }
    // The file's own masters, kept as they were (see `odf::odp_session`).
    let kept = picture("ondura/odp-styles.xml").and_then(|b| String::from_utf8(b).ok());
    let masters: Vec<String> = kept
        .as_deref()
        .map(|k| k.split("<style:master-page ").skip(1).filter_map(|m| m.split("style:name=\"").nth(1)).filter_map(|n| n.split('"').next()).map(str::to_string).collect())
        .unwrap_or_default();
    let mut auto = Auto::default();
    let mut pictures: Vec<(String, Vec<u8>)> = Vec::new();
    let mut body = String::new();
    for (n, s) in slides.iter().enumerate() {
        let id = s.get("id").and_then(Value::as_str).unwrap_or("");
        let objects = s.get("nm").and_then(Value::as_bool) != Some(true);
        let mut props = format!("presentation:background-visible=\"true\" presentation:background-objects-visible=\"{objects}\"");
        // Without a colour of its own the slide shows its master's background.
        if let Some(c) = s.get("bg").and_then(|b| b.get("c")).and_then(Value::as_str).and_then(colour) {
            props.push_str(&format!(" draw:fill=\"solid\" draw:fill-color=\"{c}\""));
        }
        if s.get("hide").and_then(Value::as_bool) == Some(true) {
            props.push_str(" presentation:visibility=\"hidden\"");
        }
        if let Some((_, ty, sub)) = s.get("tr").and_then(Value::as_str).and_then(|t| crate::odf::TRANSITIONS.iter().find(|(k, _, _)| *k == t)) {
            props.push_str(&format!(" presentation:transition-type=\"manual\" smil:type=\"{ty}\" smil:subtype=\"{sub}\" presentation:transition-speed=\"medium\""));
        }
        let dp = auto.style("drawing-page", "dp", &format!("<style:drawing-page-properties {props}/>"));
        let master = s.get("l").and_then(Value::as_str).and_then(|l| l.strip_prefix("odp:")).filter(|m| masters.iter().any(|k| k == m)).or(masters.first().map(String::as_str)).unwrap_or("Default");
        body.push_str(&format!("<draw:page draw:name=\"page{}\" draw:style-name=\"{dp}\" draw:master-page-name=\"{}\">", n + 1, x(master)));
        for e in elems.iter().filter(|e| e.get("s").and_then(Value::as_str) == Some(id)) {
            element(e, &mut auto, picture, &mut pictures, &mut body);
        }
        body.push_str(&anim_xml(s, &elems.iter().filter(|e| e.get("s").and_then(Value::as_str) == Some(id)).collect::<Vec<_>>()));
        let notes = s.get("notes").and_then(Value::as_str).unwrap_or("");
        if !notes.trim().is_empty() {
            let mut t = String::new();
            for line in notes.split('\n') {
                t.push_str("<text:p>");
                text_xml(line, &mut t);
                t.push_str("</text:p>");
            }
            body.push_str(&format!("<presentation:notes><draw:frame presentation:class=\"notes\" svg:x=\"2cm\" svg:y=\"14cm\" svg:width=\"17cm\" svg:height=\"10cm\"><draw:text-box>{t}</draw:text-box></draw:frame></presentation:notes>"));
        }
        body.push_str("</draw:page>");
    }
    let content = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-content {NS} office:version=\"1.3\"><office:automatic-styles>{}</office:automatic-styles><office:body><office:presentation>{body}</office:presentation></office:body></office:document-content>", auto.xml);
    let fresh = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-styles {NS} office:version=\"1.3\"><office:styles><style:default-style style:family=\"graphic\"><style:graphic-properties draw:fill=\"none\" draw:stroke=\"none\"/><style:paragraph-properties fo:margin-top=\"0cm\" fo:margin-bottom=\"0cm\"/><style:text-properties fo:font-size=\"18pt\" fo:font-family=\"'Liberation Sans'\" fo:language=\"de\" fo:country=\"DE\"/></style:default-style></office:styles><office:automatic-styles><style:page-layout style:name=\"PM1\"><style:page-layout-properties fo:margin-top=\"0cm\" fo:margin-bottom=\"0cm\" fo:margin-left=\"0cm\" fo:margin-right=\"0cm\" fo:page-width=\"{}\" fo:page-height=\"{}\" style:print-orientation=\"landscape\"/></style:page-layout><style:style style:name=\"Mdp1\" style:family=\"drawing-page\"><style:drawing-page-properties draw:fill=\"none\"/></style:style></office:automatic-styles><office:master-styles><style:master-page style:name=\"Default\" style:page-layout-name=\"PM1\" draw:style-name=\"Mdp1\"/></office:master-styles></office:document-styles>",
        pt(size.0),
        pt(size.1)
    );
    // Pictures the kept masters use (backgrounds, drawings) go along.
    if let Some(k) = kept.as_deref() {
        for path in k.split("xlink:href=\"").skip(1).filter_map(|t| t.split('"').next()).map(|p| p.trim_start_matches("./")) {
            if path.starts_with("Pictures/") && !pictures.iter().any(|(n, _)| n == path)
                && let Some(b) = picture(path)
            {
                pictures.push((path.to_string(), b));
            }
        }
    }
    let styles = kept.unwrap_or(fresh);
    let mut manifest = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\"><manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.presentation\"/><manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>");
    for n in 1..=auto.objects.len() {
        manifest.push_str(&format!("<manifest:file-entry manifest:full-path=\"Object {n}/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.chart\"/><manifest:file-entry manifest:full-path=\"Object {n}/content.xml\" manifest:media-type=\"text/xml\"/>"));
    }
    for (name, _) in &pictures {
        let t = if name.ends_with(".png") { "image/png" } else if name.ends_with(".gif") { "image/gif" } else if name.ends_with(".svg") { "image/svg+xml" } else { "image/jpeg" };
        manifest.push_str(&format!("<manifest:file-entry manifest:full-path=\"{name}\" manifest:media-type=\"{t}\"/>"));
    }
    manifest.push_str("</manifest:manifest>");
    let mime = b"application/vnd.oasis.opendocument.presentation";
    let mut entries = vec![
        OutEntry { name: "mimetype".into(), method: 0, crc: crate::collab::markdown::crc32(mime), size: mime.len() as u32, data: mime.to_vec() },
        OutEntry::new("content.xml", content.as_bytes()),
        OutEntry::new("styles.xml", styles.as_bytes()),
        OutEntry::new("META-INF/manifest.xml", manifest.as_bytes()),
    ];
    for (name, bytes) in &pictures {
        entries.push(OutEntry::new(name, bytes));
    }
    for (n, xml) in auto.objects.iter().enumerate() {
        entries.push(OutEntry::new(&format!("Object {}/content.xml", n + 1), xml.as_bytes()));
    }
    Ok(write(&entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ODP: &[u8] = include_bytes!("testdata/libreoffice.odp");

    fn elems(text: &str) -> Vec<Value> {
        text.lines().filter_map(|l| l.strip_prefix("E ")).filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    #[test]
    fn written_and_read_back() {
        // The test deck (plain master) comes in, goes out and in again alike.
        assert!(odp_keeps(ODP));
        let pptx = crate::odf::odp_to_pptx(ODP).unwrap();
        let text = crate::pptxfile::read_pptx(&pptx).unwrap();
        let zip = Archive::open(&pptx).unwrap();
        let picture = |src: &str| zip.read(src).ok().flatten();
        let out = write_odp(&text, &picture).unwrap();
        std::fs::write(std::env::temp_dir().join("ondura-odp-roundtrip.odp"), &out).unwrap();
        assert!(odp_keeps(&out), "{}", String::from_utf8_lossy(&Archive::open(&out).unwrap().read("content.xml").unwrap().unwrap()));
        let back = crate::pptxfile::read_pptx(&crate::odf::odp_to_pptx(&out).unwrap()).unwrap();
        let (a, b) = (elems(&text), elems(&back));
        // The table's cells keep the colour of their default cell style.
        assert!(text.contains("\"fill\":\"#"), "{text}");
        assert_eq!(a.len(), b.len(), "{back}");
        for (e1, e2) in a.iter().zip(&b) {
            assert_eq!(e1["k"], e2["k"]);
            for k in ["x", "y", "w", "h"] {
                assert!((num(e1, k) - num(e2, k)).abs() < 0.5, "{k}: {e1} vs {e2}");
            }
            assert_eq!(e1.get("geom"), e2.get("geom"));
            assert_eq!(e1.get("fill"), e2.get("fill"), "{e1} vs {e2}");
            let texts = |e: &Value| e.get("paras").and_then(Value::as_array).map(|p| p.iter().map(|p| p["runs"].as_array().map(|r| r.iter().map(|r| r["t"].as_str().unwrap_or("").to_string()).collect::<String>()).unwrap_or_default()).collect::<Vec<_>>()).unwrap_or_default();
            assert_eq!(texts(e1), texts(e2));
        }
        // Bold and colour survive; bullets too.
        assert!(back.contains("\"b\":true") && back.contains("#c00000") && back.contains("\"bu\":\"•\""));
    }

    #[test]
    fn master_designs_kept() {
        const M: &[u8] = include_bytes!("testdata/masters.odp");
        assert!(odp_keeps(M));
        let (pptx, text) = crate::odf::odp_session(M).unwrap();
        let ls: Vec<Value> = text.lines().filter_map(|l| l.strip_prefix("L ")).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(ls.len(), 2, "{text}");
        assert_eq!(ls[0]["id"], "odp:Firma");
        assert_eq!(ls[0]["bg"]["c"], "#eef2ff");
        assert_eq!(ls[1]["bg"]["c"], "#1f3a93");
        let items = ls[0]["master"].as_array().unwrap();
        assert!(items.iter().any(|i| i["k"] == "sp" && i["fill"] == "#f2a900"), "{text}");
        let pic = items.iter().find(|i| i["k"] == "pic").unwrap();
        let zip = Archive::open(&pptx).unwrap();
        assert!(zip.read(pic["src"].as_str().unwrap()).unwrap().is_some());
        assert_eq!(ls[0]["ph"].as_array().unwrap().len(), 2);
        let slides: Vec<Value> = text.lines().filter_map(|l| l.strip_prefix("S ")).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(slides.iter().map(|s| s["l"].as_str().unwrap()).collect::<Vec<_>>(), ["odp:Titel", "odp:Firma", "odp:Firma"]);
        assert!(slides[2]["nm"] == true && slides[1].get("nm").is_none());
        // Written back: the masters as they were, slides on them.
        let picture = |src: &str| zip.read(src).ok().flatten();
        let edited = text.replace("\"l\":\"odp:Titel\"", "\"l\":\"odp:Firma\"");
        let out = write_odp(&edited, &picture).unwrap();
        std::fs::write(std::env::temp_dir().join("ondura-odp-masters.odp"), &out).unwrap();
        let oz = Archive::open(&out).unwrap();
        assert_eq!(oz.text("styles.xml").unwrap(), Archive::open(M).unwrap().text("styles.xml").unwrap());
        assert!(oz.read("Pictures/10000000000000280000001432F32C6A.png").unwrap().is_some());
        let content = oz.text("content.xml").unwrap().unwrap();
        assert_eq!(content.matches("draw:master-page-name=\"Firma\"").count(), 3, "{content}");
        assert!(content.contains("background-objects-visible=\"false\""));
        assert!(odp_keeps(&out));
        let (_, again) = crate::odf::odp_session(&out).unwrap();
        assert_eq!(again.lines().filter(|l| l.starts_with("L ")).count(), 2);
    }

    #[test]
    fn charts_effects_and_transitions() {
        const ODP: &[u8] = include_bytes!("testdata/chart-anim.odp");
        assert!(odp_keeps(ODP));
        let (pptx, text) = crate::odf::odp_session(ODP).unwrap();
        let es = elems(&text);
        let chart = es.iter().find(|e| e["k"] == "obj" && e["what"] == "chart").expect("the chart");
        let c = &chart["chart"];
        assert_eq!(c["kind"], "col");
        assert_eq!(c["title"], "Quartale");
        assert_eq!(c["cats"], serde_json::json!(["Q1", "Q2", "Q3"]));
        assert_eq!(c["series"][1]["vals"], serde_json::json!([12.0, 15.0, 20.0]));
        assert_eq!(c["series"][0]["name"], "2025");
        let s: Value = serde_json::from_str(text.lines().find(|l| l.starts_with("S ")).unwrap().strip_prefix("S ").unwrap()).unwrap();
        let title = es.iter().find(|e| e["paras"].to_string().contains("Umsatz")).unwrap();
        assert_eq!(s["an"], serde_json::json!([{ "e": title["id"], "k": "fade" }]), "{s}");
        // Edited: the chart's data, more effects, a transition.
        let mut s2 = s.clone();
        s2["an"] = serde_json::json!([{ "e": title["id"], "k": "fade" }, { "e": chart["id"], "k": "path:1500:M 0 0 L 0.2 0.1 E", "w": "after" }, { "e": title["id"], "k": "out" }]);
        s2["tr"] = Value::from("push");
        let sline = text.lines().find(|l| l.starts_with("S ")).unwrap().to_string();
        let mut text2 = text.replace(&sline, &format!("S {s2}"));
        let mut ch2 = chart.clone();
        ch2["chart"]["series"][0]["vals"] = serde_json::json!([1.0, 2.0, 3.0]);
        let line = text2.lines().find(|l| l.starts_with("E ") && l.contains("\"what\":\"chart\"")).unwrap().to_string();
        text2 = text2.replace(&line, &format!("E {ch2}"));
        let zip = Archive::open(&pptx).unwrap();
        let out = write_odp(&text2, &|src: &str| zip.read(src).ok().flatten()).unwrap();
        std::fs::write(std::env::temp_dir().join("ondura-odp-chart.odp"), &out).unwrap();
        assert!(odp_keeps(&out), "{}", String::from_utf8_lossy(&Archive::open(&out).unwrap().read("content.xml").unwrap().unwrap()));
        let (_, back) = crate::odf::odp_session(&out).unwrap();
        let bs: Value = serde_json::from_str(back.lines().find(|l| l.starts_with("S ")).unwrap().strip_prefix("S ").unwrap()).unwrap();
        assert_eq!(bs["tr"], "push");
        let kinds: Vec<(&str, &str)> = bs["an"].as_array().unwrap().iter().map(|a| (a["k"].as_str().unwrap(), a["w"].as_str().unwrap_or(""))).collect();
        assert_eq!(kinds, [("fade", ""), ("path:1500:M 0 0 L 0.2 0.1 E", "after"), ("out", "")]);
        let bc = elems(&back).into_iter().find(|e| e["what"] == "chart").unwrap();
        assert_eq!(bc["chart"]["series"][0]["vals"], serde_json::json!([1.0, 2.0, 3.0]));
        assert_eq!(bc["chart"]["title"], "Quartale");
    }

    #[test]
    fn slides_notes_and_rotation() {
        let text = "F {\"w\":720,\"h\":405}\nS {\"id\":\"a\",\"l\":\"x\",\"bg\":{\"c\":\"#1f2a44\"},\"notes\":\"Sag Hallo\"}\nS {\"id\":\"b\",\"l\":\"x\",\"hide\":true}\n\
E {\"id\":\"e1\",\"s\":\"a\",\"k\":\"sp\",\"geom\":\"star5\",\"fill\":\"#ff0000\",\"line\":\"none\",\"x\":100,\"y\":50,\"w\":120,\"h\":80,\"rot\":30,\"paras\":[{\"runs\":[{\"t\":\"Stern\"}]}]}\n\
E {\"id\":\"e2\",\"s\":\"b\",\"k\":\"line\",\"x\":10,\"y\":20,\"w\":200,\"h\":0,\"line\":\"#304bb4\",\"lw\":2}\n";
        let out = write_odp(text, &|_: &str| None).unwrap();
        let content = String::from_utf8(Archive::open(&out).unwrap().read("content.xml").unwrap().unwrap()).unwrap();
        assert!(content.contains("draw:type=\"star5\"") && content.contains("presentation:visibility=\"hidden\"") && content.contains("Sag Hallo") && content.contains("rotate ("), "{content}");
        let back = crate::pptxfile::read_pptx(&crate::odf::odp_to_pptx(&out).unwrap()).unwrap();
        let e = elems(&back);
        let star = e.iter().find(|e| e.get("geom").and_then(Value::as_str) == Some("star5")).expect(&back);
        assert!((num(star, "w") - 120.0).abs() < 0.5 && (num(star, "h") - 80.0).abs() < 0.5, "{star}");
        assert!((num(star, "x") - 100.0).abs() < 0.5 && (num(star, "y") - 50.0).abs() < 0.5 && (num(star, "rot") - 30.0).abs() < 0.1, "{star}");
        assert!(back.contains("\"bg\":{\"c\":\"#1f2a44\"}") && back.contains("\"hide\":true") && back.contains("Sag Hallo"), "{back}");
        std::fs::write(std::env::temp_dir().join("ondura-odpwrite.odp"), &out).unwrap();
    }
}
