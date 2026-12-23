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

/// An app with provisioning on, its first account (an administrator) and the
/// token.
fn provisioning() -> (Shared, crate::store::User, String) {
    let (app, admin) = App::test();
    let token = super::new_token();
    app.update_settings(&crate::app::SettingsOverrides { scim: Some(super::ScimSettings { enabled: true, token_hash: super::hash_token(&token) }), ..Default::default() }).unwrap();
    (app, admin, token)
}

fn person(app: &Shared, name: &str) -> crate::store::User {
    app.store.create_user(&format!("{name}@example.com"), name, "pw", "user").unwrap()
}

fn on(app: &Shared, group: i64) -> Vec<String> {
    app.store.group_members(group).unwrap()
}

#[tokio::test]
async fn a_list_keeps_what_the_provider_does_not_know() {
    let (app, _, token) = provisioning();
    let (anna, ben, cleo) = (person(&app, "anna"), person(&app, "ben"), person(&app, "cleo"));
    let (s, g) = call(&app, "POST", "/scim/v2/Groups", &token, json!({ "displayName": "Einkauf", "externalId": "g1", "members": [{ "value": anna.id.to_string() }] })).await;
    assert_eq!(s, StatusCode::CREATED, "{g}");
    let (_, sub) = call(&app, "POST", "/scim/v2/Groups", &token, json!({ "displayName": "Lager", "externalId": "g2" })).await;
    let (path, sub) = (format!("/scim/v2/Groups/{}", g["id"].as_str().unwrap()), sub["id"].as_str().unwrap().to_string());
    let group: i64 = g["id"].as_str().unwrap().parse().unwrap();

    // Sent again after a lost answer, it doesn't become a second list.
    let (s, _) = call(&app, "POST", "/scim/v2/Groups", &token, json!({ "displayName": "Einkauf", "externalId": "g1" })).await;
    assert_eq!((s, app.store.groups().unwrap().len()), (StatusCode::CONFLICT, 2));

    // In the Admin Center: somebody outside, a shared mailbox, a list of
    // their own, and Anna by her other address as well.
    app.store.create_user("info@example.com", "Info", "pw", "shared").unwrap();
    app.store.add_group("alle@example.com", "Alle", "list", "org", 0, 0).unwrap();
    app.store.add_alias("a.anders@example.com", anna.id).unwrap();
    let theirs = ["alle@example.com", "info@example.com", "kunde@partner.de"];
    let mut all: Vec<String> = theirs.iter().map(|a| a.to_string()).collect();
    all.extend(["a.anders@example.com".to_string(), anna.email.clone()]);
    app.store.set_group_members(group, &all).unwrap();
    let (_, v) = call(&app, "GET", &path, &token, Value::Null).await;
    assert_eq!(v["members"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!((v["members"][0]["value"].as_str(), v["members"][0]["type"].as_str()), (Some(anna.id.to_string().as_str()), Some("User")));

    // Exactly Ben, and a list of the provider: the rest is not its business.
    let members = json!([{ "value": ben.id }, { "value": sub, "type": "Group" }, { "value": "99999" }]);
    let (s, v) = call(&app, "PUT", &path, &token, json!({ "displayName": "Einkauf", "members": members })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(on(&app, group), ["alle@example.com", "ben@example.com", "info@example.com", "kunde@partner.de", "lager@example.com"]);
    assert_eq!(v["members"].as_array().unwrap().iter().map(|m| m["type"].as_str().unwrap()).collect::<Vec<_>>(), ["Group", "User"]);

    // Added without a path: added, not put in place of the others.
    let patch = |op: Value| call(&app, "PATCH", &path, &token, json!({ "Operations": [op] }));
    let (s, _) = patch(json!({ "op": "add", "value": { "members": [{ "value": cleo.id.to_string() }] } })).await;
    assert_eq!((s, on(&app, group).len()), (StatusCode::OK, 6));
    // One person named without a list around them is one person.
    let (s, _) = patch(json!({ "op": "Remove", "path": "members", "value": { "value": cleo.id.to_string() } })).await;
    assert_eq!((s, on(&app, group).len()), (StatusCode::OK, 5));
    let (s, _) = patch(json!({ "op": "Remove", "path": "members", "value": [{ "$ref": format!("https://x/scim/v2/Groups/{sub}") }] })).await;
    assert_eq!((s, on(&app, group).len()), (StatusCode::OK, 4));
    // What isn't understood is refused: the provider would believe that
    // somebody is off the list.
    for path in ["members[value ne \"1\"]", "members[value eq \"1\" or value eq \"2\"]", "members[display eq \"Ben\"]", "emails"] {
        assert_eq!(patch(json!({ "op": "remove", "path": path })).await.0, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(patch(json!({ "op": "replace", "path": "members", "value": [{ "display": "Ben" }] })).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(on(&app, group).len(), 4);
    let (s, _) = patch(json!({ "op": "remove", "path": format!("members[value eq \"{}\"]", ben.id) })).await;
    assert_eq!((s, on(&app, group)), (StatusCode::OK, theirs.map(str::to_string).to_vec()));
}

#[tokio::test]
async fn what_is_not_understood_changes_nothing() {
    let (app, admin, token) = provisioning();
    let anna = person(&app, "anna");
    let path = format!("/scim/v2/Users/{}", anna.id);
    app.store.set_profile(anna.id, &crate::directory::Profile { title: "Leitung".into(), ..Default::default() }).unwrap();
    // A body that breaks off isn't an empty one.
    let req = Request::builder().method("PUT").uri(&path).header("Authorization", format!("Bearer {token}")).body(Body::from("{ \"title\": \"Ein")).unwrap();
    assert_eq!(crate::http::router(app.clone()).oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST);
    let req = Request::builder().method("PUT").uri(&path).header("Authorization", format!("Bearer {token}")).body(Body::from(format!("{{ \"title\": \"{}\" }}", "x".repeat(super::MAX_BODY)))).unwrap();
    assert_eq!(crate::http::router(app.clone()).oneshot(req).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(app.store.profile(anna.id).unwrap().title, "Leitung");

    let patch = |op: Value| call(&app, "PATCH", &path, &token, json!({ "Operations": [op] }));
    for value in [json!("nein"), json!(0), json!(null), json!([])] {
        let (s, v) = patch(json!({ "op": "replace", "path": "active", "value": value })).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    }
    assert!(app.store.user(anna.id).unwrap().unwrap().enabled);
    // The ways providers do write it.
    let core = "urn:ietf:params:scim:schemas:core:2.0:User";
    for (off, op) in [
        (true, json!({ "op": "Replace", "path": format!("{core}:active"), "value": "False" })),
        (false, json!({ "op": "replace", "value": { "Active": true } })),
        (true, json!({ "op": "Replace", "path": "active", "value": [{ "value": "False" }] })),
        (false, json!({ "op": "Add", "path": "active", "value": "True" })),
    ] {
        assert_eq!(patch(op.clone()).await.0, StatusCode::OK);
        assert_eq!(app.store.user(anna.id).unwrap().unwrap().enabled, !off, "{op}");
    }
    // The manager as Entra ID sends it.
    let (_, v) = patch(json!({ "op": "Add", "path": "manager", "value": [{ "$ref": "x", "value": admin.id.to_string() }] })).await;
    let enterprise = &v["urn:ietf:params:scim:schemas:extension:enterprise:2.0:User"];
    assert_eq!(enterprise["manager"], json!({ "value": admin.id.to_string(), "displayName": "Niklas Linz" }));
    assert_eq!(patch(json!({ "op": "replace", "path": "externalId", "value": "x".repeat(1001) })).await.0, StatusCode::BAD_REQUEST);

    // Filters: understood, or refused. "Nobody" would make the provider
    // create what is there.
    let find = |f: &str| {
        let f: String = f.bytes().map(|b| format!("%{b:02x}")).collect();
        let (app, token) = (app.clone(), token.clone());
        async move { call(&app, "GET", &format!("/scim/v2/Users?filter={f}"), &token, Value::Null).await }
    };
    for f in ["emails[type eq \"work\"].value eq \"anna@example.com\"", "USERNAME EQ \"Anna@example.com\"", &format!("{core}:userName eq \"anna@example.com\""), "displayName eq \"anna\"", &format!("id eq {}", anna.id)] {
        let (s, v) = find(f).await;
        assert_eq!((s, v["totalResults"].as_i64(), v["Resources"][0]["id"].as_str()), (StatusCode::OK, Some(1), Some(anna.id.to_string().as_str())), "{f}: {v}");
    }
    for f in ["userName eq \"anna@example.com\" and active eq true", "userName sw \"a\"", "userName", "userName eq", "title eq \"x\""] {
        assert_eq!(find(f).await.0, StatusCode::BAD_REQUEST, "{f}");
    }
}

#[tokio::test]
async fn who_left_is_off_whatever_else_fails() {
    let (app, admin, token) = provisioning();
    app.store.update_user(admin.id, None, None, Some(true), None).unwrap();
    let anna = person(&app, "anna");
    let on = |id: i64| app.store.user(id).unwrap().unwrap().enabled;
    // The new address can't be given; that Anna left still counts.
    let (s, v) = call(&app, "PUT", &format!("/scim/v2/Users/{}", anna.id), &token, json!({ "userName": "anna@elsewhere.org", "active": false })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(!on(anna.id));

    // Nobody could administer the server without this one.
    let path = format!("/scim/v2/Users/{}", admin.id);
    let (s, v) = call(&app, "PATCH", &path, &token, json!({ "Operations": [{ "op": "replace", "path": "active", "value": false }] })).await;
    assert!(s == StatusCode::BAD_REQUEST && v["detail"].as_str().unwrap().contains("last administrator"), "{v}");
    assert_eq!(call(&app, "DELETE", &path, &token, Value::Null).await.0, StatusCode::BAD_REQUEST);
    assert!(on(admin.id));
    app.store.update_user(person(&app, "ben").id, None, None, Some(true), None).unwrap();
    assert_eq!(call(&app, "DELETE", &path, &token, Value::Null).await.0, StatusCode::NO_CONTENT);
    assert!(!on(admin.id));
}

#[tokio::test]
async fn an_address_given_again_does_not_bring_the_old_mailbox() {
    let (app, _, token) = provisioning();
    let new = |external: &str| {
        let (app, token, body) = (app.clone(), token.clone(), json!({ "userName": "max@example.com", "displayName": "Max", "externalId": external }));
        async move { call(&app, "POST", "/scim/v2/Users", &token, body).await }
    };
    let (_, max) = new("a1").await;
    let id = max["id"].as_str().unwrap().to_string();
    let path = format!("/scim/v2/Users/{id}");
    assert_eq!(call(&app, "DELETE", &path, &token, Value::Null).await.0, StatusCode::NO_CONTENT);
    // Another Max, a year later.
    let (s, v) = new("b2").await;
    assert!(s == StatusCode::CONFLICT && v["detail"].as_str().unwrap().contains("somebody who left"), "{v}");
    assert!(!app.store.user(id.parse().unwrap()).unwrap().unwrap().enabled);
    // The same one again, and switched on without being asked to.
    let (s, v) = new("a1").await;
    assert_eq!((s, v["id"].as_str(), v["active"].as_bool(), v["externalId"].as_str()), (StatusCode::CREATED, Some(id.as_str()), Some(true), Some("a1")), "{v}");
    // An administrator who switches the account on knows whose it is.
    call(&app, "DELETE", &path, &token, Value::Null).await;
    app.store.update_user(id.parse().unwrap(), None, None, None, Some(true)).unwrap();
    assert_eq!(new("b2").await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn a_group_gets_no_address_with_a_meaning() {
    let (app, _, token) = provisioning();
    let new = |body: Value| {
        let (app, token) = (app.clone(), token.clone());
        async move { call(&app, "POST", "/scim/v2/Groups", &token, body).await }
    };
    for (name, address) in [("Hostmaster", "hostmaster-group@example.com"), ("Admin!", "admin-group@example.com"), ("Team Einkauf", "team-einkauf@example.com"), ("\u{202e}\n", "")] {
        let (s, v) = new(json!({ "displayName": name })).await;
        assert_eq!(s, if address.is_empty() { StatusCode::BAD_REQUEST } else { StatusCode::CREATED }, "{v}");
        assert_eq!(v["emails"][0]["value"].as_str().unwrap_or_default(), address);
    }
    let (s, v) = new(json!({ "displayName": "x", "emails": [{ "type": "work", "value": "Postmaster@example.com" }] })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = new(json!({ "displayName": "ä ".repeat(5000) + &"lang ".repeat(5000) })).await;
    assert!(s == StatusCode::CREATED && v["displayName"].as_str().unwrap().chars().count() <= 200, "{s}");
    // Refused before there is a list: with every new try there would be
    // another one.
    let before = app.store.groups().unwrap().len();
    let many: Vec<Value> = (0..crate::groups::MAX_MEMBERS + 1).map(|i| json!({ "value": i.to_string() })).collect();
    assert_eq!(new(json!({ "displayName": "Viele", "members": many, "externalId": "x".repeat(1001) })).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(app.store.groups().unwrap().len(), before);
}

#[tokio::test]
async fn pages_have_an_end_and_failures_are_no_answers() {
    let (app, _, token) = provisioning();
    let get = |path: &str| {
        let (app, token, path) = (app.clone(), token.clone(), format!("/scim/v2/{path}"));
        async move { call(&app, "GET", &path, &token, Value::Null).await }
    };
    let people: Vec<String> = ["anna", "ben", "cleo", "dora"].iter().map(|n| person(&app, n).email).collect();
    app.store.create_user("raum@example.com", "Raum", "pw", "room").unwrap();
    let (_, v) = get("Users?startIndex=2&count=3").await;
    assert_eq!((v["totalResults"].as_i64(), v["itemsPerPage"].as_i64(), v["Resources"][0]["userName"].as_str()), (Some(5), Some(3), Some("anna@example.com")), "{v}");
    let (_, v) = get("Users?startIndex=99").await;
    assert_eq!((v["totalResults"].as_i64(), v["itemsPerPage"].as_i64()), (Some(5), Some(0)));

    // Four members each and room for six: one list at a time.
    for name in ["eins", "zwei", "drei"] {
        let g = app.store.add_group(&format!("{name}@example.com"), name, "list", "org", 0, 0).unwrap();
        app.store.set_group_members(g.id, &people).unwrap();
    }
    let (_, v) = get("Groups?startIndex=2").await;
    assert_eq!((v["totalResults"].as_i64(), v["itemsPerPage"].as_i64(), v["Resources"][0]["displayName"].as_str()), (Some(3), Some(1), Some("zwei")), "{v}");
    assert_eq!(v["Resources"][0]["members"].as_array().unwrap().len(), 4);
    let (_, v) = get("Groups?excludedAttributes=Members").await;
    assert!(v["itemsPerPage"] == 3 && v["Resources"][0].get("members").is_none(), "{v}");

    // A provider writes back what it read: an empty list, and everybody is
    // off it.
    let id = app.store.groups().unwrap()[0].id;
    {
        let _away = app.store.take_away("mail_group_members");
        for path in [format!("Groups/{id}"), "Groups".into()] {
            let (s, v) = get(&path).await;
            assert!(s == StatusCode::INTERNAL_SERVER_ERROR && !v.to_string().contains("mail_group_members"), "{v}");
        }
        let (s, _) = call(&app, "PATCH", &format!("/scim/v2/Groups/{id}"), &token, json!({ "Operations": [{ "op": "add", "path": "members", "value": [] }] })).await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    }
    {
        let _away = app.store.take_away("users");
        let (s, _) = call(&app, "PUT", &format!("/scim/v2/Groups/{id}"), &token, json!({ "displayName": "x", "members": [{ "value": "1" }] })).await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(get("Users/1").await.0, StatusCode::INTERNAL_SERVER_ERROR);
    }
    assert_eq!(on(&app, id).len(), 4);
}
