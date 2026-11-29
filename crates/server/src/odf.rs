//! OpenDocument files (ods, odt) for the browser editors: a spreadsheet is
//! read into the spreadsheet model (`sheetfile::Book`) and a text document
//! is turned into a Word document, so either can be edited as a copy in the
//! formats the editors write (xlsx, docx).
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
        let mut stack = vec![El { name: "#document".into(), ..Default::default() }];
        let attrs = |e: &quick_xml::events::BytesStart<'_>| -> Vec<(String, String)> {
            e.attributes()
                .flatten()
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
                Event::Start(e) => stack.push(El { name: local(e.name().as_ref()), attrs: attrs(&e), kids: Vec::new() }),
                Event::Empty(e) => {
                    let el = El { name: local(e.name().as_ref()), attrs: attrs(&e), kids: Vec::new() };
                    stack.last_mut().ok_or_else(|| anyhow!("unbalanced XML"))?.kids.push(Kid::El(el));
                }
                Event::End(_) => {
                    let el = stack.pop().ok_or_else(|| anyhow!("unbalanced XML"))?;
                    stack.last_mut().ok_or_else(|| anyhow!("unbalanced XML"))?.kids.push(Kid::El(el));
                }
                Event::Text(t) => text(&mut stack, &t.into_inner()),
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
                let sides = ["border", "border-top", "border-bottom", "border-left", "border-right"];
                if sides.iter().any(|k| p.attr(k).is_some()) {
                    s.border = Some(sides.iter().any(|k| p.attr(k).is_some_and(|v| v != "none" && !v.starts_with("0pt") && !v.starts_with("0in"))));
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
                out.push_str(&"0".repeat(min_int.max(1)));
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
        take!(b, i, u, s, pos, fg, bg, hl, size, font, align, wrap, border, data_style, list_style, width, height, outline);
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
    let body = doc.find("spreadsheet").ok_or_else(|| anyhow!("not a spreadsheet"))?;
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
                                sheet.merges.push((rr + kk, c, rr + kk + rs - 1, c + cs - 1));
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
                for (r, row) in rows.iter().enumerate().take(500) {
                    let mut c = 0u32;
                    for cell in row.els().filter(|x| x.name == "table-cell" || x.name == "covered-table-cell") {
                        if cell.name == "covered-table-cell" {
                            continue;
                        }
                        let span = cell.count("number-columns-spanned");
                        let pl = Place { list: None, cell: Some((tid.clone(), r as u32, c, span)) };
                        let before = self.lines.len();
                        for k in cell.els() {
                            self.block(k, &pl, None, 0);
                        }
                        if self.lines.len() == before {
                            let id = self.id();
                            self.lines.push(format!("P\t{id}\t{}\t{US}", cell_props(&pl, "")));
                        }
                        c += 1;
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
        let mut runs: Vec<(String, String)> = Vec::new();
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
                Some((lp, lt)) if *lp == p => lt.push_str(&t),
                _ => merged.push((p, t)),
            }
        }
        if merged.is_empty() {
            merged.push((String::new(), String::new()));
        }
        let runs: Vec<String> = merged.iter().map(|(p, t)| format!("{p}{US}{}", esc(t))).collect();
        let id = self.id();
        let props = cell_props(place, &props.join(";"));
        self.lines.push(format!("P\t{id}\t{props}\t{}", runs.join(&RS.to_string())));
    }

    fn runs(&self, e: &El, st: &Style, link: Option<&str>, out: &mut Vec<(String, String)>) {
        for k in &e.kids {
            match k {
                Kid::Text(t) => {
                    let mut s = String::new();
                    if let Some((_, prev)) = out.last() {
                        s.push_str(if prev.ends_with(' ') { " " } else { "" });
                    }
                    collapse_into(&mut s, t);
                    let s = if out.last().is_some_and(|(_, p)| p.ends_with(' ')) { s[1..].to_string() } else { s };
                    let s = if out.is_empty() { s.trim_start().to_string() } else { s };
                    out.push((run_props(st, link), s));
                }
                Kid::El(c) => match c.name.as_str() {
                    "span" => {
                        let top = self.styles.resolved("text", c.attr("style-name"));
                        self.runs(c, &over(st, &top), link, out);
                    }
                    "a" => self.runs(c, st, c.attr("href"), out),
                    "s" => out.push((run_props(st, link), " ".repeat(c.count("c").min(100) as usize))),
                    "tab" => out.push((run_props(st, link), "\t".into())),
                    "line-break" => out.push((run_props(st, link), "\n".into())),
                    "note" | "annotation" | "annotation-end" | "bookmark" | "bookmark-start" | "bookmark-end" | "reference-mark" | "reference-mark-start" | "reference-mark-end" | "soft-page-break" | "frame" | "change-start" | "change-end" | "change" => {}
                    _ => self.runs(c, st, link, out),
                },
            }
        }
    }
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
    let zip = Archive::open(data)?;
    let (content, styles_part) = parts(&zip)?;
    let doc = content.find("document-content").ok_or_else(|| anyhow!("not an OpenDocument file"))?;
    let mut roots: Vec<&El> = Vec::new();
    if let Some(s) = styles_part.as_ref().and_then(|s| s.find("document-styles")) {
        roots.push(s);
    }
    roots.push(doc);
    let styles = Styles::read(&roots);
    let body = doc.find("text").filter(|t| t.name == "text").ok_or_else(|| anyhow!("not a text document"))?;
    let mut out = TextOut { styles: &styles, lines: Vec::new(), next: 0, tables: 0 };
    for e in body.els() {
        out.block(e, &Place::default(), None, 0);
    }
    if out.lines.is_empty() {
        out.lines.push(format!("P\to1\t\t{US}"));
    }
    Ok(out.lines.join("\n"))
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
}
