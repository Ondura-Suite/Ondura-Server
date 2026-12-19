//! OpenDocument spreadsheets (ods) written from the spreadsheet model, so
//! an ods file is edited and saved as itself.
//!
//! Only files the editor can hold completely are edited this way (see
//! `ods_keeps`): sheets with cells, formulas, styles, sizes, hidden rows and
//! columns, merged cells and notes. Files with pictures, charts, drawings,
//! validations, conditional formats, named ranges, database ranges, pivot
//! tables or forms are edited as an xlsx copy instead, so nothing of them is
//! lost.
//!
//! Written: sheets, frozen rows and columns, cells (numbers, text, booleans,
//! formulas in OpenFormula with the results the browser worked out),
//! bold, italic, underline, strike-through, wrapping, borders (thin and
//! medium per side), alignment, text and fill colours, font sizes and names,
//! number formats (decimals, thousands, percentages, dates, times, text
//! around them), column widths, row heights, hidden columns and rows,
//! merged cells and notes.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serde_json::Value;

use crate::sheetfile::{cell_name, typed_value, Book, Style};
use crate::xml::escape as x;
use crate::zipread::{write, OutEntry};

/// Whether the editor can hold everything of an ods file.
pub fn ods_keeps(data: &[u8]) -> bool {
    let Ok(zip) = crate::zipread::Archive::open(data) else { return false };
    let Ok(Some(content)) = zip.text("content.xml") else { return false };
    if zip.names().any(|n| n.starts_with("Pictures/") || n.starts_with("Object ") || n.starts_with("ObjectReplacements/")) {
        return false;
    }
    const LOST: [&str; 10] = ["<draw:", "<table:content-validation", "<calcext:conditional-format", "<table:named-range ", "<table:named-expression ", "<table:database-range ", "<table:data-pilot", "<form:form", "<table:dde-link", "<table:scenario"];
    !LOST.iter().any(|t| content.contains(t)) && content.contains("<office:spreadsheet")
}

/// A spreadsheet formula (`=SUM(A1:A3)`) in OpenFormula (`of:=SUM([.A1:.A3])`).
pub fn formula(f: &str) -> String {
    let body = f.strip_prefix('=').unwrap_or(f);
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::from("of:=");
    let mut i = 0;
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            out.push('"');
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        out.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == ',' {
            out.push(';');
            i += 1;
            continue;
        }
        let starts_token = i == 0 || !is_word(chars[i - 1]) && chars[i - 1] != '\'' && chars[i - 1] != '$';
        if starts_token && let Some((len, text)) = reference(&chars[i..]) {
            out.push_str(&text);
            i += len;
            continue;
        }
        if starts_token && is_word(c) && !c.is_ascii_digit() {
            // A name or function: copied whole, so its letters aren't read as a cell.
            let s = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            out.extend(&chars[s..i]);
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// A cell (`$A$1`), its length in characters.
fn cell_at(c: &[char]) -> Option<usize> {
    let mut i = 0;
    if c.get(i) == Some(&'$') {
        i += 1;
    }
    let l = i;
    while c.get(i).is_some_and(|ch| ch.is_ascii_alphabetic()) {
        i += 1;
    }
    if i == l || i - l > 3 {
        return None;
    }
    if c.get(i) == Some(&'$') {
        i += 1;
    }
    let d = i;
    while c.get(i).is_some_and(|ch| ch.is_ascii_digit()) {
        i += 1;
    }
    if i == d {
        return None;
    }
    // Not part of a longer name or a function call.
    if c.get(i).is_some_and(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '(' || *ch == '.') {
        return None;
    }
    Some(i)
}

/// A reference at the start (`A1`, `A1:B2`, `Sheet!A1`, `'My sheet'!A1:B2`):
/// its length and OpenFormula form.
fn reference(c: &[char]) -> Option<(usize, String)> {
    let mut i = 0;
    let mut sheet: Option<String> = None;
    if c.first() == Some(&'\'') {
        let mut s = String::new();
        i = 1;
        loop {
            match c.get(i) {
                Some('\'') if c.get(i + 1) == Some(&'\'') => {
                    s.push('\'');
                    i += 2;
                }
                Some('\'') => {
                    i += 1;
                    break;
                }
                Some(ch) => {
                    s.push(*ch);
                    i += 1;
                }
                None => return None,
            }
        }
        if c.get(i) != Some(&'!') {
            return None;
        }
        i += 1;
        sheet = Some(s);
    } else if let Some(bang) = c.iter().take(64).position(|ch| *ch == '!')
        && bang > 0
        && c[..bang].iter().all(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '.')
    {
        sheet = Some(c[..bang].iter().collect());
        i = bang + 1;
    }
    let a = cell_at(&c[i..])?;
    let first: String = c[i..i + a].iter().collect();
    i += a;
    let mut second = None;
    if c.get(i) == Some(&':')
        && let Some(b) = cell_at(&c[i + 1..])
    {
        second = Some(c[i + 1..i + 1 + b].iter().collect::<String>());
        i += 1 + b;
    }
    let sh = sheet.map(|s| format!("$'{}'", s.replace('\'', "''"))).unwrap_or_default();
    let text = match second {
        Some(b) => format!("[{sh}.{first}:{sh}.{b}]"),
        None => format!("[{sh}.{first}]"),
    };
    Some((i, text))
}

fn num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

/// A day number (1900 date system, as spreadsheets count) as `YYYY-MM-DD`
/// and time of day.
fn iso_date(serial: f64) -> String {
    let days = serial.floor() as i64;
    // 1899-12-30 is day 0.
    let z = days - 25_569 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let secs = ((serial - serial.floor()) * 86_400.0).round() as i64;
    if secs == 0 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    }
}

/// What kind of number a format shows.
enum Kind {
    Number,
    Percent,
    Date,
}

/// A data style for a number format, its kind.
fn data_style(name: &str, nf: &str) -> (String, Kind) {
    let lower = nf.to_ascii_lowercase();
    let unquoted: String = {
        let mut q = false;
        lower.chars().filter(|c| {
            if *c == '"' {
                q = !q;
                return false;
            }
            !q
        }).collect()
    };
    if unquoted.contains(['d', 'y']) || unquoted.contains("h") && unquoted.contains(':') || unquoted.contains("mm:") {
        // Dates and times: pieces in order.
        let mut parts = String::new();
        let chars: Vec<char> = nf.chars().collect();
        let mut i = 0;
        let mut seen_hour = false;
        while i < chars.len() {
            let c = chars[i].to_ascii_lowercase();
            let run = chars[i..].iter().take_while(|d| d.to_ascii_lowercase() == c).count();
            match c {
                'd' => parts.push_str(&format!("<number:{}{}/>", if run >= 3 { "day-of-week" } else { "day" }, if run == 2 || run >= 4 { " number:style=\"long\"" } else { "" })),
                'y' => parts.push_str(&format!("<number:year{}/>", if run >= 4 { " number:style=\"long\"" } else { "" })),
                'h' => {
                    seen_hour = true;
                    parts.push_str(&format!("<number:hours{}/>", if run >= 2 { " number:style=\"long\"" } else { "" }));
                }
                's' => parts.push_str(&format!("<number:seconds{}/>", if run >= 2 { " number:style=\"long\"" } else { "" })),
                'm' => {
                    // Minutes after hours, otherwise months.
                    if seen_hour {
                        parts.push_str(&format!("<number:minutes{}/>", if run >= 2 { " number:style=\"long\"" } else { "" }));
                    } else {
                        parts.push_str(&format!("<number:month{}{}/>", if run == 2 || run >= 4 { " number:style=\"long\"" } else { "" }, if run >= 3 { " number:textual=\"true\"" } else { "" }));
                    }
                }
                '"' => {
                    let end = chars[i + 1..].iter().position(|d| *d == '"').map(|p| i + 1 + p).unwrap_or(chars.len());
                    let t: String = chars[i + 1..end.min(chars.len())].iter().collect();
                    parts.push_str(&format!("<number:text>{}</number:text>", x(&t)));
                    i = end + 1;
                    continue;
                }
                _ => {
                    let t: String = chars[i..i + run].iter().filter(|d| **d != '\\').collect();
                    parts.push_str(&format!("<number:text>{}</number:text>", x(&t)));
                }
            }
            i += run;
        }
        return (format!("<number:date-style style:name=\"{name}\">{parts}</number:date-style>"), Kind::Date);
    }
    // Numbers: decimals, grouping and text before and after.
    let first = nf.find(['0', '#']).unwrap_or(nf.len());
    let last = nf.rfind(['0', '#', '.', ',']).map(|p| p + 1).unwrap_or(first).max(first);
    let core = &nf[first..last];
    let decimals = core.split_once('.').map(|(_, d)| d.chars().filter(|c| *c == '0').count()).unwrap_or(0);
    let min_int = core.split_once('.').map(|(a, _)| a).unwrap_or(core).chars().filter(|c| *c == '0').count().max(1);
    let grouping = core.contains(',');
    let text = |s: &str| s.replace(['"', '\\'], "").replace('%', "");
    let (before, after) = (text(&nf[..first]), text(&nf[last..]));
    let percent = nf.contains('%');
    let mut inner = String::new();
    if !before.is_empty() {
        inner.push_str(&format!("<number:text>{}</number:text>", x(&before)));
    }
    inner.push_str(&format!("<number:number number:decimal-places=\"{decimals}\" number:min-decimal-places=\"{decimals}\" number:min-integer-digits=\"{min_int}\"{}/>", if grouping { " number:grouping=\"true\"" } else { "" }));
    if percent {
        inner.push_str("<number:text>%</number:text>");
    }
    if !after.is_empty() {
        inner.push_str(&format!("<number:text>{}</number:text>", x(&after)));
    }
    if percent {
        (format!("<number:percentage-style style:name=\"{name}\">{inner}</number:percentage-style>"), Kind::Percent)
    } else {
        (format!("<number:number-style style:name=\"{name}\">{inner}</number:number-style>"), Kind::Number)
    }
}

fn border(sides: &str, side: char) -> String {
    match sides.chars().find(|c| c.to_ascii_lowercase() == side) {
        Some(c) if c.is_ascii_uppercase() => "1.5pt solid #000000".into(),
        Some(_) => "0.75pt solid #000000".into(),
        None => "none".into(),
    }
}

/// Automatic styles of the cells: style text → (name, kind of number).
struct CellStyles {
    by: HashMap<String, (String, Option<Kind>)>,
    xml: String,
    data: String,
}

impl CellStyles {
    fn name(&mut self, style: &str) -> Option<(&str, Option<&Kind>)> {
        if style.is_empty() {
            return None;
        }
        if !self.by.contains_key(style) {
            let st = Style::parse(style);
            let n = format!("ce{}", self.by.len() + 1);
            let mut kind = None;
            let mut data_attr = String::new();
            if let Some(nf) = st.numfmt.as_deref().filter(|f| !f.eq_ignore_ascii_case("general") && !f.is_empty() && *f != "@") {
                let dn = format!("N{}", self.by.len() + 1);
                let (xml, k) = data_style(&dn, nf);
                self.data.push_str(&xml);
                kind = Some(k);
                data_attr = format!(" style:data-style-name=\"{dn}\"");
            }
            let mut cell = String::new();
            if st.wrap {
                cell.push_str(" fo:wrap-option=\"wrap\"");
            }
            if let Some(v) = st.valign {
                cell.push_str(&format!(" style:vertical-align=\"{}\"", match v { 't' => "top", 'm' => "middle", _ => "bottom" }));
            }
            if let Some(bg) = &st.bg {
                cell.push_str(&format!(" fo:background-color=\"#{bg}\""));
            }
            if !st.border.is_empty() {
                for (k, side) in [("top", 't'), ("bottom", 'b'), ("left", 'l'), ("right", 'r')] {
                    cell.push_str(&format!(" fo:border-{k}=\"{}\"", border(&st.border, side)));
                }
            }
            if st.align.is_some() {
                cell.push_str(" style:text-align-source=\"fix\"");
            }
            let mut text = String::new();
            if st.bold {
                text.push_str(" fo:font-weight=\"bold\" style:font-weight-asian=\"bold\" style:font-weight-complex=\"bold\"");
            }
            if st.italic {
                text.push_str(" fo:font-style=\"italic\" style:font-style-asian=\"italic\" style:font-style-complex=\"italic\"");
            }
            if st.underline {
                text.push_str(" style:text-underline-style=\"solid\" style:text-underline-width=\"auto\" style:text-underline-color=\"font-color\"");
            }
            if st.strike {
                text.push_str(" style:text-line-through-style=\"solid\"");
            }
            if let Some(fg) = &st.fg {
                text.push_str(&format!(" fo:color=\"#{fg}\""));
            }
            if let Some(sz) = &st.size {
                text.push_str(&format!(" fo:font-size=\"{sz}pt\""));
            }
            if let Some(f) = &st.font {
                text.push_str(&format!(" fo:font-family=\"{}\"", x(f)));
            }
            let para = match st.align {
                Some('c') => "<style:paragraph-properties fo:text-align=\"center\"/>",
                Some('r') => "<style:paragraph-properties fo:text-align=\"end\"/>",
                Some('l') => "<style:paragraph-properties fo:text-align=\"start\"/>",
                _ => "",
            };
            self.xml.push_str(&format!(
                "<style:style style:name=\"{n}\" style:family=\"table-cell\" style:parent-style-name=\"Default\"{data_attr}>{}{para}{}</style:style>",
                if cell.is_empty() { String::new() } else { format!("<style:table-cell-properties{cell}/>") },
                if text.is_empty() { String::new() } else { format!("<style:text-properties{text}/>") }
            ));
            self.by.insert(style.to_string(), (n, kind));
        }
        self.by.get(style).map(|(n, k)| (n.as_str(), k.as_ref()))
    }
}

fn text_ps(s: &str) -> String {
    s.split('\n').map(|line| {
        // Runs of spaces and tabs as ODF writes them.
        let mut out = String::new();
        let mut spaces = 0;
        let flush = |out: &mut String, spaces: &mut usize| {
            if *spaces > 0 {
                out.push(' ');
                if *spaces > 1 {
                    out.push_str(&format!("<text:s text:c=\"{}\"/>", *spaces - 1));
                }
                *spaces = 0;
            }
        };
        for c in line.chars() {
            match c {
                ' ' => spaces += 1,
                '\t' => {
                    flush(&mut out, &mut spaces);
                    out.push_str("<text:tab/>");
                }
                _ => {
                    flush(&mut out, &mut spaces);
                    out.push_str(&x(&c.to_string()));
                }
            }
        }
        flush(&mut out, &mut spaces);
        format!("<text:p>{out}</text:p>")
    }).collect()
}

fn shown(n: f64) -> String {
    num(n)
}

fn cell_xml(raw: &str, style: Option<(&str, Option<&Kind>)>, result: Option<&Value>, span: Option<(u32, u32)>, note: Option<&(String, String)>) -> String {
    let mut attrs = String::new();
    if let Some((n, _)) = style {
        attrs.push_str(&format!(" table:style-name=\"{n}\""));
    }
    if let Some((rs, cs)) = span {
        attrs.push_str(&format!(" table:number-columns-spanned=\"{cs}\" table:number-rows-spanned=\"{rs}\""));
    }
    let kind = style.and_then(|(_, k)| k);
    let number = |n: f64, attrs: &mut String| -> String {
        match kind {
            Some(Kind::Percent) => attrs.push_str(&format!(" office:value-type=\"percentage\" office:value=\"{}\" calcext:value-type=\"percentage\"", num(n))),
            Some(Kind::Date) => attrs.push_str(&format!(" office:value-type=\"date\" office:date-value=\"{}\" calcext:value-type=\"date\"", iso_date(n))),
            _ => attrs.push_str(&format!(" office:value-type=\"float\" office:value=\"{}\" calcext:value-type=\"float\"", num(n))),
        }
        text_ps(&shown(n))
    };
    let mut body = String::new();
    if let Some((author, text)) = note {
        body.push_str(&format!("<office:annotation><dc:creator>{}</dc:creator>{}</office:annotation>", x(author), text_ps(text)));
    }
    if raw.starts_with('=') && raw.len() > 1 {
        attrs.push_str(&format!(" table:formula=\"{}\"", x(&formula(raw))));
        match result {
            Some(Value::Number(n)) => body.push_str(&number(n.as_f64().unwrap_or(0.0), &mut attrs)),
            Some(Value::Bool(b)) => {
                attrs.push_str(&format!(" office:value-type=\"boolean\" office:boolean-value=\"{b}\" calcext:value-type=\"boolean\""));
                body.push_str(&text_ps(if *b { "TRUE" } else { "FALSE" }));
            }
            Some(Value::String(s)) => {
                attrs.push_str(&format!(" office:value-type=\"string\" office:string-value=\"{}\" calcext:value-type=\"string\"", x(s)));
                body.push_str(&text_ps(s));
            }
            Some(Value::Object(o)) => {
                let e = o.get("e").and_then(Value::as_str).unwrap_or("#VALUE!");
                attrs.push_str(" office:value-type=\"string\" office:string-value=\"\" calcext:value-type=\"error\"");
                body.push_str(&text_ps(e));
            }
            _ => {}
        }
        return format!("<table:table-cell{attrs}>{body}</table:table-cell>");
    }
    match raw.strip_prefix('\'') {
        Some(text) => {
            attrs.push_str(" office:value-type=\"string\" calcext:value-type=\"string\"");
            body.push_str(&text_ps(text));
        }
        None => match typed_value(raw) {
            Some(Value::Number(n)) => body.push_str(&number(n.as_f64().unwrap_or(0.0), &mut attrs)),
            Some(Value::Bool(b)) => {
                attrs.push_str(&format!(" office:value-type=\"boolean\" office:boolean-value=\"{b}\" calcext:value-type=\"boolean\""));
                body.push_str(&text_ps(if b { "TRUE" } else { "FALSE" }));
            }
            _ if !raw.is_empty() => {
                attrs.push_str(" office:value-type=\"string\" calcext:value-type=\"string\"");
                body.push_str(&text_ps(raw));
            }
            _ => {}
        },
    }
    format!("<table:table-cell{attrs}>{body}</table:table-cell>")
}

const NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:number=\"urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:of=\"urn:oasis:names:tc:opendocument:xmlns:of:1.2\" xmlns:calcext=\"urn:org:documentfoundation:names:experimental:calc:xmlns:calcext:1.0\" xmlns:config=\"urn:oasis:names:tc:opendocument:xmlns:config:1.0\"";

/// An ods file of the workbook (`values`: results of formulas by sheet and cell).
/// The last row and column of a sheet (zero-based).
const LAST_ROW: u32 = 1_048_575;
const LAST_COL: u32 = 16_383;

pub fn write_ods(book: &Book, values: &HashMap<String, HashMap<String, Value>>) -> Result<Vec<u8>> {
    let mut cs = CellStyles { by: HashMap::new(), xml: String::new(), data: String::new() };
    let mut col_styles: BTreeMap<u32, String> = BTreeMap::new();
    let mut row_styles: BTreeMap<u32, String> = BTreeMap::new();
    let mut auto = String::from("<style:style style:name=\"co0\" style:family=\"table-column\"><style:table-column-properties fo:break-before=\"auto\" style:column-width=\"0.889in\"/></style:style><style:style style:name=\"ro0\" style:family=\"table-row\"><style:table-row-properties style:row-height=\"0.178in\" fo:break-before=\"auto\" style:use-optimal-row-height=\"true\"/></style:style><style:style style:name=\"ta1\" style:family=\"table\" style:master-page-name=\"Default\"><style:table-properties table:display=\"true\" style:writing-mode=\"lr-tb\"/></style:style>");
    let mut tables = String::new();
    for sh in &book.sheets {
        let vals = values.get(&sh.id);
        // Merged areas as this file can hold them. The sheet's numbers come
        // from a file or from the browser: what is written per column, per
        // row and per covered cell stays within a sheet's size, and an
        // area of more cells than any table merges is left unmerged
        // (written out cell by cell it could take all memory).
        let mut covered_cells = 0u64;
        let merges: Vec<(u32, u32, u32, u32)> = sh
            .merges
            .iter()
            .filter(|m| m.0 < LAST_ROW && m.1 < LAST_COL)
            .map(|m| (m.0, m.1, m.2.min(LAST_ROW), m.3.min(LAST_COL)))
            .filter(|m| {
                let cells = u64::from(m.2 - m.0 + 1) * u64::from(m.3 - m.1 + 1);
                covered_cells += cells;
                cells <= 100_000 && covered_cells <= 400_000
            })
            .collect();
        let max_col = sh.cells.keys().map(|(_, c)| *c).chain(sh.widths.keys().copied()).chain(sh.hidden_cols.iter().copied()).chain(merges.iter().map(|m| m.3)).max().map(|c| c.min(LAST_COL));
        let max_row = sh.cells.keys().map(|(r, _)| *r).chain(sh.heights.keys().copied()).chain(sh.hidden_rows.iter().copied()).chain(merges.iter().map(|m| m.2)).max().map(|r| r.min(LAST_ROW));
        let mut t = format!("<table:table table:name=\"{}\" table:style-name=\"ta1\">", x(&sh.name));
        // Columns: one element each up to the last used, then the rest.
        let ncols = max_col.map_or(0, |c| c + 1);
        for c in 0..ncols {
            let st = match sh.widths.get(&c) {
                Some(w) => col_styles.entry(*w).or_insert_with(|| {
                    let n = format!("co{}", *w);
                    auto.push_str(&format!("<style:style style:name=\"{n}\" style:family=\"table-column\"><style:table-column-properties fo:break-before=\"auto\" style:column-width=\"{:.4}in\"/></style:style>", *w as f64 / 96.0));
                    n
                }).clone(),
                None => "co0".to_string(),
            };
            let vis = if sh.hidden_cols.contains(&c) { " table:visibility=\"collapse\"" } else { "" };
            t.push_str(&format!("<table:table-column table:style-name=\"{st}\"{vis} table:default-cell-style-name=\"Default\"/>"));
        }
        t.push_str(&format!("<table:table-column table:style-name=\"co0\" table:number-columns-repeated=\"{}\" table:default-cell-style-name=\"Default\"/>", 1024u32.saturating_sub(ncols).max(1)));
        // Merged areas: their first cell spans, the rest are covered.
        let mut spans: HashMap<(u32, u32), (u32, u32)> = HashMap::new();
        let mut covered: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
        for (r1, c1, r2, c2) in &merges {
            spans.insert((*r1, *c1), (r2 - r1 + 1, c2 - c1 + 1));
            for r in *r1..=*r2 {
                for c in *c1..=*c2 {
                    if (r, c) != (*r1, *c1) {
                        covered.insert((r, c));
                    }
                }
            }
        }
        let mut by_row: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (r, c) in sh.cells.keys().chain(sh.notes.keys()).chain(spans.keys()).chain(covered.iter()) {
            by_row.entry(*r).or_default().push(*c);
        }
        let nrows = max_row.map_or(0, |r| r + 1);
        let mut empty_run = 0u32;
        let flush = |t: &mut String, run: &mut u32| {
            if *run > 0 {
                t.push_str(&format!("<table:table-row table:style-name=\"ro0\"{}><table:table-cell table:number-columns-repeated=\"1024\"/></table:table-row>", if *run > 1 { format!(" table:number-rows-repeated=\"{run}\"") } else { String::new() }));
                *run = 0;
            }
        };
        for r in 0..nrows {
            let cols = by_row.get_mut(&r);
            let plain_row = cols.is_none() && !sh.heights.contains_key(&r) && !sh.hidden_rows.contains(&r);
            if plain_row {
                empty_run += 1;
                continue;
            }
            flush(&mut t, &mut empty_run);
            let st = match sh.heights.get(&r) {
                Some(h) => row_styles.entry(*h).or_insert_with(|| {
                    let n = format!("ro{}", *h);
                    auto.push_str(&format!("<style:style style:name=\"{n}\" style:family=\"table-row\"><style:table-row-properties style:row-height=\"{:.4}in\" fo:break-before=\"auto\" style:use-optimal-row-height=\"false\"/></style:style>", *h as f64 / 96.0));
                    n
                }).clone(),
                None => "ro0".to_string(),
            };
            let vis = if sh.hidden_rows.contains(&r) { " table:visibility=\"collapse\"" } else { "" };
            t.push_str(&format!("<table:table-row table:style-name=\"{st}\"{vis}>"));
            let mut at = 0u32;
            if let Some(cols) = cols {
                cols.sort_unstable();
                cols.dedup();
                for &c in cols.iter() {
                    if c > at {
                        t.push_str(&format!("<table:table-cell{}/>", if c - at > 1 { format!(" table:number-columns-repeated=\"{}\"", c - at) } else { String::new() }));
                    }
                    if covered.contains(&(r, c)) {
                        t.push_str("<table:covered-table-cell/>");
                    } else {
                        let cell = sh.cells.get(&(r, c));
                        let style = cell.map(|cl| cl.style.as_str()).unwrap_or("");
                        let raw = cell.map(|cl| cl.raw.as_str()).unwrap_or("");
                        let result = vals.and_then(|v| v.get(&cell_name(r, c)));
                        t.push_str(&cell_xml(raw, cs.name(style), result, spans.get(&(r, c)).copied(), sh.notes.get(&(r, c))));
                    }
                    at = c + 1;
                }
            }
            t.push_str(&format!("<table:table-cell table:number-columns-repeated=\"{}\"/>", 1024u32.saturating_sub(at).max(1)));
            t.push_str("</table:table-row>");
        }
        flush(&mut t, &mut empty_run);
        if nrows == 0 {
            t.push_str("<table:table-row table:style-name=\"ro0\"><table:table-cell table:number-columns-repeated=\"1024\"/></table:table-row>");
        }
        t.push_str("</table:table>");
        tables.push_str(&t);
    }
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-content {NS} office:version=\"1.3\"><office:automatic-styles>{}{auto}{}</office:automatic-styles><office:body><office:spreadsheet><table:calculation-settings table:automatic-find-labels=\"false\"/>{tables}</office:spreadsheet></office:body></office:document-content>",
        cs.data, cs.xml
    );
    let styles = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-styles {NS} office:version=\"1.3\"><office:styles><style:default-style style:family=\"table-cell\"><style:text-properties fo:font-size=\"10pt\" style:font-name=\"Liberation Sans\" fo:font-family=\"'Liberation Sans'\"/></style:default-style><style:style style:name=\"Default\" style:family=\"table-cell\"/></office:styles><office:automatic-styles><style:page-layout style:name=\"pm1\"/></office:automatic-styles><office:master-styles><style:master-page style:name=\"Default\" style:page-layout-name=\"pm1\"/></office:master-styles></office:document-styles>");
    // Frozen rows and columns: view settings.
    let mut tables_cfg = String::new();
    for sh in &book.sheets {
        if sh.frozen == 0 && sh.frozen_cols == 0 {
            continue;
        }
        let item = |k: &str, t: &str, v: String| format!("<config:config-item config:name=\"{k}\" config:type=\"{t}\">{v}</config:config-item>");
        tables_cfg.push_str(&format!(
            "<config:config-item-map-entry config:name=\"{}\">{}{}{}{}{}{}{}</config:config-item-map-entry>",
            x(&sh.name),
            item("HorizontalSplitMode", "short", if sh.frozen_cols > 0 { "2" } else { "0" }.into()),
            item("VerticalSplitMode", "short", if sh.frozen > 0 { "2" } else { "0" }.into()),
            item("HorizontalSplitPosition", "int", sh.frozen_cols.to_string()),
            item("VerticalSplitPosition", "int", sh.frozen.to_string()),
            item("ActiveSplitRange", "short", "2".into()),
            item("PositionRight", "int", sh.frozen_cols.to_string()),
            item("PositionBottom", "int", sh.frozen.to_string()),
        ));
    }
    let settings = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-settings {NS} office:version=\"1.3\"><office:settings><config:config-item-set config:name=\"ooo:view-settings\"><config:config-item-map-indexed config:name=\"Views\"><config:config-item-map-entry><config:config-item config:name=\"ViewId\" config:type=\"string\">view1</config:config-item><config:config-item-map-named config:name=\"Tables\">{tables_cfg}</config:config-item-map-named></config:config-item-map-entry></config:config-item-map-indexed></config:config-item-set></office:settings></office:document-settings>");
    let manifest = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\"><manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.spreadsheet\"/><manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"settings.xml\" manifest:media-type=\"text/xml\"/></manifest:manifest>";
    let mime = b"application/vnd.oasis.opendocument.spreadsheet";
    // The media type first and stored, as the format asks.
    let first = OutEntry { name: "mimetype".into(), method: 0, crc: crate::collab::markdown::crc32(mime), size: mime.len() as u32, data: mime.to_vec() };
    Ok(write(&[
        first,
        OutEntry::new("content.xml", content.as_bytes()),
        OutEntry::new("styles.xml", styles.as_bytes()),
        OutEntry::new("settings.xml", settings.as_bytes()),
        OutEntry::new("META-INF/manifest.xml", manifest.as_bytes()),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formulas_in_openformula() {
        assert_eq!(formula("=SUM(A1:A3)"), "of:=SUM([.A1:.A3])");
        assert_eq!(formula("=IF(B2>0,\"a,b\",LOG10(C$3))"), "of:=IF([.B2]>0;\"a,b\";LOG10([.C$3]))");
        assert_eq!(formula("='My sheet'!A1+Data!$B$2:C4"), "of:=[$'My sheet'.A1]+[$'Data'.$B$2:$'Data'.C4]");
        assert_eq!(formula("=ABC1(2)+X1"), "of:=ABC1(2)+[.X1]");
        // Back as the editor reads it.
        for f in ["=SUM(A1:A3)", "=IF(B2>0,\"a,b\",LOG10(C$3))", "='My sheet'!A1+Data!$B$2:C4"] {
            let back = crate::odf::formula(&formula(f));
            assert_eq!(back.replace('\'', ""), f.replace('\'', ""), "{f}");
        }
    }

    #[test]
    fn what_is_kept() {
        assert!(ods_keeps(include_bytes!("testdata/libreoffice.ods")));
        assert!(!ods_keeps(include_bytes!("testdata/libreoffice.odt")));
    }

    #[test]
    fn dates_and_formats() {
        assert_eq!(iso_date(45_000.0), "2023-03-15");
        assert_eq!(iso_date(45_000.5), "2023-03-15T12:00:00");
        assert!(matches!(data_style("N1", "0.00%").1, Kind::Percent));
        assert!(matches!(data_style("N1", "dd.mm.yyyy").1, Kind::Date));
        let (xml, k) = data_style("N1", "#,##0.00 €");
        assert!(matches!(k, Kind::Number) && xml.contains("number:grouping=\"true\"") && xml.contains("decimal-places=\"2\"") && xml.contains("€"), "{xml}");
    }

    #[test]
    fn written_and_read_back() {
        let text = "S\t1\tDaten\t1\nC\t1\tA1\tName\tb;bg=FFFF00\nC\t1\tB1\t'0042\t\nC\t1\tA2\t3\tnf=0.00\nC\t1\tA3\t=A2*2\ta=c;v=m\nC\t1\tA4\t0,25\tnf=0%\nC\t1\tC1\tZwei\\nZeilen\tw\nM\t1\tD1:E2\nW\t1\tA\t140\nH\t1\t3\t40\nN\t1\tA1\tAnna\tWichtig\nS\t2\tLeer\n";
        let book = Book::parse(text);
        let mut values = HashMap::new();
        values.insert("1".to_string(), HashMap::from([("A3".to_string(), Value::from(6.0))]));
        let data = write_ods(&book, &values).unwrap();
        assert!(ods_keeps(&data));
        let (back, vals) = crate::odf::read_ods(&data).unwrap();
        let s = &back.sheets[0];
        assert_eq!(s.name, "Daten");
        assert_eq!(back.sheets[1].name, "Leer");
        assert_eq!(s.cells[&(0, 0)].raw, "Name");
        assert!(s.cells[&(0, 0)].style.contains('b') && s.cells[&(0, 0)].style.contains("bg=FFFF00"));
        assert_eq!(s.cells[&(0, 1)].raw, "'0042");
        assert!(s.cells[&(2, 0)].style.contains("v=m"), "{}", s.cells[&(2, 0)].style);
        assert_eq!(s.cells[&(1, 0)].raw, "3");
        assert_eq!(s.cells[&(2, 0)].raw, "=A2*2");
        assert_eq!(vals["1"]["A3"], Value::from(6.0));
        assert_eq!(s.cells[&(3, 0)].raw, "0.25");
        assert!(s.cells[&(3, 0)].style.contains("nf=0%"), "{}", s.cells[&(3, 0)].style);
        assert_eq!(s.cells[&(0, 2)].raw, "Zwei\nZeilen");
        assert_eq!(s.merges, vec![(0, 3, 1, 4)]);
        assert_eq!(s.widths.get(&0), Some(&140));
        assert_eq!(s.heights.get(&2), Some(&40));
        assert_eq!(s.notes.get(&(0, 0)), Some(&("Anna".to_string(), "Wichtig".to_string())));
        assert_eq!(s.frozen, 1);
    }
}
