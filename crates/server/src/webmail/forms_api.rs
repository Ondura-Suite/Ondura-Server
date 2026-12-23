//! Forms and surveys (see [`crate::forms`]).
//!
//! Signed in: `GET /forms`, `POST /forms` (`{ id?, title, spec }`), `POST
//! /forms/delete` (`{ id }`), `GET /forms/<id>/responses`, `GET
//! /forms/<id>/csv`, `GET /forms/<id>/file/<file token>`, `POST
//! /forms/responses/delete` (`{ form, id? }`).
//! Through the link, signed in or not: `GET /form/<token>`, `POST
//! /form/<token>` (`{ answers, name? }`) and `POST
//! /form/<token>/upload?q=<question>&name=<file name>` (the file as the
//! body; answers `{ f, name, size }`, and `{ f }` goes into the answers).

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::drive_api::not_stored;
use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::filebody::attachment_name;
use crate::forms::{Form, Response as Answer, clean_answers, is_open, responses_csv};
use crate::http::room_for_list;
use crate::store::User;

fn form_json(app: &Shared, f: Form, responses: i64) -> Value {
    json!({
        "id": f.id, "title": f.title, "url": format!("https://{}/forms/f/{}", app.hostname(), f.token), "spec": f.spec, "token": f.token,
        "responses": responses, "created": f.created, "updated": f.updated,
    })
}

fn own(app: &Shared, user: &User, id: i64) -> Result<Form, (StatusCode, String)> {
    app.store.form(id).map_err(internal)?.filter(|f| f.owner_id == user.id).ok_or_else(not_found)
}

pub fn list(app: &Shared, user: &User) -> ApiResult {
    let _room = app.store.forms_size(user.id).and_then(room_for_list).map_err(internal)?;
    let forms = app.store.forms_of(user.id).map_err(internal)?;
    let counts = app.store.form_response_counts(user.id).map_err(internal)?;
    let forms: Vec<Value> = forms.into_iter().map(|f| { let n = counts.get(&f.id).copied().unwrap_or(0); form_json(app, f, n) }).collect();
    Ok(json!({ "forms": forms }))
}

pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: Option<i64>,
        title: String,
        spec: Value,
    }
    let b: B = parse(body)?;
    let f = match b.id {
        Some(id) => {
            own(app, user, id)?;
            app.store.update_form(id, &b.title, &b.spec).map_err(internal)?;
            app.store.form(id).map_err(internal)?.ok_or_else(not_found)?
        }
        None => app.store.add_form(user.id, &b.title, &b.spec).map_err(internal)?,
    };
    let (answers, _) = app.store.form_answers_size(f.id).map_err(internal)?;
    Ok(form_json(app, f, answers))
}

pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    own(app, user, b.id)?;
    app.store.delete_form(b.id).map_err(internal)?;
    let _ = std::fs::remove_dir_all(files_dir(app, b.id));
    Ok(json!({ "ok": true }))
}

/// Where a form's uploaded files are kept.
fn files_dir(app: &Shared, form: i64) -> std::path::PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir).join("form-files").join(form.to_string())
}

/// Uploads never sent with an answer are removed after a day (daily job).
pub fn purge_pending(app: &Shared) {
    match app.store.purge_pending_form_files(86_400) {
        Ok(gone) => {
            for (form, token) in gone {
                let _ = std::fs::remove_file(files_dir(app, form).join(token));
            }
        }
        Err(e) => tracing::warn!("clean-up of form uploads failed: {e:#}"),
    }
    // Files of forms that are gone (with their owner's account).
    let root = app.cfg.cloud.files_dir(&app.cfg.data_dir).join("form-files");
    for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if let Some(id) = entry.file_name().to_str().and_then(|n| n.parse::<i64>().ok())
            && matches!(app.store.form(id), Ok(None))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Whoever may answer the form may upload to its file questions (checked
/// like sending, before any answer).
pub fn upload(app: &Shared, user: Option<User>, method: &Method, token: &str, query: &str, body: &Bytes) -> ApiResult {
    if *method != Method::POST {
        return Err(not_found());
    }
    let f = app.store.form_by_token(token).map_err(internal)?.ok_or_else(not_found)?;
    let org = f.spec.get("who").and_then(Value::as_str) != Some("anyone");
    let once = f.spec.get("once").and_then(Value::as_bool) == Some(true);
    if !is_open(&f.spec, crate::store::now()) {
        return Err(bad("This form doesn't take answers any more."));
    }
    if (org || once) && user.is_none() {
        return Err((StatusCode::UNAUTHORIZED, "Please sign in to answer this form.".into()));
    }
    let q = super::mail_api::query_param(query, "q").unwrap_or("");
    let question = f.spec.get("questions").and_then(Value::as_array).and_then(|qs| qs.iter().find(|x| x["id"] == q && x["k"] == "file")).ok_or_else(not_found)?;
    let max = question.get("max").and_then(Value::as_i64).unwrap_or(10) * 1024 * 1024;
    if body.is_empty() {
        return Err(bad("The file is empty."));
    }
    if body.len() as i64 > max {
        return Err(bad(format!("The file is larger than {} MB.", max / 1024 / 1024)));
    }
    let name = crate::forms::file_name(&super::mail_api::decode(super::mail_api::query_param(query, "name").unwrap_or("file")));
    let who = user.as_ref().map(|u| u.email.clone()).unwrap_or_else(|| format!("form {}", f.id));
    crate::antivirus::check_file(app, &who, &name, body).map_err(|m| (StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let ft = crate::forms::token();
    let dir = files_dir(app, f.id);
    let mut new = crate::filestore::New::of(&dir, body).map_err(|e| not_stored(e.into()))?;
    let ctype = super::mail_api::query_param(query, "type").map(super::mail_api::decode).unwrap_or_default();
    app.store.add_form_file(f.id, q, &ft, &name, body.len() as i64, &ctype).map_err(internal)?;
    // Not there after all: the clean-up takes a file nobody sent with it.
    new.put(&dir.join(&ft)).map_err(|e| not_stored(e.into()))?;
    Ok(json!({ "f": ft, "name": crate::forms::file_name(&name), "size": body.len() }))
}

/// A file sent with an answer, for the form's owner.
pub fn file(app: &Shared, user: &User, id: i64, token: &str) -> Result<Response, (StatusCode, String)> {
    let f = own(app, user, id)?;
    let ff = app.store.form_file(f.id, token).map_err(internal)?.filter(|x| x.response_id != 0 && x.token.chars().all(|c| c.is_ascii_hexdigit())).ok_or_else(not_found)?;
    let mut r = crate::filebody::answer(&files_dir(app, f.id).join(&ff.token)).ok_or_else(not_found)?;
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, "application/octet-stream".parse().expect("header"));
    h.insert(header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'".parse().expect("header"));
    h.insert(header::CONTENT_DISPOSITION, attachment_name(&ff.name));
    Ok(r)
}

/// The answers of a form, with who gave each of them, and the room they take.
#[allow(clippy::type_complexity)]
fn answers(app: &Shared, id: i64) -> anyhow::Result<(Vec<Answer>, HashMap<i64, String>, crate::http::Taken)> {
    let (count, size) = app.store.form_answers_size(id)?;
    let room = room_for_list(size + 200 * count)?;
    let given = app.store.form_responses(id)?;
    let ids: HashSet<i64> = given.iter().map(|r| r.user_id).filter(|id| *id > 0).collect();
    let people = app.store.names_of(&ids.into_iter().collect::<Vec<_>>())?;
    let people = people.into_iter().map(|(id, (email, name))| (id, if name.is_empty() || name == email { email } else { format!("{name} <{email}>") })).collect();
    Ok((given, people, room))
}

pub fn responses(app: &Shared, user: &User, id: i64) -> ApiResult {
    let f = own(app, user, id)?;
    let (given, people, _room) = answers(app, id).map_err(internal)?;
    let count = given.len() as i64;
    let list: Vec<Value> = given
        .into_iter()
        .map(|r| {
            let quiz = crate::forms::score(&f.spec, &r.answers).map(|(got, max, each)| json!({ "score": got, "max": max, "each": each }));
            let who = if r.user_id > 0 { people.get(&r.user_id).cloned().unwrap_or_default() } else { r.name };
            json!({ "id": r.id, "who": who, "answers": r.answers, "created": r.created, "quiz": quiz })
        })
        .collect();
    Ok(json!({ "form": form_json(app, f, count), "responses": list }))
}

pub fn csv(app: &Shared, user: &User, id: i64, query: &str) -> Result<Response, (StatusCode, String)> {
    let f = own(app, user, id)?;
    let (given, people, _room) = answers(app, id).map_err(internal)?;
    let german = super::mail_api::query_param(query, "lang") == Some("de");
    let body = responses_csv(&f, &given, &|u| people.get(&u).cloned().unwrap_or_default(), german);
    let name: String = f.title.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, "text/csv; charset=utf-8".parse().expect("header"));
    r.headers_mut().insert(header::CONTENT_DISPOSITION, attachment_name(&format!("{}.csv", name.trim())));
    Ok(r)
}

pub fn delete_responses(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        form: i64,
        id: Option<i64>,
    }
    let b: B = parse(body)?;
    own(app, user, b.form)?;
    for t in app.store.delete_form_responses(b.form, b.id).map_err(internal)? {
        let _ = std::fs::remove_file(files_dir(app, b.form).join(t));
    }
    Ok(json!({ "ok": true }))
}

/// The form behind a link, for answering.
pub fn handle_public(app: &Shared, user: Option<User>, method: &Method, token: &str, body: &Bytes) -> ApiResult {
    let f = app.store.form_by_token(token).map_err(internal)?.ok_or_else(not_found)?;
    let org = f.spec.get("who").and_then(Value::as_str) != Some("anyone");
    let once = f.spec.get("once").and_then(Value::as_bool) == Some(true);
    let now = crate::store::now();
    match *method {
        Method::GET => {
            let answered = match &user {
                Some(u) => once && app.store.form_answered_by(f.id, u.id).map_err(internal)?,
                None => false,
            };
            // The questions are for those who may answer: a form for the
            // organisation shows them only after signing in.
            let needs = (org || once) && user.is_none();
            let spec = if needs { json!({ "color": f.spec.get("color") }) } else { crate::forms::public_spec(&f.spec) };
            Ok(json!({
                "title": f.title, "spec": spec, "open": is_open(&f.spec, now),
                "signedIn": user.is_some(), "needsSignIn": needs, "answered": answered,
                "owner": app.store.user(f.owner_id).ok().flatten().map(|u| u.name).unwrap_or_default(),
            }))
        }
        Method::POST => {
            #[derive(Deserialize)]
            struct B {
                answers: Value,
                #[serde(default)]
                name: String,
            }
            let b: B = parse(body)?;
            if !is_open(&f.spec, now) {
                return Err(bad("This form doesn't take answers any more."));
            }
            if (org || once) && user.is_none() {
                return Err((StatusCode::UNAUTHORIZED, "Please sign in to answer this form.".into()));
            }
            let mut answers = clean_answers(&f.spec, &b.answers).map_err(internal)?;
            // Uploads named in the answers: this form's, for that question, not used yet.
            let mut files = Vec::new();
            if let Some(map) = answers.as_object_mut() {
                for (qid, a) in map.iter_mut() {
                    let Some(ft) = a.get("f").and_then(Value::as_str).map(str::to_string) else { continue };
                    let ff = app.store.form_file(f.id, &ft).map_err(internal)?.filter(|x| x.response_id == 0 && x.question == *qid).ok_or_else(|| bad("The uploaded file is gone; please upload it again."))?;
                    *a = json!({ "f": ft, "name": ff.name, "size": ff.size });
                    files.push(ft);
                }
            }
            let uid = user.as_ref().map_or(0, |u| u.id);
            app.store.add_form_response(&f, uid, &b.name, &answers, &files).map_err(internal)?;
            if f.spec.get("notify").and_then(Value::as_bool) == Some(true) {
                let who = user.as_ref().map(|u| u.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| Some(crate::store::shown_name(&b.name)).filter(|n| !n.is_empty()).unwrap_or_else(|| "?".into()));
                let _ = app.store.add_activity(f.owner_id, (uid, &who), "form_response", &f.title, "", &format!("/forms/{}", f.id));
            }
            Ok(json!({ "ok": true, "thanks": f.spec.get("thanks").cloned().unwrap_or(Value::from("")), "quiz": crate::forms::quiz_result(&f.spec, &answers) }))
        }
        _ => Err(not_found()),
    }
}
