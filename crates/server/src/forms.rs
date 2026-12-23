//! Forms and surveys: questions someone puts together, answered through a
//! link by people of the organisation or by anyone, with the answers kept
//! for the form's owner.
//!
//! A form is its title and a JSON spec: a description, the questions
//! (`id`, kind `k` — `text`, `long`, `choice`, `multi`, `rating`, `number`,
//! `date` — the question `q`, `req` for required ones and the options
//! `opts` of choices; `likert` has statements `rows` rated on the scale
//! `opts`, `ranking` puts `opts` in order, `file` takes an upload of at most
//! `max` MB, and `section` starts a new page with a title `q` and text
//! `help`; `rating` has `max` stars (3–10, default 5); `scale` is a row of
//! numbers from 0 to `max` (1–10, default 10) with labels `lo` and `hi` at
//! its ends; a choice shown as a drop-down list has `drop`; `other` lets
//! choices and multiple choices take a text of one's own) and settings (`who`: `anyone` or `org`; `once`: one
//! answer per signed-in person; `open`; `closes`, a time after which no
//! more answers are taken; `notify`: a bell notice for each answer;
//! `thanks`: the text shown after sending; `color`: an accent `#rrggbb`). Answers are kept as JSON by
//! question id, with the person who answered when they were signed in.
//!
//! Branching: a choice question may send people on to a later section (or
//! to the end) by their answer (`go`: option → section id or `end`); a
//! section may name where to go after it (`next`). Only forward jumps are
//! kept, so every path ends. Questions off a person's path are neither
//! required nor kept.

use std::collections::HashMap;

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

pub const MAX_FORMS: i64 = 500;
pub const MAX_QUESTIONS: usize = 100;
pub const MAX_RESPONSES: i64 = 20_000;
const MAX_SPEC: usize = 200 * 1024;
const MAX_ANSWER: usize = 10_000;
/// One person's answers as they are kept, and those of all together: the
/// owner looks at them all at once.
const MAX_ANSWERS: usize = 256 * 1024;
const MAX_ALL_ANSWERS: i64 = if cfg!(test) { 600 * 1024 } else { 50 << 20 };
/// The files of all answers.
const MAX_ALL_FILES: i64 = 20 << 30;

pub const KINDS: [&str; 12] = ["text", "long", "choice", "multi", "rating", "number", "date", "likert", "ranking", "file", "section", "scale"];
/// Question kinds a quiz scores.
pub const SCORED: [&str; 4] = ["choice", "multi", "number", "text"];
/// Largest upload a file question can allow (MB), and its default.
pub const MAX_FILE_MB: i64 = 25;
const DEFAULT_FILE_MB: i64 = 10;
/// Uploads not (yet) part of an answer, per form.
pub const MAX_PENDING_FILES: i64 = 200;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Form {
    pub id: i64,
    pub owner_id: i64,
    pub token: String,
    pub title: String,
    pub spec: Value,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub id: i64,
    pub form_id: i64,
    /// 0 when nobody was signed in.
    pub user_id: i64,
    pub name: String,
    pub answers: Value,
    pub created: i64,
}

const COLUMNS: &str = "id, owner_id, token, title, spec, created, updated";

fn row(r: &crate::db::Row) -> Result<Form> {
    let spec: String = r.get(4)?;
    Ok(Form { id: r.get(0)?, owner_id: r.get(1)?, token: r.get(2)?, title: r.get(3)?, spec: serde_json::from_str(&spec).unwrap_or(Value::Null), created: r.get(5)?, updated: r.get(6)? })
}

fn response_row(r: &crate::db::Row) -> Result<Response> {
    let a: String = r.get(4)?;
    Ok(Response { id: r.get(0)?, form_id: r.get(1)?, user_id: r.get(2)?, name: r.get(3)?, answers: serde_json::from_str(&a).unwrap_or(Value::Null), created: r.get(5)? })
}

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

/// The spec as kept: known fields only, lengths limited, question ids unique.
pub fn clean_spec(spec: &Value) -> Result<Value> {
    let text = |v: &Value, k: &str, n: usize| clip(v.get(k).and_then(Value::as_str).unwrap_or(""), n);
    let mut out = Map::new();
    out.insert("description".into(), Value::from(text(spec, "description", 4000)));
    let mut questions = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for (i, q) in spec.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
        if questions.len() >= MAX_QUESTIONS {
            bail!("A form has at most {MAX_QUESTIONS} questions.");
        }
        let kind = q.get("k").and_then(Value::as_str).filter(|k| KINDS.contains(k)).unwrap_or("text");
        let mut id = text(q, "id", 40);
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') || !ids.insert(id.clone()) {
            id = format!("q{}", i + 1);
            while !ids.insert(id.clone()) {
                id.push('x');
            }
        }
        let mut item = Map::new();
        item.insert("id".into(), Value::from(id));
        item.insert("k".into(), Value::from(kind));
        item.insert("q".into(), Value::from(text(q, "q", 1000)));
        if q.get("req").and_then(Value::as_bool) == Some(true) {
            item.insert("req".into(), Value::from(true));
        }
        let help = text(q, "help", 1000);
        if !help.is_empty() {
            item.insert("help".into(), Value::from(help));
        }
        let list = |k: &str, n: usize| -> Vec<Value> {
            let mut seen = std::collections::HashSet::new();
            q.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str).map(|o| clip(o, 300)).filter(|o| !o.is_empty() && seen.insert(o.clone())).take(n).map(Value::from).collect()
        };
        match kind {
            "choice" | "multi" | "ranking" | "likert" => {
                let opts = list("opts", if kind == "likert" { 10 } else { 50 });
                if opts.len() < if kind == "choice" || kind == "multi" { 1 } else { 2 } {
                    bail!("“{}” needs more options.", text(q, "q", 100));
                }
                item.insert("opts".into(), Value::Array(opts));
            }
            _ => {}
        }
        if kind == "likert" {
            let rows = list("rows", 30);
            if rows.is_empty() {
                bail!("“{}” needs statements to rate.", text(q, "q", 100));
            }
            item.insert("rows".into(), Value::Array(rows));
        }
        if kind == "rating" {
            item.insert("max".into(), Value::from(q.get("max").and_then(Value::as_i64).unwrap_or(5).clamp(3, 10)));
        }
        if kind == "scale" {
            item.insert("max".into(), Value::from(q.get("max").and_then(Value::as_i64).unwrap_or(10).clamp(1, 10)));
            for k in ["lo", "hi"] {
                let t = text(q, k, 100);
                if !t.is_empty() {
                    item.insert(k.into(), Value::from(t));
                }
            }
        }
        if kind == "choice" && q.get("drop").and_then(Value::as_bool) == Some(true) {
            item.insert("drop".into(), Value::from(true));
        }
        if (kind == "choice" || kind == "multi") && q.get("other").and_then(Value::as_bool) == Some(true) {
            item.insert("other".into(), Value::from(true));
        }
        if kind == "file" {
            item.insert("max".into(), Value::from(q.get("max").and_then(Value::as_i64).unwrap_or(DEFAULT_FILE_MB).clamp(1, MAX_FILE_MB)));
        }
        if kind == "section" {
            item.remove("req");
        }
        // Quiz: the right answer, its points and an explanation.
        if spec.get("quiz").and_then(Value::as_bool) == Some(true) && SCORED.contains(&kind) {
            let opts: Vec<String> = item.get("opts").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
            let ans = match (kind, q.get("ans")) {
                ("choice", Some(Value::String(a))) if opts.contains(a) => Some(Value::from(a.as_str())),
                ("multi", Some(Value::Array(a))) => {
                    let v: Vec<Value> = a.iter().filter_map(Value::as_str).filter(|o| opts.iter().any(|x| x == o)).map(Value::from).collect();
                    (!v.is_empty()).then_some(Value::Array(v))
                }
                ("number", Some(n)) => n.as_f64().or_else(|| n.as_str().and_then(|s| s.trim().replace(',', ".").parse().ok())).filter(|n| n.is_finite()).map(Value::from),
                ("text", Some(Value::Array(a))) => {
                    let v: Vec<Value> = a.iter().filter_map(Value::as_str).map(|t| clip(t, 300)).filter(|t| !t.is_empty()).take(20).map(Value::from).collect();
                    (!v.is_empty()).then_some(Value::Array(v))
                }
                ("text", Some(Value::String(t))) if !t.trim().is_empty() => Some(Value::Array(vec![Value::from(clip(t, 300))])),
                _ => None,
            };
            if let Some(a) = ans {
                item.insert("ans".into(), a);
                item.insert("pts".into(), Value::from(q.get("pts").and_then(Value::as_f64).filter(|p| p.is_finite()).unwrap_or(1.0).clamp(0.0, 1000.0)));
            }
            let why = text(q, "why", 2000);
            if !why.is_empty() {
                item.insert("why".into(), Value::from(why));
            }
        }
        // Where an answer or a section leads; checked below.
        if kind == "choice"
            && let Some(go) = q.get("go").and_then(Value::as_object)
        {
            let go: Map<String, Value> = go.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), Value::from(clip(v, 40))))).collect();
            item.insert("go".into(), Value::Object(go));
        }
        if kind == "section"
            && let Some(n) = q.get("next").and_then(Value::as_str)
        {
            item.insert("next".into(), Value::from(clip(n, 40)));
        }
        questions.push(Value::Object(item));
    }
    // Jumps only forward, to a section of this form or the end.
    let mut section_at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut group = 0usize;
    let mut groups = Vec::new();
    for q in &questions {
        if q["k"] == "section" {
            group += 1;
            section_at.insert(q["id"].as_str().unwrap_or("").to_string(), group);
        }
        groups.push(group);
    }
    for (q, g) in questions.iter_mut().zip(groups) {
        let ok = |t: &str| t == "end" || section_at.get(t).is_some_and(|s| *s > g);
        let opts: Vec<String> = q.get("opts").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        if let Some(go) = q.get_mut("go").and_then(Value::as_object_mut) {
            go.retain(|k, v| opts.contains(k) && v.as_str().is_some_and(ok));
            if go.is_empty() {
                q.as_object_mut().map(|o| o.remove("go"));
            }
        }
        if q.get("next").and_then(Value::as_str).is_some_and(|t| !ok(t)) {
            q.as_object_mut().map(|o| o.remove("next"));
        }
    }
    out.insert("questions".into(), Value::Array(questions));
    let who = spec.get("who").and_then(Value::as_str).filter(|w| *w == "anyone").unwrap_or("org");
    out.insert("who".into(), Value::from(who));
    for k in ["once", "notify", "quiz"] {
        out.insert(k.into(), Value::from(spec.get(k).and_then(Value::as_bool) == Some(true)));
    }
    out.insert("open".into(), Value::from(spec.get("open").and_then(Value::as_bool) != Some(false)));
    if let Some(c) = spec.get("closes").and_then(Value::as_i64).filter(|c| *c > 0) {
        out.insert("closes".into(), Value::from(c));
    }
    out.insert("thanks".into(), Value::from(text(spec, "thanks", 1000)));
    // The form's accent colour (`#rrggbb`), as the Ondura client's Forms app sets it.
    if let Some(c) = spec.get("color").and_then(Value::as_str).filter(|c| c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit())) {
        out.insert("color".into(), Value::from(c.to_ascii_lowercase()));
    }
    // Quiz: whether people see their result, with the right answers, after sending.
    if out["quiz"] == true {
        out.insert("reveal".into(), Value::from(spec.get("reveal").and_then(Value::as_bool) != Some(false)));
    }
    let v = Value::Object(out);
    if v.to_string().len() > MAX_SPEC {
        bail!("The form is too long.");
    }
    Ok(v)
}

/// Answers checked against the questions: only known ones, the right kind,
/// required ones present.
/// The questions a person goes through with these answers: section by
/// section, following the branches their choices and the sections name.
pub fn path(spec: &Value, answers: &Value) -> std::collections::HashSet<String> {
    let qs = spec.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    // The groups: questions before the first section, then each section with its questions.
    let mut groups: Vec<Vec<&Value>> = vec![Vec::new()];
    for q in qs {
        if q["k"] == "section" {
            groups.push(Vec::new());
        }
        groups.last_mut().expect("a group").push(q);
    }
    let index = |id: &str| groups.iter().position(|g| g.first().is_some_and(|q| q["k"] == "section" && q["id"] == id));
    let mut out = std::collections::HashSet::new();
    let mut cur = 0usize;
    while cur < groups.len() {
        let mut next: Option<&str> = None;
        for q in &groups[cur] {
            out.insert(q["id"].as_str().unwrap_or("").to_string());
            if let Some(n) = q.get("next").and_then(Value::as_str) {
                next = Some(n);
            }
        }
        // A choice's branch decides over the section's own.
        for q in &groups[cur] {
            if let Some(t) = answers.get(q["id"].as_str().unwrap_or("")).and_then(Value::as_str).and_then(|a| q.get("go").and_then(|g| g.get(a))).and_then(Value::as_str) {
                next = Some(t);
            }
        }
        cur = match next {
            Some("end") => break,
            Some(t) => match index(t) {
                Some(i) if i > cur => i,
                _ => cur + 1,
            },
            None => cur + 1,
        };
    }
    out
}

pub fn clean_answers(spec: &Value, answers: &Value) -> Result<Value> {
    let mut out = Map::new();
    let on = path(spec, answers);
    for q in spec.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let id = q.get("id").and_then(Value::as_str).unwrap_or("");
        if !on.contains(id) || q["k"] == "section" {
            continue;
        }
        let kind = q.get("k").and_then(Value::as_str).unwrap_or("text");
        let opts: Vec<&str> = q.get("opts").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let a = answers.get(id).cloned().unwrap_or(Value::Null);
        // A text of one's own besides the options, where the question allows one.
        let other = q.get("other").and_then(Value::as_bool) == Some(true);
        let own = |o: &str| -> Option<String> {
            let o = o.trim();
            (other && !o.is_empty() && !opts.contains(&o)).then(|| clip(o, 300))
        };
        let max = q.get("max").and_then(Value::as_i64);
        let v = match kind {
            "multi" => {
                // The options picked, then at most one text of one's own.
                let mut chosen: Vec<Value> = Vec::new();
                let mut mine = None;
                for o in a.as_array().map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str) {
                    if opts.contains(&o) {
                        if !chosen.iter().any(|c| c == o) {
                            chosen.push(Value::from(o));
                        }
                    } else if mine.is_none() {
                        mine = own(o);
                    }
                }
                chosen.extend(mine.map(Value::from));
                if chosen.is_empty() { Value::Null } else { Value::Array(chosen) }
            }
            "choice" => match a.as_str() {
                Some(o) if opts.contains(&o) => Value::from(o),
                Some(o) if own(o).is_some() => Value::from(own(o).unwrap_or_default()),
                Some(o) if !o.trim().is_empty() => bail!("“{o}” isn't one of the options."),
                _ => Value::Null,
            },
            "rating" | "scale" => {
                let (lo, hi) = if kind == "rating" { (1, max.unwrap_or(5)) } else { (0, max.unwrap_or(10)) };
                match a.as_i64().or_else(|| a.as_str().and_then(|s| s.trim().parse().ok())) {
                    Some(n) if (lo..=hi).contains(&n) => Value::from(n),
                    Some(_) => bail!("Please pick a number from {lo} to {hi}."),
                    None => Value::Null,
                }
            }
            "number" => match a.as_f64().or_else(|| a.as_str().filter(|s| !s.trim().is_empty()).map(|s| s.trim().replace(',', ".").parse::<f64>()).transpose().ok().flatten()) {
                Some(n) if n.is_finite() => Value::from(n),
                _ if a.as_str().is_some_and(|s| !s.trim().is_empty()) => bail!("Please enter a number."),
                _ => Value::Null,
            },
            "likert" => {
                let rows: Vec<&str> = q.get("rows").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                let picked: Map<String, Value> = rows.iter().filter_map(|r| a.get(*r).and_then(Value::as_str).filter(|o| opts.contains(o)).map(|o| (r.to_string(), Value::from(o)))).collect();
                if q.get("req").and_then(Value::as_bool) == Some(true) && !picked.is_empty() && picked.len() < rows.len() {
                    bail!("Please answer every line of “{}”.", q.get("q").and_then(Value::as_str).unwrap_or(id));
                }
                if picked.is_empty() { Value::Null } else { Value::Object(picked) }
            }
            "ranking" => match a.as_array() {
                Some(order) if !order.is_empty() => {
                    let order: Vec<&str> = order.iter().filter_map(Value::as_str).collect();
                    let mut sorted = order.clone();
                    sorted.sort_unstable();
                    let mut want = opts.clone();
                    want.sort_unstable();
                    if sorted != want {
                        bail!("Please put all options of “{}” in order.", q.get("q").and_then(Value::as_str).unwrap_or(id));
                    }
                    Value::from(order)
                }
                _ => Value::Null,
            },
            // An upload: its token here, checked and named by the caller (`forms_api`).
            "file" => match a.get("f").and_then(Value::as_str) {
                Some(f) if f.len() == 32 && f.chars().all(|c| c.is_ascii_hexdigit()) => serde_json::json!({ "f": f }),
                _ => Value::Null,
            },
            "date" => match a.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(d) if chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok() => Value::from(d),
                Some(_) => bail!("Please enter a date."),
                None => Value::Null,
            },
            _ => match a.as_str().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                Some(s) => Value::from(s.chars().take(MAX_ANSWER).collect::<String>()),
                None => Value::Null,
            },
        };
        if v.is_null() {
            if q.get("req").and_then(Value::as_bool) == Some(true) {
                bail!("Please answer “{}”.", q.get("q").and_then(Value::as_str).unwrap_or(id));
            }
            continue;
        }
        out.insert(id.to_string(), v);
    }
    Ok(Value::Object(out))
}

/// A quiz answer's result: points, the most there are, and per scored
/// question whether it was right.
pub fn score(spec: &Value, answers: &Value) -> Option<(f64, f64, Map<String, Value>)> {
    if spec.get("quiz").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let (mut got, mut max, mut each) = (0.0, 0.0, Map::new());
    for q in spec.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let Some(ans) = q.get("ans") else { continue };
        let id = q["id"].as_str().unwrap_or("");
        let pts = q.get("pts").and_then(Value::as_f64).unwrap_or(1.0);
        max += pts;
        let a = answers.get(id);
        let right = match q["k"].as_str() {
            Some("choice") => a.and_then(Value::as_str) == ans.as_str(),
            Some("multi") => {
                let mut x: Vec<&str> = a.and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                let mut y: Vec<&str> = ans.as_array().map(|v| v.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                x.sort_unstable();
                y.sort_unstable();
                x == y
            }
            Some("number") => a.and_then(Value::as_f64).zip(ans.as_f64()).is_some_and(|(x, y)| (x - y).abs() < 1e-9),
            Some("text") => a.and_then(Value::as_str).is_some_and(|t| ans.as_array().is_some_and(|ok| ok.iter().filter_map(Value::as_str).any(|o| norm(o) == norm(t)))),
            _ => false,
        };
        if right {
            got += pts;
        }
        each.insert(id.to_string(), Value::from(right));
    }
    Some((got, max, each))
}

/// The spec as people answering see it: no right answers or explanations.
pub fn public_spec(spec: &Value) -> Value {
    let mut spec = spec.clone();
    if let Some(o) = spec.as_object_mut() {
        o.remove("notify");
        if let Some(qs) = o.get_mut("questions").and_then(Value::as_array_mut) {
            for q in qs.iter_mut().filter_map(Value::as_object_mut) {
                q.remove("ans");
                q.remove("why");
            }
        }
    }
    spec
}

/// What someone sees after sending a quiz: their points and, when the
/// form reveals them, the right answers with explanations.
pub fn quiz_result(spec: &Value, answers: &Value) -> Value {
    let Some((got, max, each)) = score(spec, answers) else { return Value::Null };
    let mut out = serde_json::json!({ "score": got, "max": max });
    if spec.get("reveal").and_then(Value::as_bool) != Some(false) {
        let mut per = Map::new();
        for q in spec.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            let id = q["id"].as_str().unwrap_or("");
            if let Some(r) = each.get(id) {
                per.insert(id.to_string(), serde_json::json!({ "right": r, "ans": q.get("ans"), "why": q.get("why"), "pts": q.get("pts") }));
            }
        }
        out["each"] = Value::Object(per);
    }
    out
}

/// Whether the form takes answers now.
pub fn is_open(spec: &Value, at: i64) -> bool {
    spec.get("open").and_then(Value::as_bool) != Some(false) && spec.get("closes").and_then(Value::as_i64).is_none_or(|c| c > at)
}

/// A file uploaded to a form's file question (`response_id` 0 while it
/// isn't part of a sent answer yet).
#[derive(Debug, Clone, Serialize)]
pub struct FormFile {
    pub form_id: i64,
    pub question: String,
    pub token: String,
    pub name: String,
    pub size: i64,
    pub content_type: String,
    pub response_id: i64,
}

fn file_row(r: &crate::db::Row) -> Result<FormFile> {
    Ok(FormFile { form_id: r.get(0)?, question: r.get(1)?, token: r.get(2)?, name: r.get(3)?, size: r.get(4)?, content_type: r.get(5)?, response_id: r.get(6)? })
}

const ANSWERS_SIZE: &str = "SELECT COUNT(*), COALESCE(SUM(octet_length(answers)), 0) FROM form_responses WHERE form_id = ?1";
const ANSWERED_BY: &str = "SELECT 1 FROM form_responses WHERE form_id = ?1 AND user_id = ?2 LIMIT 1";
const FILE_COLUMNS: &str = "form_id, question, token, name, size, content_type, response_id";

/// A file name as kept: no path, and it shows what it is.
pub fn file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    crate::cloud::clean_name(base.trim().trim_start_matches('.'))
}

pub fn token() -> String {
    let mut b = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("random bytes");
    hex::encode(b)
}

impl Store {
    pub fn add_form(&self, owner: i64, title: &str, spec: &Value) -> Result<Form> {
        let title = clip(title, 200);
        if title.is_empty() {
            bail!("A form needs a title.");
        }
        let spec = clean_spec(spec)?;
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM forms WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        if n >= MAX_FORMS {
            bail!("There are too many forms.");
        }
        let t = now();
        let id: i64 = db.query_row(
            "INSERT INTO forms (owner_id, token, title, spec, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
            params![owner, token(), &title, spec.to_string(), t],
            |r| r.get(0),
        )?;
        drop(db);
        self.form(id)?.ok_or_else(|| anyhow::anyhow!("form vanished"))
    }

    pub fn update_form(&self, id: i64, title: &str, spec: &Value) -> Result<()> {
        let title = clip(title, 200);
        if title.is_empty() {
            bail!("A form needs a title.");
        }
        let spec = clean_spec(spec)?;
        self.db().execute("UPDATE forms SET title = ?2, spec = ?3, updated = ?4 WHERE id = ?1", params![id, &title, spec.to_string(), now()])?;
        Ok(())
    }

    pub fn form(&self, id: i64) -> Result<Option<Form>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM forms WHERE id = ?1"), [id], row).optional()
    }

    pub fn form_by_token(&self, token: &str) -> Result<Option<Form>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM forms WHERE token = ?1"), [token], row).optional()
    }

    pub fn forms_of(&self, owner: i64) -> Result<Vec<Form>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLUMNS} FROM forms WHERE owner_id = ?1 ORDER BY updated DESC, id DESC"))?;
        st.query_map([owner], row)
    }

    pub fn delete_form(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM form_responses WHERE form_id = ?1", [id])?;
        tx.execute("DELETE FROM form_files WHERE form_id = ?1", [id])?;
        tx.execute("DELETE FROM forms WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// What the forms of somebody take as text.
    pub fn forms_size(&self, owner: i64) -> Result<i64> {
        self.db_read().query_row("SELECT COALESCE(SUM(octet_length(spec)), 0) FROM forms WHERE owner_id = ?1", [owner], |r| r.get(0))
    }

    /// How many answers each of somebody's forms has (those with any).
    pub fn form_response_counts(&self, owner: i64) -> Result<HashMap<i64, i64>> {
        let counts = self.db_read().query_all(
            "SELECT form_id, COUNT(*) FROM form_responses WHERE form_id IN (SELECT id FROM forms WHERE owner_id = ?1) GROUP BY form_id",
            [owner],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        Ok(counts.into_iter().collect())
    }

    /// How many answers a form has, and what they take as text.
    pub fn form_answers_size(&self, form: i64) -> Result<(i64, i64)> {
        self.db_read().query_row(ANSWERS_SIZE, [form], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn form_answered_by(&self, form: i64, user: i64) -> Result<bool> {
        Ok(self.db_read().query_row(ANSWERED_BY, params![form, user], |_| Ok(())).optional()?.is_some())
    }

    /// Keep an answer; the uploads named in it become its own. It is looked at
    /// in the step that keeps it whether this is the person's first: two
    /// answers sent at the same moment would both be.
    pub fn add_form_response(&self, form: &Form, user: i64, name: &str, answers: &Value, files: &[String]) -> Result<i64> {
        let answers = answers.to_string();
        if answers.len() > MAX_ANSWERS {
            bail!("The answers are too long.");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        if tx.query_row("SELECT 1 FROM forms WHERE id = ?1", [form.id], |_| Ok(())).optional()?.is_none() {
            bail!("This form doesn't take answers any more.");
        }
        let (count, size): (i64, i64) = tx.query_row(ANSWERS_SIZE, [form.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if count >= MAX_RESPONSES || size >= MAX_ALL_ANSWERS {
            bail!("This form takes no more answers.");
        }
        let once = form.spec.get("once").and_then(Value::as_bool) == Some(true);
        if once && user > 0 && tx.query_row(ANSWERED_BY, params![form.id, user], |_| Ok(())).optional()?.is_some() {
            bail!("You have answered this form already.");
        }
        let id: i64 = tx.query_row(
            "INSERT INTO form_responses (form_id, user_id, name, answers, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![form.id, user, crate::store::shown_name(name), answers, now()],
            |r| r.get(0),
        )?;
        for f in files {
            if tx.execute("UPDATE form_files SET response_id = ?3 WHERE form_id = ?1 AND token = ?2 AND response_id = 0", params![form.id, f, id])? != 1 {
                bail!("The uploaded file is gone; please upload it again.");
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn form_responses(&self, form: i64) -> Result<Vec<Response>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, form_id, user_id, name, answers, created FROM form_responses WHERE form_id = ?1 ORDER BY created, id")?;
        st.query_map([form], response_row)
    }

    /// Remove one answer, or all of the form's (`id` None); answers the
    /// tokens of their files, to be removed from disk.
    pub fn delete_form_responses(&self, form: i64, id: Option<i64>) -> Result<Vec<String>> {
        let mut db = self.db();
        let files: Vec<String> = match id {
            Some(i) => db.prepare("SELECT token FROM form_files WHERE form_id = ?1 AND response_id = ?2")?.query_map(params![form, i], |r| r.get(0))?,
            None => db.prepare("SELECT token FROM form_files WHERE form_id = ?1 AND response_id > 0")?.query_map([form], |r| r.get(0))?,
        };
        let tx = db.transaction()?;
        match id {
            Some(i) => {
                tx.execute("DELETE FROM form_responses WHERE form_id = ?1 AND id = ?2", params![form, i])?;
                tx.execute("DELETE FROM form_files WHERE form_id = ?1 AND response_id = ?2", params![form, i])?;
            }
            None => {
                tx.execute("DELETE FROM form_responses WHERE form_id = ?1", [form])?;
                tx.execute("DELETE FROM form_files WHERE form_id = ?1 AND response_id > 0", [form])?;
            }
        }
        tx.commit()?;
        Ok(files)
    }

    /// An upload to a form, not yet part of an answer.
    pub fn add_form_file(&self, form: i64, question: &str, token: &str, name: &str, size: i64, content_type: &str) -> Result<()> {
        let db = self.db();
        let (pending, all): (i64, i64) = db.query_row(
            "SELECT COALESCE(SUM(CASE WHEN response_id = 0 THEN 1 ELSE 0 END), 0), CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM form_files WHERE form_id = ?1",
            [form],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if pending >= MAX_PENDING_FILES {
            bail!("Too many files are being uploaded to this form right now; please try again later.");
        }
        if all.saturating_add(size) > MAX_ALL_FILES {
            bail!("This form takes no more files.");
        }
        db.execute(
            "INSERT INTO form_files (form_id, question, token, name, size, content_type, response_id, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![form, question, token, file_name(name), size, clip(content_type, 100), now()],
        )?;
        Ok(())
    }

    pub fn form_file(&self, form: i64, token: &str) -> Result<Option<FormFile>> {
        self.db_read().query_row(&format!("SELECT {FILE_COLUMNS} FROM form_files WHERE form_id = ?1 AND token = ?2"), params![form, token], file_row).optional()
    }

    /// All file tokens of a form (before deleting it).
    pub fn form_file_tokens(&self, form: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT token FROM form_files WHERE form_id = ?1")?;
        st.query_map([form], |r| r.get(0))
    }

    /// Uploads never sent with an answer, older than `age` seconds: removed,
    /// answered as (form, token) for their files on disk.
    pub fn purge_pending_form_files(&self, age: i64) -> Result<Vec<(i64, String)>> {
        let before = now() - age;
        let db = self.db();
        let gone: Vec<(i64, String)> = db.prepare("SELECT form_id, token FROM form_files WHERE response_id = 0 AND created < ?1")?.query_map([before], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for (form, token) in &gone {
            db.execute("DELETE FROM form_files WHERE form_id = ?1 AND token = ?2 AND response_id = 0", params![form, token])?;
        }
        Ok(gone)
    }
}

/// The answers as CSV (UTF-8 with BOM, `;` in German): time, person, one
/// column per question; cells that look like formulas are neutralised.
pub fn responses_csv(form: &Form, responses: &[Response], names: &dyn Fn(i64) -> String, german: bool) -> String {
    let sep = if german { ';' } else { ',' };
    let cell = |s: &str| {
        let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
        if s.contains([sep, '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
    };
    let questions: Vec<&Value> = form.spec.get("questions").and_then(Value::as_array).map(|a| a.iter().filter(|q| q["k"] != "section").collect()).unwrap_or_default();
    let mut out = String::from("\u{feff}");
    let head: Vec<String> = [if german { "Zeit (UTC)" } else { "Time (UTC)" }.to_string(), "Person".to_string()]
        .into_iter()
        .chain(questions.iter().map(|q| q.get("q").and_then(Value::as_str).unwrap_or("").to_string()))
        .chain(form.spec.get("quiz").and_then(Value::as_bool).filter(|q| *q).map(|_| if german { "Punkte".to_string() } else { "Points".to_string() }))
        .map(|h| cell(&h))
        .collect();
    out.push_str(&head.join(&sep.to_string()));
    out.push_str("\r\n");
    for r in responses {
        let when = chrono::DateTime::from_timestamp(r.created, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        let who = if r.user_id > 0 { names(r.user_id) } else { r.name.clone() };
        let mut row = vec![cell(&when), cell(&who)];
        for q in &questions {
            let id = q.get("id").and_then(Value::as_str).unwrap_or("");
            let v = match r.answers.get(id) {
                // A minus in front of a number makes no formula of it.
                Some(Value::Number(n)) => {
                    row.push(n.to_string());
                    continue;
                }
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(a)) if q["k"] == "ranking" => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" > "),
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
                Some(Value::Object(o)) if q["k"] == "file" => o.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                Some(Value::Object(o)) => o.iter().map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join("; "),
                _ => String::new(),
            };
            row.push(cell(&v));
        }
        if let Some((got, max, _)) = score(&form.spec, &r.answers) {
            row.push(cell(&format!("{got}/{max}")));
        }
        out.push_str(&row.join(&sep.to_string()));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> Value {
        clean_spec(&json!({
            "description": "Wie war es?",
            "questions": [
                { "id": "name", "k": "text", "q": "Name", "req": true },
                { "k": "choice", "q": "Essen", "opts": ["gut", "schlecht", ""] },
                { "k": "multi", "q": "Was noch?", "opts": ["Musik", "Spiele"] },
                { "k": "rating", "q": "Note" },
                { "k": "number", "q": "Personen" },
                { "k": "date", "q": "Wann" },
                { "k": "bogus", "q": "x", "evil": "<script>" }
            ],
            "who": "anyone", "once": true, "thanks": "Danke!"
        }))
        .unwrap()
    }

    #[test]
    fn specs_and_answers_are_checked() {
        let s = spec();
        let q = s["questions"].as_array().unwrap();
        assert_eq!(q.len(), 7);
        assert_eq!(q[1]["id"], "q2");
        assert_eq!(q[1]["opts"], json!(["gut", "schlecht"]));
        assert_eq!(q[6]["k"], "text");
        assert!(q[6].get("evil").is_none());
        assert_eq!(s["who"], "anyone");
        assert!(clean_spec(&json!({ "questions": [{ "k": "choice", "q": "x" }] })).is_err());
        assert!(s.get("color").is_none());
        assert_eq!(clean_spec(&json!({ "color": "#C27C0E" })).unwrap()["color"], "#c27c0e");
        assert!(clean_spec(&json!({ "color": "red;x" })).unwrap().get("color").is_none());
        // Answers.
        let a = clean_answers(&s, &json!({ "name": " Anna ", "q2": "gut", "q3": ["Musik", "Tanz"], "q4": "4", "q5": "2,5", "q6": "2026-12-24", "zzz": "x" })).unwrap();
        assert_eq!(a, json!({ "name": "Anna", "q2": "gut", "q3": ["Musik"], "q4": 4, "q5": 2.5, "q6": "2026-12-24" }));
        assert!(clean_answers(&s, &json!({})).is_err(), "name is required");
        assert!(clean_answers(&s, &json!({ "name": "A", "q2": "lecker" })).is_err());
        assert!(clean_answers(&s, &json!({ "name": "A", "q4": 9 })).is_err());
        assert!(clean_answers(&s, &json!({ "name": "A", "q6": "morgen" })).is_err());
        assert!(is_open(&s, 0) && !is_open(&json!({ "closes": 10 }), 20) && !is_open(&json!({ "open": false }), 0));
    }

    #[test]
    fn scales_star_counts_drop_downs_and_own_answers() {
        let s = clean_spec(&json!({
            "questions": [
                { "id": "nps", "k": "scale", "q": "Weiterempfehlen?", "lo": "nie", "hi": "sofort" },
                { "id": "kurz", "k": "scale", "q": "Kurz", "max": 99 },
                { "id": "sterne", "k": "rating", "q": "Sterne", "max": 10 },
                { "id": "wenig", "k": "rating", "q": "Wenig", "max": 1 },
                { "id": "essen", "k": "choice", "q": "Essen", "opts": ["Fleisch", "Vegan"], "drop": true, "other": true },
                { "id": "was", "k": "multi", "q": "Was noch?", "opts": ["Musik", "Spiele"], "other": true },
                { "id": "zu", "k": "multi", "q": "Fest", "opts": ["a", "b"], "drop": true }
            ]
        }))
        .unwrap();
        let q = s["questions"].as_array().unwrap();
        assert_eq!((q[0]["max"].as_i64(), q[0]["lo"].as_str(), q[0]["hi"].as_str()), (Some(10), Some("nie"), Some("sofort")));
        assert_eq!((q[1]["max"].as_i64(), q[2]["max"].as_i64(), q[3]["max"].as_i64()), (Some(10), Some(10), Some(3)));
        assert_eq!((q[4]["drop"].as_bool(), q[4]["other"].as_bool(), q[6].get("drop")), (Some(true), Some(true), None));
        let a = clean_answers(&s, &json!({ "nps": 0, "sterne": "9", "essen": " Fisch ", "was": ["Spiele", "Tanz", "Kino", "Spiele"], "zu": ["c"] })).unwrap();
        assert_eq!(a, json!({ "nps": 0, "sterne": 9, "essen": "Fisch", "was": ["Spiele", "Tanz"] }));
        assert!(clean_answers(&s, &json!({ "nps": 11 })).is_err());
        assert!(clean_answers(&s, &json!({ "sterne": 0 })).is_err());
        assert!(clean_answers(&s, &json!({ "wenig": 4 })).is_err());
    }

    #[test]
    fn sections_branches_and_new_kinds() {
        let s = clean_spec(&json!({
            "questions": [
                { "id": "art", "k": "choice", "q": "Teilnahme", "opts": ["vor Ort", "online", "gar nicht"], "go": { "online": "s2", "gar nicht": "end", "vor Ort": "nowhere" }, "req": true },
                { "id": "s1", "k": "section", "q": "Vor Ort", "next": "s3", "req": true },
                { "id": "essen", "k": "likert", "q": "Essen", "rows": ["Geschmack", "Menge"], "opts": ["schlecht", "ok", "gut"], "req": true },
                { "id": "s2", "k": "section", "q": "Online", "next": "s1" },
                { "id": "technik", "k": "ranking", "q": "Wichtig", "opts": ["Ton", "Bild", "Chat"], "req": true },
                { "id": "s3", "k": "section", "q": "Zum Schluss" },
                { "id": "datei", "k": "file", "q": "Fotos", "max": 99 }
            ]
        }))
        .unwrap();
        let q = s["questions"].as_array().unwrap();
        // Unknown targets and jumps back are dropped.
        assert_eq!(q[0]["go"], json!({ "online": "s2", "gar nicht": "end" }));
        assert_eq!(q[1]["next"], "s3");
        assert!(q[1].get("req").is_none() && q[3].get("next").is_none());
        assert_eq!(q[6]["max"], MAX_FILE_MB);
        assert!(clean_spec(&json!({ "questions": [{ "k": "likert", "q": "x", "opts": ["a", "b"] }] })).is_err());
        assert!(clean_spec(&json!({ "questions": [{ "k": "ranking", "q": "x", "opts": ["a"] }] })).is_err());
        // Paths.
        let ids = |a: Value| {
            let mut v: Vec<String> = path(&s, &a).into_iter().collect();
            v.sort();
            v
        };
        assert_eq!(ids(json!({ "art": "vor Ort" })), ["art", "datei", "essen", "s1", "s3"]);
        assert_eq!(ids(json!({ "art": "online" })), ["art", "datei", "s2", "s3", "technik"]);
        assert_eq!(ids(json!({ "art": "gar nicht" })), ["art"]);
        // Questions off the path aren't required, and are dropped.
        let a = clean_answers(&s, &json!({ "art": "gar nicht", "essen": { "Menge": "gut" } })).unwrap();
        assert_eq!(a, json!({ "art": "gar nicht" }));
        assert!(clean_answers(&s, &json!({ "art": "vor Ort" })).is_err(), "likert required");
        assert!(clean_answers(&s, &json!({ "art": "vor Ort", "essen": { "Menge": "gut" } })).is_err(), "every line");
        let a = clean_answers(&s, &json!({ "art": "vor Ort", "essen": { "Menge": "gut", "Geschmack": "ok", "Farbe": "gut" }, "datei": { "f": "0123456789abcdef0123456789abcdef" } })).unwrap();
        assert_eq!(a["essen"], json!({ "Geschmack": "ok", "Menge": "gut" }));
        assert_eq!(a["datei"], json!({ "f": "0123456789abcdef0123456789abcdef" }));
        assert!(clean_answers(&s, &json!({ "art": "online", "technik": ["Ton", "Bild"] })).is_err());
        let a = clean_answers(&s, &json!({ "art": "online", "technik": ["Chat", "Ton", "Bild"] })).unwrap();
        assert_eq!(a["technik"], json!(["Chat", "Ton", "Bild"]));
        let f = Form { id: 1, owner_id: 1, token: String::new(), title: "T".into(), spec: s.clone(), created: 0, updated: 0 };
        let r = Response { id: 1, form_id: 1, user_id: 0, name: "G".into(), answers: json!({ "art": "online", "technik": ["Chat", "Ton", "Bild"], "essen": { "Menge": "gut" }, "datei": { "f": "x", "name": "a.jpg" } }), created: 0 };
        let csv = responses_csv(&f, &[r], &|_| String::new(), false);
        assert!(csv.contains("Chat > Ton > Bild") && csv.contains("Menge: gut") && csv.contains("a.jpg") && !csv.contains("Vor Ort,"), "{csv}");
    }

    #[test]
    fn quizzes_are_scored() {
        let s = clean_spec(&json!({ "quiz": true, "questions": [
            { "id": "a", "k": "choice", "q": "Hauptstadt?", "opts": ["Bonn", "Berlin"], "ans": "Berlin", "pts": 2, "why": "Seit 1990" },
            { "id": "b", "k": "multi", "q": "Primzahlen", "opts": ["2", "4", "5"], "ans": ["5", "2", "9"] },
            { "id": "c", "k": "number", "q": "3*4", "ans": "12" },
            { "id": "d", "k": "text", "q": "Farbe des Himmels", "ans": ["blau", "Hellblau"] },
            { "id": "e", "k": "rating", "q": "Wie schwer?", "ans": 3 },
            { "id": "f", "k": "choice", "q": "Ohne", "opts": ["x"], "ans": "y" }
        ] }))
        .unwrap();
        let q = s["questions"].as_array().unwrap();
        assert_eq!(q[0]["pts"], 2.0);
        assert_eq!(q[1]["ans"], json!(["5", "2"]));
        assert_eq!(q[2]["ans"], 12.0);
        assert!(q[4].get("ans").is_none() && q[5].get("ans").is_none());
        assert_eq!(s["reveal"], true);
        let (got, max, each) = score(&s, &json!({ "a": "Berlin", "b": ["2", "5"], "c": 12.0, "d": "  BLAU " })).unwrap();
        assert_eq!((got, max), (5.0, 5.0));
        assert_eq!(each.len(), 4);
        let (got, _, each) = score(&s, &json!({ "a": "Bonn", "b": ["2"], "d": "grün" })).unwrap();
        assert_eq!(got, 0.0);
        assert_eq!(each["a"], false);
        // Those answering don't see the answers; afterwards they do.
        let p = public_spec(&s);
        assert!(p["questions"].as_array().unwrap().iter().all(|q| q.get("ans").is_none() && q.get("why").is_none()));
        let r = quiz_result(&s, &json!({ "a": "Berlin" }));
        assert_eq!(r["score"], 2.0);
        assert_eq!(r["each"]["a"]["why"], "Seit 1990");
        assert!(score(&spec(), &json!({})).is_none());
    }

    #[test]
    fn uploaded_files() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let u = s.create_user("niklas@example.com", "Niklas", "pw", "user").unwrap();
        let f = s.add_form(u.id, "Fotos", &json!({ "questions": [{ "id": "d", "k": "file", "q": "Foto" }] })).unwrap();
        s.add_form_file(f.id, "d", "aa", "../../etc/passwd", 4, "text/plain").unwrap();
        s.add_form_file(f.id, "d", "bb", "x.png", 4, "image/png").unwrap();
        assert_eq!(s.form_file(f.id, "aa").unwrap().unwrap().name, "passwd");
        assert_eq!((file_name("C:\\x\\Lebenslauf\u{202e}fdp.exe").as_str(), file_name(" ..").as_str()), ("Lebenslauffdp.exe", "file"));
        let r = s.add_form_response(&f, 0, "G", &json!({ "d": { "f": "aa" } }), &["aa".into()]).unwrap();
        assert_eq!(s.form_file(f.id, "aa").unwrap().unwrap().response_id, r);
        // A file belongs to one answer.
        assert_eq!(s.add_form_response(&f, 0, "H", &json!({ "d": { "f": "aa" } }), &["aa".into()]).unwrap_err().to_string(), "The uploaded file is gone; please upload it again.");
        assert_eq!(s.form_answers_size(f.id).unwrap().0, 1);
        assert!(s.add_form_file(f.id, "d", "cc", "x.png", MAX_ALL_FILES, "image/png").is_err());
        // Pending uploads go after a while, sent ones stay.
        assert!(s.purge_pending_form_files(3600).unwrap().is_empty());
        assert_eq!(s.purge_pending_form_files(-10).unwrap(), vec![(f.id, "bb".to_string())]);
        assert_eq!(s.delete_form_responses(f.id, Some(r)).unwrap(), vec!["aa".to_string()]);
        assert!(s.form_file(f.id, "aa").unwrap().is_none());
    }

    #[test]
    fn stored_and_exported() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let u = s.create_user("niklas@example.com", "Niklas", "pw", "user").unwrap();
        let f = s.add_form(u.id, "Feier", &spec()).unwrap();
        assert_eq!(f.token.len(), 32);
        assert_eq!(s.form_by_token(&f.token).unwrap().unwrap().id, f.id);
        let a = clean_answers(&f.spec, &json!({ "name": "=HYPERLINK(1)", "q3": ["Musik", "Spiele"] })).unwrap();
        s.add_form_response(&f, 0, "Gast\n\u{202e}", &a, &[]).unwrap();
        let mine = clean_answers(&f.spec, &json!({ "name": "Niklas", "q5": -2.5 })).unwrap();
        // Sent several times at once, one counts: this form takes one each.
        let kept: Vec<Result<i64>> = std::thread::scope(|t| {
            let sent: Vec<_> = (0..4).map(|_| t.spawn(|| s.add_form_response(&f, u.id, "", &mine, &[]))).collect();
            sent.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(kept.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(kept.iter().flat_map(|r| r.as_ref().err()).all(|e| e.to_string() == "You have answered this form already."));
        assert!(s.form_answered_by(f.id, u.id).unwrap());
        assert_eq!(s.form_response_counts(u.id).unwrap(), HashMap::from([(f.id, 2)]));
        let rs = s.form_responses(f.id).unwrap();
        let csv = responses_csv(&f, &rs, &|_| "Niklas Linz".into(), true);
        assert!(csv.contains("'=HYPERLINK(1);Musik, Spiele") || csv.contains(";'=HYPERLINK(1);"), "{csv}");
        assert!(csv.contains("Niklas Linz") && csv.contains(";Gast;") && csv.contains(";-2.5;"), "{csv}");
        // What a stranger may leave has an end.
        let long = json!({ "name": "x".repeat(MAX_ANSWERS - 20) });
        assert!(s.add_form_response(&f, 0, "", &json!({ "name": "x".repeat(MAX_ANSWERS) }), &[]).is_err());
        let sent = (0..10).take_while(|_| s.add_form_response(&f, 0, "", &long, &[]).is_ok()).count();
        assert_eq!(sent, 3);
        s.delete_form(f.id).unwrap();
        assert!(s.form(f.id).unwrap().is_none() && s.form_responses(f.id).unwrap().is_empty());
        assert!(s.add_form_response(&f, 0, "", &json!({}), &[]).is_err());
    }
}
