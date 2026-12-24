//! Which domain a message claims to come from.
//!
//! DMARC protects the domain in From, and whoever forges a sender also
//! decides how that line is written. Mail programs forgive a lot there, each
//! in its own way: all of them take `service@ bank.example` or
//! `service@bank.example.` for an address of the bank, while the DNS knows
//! nothing about such a name. So the line is read here in every way that a
//! program might, and what isn't clear counts as forged.

use std::collections::BTreeSet;

use crate::mime;

/// Far more than a real From has.
const MOST_TEXT: usize = 64 * 1024;

/// No domain has a longer name.
const LONGEST_NAME: usize = 300;

/// The character in an address, and those that look like it.
const AT: [char; 3] = ['@', '\u{ff20}', '\u{fe6b}'];

/// Whom a message names as its author. It has one From (RFC 5322, 3.6), and
/// a signature is about one.
#[derive(Debug, Clone, PartialEq)]
pub enum Author {
    /// Nobody with a domain.
    Nobody,
    /// Somebody of this domain, written as in the DNS.
    Of(String),
    /// Somebody of a domain that can't exist, or of another one for every
    /// program, or there is more than one From.
    Unclear,
}

/// The author of a message as people get it. `checked` are the addresses
/// that another reader has found in its From.
pub fn author(raw: &[u8], checked: &[String]) -> Author {
    let lines = mime::from_lines(raw);
    if lines.len() > 1 || lines.iter().any(|l| l.len() > MOST_TEXT) {
        return Author::Unclear;
    }
    let mut found = BTreeSet::new();
    for line in &lines {
        in_line(line, &mut found);
        // Without an address, people are shown what stands there instead, and
        // that may look like one.
        if found.is_empty() {
            in_text(line, &mut found);
        }
    }
    let (shown, names) = (mime::authors(raw), mime::author_names(raw));
    shown.iter().map(|p| &p.email).chain(&names).chain(checked).for_each(|a| in_text(a, &mut found));
    let domains: Option<BTreeSet<String>> = found.iter().map(|d| mime::domain_name(d)).collect();
    match domains.map(|d| d.into_iter().collect::<Vec<_>>()).as_deref() {
        Some([]) => Author::Nobody,
        Some([one]) if one.starts_with('[') => Author::Nobody,
        Some([one]) => Author::Of(one.clone()),
        _ => Author::Unclear,
    }
}

/// A piece of a From line, and whether there is an @ in it.
#[derive(Default)]
struct Piece {
    text: String,
    at: bool,
}

impl Piece {
    fn push(&mut self, more: &[char]) {
        self.at |= more.iter().any(|c| AT.contains(c));
        self.text.extend(more);
    }
}

/// The domains of all addresses in a From line. Words before an address in
/// angle brackets are a name, whatever they look like.
fn in_line(line: &str, found: &mut BTreeSet<String>) {
    let c: Vec<char> = line.chars().collect();
    let (mut text, mut bracket) = (Piece::default(), None::<Piece>);
    // Quotes and comments that never end are characters like others.
    let (mut quotes, mut comments) = (true, true);
    let mut i = 0;
    while i < c.len() {
        let end = if c[i] == '"' && quotes || c[i] == '(' && comments { closing(&c, i) } else { None };
        quotes &= c[i] != '"' || end.is_some();
        comments &= c[i] != '(' || end.is_some();
        let inside = bracket.is_some();
        let into = bracket.as_mut().unwrap_or(&mut text);
        match (c[i], end) {
            // Quotes may be around a part of the address, too.
            ('"', Some(end)) if inside || into.at || c.get(end + 1).is_some_and(|c| AT.contains(c)) => into.push(&c[i..=end]),
            (_, Some(_)) => into.push(&[' ']),
            ('<', _) if !inside => bracket = Some(Piece::default()),
            ('>', _) => {
                if let Some(address) = bracket.take().filter(|b| b.at) {
                    in_text(&address.text, found);
                    text = Piece::default();
                }
            }
            (',' | ';', _) if !inside => in_text(&std::mem::take(&mut text).text, found),
            (other, _) => into.push(&[other]),
        }
        i = end.unwrap_or(i) + 1;
    }
    in_text(&bracket.unwrap_or_default().text, found);
    in_text(&text.text, found);
}

/// Where the quoted text or the comment that begins at `start` ends.
fn closing(c: &[char], start: usize) -> Option<usize> {
    let quoted = c[start] == '"';
    let (mut depth, mut i) = (0, start);
    while i < c.len() {
        match c[i] {
            '\\' => i += 1,
            '"' if quoted && i > start => return Some(i),
            '(' if !quoted => depth += 1,
            ')' if !quoted && depth == 1 => return Some(i),
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

/// What stands behind every @ in a text, as far as it belongs to a domain.
fn in_text(text: &str, found: &mut BTreeSet<String>) {
    for after in text.split(AT).skip(1) {
        let after = after.trim_start();
        let end = match after.chars().next() {
            Some('"') => after[1..].find('"').map(|n| n + 2),
            Some('[') => after.find(']').map(|n| n + 1),
            _ => {
                let end = after.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '<' | '>' | '(' | ')' | '"'));
                // White space around a dot: some read on there.
                end.map(|n| if after[..n].ends_with('.') || after[n..].trim_start().starts_with('.') { after.len() } else { n })
            }
        };
        let name: String = after[..end.unwrap_or(after.len())].chars().take(LONGEST_NAME).collect();
        if !name.trim().is_empty() {
            found.insert(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(head: &str) -> Author {
        author(format!("{head}\r\nSubject: Hi\r\n\r\nFrom: x@body.example\r\n").as_bytes(), &[])
    }

    #[test]
    fn who_wrote_it() {
        for line in [
            "a@x.de",
            "<a@x.de>",
            "A <a@x.de>",
            "A<a@x.de>",
            "\"A\" <a@x.de>",
            "\"A\" a@x.de",
            "a@x.de (A)",
            "a@x.de (b@y.de)",
            "A (b@y.de) <a@x.de>",
            "\"b@y.de via A\" <a@x.de>",
            "b@y.de via A <a@x.de>",
            "'b@y.de' <a@x.de>",
            "'a@x.de'",
            "A, B <a@x.de>",
            "A <a@x.de>,",
            "A <a@x.de>;",
            "A <a@x.de>, B <b@X.de>, c@x.de",
            "Team: a@x.de, b@x.de;",
            "I <3 X <a@x.de>",
            "Shop :( <a@x.de>",
            "\"A <a@x.de>",
            "\"A \"The A\" A\" <a@x.de>",
            "A @ Home <a@x.de>",
            "=?utf-8?q?M=C3=BCller=2C_Eva?= <a@x.de>",
            "=?utf-8?q?b=40y.de?= <a@x.de>",
            "Eva\r\n\t<a@x.de>",
            "\"a b\"@x.de",
            // Written oddly, but every program reads the same from it.
            "<a@x.de >",
            "a@ x.de",
            "a @x.de",
            "a@\r\n x.de",
            "a@x.de.",
            "a@.x.de",
            "a@(x)x.de",
            "a@\"x.de\"",
            "a@[x.de]",
            "A <a\u{fe6b}x.de>",
            "a@X.DE..",
            "a\u{ff20}x.de",
            "a@x\u{3002}de",
            "\"a@x.de\"",
            "=?utf-8?q?a=40x.de?=",
            "\"a@x.de\" <>",
        ] {
            assert_eq!(of(&format!("From: {line}")), Author::Of("x.de".into()), "{line:?}");
        }
        for (line, domain) in [("a@m\u{fc}ller.de", "xn--mller-kva.de"), ("a@XN--Mller-Kva.de", "xn--mller-kva.de"), ("root@localhost", "localhost"), ("root@my_server", "my_server"), ("a@mail.x.de.", "mail.x.de")] {
            assert_eq!(of(&format!("From: {line}")), Author::Of(domain.into()), "{line:?}");
        }
        for head in ["From: MAILER-DAEMON", "From: <>", "From:", "From: Scanner <>", "From: root@", "From: x@[192.0.2.1]", "From: x@[IPv6:2001:db8::1]", "From: Undisclosed: ;", "To: x@y.de", "X-From: a@x.de", "From a@x.de Thu Jan  1 00:00:00 2026"] {
            assert_eq!(of(head), Author::Nobody, "{head:?}");
        }
    }

    #[test]
    fn nobody_knows_who_wrote_it() {
        let long = format!("a@{}.x.de", ["abcdefgh"; 30].join("."));
        let label = format!("a@{}.x.de", "a".repeat(64));
        for line in [
            "a@x.de, b@y.de",
            "a@x.de b@y.de",
            "A <a@x.de> <b@y.de>",
            "A <a@x.de>, \"B\" <b@y.de>",
            "Team: a@x.de, b@y.de;",
            "a@x..de",
            "a@x .de",
            "a@x. de",
            "a@x\0.de",
            "a@x.de\\y",
            "a@=?utf-8?q?x.de?=",
            "a@x=2Ede",
            &long,
            &label,
            "<@y.de:a@x.de>",
            "a@x.de@y.de",
            "A <a\u{ff20}x.de>: b@y.de",
        ] {
            assert_eq!(of(&format!("From: {line}")), Author::Unclear, "{line:?}");
        }
        for head in ["From: a@x.de\r\nFrom: a@x.de", "From: x\r\nFrom:", "From: a@x.de\r\nFrom: b@y.de", "from : a@x.de\r\nFROM: b@y.de", "From\0: a@x.de\r\nFrom: b@y.de", "From\r\n : a@x.de\r\nFrom: b@y.de", "From: \"A <a@x.de\">\r\nFrom: b@y.de"] {
            assert_eq!(of(head), Author::Unclear, "{head:?}");
        }
        // What another reader has found counts as well.
        assert_eq!(author(b"From: a@x.de\r\n\r\n", &["b@y.de".into()]), Author::Unclear);
        assert_eq!(author(b"\r\n\r\n", &["b@y.de.".into()]), Author::Of("y.de".into()));
    }
}
