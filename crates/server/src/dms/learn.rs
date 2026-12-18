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

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Text read per document.
const MAX_CHARS: usize = 100_000;
/// Largest vocabulary kept.
const MAX_VOCAB: usize = 50_000;
/// Fewest learned documents before anything is assigned.
pub const MIN_DOCS: usize = 3;
/// Fewest documents of a label before it is assigned by itself.
pub const MIN_LABEL_DOCS: usize = 2;
/// Lowest similarity at which a label is assigned.
const MIN_SIM: f32 = 0.08;
/// Documents checked at most for the hit rate estimate.
const MAX_EVAL: usize = 1500;

const STOP: &[&str] = &[
    "der", "die", "das", "und", "oder", "ein", "eine", "einer", "eines", "einem", "einen", "den", "dem", "des", "ist", "sind", "war", "wird", "werden", "mit", "von",
    "vom", "zu", "zum", "zur", "im", "in", "an", "am", "auf", "aus", "bei", "für", "fur", "als", "auch", "es", "er", "sie", "wir", "ihr", "ich", "du", "nicht", "sich",
    "so", "wie", "wenn", "dass", "daß", "nach", "noch", "nur", "über", "um", "bis", "hat", "haben", "kann", "können", "sehr", "ihre", "ihren", "ihrem", "ihrer",
    "unser", "unsere", "dieser", "diese", "dieses", "the", "and", "or", "of", "to", "a", "an", "is", "are", "was", "be", "for", "on", "at", "by", "with", "from",
    "this", "that", "it", "as", "your", "you", "we", "our", "not", "if", "de", "la", "le", "et", "les", "des",
];

/// The words of a text, lower case: runs of letters and digits, without
/// common short words and without short numbers (dates and amounts change
/// from letter to letter; customer and contract numbers stay).
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let take = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            let n = w.chars().count();
            let digits = w.chars().all(|c| c.is_ascii_digit());
            if (2..=40).contains(&n) && !(digits && n < 5) && !STOP.contains(&w.as_str()) {
                out.push(std::mem::take(w));
            } else {
                w.clear();
            }
        }
    };
    for c in text.chars().take(MAX_CHARS) {
        if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
        } else {
            take(&mut cur, &mut out);
        }
    }
    take(&mut cur, &mut out);
    out
}

/// The terms of a text with how often each occurs: words and pairs of
/// neighbouring words ("stadtwerke münchen").
pub fn terms(text: &str) -> HashMap<String, u32> {
    let w = words(text);
    let mut m: HashMap<String, u32> = HashMap::new();
    for (i, x) in w.iter().enumerate() {
        *m.entry(x.clone()).or_default() += 1;
        if let Some(y) = w.get(i + 1)
            && !x.chars().all(|c| c.is_ascii_digit())
            && !y.chars().all(|c| c.is_ascii_digit())
        {
            *m.entry(format!("{x} {y}")).or_default() += 1;
        }
    }
    m
}

/// One document to learn from: its text and its labels.
pub struct Sample {
    pub text: String,
    pub correspondent: i64,
    pub doc_type: i64,
    pub tags: Vec<i64>,
}

/// What is learned for one label: how many documents carry it and the sum
/// of their vectors (vocabulary index, weight).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Class {
    pub id: i64,
    pub docs: u32,
    pub sum: Vec<(u32, f32)>,
}

/// One kind of label (correspondent, type or tags).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Group {
    pub classes: Vec<Class>,
    /// Hit rate measured in training (leave-one-out), 0..1; -1 when there
    /// was too little to measure.
    pub accuracy: f32,
    pub checked: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Model {
    pub vocab: Vec<String>,
    pub idf: Vec<f32>,
    /// Sum of all document vectors.
    pub total: Vec<f32>,
    pub docs: u32,
    pub correspondent: Group,
    pub doc_type: Group,
    pub tags: Group,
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

type Vector = Vec<(u32, f32)>;

fn dot_dense(v: &Vector, d: &[f32]) -> f32 {
    v.iter().map(|(i, x)| x * d.get(*i as usize).copied().unwrap_or(0.0)).sum()
}

/// Dot product of two sparse vectors sorted by index.
fn dot_sparse(a: &Vector, b: &Vector) -> f32 {
    let (mut i, mut j, mut s) = (0, 0, 0.0);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                s += a[i].1 * b[j].1;
                i += 1;
                j += 1;
            }
        }
    }
    s
}

fn norm2_sparse(v: &Vector) -> f32 {
    v.iter().map(|(_, x)| x * x).sum()
}

fn norm2(d: &[f32]) -> f32 {
    d.iter().map(|x| x * x).sum()
}

fn cos(dot: f32, n2: f32) -> f32 {
    if n2 <= 1e-12 { 0.0 } else { dot / n2.sqrt() }
}

impl Model {
    /// A document's vector: (1 + ln tf) · idf over the vocabulary, of length 1.
    pub fn vector(&self, text: &str, index: &HashMap<&str, u32>) -> Vector {
        let mut v: Vector = terms(text)
            .into_iter()
            .filter_map(|(t, n)| index.get(t.as_str()).map(|&i| (i, (1.0 + (n as f32).ln()) * self.idf[i as usize])))
            .collect();
        let len = v.iter().map(|(_, x)| x * x).sum::<f32>().sqrt();
        if len > 0.0 {
            for (_, x) in v.iter_mut() {
                *x /= len;
            }
        }
        v.sort_unstable_by_key(|(i, _)| *i);
        v
    }

    pub fn index(&self) -> HashMap<&str, u32> {
        self.vocab.iter().enumerate().map(|(i, t)| (t.as_str(), i as u32)).collect()
    }

    /// Learn from documents. `None` when there are too few.
    pub fn train(samples: &[Sample], auto_correspondents: &[i64], auto_types: &[i64], auto_tags: &[i64]) -> Option<Model> {
        if samples.len() < MIN_DOCS {
            return None;
        }
        let n = samples.len();
        let doc_terms: Vec<HashMap<String, u32>> = samples.iter().map(|s| terms(&s.text)).collect();
        let mut df: HashMap<&str, u32> = HashMap::new();
        for t in &doc_terms {
            for k in t.keys() {
                *df.entry(k.as_str()).or_default() += 1;
            }
        }
        // Terms of a single document say nothing about the others; terms in
        // nearly every document don't tell them apart.
        let min_df = if n >= 10 { 2 } else { 1 };
        let max_df = if n >= 20 { (n as f32 * 0.9) as u32 } else { u32::MAX };
        let mut kept: Vec<(&str, u32)> = df.into_iter().filter(|(_, d)| *d >= min_df && *d <= max_df).collect();
        kept.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        kept.truncate(MAX_VOCAB);
        kept.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut m = Model {
            vocab: kept.iter().map(|(t, _)| t.to_string()).collect(),
            idf: kept.iter().map(|(_, d)| ((1.0 + n as f32) / (1.0 + *d as f32)).ln() + 1.0).collect(),
            docs: n as u32,
            ..Default::default()
        };
        let index = m.index();
        let vecs: Vec<Vector> = samples.iter().map(|s| m.vector(&s.text, &index)).collect();
        drop(index);
        let v = m.vocab.len();
        let mut total = vec![0.0f32; v];
        for x in &vecs {
            for (i, w) in x {
                total[*i as usize] += w;
            }
        }
        let group = |of: &dyn Fn(&Sample) -> Vec<i64>, auto: &[i64]| -> Group {
            let mut sums: HashMap<i64, (u32, HashMap<u32, f32>)> = HashMap::new();
            for (s, x) in samples.iter().zip(&vecs) {
                for id in of(s) {
                    if !auto.contains(&id) {
                        continue;
                    }
                    let e = sums.entry(id).or_default();
                    e.0 += 1;
                    for (i, w) in x {
                        *e.1.entry(*i).or_default() += w;
                    }
                }
            }
            let mut classes: Vec<Class> = sums
                .into_iter()
                .map(|(id, (docs, d))| {
                    let mut sum: Vector = d.into_iter().collect();
                    sum.sort_unstable_by_key(|(i, _)| *i);
                    Class { id, docs, sum }
                })
                .collect();
            classes.sort_by_key(|c| c.id);
            Group { classes, accuracy: -1.0, checked: 0 }
        };
        m.correspondent = group(&|s| vec![s.correspondent], auto_correspondents);
        m.doc_type = group(&|s| vec![s.doc_type], auto_types);
        m.tags = group(&|s| s.tags.clone(), auto_tags);
        m.total = total;
        m.evaluate(samples, &vecs);
        Some(m)
    }

    /// Estimate the hit rate: each document (up to `MAX_EVAL`) is taken out
    /// of the sums once and classified by the rest.
    fn evaluate(&mut self, samples: &[Sample], vecs: &[Vector]) {
        let step = (samples.len() / MAX_EVAL).max(1);
        let picked: Vec<usize> = (0..samples.len()).step_by(step).collect();
        let c = Dense::new(self);
        let (mut hit_c, mut n_c, mut hit_t, mut n_t, mut hit_g, mut n_g) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
        for &k in &picked {
            let s = &samples[k];
            let x = &vecs[k];
            let corr = self.correspondent.classes.iter().any(|c| c.id == s.correspondent).then_some(s.correspondent);
            if self.correspondent.classes.len() > 1 || corr.is_some() {
                let p = c.single(&c.corr, x, true, corr);
                n_c += 1;
                hit_c += (p.map(|p| p.id) == corr) as u32;
            }
            let ty = self.doc_type.classes.iter().any(|c| c.id == s.doc_type).then_some(s.doc_type);
            if self.doc_type.classes.len() > 1 || ty.is_some() {
                let p = c.single(&c.ty, x, true, ty);
                n_t += 1;
                hit_t += (p.map(|p| p.id) == ty) as u32;
            }
            for (j, class) in self.tags.classes.iter().enumerate() {
                if (class.docs as usize) < MIN_LABEL_DOCS + 1 {
                    continue;
                }
                let has = s.tags.contains(&class.id);
                let got = c.tag(j, x, true, has).is_some();
                n_g += 1;
                hit_g += (got == has) as u32;
            }
        }
        let rate = |h: u32, n: u32| if n >= 3 { h as f32 / n as f32 } else { -1.0 };
        (self.correspondent.accuracy, self.correspondent.checked) = (rate(hit_c, n_c), n_c);
        (self.doc_type.accuracy, self.doc_type.checked) = (rate(hit_t, n_t), n_t);
        (self.tags.accuracy, self.tags.checked) = (rate(hit_g, n_g), n_g);
    }

    /// What the model assigns to a text.
    pub fn predict(&self, text: &str) -> Prediction {
        if (self.docs as usize) < MIN_DOCS {
            return Prediction::default();
        }
        let index = self.index();
        let x = self.vector(text, &index);
        if x.is_empty() {
            return Prediction::default();
        }
        let c = Dense::new(self);
        let tags = self.tags.classes.iter().enumerate().filter_map(|(j, _)| c.tag(j, &x, false, false)).collect();
        Prediction { correspondent: c.single(&c.corr, &x, false, None), doc_type: c.single(&c.ty, &x, false, None), tags }
    }
}

/// The sums laid out for fast scoring: each class as a dense vector with
/// its squared length; "none" and "without the tag" are the total minus
/// the class sums.
struct Dense<'a> {
    model: &'a Model,
    total: &'a [f32],
    total_n2: f32,
    corr: Single<'a>,
    ty: Single<'a>,
    tags: Vec<(f32, f32)>,
}

struct Single<'a> {
    classes: Vec<(i64, u32, &'a Vector, f32)>,
    none: Vec<f32>,
    none_n2: f32,
    none_docs: u32,
}

impl<'a> Single<'a> {
    fn new(g: &'a Group, total: &[f32], docs: u32) -> Single<'a> {
        let mut none = total.to_vec();
        let mut classes = Vec::new();
        let mut in_classes = 0;
        for c in &g.classes {
            for (i, x) in &c.sum {
                none[*i as usize] -= x;
            }
            in_classes += c.docs;
            classes.push((c.id, c.docs, &c.sum, norm2_sparse(&c.sum)));
        }
        let none_n2 = norm2(&none);
        Single { classes, none, none_n2, none_docs: docs.saturating_sub(in_classes) }
    }
}

impl<'a> Dense<'a> {
    fn new(m: &'a Model) -> Dense<'a> {
        let tags = m.tags.classes.iter().map(|c| (norm2_sparse(&c.sum), dot_dense(&c.sum, &m.total))).collect();
        Dense { model: m, total: &m.total, total_n2: norm2(&m.total), corr: Single::new(&m.correspondent, &m.total, m.docs), ty: Single::new(&m.doc_type, &m.total, m.docs), tags }
    }

    /// One label of a group, or none. With `eval` the document is part of
    /// the sums (under `own`, or under none) and is left out of them.
    fn single(&self, s: &Single, x: &Vector, eval: bool, own: Option<i64>) -> Option<Pick> {
        // Taking a unit vector x out of a sum S: x·(S−x) = x·S − 1,
        // |S−x|² = |S|² − 2 x·S + 1.
        let leave_out = |dot: f32, n2: f32, mine: bool| if mine { (dot - 1.0, n2 - 2.0 * dot + 1.0) } else { (dot, n2) };
        let mut best: Option<Pick> = None;
        for (id, docs, d, n2) in &s.classes {
            let mine = eval && own == Some(*id);
            if ((docs - mine as u32) as usize) < MIN_LABEL_DOCS {
                continue;
            }
            let (dot, n2) = leave_out(dot_sparse(x, d), *n2, mine);
            let sim = cos(dot, n2);
            if best.is_none_or(|b| sim > b.score) {
                best = Some(Pick { id: *id, score: sim });
            }
        }
        // Compared with the documents that have none of these labels.
        let own_none = eval && own.is_none();
        let none_sim = if s.none_docs > own_none as u32 {
            let (dot, n2) = leave_out(dot_dense(x, &s.none), s.none_n2, own_none);
            cos(dot, n2)
        } else {
            0.0
        };
        best.filter(|b| b.score >= MIN_SIM && b.score > none_sim)
    }

    /// Whether tag `j` fits: the document is closer to the documents with
    /// it than to the rest. With `eval` the document is part of the total
    /// (and of the tag's sum when `own`) and is left out.
    fn tag(&self, j: usize, x: &Vector, eval: bool, own: bool) -> Option<Pick> {
        let class = &self.model.tags.classes[j];
        let own = eval && own;
        let (o, e) = (own as u32 as f32, eval as u32 as f32);
        let docs = class.docs - own as u32;
        let rest_docs = self.model.docs - eval as u32 - docs;
        if (docs as usize) < MIN_LABEL_DOCS {
            return None;
        }
        let (n2, dot_total) = &self.tags[j];
        let dx = dot_sparse(x, &class.sum);
        let tx = dot_dense(x, self.total);
        // S' = S − o·x, T' = T − e·x (x has length 1).
        let xs = dx - o;
        let s2 = n2 - 2.0 * o * dx + o;
        let xt = tx - e;
        let t2 = self.total_n2 - 2.0 * e * tx + e;
        let st = dot_total - e * dx - o * tx + o * e;
        // The rest: R = T' − S'.
        let xr = xt - xs;
        let r2 = t2 - 2.0 * st + s2;
        let sim_in = cos(xs, s2);
        let sim_rest = if rest_docs > 0 { cos(xr, r2) } else { 0.0 };
        (sim_in >= MIN_SIM && sim_in > sim_rest).then_some(Pick { id: class.id, score: sim_in })
    }
}
