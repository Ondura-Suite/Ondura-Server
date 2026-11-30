//! OpenDocument presentations (odp) written from the slide editor's text
//! form, so an odp file is edited and saved as itself.
//!
//! Only files the editor can hold completely are edited this way (see
//! `odp_keeps`): plain master pages, and on the slides text boxes, shapes
//! the editor knows, lines, pictures and tables, slide colours, hidden slides
//! and speaker notes. Files with master page designs, charts or other
//! objects, animations, transitions, table designs, custom drawings or
//! connectors are
//! edited as a pptx copy instead.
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
    const LOST: [&str; 15] = ["table:template-name=", "<draw:object", "<draw:applet", "<draw:plugin", "<draw:path", "<draw:polygon", "<draw:polyline", "<draw:regular-polygon", "<draw:measure", "<draw:caption", "<draw:control", "<dr3d:", "<anim:par", "smil:type=", "presentation:transition-type"];
    if LOST.iter().any(|t| content.contains(t)) {
        return false;
    }
    // Custom shapes only of the kinds the editor draws.
    for t in content.split("draw:type=\"").skip(1) {
        let kind = t.split('"').next().unwrap_or("");
        if !KNOWN.contains(&kind) {
            return false;
        }
    }
    // Master pages hold only placeholders, and have no colour or picture of their own.
    for m in styles.split("<style:master-page ").skip(1) {
        let body = m.split("</style:master-page>").next().unwrap_or("");
        let stripped: String = body.split("<draw:frame").skip(1).filter(|f| !f.contains("presentation:placeholder=\"true\"") && !f.split('>').next().unwrap_or("").contains("presentation:class=")).collect();
        if !stripped.is_empty() || ["<draw:custom-shape", "<draw:rect", "<draw:ellipse", "<draw:line", "<draw:g", "<draw:connector", "<draw:image"].iter().any(|t| body.contains(t)) {
            return false;
        }
    }
    // Page styles of masters with a fill or a picture.
    for s in styles.split("style:family=\"drawing-page\"").skip(1) {
        let props = s.split("</style:style>").next().unwrap_or("");
        if props.contains("draw:fill=\"bitmap\"") || props.contains("draw:fill=\"gradient\"") || props.contains("draw:fill=\"hatch\"") || (props.contains("draw:fill=\"solid\"") && !props.contains("draw:fill-color=\"#ffffff\"")) {
            return false;
        }
    }
    true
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
fn place(e: &Value) -> String {
    let (x0, y0, w, h, rot) = (num(e, "x"), num(e, "y"), num(e, "w").max(0.0), num(e, "h").max(0.0), num(e, "rot"));
    let size = format!("svg:width=\"{}\" svg:height=\"{}\"", pt(w), pt(h));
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
            out.push_str(&format!("<draw:line draw:style-name=\"{gs}\" svg:x1=\"{}\" svg:y1=\"{}\" svg:x2=\"{}\" svg:y2=\"{}\"/>", pt(x1), pt(y1), pt(x2), pt(y2)));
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

const NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" xmlns:presentation=\"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0\" xmlns:loext=\"urn:org:documentfoundation:names:experimental:office:xmlns:loext:1.0\"";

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
    let mut auto = Auto::default();
    let mut pictures: Vec<(String, Vec<u8>)> = Vec::new();
    let mut body = String::new();
    for (n, s) in slides.iter().enumerate() {
        let id = s.get("id").and_then(Value::as_str).unwrap_or("");
        let mut props = String::from("presentation:background-visible=\"true\" presentation:background-objects-visible=\"true\"");
        match s.get("bg").and_then(|b| b.get("c")).and_then(Value::as_str).and_then(colour) {
            Some(c) => props.push_str(&format!(" draw:fill=\"solid\" draw:fill-color=\"{c}\"")),
            None => props.push_str(" draw:fill=\"none\""),
        }
        if s.get("hide").and_then(Value::as_bool) == Some(true) {
            props.push_str(" presentation:visibility=\"hidden\"");
        }
        let dp = auto.style("drawing-page", "dp", &format!("<style:drawing-page-properties {props}/>"));
        body.push_str(&format!("<draw:page draw:name=\"page{}\" draw:style-name=\"{dp}\" draw:master-page-name=\"Default\">", n + 1));
        for e in elems.iter().filter(|e| e.get("s").and_then(Value::as_str) == Some(id)) {
            element(e, &mut auto, picture, &mut pictures, &mut body);
        }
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
    let styles = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-styles {NS} office:version=\"1.3\"><office:styles><style:default-style style:family=\"graphic\"><style:graphic-properties draw:fill=\"none\" draw:stroke=\"none\"/><style:paragraph-properties fo:margin-top=\"0cm\" fo:margin-bottom=\"0cm\"/><style:text-properties fo:font-size=\"18pt\" fo:font-family=\"'Liberation Sans'\" fo:language=\"de\" fo:country=\"DE\"/></style:default-style></office:styles><office:automatic-styles><style:page-layout style:name=\"PM1\"><style:page-layout-properties fo:margin-top=\"0cm\" fo:margin-bottom=\"0cm\" fo:margin-left=\"0cm\" fo:margin-right=\"0cm\" fo:page-width=\"{}\" fo:page-height=\"{}\" style:print-orientation=\"landscape\"/></style:page-layout><style:style style:name=\"Mdp1\" style:family=\"drawing-page\"><style:drawing-page-properties draw:fill=\"none\"/></style:style></office:automatic-styles><office:master-styles><style:master-page style:name=\"Default\" style:page-layout-name=\"PM1\" draw:style-name=\"Mdp1\"/></office:master-styles></office:document-styles>",
        pt(size.0),
        pt(size.1)
    );
    let mut manifest = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\"><manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.presentation\"/><manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>");
    for (name, _) in &pictures {
        let t = if name.ends_with(".png") { "image/png" } else if name.ends_with(".gif") { "image/gif" } else { "image/jpeg" };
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
