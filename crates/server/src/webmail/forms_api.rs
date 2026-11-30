//! Forms and surveys (see [`crate::forms`]).
//!
//! Signed in: `GET /forms`, `POST /forms` (`{ id?, title, spec }`), `POST
//! /forms/delete` (`{ id }`), `GET /forms/<id>/responses`, `GET
//! /forms/<id>/csv`, `POST /forms/responses/delete` (`{ form, id? }`).
//! Through the link, signed in or not: `GET /form/<token>` and `POST
//! /form/<token>` (`{ answers, name? }`).

use axum::body::Bytes;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiResult, bad, internal, not_found, parse};
use crate::app::Shared;
use crate::forms::{Form, clean_answers, is_open, responses_csv};
use crate::store::User;

fn form_json(app: &Shared, f: &Form) -> Value {
    json!({
        "id": f.id, "title": f.title, "spec": f.spec, "token": f.token,
        "url": format!("https://{}/forms/f/{}", app.hostname(), f.token),
        "responses": app.store.form_response_count(f.id).unwrap_or(0),
        "created": f.created, "updated": f.updated,
    })
}

fn own(app: &Shared, user: &User, id: i64) -> Result<Form, (StatusCode, String)> {
    app.store.form(id).map_err(internal)?.filter(|f| f.owner_id == user.id).ok_or_else(not_found)
}

pub fn list(app: &Shared, user: &User) -> ApiResult {
    let forms = app.store.forms_of(user.id).map_err(internal)?;
    Ok(json!({ "forms": forms.iter().map(|f| form_json(app, f)).collect::<Vec<_>>() }))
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
            app.store.update_form(id, &b.title, &b.spec).map_err(|e| bad(e.to_string()))?;
            app.store.form(id).map_err(internal)?.ok_or_else(not_found)?
        }
        None => app.store.add_form(user.id, &b.title, &b.spec).map_err(|e| bad(e.to_string()))?,
    };
    Ok(form_json(app, &f))
}

pub fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    own(app, user, b.id)?;
    app.store.delete_form(b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

fn name_of(app: &Shared, id: i64) -> String {
    app.store.user(id).ok().flatten().map(|u| if u.name.is_empty() { u.email } else { format!("{} <{}>", u.name, u.email) }).unwrap_or_default()
}

pub fn responses(app: &Shared, user: &User, id: i64) -> ApiResult {
    let f = own(app, user, id)?;
    let rs = app.store.form_responses(id).map_err(internal)?;
    let list: Vec<Value> = rs.iter().map(|r| json!({ "id": r.id, "who": if r.user_id > 0 { name_of(app, r.user_id) } else { r.name.clone() }, "answers": r.answers, "created": r.created })).collect();
    Ok(json!({ "form": form_json(app, &f), "responses": list }))
}

pub fn csv(app: &Shared, user: &User, id: i64, query: &str) -> Response {
    let Ok(f) = own(app, user, id) else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(rs) = app.store.form_responses(id) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    let german = super::mail_api::query_param(query, "lang") == Some("de");
    let body = responses_csv(&f, &rs, &|u| name_of(app, u), german);
    let name: String = f.title.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
    let mut r = (StatusCode::OK, body).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, "text/csv; charset=utf-8".parse().expect("header"));
    if let Ok(v) = format!("attachment; filename=\"{}.csv\"", name.trim()).parse() {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

pub fn delete_responses(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        form: i64,
        id: Option<i64>,
    }
    let b: B = parse(body)?;
    own(app, user, b.form)?;
    app.store.delete_form_responses(b.form, b.id).map_err(internal)?;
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
            let mut spec = f.spec.clone();
            if let Some(o) = spec.as_object_mut() {
                o.remove("notify");
            }
            Ok(json!({
                "title": f.title, "spec": spec, "open": is_open(&f.spec, now),
                "signedIn": user.is_some(), "needsSignIn": (org || once) && user.is_none(), "answered": answered,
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
            if let Some(u) = &user
                && once
                && app.store.form_answered_by(f.id, u.id).map_err(internal)?
            {
                return Err(bad("You have answered this form already."));
            }
            let answers = clean_answers(&f.spec, &b.answers).map_err(|e| bad(e.to_string()))?;
            let uid = user.as_ref().map_or(0, |u| u.id);
            app.store.add_form_response(f.id, uid, &b.name, &answers).map_err(|e| bad(e.to_string()))?;
            if f.spec.get("notify").and_then(Value::as_bool) == Some(true) {
                let who = user.as_ref().map(|u| u.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| if b.name.trim().is_empty() { "?".into() } else { b.name.trim().to_string() });
                let _ = app.store.add_activity(f.owner_id, (uid, &who), "form_response", &f.title, "", &format!("/forms/{}", f.id));
            }
            Ok(json!({ "ok": true, "thanks": f.spec.get("thanks").cloned().unwrap_or(Value::from("")) }))
        }
        _ => Err(not_found()),
    }
}
