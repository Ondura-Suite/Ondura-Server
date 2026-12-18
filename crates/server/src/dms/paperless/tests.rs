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
    // The same file again: the task fails the way Paperless reports duplicates.
    let dup = upload(&app, &auth, &[], "copy.txt", "Stadtwerke Musterstadt Abschlag Strom".as_bytes()).await;
    assert_eq!(dup["status"], "FAILURE");
    assert_eq!(dup["result"], format!("copy.txt: Not consuming copy.txt: It is a duplicate of Stromrechnung (#{doc_id})."));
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
