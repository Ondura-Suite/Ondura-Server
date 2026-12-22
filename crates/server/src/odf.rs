//! OpenDocument files (ods, odt, odp) for the browser editors: a spreadsheet
//! is read into the spreadsheet model (`sheetfile::Book`), a text document is
//! turned into a Word document and a presentation into a PowerPoint file, so
//! each can be edited as a copy in the formats the editors write (xlsx, docx,
//! pptx; presentations: see `odp_to_pptx`).
//!
//! What comes along: for spreadsheets the sheets, values, formulas (from
//! OpenFormula to the editor's syntax, with the results the file holds),
//! merged cells, column widths, row heights, hidden rows and columns, bold,
//! italic, underline, strike-through, wrapping, borders, alignment, colours
//! and number formats (numbers, percentages, currencies, dates, times); for
//! text documents headings, paragraph alignment, bulleted and numbered lists
//! with levels, bold, italic, underline, strike-through, super/subscript,
//! colours, highlighting, font sizes and names, links, line breaks, tabs and
//! tables (with columns spanned). Pictures, charts, comments, notes and
//! everything else stay in the original file.

use std::collections::HashMap;

use anyhow::{anyhow, bail, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::Value;

use crate::sheetfile::{col_name, Book, Cell, Sheet, MAX_CELLS};
use crate::zipread::Archive;

// ------------------------------------------------------------ XML tree

/// An element with its content in document order (ODF text mixes text and
/// elements).
#[derive(Debug, Default)]
struct El {
    /// Local name (`table-cell`, `p`, …).
    name: String,
    /// Attributes by local name.
    attrs: Vec<(String, String)>,
    kids: Vec<Kid>,
}

#[derive(Debug)]
enum Kid {
    El(El),
    Text(String),
}

fn local(name: &str) -> String {
    name.rsplit_once(':').map(|(_, l)| l.to_string()).unwrap_or_else(|| name.to_string())
}

impl El {
    fn parse(xml: &str) -> Result<El> {
        let mut r = Reader::from_str(xml);
        let mut room = crate::xml::Room(crate::xml::MAX_DOCUMENT);
        let mut stack = vec![El { name: "#document".into(), ..Default::default() }];
        let attrs = |e: &quick_xml::events::BytesStart<'_>| -> Vec<(String, String)> {
            crate::xml::attributes(e)
                .filter(|a| !a.key.as_ref().starts_with("xmlns"))
                .map(|a| (local(a.key.as_ref()), a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map(|v| v.into_owned()).unwrap_or_default()))
                .collect()
        };
        let text = |stack: &mut Vec<El>, t: &str| {
            if let Some(top) = stack.last_mut() {
                match top.kids.last_mut() {
                    Some(Kid::Text(s)) => s.push_str(t),
                    _ => top.kids.push(Kid::Text(t.to_string())),
                }
            }
        };
        loop {
            match r.read_event().map_err(|e| anyhow!("XML: {e}"))? {
                Event::Start(e) => {
                    // See `xml::MAX_DEPTH`: a tree nested without end overflows the stack.
                    if stack.len() > crate::xml::MAX_DEPTH {
                        bail!("XML nested too deeply");
                    }
                    let attrs = attrs(&e);
                    room.take(attrs.len()).map_err(|e| anyhow!(e))?;
                    stack.push(El { name: local(e.name().as_ref()), attrs, kids: Vec::new() })
                }
                Event::Empty(e) => {
                    let attrs = attrs(&e);
                    room.take(attrs.len()).map_err(|e| anyhow!(e))?;
                    let el = El { name: local(e.name().as_ref()), attrs, kids: Vec::new() };
                    stack.last_mut().ok_or_else(|| anyhow!("unbalanced XML"))?.kids.push(Kid::El(el));
                }
                Event::End(_) => {
                    let el = stack.pop().ok_or_else(|| anyhow!("unbalanced XML"))?;
                    stack.last_mut().ok_or_else(|| anyhow!("unbalanced XML"))?.kids.push(Kid::El(el));
                }
                Event::Text(t) => {
                    room.take(0).map_err(|e| anyhow!(e))?;
                    text(&mut stack, &t.into_inner());
                }
                Event::CData(t) => text(&mut stack, &t.into_inner()),
                Event::GeneralRef(g) => {
                    let s = match g.resolve_char_ref().ok().flatten() {
                        Some(c) => c.to_string(),
                        None => match g.as_ref() {
                            "amp" => "&".into(),
                            "lt" => "<".into(),
                            "gt" => ">".into(),
                            "quot" => "\"".into(),
                            "apos" => "'".into(),
                            _ => String::new(),
                        },
                    };
                    text(&mut stack, &s);
                }
                Event::Eof => break,
                _ => {}
            }
        }
        if stack.len() != 1 {
            bail!("unexpected end of XML");
        }
        Ok(stack.pop().unwrap_or_default())
    }

    fn attr(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    fn els(&self) -> impl Iterator<Item = &El> {
        self.kids.iter().filter_map(|k| match k {
            Kid::El(e) => Some(e),
            Kid::Text(_) => None,
        })
    }

    fn child(&self, name: &str) -> Option<&El> {
        self.els().find(|e| e.name == name)
    }

    fn find(&self, name: &str) -> Option<&El> {
        if self.name == name {
            return Some(self);
        }
        self.els().find_map(|e| e.find(name))
    }

    /// The text inside, spaces and breaks as written.
    fn text(&self) -> String {
        let mut out = String::new();
        for k in &self.kids {
            match k {
                Kid::Text(t) => out.push_str(t),
                Kid::El(e) => match e.name.as_str() {
                    "s" => out.push_str(&" ".repeat(e.count("c").min(100) as usize)),
                    "tab" => out.push('\t'),
                    "line-break" => out.push('\n'),
                    _ => out.push_str(&e.text()),
                },
            }
        }
        out
    }

    fn count(&self, k: &str) -> u32 {
        self.attr(k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(1).max(1)
    }
}

// ------------------------------------------------------------ styles

#[derive(Debug, Default, Clone)]
struct Style {
    parent: Option<String>,
    b: Option<bool>,
    i: Option<bool>,
    u: Option<bool>,
    s: Option<bool>,
    pos: Option<&'static str>,
    fg: Option<String>,
    bg: Option<String>,
    hl: Option<String>,
    size: Option<f64>,
    font: Option<String>,
    align: Option<&'static str>,
    wrap: Option<bool>,
    border: Option<bool>,
    data_style: Option<String>,
    list_style: Option<String>,
    width: Option<f64>,
    height: Option<f64>,
    /// Display name, for paragraph styles (`Heading 1`, `Title`, …).
    display: Option<String>,
    /// Made by the application for one place (automatic styles have no name of their own).
    auto: bool,
    outline: Option<u32>,
    /// Drawing fill and outline (`none` or a colour), outline width in px.
    fill: Option<String>,
    stroke: Option<String>,
    stroke_w: Option<f64>,
    /// Text anchoring in a drawing (`t`, `ctr`, `b`).
    anchor: Option<&'static str>,
    /// Paragraph spacing before and after (px), line height (%), page break before.
    space_before: Option<f64>,
    space_after: Option<f64>,
    line: Option<f64>,
    page_break: Option<bool>,
    /// A hidden slide (drawing page).
    hidden: bool,
}

/// Styles by family and name, from `styles.xml` and `content.xml`.
#[derive(Default)]
struct Styles {
    by: HashMap<(String, String), Style>,
    /// Number formats by data style name.
    formats: HashMap<String, String>,
    /// List styles: name → per level, numbered?
    lists: HashMap<String, Vec<bool>>,
}

/// A length (`2.5cm`, `0.889in`, `12pt`) in pixels at 96 per inch.
fn px(len: &str) -> Option<f64> {
    let len = len.trim();
    let split = len.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(len.len());
    let v: f64 = len[..split].parse().ok()?;
    let per = match &len[split..] {
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        "px" | "" => 1.0,
        _ => return None,
    };
    Some(v * per)
}

fn colour(v: &str) -> Option<String> {
    let h = v.strip_prefix('#')?;
    (h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_ascii_uppercase())
}

fn read_style(st: &El) -> Style {
    let mut s = Style { parent: st.attr("parent-style-name").map(str::to_string), data_style: st.attr("data-style-name").map(str::to_string), list_style: st.attr("list-style-name").map(str::to_string), display: st.attr("display-name").or(st.attr("name")).map(str::to_string), outline: st.attr("default-outline-level").and_then(|v| v.parse().ok()), ..Default::default() };
    for p in st.els() {
        match p.name.as_str() {
            "text-properties" => {
                if let Some(w) = p.attr("font-weight") {
                    s.b = Some(w == "bold" || w.parse::<u32>().is_ok_and(|n| n >= 600));
                }
                if let Some(v) = p.attr("font-style") {
                    s.i = Some(v == "italic" || v == "oblique");
                }
                if let Some(v) = p.attr("text-underline-style") {
                    s.u = Some(v != "none");
                }
                if let Some(v) = p.attr("text-line-through-style") {
                    s.s = Some(v != "none");
                }
                if let Some(v) = p.attr("text-position") {
                    let first = v.split_whitespace().next().unwrap_or("");
                    s.pos = Some(match first {
                        "super" => "sup",
                        "sub" => "sub",
                        f if f.trim_end_matches('%').parse::<f64>().is_ok_and(|n| n > 0.0) => "sup",
                        f if f.trim_end_matches('%').parse::<f64>().is_ok_and(|n| n < 0.0) => "sub",
                        _ => "",
                    });
                }
                if p.attr("use-window-font-color") == Some("true") {
                    s.fg = Some(String::new());
                } else if let Some(c) = p.attr("color").and_then(colour) {
                    s.fg = Some(c);
                }
                if let Some(v) = p.attr("background-color") {
                    s.hl = Some(colour(v).unwrap_or_default());
                }
                if let Some(v) = p.attr("font-size").filter(|v| v.ends_with("pt")).and_then(|v| v.trim_end_matches("pt").parse::<f64>().ok()) {
                    s.size = Some(v);
                }
                if let Some(v) = p.attr("font-name").or(p.attr("font-family")) {
                    s.font = Some(v.trim_matches('\'').to_string());
                }
            }
            "paragraph-properties" => {
                s.space_before = p.attr("margin-top").and_then(px).or(s.space_before);
                s.space_after = p.attr("margin-bottom").and_then(px).or(s.space_after);
                s.line = p.attr("line-height").and_then(|v| v.strip_suffix('%')).and_then(|v| v.parse().ok()).or(s.line);
                if let Some(v) = p.attr("break-before") {
                    s.page_break = Some(v == "page");
                }
                if let Some(v) = p.attr("text-align") {
                    s.align = Some(match v {
                        "center" => "c",
                        "end" | "right" => "r",
                        "justify" => "j",
                        _ => "l",
                    });
                }
            }
            "table-cell-properties" => {
                if let Some(v) = p.attr("background-color") {
                    s.bg = Some(colour(v).unwrap_or_default());
                }
                if let Some(v) = p.attr("wrap-option") {
                    s.wrap = Some(v == "wrap");
                }
                // A cell's vertical alignment (kept where drawings keep their anchoring).
                match p.attr("vertical-align") {
                    Some("top") => s.anchor = Some("t"),
                    Some("middle") => s.anchor = Some("ctr"),
                    Some("bottom") => s.anchor = Some("b"),
                    _ => {}
                }
                let sides = ["border", "border-top", "border-bottom", "border-left", "border-right"];
                if sides.iter().any(|k| p.attr(k).is_some()) {
                    s.border = Some(sides.iter().any(|k| p.attr(k).is_some_and(|v| v != "none" && !v.starts_with("0pt") && !v.starts_with("0in"))));
                }
            }
            "graphic-properties" | "drawing-page-properties" => {
                if p.attr("visibility") == Some("hidden") {
                    s.hidden = true;
                }
                match p.attr("fill") {
                    Some("none") => s.fill = Some("none".into()),
                    Some("solid") | None => {
                        if let Some(c) = p.attr("fill-color").and_then(colour) {
                            s.fill = Some(c);
                        }
                    }
                    Some(_) => {}
                }
                match p.attr("stroke") {
                    Some("none") => s.stroke = Some("none".into()),
                    Some(_) | None => {
                        if let Some(c) = p.attr("stroke-color").and_then(colour) {
                            s.stroke = Some(c);
                        } else if p.attr("stroke").is_some() && s.stroke.is_none() {
                            s.stroke = Some("000000".into());
                        }
                    }
                }
                if let Some(w) = p.attr("stroke-width").and_then(px) {
                    s.stroke_w = Some(w);
                }
                if let Some(v) = p.attr("textarea-vertical-align") {
                    s.anchor = Some(match v {
                        "middle" => "ctr",
                        "bottom" => "b",
                        _ => "t",
                    });
                }
            }
            "table-column-properties" => s.width = p.attr("column-width").and_then(px),
            "table-row-properties" if p.attr("use-optimal-row-height") != Some("true") => s.height = p.attr("row-height").and_then(px),
            _ => {}
        }
    }
    s
}

/// A spreadsheet number format from an ODF data style.
fn number_format(st: &El, all: &HashMap<String, &El>) -> Option<String> {
    let mut out = String::new();
    for p in st.els() {
        match p.name.as_str() {
            "number" => {
                let dec = p.attr("decimal-places").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                let min_int = p.attr("min-integer-digits").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
                out.push_str(if p.attr("grouping") == Some("true") { "#,##" } else { "" });
                // The file says how many; never more than a number has digits.
                out.push_str(&"0".repeat(min_int.clamp(1, 30)));
                if dec > 0 {
                    out.push('.');
                    out.push_str(&"0".repeat(dec.min(10)));
                }
            }
            "scientific-number" => out.push_str("0.00E+00"),
            "fraction" => out.push_str("# ?/?"),
            "currency-symbol" => out.push_str(&text_of(p)),
            "text" => {
                let t = text_of(p);
                if !t.chars().any(|c| c.is_alphabetic() || c == '"') {
                    out.push_str(&t.replace('\u{a0}', " "));
                } else {
                    out.push('"');
                    out.push_str(&t);
                    out.push('"');
                }
            }
            "day" => out.push_str(if p.attr("style") == Some("long") { "dd" } else { "d" }),
            "month" => out.push_str(match (p.attr("textual") == Some("true"), p.attr("style") == Some("long")) {
                (true, true) => "mmmm",
                (true, false) => "mmm",
                (false, true) => "mm",
                (false, false) => "m",
            }),
            "year" => out.push_str(if p.attr("style") == Some("long") { "yyyy" } else { "yy" }),
            "day-of-week" => out.push_str(if p.attr("style") == Some("long") { "dddd" } else { "ddd" }),
            "hours" => out.push_str(if p.attr("style") == Some("long") { "hh" } else { "h" }),
            "minutes" => out.push_str("mm"),
            "seconds" => out.push_str("ss"),
            "am-pm" => out.push_str("AM/PM"),
            "boolean" => return None,
            "map" => {}
            _ => {}
        }
    }
    // A style that only maps to others (negative numbers in red, …): the first.
    if out.is_empty() {
        let first = st.child("map").and_then(|m| m.attr("apply-style-name")).and_then(|n| all.get(n));
        return first.and_then(|s| number_format(s, all));
    }
    Some(out.trim().to_string()).filter(|s| !s.is_empty() && s != "0")
}

fn text_of(e: &El) -> String {
    let mut s = String::new();
    for k in &e.kids {
        match k {
            Kid::Text(t) => s.push_str(t),
            Kid::El(c) => s.push_str(&text_of(c)),
        }
    }
    s
}

impl Styles {
    fn read(parts: &[&El]) -> Styles {
        let mut st = Styles::default();
        let mut data: HashMap<String, &El> = HashMap::new();
        for root in parts {
            for sec in root.els().filter(|e| matches!(e.name.as_str(), "styles" | "automatic-styles" | "master-styles")) {
                for e in sec.els() {
                    match e.name.as_str() {
                        "style" | "default-style" => {
                            let family = e.attr("family").unwrap_or("").to_string();
                            let name = if e.name == "default-style" { "#default".to_string() } else { e.attr("name").unwrap_or("").to_string() };
                            let mut s = read_style(e);
                            s.auto = sec.name == "automatic-styles";
                            st.by.insert((family, name), s);
                        }
                        "list-style" => {
                            let mut levels = vec![false; 10];
                            for l in e.els() {
                                let lvl = l.attr("level").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).clamp(1, 10) - 1;
                                levels[lvl] = l.name == "list-level-style-number";
                            }
                            st.lists.insert(e.attr("name").unwrap_or("").to_string(), levels);
                        }
                        n if n.ends_with("-style") => {
                            if let Some(name) = e.attr("name") {
                                data.insert(name.to_string(), e);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for (name, e) in &data {
            if let Some(f) = number_format(e, &data) {
                let f = if e.name == "percentage-style" && !f.ends_with('%') { format!("{f}%") } else { f };
                st.formats.insert(name.clone(), f);
            }
        }
        st
    }

    /// A style with what it inherits filled in (the family's default style last).
    fn resolved(&self, family: &str, name: Option<&str>) -> Style {
        let mut chain: Vec<&Style> = Vec::new();
        let mut cur = name.map(str::to_string);
        while let Some(n) = cur.take() {
            if chain.len() > 12 {
                break;
            }
            if let Some(s) = self.by.get(&(family.to_string(), n)) {
                chain.push(s);
                cur = s.parent.clone();
            }
        }
        if let Some(d) = self.by.get(&(family.to_string(), "#default".to_string())) {
            chain.push(d);
        }
        let mut out = Style::default();
        macro_rules! take {
            ($($f:ident),*) => { $( out.$f = chain.iter().find_map(|s| s.$f.clone()); )* };
        }
        take!(b, i, u, s, pos, fg, bg, hl, size, font, align, wrap, border, data_style, list_style, width, height, outline, fill, stroke, stroke_w, anchor, space_before, space_after, line);
        // A page break belongs to the paragraph's own (automatic) style, not to what it inherits.
        out.page_break = chain.first().and_then(|s| s.page_break);
        // The display name of the nearest named (non-automatic) style.
        out.display = chain.iter().find(|s| !s.auto).and_then(|s| s.display.clone());
        out
    }
}

fn parts(zip: &Archive) -> Result<(El, Option<El>)> {
    let content = zip.text("content.xml")?.ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let content = El::parse(&content)?;
    let styles = zip.text("styles.xml")?.map(|s| El::parse(&s)).transpose()?;
    Ok((content, styles))
}

// ------------------------------------------------------------ spreadsheets

/// Days from 1899-12-30 (the spreadsheet day count) to a date.
fn serial_day(y: i64, m: i64, d: i64) -> i64 {
    // Days from the civil epoch (1970-01-01), then shifted.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468 + 25569
}

/// `2026-12-01` or `2026-12-01T13:30:00` → serial day (with the time as fraction).
fn date_value(v: &str) -> Option<f64> {
    let (date, time) = v.split_once('T').unwrap_or((v, ""));
    let mut it = date.splitn(3, '-');
    let (y, m, d) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.get(..2)?.parse().ok()?);
    let day = serial_day(y, m, d) as f64;
    let mut t = time.split(':');
    let h: f64 = t.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let mi: f64 = t.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let s: f64 = t.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    Some(day + (h * 3600.0 + mi * 60.0 + s) / 86400.0)
}

/// `PT12H30M00S` → fraction of a day.
fn time_value(v: &str) -> Option<f64> {
    let rest = v.strip_prefix("PT")?;
    let (mut secs, mut num) = (0.0, String::new());
    for c in rest.chars() {
        match c {
            'H' => secs += num.parse::<f64>().ok()? * 3600.0,
            'M' => secs += num.parse::<f64>().ok()? * 60.0,
            'S' => secs += num.parse::<f64>().ok()?,
            _ => {
                num.push(c);
                continue;
            }
        }
        num.clear();
    }
    Some(secs / 86400.0)
}

fn num_text(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}

fn quote_sheet(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && !name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

/// One side of an OpenFormula reference: `.B2`, `Sheet.B2`, `$'My Sheet'.$B$2`.
fn ref_part(p: &str) -> (Option<String>, String) {
    let p = p.trim();
    // The sheet name ends at the last dot outside quotes.
    let (mut quoted, mut dot) = (false, None);
    for (i, c) in p.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            '.' if !quoted => dot = Some(i),
            _ => {}
        }
    }
    match dot {
        Some(i) => {
            let sheet = p[..i].trim_start_matches('$');
            let sheet = sheet.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).map(|s| s.replace("''", "'")).unwrap_or_else(|| sheet.to_string());
            ((!sheet.is_empty()).then_some(sheet), p[i + 1..].to_string())
        }
        None => (None, p.to_string()),
    }
}

/// An OpenFormula formula (`of:=SUM([.A1:.A3])`) in the editor's syntax (`=SUM(A1:A3)`).
pub fn formula(f: &str) -> String {
    let body = match f.split_once(":=") {
        Some((ns, rest)) if !ns.contains(['(', '"', '[']) => rest,
        _ => f.strip_prefix('=').unwrap_or(f),
    };
    let mut out = String::from("=");
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push('"');
                while let Some(d) = chars.next() {
                    out.push(d);
                    if d == '"' {
                        if chars.peek() == Some(&'"') {
                            out.push('"');
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            '[' => {
                let mut r = String::new();
                let mut quoted = false;
                for d in chars.by_ref() {
                    if d == '\'' {
                        quoted = !quoted;
                    }
                    if d == ']' && !quoted {
                        break;
                    }
                    r.push(d);
                }
                let mut sides = Vec::new();
                let mut cur = String::new();
                let mut q = false;
                for d in r.chars() {
                    if d == '\'' {
                        q = !q;
                    }
                    if d == ':' && !q {
                        sides.push(std::mem::take(&mut cur));
                    } else {
                        cur.push(d);
                    }
                }
                sides.push(cur);
                let parts: Vec<(Option<String>, String)> = sides.iter().map(|s| ref_part(s)).collect();
                if let Some((Some(sheet), _)) = parts.first() {
                    out.push_str(&quote_sheet(sheet));
                    out.push('!');
                }
                let cells: Vec<String> = parts.iter().map(|(_, c)| c.clone()).collect();
                out.push_str(&cells.join(":"));
            }
            ';' => out.push(','),
            _ => out.push(c),
        }
    }
    out
}

/// The text of a cell: its paragraphs, one per line.
fn cell_text(cell: &El) -> String {
    let paras: Vec<String> = cell.els().filter(|e| e.name == "p" || e.name == "h").map(inline_text).collect();
    paras.join("\n")
}

/// Text of an inline element: spaces, tabs and line breaks as in ODF.
fn inline_text(e: &El) -> String {
    let mut s = String::new();
    for k in &e.kids {
        match k {
            Kid::Text(t) => collapse_into(&mut s, t),
            Kid::El(c) => match c.name.as_str() {
                "s" => s.push_str(&" ".repeat(c.count("c").min(100) as usize)),
                "tab" => s.push('\t'),
                "line-break" => s.push('\n'),
                "annotation" | "note" | "bookmark-start" | "bookmark-end" | "bookmark" | "soft-page-break" => {}
                _ => s.push_str(&inline_text(c)),
            },
        }
    }
    s
}

/// Whitespace in ODF text collapses to one space (`text:s` writes more).
fn collapse_into(out: &mut String, t: &str) {
    for c in t.chars() {
        if matches!(c, ' ' | '\n' | '\r' | '\t') {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
}

/// Rows and columns are capped where repeated empty ones run to the sheet's end.
const MAX_ROWS: u32 = 1_048_576;
const MAX_COLS: u32 = 16_384;

/// Cell results the file holds: sheet id → cell → value (for formulas).
pub type Values = HashMap<String, HashMap<String, Value>>;

/// A spreadsheet (ods) in the editor's model, with the results its formulas had.
pub fn read_ods(data: &[u8]) -> Result<(Book, Values)> {
    let zip = Archive::open(data)?;
    let (content, styles_part) = parts(&zip)?;
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let mut roots: Vec<&El> = Vec::new();
    if let Some(s) = styles_part.as_ref().and_then(|s| s.find("document-styles")) {
        roots.push(s);
    }
    roots.push(doc);
    let styles = Styles::read(&roots);
    let body = office_body(doc, "spreadsheet").ok_or_else(|| anyhow!("not a spreadsheet"))?;
    let mut book = Book::default();
    let mut values: Values = HashMap::new();
    let mut count = 0usize;
    let mut cell_styles: HashMap<String, String> = HashMap::new();
    for (n, table) in body.els().filter(|e| e.name == "table").enumerate() {
        let id = (n + 1).to_string();
        let mut sheet = Sheet { id: id.clone(), name: table.attr("name").unwrap_or("Sheet").to_string(), ..Default::default() };
        // Columns: widths, hidden ones, default cell styles.
        let mut col_default: Vec<Option<String>> = Vec::new();
        let mut cols: Vec<&El> = Vec::new();
        collect(table, &["table-column"], &["table-columns", "table-column-group", "table-header-columns"], &mut cols);
        let mut c = 0u32;
        for col in cols {
            let rep = col.count("number-columns-repeated");
            let st = styles.resolved("table-column", col.attr("style-name"));
            for _ in 0..rep.min(MAX_COLS.saturating_sub(c)) {
                if c < 1024 {
                    if let Some(w) = st.width.map(|w| w.round() as u32).filter(|w| (*w as i64 - 85).abs() > 2) {
                        sheet.widths.insert(c, w.max(8));
                    }
                    if col.attr("visibility").is_some_and(|v| v != "visible") {
                        sheet.hidden_cols.insert(c);
                    }
                    col_default.push(col.attr("default-cell-style-name").map(str::to_string));
                }
                c += 1;
            }
        }
        let mut rows: Vec<&El> = Vec::new();
        collect(table, &["table-row"], &["table-rows", "table-row-group", "table-header-rows"], &mut rows);
        let mut r = 0u32;
        let vals = values.entry(id.clone()).or_default();
        for row in rows {
            let rep = row.count("number-rows-repeated");
            let has_content = row.els().any(|c| c.name == "table-cell" && (c.attr("value-type").is_some() || c.attr("formula").is_some() || c.child("p").is_some()));
            let times = if has_content { rep.min(1000) } else { 1 };
            let rst = styles.resolved("table-row", row.attr("style-name"));
            for k in 0..times {
                let rr = r + k;
                if rr >= MAX_ROWS {
                    break;
                }
                if rr < 100_000 {
                    if let Some(h) = rst.height.map(|h| h.round() as u32).filter(|h| (*h as i64 - 17).abs() > 3) {
                        sheet.heights.insert(rr, h.max(4));
                    }
                    if row.attr("visibility").is_some_and(|v| v != "visible") {
                        sheet.hidden_rows.insert(rr);
                    }
                }
                let mut c = 0u32;
                for cell in row.els().filter(|e| e.name == "table-cell" || e.name == "covered-table-cell") {
                    let crep = cell.count("number-columns-repeated");
                    // A note on the cell.
                    if let Some(a) = cell.child("annotation")
                        && rr < 100_000
                        && sheet.notes.len() < 10_000
                    {
                        let author = a.child("creator").map(inline_text).unwrap_or_default();
                        let text = a.els().filter(|e| e.name == "p").map(inline_text).collect::<Vec<_>>().join("\n");
                        if !text.is_empty() {
                            sheet.notes.insert((rr, c), (author, text));
                        }
                    }
                    let content = cell.name == "table-cell" && (cell.attr("value-type").is_some() || cell.attr("formula").is_some() || cell.child("p").is_some());
                    let ctimes = if content { crep.min(1024) } else { 0 };
                    for j in 0..ctimes {
                        let cc = c + j;
                        if cc >= MAX_COLS {
                            break;
                        }
                        let style_name = cell.attr("style-name").map(str::to_string).or_else(|| row.attr("default-cell-style-name").map(str::to_string)).or_else(|| col_default.get(cc as usize).cloned().flatten());
                        let style = match style_name {
                            Some(n) => cell_styles.entry(n.clone()).or_insert_with(|| cell_style(&styles, &n)).clone(),
                            None => String::new(),
                        };
                        let (raw, result) = cell_input(cell);
                        let style = with_type_format(style, cell.attr("value-type"), cell.attr("currency"));
                        // Text on several lines wraps, as it does where it came from.
                        let style = if raw.contains('\n') && !style.split(';').any(|f| f == "w") { if style.is_empty() { "w".to_string() } else { format!("w;{style}") } } else { style };
                        if raw.is_empty() && style.is_empty() {
                            continue;
                        }
                        count += 1;
                        if count > MAX_CELLS {
                            bail!("too many cells");
                        }
                        if let Some(v) = result {
                            vals.insert(format!("{}{}", col_name(cc), rr + 1), v);
                        }
                        sheet.cells.insert((rr, cc), Cell { raw, style });
                    }
                    if cell.name == "table-cell" && k == 0 {
                        let (cs, rs) = (cell.count("number-columns-spanned"), cell.count("number-rows-spanned"));
                        if cs > 1 || rs > 1 {
                            for kk in 0..times {
                                sheet.merges.push((rr + kk, c, (rr + kk).saturating_add(rs - 1), c.saturating_add(cs - 1)));
                                if kk == 0 {
                                    break;
                                }
                            }
                        }
                    }
                    c = c.saturating_add(crep);
                }
            }
            r = r.saturating_add(rep);
        }
        // Merges repeat with repeated rows only for the first; keep them unique.
        sheet.merges.sort_unstable();
        sheet.merges.dedup();
        book.sheets.push(sheet);
    }
    if book.sheets.is_empty() {
        book = Book::empty("Sheet1");
    }
    // Frozen rows and columns from the view settings.
    if let Ok(Some(settings)) = zip.text("settings.xml")
        && let Ok(set) = El::parse(&settings)
    {
        let mut tables: Vec<&El> = Vec::new();
        find_all(&set, &["config-item-map-named"], &mut tables);
        if let Some(t) = tables.into_iter().find(|t| t.attr("name") == Some("Tables")) {
            for e in t.els().filter(|e| e.name == "config-item-map-entry") {
                let item = |k: &str| e.els().find(|i| i.name == "config-item" && i.attr("name") == Some(k)).map(inline_text);
                let Some(sheet) = book.sheets.iter_mut().find(|s| Some(s.name.as_str()) == e.attr("name")) else { continue };
                let frozen = |mode: &str, pos: &str| -> u32 { if item(mode).as_deref() == Some("2") { item(pos).and_then(|v| v.trim().parse().ok()).unwrap_or(0).min(1000) } else { 0 } };
                sheet.frozen = frozen("VerticalSplitMode", "VerticalSplitPosition");
                sheet.frozen_cols = frozen("HorizontalSplitMode", "HorizontalSplitPosition");
            }
        }
    }
    Ok((book, values))
}

/// Elements named `want` below `e`, going into the grouping elements `through`.
fn collect<'a>(e: &'a El, want: &[&str], through: &[&str], out: &mut Vec<&'a El>) {
    for k in e.els() {
        if want.contains(&k.name.as_str()) {
            out.push(k);
        } else if through.contains(&k.name.as_str()) {
            collect(k, want, through, out);
        }
    }
}

/// The editor's style flags for a cell style.
fn cell_style(styles: &Styles, name: &str) -> String {
    let st = styles.resolved("table-cell", Some(name));
    let mut p: Vec<String> = Vec::new();
    for (on, flag) in [(st.b, "b"), (st.i, "i"), (st.u, "u"), (st.s, "s"), (st.wrap, "w"), (st.border, "bd")] {
        if on == Some(true) {
            p.push(flag.into());
        }
    }
    if let Some(a) = st.align.filter(|a| *a != "j" && *a != "l") {
        p.push(format!("a={a}"));
    }
    if let Some(v) = st.anchor {
        p.push(format!("v={}", if v == "ctr" { "m" } else { v }));
    }
    if let Some(fg) = st.fg.filter(|c| !c.is_empty() && c != "000000") {
        p.push(format!("fg={fg}"));
    }
    if let Some(bg) = st.bg.filter(|c| !c.is_empty() && c != "FFFFFF") {
        p.push(format!("bg={bg}"));
    }
    if let Some(f) = st.data_style.as_ref().and_then(|d| styles.formats.get(d)) {
        p.push(format!("nf={f}"));
    }
    p.join(";")
}

/// A format for typed values whose style has none (percentages, currencies, dates).
fn with_type_format(style: String, kind: Option<&str>, currency: Option<&str>) -> String {
    if style.contains("nf=") {
        return style;
    }
    let nf = match kind {
        Some("percentage") => "0%".to_string(),
        Some("currency") => match currency {
            Some("EUR") | None => "#,##0.00 €".to_string(),
            Some("USD") => "$#,##0.00".to_string(),
            Some(c) => format!("#,##0.00 \"{c}\""),
        },
        Some("date") => "dd.mm.yyyy".to_string(),
        Some("time") => "hh:mm".to_string(),
        _ => return style,
    };
    if style.is_empty() { format!("nf={nf}") } else { format!("{style};nf={nf}") }
}

/// What a cell holds as typed into the editor, and its result for formulas.
fn cell_input(cell: &El) -> (String, Option<Value>) {
    let kind = cell.attr("value-type");
    let value = match kind {
        Some("float") | Some("percentage") | Some("currency") => cell.attr("value").and_then(|v| v.parse::<f64>().ok()).map(Value::from),
        Some("date") => cell.attr("date-value").and_then(date_value).map(Value::from),
        Some("time") => cell.attr("time-value").and_then(time_value).map(Value::from),
        Some("boolean") => cell.attr("boolean-value").map(|v| Value::Bool(v == "true")),
        Some("string") => Some(Value::String(cell.attr("string-value").map(str::to_string).unwrap_or_else(|| cell_text(cell)))),
        _ => None,
    };
    if let Some(f) = cell.attr("formula") {
        return (formula(f), value);
    }
    let raw = match (kind, &value) {
        (_, Some(Value::Number(n))) => num_text(n.as_f64().unwrap_or(0.0)),
        (_, Some(Value::Bool(b))) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        (_, Some(Value::String(s))) => s.clone(),
        _ => cell_text(cell),
    };
    // Text that would be read as a number or a formula stays text.
    let raw = if kind == Some("string") && !raw.is_empty() && (raw.starts_with('=') || raw.starts_with('\'') || crate::sheetfile::typed_value(&raw).is_some_and(|v| !v.is_string())) { format!("'{raw}") } else { raw };
    (raw, None)
}

// ------------------------------------------------------------ text documents

const RS: char = '\u{1e}';
const US: char = '\u{1f}';
const OBJ_MARK: char = '\u{fffc}';

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\r', "").replace('\n', "\\n")
}

/// A run's properties in the Word text form.
fn run_props(st: &Style, link: Option<&str>) -> String {
    let mut p: Vec<String> = Vec::new();
    for (on, flag) in [(st.b, "b"), (st.i, "i"), (st.u, "u"), (st.s, "s")] {
        if on == Some(true) {
            p.push(flag.into());
        }
    }
    if let Some(pos) = st.pos.filter(|p| !p.is_empty()) {
        p.push(pos.into());
    }
    if let Some(fg) = st.fg.as_ref().filter(|c| !c.is_empty()) {
        p.push(format!("fg={fg}"));
    }
    if let Some(hl) = st.hl.as_ref().filter(|c| !c.is_empty()) {
        p.push(format!("hl={hl}"));
    }
    if let Some(sz) = st.size.filter(|s| (*s - 11.0).abs() > 0.01 && (*s - 12.0).abs() > 0.01) {
        p.push(format!("sz={}", (sz * 2.0).round() as u32));
    }
    if let Some(f) = st.font.as_ref().filter(|f| !f.is_empty() && !f.contains([';', '='])) {
        p.push(format!("f={f}"));
    }
    if let Some(l) = link.filter(|l| (l.starts_with("http://") || l.starts_with("https://") || l.starts_with("mailto:")) && !l.contains([';', '\t', '\n'])) {
        p.push(format!("h=u:{l}"));
    }
    p.join(";")
}

/// Merge a text style onto what a run inherits.
fn over(base: &Style, top: &Style) -> Style {
    let mut s = base.clone();
    macro_rules! put {
        ($($f:ident),*) => { $( if top.$f.is_some() { s.$f = top.$f.clone(); } )* };
    }
    put!(b, i, u, s, pos, fg, hl, size, font);
    s
}

struct TextOut<'a> {
    styles: &'a Styles,
    lines: Vec<String>,
    next: usize,
    tables: usize,
    /// Pictures and comments too (the editor's own session, not a Word copy).
    rich: bool,
    /// Lines after the paragraphs: `K` comments, `F` footnotes and `T on`;
    /// comment names to their ids.
    comments: Vec<String>,
    names: HashMap<String, String>,
    /// Tracked changes of the file by id: kind (`i`, `d`), author, date and
    /// the deleted text; the insertion the text is in now.
    changes: HashMap<String, Change>,
    inserting: Option<String>,
    /// Footnotes so far.
    notes: usize,
}

/// Fields of odt text kept as fields (`k=fld` objects with `fk` the
/// element and `fa` its attributes, hex-encoded JSON).
pub const FIELDS: [&str; 12] = ["page-number", "page-count", "date", "time", "author-name", "author-initials", "title", "subject", "file-name", "chapter", "initial-creator", "creation-date"];
pub const FIELD_ATTRS: [&str; 8] = ["select-page", "page-adjust", "date-value", "time-value", "fixed", "display", "outline-level", "data-style-name"];

/// A tracked change of an odt file (`text:changed-region`).
struct Change {
    kind: &'static str,
    author: String,
    date: String,
    deleted: String,
    /// Paragraphs the deleted text had (more than one: breaks were deleted too).
    paras: usize,
}

impl Change {
    /// The run marks of the change, as the Word editor keeps tracked changes.
    fn mark(&self, id: &str) -> String {
        let clean = |v: &str| v.replace(['\t', '\n', '\r', RS, US], " ").replace(';', "%3B").replace('=', "%3D");
        let dp = if self.kind == "d" && self.paras > 1 { ";dp=1" } else { "" };
        format!("rv={};rx={};ra={};rd={}{dp}", self.kind, clean(id), clean(&self.author), clean(&self.date))
    }
}

/// The tracked changes of an odt body: regions by id, and whether new
/// changes are recorded.
fn tracked_changes(body: &El) -> (HashMap<String, Change>, bool) {
    let mut out = HashMap::new();
    let Some(tc) = body.child("tracked-changes") else { return (out, false) };
    for r in tc.els().filter(|r| r.name == "changed-region") {
        let Some(id) = r.attr("id") else { continue };
        for c in r.els() {
            let kind = match c.name.as_str() {
                "insertion" => "i",
                "deletion" => "d",
                _ => continue,
            };
            let info = c.child("change-info");
            let field = |n: &str| info.and_then(|i| i.child(n)).map(|e| e.text()).unwrap_or_default();
            let deleted: Vec<String> = c.els().filter(|e| e.name == "p" || e.name == "h").map(|e| e.text()).collect();
            out.insert(id.to_string(), Change { kind, author: field("creator"), date: field("date"), paras: deleted.len(), deleted: deleted.join("\n") });
        }
    }
    (out, tc.attr("track-changes") != Some("false"))
}

/// Where a paragraph sits: list level and kind, table cell.
#[derive(Clone, Default)]
struct Place {
    list: Option<(bool, u32)>,
    cell: Option<(String, u32, u32, u32)>,
}

impl TextOut<'_> {
    fn id(&mut self) -> String {
        self.next += 1;
        format!("o{}", self.next)
    }

    fn block(&mut self, e: &El, place: &Place, list_style: Option<&str>, depth: u32) {
        match e.name.as_str() {
            "p" | "h" => self.para(e, place),
            "list" => {
                let ls = e.attr("style-name").or(list_style);
                for item in e.els().filter(|i| i.name == "list-item" || i.name == "list-header") {
                    for k in item.els() {
                        let numbered = ls.and_then(|n| self.styles.lists.get(n)).and_then(|l| l.get(depth.min(9) as usize).copied()).unwrap_or(false);
                        let mut pl = place.clone();
                        if k.name != "list" {
                            pl.list = Some((numbered, depth.min(8)));
                        }
                        self.block(k, &pl, ls, if k.name == "list" { depth + 1 } else { depth });
                    }
                }
            }
            "table" if place.cell.is_none() => {
                self.tables += 1;
                let tid = format!("ot{}", self.tables);
                let mut rows: Vec<&El> = Vec::new();
                collect(e, &["table-row"], &["table-rows", "table-row-group", "table-header-rows"], &mut rows);
                // Cells merged down: column → (rows still covered, columns spanned).
                let mut down: HashMap<u32, (u32, u32)> = HashMap::new();
                for (r, row) in rows.iter().enumerate().take(500) {
                    let mut c = 0u32;
                    let mut col = 0u32;
                    let mut skip = 0u32;
                    for cell in row.els().filter(|x| x.name == "table-cell" || x.name == "covered-table-cell") {
                        if cell.name == "covered-table-cell" {
                            if skip > 0 {
                                skip -= 1;
                                col += 1;
                                continue;
                            }
                            // Covered from above: a continued cell, as Word keeps it.
                            if let Some((left, span)) = down.get(&col).copied().filter(|d| d.0 > 0) {
                                down.insert(col, (left - 1, span));
                                let pl = Place { list: None, cell: Some((tid.clone(), r as u32, c, span)) };
                                let id = self.id();
                                self.lines.push(format!("P\t{id}\t{}\t{US}", cell_props(&pl, "vm=c")));
                                c += 1;
                                skip = span - 1;
                            }
                            col += 1;
                            continue;
                        }
                        let span = cell.count("number-columns-spanned");
                        let rs = cell.count("number-rows-spanned");
                        if rs > 1 {
                            down.insert(col, (rs - 1, span));
                        }
                        let pl = Place { list: None, cell: Some((tid.clone(), r as u32, c, span)) };
                        let before = self.lines.len();
                        for k in cell.els() {
                            self.block(k, &pl, None, 0);
                        }
                        if self.lines.len() == before {
                            let id = self.id();
                            self.lines.push(format!("P\t{id}\t{}\t{US}", cell_props(&pl, "")));
                        }
                        if rs > 1 {
                            // The first paragraph of the cell starts the merge.
                            if let Some(l) = self.lines.get_mut(before) {
                                let mut f: Vec<String> = l.splitn(4, '\t').map(str::to_string).collect();
                                if f.len() >= 3 {
                                    f[2] = if f[2].is_empty() { "vm=r".into() } else { format!("{};vm=r", f[2]) };
                                    *l = f.join("\t");
                                }
                            }
                        }
                        c += 1;
                        skip = span - 1;
                        col += 1;
                    }
                }
            }
            // A table inside a table cell: its text, paragraph by paragraph.
            "table" => {
                let mut ps: Vec<&El> = Vec::new();
                find_all(e, &["p", "h"], &mut ps);
                for p in ps {
                    self.para(p, place);
                }
            }
            // In the editor's own session a table of contents is a block it
            // remakes from the headings.
            "table-of-content" if self.rich => {
                let mut title: Vec<&El> = Vec::new();
                find_all(e, &["index-title"], &mut title);
                let label = title.first().map(|t| t.text()).unwrap_or_default();
                let id = self.id();
                self.lines.push(format!("B\t{id}\tk=toc\t{}", esc(label.trim())));
            }
            "section" | "index-body" | "table-of-content" | "alphabetical-index" | "illustration-index" | "table-index" | "bibliography" | "user-index" | "object-index" => {
                for k in e.els() {
                    self.block(k, place, list_style, depth);
                }
            }
            _ => {}
        }
    }

    fn para(&mut self, e: &El, place: &Place) {
        let pst = self.styles.resolved("paragraph", e.attr("style-name"));
        let mut props: Vec<String> = Vec::new();
        let heading = if e.name == "h" { e.attr("outline-level").and_then(|v| v.parse::<u32>().ok()).or(pst.outline).or(Some(1)) } else { None };
        let named = pst.display.clone().unwrap_or_default();
        if let Some(h) = heading {
            props.push(format!("s=Heading{}", h.clamp(1, 6)));
        } else if named == "Title" {
            props.push("s=Title".into());
        } else if named == "Quotations" || named == "Quote" {
            props.push("s=Quote".into());
        }
        if let Some(a) = pst.align.filter(|a| *a != "l") {
            props.push(format!("a={a}"));
        }
        if let Some((numbered, level)) = place.list {
            props.push(format!("l={}:{level}", if numbered { "n" } else { "b" }));
        }
        // Spacing set on the paragraph itself (px, as the Word editor keeps it; line height as a factor).
        let own = e.attr("style-name").and_then(|n| self.styles.by.get(&("paragraph".to_string(), n.to_string()))).filter(|s| s.auto);
        if let Some(o) = own {
            if let Some(v) = o.space_before {
                props.push(format!("sb={}", v.round() as i64));
            }
            if let Some(v) = o.space_after {
                props.push(format!("sa={}", v.round() as i64));
            }
            if let Some(v) = o.line.filter(|v| *v > 20.0 && *v < 1000.0) {
                props.push(format!("ls={}", (v / 100.0 * 100.0).round() / 100.0));
            }
        }
        // The break before this paragraph was inserted (an insertion runs on into it).
        if let Some(id) = self.inserting.as_ref().filter(|id| self.changes.contains_key(*id)) {
            props.push(format!("pi={}", id.replace([';', '=', '\t', RS, US], "")));
        }
        let mut runs: Vec<(String, String)> = Vec::new();
        if pst.page_break == Some(true) {
            runs.push(("o=n;k=page".to_string(), OBJ_MARK.to_string()));
        }
        // The paragraph's look (not its font, which the Word file's own styles give).
        let base = Style { b: pst.b, i: pst.i, u: pst.u, s: pst.s, pos: pst.pos, fg: pst.fg.clone(), hl: pst.hl.clone(), ..Default::default() };
        // Headings bring their own look.
        let base = if heading.is_some() { Style::default() } else { base };
        self.runs(e, &base, None, &mut runs);
        // Neighbouring runs that look the same become one.
        let mut merged: Vec<(String, String)> = Vec::new();
        for (p, t) in runs {
            if t.is_empty() {
                continue;
            }
            match merged.last_mut() {
                Some((lp, lt)) if *lp == p && !p.starts_with("o=") => lt.push_str(&t),
                _ => merged.push((p, t)),
            }
        }
        if merged.is_empty() {
            merged.push((String::new(), String::new()));
        }
        // Changes of the file are accepted or rejected, not edited.
        if merged.iter().any(|(p, _)| p.contains(";rx=")) || props.iter().any(|p| p.starts_with("pi=")) {
            props.push("lk=1".into());
        }
        let runs: Vec<String> = merged.iter().map(|(p, t)| format!("{p}{US}{}", esc(t))).collect();
        let id = self.id();
        let props = cell_props(place, &props.join(";"));
        self.lines.push(format!("P\t{id}\t{props}\t{}", runs.join(&RS.to_string())));
    }

    /// A run's marks, with the insertion it is in.
    fn rp(&self, st: &Style, link: Option<&str>) -> String {
        let p = run_props(st, link);
        match self.inserting.as_ref().and_then(|id| self.changes.get(id).map(|c| c.mark(id))) {
            Some(m) if p.is_empty() => m,
            Some(m) => format!("{p};{m}"),
            None => p,
        }
    }

    fn runs(&mut self, e: &El, st: &Style, link: Option<&str>, out: &mut Vec<(String, String)>) {
        for k in &e.kids {
            match k {
                Kid::Text(t) => {
                    // Deleted text stood in a paragraph of its own: its spaces don't count here.
                    let prev = out.iter().rev().find(|(p, _)| !p.contains("rv=d;")).map(|(_, t)| t.as_str());
                    let mut s = String::new();
                    if prev.is_some_and(|p| p.ends_with(' ')) {
                        s.push(' ');
                    }
                    collapse_into(&mut s, t);
                    let s = if prev.is_some_and(|p| p.ends_with(' ')) { s[1..].to_string() } else { s };
                    let s = if out.iter().all(|(p, _)| p.starts_with("o=") || p.contains("rv=d;")) { s.trim_start().to_string() } else { s };
                    out.push((self.rp(st, link), s));
                }
                Kid::El(c) => match c.name.as_str() {
                    "span" => {
                        let top = self.styles.resolved("text", c.attr("style-name"));
                        self.runs(c, &over(st, &top), link, out);
                    }
                    "a" => self.runs(c, st, c.attr("href"), out),
                    "s" => out.push((self.rp(st, link), " ".repeat(c.count("c").min(100) as usize))),
                    "tab" => out.push((self.rp(st, link), "\t".into())),
                    "line-break" => out.push((self.rp(st, link), "\n".into())),
                    f if self.rich && FIELDS.contains(&f) => {
                        let attrs: serde_json::Map<String, Value> = c.attrs.iter().filter(|(k, _)| FIELD_ATTRS.contains(&k.as_str())).map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect();
                        let label = c.text().replace([';', RS, US, '\t', '\n'], " ");
                        let fa = if attrs.is_empty() { String::new() } else { format!(";fa={}", hex::encode(Value::Object(attrs).to_string())) };
                        out.push((format!("o=n;k=fld;c={};fk={f}{fa}", esc(&label)), OBJ_MARK.to_string()));
                    }
                    "change-start" if self.rich => self.inserting = c.attr("change-id").filter(|id| self.changes.get(*id).is_some_and(|ch| ch.kind == "i")).map(str::to_string),
                    "change-end" if self.rich => self.inserting = None,
                    "change" if self.rich => {
                        if let Some((id, ch)) = c.attr("change-id").and_then(|id| self.changes.get_key_value(id)).filter(|(_, ch)| ch.kind == "d" && !ch.deleted.is_empty()) {
                            let p = run_props(st, link);
                            let m = ch.mark(id);
                            out.push((if p.is_empty() { m } else { format!("{p};{m}") }, ch.deleted.clone()));
                        }
                    }
                    "note" if self.rich => {
                        self.notes += 1;
                        // Endnotes keep their kind in the id.
                        let id = format!("{}{}", if c.attr("note-class") == Some("endnote") { "oe" } else { "of" }, self.notes);
                        let body: Vec<String> = c.child("note-body").map(|b| b.els().filter(|e| e.name == "p" || e.name == "h").map(|e| e.text()).collect()).unwrap_or_default();
                        self.comments.push(format!("F\t{id}\t{}", esc(body.join("\n").trim())));
                        out.push((format!("o=n;k=fn;fn={id}"), OBJ_MARK.to_string()));
                    }
                    "frame" if self.rich => {
                        if let Some(o) = picture_object(c) {
                            out.push((o, OBJ_MARK.to_string()));
                        }
                    }
                    "annotation" if self.rich => {
                        let id = format!("a{}", self.comments.len() + 1);
                        let (mut author, mut date, mut text) = (String::new(), String::new(), Vec::new());
                        for k in c.els() {
                            match k.name.as_str() {
                                "creator" => author = k.text(),
                                "date" => date = k.text(),
                                "p" | "h" => text.push(k.text()),
                                _ => {}
                            }
                        }
                        let parent = c.attr("parent-name").and_then(|n| self.names.get(n)).cloned().unwrap_or_default();
                        let done = c.attr("resolved") == Some("true");
                        let field = |v: &str| v.replace(['\t', '\n', '\r'], " ");
                        self.comments.push(format!("K\t{id}\t{}\t{}\t{}\t{}\t{}", field(&author), field(&date), parent, if done { "1" } else { "" }, esc(&text.join("\n"))));
                        match c.attr("name") {
                            // A range: the end marks where it stops.
                            Some(n) if parent.is_empty() => {
                                self.names.insert(n.to_string(), id.clone());
                                out.push((format!("o=n;k=cs;c={id}"), OBJ_MARK.to_string()));
                            }
                            Some(n) => {
                                self.names.insert(n.to_string(), id.clone());
                            }
                            // A comment on a point: an empty range, as the editor shows comments.
                            None if parent.is_empty() => {
                                for k in ["cs", "ce", "cr"] {
                                    out.push((format!("o=n;k={k};c={id}"), OBJ_MARK.to_string()));
                                }
                            }
                            None => {}
                        }
                    }
                    "annotation-end" if self.rich => {
                        if let Some(id) = c.attr("name").and_then(|n| self.names.get(n)).cloned() {
                            out.push((format!("o=n;k=ce;c={id}"), OBJ_MARK.to_string()));
                            out.push((format!("o=n;k=cr;c={id}"), OBJ_MARK.to_string()));
                        }
                    }
                    "note" | "annotation" | "annotation-end" | "bookmark" | "bookmark-start" | "bookmark-end" | "reference-mark" | "reference-mark-start" | "reference-mark-end" | "soft-page-break" | "frame" | "change-start" | "change-end" | "change" => {}
                    _ => self.runs(c, st, link, out),
                },
            }
        }
    }
}

/// The drawing-page properties of a page's own style.
fn page_props<'a>(doc: &'a El, page: &El) -> Option<&'a El> {
    let name = page.attr("style-name")?;
    let mut st: Vec<&El> = Vec::new();
    find_all(doc, &["style"], &mut st);
    st.into_iter().find(|s| s.attr("name") == Some(name) && s.attr("family") == Some("drawing-page")).and_then(|s| s.child("drawing-page-properties"))
}

/// Slide transitions as ODF writes them (`smil:type`, `smil:subtype`) and
/// the editor's names.
pub const TRANSITIONS: [(&str, &str, &str); 7] = [
    ("fade", "fade", "crossfade"),
    ("push", "pushWipe", "fromRight"),
    ("wipe", "barWipe", "leftToRight"),
    ("cover", "slideWipe", "fromRight"),
    ("split", "barnDoorWipe", "vertical"),
    ("zoom", "zoom", "rotateIn"),
    ("dissolve", "dissolve", "default"),
];

/// A page's transition as the editor names it (`None`: none, or one it
/// doesn't know, see `transition_known`).
fn page_transition(doc: &El, page: &El) -> Option<String> {
    let p = page_props(doc, page)?;
    let t = p.attr("type")?;
    Some(TRANSITIONS.iter().find(|(_, ty, _)| *ty == t).map(|(k, _, _)| k.to_string()).unwrap_or_else(|| "fade".into()))
}

/// Effects of the slide editor and the presets LibreOffice names them by.
pub const EFFECTS: [(&str, &str, &str); 11] = [
    ("appear", "entrance", "ooo-entrance-appear"),
    ("fade", "entrance", "ooo-entrance-fade-in"),
    ("fly", "entrance", "ooo-entrance-fly-in"),
    ("wipe", "entrance", "ooo-entrance-wipe"),
    ("zoom", "entrance", "ooo-entrance-zoom"),
    ("float", "entrance", "ooo-entrance-ascend"),
    ("pulse", "emphasis", "ooo-emphasis-grow-and-shrink"),
    ("spin", "emphasis", "ooo-emphasis-spin"),
    ("out", "exit", "ooo-exit-fade-out"),
    ("vanish", "exit", "ooo-exit-disappear"),
    ("path", "motion-path", "ooo-motionpath-user"),
];

/// The effects of a page in order: target drawing id, kind (motion paths
/// `path:<ms>:<path>`) and start (`""` on a click, `with`, `after`).
/// `None` when the page has animations the editor can't hold (other
/// presets, sounds, text by letters, interactive sequences).
fn page_effects(page: &El) -> Option<Vec<(String, String, String)>> {
    let Some(root) = page.els().find(|e| e.name == "par" && e.attr("node-type") == Some("timing-root")) else { return Some(Vec::new()) };
    let mut out = Vec::new();
    fn walk(n: &El, out: &mut Vec<(String, String, String)>) -> bool {
        for k in n.els() {
            match k.name.as_str() {
                "par" | "seq" if k.attr("preset-class").is_some() => {
                    let class = k.attr("preset-class").unwrap_or("");
                    let preset = k.attr("preset-id").unwrap_or("");
                    let Some((kind, _, _)) = EFFECTS.iter().find(|(_, c, p)| *c == class && (*p == preset || class == "motion-path")) else { return false };
                    let w = match k.attr("node-type") {
                        Some("on-click") => "",
                        Some("with-previous") => "with",
                        Some("after-previous") => "after",
                        _ => return false,
                    };
                    let mut targets: Vec<&El> = Vec::new();
                    find_all(k, &["set", "animate", "animateTransform", "transitionFilter", "animateMotion", "animateColor"], &mut targets);
                    let mut bad: Vec<&El> = Vec::new();
                    find_all(k, &["iterate", "audio", "command"], &mut bad);
                    let Some(t) = targets.first().and_then(|t| t.attr("targetElement")) else { return false };
                    if !bad.is_empty() || targets.iter().any(|x| x.attr("targetElement") != Some(t)) {
                        return false;
                    }
                    let kind = if *kind == "path" {
                        let m = targets.iter().find(|x| x.name == "animateMotion");
                        let path = m.and_then(|m| m.attr("path")).unwrap_or("");
                        let dur = m.and_then(|m| m.attr("dur")).and_then(|d| d.trim_end_matches('s').parse::<f64>().ok()).unwrap_or(2.0);
                        let clean: String = path.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '+')).take(2000).collect();
                        format!("path:{}:{clean}", (dur * 1000.0).round().clamp(100.0, 20_000.0) as u32)
                    } else {
                        kind.to_string()
                    };
                    out.push((t.to_string(), kind, w.to_string()));
                }
                "par" | "seq" => {
                    if k.attr("node-type").is_some_and(|t| t == "interactive-sequence") || !walk(k, out) {
                        return false;
                    }
                }
                "iterate" | "audio" | "command" => return false,
                _ => {}
            }
        }
        true
    }
    walk(root, &mut out).then_some(out)
}

/// Whether the slide editor holds an odp file's animations and transitions:
/// only its effects (see `EFFECTS`), on whole drawings, and transitions it
/// knows, without automatic advance.
pub fn odp_motion_kept(data: &[u8]) -> bool {
    let Ok(zip) = Archive::open(data) else { return false };
    let Ok((content, _)) = parts(&zip) else { return false };
    let Some(doc) = content.find("document-content") else { return false };
    let Some(body) = office_body(doc, "presentation") else { return false };
    body.els().filter(|p| p.name == "page").all(|page| {
        let trans_ok = page_props(doc, page).is_none_or(|p| {
            p.attr("transition-type").is_none_or(|t| t == "manual") && p.attr("type").is_none_or(|t| TRANSITIONS.iter().any(|(_, ty, _)| *ty == t))
        });
        trans_ok && page_effects(page).is_some()
    })
}

/// The slide editor's effects of an odp file's slides: per slide, the
/// index of the element (in the order the slide's elements are made) with
/// kind and start.
pub fn odp_effects(data: &[u8]) -> Result<Vec<Vec<(usize, String, String)>>> {
    let zip = Archive::open(data)?;
    let (content, styles_part) = parts(&zip)?;
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let mut roots: Vec<&El> = Vec::new();
    if let Some(s) = styles_part.as_ref().and_then(|s| s.find("document-styles")) {
        roots.push(s);
    }
    roots.push(doc);
    let styles = Styles::read(&roots);
    let body = office_body(doc, "presentation").ok_or_else(|| anyhow!("not a presentation"))?;
    let mut out = Vec::new();
    for page in body.els().filter(|p| p.name == "page") {
        let mut deck = Deck { styles: &styles, zip: &zip, elems: Vec::new(), ids: Vec::new(), pictures: Vec::new(), next: 0 };
        for e in page.els() {
            deck.drawing("p", e);
        }
        let n = deck.elems.len();
        let effects = page_effects(page).unwrap_or_default();
        out.push(effects.into_iter().filter_map(|(t, k, w)| deck.ids.iter().find(|(id, _)| *id == t).map(|(_, i)| *i).filter(|i| *i < n).map(|i| (i, k, w))).collect());
    }
    Ok(out)
}

/// An OpenDocument chart (an embedded object's content) as the editor's
/// chart: kind, title, categories and series from its own data table.
pub fn odf_chart(xml: &str) -> Option<Value> {
    let doc = El::parse(xml).ok()?;
    let chart = doc.find("chart").filter(|c| c.name == "chart").and_then(|c| c.child("chart")).or_else(|| doc.find("chart").filter(|c| c.attr("class").is_some()))?;
    let styles = Styles::read(&[doc.find("document-content").unwrap_or(&doc)]);
    let class = chart.attr("class").unwrap_or("chart:bar");
    let plot = chart.child("plot-area");
    // Horizontal bars and stacking live in the plot area's style.
    let mut pstyle: Vec<&El> = Vec::new();
    find_all(&doc, &["style"], &mut pstyle);
    let plot_props = plot.and_then(|p| p.attr("style-name")).and_then(|n| pstyle.iter().find(|s| s.attr("name") == Some(n))).and_then(|s| s.child("chart-properties"));
    let vertical = plot_props.is_some_and(|c| c.attr("vertical") == Some("true"));
    let stacked = plot_props.is_some_and(|c| c.attr("stacked") == Some("true") || c.attr("percentage") == Some("true"));
    let kind = match class.trim_start_matches("chart:") {
        "bar" if vertical => "bar",
        "bar" => "col",
        "line" => "line",
        "area" => "area",
        "circle" => "pie",
        "ring" => "doughnut",
        "scatter" => "scatter",
        _ => return None,
    };
    let title = chart.child("title").map(|t| t.text()).unwrap_or_default();
    // The data: header row (series names), then a category and the values per row.
    let table = chart.find("table")?;
    let mut rows: Vec<&El> = Vec::new();
    find_all(table, &["table-row"], &mut rows);
    let cells = |r: &El| -> Vec<(String, Option<f64>)> {
        let mut out = Vec::new();
        for c in r.els().filter(|c| c.name == "table-cell" || c.name == "covered-table-cell") {
            let n = c.count("number-columns-repeated").min(100);
            let v = c.attr("value").and_then(|v| v.parse::<f64>().ok());
            for _ in 0..n {
                out.push((c.text(), v));
            }
        }
        out
    };
    let head = rows.first().map(|r| cells(r)).unwrap_or_default();
    let mut cats = Vec::new();
    let mut cols: Vec<Vec<f64>> = vec![Vec::new(); head.len().saturating_sub(1)];
    for r in rows.iter().skip(1).take(1000) {
        let cs = cells(r);
        cats.push(cs.first().map(|c| c.0.clone()).unwrap_or_default());
        for (k, col) in cols.iter_mut().enumerate() {
            col.push(cs.get(k + 1).and_then(|c| c.1.or_else(|| c.0.trim().replace(',', ".").parse().ok())).unwrap_or(0.0));
        }
    }
    // Series colours from their styles.
    let series_styles: Vec<Option<String>> = plot.map(|p| p.els().filter(|e| e.name == "series").map(|e| e.attr("style-name").map(|n| styles.resolved("chart", Some(n))).and_then(|st| st.fill.filter(|f| f != "none")).map(|c| hex(&c))).collect()).unwrap_or_default();
    let series: Vec<Value> = cols
        .into_iter()
        .enumerate()
        .map(|(k, vals)| {
            let mut sv = serde_json::json!({ "name": head.get(k + 1).map(|h| h.0.clone()).unwrap_or_default(), "vals": vals });
            if let Some(Some(c)) = series_styles.get(k) {
                sv["color"] = Value::from(c.clone());
            }
            sv
        })
        .collect();
    if series.is_empty() {
        return None;
    }
    let mut out = serde_json::json!({ "kind": kind, "cats": cats, "series": series });
    if !title.trim().is_empty() {
        out["title"] = Value::from(title.trim());
    }
    if stacked {
        out["stacked"] = Value::from(true);
    }
    Some(out)
}

/// The document's body of a kind (`office:body/office:text` and the like);
/// not just any element of that name, as data styles have `number:text`.
fn office_body<'a>(doc: &'a El, kind: &str) -> Option<&'a El> {
    doc.find("body").and_then(|b| b.child(kind))
}

fn find_all<'a>(e: &'a El, names: &[&str], out: &mut Vec<&'a El>) {
    for k in e.els() {
        if names.contains(&k.name.as_str()) {
            out.push(k);
        } else {
            find_all(k, names, out);
        }
    }
}

/// A picture in the text (`draw:frame` with an image from `Pictures/`, kept
/// with the text) as the Word editor's picture object.
fn picture_object(frame: &El) -> Option<String> {
    if matches!(frame.attr("anchor-type"), Some("page") | Some("frame")) {
        return None;
    }
    let img = frame.child("image")?;
    let href = img.attr("href")?;
    if !href.starts_with("Pictures/") || href.contains("..") || href.contains([';', '=']) {
        return None;
    }
    let w = frame.attr("width").and_then(px).unwrap_or(96.0).round().max(1.0);
    let h = frame.attr("height").and_then(px).unwrap_or(96.0).round().max(1.0);
    Some(format!("o=n;k=img;src={href};w={w};hh={h}"))
}

/// Paragraph properties with the table cell added.
fn cell_props(place: &Place, props: &str) -> String {
    let mut p: Vec<String> = props.split(';').filter(|s| !s.is_empty()).map(str::to_string).collect();
    if let Some((tid, r, c, span)) = &place.cell {
        p.push(format!("t={tid}:{r}:{c}"));
        if *span > 1 {
            p.push(format!("cs={span}"));
        }
    }
    p.join(";")
}

/// The Word text form (see `docxfile`) of a text document (odt).
pub fn odt_text(data: &[u8]) -> Result<String> {
    Ok(odt_text_with(data, false)?.0)
}

/// The paragraphs, and with `rich` pictures (as `k=img` objects with
/// `src=Pictures/…`) and comments (`K` lines, marked with `cs`/`ce`/`cr`
/// objects).
fn odt_text_with(data: &[u8], rich: bool) -> Result<(String, Vec<String>)> {
    let zip = Archive::open(data)?;
    let (content, styles_part) = parts(&zip)?;
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let mut roots: Vec<&El> = Vec::new();
    if let Some(s) = styles_part.as_ref().and_then(|s| s.find("document-styles")) {
        roots.push(s);
    }
    roots.push(doc);
    let styles = Styles::read(&roots);
    let body = office_body(doc, "text").ok_or_else(|| anyhow!("not a text document"))?;
    let (changes, tracking) = if rich { tracked_changes(body) } else { (HashMap::new(), false) };
    let mut out = TextOut { styles: &styles, lines: Vec::new(), next: 0, tables: 0, rich, comments: Vec::new(), names: HashMap::new(), changes, inserting: None, notes: 0 };
    if tracking {
        out.comments.push("T\ton".into());
    }
    for e in body.els() {
        out.block(e, &Place::default(), None, 0);
    }
    if out.lines.is_empty() {
        out.lines.push(format!("P\to1\t\t{US}"));
    }
    Ok((out.lines.join("\n"), out.comments))
}

/// Whether the footnotes and tracked changes of an odt document are ones the
/// Word editor holds: footnotes and endnotes of one plain paragraph, text
/// inserted or deleted within a paragraph (no format changes, no paragraphs
/// inserted, joined or deleted).
fn notes_and_changes_kept(doc: &El) -> bool {
    let plain = |p: &El| {
        fn ok(e: &El) -> bool {
            e.els().all(|k| matches!(k.name.as_str(), "span" | "s" | "tab" | "line-break" | "soft-page-break") && ok(k))
        }
        ok(p)
    };
    let mut notes: Vec<&El> = Vec::new();
    find_all(doc, &["note"], &mut notes);
    for n in &notes {
        let body: Vec<&El> = n.child("note-body").map(|b| b.els().collect()).unwrap_or_default();
        if body.len() > 1 || body.iter().any(|p| p.name != "p" || !plain(p)) {
            return false;
        }
    }
    let Some(text) = office_body(doc, "text") else { return true };
    let Some(tc) = text.child("tracked-changes") else {
        // Marks without their changes.
        let mut marks: Vec<&El> = Vec::new();
        find_all(doc, &["change-start", "change-end", "change"], &mut marks);
        return marks.is_empty();
    };
    let mut inserted: Vec<&str> = Vec::new();
    for r in tc.els() {
        let kids: Vec<&El> = r.els().collect();
        let [c] = kids.as_slice() else { return false };
        let content: Vec<&El> = c.els().filter(|e| e.name != "change-info").collect();
        match c.name.as_str() {
            "insertion" if content.is_empty() => inserted.extend(r.attr("id")),
            "deletion" if content.len() <= 200 && content.iter().all(|p| (p.name == "p" || p.name == "h") && plain(p)) => {}
            _ => return false,
        }
    }
    // Each insertion starts once and ends once (also in a later paragraph).
    fn marks<'a>(e: &'a El, starts: &mut Vec<&'a str>, ends: &mut Vec<&'a str>) {
        for k in e.els() {
            match k.name.as_str() {
                "change-start" => starts.extend(k.attr("change-id")),
                "change-end" => ends.extend(k.attr("change-id")),
                "note" | "annotation" => {}
                _ => marks(k, starts, ends),
            }
        }
    }
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    marks(text, &mut starts, &mut ends);
    starts.sort_unstable();
    ends.sort_unstable();
    let mut unique = starts.clone();
    unique.dedup();
    starts == ends && unique.len() == starts.len() && starts.iter().all(|s| inserted.contains(s)) && starts.len() == inserted.len()
}

/// Whether the Word editor can hold everything of an odt file, so it is
/// edited as itself (see `odtwrite`).
pub fn odt_keeps(data: &[u8]) -> bool {
    let Ok(zip) = Archive::open(data) else { return false };
    if zip.names().any(|n| n.starts_with("Object ") || n.starts_with("ObjectReplacements/")) {
        return false;
    }
    let (Ok(Some(content)), styles) = (zip.text("content.xml"), zip.text("styles.xml").ok().flatten().unwrap_or_default()) else { return false };
    const LOST: [&str; 10] = ["<text:section ", "<text:alphabetical-index", "<text:illustration-index", "<text:bibliography", "<text:user-field", "<text:variable", "<text:sequence ", "<form:form", "<office:forms><", "<text:bookmark-ref"];
    if !content.contains("<office:text") || LOST.iter().any(|t| content.contains(t)) {
        return false;
    }
    // Headers and footers with more than plain text and page numbers.
    for part in ["<style:header>", "<style:footer>", "<style:header-left", "<style:footer-left", "<style:header-first", "<style:footer-first"] {
        if let Some(p) = styles.find(part) {
            let end = styles[p..].find("</style:").map(|e| p + e).unwrap_or(styles.len());
            let inner = &styles[p..end];
            if part.contains("-left") || part.contains("-first") || ["<draw:", "<table:", "<text:list"].iter().any(|t| inner.contains(t)) {
                return false;
            }
        }
    }
    // Tables inside tables and more than one page style become something else.
    let Ok(doc) = El::parse(&content) else { return false };
    // Drawings: only pictures in the text, which the editor shows and keeps.
    let mut drawn: Vec<&El> = Vec::new();
    find_all(&doc, &["frame", "custom-shape", "rect", "line", "ellipse", "circle", "polygon", "polyline", "path", "connector", "g", "control", "object", "object-ole", "text-box", "measure", "caption", "regular-polygon"], &mut drawn);
    if drawn.iter().any(|d| d.name != "frame" || picture_object(d).is_none() || d.els().count() != 1) {
        return false;
    }
    if !notes_and_changes_kept(&doc) {
        return false;
    }
    let mut cells: Vec<&El> = Vec::new();
    find_all(&doc, &["table-cell"], &mut cells);
    let mut inner: Vec<&El> = Vec::new();
    !cells.iter().any(|c| {
        inner.clear();
        find_all(c, &["table"], &mut inner);
        !inner.is_empty()
    })
}

/// Header or footer text of an odt file, with `{PAGE}`/`{NUMPAGES}`.
fn odt_header(e: &El) -> String {
    fn walk(e: &El, out: &mut String) {
        for k in &e.kids {
            match k {
                Kid::Text(t) => out.push_str(t),
                Kid::El(c) => match c.name.as_str() {
                    "page-number" => out.push_str("{PAGE}"),
                    "page-count" => out.push_str("{NUMPAGES}"),
                    "tab" => out.push('\t'),
                    "s" => out.push_str(&" ".repeat(c.count("c").min(100) as usize)),
                    "line-break" => out.push('\n'),
                    _ => walk(c, out),
                },
            }
        }
    }
    e.els().filter(|p| p.name == "p" || p.name == "h").map(|p| {
        let mut s = String::new();
        walk(p, &mut s);
        s
    }).collect::<Vec<_>>().join("\n")
}

/// The Word editor's text form of an odt file edited as itself: the empty
/// document's styles, the file's page, header and footer, and its paragraphs.
pub fn odt_session_text(data: &[u8]) -> Result<String> {
    let (paras, comments) = odt_text_with(data, true)?;
    let base = crate::docxfile::read_docx(&crate::docxfile::empty_docx())?;
    let zip = Archive::open(data)?;
    let styles = zip.text("styles.xml")?.map(|s| El::parse(&s)).transpose()?;
    // The page of the first master page.
    let mut page: Option<String> = None;
    let (mut header, mut footer) = (String::new(), String::new());
    if let Some(ss) = styles.as_ref() {
        let mut masters: Vec<&El> = Vec::new();
        find_all(ss, &["master-page"], &mut masters);
        if let Some(m) = masters.first() {
            if let Some(h) = m.child("header") {
                header = odt_header(h);
            }
            if let Some(f) = m.child("footer") {
                footer = odt_header(f);
            }
            let mut layouts: Vec<&El> = Vec::new();
            find_all(ss, &["page-layout"], &mut layouts);
            if let Some(pl) = layouts.iter().find(|l| l.attr("name") == m.attr("page-layout-name")).and_then(|l| l.child("page-layout-properties")) {
                let tw = |k: &str, d: f64| pl.attr(k).and_then(px).map(|v| (v * 15.0).round()).unwrap_or(d);
                let cols = pl.child("columns").map(|c| c.count("column-count")).unwrap_or(1).clamp(1, 3);
                page = Some(format!(
                    "G\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{cols}",
                    tw("page-width", 11906.0),
                    tw("margin-left", 1417.0),
                    tw("margin-right", 1417.0),
                    tw("page-height", 16838.0),
                    tw("margin-top", 1417.0),
                    tw("margin-bottom", 1134.0),
                    if pl.attr("print-orientation") == Some("landscape") { "l" } else { "" }
                ));
            }
        }
    }
    let mut text: Vec<String> = Vec::new();
    for l in base.lines().filter(|l| !l.starts_with("P\t")) {
        if l.starts_with("G\t") {
            text.push(page.clone().unwrap_or_else(|| l.to_string()));
        } else if l.starts_with("R\th\t") {
            text.push(format!("R\th\t{}\te", esc(&header)));
        } else if l.starts_with("R\tf\t") {
            text.push(format!("R\tf\t{}\te", esc(&footer)));
        } else {
            text.push(l.to_string());
        }
    }
    text.push(paras);
    text.extend(comments);
    Ok(text.join("\n") + "\n")
}

/// A text document (odt) as a new Word file.
pub fn odt_to_docx(data: &[u8]) -> Result<Vec<u8>> {
    let paras = odt_text(data)?;
    let empty = crate::docxfile::empty_docx();
    let base = crate::docxfile::read_docx(&empty)?;
    // The empty document's settings (page, styles) with these paragraphs.
    let mut text: Vec<String> = base.lines().filter(|l| !l.starts_with("P\t")).map(str::to_string).collect();
    text.push(paras);
    crate::docxfile::write_onto(&empty, &text.join("\n"))
}

/// The paragraph lines of a text form without their ids, in order.
#[cfg(test)]
fn paragraphs(text: &str) -> Vec<String> {
    text.lines().filter_map(|l| l.strip_prefix("P\t")).filter_map(|l| l.split_once('\t')).map(|(_, rest)| rest.to_string()).collect()
}

// ------------------------------------------------------------ presentations

/// Slide units: ODF lengths (px at 96 per inch) in points.
fn pts(len: Option<&str>) -> f64 {
    len.and_then(px).map(|v| (v * 0.75 * 100.0).round() / 100.0).unwrap_or(0.0)
}

fn hex(c: &str) -> String {
    if c == "none" { c.to_string() } else { format!("#{}", c.to_ascii_lowercase()) }
}

/// The preset shape an ODF custom shape or drawing element is closest to.
fn preset(kind: &str) -> &'static str {
    match kind {
        "ellipse" | "circle" | "ring" => "ellipse",
        "round-rectangle" | "round-square" => "roundRect",
        "isosceles-triangle" => "triangle",
        "right-triangle" => "rtTriangle",
        "diamond" => "diamond",
        "pentagon" => "pentagon",
        "hexagon" => "hexagon",
        "right-arrow" => "rightArrow",
        "left-arrow" => "leftArrow",
        "up-arrow" => "upArrow",
        "down-arrow" => "downArrow",
        "star5" => "star5",
        "chevron" => "chevron",
        "pentagon-right" => "homePlate",
        "parallelogram" => "parallelogram",
        "trapezoid" => "trapezoid",
        "cross" => "plus",
        "cloud" => "cloud",
        "heart" => "heart",
        _ => "rect",
    }
}

struct Deck<'a> {
    styles: &'a Styles,
    zip: &'a Archive<'a>,
    elems: Vec<Value>,
    /// Drawings with an id (`draw:id`/`xml:id`): the id and the index of the
    /// first element made from them, for the slide's animations.
    ids: Vec<(String, usize)>,
    /// Pictures taken along: upload name → bytes.
    pictures: Vec<(String, Vec<u8>)>,
    next: usize,
}

impl Deck<'_> {
    /// The look of a drawing: its presentation style when it has one, else its graphic style.
    fn look(&self, e: &El) -> Style {
        let name = e.attr("style-name");
        let has = |f: &str| name.is_some_and(|n| self.styles.by.contains_key(&(f.to_string(), n.to_string())));
        if has("presentation") {
            self.styles.resolved("presentation", name)
        } else {
            self.styles.resolved("graphic", name)
        }
    }

    fn run(&self, base: &Style, t: String) -> Value {
        let mut r = serde_json::Map::new();
        r.insert("t".into(), Value::from(t));
        for (on, k) in [(base.b, "b"), (base.i, "i"), (base.u, "u"), (base.s, "s")] {
            if on == Some(true) {
                r.insert(k.into(), Value::from(true));
            }
        }
        if let Some(sz) = base.size {
            r.insert("sz".into(), Value::from(sz));
        }
        if let Some(c) = base.fg.as_ref().filter(|c| !c.is_empty()) {
            r.insert("c".into(), Value::from(hex(c)));
        }
        if let Some(f) = base.font.as_ref().filter(|f| !f.is_empty()) {
            r.insert("f".into(), Value::from(f.clone()));
        }
        Value::Object(r)
    }

    /// The runs of a paragraph, spans keeping their own look.
    fn runs(&self, e: &El, base: &Style, out: &mut Vec<Value>) {
        let mut text = String::new();
        let flush = |text: &mut String, out: &mut Vec<Value>| {
            if !text.is_empty() {
                out.push(self.run(base, std::mem::take(text)));
            }
        };
        for k in &e.kids {
            match k {
                Kid::Text(t) => collapse_into(&mut text, t),
                Kid::El(c) => match c.name.as_str() {
                    "s" => text.push_str(&" ".repeat(c.count("c").min(100) as usize)),
                    "tab" => text.push('\t'),
                    "line-break" => {
                        flush(&mut text, out);
                        out.push(self.run(base, "\n".into()));
                    }
                    "span" | "a" => {
                        flush(&mut text, out);
                        let st = over(base, &self.styles.resolved("text", c.attr("style-name")));
                        self.runs(c, &st, out);
                    }
                    "annotation" | "note" | "bookmark-start" | "bookmark-end" | "bookmark" => {}
                    _ => text.push_str(&inline_text(c)),
                },
            }
        }
        flush(&mut text, out);
    }

    /// Paragraphs of a text box (lists become bulleted paragraphs with levels).
    fn paras(&self, e: &El, base: &Style, list: Option<(bool, u8)>, out: &mut Vec<Value>) {
        for c in e.els() {
            match c.name.as_str() {
                "p" | "h" => {
                    let ps = self.styles.resolved("paragraph", c.attr("style-name"));
                    let st = over(base, &ps);
                    let mut runs = Vec::new();
                    self.runs(c, &st, &mut runs);
                    let mut p = serde_json::Map::new();
                    // The paragraph's own alignment, else the frame's (titles are centred by their presentation style).
                    if let Some(a) = ps.align.or(base.align).filter(|a| *a != "l") {
                        p.insert("a".into(), Value::from(a));
                    }
                    if let Some((num, lvl)) = list {
                        if lvl > 0 {
                            p.insert("lvl".into(), Value::from(lvl));
                        }
                        p.insert("bu".into(), Value::from(if num { "1." } else { "•" }));
                    }
                    p.insert("runs".into(), Value::Array(runs));
                    out.push(Value::Object(p));
                }
                "list" => {
                    let numbered = c.attr("style-name").and_then(|n| self.styles.lists.get(n)).and_then(|l| l.get(list.map_or(0, |l| l.1 as usize + 1).min(9)).copied());
                    let lvl = list.map_or(0, |l| (l.1 + 1).min(8));
                    let lvl = if list.is_none() { 0 } else { lvl };
                    for item in c.els().filter(|i| i.name == "list-item" || i.name == "list-header") {
                        self.paras(item, base, Some((numbered.unwrap_or(list.is_some_and(|l| l.0)), lvl)), out);
                    }
                }
                _ => {}
            }
        }
    }

    fn id(&mut self) -> String {
        self.next += 1;
        format!("d{}", self.next)
    }

    fn def(look: &Style) -> Value {
        let sz = look.size.unwrap_or(18.0);
        serde_json::json!({ "sz": [sz, sz, sz, sz, sz], "a": ["l", "l", "l", "l", "l"], "bu": ["", "", "", "", ""], "c": "#000000", "f": look.font.clone().unwrap_or_else(|| "Calibri".into()), "anchor": look.anchor.unwrap_or("t"), "ins": [7.2, 3.6, 7.2, 3.6] })
    }

    /// One drawing of a page (groups are flattened).
    fn drawing(&mut self, slide: &str, e: &El) {
        let (mut x, mut y, w, h) = (pts(e.attr("x")), pts(e.attr("y")), pts(e.attr("width")), pts(e.attr("height")));
        // Turned: "rotate (r) translate (x y)" about the origin; back to a box turned about its centre.
        let mut rot = 0.0;
        if let Some((r, tx, ty)) = e.attr("transform").and_then(parse_transform) {
            let (hw, hh) = (w / 2.0, h / 2.0);
            let cx = tx + hw * r.cos() + hh * r.sin();
            let cy = ty - hw * r.sin() + hh * r.cos();
            x = cx - hw;
            y = cy - hh;
            rot = ((-r.to_degrees()).rem_euclid(360.0) * 100.0).round() / 100.0;
        }
        if let Some(id) = e.attr("id") {
            self.ids.push((id.to_string(), self.elems.len()));
        }
        let look = self.look(e);
        let fill = |d: &str| look.fill.as_deref().map(hex).unwrap_or_else(|| d.to_string());
        let line = |d: &str| look.stroke.as_deref().map(hex).unwrap_or_else(|| d.to_string());
        let lw = look.stroke_w.map(|v| (v * 0.75).max(0.25));
        let before = self.elems.len();
        self.shape(slide, e, (x, y, w, h), &look, lw, &fill, &line);
        if rot != 0.0 && self.elems.len() == before + 1 {
            self.elems[before]["rot"] = Value::from(rot);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn shape(&mut self, slide: &str, e: &El, (x, y, w, h): (f64, f64, f64, f64), look: &Style, lw: Option<f64>, fill: &dyn Fn(&str) -> String, line: &dyn Fn(&str) -> String) {
        let look = look.clone();
        match e.name.as_str() {
            "g" => {
                for c in e.els() {
                    self.drawing(slide, c);
                }
            }
            "frame" => {
                if e.attr("placeholder") == Some("true") {
                    return;
                }
                if let Some(tb) = e.child("table") {
                    self.table(slide, e, tb, (x, y, w, h));
                } else if let Some(chart) = e.child("object").and_then(|o| o.attr("href")).and_then(|h| self.zip.text(&format!("{}/content.xml", h.trim_start_matches("./").trim_end_matches('/'))).ok().flatten()).and_then(|x| odf_chart(&x)) {
                    // A chart: its kind and data, as the editor's charts have them.
                    let id = self.id();
                    self.elems.push(serde_json::json!({ "id": id, "s": slide, "k": "obj", "what": "chart", "x": x, "y": y, "w": w, "h": h, "chart": chart }));
                } else if let Some(img) = e.child("image") {
                    let Some(href) = img.attr("href").filter(|h| !h.contains("://") && !h.starts_with('/')) else { return };
                    let Ok(Some(bytes)) = self.zip.read(href.trim_start_matches("./")) else { return };
                    let ext = match bytes.get(..4) {
                        Some([0x89, b'P', b'N', b'G']) => "png",
                        Some([0xff, 0xd8, ..]) => "jpeg",
                        Some([b'G', b'I', b'F', _]) => "gif",
                        _ => return,
                    };
                    let name = format!("odp{}.{ext}", self.pictures.len() + 1);
                    self.pictures.push((name.clone(), bytes));
                    let id = self.id();
                    self.elems.push(serde_json::json!({ "id": id, "s": slide, "k": "pic", "x": x, "y": y, "w": w, "h": h, "src": format!("upload:{name}") }));
                } else if let Some(text) = e.child("text-box") {
                    let mut paras = Vec::new();
                    let outline = e.attr("class").is_some_and(|c| c == "outline" || c == "subtitle");
                    self.paras(text, &look, None, &mut paras);
                    if outline {
                        // Outline boxes are bulleted in presentations.
                        for p in paras.iter_mut().filter_map(Value::as_object_mut) {
                            p.entry("bu").or_insert(Value::from(if e.attr("class") == Some("subtitle") { "" } else { "•" }));
                        }
                    }
                    let id = self.id();
                    self.elems.push(serde_json::json!({ "id": id, "s": slide, "k": "sp", "geom": "rect", "fill": fill("none"), "line": line("none"), "x": x, "y": y, "w": w, "h": h, "paras": paras, "def": Self::def(&look) }));
                }
            }
            "custom-shape" | "rect" | "ellipse" | "circle" => {
                let kind = match e.name.as_str() {
                    "custom-shape" => preset(e.child("enhanced-geometry").and_then(|g| g.attr("type")).unwrap_or("rectangle")),
                    "rect" if e.attr("corner-radius").is_some() => "roundRect",
                    "rect" => "rect",
                    _ => "ellipse",
                };
                let mut paras = Vec::new();
                self.paras(e, &look, None, &mut paras);
                // Text in shapes is centred unless its paragraph says otherwise.
                for p in paras.iter_mut().filter_map(Value::as_object_mut) {
                    p.entry("a").or_insert(Value::from("c"));
                }
                let mut def = Self::def(&look);
                def["anchor"] = Value::from(look.anchor.unwrap_or("ctr"));
                let id = self.id();
                let mut el = serde_json::json!({ "id": id, "s": slide, "k": "sp", "geom": kind, "fill": fill("#729fcf"), "line": line("#3465a4"), "x": x, "y": y, "w": w, "h": h, "paras": paras, "def": def });
                if let Some(lw) = lw {
                    el["lw"] = Value::from(lw);
                }
                self.elems.push(el);
            }
            "line" | "connector" => {
                let (x1, y1, x2, y2) = (pts(e.attr("x1")), pts(e.attr("y1")), pts(e.attr("x2")), pts(e.attr("y2")));
                let id = self.id();
                let mut el = serde_json::json!({ "id": id, "s": slide, "k": "line", "x": x1.min(x2), "y": y1.min(y2), "w": (x2 - x1).abs(), "h": (y2 - y1).abs(), "line": line("#000000"), "lw": lw.unwrap_or(1.0) });
                if x2 < x1 {
                    el["fh"] = Value::from(true);
                }
                if y2 < y1 {
                    el["fv"] = Value::from(true);
                }
                self.elems.push(el);
            }
            _ => {}
        }
    }

    fn table(&mut self, slide: &str, frame: &El, tb: &El, (x, y, w, h): (f64, f64, f64, f64)) {
        let mut cols: Vec<f64> = Vec::new();
        for c in tb.els().filter(|c| c.name == "table-column") {
            let width = self.styles.resolved("table-column", c.attr("style-name")).width.map(|v| v * 0.75);
            for _ in 0..c.count("number-columns-repeated").min(64) {
                cols.push(width.unwrap_or(0.0));
            }
        }
        let mut rows_el = Vec::new();
        collect(tb, &["table-row"], &["table-rows", "table-header-rows"], &mut rows_el);
        let n = cols.len().max(rows_el.iter().map(|r| r.els().filter(|c| c.name == "table-cell" || c.name == "covered-table-cell").count()).max().unwrap_or(0)).max(1);
        cols.resize(n, 0.0);
        // Columns of optimal width (0) get a share of the rest of the frame.
        let zeros = cols.iter().filter(|c| **c < 1.0).count();
        if zeros > 0 && zeros < n {
            let known: f64 = cols.iter().sum();
            let share = ((w - known) / zeros as f64).max(w / n as f64);
            cols.iter_mut().filter(|c| **c < 1.0).for_each(|c| *c = share);
        }
        let known: f64 = cols.iter().sum();
        if known <= 0.0 {
            cols = vec![w / n as f64; n];
        } else if (known - w).abs() > 1.0 && w > 0.0 {
            cols = cols.iter().map(|c| c * w / known).collect();
        }
        let base = self.look(frame);
        let mut rows = Vec::new();
        let mut cells = Vec::new();
        for r in &rows_el {
            let height = self.styles.resolved("table-row", r.attr("style-name")).height.map(|v| v * 0.75).unwrap_or(h / rows_el.len().max(1) as f64);
            rows.push(height);
            let mut row = Vec::new();
            for c in r.els().filter(|c| c.name == "table-cell" || c.name == "covered-table-cell") {
                // Impress names graphic styles as the default cell style of a row.
                let name = c.attr("style-name").or(r.attr("default-cell-style-name"));
                let mut cs = self.styles.resolved("table-cell", name);
                if cs.bg.is_none() && cs.fill.is_none() && name.is_some_and(|n| self.styles.by.contains_key(&("graphic".to_string(), n.to_string()))) {
                    cs = self.styles.resolved("graphic", name);
                }
                let mut paras = Vec::new();
                self.paras(c, &base, None, &mut paras);
                let mut cell = serde_json::json!({ "paras": paras });
                if let Some(bg) = cs.bg.as_ref().or(cs.fill.as_ref()).filter(|b| !b.is_empty() && *b != "none") {
                    cell["fill"] = Value::from(hex(bg));
                }
                row.push(cell);
            }
            row.resize(n, serde_json::json!({ "paras": [] }));
            cells.push(Value::Array(row));
        }
        if cells.is_empty() {
            return;
        }
        let id = self.id();
        self.elems.push(serde_json::json!({ "id": id, "s": slide, "k": "obj", "what": "table", "x": x, "y": y, "w": w, "h": rows.iter().sum::<f64>().max(h), "tbl": { "cols": cols, "rows": rows, "cells": cells }, "def": Self::def(&base) }));
    }
}

/// `rotate (r) translate (x y)` of a drawing's transform: angle and the move in points.
fn parse_transform(t: &str) -> Option<(f64, f64, f64)> {
    let r = t.split("rotate").nth(1)?.split('(').nth(1)?.split(')').next()?.trim().parse::<f64>().ok()?;
    let tr = t.split("translate").nth(1)?.split('(').nth(1)?.split(')').next()?;
    let mut it = tr.split_whitespace();
    Some((r, pts(it.next()), pts(it.next())))
}

/// A presentation (odp) as a new PowerPoint file: slides in the page size,
/// text boxes and outlines with their run looks and bullets, shapes (closest
/// preset, fill, outline), lines, pictures, tables and page colours. Notes,
/// animations, transitions and master pages' drawings stay in the original.
pub fn odp_to_pptx(data: &[u8]) -> Result<Vec<u8>> {
    let zip = Archive::open(data)?;
    let (content, styles_part) = parts(&zip)?;
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let mut roots: Vec<&El> = Vec::new();
    if let Some(s) = styles_part.as_ref().and_then(|s| s.find("document-styles")) {
        roots.push(s);
    }
    roots.push(doc);
    let styles = Styles::read(&roots);
    let body = office_body(doc, "presentation").ok_or_else(|| anyhow!("not a presentation"))?;
    // The page size, from the page layout of the first slide's master page.
    let mut size = (793.7, 446.46);
    if let Some(ss) = styles_part.as_ref() {
        let master = body.els().find(|p| p.name == "page").and_then(|p| p.attr("master-page-name"));
        let mut masters = Vec::new();
        find_all(ss, &["master-page"], &mut masters);
        let layout = masters.iter().find(|m| master.is_none() || m.attr("name") == master).and_then(|m| m.attr("page-layout-name"));
        let mut layouts = Vec::new();
        find_all(ss, &["page-layout"], &mut layouts);
        if let Some(pl) = layouts.iter().find(|l| l.attr("name") == layout).and_then(|l| l.child("page-layout-properties")) {
            let (w, h) = (pts(pl.attr("page-width")), pts(pl.attr("page-height")));
            if w > 10.0 && h > 10.0 {
                size = (w, h);
            }
        }
    }
    let emu = |v: f64| (v * 12700.0).round() as i64;
    let empty = crate::pptxfile::empty_pptx_sized(emu(size.0), emu(size.1));
    let base = crate::pptxfile::read_pptx(&empty)?;
    let blank = base
        .lines()
        .filter_map(|l| l.strip_prefix("L "))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|l| l["ph"].as_array().is_some_and(|p| p.is_empty()))
        .and_then(|l| l["id"].as_str().map(str::to_string))
        .ok_or_else(|| anyhow!("no blank layout"))?;
    let mut lines: Vec<String> = base.lines().filter(|l| l.starts_with("F ") || l.starts_with("L ")).map(str::to_string).collect();
    let mut deck = Deck { styles: &styles, zip: &zip, elems: Vec::new(), ids: Vec::new(), pictures: Vec::new(), next: 0 };
    for (i, page) in body.els().filter(|p| p.name == "page").enumerate() {
        let sid = format!("p{}", i + 1);
        let mut slide = serde_json::json!({ "id": sid, "l": blank });
        // The page colour as the slide's background; hidden slides; speaker notes.
        let pg = styles.resolved("drawing-page", page.attr("style-name"));
        if let Some(c) = pg.fill.as_ref().filter(|c| *c != "none" && !c.eq_ignore_ascii_case("FFFFFF")) {
            slide["bg"] = serde_json::json!({ "c": hex(c) });
        }
        if page.attr("style-name").and_then(|n| styles.by.get(&("drawing-page".to_string(), n.to_string()))).is_some_and(|s| s.hidden) {
            slide["hide"] = Value::from(true);
        }
        if let Some(tr) = page_transition(doc, page) {
            slide["tr"] = Value::from(tr);
        }
        if let Some(n) = page.child("notes") {
            let mut ps: Vec<&El> = Vec::new();
            for f in n.els().filter(|f| f.name == "frame" && f.attr("class") == Some("notes")) {
                find_all(f, &["p", "h"], &mut ps);
            }
            let text = ps.iter().map(|p| inline_text(p)).collect::<Vec<_>>().join("\n");
            if !text.trim().is_empty() {
                slide["notes"] = Value::from(text);
            }
        }
        lines.push(format!("S {slide}"));
        for e in page.els() {
            deck.drawing(&sid, e);
        }
    }
    if !lines.iter().any(|l| l.starts_with("S ")) {
        bail!("the presentation has no slides");
    }
    for e in &deck.elems {
        lines.push(format!("E {e}"));
    }
    let pictures = deck.pictures;
    let uploads = move |name: &str| pictures.iter().find(|(n, _)| n == name).map(|(_, b)| b.clone());
    crate::pptxfile::write_onto(&empty, &lines.join("\n"), &uploads)
}

/// The background of a master page: its colour, or a picture of the file
/// (`Pictures/…`); gradients show as their first colour.
fn master_bg(ss: &El, style: Option<&str>) -> Value {
    let mut all: Vec<&El> = Vec::new();
    find_all(ss, &["style", "fill-image", "gradient"], &mut all);
    let Some(props) = all.iter().find(|e| e.name == "style" && e.attr("family") == Some("drawing-page") && e.attr("name") == style).and_then(|e| e.child("drawing-page-properties")) else { return serde_json::json!({}) };
    let named = |kind: &str, n: Option<&str>| all.iter().find(|e| e.name == kind && e.attr("name") == n).copied();
    match props.attr("fill") {
        Some("solid") => props.attr("fill-color").and_then(colour).map(|c| serde_json::json!({ "c": hex(&c) })),
        Some("bitmap") => named("fill-image", props.attr("fill-image-name")).and_then(|i| i.attr("href")).filter(|h| h.starts_with("Pictures/")).map(|h| serde_json::json!({ "img": h })),
        Some("gradient") => named("gradient", props.attr("fill-gradient-name")).and_then(|g| g.attr("start-color")).and_then(colour).map(|c| serde_json::json!({ "c": hex(&c) })),
        _ => None,
    }
    .unwrap_or_else(|| serde_json::json!({}))
}

/// An odp file opened in the slide editor: the pptx kept for the session
/// and its text form. Master pages become the layouts (`L` lines with id
/// `odp:<master name>`, their background and drawings shown on every slide
/// that uses them, title and outline frames as placeholders); slides name
/// their master. The pptx also keeps the file's styles part
/// (`ondura/odp-styles.xml`) and its pictures, so the masters are written
/// back unchanged (`odpwrite::write_odp`).
pub fn odp_session(data: &[u8]) -> Result<(Vec<u8>, String)> {
    let pptx = odp_to_pptx(data)?;
    let text = crate::pptxfile::read_pptx(&pptx)?;
    let zip = Archive::open(data)?;
    let Some(styles_xml) = zip.text("styles.xml")? else { return Ok((pptx, text)) };
    let (content, styles_part) = parts(&zip)?;
    let Some(ss) = styles_part.as_ref() else { return Ok((pptx, text)) };
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let styles = Styles::read(&[ss.find("document-styles").unwrap_or(ss), doc]);
    let mut masters: Vec<&El> = Vec::new();
    find_all(ss, &["master-page"], &mut masters);
    if masters.is_empty() {
        return Ok((pptx, text));
    }
    let mut extra: Vec<(String, Vec<u8>)> = Vec::new();
    let mut layouts: Vec<String> = Vec::new();
    for (mi, m) in masters.iter().enumerate() {
        let name = m.attr("name").unwrap_or("Default");
        let mut deck = Deck { styles: &styles, zip: &zip, elems: Vec::new(), ids: Vec::new(), pictures: Vec::new(), next: 0 };
        let mut ph: Vec<Value> = Vec::new();
        for e in m.els() {
            match e.attr("class") {
                Some(c @ ("title" | "outline" | "subtitle")) => {
                    let kind = if c == "title" { "title" } else { "body" };
                    // The text look the master gives it (outline: bulleted).
                    let mut def = Deck::def(&deck.look(e));
                    if kind == "body" {
                        def["bu"] = serde_json::json!(["•", "–", "•", "–", "•"]);
                    }
                    ph.push(serde_json::json!({ "type": kind, "x": pts(e.attr("x")), "y": pts(e.attr("y")), "w": pts(e.attr("width")), "h": pts(e.attr("height")), "def": def }));
                }
                Some(_) => {}
                None if e.name == "notes" => {}
                None => deck.drawing("m", e),
            }
        }
        // Empty frames without fill or outline show nothing.
        let mut items: Vec<Value> = deck
            .elems
            .into_iter()
            .filter(|e| !(e["k"] == "sp" && e["fill"] == "none" && e["line"] == "none" && e["paras"].as_array().is_none_or(|p| p.iter().all(|p| p["runs"].as_array().is_none_or(|r| r.iter().all(|r| r["t"].as_str().is_none_or(|t| t.trim().is_empty())))))))
            .collect();
        // Pictures of the master's drawings are kept beside the session for showing.
        for it in items.iter_mut() {
            if let Some(id) = it["id"].as_str() {
                it["id"] = Value::from(format!("m{mi}{id}"));
            }
            if let Some(src) = it["src"].as_str().and_then(|s| s.strip_prefix("upload:")) {
                let path = format!("Pictures/ondura-master-{mi}-{src}");
                if let Some((_, b)) = deck.pictures.iter().find(|(n, _)| n == src) {
                    extra.push((path.clone(), b.clone()));
                }
                it["src"] = Value::from(path);
            }
        }
        let bg = master_bg(ss, m.attr("style-name"));
        let shown = m.attr("display-name").unwrap_or(name).to_string();
        layouts.push(format!("L {}", serde_json::json!({ "id": format!("odp:{name}"), "name": shown, "bg": bg, "items": [], "master": items, "ph": ph })));
    }
    // Which master each slide uses, and whether it shows the master's drawings.
    let body = office_body(doc, "presentation").ok_or_else(|| anyhow!("not a presentation"))?;
    let first = masters[0].attr("name").unwrap_or("Default");
    let mut page_styles: Vec<&El> = Vec::new();
    find_all(doc, &["style"], &mut page_styles);
    let pages: Vec<(String, bool)> = body
        .els()
        .filter(|p| p.name == "page")
        .map(|p| {
            let master = p.attr("master-page-name").filter(|n| masters.iter().any(|m| m.attr("name") == Some(n))).unwrap_or(first);
            let hide = page_styles.iter().find(|s| s.attr("name") == p.attr("style-name")).and_then(|s| s.child("drawing-page-properties")).is_some_and(|d| d.attr("background-objects-visible") == Some("false"));
            (format!("odp:{master}"), hide)
        })
        .collect();
    // The slides' effects, by the elements' ids in the text form.
    let effects = odp_effects(data).unwrap_or_default();
    let mut elems_of: HashMap<String, Vec<String>> = HashMap::new();
    for l in text.lines().filter_map(|l| l.strip_prefix("E ")) {
        if let Ok(e) = serde_json::from_str::<Value>(l) {
            elems_of.entry(e["s"].as_str().unwrap_or("").to_string()).or_default().push(e["id"].as_str().unwrap_or("").to_string());
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    for line in text.lines() {
        if line.starts_with("L ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("S ") {
            let mut v: Value = serde_json::from_str(rest)?;
            let ids = elems_of.get(v["id"].as_str().unwrap_or("")).cloned().unwrap_or_default();
            let an: Vec<Value> = effects.get(n).map(|ef| ef.iter().filter_map(|(i, k, w)| ids.get(*i).map(|e| {
                let mut a = serde_json::json!({ "e": e, "k": k });
                if !w.is_empty() {
                    a["w"] = Value::from(w.as_str());
                }
                a
            })).collect()).unwrap_or_default();
            if !an.is_empty() {
                v["an"] = Value::Array(an);
            }
            if let Some((l, nm)) = pages.get(n) {
                v["l"] = Value::from(l.clone());
                if *nm {
                    v["nm"] = Value::from(true);
                }
            }
            n += 1;
            if out.iter().all(|l| !l.starts_with("L ")) {
                out.extend(layouts.iter().cloned());
            }
            out.push(format!("S {v}"));
            continue;
        }
        out.push(line.to_string());
    }
    // The styles part and the pictures it uses, for writing back.
    extra.push(("ondura/odp-styles.xml".into(), styles_xml.clone().into_bytes()));
    for part in styles_xml.split("xlink:href=\"").skip(1).filter_map(|t| t.split('"').next()) {
        let path = part.trim_start_matches("./");
        if path.starts_with("Pictures/") && !extra.iter().any(|(n, _)| n == path)
            && let Ok(Some(b)) = zip.read(path)
        {
            extra.push((path.to_string(), b));
        }
    }
    let pz = Archive::open(&pptx)?;
    let mut entries = Vec::new();
    for name in pz.names().map(str::to_string).collect::<Vec<_>>() {
        if let Some(raw) = pz.raw(&name)? {
            entries.push(raw);
        }
    }
    for (n, b) in &extra {
        entries.push(crate::zipread::OutEntry::new(n, b));
    }
    Ok((crate::zipread::write(&entries), out.join("\n") + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved by LibreOffice: two sheets, bold and coloured headers, a currency
    /// sum, a percentage, a date, two-line text, centred text, a merge, a
    /// wider column, a formula with text results and one across sheets.
    const ODS: &[u8] = include_bytes!("testdata/libreoffice.ods");
    /// Saved by LibreOffice: headings, formatted runs with extra spaces, a
    /// bulleted and a numbered list, a centred paragraph and a 2×3 table.
    const ODT: &[u8] = include_bytes!("testdata/libreoffice.odt");

    #[test]
    fn formulas_in_the_editors_syntax() {
        assert_eq!(formula("of:=SUM([.B2:.B4])"), "=SUM(B2:B4)");
        assert_eq!(formula("of:=IF([.B2]>[.C2];\"a;b\";\"x\"\"y\")"), "=IF(B2>C2,\"a;b\",\"x\"\"y\")");
        assert_eq!(formula("of:=[Umsatz.B5]*2"), "=Umsatz!B5*2");
        assert_eq!(formula("of:=SUM([$'Mein Blatt'.$A$1:.$A$3])"), "=SUM('Mein Blatt'!$A$1:$A$3)");
        assert_eq!(serial_day(2026, 12, 1), 46357);
        assert_eq!(serial_day(1900, 3, 1), 61);
        assert_eq!(time_value("PT12H30M00S"), Some(0.5208333333333334));
    }

    #[test]
    fn spreadsheets_come_with_values_formats_and_merges() {
        let (book, values) = read_ods(ODS).unwrap();
        assert_eq!(book.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Umsatz", "Notizen"]);
        let s = &book.sheets[0];
        let c = |r: u32, c: u32| s.cells.get(&(r, c)).cloned().unwrap_or_default();
        assert_eq!(c(0, 0), Cell { raw: "Monat".into(), style: "b".into() });
        assert_eq!(c(0, 1).style, "b;bg=FFF2A8");
        assert_eq!(c(0, 2).style, "b;fg=C00000");
        assert_eq!(c(2, 1).raw, "120.5");
        assert_eq!(c(4, 1).raw, "=SUM(B2:B4)");
        assert!(c(4, 1).style.starts_with("nf=#,##0.00") && c(4, 1).style.ends_with('€'), "{}", c(4, 1).style);
        assert_eq!(values["1"]["B5"], 310.5);
        assert_eq!(c(1, 3).raw, "=IF(B2>C2,\"gut\",\"schlecht\")");
        assert_eq!(values["1"]["D2"], "gut");
        assert_eq!((c(1, 4).raw.as_str(), c(1, 4).style.as_str()), ("0.25", "nf=0%"));
        assert_eq!((c(2, 4).raw.as_str(), c(2, 4).style.as_str()), ("46357", "nf=dd.mm.yyyy"));
        assert_eq!(c(3, 4), Cell { raw: "Zeile 1\nZeile 2".into(), style: "w".into() });
        assert_eq!(c(6, 0).style, "a=c");
        assert!(s.merges.contains(&(7, 0, 7, 2)));
        assert!(s.widths.get(&0).is_some_and(|w| *w > 140));
        assert_eq!(book.sheets[1].cells[&(0, 0)].raw, "=Umsatz!B5*2");
        assert_eq!(book.sheets[1].cells[&(0, 1)].raw, "Text; mit Semikolon");
        // It makes a workbook the editor opens again.
        let xlsx = crate::sheetfile::write_xlsx(&book, &values);
        let back = crate::sheetfile::read_xlsx(&xlsx).unwrap();
        assert_eq!(back.sheets[0].cells[&(4, 1)].raw, "=SUM(B2:B4)");
        // A formula with a text result stays a formula.
        assert_eq!(back.sheets[0].cells[&(1, 3)].raw, "=IF(B2>C2,\"gut\",\"schlecht\")");
        assert_eq!(back.sheets.len(), 2);
    }

    #[test]
    fn text_documents_become_word_files() {
        let text = odt_text(ODT).unwrap();
        if std::env::var("ONDURA_SHOW").is_ok() {
            println!("{text}");
        }
        let p = paragraphs(&text);
        assert_eq!(p[0], format!("s=Heading1\t{US}Angebot Messestand"));
        assert_eq!(p[1], format!("\t{US}Normaler Text, {RS}b{US}fett{RS}{US} und {RS}i;fg=C00000{US}kursiv rot{RS}{US}  mit  Leerzeichen."));
        assert_eq!(p[2], format!("s=Heading2\t{US}Punkte"));
        assert_eq!(p[3], format!("l=b:0\t{US}Erster Punkt"));
        assert_eq!(p[5], format!("l=n:0\t{US}Eins"));
        assert_eq!(p[7], format!("a=c\t{US}Mitte"));
        assert_eq!(p[8], format!("a=c;t=ot1:0:0\tb{US}A"));
        assert_eq!(p[13], format!("t=ot1:1:2\t{US}3"));
        assert_eq!(p[14], format!("\t{US}Ende mit Link"));
        let docx = odt_to_docx(ODT).unwrap();
        let back = crate::docxfile::read_docx(&docx).unwrap();
        assert!(back.contains("Angebot Messestand") && back.contains("kursiv rot") && back.contains("Ende mit Link"));
        assert!(back.lines().any(|l| l.starts_with("P\t") && l.contains("s=Heading1")));
        assert!(back.lines().filter(|l| l.contains("t=")).count() >= 6);
    }
    /// Saved by LibreOffice: a title + outline page, a page with formatted
    /// text, an ellipse, a line, a picture and a table, and a dark page.
    const ODP: &[u8] = include_bytes!("testdata/libreoffice.odp");

    #[test]
    fn odp_becomes_pptx() {
        let out = odp_to_pptx(ODP).unwrap();
        let text = crate::pptxfile::read_pptx(&out).unwrap();
        assert_eq!(text.lines().filter(|l| l.starts_with("S ")).count(), 3);
        let size: Value = serde_json::from_str(&text.lines().find(|l| l.starts_with("F ")).unwrap()[2..]).unwrap();
        assert!((size["w"].as_f64().unwrap() - 793.7).abs() < 1.0, "{size}");
        let elems: Vec<Value> = text.lines().filter_map(|l| l.strip_prefix("E ")).map(|l| serde_json::from_str(l).unwrap()).collect();
        let words = |e: &Value| e["paras"].as_array().map(|ps| ps.iter().map(|p| p["runs"].as_array().unwrap().iter().map(|r| r["t"].as_str().unwrap_or("")).collect::<String>()).collect::<Vec<_>>().join("|")).unwrap_or_default();
        let title = elems.iter().find(|e| words(e) == "Quartalsbericht").expect("title");
        assert!(title["paras"][0]["runs"][0]["sz"].as_f64().unwrap() >= 30.0, "{title}");
        let outline = elems.iter().find(|e| words(e) == "Umsatz gestiegen|Kosten gesenkt").expect("outline");
        assert_eq!(outline["paras"][1]["bu"], "•");
        let fmt = elems.iter().find(|e| words(e) == "Fett und rot").expect("text box");
        let runs = fmt["paras"][0]["runs"].as_array().unwrap();
        assert_eq!(runs[0]["b"], true);
        assert_eq!(runs.last().unwrap()["c"], "#c00000");
        let circle = elems.iter().find(|e| words(e) == "Kreis").expect("ellipse");
        assert_eq!((circle["geom"].as_str(), circle["fill"].as_str()), (Some("ellipse"), Some("#2e9e6a")));
        assert!(elems.iter().any(|e| e["k"] == "line"));
        assert!(elems.iter().any(|e| e["k"] == "pic"));
        let tbl = elems.iter().find(|e| e["tbl"].is_object()).expect("table");
        assert_eq!(tbl["tbl"]["cells"][1][1]["paras"][0]["runs"][0]["t"], "B2");
        assert!(text.lines().any(|l| l.starts_with("S ") && l.contains("\"bg\":{\"c\":\"#1f2a44\"}")), "page colour");
        assert!(elems.iter().any(|e| words(e) == "Dunkle Folie"));
        assert!(crate::zipread::Archive::open(&out).unwrap().names().any(|n| n.starts_with("ppt/media/odp1")));
    }
}
