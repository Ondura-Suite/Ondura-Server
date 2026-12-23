//! The API as the Paperless apps use it (the order of calls follows Swift Paperless).

use std::net::IpAddr;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use base64::Engine;
use serde_json::{Value, json};

use crate::app::Shared;

const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

async fn raw(app: &Shared, method: Method, path: &str, query: &str, headers: &HeaderMap, body: Vec<u8>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let r = super::handle(app.clone(), method, path, query, headers, Bytes::from(body), IP).await;
    let (status, h) = (r.status(), r.headers().clone());
    let b = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
    (status, h, b.to_vec())
}

async fn call(app: &Shared, method: &str, path: &str, query: &str, headers: &HeaderMap, body: Value) -> (StatusCode, Value) {
    let mut h = headers.clone();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let body = if body.is_null() { Vec::new() } else { body.to_string().into_bytes() };
    let (s, _, b) = raw(app, Method::from_bytes(method.as_bytes()).unwrap(), path, query, &h, body).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn token_headers(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Token {token}")).unwrap());
    h.insert(header::ACCEPT, HeaderValue::from_static("application/json; version=9"));
    h
}

async fn sign_in(app: &Shared, email: &str, password: &str) -> HeaderMap {
    let (s, v) = call(app, "POST", "/api/token/", "", &HeaderMap::new(), json!({ "username": email, "password": password })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    token_headers(v["token"].as_str().unwrap())
}

fn form(fields: &[(&str, &str)], file: (&str, &[u8])) -> (HeaderMap, Vec<u8>) {
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend(format!("--B0und\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").into_bytes());
    }
    body.extend(format!("--B0und\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{}\"\r\nContent-Type: text/plain\r\n\r\n", file.0).into_bytes());
    body.extend(file.1);
    body.extend(b"\r\n--B0und--\r\n");
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("multipart/form-data; boundary=B0und"));
    (h, body)
}

async fn upload(app: &Shared, auth: &HeaderMap, fields: &[(&str, &str)], name: &str, data: &[u8]) -> Value {
    let (mut h, body) = form(fields, (name, data));
    for (k, v) in auth {
        h.insert(k, v.clone());
    }
    let (s, _, b) = raw(app, Method::POST, "/api/documents/post_document/", "", &h, body).await;
    assert_eq!(s, StatusCode::OK);
    let uuid: String = serde_json::from_slice(&b).unwrap();
    let (s, tasks) = call(app, "GET", "/api/tasks/", &format!("task_id={uuid}"), auth, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(tasks.as_array().unwrap().len(), 1);
    tasks[0].clone()
}

#[test]
fn claims_all_but_the_own_api() {
    assert!(super::claims("/api/documents/"));
    assert!(super::claims("/api"));
    assert!(!super::claims("/api/v1"));
    assert!(!super::claims("/api/v1/identity"));
    assert!(!super::claims("/apix"));
}

#[tokio::test]
async fn an_app_signs_in_and_files_documents() {
    let (app, user) = crate::app::App::test();

    // The login screen checks the address: newer API versions are refused,
    // version 9 is taken (405 on GET of the token endpoint).
    let mut h = HeaderMap::new();
    h.insert(header::ACCEPT, HeaderValue::from_static("application/json; version=10"));
    let (s, _, _) = raw(&app, Method::GET, "/api/token/", "", &h, vec![]).await;
    assert_eq!(s, StatusCode::NOT_ACCEPTABLE);
    h.insert(header::ACCEPT, HeaderValue::from_static("application/json; version=9"));
    let (s, hd, _) = raw(&app, Method::GET, "/api/token/", "", &h, vec![]).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(hd.get("X-Api-Version").unwrap(), "9");
    assert_eq!(hd.get("X-Version").unwrap(), super::VERSION);

    // Wrong password, no credentials.
    let (s, v) = call(&app, "POST", "/api/token/", "", &HeaderMap::new(), json!({ "username": user.email, "password": "nope" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["non_field_errors"].is_array());
    let (s, _) = call(&app, "GET", "/api/ui_settings/", "", &HeaderMap::new(), Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app, "GET", "/api/ui_settings/", "", &token_headers("0123456789abcdef0123"), Value::Null).await.0, StatusCode::UNAUTHORIZED);

    // Signed in: the token is an app password of the account.
    let auth = sign_in(&app, &user.email, "secret").await;
    let (s, ui) = call(&app, "GET", "/api/ui_settings/", "", &auth, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ui["user"]["id"], user.id);
    assert_eq!(ui["user"]["username"], user.email);
    assert_eq!(ui["user"]["is_superuser"], false);
    assert!(ui["permissions"].as_array().unwrap().contains(&json!("change_document")));
    // Signing in again with that app password gives the same one back.
    let token = auth.get(header::AUTHORIZATION).unwrap().to_str().unwrap().trim_start_matches("Token ").to_string();
    let (_, again) = call(&app, "POST", "/api/token/", "", &HeaderMap::new(), json!({ "username": user.email, "password": token })).await;
    assert_eq!(again["token"], token);
    // HTTP Basic works too.
    let mut basic = HeaderMap::new();
    let enc = base64::engine::general_purpose::STANDARD.encode(format!("{}:secret", user.email));
    basic.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Basic {enc}")).unwrap());
    assert_eq!(call(&app, "GET", "/api/ui_settings/", "", &basic, Value::Null).await.0, StatusCode::OK);

    // The starter set came with the first sign-in: an inbox tag and types.
    let (_, tags) = call(&app, "GET", "/api/tags/", "page_size=100000", &auth, Value::Null).await;
    let inbox = tags["results"].as_array().unwrap().iter().find(|t| t["is_inbox_tag"] == true).cloned().expect("inbox tag");
    assert!(inbox["color"].as_str().unwrap().starts_with('#'));
    assert!(inbox["matching_algorithm"].is_u64());
    assert_eq!(tags["next"], Value::Null);
    let (_, types) = call(&app, "GET", "/api/document_types/", "page_size=100000", &auth, Value::Null).await;
    assert!(types["count"].as_u64().unwrap() > 0);
    for path in ["/api/storage_paths/", "/api/saved_views/", "/api/custom_fields/", "/api/groups/"] {
        let (s, v) = call(&app, "GET", path, "page_size=100000", &auth, Value::Null).await;
        assert_eq!((s, v["count"].as_u64()), (StatusCode::OK, Some(0)), "{path}");
    }
    let (_, users) = call(&app, "GET", "/api/users/", "page_size=100000", &auth, Value::Null).await;
    assert_eq!(users["results"][0]["id"], user.id);

    // A correspondent made in the app belongs to one's archive.
    let (s, corr) = call(&app, "POST", "/api/correspondents/", "", &auth, json!({ "name": "Stadtwerke", "match": "", "matching_algorithm": 6, "is_insensitive": true })).await;
    assert_eq!(s, StatusCode::CREATED, "{corr}");
    let corr_id = corr["id"].as_i64().unwrap();
    assert_eq!(app.store.dms_label(corr_id).unwrap().unwrap().owner_id, user.id);
    let (s, c2) = call(&app, "PATCH", &format!("/api/correspondents/{corr_id}/"), "", &auth, json!({ "matching_algorithm": 1, "match": "stadtwerke" })).await;
    assert_eq!((s, c2["matching_algorithm"].as_u64(), c2["name"].as_str()), (StatusCode::OK, Some(1), Some("Stadtwerke")));

    // Upload with a title, a correspondent and a tag: a task that succeeded.
    let task = upload(&app, &auth, &[("title", "Stromrechnung"), ("correspondent", &corr_id.to_string()), ("created", "2024-05-02")], "strom.txt", "Stadtwerke Musterstadt Abschlag Strom".as_bytes()).await;
    assert_eq!(task["status"], "SUCCESS");
    let doc_id: i64 = task["related_document"].as_str().unwrap().parse().unwrap();
    let d = app.store.dms_doc(doc_id).unwrap().unwrap();
    assert_eq!((d.title.as_str(), d.correspondent, d.created.as_str()), ("Stromrechnung", corr_id, "2024-05-02"));
    let second = upload(&app, &auth, &[], "brief.txt", b"Ein Brief ohne Datum").await;
    let second_id: i64 = second["related_document"].as_str().unwrap().parse().unwrap();

    // The list as the app asks for it.
    let q = "page=1&truncate_content=true&page_size=250&full_perms=true&ordering=-created,id";
    let (s, list) = call(&app, "GET", "/api/documents/", q, &auth, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list["count"], 2);
    let first = &list["results"][0];
    assert_eq!(first["id"], second_id, "newest date first (a missing date counts as the day added)");
    assert_eq!(first["created"].as_str().unwrap().len(), 10);
    assert_eq!(first["archive_serial_number"], Value::Null);
    assert_eq!(first["owner"], user.id);
    assert_eq!(first["user_can_change"], true);
    assert!(first["tags"].as_array().unwrap().contains(&inbox["id"]));
    assert!(first["permissions"]["change"]["users"].is_array());
    // Filters and paging.
    let (_, inboxed) = call(&app, "GET", "/api/documents/", "is_in_inbox=1&page_size=10", &auth, Value::Null).await;
    assert_eq!(inboxed["count"], 2);
    let (_, by_corr) = call(&app, "GET", "/api/documents/", &format!("correspondent__id__in={corr_id}"), &auth, Value::Null).await;
    assert_eq!(by_corr["all"], json!([doc_id]));
    let (_, found) = call(&app, "GET", "/api/documents/", "title_content=abschlag", &auth, Value::Null).await;
    assert_eq!(found["count"], 1);
    let (_, dated) = call(&app, "GET", "/api/documents/", "created__date__lt=2024-06-01", &auth, Value::Null).await;
    assert_eq!(dated["all"], json!([doc_id]));
    let (_, paged) = call(&app, "GET", "/api/documents/", "page=1&page_size=1&ordering=id", &auth, Value::Null).await;
    assert!(paged["next"].as_str().unwrap().contains("/api/documents/?page_size=1&ordering=id&page=2"));
    assert_eq!(call(&app, "GET", "/api/documents/", "page=3&page_size=1", &auth, Value::Null).await.0, StatusCode::NOT_FOUND);
    let (_, ids) = call(&app, "GET", "/api/documents/", &format!("fields=id&id__in={doc_id}"), &auth, Value::Null).await;
    assert_eq!(ids["results"], json!([{ "id": doc_id }]));
    let (_, contents) = call(&app, "GET", "/api/documents/", &format!("fields=id,modified,content&id__in={doc_id}"), &auth, Value::Null).await;
    assert_eq!(contents["results"][0]["content"], "Stadtwerke Musterstadt Abschlag Strom");

    // Out of the inbox, as the app's "remove inbox tags" does it.
    let (s, changed) = call(&app, "PATCH", &format!("/api/documents/{doc_id}/"), "full_perms=true", &auth, json!({ "remove_inbox_tags": true })).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!changed["tags"].as_array().unwrap().contains(&inbox["id"]));
    // A full update keeps a missing date missing when the app sends back the stand-in.
    let stand_in = first["created"].clone();
    let (s, _) = call(&app, "PATCH", &format!("/api/documents/{second_id}/"), "", &auth, json!({ "title": "Brief", "created": stand_in, "correspondent": null, "document_type": null, "archive_serial_number": 7, "tags": [], "owner": user.id, "custom_fields": [] })).await;
    assert_eq!(s, StatusCode::OK);
    let d2 = app.store.dms_doc(second_id).unwrap().unwrap();
    assert_eq!((d2.title.as_str(), d2.created.as_str(), d2.asn, d2.tags.len()), ("Brief", "", 7, 0));
    let (_, asn) = call(&app, "GET", "/api/documents/next_asn/", "", &auth, Value::Null).await;
    assert_eq!(asn, 8);

    // Notes are the document's note.
    let (s, notes) = call(&app, "POST", &format!("/api/documents/{doc_id}/notes/"), "", &auth, json!({ "note": "bezahlt" })).await;
    assert_eq!((s, notes[0]["note"].as_str()), (StatusCode::OK, Some("bezahlt")));
    let (_, notes) = call(&app, "POST", &format!("/api/documents/{doc_id}/notes/"), "", &auth, json!({ "note": "am 3.5." })).await;
    assert_eq!(notes[0]["note"], "bezahlt\n\nam 3.5.");
    let (_, notes) = call(&app, "DELETE", &format!("/api/documents/{doc_id}/notes/"), "id=1", &auth, Value::Null).await;
    assert_eq!(notes, json!([]));

    // The file, with a checksum the app can ask again with.
    let (s, hd, data) = raw(&app, Method::GET, &format!("/api/documents/{doc_id}/download/"), "", &auth, vec![]).await;
    assert_eq!((s, data.as_slice()), (StatusCode::OK, "Stadtwerke Musterstadt Abschlag Strom".as_bytes()));
    let mut again = auth.clone();
    again.insert(header::IF_NONE_MATCH, hd.get(header::ETAG).unwrap().clone());
    assert_eq!(raw(&app, Method::GET, &format!("/api/documents/{doc_id}/preview/"), "", &again, vec![]).await.0, StatusCode::NOT_MODIFIED);
    let (s, meta) = call(&app, "GET", &format!("/api/documents/{doc_id}/metadata/"), "", &auth, Value::Null).await;
    assert_eq!((s, meta["original_filename"].as_str()), (StatusCode::OK, Some("strom.txt")));

    // Bulk edit and the recycle bin.
    let (s, _) = call(&app, "POST", "/api/documents/bulk_edit/", "", &auth, json!({ "documents": [doc_id, second_id], "method": "add_tag", "parameters": { "tag": inbox["id"] } })).await;
    assert_eq!(s, StatusCode::OK);
    assert!(app.store.dms_doc(second_id).unwrap().unwrap().tags.contains(&inbox["id"].as_i64().unwrap()));
    assert_eq!(call(&app, "DELETE", &format!("/api/documents/{second_id}/"), "", &auth, Value::Null).await.0, StatusCode::NO_CONTENT);
    let (_, bin) = call(&app, "GET", "/api/trash/", "page=1&page_size=100000", &auth, Value::Null).await;
    assert_eq!(bin["all"], json!([second_id]));
    assert_eq!(call(&app, "POST", "/api/trash/", "", &auth, json!({ "action": "restore", "documents": [second_id] })).await.0, StatusCode::OK);
    assert_eq!(app.store.dms_doc(second_id).unwrap().unwrap().deleted, 0);
}

#[tokio::test]
async fn shared_archives_show_up_with_their_rights() {
    let (app, owner) = crate::app::App::test();
    let anna = app.store.create_user("anna@example.com", "Anna Berg", "pw-pw-pw-1", "user").unwrap();
    let tag = app.store.dms_save_label(owner.id, 0, "tag", "Steuer", "#d64545", "", "auto", true, false).unwrap();
    let id = crate::dms::file_document(&app, owner.id, owner.id, "bescheid.txt", "text/plain", b"Finanzamt Bescheid", "upload").unwrap();
    app.store.dms_update(id, &crate::dms::Update { tags: Some(vec![tag]), ..Default::default() }).unwrap();
    let auth = sign_in(&app, "anna@example.com", "pw-pw-pw-1").await;

    // Nothing shared: nothing seen.
    assert_eq!(call(&app, "GET", &format!("/api/documents/{id}/"), "", &auth, Value::Null).await.0, StatusCode::NOT_FOUND);

    // Shared to read: listed, labelled with the owner's name, not changeable.
    app.store.dms_share(owner.id, 0, anna.id, false).unwrap();
    let (_, list) = call(&app, "GET", "/api/documents/", "", &auth, Value::Null).await;
    assert_eq!(list["all"], json!([id]));
    assert_eq!(list["results"][0]["user_can_change"], false);
    assert_eq!(list["results"][0]["permissions"]["view"]["users"], json!([anna.id]));
    let (_, tags) = call(&app, "GET", "/api/tags/", "", &auth, Value::Null).await;
    let steuer = tags["results"].as_array().unwrap().iter().find(|t| t["id"] == tag).unwrap();
    assert_eq!(steuer["name"], "Steuer (Niklas Linz)");
    assert_eq!(steuer["user_can_change"], false);
    assert_eq!(call(&app, "PATCH", &format!("/api/documents/{id}/"), "", &auth, json!({ "title": "x" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "PATCH", &format!("/api/tags/{tag}/"), "", &auth, json!({ "name": "x" })).await.0, StatusCode::FORBIDDEN);
    let (_, users) = call(&app, "GET", "/api/users/", "", &auth, Value::Null).await;
    assert_eq!(users["count"], 2);

    // Allowed to file: changes go through; the owner's name stays off the label.
    app.store.dms_share(owner.id, 0, anna.id, true).unwrap();
    let (s, t) = call(&app, "PATCH", &format!("/api/tags/{tag}/"), "", &auth, json!({ "name": "Steuern (Niklas Linz)" })).await;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert_eq!(app.store.dms_label(tag).unwrap().unwrap().name, "Steuern");
    let (s, d) = call(&app, "PATCH", &format!("/api/documents/{id}/"), "", &auth, json!({ "title": "Steuerbescheid" })).await;
    assert_eq!((s, d["title"].as_str()), (StatusCode::OK, Some("Steuerbescheid")));
    // What Anna uploads goes into her own archive.
    let task = upload(&app, &auth, &[], "annas.txt", b"Annas eigener Brief").await;
    let hers: i64 = task["related_document"].as_str().unwrap().parse().unwrap();
    assert_eq!(app.store.dms_doc(hers).unwrap().unwrap().owner_id, anna.id);
    let (_, list) = call(&app, "GET", "/api/documents/", &format!("owner__id={}", anna.id), &auth, Value::Null).await;
    assert_eq!(list["all"], json!([hers]));
}

/// The ids of a list, in its order.
async fn listed(app: &Shared, auth: &HeaderMap, query: &str) -> Vec<i64> {
    let (s, v) = call(app, "GET", "/api/documents/", query, auth, Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{query}: {v}");
    assert_eq!(v["count"].as_u64().unwrap() as usize, v["all"].as_array().unwrap().len(), "{query}");
    v["all"].as_array().unwrap().iter().map(|id| id.as_i64().unwrap()).collect()
}

/// What the database can't tell just now is never told as "not there" or
/// "signed out": the apps would forget it, or their sign-in.
#[tokio::test]
async fn failures_are_not_answers() {
    let (app, user) = crate::app::App::test();
    let auth = sign_in(&app, &user.email, "secret").await;
    let id = crate::dms::file_document(&app, user.id, user.id, "a.txt", "text/plain", b"Text", "upload").unwrap();
    let doc = format!("/api/documents/{id}/");
    let take = |from: &str, to: &str| app.store.db().execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}")).unwrap();

    take("app_passwords", "away");
    for (method, path, body) in [("GET", "/api/documents/", Value::Null), ("GET", doc.as_str(), Value::Null), ("POST", "/api/token/", json!({ "username": user.email, "password": "secret" }))] {
        let (s, h, b) = raw(&app, Method::from_bytes(method.as_bytes()).unwrap(), path, "", &auth, if body.is_null() { vec![] } else { body.to_string().into_bytes() }).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{path}: {}", String::from_utf8_lossy(&b));
        assert!(h.contains_key(header::RETRY_AFTER) && !h.contains_key(header::WWW_AUTHENTICATE));
    }
    take("away", "app_passwords");

    let bulk = json!({ "documents": [id], "method": "delete", "parameters": {} });
    let asks = [
        ("dms_docs", "GET", "/api/documents/".to_string(), Value::Null),
        ("dms_docs", "GET", doc.clone(), Value::Null),
        ("dms_docs", "GET", format!("{doc}download/"), Value::Null),
        ("dms_docs", "GET", format!("{doc}thumb/"), Value::Null),
        ("dms_docs", "GET", format!("{doc}notes/"), Value::Null),
        ("dms_docs", "PATCH", doc.clone(), json!({ "title": "x" })),
        ("dms_docs", "DELETE", doc.clone(), Value::Null),
        ("dms_docs", "POST", "/api/documents/bulk_edit/".into(), bulk),
        ("dms_docs", "GET", "/api/trash/".into(), Value::Null),
        ("dms_labels", "GET", "/api/tags/".into(), Value::Null),
        ("dms_labels", "GET", "/api/correspondents/1/".into(), Value::Null),
        ("dms_shares", "GET", "/api/documents/".into(), Value::Null),
        ("dms_shares", "GET", "/api/users/".into(), Value::Null),
    ];
    for (table, method, path, body) in asks {
        take(table, "away");
        let (s, _, b) = raw(&app, Method::from_bytes(method.as_bytes()).unwrap(), &path, "", &auth, if body.is_null() { vec![] } else { body.to_string().into_bytes() }).await;
        take("away", table);
        let b = String::from_utf8_lossy(&b);
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{method} {path} without {table}: {b}");
        assert!(!b.contains("dms_") && !b.contains("SELECT"), "{b}");
    }
    assert_eq!(listed(&app, &auth, "").await, [id]);
}

#[tokio::test]
async fn lists_are_filtered_and_sorted() {
    let (app, user) = crate::app::App::test();
    let s = &app.store;
    let auth = sign_in(&app, &user.email, "secret").await;
    let label = |kind: &str, name: &str, inbox: bool| s.dms_save_label(user.id, 0, kind, name, "", "", "none", true, inbox).unwrap();
    let (red, blue) = (label("tag", "Rot", false), label("tag", "Blau", false));
    let (bank, power, bill) = (label("correspondent", "bank", false), label("correspondent", "Stadtwerke", false), label("type", "Rechnung", false));
    // Its date, its labels, its number, and when it was added.
    let paper = |title: &str, text: &str, date: &str, (correspondent, doc_type): (i64, i64), tags: Vec<i64>, asn: i64, added: i64| {
        let id = s.dms_add(user.id, user.id, "scan.txt", if asn == 10 { "application/pdf" } else { "text/plain" }, 3, title, "upload").unwrap();
        s.dms_set_text(id, text, "ready").unwrap();
        let u = crate::dms::Update { title: Some(title.into()), created: Some(date.into()), correspondent: Some(correspondent), doc_type: Some(doc_type), tags: Some(tags), asn: Some(asn), note: Some(if asn == 3 { "bezahlt".into() } else { String::new() }) };
        s.dms_update(id, &u).unwrap();
        s.db().execute("UPDATE dms_docs SET added = ?2, modified = ?2 WHERE id = ?1", [id, added]).unwrap();
        id
    };
    let a = paper("Abrechnung", "Abschlag Strom", "2024-03-05", (bank, bill), vec![red], 10, 1_710_113_400); // 2024-03-10 23:30
    let b = paper("Vertrag 100%", "Laufzeit zwei Jahre", "", (0, 0), vec![red, blue], 0, 1_704_067_199); // 2023-12-31 23:59:59
    let inbox = label("tag", "Eingang", true);
    let c = paper("ueber_uns", "Strom und Gas", "2023-12-31", (power, bill), vec![blue, inbox], 3, 1_704_067_200); // 2024-01-01 00:00
    let d = paper("Zeugnis", "", "2010-07-01", (bank, 0), vec![], 7, 1_704_153_600); // 2024-01-02
    let all = vec![a, b, c, d];

    let (one, two) = (format!("{red},{blue}"), format!("{bank},{power}"));
    for (query, want) in [
        (String::new(), all.clone()),
        (format!("id={b}"), vec![b]),
        (format!("id__in={a},{c},999999"), vec![a, c]),
        (format!("correspondent__id={bank}"), vec![a, d]),
        (format!("correspondent__id__in={two}"), vec![a, c, d]),
        (format!("correspondent__id__none={bank}"), vec![b, c]),
        ("correspondent__isnull=1".into(), vec![b]),
        ("correspondent__isnull=false".into(), vec![a, c, d]),
        (format!("document_type__id={bill}"), vec![a, c]),
        (format!("document_type__id__none={bill}"), vec![b, d]),
        ("document_type__isnull=true".into(), vec![b, d]),
        (format!("tags__id={blue}"), vec![b, c]),
        (format!("tags__id__all={one}"), vec![b]),
        (format!("tags__id__in={one}"), vec![a, b, c]),
        (format!("tags__id__none={red}"), vec![c, d]),
        ("is_tagged=1".into(), vec![a, b, c]),
        ("is_tagged=0".into(), vec![d]),
        ("is_in_inbox=1".into(), vec![c]),
        ("is_in_inbox=0".into(), vec![a, b, d]),
        ("archive_serial_number=10".into(), vec![a]),
        ("archive_serial_number__isnull=1".into(), vec![b]),
        ("archive_serial_number__gt=3".into(), vec![a, d]),
        ("archive_serial_number__lte=7".into(), vec![c, d]),
        (format!("owner__id={}", user.id), all.clone()),
        (format!("owner__id__none={}", user.id), vec![]),
        ("owner__isnull=1".into(), vec![]),
        // A document without a date has the day it was added.
        ("created__date__gte=2023-12-31".into(), vec![a, b, c]),
        ("created__gt=2023-12-31".into(), vec![a]),
        ("created__lt=2023-12-31T10:00:00Z".into(), vec![d]),
        ("created__year=2023&created__month=12&created__day=31".into(), vec![b, c]),
        ("created__day=5".into(), vec![a]),
        ("added__date__lte=2023-12-31".into(), vec![b]),
        ("added__date__gt=2024-01-01&added__month=3".into(), vec![a]),
        ("modified__date__lt=2024-01-02".into(), vec![b, c]),
        ("title__icontains=VERTRAG".into(), vec![b]),
        ("title_content=strom".into(), vec![a, c]),
        ("title_content=strom%20gas".into(), vec![c]),
        ("title_content=bezahlt".into(), vec![c]),
        ("title_content=100%25".into(), vec![b]),
        ("title__icontains=_".into(), vec![c]),
        ("content__icontains=laufzeit".into(), vec![b]),
        ("original_filename__icontains=SCAN".into(), all.clone()),
        ("mime_type=application/pdf".into(), vec![a]),
        ("storage_path__isnull=1&has_custom_fields=0".into(), all.clone()),
        ("storage_path__id__in=1".into(), vec![]),
        // Not a filter, or one without a value: none.
        ("full_perms=true&whatever=1&created__week=3".into(), all.clone()),
        ("correspondent__id=&tags__id__all=&created__date__gt=&id__in=".into(), all.clone()),
        // Nothing has a number that isn't one.
        ("correspondent__id=x".into(), vec![]),
        ("tags__id__in=x".into(), vec![]),
        ("created__year=99999999999999999999".into(), vec![]),
    ] {
        assert_eq!(listed(&app, &auth, &format!("ordering=id&{query}")).await, want, "{query}");
    }
    for (order, want) in [
        ("-created", [a, c, b, d]),
        ("created", [d, b, c, a]),
        ("", [a, c, b, d]),
        ("nonsense", [a, c, b, d]),
        ("-added", [a, d, c, b]),
        ("title", [a, c, b, d]),
        ("correspondent__name,id", [b, a, d, c]),
        ("document_type__name", [d, b, c, a]),
        ("archive_serial_number", [b, c, d, a]),
        ("-num_notes,-id", [c, d, b, a]),
        ("owner,mime_type,modified,title,added,id", [a, b, c, d]),
    ] {
        assert_eq!(listed(&app, &auth, &format!("ordering={order}")).await, want, "{order}");
    }
    let many = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let over = vec!["id__in=1"; super::MOST_FILTERS + 1].join("&");
    for refused in ["created__date__gt=yesterday", "added__lt=2024-13-01", &format!("id__in={}", many(super::MOST_IDS + 1)), &format!("tags__id__all={}", many(crate::dms::MAX_TAGS + 1)), &over] {
        assert_eq!(call(&app, "GET", "/api/documents/", refused, &auth, Value::Null).await.0, StatusCode::BAD_REQUEST, "{refused:.60}");
    }

    // Labels by name, with the number of their documents.
    let (_, v) = call(&app, "GET", "/api/tags/", "name__icontains=b", &auth, Value::Null).await;
    assert_eq!((v["all"].clone(), v["results"][0]["document_count"].clone()), (json!([blue]), json!(2)));
    let (_, v) = call(&app, "GET", &format!("/api/correspondents/{bank}/"), "", &auth, Value::Null).await;
    assert_eq!((v["name"].as_str(), v["document_count"].as_u64()), (Some("bank"), Some(2)));
    let (_, v) = call(&app, "GET", "/api/statistics/", "", &auth, Value::Null).await;
    assert_eq!((v["documents_total"].as_u64(), v["documents_inbox"].as_u64(), v["inbox_tag"].as_i64(), v["tag_count"].as_u64(), v["current_asn"].as_u64()), (Some(4), Some(1), Some(inbox), Some(3), Some(10)));
    let (_, v) = call(&app, "GET", "/api/search/autocomplete/", "term=A&limit=1", &auth, Value::Null).await;
    assert_eq!(v, json!(["abrechnung"]));
}

/// However many are asked for, an answer describes some; the next page has
/// the others.
#[tokio::test]
async fn one_answer_has_an_end() {
    let (app, user) = crate::app::App::test();
    let auth = sign_in(&app, &user.email, "secret").await;
    let ids: Vec<i64> = (0..12)
        .map(|i| {
            let id = app.store.dms_add(user.id, user.id, &format!("{i}.txt"), "text/plain", 3, "x", "upload").unwrap();
            app.store.dms_set_text(id, &format!("{i} {}", "Wörter ".repeat(150)), "ready").unwrap();
            id
        })
        .collect();
    let (mut seen, mut query, mut whole) = (Vec::new(), "ordering=id&page_size=100000".to_string(), 0);
    loop {
        let (s, v) = call(&app, "GET", "/api/documents/", &query, &auth, Value::Null).await;
        assert_eq!((s, v["count"].as_u64()), (StatusCode::OK, Some(12)));
        let page = v["results"].as_array().unwrap();
        assert!(page.len() <= super::MOST_DOCS as usize);
        let long = page.iter().filter(|d| d["content"].as_str().unwrap().chars().count() > super::SHORT_TEXT).count();
        // 2,000 bytes of whole texts, of 1,200 each: the first only.
        assert_eq!((long, page.iter().all(|d| d["content"].as_str().unwrap().chars().count() >= super::SHORT_TEXT)), (1, true));
        whole += long;
        seen.extend(page.iter().map(|d| d["id"].as_i64().unwrap()));
        match v["next"].as_str() {
            Some(next) => query = next.split_once('?').unwrap().1.to_string(),
            None => break,
        }
    }
    assert_eq!((seen, whole), (ids.clone(), 3));
    // A single one is told whole.
    let (_, v) = call(&app, "GET", &format!("/api/documents/{}/", ids[4]), "", &auth, Value::Null).await;
    assert_eq!(v["content"].as_str().unwrap().chars().count(), 2 + 7 * 150);
    // Only the numbers: all at once.
    let (_, v) = call(&app, "GET", "/api/documents/", "ordering=id&page_size=100000&fields=id", &auth, Value::Null).await;
    assert_eq!((v["results"].as_array().unwrap().len(), v["next"].clone()), (12, Value::Null));
    for (query, code) in [("page=0", StatusCode::OK), ("page=9223372036854775807", StatusCode::NOT_FOUND), ("page=-3&page_size=-1", StatusCode::OK), ("page=99999999999999999999", StatusCode::OK)] {
        assert_eq!(call(&app, "GET", "/api/documents/", query, &auth, Value::Null).await.0, code, "{query}");
    }
}

#[tokio::test]
async fn who_else_sees_it_is_the_owners_to_know() {
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    let [anna, ben, carl] = ["anna", "ben", "carl"].map(|n| s.create_user(&format!("{n}@example.com"), n, "pw-pw-pw-1", "user").unwrap());
    let id = crate::dms::file_document(&app, owner.id, owner.id, "a.txt", "text/plain", b"Text", "upload").unwrap();
    let alone = crate::dms::file_document(&app, owner.id, owner.id, "b.txt", "text/plain", b"Alone", "upload").unwrap();
    s.dms_share(owner.id, 0, anna.id, false).unwrap();
    s.dms_share(owner.id, 0, ben.id, true).unwrap();
    s.dms_share(owner.id, alone, carl.id, true).unwrap();
    let mut told = Vec::new();
    for (who, password) in [(&owner, "secret"), (&anna, "pw-pw-pw-1"), (&ben, "pw-pw-pw-1"), (&carl, "pw-pw-pw-1")] {
        let auth = sign_in(&app, &who.email, password).await;
        let (_, v) = call(&app, "GET", "/api/documents/", "ordering=id", &auth, Value::Null).await;
        for d in v["results"].as_array().unwrap() {
            let (_, single) = call(&app, "GET", &format!("/api/documents/{}/", d["id"]), "", &auth, Value::Null).await;
            assert_eq!(single["permissions"], d["permissions"]);
            told.push((who.id, d["id"].as_i64().unwrap(), d["permissions"]["view"]["users"].clone(), d["permissions"]["change"]["users"].clone(), d["user_can_change"] == true));
        }
    }
    assert_eq!(
        told,
        [
            (owner.id, id, json!([anna.id]), json!([ben.id]), true),
            (owner.id, alone, json!([anna.id]), json!([ben.id, carl.id]), true),
            (anna.id, id, json!([anna.id]), json!([]), false),
            (anna.id, alone, json!([anna.id]), json!([]), false),
            (ben.id, id, json!([]), json!([ben.id]), true),
            (ben.id, alone, json!([]), json!([ben.id]), true),
            (carl.id, alone, json!([]), json!([carl.id]), true),
        ]
    );
}

/// Many documents at once: all of them, or none.
#[tokio::test]
async fn many_at_once_are_changed_together() {
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let auth = sign_in(&app, &owner.email, "secret").await;
    let tag = s.dms_save_label(owner.id, 0, "tag", "Rot", "", "", "none", true, false).unwrap();
    let sender = s.dms_save_label(owner.id, 0, "correspondent", "Bank", "", "", "none", true, false).unwrap();
    let file = |by: i64, name: &str| s.dms_add(by, by, name, "text/plain", 3, name, "upload").unwrap();
    let (a, b, hers) = (file(owner.id, "a"), file(owner.id, "b"), file(anna.id, "c"));
    let edit = async |ids: Value, method: &str, parameters: Value| call(&app, "POST", "/api/documents/bulk_edit/", "", &auth, json!({ "documents": ids, "method": method, "parameters": parameters })).await.0;
    let state = |id: i64| {
        let d = s.dms_doc(id).unwrap().unwrap();
        (d.tags, d.correspondent, d.deleted > 0)
    };

    for (ids, method, parameters, code) in [
        (json!([a, hers]), "add_tag", json!({ "tag": tag }), StatusCode::NOT_FOUND),
        (json!([a, 999_999]), "delete", json!({}), StatusCode::NOT_FOUND),
        (json!([a, "x"]), "delete", json!({}), StatusCode::BAD_REQUEST),
        (json!(vec![a; super::MOST_IDS + 1]), "delete", json!({}), StatusCode::BAD_REQUEST),
        (json!([a]), "add_tag", json!({ "tag": "x" }), StatusCode::BAD_REQUEST),
        (json!([a]), "add_tag", json!({ "tag": 999_999 }), StatusCode::BAD_REQUEST),
        // Nothing the archive does: said, instead of "OK".
        (json!([a]), "set_permissions", json!({ "set_permissions": {} }), StatusCode::BAD_REQUEST),
        (json!([a]), "rotate", json!({ "degrees": 90 }), StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(edit(ids.clone(), method, parameters).await, code, "{method} {ids:.60}");
        assert_eq!((state(a), state(hers)), ((vec![], 0, false), (vec![], 0, false)), "{method}");
    }
    // Numbers as text, and one named twice.
    assert_eq!(edit(json!([a, b.to_string(), a]), "modify_tags", json!({ "add_tags": [tag], "remove_tags": [] })).await, StatusCode::OK);
    assert_eq!(edit(json!([a, b]), "set_correspondent", json!({ "correspondent": sender.to_string() })).await, StatusCode::OK);
    assert_eq!((state(a), state(b)), ((vec![tag], sender, false), (vec![tag], sender, false)));
    assert_eq!(edit(json!([b]), "set_correspondent", json!({ "correspondent": null })).await, StatusCode::OK);
    assert_eq!(edit(json!([a, b]), "remove_tag", json!({ "tag": tag })).await, StatusCode::OK);
    assert_eq!((state(a), state(b)), ((vec![], sender, false), (vec![], 0, false)));

    // The bin: only what is in it, and for good only one's own.
    let bin = async |action: &str, ids: Value, auth: &HeaderMap| call(&app, "POST", "/api/trash/", "", auth, json!({ "action": action, "documents": ids })).await.0;
    assert_eq!(edit(json!([a]), "delete", json!({})).await, StatusCode::OK);
    assert_eq!(bin("empty", json!([a, b]), &auth).await, StatusCode::FORBIDDEN);
    s.dms_share(owner.id, 0, anna.id, true).unwrap();
    let annas = sign_in(&app, "anna@example.com", "pw-pw-pw-1").await;
    assert_eq!(bin("empty", json!([a]), &annas).await, StatusCode::FORBIDDEN);
    assert_eq!(bin("empty", json!([]), &annas).await, StatusCode::OK);
    assert_eq!((state(a).2, state(b).2), (true, false));
    assert_eq!(bin("restore", json!([a]), &annas).await, StatusCode::OK);
    assert_eq!((state(a).2, edit(json!([a]), "delete", json!({})).await), (false, StatusCode::OK));
    assert_eq!(bin("empty", json!([]), &auth).await, StatusCode::OK);
    assert!(s.dms_doc(a).unwrap().is_none() && s.dms_doc(b).unwrap().is_some());
}

#[tokio::test]
async fn an_upload_is_kept_whatever_else_is_said() {
    let (app, user) = crate::app::App::test();
    let s = &app.store;
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let auth = sign_in(&app, &user.email, "secret").await;
    let tag = s.dms_save_label(user.id, 0, "tag", "Rot", "", "", "none", true, false).unwrap();
    let hers = s.dms_save_label(anna.id, 0, "correspondent", "Annas Bank", "", "", "none", true, false).unwrap();
    let task = upload(&app, &auth, &[("title", "Brief"), ("correspondent", &hers.to_string()), ("tags", &format!("{tag},999999")), ("created", "gestern")], "b.txt", b"Text").await;
    let d = s.dms_doc(task["related_document"].as_str().unwrap().parse().unwrap()).unwrap().unwrap();
    assert_eq!((d.title.as_str(), d.correspondent, d.created.as_str()), ("Brief", 0, ""));
    assert!(d.tags.contains(&tag));

    // What the app hears of its uploads: the newest hundred, whatever
    // others upload meanwhile. (Other tests' accounts have the same numbers.)
    for n in 0..150 {
        super::remember(anna.id, super::Task::done("x.txt", n));
    }
    let of = async |auth: &HeaderMap, query: &str| call(&app, "GET", "/api/tasks/", query, auth, Value::Null).await.1.as_array().unwrap().len();
    let annas = sign_in(&app, "anna@example.com", "pw-pw-pw-1").await;
    let uuid = task["task_id"].as_str().unwrap();
    let this = format!("task_id={uuid}");
    assert_eq!((of(&annas, "").await, of(&annas, &this).await, of(&auth, &this).await), (super::MOST_TASKS, 0, 1));
    // One's own can be put aside, others' can't.
    let ack = async |auth: &HeaderMap, id: &Value| call(&app, "POST", "/api/tasks/acknowledge/", "", auth, json!({ "tasks": [id] })).await.1["result"].clone();
    assert_eq!((ack(&annas, &task["id"]).await, ack(&auth, &task["id"]).await), (json!(0), json!(1)));
    assert_eq!((of(&auth, &format!("{this}&acknowledged=false")).await, of(&auth, &format!("{this}&acknowledged=1")).await), (0, 1));
}
