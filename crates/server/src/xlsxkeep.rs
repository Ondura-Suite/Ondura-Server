//! Writing an edited workbook back onto the xlsx file it was read from, so
//! everything the browser editor doesn't hold stays in the file: charts,
//! pictures, comments, conditional formats, data validation, hyperlinks,
//! named ranges, tables, print settings, row heights, hidden rows and
//! columns, fonts and theme colours, and any part this server doesn't know.
//!
//! Only what the editor owns is written new: the cells of each sheet, the
//! column widths, row heights, hidden rows and columns, merged cells and
//! frozen rows, the list of sheets, and cell formats for cells whose
//! formatting changed (added to the file's own formats). A cell whose value
//! and format didn't change is copied as the file had it (rich text, shared
//! strings); array formulas keep their area. Rows and columns inserted or deleted in the editor (the `X`
//! log of the text form) move everything else on that sheet along: ranges
//! in comments, conditional formats, validation, hyperlinks, filters,
//! tables, picture and chart anchors, and references in charts and named
//! ranges. A renamed sheet is renamed in those references too. The
//! calculation chain is dropped and Excel calculates on opening.
//!
//! Unchanged parts are copied byte for byte (still compressed); changed XML
//! is edited in place, keeping the rest of each part as it was.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde_json::Value;

use crate::sheetfile::{cell_name, cell_xml, col_index, col_name, parse_ref, part_path, Book, Shift, Style, BUILTIN_FORMATS};
use crate::xml::escape as x;
use crate::zipread::{write, Archive, OutEntry};

// ------------------------------------------------------------ positions

/// Where a row or column index goes after a shift; `None` when deleted.
fn shift_pos(p: u32, at: u32, n: i64) -> Option<u32> {
    if p < at {
        return Some(p);
    }
    if n >= 0 {
        return Some(p.saturating_add(n as u32));
    }
    let del = n.unsigned_abs() as u32;
    if p < at.saturating_add(del) { None } else { Some(p - del) }
}

/// A span after a shift: ends that were deleted move inwards; `None` when
/// nothing of it is left.
fn shift_span(a: u32, b: u32, at: u32, n: i64) -> Option<(u32, u32)> {
    let na = shift_pos(a, at, n).unwrap_or(at);
    let nb = match shift_pos(b, at, n) {
        Some(v) => v,
        None => at.checked_sub(1)?,
    };
    (nb >= na).then_some((na, nb))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Area {
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
}

fn shift_area(mut a: Area, shifts: &[&Shift]) -> Option<Area> {
    for s in shifts {
        if s.rows {
            (a.r1, a.r2) = shift_span(a.r1, a.r2, s.at, s.n)?;
        } else {
            (a.c1, a.c2) = shift_span(a.c1, a.c2, s.at, s.n)?;
        }
    }
    Some(a)
}

/// A point (an anchor): a deleted row or column moves it to where the
/// deletion was.
fn shift_point(mut r: u32, mut c: u32, shifts: &[&Shift]) -> (u32, u32) {
    for s in shifts {
        if s.rows {
            r = shift_pos(r, s.at, s.n).unwrap_or(s.at);
        } else {
            c = shift_pos(c, s.at, s.n).unwrap_or(s.at);
        }
    }
    (r, c)
}

fn area_text(a: Area) -> String {
    if a.r1 == a.r2 && a.c1 == a.c2 { cell_name(a.r1, a.c1) } else { format!("{}:{}", cell_name(a.r1, a.c1), cell_name(a.r2, a.c2)) }
}

fn parse_area(s: &str) -> Option<Area> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    let (r1, c1) = parse_ref(a)?;
    let (r2, c2) = parse_ref(b)?;
    Some(Area { r1: r1.min(r2), c1: c1.min(c2), r2: r1.max(r2), c2: c1.max(c2) })
}

/// A space-separated list of areas (`sqref`) after the shifts; areas that
/// are gone are left out (`None` when none is left).
fn shift_sqref(list: &str, shifts: &[&Shift]) -> Option<String> {
    let out: Vec<String> = list.split_whitespace().filter_map(|t| parse_area(t).map_or(Some(t.to_string()), |a| shift_area(a, shifts).map(area_text))).collect();
    (!out.is_empty()).then(|| out.join(" "))
}

// ------------------------------------------------------------ formulas

/// A sheet name as formulas write it.
fn sheet_ref_name(name: &str) -> String {
    let plain = name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        && parse_ref(name).is_none();
    if plain { name.to_string() } else { format!("'{}'", name.replace('\'', "''")) }
}

/// What a workbook's sheets were called and became, and how they moved.
struct Names {
    /// Original name (upper case) → (sheet id, current name), for sheets still there.
    by_name: HashMap<String, (String, String)>,
    /// Sheet id → its shifts, in order.
    shifts: HashMap<String, Vec<Shift>>,
}

impl Names {
    fn shifts_of(&self, sheet_id: &str) -> Vec<&Shift> {
        self.shifts.get(sheet_id).map(|v| v.iter().collect()).unwrap_or_default()
    }
}

/// Rewrite the references of a formula from the original file: references
/// to a sheet follow its shifts (an unqualified one belongs to `own`, an
/// original sheet name) and sheet names follow renames. A reference into
/// deleted cells or a deleted sheet becomes `#REF!`.
fn rewrite_formula(f: &str, own: Option<&str>, names: &Names) -> String {
    let b: Vec<char> = f.chars().collect();
    let mut out = String::with_capacity(f.len() + 8);
    let mut i = 0;
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '.' || c == '$';
    // Read [$]letters[$]digits at j: (row, col, $col, $row, end).
    let read_ref = |j: usize| -> Option<(u32, u32, bool, bool, usize)> {
        let mut k = j;
        let ac = b.get(k) == Some(&'$');
        if ac {
            k += 1;
        }
        let ls = k;
        while k < b.len() && b[k].is_ascii_alphabetic() {
            k += 1;
        }
        let letters: String = b[ls..k].iter().collect();
        let ar = b.get(k) == Some(&'$');
        if ar {
            k += 1;
        }
        let ds = k;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if letters.is_empty() || k == ds || (k < b.len() && (is_word(b[k]) || b[k] == '(' || b[k] == '!')) {
            return None;
        }
        let col = col_index(&letters)?;
        let row: u32 = b[ds..k].iter().collect::<String>().parse().ok()?;
        Some((row.checked_sub(1)?, col, ac, ar, k))
    };
    let fmt = |r: u32, c: u32, ac: bool, ar: bool| format!("{}{}{}{}", if ac { "$" } else { "" }, col_name(c), if ar { "$" } else { "" }, r + 1);
    while i < b.len() {
        let ch = b[i];
        if ch == '"' {
            let s = i;
            i += 1;
            while i < b.len() {
                if b[i] == '"' {
                    if b.get(i + 1) == Some(&'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&b[s..i]);
            continue;
        }
        let prev_word = i > 0 && is_word(b[i - 1]);
        // A sheet name before '!'.
        let mut sheet: Option<String> = None;
        let mut j = i;
        if ch == '\'' {
            let mut name = String::new();
            let mut k = i + 1;
            while k < b.len() {
                if b[k] == '\'' {
                    if b.get(k + 1) == Some(&'\'') {
                        name.push('\'');
                        k += 2;
                        continue;
                    }
                    break;
                }
                name.push(b[k]);
                k += 1;
            }
            if b.get(k + 1) == Some(&'!') {
                sheet = Some(name);
                j = k + 2;
            }
        } else if !prev_word && (ch.is_alphabetic() || ch == '_') {
            let mut k = i;
            while k < b.len() && is_word(b[k]) {
                k += 1;
            }
            if b.get(k) == Some(&'!') {
                sheet = Some(b[i..k].iter().collect());
                j = k + 1;
            }
        }
        if sheet.is_none() && (prev_word || !(ch == '$' || ch.is_ascii_alphabetic())) {
            out.push(ch);
            i += 1;
            continue;
        }
        let target = sheet.as_deref().or(own);
        let entry = target.and_then(|t| names.by_name.get(&t.to_uppercase()));
        if let Some(name) = &sheet {
            match entry {
                Some((_, now)) => out.push_str(&sheet_ref_name(now)),
                None => out.push_str(&sheet_ref_name(name)),
            }
            out.push('!');
        }
        let Some((r1, c1, ac1, ar1, e1)) = read_ref(j) else {
            if sheet.is_some() {
                i = j;
            } else {
                // A name or function: copy the word.
                let mut k = i;
                while k < b.len() && is_word(b[k]) {
                    k += 1;
                }
                out.extend(&b[i..k.max(i + 1)]);
                i = k.max(i + 1);
            }
            continue;
        };
        let second = if b.get(e1) == Some(&':') { read_ref(e1 + 1) } else { None };
        let shifts = match (entry, target) {
            (Some((id, _)), _) => names.shifts_of(id),
            // A sheet that no longer exists.
            (None, Some(t)) if !t.is_empty() && sheet.is_some() && !names.by_name.contains_key(&t.to_uppercase()) => Vec::new(),
            _ => Vec::new(),
        };
        let gone = sheet.is_some() && entry.is_none();
        match second {
            Some((r2, c2, ac2, ar2, e2)) => {
                let a = Area { r1: r1.min(r2), c1: c1.min(c2), r2: r1.max(r2), c2: c1.max(c2) };
                match shift_area(a, &shifts).filter(|_| !gone) {
                    Some(n) => out.push_str(&format!("{}:{}", fmt(n.r1, n.c1, ac1, ar1), fmt(n.r2, n.c2, ac2, ar2))),
                    None => out.push_str("#REF!"),
                }
                i = e2;
            }
            None => {
                match shift_area(Area { r1, c1, r2: r1, c2: c1 }, &shifts).filter(|_| !gone) {
                    Some(n) => out.push_str(&fmt(n.r1, n.c1, ac1, ar1)),
                    None => out.push_str("#REF!"),
                }
                i = e1;
            }
        }
    }
    out
}

// ------------------------------------------------------------ XML editing

pub(crate) fn local(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    s.rsplit_once(':').map(|(_, l)| l.to_string()).unwrap_or_else(|| s.into_owned())
}

/// The prefix of a qualified name, with its colon ("" when none).
pub(crate) fn prefix_of(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    s.rsplit_once(':').map(|(p, _)| format!("{p}:")).unwrap_or_default()
}

/// Attributes of a tag as written (values still escaped).
pub(crate) fn raw_attrs(e: &BytesStart) -> Vec<(String, String)> {
    crate::xml::attributes(e).map(|a| (a.key.as_ref().to_string(), a.value.to_string())).collect()
}

pub(crate) fn get_attr<'a>(attrs: &'a [(String, String)], local_name: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k.rsplit(':').next() == Some(local_name)).map(|(_, v)| v.as_str())
}

pub(crate) fn set_attr(attrs: &mut Vec<(String, String)>, key: &str, value: &str) {
    match attrs.iter_mut().find(|(k, _)| k == key) {
        Some(a) => a.1 = value.to_string(),
        None => attrs.push((key.to_string(), value.to_string())),
    }
}

pub(crate) fn tag(name: &str, attrs: &[(String, String)], empty: bool) -> String {
    let mut s = format!("<{name}");
    for (k, v) in attrs {
        s.push_str(&format!(" {k}=\"{v}\""));
    }
    s.push_str(if empty { "/>" } else { ">" });
    s
}

pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let Some(end) = rest[i..].find(';') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let ent = &rest[i + 1..i + end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[i..i + end + 1]),
        }
        rest = &rest[i + end + 1..];
    }
    out.push_str(rest);
    out
}

/// One parsed event with its place in the source.
pub(crate) struct Ev {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) kind: EvKind,
}

pub(crate) enum EvKind {
    Open { name: String, attrs: Vec<(String, String)> },
    Empty { name: String, attrs: Vec<(String, String)> },
    Close { name: String },
    Other,
}

pub(crate) fn events(xml: &str) -> Result<Vec<Ev>> {
    let mut r = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut pos = 0usize;
    // Elements open at this point. The readers of these events build
    // trees and walk them by calling themselves, so a file nested without
    // end would overflow the stack and end the whole server.
    let mut open = 0usize;
    let mut room = crate::xml::Room(crate::xml::MAX_DOCUMENT);
    loop {
        let ev = r.read_event().map_err(|e| anyhow!("XML: {e}"))?;
        let end = r.buffer_position() as usize;
        let kind = match &ev {
            Event::Eof => break,
            Event::Start(e) => {
                open += 1;
                if open > crate::xml::MAX_DEPTH {
                    bail!("XML nested too deeply");
                }
                EvKind::Open { name: e.name().as_ref().to_string(), attrs: raw_attrs(e) }
            }
            Event::Empty(e) => EvKind::Empty { name: e.name().as_ref().to_string(), attrs: raw_attrs(e) },
            Event::End(e) => {
                open = open.saturating_sub(1);
                EvKind::Close { name: e.name().as_ref().to_string() }
            }
            _ => EvKind::Other,
        };
        let attrs = match &kind {
            EvKind::Open { attrs, .. } | EvKind::Empty { attrs, .. } => attrs.len(),
            _ => 0,
        };
        room.take(attrs).map_err(|e| anyhow!(e))?;
        out.push(Ev { start: pos, end, kind });
        pos = end;
    }
    Ok(out)
}

/// Index of the event closing the element opened at `i`.
pub(crate) fn close_of(evs: &[Ev], i: usize) -> usize {
    let mut depth = 0i32;
    for (k, e) in evs.iter().enumerate().skip(i) {
        match e.kind {
            EvKind::Open { .. } => depth += 1,
            EvKind::Close { .. } => {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
            _ => {}
        }
    }
    evs.len() - 1
}

/// Rewrite what lies in and around a sheet's other parts when rows or
/// columns moved: `ref`/`sqref` attributes, anchors (drawing `from`/`to`
/// row and column, VML `Row`/`Column`/`Anchor`), and formula texts (`f`,
/// `formula`, `formula1`, `formula2`, `sqref`).
fn rewrite_part(xml: &str, own: Option<&str>, names: &Names, shifts: &[&Shift]) -> Result<String> {
    let evs = events(xml)?;
    let mut out = String::with_capacity(xml.len() + 64);
    let mut stack: Vec<String> = Vec::new();
    let mut i = 0;
    while i < evs.len() {
        let e = &evs[i];
        match &e.kind {
            EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => {
                let empty = matches!(e.kind, EvKind::Empty { .. });
                let l = local(name.as_bytes());
                let mut attrs = attrs.clone();
                let mut changed = false;
                if !shifts.is_empty() {
                    for key in ["ref", "sqref"] {
                        if let Some(v) = get_attr(&attrs, key).map(str::to_string)
                            && attrs.iter().any(|(k, _)| k == key)
                        {
                            let nv = shift_sqref(&unescape(&v), shifts).unwrap_or_else(|| unescape(&v));
                            set_attr(&mut attrs, key, &x(&nv));
                            changed = true;
                        }
                    }
                }
                if l == "worksheetSource"
                    && let Some(sheet) = get_attr(&attrs, "sheet").map(unescape)
                    && let Some((id, now)) = names.by_name.get(&sheet.to_uppercase())
                {
                    let sh = names.shifts_of(id);
                    if let Some(r) = get_attr(&attrs, "ref").map(unescape) {
                        let nr = shift_sqref(&r, &sh).unwrap_or(r);
                        set_attr(&mut attrs, "ref", &x(&nr));
                    }
                    let key = attrs.iter().find(|(k, _)| k.rsplit(':').next() == Some("sheet")).map(|(k, _)| k.clone()).unwrap_or_else(|| "sheet".into());
                    set_attr(&mut attrs, &key, &x(now));
                    changed = true;
                }
                // Text-bearing elements whose content we rewrite.
                let parent = stack.last().map(String::as_str).unwrap_or("");
                let anchor_num = !shifts.is_empty() && (((l == "row" || l == "col") && (parent == "from" || parent == "to")) || l == "Row" || l == "Column" || l == "Anchor");
                let formula = matches!(l.as_str(), "f" | "formula" | "formula1" | "formula2") || (l == "sqref" && !shifts.is_empty());
                if !empty && (anchor_num || formula) {
                    let close = close_of(&evs, i);
                    let inner_start = e.end;
                    let inner_end = evs[close].start;
                    let inner = &xml[inner_start..inner_end];
                    let only_text = evs[i + 1..close].iter().all(|v| matches!(v.kind, EvKind::Other));
                    if only_text {
                        let text = unescape(inner);
                        let new = if l == "sqref" {
                            shift_sqref(&text, shifts).unwrap_or(text)
                        } else if formula {
                            rewrite_formula(&text, own, names)
                        } else {
                            rewrite_anchor(&l, parent, &text, shifts)
                        };
                        out.push_str(&if changed { tag(name, &attrs, false) } else { xml[e.start..e.end].to_string() });
                        out.push_str(&x(&new));
                        out.push_str(&xml[evs[close].start..evs[close].end]);
                        i = close + 1;
                        continue;
                    }
                }
                if changed {
                    out.push_str(&tag(name, &attrs, empty));
                } else {
                    out.push_str(&xml[e.start..e.end]);
                }
                if !empty {
                    stack.push(l);
                }
            }
            EvKind::Close { .. } => {
                stack.pop();
                out.push_str(&xml[e.start..e.end]);
            }
            EvKind::Other => out.push_str(&xml[e.start..e.end]),
        }
        i += 1;
    }
    Ok(out)
}

/// Drawing anchors keep their cell when rows or columns move.
fn rewrite_anchor(l: &str, _parent: &str, text: &str, shifts: &[&Shift]) -> String {
    let t = text.trim();
    match l {
        "row" | "Row" => t.parse::<u32>().map(|r| shift_point(r, 0, shifts).0.to_string()).unwrap_or_else(|_| text.to_string()),
        "col" | "Column" => t.parse::<u32>().map(|c| shift_point(0, c, shifts).1.to_string()).unwrap_or_else(|_| text.to_string()),
        _ => {
            // VML: left column, offset, top row, offset, right column, offset, bottom row, offset.
            let mut v: Vec<i64> = t.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            if v.len() != 8 {
                return text.to_string();
            }
            for (ci, ri) in [(0, 2), (4, 6)] {
                let (r, c) = shift_point(v[ri].max(0) as u32, v[ci].max(0) as u32, shifts);
                v[ri] = r as i64;
                v[ci] = c as i64;
            }
            v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
        }
    }
}

// ------------------------------------------------------------ styles

/// The file's cell formats, with new ones added for cells whose formatting
/// changed in the editor.
struct Styles {
    xml: String,
    prefix: String,
    decoded: Vec<String>,
    /// Whether styles carry font sizes and names (else the file's stay),
    /// and the default font's.
    own_fonts: bool,
    own_borders: bool,
    own_valign: bool,
    default_font: (String, String),
    xfs: Vec<String>,
    fonts: Vec<String>,
    font_count: usize,
    fill_count: usize,
    border_count: usize,
    numfmts: Vec<(u32, String)>,
    new_xfs: Vec<String>,
    new_fonts: Vec<String>,
    new_fills: Vec<String>,
    new_borders: Vec<String>,
    new_numfmts: Vec<(u32, String)>,
    /// Borders added, by their bordered sides.
    made_borders: HashMap<String, usize>,
    /// Differential formats (for conditional formats): how many the file has, new ones.
    dxf_count: usize,
    new_dxfs: Vec<String>,
    cache: HashMap<String, usize>,
}

/// Raw child elements of the first element named `parent`.
fn children(xml: &str, evs: &[Ev], parent: &str, child: &str) -> Vec<String> {
    let Some(p) = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == parent)) else { return Vec::new() };
    let close = close_of(evs, p);
    let mut out = Vec::new();
    let mut i = p + 1;
    while i < close {
        match &evs[i].kind {
            EvKind::Empty { name, .. } if local(name.as_bytes()) == child => out.push(xml[evs[i].start..evs[i].end].to_string()),
            EvKind::Open { name, .. } => {
                let c = close_of(evs, i);
                if local(name.as_bytes()) == child {
                    out.push(xml[evs[i].start..evs[c].end].to_string());
                }
                i = c;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

impl Styles {
    fn new(xml: Option<String>, decoded: Vec<String>, own_fonts: bool, own_borders: bool, own_valign: bool) -> Result<Styles> {
        let xml = xml.unwrap_or_else(|| "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>".to_string());
        let evs = events(&xml)?;
        let prefix = evs.iter().find_map(|e| match &e.kind {
            EvKind::Open { name, .. } if local(name.as_bytes()) == "styleSheet" => Some(prefix_of(name.as_bytes())),
            _ => None,
        }).unwrap_or_default();
        let numfmts = children(&xml, &evs, "numFmts", "numFmt")
            .iter()
            .filter_map(|n| {
                let e = events(n).ok()?;
                let (EvKind::Empty { attrs, .. } | EvKind::Open { attrs, .. }) = &e.first()?.kind else { return None };
                Some((get_attr(attrs, "numFmtId")?.parse().ok()?, unescape(get_attr(attrs, "formatCode")?)))
            })
            .collect();
        let fonts = children(&xml, &evs, "fonts", "font");
        let default_font = {
            let v = |k: &str| fonts.first().and_then(|f| f.split(&format!("{k} val=\"")).nth(1)).and_then(|r| r.split('"').next()).map(unescape);
            (v("sz").unwrap_or_else(|| "11".into()), v("name").unwrap_or_else(|| "Calibri".into()))
        };
        let fill_count = children(&xml, &evs, "fills", "fill").len();
        let border_count = children(&xml, &evs, "borders", "border").len();
        let xfs = children(&xml, &evs, "cellXfs", "xf");
        let dxf_count = evs.iter().filter(|x| matches!(&x.kind, EvKind::Open { name, .. } | EvKind::Empty { name, .. } if local(name.as_bytes()) == "dxf")).count();
        Ok(Styles {
            font_count: fonts.len(),
            fonts,
            fill_count,
            border_count,
            numfmts,
            xfs,
            decoded,
            own_fonts,
            own_borders,
            own_valign,
            default_font,
            prefix,
            xml,
            new_xfs: Vec::new(),
            new_fonts: Vec::new(),
            new_fills: Vec::new(),
            new_borders: Vec::new(),
            new_numfmts: Vec::new(),
            made_borders: HashMap::new(),
            dxf_count,
            new_dxfs: Vec::new(),
            cache: HashMap::new(),
        })
    }

    /// The cell format index for a style string of the editor.
    fn index(&mut self, style: &str) -> usize {
        if style.is_empty() {
            return 0;
        }
        if let Some(&i) = self.cache.get(style) {
            return i;
        }
        let base = style.split(';').find_map(|p| p.strip_prefix("x=")).and_then(|v| v.parse::<usize>().ok()).filter(|i| *i < self.xfs.len()).unwrap_or(0);
        let mut want = Style::parse(style);
        let have = Style::parse(self.decoded.get(base).map(String::as_str).unwrap_or(""));
        if !self.own_fonts {
            want.size = have.size.clone();
            want.font = have.font.clone();
        }
        if !self.own_valign {
            want.valign = have.valign;
        }
        // Older documents knew only "bd" (any border): what the file has stays
        // unless the box was switched on or off.
        if !self.own_borders && (want.border.is_empty() == have.border.is_empty()) {
            want.border = have.border.clone();
        }
        let i = if want == have { base } else { self.derive(base, &want, &have) };
        self.cache.insert(style.to_string(), i);
        i
    }

    fn derive(&mut self, base: usize, want: &Style, have: &Style) -> usize {
        let p = self.prefix.clone();
        let xf_raw = self.xfs.get(base).cloned().unwrap_or_else(|| format!("<{p}xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>"));
        let Ok(evs) = events(&xf_raw) else { return base };
        let (name, mut attrs) = match &evs[0].kind {
            EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => (name.clone(), attrs.clone()),
            _ => return base,
        };
        let num = |a: &[(String, String)], k: &str| get_attr(a, k).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        if (want.bold, want.italic, want.underline, want.strike, &want.fg, &want.size, &want.font) != (have.bold, have.italic, have.underline, have.strike, &have.fg, &have.size, &have.font) {
            let font = self.fonts.get(num(&attrs, "fontId")).cloned().unwrap_or_else(|| format!("<{p}font/>"));
            let id = self.font_count + self.new_fonts.len();
            self.new_fonts.push(edit_font(&font, want, have, &self.default_font));
            set_attr(&mut attrs, "fontId", &id.to_string());
            set_attr(&mut attrs, "applyFont", "1");
        }
        if want.bg != have.bg {
            let id = match &want.bg {
                Some(c) => {
                    self.new_fills.push(format!("<{p}fill><{p}patternFill patternType=\"solid\"><{p}fgColor rgb=\"FF{c}\"/><{p}bgColor indexed=\"64\"/></{p}patternFill></{p}fill>"));
                    self.fill_count + self.new_fills.len() - 1
                }
                None => 0,
            };
            set_attr(&mut attrs, "fillId", &id.to_string());
            set_attr(&mut attrs, "applyFill", "1");
        }
        if want.border != have.border {
            let id = if want.border.is_empty() {
                0
            } else {
                match self.made_borders.get(&want.border) {
                    Some(b) => *b,
                    None => {
                        self.new_borders.push(crate::sheetfile::border_xml(&p, &want.border));
                        let b = self.border_count + self.new_borders.len() - 1;
                        self.made_borders.insert(want.border.clone(), b);
                        b
                    }
                }
            };
            set_attr(&mut attrs, "borderId", &id.to_string());
            set_attr(&mut attrs, "applyBorder", "1");
        }
        if want.numfmt != have.numfmt {
            let id = match &want.numfmt {
                None => 0,
                Some(code) => match BUILTIN_FORMATS.iter().find(|(id, f)| f == code && *id != 14 && *id != 22) {
                    Some((id, _)) => *id,
                    None => match self.numfmts.iter().chain(self.new_numfmts.iter()).find(|(_, f)| f == code) {
                        Some((id, _)) => *id,
                        None => {
                            let id = self.numfmts.iter().chain(self.new_numfmts.iter()).map(|(i, _)| *i + 1).max().unwrap_or(164).max(164);
                            self.new_numfmts.push((id, code.clone()));
                            id
                        }
                    },
                },
            };
            set_attr(&mut attrs, "numFmtId", &id.to_string());
            set_attr(&mut attrs, "applyNumberFormat", "1");
        }
        // Children: keep all but the alignment, which is rebuilt when it changed.
        let mut inner = String::new();
        let mut align_attrs: Vec<(String, String)> = Vec::new();
        let mut align_name = format!("{p}alignment");
        if let EvKind::Open { .. } = evs[0].kind {
            let close = close_of(&evs, 0);
            let mut i = 1;
            while i < close {
                let e = &evs[i];
                let (is_align, end) = match &e.kind {
                    EvKind::Open { name, attrs } if local(name.as_bytes()) == "alignment" => {
                        align_attrs = attrs.clone();
                        align_name = name.clone();
                        (true, close_of(&evs, i))
                    }
                    EvKind::Empty { name, attrs } if local(name.as_bytes()) == "alignment" => {
                        align_attrs = attrs.clone();
                        align_name = name.clone();
                        (true, i)
                    }
                    EvKind::Open { .. } => (false, close_of(&evs, i)),
                    _ => (false, i),
                };
                if !is_align {
                    inner.push_str(&xf_raw[e.start..evs[end].end]);
                }
                i = end + 1;
            }
        }
        if want.align != have.align || want.valign != have.valign || want.wrap != have.wrap {
            match want.align {
                Some(a) => set_attr(&mut align_attrs, "horizontal", match a { 'c' => "center", 'r' => "right", _ => "left" }),
                None => align_attrs.retain(|(k, _)| k != "horizontal"),
            }
            match want.valign {
                Some(v) => set_attr(&mut align_attrs, "vertical", crate::sheetfile::valign_xml(v)),
                None => align_attrs.retain(|(k, _)| k != "vertical"),
            }
            if want.wrap {
                set_attr(&mut align_attrs, "wrapText", "1");
            } else {
                align_attrs.retain(|(k, _)| k != "wrapText");
            }
            set_attr(&mut attrs, "applyAlignment", "1");
        }
        let align = if align_attrs.is_empty() { String::new() } else { tag(&align_name, &align_attrs, true) };
        let xf = if align.is_empty() && inner.is_empty() { tag(&name, &attrs, true) } else { format!("{}{align}{inner}</{name}>", tag(&name, &attrs, false)) };
        self.new_xfs.push(xf);
        self.xfs.len() + self.new_xfs.len() - 1
    }

    /// The styles part with the added formats.
    /// A differential format with a fill and font colour (`#rrggbb`) and
    /// bold; answers its index.
    fn dxf(&mut self, fill: Option<&str>, font: Option<&str>, bold: bool) -> usize {
        let p = &self.prefix;
        let argb = |c: &str| format!("FF{}", c.trim_start_matches('#').to_ascii_uppercase());
        let mut d = format!("<{p}dxf>");
        if font.is_some() || bold {
            d.push_str(&format!("<{p}font>"));
            if bold {
                d.push_str(&format!("<{p}b/>"));
            }
            if let Some(f) = font {
                d.push_str(&format!("<{p}color rgb=\"{}\"/>", argb(f)));
            }
            d.push_str(&format!("</{p}font>"));
        }
        if let Some(f) = fill {
            d.push_str(&format!("<{p}fill><{p}patternFill><{p}bgColor rgb=\"{}\"/></{p}patternFill></{p}fill>", argb(f)));
        }
        d.push_str(&format!("</{p}dxf>"));
        match self.new_dxfs.iter().position(|x| *x == d) {
            Some(i) => self.dxf_count + i,
            None => {
                self.new_dxfs.push(d);
                self.dxf_count + self.new_dxfs.len() - 1
            }
        }
    }

    fn finish(self) -> Result<Option<String>> {
        if self.new_xfs.is_empty() && self.new_dxfs.is_empty() {
            return Ok(None);
        }
        let mut xml = self.xml;
        let p = &self.prefix;
        let add = |xml: &mut String, parent: &str, items: &[String], total: usize| -> Result<()> {
            if items.is_empty() {
                return Ok(());
            }
            let evs = events(xml)?;
            let Some(i) = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == parent)) else {
                return Err(anyhow!("no {parent} in the styles"));
            };
            let close = close_of(&evs, i);
            let (name, mut attrs) = match &evs[i].kind {
                EvKind::Open { name, attrs } => (name.clone(), attrs.clone()),
                _ => unreachable!(),
            };
            set_attr(&mut attrs, "count", &total.to_string());
            let mut out = String::with_capacity(xml.len() + 256);
            out.push_str(&xml[..evs[i].start]);
            out.push_str(&tag(&name, &attrs, false));
            out.push_str(&xml[evs[i].end..evs[close].start]);
            out.push_str(&items.concat());
            out.push_str(&xml[evs[close].start..]);
            *xml = out;
            Ok(())
        };
        add(&mut xml, "fonts", &self.new_fonts, self.font_count + self.new_fonts.len())?;
        add(&mut xml, "fills", &self.new_fills, self.fill_count + self.new_fills.len())?;
        add(&mut xml, "borders", &self.new_borders, self.border_count + self.new_borders.len())?;
        add(&mut xml, "cellXfs", &self.new_xfs, self.xfs.len() + self.new_xfs.len())?;
        if !self.new_numfmts.is_empty() {
            let items: Vec<String> = self.new_numfmts.iter().map(|(i, f)| format!("<{p}numFmt numFmtId=\"{i}\" formatCode=\"{}\"/>", x(f))).collect();
            if xml.contains(&format!("<{p}numFmts")) {
                add(&mut xml, "numFmts", &items, self.numfmts.len() + items.len())?;
            } else {
                // numFmts comes first in the styles.
                let evs = events(&xml)?;
                let root = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "styleSheet")).ok_or_else(|| anyhow!("no styleSheet"))?;
                let at = evs[root].end;
                xml.insert_str(at, &format!("<{p}numFmts count=\"{}\">{}</{p}numFmts>", items.len(), items.concat()));
            }
        }
        if !self.new_dxfs.is_empty() {
            let total = self.dxf_count + self.new_dxfs.len();
            let evs = events(&xml)?;
            match evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } | EvKind::Empty { name, .. } if local(name.as_bytes()) == "dxfs")) {
                Some(i) if matches!(evs[i].kind, EvKind::Open { .. }) => add(&mut xml, "dxfs", &self.new_dxfs, total)?,
                Some(i) => xml.replace_range(evs[i].start..evs[i].end, &format!("<{p}dxfs count=\"{total}\">{}</{p}dxfs>", self.new_dxfs.concat())),
                None => {
                    // dxfs comes after cellStyles, before tableStyles, colors and extLst.
                    let root = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "styleSheet")).ok_or_else(|| anyhow!("no styleSheet"))?;
                    let end = close_of(&evs, root);
                    let at = evs[root + 1..end].iter().find(|e| matches!(&e.kind, EvKind::Open { name, .. } | EvKind::Empty { name, .. } if matches!(local(name.as_bytes()).as_str(), "tableStyles" | "colors" | "extLst"))).map(|e| e.start).unwrap_or(evs[end].start);
                    xml.insert_str(at, &format!("<{p}dxfs count=\"{total}\">{}</{p}dxfs>", self.new_dxfs.concat()));
                }
            }
        }
        Ok(Some(xml))
    }
}

/// A font with bold, italic, underline, strike and colour as wanted; what
/// didn't change stays as it was.
fn edit_font(font: &str, want: &Style, have: &Style, default: &(String, String)) -> String {
    let Ok(evs) = events(font) else { return font.to_string() };
    let (name, attrs) = match &evs[0].kind {
        EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => (name.clone(), attrs.clone()),
        _ => return font.to_string(),
    };
    let p = prefix_of(name.as_bytes());
    let mut drop: HashSet<&str> = HashSet::new();
    let mut add = String::new();
    for (on, was, k) in [(want.bold, have.bold, "b"), (want.italic, have.italic, "i"), (want.underline, have.underline, "u"), (want.strike, have.strike, "strike")] {
        if on != was {
            drop.insert(k);
            if on {
                add.push_str(&format!("<{p}{k}/>"));
            }
        }
    }
    if want.fg != have.fg {
        drop.insert("color");
        if let Some(c) = &want.fg {
            add.push_str(&format!("<{p}color rgb=\"FF{c}\"/>"));
        }
    }
    if want.size != have.size {
        drop.insert("sz");
        add.push_str(&format!("<{p}sz val=\"{}\"/>", want.size.as_deref().unwrap_or(&default.0)));
    }
    if want.font != have.font {
        drop.insert("name");
        drop.insert("family");
        drop.insert("scheme");
        add.push_str(&format!("<{p}name val=\"{}\"/>", crate::xml::escape(want.font.as_deref().unwrap_or(&default.1))));
    }
    let mut kept = String::new();
    if let EvKind::Open { .. } = evs[0].kind {
        let close = close_of(&evs, 0);
        let mut i = 1;
        while i < close {
            let e = &evs[i];
            let (l, end) = match &e.kind {
                EvKind::Open { name, .. } => (local(name.as_bytes()), close_of(&evs, i)),
                EvKind::Empty { name, .. } => (local(name.as_bytes()), i),
                _ => (String::new(), i),
            };
            if !drop.contains(l.as_str()) {
                kept.push_str(&font[e.start..evs[end].end]);
            }
            i = end + 1;
        }
    }
    format!("{}{add}{kept}</{name}>", tag(&name, &attrs, false))
}

// ------------------------------------------------------------ sheets

/// Attributes as written: (name, escaped value).
pub(crate) type Attrs = Vec<(String, String)>;
/// Columns first..=last with their attributes.
type ColRange = (u32, u32, Attrs);
/// A sheet of the original workbook: name, its `sheet` attributes, its part.
type OrigSheet = (String, Attrs, Option<String>);

/// What the original file's sheet holds that the cells are written into.
struct SheetParts {
    /// Original row index → attributes of the row element (without `r`, `spans`).
    rows: BTreeMap<u32, Vec<(String, String)>>,
    /// Column elements: (first, last, attributes without min/max).
    cols: Vec<ColRange>,
    frozen: u32,
    frozen_cols: u32,
    /// Cells as written in the file, by position.
    cells: HashMap<(u32, u32), OrigCell>,
}

/// A cell of the original file.
struct OrigCell {
    xml: String,
    formula: bool,
    /// The `cm` attribute (dynamic arrays).
    cm: Option<String>,
}

fn sheet_parts(xml: &str) -> Result<SheetParts> {
    let evs = events(xml)?;
    let mut parts = SheetParts { rows: BTreeMap::new(), cols: Vec::new(), frozen: 0, frozen_cols: 0, cells: HashMap::new() };
    for (i, e) in evs.iter().enumerate() {
        if let EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } = &e.kind {
            match local(name.as_bytes()).as_str() {
                "c" => {
                    let Some(pos) = get_attr(attrs, "r").and_then(parse_ref) else { continue };
                    let end = if matches!(e.kind, EvKind::Open { .. }) { close_of(&evs, i) } else { i };
                    let mut formula = false;
                    for f in evs.get(i + 1..end).unwrap_or(&[]) {
                        if let EvKind::Open { name, .. } | EvKind::Empty { name, .. } = &f.kind
                            && local(name.as_bytes()) == "f"
                        {
                            formula = true;
                        }
                    }
                    let cm = get_attr(attrs, "cm").map(str::to_string);
                    parts.cells.insert(pos, OrigCell { xml: xml[e.start..evs[end].end].to_string(), formula, cm });
                }
                "row" => {
                    let Some(r) = get_attr(attrs, "r").and_then(|v| v.parse::<u32>().ok()).and_then(|r| r.checked_sub(1)) else { continue };
                    let keep: Vec<_> = attrs.iter().filter(|(k, _)| k != "r" && k != "spans").cloned().collect();
                    if !keep.is_empty() {
                        parts.rows.insert(r, keep);
                    }
                }
                "col" => {
                    let (Some(a), Some(b)) = (get_attr(attrs, "min").and_then(|v| v.parse::<u32>().ok()), get_attr(attrs, "max").and_then(|v| v.parse::<u32>().ok())) else { continue };
                    if a >= 1 && b >= a {
                        parts.cols.push((a - 1, b - 1, attrs.iter().filter(|(k, _)| k != "min" && k != "max").cloned().collect()));
                    }
                }
                "pane" if get_attr(attrs, "state").is_some_and(|s| s.starts_with("frozen")) => {
                    parts.frozen = get_attr(attrs, "ySplit").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as u32;
                    parts.frozen_cols = get_attr(attrs, "xSplit").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) as u32;
                }
                _ => {}
            }
        }
    }
    Ok(parts)
}

/// Where a cell goes after the shifts; `None` when it was deleted.
fn move_point(mut r: u32, mut c: u32, shifts: &[&Shift]) -> Option<(u32, u32)> {
    for s in shifts {
        if s.rows {
            r = shift_pos(r, s.at, s.n)?;
        } else {
            c = shift_pos(c, s.at, s.n)?;
        }
    }
    Some((r, c))
}

/// A row's attributes with the editor's height and hidden state.
fn apply_row_size(attrs: &mut Attrs, sheet: &crate::sheetfile::Sheet, r: u32, own_outline: bool) {
    if own_outline {
        set_level(attrs, sheet.row_levels.get(&r));
    }
    let custom = get_attr(attrs, "customHeight").is_some_and(crate::sheetfile::truthy);
    match sheet.heights.get(&r) {
        Some(px) => {
            let had = get_attr(attrs, "ht").and_then(|v| v.parse::<f64>().ok()).map(|ht| ((ht * 4.0 / 3.0).round() as u32).clamp(4, 1000));
            if !(custom && had == Some(*px)) {
                set_attr(attrs, "ht", &crate::sheetfile::px_to_pt(*px));
                set_attr(attrs, "customHeight", "1");
            }
        }
        None if custom => attrs.retain(|(k, _)| k != "ht" && k != "customHeight"),
        None => {}
    }
    let hidden = sheet.row_hidden(r);
    if hidden != get_attr(attrs, "hidden").is_some_and(crate::sheetfile::truthy) {
        if hidden {
            set_attr(attrs, "hidden", "1");
        } else {
            attrs.retain(|(k, _)| k != "hidden");
        }
    }
}

/// The `outlineLevel` attribute as the editor has it.
fn set_level(attrs: &mut Attrs, level: Option<&u8>) {
    match level {
        Some(l) => set_attr(attrs, "outlineLevel", &l.to_string()),
        None => attrs.retain(|(k, _)| k != "outlineLevel"),
    }
}

/// A cell's XML with another position.
fn with_ref(xml: &str, r: u32, c: u32) -> String {
    let head_end = xml.find('>').unwrap_or(xml.len());
    let head = &xml[..head_end];
    match head.find(" r=\"").and_then(|i| head[i + 4..].find('"').map(|j| (i + 4, i + 4 + j))) {
        Some((a, b)) => format!("{}{}{}", &xml[..a], cell_name(r, c), &xml[b..]),
        None => xml.to_string(),
    }
}

/// Column width in px the way the reader turns file widths into px.
fn width_px(attrs: &[(String, String)]) -> Option<u32> {
    let w: f64 = get_attr(attrs, "width")?.parse().ok()?;
    Some(((w * 7.0 + 5.0).round() as u32).clamp(16, 1000))
}

/// The `cols` element: the file's columns (moved along with inserted or
/// deleted columns) with the editor's widths.
fn cols_xml(p: &str, orig: &[ColRange], widths: &BTreeMap<u32, u32>, hidden: &std::collections::BTreeSet<u32>, levels: Option<&BTreeMap<u32, u8>>, shifts: &[&Shift]) -> String {
    const SPLIT: u32 = 1024;
    let col_shifts: Vec<&Shift> = shifts.iter().copied().filter(|s| !s.rows).collect();
    let mut per: BTreeMap<u32, Vec<(String, String)>> = BTreeMap::new();
    let mut tail: Vec<ColRange> = Vec::new();
    for (a, b, attrs) in orig {
        if *b - *a > SPLIT {
            if let Some((na, nb)) = col_shifts.iter().try_fold((*a, *b), |(a, b), s| shift_span(a, b, s.at, s.n)) {
                tail.push((na, nb, attrs.clone()));
            }
            continue;
        }
        for c in *a..=*b {
            let mut c2 = Some(c);
            for s in &col_shifts {
                c2 = c2.and_then(|v| shift_pos(v, s.at, s.n));
            }
            if let Some(c2) = c2 {
                per.insert(c2, attrs.clone());
            }
        }
    }
    for (c, px) in widths {
        // A column inside a long range starts from that range's settings.
        let base = tail.iter().find(|(a, b, _)| a <= c && c <= b).map(|(_, _, at)| at.clone()).unwrap_or_default();
        let entry = per.entry(*c).or_insert(base);
        if width_px(entry) != Some(*px) {
            set_attr(entry, "width", &format!("{:.2}", (*px as f64 - 5.0).max(1.0) / 7.0));
            set_attr(entry, "customWidth", "1");
        }
    }
    for c in hidden {
        let base = tail.iter().find(|(a, b, _)| a <= c && c <= b).map(|(_, _, at)| at.clone()).unwrap_or_default();
        let entry = per.entry(*c).or_insert(base);
        if get_attr(entry, "width").is_none() {
            set_attr(entry, "width", "8.43");
        }
    }
    // Outline levels as the editor has them.
    if let Some(levels) = levels {
        for c in levels.keys() {
            let base = tail.iter().find(|(a, b, _)| a <= c && c <= b).map(|(_, _, at)| at.clone()).unwrap_or_default();
            let entry = per.entry(*c).or_insert(base);
            if get_attr(entry, "width").is_none() {
                set_attr(entry, "width", "8.43");
            }
        }
        for (c, attrs) in per.iter_mut() {
            set_level(attrs, levels.get(c));
        }
    }
    // Hidden as the editor has it.
    for (c, attrs) in per.iter_mut() {
        let want = hidden.contains(c);
        if want != get_attr(attrs, "hidden").is_some_and(crate::sheetfile::truthy) {
            if want {
                set_attr(attrs, "hidden", "1");
            } else {
                attrs.retain(|(k, _)| k != "hidden");
            }
        }
    }
    if per.is_empty() && tail.is_empty() {
        return String::new();
    }
    // Long ranges, split around the single columns (in column order).
    let mut items: Vec<ColRange> = per.into_iter().map(|(c, a)| (c, c, a)).collect();
    for (a, b, attrs) in &tail {
        let mut start = *a;
        let singles: Vec<u32> = items.iter().filter(|(x, y, _)| x == y && *x >= *a && *x <= *b).map(|(x, _, _)| *x).collect();
        for c in singles {
            if c > start {
                items.push((start, c - 1, attrs.clone()));
            }
            start = c + 1;
        }
        if start <= *b {
            items.push((start, *b, attrs.clone()));
        }
    }
    items.sort_by_key(|(a, _, _)| *a);
    let mut s = format!("<{p}cols>");
    for (a, b, attrs) in &items {
        let mut at = vec![("min".to_string(), (a + 1).to_string()), ("max".to_string(), (b + 1).to_string())];
        at.extend(attrs.iter().cloned());
        s.push_str(&tag(&format!("{p}col"), &at, true));
    }
    s.push_str(&format!("</{p}cols>"));
    s
}

/// Elements of a worksheet that come after `autoFilter`.
const AFTER_FILTER: [&str; 28] = [
    "sortState", "dataConsolidate", "customSheetViews", "mergeCells", "phoneticPr", "conditionalFormatting", "dataValidations", "hyperlinks", "printOptions", "pageMargins", "pageSetup", "headerFooter", "rowBreaks", "colBreaks",
    "customProperties", "cellWatches", "ignoredErrors", "smartTags", "drawing", "legacyDrawing", "legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls",
    "webPublishItems", "tableParts", "extLst",
];

/// Elements of a worksheet that come after `pageMargins` (`pageSetup` first).
const AFTER_PM: [&str; 18] = [
    "pageSetup", "headerFooter", "rowBreaks", "colBreaks", "customProperties", "cellWatches", "ignoredErrors", "smartTags", "drawing", "legacyDrawing", "legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls",
    "webPublishItems", "tableParts", "extLst",
];

/// Elements of a worksheet that come after `mergeCells`.
/// The editor's conditional formats of a sheet (see `sheetfile::Sheet::formats`).
fn cf_xml(p: &str, sheet: &crate::sheetfile::Sheet, styles: &mut Styles) -> String {
    use serde_json::Value as V;
    let mut out = String::new();
    let mut priority = 1000;
    let argb = |c: &str| format!("FF{}", c.trim_start_matches('#').to_ascii_uppercase());
    let color_ok = |c: &&str| c.trim_start_matches('#').len() == 6 && c.trim_start_matches('#').chars().all(|h| h.is_ascii_hexdigit());
    for f in &sheet.formats {
        let ranges: Vec<(u32, u32, u32, u32)> = f.spec.get("ranges").and_then(V::as_array).map(|a| a.iter().filter_map(|r| {
            let r = r.as_array()?;
            let n = |i: usize| r.get(i).and_then(V::as_u64).map(|v| v as u32);
            Some((n(0)?, n(1)?, n(2)?, n(3)?))
        }).collect()).unwrap_or_default();
        let Some(first) = ranges.first() else { continue };
        let sqref = ranges.iter().map(|(r1, c1, r2, c2)| if (r1, c1) == (r2, c2) { cell_name(*r1, *c1) } else { format!("{}:{}", cell_name(*r1, *c1), cell_name(*r2, *c2)) }).collect::<Vec<_>>().join(" ");
        let mut rules = String::new();
        for rule in f.spec.get("rules").and_then(V::as_array).into_iter().flatten() {
            let s = |k: &str| rule.get(k).and_then(V::as_str);
            let look = |styles: &mut Styles| styles.dxf(s("fill").filter(color_ok), s("font").filter(color_ok), rule.get("b").and_then(V::as_bool).unwrap_or(false));
            // A value in a formula: numbers and cell references as they are, text quoted.
            let fx = |v: &str| {
                let v = v.trim();
                let is_ref = crate::sheetfile::parse_ref(&v.replace('$', "")).is_some();
                if v.parse::<f64>().is_ok() || v.starts_with('=') || is_ref { x(v.trim_start_matches('=')) } else { x(&format!("\"{}\"", v.replace('"', "\"\""))) }
            };
            priority += 1;
            match s("type").unwrap_or("") {
                "cellIs" => {
                    let op = s("op").filter(|o| matches!(*o, "greaterThan" | "lessThan" | "greaterThanOrEqual" | "lessThanOrEqual" | "equal" | "notEqual" | "between" | "notBetween")).unwrap_or("greaterThan");
                    let fs: Vec<String> = rule.get("f").and_then(V::as_array).into_iter().flatten().filter_map(V::as_str).take(2).map(|v| format!("<{p}formula>{}</{p}formula>", fx(v))).collect();
                    if fs.is_empty() {
                        continue;
                    }
                    let d = look(styles);
                    rules.push_str(&format!("<{p}cfRule type=\"cellIs\" dxfId=\"{d}\" priority=\"{priority}\" operator=\"{op}\">{}</{p}cfRule>", fs.concat()));
                }
                "containsText" => {
                    let Some(t) = s("text").filter(|t| !t.is_empty()) else { continue };
                    let d = look(styles);
                    let cell = cell_name(first.0, first.1);
                    rules.push_str(&format!("<{p}cfRule type=\"containsText\" dxfId=\"{d}\" priority=\"{priority}\" operator=\"containsText\" text=\"{}\"><{p}formula>NOT(ISERROR(SEARCH({},{cell})))</{p}formula></{p}cfRule>", x(t), fx(t)));
                }
                "duplicateValues" | "uniqueValues" => {
                    let d = look(styles);
                    rules.push_str(&format!("<{p}cfRule type=\"{}\" dxfId=\"{d}\" priority=\"{priority}\"/>", s("type").unwrap_or("duplicateValues")));
                }
                "colorScale" => {
                    let colors: Vec<&str> = rule.get("colors").and_then(V::as_array).into_iter().flatten().filter_map(V::as_str).filter(color_ok).collect();
                    if !(2..=3).contains(&colors.len()) {
                        continue;
                    }
                    let mid = if colors.len() == 3 { format!("<{p}cfvo type=\"percentile\" val=\"50\"/>") } else { String::new() };
                    let cs: String = colors.iter().map(|c| format!("<{p}color rgb=\"{}\"/>", argb(c))).collect();
                    rules.push_str(&format!("<{p}cfRule type=\"colorScale\" priority=\"{priority}\"><{p}colorScale><{p}cfvo type=\"min\"/>{mid}<{p}cfvo type=\"max\"/>{cs}</{p}colorScale></{p}cfRule>"));
                }
                "dataBar" => {
                    let c = s("color").filter(color_ok).unwrap_or("#638EC6");
                    rules.push_str(&format!("<{p}cfRule type=\"dataBar\" priority=\"{priority}\"><{p}dataBar><{p}cfvo type=\"min\"/><{p}cfvo type=\"max\"/><{p}color rgb=\"{}\"/></{p}dataBar></{p}cfRule>", argb(c)));
                }
                _ => {}
            }
        }
        if !rules.is_empty() {
            out.push_str(&format!("<{p}conditionalFormatting sqref=\"{sqref}\">{rules}</{p}conditionalFormatting>"));
        }
    }
    out
}

/// Sheet elements that come after `dataValidations`.
const AFTER_DV: [&str; 21] = [
    "hyperlinks", "printOptions", "pageMargins", "pageSetup", "headerFooter", "rowBreaks", "colBreaks", "customProperties", "cellWatches", "ignoredErrors", "smartTags", "drawing", "legacyDrawing", "legacyDrawingHF", "drawingHF", "picture",
    "oleObjects", "controls", "webPublishItems", "tableParts", "extLst",
];
const AFTER_MERGES: [&str; 24] = [
    "phoneticPr", "conditionalFormatting", "dataValidations", "hyperlinks", "printOptions", "pageMargins", "pageSetup", "headerFooter", "rowBreaks", "colBreaks",
    "customProperties", "cellWatches", "ignoredErrors", "smartTags", "drawing", "legacyDrawing", "legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls",
    "webPublishItems", "tableParts", "extLst",
];

const SPARK_EXT: &str = "{05C60535-1F16-4fd2-B633-F4F36F0B64E0}";
const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";

/// The sparkline groups made in the editor (`sheetfile::Sheet::sparks`).
fn spark_groups(sheet: &crate::sheetfile::Sheet) -> String {
    use serde_json::Value as V;
    let quoted = if sheet.name.chars().all(|c| c.is_alphanumeric() || c == '_') { sheet.name.clone() } else { format!("'{}'", sheet.name.replace('\'', "''")) };
    let mut out = String::new();
    for g in &sheet.sparks {
        let s = &g.spec;
        let kind = match s.get("type").and_then(V::as_str) {
            Some("column") => " type=\"column\"",
            Some("stacked") => " type=\"stacked\"",
            _ => "",
        };
        let color = s.get("color").and_then(V::as_str).map(|c| c.trim_start_matches('#')).filter(|c| c.len() == 6 && c.chars().all(|h| h.is_ascii_hexdigit())).unwrap_or("376092").to_ascii_uppercase();
        let markers = if s.get("markers").and_then(V::as_bool).unwrap_or(false) { " markers=\"1\"" } else { "" };
        let items: String = s.get("items").and_then(V::as_array).into_iter().flatten().filter_map(|it| {
            let a = it.as_array()?;
            let data = a.first()?.as_str()?.trim().replace('$', "").to_ascii_uppercase();
            let at = a.get(1)?.as_str()?.trim().replace('$', "").to_ascii_uppercase();
            let ok = |r: &str| r.split(':').all(|c| crate::sheetfile::parse_ref(c).is_some());
            if !ok(&data) || crate::sheetfile::parse_ref(&at).is_none() {
                return None;
            }
            Some(format!("<x14:sparkline><xm:f>{}!{}</xm:f><xm:sqref>{}</xm:sqref></x14:sparkline>", x(&quoted), x(&data), x(&at)))
        }).collect();
        if items.is_empty() {
            continue;
        }
        out.push_str(&format!("<x14:sparklineGroup xmlns:x14=\"{X14}\" xmlns:xm=\"{XM}\"{kind} displayEmptyCellsAs=\"gap\"{markers} negative=\"1\"><x14:colorSeries rgb=\"FF{color}\"/><x14:colorNegative rgb=\"FFC00000\"/><x14:colorAxis rgb=\"FF000000\"/><x14:colorMarkers rgb=\"FF{color}\"/><x14:colorFirst rgb=\"FF{color}\"/><x14:colorLast rgb=\"FF{color}\"/><x14:colorHigh rgb=\"FF{color}\"/><x14:colorLow rgb=\"FF{color}\"/><x14:sparklines>{items}</x14:sparklines></x14:sparklineGroup>"));
    }
    out
}

/// A sheet with the editor's sparklines added to the file's: into its
/// sparkline extension, a new extension, or a new extension list.
fn with_sparklines(xml: &str, sheet: &crate::sheetfile::Sheet) -> String {
    let groups = spark_groups(sheet);
    if groups.is_empty() {
        return xml.to_string();
    }
    let Ok(evs) = events(xml) else { return xml.to_string() };
    let p = evs.iter().find_map(|e| match &e.kind {
        EvKind::Open { name, .. } if local(name.as_bytes()) == "worksheet" => Some(prefix_of(name.as_bytes())),
        _ => None,
    }).unwrap_or_default();
    // Where the worksheet's own child (or the sparkline groups) closes: an
    // extension list can also sit deeper, in conditional formats.
    let close_of_local = |l: &str| {
        let mut depth = 0usize;
        for e in &evs {
            match &e.kind {
                EvKind::Open { .. } => depth += 1,
                EvKind::Close { name } => {
                    if local(name.as_bytes()) == l && (l == "sparklineGroups" || depth == if l == "worksheet" { 1 } else { 2 }) {
                        return Some(e.start);
                    }
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        None
    };
    if xml.contains(SPARK_EXT)
        && let Some(at) = close_of_local("sparklineGroups")
    {
        return format!("{}{groups}{}", &xml[..at], &xml[at..]);
    }
    let ext = format!("<{p}ext uri=\"{SPARK_EXT}\" xmlns:x14=\"{X14}\"><x14:sparklineGroups xmlns:xm=\"{XM}\">{groups}</x14:sparklineGroups></{p}ext>");
    if let Some(at) = close_of_local("extLst") {
        return format!("{}{ext}{}", &xml[..at], &xml[at..]);
    }
    match close_of_local("worksheet") {
        Some(at) => format!("{}<{p}extLst>{ext}</{p}extLst>{}", &xml[..at], &xml[at..]),
        None => xml.to_string(),
    }
}

/// A sheet of the original file with the editor's content.
#[allow(clippy::too_many_arguments)]
fn patch_sheet(xml: &str, sheet: &crate::sheetfile::Sheet, parts: &SheetParts, read: Option<&crate::sheetfile::Sheet>, styles: &mut Styles, vals: Option<&HashMap<String, Value>>, own: &str, names: &Names, shifts: &[&Shift], own_outline: bool) -> Result<String> {
    let evs = events(xml)?;
    let p = evs.iter().find_map(|e| match &e.kind {
        EvKind::Open { name, .. } if local(name.as_bytes()) == "worksheet" => Some(prefix_of(name.as_bytes())),
        _ => None,
    }).unwrap_or_default();
    // Rows: the file's row attributes, moved, and the cells.
    let row_shifts: Vec<&Shift> = shifts.iter().copied().filter(|s| s.rows).collect();
    let mut rows: BTreeMap<u32, Vec<(String, String)>> = BTreeMap::new();
    for (r, attrs) in &parts.rows {
        let mut r2 = Some(*r);
        for s in &row_shifts {
            r2 = r2.and_then(|v| shift_pos(v, s.at, s.n));
        }
        if let Some(r2) = r2 {
            rows.insert(r2, attrs.clone());
        }
    }
    // The file's cells where they are now, with what the editor read from them.
    let mut was: HashMap<(u32, u32), (&OrigCell, Option<&crate::sheetfile::Cell>)> = HashMap::new();
    for (pos, oc) in &parts.cells {
        if let Some(np) = move_point(pos.0, pos.1, shifts) {
            was.insert(np, (oc, read.and_then(|s| s.cells.get(pos))));
        }
    }
    let prefixed = |c: String| if p.is_empty() { c } else { c.replace("<c ", &format!("<{p}c ")).replace("</c>", &format!("</{p}c>")).replace("<f>", &format!("<{p}f>")).replace("<f ", &format!("<{p}f ")).replace("</f>", &format!("</{p}f>")).replace("<v>", &format!("<{p}v>")).replace("</v>", &format!("</{p}v>")).replace("<is>", &format!("<{p}is>")).replace("</is>", &format!("</{p}is>")).replace("<t ", &format!("<{p}t ")).replace("</t>", &format!("</{p}t>")) };
    let mut by_row: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for ((r, c), cell) in &crate::sheetfile::cells_with_array_fill(sheet) {
        let st = styles.index(&cell.style);
        let out = match was.get(&(*r, *c)) {
            // Unchanged values stay exactly as the file had them (rich text,
            // shared strings, phonetic hints, …); not cells an array formula
            // fills, whose values the browser calculated.
            Some((oc, Some(read))) if !oc.formula && read.raw == cell.raw && read.style == cell.style && !vals.is_some_and(|v| v.contains_key(&cell_name(*r, *c))) => with_ref(&oc.xml, *r, *c),
            // Dynamic arrays keep their marker.
            Some((oc, _)) if oc.cm.is_some() && cell.raw.starts_with('=') => prefixed(cell_xml(*r, *c, cell, st, vals).replacen("<c ", &format!("<c cm=\"{}\" ", oc.cm.as_deref().unwrap_or("1")), 1)),
            _ => prefixed(cell_xml(*r, *c, cell, st, vals)),
        };
        by_row.entry(*r).or_default().push(out);
    }
    let mut data = format!("<{p}sheetData>");
    let all: std::collections::BTreeSet<u32> = rows.keys().chain(by_row.keys()).chain(sheet.heights.keys()).chain(sheet.row_levels.keys()).copied().chain(sheet.all_hidden_rows()).collect();
    for r in all {
        let mut a = vec![("r".to_string(), (r + 1).to_string())];
        let mut extra = rows.get(&r).cloned().unwrap_or_default();
        apply_row_size(&mut extra, sheet, r, own_outline);
        a.extend(extra);
        match by_row.get(&r) {
            Some(cells) => {
                data.push_str(&tag(&format!("{p}row"), &a, false));
                for c in cells {
                    data.push_str(c);
                }
                data.push_str(&format!("</{p}row>"));
            }
            None => data.push_str(&tag(&format!("{p}row"), &a, true)),
        }
    }
    data.push_str(&format!("</{p}sheetData>"));
    let cols = cols_xml(&p, &parts.cols, &sheet.widths, &sheet.hidden_cols, own_outline.then_some(&sheet.col_levels), shifts);
    // Page setup: written only where the editor changed it.
    let page = sheet.page.as_ref().filter(|pg| read.and_then(|r| r.page.as_ref()) != Some(*pg));
    let margins = page.and_then(|pg| pg.margins_xml(&p)).unwrap_or_default();
    let setup = page.map(|pg| tag(&format!("{p}pageSetup"), &pg.setup_attrs(), true)).unwrap_or_default();
    let fit_pr = page.map(|pg| if pg.fit.is_empty() { "0" } else { "1" });
    let (mut margins_done, mut setup_done, mut sheetpr_done) = (margins.is_empty(), setup.is_empty(), fit_pr.is_none());
    let merges = if sheet.merges.is_empty() {
        String::new()
    } else {
        format!("<{p}mergeCells count=\"{}\">{}</{p}mergeCells>", sheet.merges.len(), sheet.merges.iter().map(|(r1, c1, r2, c2)| format!("<{p}mergeCell ref=\"{}:{}\"/>", cell_name(*r1, *c1), cell_name(*r2, *c2))).collect::<String>())
    };
    let (mut mr, mut mc) = (0u32, 0u32);
    for (r, c) in sheet.cells.keys() {
        mr = mr.max(*r);
        mc = mc.max(*c);
    }
    let dimension = format!("A1:{}", cell_name(mr, mc));
    let frozen_changed = (sheet.frozen, sheet.frozen_cols) != (parts.frozen, parts.frozen_cols);
    let pane = crate::sheetfile::pane_xml(&p, sheet.frozen, sheet.frozen_cols);

    let filter = sheet.filter.as_ref().map(|f| f.xml(&p)).unwrap_or_default();
    // Dropdown lists made in the editor, added to the file's validations.
    let lists: String = sheet
        .lists
        .iter()
        .filter_map(|((r1, c1, r2, c2), vals)| {
            let v: Vec<String> = vals.iter().map(|v| v.replace([',', '"'], " ").trim().to_string()).filter(|v| !v.is_empty()).collect();
            let joined = v.join(",");
            (!v.is_empty() && joined.len() <= 255).then(|| format!("<{p}dataValidation type=\"list\" allowBlank=\"1\" showErrorMessage=\"1\" sqref=\"{}:{}\"><{p}formula1>\"{}\"</{p}formula1></{p}dataValidation>", cell_name(*r1, *c1), cell_name(*r2, *c2), x(&joined)))
        })
        .collect();
    let mut lists_done = lists.is_empty();
    let cf = cf_xml(&p, sheet, styles);
    let mut cf_done = cf.is_empty();
    let mut out = String::with_capacity(xml.len() + data.len());
    let (mut cols_done, mut merges_done, mut filter_done) = (false, false, false);
    let mut depth = 0usize;
    let mut i = 0;
    while i < evs.len() {
        let e = &evs[i];
        let (l, open) = match &e.kind {
            EvKind::Open { name, .. } => (local(name.as_bytes()), true),
            EvKind::Empty { name, .. } => (local(name.as_bytes()), false),
            EvKind::Close { name } => {
                let l = local(name.as_bytes());
                if l == "worksheet" && !filter_done {
                    out.push_str(&filter);
                    filter_done = true;
                }
                if l == "worksheet" && !merges_done {
                    out.push_str(&merges);
                    merges_done = true;
                }
                if l == "worksheet" && !cf_done {
                    out.push_str(&cf);
                    cf_done = true;
                }
                if l == "worksheet" && !lists_done {
                    out.push_str(&format!("<{p}dataValidations>{lists}</{p}dataValidations>"));
                    lists_done = true;
                }
                if l == "worksheet" && !margins_done {
                    out.push_str(&margins);
                    margins_done = true;
                }
                if l == "worksheet" && !setup_done {
                    out.push_str(&setup);
                    setup_done = true;
                }
                depth = depth.saturating_sub(1);
                out.push_str(&xml[e.start..e.end]);
                i += 1;
                continue;
            }
            EvKind::Other => {
                out.push_str(&xml[e.start..e.end]);
                i += 1;
                continue;
            }
        };
        let end = if open { close_of(&evs, i) } else { i };
        let top = depth == 1;
        // Fit to page lives in sheetPr, the first element of the sheet.
        if top && !sheetpr_done {
            let fit = fit_pr.unwrap_or("0");
            let mut pr_attrs = vec![("fitToPage".to_string(), fit.to_string())];
            if l == "sheetPr" {
                let (EvKind::Open { name, attrs } | EvKind::Empty { name, attrs }) = &e.kind else { unreachable!() };
                out.push_str(&tag(name, attrs, false));
                let mut k = i + 1;
                while k < end {
                    let (cl, ce) = match &evs[k].kind {
                        EvKind::Open { name, .. } => (local(name.as_bytes()), close_of(&evs, k)),
                        EvKind::Empty { name, .. } => (local(name.as_bytes()), k),
                        _ => (String::new(), k),
                    };
                    if cl == "pageSetUpPr" {
                        if let EvKind::Open { attrs, .. } | EvKind::Empty { attrs, .. } = &evs[k].kind {
                            pr_attrs = attrs.clone();
                            set_attr(&mut pr_attrs, "fitToPage", fit);
                        }
                    } else {
                        out.push_str(&xml[evs[k].start..evs[ce].end]);
                    }
                    k = ce + 1;
                }
                out.push_str(&tag(&format!("{p}pageSetUpPr"), &pr_attrs, true));
                out.push_str(&format!("</{name}>"));
                sheetpr_done = true;
                i = end + 1;
                continue;
            }
            if fit == "1" {
                out.push_str(&format!("<{p}sheetPr>{}</{p}sheetPr>", tag(&format!("{p}pageSetUpPr"), &pr_attrs, true)));
            }
            sheetpr_done = true;
        }
        if top && own_outline && l == "sheetFormatPr" {
            let (EvKind::Open { name, attrs } | EvKind::Empty { name, attrs }) = &e.kind else { unreachable!() };
            let mut attrs = attrs.clone();
            attrs.retain(|(k, _)| k != "outlineLevelRow" && k != "outlineLevelCol");
            if let Some(l) = sheet.row_levels.values().max() {
                set_attr(&mut attrs, "outlineLevelRow", &l.to_string());
            }
            if let Some(l) = sheet.col_levels.values().max() {
                set_attr(&mut attrs, "outlineLevelCol", &l.to_string());
            }
            out.push_str(&tag(name, &attrs, !open));
            i += 1;
            if open {
                depth += 1;
            }
            continue;
        }
        if top && !margins_done && l == "pageMargins" {
            out.push_str(&margins);
            margins_done = true;
            i = end + 1;
            continue;
        }
        if top && !margins_done && AFTER_PM.contains(&l.as_str()) {
            out.push_str(&margins);
            margins_done = true;
        }
        if top && !setup_done && l == "pageSetup" {
            // The file's own settings (paper size, …) with the editor's.
            let (EvKind::Open { name, attrs } | EvKind::Empty { name, attrs }) = &e.kind else { unreachable!() };
            let mut attrs = attrs.clone();
            attrs.retain(|(k, _)| !matches!(k.as_str(), "orientation" | "fitToWidth" | "fitToHeight"));
            for (k, v) in page.map(|pg| pg.setup_attrs()).unwrap_or_default() {
                set_attr(&mut attrs, &k, &v);
            }
            out.push_str(&tag(name, &attrs, true));
            setup_done = true;
            i = end + 1;
            continue;
        }
        if top && !setup_done && AFTER_PM[1..].contains(&l.as_str()) {
            if !margins_done {
                out.push_str(&margins);
                margins_done = true;
            }
            out.push_str(&setup);
            setup_done = true;
        }
        if top && l == "cols" {
            out.push_str(&cols);
            cols_done = true;
            i = end + 1;
            continue;
        }
        if top && l == "sheetData" {
            if !cols_done {
                out.push_str(&cols);
                cols_done = true;
            }
            out.push_str(&data);
            i = end + 1;
            continue;
        }
        if top && l == "dimension" {
            out.push_str(&format!("<{p}dimension ref=\"{dimension}\"/>"));
            i = end + 1;
            continue;
        }
        // The filter: the editor's (or none), where the file had one or in its place.
        if top && l == "autoFilter" {
            out.push_str(&filter);
            filter_done = true;
            i = end + 1;
            continue;
        }
        if top && !filter_done && AFTER_FILTER.contains(&l.as_str()) {
            out.push_str(&filter);
            filter_done = true;
        }
        if top && l == "mergeCells" {
            out.push_str(&merges);
            merges_done = true;
            i = end + 1;
            continue;
        }
        if top && !merges_done && AFTER_MERGES.contains(&l.as_str()) {
            out.push_str(&merges);
            merges_done = true;
        }
        if top && !cf_done && (l == "dataValidations" || AFTER_DV.contains(&l.as_str())) {
            out.push_str(&cf);
            cf_done = true;
        }
        if top && l == "dataValidations" && !lists_done {
            let part = rewrite_part(&xml[e.start..evs[end].end], Some(own), names, shifts)?;
            let at = part.rfind("</").unwrap_or(part.len());
            // The count is left out, so it can't disagree.
            let open_end = part.find('>').map(|i| i + 1).unwrap_or(0);
            let mut open_tag = part[..open_end].to_string();
            if let Some(i) = open_tag.find(" count=\"")
                && let Some(j) = open_tag[i + 8..].find('"')
            {
                open_tag.replace_range(i..i + 9 + j, "");
            }
            out.push_str(&format!("{open_tag}{}{lists}{}", &part[open_end..at], &part[at..]));
            lists_done = true;
            i = end + 1;
            continue;
        }
        if top && !lists_done && AFTER_DV.contains(&l.as_str()) {
            out.push_str(&format!("<{p}dataValidations>{lists}</{p}dataValidations>"));
            lists_done = true;
        }
        if frozen_changed && l == "sheetView" {
            // The view without its pane and selections, with the new pane.
            let (EvKind::Open { name, attrs } | EvKind::Empty { name, attrs }) = &e.kind else { unreachable!() };
            out.push_str(&tag(name, attrs, false));
            out.push_str(&pane);
            if open {
                let mut k = i + 1;
                while k < end {
                    let (cl, ce) = match &evs[k].kind {
                        EvKind::Open { name, .. } => (local(name.as_bytes()), close_of(&evs, k)),
                        EvKind::Empty { name, .. } => (local(name.as_bytes()), k),
                        _ => (String::new(), k),
                    };
                    if cl != "pane" && cl != "selection" {
                        out.push_str(&xml[evs[k].start..evs[ce].end]);
                    }
                    k = ce + 1;
                }
            }
            out.push_str(&format!("</{name}>"));
            i = end + 1;
            continue;
        }
        // Everything else: moved and renamed where needed.
        if depth >= 1 && (!shifts.is_empty() || matches!(l.as_str(), "conditionalFormatting" | "dataValidations" | "extLst" | "hyperlinks")) {
            let part = &xml[e.start..evs[end].end];
            out.push_str(&rewrite_part(part, Some(own), names, shifts)?);
            i = end + 1;
            continue;
        }
        out.push_str(&xml[e.start..e.end]);
        if open {
            depth += 1;
        }
        i += 1;
    }
    Ok(out)
}

/// The namespace prefix (with colon) of a document's root element.
fn root_prefix_of(evs: &[Ev]) -> String {
    evs.iter().find_map(|e| match &e.kind {
        EvKind::Open { name, .. } => Some(prefix_of(name.as_bytes())),
        _ => None,
    }).unwrap_or_default()
}

/// A table part with its column names taken from the header cells.
fn table_names(xml: &str, sheet: &crate::sheetfile::Sheet) -> Result<String> {
    let evs = events(xml)?;
    let mut area = None;
    let mut header = true;
    let mut col = 0u32;
    let mut used: HashSet<String> = HashSet::new();
    let mut out = String::with_capacity(xml.len());
    for e in &evs {
        match &e.kind {
            EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } => {
                let l = local(name.as_bytes());
                if l == "table" {
                    area = get_attr(attrs, "ref").and_then(|r| parse_area(&unescape(r)));
                    header = get_attr(attrs, "headerRowCount") != Some("0");
                }
                if l == "tableColumn"
                    && header
                    && let Some(a) = area
                {
                    let c = a.c1 + col;
                    col += 1;
                    let text = sheet.cells.get(&(a.r1, c)).map(|v| v.raw.strip_prefix('\'').unwrap_or(&v.raw).to_string()).filter(|v| !v.is_empty() && !v.starts_with('='));
                    let mut name_now = text.unwrap_or_else(|| format!("Column{col}"));
                    // Names must differ within a table.
                    let base = name_now.clone();
                    let mut k = 2;
                    while !used.insert(name_now.to_uppercase()) {
                        name_now = format!("{base}{k}");
                        k += 1;
                    }
                    let mut attrs = attrs.clone();
                    set_attr(&mut attrs, "name", &x(&name_now));
                    out.push_str(&tag(name, &attrs, matches!(e.kind, EvKind::Empty { .. })));
                    continue;
                }
                out.push_str(&xml[e.start..e.end]);
            }
            _ => out.push_str(&xml[e.start..e.end]),
        }
    }
    Ok(out)
}

// ------------------------------------------------------------ the package

/// Relationships of a part: id → (type, target).
pub(crate) fn rels_of(xml: &str) -> Vec<(String, String, String)> {
    let Ok(evs) = events(xml) else { return Vec::new() };
    evs.iter()
        .filter_map(|e| match &e.kind {
            EvKind::Empty { name, attrs } | EvKind::Open { name, attrs } if local(name.as_bytes()) == "Relationship" => Some((
                unescape(get_attr(attrs, "Id")?),
                unescape(get_attr(attrs, "Type").unwrap_or("")),
                unescape(get_attr(attrs, "Target").unwrap_or("")),
            )),
            _ => None,
        })
        .collect()
}

pub(crate) fn rels_path(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// Write `book` onto the original xlsx file `orig`.
pub fn write_onto(orig: &[u8], book: &Book, values: &HashMap<String, HashMap<String, Value>>) -> Result<Vec<u8>> {
    write_onto_with(orig, book, values, &|_: &str| None)
}

/// As `write_onto`, with the pictures put in in the editor (by upload name).
pub fn write_onto_with(orig: &[u8], book: &Book, values: &HashMap<String, HashMap<String, Value>>, uploads: crate::docxfile::Uploads) -> Result<Vec<u8>> {
    let zip = Archive::open(orig)?;
    let text = |n: &str| -> Result<Option<String>> { zip.text(n) };
    let wb_xml = text("xl/workbook.xml")?.ok_or_else(|| anyhow!("not a spreadsheet"))?;
    let wb_rels_xml = text("xl/_rels/workbook.xml.rels")?.unwrap_or_default();
    let wb_rels = rels_of(&wb_rels_xml);
    let target_of = |id: &str| wb_rels.iter().find(|(i, _, _)| i == id).map(|(_, _, t)| part_path("xl/workbook.xml", t));
    // The original sheets, in order: (name, sheet element attributes, part).
    let wb_evs = events(&wb_xml)?;
    let mut orig_sheets: Vec<OrigSheet> = Vec::new();
    let mut sheet_name_tag = String::from("sheet");
    for e in &wb_evs {
        if let EvKind::Empty { name, attrs } | EvKind::Open { name, attrs } = &e.kind
            && local(name.as_bytes()) == "sheet"
        {
            sheet_name_tag = name.clone();
            let n = unescape(get_attr(attrs, "name").unwrap_or(""));
            let part = get_attr(attrs, "id").and_then(|id| target_of(&unescape(id)));
            orig_sheets.push((n, attrs.clone(), part));
        }
    }
    // Sheet ids of the text form: "1".."n" are the original sheets in order.
    let orig_index = |id: &str| id.parse::<usize>().ok().filter(|k| *k >= 1 && *k <= orig_sheets.len()).map(|k| k - 1);
    let mut names = Names { by_name: HashMap::new(), shifts: HashMap::new() };
    for s in &book.shifts {
        names.shifts.entry(s.sheet.clone()).or_default().push(s.clone());
    }
    for sh in &book.sheets {
        if let Some(k) = orig_index(&sh.id) {
            names.by_name.insert(orig_sheets[k].0.to_uppercase(), (sh.id.clone(), sh.name.clone()));
        }
    }
    let kept: HashSet<usize> = book.sheets.iter().filter_map(|s| orig_index(&s.id)).collect();
    let decoded = crate::sheetfile::xlsx_styles(&zip).unwrap_or_default();
    // The file as the editor read it, to know which cells are unchanged.
    let read = crate::sheetfile::read_xlsx(orig).ok();
    let mut styles = Styles::new(text("xl/styles.xml")?, decoded, book.own_fonts, book.own_borders, book.own_valign)?;

    let mut changed: BTreeMap<String, String> = BTreeMap::new();
    let mut dropped: HashSet<String> = HashSet::new();
    dropped.insert("xl/calcChain.xml".into());
    // Sheets.
    let mut new_rels: Vec<(String, String)> = Vec::new(); // (rId, target)
    let mut sheet_tags: Vec<String> = Vec::new();
    let used_ids: HashSet<String> = wb_rels.iter().map(|(i, _, _)| i.clone()).collect();
    let mut next_rid = 1;
    let mut next_sheet_id = orig_sheets.iter().filter_map(|(_, a, _)| get_attr(a, "sheetId")?.parse::<u32>().ok()).max().unwrap_or(0).wrapping_add(1);
    let mut next_part = 1;
    let rid_key = orig_sheets.first().and_then(|(_, a, _)| a.iter().find(|(k, _)| k.ends_with(":id")).map(|(k, _)| k.clone())).unwrap_or_else(|| "r:id".into());
    let mut sheet_parts_out: Vec<(String, String)> = Vec::new();
    for sh in &book.sheets {
        let vals = values.get(&sh.id);
        let shifts = names.shifts_of(&sh.id);
        match orig_index(&sh.id).and_then(|k| orig_sheets[k].2.clone().map(|p| (k, p))) {
            Some((k, part)) => {
                sheet_parts_out.push((sh.id.clone(), part.clone()));
                let xml = text(&part)?.unwrap_or_default();
                let parts = sheet_parts(&xml)?;
                let own = orig_sheets[k].0.clone();
                let read_sheet = read.as_ref().and_then(|b| b.sheets.iter().find(|s| s.id == sh.id));
                changed.insert(part.clone(), with_sparklines(&patch_sheet(&xml, sh, &parts, read_sheet, &mut styles, vals, &own, &names, &shifts, book.own_outline)?, sh));
                // Parts belonging to the sheet follow moved rows and columns;
                // tables keep their column names equal to their header cells
                // (Excel repairs the file otherwise).
                if let Some(rx) = text(&rels_path(&part))? {
                    for (_, ty, target) in rels_of(&rx) {
                        let tp = part_path(&part, &target);
                        let table = ty.ends_with("/table");
                        if !(table || (!shifts.is_empty() && ["/comments", "/drawing", "/vmlDrawing"].iter().any(|t| ty.ends_with(t)))) {
                            continue;
                        }
                        let Some(px) = text(&tp)? else { continue };
                        // A part that can't be read (VML isn't always well-formed) stays as it was.
                        let Ok(mut nx) = (if shifts.is_empty() { Ok(px.clone()) } else { rewrite_part(&px, Some(&own), &names, &shifts) }) else { continue };
                        if table && let Ok(t) = table_names(&nx, sh) {
                            nx = t;
                        }
                        if nx != px {
                            changed.insert(tp, nx);
                        }
                    }
                }
                let mut attrs = orig_sheets[k].1.clone();
                set_attr(&mut attrs, "name", &x(&sh.name));
                sheet_tags.push(tag(&sheet_name_tag, &attrs, true));
            }
            None => {
                // A new sheet.
                while zip.has(&format!("xl/worksheets/sheet{next_part}.xml")) || changed.contains_key(&format!("xl/worksheets/sheet{next_part}.xml")) {
                    next_part += 1;
                }
                let part = format!("xl/worksheets/sheet{next_part}.xml");
                sheet_parts_out.push((sh.id.clone(), part.clone()));
                let parts = SheetParts { rows: BTreeMap::new(), cols: Vec::new(), frozen: 0, frozen_cols: 0, cells: HashMap::new() };
                let skeleton: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><dimension ref=\"A1\"/><sheetViews><sheetView workbookViewId=\"0\"/></sheetViews><sheetFormatPr defaultRowHeight=\"15\"/><sheetData/><pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/></worksheet>";
                changed.insert(part.clone(), with_sparklines(&patch_sheet(skeleton, sh, &parts, None, &mut styles, vals, &sh.name, &names, &[], book.own_outline)?, sh));
                while used_ids.contains(&format!("rIdK{next_rid}")) {
                    next_rid += 1;
                }
                let rid = format!("rIdK{next_rid}");
                next_rid += 1;
                new_rels.push((rid.clone(), format!("worksheets/sheet{next_part}.xml")));
                next_part += 1;
                let attrs = vec![("name".to_string(), x(&sh.name)), ("sheetId".to_string(), next_sheet_id.to_string()), (rid_key.clone(), rid)];
                next_sheet_id = next_sheet_id.wrapping_add(1);
                sheet_tags.push(tag(&sheet_name_tag, &attrs, true));
            }
        }
    }
    // Deleted sheets: their parts and relationships go.
    let mut dropped_rids: HashSet<String> = HashSet::new();
    for (k, (_, attrs, part)) in orig_sheets.iter().enumerate() {
        if kept.contains(&k) {
            continue;
        }
        if let Some(id) = get_attr(attrs, "id") {
            dropped_rids.insert(unescape(id));
        }
        if let Some(p) = part {
            dropped.insert(p.clone());
            dropped.insert(rels_path(p));
        }
    }
    for (id, ty, _) in &wb_rels {
        if ty.ends_with("/calcChain") {
            dropped_rids.insert(id.clone());
        }
    }
    // Old sheet position → new position (for sheet-local names).
    let new_pos: HashMap<usize, usize> = book.sheets.iter().enumerate().filter_map(|(i, s)| orig_index(&s.id).map(|k| (k, i))).collect();

    // Names the editor writes: the workbook's own (with `O names`) and the
    // print areas of sheets whose page setup changed.
    let page_changed = |i: usize| {
        let sh = &book.sheets[i];
        sh.page.is_some() && read.as_ref().and_then(|b| b.sheets.iter().find(|s| s.id == sh.id)).and_then(|s| s.page.as_ref()) != sh.page.as_ref()
    };
    // A name the editor holds as it was read stays the file's element (which
    // follows renamed sheets and moved rows below); others are written new.
    let read_names: HashSet<(String, String)> = read.as_ref().map(|b| b.names.iter().cloned().collect()).unwrap_or_default();
    let kept_names: HashSet<String> = book.names.iter().filter(|n| read_names.contains(*n)).map(|(n, _)| n.to_ascii_lowercase()).collect();
    let editor_names = {
        let mut b = book.clone();
        if book.own_names {
            b.names.retain(|(n, _)| !kept_names.contains(&n.to_ascii_lowercase()));
        } else {
            b.names.clear();
        }
        crate::sheetfile::defined_names_xml(&root_prefix_of(&wb_evs), &b, |i| page_changed(i).then_some(i))
    };
    let has_names = wb_evs.iter().any(|e| matches!(&e.kind, EvKind::Open { name, .. } | EvKind::Empty { name, .. } if local(name.as_bytes()) == "definedNames"));
    // Workbook: sheets, names, views, calculation.
    let mut out = String::with_capacity(wb_xml.len() + 512);
    let mut i = 0;
    let mut calc_seen = false;
    let mut insert_calc_after: Option<usize> = None;
    let root_prefix = wb_evs.iter().find_map(|e| match &e.kind {
        EvKind::Open { name, .. } if local(name.as_bytes()) == "workbook" => Some(prefix_of(name.as_bytes())),
        _ => None,
    }).unwrap_or_default();
    while i < wb_evs.len() {
        let e = &wb_evs[i];
        let (name, attrs, open) = match &e.kind {
            EvKind::Open { name, attrs } => (name.clone(), attrs.clone(), true),
            EvKind::Empty { name, attrs } => (name.clone(), attrs.clone(), false),
            EvKind::Close { name } => {
                let l = local(name.as_bytes());
                if l == "definedNames" {
                    out.push_str(&editor_names);
                }
                if matches!(l.as_str(), "sheets" | "definedNames" | "externalReferences") {
                    insert_calc_after = Some(out.len() + (e.end - e.start));
                }
                if l == "workbook" && !calc_seen
                    && let Some(at) = insert_calc_after
                {
                    out.insert_str(at, &format!("<{root_prefix}calcPr fullCalcOnLoad=\"1\"/>"));
                    calc_seen = true;
                }
                out.push_str(&wb_xml[e.start..e.end]);
                i += 1;
                continue;
            }
            EvKind::Other => {
                out.push_str(&wb_xml[e.start..e.end]);
                i += 1;
                continue;
            }
        };
        let end = if open { close_of(&wb_evs, i) } else { i };
        match local(name.as_bytes()).as_str() {
            "sheets" => {
                out.push_str(&tag(&name, &attrs, false));
                out.push_str(&sheet_tags.concat());
                out.push_str(&format!("</{name}>"));
                if !has_names && !editor_names.is_empty() {
                    out.push_str(&format!("<{root_prefix}definedNames>{editor_names}</{root_prefix}definedNames>"));
                }
                insert_calc_after = Some(out.len());
                i = end + 1;
                continue;
            }
            "definedNames" if !open => {
                // An empty list: the editor's names, if any.
                if editor_names.is_empty() {
                    out.push_str(&wb_xml[e.start..e.end]);
                } else {
                    out.push_str(&format!("<{name}>{editor_names}</{name}>"));
                }
                insert_calc_after = Some(out.len());
                i += 1;
                continue;
            }
            "definedName" if open => {
                let mut attrs = attrs;
                let dn = unescape(get_attr(&attrs, "name").unwrap_or(""));
                let local_id = get_attr(&attrs, "localSheetId").and_then(|v| v.parse::<usize>().ok());
                // Replaced by the editor's: the workbook's own names, and print areas set anew.
                let replaced = match local_id {
                    None => book.own_names && !dn.to_ascii_lowercase().starts_with("_xlnm.") && !kept_names.contains(&dn.to_ascii_lowercase()),
                    Some(k) => dn.eq_ignore_ascii_case("_xlnm.Print_Area") && new_pos.get(&k).is_some_and(|n| page_changed(*n)),
                };
                if replaced {
                    i = end + 1;
                    continue;
                }
                if let Some(k) = get_attr(&attrs, "localSheetId").and_then(|v| v.parse::<usize>().ok()) {
                    match new_pos.get(&k) {
                        Some(n) => set_attr(&mut attrs, "localSheetId", &n.to_string()),
                        None => {
                            i = end + 1;
                            continue;
                        }
                    }
                }
                let inner = unescape(&wb_xml[e.end..wb_evs[end].start]);
                out.push_str(&tag(&name, &attrs, false));
                out.push_str(&x(&rewrite_formula(&inner, None, &names)));
                out.push_str(&wb_xml[wb_evs[end].start..wb_evs[end].end]);
                i = end + 1;
                continue;
            }
            "workbookView" => {
                let mut attrs = attrs;
                for k in ["activeTab", "firstSheet"] {
                    if get_attr(&attrs, k).and_then(|v| v.parse::<usize>().ok()).is_some_and(|v| v >= book.sheets.len()) {
                        set_attr(&mut attrs, k, "0");
                    }
                }
                out.push_str(&tag(&name, &attrs, !open));
            }
            "calcPr" => {
                let mut attrs = attrs;
                set_attr(&mut attrs, "fullCalcOnLoad", "1");
                out.push_str(&tag(&name, &attrs, !open));
                calc_seen = true;
            }
            _ => out.push_str(&wb_xml[e.start..e.end]),
        }
        i += 1;
    }
    changed.insert("xl/workbook.xml".into(), out);

    // Workbook relationships.
    if !new_rels.is_empty() || !dropped_rids.is_empty() {
        let evs = events(&wb_rels_xml)?;
        let mut out = String::new();
        let mut i = 0;
        while i < evs.len() {
            let e = &evs[i];
            match &e.kind {
                EvKind::Empty { name, attrs } | EvKind::Open { name, attrs } if local(name.as_bytes()) == "Relationship" => {
                    let end = if matches!(e.kind, EvKind::Open { .. }) { close_of(&evs, i) } else { i };
                    if !get_attr(attrs, "Id").is_some_and(|id| dropped_rids.contains(&unescape(id))) {
                        out.push_str(&wb_rels_xml[e.start..evs[end].end]);
                    }
                    i = end + 1;
                    continue;
                }
                EvKind::Close { name } if local(name.as_bytes()) == "Relationships" => {
                    for (rid, target) in &new_rels {
                        out.push_str(&format!("<Relationship Id=\"{rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"{target}\"/>"));
                    }
                    out.push_str(&wb_rels_xml[e.start..e.end]);
                }
                _ => out.push_str(&wb_rels_xml[e.start..e.end]),
            }
            i += 1;
        }
        changed.insert("xl/_rels/workbook.xml.rels".into(), out);
    }
    // Content types.
    if let Some(ct) = text("[Content_Types].xml")? {
        let evs = events(&ct)?;
        let mut out = String::new();
        let new_parts: Vec<String> = new_rels.iter().map(|(_, t)| format!("/xl/{t}")).collect();
        for e in &evs {
            match &e.kind {
                EvKind::Empty { name, attrs } if local(name.as_bytes()) == "Override" => {
                    let part = unescape(get_attr(attrs, "PartName").unwrap_or(""));
                    if !dropped.contains(part.trim_start_matches('/')) {
                        out.push_str(&ct[e.start..e.end]);
                    }
                }
                EvKind::Close { name } if local(name.as_bytes()) == "Types" => {
                    for p in &new_parts {
                        out.push_str(&format!("<Override PartName=\"{p}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"));
                    }
                    out.push_str(&ct[e.start..e.end]);
                }
                _ => out.push_str(&ct[e.start..e.end]),
            }
        }
        changed.insert("[Content_Types].xml".into(), out);
    }
    // Charts and pivot caches refer to sheets by name and cell.
    let renamed = book.sheets.iter().any(|s| orig_index(&s.id).is_some_and(|k| orig_sheets[k].0 != s.name));
    if renamed || !book.shifts.is_empty() || kept.len() < orig_sheets.len() {
        for n in zip.names().map(str::to_string).collect::<Vec<_>>() {
            if (n.starts_with("xl/charts/chart") || n.starts_with("xl/pivotCache/pivotCacheDefinition")) && n.ends_with(".xml") && !changed.contains_key(&n)
                && let Some(px) = text(&n)?
                && let Ok(nx) = rewrite_part(&px, None, &names, &[])
            {
                changed.insert(n, nx);
            }
        }
    }
    if let Some(st) = styles.finish()? {
        changed.insert("xl/styles.xml".into(), st);
    }
    let media = crate::sheetchart::add_charts(&zip, orig, &mut changed, book, &sheet_parts_out, uploads)?;
    crate::sheetnotes::write_notes(&zip, orig, &mut changed, book, &sheet_parts_out)?;
    crate::sheetpivot::write_pivots(&zip, &mut changed, &mut dropped, book, values, &sheet_parts_out)?;
    // The package: unchanged entries as they were, changed ones new.
    let mut entries = Vec::new();
    let mut written: HashSet<String> = HashSet::new();
    for n in zip.names().map(str::to_string).collect::<Vec<_>>() {
        if dropped.contains(&n) || !written.insert(n.clone()) {
            continue;
        }
        match changed.get(&n) {
            Some(c) => entries.push(OutEntry::new(&n, c.as_bytes())),
            None => {
                if let Some(raw) = zip.raw(&n)? {
                    entries.push(raw);
                }
            }
        }
    }
    for (n, c) in &changed {
        if !written.contains(n) {
            entries.push(OutEntry::new(n, c.as_bytes()));
        }
    }
    for (n, b) in &media {
        if !written.contains(n) && !changed.contains_key(n) {
            entries.push(OutEntry::new(n, b));
        }
    }
    Ok(write(&entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(pairs: &[(&str, &str, &str)], shifts: Vec<Shift>) -> Names {
        let mut n = Names { by_name: HashMap::new(), shifts: HashMap::new() };
        for (orig, id, now) in pairs {
            n.by_name.insert(orig.to_uppercase(), (id.to_string(), now.to_string()));
        }
        for s in shifts {
            n.shifts.entry(s.sheet.clone()).or_default().push(s);
        }
        n
    }

    fn shift(sheet: &str, rows: bool, at: u32, n: i64) -> Shift {
        Shift { sheet: sheet.into(), rows, at, n, tag: String::new() }
    }

    #[test]
    fn table_columns_follow_header_cells() {
        let mut sh = crate::sheetfile::Sheet::default();
        sh.cells.insert((1, 1), crate::sheetfile::Cell { raw: "Menge".into(), style: String::new() });
        sh.cells.insert((1, 2), crate::sheetfile::Cell { raw: "Menge".into(), style: String::new() });
        let xml = r#"<table xmlns="x" id="1" name="T" ref="B2:D5"><autoFilter ref="B2:D5"/><tableColumns count="3"><tableColumn id="1" name="A"/><tableColumn id="2" name="B"/><tableColumn id="3" name="C"/></tableColumns></table>"#;
        let out = table_names(xml, &sh).unwrap();
        assert!(out.contains(r#"<tableColumn id="1" name="Menge"/><tableColumn id="2" name="Menge2"/><tableColumn id="3" name="Column3"/>"#), "{out}");
    }

    #[test]
    fn positions_and_formulas() {
        assert_eq!(shift_pos(3, 2, 2), Some(5));
        assert_eq!(shift_pos(1, 2, 2), Some(1));
        assert_eq!(shift_pos(2, 2, -2), None);
        assert_eq!(shift_pos(4, 2, -2), Some(2));
        assert_eq!(shift_span(1, 5, 2, -2), Some((1, 3)));
        assert_eq!(shift_span(2, 3, 2, -2), None);
        assert_eq!(shift_span(1, 5, 3, 1), Some((1, 6)));
        let n = names(&[("Umsatz", "1", "Verkauf"), ("Notizen", "2", "Notizen")], vec![shift("1", true, 2, 1)]);
        assert_eq!(rewrite_formula("Umsatz!$B$2:$B$5", None, &n), "Verkauf!$B$2:$B$6");
        assert_eq!(rewrite_formula("SUM('Umsatz'!A1:A2)+Notizen!A3", None, &n), "SUM(Verkauf!A1:A2)+Notizen!A3");
        assert_eq!(rewrite_formula("B4>110", Some("Umsatz"), &n), "B5>110");
        assert_eq!(rewrite_formula("\"Umsatz!A5\"&LOG10(A1)", Some("Umsatz"), &n), "\"Umsatz!A5\"&LOG10(A1)");
        assert_eq!(rewrite_formula("Gone!A1", None, &n), "Gone!#REF!");
        let d = names(&[("My Sheet", "1", "My Sheet")], vec![shift("1", true, 1, -2)]);
        assert_eq!(rewrite_formula("'My Sheet'!A2+'My Sheet'!A5", None, &d), "'My Sheet'!#REF!+'My Sheet'!A3");
        assert_eq!(shift_sqref("A1:B3 D2", &[&shift("1", false, 0, 1)]).as_deref(), Some("B1:C3 E2"));
        assert_eq!(rewrite_anchor("Anchor", "", "1, 23, 0, 8, 2, 47, 1, -4", &[&shift("1", true, 0, 3)]), "1, 23, 3, 8, 2, 47, 4, -4");
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;
    use crate::sheetfile::{read_xlsx, Cell, Sheet};
    use crate::xml::Node;

    /// A workbook saved by LibreOffice: a chart, a comment, merged cells, a
    /// conditional format, validation, a hidden column, a tall first row, a
    /// named range and a second sheet with a formula into the first.
    const FILE: &[u8] = include_bytes!("testdata/libreoffice-chart.xlsx");

    /// Insert rows like the editor does: cells and merges move, the shift is logged.
    fn insert_rows(book: &mut Book, sid: &str, at: u32, n: u32) {
        let sh = book.sheets.iter_mut().find(|s| s.id == sid).unwrap();
        sh.cells = std::mem::take(&mut sh.cells).into_iter().map(|((r, c), v)| ((if r >= at { r + n } else { r }, c), v)).collect();
        for m in &mut sh.merges {
            if m.0 >= at {
                m.0 += n;
                m.2 += n;
            }
        }
        book.shifts.push(Shift { sheet: sid.into(), rows: true, at, n: n as i64, tag: "t1".into() });
    }

    #[test]
    fn keeps_what_the_editor_does_not_hold() {
        let mut book = read_xlsx(FILE).unwrap();
        assert_eq!(book.sheets[0].merges, vec![(0, 4, 0, 6)]);
        assert!(book.sheets[0].cells[&(0, 4)].style.contains("x="));
        // Edits: a value, a row inserted at row 3, bold on B1, a renamed
        // sheet (the other sheet's formula follows, as the editor does it),
        // and a new sheet.
        book.sheets[0].cells.insert((1, 1), Cell { raw: "105".into(), style: String::new() });
        insert_rows(&mut book, "1", 2, 1);
        book.sheets[0].cells.insert((2, 0), Cell { raw: "Neu".into(), style: String::new() });
        book.sheets[0].cells.insert((2, 1), Cell { raw: "50".into(), style: String::new() });
        // The editor moves references in cells itself.
        book.sheets[0].cells.get_mut(&(6, 1)).unwrap().raw = "=SUM(B2:B6)".into();
        let b1 = book.sheets[0].cells[&(0, 1)].style.clone();
        book.sheets[0].cells.get_mut(&(0, 1)).unwrap().style = if b1.is_empty() { "b".into() } else { format!("b;{b1}") };
        book.sheets[0].name = "Verkauf".into();
        book.sheets[1].cells.insert((0, 0), Cell { raw: "=Verkauf!B7*2".into(), style: String::new() });
        book.sheets.push(Sheet { id: "k2x".into(), name: "Neu".into(), cells: [((0, 0), Cell { raw: "hallo".into(), style: "i".into() })].into(), ..Default::default() });
        let values = HashMap::from([("2".to_string(), HashMap::from([("A1".to_string(), serde_json::json!(1030))]))]);
        let out = write_onto(FILE, &book, &values).unwrap();
        if let Ok(path) = std::env::var("ONDURA_XLSX_OUT") {
            std::fs::write(path, &out).unwrap();
        }

        let back = read_xlsx(&out).unwrap();
        assert_eq!(back.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Verkauf", "Notizen", "Neu"]);
        let v = &back.sheets[0];
        assert_eq!(v.cells[&(1, 1)].raw, "105");
        assert_eq!(v.cells[&(2, 0)].raw, "Neu");
        assert_eq!(v.cells[&(6, 1)].raw, "=SUM(B2:B6)");
        assert!(Style::parse(&v.cells[&(0, 1)].style).bold);
        assert_eq!(v.merges, vec![(0, 4, 0, 6)]);
        assert_eq!(back.sheets[1].cells[&(0, 0)].raw, "=Verkauf!B7*2");
        assert!(Style::parse(&back.sheets[2].cells[&(0, 0)].style).italic);

        let zip = Archive::open(&out).unwrap();
        let names: Vec<&str> = zip.names().collect();
        for part in ["xl/charts/chart1.xml", "xl/drawings/drawing1.xml", "xl/comments1.xml", "xl/drawings/vmlDrawing1.vml", "xl/theme/theme1.xml", "docProps/core.xml"] {
            assert!(names.contains(&part), "{part} kept");
        }
        // Every XML part is well-formed.
        for n in &names {
            if n.ends_with(".xml") || n.ends_with(".rels") {
                Node::parse(&zip.text(n).unwrap().unwrap()).unwrap_or_else(|e| panic!("{n}: {e}"));
            }
        }
        let sheet = zip.text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(sheet.contains("<mergeCell ref=\"E1:G1\"/>"));
        assert!(sheet.contains("sqref=\"B2:B6\""), "conditional format moved");
        assert!(sheet.contains("sqref=\"C2:C6\""), "validation moved");
        assert!(sheet.contains("hidden=\"true\""), "hidden column kept");
        assert!(sheet.contains("ht=\"25.5\""), "row height kept");
        assert!(sheet.contains("<drawing r:id=\"rId2\"/>") && sheet.contains("<legacyDrawing r:id=\"rId3\"/>"));
        assert!(sheet.find("<mergeCells").unwrap() < sheet.find("<conditionalFormatting").unwrap());
        let chart = zip.text("xl/charts/chart1.xml").unwrap().unwrap();
        assert!(chart.contains("<c:f>Verkauf!$B$2:$B$6</c:f>") && !chart.contains("Umsatz!"));
        let drawing = zip.text("xl/drawings/drawing1.xml").unwrap().unwrap();
        assert!(drawing.contains("<xdr:row>3</xdr:row>") && drawing.contains("<xdr:row>18</xdr:row>"), "chart anchor moved");
        let wb = zip.text("xl/workbook.xml").unwrap().unwrap();
        assert!(wb.contains(">Verkauf!$B$2:$B$6</definedName>"));
        assert!(wb.contains("fullCalcOnLoad=\"1\""));
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("/xl/worksheets/sheet3.xml"));
        assert!(zip.text("xl/comments1.xml").unwrap().unwrap().contains("ref=\"A2\""));

        // Deleting the second sheet takes its part and relationship along.
        let mut less = read_xlsx(&out).unwrap();
        less.sheets.retain(|s| s.name != "Notizen");
        // Ids of the text form are positions in the file read.
        let out2 = write_onto(&out, &less, &HashMap::new()).unwrap();
        let z2 = Archive::open(&out2).unwrap();
        assert!(!z2.names().any(|n| n == "xl/worksheets/sheet2.xml"));
        assert!(!z2.text("[Content_Types].xml").unwrap().unwrap().contains("sheet2.xml"));
        assert_eq!(read_xlsx(&out2).unwrap().sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Verkauf", "Neu"]);
        // A cell format nobody changed is used as it is.
        let mut same = read_xlsx(FILE).unwrap();
        same.sheets[0].cells.insert((9, 0), Cell { raw: "x".into(), style: String::new() });
        let out3 = write_onto(FILE, &same, &HashMap::new()).unwrap();
        let z3 = Archive::open(&out3).unwrap();
        assert_eq!(z3.read("xl/styles.xml").unwrap(), Archive::open(FILE).unwrap().read("xl/styles.xml").unwrap());
        assert!(z3.text("xl/worksheets/sheet1.xml").unwrap().unwrap().contains("<c r=\"E1\" s=\"1\""));
    }

    /// LibreOffice: rich text in D1, an array formula over C2:C4, a tall
    /// row 6 and a hidden row 7.
    const RICH: &[u8] = include_bytes!("testdata/libreoffice-rich.xlsx");

    #[test]
    fn rich_text_array_formulas_and_row_sizes() {
        let mut book = read_xlsx(RICH).unwrap();
        let sh = &book.sheets[0];
        assert_eq!(sh.cells[&(0, 3)].raw, "Wichtig: rot");
        assert_eq!(sh.cells[&(1, 2)].raw, "=A2:A4*B2:B4");
        assert!(sh.cells[&(1, 2)].style.contains("ar=C2:C4"));
        assert_eq!(sh.heights.get(&5), Some(&57));
        assert!(sh.hidden_rows.contains(&6));
        // An edit elsewhere: rich text, the array formula and the rows stay.
        book.sheets[0].cells.get_mut(&(1, 1)).unwrap().raw = "11".into();
        let values = HashMap::from([("1".to_string(), HashMap::from([("C2".to_string(), serde_json::json!(11)), ("C3".to_string(), serde_json::json!(40)), ("C4".to_string(), serde_json::json!(90))]))]);
        let out = write_onto(RICH, &book, &values).unwrap();
        let xml = Archive::open(&out).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(xml.contains(r#"<c r="D1" s="1" t="s"><v>2</v></c>"#), "rich text kept as it was");
        assert!(xml.contains(r#"<f t="array" ref="C2:C4">A2:A4*B2:B4</f><v>11</v>"#), "{xml}");
        assert!(xml.contains(r#"<c r="C3"><v>40</v></c>"#));
        assert!(xml.contains(r#"ht="42.5" hidden="false" customHeight="true""#));
        assert!(xml.contains(r#"<row r="7" customFormat="false" ht="12.8" hidden="true""#));
        let back = read_xlsx(&out).unwrap();
        assert!(back.sheets[0].cells[&(1, 2)].style.contains("ar=C2:C4"));
        // Sizes changed in the editor: a lower row 6, row 7 shown, column B hidden.
        let mut b2 = back.clone();
        b2.sheets[0].heights.insert(5, 40);
        b2.sheets[0].hidden_rows.clear();
        b2.sheets[0].hidden_cols.insert(1);
        let out2 = write_onto(&out, &b2, &HashMap::new()).unwrap();
        let x2 = Archive::open(&out2).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(x2.contains(r#"<row r="6" customFormat="false" ht="30" hidden="false" customHeight="1""#), "{x2}");
        assert!(x2.contains(r#"<row r="7" customFormat="false" ht="12.8" customHeight="false""#));
        assert!(x2.contains(r#"<col min="2" max="2" hidden="1" width="8.43"/>"#) || x2.contains(r#"hidden="1""#));
        let b3 = read_xlsx(&out2).unwrap();
        assert!(b3.sheets[0].hidden_cols.contains(&1) && b3.sheets[0].hidden_rows.is_empty());
        assert_eq!(b3.sheets[0].heights.get(&5), Some(&40));
    }

    #[test]
    fn sparklines_are_added() {
        let mut book = crate::sheetfile::Book::empty("Plan");
        book.sheets[0].cells.insert((0, 0), crate::sheetfile::Cell { raw: "1".into(), style: String::new() });
        let base = crate::sheetfile::write_xlsx(&book, &Default::default());
        let text = format!("{}K\t1\tk1\t{}\n", read_xlsx(&base).unwrap().to_text(), serde_json::json!({ "type": "column", "color": "#C00000", "items": [["A1:E1", "F1"]] }));
        let b = crate::sheetfile::Book::parse(&text);
        assert_eq!(b.sheets[0].sparks.len(), 1);
        let out = write_onto(&base, &b, &Default::default()).unwrap();
        let ws = Archive::open(&out).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(ws.contains("<x14:sparklineGroup ") && ws.contains("type=\"column\"") && ws.contains("<xm:f>Plan!A1:E1</xm:f><xm:sqref>F1</xm:sqref>") && ws.contains("FFC00000"), "{ws}");
        assert!(events(&ws).is_ok());
        let ex = crate::sheetlook::extras(&out).unwrap();
        assert_eq!(ex["sheets"]["1"]["sparks"][0]["items"][0][1], "F1", "{ex}");
        // Writing again adds the group to the same extension.
        let again = write_onto(&out, &b, &Default::default()).unwrap();
        let ws2 = Archive::open(&again).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert_eq!(ws2.matches(SPARK_EXT).count(), 1, "{ws2}");
    }

    #[test]
    fn page_setup_outline_and_names() {
        use crate::sheetfile::{write_xlsx, Book, PageSetup};
        let unzip = |d: &[u8], n: &str| crate::zipread::Archive::open(d).unwrap().text(n).unwrap().unwrap();
        for orig in [FILE.to_vec(), write_xlsx(&Book::empty("Sheet1"), &HashMap::new())] {
            let mut book = read_xlsx(&orig).unwrap();
            assert!(book.own_outline && book.own_names);
            // Unchanged: the file's page settings stay as they are.
            let same = write_onto(&orig, &book, &HashMap::new()).unwrap();
            assert_eq!(read_xlsx(&same).unwrap().sheets[0].page, book.sheets[0].page);
            let sh = &mut book.sheets[0];
            sh.page = Some(PageSetup { landscape: true, margins: "narrow".into(), fit: "width".into(), area: "A1:C9".into() });
            sh.row_levels.extend([(2, 1), (3, 2)]);
            sh.hidden_rows.insert(3);
            sh.col_levels.insert(1, 1);
            book.names.push(("Summe".into(), format!("{}!$B$2:$B$6", crate::sheetfile::sheet_area_ref(&book.sheets[0].name, "A1").split('!').next().unwrap())));
            let text = book.to_text();
            assert!(text.contains("Q\t1\tl\tnarrow\twidth\tA1:C9") && text.contains("D\tSumme\t") && text.contains("O\toutline") && text.contains("\th\t2\n"));
            assert_eq!(Book::parse(&text), book);
            let out = write_onto(&orig, &book, &HashMap::new()).unwrap();
            let ws = unzip(&out, "xl/worksheets/sheet1.xml");
            assert!(ws.contains("orientation=\"landscape\"") && ws.contains("fitToHeight=\"0\"") && ws.contains("fitToPage=\"1\"") && ws.contains("left=\"0.25\""), "{ws}");
            assert!(ws.contains("outlineLevelRow=\"2\"") && ws.contains("outlineLevel=\"2\"") && ws.contains("outlineLevelCol=\"1\""), "{ws}");
            let wb = unzip(&out, "xl/workbook.xml");
            assert!(wb.contains("_xlnm.Print_Area") && wb.contains("$A$1:$C$9") && wb.contains("name=\"Summe\""), "{wb}");
            assert_eq!(wb.matches("_xlnm.Print_Area\" localSheetId=\"0\"").count(), 1);
            let back = read_xlsx(&out).unwrap();
            assert_eq!(back.sheets[0].page, book.sheets[0].page);
            assert_eq!(back.sheets[0].row_levels, book.sheets[0].row_levels);
            assert_eq!(back.sheets[0].col_levels, book.sheets[0].col_levels);
            assert_eq!(back.names, book.names);
            // A fresh file says the same.
            let fresh = read_xlsx(&write_xlsx(&book, &HashMap::new())).unwrap();
            assert_eq!((fresh.sheets[0].page.clone(), fresh.names.clone(), fresh.sheets[0].row_levels.clone()), (book.sheets[0].page.clone(), book.names.clone(), book.sheets[0].row_levels.clone()));
            // Taken away again.
            let mut less = back.clone();
            less.names.clear();
            less.sheets[0].row_levels.clear();
            less.sheets[0].col_levels.clear();
            less.sheets[0].page.as_mut().unwrap().area.clear();
            let out2 = write_onto(&out, &less, &HashMap::new()).unwrap();
            let (ws2, wb2) = (unzip(&out2, "xl/worksheets/sheet1.xml"), unzip(&out2, "xl/workbook.xml"));
            assert!(!ws2.contains("outlineLevel") && !wb2.contains("Summe") && !wb2.contains("Print_Area"), "{ws2}\n{wb2}");
        }
    }
}
