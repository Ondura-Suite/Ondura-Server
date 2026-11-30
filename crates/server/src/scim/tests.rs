//! SCIM through the HTTP router, with the requests Microsoft Entra ID sends.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::app::{App, Shared};

async fn call(app: &Shared, method: &str, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header("Content-Type", "application/scim+json");
    if !token.is_empty() {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let req = req.body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) }).unwrap();
    let resp = crate::http::router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn entra_provisioning() {
    let (app, admin) = App::test();
    let (s, _) = call(&app, "GET", "/scim/v2/Users", "x", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let token = super::new_token();
    app.update_settings(&crate::app::SettingsOverrides { scim: Some(super::ScimSettings { enabled: true, token_hash: super::hash_token(&token) }), ..Default::default() }).unwrap();
    let (s, _) = call(&app, "GET", "/scim/v2/Users", "wrong", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Entra first looks the person up, then creates them.
    let (s, v) = call(&app, "GET", "/scim/v2/Users?filter=userName+eq+%22max%40example.com%22", &token, Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["totalResults"], 0);
    let (s, v) = call(
        &app,
        "POST",
        "/scim/v2/Users",
        &token,
        json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User", "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User"],
            "externalId": "a1b2", "userName": "max@example.com", "active": true, "displayName": "Max Muster",
            "emails": [{ "primary": true, "type": "work", "value": "max@example.com" }],
            "name": { "formatted": "Max Muster", "familyName": "Muster", "givenName": "Max" },
            "title": "Einkauf", "phoneNumbers": [{ "type": "work", "value": "+49 1" }, { "type": "mobile", "value": "+49 2" }],
            "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User": { "department": "Finanzen", "manager": { "value": admin.id.to_string() } },
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["externalId"], "a1b2");
    let max = app.store.user_by_email("max@example.com").unwrap().unwrap();
    assert_eq!(max.name, "Max Muster");
    let p = app.store.profile(max.id).unwrap();
    assert_eq!((p.title.as_str(), p.department.as_str(), p.phone.as_str(), p.mobile.as_str()), ("Einkauf", "Finanzen", "+49 1", "+49 2"));
    assert_eq!(p.manager, admin.email);
    let (s, _) = call(&app, "POST", "/scim/v2/Users", &token, json!({ "userName": "max@example.com" })).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, v) = call(&app, "GET", "/scim/v2/Users?filter=externalId+eq+%22a1b2%22", &token, Value::Null).await;
    assert_eq!(v["Resources"][0]["userName"], "max@example.com");

    // Changes the way Entra sends them, then switching off.
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/scim/v2/Users/{id}"),
        &token,
        json!({ "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"], "Operations": [
            { "op": "Replace", "path": "title", "value": "Leitung Einkauf" },
            { "op": "Replace", "path": "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User:department", "value": "Einkauf" },
            { "op": "Replace", "path": "name.givenName", "value": "Maximilian" },
            { "op": "Add", "path": "phoneNumbers[type eq \"mobile\"].value", "value": "+49 3" },
        ]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["title"], "Leitung Einkauf");
    assert_eq!(app.store.user(max.id).unwrap().unwrap().name, "Maximilian Muster");
    assert_eq!(app.store.profile(max.id).unwrap().mobile, "+49 3");
    let (s, _) = call(&app, "PATCH", &format!("/scim/v2/Users/{id}"), &token, json!({ "Operations": [{ "op": "Replace", "path": "active", "value": "False" }] })).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!app.store.user(max.id).unwrap().unwrap().enabled);
    let (_, v) = call(&app, "PATCH", &format!("/scim/v2/Users/{id}"), &token, json!({ "Operations": [{ "op": "Replace", "value": { "active": true, "userName": "maximilian@example.com" } }] })).await;
    assert_eq!(v["active"], true);
    assert_eq!(v["userName"], "maximilian@example.com");
    assert_eq!(app.store.resolve_address("max@example.com").unwrap().map(|(i, _)| i), Some(max.id));

    // Groups become distribution lists.
    let (s, g) = call(&app, "POST", "/scim/v2/Groups", &token, json!({ "displayName": "Team Einkauf", "externalId": "g1", "members": [{ "value": id }] })).await;
    assert_eq!(s, StatusCode::CREATED, "{g}");
    let gid = g["id"].as_str().unwrap().to_string();
    assert_eq!(g["emails"][0]["value"], "team-einkauf@example.com");
    assert_eq!(app.store.group_members(gid.parse().unwrap()).unwrap(), vec!["maximilian@example.com".to_string()]);
    let (s, _) = call(&app, "PATCH", &format!("/scim/v2/Groups/{gid}"), &token, json!({ "Operations": [{ "op": "Add", "path": "members", "value": [{ "value": admin.id.to_string() }] }] })).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(app.store.group_members(gid.parse().unwrap()).unwrap().len(), 2);
    let (_, _) = call(&app, "PATCH", &format!("/scim/v2/Groups/{gid}"), &token, json!({ "Operations": [{ "op": "Remove", "path": format!("members[value eq \"{id}\"]") }] })).await;
    assert_eq!(app.store.group_members(gid.parse().unwrap()).unwrap(), vec![admin.email.clone()]);
    let (_, v) = call(&app, "GET", "/scim/v2/Groups?filter=displayName+eq+%22Team+Einkauf%22&excludedAttributes=members", &token, Value::Null).await;
    assert_eq!(v["totalResults"], 1);
    assert!(v["Resources"][0].get("members").is_none());
    let (s, _) = call(&app, "DELETE", &format!("/scim/v2/Groups/{gid}"), &token, Value::Null).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Deprovisioning switches the account off and keeps its data.
    let (s, _) = call(&app, "DELETE", &format!("/scim/v2/Users/{id}"), &token, Value::Null).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(&app, "GET", &format!("/scim/v2/Users/{id}"), &token, Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let u = app.store.user(max.id).unwrap().unwrap();
    assert!(!u.enabled);
    // Provisioned again later: the same account comes back.
    let (s, v) = call(&app, "POST", "/scim/v2/Users", &token, json!({ "userName": "maximilian@example.com", "active": true })).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["id"], id);
    let (_, v) = call(&app, "GET", "/scim/v2/ServiceProviderConfig", &token, Value::Null).await;
    assert_eq!(v["patch"]["supported"], true);
}
