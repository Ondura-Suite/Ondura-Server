//! Spreadsheets edited in the browser: the text form a workbook takes while
//! people edit it together, and reading and writing the files it comes from
//! (xlsx, csv).
//!
//! The text form has one line per thing, so edits by different people to
//! different cells touch different lines and merge cleanly:
//!
//! ```text
//! S <tab> sheet id <tab> name [<tab> frozen rows [<tab> frozen columns]]
//! C <tab> sheet id <tab> A1 <tab> input <tab> style
//! W <tab> sheet id <tab> column letters <tab> width in px [<tab> h] [<tab> outline level]
//! H <tab> sheet id <tab> row number <tab> height in px [<tab> h] [<tab> outline level]
//! Q <tab> sheet id <tab> orientation <tab> margins <tab> fit <tab> print area   (page setup)
//! D <tab> name <tab> reference                       (a defined name of the workbook)
//! O <tab> outline                                    (outline levels are part of W/H lines)
//! O <tab> names                                      (the file's names are D lines)
//! M <tab> sheet id <tab> A1:B2                       (merged cells)
//! X <tab> sheet id <tab> row|col <tab> at <tab> count <tab> tag
//! A <tab> sheet id <tab> A1:D9 <tab> shown values <tab> hidden rows   (filter)
//! G <tab> sheet id <tab> chart id <tab> JSON          (a chart, see `sheetchart`)
//! O <tab> charts                                     (the file's charts are G lines)
//! I <tab> sheet id <tab> picture id <tab> JSON        (a picture put in, see `sheetchart`)
//! P <tab> sheet id <tab> pivot id <tab> JSON          (a pivot table, see `sheetpivot`)
//! K <tab> sheet id <tab> group id <tab> JSON          (sparklines made in the editor)
//! O <tab> pivots                                     (the file's pivot tables are P lines)
//! ```
//!
//! Inputs are what was typed (`=SUM(A1:A3)` for a formula). Styles are
//! `;`-separated flags: `b`, `i`, `u`, `s` (strike), `w` (wrap), `bd`
//! (thin borders), `a=l|c|r`, `v=t|m|b` (vertical alignment), `fg=RRGGBB`, `bg=RRGGBB`, `nf=<number format>`,
//! `sz=<points>` and `fn=<font>` (where not the default font; with `O fonts`),
//! and `x=<n>`: the cell format of the file the cell came with, which keeps
//! what the editor doesn't show (fonts, sizes, theme colours, …).
//!
//! A width or height may be empty (the default); `h` marks a hidden column
//! or row, which keeps its size for when it is shown again. The outline
//! level (1–7) groups rows or columns; without `O outline` (a session from
//! before) the file's levels are left alone.
//!
//! A `Q` line is a sheet's page setup: orientation `p` or `l`, margins
//! `normal`, `narrow`, `wide` or empty (the file's own), fit `page`,
//! `width` or empty (actual size) and the print area (`A1:F20` or empty).
//! A sheet without a `Q` line keeps the file's settings. `D` lines are the
//! workbook's own names (not those of one sheet, nor built-in ones such as
//! print areas); with `O names` they replace the file's.
//!
//! `X` lines record rows and columns inserted (count > 0) or deleted
//! (count < 0) at a zero-based index, in order. Cells, widths and merges are
//! already moved in the text; the log lets the file writer move what the
//! editor doesn't hold (charts, comments, conditional formats, …).
//! An `A` line is a sheet's filter: its area (header row first), for each
//! filtered column the values still shown (`<column offset>=<value>` with
//! values separated by U+001F, columns by U+001E; values as displayed) and
//! the rows the filter hides (row numbers, comma-separated).
//!
//! Tabs, line breaks and backslashes in fields are written as `\t`, `\n`
//! and `\\`. Line order doesn't matter; for a cell the last line wins.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::xml::{escape as x, Node};
use crate::zipread::Archive;

/// Most cells a workbook may have while edited online.
pub const MAX_CELLS: usize = 200_000;

/// A cell area: first row, first column, last row, last column.
pub type Area = (u32, u32, u32, u32);

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Book {
    pub sheets: Vec<Sheet>,
    pub shifts: Vec<Shift>,
    /// The file's charts the editor can change are `G` lines of the
    /// document (`O <tab> charts`); without it they're left alone.
    pub own_charts: bool,
    /// The file's notes are `N` lines of the document (`O <tab> notes`);
    /// without it they're left alone (see `sheetnotes`).
    pub own_notes: bool,
    /// Cell styles carry font sizes and names (`sz`, `fn`; `O <tab> fonts`);
    /// without it the file's are kept.
    pub own_fonts: bool,
    /// Cell styles carry bordered sides (`bd=…`; `O <tab> borders`); without
    /// it a cell's borders stay as the file has them.
    pub own_borders: bool,
    /// Cell styles carry the vertical alignment (`v=…`; `O <tab> valign`);
    /// without it (a session from before) the file's stays.
    pub own_valign: bool,
    /// The file's pivot tables are `P` lines of the document (`O <tab>
    /// pivots`); without it they're left alone (see `sheetpivot`).
    pub own_pivots: bool,
    /// Outline levels are carried by `W`/`H` lines (`O <tab> outline`).
    pub own_outline: bool,
    /// The workbook's names are `D` lines (`O <tab> names`).
    pub own_names: bool,
    /// Workbook names: name and reference (`Sheet1!$A$1:$B$4`).
    pub names: Vec<(String, String)>,
}

/// A sheet's page setup (see the `Q` line).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PageSetup {
    pub landscape: bool,
    /// `normal`, `narrow`, `wide` or empty (the file's own).
    pub margins: String,
    /// `page`, `width` or empty.
    pub fit: String,
    /// The print area, `A1:F20`, or empty.
    pub area: String,
}

impl PageSetup {
    /// Left/right and top/bottom margins in inches of a preset.
    fn margin_inches(&self) -> Option<(f64, f64)> {
        match self.margins.as_str() {
            "normal" => Some((0.7, 0.75)),
            "narrow" => Some((0.25, 0.75)),
            "wide" => Some((1.0, 1.0)),
            _ => None,
        }
    }

    /// The `pageMargins` element (prefix `p`), or `None` for the file's own.
    pub(crate) fn margins_xml(&self, p: &str) -> Option<String> {
        let (lr, tb) = self.margin_inches()?;
        Some(format!("<{p}pageMargins left=\"{lr}\" right=\"{lr}\" top=\"{tb}\" bottom=\"{tb}\" header=\"0.3\" footer=\"0.3\"/>"))
    }

    /// `pageSetup` attributes this owns: orientation and fitting.
    pub(crate) fn setup_attrs(&self) -> Vec<(String, String)> {
        let mut a = vec![("orientation".to_string(), if self.landscape { "landscape" } else { "portrait" }.to_string())];
        match self.fit.as_str() {
            "page" => a.extend([("fitToWidth".to_string(), "1".to_string()), ("fitToHeight".to_string(), "1".to_string())]),
            "width" => a.extend([("fitToWidth".to_string(), "1".to_string()), ("fitToHeight".to_string(), "0".to_string())]),
            _ => {}
        }
        a
    }

    /// Margins as the presets name them (empty when none fits).
    fn preset_of(lr: f64, tb: f64) -> String {
        let near = |a: f64, b: f64| (a - b).abs() < 0.02;
        for (n, l, t) in [("normal", 0.7, 0.75), ("narrow", 0.25, 0.75), ("wide", 1.0, 1.0)] {
            if near(lr, l) && near(tb, t) {
                return n.to_string();
            }
        }
        String::new()
    }

    fn line(&self, sheet: &str) -> String {
        format!("Q\t{sheet}\t{}\t{}\t{}\t{}", if self.landscape { "l" } else { "p" }, self.margins, self.fit, self.area)
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Sheet {
    pub id: String,
    pub name: String,
    pub frozen: u32,
    /// Frozen columns at the left.
    pub frozen_cols: u32,
    /// (row, column), zero-based.
    pub cells: BTreeMap<(u32, u32), Cell>,
    /// Column → width in px.
    pub widths: BTreeMap<u32, u32>,
    /// Row → height in px (rows with their own height).
    pub heights: BTreeMap<u32, u32>,
    pub hidden_rows: BTreeSet<u32>,
    pub hidden_cols: BTreeSet<u32>,
    /// Merged areas (first row, first column, last row, last column).
    pub merges: Vec<(u32, u32, u32, u32)>,
    pub filter: Option<Filter>,
    /// Charts made in the editor.
    pub charts: Vec<NewChart>,
    /// Pictures put in in the editor (`src` an upload, `from`, `w`, `h`).
    pub pictures: Vec<NewChart>,
    /// Cell notes: (row, column) → (author, text).
    pub notes: BTreeMap<(u32, u32), (String, String)>,
    /// Dropdown lists made in the editor: area and values.
    pub lists: Vec<(Area, Vec<String>)>,
    /// Conditional formats made in the editor: id and
    /// `{ ranges: [[r1, c1, r2, c2]], rules: [RULE] }` (rules as `sheetlook` shows them).
    pub formats: Vec<NewChart>,
    /// Pivot tables standing on the sheet (see `sheetpivot`).
    pub pivots: Vec<NewChart>,
    /// Sparkline groups made in the editor:
    /// `{ type: line|column|stacked, color, markers, items: [[data, cell]] }`.
    pub sparks: Vec<NewChart>,
    /// Outline levels (1–7) of grouped rows and columns.
    pub row_levels: BTreeMap<u32, u8>,
    pub col_levels: BTreeMap<u32, u8>,
    /// Page setup; `None` keeps the file's.
    pub page: Option<PageSetup>,
}

/// A chart made in the editor (see `sheetchart`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct NewChart {
    pub id: String,
    pub spec: Value,
}

/// A sheet's filter (autoFilter).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Filter {
    /// Area: first row (the headers), first column, last row, last column.
    pub area: (u32, u32, u32, u32),
    /// Column offset in the area → the values shown.
    pub shown: BTreeMap<u32, Vec<String>>,
    /// Rows the filter hides (zero-based).
    pub hidden: BTreeSet<u32>,
}

const FRS: char = '\u{1e}';
const FUS: char = '\u{1f}';

impl Sheet {
    /// Hidden by hand or by the filter.
    pub(crate) fn row_hidden(&self, r: u32) -> bool {
        self.hidden_rows.contains(&r) || self.filter.as_ref().is_some_and(|f| f.hidden.contains(&r))
    }

    /// Rows hidden by hand or by the filter.
    pub(crate) fn all_hidden_rows(&self) -> BTreeSet<u32> {
        let mut out = self.hidden_rows.clone();
        if let Some(f) = &self.filter {
            out.extend(f.hidden.iter().copied());
        }
        out
    }
}

impl Filter {
    fn parse(area: &str, cols: &str, rows: &str) -> Option<Filter> {
        let (a, b) = area.split_once(':')?;
        let ((r1, c1), (r2, c2)) = (parse_ref(a)?, parse_ref(b)?);
        let shown = unesc(cols)
            .split(FRS)
            .filter_map(|c| c.split_once('='))
            .filter_map(|(k, v)| Some((k.parse::<u32>().ok()?, v.split(FUS).map(str::to_string).collect())))
            .collect();
        let hidden = rows.split(',').filter_map(|r| r.trim().parse::<u32>().ok()?.checked_sub(1)).filter(|r| *r > r1.min(r2) && *r <= 1_048_575).take(1_048_576).collect();
        Some(Filter { area: (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)), shown, hidden })
    }

    fn line(&self, sheet: &str) -> String {
        let (r1, c1, r2, c2) = self.area;
        let cols: Vec<String> = self.shown.iter().map(|(c, v)| format!("{c}={}", v.iter().map(|x| x.replace([FRS, FUS], " ")).collect::<Vec<_>>().join(&FUS.to_string()))).collect();
        let rows: Vec<String> = self.hidden.iter().map(|r| (r + 1).to_string()).collect();
        format!("A\t{sheet}\t{}:{}\t{}\t{}", cell_name(r1, c1), cell_name(r2, c2), esc(&cols.join(&FRS.to_string())), rows.join(","))
    }

    /// The `autoFilter` element (with prefix `p`).
    pub(crate) fn xml(&self, p: &str) -> String {
        let (r1, c1, r2, c2) = self.area;
        let mut out = format!("<{p}autoFilter ref=\"{}:{}\"", cell_name(r1, c1), cell_name(r2, c2));
        if self.shown.is_empty() {
            return out + "/>";
        }
        out.push('>');
        for (c, vals) in &self.shown {
            out.push_str(&format!("<{p}filterColumn colId=\"{c}\"><{p}filters{}>", if vals.iter().any(String::is_empty) { " blank=\"1\"" } else { "" }));
            for v in vals.iter().filter(|v| !v.is_empty()) {
                out.push_str(&format!("<{p}filter val=\"{}\"/>", x(v)));
            }
            out.push_str(&format!("</{p}filters></{p}filterColumn>"));
        }
        out + &format!("</{p}autoFilter>")
    }

    /// The file's filter of a worksheet, taking the rows it hides from `hidden_rows`.
    fn read(ws: &Node, hidden_rows: &mut BTreeSet<u32>) -> Option<Filter> {
        let af = ws.child("autoFilter")?;
        let (a, b) = attr(af, "ref")?.split_once(':').or_else(|| attr(af, "ref").map(|r| (r, r)))?;
        let ((r1, c1), (r2, c2)) = (parse_ref(a)?, parse_ref(b)?);
        let mut f = Filter { area: (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)), ..Default::default() };
        for fc in af.children_named("filterColumn") {
            let Some(col) = attr(fc, "colId").and_then(|v| v.parse::<u32>().ok()) else { continue };
            let Some(fl) = fc.child("filters") else { continue };
            let mut vals: Vec<String> = fl.children_named("filter").filter_map(|v| attr(v, "val").map(str::to_string)).collect();
            if attr(fl, "blank").is_some_and(truthy) {
                vals.push(String::new());
            }
            f.shown.insert(col, vals);
        }
        if !f.shown.is_empty() {
            f.hidden = hidden_rows.iter().copied().filter(|r| *r > f.area.0).collect();
            hidden_rows.retain(|r| !f.hidden.contains(r));
        }
        Some(f)
    }
}

/// Rows or columns inserted (n > 0) or deleted (n < 0) on a sheet.
#[derive(Debug, Clone, PartialEq)]
pub struct Shift {
    pub sheet: String,
    pub rows: bool,
    pub at: u32,
    pub n: i64,
    pub tag: String,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Cell {
    pub raw: String,
    pub style: String,
}

// ------------------------------------------------------------ references

/// Column letters for a zero-based column (0 → A, 26 → AA).
pub fn col_name(mut c: u32) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

/// Zero-based column of column letters.
pub fn col_index(letters: &str) -> Option<u32> {
    if letters.is_empty() || letters.len() > 3 || !letters.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let n = letters.bytes().fold(0u32, |acc, b| acc * 26 + (b.to_ascii_uppercase() - b'A' + 1) as u32);
    n.checked_sub(1)
}

/// "B12" → (row 11, column 1).
pub fn parse_ref(r: &str) -> Option<(u32, u32)> {
    let r = r.replace('$', "");
    let split = r.find(|c: char| c.is_ascii_digit())?;
    let col = col_index(&r[..split])?;
    let row: u32 = r[split..].parse().ok()?;
    Some((row.checked_sub(1)?, col))
}

pub fn cell_name(row: u32, col: u32) -> String {
    format!("{}{}", col_name(col), row + 1)
}

/// Move the relative references of a formula by rows and columns (to expand
/// shared formulas). Strings and quoted sheet names are left alone; `$`
/// keeps a part fixed.
pub fn shift_formula(f: &str, dr: i64, dc: i64) -> String {
    let b: Vec<char> = f.chars().collect();
    let mut out = String::with_capacity(f.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == '"' || c == '\'' {
            let q = c;
            out.push(c);
            i += 1;
            while i < b.len() {
                out.push(b[i]);
                i += 1;
                if b[i - 1] == q {
                    if i < b.len() && b[i] == q {
                        out.push(q);
                        i += 1;
                        continue;
                    }
                    break;
                }
            }
            continue;
        }
        let prev_word = i > 0 && (b[i - 1].is_alphanumeric() || b[i - 1] == '_' || b[i - 1] == '.');
        if !prev_word && (c == '$' || c.is_ascii_alphabetic()) {
            // [$]letters[$]digits not followed by a word character or '('.
            let mut j = i;
            let col_abs = b[j] == '$';
            if col_abs {
                j += 1;
            }
            let ls = j;
            while j < b.len() && b[j].is_ascii_alphabetic() {
                j += 1;
            }
            let letters: String = b[ls..j].iter().collect();
            let row_abs = j < b.len() && b[j] == '$';
            if row_abs {
                j += 1;
            }
            let ds = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let digits: String = b[ds..j].iter().collect();
            let ends = j >= b.len() || !(b[j].is_alphanumeric() || b[j] == '_' || b[j] == '(' || b[j] == '!');
            if !letters.is_empty() && letters.len() <= 3 && !digits.is_empty() && ends
                && let (Some(col), Ok(row)) = (col_index(&letters), digits.parse::<u32>())
            {
                let col = if col_abs { col as i64 } else { col as i64 + dc };
                let row = if row_abs { i64::from(row) } else { i64::from(row) + dr };
                if col < 0 || row < 1 {
                    out.push_str("#REF!");
                } else {
                    out.push_str(&format!("{}{}{}{}", if col_abs { "$" } else { "" }, col_name(col as u32), if row_abs { "$" } else { "" }, row));
                }
                i = j;
                continue;
            }
            // Not a reference: copy the word as it is.
            let mut k = i;
            while k < b.len() && (b[k].is_alphanumeric() || b[k] == '_' || b[k] == '.' || b[k] == '$') {
                out.push(b[k]);
                k += 1;
            }
            i = k.max(i + 1);
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

// ------------------------------------------------------------ text form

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

/// An outline level field: 1–7, or none.
fn level_of(v: Option<&&str>) -> Option<u8> {
    v.and_then(|v| v.parse::<u8>().ok()).filter(|l| (1..=7).contains(l))
}

/// A name the workbook can hold: a letter, `_` or `\\` first, then letters,
/// digits, `_` and `.`, not a cell reference and not a built-in name.
pub(crate) fn valid_name(n: &str) -> bool {
    let mut ch = n.chars();
    let Some(first) = ch.next() else { return false };
    (first.is_alphabetic() || first == '_' || first == '\\')
        && n.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '\\')
        && n.chars().count() <= 255
        && parse_ref(n).is_none()
        && !n.to_ascii_lowercase().starts_with("_xlnm.")
        && !matches!(n.to_ascii_uppercase().as_str(), "R" | "C" | "TRUE" | "FALSE")
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\r', "").replace('\n', "\\n")
}

impl Book {
    /// Read the text form. Unknown lines are skipped.
    pub fn parse(text: &str) -> Book {
        let mut book = Book::default();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut sheet = |book: &mut Book, id: &str| -> usize {
            if let Some(&i) = index.get(id) {
                return i;
            }
            book.sheets.push(Sheet { id: id.to_string(), name: format!("Sheet{}", book.sheets.len() + 1), ..Default::default() });
            index.insert(id.to_string(), book.sheets.len() - 1);
            book.sheets.len() - 1
        };
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["S", id, name, rest @ ..] => {
                    let i = sheet(&mut book, id);
                    book.sheets[i].name = unesc(name);
                    book.sheets[i].frozen = rest.first().and_then(|v| v.parse().ok()).unwrap_or(0);
                    book.sheets[i].frozen_cols = rest.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
                }
                ["C", id, r, raw, rest @ ..] => {
                    let Some(pos) = parse_ref(r) else { continue };
                    let i = sheet(&mut book, id);
                    let style = rest.first().map(|s| unesc(s)).unwrap_or_default();
                    let raw = unesc(raw);
                    if raw.is_empty() && style.is_empty() {
                        book.sheets[i].cells.remove(&pos);
                    } else {
                        book.sheets[i].cells.insert(pos, Cell { raw, style });
                    }
                }
                ["W", id, col, px, rest @ ..] => {
                    let Some(c) = col_index(col) else { continue };
                    let i = sheet(&mut book, id);
                    let sh = &mut book.sheets[i];
                    match px.parse::<u32>() {
                        Ok(w) => {
                            sh.widths.insert(c, w.clamp(16, 1000));
                        }
                        Err(_) => {
                            sh.widths.remove(&c);
                        }
                    }
                    if rest.first() == Some(&"h") {
                        sh.hidden_cols.insert(c);
                    } else {
                        sh.hidden_cols.remove(&c);
                    }
                    match level_of(rest.get(1)) {
                        Some(l) => sh.col_levels.insert(c, l),
                        None => sh.col_levels.remove(&c),
                    };
                }
                ["H", id, row, px, rest @ ..] => {
                    let Some(r) = row.parse::<u32>().ok().and_then(|r| r.checked_sub(1)) else { continue };
                    let i = sheet(&mut book, id);
                    let sh = &mut book.sheets[i];
                    match px.parse::<u32>() {
                        Ok(h) => {
                            sh.heights.insert(r, h.clamp(4, 1000));
                        }
                        Err(_) => {
                            sh.heights.remove(&r);
                        }
                    }
                    if rest.first() == Some(&"h") {
                        sh.hidden_rows.insert(r);
                    } else {
                        sh.hidden_rows.remove(&r);
                    }
                    match level_of(rest.get(1)) {
                        Some(l) => sh.row_levels.insert(r, l),
                        None => sh.row_levels.remove(&r),
                    };
                }
                ["M", id, area, ..] => {
                    let Some((a, b)) = area.split_once(':') else { continue };
                    let (Some((r1, c1)), Some((r2, c2))) = (parse_ref(a), parse_ref(b)) else { continue };
                    let m = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                    let i = sheet(&mut book, id);
                    if !book.sheets[i].merges.contains(&m) {
                        book.sheets[i].merges.push(m);
                    }
                }
                ["A", id, area, rest @ ..] => {
                    let i = sheet(&mut book, id);
                    book.sheets[i].filter = Filter::parse(area, rest.first().unwrap_or(&""), rest.get(1).unwrap_or(&""));
                }
                ["O", "charts", ..] => book.own_charts = true,
                ["O", "notes", ..] => book.own_notes = true,
                ["O", "fonts", ..] => book.own_fonts = true,
                ["O", "borders", ..] => book.own_borders = true,
                ["O", "valign", ..] => book.own_valign = true,
                ["O", "pivots", ..] => book.own_pivots = true,
                ["O", "outline", ..] => book.own_outline = true,
                ["O", "names", ..] => book.own_names = true,
                ["Q", id, o, rest @ ..] => {
                    let i = sheet(&mut book, id);
                    let pick = |v: Option<&&str>, ok: &[&str]| v.filter(|v| ok.contains(v)).map(|v| v.to_string()).unwrap_or_default();
                    let area = rest.get(2).map(|a| a.trim().to_ascii_uppercase()).filter(|a| {
                        let (x, y) = a.split_once(':').unwrap_or((a, a));
                        parse_ref(x).is_some() && parse_ref(y).is_some()
                    });
                    book.sheets[i].page = Some(PageSetup { landscape: *o == "l", margins: pick(rest.first(), &["normal", "narrow", "wide"]), fit: pick(rest.get(1), &["page", "width"]), area: area.unwrap_or_default() });
                }
                ["D", name, reference, ..] => {
                    let name = unesc(name);
                    let reference = unesc(reference);
                    book.names.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
                    if valid_name(&name) && !reference.trim().is_empty() && book.names.len() < 1000 {
                        book.names.push((name, reference.trim().trim_start_matches('=').to_string()));
                    }
                }
                ["P", id, pid, json, ..] => {
                    let Ok(spec) = serde_json::from_str::<Value>(&unesc(json)) else { continue };
                    let i = sheet(&mut book, id);
                    let list = &mut book.sheets[i].pivots;
                    list.retain(|c| c.id != *pid);
                    if list.len() < 100 {
                        list.push(NewChart { id: pid.to_string(), spec });
                    }
                }
                ["K", id, kid, json, ..] => {
                    let Ok(spec) = serde_json::from_str::<Value>(&unesc(json)) else { continue };
                    let i = sheet(&mut book, id);
                    let list = &mut book.sheets[i].sparks;
                    list.retain(|c| c.id != *kid);
                    if spec.get("items").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) && list.len() < 200 {
                        list.push(NewChart { id: kid.to_string(), spec });
                    }
                }
                ["F", id, fid, json, ..] => {
                    let Ok(spec) = serde_json::from_str::<Value>(&unesc(json)) else { continue };
                    let i = sheet(&mut book, id);
                    let list = &mut book.sheets[i].formats;
                    list.retain(|c| c.id != *fid);
                    if list.len() < 200 {
                        list.push(NewChart { id: fid.to_string(), spec });
                    }
                }
                ["V", id, area, values, ..] => {
                    let Some((a, b)) = area.split_once(':').or(Some((area, area))) else { continue };
                    let (Some((r1, c1)), Some((r2, c2))) = (parse_ref(a), parse_ref(b)) else { continue };
                    let ar = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                    let i = sheet(&mut book, id);
                    let vals: Vec<String> = unesc(values).split('\u{1f}').filter(|v| !v.is_empty()).map(str::to_string).collect();
                    let lists = &mut book.sheets[i].lists;
                    lists.retain(|(x, _)| *x != ar);
                    if !vals.is_empty() && lists.len() < 1000 {
                        lists.push((ar, vals));
                    }
                }
                ["N", id, cell, author, text, ..] => {
                    let Some((r, c)) = parse_ref(cell) else { continue };
                    let i = sheet(&mut book, id);
                    let text = unesc(text);
                    if text.is_empty() {
                        book.sheets[i].notes.remove(&(r, c));
                    } else if book.sheets[i].notes.len() < 10_000 {
                        book.sheets[i].notes.insert((r, c), (unesc(author), text));
                    }
                }
                ["I", id, pic, json, ..] => {
                    let Ok(spec) = serde_json::from_str::<Value>(&unesc(json)) else { continue };
                    let i = sheet(&mut book, id);
                    let pics = &mut book.sheets[i].pictures;
                    pics.retain(|c| c.id != *pic);
                    if pics.len() < 100 {
                        pics.push(NewChart { id: pic.to_string(), spec });
                    }
                }
                ["G", id, chart, json, ..] => {
                    let Ok(spec) = serde_json::from_str::<Value>(&unesc(json)) else { continue };
                    let i = sheet(&mut book, id);
                    let charts = &mut book.sheets[i].charts;
                    charts.retain(|c| c.id != *chart);
                    if charts.len() < 100 {
                        charts.push(NewChart { id: chart.to_string(), spec });
                    }
                }
                ["X", id, axis, at, n, rest @ ..] => {
                    let (Ok(at), Ok(n)) = (at.parse::<u32>(), n.parse::<i64>()) else { continue };
                    if n == 0 || n.abs() > 1_048_576 {
                        continue;
                    }
                    book.shifts.push(Shift { sheet: id.to_string(), rows: *axis == "row", at, n, tag: rest.first().unwrap_or(&"").to_string() });
                }
                _ => {}
            }
        }
        book
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        if self.own_charts {
            out.push_str("O\tcharts\n");
        }
        if self.own_notes {
            out.push_str("O\tnotes\n");
        }
        if self.own_fonts {
            out.push_str("O\tfonts\n");
        }
        if self.own_borders {
            out.push_str("O\tborders\n");
        }
        if self.own_valign {
            out.push_str("O\tvalign\n");
        }
        if self.own_pivots {
            out.push_str("O\tpivots\n");
        }
        if self.own_outline {
            out.push_str("O\toutline\n");
        }
        if self.own_names {
            out.push_str("O\tnames\n");
        }
        for (n, r) in &self.names {
            out.push_str(&format!("D\t{}\t{}\n", esc(n), esc(r)));
        }
        for s in &self.sheets {
            out.push_str(&format!("S\t{}\t{}", s.id, esc(&s.name)));
            if s.frozen > 0 || s.frozen_cols > 0 {
                out.push_str(&format!("\t{}", s.frozen));
            }
            if s.frozen_cols > 0 {
                out.push_str(&format!("\t{}", s.frozen_cols));
            }
            out.push('\n');
            if let Some(pg) = &s.page {
                out.push_str(&pg.line(&s.id));
                out.push('\n');
            }
            let flags = |hidden: bool, level: Option<&u8>| match level {
                Some(l) => format!("\t{}\t{l}", if hidden { "h" } else { "" }),
                None if hidden => "\th".to_string(),
                None => String::new(),
            };
            let cols: BTreeSet<u32> = s.widths.keys().chain(s.hidden_cols.iter()).chain(s.col_levels.keys()).copied().collect();
            for c in cols {
                let w = s.widths.get(&c).map(|w| w.to_string()).unwrap_or_default();
                out.push_str(&format!("W\t{}\t{}\t{w}{}\n", s.id, col_name(c), flags(s.hidden_cols.contains(&c), s.col_levels.get(&c))));
            }
            let rows: BTreeSet<u32> = s.heights.keys().chain(s.hidden_rows.iter()).chain(s.row_levels.keys()).copied().collect();
            for r in rows {
                let h = s.heights.get(&r).map(|h| h.to_string()).unwrap_or_default();
                out.push_str(&format!("H\t{}\t{}\t{h}{}\n", s.id, r + 1, flags(s.hidden_rows.contains(&r), s.row_levels.get(&r))));
            }
            for (r1, c1, r2, c2) in &s.merges {
                out.push_str(&format!("M\t{}\t{}:{}\n", s.id, cell_name(*r1, *c1), cell_name(*r2, *c2)));
            }
            if let Some(f) = &s.filter {
                out.push_str(&f.line(&s.id));
                out.push('\n');
            }
            for c in &s.charts {
                out.push_str(&format!("G\t{}\t{}\t{}\n", s.id, c.id, esc(&c.spec.to_string())));
            }
            for c in &s.pictures {
                out.push_str(&format!("I\t{}\t{}\t{}\n", s.id, c.id, esc(&c.spec.to_string())));
            }
            for f in &s.formats {
                out.push_str(&format!("F\t{}\t{}\t{}\n", s.id, f.id, esc(&f.spec.to_string())));
            }
            for p in &s.pivots {
                out.push_str(&format!("P\t{}\t{}\t{}\n", s.id, p.id, esc(&p.spec.to_string())));
            }
            for k in &s.sparks {
                out.push_str(&format!("K\t{}\t{}\t{}\n", s.id, k.id, esc(&k.spec.to_string())));
            }
            for ((r1, c1, r2, c2), vals) in &s.lists {
                out.push_str(&format!("V\t{}\t{}:{}\t{}\n", s.id, cell_name(*r1, *c1), cell_name(*r2, *c2), esc(&vals.join("\u{1f}"))));
            }
            for ((r, c), (a, t)) in &s.notes {
                out.push_str(&format!("N\t{}\t{}\t{}\t{}\n", s.id, cell_name(*r, *c), esc(a), esc(t)));
            }
            for ((r, c), cell) in &s.cells {
                out.push_str(&format!("C\t{}\t{}\t{}\t{}\n", s.id, cell_name(*r, *c), esc(&cell.raw), esc(&cell.style)));
            }
        }
        for x in &self.shifts {
            out.push_str(&format!("X\t{}\t{}\t{}\t{}\t{}\n", x.sheet, if x.rows { "row" } else { "col" }, x.at, x.n, x.tag));
        }
        out
    }

    pub fn cell_count(&self) -> usize {
        self.sheets.iter().map(|s| s.cells.len()).sum()
    }

    /// A workbook with one empty sheet.
    pub fn empty(sheet_name: &str) -> Book {
        Book { sheets: vec![Sheet { id: "1".into(), name: sheet_name.into(), ..Default::default() }], ..Default::default() }
    }
}

// ------------------------------------------------------------ styles

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Style {
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strike: bool,
    pub(crate) wrap: bool,
    /// Bordered sides in the order t, b, l, r: lower case thin, upper case
    /// medium (`tblr` is a thin box).
    pub(crate) border: String,
    pub(crate) align: Option<char>,
    /// Vertical alignment: `t`, `m` or `b` (none: the file's default, bottom).
    pub(crate) valign: Option<char>,
    pub(crate) fg: Option<String>,
    pub(crate) bg: Option<String>,
    pub(crate) numfmt: Option<String>,
    /// Font size in points and font name, when not the workbook's default.
    pub(crate) size: Option<String>,
    pub(crate) font: Option<String>,
}

impl Style {
    pub(crate) fn parse(s: &str) -> Style {
        let mut st = Style::default();
        for part in s.split(';').filter(|p| !p.is_empty()) {
            match part.split_once('=') {
                Some(("a", v)) => st.align = v.chars().next().filter(|c| "lcr".contains(*c)),
                Some(("v", v)) => st.valign = v.chars().next().filter(|c| "tmb".contains(*c)),
                Some(("fg", v)) => st.fg = hex6(v),
                Some(("bg", v)) => st.bg = hex6(v),
                Some(("nf", v)) if !v.is_empty() => st.numfmt = Some(v.to_string()),
                Some(("bd", v)) => st.border = border_sides(v),
                Some(("sz", v)) => st.size = font_size(v),
                Some(("fn", v)) => st.font = Some(v.trim()).filter(|v| !v.is_empty() && v.len() <= 60 && !v.contains(['"', '<', '>', '&'])).map(str::to_string),
                Some(_) => {}
                None => match part {
                    "b" => st.bold = true,
                    "i" => st.italic = true,
                    "u" => st.underline = true,
                    "s" => st.strike = true,
                    "w" => st.wrap = true,
                    "bd" => st.border = "tblr".into(),
                    _ => {}
                },
            }
        }
        st
    }

    pub(crate) fn text(&self) -> String {
        let mut p: Vec<String> = Vec::new();
        for (on, k) in [(self.bold, "b"), (self.italic, "i"), (self.underline, "u"), (self.strike, "s"), (self.wrap, "w"), (self.border == "tblr", "bd")] {
            if on {
                p.push(k.into());
            }
        }
        if !self.border.is_empty() && self.border != "tblr" {
            p.push(format!("bd={}", self.border));
        }
        if let Some(a) = self.align {
            p.push(format!("a={a}"));
        }
        if let Some(v) = self.valign {
            p.push(format!("v={v}"));
        }
        if let Some(c) = &self.fg {
            p.push(format!("fg={c}"));
        }
        if let Some(c) = &self.bg {
            p.push(format!("bg={c}"));
        }
        if let Some(n) = &self.numfmt {
            // ';' separates style parts, so a format with sections keeps only the first.
            p.push(format!("nf={}", n.split(';').next().unwrap_or("")));
        }
        if let Some(z) = &self.size {
            p.push(format!("sz={z}"));
        }
        if let Some(f) = &self.font {
            p.push(format!("fn={f}"));
        }
        p.join(";")
    }
}

/// The xlsx name of a vertical alignment (`t`, `m`, `b`).
pub(crate) fn valign_xml(v: char) -> &'static str {
    match v {
        't' => "top",
        'm' => "center",
        _ => "bottom",
    }
}

/// Bordered sides as the style keeps them: each of t, b, l, r once, in that
/// order, upper case for medium lines.
pub(crate) fn border_sides(v: &str) -> String {
    "tblr".chars().filter_map(|side| v.chars().find(|c| c.to_ascii_lowercase() == side)).collect()
}

/// A border element for bordered sides (`p` the prefix).
pub(crate) fn border_xml(p: &str, sides: &str) -> String {
    let side = |name: &str, k: char| match sides.chars().find(|c| c.to_ascii_lowercase() == k) {
        Some(c) => format!("<{p}{name} style=\"{}\"><{p}color auto=\"1\"/></{p}{name}>", if c.is_ascii_uppercase() { "medium" } else { "thin" }),
        None => format!("<{p}{name}/>"),
    };
    format!("<{p}border>{}{}{}{}<{p}diagonal/></{p}border>", side("left", 'l'), side("right", 'r'), side("top", 't'), side("bottom", 'b'))
}

/// A font size in points (1–409), as written.
pub(crate) fn font_size(v: &str) -> Option<String> {
    let n: f64 = v.trim().parse().ok()?;
    (1.0..=409.0).contains(&n).then(|| format!("{}", (n * 2.0).round() / 2.0))
}

fn hex6(v: &str) -> Option<String> {
    let v = v.trim_start_matches('#');
    let v = if v.len() == 8 { v.get(2..)? } else { v };
    (v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| v.to_ascii_uppercase())
}

/// Number formats Excel knows by number.
pub(crate) const BUILTIN_FORMATS: [(u32, &str); 18] = [
    (1, "0"),
    (2, "0.00"),
    (3, "#,##0"),
    (4, "#,##0.00"),
    (9, "0%"),
    (10, "0.00%"),
    (11, "0.00E+00"),
    (14, "dd.mm.yyyy"),
    (15, "d-mmm-yy"),
    (16, "d-mmm"),
    (17, "mmm-yy"),
    (18, "h:mm AM/PM"),
    (19, "h:mm:ss AM/PM"),
    (20, "hh:mm"),
    (21, "hh:mm:ss"),
    (22, "dd.mm.yyyy hh:mm"),
    (45, "mm:ss"),
    (49, "@"),
];

// ------------------------------------------------------------ xlsx reading

fn attr<'a>(n: &'a Node, k: &str) -> Option<&'a str> {
    n.attr(k)
}

/// All text below a node (rich text runs), skipping phonetic hints.
fn all_text(n: &Node) -> String {
    if n.name == "rPh" {
        return String::new();
    }
    if n.name == "t" {
        return n.text.clone();
    }
    n.children.iter().map(all_text).collect()
}

pub(crate) fn part_path(base: &str, target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop();
    for seg in target.split('/') {
        match seg {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub(crate) fn parse_xml(zip: &Archive, name: &str) -> Result<Option<Node>> {
    match zip.text(name)? {
        Some(t) => Ok(Some(Node::parse_within(&t, crate::xml::MAX_DOCUMENT).map_err(|e| anyhow!("{name}: {e}"))?)),
        None => Ok(None),
    }
}

/// Styles of an xlsx file, as style strings by cell format index.
pub(crate) fn xlsx_styles(zip: &Archive) -> Result<Vec<String>> {
    let Some(doc) = parse_xml(zip, "xl/styles.xml")? else { return Ok(Vec::new()) };
    let Some(root) = doc.child("styleSheet") else { return Ok(Vec::new()) };
    let mut fmts: HashMap<u32, String> = BUILTIN_FORMATS.iter().map(|(i, f)| (*i, f.to_string())).collect();
    if let Some(n) = root.child("numFmts") {
        for f in n.children_named("numFmt") {
            if let (Some(id), Some(code)) = (attr(f, "numFmtId").and_then(|v| v.parse().ok()), attr(f, "formatCode")) {
                fmts.insert(id, code.to_string());
            }
        }
    }
    let rgb = |n: Option<&Node>| n.and_then(|c| attr(c, "rgb")).and_then(hex6);
    // Sizes and names are given where they differ from the default font's.
    let val = |font: &Node, k: &str| font.child(k).and_then(|c| attr(c, "val")).map(str::to_string);
    let first = root.child("fonts").and_then(|f| f.children_named("font").next());
    let (def_sz, def_name) = (first.and_then(|f| val(f, "sz")).and_then(|v| font_size(&v)), first.and_then(|f| val(f, "name")));
    let fonts: Vec<Style> = root
        .child("fonts")
        .map(|f| {
            f.children_named("font")
                .map(|font| {
                    let on = |k: &str| font.child(k).is_some_and(|c| attr(c, "val").is_none_or(|v| v != "0" && v != "false" && v != "none"));
                    Style {
                        bold: on("b"),
                        italic: on("i"),
                        underline: on("u"),
                        strike: on("strike"),
                        fg: rgb(font.child("color")).filter(|c| c != "000000"),
                        size: val(font, "sz").and_then(|v| font_size(&v)).filter(|v| Some(v) != def_sz.as_ref()),
                        font: val(font, "name").filter(|v| Some(v) != def_name.as_ref()),
                        ..Default::default()
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let fills: Vec<Option<String>> = root
        .child("fills")
        .map(|f| {
            f.children_named("fill")
                .map(|fill| fill.child("patternFill").filter(|p| attr(p, "patternType").is_some_and(|t| t != "none")).and_then(|p| rgb(p.child("fgColor"))))
                .collect()
        })
        .unwrap_or_default();
    let borders: Vec<String> = root
        .child("borders")
        .map(|b| {
            b.children_named("border")
                .map(|br| {
                    let mut out = String::new();
                    for (name, k) in [("top", 't'), ("bottom", 'b'), ("left", 'l'), ("right", 'r')] {
                        if let Some(style) = br.child(name).and_then(|n| attr(n, "style")).filter(|s| *s != "none") {
                            out.push(if matches!(style, "medium" | "thick" | "double" | "mediumDashed" | "mediumDashDot" | "mediumDashDotDot" | "slantDashDot") { k.to_ascii_uppercase() } else { k });
                        }
                    }
                    out
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    if let Some(xfs) = root.child("cellXfs") {
        for xf in xfs.children_named("xf") {
            let idx = |k: &str| attr(xf, k).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
            let mut st = fonts.get(idx("fontId")).cloned().unwrap_or_default();
            st.bg = fills.get(idx("fillId")).cloned().flatten();
            st.border = borders.get(idx("borderId")).cloned().unwrap_or_default();
            let nf = idx("numFmtId") as u32;
            if nf != 0 {
                st.numfmt = fmts.get(&nf).cloned().filter(|f| f != "General");
            }
            if let Some(al) = xf.child("alignment") {
                st.align = match attr(al, "horizontal") {
                    Some("center") | Some("centerContinuous") => Some('c'),
                    Some("right") => Some('r'),
                    Some("left") => Some('l'),
                    _ => None,
                };
                st.wrap = attr(al, "wrapText").is_some_and(|v| v == "1" || v == "true");
                st.valign = match attr(al, "vertical") {
                    Some("top") => Some('t'),
                    Some("center") => Some('m'),
                    Some("bottom") => Some('b'),
                    _ => None,
                };
            }
            out.push(st.text());
        }
    }
    Ok(out)
}

/// Read an xlsx workbook.
pub fn read_xlsx(data: &[u8]) -> Result<Book> {
    let zip = Archive::open(data)?;
    let wb = parse_xml(&zip, "xl/workbook.xml")?.ok_or_else(|| anyhow!("not a spreadsheet"))?;
    let rels = parse_xml(&zip, "xl/_rels/workbook.xml.rels")?;
    let targets: HashMap<String, String> = rels
        .iter()
        .flat_map(|r| r.find("Relationships").map(|rs| rs.children_named("Relationship").collect::<Vec<_>>()).unwrap_or_default())
        .filter_map(|r| Some((attr(r, "Id")?.to_string(), part_path("xl/workbook.xml", attr(r, "Target")?))))
        .collect();
    let shared: Vec<String> = match parse_xml(&zip, "xl/sharedStrings.xml")? {
        Some(doc) => doc.find("sst").map(|s| s.children_named("si").map(all_text).collect()).unwrap_or_default(),
        None => Vec::new(),
    };
    let styles = xlsx_styles(&zip)?;
    let mut book = Book::default();
    let mut count = 0usize;
    let sheets: Vec<&Node> = wb.find("sheets").map(|s| s.children_named("sheet").collect()).unwrap_or_default();
    // Names: the workbook's own, and the sheets' print areas.
    let mut print_areas: HashMap<usize, String> = HashMap::new();
    for d in wb.find("definedNames").map(|d| d.children_named("definedName").collect::<Vec<_>>()).unwrap_or_default() {
        let (Some(name), text) = (attr(d, "name"), d.text.trim()) else { continue };
        match attr(d, "localSheetId").and_then(|v| v.parse::<usize>().ok()) {
            Some(k) if name.eq_ignore_ascii_case("_xlnm.Print_Area") => {
                // One plain area (Sheet!$A$1:$F$20); several areas stay the file's.
                let area = text.rsplit_once('!').map(|(_, a)| a).unwrap_or(text).replace('$', "");
                let (a, b) = area.split_once(':').unwrap_or((&area, &area));
                if !text.contains(',') && parse_ref(a).is_some() && parse_ref(b).is_some() {
                    print_areas.insert(k, area.to_ascii_uppercase());
                }
            }
            None if valid_name(name) && !attr(d, "hidden").is_some_and(truthy) && book.names.len() < 1000 => book.names.push((name.to_string(), text.to_string())),
            _ => {}
        }
    }
    book.own_names = true;
    book.own_outline = true;
    for (n, sh) in sheets.iter().enumerate() {
        let name = attr(sh, "name").unwrap_or("Sheet").to_string();
        let Some(path) = attr(sh, "id").and_then(|id| targets.get(id)) else { continue };
        let Some(doc) = parse_xml(&zip, path)? else { continue };
        let Some(ws) = doc.child("worksheet") else { continue };
        let mut sheet = Sheet { id: (n + 1).to_string(), name, ..Default::default() };
        sheet.page = Some(read_page(ws, print_areas.get(&n).map(String::as_str)));
        if let Some(pane) = ws.child("sheetViews").and_then(|v| v.child("sheetView")).and_then(|v| v.child("pane"))
            && attr(pane, "state").is_some_and(|s| s.starts_with("frozen"))
        {
            sheet.frozen = attr(pane, "ySplit").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as u32;
            sheet.frozen_cols = attr(pane, "xSplit").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as u32;
        }
        if let Some(cols) = ws.child("cols") {
            for c in cols.children_named("col") {
                let (Some(min), Some(max)) = (attr(c, "min").and_then(|v| v.parse::<u32>().ok()), attr(c, "max").and_then(|v| v.parse::<u32>().ok())) else { continue };
                let w = attr(c, "width").and_then(|v| v.parse::<f64>().ok());
                let hidden = attr(c, "hidden").is_some_and(truthy);
                let custom = w.filter(|w| attr(c, "customWidth").is_some_and(truthy) || (w - 8.43).abs() >= 0.5);
                let level = level_of(attr(c, "outlineLevel").as_ref());
                if custom.is_none() && !hidden && level.is_none() {
                    continue;
                }
                for col in min.max(1)..=max.min(min.max(1) + 200) {
                    if let Some(w) = custom {
                        sheet.widths.insert(col - 1, ((w * 7.0 + 5.0).round() as u32).clamp(16, 1000));
                    }
                    if hidden {
                        sheet.hidden_cols.insert(col - 1);
                    }
                    if let Some(l) = level {
                        sheet.col_levels.insert(col - 1, l);
                    }
                }
            }
        }
        if let Some(mc) = ws.child("mergeCells") {
            for m in mc.children_named("mergeCell") {
                let Some((a, b)) = attr(m, "ref").and_then(|r| r.split_once(':')) else { continue };
                if let (Some((r1, c1)), Some((r2, c2))) = (parse_ref(a), parse_ref(b)) {
                    sheet.merges.push((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)));
                }
            }
        }
        // Shared formulas: index → (row, column, formula of the first cell).
        let mut masters: HashMap<String, (u32, u32, String)> = HashMap::new();
        let Some(data) = ws.child("sheetData") else {
            sheet.filter = Filter::read(ws, &mut sheet.hidden_rows);
            book.sheets.push(sheet);
            continue;
        };
        for row in data.children_named("row") {
            if let Some(r) = attr(row, "r").and_then(|v| v.parse::<u32>().ok()).and_then(|r| r.checked_sub(1)) {
                if attr(row, "customHeight").is_some_and(truthy)
                    && let Some(ht) = attr(row, "ht").and_then(|v| v.parse::<f64>().ok())
                {
                    sheet.heights.insert(r, ((ht * 4.0 / 3.0).round() as u32).clamp(4, 1000));
                }
                if attr(row, "hidden").is_some_and(truthy) {
                    sheet.hidden_rows.insert(r);
                }
                if let Some(l) = level_of(attr(row, "outlineLevel").as_ref()) {
                    sheet.row_levels.insert(r, l);
                }
            }
            for c in row.children_named("c") {
                let Some((r, col)) = attr(c, "r").and_then(parse_ref) else { continue };
                let mut style = match attr(c, "s").and_then(|v| v.parse::<usize>().ok()).filter(|i| *i > 0 && *i < styles.len()) {
                    Some(i) if styles[i].is_empty() => format!("x={i}"),
                    Some(i) => format!("{};x={i}", styles[i]),
                    None => String::new(),
                };
                let mut formula = None;
                if let Some(f) = c.child("f") {
                    let text = f.text.trim().to_string();
                    if attr(f, "t") == Some("shared") {
                        let si = attr(f, "si").unwrap_or("").to_string();
                        if !text.is_empty() {
                            masters.insert(si, (r, col, text.clone()));
                            formula = Some(text);
                        } else if let Some((mr, mc, mt)) = masters.get(&si) {
                            formula = Some(shift_formula(mt, r as i64 - *mr as i64, col as i64 - *mc as i64));
                        }
                    } else if !text.is_empty() {
                        // An array formula keeps the area it fills.
                        if attr(f, "t") == Some("array") {
                            let area = attr(f, "ref").filter(|a| !a.contains(';') && !a.contains('\t')).unwrap_or(attr(c, "r").unwrap_or(""));
                            style = if style.is_empty() { format!("ar={area}") } else { format!("{style};ar={area}") };
                        }
                        formula = Some(text);
                    }
                }
                let is_formula = formula.is_some();
                let raw = if let Some(f) = formula {
                    format!("={}", f.replace("_xlfn._xlws.", "").replace("_xlfn.", ""))
                } else {
                    let v = c.child("v").map(|v| v.text.clone()).unwrap_or_default();
                    match attr(c, "t") {
                        Some("s") => v.trim().parse::<usize>().ok().and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                        Some("inlineStr") => c.child("is").map(all_text).unwrap_or_default(),
                        Some("b") => (if v.trim() == "1" { "TRUE" } else { "FALSE" }).to_string(),
                        Some("str") | Some("e") => v,
                        _ => v.trim().to_string(),
                    }
                };
                // Text that would read as a number or formula stays text.
                let raw = if !is_formula && attr(c, "t").is_some_and(|t| t == "s" || t == "inlineStr" || t == "str") && !raw.is_empty() && reads_as_value(&raw) { format!("'{raw}") } else { raw };
                if raw.is_empty() && style.is_empty() {
                    continue;
                }
                count += 1;
                if count > MAX_CELLS {
                    bail!("too many cells");
                }
                sheet.cells.insert((r, col), Cell { raw, style });
            }
        }
        sheet.filter = Filter::read(ws, &mut sheet.hidden_rows);
        book.sheets.push(sheet);
    }
    if book.sheets.is_empty() {
        book = Book::empty("Sheet1");
    }
    book.own_fonts = true;
    book.own_borders = true;
    book.own_valign = true;
    Ok(book)
}

/// A worksheet's page setup as the `Q` line holds it.
fn read_page(ws: &Node, area: Option<&str>) -> PageSetup {
    let ps = ws.child("pageSetup");
    let fit_on = ws.child("sheetPr").and_then(|p| p.child("pageSetUpPr")).and_then(|p| attr(p, "fitToPage")).is_some_and(truthy);
    let fit = match ps {
        Some(p) if fit_on => {
            let h = attr(p, "fitToHeight").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
            let w = attr(p, "fitToWidth").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
            match (w, h) {
                (1, 1) => "page",
                (1, 0) => "width",
                _ => "",
            }
        }
        _ => "",
    };
    let margins = ws.child("pageMargins").map(|m| {
        let f = |k: &str| attr(m, k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(-1.0);
        if (f("left") - f("right")).abs() < 0.01 && (f("top") - f("bottom")).abs() < 0.01 { PageSetup::preset_of(f("left"), f("top")) } else { String::new() }
    });
    PageSetup {
        landscape: ps.and_then(|p| attr(p, "orientation")) == Some("landscape"),
        margins: margins.unwrap_or_else(|| "normal".into()),
        fit: fit.to_string(),
        area: area.unwrap_or("").to_string(),
    }
}

/// An XML truth value.
pub(crate) fn truthy(v: &str) -> bool {
    v == "1" || v.eq_ignore_ascii_case("true")
}

/// Would this text be read as a number, truth value or formula when typed?
fn reads_as_value(s: &str) -> bool {
    s.starts_with('=') || s.starts_with('\'') || typed_value(s).is_some_and(|v| !v.is_string())
}

/// The value of typed text that isn't a formula: number (also `1,5`,
/// `12%`, dates as dd.mm.yyyy or yyyy-mm-dd → serial day), truth value or text.
pub fn typed_value(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        return Some(Value::String(rest.to_string()));
    }
    match t.to_ascii_uppercase().as_str() {
        "TRUE" | "WAHR" => return Some(Value::Bool(true)),
        "FALSE" | "FALSCH" => return Some(Value::Bool(false)),
        _ => {}
    }
    let num = |x: &str| -> Option<f64> {
        let ok = !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b',' || b == b'-' || b == b'+' || b == b'e' || b == b'E');
        if !ok {
            return None;
        }
        let y = if x.contains(',') && !x.contains('.') { x.replacen(',', ".", 1) } else { x.to_string() };
        y.parse::<f64>().ok().filter(|v| v.is_finite())
    };
    if let Some(p) = t.strip_suffix('%').and_then(num) {
        return serde_json::Number::from_f64(p / 100.0).map(Value::Number);
    }
    if let Some(v) = num(t) {
        return serde_json::Number::from_f64(v).map(Value::Number);
    }
    if let Some(d) = date_serial(t) {
        return serde_json::Number::from_f64(d).map(Value::Number);
    }
    Some(Value::String(s.to_string()))
}

/// dd.mm.yyyy or yyyy-mm-dd → days since 1899-12-30 (the spreadsheet day count).
fn date_serial(t: &str) -> Option<f64> {
    let (y, m, d) = if let [d, m, y] = t.split('.').collect::<Vec<_>>()[..] {
        (y.parse::<i64>().ok()?, m.parse::<i64>().ok()?, d.parse::<i64>().ok()?)
    } else if let [y, m, d] = t.split('-').collect::<Vec<_>>()[..] {
        if y.len() != 4 {
            return None;
        }
        (y.parse::<i64>().ok()?, m.parse::<i64>().ok()?, d.parse::<i64>().ok()?)
    } else {
        return None;
    };
    if !(1900..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil (Howard Hinnant), then shift to the 1899-12-30 epoch.
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days + 25_569) as f64)
}

// ------------------------------------------------------------ csv

/// Read comma, semicolon or tab separated text (separator from the first line).
pub fn read_csv(data: &[u8], sheet_name: &str) -> Result<Book> {
    let text = String::from_utf8_lossy(data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data)).into_owned();
    let first = text.lines().next().unwrap_or("");
    let sep = [';', '\t', ','].into_iter().max_by_key(|s| first.matches(*s).count()).filter(|s| first.contains(*s)).unwrap_or(',');
    let mut book = Book::empty(sheet_name);
    let sheet = &mut book.sheets[0];
    let (mut row, mut col, mut cur, mut quoted) = (0u32, 0u32, String::new(), false);
    let mut chars = text.chars().peekable();
    let push = |row: u32, col: u32, v: &mut String, sheet: &mut Sheet| -> Result<()> {
        if !v.is_empty() {
            if sheet.cells.len() >= MAX_CELLS {
                bail!("too many cells");
            }
            sheet.cells.insert((row, col), Cell { raw: std::mem::take(v), style: String::new() });
        }
        Ok(())
    };
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            quoted = true;
        } else if c == sep {
            push(row, col, &mut cur, sheet)?;
            col += 1;
        } else if c == '\n' || c == '\r' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            push(row, col, &mut cur, sheet)?;
            row += 1;
            col = 0;
        } else {
            cur.push(c);
        }
    }
    push(row, col, &mut cur, sheet)?;
    Ok(book)
}

// ------------------------------------------------------------ xlsx writing

/// Write a workbook as xlsx. `values` holds what formulas came to (sheet id →
/// cell name → value), so readers that don't calculate still show results;
/// Excel and LibreOffice calculate again on opening.
pub fn write_xlsx(book: &Book, values: &HashMap<String, HashMap<String, Value>>) -> Vec<u8> {
    // Distinct styles → cell format index (0 is the plain one).
    let mut styles: Vec<Style> = vec![Style::default()];
    let mut style_index: HashMap<String, usize> = HashMap::new();
    let mut idx_of = |s: &str| -> usize {
        if s.is_empty() {
            return 0;
        }
        if let Some(&i) = style_index.get(s) {
            return i;
        }
        let st = Style::parse(s);
        let i = styles.iter().position(|x| *x == st).unwrap_or_else(|| {
            styles.push(st);
            styles.len() - 1
        });
        style_index.insert(s.to_string(), i);
        i
    };
    let mut sheet_xml = Vec::new();
    for sh in &book.sheets {
        let vals = values.get(&sh.id);
        let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">");
        if sh.page.as_ref().is_some_and(|p| !p.fit.is_empty()) {
            s.push_str("<sheetPr><pageSetUpPr fitToPage=\"1\"/></sheetPr>");
        }
        if sh.frozen > 0 || sh.frozen_cols > 0 {
            s.push_str(&format!("<sheetViews><sheetView workbookViewId=\"0\">{}</sheetView></sheetViews>", pane_xml("", sh.frozen, sh.frozen_cols)));
        }
        s.push_str(&format!("<sheetFormatPr defaultRowHeight=\"15\"{}/>", outline_attrs(sh)));
        let cols: BTreeSet<u32> = sh.widths.keys().chain(sh.hidden_cols.iter()).chain(sh.col_levels.keys()).copied().collect();
        if !cols.is_empty() {
            s.push_str("<cols>");
            for c in cols {
                let w = sh.widths.get(&c).copied().unwrap_or(64);
                s.push_str(&format!(
                    "<col min=\"{0}\" max=\"{0}\" width=\"{1:.2}\"{2}{3}{4}/>",
                    c + 1,
                    (w as f64 - 5.0).max(1.0) / 7.0,
                    if sh.widths.contains_key(&c) { " customWidth=\"1\"" } else { "" },
                    if sh.hidden_cols.contains(&c) { " hidden=\"1\"" } else { "" },
                    sh.col_levels.get(&c).map(|l| format!(" outlineLevel=\"{l}\"")).unwrap_or_default()
                ));
            }
            s.push_str("</cols>");
        }
        s.push_str("<sheetData>");
        let mut by_row: BTreeMap<u32, String> = BTreeMap::new();
        for ((r, c), cell) in &cells_with_array_fill(sh) {
            let st = idx_of(&cell.style);
            by_row.entry(*r).or_default().push_str(&cell_xml(*r, *c, cell, st, vals));
        }
        let rows: BTreeSet<u32> = by_row.keys().chain(sh.heights.keys()).chain(sh.row_levels.keys()).copied().chain(sh.all_hidden_rows()).collect();
        for r in rows {
            s.push_str(&format!("<row r=\"{}\"{}{}", r + 1, row_size_attrs(sh, r), sh.row_levels.get(&r).map(|l| format!(" outlineLevel=\"{l}\"")).unwrap_or_default()));
            match by_row.get(&r) {
                Some(cells) => s.push_str(&format!(">{cells}</row>")),
                None => s.push_str("/>"),
            }
        }
        s.push_str("</sheetData>");
        if let Some(f) = &sh.filter {
            s.push_str(&f.xml(""));
        }
        if !sh.merges.is_empty() {
            s.push_str(&format!("<mergeCells count=\"{}\">", sh.merges.len()));
            for (r1, c1, r2, c2) in &sh.merges {
                s.push_str(&format!("<mergeCell ref=\"{}:{}\"/>", cell_name(*r1, *c1), cell_name(*r2, *c2)));
            }
            s.push_str("</mergeCells>");
        }
        let page = sh.page.clone().unwrap_or_default();
        s.push_str(&page.margins_xml("").unwrap_or_else(|| "<pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/>".into()));
        if sh.page.is_some() {
            s.push_str(&format!("<pageSetup{}/>", page.setup_attrs().iter().map(|(k, v)| format!(" {k}=\"{v}\"")).collect::<String>()));
        }
        s.push_str("</worksheet>");
        sheet_xml.push(s);
    }
    // Styles part.
    let mut numfmts: Vec<(u32, String)> = Vec::new();
    let mut fonts = vec![String::from("<font><sz val=\"11\"/><name val=\"Calibri\"/></font>")];
    let mut fills = vec![String::from("<fill><patternFill patternType=\"none\"/></fill>"), String::from("<fill><patternFill patternType=\"gray125\"/></fill>")];
    let mut borders = vec![border_xml("", "")];
    let mut xfs = Vec::new();
    for st in &styles {
        let numfmt = match &st.numfmt {
            None => 0,
            Some(code) => match BUILTIN_FORMATS.iter().find(|(id, f)| f == code && *id != 14 && *id != 22) {
                Some((id, _)) => *id,
                None => match numfmts.iter().find(|(_, f)| f == code) {
                    Some((id, _)) => *id,
                    None => {
                        let id = 164 + numfmts.len() as u32;
                        numfmts.push((id, code.clone()));
                        id
                    }
                },
            },
        };
        let font = if st.bold || st.italic || st.underline || st.strike || st.fg.is_some() || st.size.is_some() || st.font.is_some() {
            fonts.push(format!(
                "<font>{}{}{}{}<sz val=\"{}\"/>{}<name val=\"{}\"/></font>",
                if st.bold { "<b/>" } else { "" },
                if st.italic { "<i/>" } else { "" },
                if st.strike { "<strike/>" } else { "" },
                if st.underline { "<u/>" } else { "" },
                st.size.as_deref().unwrap_or("11"),
                st.fg.as_ref().map(|c| format!("<color rgb=\"FF{c}\"/>")).unwrap_or_default(),
                x(st.font.as_deref().unwrap_or("Calibri"))
            ));
            fonts.len() - 1
        } else {
            0
        };
        let fill = match &st.bg {
            Some(c) => {
                fills.push(format!("<fill><patternFill patternType=\"solid\"><fgColor rgb=\"FF{c}\"/><bgColor indexed=\"64\"/></patternFill></fill>"));
                fills.len() - 1
            }
            None => 0,
        };
        let align = match (st.align, st.valign, st.wrap) {
            (None, None, false) => String::new(),
            (a, v, w) => format!(
                "<alignment{}{}{}/>",
                a.map(|a| format!(" horizontal=\"{}\"", match a { 'c' => "center", 'r' => "right", _ => "left" })).unwrap_or_default(),
                v.map(|v| format!(" vertical=\"{}\"", valign_xml(v))).unwrap_or_default(),
                if w { " wrapText=\"1\"" } else { "" }
            ),
        };
        let border = if st.border.is_empty() {
            0
        } else {
            let b = border_xml("", &st.border);
            borders.iter().position(|x| *x == b).unwrap_or_else(|| {
                borders.push(b);
                borders.len() - 1
            })
        };
        xfs.push(format!(
            "<xf numFmtId=\"{numfmt}\" fontId=\"{font}\" fillId=\"{fill}\" borderId=\"{border}\" xfId=\"0\"{}{}{}{}{}>{align}</xf>",
            if numfmt > 0 { " applyNumberFormat=\"1\"" } else { "" },
            if font > 0 { " applyFont=\"1\"" } else { "" },
            if fill > 0 { " applyFill=\"1\"" } else { "" },
            if border > 0 { " applyBorder=\"1\"" } else { "" },
            if align.is_empty() { "" } else { " applyAlignment=\"1\"" },
        ));
    }
    let styles_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{}<fonts count=\"{}\">{}</fonts><fills count=\"{}\">{}</fills><borders count=\"{}\">{}</borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"{}\">{}</cellXfs><cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>",
        if numfmts.is_empty() { String::new() } else { format!("<numFmts count=\"{}\">{}</numFmts>", numfmts.len(), numfmts.iter().map(|(i, f)| format!("<numFmt numFmtId=\"{i}\" formatCode=\"{}\"/>", x(f))).collect::<String>()) },
        fonts.len(),
        fonts.concat(),
        fills.len(),
        fills.concat(),
        borders.len(),
        borders.concat(),
        xfs.len(),
        xfs.concat()
    );
    let n = book.sheets.len();
    let workbook = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><bookViews><workbookView/></bookViews><sheets>{}</sheets>{}<calcPr calcId=\"191029\" fullCalcOnLoad=\"1\"/></workbook>",
        book.sheets.iter().enumerate().map(|(i, s)| format!("<sheet name=\"{}\" sheetId=\"{}\" r:id=\"rId{}\"/>", x(&sheet_title(&s.name, i)), i + 1, i + 1)).collect::<String>(),
        {
            let defs: String = defined_names_xml("", book, Some);
            if defs.is_empty() { defs } else { format!("<definedNames>{defs}</definedNames>") }
        }
    );
    let wb_rels = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{}<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/></Relationships>",
        (1..=n).map(|i| format!("<Relationship Id=\"rId{i}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{i}.xml\"/>")).collect::<String>(),
        n + 1
    );
    let types = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>{}</Types>",
        (1..=n).map(|i| format!("<Override PartName=\"/xl/worksheets/sheet{i}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>")).collect::<String>()
    );
    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>";
    let names: Vec<String> = (1..=n).map(|i| format!("xl/worksheets/sheet{i}.xml")).collect();
    let mut files: Vec<(&str, &[u8])> = vec![
        ("[Content_Types].xml", types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
        ("xl/styles.xml", styles_xml.as_bytes()),
    ];
    for (i, s) in sheet_xml.iter().enumerate() {
        files.push((&names[i], s.as_bytes()));
    }
    crate::collab::markdown::zip_stored(&files)
}

/// The sheet's cells plus the cells array formulas fill (with the formula's
/// format), so their values go into the file too.
pub(crate) fn cells_with_array_fill(sh: &Sheet) -> BTreeMap<(u32, u32), Cell> {
    let mut out = sh.cells.clone();
    for cell in sh.cells.values().filter(|c| c.raw.starts_with('=')) {
        let Some(area) = cell.style.split(';').find_map(|p| p.strip_prefix("ar=")) else { continue };
        let (a, b) = area.split_once(':').unwrap_or((area, area));
        let (Some((r1, c1)), Some((r2, c2))) = (parse_ref(a), parse_ref(b)) else { continue };
        if (r2.abs_diff(r1) as u64 + 1) * (c2.abs_diff(c1) as u64 + 1) > 100_000 {
            continue;
        }
        let style: String = cell.style.split(';').filter(|p| !p.starts_with("ar=")).collect::<Vec<_>>().join(";");
        for r in r1.min(r2)..=r1.max(r2) {
            for c in c1.min(c2)..=c1.max(c2) {
                out.entry((r, c)).or_insert_with(|| Cell { raw: String::new(), style: style.clone() });
            }
        }
    }
    out
}

/// `outlineLevelRow`/`outlineLevelCol` of `sheetFormatPr` for a sheet's groups.
pub(crate) fn outline_attrs(sh: &Sheet) -> String {
    let mut a = String::new();
    if let Some(l) = sh.row_levels.values().max() {
        a.push_str(&format!(" outlineLevelRow=\"{l}\""));
    }
    if let Some(l) = sh.col_levels.values().max() {
        a.push_str(&format!(" outlineLevelCol=\"{l}\""));
    }
    a
}

/// A print area or range as a workbook name holds it: `'My sheet'!$A$1:$F$20`.
pub(crate) fn sheet_area_ref(sheet: &str, area: &str) -> String {
    let quoted = if sheet.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') && !sheet.chars().next().is_some_and(|c| c.is_ascii_digit()) { sheet.to_string() } else { format!("'{}'", sheet.replace('\'', "''")) };
    let abs = |r: &str| parse_ref(r).map(|(row, col)| format!("${}${}", col_name(col), row + 1)).unwrap_or_default();
    let (a, b) = area.split_once(':').unwrap_or((area, area));
    format!("{quoted}!{}:{}", abs(a), abs(b))
}

/// The editor's `definedName` elements (prefix `p`): the workbook's names
/// and the print areas of the sheets; `pos` maps a sheet's index in the
/// book to its position in the file (`None`: leave its print area out).
pub(crate) fn defined_names_xml(p: &str, book: &Book, pos: impl Fn(usize) -> Option<usize>) -> String {
    let mut out = String::new();
    for (i, s) in book.sheets.iter().enumerate() {
        let (Some(pg), Some(k)) = (&s.page, pos(i)) else { continue };
        if !pg.area.is_empty() {
            out.push_str(&format!("<{p}definedName name=\"_xlnm.Print_Area\" localSheetId=\"{k}\">{}</{p}definedName>", x(&sheet_area_ref(&sheet_title(&s.name, i), &pg.area))));
        }
    }
    for (n, r) in &book.names {
        out.push_str(&format!("<{p}definedName name=\"{}\">{}</{p}definedName>", x(n), x(r)));
    }
    out
}

/// Height and hidden attributes of a row element.
pub(crate) fn row_size_attrs(sh: &Sheet, r: u32) -> String {
    let mut a = String::new();
    if let Some(h) = sh.heights.get(&r) {
        a.push_str(&format!(" ht=\"{}\" customHeight=\"1\"", px_to_pt(*h)));
    }
    if sh.row_hidden(r) {
        a.push_str(" hidden=\"1\"");
    }
    a
}

/// px → points, as row heights are stored.
pub(crate) fn px_to_pt(px: u32) -> String {
    let pt = (px as f64 * 0.75 * 100.0).round() / 100.0;
    format!("{pt}")
}

/// A frozen pane: rows at the top, columns at the left (`p` the prefix).
pub(crate) fn pane_xml(p: &str, rows: u32, cols: u32) -> String {
    let (split, active) = match (rows > 0, cols > 0) {
        (true, true) => (format!("xSplit=\"{cols}\" ySplit=\"{rows}\""), "bottomRight"),
        (false, true) => (format!("xSplit=\"{cols}\""), "topRight"),
        (true, false) => (format!("ySplit=\"{rows}\""), "bottomLeft"),
        (false, false) => return String::new(),
    };
    format!("<{p}pane {split} topLeftCell=\"{}\" activePane=\"{active}\" state=\"frozen\"/>", cell_name(rows, cols))
}

/// Functions newer than the file format, which a workbook names with the
/// `_xlfn.` prefix (Excel shows #NAME? without it).
const XLFN: [&str; 22] = [
    "IFS", "IFNA", "SWITCH", "XOR", "MAXIFS", "MINIFS", "CONCAT", "TEXTJOIN", "XLOOKUP", "XMATCH", "DAYS", "ISOWEEKNUM", "STDEV.S", "STDEV.P", "VAR.S", "VAR.P", "CEILING.MATH", "FLOOR.MATH", "UNIQUE", "SORT", "FILTER", "SEQUENCE",
];

/// A formula as the file stores it: newer functions get their prefix.
pub(crate) fn with_xlfn(f: &str) -> String {
    let mut out = String::with_capacity(f.len() + 8);
    let mut chars = f.char_indices().peekable();
    let mut in_str = false;
    while let Some((i, ch)) = chars.next() {
        if ch == '"' {
            in_str = !in_str;
            out.push(ch);
            continue;
        }
        if in_str || !(ch.is_ascii_alphabetic() || ch == '_') || out.chars().last().is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '.' || p == '\'' || p == '!') {
            out.push(ch);
            continue;
        }
        // A name: letters, digits, dots and underscores.
        let mut end = i + ch.len_utf8();
        while let Some(&(j, c)) = chars.peek() {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
                end = j + c.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
        let name = &f[i..end];
        let call = f[end..].starts_with('(');
        if call && XLFN.contains(&name.to_ascii_uppercase().as_str()) {
            out.push_str(if matches!(name.to_ascii_uppercase().as_str(), "UNIQUE" | "SORT" | "FILTER") { "_xlfn._xlws." } else { "_xlfn." });
        }
        out.push_str(name);
    }
    out
}

/// A cell as a worksheet stores it, with cell format `st` and, for a
/// formula, its result from `vals`.
pub(crate) fn cell_xml(r: u32, c: u32, cell: &Cell, st: usize, vals: Option<&HashMap<String, Value>>) -> String {
    let name = cell_name(r, c);
    let sa = if st > 0 { format!(" s=\"{st}\"") } else { String::new() };
    if let Some(f) = cell.raw.strip_prefix('=') {
        let f = x(&with_xlfn(f));
        // An array formula (style `ar=<area>`) fills its area.
        let f_open = match cell.style.split(';').find_map(|p| p.strip_prefix("ar=")).filter(|a| a.split(':').all(|p| parse_ref(p).is_some())) {
            Some(area) => format!("<f t=\"array\" ref=\"{area}\">"),
            None => "<f>".to_string(),
        };
        return cell_formula_xml(&name, &sa, &f_open, &f, vals);
    }
    // A cell filled by an array formula: its value as the browser calculated it.
    if let Some(v) = vals.and_then(|v| v.get(&name)) {
        return match v {
            Value::Number(n) => format!("<c r=\"{name}\"{sa}><v>{}</v></c>", num_text(n)),
            Value::Bool(b) => format!("<c r=\"{name}\"{sa} t=\"b\"><v>{}</v></c>", *b as u8),
            Value::String(t) => format!("<c r=\"{name}\"{sa} t=\"str\"><v>{}</v></c>", x(t)),
            Value::Object(o) => format!("<c r=\"{name}\"{sa} t=\"e\"><v>{}</v></c>", x(o.get("e").and_then(|e| e.as_str()).unwrap_or("#VALUE!"))),
            _ => format!("<c r=\"{name}\"{sa}/>"),
        };
    }
    typed_cell_xml(&name, &sa, cell)
}

fn cell_formula_xml(name: &str, sa: &str, f_open: &str, f: &str, vals: Option<&HashMap<String, Value>>) -> String {
    {
        match vals.and_then(|v| v.get(name)) {
            Some(Value::Number(n)) => format!("<c r=\"{name}\"{sa}>{f_open}{f}</f><v>{}</v></c>", num_text(n)),
            Some(Value::Bool(b)) => format!("<c r=\"{name}\"{sa} t=\"b\">{f_open}{f}</f><v>{}</v></c>", *b as u8),
            Some(Value::String(t)) => format!("<c r=\"{name}\"{sa} t=\"str\">{f_open}{f}</f><v>{}</v></c>", x(t)),
            Some(Value::Object(o)) => format!("<c r=\"{name}\"{sa} t=\"e\">{f_open}{f}</f><v>{}</v></c>", x(o.get("e").and_then(|e| e.as_str()).unwrap_or("#VALUE!"))),
            _ => format!("<c r=\"{name}\"{sa}>{f_open}{f}</f></c>"),
        }
    }
}

fn typed_cell_xml(name: &str, sa: &str, cell: &Cell) -> String {
    match typed_value(&cell.raw) {
        None => format!("<c r=\"{name}\"{sa}/>"),
        Some(Value::Number(n)) => format!("<c r=\"{name}\"{sa}><v>{}</v></c>", num_text(&n)),
        Some(Value::Bool(b)) => format!("<c r=\"{name}\"{sa} t=\"b\"><v>{}</v></c>", b as u8),
        Some(v) => format!("<c r=\"{name}\"{sa} t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>", x(v.as_str().unwrap_or(""))),
    }
}

/// A number as a file stores it: whole numbers without a fraction.
fn num_text(n: &serde_json::Number) -> String {
    match n.as_f64() {
        Some(v) if v.fract() == 0.0 && v.abs() < 1e15 => format!("{}", v as i64),
        Some(v) => format!("{v}"),
        None => n.to_string(),
    }
}

/// A sheet name Excel accepts: at most 31 characters, none of `[]:*?/\`.
fn sheet_title(name: &str, i: usize) -> String {
    let t: String = name.chars().filter(|c| !"[]:*?/\\".contains(*c)).take(31).collect();
    if t.trim().is_empty() { format!("Sheet{}", i + 1) } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours() {
        assert_eq!((hex6("#ff00aa").as_deref(), hex6("80FF00aa").as_deref()), (Some("FF00AA"), Some("FF00AA")));
        for odd in ["a\u{e4}aaaaa", "#\u{20ac}\u{20ac}aa", "\u{e4}\u{e4}\u{e4}", ""] {
            assert_eq!(hex6(odd), None, "{odd}");
        }
    }

    #[test]
    fn references_and_shifting() {
        assert_eq!(col_name(0), "A");
        assert_eq!(col_name(25), "Z");
        assert_eq!(col_name(26), "AA");
        assert_eq!(col_name(701), "ZZ");
        assert_eq!(col_name(702), "AAA");
        assert_eq!(parse_ref("$B$12"), Some((11, 1)));
        assert_eq!(col_index("aa"), Some(26));
        assert_eq!(shift_formula("SUM(A1:B2)*$C$3+C$4+LOG10(D5)&\"A1\"", 2, 1), "SUM(B3:C4)*$C$3+D$4+LOG10(E7)&\"A1\"");
        assert_eq!(shift_formula("'My A1'!B2+Sheet2!C3", 1, 0), "'My A1'!B3+Sheet2!C4");
        assert_eq!(shift_formula("A1", -1, 0), "#REF!");
    }

    #[test]
    fn text_form_round_trip() {
        let mut book = Book::empty("Tabelle1");
        book.sheets[0].frozen = 1;
        book.sheets[0].cells.insert((0, 0), Cell { raw: "Name\twith tab\nand line \\".into(), style: "b;bg=FFEE00".into() });
        book.sheets[0].cells.insert((1, 2), Cell { raw: "=SUM(A1:A3)".into(), style: String::new() });
        book.sheets[0].widths.insert(2, 140);
        book.sheets[0].hidden_cols.insert(3);
        book.sheets[0].heights.insert(4, 40);
        book.sheets[0].hidden_rows.insert(4);
        book.sheets[0].hidden_rows.insert(6);
        let text = book.to_text();
        assert!(text.contains("W\t1\tD\t\th\n") && text.contains("H\t1\t5\t40\th\n") && text.contains("H\t1\t7\t\th\n"));
        assert_eq!(Book::parse(&text), book);
        // Later lines win, and an empty cell line removes the cell.
        let edited = format!("{text}C\t1\tC2\t5\t\nC\t1\tA1\t\t\n");
        let b2 = Book::parse(&edited);
        assert_eq!(b2.sheets[0].cells[&(1, 2)].raw, "5");
        assert!(!b2.sheets[0].cells.contains_key(&(0, 0)));
    }

    #[test]
    fn filters_are_kept() {
        let text = "S\t1\tDaten\nA\t1\tA1:B5\t1=Nord\u{1f}a&b<c\u{1e}0=x\u{1f}\t3,5\nC\t1\tA1\tName\t\nC\t1\tB1\tRegion\t\nC\t1\tA2\ta\t\nC\t1\tB2\tNord\t\nC\t1\tA3\tb\t\nC\t1\tB3\tSüd\t\nC\t1\tB4\tNord\t\nC\t1\tB5\tSüd\t\n";
        let book = Book::parse(text);
        let f = book.sheets[0].filter.clone().unwrap();
        assert_eq!(f.area, (0, 0, 4, 1));
        assert_eq!(f.shown[&1], ["Nord", "a&b<c"]);
        assert_eq!(f.shown[&0], ["x", ""]);
        assert_eq!(f.hidden, [2, 4].into());
        // Into a file and back: the filter, and its rows hidden by it (not by hand).
        let back = read_xlsx(&write_xlsx(&book, &Default::default())).unwrap();
        assert_eq!(back.sheets[0].filter, Some(f.clone()));
        assert!(back.sheets[0].hidden_rows.is_empty());
        assert_eq!(Book::parse(&back.to_text()).sheets[0].filter, Some(f));
        // Onto the original: changed, then removed.
        let orig = write_xlsx(&book, &Default::default());
        let mut changed = back.clone();
        changed.sheets[0].filter = Some(Filter { area: (0, 0, 4, 1), shown: [(1, vec!["Süd".to_string()])].into(), hidden: [1, 3].into() });
        let out = crate::xlsxkeep::write_onto(&orig, &changed, &Default::default()).unwrap();
        let again = read_xlsx(&out).unwrap();
        assert_eq!(again.sheets[0].filter, changed.sheets[0].filter);
        let mut none = back.clone();
        none.sheets[0].filter = None;
        let out = crate::xlsxkeep::write_onto(&orig, &none, &Default::default()).unwrap();
        let sheet = String::from_utf8(crate::zipread::Archive::open(&out).unwrap().read("xl/worksheets/sheet1.xml").unwrap().unwrap()).unwrap();
        assert!(!sheet.contains("autoFilter") && !sheet.contains("hidden=\"1\""), "{sheet}");
    }

    #[test]
    fn typed_values() {
        assert_eq!(typed_value("1,5"), Some(serde_json::json!(1.5)));
        assert_eq!(typed_value("12%"), Some(serde_json::json!(0.12)));
        assert_eq!(typed_value("WAHR"), Some(Value::Bool(true)));
        assert_eq!(typed_value("'12"), Some(Value::String("12".into())));
        assert_eq!(typed_value("01.01.2000"), Some(serde_json::json!(36526.0)));
        assert_eq!(typed_value("2026-11-29"), Some(serde_json::json!(46355.0)));
        assert_eq!(typed_value("Hallo"), Some(Value::String("Hallo".into())));
        assert_eq!(typed_value(""), None);
    }

    #[test]
    fn xlsx_round_trip() {
        let mut book = Book::empty("Kosten");
        let s = &mut book.sheets[0];
        s.frozen = 1;
        s.frozen_cols = 2;
        s.widths.insert(0, 180);
        s.cells.insert((0, 0), Cell { raw: "Posten".into(), style: "b;bg=DDEEFF;a=c".into() });
        s.cells.insert((0, 1), Cell { raw: "Betrag".into(), style: "b;bg=DDEEFF;a=c".into() });
        s.cells.insert((1, 0), Cell { raw: "Miete & Strom <Büro>".into(), style: String::new() });
        s.cells.insert((1, 1), Cell { raw: "1200,5".into(), style: "nf=#,##0.00 €".into() });
        s.cells.insert((2, 0), Cell { raw: "'0815".into(), style: String::new() });
        s.cells.insert((2, 1), Cell { raw: "=B2*2".into(), style: "nf=#,##0.00 €;bd".into() });
        s.cells.insert((3, 0), Cell { raw: "01.12.2026".into(), style: "nf=dd.mm.yyyy".into() });
        s.cells.insert((3, 1), Cell { raw: "WAHR".into(), style: "i;u;fg=C00000".into() });
        book.sheets.push(Sheet { id: "2".into(), name: "Zweites: Blatt?".into(), ..Default::default() });
        book.sheets[1].cells.insert((4, 3), Cell { raw: "=Kosten!B3".into(), style: "w".into() });
        let values = HashMap::from([("1".to_string(), HashMap::from([("B3".to_string(), serde_json::json!(2401))]))]);
        let bytes = write_xlsx(&book, &values);
        let back = read_xlsx(&bytes).unwrap();
        assert_eq!(back.sheets.len(), 2);
        // The file's own cell format (x=) isn't part of what is compared.
        let plain = |c: &Cell| Cell { raw: c.raw.clone(), style: c.style.split(';').filter(|p| !p.starts_with("x=")).collect::<Vec<_>>().join(";") };
        let k = &back.sheets[0];
        assert_eq!(k.name, "Kosten");
        assert_eq!((k.frozen, k.frozen_cols), (1, 2));
        assert!(back.to_text().contains("S\t1\tKosten\t1\t2\n"));
        assert_eq!(k.widths.get(&0), Some(&180));
        // Kept file: only columns frozen now.
        let mut cols_only = back.clone();
        cols_only.sheets[0].frozen = 0;
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &cols_only, &Default::default()).unwrap()).unwrap();
        assert_eq!((kept.sheets[0].frozen, kept.sheets[0].frozen_cols), (0, 2));
        assert!(kept.to_text().contains("S\t1\tKosten\t0\t2\n"));
        assert_eq!(plain(&k.cells[&(0, 0)]), Cell { raw: "Posten".into(), style: "b;a=c;bg=DDEEFF".into() });
        assert_eq!(plain(&k.cells[&(1, 0)]).raw, "Miete & Strom <Büro>");
        assert_eq!(plain(&k.cells[&(1, 1)]), Cell { raw: "1200.5".into(), style: "nf=#,##0.00 €".into() });
        assert_eq!(plain(&k.cells[&(2, 0)]).raw, "'0815");
        assert_eq!(plain(&k.cells[&(2, 1)]), Cell { raw: "=B2*2".into(), style: "bd;nf=#,##0.00 €".into() });
        assert_eq!(plain(&k.cells[&(3, 0)]), Cell { raw: "46357".into(), style: "nf=dd.mm.yyyy".into() });
        assert_eq!(plain(&k.cells[&(3, 1)]), Cell { raw: "TRUE".into(), style: "i;u;fg=C00000".into() });
        assert_eq!(back.sheets[1].name, "Zweites Blatt");
        assert_eq!(plain(&back.sheets[1].cells[&(4, 3)]), Cell { raw: "=Kosten!B3".into(), style: "w".into() });
        // The cached value is in the file for readers that don't calculate.
        let zip = Archive::open(&bytes).unwrap();
        assert!(zip.text("xl/worksheets/sheet1.xml").unwrap().unwrap().contains("<f>B2*2</f><v>2401</v>"));
        // The preview drawing reads the written file too.
        assert!(crate::officeprev::preview("xlsx", &bytes).is_some());
    }

    #[test]
    fn xlsx_shared_formulas_and_shared_strings() {
        let wb = r#"<workbook xmlns:r="r"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let rels = r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let sst = r#"<sst><si><t>Hallo</t></si><si><r><t>Rich </t></r><r><t>text</t></r><rPh><t>x</t></rPh></si><si><t>42</t></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c></row>
            <row r="2"><c r="A2"><f t="shared" ref="A2:A4" si="0">B2*2</f><v>2</v></c></row>
            <row r="3"><c r="A3"><f t="shared" si="0"/><v>4</v></c></row><row r="4"><c r="A4"><f>_xlfn.IFS(B4&gt;1,1)</f></c></row></sheetData></worksheet>"#;
        let zip = crate::collab::markdown::zip_stored(&[("xl/workbook.xml", wb.as_bytes()), ("xl/_rels/workbook.xml.rels", rels.as_bytes()), ("xl/sharedStrings.xml", sst.as_bytes()), ("xl/worksheets/sheet1.xml", sheet.as_bytes())]);
        let b = read_xlsx(&zip).unwrap();
        let c = &b.sheets[0].cells;
        assert_eq!(b.sheets[0].name, "Data");
        assert_eq!(c[&(0, 0)].raw, "Hallo");
        assert_eq!(c[&(0, 1)].raw, "Rich text");
        assert_eq!(c[&(0, 2)].raw, "'42");
        assert_eq!(c[&(1, 0)].raw, "=B2*2");
        assert_eq!(c[&(2, 0)].raw, "=B3*2");
        assert_eq!(c[&(3, 0)].raw, "=IFS(B4>1,1)");
    }

    #[test]
    fn csv_reading() {
        let b = read_csv("\u{feff}Name;Betrag\n\"Müller; Hans\";1,5\r\n\"Zitat \"\"x\"\"\";\n;3".as_bytes(), "Tabelle1").unwrap();
        let c = &b.sheets[0].cells;
        assert_eq!(c[&(0, 1)].raw, "Betrag");
        assert_eq!(c[&(1, 0)].raw, "Müller; Hans");
        assert_eq!(c[&(1, 1)].raw, "1,5");
        assert_eq!(c[&(2, 0)].raw, "Zitat \"x\"");
        assert!(!c.contains_key(&(2, 1)));
        assert_eq!(c[&(3, 1)].raw, "3");
    }

    #[test]
    fn newer_functions_get_their_prefix() {
        assert_eq!(with_xlfn("IFS(A1>1,\"MAXIFS(\",TRUE,SUM(B1:B3))"), "_xlfn.IFS(A1>1,\"MAXIFS(\",TRUE,SUM(B1:B3))");
        assert_eq!(with_xlfn("maxifs(C:C,A:A,\"x\")+xlookup(1,A1:A3,B1:B3)"), "_xlfn.maxifs(C:C,A:A,\"x\")+_xlfn.xlookup(1,A1:A3,B1:B3)");
        assert_eq!(with_xlfn("_xlfn.IFS(1,2)+Concat!A1+STDEV.S(A1:A4)"), "_xlfn.IFS(1,2)+Concat!A1+_xlfn.STDEV.S(A1:A4)");
        assert_eq!(with_xlfn("SORT(A1:A3)"), "_xlfn._xlws.SORT(A1:A3)");
    }

    #[test]
    fn font_sizes_and_names() {
        let mut book = Book::empty("Fonts");
        book.sheets[0].cells.insert((0, 0), Cell { raw: "Groß".into(), style: "b;sz=16;fn=Arial".into() });
        book.sheets[0].cells.insert((1, 0), Cell { raw: "Normal".into(), style: String::new() });
        let bytes = write_xlsx(&book, &HashMap::new());
        let back = read_xlsx(&bytes).unwrap();
        assert!(back.own_fonts && back.to_text().contains("O\tfonts\n"));
        let st = |b: &Book, r: u32| Style::parse(&b.sheets[0].cells[&(r, 0)].style);
        assert_eq!((st(&back, 0).size.as_deref(), st(&back, 0).font.as_deref(), st(&back, 0).bold), (Some("16"), Some("Arial"), true));
        assert_eq!((st(&back, 1).size, st(&back, 1).font), (None, None));
        // Kept file: the size changes, the bold and the name stay.
        let mut edited = back.clone();
        let c = edited.sheets[0].cells.get_mut(&(0, 0)).unwrap();
        c.style = c.style.replace("sz=16", "sz=9");
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &edited, &Default::default()).unwrap()).unwrap();
        assert_eq!((st(&kept, 0).size.as_deref(), st(&kept, 0).font.as_deref(), st(&kept, 0).bold), (Some("9"), Some("Arial"), true));
        // An older session (no fonts line): sizes and names of the file stay.
        let mut old = back.clone();
        old.own_fonts = false;
        let c = old.sheets[0].cells.get_mut(&(0, 0)).unwrap();
        c.style = c.style.split(';').filter(|p| !p.starts_with("sz=") && !p.starts_with("fn=")).chain(["i"]).collect::<Vec<_>>().join(";");
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &old, &Default::default()).unwrap()).unwrap();
        assert_eq!((st(&kept, 0).size.as_deref(), st(&kept, 0).italic), (Some("16"), true));
    }

    #[test]
    fn vertical_alignment() {
        assert_eq!(Style::parse("a=c;v=m").text(), "a=c;v=m");
        assert_eq!(Style::parse("v=x").valign, None);
        let mut book = Book::empty("Lage");
        book.sheets[0].cells.insert((0, 0), Cell { raw: "Oben".into(), style: "v=t".into() });
        book.sheets[0].cells.insert((1, 0), Cell { raw: "Mitte".into(), style: "a=c;v=m;w".into() });
        let bytes = write_xlsx(&book, &HashMap::new());
        let back = read_xlsx(&bytes).unwrap();
        let st = |b: &Book, r: u32| Style::parse(&b.sheets[0].cells[&(r, 0)].style);
        assert_eq!((st(&back, 0).valign, st(&back, 1).valign, st(&back, 1).align, st(&back, 1).wrap), (Some('t'), Some('m'), Some('c'), true));
        // Kept file: top becomes bottom, the middle cell loses its vertical alignment.
        let mut edited = back.clone();
        let c = edited.sheets[0].cells.get_mut(&(0, 0)).unwrap();
        c.style = c.style.replace("v=t", "v=b");
        let c = edited.sheets[0].cells.get_mut(&(1, 0)).unwrap();
        c.style = c.style.replace(";v=m", "");
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &edited, &Default::default()).unwrap()).unwrap();
        assert_eq!((st(&kept, 0).valign, st(&kept, 1).valign, st(&kept, 1).align), (Some('b'), None, Some('c')));
        // A session from before (no marker, no "v"): the file's alignment stays.
        let mut old = back.clone();
        old.own_valign = false;
        for c in old.sheets[0].cells.values_mut() {
            c.style = c.style.split(';').filter(|p| !p.starts_with("v=")).chain(["b"]).collect::<Vec<_>>().join(";");
        }
        assert!(!old.to_text().contains("O\tvalign"));
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &old, &Default::default()).unwrap()).unwrap();
        assert_eq!((st(&kept, 0).valign, st(&kept, 1).valign, st(&kept, 0).bold), (Some('t'), Some('m'), true));
    }

    #[test]
    fn bordered_sides() {
        assert_eq!(Style::parse("bd").border, "tblr");
        assert_eq!(Style::parse("bd=rBx").border, "Br");
        assert_eq!(Style::parse("bd=tblr").text(), "bd");
        let mut book = Book::empty("Rahmen");
        book.sheets[0].cells.insert((0, 0), Cell { raw: "Summe".into(), style: "bd=B".into() });
        book.sheets[0].cells.insert((1, 0), Cell { raw: "Box".into(), style: "bd".into() });
        let bytes = write_xlsx(&book, &HashMap::new());
        let back = read_xlsx(&bytes).unwrap();
        let st = |b: &Book, r: u32| Style::parse(&b.sheets[0].cells[&(r, 0)].style).border;
        assert_eq!((st(&back, 0), st(&back, 1)), ("B".to_string(), "tblr".to_string()));
        // Kept file: the bottom line becomes a thin top and bottom.
        let mut edited = back.clone();
        let c = edited.sheets[0].cells.get_mut(&(0, 0)).unwrap();
        c.style = c.style.replace("bd=B", "bd=tb");
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &edited, &Default::default()).unwrap()).unwrap();
        assert_eq!(st(&kept, 0), "tb");
        // An older session ("bd" for any border, no marker): the file's sides stay.
        let mut old = back.clone();
        old.own_borders = false;
        let c = old.sheets[0].cells.get_mut(&(0, 0)).unwrap();
        c.style = c.style.replace("bd=B", "bd") + ";i";
        let kept = read_xlsx(&crate::xlsxkeep::write_onto(&bytes, &old, &Default::default()).unwrap()).unwrap();
        assert_eq!(st(&kept, 0), "B");
    }
}
