//! Which labels a document's text asks for by itself: the rules people gave
//! their labels (any or all of some words, a phrase, a regular expression, a
//! similar phrase) and the start words of learned labels.
//!
//! An archive can have thousands of labels with a hundred words each, and a
//! document a million characters. So the text is prepared once ([`Text`]) and
//! a word is looked up in it, not searched for. What has to go through the
//! text (phrases, expressions, similar phrases) shares [`AT_MOST`] for each
//! document. Once that is used up, the labels that are left find nothing.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use super::{Label, learn};

/// Time the labels of an archive have for one document.
const AT_MOST: Duration = Duration::from_secs(3);
/// Characters that expressions and similar phrases look at: some 30 pages.
/// An expression can need a hundred steps for each.
const LOOKED_AT: usize = 100_000;

/// A regular expression someone wrote. `None`: it isn't one, or is too large.
pub fn expression(pattern: &str, insensitive: bool) -> Option<regex::Regex> {
    regex::RegexBuilder::new(pattern).case_insensitive(insensitive).size_limit(1 << 20).build().ok()
}

/// Whether a character belongs to a word, as `\w` has it.
fn in_word(c: char) -> bool {
    static OTHER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\w$").expect("a fixed expression"));
    if c.is_ascii() { c.is_ascii_alphanumeric() || c == '_' } else { c.is_alphabetic() || (!c.is_whitespace() && OTHER.is_match(c.encode_utf8(&mut [0; 4]))) }
}

/// Runs of white space as one space, none at the ends.
fn squeezed(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// Without the difference between capital and small letters.
fn folded(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).map(|c| if c == 'ς' { 'σ' } else { c }).collect()
}

/// The words of a label's match text; "quoted phrases" stay together.
fn match_words(m: &str) -> impl Iterator<Item = &str> {
    m.split('"').enumerate().flat_map(|(i, part)| {
        let quoted = i % 2 == 1;
        let phrase = Some(part.trim()).filter(|p| quoted && !p.is_empty());
        phrase.into_iter().chain(part.split_whitespace().take(if quoted { 0 } else { usize::MAX }))
    })
}

/// A text with where each of its words stands first.
struct Side {
    text: String,
    words: HashMap<Box<str>, usize>,
}

impl Side {
    fn of(text: String) -> Side {
        let mut words: HashMap<Box<str>, usize> = HashMap::new();
        let mut open = None;
        for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
            match open {
                None if in_word(c) => open = Some(i),
                Some(from) if !in_word(c) => {
                    let word = &text[from..i];
                    if !words.contains_key(word) {
                        words.insert(word.into(), from);
                    }
                    open = None;
                }
                _ => {}
            }
        }
        Side { text, words }
    }
}

/// The words of a text one after the other, to compare runs of them.
struct Runs {
    chars: Vec<char>,
    /// Where each word begins and ends.
    words: Vec<(usize, usize)>,
}

/// A document's text, ready to be asked for thousands of words.
pub struct Text<'a> {
    text: &'a str,
    exact: OnceCell<Side>,
    folded: OnceCell<Side>,
    runs: OnceCell<Runs>,
    until: Instant,
    /// The time is up, and the log knows.
    over: Cell<bool>,
}

impl<'a> Text<'a> {
    pub fn new(text: &'a str) -> Text<'a> {
        Text { text, exact: OnceCell::new(), folded: OnceCell::new(), runs: OnceCell::new(), until: Instant::now() + AT_MOST, over: Cell::new(false) }
    }

    fn side(&self, insensitive: bool) -> &Side {
        if insensitive { self.folded.get_or_init(|| Side::of(folded(&squeezed(self.text)))) } else { self.exact.get_or_init(|| Side::of(squeezed(self.text))) }
    }

    /// The beginning of the text, which the slow rules look at.
    fn head(&self) -> &'a str {
        self.text.char_indices().nth(LOOKED_AT).map_or(self.text, |(i, _)| &self.text[..i])
    }

    fn is_over(&self) -> bool {
        if !self.over.get() && Instant::now() >= self.until {
            tracing::warn!("the labels of an archive need too long for a document of {} characters; some were left out", self.text.chars().count());
            self.over.set(true);
        }
        self.over.get()
    }

    /// Where a word or a phrase stands first, with no part of a word right
    /// before or after it.
    fn place(&self, what: &str, insensitive: bool) -> Option<usize> {
        let side = self.side(insensitive);
        let what = if insensitive { folded(&squeezed(what)) } else { squeezed(what) };
        if what.chars().all(in_word) {
            return side.words.get(what.as_str()).copied();
        }
        let mut from = 0;
        while !self.is_over() {
            let at = from + side.text[from..].find(&what)?;
            let (before, after) = (&side.text[..at], &side.text[at + what.len()..]);
            if !before.chars().next_back().is_some_and(in_word) && !after.chars().next().is_some_and(in_word) {
                return Some(at);
            }
            // The next one can begin inside of this one.
            from = at + side.text[at..].chars().next().map_or(1, char::len_utf8);
        }
        None
    }

    /// Whether a label's rule finds it (never for "auto" and "none").
    pub fn fits(&self, l: &Label) -> bool {
        let m = l.matching.trim();
        if m.is_empty() {
            return false;
        }
        let there = |w: &str| self.place(w, l.insensitive).is_some();
        match l.algorithm.as_str() {
            "any" => match_words(m).any(there),
            "all" => match_words(m).next().is_some() && match_words(m).all(there),
            "literal" => there(m),
            "regex" => !self.is_over() && expression(m, l.insensitive).is_some_and(|r| r.is_match(self.head())),
            "fuzzy" => self.has_similar(m),
            _ => false,
        }
    }

    /// How well the start words of a learned label fit (until the archive has
    /// learned): how many of them occur, and where the first one is (earlier
    /// is better). `None` when none occurs.
    pub fn starts(&self, l: &Label) -> Option<(usize, usize)> {
        let (mut hits, mut first) = (0, usize::MAX);
        for at in match_words(l.matching.trim()).filter_map(|w| self.place(w, l.insensitive)) {
            hits += 1;
            first = first.min(at);
        }
        (hits > 0).then_some((hits, first))
    }

    /// Whether a phrase occurs nearly as written (OCR errors, spelling): some
    /// run of as many words in the text is at least 85 % alike.
    fn has_similar(&self, phrase: &str) -> bool {
        let phrase = learn::words(phrase, LOOKED_AT);
        if phrase.is_empty() {
            return false;
        }
        let want: Vec<char> = phrase.join(" ").chars().collect();
        let runs = self.runs.get_or_init(|| {
            let mut r = Runs { chars: Vec::new(), words: Vec::new() };
            for w in learn::words(self.text, LOOKED_AT) {
                let from = r.chars.len();
                r.chars.extend(w.chars());
                r.words.push((from, r.chars.len()));
                r.chars.push(' ');
            }
            r
        });
        let run = |from: usize, to: usize| &runs.chars[runs.words[from].0..runs.words[to].1];
        let (all, n) = (runs.words.len(), phrase.len());
        if all < n {
            return all > 0 && alike(&want, run(0, all - 1));
        }
        (0..=all - n).any(|i| (i % 64 != 0 || !self.is_over()) && !self.over.get() && alike(&want, run(i, i + n - 1)))
    }
}

/// Whether two texts are at least 85 % alike: as many letters have to be
/// changed, added or taken away as 15 % of the longer one, or fewer.
fn alike(a: &[char], b: &[char]) -> bool {
    let most = a.len().max(b.len()) * 15 / 100;
    if a.len().abs_diff(b.len()) > most {
        return false;
    }
    // The usual table, but only the places near its diagonal: further away
    // more than `most` changes were needed already.
    let far = most + 1;
    let mut above: Vec<usize> = (0..=b.len()).map(|j| j.min(far)).collect();
    let mut row = vec![far; b.len() + 1];
    for (i, x) in a.iter().enumerate() {
        let (from, to) = ((i + 1).saturating_sub(most), (i + 1 + most).min(b.len()));
        let mut fewest = far;
        for j in from..=to {
            row[j] = match j.checked_sub(1) {
                None => i + 1,
                Some(k) => {
                    let left = if j == from { far } else { row[k] + 1 };
                    (above[k] + usize::from(*x != b[k])).min(above[j] + 1).min(left).min(far)
                }
            };
            fewest = fewest.min(row[j]);
        }
        if fewest > most {
            return false;
        }
        if let Some(next) = row.get_mut(to + 1) {
            *next = far;
        }
        std::mem::swap(&mut above, &mut row);
    }
    above[b.len()] <= most
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(algorithm: &str, m: &str, insensitive: bool) -> Label {
        Label { id: 1, owner_id: 1, kind: "tag".into(), name: "x".into(), color: String::new(), matching: m.into(), algorithm: algorithm.into(), insensitive, inbox: false, docs: 0 }
    }

    #[test]
    fn rules_find_their_documents() {
        let text = "Rechnung der Stadtwerke München\nKundennummer: 4711 (E-Mail)";
        let fits = |algorithm: &str, m: &str, insensitive: bool| Text::new(text).fits(&label(algorithm, m, insensitive));
        assert!(fits("any", "Telekom stadtwerke", true));
        assert!(!fits("any", "Telekom stadtwerke", false));
        assert!(fits("all", "rechnung \"stadtwerke münchen\"", true));
        assert!(!fits("all", "rechnung mahnung", true));
        // Whole words only, also in phrases.
        assert!(!fits("any", "stadt", true));
        assert!(!fits("any", "\"der stadt\"", true));
        assert!(fits("any", "e-mail", true));
        assert!(!fits("any", "\"nummer: 4711\"", true));
        // White space is white space.
        assert!(fits("literal", "MÜNCHEN Kundennummer:  4711", true));
        assert!(!fits("literal", "MÜNCHEN Kundennummer:  4711", false));
        assert!(fits("regex", r"kundennummer:\s*\d{4}", true));
        assert!(fits("fuzzy", "Stadtwerk Munchen", true));
        assert!(!fits("fuzzy", "Finanzamt Berlin", true));
        assert!(!fits("auto", "Rechnung", true));
        assert!(!fits("none", "Rechnung", true));
        assert!(!fits("all", "\" \"", true));
        assert_eq!(Text::new(text).starts(&label("auto", "4711 münchen rechnung nichts", true)), Some((3, 0)));
    }

    /// A phrase is found again as the expression found it that was used
    /// before, whatever stands around it.
    #[test]
    fn phrases_as_an_expression_finds_them() {
        let bits = ["a", "b", "-", " ", "ä", "é", "_", "1", "²", "€", "\u{301}", "\u{200d}"];
        let mut seed = 7u64;
        let mut some = |n: usize| {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    bits[(seed >> 33) as usize % bits.len()]
                })
                .collect::<String>()
        };
        let mut found = 0;
        for i in 0..800 {
            let (text, what) = (some(12), some(1 + i % 3));
            if what.trim().is_empty() {
                continue;
            }
            let by_expression = expression(&format!(r"(?:^|\W){}(?:$|\W)", regex::escape(&squeezed(&what))), false).unwrap().is_match(&squeezed(&text));
            assert_eq!(Text::new(&text).place(&what, false).is_some(), by_expression, "{what:?} in {text:?}");
            found += usize::from(by_expression);
        }
        assert!((20..780).contains(&found), "{found}");
    }

    #[test]
    fn alike_counts_as_the_whole_table_does() {
        let whole = |a: &[char], b: &[char]| {
            let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
            for i in 0..=a.len() {
                for j in 0..=b.len() {
                    t[i][j] = match (i, j) {
                        (0, n) | (n, 0) => n,
                        _ => (t[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1])).min(t[i - 1][j] + 1).min(t[i][j - 1] + 1),
                    };
                }
            }
            t[a.len()][b.len()] * 100 <= 15 * a.len().max(b.len())
        };
        let mut seed = 3u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let mut same = 0;
        for _ in 0..3000 {
            let a: Vec<char> = (0..next(60)).map(|_| ['a', 'b', 'c', ' '][next(4)]).collect();
            // A few changes away.
            let mut b = a.clone();
            for _ in 0..next(12) {
                let at = next(b.len() + 1);
                match next(3) {
                    0 => b.insert(at, 'x'),
                    1 if at < b.len() => drop(b.remove(at)),
                    2 if at < b.len() => b[at] = 'y',
                    _ => {}
                }
            }
            let expected = whole(&a, &b);
            assert_eq!(alike(&a, &b), expected, "{a:?} {b:?}");
            same += usize::from(expected);
        }
        assert!((300..2700).contains(&same), "{same}");
    }

    /// Thousands of labels, a long text: a moment, not hours.
    #[test]
    fn many_labels_and_a_long_text() {
        let text = "wort-a ".repeat(140_000);
        let started = Instant::now();
        let asked = Text::new(&text);
        for i in 0..6000 {
            let words = (0..60).map(|n| format!("w{i}x{n}")).collect::<Vec<_>>().join(" ");
            assert!(asked.starts(&label("auto", &words, true)).is_none());
        }
        for i in 0..6000 {
            for rule in [label("literal", &format!("wort-a wort-a {i}"), true), label("regex", &format!(r"(wort-a\s){{3,9}}{i}"), true), label("fuzzy", &format!("wort anders {i}"), true)] {
                assert!(!asked.fits(&rule));
            }
        }
        assert!(asked.is_over() && started.elapsed() < Duration::from_secs(40), "{:?}", started.elapsed());
    }
}
