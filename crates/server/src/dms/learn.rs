//! Learning the assignments of an archive from the documents someone has
//! already filed, the way Paperless-ngx does it: every label whose matching
//! is "auto" is learned from the documents that carry it, and new documents
//! get what the model finds most likely.
//!
//! The model is a nearest-centroid classifier over TF-IDF vectors of words
//! and word pairs: each label keeps the sum of the (normalized) vectors of
//! its documents, and a new document goes to the label whose centroid it is
//! most similar to (cosine similarity). That keeps the model small (sparse
//! sums, no vector per document), gives a similarity that reads as a
//! confidence, and lets the training estimate its own hit rate by taking
//! each document out of its sum once (leave-one-out).
//!
//! Correspondents and document types pick one label or none: "none" (the
//! documents without such a label, or with one that isn't learned) is a
//! class of its own, so a document that looks like nothing known stays
//! empty. Tags are decided one by one: a tag is set when the document is
//! closer to the documents with the tag than to those without it.
//!
//! Only documents that left the inbox are learned from: what is still in
//! the inbox hasn't been checked by a person, and learning from guesses
//! would only repeat them.
//!
//! An archive can hold any number of documents, labels and words. What is
//! learned from it has an end: the newest [`MAX_DOCS`] documents, the
//! beginning of each, the terms most of them share, and of each label the
//! terms that weigh most in it. Terms are numbers here, never text.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// Documents learned from at most, the newest ones.
pub const MAX_DOCS: usize = 5000;
/// Tags learned from a document at most.
pub const MAX_TAGS: usize = 50;
/// Characters looked at of a document …
const MAX_CHARS: usize = 20_000;
/// … and of all that are learned from.
const MAX_TEXT: usize = 12_000_000;
/// Largest vocabulary kept.
const MAX_VOCAB: usize = 50_000;
/// Weights kept for all labels of a kind together.
const MAX_WEIGHTS: usize = 250_000;
/// Fewest learned documents before anything is assigned.
pub const MIN_DOCS: usize = 3;
/// Fewest documents of a label before it is assigned by itself.
const MIN_LABEL_DOCS: u32 = 2;
/// Lowest similarity at which a label is assigned.
const MIN_SIM: f32 = 0.08;
/// Documents checked at most for the hit rate estimate.
const MAX_EVAL: usize = 1000;

const STOP: &[&str] = &[
    "der", "die", "das", "und", "oder", "ein", "eine", "einer", "eines", "einem", "einen", "den", "dem", "des", "ist", "sind", "war", "wird", "werden", "mit", "von",
    "vom", "zu", "zum", "zur", "im", "in", "an", "am", "auf", "aus", "bei", "für", "fur", "als", "auch", "es", "er", "sie", "wir", "ihr", "ich", "du", "nicht", "sich",
    "so", "wie", "wenn", "dass", "daß", "nach", "noch", "nur", "über", "um", "bis", "hat", "haben", "kann", "können", "sehr", "ihre", "ihren", "ihrem", "ihrer",
    "unser", "unsere", "dieser", "diese", "dieses", "the", "and", "or", "of", "to", "a", "an", "is", "are", "was", "be", "for", "on", "at", "by", "with", "from",
    "this", "that", "it", "as", "your", "you", "we", "our", "not", "if", "de", "la", "le", "et", "les", "des",
];

/// Goes through the words in the first `chars` characters of a text, lower
/// case: runs of letters and digits, without common short words and without
/// short numbers (dates and amounts change from letter to letter; customer
/// and contract numbers stay).
fn each_word(text: &str, chars: usize, mut take: impl FnMut(&str)) {
    let mut word = String::new();
    // A blank at the end closes the last word.
    for c in text.chars().take(chars).chain([' ']) {
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        } else if !word.is_empty() {
            if (2..=40).contains(&word.chars().count()) && !(is_number(&word) && word.len() < 5) && !STOP.contains(&word.as_str()) {
                take(&word);
            }
            word.clear();
        }
    }
}

fn is_number(word: &str) -> bool {
    word.bytes().all(|b| b.is_ascii_digit())
}

/// The words in the first `chars` characters of a text (see [`each_word`]).
pub fn words(text: &str, chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    each_word(text, chars, |w| out.push(w.to_string()));
    out
}

/// Some text as a number (FNV-1a), going on from the text before it.
fn number(before: u64, text: &str) -> u64 {
    text.bytes().fold(before, |n, b| (n ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The terms of a text, each as often as it occurs, in order: words and
/// pairs of neighbouring words ("stadtwerke münchen").
pub fn terms(text: &str, chars: usize) -> Vec<u64> {
    let mut out = Vec::new();
    // The word before, when a pair can begin with it.
    let mut before = None;
    each_word(text, chars, |w| {
        let n = number(0xcbf2_9ce4_8422_2325, w);
        out.push(n);
        let pairs = !is_number(w);
        out.extend(before.filter(|_| pairs).map(|b| number(b, w)));
        before = pairs.then(|| number(n, " "));
    });
    out.sort_unstable();
    out
}

/// Each term with how often it occurs.
fn counted(terms: &[u64]) -> impl Iterator<Item = (u64, usize)> {
    terms.chunk_by(|a, b| a == b).map(|same| (same[0], same.len()))
}

/// How many characters of each document are looked at, of so many.
pub fn chars_of_each(docs: usize) -> usize {
    (MAX_TEXT / docs.max(1)).min(MAX_CHARS)
}

/// One document to learn from: its terms and its labels.
pub struct Sample {
    pub terms: Vec<u64>,
    pub correspondent: i64,
    pub doc_type: i64,
    pub tags: Vec<i64>,
}

/// The labels that are learned.
#[derive(Default)]
pub struct Auto {
    pub correspondents: HashSet<i64>,
    pub types: HashSet<i64>,
    pub tags: HashSet<i64>,
}

/// Lists of numbers as text (Base64 of their bytes): a model has a million.
mod packed {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub trait Number: Copy {
        const SIZE: usize;
        fn put(self, out: &mut Vec<u8>);
        fn from(bytes: &[u8]) -> Self;
    }

    macro_rules! numbers {
        ($($t:ty),*) => {$(
            impl Number for $t {
                const SIZE: usize = size_of::<$t>();
                fn put(self, out: &mut Vec<u8>) {
                    out.extend(self.to_le_bytes());
                }
                fn from(bytes: &[u8]) -> $t {
                    let mut b = [0; size_of::<$t>()];
                    b.copy_from_slice(bytes);
                    <$t>::from_le_bytes(b)
                }
            }
        )*};
    }
    numbers!(u32, u64, f32);

    pub fn serialize<N: Number, S: Serializer>(list: &[N], s: S) -> Result<S::Ok, S::Error> {
        let mut bytes = Vec::with_capacity(list.len() * N::SIZE);
        for n in list {
            n.put(&mut bytes);
        }
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, N: Number, D: Deserializer<'de>>(d: D) -> Result<Vec<N>, D::Error> {
        let text = std::borrow::Cow::<str>::deserialize(d)?;
        let bytes = STANDARD.decode(text.as_bytes()).map_err(D::Error::custom)?;
        Ok(bytes.chunks_exact(N::SIZE).map(N::from).collect())
    }
}

/// A document's terms (their places in the vocabulary, in order) with what
/// each weighs; of length 1.
type Vector = Vec<(u32, f32)>;

/// The sum of documents' vectors, with a weight for every term.
#[derive(Serialize, Deserialize, Debug, Default)]
struct Sum {
    #[serde(with = "packed")]
    weights: Vec<f32>,
    /// Its squared length.
    n2: f32,
}

impl Sum {
    fn of<'a>(vectors: impl Iterator<Item = &'a Vector>, terms: usize) -> Sum {
        let mut weights = vec![0.0f32; terms];
        for (i, w) in vectors.flatten() {
            weights[*i as usize] += w;
        }
        Sum { n2: weights.iter().map(|w| w * w).sum(), weights }
    }

    fn times(&self, x: &Vector) -> f32 {
        x.iter().map(|(i, w)| w * self.weights.get(*i as usize).unwrap_or(&0.0)).sum()
    }
}

/// What is learned for one label: how many documents carry it, and the sum
/// of their vectors.
#[derive(Serialize, Deserialize, Debug, Default)]
struct Class {
    id: i64,
    docs: u32,
    /// The squared length of the sum, and the sum times that of all
    /// documents: both with every term.
    n2: f32,
    with_total: f32,
    /// The terms that weigh most in it, in order, and their weights.
    #[serde(with = "packed")]
    terms: Vec<u32>,
    #[serde(with = "packed")]
    weights: Vec<f32>,
}

/// A document to compare: its vector, and the same with a weight for every
/// term (0 for those it doesn't have).
struct Asked<'a> {
    x: &'a Vector,
    wide: &'a [f32],
}

impl Class {
    fn times(&self, x: &Asked) -> f32 {
        self.terms.iter().zip(&self.weights).map(|(i, w)| w * x.wide.get(*i as usize).unwrap_or(&0.0)).sum()
    }

    /// What the document itself adds to [`Class::times`] when it is one of
    /// the label's (1 when all its terms are kept).
    fn own(&self, x: &Asked) -> f32 {
        self.terms.iter().filter_map(|i| x.wide.get(*i as usize)).map(|w| w * w).sum()
    }
}

/// What is learned for these labels, each with its documents (by their place
/// among the vectors).
fn classes(mut labels: Vec<(i64, Vec<u32>)>, vectors: &[Vector], total: &Sum) -> Vec<Class> {
    // The smaller ones first: the room they don't need is for the others.
    labels.sort_unstable_by_key(|(id, docs)| (docs.len(), *id));
    let (mut room, mut left) = (MAX_WEIGHTS, labels.len());
    let mut sum = vec![0.0f32; total.weights.len()];
    let mut out = Vec::with_capacity(labels.len());
    for (id, docs) in labels {
        let mut terms: Vec<u32> = Vec::new();
        for (i, w) in docs.iter().flat_map(|d| &vectors[*d as usize]) {
            let s = &mut sum[*i as usize];
            // Weights are never 0, so this one is new.
            if *s == 0.0 {
                terms.push(*i);
            }
            *s += w;
        }
        let n2 = terms.iter().map(|i| sum[*i as usize].powi(2)).sum();
        let with_total = terms.iter().map(|i| sum[*i as usize] * total.weights[*i as usize]).sum();
        let share = room / left;
        if terms.len() > share {
            terms.select_nth_unstable_by(share, |a, b| sum[*b as usize].total_cmp(&sum[*a as usize]).then(a.cmp(b)));
            for i in terms.drain(share..) {
                sum[i as usize] = 0.0;
            }
        }
        terms.sort_unstable();
        let weights = terms.iter().map(|i| std::mem::take(&mut sum[*i as usize])).collect();
        room -= terms.len();
        left -= 1;
        out.push(Class { id, docs: docs.len() as u32, n2, with_total, terms, weights });
    }
    out.sort_unstable_by_key(|c| c.id);
    out
}

/// A label the model picked, with how similar the document is to it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    pub id: i64,
    pub score: f32,
}

#[derive(Debug, Clone, Default)]
pub struct Prediction {
    pub correspondent: Option<Pick>,
    pub doc_type: Option<Pick>,
    pub tags: Vec<Pick>,
}

/// The cosine similarity to a sum, by the product with it and its squared
/// length.
fn similarity(product: f32, n2: f32) -> f32 {
    if n2 <= 1e-12 { 0.0 } else { product / n2.sqrt() }
}

/// Labels of which a document has one or none.
#[derive(Serialize, Deserialize, Debug, Default)]
struct Single {
    classes: Vec<Class>,
    /// The documents with none of them.
    none: Sum,
    none_docs: u32,
}

impl Single {
    fn learn(label_of: impl Fn(usize) -> i64, learned: &HashSet<i64>, vectors: &[Vector], total: &Sum) -> Single {
        let mut labels: HashMap<i64, Vec<u32>> = HashMap::new();
        let mut none = Vec::new();
        for (i, v) in vectors.iter().enumerate() {
            let id = label_of(i);
            if learned.contains(&id) { labels.entry(id).or_default().push(i as u32) } else { none.push(v) }
        }
        let none_docs = none.len() as u32;
        Single { classes: classes(labels.into_iter().collect(), vectors, total), none: Sum::of(none.into_iter(), total.weights.len()), none_docs }
    }

    /// The label among them, or `None`.
    fn known(&self, id: i64) -> Option<i64> {
        self.classes.binary_search_by_key(&id, |c| c.id).ok().map(|_| id)
    }

    /// The label that fits a document best, or none. `own`: it is one of
    /// those learned from, with this label, and is left out of the sums.
    fn pick(&self, x: &Asked, own: Option<Option<i64>>) -> Option<Pick> {
        // Taking a vector x of length 1 out of a sum S:
        // x·(S−x) = x·S − 1, |S−x|² = |S|² − 2 x·S + 1.
        let mut best: Option<Pick> = None;
        for c in &self.classes {
            let mine = own == Some(Some(c.id));
            if c.docs - u32::from(mine) < MIN_LABEL_DOCS {
                continue;
            }
            let product = c.times(x);
            let score = if mine { similarity(product - c.own(x), c.n2 - 2.0 * product + 1.0) } else { similarity(product, c.n2) };
            if best.is_none_or(|b| score > b.score) {
                best = Some(Pick { id: c.id, score });
            }
        }
        // Compared with the documents that have none of these labels.
        let mine = own == Some(None);
        let none = if self.none_docs > u32::from(mine) {
            let product = self.none.times(x.x);
            if mine { similarity(product - 1.0, self.none.n2 - 2.0 * product + 1.0) } else { similarity(product, self.none.n2) }
        } else {
            0.0
        };
        best.filter(|b| b.score >= MIN_SIM && b.score > none)
    }
}

/// How well one kind of label is learned, for the app.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Rate {
    pub labels: usize,
    /// Hit rate measured in training (leave-one-out), 0..1; `None` when
    /// there was too little to measure.
    pub accuracy: Option<f32>,
    pub checked: u32,
}

/// What the app shows of a model.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Info {
    pub vocabulary: usize,
    pub correspondent: Rate,
    pub doc_type: Rate,
    pub tags: Rate,
}

/// Counts how often the model was right.
#[derive(Default)]
struct Checked {
    hits: u32,
    all: u32,
}

impl Checked {
    fn count(&mut self, hit: bool) {
        self.all += 1;
        self.hits += u32::from(hit);
    }

    fn rate(&self, labels: usize) -> Rate {
        Rate { labels, accuracy: (self.all >= 3).then_some(self.hits as f32 / self.all as f32), checked: self.all }
    }
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Model {
    /// How many documents were learned from, and how much of each.
    pub docs: u32,
    chars: usize,
    /// The terms it goes by, in order, and what each is worth: more when
    /// few documents have it.
    #[serde(with = "packed")]
    vocab: Vec<u64>,
    #[serde(with = "packed")]
    worth: Vec<f32>,
    /// All documents.
    total: Sum,
    correspondent: Single,
    doc_type: Single,
    tags: Vec<Class>,
}

impl Model {
    /// A document's vector: (1 + ln tf) · idf over the vocabulary, of length 1.
    fn vector(&self, terms: &[u64]) -> Vector {
        let mut v = Vector::new();
        let mut from = 0;
        for (term, n) in counted(terms) {
            // Both are in order.
            match self.vocab[from..].binary_search(&term) {
                Ok(at) => {
                    from += at + 1;
                    v.push((from as u32 - 1, (1.0 + (n as f32).ln()) * self.worth.get(from - 1).unwrap_or(&0.0)));
                }
                Err(at) => from += at,
            }
        }
        let len = v.iter().map(|(_, w)| w * w).sum::<f32>().sqrt();
        if len > 0.0 {
            v.iter_mut().for_each(|(_, w)| *w /= len);
        }
        v
    }

    /// Learn from documents, of which so many characters were looked at.
    /// `None` when there are too few.
    pub fn train(mut samples: Vec<Sample>, chars: usize, auto: &Auto) -> Option<(Model, Info)> {
        let n = samples.len();
        if n < MIN_DOCS {
            return None;
        }
        // In how many documents each term occurs. Terms of a single document
        // say nothing about the others; terms in nearly every document don't
        // tell them apart.
        let mut every = Vec::with_capacity(samples.iter().map(|s| s.terms.len()).sum());
        for s in &samples {
            every.extend(counted(&s.terms).map(|(term, _)| term));
        }
        every.sort_unstable();
        let (least, most) = (if n >= 10 { 2 } else { 1 }, if n >= 20 { n * 9 / 10 } else { n });
        let mut kept: Vec<(u64, usize)> = counted(&every).filter(|(_, docs)| (least..=most).contains(docs)).collect();
        drop(every);
        if kept.len() > MAX_VOCAB {
            kept.select_nth_unstable_by_key(MAX_VOCAB, |(term, docs)| (std::cmp::Reverse(*docs), *term));
            kept.truncate(MAX_VOCAB);
            kept.sort_unstable();
        }
        let mut m = Model {
            docs: n as u32,
            chars,
            vocab: kept.iter().map(|(term, _)| *term).collect(),
            worth: kept.iter().map(|(_, docs)| ((1.0 + n as f32) / (1.0 + *docs as f32)).ln() + 1.0).collect(),
            ..Default::default()
        };
        let vectors: Vec<Vector> = samples.iter_mut().map(|s| m.vector(&std::mem::take(&mut s.terms))).collect();
        m.total = Sum::of(vectors.iter(), m.vocab.len());
        m.correspondent = Single::learn(|i| samples[i].correspondent, &auto.correspondents, &vectors, &m.total);
        m.doc_type = Single::learn(|i| samples[i].doc_type, &auto.types, &vectors, &m.total);
        let mut tagged: HashMap<i64, Vec<u32>> = HashMap::new();
        for (i, s) in samples.iter_mut().enumerate() {
            s.tags.retain(|t| auto.tags.contains(t));
            for t in &s.tags {
                tagged.entry(*t).or_default().push(i as u32);
            }
        }
        m.tags = classes(tagged.into_iter().collect(), &vectors, &m.total);
        let info = m.evaluate(&samples, &vectors);
        Some((m, info))
    }

    /// Estimate the hit rate: each document (up to `MAX_EVAL`) is taken out
    /// of the sums once and classified by the rest.
    fn evaluate(&self, samples: &[Sample], vectors: &[Vector]) -> Info {
        let (mut correspondent, mut doc_type, mut tags) = (Checked::default(), Checked::default(), Checked::default());
        let mut wide = vec![0.0; self.vocab.len()];
        for (s, x) in samples.iter().zip(vectors).step_by(samples.len().div_ceil(MAX_EVAL)) {
            x.iter().for_each(|(i, w)| wide[*i as usize] = *w);
            let asked = Asked { x, wide: &wide };
            for (group, label, checked) in [(&self.correspondent, s.correspondent, &mut correspondent), (&self.doc_type, s.doc_type, &mut doc_type)] {
                let own = group.known(label);
                if group.classes.len() > 1 || own.is_some() {
                    checked.count(group.pick(&asked, Some(own)).map(|p| p.id) == own);
                }
            }
            let with_total = self.total.times(x);
            for c in self.tags.iter().filter(|c| c.docs > MIN_LABEL_DOCS) {
                let has = s.tags.contains(&c.id);
                tags.count(self.tag(c, &asked, with_total, Some(has)).is_some() == has);
            }
            x.iter().for_each(|(i, _)| wide[*i as usize] = 0.0);
        }
        Info {
            vocabulary: self.vocab.len(),
            correspondent: correspondent.rate(self.correspondent.classes.len()),
            doc_type: doc_type.rate(self.doc_type.classes.len()),
            tags: tags.rate(self.tags.len()),
        }
    }

    /// Whether a tag fits: the document is closer to the documents with it
    /// than to the rest. `with_total`: the document times all of them.
    /// `own`: it is one of those learned from, with or without the tag, and
    /// is left out of the sums.
    fn tag(&self, c: &Class, x: &Asked, with_total: f32, own: Option<bool>) -> Option<Pick> {
        let (part, has) = (own.is_some(), own == Some(true));
        let docs = c.docs - u32::from(has);
        if docs < MIN_LABEL_DOCS {
            return None;
        }
        let rest_docs = (self.docs - u32::from(part)).saturating_sub(docs);
        let product = c.times(x);
        let (o, e) = (f32::from(u8::from(has)), f32::from(u8::from(part)));
        // S' = S − o·x, T' = T − e·x (x has length 1).
        let xs = product - if has { c.own(x) } else { 0.0 };
        let s2 = c.n2 - 2.0 * o * product + o;
        let xt = with_total - e;
        let t2 = self.total.n2 - 2.0 * e * with_total + e;
        let st = c.with_total - e * product - o * with_total + o * e;
        // The rest: R = T' − S'.
        let score = similarity(xs, s2);
        let rest = if rest_docs > 0 { similarity(xt - xs, t2 - 2.0 * st + s2) } else { 0.0 };
        (score >= MIN_SIM && score > rest).then_some(Pick { id: c.id, score })
    }

    /// What the model assigns to a text.
    pub fn predict(&self, text: &str) -> Prediction {
        let x = self.vector(&terms(text, self.chars));
        if (self.docs as usize) < MIN_DOCS || x.is_empty() {
            return Prediction::default();
        }
        let mut wide = vec![0.0; self.vocab.len()];
        x.iter().for_each(|(i, w)| wide[*i as usize] = *w);
        let asked = Asked { x: &x, wide: &wide };
        let with_total = self.total.times(&x);
        Prediction {
            correspondent: self.correspondent.pick(&asked, None),
            doc_type: self.doc_type.pick(&asked, None),
            tags: self.tags.iter().filter_map(|c| self.tag(c, &asked, with_total, None)).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made-up words, always the same.
    fn some_words(seed: &mut u64, n: usize, of: u64) -> String {
        (0..n).fold(String::new(), |mut s, _| {
            *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            s.push_str(&format!("wort{} ", (*seed >> 33) % of));
            s
        })
    }

    /// An archive with as many labels as it can have: it is learned in
    /// moments, in a model of a few megabytes, and still tells them apart.
    #[test]
    fn a_huge_archive() {
        let mut seed = 1;
        let chars = chars_of_each(MAX_DOCS);
        let samples: Vec<Sample> = (0..1200)
            .map(|i| {
                let text = format!("absender{} firma{} {}", i % 200, i % 200, some_words(&mut seed, 200, 20_000));
                Sample { terms: terms(&text, chars), correspondent: 1 + i % 200, doc_type: 1000 + i, tags: (0..50).map(|t| 5000 + (i * 31 + t * 7) % 2000).collect() }
            })
            .collect();
        let auto = Auto { correspondents: (1..=200).collect(), types: (1000..3000).collect(), tags: (5000..7000).collect() };
        let started = std::time::Instant::now();
        let (m, info) = Model::train(samples, chars, &auto).unwrap();
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
        assert_eq!((info.correspondent.labels, info.correspondent.checked, info.tags.labels), (200, 600, 2000));
        let kept = |c: &[Class]| c.iter().map(|c| c.terms.len()).sum::<usize>();
        assert!(m.vocab.len() <= MAX_VOCAB && kept(&m.correspondent.classes) <= MAX_WEIGHTS && kept(&m.tags) <= MAX_WEIGHTS);
        let stored = serde_json::to_string(&m).unwrap();
        assert!(stored.len() < 10 << 20, "{}", stored.len());
        let back: Model = serde_json::from_str(&stored).unwrap();
        let p = back.predict(&format!("absender7 firma7 {}", some_words(&mut seed, 5, 40_000)));
        assert_eq!(p.correspondent.map(|p| p.id), Some(8));
    }

    /// Only the terms that weigh most are kept of a label, and what they
    /// leave to be desired doesn't count against it.
    #[test]
    fn labels_share_the_room() {
        let vectors: Vec<Vector> = vec![vec![(0, 0.6), (1, 0.8)], vec![(1, 1.0)], vec![(0, 0.8), (2, 0.6)]];
        let total = Sum::of(vectors.iter(), 3);
        let c = classes(vec![(9, vec![0, 1]), (4, vec![2])], &vectors, &total);
        assert_eq!(c.iter().map(|c| (c.id, c.docs, c.terms.clone())).collect::<Vec<_>>(), [(4, 1, vec![0, 2]), (9, 2, vec![0, 1])]);
        assert!((c[1].n2 - (0.36 + 1.8 * 1.8)).abs() < 1e-5 && (c[1].with_total - (0.6 * 1.4 + 1.8 * 1.8)).abs() < 1e-5);
    }
}
