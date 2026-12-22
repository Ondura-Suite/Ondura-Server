//! Preview pictures of Office and OpenDocument files without any outside
//! program: a drawing of the first page made from the file's text —
//! paragraphs and headings for documents, the first cells for spreadsheets,
//! title and points for presentations. Presentations (and files without
//! readable text) use the picture the file carries itself, when it has one.
//!
//! The drawing is an SVG built here with every piece of text escaped, so it
//! carries no script or outside reference.

use anyhow::Result;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::zipread::Archive;

/// A preview picture.
pub struct Picture {
    pub content_type: &'static str,
    pub data: Vec<u8>,
}

/// What a file looks like on its first page, as far as a preview needs.
#[derive(Debug, Default, PartialEq)]
pub enum Outline {
    #[default]
    Empty,
    /// Paragraphs: (text, heading level 0 = body).
    Document(Vec<(String, u8)>),
    /// Rows of cell texts.
    Sheet(Vec<Vec<String>>),
    /// Title and points of the first slide.
    Slide(String, Vec<String>),
}

const MAX_PARAGRAPHS: usize = 60;
const MAX_ROWS: usize = 24;
const MAX_COLS: usize = 8;


/// The preview of a file by its extension, or `None` if this kind of file
/// can't be previewed this way.
pub fn preview(ext: &str, data: &[u8]) -> Option<Picture> {
    if ext == "rtf" {
        return Some(svg(&Outline::Document(rtf_paragraphs(data))));
    }
    if ext == "whiteboard" {
        return Some(Picture { content_type: "image/svg+xml", data: crate::whiteboard::svg(&crate::whiteboard::session_text(data)).into_bytes() });
    }
    let zip = Archive::open(data).ok()?;
    // The picture a file brings along is often tiny or cut off for text and
    // sheets, so the drawing from their content comes first; presentations
    // keep their own picture (it shows the slide's design and pictures).
    let outline = outline(ext, &zip).ok().unwrap_or_default();
    let has_content = match &outline {
        Outline::Empty => false,
        Outline::Document(p) => !p.is_empty(),
        Outline::Sheet(r) => !r.is_empty(),
        Outline::Slide(t, p) => !t.is_empty() || !p.is_empty(),
    };
    let slides = matches!(ext, "pptx" | "odp");
    if has_content && !slides {
        return Some(svg(&outline));
    }
    for (name, ct) in [("Thumbnails/thumbnail.png", "image/png"), ("docProps/thumbnail.jpeg", "image/jpeg"), ("docProps/thumbnail.png", "image/png")] {
        if let Ok(Some(img)) = zip.read(name)
            && img.len() > 100
            && (img.starts_with(b"\x89PNG") || img.starts_with(b"\xff\xd8"))
        {
            return Some(Picture { content_type: if img.starts_with(b"\x89PNG") { "image/png" } else { ct }, data: img });
        }
    }
    Some(svg(&outline))
}

/// The first page's content of a file.
pub fn outline(ext: &str, zip: &Archive) -> Result<Outline> {
    Ok(match ext {
        "docx" => Outline::Document(docx_paragraphs(&zip.text("word/document.xml")?.unwrap_or_default())),
        "xlsx" => xlsx_rows(zip)?,
        "pptx" => pptx_slide(zip)?,
        "odt" => Outline::Document(odf_paragraphs(&zip.text("content.xml")?.unwrap_or_default())),
        "ods" => Outline::Sheet(ods_rows(&zip.text("content.xml")?.unwrap_or_default())),
        "odp" => odp_slide(&zip.text("content.xml")?.unwrap_or_default()),
        _ => Outline::Empty,
    })
}

fn local(name: &str) -> &str {
    name.rsplit_once(':').map(|(_, l)| l).unwrap_or(name)
}

fn attr(e: &BytesStart, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| local(a.key.as_ref()) == key)
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.into_owned()))
}

/// Text of an XML text or reference event.
fn text_of(ev: &Event) -> Option<String> {
    match ev {
        Event::Text(t) => Some(t.clone().into_inner().to_string()),
        Event::CData(t) => Some(t.clone().into_inner().to_string()),
        Event::GeneralRef(r) => Some(match r.resolve_char_ref().ok().flatten() {
            Some(c) => c.to_string(),
            None => match r.as_ref() {
                "amp" => "&".into(),
                "lt" => "<".into(),
                "gt" => ">".into(),
                "quot" => "\"".into(),
                "apos" => "'".into(),
                _ => String::new(),
            },
        }),
        _ => None,
    }
}

fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn heading_level(style: &str) -> u8 {
    let s = style.to_ascii_lowercase();
    if s.contains("title") || s.contains("titel") {
        return 1;
    }
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if s.contains("heading") || s.contains("berschrift") {
        return digits.parse::<u8>().unwrap_or(1).clamp(1, 3);
    }
    0
}

/// Paragraphs of a Word document (`word/document.xml`).
pub fn docx_paragraphs(xml: &str) -> Vec<(String, u8)> {
    let mut r = Reader::from_str(xml);
    let (mut out, mut cur, mut level, mut in_t) = (Vec::new(), String::new(), 0u8, false);
    loop {
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        match &ev {
            Event::Start(e) | Event::Empty(e) => match local(e.name().as_ref()) {
                "p" => {
                    cur.clear();
                    level = 0;
                }
                "pStyle" => level = attr(e, "val").map(|v| heading_level(&v)).unwrap_or(0),
                "t" => in_t = matches!(ev, Event::Start(_)),
                "tab" => cur.push(' '),
                "br" => cur.push(' '),
                _ => {}
            },
            Event::End(e) => match local(e.name().as_ref()) {
                "t" => in_t = false,
                "p" => {
                    let t = clean(&cur);
                    if !t.is_empty() {
                        out.push((t, level));
                    }
                    if out.len() >= MAX_PARAGRAPHS {
                        break;
                    }
                }
                _ => {}
            },
            other if in_t => {
                if let Some(t) = text_of(other) {
                    cur.push_str(&t);
                }
            }
            _ => {}
        }
    }
    out
}

/// Paragraphs and headings of an OpenDocument text (`content.xml`).
pub fn odf_paragraphs(xml: &str) -> Vec<(String, u8)> {
    let mut r = Reader::from_str(xml);
    let (mut out, mut cur, mut level, mut depth, mut in_body) = (Vec::new(), String::new(), 0u8, 0usize, false);
    loop {
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        match &ev {
            Event::Start(e) => match local(e.name().as_ref()) {
                "text" if e.name().as_ref() == "office:text" => in_body = true,
                "p" | "h" if in_body => {
                    if depth == 0 {
                        cur.clear();
                        level = if local(e.name().as_ref()) == "h" { attr(e, "outline-level").and_then(|v| v.parse().ok()).unwrap_or(1u8).clamp(1, 3) } else { 0 };
                    }
                    depth += 1;
                }
                _ => {}
            },
            Event::Empty(e) if depth > 0 => match local(e.name().as_ref()) {
                "s" => cur.push_str(&" ".repeat(attr(e, "c").and_then(|v| v.parse().ok()).unwrap_or(1usize).min(8))),
                "tab" | "line-break" => cur.push(' '),
                _ => {}
            },
            Event::End(e) => match local(e.name().as_ref()) {
                "p" | "h" if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        let t = clean(&cur);
                        if !t.is_empty() {
                            out.push((t, level));
                        }
                        if out.len() >= MAX_PARAGRAPHS {
                            break;
                        }
                    }
                }
                _ => {}
            },
            other if depth > 0 => {
                if let Some(t) = text_of(other) {
                    cur.push_str(&t);
                }
            }
            _ => {}
        }
    }
    out
}

/// "B12" → (column 1, row 11), zero-based.
fn cell_ref(r: &str) -> Option<(usize, usize)> {
    let letters: String = r.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let row: usize = r[letters.len()..].parse().ok()?;
    let col = letters.bytes().fold(0usize, |acc, b| acc * 26 + (b.to_ascii_uppercase() - b'A' + 1) as usize);
    Some((col.checked_sub(1)?, row.checked_sub(1)?))
}

fn xlsx_rows(zip: &Archive) -> Result<Outline> {
    // Shared strings, in order.
    let mut shared = Vec::new();
    if let Some(xml) = zip.text("xl/sharedStrings.xml")? {
        let mut r = Reader::from_str(&xml);
        let (mut cur, mut in_t) = (String::new(), false);
        loop {
            let ev = match r.read_event() {
                Ok(Event::Eof) | Err(_) => break,
                Ok(ev) => ev,
            };
            match &ev {
                Event::Start(e) => match local(e.name().as_ref()) {
                    "si" => cur.clear(),
                    "t" => in_t = true,
                    _ => {}
                },
                Event::End(e) => match local(e.name().as_ref()) {
                    "t" => in_t = false,
                    "si" => shared.push(clean(&cur)),
                    _ => {}
                },
                other if in_t => {
                    if let Some(t) = text_of(other) {
                        cur.push_str(&t);
                    }
                }
                _ => {}
            }
        }
    }
    // The first worksheet in the archive's order.
    let sheet = zip.names().filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml")).min_by_key(|n| (n.len(), n.to_string())).map(str::to_string);
    let Some(sheet) = sheet else { return Ok(Outline::Sheet(vec![])) };
    let xml = zip.text(&sheet)?.unwrap_or_default();
    let mut rows = vec![vec![String::new(); MAX_COLS]; MAX_ROWS];
    let mut r = Reader::from_str(&xml);
    let (mut pos, mut kind, mut cur, mut in_v) = (None::<(usize, usize)>, String::new(), String::new(), false);
    loop {
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        match &ev {
            Event::Start(e) => match local(e.name().as_ref()) {
                "c" => {
                    pos = attr(e, "r").and_then(|v| cell_ref(&v));
                    kind = attr(e, "t").unwrap_or_default();
                    cur.clear();
                }
                "v" | "t" => in_v = true,
                _ => {}
            },
            Event::End(e) => match local(e.name().as_ref()) {
                "v" | "t" => in_v = false,
                "c" => {
                    if let Some((c, row)) = pos.filter(|(c, r)| *c < MAX_COLS && *r < MAX_ROWS) {
                        rows[row][c] = match kind.as_str() {
                            "s" => cur.trim().parse::<usize>().ok().and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                            "b" => (if cur.trim() == "1" { "TRUE" } else { "FALSE" }).to_string(),
                            _ => clean(&cur),
                        };
                    }
                    if pos.is_some_and(|(_, r)| r >= MAX_ROWS) {
                        break;
                    }
                }
                _ => {}
            },
            other if in_v => {
                if let Some(t) = text_of(other) {
                    cur.push_str(&t);
                }
            }
            _ => {}
        }
    }
    Ok(Outline::Sheet(trim_grid(rows)))
}

/// Rows of the first table of an OpenDocument spreadsheet.
pub fn ods_rows(xml: &str) -> Vec<Vec<String>> {
    let mut r = Reader::from_str(xml);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let (mut row, mut cell, mut repeat, mut in_cell, mut tables) = (Vec::<String>::new(), String::new(), 1usize, false, 0);
    loop {
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        match &ev {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(ev, Event::Empty(_));
                match local(e.name().as_ref()) {
                    "table" if e.name().as_ref() == "table:table" => tables += 1,
                    "table-row" if tables == 1 => row.clear(),
                    "table-cell" | "covered-table-cell" if tables == 1 => {
                        repeat = attr(e, "number-columns-repeated").and_then(|v| v.parse().ok()).unwrap_or(1usize).min(MAX_COLS);
                        cell.clear();
                        if empty {
                            for _ in 0..repeat {
                                row.push(String::new());
                            }
                        } else {
                            in_cell = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => match local(e.name().as_ref()) {
                "table" if e.name().as_ref() == "table:table" => {
                    if tables == 1 {
                        break;
                    }
                }
                "p" if in_cell => cell.push(' '),
                "table-cell" | "covered-table-cell" if in_cell => {
                    in_cell = false;
                    for _ in 0..repeat {
                        row.push(clean(&cell));
                    }
                }
                "table-row" if tables == 1 => {
                    row.truncate(MAX_COLS);
                    rows.push(std::mem::take(&mut row));
                    if rows.len() >= MAX_ROWS {
                        break;
                    }
                }
                _ => {}
            },
            other if in_cell => {
                if let Some(t) = text_of(other) {
                    cell.push_str(&t);
                }
            }
            _ => {}
        }
    }
    trim_grid(rows)
}

/// Drop empty trailing rows and columns.
fn trim_grid(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    while rows.last().is_some_and(|r| r.iter().all(String::is_empty)) {
        rows.pop();
    }
    let width = rows.iter().map(|r| r.iter().rposition(|c| !c.is_empty()).map(|i| i + 1).unwrap_or(0)).max().unwrap_or(0);
    for r in &mut rows {
        r.resize(width, String::new());
    }
    rows
}

/// Paragraph texts of a DrawingML or OpenDocument slide part.
fn slide_paragraphs(xml: &str, para: &str, from_page: Option<&str>) -> Vec<String> {
    let mut r = Reader::from_str(xml);
    let (mut out, mut cur, mut depth, mut pages) = (Vec::new(), String::new(), 0usize, 0usize);
    loop {
        let ev = match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(ev) => ev,
        };
        match &ev {
            Event::Start(e) => {
                let n = e.name();
                if from_page.is_some_and(|p| n.as_ref() == p) {
                    pages += 1;
                }
                let on_page = from_page.is_none() || pages == 1;
                if on_page && local(n.as_ref()) == para {
                    if depth == 0 {
                        cur.clear();
                    }
                    depth += 1;
                }
            }
            Event::End(e) => {
                let n = e.name();
                if from_page.is_some_and(|p| n.as_ref() == p) && pages == 1 {
                    break;
                }
                if local(n.as_ref()) == para && depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        let t = clean(&cur);
                        if !t.is_empty() {
                            out.push(t);
                        }
                    }
                }
            }
            other if depth > 0 => {
                if let Some(t) = text_of(other) {
                    cur.push_str(&t);
                }
            }
            _ => {}
        }
    }
    out.truncate(MAX_PARAGRAPHS);
    out
}

fn as_slide(mut paras: Vec<String>) -> Outline {
    if paras.is_empty() {
        return Outline::Slide(String::new(), vec![]);
    }
    let title = paras.remove(0);
    Outline::Slide(title, paras)
}

fn pptx_slide(zip: &Archive) -> Result<Outline> {
    let xml = zip.text("ppt/slides/slide1.xml")?.unwrap_or_default();
    Ok(as_slide(slide_paragraphs(&xml, "p", None).into_iter().collect()))
}

fn odp_slide(xml: &str) -> Outline {
    as_slide(slide_paragraphs(xml, "p", Some("draw:page")))
}

/// Paragraph texts of an RTF document (control words and groups such as the
/// font table are skipped).
pub fn rtf_paragraphs(data: &[u8]) -> Vec<(String, u8)> {
    let s = String::from_utf8_lossy(&data[..data.len().min(2 * 1024 * 1024)]);
    let b = s.as_bytes();
    let (mut out, mut cur) = (Vec::new(), String::new());
    // Depth at which a skipped group started, if inside one.
    let (mut depth, mut skip_from) = (0usize, None::<usize>);
    let mut i = 0;
    // `n` bytes on, and to the end of the character that is there.
    let past = |i: usize, n: usize| (i + n..b.len()).find(|j| s.is_char_boundary(*j)).unwrap_or(b.len());
    let push = |out: &mut Vec<(String, u8)>, cur: &mut String| {
        let t = clean(cur);
        if !t.is_empty() {
            out.push((t, 0));
        }
        cur.clear();
    };
    while i < b.len() && out.len() < MAX_PARAGRAPHS {
        match b[i] {
            b'{' => {
                depth += 1;
                i += 1;
                if skip_from.is_none() && (s[i..].starts_with("\\*") || ["\\fonttbl", "\\colortbl", "\\stylesheet", "\\info", "\\pict", "\\header", "\\footer"].iter().any(|k| s[i..].starts_with(k))) {
                    skip_from = Some(depth);
                }
            }
            b'}' => {
                if skip_from == Some(depth) {
                    skip_from = None;
                }
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'\\' => {
                i += 1;
                let Some(&c) = b.get(i) else { break };
                if c == b'\'' {
                    if let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
                        && skip_from.is_none()
                    {
                        cur.push(char::from(v));
                    }
                    i = past(i, 3);
                } else if c.is_ascii_alphabetic() {
                    let start = i;
                    while i < b.len() && b[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = &s[start..i];
                    let ns = i;
                    if i < b.len() && (b[i] == b'-' || b[i].is_ascii_digit()) {
                        i += 1;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    let num: Option<i32> = s[ns..i].parse().ok();
                    if b.get(i) == Some(&b' ') {
                        i += 1;
                    }
                    if skip_from.is_none() {
                        match word {
                            "par" | "line" => push(&mut out, &mut cur),
                            "tab" => cur.push(' '),
                            "u" => {
                                if let Some(ch) = num.and_then(|n| char::from_u32(if n < 0 { (n + 65_536) as u32 } else { n as u32 })) {
                                    cur.push(ch);
                                }
                                // The fallback character that follows.
                                if b.get(i).is_some_and(|&x| x != b'\\' && x != b'{' && x != b'}') {
                                    i = past(i, 1);
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    if skip_from.is_none() && matches!(c, b'\\' | b'{' | b'}') {
                        cur.push(char::from(c));
                    }
                    i = past(i, 1);
                }
            }
            b'\r' | b'\n' => i += 1,
            _ => {
                let start = i;
                while i < b.len() && !matches!(b[i], b'\\' | b'{' | b'}' | b'\r' | b'\n') {
                    i += 1;
                }
                if skip_from.is_none() {
                    cur.push_str(&s[start..i]);
                }
            }
        }
    }
    push(&mut out, &mut cur);
    out
}

// --------------------------------------------------------------- drawing

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Split text into lines of at most `width` characters (by words).
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let word: String = word.chars().take(width).collect();
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n.saturating_sub(1)).collect::<String>())
    }
}

const FONT: &str = "font-family=\"Segoe UI,Helvetica,Arial,sans-serif\"";

/// Draw an outline as an SVG picture in the 4:3 shape of a tile: the top of
/// the first page, a corner of the sheet, or the first slide.
pub fn svg(o: &Outline) -> Picture {
    const W: f32 = 320.0;
    const H: f32 = 240.0;
    let mut s = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}"><rect width="{W}" height="{H}" fill="#fff"/>"##);
    match o {
        Outline::Sheet(rows) => {
            let (cols, nrows) = (4usize, 11usize);
            let (hw, rh) = (22.0f32, 20.0f32);
            let cw = (W - hw) / cols as f32;
            s.push_str(&format!(r##"<rect width="{W}" height="{rh}" fill="#eef1f6"/><rect width="{hw}" height="{H}" fill="#eef1f6"/>"##));
            for c in 0..cols {
                let x = hw + c as f32 * cw;
                s.push_str(&format!(r##"<line x1="{x}" y1="0" x2="{x}" y2="{H}" stroke="#d5dae3"/><text x="{:.1}" y="14" {FONT} font-size="10" fill="#6b7385" text-anchor="middle">{}</text>"##, x + cw / 2.0, (b'A' + c as u8) as char));
            }
            for r in 0..nrows {
                let y = rh + r as f32 * rh;
                s.push_str(&format!(r##"<line x1="0" y1="{y}" x2="{W}" y2="{y}" stroke="#d5dae3"/><text x="11" y="{:.1}" {FONT} font-size="9" fill="#6b7385" text-anchor="middle">{}</text>"##, y + 14.0, r + 1));
            }
            for (r, row) in rows.iter().enumerate().take(nrows) {
                for (c, cell) in row.iter().enumerate().take(cols) {
                    if cell.trim().is_empty() {
                        continue;
                    }
                    let numeric = cell.replace(['.', ',', '-', '%', ' ', '€', '$'], "").chars().all(|ch| ch.is_ascii_digit());
                    let y = rh + r as f32 * rh + 14.5;
                    let (x, anchor) = if numeric { (hw + (c + 1) as f32 * cw - 5.0, "end") } else { (hw + c as f32 * cw + 5.0, "start") };
                    let weight = if r == 0 { 700 } else { 400 };
                    s.push_str(&format!(r##"<text x="{x:.1}" y="{y:.1}" {FONT} font-size="11" font-weight="{weight}" fill="#1f2430" text-anchor="{anchor}">{}</text>"##, esc(&truncate(cell, 12))));
                }
            }
        }
        Outline::Slide(title, points) => {
            s.push_str(&format!(r##"<rect width="{W}" height="5" fill="#4a62d2"/>"##));
            let mut y = 46.0f32;
            for line in wrap(title, 22).into_iter().take(2) {
                s.push_str(&format!(r##"<text x="22" y="{y:.1}" {FONT} font-size="22" font-weight="700" fill="#1f2430">{}</text>"##, esc(&line)));
                y += 28.0;
            }
            y += 10.0;
            'points: for p in points {
                for (i, line) in wrap(p, 34).into_iter().enumerate() {
                    if y > H - 12.0 {
                        break 'points;
                    }
                    let bullet = if i == 0 { "•  " } else { "    " };
                    s.push_str(&format!(r##"<text x="26" y="{y:.1}" {FONT} font-size="14" fill="#2c3242" xml:space="preserve">{bullet}{}</text>"##, esc(&line)));
                    y += 20.0;
                }
            }
        }
        Outline::Document(_) | Outline::Empty => {
            let paras: &[(String, u8)] = if let Outline::Document(p) = o { p } else { &[] };
            let mut y = 30.0f32;
            'paras: for (text, level) in paras {
                let (size, weight, width, gap) = match level {
                    1 => (17.0, 700, 26, 6.0),
                    2 => (14.0, 700, 32, 5.0),
                    3 => (12.5, 700, 36, 4.0),
                    _ => (11.0, 400, 44, 3.0),
                };
                for line in wrap(text, width) {
                    if y > H - 8.0 {
                        break 'paras;
                    }
                    s.push_str(&format!(r##"<text x="20" y="{y:.1}" {FONT} font-size="{size}" font-weight="{weight}" fill="#1f2430">{}</text>"##, esc(&line)));
                    y += size * 1.4;
                }
                y += gap;
            }
        }
    }
    s.push_str("</svg>");
    Picture { content_type: "image/svg+xml", data: s.into_bytes() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip(files: &[(&str, &str)]) -> Option<Vec<u8>> {
        let mut script = String::from("import zipfile,io,sys\nb=io.BytesIO()\nz=zipfile.ZipFile(b,'w',zipfile.ZIP_DEFLATED)\n");
        for (n, c) in files {
            script.push_str(&format!("z.writestr({n:?},{c:?})\n"));
        }
        script.push_str("z.close()\nsys.stdout.buffer.write(b.getvalue())");
        let out = std::process::Command::new("python3").args(["-c", &script]).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    #[test]
    fn word_documents() {
        let xml = r#"<w:document xmlns:w="w"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Angebot</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">Sehr geehrte </w:t></w:r><w:r><w:t>Frau Kraus &amp; Team</w:t></w:r></w:p><w:p/></w:body></w:document>"#;
        assert_eq!(docx_paragraphs(xml), vec![("Angebot".to_string(), 1), ("Sehr geehrte Frau Kraus & Team".to_string(), 0)]);
        let Some(data) = zip(&[("word/document.xml", xml)]) else { return };
        let p = preview("docx", &data).unwrap();
        assert_eq!(p.content_type, "image/svg+xml");
        let s = String::from_utf8(p.data).unwrap();
        assert!(s.contains(">Angebot</text>") && s.contains("Frau Kraus &amp; Team") && !s.contains("<script"));
    }

    #[test]
    fn opendocument_text_keeps_order() {
        let xml = r#"<office:document-content xmlns:office="o" xmlns:text="t"><office:body><office:text><text:h text:outline-level="2">Kapitel</text:h><text:p>Eins <text:span>zwei</text:span><text:s/>drei<text:tab/>vier</text:p></office:text></office:body></office:document-content>"#;
        assert_eq!(odf_paragraphs(xml), vec![("Kapitel".to_string(), 2), ("Eins zwei drei vier".to_string(), 0)]);
    }

    #[test]
    fn spreadsheets() {
        let Some(data) = zip(&[
            ("xl/sharedStrings.xml", r#"<sst><si><t>Posten</t></si><si><t>Betrag</t></si><si><r><t>Mes</t></r><r><t>se</t></r></si></sst>"#),
            ("xl/worksheets/sheet1.xml", r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>12000</v></c></row><row r="3"><c r="C3" t="inlineStr"><is><t>&lt;b&gt;</t></is></c></row></sheetData></worksheet>"#),
        ]) else {
            return;
        };
        let a = Archive::open(&data).unwrap();
        assert_eq!(
            outline("xlsx", &a).unwrap(),
            Outline::Sheet(vec![vec!["Posten".into(), "Betrag".into(), "".into()], vec!["Messe".into(), "12000".into(), "".into()], vec!["".into(), "".into(), "<b>".into()]])
        );
        let s = String::from_utf8(preview("xlsx", &data).unwrap().data).unwrap();
        assert!(s.contains("&lt;b&gt;") && s.contains(">12000</text>"));
        let ods = r#"<x xmlns:table="t" xmlns:text="x"><table:table><table:table-row><table:table-cell><text:p>A</text:p></table:table-cell><table:table-cell table:number-columns-repeated="2"/><table:table-cell><text:p>D</text:p></table:table-cell></table:table-row></table:table><table:table><table:table-row><table:table-cell><text:p>other sheet</text:p></table:table-cell></table:table-row></table:table></x>"#;
        assert_eq!(ods_rows(ods), vec![vec!["A".to_string(), "".into(), "".into(), "D".into()]]);
    }

    #[test]
    fn slides_and_own_thumbnails() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Quartal 4</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:txBody><a:p><a:r><a:t>Umsatz +12 %</a:t></a:r></a:p><a:p><a:r><a:t>Neue Kunden</a:t></a:r></a:p></p:txBody></p:sp></p:sld>"#;
        let Some(data) = zip(&[("ppt/slides/slide1.xml", slide)]) else { return };
        let a = Archive::open(&data).unwrap();
        assert_eq!(outline("pptx", &a).unwrap(), Outline::Slide("Quartal 4".into(), vec!["Umsatz +12 %".into(), "Neue Kunden".into()]));
        let odp = r#"<x xmlns:draw="d" xmlns:text="t"><draw:page><draw:frame><text:p>Titel</text:p></draw:frame><draw:frame><text:p>Punkt</text:p></draw:frame></draw:page><draw:page><text:p>Seite 2</text:p></draw:page></x>"#;
        assert_eq!(odp_slide(odp), Outline::Slide("Titel".into(), vec!["Punkt".into()]));
        // A picture the file brings along wins.
        let out = std::process::Command::new("python3")
            .args(["-c", "import zipfile,io,sys\nb=io.BytesIO()\nz=zipfile.ZipFile(b,'w',zipfile.ZIP_DEFLATED)\nz.writestr('Thumbnails/thumbnail.png',b'\\x89PNG'+b'x'*300)\nz.writestr('content.xml','<x/>')\nz.close()\nsys.stdout.buffer.write(b.getvalue())"])
            .output()
            .unwrap();
        let p = preview("odp", &out.stdout).unwrap();
        assert_eq!((p.content_type, p.data.len()), ("image/png", 304));
    }

    #[test]
    fn rtf_text() {
        let rtf = br"{\rtf1\ansi{\fonttbl{\f0 Arial;}}{\colortbl;\red0\green0\blue0;}\f0\fs24 Hallo {\b Welt}\par Gr\'fc\'dfe \u8364? Euro\par}";
        assert_eq!(rtf_paragraphs(rtf), vec![("Hallo Welt".to_string(), 0), ("Grüße € Euro".to_string(), 0)]);
    }
}
