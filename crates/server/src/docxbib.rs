//! Sources, citations and the bibliography of Word documents.
//!
//! The sources of a document live in a custom XML part in the bibliography
//! namespace (`b:Sources`), the way word processors keep their source
//! manager. In the text form each source is a line
//!
//! ```text
//! C <tab> tag <tab> type <tab> authors <tab> title <tab> year <tab> publisher <tab> city <tab> url <tab> journal
//! ```
//!
//! (authors as `Last, First; Last, First`; type `Book`, `JournalArticle`,
//! `InternetSite`, `Report` or `Misc`). Sources that didn't change keep their
//! element as it was in the file (with fields the editor doesn't show).

use crate::xlsxkeep::{events, local, unescape, EvKind};
use crate::xml::escape as x;

pub const NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/bibliography";
pub const TYPES: [&str; 5] = ["Book", "JournalArticle", "InternetSite", "Report", "Misc"];

/// A source: tag, type, authors, title, year, publisher, city, url, journal.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Source {
    pub f: [String; 9],
    /// Its element in the file, when it came from there.
    xml: String,
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\r', "").replace('\n', "\\n")
}

fn unesc(s: &str) -> String {
    let mut out = String::new();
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

impl Source {
    pub fn tag(&self) -> &str {
        &self.f[0]
    }

    /// Its `C` line.
    pub fn line(&self) -> String {
        format!("C\t{}", self.f.iter().map(|v| esc(v)).collect::<Vec<_>>().join("\t"))
    }

    /// A `C` line read back.
    pub fn parse(line: &str) -> Option<Source> {
        let rest = line.strip_prefix("C\t")?;
        let mut f: [String; 9] = Default::default();
        for (i, v) in rest.split('\t').take(9).enumerate() {
            f[i] = unesc(v);
        }
        (!f[0].trim().is_empty()).then_some(Source { f, xml: String::new() })
    }

    fn authors(&self) -> Vec<(String, String)> {
        self.f[2]
            .split(';')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|a| match a.split_once(',') {
                Some((l, f)) => (l.trim().to_string(), f.trim().to_string()),
                None => (a.to_string(), String::new()),
            })
            .collect()
    }

    /// The text of a citation: `(Last, Year)`, `(Last & Last, Year)` or
    /// `(Last et al., Year)`; the title when there is no author.
    pub fn citation(&self) -> String {
        let a = self.authors();
        let who = match a.as_slice() {
            [] => self.f[3].clone(),
            [one] => one.0.clone(),
            [one, two] => format!("{} & {}", one.0, two.0),
            [one, ..] => format!("{} et al.", one.0),
        };
        let year = if self.f[4].trim().is_empty() { "n.d.".to_string() } else { self.f[4].trim().to_string() };
        format!("({}, {year})", who.trim())
    }

    /// Its entry in the bibliography, in an author–year style.
    pub fn entry(&self) -> String {
        let a = self.authors();
        let names: Vec<String> = a.iter().map(|(l, f)| {
            let initials: String = f.split_whitespace().filter_map(|w| w.chars().next()).map(|c| format!("{c}. ")).collect();
            if initials.is_empty() { l.clone() } else { format!("{l}, {}", initials.trim_end()) }
        }).collect();
        let who = match names.len() {
            0 => String::new(),
            1 => names[0].clone(),
            n => format!("{}, & {}", names[..n - 1].join(", "), names[n - 1]),
        };
        let year = if self.f[4].trim().is_empty() { "n.d.".to_string() } else { self.f[4].trim().to_string() };
        let mut out = if who.is_empty() { format!("{}. ({year}).", self.f[3].trim()) } else { format!("{who} ({year}). {}.", self.f[3].trim()) };
        if !self.f[8].trim().is_empty() {
            out.push_str(&format!(" {}.", self.f[8].trim()));
        }
        match (self.f[6].trim(), self.f[5].trim()) {
            ("", "") => {}
            (c, "") => out.push_str(&format!(" {c}.")),
            ("", p) => out.push_str(&format!(" {p}.")),
            (c, p) => out.push_str(&format!(" {c}: {p}.")),
        }
        if !self.f[7].trim().is_empty() {
            out.push_str(&format!(" {}", self.f[7].trim()));
        }
        out
    }

    /// Its `b:Source` element.
    fn xml(&self, order: usize) -> String {
        let mut out = format!("<b:Source><b:Tag>{}</b:Tag><b:SourceType>{}</b:SourceType>", x(&self.f[0]), x(if TYPES.contains(&self.f[1].as_str()) { &self.f[1] } else { "Misc" }));
        let a = self.authors();
        if !a.is_empty() {
            out.push_str("<b:Author><b:Author><b:NameList>");
            for (l, f) in a {
                out.push_str(&format!("<b:Person><b:Last>{}</b:Last>{}</b:Person>", x(&l), if f.is_empty() { String::new() } else { format!("<b:First>{}</b:First>", x(&f)) }));
            }
            out.push_str("</b:NameList></b:Author></b:Author>");
        }
        for (i, name) in [(3, "Title"), (4, "Year"), (5, "Publisher"), (6, "City"), (7, "URL"), (8, "JournalName")] {
            if !self.f[i].trim().is_empty() {
                out.push_str(&format!("<b:{name}>{}</b:{name}>", x(self.f[i].trim())));
            }
        }
        out.push_str(&format!("<b:RefOrder>{order}</b:RefOrder></b:Source>"));
        out
    }
}

/// The sources of a custom XML part, or `None` when it holds no sources.
pub fn read(xml: &str) -> Option<Vec<Source>> {
    let evs = events(xml).ok()?;
    let root = evs.iter().find_map(|e| match &e.kind {
        EvKind::Open { name, .. } | EvKind::Empty { name, .. } => Some(local(name.as_bytes())),
        _ => None,
    })?;
    if root != "Sources" {
        return None;
    }
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut cur: Option<(Source, usize)> = None;
    let mut person: (String, String) = Default::default();
    for e in &evs {
        match &e.kind {
            EvKind::Open { name, .. } => {
                let l = local(name.as_bytes());
                if l == "Source" && stack.len() == 1 {
                    cur = Some((Source::default(), e.start));
                }
                if l == "Person" {
                    person = Default::default();
                }
                stack.push(l);
            }
            EvKind::Close { .. } => {
                let l = stack.pop().unwrap_or_default();
                if l == "Person"
                    && let Some((s, _)) = cur.as_mut()
                    && stack.iter().rev().nth(1).is_some_and(|a| a == "Author")
                    && stack.iter().rev().nth(2).is_some_and(|a| a == "Author")
                {
                    let one = if person.1.is_empty() { person.0.clone() } else { format!("{}, {}", person.0, person.1) };
                    if !s.f[2].is_empty() {
                        s.f[2].push_str("; ");
                    }
                    s.f[2].push_str(&one);
                }
                if l == "Source"
                    && stack.len() == 1
                    && let Some((mut s, start)) = cur.take()
                {
                    s.xml = xml[start..e.end].to_string();
                    if !s.f[0].is_empty() {
                        out.push(s);
                    }
                }
            }
            EvKind::Other => {
                let Some((s, _)) = cur.as_mut() else { continue };
                let text = unescape(&xml[e.start..e.end]);
                if text.trim().is_empty() || xml[e.start..].starts_with('<') {
                    continue;
                }
                let last = stack.last().map(String::as_str).unwrap_or("");
                let parent = stack.iter().rev().nth(1).map(String::as_str).unwrap_or("");
                if parent == "Source" {
                    if let Some(i) = ["Tag", "SourceType", "", "Title", "Year", "Publisher", "City", "URL", "JournalName"].iter().position(|n| *n == last && !n.is_empty()) {
                        s.f[i].push_str(&text);
                    }
                } else if parent == "Person" {
                    match last {
                        "Last" => person.0.push_str(&text),
                        "First" => person.1.push_str(&text),
                        _ => {}
                    }
                } else if last == "Corporate" && stack.iter().filter(|a| *a == "Author").count() >= 2 {
                    if !s.f[2].is_empty() {
                        s.f[2].push_str("; ");
                    }
                    s.f[2].push_str(&text);
                }
            }
            EvKind::Empty { .. } => {}
        }
    }
    Some(out)
}

/// The sources part for these sources; unchanged ones keep their element
/// from `orig`.
pub fn part(sources: &[Source], orig: &[Source]) -> String {
    let mut out = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<b:Sources xmlns:b=\"{NS}\" xmlns=\"{NS}\" SelectedStyle=\"\\APASixthEditionOfficeOnline.xsl\" StyleName=\"APA\" Version=\"6\">");
    for (i, s) in sources.iter().enumerate() {
        match orig.iter().find(|o| o.f == s.f && !o.xml.is_empty()) {
            Some(o) => out.push_str(&o.xml),
            None => out.push_str(&s.xml(i + 1)),
        }
    }
    out.push_str("</b:Sources>");
    out
}

/// The properties part that goes with a new sources part.
pub fn item_props() -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n<ds:datastoreItem ds:itemID=\"{{5C1A2D3E-0D7A-4E7B-9F1C-0ADD0BB1B1B1}}\" xmlns:ds=\"http://schemas.openxmlformats.org/officeDocument/2006/customXml\"><ds:schemaRefs><ds:schemaRef ds:uri=\"{NS}\"/></ds:schemaRefs></ds:datastoreItem>")
}

/// The sources of a text form.
pub fn of_text(text: &str) -> Vec<Source> {
    text.lines().filter_map(Source::parse).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_round_trip() {
        let a = Source::parse("C\tMül20\tBook\tMüller, Anna; Schmidt, Bernd\tMessebau heute\t2020\tVerlag X\tBerlin\t\t").unwrap();
        let b = Source::parse("C\tWeb1\tInternetSite\tOndura\tHilfe\t\t\t\thttps://example.org\t").unwrap();
        assert_eq!(a.citation(), "(Müller & Schmidt, 2020)");
        assert_eq!(b.citation(), "(Ondura, n.d.)");
        assert_eq!(a.entry(), "Müller, A., & Schmidt, B. (2020). Messebau heute. Berlin: Verlag X.");
        let xml = part(&[a.clone(), b.clone()], &[]);
        let back = read(&xml).unwrap();
        assert_eq!(back.iter().map(|s| s.f.clone()).collect::<Vec<_>>(), vec![a.f.clone(), b.f.clone()]);
        // Unchanged sources keep their element.
        let again = part(&back, &back);
        assert_eq!(read(&again).unwrap().len(), 2);
        assert!(again.contains("<b:RefOrder>1</b:RefOrder>"));
        assert!(read("<root/>").is_none());
        assert_eq!(Source::parse(&a.line()).unwrap().f, a.f);
    }
}
