//! OpenDocument text documents (odt) written from the Word editor's text
//! form, so an odt file is edited and saved as itself.
//!
//! Only files the editor can hold completely are edited this way (see
//! `odf::odt_keeps`): paragraphs with headings, title and quotes, alignment,
//! spacing, bulleted and numbered lists with levels, run formatting (bold,
//! italic, underline, strike-through, super/subscript, colour,
//! highlighting, size, font), links, line breaks, tabs, page breaks, tables
//! (columns spanned, rows merged, cell shading), the page (size,
//! orientation, margins, columns) and plain header and footer text with page
//! numbers, pictures in the text, comments with replies, footnotes and
//! tracked changes (text inserted or deleted, with author and date). Files
//! with drawings, endnotes, other changes, sections, indexes or fields are
//! edited as a docx copy instead.

use std::collections::HashMap;

use anyhow::Result;

use crate::xml::escape as x;
use crate::zipread::{write, OutEntry};

const RS: char = '\u{1e}';
const US: char = '\u{1f}';
const OBJ: char = '\u{fffc}';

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

fn props(s: &str) -> HashMap<String, String> {
    s.split(';').filter(|p| !p.is_empty()).map(|p| match p.split_once('=') {
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (p.to_string(), String::new()),
    }).collect()
}

/// A paragraph of the text form.
struct Para {
    props: HashMap<String, String>,
    runs: Vec<(HashMap<String, String>, String)>,
    /// A table of contents (`B` line with `k=toc`) with its title.
    toc: Option<String>,
}

/// Twips as centimetres.
fn cm(twips: f64) -> String {
    format!("{:.3}cm", twips / 1440.0 * 2.54)
}

fn hex(c: &str) -> Option<String> {
    let c = c.trim_start_matches('#');
    (c.len() == 6 && c.chars().all(|d| d.is_ascii_hexdigit())).then(|| format!("#{}", c.to_ascii_lowercase()))
}

/// Where a picture's bytes come from.
type Fetch<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

/// A comment of the text form (`K` line).
struct Comment {
    author: String,
    date: String,
    parent: String,
    done: bool,
    text: String,
}

/// Automatic styles, made once per distinct look; pictures and comments
/// written along the way.
#[derive(Default)]
struct Auto<'a> {
    text: HashMap<String, String>,
    para: HashMap<String, String>,
    cell: HashMap<String, String>,
    xml: String,
    /// Where pictures come from (`Pictures/…` of the file, `upload:…`).
    fetch: Option<Fetch<'a>>,
    /// Pictures written: name in the file, bytes; by source.
    pictures: Vec<(String, Vec<u8>)>,
    by_src: HashMap<String, String>,
    comments: HashMap<String, Comment>,
    /// Comments already written (their start or their mark).
    written: std::collections::HashSet<String>,
    /// Footnotes by id (`F` lines), and how many were written.
    notes: HashMap<String, String>,
    noted: usize,
    endnoted: usize,
    /// Tracked changes written (`text:changed-region`) and their ids.
    regions: String,
    region_ids: std::collections::HashSet<String>,
    /// An insertion running on into the next paragraph (its key and region),
    /// and the run marks of each change of the file, by id.
    carry: Option<(String, String)>,
    rx_info: HashMap<String, HashMap<String, String>>,
}

impl Auto<'_> {
    /// The picture's name in the new file, its bytes added once.
    fn picture(&mut self, src: &str) -> Option<String> {
        if let Some(n) = self.by_src.get(src) {
            return Some(n.clone());
        }
        let bytes = (self.fetch?)(src)?;
        let ext = match bytes.get(..4) {
            Some([0x89, b'P', b'N', b'G']) => "png",
            Some([0xff, 0xd8, ..]) => "jpg",
            Some([b'G', b'I', b'F', _]) => "gif",
            _ if bytes.get(8..12) == Some(b"WEBP") => "webp",
            _ => src.rsplit('.').next().filter(|e| e.len() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or("png"),
        };
        let name = format!("Pictures/{}.{ext}", self.pictures.len() + 1);
        self.pictures.push((name.clone(), bytes));
        self.by_src.insert(src.to_string(), name.clone());
        Some(name)
    }

    /// An `office:annotation` with its replies; `named` when a range follows.
    fn annotation(&mut self, id: &str, named: bool) -> String {
        let Some(c) = self.comments.get(id) else { return String::new() };
        self.written.insert(id.to_string());
        let one = |id: &str, c: &Comment, name: bool, parent: Option<&str>| {
            let mut s = String::from("<office:annotation");
            if name {
                s.push_str(&format!(" office:name=\"__Annotation__{}\"", x(id)));
            }
            if let Some(p) = parent {
                s.push_str(&format!(" office:name=\"__Annotation__{}\" loext:parent-name=\"__Annotation__{}\"", x(id), x(p)));
            }
            if c.done {
                s.push_str(" loext:resolved=\"true\"");
            }
            s.push('>');
            if !c.author.is_empty() {
                s.push_str(&format!("<dc:creator>{}</dc:creator>", x(&c.author)));
            }
            if !c.date.is_empty() {
                s.push_str(&format!("<dc:date>{}</dc:date>", x(&c.date)));
            }
            for line in c.text.split('\n') {
                let mut t = String::new();
                text_xml(line, &mut t);
                s.push_str(&format!("<text:p>{t}</text:p>"));
            }
            s.push_str("</office:annotation>");
            s
        };
        let mut out = one(id, c, named, None);
        // Replies follow the comment they answer.
        let mut replies: Vec<(&String, &Comment)> = self.comments.iter().filter(|(_, r)| r.parent == id).collect();
        replies.sort_by(|a, b| a.1.date.cmp(&b.1.date).then(a.0.cmp(b.0)));
        let ids: Vec<String> = replies.iter().map(|(i, _)| (*i).clone()).collect();
        for (rid, r) in replies {
            out.push_str(&one(rid, r, false, Some(id)));
        }
        self.written.extend(ids);
        out
    }
    /// A tracked change of a run (`rv`): its region with author and date,
    /// for a deletion with the deleted text; answers the region's id, the
    /// file's own (`rx`) where it has one.
    fn region(&mut self, rp: &HashMap<String, String>, deleted: Option<&str>) -> String {
        let own = rp.get("rx").map(|v| v.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')).collect::<String>()).filter(|v| v.starts_with(|c: char| c.is_ascii_alphabetic()) && !self.region_ids.contains(v));
        let id = own.unwrap_or_else(|| (1..).map(|n| format!("ct{n}")).find(|v| !self.region_ids.contains(v)).unwrap_or_default());
        self.region_ids.insert(id.clone());
        let field = |k: &str| rp.get(k).map(|v| v.replace("%3B", ";").replace("%3D", "=")).unwrap_or_default();
        let date = Some(field("rd")).filter(|d| d.len() >= 19).map(|d| d.trim_end_matches('Z').chars().take(19).collect::<String>()).unwrap_or_else(|| "1970-01-01T00:00:00".into());
        let (tag, body) = match deleted {
            Some(t) => {
                // Deleted paragraph breaks (`dp`): a paragraph per line.
                let parts: Vec<&str> = if rp.contains_key("dp") { t.split('\n').collect() } else { vec![t] };
                let style = self.text_style(rp);
                let mut all = String::new();
                for part in parts {
                    let mut body = String::new();
                    text_xml(part, &mut body);
                    let body = match &style {
                        Some(st) if !body.is_empty() => format!("<text:span text:style-name=\"{st}\">{body}</text:span>"),
                        _ => body,
                    };
                    all.push_str(&format!("<text:p>{body}</text:p>"));
                }
                ("deletion", all)
            }
            None => ("insertion", String::new()),
        };
        self.regions.push_str(&format!(
            "<text:changed-region xml:id=\"{id}\" text:id=\"{id}\"><text:{tag}><office:change-info><dc:creator>{}</dc:creator><dc:date>{}</dc:date></office:change-info>{body}</text:{tag}></text:changed-region>",
            x(&field("ra")),
            x(&date)
        ));
        id
    }

    /// A footnote with its number and text.
    fn note(&mut self, id: &str) -> String {
        let Some(t) = self.notes.get(id).cloned() else { return String::new() };
        let end = id.starts_with("oe");
        let n = if end {
            self.endnoted += 1;
            self.endnoted
        } else {
            self.noted += 1;
            self.noted
        };
        let mut body = String::new();
        text_xml(&t, &mut body);
        let (kind, idp, style) = if end { ("endnote", "edn", "Endnote") } else { ("footnote", "ftn", "Footnote") };
        format!("<text:note text:id=\"{idp}{n}\" text:note-class=\"{kind}\"><text:note-citation>{}</text:note-citation><text:note-body><text:p text:style-name=\"{style}\">{body}</text:p></text:note-body></text:note>", if end { roman(n) } else { n.to_string() })
    }

    fn text_style(&mut self, p: &HashMap<String, String>) -> Option<String> {
        let mut a = String::new();
        if p.contains_key("b") {
            a.push_str(" fo:font-weight=\"bold\" style:font-weight-asian=\"bold\" style:font-weight-complex=\"bold\"");
        }
        if p.contains_key("i") {
            a.push_str(" fo:font-style=\"italic\" style:font-style-asian=\"italic\" style:font-style-complex=\"italic\"");
        }
        if p.contains_key("u") {
            a.push_str(" style:text-underline-style=\"solid\" style:text-underline-width=\"auto\" style:text-underline-color=\"font-color\"");
        }
        if p.contains_key("s") {
            a.push_str(" style:text-line-through-style=\"solid\" style:text-line-through-type=\"single\"");
        }
        if p.contains_key("sup") {
            a.push_str(" style:text-position=\"super 58%\"");
        } else if p.contains_key("sub") {
            a.push_str(" style:text-position=\"sub 58%\"");
        }
        if let Some(c) = p.get("fg").and_then(|c| hex(c)) {
            a.push_str(&format!(" fo:color=\"{c}\""));
        }
        if let Some(c) = p.get("hl").and_then(|c| hex(c)) {
            a.push_str(&format!(" fo:background-color=\"{c}\""));
        }
        if let Some(sz) = p.get("sz").and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0) {
            a.push_str(&format!(" fo:font-size=\"{}pt\"", sz / 2.0));
        }
        if let Some(f) = p.get("f").filter(|f| !f.is_empty()) {
            a.push_str(&format!(" fo:font-family=\"{}\" style:font-family-asian=\"{0}\" style:font-family-complex=\"{0}\"", x(f)));
        }
        if a.is_empty() {
            return None;
        }
        let n = self.text.len() + 1;
        let xml = &mut self.xml;
        Some(self.text.entry(a.clone()).or_insert_with(|| {
            xml.push_str(&format!("<style:style style:name=\"T{n}\" style:family=\"text\"><style:text-properties{a}/></style:style>"));
            format!("T{n}")
        }).clone())
    }

    /// A paragraph style on `parent` with alignment, spacing and a page break.
    fn para_style(&mut self, parent: &str, p: &HashMap<String, String>, page_break: bool) -> String {
        let mut a = String::new();
        match p.get("a").map(String::as_str) {
            Some("c") => a.push_str(" fo:text-align=\"center\""),
            Some("r") => a.push_str(" fo:text-align=\"end\""),
            Some("j") => a.push_str(" fo:text-align=\"justify\""),
            _ => {}
        }
        // Spacing before/after in px (as the editor keeps it), line spacing as a factor.
        let pt = |k: &str| p.get(k).and_then(|v| v.parse::<f64>().ok()).map(|v| format!("{}pt", v * 0.75));
        if let Some(v) = pt("sb") {
            a.push_str(&format!(" fo:margin-top=\"{v}\""));
        }
        if let Some(v) = pt("sa") {
            a.push_str(&format!(" fo:margin-bottom=\"{v}\""));
        }
        if let Some(ls) = p.get("ls").and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.2 && *v < 10.0) {
            a.push_str(&format!(" fo:line-height=\"{}%\"", (ls * 100.0).round()));
        }
        if page_break {
            a.push_str(" fo:break-before=\"page\"");
        }
        if a.is_empty() {
            return parent.to_string();
        }
        let key = format!("{parent}|{a}");
        let n = self.para.len() + 1;
        let xml = &mut self.xml;
        self.para.entry(key).or_insert_with(|| {
            xml.push_str(&format!("<style:style style:name=\"P{n}\" style:family=\"paragraph\" style:parent-style-name=\"{parent}\"><style:paragraph-properties{a}/></style:style>"));
            format!("P{n}")
        }).clone()
    }

    fn cell_style(&mut self, shade: Option<&String>) -> String {
        let bg = shade.and_then(|c| hex(c)).unwrap_or_default();
        let n = self.cell.len() + 1;
        let xml = &mut self.xml;
        self.cell.entry(bg.clone()).or_insert_with(|| {
            let fill = if bg.is_empty() { String::new() } else { format!(" fo:background-color=\"{bg}\"") };
            xml.push_str(&format!("<style:style style:name=\"C{n}\" style:family=\"table-cell\"><style:table-cell-properties fo:padding=\"0.097cm\" fo:border=\"0.5pt solid #000000\"{fill}/></style:style>"));
            format!("C{n}")
        }).clone()
    }
}

fn parent_of(p: &HashMap<String, String>) -> (String, Option<u32>) {
    match p.get("s").map(String::as_str) {
        Some(s) if s.starts_with("Heading") => {
            let n = s[7..].parse::<u32>().unwrap_or(1).clamp(1, 6);
            (format!("Heading_20_{n}"), Some(n))
        }
        Some("Title") => ("Title".into(), None),
        Some("Quote") | Some("IntenseQuote") => ("Quotations".into(), None),
        _ => ("Standard".into(), None),
    }
}

/// Lower-case Roman numerals, as LibreOffice numbers endnotes.
fn roman(mut n: usize) -> String {
    let mut out = String::new();
    for (v, s) in [(1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"), (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i")] {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// Text with spaces, tabs and line breaks as ODF writes them.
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
            OBJ => flush(out, &mut spaces),
            _ => {
                flush(out, &mut spaces);
                out.push_str(&x(&c.to_string()));
            }
        }
    }
    flush(out, &mut spaces);
}

/// A page break before anything else: the paragraph starts a new page.
fn leading_break(p: &Para) -> bool {
    p.runs.first().is_some_and(|(rp, _)| rp.get("k").map(String::as_str) == Some("page"))
}

/// A paragraph's runs; a page break inside one starts a new paragraph.
fn para_xml(p: &Para, auto: &mut Auto<'_>, out: &mut String, next_pi: Option<&str>) {
    let (parent, level) = parent_of(&p.props);
    let first = auto.para_style(&parent, &p.props, leading_break(p));
    let (open, close) = match level {
        Some(l) => (format!("<text:h text:style-name=\"{first}\" text:outline-level=\"{l}\">"), "</text:h>"),
        None => (format!("<text:p text:style-name=\"{first}\">"), "</text:p>"),
    };
    out.push_str(&open);
    let mut skip_end: Option<String> = None;
    // The insertion open now: what it is (`rx`, or author and date) and its
    // region; one from the paragraph before when its break was inserted.
    let mut inserting: Option<(String, String)> = auto.carry.take();
    let end_insert = |ins: &mut Option<(String, String)>, out: &mut String| {
        if let Some((_, id)) = ins.take() {
            out.push_str(&format!("<text:change-end text:change-id=\"{id}\"/>"));
        }
    };
    for (k, (rp, t)) in p.runs.iter().enumerate() {
        if k == 0 && leading_break(p) {
            continue;
        }
        let rv = rp.get("rv").map(String::as_str).filter(|_| !rp.contains_key("o"));
        if rv == Some("i") {
            let key = rp.get("rx").cloned().unwrap_or_else(|| format!("{}\t{}", rp.get("ra").map(String::as_str).unwrap_or(""), rp.get("rd").map(String::as_str).unwrap_or("")));
            if inserting.as_ref().is_none_or(|(k, _)| *k != key) {
                end_insert(&mut inserting, out);
                let id = auto.region(rp, None);
                out.push_str(&format!("<text:change-start text:change-id=\"{id}\"/>"));
                inserting = Some((key, id));
            }
        } else {
            end_insert(&mut inserting, out);
        }
        if rv == Some("d") {
            let id = auto.region(rp, Some(t));
            out.push_str(&format!("<text:change text:change-id=\"{id}\"/>"));
            continue;
        }
        if rp.get("k").map(String::as_str) == Some("page") {
            out.push_str(close);
            let style = auto.para_style(&parent, &p.props, true);
            out.push_str(&match level {
                Some(l) => format!("<text:h text:style-name=\"{style}\" text:outline-level=\"{l}\">"),
                None => format!("<text:p text:style-name=\"{style}\">"),
            });
            continue;
        }
        if rp.contains_key("o") {
            let c = rp.get("c").cloned().unwrap_or_default();
            match rp.get("k").map(String::as_str) {
                Some("img") => {
                    if let Some(name) = rp.get("src").and_then(|src| auto.picture(src)) {
                        let dim = |k: &str| rp.get(k).and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0).unwrap_or(96.0) * 2.54 / 96.0;
                        let n = auto.pictures.len();
                        out.push_str(&format!(
                            "<draw:frame draw:name=\"Image{n}\" text:anchor-type=\"as-char\" svg:width=\"{:.3}cm\" svg:height=\"{:.3}cm\" draw:z-index=\"{n}\"><draw:image xlink:href=\"{}\" xlink:type=\"simple\" xlink:show=\"embed\" xlink:actuate=\"onLoad\"/></draw:frame>",
                            dim("w"),
                            dim("hh"),
                            x(&name)
                        ));
                    }
                }
                Some("cs") if auto.comments.contains_key(&c) && !auto.written.contains(&c) => {
                    // Nothing between start and end: a comment on a point.
                    let next = p.runs.get(k + 1).map(|(np, _)| np);
                    let point = next.is_some_and(|np| np.get("k").map(String::as_str) == Some("ce") && np.get("c") == Some(&c));
                    out.push_str(&auto.annotation(&c, !point));
                    if point {
                        skip_end = Some(c.clone());
                    }
                }
                Some("ce") if skip_end.as_ref() == Some(&c) => skip_end = None,
                Some("ce") if auto.comments.contains_key(&c) => out.push_str(&format!("<office:annotation-end office:name=\"__Annotation__{}\"/>", x(&c))),
                Some("cr") if auto.comments.contains_key(&c) && !auto.written.contains(&c) => out.push_str(&auto.annotation(&c, false)),
                Some("fn") => {
                    let note = auto.note(rp.get("fn").map(String::as_str).unwrap_or(""));
                    out.push_str(&note);
                }
                // Fields of the file, as they were (their shown text as it was read).
                Some("fld") if rp.get("fk").is_some_and(|k| crate::odf::FIELDS.contains(&k.as_str())) => {
                    let k = rp.get("fk").map(String::as_str).unwrap_or("");
                    let attrs: serde_json::Map<String, serde_json::Value> = rp.get("fa").and_then(|h| hex::decode(h).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                    let mut a = String::new();
                    for (name, v) in attrs.iter().filter(|(n, _)| crate::odf::FIELD_ATTRS.contains(&n.as_str())) {
                        let prefix = if name == "data-style-name" { "style" } else { "text" };
                        a.push_str(&format!(" {prefix}:{name}=\"{}\"", x(v.as_str().unwrap_or(""))));
                    }
                    let mut label = String::new();
                    text_xml(&unesc(rp.get("c").map(String::as_str).unwrap_or("")), &mut label);
                    out.push_str(&format!("<text:{k}{a}>{label}</text:{k}>"));
                }
                // Other objects the editor keeps aren't held by this format.
                _ => {}
            }
            continue;
        }
        let link = rp.get("h").and_then(|h| h.strip_prefix("u:")).filter(|l| l.starts_with("http://") || l.starts_with("https://") || l.starts_with("mailto:"));
        let mut body = String::new();
        text_xml(t, &mut body);
        let body = match auto.text_style(rp) {
            Some(s) => format!("<text:span text:style-name=\"{s}\">{body}</text:span>"),
            None => body,
        };
        match link {
            Some(l) => out.push_str(&format!("<text:a xlink:type=\"simple\" xlink:href=\"{}\">{body}</text:a>", x(l))),
            None => out.push_str(&body),
        }
    }
    // The break after this paragraph was inserted: the insertion goes on.
    match next_pi {
        Some(x) if inserting.as_ref().is_some_and(|(k, _)| k == x) => auto.carry = inserting.take(),
        Some(x) => {
            end_insert(&mut inserting, out);
            let rp = auto.rx_info.get(x).cloned().unwrap_or_else(|| HashMap::from([("rx".to_string(), x.to_string())]));
            let id = auto.region(&rp, None);
            out.push_str(&format!("<text:change-start text:change-id=\"{id}\"/>"));
            auto.carry = Some((x.to_string(), id));
        }
        None => end_insert(&mut inserting, out),
    }
    out.push_str(close);
}

/// A table of contents over headings of levels 1–3, its entries filled in
/// (page numbers are added when LibreOffice updates it).
fn toc_xml(title: &str, paras: &[Para], n: usize) -> String {
    let title = if title.trim().is_empty() { "Inhaltsverzeichnis" } else { title.trim() };
    let mut entries = String::new();
    for p in paras {
        let (_, level) = parent_of(&p.props);
        let Some(l) = level.filter(|l| (1..=3).contains(l)) else { continue };
        let text: String = p.runs.iter().filter(|(rp, _)| !rp.contains_key("o") && rp.get("rv").map(String::as_str) != Some("d")).map(|(_, t)| t.as_str()).collect();
        let mut t = String::new();
        text_xml(text.trim(), &mut t);
        entries.push_str(&format!("<text:p text:style-name=\"Contents_20_{l}\">{t}<text:tab/></text:p>"));
    }
    let templates: String = (1..=3)
        .map(|l| format!("<text:table-of-content-entry-template text:outline-level=\"{l}\" text:style-name=\"Contents_20_{l}\"><text:index-entry-link-start/><text:index-entry-chapter/><text:index-entry-text/><text:index-entry-tab-stop style:type=\"right\" style:leader-char=\".\"/><text:index-entry-page-number/><text:index-entry-link-end/></text:table-of-content-entry-template>"))
        .collect();
    format!(
        "<text:table-of-content text:protected=\"true\" text:name=\"Table of Contents{n}\"><text:table-of-content-source text:outline-level=\"3\"><text:index-title-template text:style-name=\"Contents_20_Heading\">{0}</text:index-title-template>{templates}</text:table-of-content-source><text:index-body><text:index-title text:name=\"Table of Contents{n}_Head\"><text:p text:style-name=\"Contents_20_Heading\">{0}</text:p></text:index-title>{entries}</text:index-body></text:table-of-content>",
        x(title)
    )
}

/// Lists open while paragraphs are written: per level, whether an item is open.
struct Lists {
    kind: Option<bool>,
    items: Vec<bool>,
}

impl Lists {
    fn close_all(&mut self, out: &mut String) {
        while let Some(item) = self.items.pop() {
            if item {
                out.push_str("</text:list-item>");
            }
            out.push_str("</text:list>");
        }
        self.kind = None;
    }

    fn enter(&mut self, numbered: bool, level: usize, out: &mut String) {
        if self.kind != Some(numbered) {
            self.close_all(out);
        }
        if self.items.is_empty() {
            out.push_str(&format!("<text:list text:style-name=\"{}\">", if numbered { "LN" } else { "LB" }));
            self.items.push(false);
            self.kind = Some(numbered);
        }
        while self.items.len() > level + 1 {
            if self.items.pop() == Some(true) {
                out.push_str("</text:list-item>");
            }
            out.push_str("</text:list>");
        }
        while self.items.len() < level + 1 {
            if !self.items.last().copied().unwrap_or(false) {
                out.push_str("<text:list-item>");
                *self.items.last_mut().expect("level") = true;
            }
            out.push_str("<text:list>");
            self.items.push(false);
        }
        if self.items.last() == Some(&true) {
            out.push_str("</text:list-item>");
        }
        out.push_str("<text:list-item>");
        *self.items.last_mut().expect("level") = true;
    }
}

fn list_of(p: &HashMap<String, String>) -> Option<(bool, usize)> {
    let v = p.get("l")?;
    let (k, lvl) = v.split_once(':').unwrap_or((v, "0"));
    Some((k == "n", lvl.parse::<usize>().unwrap_or(0).min(8)))
}

/// A table cell: index, columns spanned, row merge (`r`/`c`), paragraphs.
type Cell<'a> = (u32, u32, String, Vec<&'a Para>);

/// The most columns one cell spans. The number comes from the browser,
/// and a covered cell is written for each column: billions of them would
/// use up the server's memory.
const MAX_SPAN: u32 = 256;

/// A table from its cell paragraphs (`t=table:row:cell`).
fn table_xml(paras: &[&Para], auto: &mut Auto<'_>, n: usize, out: &mut String) {
    // Rows → cells (column, span, merge, paragraphs).
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    for p in paras {
        let t = p.props.get("t").cloned().unwrap_or_default();
        let mut parts = t.split(':');
        let (_, r, c) = (parts.next(), parts.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0), parts.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0));
        while rows.len() <= r.min(2000) {
            rows.push(Vec::new());
        }
        let row = &mut rows[r.min(2000)];
        match row.iter_mut().find(|cell| cell.0 == c) {
            Some(cell) => cell.3.push(p),
            None => row.push((c, p.props.get("cs").and_then(|v| v.parse().ok()).unwrap_or(1).clamp(1, MAX_SPAN), p.props.get("vm").cloned().unwrap_or_default(), vec![p])),
        }
    }
    // Cell indexes count cells; columns are the spans added up.
    let cols = rows.iter().map(|r| r.iter().map(|c| c.1).sum::<u32>()).max().unwrap_or(1).max(1);
    let col_of = |row: &[Cell], idx: usize| -> u32 { row[..idx].iter().map(|c| c.1).sum() };
    out.push_str(&format!("<table:table table:name=\"Table{n}\" table:style-name=\"TB\"><table:table-column table:number-columns-repeated=\"{cols}\"/>"));
    for (ri, row) in rows.iter().enumerate() {
        let mut row = row.clone();
        row.sort_by_key(|c| c.0);
        out.push_str("<table:table-row>");
        let mut at = 0u32;
        for (ci, (_, span, vm, ps)) in row.iter().enumerate() {
            let col = col_of(&row, ci);
            while at < col {
                out.push_str("<table:table-cell/>");
                at += 1;
            }
            if vm == "c" {
                out.push_str(&"<table:covered-table-cell/>".repeat(*span as usize));
                at += span;
                continue;
            }
            // Rows merged below: following rows with a continued cell at this column.
            let mut down = 1;
            if vm == "r" {
                for next in rows.iter().skip(ri + 1) {
                    let mut nr = next.clone();
                    nr.sort_by_key(|c| c.0);
                    let hit = nr.iter().enumerate().find(|(k, _)| col_of(&nr, *k) == col).map(|(_, c)| c.2.clone());
                    if hit.as_deref() == Some("c") {
                        down += 1;
                    } else {
                        break;
                    }
                }
            }
            let style = auto.cell_style(ps.first().and_then(|p| p.props.get("sh")));
            let mut attrs = format!(" table:style-name=\"{style}\" office:value-type=\"string\"");
            if *span > 1 {
                attrs.push_str(&format!(" table:number-columns-spanned=\"{span}\""));
            }
            if down > 1 {
                attrs.push_str(&format!(" table:number-rows-spanned=\"{down}\""));
            }
            out.push_str(&format!("<table:table-cell{attrs}>"));
            let mut lists = Lists { kind: None, items: Vec::new() };
            for p in ps {
                match list_of(&p.props) {
                    Some((num, lvl)) => lists.enter(num, lvl, out),
                    None => lists.close_all(out),
                }
                para_xml(p, auto, out, None);
            }
            lists.close_all(out);
            out.push_str("</table:table-cell>");
            if *span > 1 {
                out.push_str(&"<table:covered-table-cell/>".repeat(*span as usize - 1));
            }
            at += span;
        }
        while at < cols {
            out.push_str("<table:table-cell/>");
            at += 1;
        }
        out.push_str("</table:table-row>");
    }
    out.push_str("</table:table>");
}

fn header_xml(text: &str) -> String {
    let mut out = String::new();
    for line in text.split('\n') {
        let mut body = String::new();
        let mut rest = line;
        while !rest.is_empty() {
            let next = [("{PAGE}", "<text:page-number text:select-page=\"current\">1</text:page-number>"), ("{NUMPAGES}", "<text:page-count>1</text:page-count>")]
                .iter()
                .filter_map(|(k, v)| rest.find(k).map(|p| (p, *k, *v)))
                .min_by_key(|(p, _, _)| *p);
            match next {
                Some((p, k, v)) => {
                    text_xml(&rest[..p], &mut body);
                    body.push_str(v);
                    rest = &rest[p + k.len()..];
                }
                None => {
                    text_xml(rest, &mut body);
                    rest = "";
                }
            }
        }
        out.push_str(&format!("<text:p text:style-name=\"Header\">{body}</text:p>"));
    }
    out
}

const NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" xmlns:loext=\"urn:org:documentfoundation:names:experimental:office:xmlns:loext:1.0\" xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"";

fn list_style(name: &str, numbered: bool) -> String {
    let mut levels = String::new();
    for l in 1..=10 {
        let indent = format!("<style:list-level-properties text:list-level-position-and-space-mode=\"label-alignment\"><style:list-level-label-alignment text:label-followed-by=\"listtab\" text:list-tab-stop-position=\"{:.3}cm\" fo:text-indent=\"-0.635cm\" fo:margin-left=\"{0:.3}cm\"/></style:list-level-properties>", 1.27 * l as f64);
        if numbered {
            levels.push_str(&format!("<text:list-level-style-number text:level=\"{l}\" style:num-suffix=\".\" style:num-format=\"{}\">{indent}</text:list-level-style-number>", if l % 3 == 2 { "a" } else if l % 3 == 0 { "i" } else { "1" }));
        } else {
            levels.push_str(&format!("<text:list-level-style-bullet text:level=\"{l}\" text:bullet-char=\"{}\">{indent}</text:list-level-style-bullet>", ["•", "◦", "▪"][(l - 1) % 3]));
        }
    }
    format!("<text:list-style style:name=\"{name}\">{levels}</text:list-style>")
}

/// An odt file of the Word editor's text form; `picture` gives the bytes of
/// pictures by their source (`Pictures/…` of the opened file, `upload:…`).
pub fn write_odt(text: &str, picture: &dyn Fn(&str) -> Option<Vec<u8>>) -> Result<Vec<u8>> {
    let mut paras: Vec<Para> = Vec::new();
    let mut comments: HashMap<String, Comment> = HashMap::new();
    let mut notes: HashMap<String, String> = HashMap::new();
    let mut page: Option<Vec<f64>> = None;
    let (mut header, mut footer) = (String::new(), String::new());
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("P") if f.len() >= 3 => {
                let runs = f.get(3).map(|r| r.split(RS).filter(|r| !r.is_empty()).map(|r| {
                    let (p, t) = r.split_once(US).unwrap_or(("", r));
                    (props(p), unesc(t))
                }).collect()).unwrap_or_default();
                paras.push(Para { props: props(f[2]), runs, toc: None });
            }
            Some("B") if f.len() >= 3 && props(f[2]).get("k").is_some_and(|k| k == "toc") => {
                paras.push(Para { props: HashMap::new(), runs: Vec::new(), toc: Some(unesc(f.get(3).copied().unwrap_or(""))) });
            }
            Some("G") => page = Some(f[1..].iter().map(|v| v.parse::<f64>().unwrap_or(0.0)).collect()),
            Some("K") if f.len() >= 7 => {
                comments.insert(f[1].to_string(), Comment { author: f[2].to_string(), date: f[3].to_string(), parent: f[4].to_string(), done: f[5] == "1", text: unesc(f[6]) });
            }
            Some("F") if f.len() >= 3 => {
                notes.insert(f[1].to_string(), unesc(f[2]));
            }
            Some("R") if f.len() >= 3 => {
                if f[1] == "h" {
                    header = unesc(f[2]);
                } else if f[1] == "f" {
                    footer = unesc(f[2]);
                }
            }
            _ => {}
        }
    }
    let mut auto = Auto { fetch: Some(picture), comments, notes, ..Default::default() };
    for p in &paras {
        for (rp, _) in p.runs.iter().filter(|(rp, _)| rp.get("rv").map(String::as_str) == Some("i")) {
            if let Some(x) = rp.get("rx") {
                auto.rx_info.entry(x.clone()).or_insert_with(|| rp.clone());
            }
        }
    }
    let mut body = String::new();
    let mut lists = Lists { kind: None, items: Vec::new() };
    let mut i = 0;
    let mut tables = 0;
    let mut tocs = 0;
    while i < paras.len() {
        let p = &paras[i];
        if let Some(t) = p.props.get("t") {
            lists.close_all(&mut body);
            let tid = t.split(':').next().unwrap_or("").to_string();
            let mut group: Vec<&Para> = Vec::new();
            while i < paras.len() && paras[i].props.get("t").is_some_and(|t| t.split(':').next() == Some(&tid)) {
                group.push(&paras[i]);
                i += 1;
            }
            tables += 1;
            table_xml(&group, &mut auto, tables, &mut body);
            continue;
        }
        if let Some(title) = &p.toc {
            lists.close_all(&mut body);
            tocs += 1;
            body.push_str(&toc_xml(title, &paras, tocs));
            i += 1;
            continue;
        }
        match list_of(&p.props) {
            Some((num, lvl)) => lists.enter(num, lvl, &mut body),
            None => lists.close_all(&mut body),
        }
        para_xml(p, &mut auto, &mut body, paras.get(i + 1).and_then(|n| n.props.get("pi")).map(String::as_str));
        i += 1;
    }
    lists.close_all(&mut body);
    if paras.is_empty() {
        body.push_str("<text:p text:style-name=\"Standard\"/>");
    }
    // Tracked changes, and whether new ones are recorded.
    let tracking = text.lines().any(|l| l == "T\ton");
    if tracking || !auto.regions.is_empty() {
        body.insert_str(0, &format!("<text:tracked-changes text:track-changes=\"{tracking}\">{}</text:tracked-changes>", auto.regions));
    }
    // The page: size, margins, orientation, columns.
    let g = page.unwrap_or_default();
    let at = |k: usize, d: f64| g.get(k).copied().filter(|v| *v > 0.0).unwrap_or(d);
    let (w, l, r, h, t, b) = (at(0, 11906.0), at(1, 1417.0), at(2, 1417.0), at(3, 16838.0), at(4, 1417.0), at(5, 1134.0));
    let landscape = text.lines().find(|l| l.starts_with("G\t")).and_then(|l| l.split('\t').nth(7)).is_some_and(|o| o == "l");
    let columns = text.lines().find(|l| l.starts_with("G\t")).and_then(|l| l.split('\t').nth(8)).and_then(|c| c.parse::<u32>().ok()).unwrap_or(1).clamp(1, 3);
    let cols_xml = if columns > 1 { format!("<style:columns fo:column-count=\"{columns}\" fo:column-gap=\"1.25cm\"/>") } else { String::new() };
    let layout = format!(
        "<style:page-layout style:name=\"pm1\"><style:page-layout-properties fo:page-width=\"{}\" fo:page-height=\"{}\" style:print-orientation=\"{}\" fo:margin-top=\"{}\" fo:margin-bottom=\"{}\" fo:margin-left=\"{}\" fo:margin-right=\"{}\">{cols_xml}</style:page-layout-properties><style:header-style/><style:footer-style/></style:page-layout>",
        cm(w), cm(h), if landscape { "landscape" } else { "portrait" }, cm(t), cm(b), cm(l), cm(r)
    );
    let mut master = String::new();
    if !header.trim().is_empty() {
        master.push_str(&format!("<style:header>{}</style:header>", header_xml(&header)));
    }
    if !footer.trim().is_empty() {
        master.push_str(&format!("<style:footer>{}</style:footer>", header_xml(&footer)));
    }
    let headings: String = (1..=6)
        .map(|n| format!("<style:style style:name=\"Heading_20_{n}\" style:display-name=\"Heading {n}\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:next-style-name=\"Standard\" style:default-outline-level=\"{n}\"><style:text-properties fo:font-size=\"{}pt\" fo:font-weight=\"bold\"/></style:style>", [20, 16, 14, 13, 12, 11][n - 1]))
        .collect();
    let styles = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-styles {NS} office:version=\"1.3\"><office:styles><style:default-style style:family=\"paragraph\"><style:paragraph-properties fo:margin-bottom=\"0.212cm\"/><style:text-properties fo:font-size=\"11pt\" fo:font-family=\"'Liberation Sans'\" fo:language=\"de\" fo:country=\"DE\"/></style:default-style><style:style style:name=\"Standard\" style:family=\"paragraph\" style:class=\"text\"/><style:style style:name=\"Heading\" style:family=\"paragraph\" style:parent-style-name=\"Standard\" style:next-style-name=\"Standard\" style:class=\"text\"><style:paragraph-properties fo:margin-top=\"0.423cm\" fo:margin-bottom=\"0.212cm\" fo:keep-with-next=\"always\"/></style:style>{headings}<style:style style:name=\"Title\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:class=\"chapter\"><style:text-properties fo:font-size=\"28pt\"/></style:style><style:style style:name=\"Quotations\" style:family=\"paragraph\" style:parent-style-name=\"Standard\" style:class=\"html\"><style:paragraph-properties fo:margin-left=\"1cm\" fo:margin-right=\"1cm\"/></style:style><style:style style:name=\"Header\" style:family=\"paragraph\" style:parent-style-name=\"Standard\" style:class=\"extra\"/><style:style style:name=\"Footnote\" style:display-name=\"Footnote\" style:family=\"paragraph\" style:parent-style-name=\"Standard\" style:class=\"extra\"><style:paragraph-properties fo:margin-left=\"0.6cm\" fo:margin-bottom=\"0cm\" fo:text-indent=\"-0.6cm\"/><style:text-properties fo:font-size=\"10pt\"/></style:style><style:style style:name=\"Endnote\" style:display-name=\"Endnote\" style:family=\"paragraph\" style:parent-style-name=\"Footnote\" style:class=\"extra\"/><style:style style:name=\"Contents_20_Heading\" style:display-name=\"Contents Heading\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:class=\"index\"><style:text-properties fo:font-size=\"16pt\" fo:font-weight=\"bold\"/></style:style>{}{}{}</office:styles><office:automatic-styles>{layout}</office:automatic-styles><office:master-styles><style:master-page style:name=\"Standard\" style:page-layout-name=\"pm1\">{master}</style:master-page></office:master-styles></office:document-styles>",
        (1..=3).map(|l| format!("<style:style style:name=\"Contents_20_{l}\" style:display-name=\"Contents {l}\" style:family=\"paragraph\" style:parent-style-name=\"Standard\" style:class=\"index\"><style:paragraph-properties fo:margin-left=\"{:.2}cm\"><style:tab-stops><style:tab-stop style:position=\"16cm\" style:type=\"right\" style:leader-style=\"dotted\" style:leader-text=\".\"/></style:tab-stops></style:paragraph-properties></style:style>", (l - 1) as f64 * 0.5)).collect::<String>(),
        list_style("LB", false),
        list_style("LN", true)
    );
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-content {NS} office:version=\"1.3\"><office:automatic-styles><style:style style:name=\"TB\" style:family=\"table\"><style:table-properties style:width=\"{}\" table:align=\"margins\"/></style:style>{}</office:automatic-styles><office:body><office:text>{body}</office:text></office:body></office:document-content>",
        cm(w - l - r),
        auto.xml
    );
    let pics: String = auto
        .pictures
        .iter()
        .map(|(n, _)| {
            let t = match n.rsplit('.').next() {
                Some("jpg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            format!("<manifest:file-entry manifest:full-path=\"{}\" manifest:media-type=\"{t}\"/>", x(n))
        })
        .collect();
    let manifest = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\"><manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.text\"/><manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>{pics}</manifest:manifest>");
    let mime = b"application/vnd.oasis.opendocument.text";
    let first = OutEntry { name: "mimetype".into(), method: 0, crc: crate::collab::markdown::crc32(mime), size: mime.len() as u32, data: mime.to_vec() };
    // The file's own metadata (title, author, …), which fields like the title show.
    let meta = picture("meta.xml").filter(|m| m.starts_with(b"<?xml") || m.starts_with(b"<office:document-meta"));
    let manifest = if meta.is_some() { manifest.replace("</manifest:manifest>", "<manifest:file-entry manifest:full-path=\"meta.xml\" manifest:media-type=\"text/xml\"/></manifest:manifest>") } else { manifest };
    let mut entries = vec![first, OutEntry::new("content.xml", content.as_bytes()), OutEntry::new("styles.xml", styles.as_bytes()), OutEntry::new("META-INF/manifest.xml", manifest.as_bytes())];
    if let Some(m) = &meta {
        entries.push(OutEntry::new("meta.xml", m));
    }
    for (n, b) in &auto.pictures {
        entries.push(OutEntry::new(n, b));
    }
    Ok(write(&entries))
}

/// Tracked changes of a text form accepted or rejected: all of them, or
/// those of one change (`rx`).
pub fn settle_text(text: &str, accept: bool, only: Option<&str>) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.splitn(4, '\t').collect();
        if f.first() != Some(&"P") || f.len() < 4 {
            out.push(line.to_string());
            continue;
        }
        let mine = |rx: Option<&str>| only.is_none_or(|id| rx == Some(id));
        let mut marks_of_para: Vec<String> = f[2].split(';').filter(|m| !m.is_empty()).map(str::to_string).collect();
        // The break before this paragraph was inserted: kept, or the paragraph
        // joins the one before.
        let pi = marks_of_para.iter().find_map(|m| m.strip_prefix("pi=")).map(str::to_string);
        let join = pi.as_deref().is_some_and(|x| mine(Some(x))) && !accept;
        if pi.as_deref().is_some_and(|x| mine(Some(x))) {
            marks_of_para.retain(|m| !m.starts_with("pi="));
        }
        // Paragraphs: the runs kept, split where deleted breaks come back.
        let mut paras: Vec<Vec<String>> = vec![Vec::new()];
        for r in f[3].split(RS) {
            let (p, t) = r.split_once(US).unwrap_or(("", r));
            let mut marks: Vec<&str> = p.split(';').filter(|m| !m.is_empty()).collect();
            let rv = marks.iter().find_map(|m| m.strip_prefix("rv=")).map(str::to_string);
            let rx = marks.iter().find_map(|m| m.strip_prefix("rx=")).map(str::to_string);
            if rv.is_none() || p.starts_with("o=") || !mine(rx.as_deref()) {
                paras.last_mut().expect("a paragraph").push(r.to_string());
                continue;
            }
            if (rv.as_deref() == Some("i")) != accept {
                continue;
            }
            let breaks = marks.contains(&"dp=1") && rv.as_deref() == Some("d");
            marks.retain(|m| !["rv=", "rx=", "ra=", "rd=", "dp="].iter().any(|k| m.starts_with(k)));
            let look = marks.join(";");
            if breaks {
                for (k, piece) in t.split("\\n").enumerate() {
                    if k > 0 {
                        paras.push(Vec::new());
                    }
                    if !piece.is_empty() {
                        paras.last_mut().expect("a paragraph").push(format!("{look}{US}{piece}"));
                    }
                }
            } else {
                paras.last_mut().expect("a paragraph").push(format!("{look}{US}{t}"));
            }
        }
        let changed = |runs: &[String]| runs.iter().any(|r| r.split_once(US).is_some_and(|(p, _)| p.split(';').any(|m| m.starts_with("rx="))));
        let props_for = |runs: &[String], first: bool| {
            let still = changed(runs) || (first && marks_of_para.iter().any(|m| m.starts_with("pi=")));
            marks_of_para.iter().filter(|m| still || *m != "lk=1").cloned().collect::<Vec<_>>().join(";")
        };
        for (k, runs) in paras.iter().enumerate() {
            let runs = runs.clone();
            if k == 0 && join
                && let Some(prev) = out.iter_mut().rev().find(|l| l.starts_with("P\t"))
            {
                // Onto the paragraph before (its own text first).
                let body = runs;
                if !body.is_empty() {
                    let empty = prev.ends_with(&format!("\t{US}"));
                    if empty {
                        prev.truncate(prev.len() - US.len_utf8());
                        prev.push_str(&body.join(&RS.to_string()));
                    } else {
                        prev.push(RS);
                        prev.push_str(&body.join(&RS.to_string()));
                    }
                }
                continue;
            }
            let runs = if runs.is_empty() { vec![US.to_string()] } else { runs };
            let id = if k == 0 { f[1].to_string() } else { format!("{}s{k}", f[1]) };
            out.push(format!("P\t{id}\t{}\t{}", props_for(&runs, k == 0), runs.join(&RS.to_string())));
        }
    }
    out.join("\n") + "\n"
}

/// An odt file with its tracked changes accepted or rejected (all, or the
/// one with this id).
pub fn resolve_revisions(data: &[u8], accept: bool, only: Option<&str>) -> Result<Vec<u8>> {
    let text = crate::odf::odt_session_text(data)?;
    let zip = crate::zipread::Archive::open(data)?;
    let picture = |src: &str| if src.starts_with("Pictures/") || src == "meta.xml" { zip.read(src).ok().flatten() } else { None };
    write_odt(&settle_text(&text, accept, only), &picture)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ODT: &[u8] = include_bytes!("testdata/libreoffice.odt");

    fn paras(text: &str) -> Vec<String> {
        text.lines().filter_map(|l| l.strip_prefix("P\t")).filter_map(|l| l.split_once('\t')).map(|(_, rest)| rest.replace("t=ot", "t=t")).collect()
    }

    #[test]
    fn read_back_the_same() {
        assert!(crate::odf::odt_keeps(ODT));
        let text = crate::odf::odt_session_text(ODT).unwrap();
        let out = write_odt(&text, &|_| None).unwrap();
        assert!(crate::odf::odt_keeps(&out));
        let again = crate::odf::odt_session_text(&out).unwrap();
        assert_eq!(paras(&again), paras(&text));
        assert_eq!(again.lines().find(|l| l.starts_with("G\t")), text.lines().find(|l| l.starts_with("G\t")));
    }

    /// A LibreOffice file with a picture in the text and two comments (one
    /// over a range) is kept: read, written, read again the same, and the
    /// written file has the picture and the comments.
    #[test]
    fn pictures_and_comments() {
        const PIC: &[u8] = include_bytes!("testdata/pictures-comments.odt");
        assert!(crate::odf::odt_keeps(PIC));
        let text = crate::odf::odt_session_text(PIC).unwrap();
        let p = paras(&text);
        assert!(p[0].contains("k=img;src=Pictures/") && p[0].contains("w=76;hh=38"), "{}", p[0]);
        assert!(p[1].contains("k=cs;c=a1") && p[1].contains("k=ce;c=a1") && p[1].contains("k=cr;c=a1"), "{}", p[1]);
        assert!(p[2].contains("k=cs;c=a2\u{1f}\u{fffc}\u{1e}o=n;k=ce;c=a2\u{1f}\u{fffc}\u{1e}o=n;k=cr;c=a2"), "{}", p[2]);
        assert!(text.contains("K\ta1\tAnna\t2026-11-30T10:00:00\t\t\tBitte prüfen"), "{text}");
        let zip = crate::zipread::Archive::open(PIC).unwrap();
        let out = write_odt(&text, &|src| zip.read(src).ok().flatten()).unwrap();
        assert!(crate::odf::odt_keeps(&out));
        let again = crate::odf::odt_session_text(&out).unwrap();
        // Pictures get new names in the written file.
        let strip = |t: &str| {
            t.lines()
                .map(|l| {
                    let mut o = String::new();
                    let mut rest = l;
                    while let Some(p) = rest.find("src=Pictures/") {
                        o.push_str(&rest[..p + 13]);
                        rest = &rest[p + 13..];
                        rest = &rest[rest.find('.').unwrap_or(0)..];
                    }
                    o.push_str(rest);
                    o
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(strip(&paras(&again).join("\n")), strip(&p.join("\n")));
        assert_eq!(again.lines().filter(|l| l.starts_with("K\t")).count(), 2);
        let oz = crate::zipread::Archive::open(&out).unwrap();
        assert!(oz.names().any(|n| n.starts_with("Pictures/")));
        let manifest = oz.text("META-INF/manifest.xml").unwrap().unwrap();
        assert!(manifest.contains("Pictures/1.png"));
        // A reply in the editor is written after the comment it answers.
        let with_reply = format!("{text}K\tn1\tBen\t2026-11-30T12:00:00\ta1\t\tErledigt\n");
        let out = write_odt(&with_reply, &|src| zip.read(src).ok().flatten()).unwrap();
        let back = crate::odf::odt_session_text(&out).unwrap();
        assert!(back.lines().any(|l| l.starts_with("K\t") && l.contains("\tBen\t") && l.contains("\ta1\t") && l.ends_with("Erledigt")), "{back}");
        // The comment on a point stays one (no range).
        let content = crate::zipread::Archive::open(&out).unwrap().text("content.xml").unwrap().unwrap();
        assert_eq!(content.matches("<office:annotation-end").count(), 1, "{content}");
        std::fs::write(std::env::temp_dir().join("ondura-odt-pictures.odt"), &out).unwrap();
    }

    #[test]
    fn footnotes_and_tracked_changes() {
        const ODT: &[u8] = include_bytes!("testdata/notes-changes.odt");
        assert!(crate::odf::odt_keeps(ODT));
        let text = crate::odf::odt_session_text(ODT).unwrap();
        assert!(text.lines().any(|l| l == "T\ton"), "{text}");
        let p = paras(&text);
        let (ins, del) = (p[1].find("rv=i;rx=ct").unwrap(), p[1].find("rv=d;rx=ct").unwrap());
        assert!(ins < del && p[1].starts_with("lk=1\t"), "{}", p[1]);
        assert!(p[1].contains(&format!("b;rv=i;rx=ct94560239908640;ra=Anna Berg;rd=2026-11-20T10:00:00{US}120")), "{}", p[1]);
        assert!(p[1].contains(&format!("ra=Jonas Kern;rd=2026-11-21T11:30:00{US}100{RS}{US} Euro.{RS}o=n;k=fn;fn=of1")), "{}", p[1]);
        assert!(!p[2].contains("lk=1") && p[2].contains(&format!("Fußnote{RS}o=n;k=fn;fn=of2{US}{OBJ}{RS}{US} am Ende.")), "{}", p[2]);
        assert!(text.contains("F\tof1\tZzgl. Mehrwertsteuer.") && text.contains("F\tof2\tSiehe Anlage."), "{text}");
        // Written and read again: the same paragraphs, notes and changes.
        let out = write_odt(&text, &|_| None).unwrap();
        assert!(crate::odf::odt_keeps(&out));
        let again = crate::odf::odt_session_text(&out).unwrap();
        assert_eq!(paras(&again), p);
        assert!(again.contains("F\tof1\tZzgl. Mehrwertsteuer.") && again.lines().any(|l| l == "T\ton"));
        // A change and a footnote made in the editor.
        let edited = text.replace("\tUnveränderter", "\tNeu: Unveränderter").replace(&format!("{US}Unveränderter Absatz"), &format!("rv=i;ra=Ben;rd=2026-11-30T09:00:00Z{US}Ganz neu. {RS}{US}Unveränderter Absatz")) + "F\tnfx\tNeue Fußnote\n";
        let edited = edited.replace(&format!("{US} am Ende."), &format!("{US} am Ende.{RS}o=n;k=fn;fn=nfx{US}{OBJ}"));
        let out = write_odt(&edited, &|_| None).unwrap();
        let back = crate::odf::odt_session_text(&out).unwrap();
        let bp = paras(&back);
        assert!(bp[2].starts_with("lk=1\t") && bp[2].contains(&format!("rx=ct1;ra=Ben;rd=2026-11-30T09:00:00{US}Ganz neu. ")) && bp[2].contains("fn=of3"), "{}", bp[2]);
        assert!(back.contains("F\tof3\tNeue Fußnote"), "{back}");
        // Accepted, rejected, or just one.
        let ok = paras(&settle_text(&text, true, None));
        assert_eq!(ok[1], format!("\t{US}Der Preis beträgt {RS}b{US}120{RS}{US} Euro.{RS}o=n;k=fn;fn=of1{US}{OBJ}"));
        let no = paras(&settle_text(&text, false, None));
        assert_eq!(no[1], format!("\t{US}Der Preis beträgt {RS}{US}100{RS}{US} Euro.{RS}o=n;k=fn;fn=of1{US}{OBJ}"));
        let one = paras(&settle_text(&text, true, Some("ct94560239964784")));
        assert!(one[1].starts_with("lk=1") && one[1].contains("rv=i") && !one[1].contains("100"), "{}", one[1]);
        let file = resolve_revisions(ODT, true, None).unwrap();
        let t = crate::odf::odt_session_text(&file).unwrap();
        assert!(!t.contains("rv=") && t.contains("120") && !t.contains("100"), "{t}");
        std::fs::write(std::env::temp_dir().join("ondura-odt-notes.odt"), &out).unwrap();
    }

    #[test]
    fn paragraphs_inserted_and_deleted() {
        const ODT: &[u8] = include_bytes!("testdata/para-changes.odt");
        assert!(crate::odf::odt_keeps(ODT));
        let text = crate::odf::odt_session_text(ODT).unwrap();
        let p = paras(&text);
        assert_eq!(p.len(), 3, "{text}");
        assert!(p[1].starts_with("pi=ct") && p[1].contains("rv=i;rx=ct"), "{}", p[1]);
        assert!(p[2].contains("dp=1") && p[2].contains("Ende des ersten.\\nGanz gelöschter Absatz.\\n"), "{}", p[2]);
        // Written: one region over the break, a deletion of three paragraphs.
        let out = write_odt(&text, &|_| None).unwrap();
        let content = crate::zipread::Archive::open(&out).unwrap().text("content.xml").unwrap().unwrap();
        let start = content.find("<text:change-start").unwrap();
        let end = content.find("<text:change-end").unwrap();
        assert!(content[start..end].contains("</text:p>"), "{content}");
        assert_eq!(content.matches("<text:p>").count(), 3, "{content}");
        assert!(crate::odf::odt_keeps(&out));
        assert_eq!(paras(&crate::odf::odt_session_text(&out).unwrap()), p);
        std::fs::write(std::env::temp_dir().join("ondura-odt-para.odt"), &out).unwrap();
        // Rejected: the inserted paragraph goes, the deleted ones come back.
        let no = paras(&settle_text(&text, false, None));
        assert_eq!(no.iter().map(|l| l.split('\t').nth(1).unwrap().replace([US, RS], "")).collect::<Vec<_>>(), ["Erster Absatz.", "Dritter Absatz Ende des ersten.", "Ganz gelöschter Absatz.", "und Rest."], "{no:?}");
        assert!(no.iter().all(|l| !l.contains("lk=1") && !l.contains("pi=")));
        // Accepted: all stays apart, the deleted text goes.
        let yes = paras(&settle_text(&text, true, None));
        assert_eq!(yes.iter().map(|l| l.split('\t').nth(1).unwrap().replace([US, RS], "")).collect::<Vec<_>>(), ["Erster Absatz.", "Neu eingefügter Absatz.", "Dritter Absatz und Rest."]);
        let file = resolve_revisions(ODT, false, None).unwrap();
        let t = crate::odf::odt_session_text(&file).unwrap();
        assert_eq!(paras(&t).len(), 4, "{t}");
    }

    #[test]
    fn contents_fields_and_endnotes() {
        const ODT: &[u8] = include_bytes!("testdata/fields-toc.odt");
        assert!(crate::odf::odt_keeps(ODT));
        let text = crate::odf::odt_session_text(ODT).unwrap();
        assert!(text.lines().any(|l| l.starts_with("B\t") && l.contains("\tk=toc\tInhalt")), "{text}");
        let p = paras(&text);
        assert!(p[1].contains(";fk=page-number;fa=") && p[1].contains("fk=page-count") && p[1].contains("c=Bericht;fk=title") && p[1].contains("fk=date"), "{}", p[1]);
        assert!(p[1].contains("k=fn;fn=oe") && text.contains("Quelle am Ende."), "{}", p[1]);
        let src = crate::zipread::Archive::open(ODT).unwrap();
        let out = write_odt(&text, &|n| if n == "meta.xml" { src.read(n).ok().flatten() } else { None }).unwrap();
        assert!(crate::odf::odt_keeps(&out));
        assert!(crate::zipread::Archive::open(&out).unwrap().text("meta.xml").unwrap().unwrap().contains("Bericht"));
        let content = crate::zipread::Archive::open(&out).unwrap().text("content.xml").unwrap().unwrap();
        assert!(content.contains("<text:page-number text:select-page=\"current\">") && content.contains("text:date-value=\"2026-11-30\""), "{content}");
        assert!(content.contains("text:note-class=\"endnote\"><text:note-citation>i</text:note-citation>"), "{content}");
        assert!(content.contains("<text:table-of-content ") && content.contains("Contents_20_2\">Details<text:tab/>"), "{content}");
        let again = crate::odf::odt_session_text(&out).unwrap();
        assert_eq!(paras(&again), p);
        assert!(again.lines().any(|l| l.starts_with("B\t") && l.ends_with("\tInhalt")));
        std::fs::write(std::env::temp_dir().join("ondura-odt-fields.odt"), &out).unwrap();
    }

    #[test]
    fn what_the_editor_makes() {
        let text = "D\t1\nG\t16838\t1000\t1000\t11906\t800\t800\tl\t2\nR\th\tKopf {PAGE} von {NUMPAGES}\te\nR\tf\t\te\n\
P\tp1\ts=Title\t\u{1f}Titel\n\
P\tp2\t\tb;fg=C00000\u{1f}rot fett\u{1e}\u{1f}  und \u{1e}h=u:https://example.com\u{1f}Link\u{1e}o=n;k=page\u{1f}\u{fffc}\u{1e}\u{1f}nach dem Umbruch\n\
P\tp3\tl=b:0\t\u{1f}eins\nP\tp4\tl=b:1\t\u{1f}eins.a\nP\tp5\tl=b:0\t\u{1f}zwei\nP\tp6\tl=n:0\t\u{1f}nummer\n\
P\tp7\tt=t1:0:0;cs=2;sh=FFFF00\t\u{1f}breit\nP\tp8\tt=t1:1:0;vm=r\t\u{1f}hoch\nP\tp9\tt=t1:1:1\t\u{1f}b\nP\tp10\tt=t1:2:0;vm=c\t\u{1f}\nP\tp11\tt=t1:2:1\t\u{1f}d\n\
P\tp12\ta=r;sb=12;ls=1.5\ts\u{1f}rechts\n";
        let out = write_odt(text, &|_| None).unwrap();
        let back = crate::odf::odt_session_text(&out).unwrap();
        let p = paras(&back);
        assert_eq!(p[0], "s=Title\t\u{1f}Titel");
        assert!(p[1].contains("b;fg=C00000\u{1f}rot fett") && p[1].contains("h=u:https://example.com\u{1f}Link"), "{}", p[1]);
        assert_eq!(p[2], "\to=n;k=page\u{1f}\u{fffc}\u{1e}\u{1f}nach dem Umbruch");
        assert_eq!(&p[3..7], ["l=b:0\t\u{1f}eins", "l=b:1\t\u{1f}eins.a", "l=b:0\t\u{1f}zwei", "l=n:0\t\u{1f}nummer"]);
        assert!(p[7].starts_with("t=t1:0:0;cs=2\t"), "{}", p[7]);
        assert!(back.contains("a=r") && back.lines().find(|l| l.starts_with("G\t")).unwrap().contains("\tl\t2"), "{back}");
        // Written again from what was read: the same.
        let twice = crate::odf::odt_session_text(&write_odt(&back, &|_| None).unwrap()).unwrap();
        assert_eq!(paras(&twice), p);
        std::fs::write(std::env::temp_dir().join("ondura-odtwrite.odt"), &out).unwrap();
        let zip = crate::zipread::Archive::open(&out).unwrap();
        let styles = zip.text("styles.xml").unwrap().unwrap();
        assert!(styles.contains("<text:page-number") && styles.contains("<text:page-count"));
        let content = zip.text("content.xml").unwrap().unwrap();
        assert!(content.contains("table:number-rows-spanned=\"2\"") && content.contains("fo:break-before=\"page\""));
    }
}
