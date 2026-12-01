//! SCIM 2.0 provisioning (RFC 7643/7644) at `/scim/v2`, for identity
//! providers such as Microsoft Entra ID, Okta or authentik that create,
//! change and switch off accounts here.
//!
//! - **Users** are the accounts of kind `user` (`id` = account number,
//!   `userName` = primary address). Creating one makes a mailbox with a
//!   random password (people sign in through single sign-on or get a
//!   password from an administrator). `active: false` switches the account
//!   off; `DELETE` switches it off and ends provisioning for it, but keeps
//!   the mailbox and its data (an administrator deletes it in the Admin
//!   Center). Name, title, department, phones and manager fill the directory
//!   profile; a new `userName` becomes the primary address (the old one stays
//!   as alias).
//! - **Groups** are distribution lists: the address is made from the
//!   display name on the first domain; members are accounts.
//!
//! Requests carry `Authorization: Bearer <token>`; the token is made in the
//! Admin Center and only its SHA-256 is stored. Ids from the provider
//! (`externalId`) are kept in `scim_links`.

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::directory::Profile;
use crate::store::{Store, User, now};

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const ENTERPRISE: &str = "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User";
const LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const MAX_PAGE: usize = 200;

/// Kept in the server settings (Admin Center → Settings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScimSettings {
    pub enabled: bool,
    /// Hex SHA-256 of the bearer token.
    pub token_hash: String,
}

pub fn hash_token(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A new bearer token (256 bits, hex).
pub fn new_token() -> String {
    let mut b = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

type Res = Result<(StatusCode, Value), (StatusCode, String)>;

fn err(status: StatusCode, detail: impl Into<String>) -> (StatusCode, String) {
    (status, detail.into())
}

fn bad(detail: impl Into<String>) -> (StatusCode, String) {
    err(StatusCode::BAD_REQUEST, detail)
}

fn internal(e: anyhow::Error) -> (StatusCode, String) {
    tracing::warn!("scim: {e:#}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn respond(r: Res) -> Response {
    let (status, body) = match r {
        Ok((s, _)) if s == StatusCode::NO_CONTENT => return s.into_response(),
        Ok(x) => x,
        Err((s, detail)) => (s, json!({ "schemas": [ERROR_SCHEMA], "status": s.as_u16().to_string(), "detail": detail })),
    };
    let mut resp = (status, body.to_string()).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/scim+json"));
    resp
}

/// Entry point for everything under `/scim/v2`.
pub async fn handle(app: &Shared, method: &Method, raw_path: &str, query: &str, headers: &HeaderMap, body: &Bytes) -> Response {
    let s = app.scim();
    let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).map(str::trim).unwrap_or_default();
    if !s.enabled || s.token_hash.is_empty() || token.is_empty() || hash_token(token) != s.token_hash {
        return respond(Err(err(StatusCode::UNAUTHORIZED, "A valid bearer token is required.")));
    }
    let rest = raw_path.splitn(4, '/').nth(3).unwrap_or_default().trim_end_matches('/');
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let body: Value = if body.is_empty() { Value::Null } else { serde_json::from_slice(body).unwrap_or(Value::Null) };
    let base = format!("https://{}/scim/v2", app.hostname());
    let first = parts.first().map(|p| p.to_ascii_lowercase()).unwrap_or_default();
    let r = match (method.as_str(), first.as_str(), parts.get(1)) {
        ("GET", "serviceproviderconfig", None) => Ok((StatusCode::OK, service_provider_config())),
        ("GET", "resourcetypes", None) => Ok((StatusCode::OK, resource_types(&base))),
        ("GET", "schemas", None) => Ok((StatusCode::OK, json!({ "schemas": [LIST_SCHEMA], "totalResults": 0, "Resources": [] }))),
        ("GET", "users", None) => list_users(app, query, &base),
        ("POST", "users", None) => create_user(app, &body, &base),
        ("GET", "users", Some(id)) => user_by_id(app, id).map(|u| (StatusCode::OK, user_json(&app.store, &u, &base))),
        ("PUT", "users", Some(id)) => replace_user(app, id, &body, &base),
        ("PATCH", "users", Some(id)) => patch_user(app, id, &body, &base),
        ("DELETE", "users", Some(id)) => delete_user(app, id),
        ("GET", "groups", None) => list_groups(app, query, &base),
        ("POST", "groups", None) => create_group(app, &body, &base),
        ("GET", "groups", Some(id)) => group_by_id(app, id).map(|g| (StatusCode::OK, group_json(app, &g, &base))),
        ("PUT", "groups", Some(id)) => replace_group(app, id, &body, &base),
        ("PATCH", "groups", Some(id)) => patch_group(app, id, &body, &base),
        ("DELETE", "groups", Some(id)) => delete_group(app, id),
        _ => Err(err(StatusCode::NOT_FOUND, "Not found")),
    };
    respond(r)
}

fn service_provider_config() -> Value {
    json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
        "patch": { "supported": true },
        "bulk": { "supported": false, "maxOperations": 0, "maxPayloadSize": 0 },
        "filter": { "supported": true, "maxResults": MAX_PAGE },
        "changePassword": { "supported": false },
        "sort": { "supported": false },
        "etag": { "supported": false },
        "authenticationSchemes": [{ "type": "oauthbearertoken", "name": "Bearer token", "description": "Token made in the Ondura Admin Center", "primary": true }],
    })
}

fn resource_types(base: &str) -> Value {
    json!({ "schemas": [LIST_SCHEMA], "totalResults": 2, "Resources": [
        { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "User", "name": "User", "endpoint": "/Users", "schema": USER_SCHEMA,
          "schemaExtensions": [{ "schema": ENTERPRISE, "required": false }], "meta": { "location": format!("{base}/ResourceTypes/User"), "resourceType": "ResourceType" } },
        { "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "Group", "name": "Group", "endpoint": "/Groups", "schema": GROUP_SCHEMA,
          "meta": { "location": format!("{base}/ResourceTypes/Group"), "resourceType": "ResourceType" } },
    ]})
}

// ------------------------------------------------------------ links

impl Store {
    pub fn scim_external(&self, kind: &str, local: i64) -> anyhow::Result<Option<String>> {
        self.db_read().query_row("SELECT external_id FROM scim_links WHERE kind = ?1 AND local_id = ?2", params![kind, local], |r| r.get(0)).optional()
    }

    pub fn set_scim_external(&self, kind: &str, local: i64, external: Option<&str>) -> anyhow::Result<()> {
        let db = self.db();
        match external {
            Some(e) => db.execute(
                "INSERT INTO scim_links (kind, local_id, external_id, created) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (kind, local_id) DO UPDATE SET external_id = excluded.external_id",
                params![kind, local, e, now()],
            )?,
            None => db.execute("DELETE FROM scim_links WHERE kind = ?1 AND local_id = ?2", params![kind, local])?,
        };
        Ok(())
    }

    fn scim_by_external(&self, kind: &str, external: &str) -> anyhow::Result<Option<i64>> {
        self.db_read().query_row("SELECT local_id FROM scim_links WHERE kind = ?1 AND external_id = ?2", params![kind, external], |r| r.get(0)).optional()
    }

    /// Accounts whose provisioning ended (`DELETE`): not offered any more.
    fn scim_ended(&self, user_id: i64) -> anyhow::Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM scim_links WHERE kind = 'ended' AND local_id = ?1", [user_id], |_| Ok(())).optional()?.is_some())
    }
}

// ------------------------------------------------------------ filters

/// `attr eq "value"` (the only filter identity providers need here).
fn eq_filter(query: &str) -> Result<Option<(String, String)>, (StatusCode, String)> {
    let Some(f) = crate::webmail::mail_api::query_param(query, "filter") else { return Ok(None) };
    let f = crate::admin::urldecode(&f.replace('+', " "));
    let (attr, rest) = f.trim().split_once(char::is_whitespace).ok_or_else(|| bad("invalid filter"))?;
    let (op, value) = rest.trim().split_once(char::is_whitespace).ok_or_else(|| bad("invalid filter"))?;
    if !op.eq_ignore_ascii_case("eq") {
        return Err(err(StatusCode::BAD_REQUEST, "Only `eq` filters are supported."));
    }
    let value = value.trim().trim_matches('"').replace("\\\"", "\"");
    Ok(Some((attr.to_ascii_lowercase(), value)))
}

fn paging(query: &str) -> (usize, usize) {
    let q = |k| crate::webmail::mail_api::query_param(query, k).and_then(|v| v.parse::<usize>().ok());
    (q("startIndex").unwrap_or(1).max(1), q("count").unwrap_or(100).min(MAX_PAGE))
}

fn list(items: Vec<Value>, total: usize, start: usize) -> Value {
    json!({ "schemas": [LIST_SCHEMA], "totalResults": total, "startIndex": start, "itemsPerPage": items.len(), "Resources": items })
}

// ------------------------------------------------------------ users

fn provisioned(store: &Store, u: &User) -> bool {
    u.kind == "user" && !store.scim_ended(u.id).unwrap_or(false)
}

fn user_by_id(app: &Shared, id: &str) -> Result<User, (StatusCode, String)> {
    let id: i64 = id.parse().map_err(|_| err(StatusCode::NOT_FOUND, "No such user"))?;
    app.store.user(id).map_err(internal)?.filter(|u| provisioned(&app.store, u)).ok_or_else(|| err(StatusCode::NOT_FOUND, "No such user"))
}

pub fn user_json(store: &Store, u: &User, base: &str) -> Value {
    let p = store.profile(u.id).unwrap_or_default();
    let (given, family) = crate::directory::split_name(&u.name);
    let manager = (!p.manager.is_empty()).then(|| store.user_by_email(&p.manager).ok().flatten()).flatten();
    let mut phones = Vec::new();
    if !p.phone.is_empty() {
        phones.push(json!({ "value": p.phone, "type": "work" }));
    }
    if !p.mobile.is_empty() {
        phones.push(json!({ "value": p.mobile, "type": "mobile" }));
    }
    let mut v = json!({
        "schemas": [USER_SCHEMA, ENTERPRISE],
        "id": u.id.to_string(),
        "userName": u.email,
        "displayName": u.name,
        "name": { "formatted": u.name, "givenName": given, "familyName": family },
        "emails": [{ "value": u.email, "type": "work", "primary": true }],
        "active": u.enabled,
        "title": p.title,
        "phoneNumbers": phones,
        "addresses": if p.office.is_empty() { json!([]) } else { json!([{ "type": "work", "formatted": p.office }]) },
        ENTERPRISE: { "department": p.department, "manager": manager.map(|m| json!({ "value": m.id.to_string(), "displayName": m.name })) },
        "meta": { "resourceType": "User", "location": format!("{base}/Users/{}", u.id) },
    });
    if let Ok(Some(x)) = store.scim_external("user", u.id) {
        v["externalId"] = json!(x);
    }
    v
}

fn list_users(app: &Shared, query: &str, base: &str) -> Res {
    let (start, count) = paging(query);
    let mut users: Vec<User> = app.store.users().map_err(internal)?.into_iter().filter(|u| provisioned(&app.store, u)).collect();
    if let Some((attr, value)) = eq_filter(query)? {
        let value_lc = value.to_ascii_lowercase();
        users = match attr.as_str() {
            "username" | "emails.value" | "emails[type eq \"work\"].value" => match app.store.resolve_address(&value_lc).map_err(internal)? {
                Some((id, true)) => users.into_iter().filter(|u| u.id == id).collect(),
                _ => vec![],
            },
            "externalid" => match app.store.scim_by_external("user", &value).map_err(internal)? {
                Some(id) => users.into_iter().filter(|u| u.id == id).collect(),
                None => vec![],
            },
            "id" => users.into_iter().filter(|u| u.id.to_string() == value).collect(),
            "displayname" => users.into_iter().filter(|u| u.name == value).collect(),
            _ => return Err(bad(format!("Filtering by {attr} isn't supported."))),
        };
    }
    let total = users.len();
    let page: Vec<Value> = users.iter().skip(start - 1).take(count).map(|u| user_json(&app.store, u, base)).collect();
    Ok((StatusCode::OK, list(page, total, start)))
}

/// What a request sets on an account; `None` leaves a field as it is.
#[derive(Debug, Default, PartialEq)]
struct UserChange {
    user_name: Option<String>,
    display_name: Option<String>,
    given: Option<String>,
    family: Option<String>,
    active: Option<bool>,
    title: Option<String>,
    department: Option<String>,
    office: Option<String>,
    phone: Option<String>,
    mobile: Option<String>,
    /// Account number of the manager; empty string removes it.
    manager: Option<String>,
    external_id: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => Some(String::new()),
        _ => None,
    }
}

fn boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// The entry of a multi-valued attribute with this `type` (or the primary
/// one, or the first).
fn typed<'a>(list: &'a Value, kind: &str) -> Option<&'a Value> {
    let a = list.as_array()?;
    a.iter().find(|e| e["type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case(kind))).or_else(|| if kind == "work" { a.iter().find(|e| e["primary"] == json!(true)).or(a.first()) } else { None })
}

impl UserChange {
    /// One attribute by its SCIM path (as in PATCH), lower-cased.
    fn set(&mut self, path: &str, v: &Value) {
        let ent = ENTERPRISE.to_ascii_lowercase();
        let path = path.trim();
        let p = path.to_ascii_lowercase();
        let p = p.strip_prefix(&format!("{ent}:")).map(|x| format!("ent:{x}")).unwrap_or(p);
        match p.as_str() {
            "username" => self.user_name = text(v),
            "displayname" => self.display_name = text(v),
            "name" => {
                if let Some(f) = v.get("formatted").and_then(text).filter(|f| !f.is_empty()) {
                    self.display_name.get_or_insert(f);
                }
                self.given = v.get("givenName").and_then(text).or(self.given.take());
                self.family = v.get("familyName").and_then(text).or(self.family.take());
            }
            "name.givenname" => self.given = text(v),
            "name.familyname" => self.family = text(v),
            "name.formatted" => self.display_name = text(v).filter(|s| !s.is_empty()).or(self.display_name.take()),
            "active" => self.active = boolean(v),
            "title" => self.title = text(v),
            "externalid" => self.external_id = text(v),
            "emails" => {
                if let Some(e) = typed(v, "work").and_then(|e| e.get("value")).and_then(text) {
                    self.user_name.get_or_insert(e);
                }
            }
            "phonenumbers" => {
                self.phone = typed(v, "work").and_then(|e| e.get("value")).and_then(text).or(self.phone.take());
                self.mobile = typed(v, "mobile").and_then(|e| e.get("value")).and_then(text).or(self.mobile.take());
            }
            "phonenumbers[type eq \"work\"].value" => self.phone = text(v),
            "phonenumbers[type eq \"mobile\"].value" => self.mobile = text(v),
            "addresses" => self.office = typed(v, "work").and_then(|e| e.get("formatted").or(e.get("streetAddress"))).and_then(text).or(self.office.take()),
            "addresses[type eq \"work\"].formatted" | "addresses[type eq \"work\"].streetaddress" => self.office = text(v),
            "ent:department" => self.department = text(v),
            "ent:manager" => self.manager = if v.is_object() { v.get("value").and_then(text) } else { text(v) },
            "ent:manager.value" => self.manager = text(v),
            "urn:ietf:params:scim:schemas:extension:enterprise:2.0:user" => {
                if let Some(o) = v.as_object() {
                    for (k, x) in o {
                        self.set(&format!("{ENTERPRISE}:{k}"), x);
                    }
                }
            }
            _ => {}
        }
    }

    /// A whole resource (POST, PUT) or a PATCH value without path.
    fn merge_object(&mut self, v: &Value) {
        if let Some(o) = v.as_object() {
            for (k, x) in o {
                if k != "schemas" && k != "id" && k != "meta" {
                    self.set(k, x);
                }
            }
        }
    }
}

/// The name to show, from the change and what the account has.
fn display(c: &UserChange, current: &str) -> Option<String> {
    if let Some(d) = c.display_name.as_ref().filter(|d| !d.is_empty()) {
        return Some(d.clone());
    }
    if c.given.is_some() || c.family.is_some() {
        let (g0, f0) = crate::directory::split_name(current);
        let g = c.given.clone().unwrap_or(g0);
        let f = c.family.clone().unwrap_or(f0);
        let n = format!("{g} {f}").trim().to_string();
        return (!n.is_empty()).then_some(n);
    }
    None
}

fn apply(app: &Shared, user: &User, c: &UserChange) -> Result<(), (StatusCode, String)> {
    let store = &app.store;
    if let Some(n) = c.user_name.as_ref().map(|n| n.to_ascii_lowercase()).filter(|n| !n.is_empty() && *n != user.email) {
        match store.resolve_address(&n).map_err(internal)? {
            Some((id, true)) if id != user.id => return Err(err(StatusCode::CONFLICT, format!("{n} belongs to another account"))),
            Some((id, true)) if id == user.id => {}
            _ => store.add_alias(&n, user.id).map_err(|e| bad(e.to_string()))?,
        }
        store.set_primary_address(user.id, &n).map_err(|e| bad(e.to_string()))?;
    }
    if let Some(name) = display(c, &user.name) {
        store.update_user(user.id, Some(&name), None, None, None).map_err(internal)?;
    }
    if let Some(a) = c.active {
        store.update_user(user.id, None, None, None, Some(a)).map_err(internal)?;
    }
    let mut p = store.profile(user.id).map_err(internal)?;
    let before = p.clone();
    for (field, value) in [(&mut p.title, &c.title), (&mut p.department, &c.department), (&mut p.office, &c.office), (&mut p.phone, &c.phone), (&mut p.mobile, &c.mobile)] {
        if let Some(v) = value {
            *field = v.clone();
        }
    }
    if let Some(m) = &c.manager {
        p.manager = match m.parse::<i64>().ok().and_then(|id| store.user(id).ok().flatten()) {
            Some(u) => u.email,
            None if m.contains('@') => m.to_ascii_lowercase(),
            None => String::new(),
        };
    }
    if p != before {
        store.set_profile(user.id, &Profile::cleaned(p)).map_err(internal)?;
    }
    if let Some(x) = &c.external_id {
        store.set_scim_external("user", user.id, (!x.is_empty()).then_some(x.as_str())).map_err(internal)?;
    }
    Ok(())
}

fn create_user(app: &Shared, body: &Value, base: &str) -> Res {
    let mut c = UserChange::default();
    c.merge_object(body);
    let email = c.user_name.clone().unwrap_or_default().to_ascii_lowercase();
    if !email.contains('@') {
        return Err(bad("userName must be an e-mail address of one of this server's domains."));
    }
    if let Some((id, true)) = app.store.resolve_address(&email).map_err(internal)? {
        // An account that was provisioned before and ended comes back.
        if app.store.scim_ended(id).map_err(internal)? {
            app.store.db().execute("DELETE FROM scim_links WHERE kind = 'ended' AND local_id = ?1", [id]).map_err(internal)?;
            let u = app.store.user(id).map_err(internal)?.ok_or_else(|| err(StatusCode::NOT_FOUND, "gone"))?;
            apply(app, &u, &c)?;
            let u = app.store.user(id).map_err(internal)?.ok_or_else(|| err(StatusCode::NOT_FOUND, "gone"))?;
            return Ok((StatusCode::CREATED, user_json(&app.store, &u, base)));
        }
        return Err(err(StatusCode::CONFLICT, format!("{email} already exists")));
    }
    let name = display(&c, "").unwrap_or_else(|| email.split('@').next().unwrap_or_default().to_string());
    let password = new_token();
    let u = app.store.create_user(&email, &name, &password, "user").map_err(|e| bad(e.to_string()))?;
    apply(app, &u, &UserChange { user_name: None, ..c })?;
    app.store.audit("scim", "mailbox.create", &u.email);
    let u = app.store.user(u.id).map_err(internal)?.ok_or_else(|| err(StatusCode::NOT_FOUND, "gone"))?;
    Ok((StatusCode::CREATED, user_json(&app.store, &u, base)))
}

fn replace_user(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let u = user_by_id(app, id)?;
    let mut c = UserChange::default();
    c.merge_object(body);
    // PUT replaces: what's missing is emptied (but the account stays on).
    for f in [&mut c.title, &mut c.department, &mut c.office, &mut c.phone, &mut c.mobile, &mut c.manager] {
        f.get_or_insert_with(String::new);
    }
    apply(app, &u, &c)?;
    app.store.audit("scim", "mailbox.update", &u.email);
    Ok((StatusCode::OK, user_json(&app.store, &user_by_id(app, id)?, base)))
}

fn patch_user(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let u = user_by_id(app, id)?;
    let ops = body["Operations"].as_array().ok_or_else(|| bad("Operations missing"))?;
    let mut c = UserChange::default();
    for op in ops {
        let kind = op["op"].as_str().unwrap_or_default().to_ascii_lowercase();
        let value = &op["value"];
        match (kind.as_str(), op["path"].as_str()) {
            ("add" | "replace", Some(path)) => c.set(path, value),
            ("add" | "replace", None) => c.merge_object(value),
            ("remove", Some(path)) => c.set(path, &Value::Null),
            _ => return Err(bad(format!("unsupported operation {kind}"))),
        }
    }
    apply(app, &u, &c)?;
    app.store.audit("scim", if c.active == Some(false) { "mailbox.disable" } else { "mailbox.update" }, &u.email);
    Ok((StatusCode::OK, user_json(&app.store, &user_by_id(app, id)?, base)))
}

fn delete_user(app: &Shared, id: &str) -> Res {
    let u = user_by_id(app, id)?;
    app.store.update_user(u.id, None, None, None, Some(false)).map_err(internal)?;
    app.store.set_scim_external("user", u.id, None).map_err(internal)?;
    app.store.set_scim_external("ended", u.id, Some("")).map_err(internal)?;
    app.store.audit("scim", "mailbox.disable", &format!("{} (deprovisioned)", u.email));
    Ok((StatusCode::NO_CONTENT, Value::Null))
}

// ------------------------------------------------------------ groups

fn group_by_id(app: &Shared, id: &str) -> Result<crate::groups::Group, (StatusCode, String)> {
    let id: i64 = id.parse().map_err(|_| err(StatusCode::NOT_FOUND, "No such group"))?;
    app.store.group(id).map_err(internal)?.filter(|g| g.kind == "list").ok_or_else(|| err(StatusCode::NOT_FOUND, "No such group"))
}

fn group_json(app: &Shared, g: &crate::groups::Group, base: &str) -> Value {
    let members: Vec<Value> = app
        .store
        .group_members(g.id)
        .unwrap_or_default()
        .iter()
        .filter_map(|a| app.store.user_by_email(a).ok().flatten())
        .map(|u| json!({ "value": u.id.to_string(), "display": u.name, "$ref": format!("{base}/Users/{}", u.id) }))
        .collect();
    let mut v = json!({
        "schemas": [GROUP_SCHEMA], "id": g.id.to_string(), "displayName": g.name, "members": members,
        "emails": [{ "value": g.address, "type": "work", "primary": true }],
        "meta": { "resourceType": "Group", "location": format!("{base}/Groups/{}", g.id) },
    });
    if let Ok(Some(x)) = app.store.scim_external("group", g.id) {
        v["externalId"] = json!(x);
    }
    v
}

fn list_groups(app: &Shared, query: &str, base: &str) -> Res {
    let (start, count) = paging(query);
    let mut groups: Vec<_> = app.store.groups().map_err(internal)?.into_iter().filter(|g| g.kind == "list").collect();
    if let Some((attr, value)) = eq_filter(query)? {
        groups = match attr.as_str() {
            "displayname" => groups.into_iter().filter(|g| g.name == value).collect(),
            "externalid" => match app.store.scim_by_external("group", &value).map_err(internal)? {
                Some(id) => groups.into_iter().filter(|g| g.id == id).collect(),
                None => vec![],
            },
            "id" => groups.into_iter().filter(|g| g.id.to_string() == value).collect(),
            _ => return Err(bad(format!("Filtering by {attr} isn't supported."))),
        };
    }
    let total = groups.len();
    let excluded = query.contains("excludedAttributes=members");
    let page: Vec<Value> = groups
        .iter()
        .skip(start - 1)
        .take(count)
        .map(|g| {
            let mut v = group_json(app, g, base);
            if excluded {
                v.as_object_mut().map(|o| o.remove("members"));
            }
            v
        })
        .collect();
    Ok((StatusCode::OK, list(page, total, start)))
}

/// Member addresses from SCIM member objects (account numbers).
fn member_addresses(app: &Shared, v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|m| m["value"].as_str().or(m.as_str())).filter_map(|id| id.parse::<i64>().ok()).filter_map(|id| app.store.user(id).ok().flatten()).map(|u| u.email).collect())
        .unwrap_or_default()
}

/// A free list address made from the display name.
fn group_address(app: &Shared, body: &Value, name: &str) -> Result<String, (StatusCode, String)> {
    if let Some(a) = typed(&body["emails"], "work").and_then(|e| e["value"].as_str()).map(|a| a.trim().to_ascii_lowercase()).filter(|a| a.contains('@')) {
        return Ok(a);
    }
    let domain = app.store.domains().map_err(internal)?.into_iter().next().ok_or_else(|| bad("The server has no domain yet."))?;
    let mut slug: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    slug = slug.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    if slug.is_empty() {
        slug = "group".into();
    }
    for n in 0..100 {
        let a = if n == 0 { format!("{slug}@{domain}") } else { format!("{slug}-{n}@{domain}") };
        if app.store.resolve_address(&a).map_err(internal)?.is_none_or(|(_, exact)| !exact) && app.store.group_by_address(&a).map_err(internal)?.is_none() {
            return Ok(a);
        }
    }
    Err(err(StatusCode::CONFLICT, "no free address for the group"))
}

fn create_group(app: &Shared, body: &Value, base: &str) -> Res {
    let name = body["displayName"].as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad("displayName missing"))?.to_string();
    let address = group_address(app, body, &name)?;
    let g = app.store.add_group(&address, &name, "list", "org", 0, 0).map_err(|e| err(StatusCode::CONFLICT, e.to_string()))?;
    app.store.set_group_members(g.id, &member_addresses(app, &body["members"])).map_err(|e| bad(e.to_string()))?;
    if let Some(x) = body["externalId"].as_str() {
        app.store.set_scim_external("group", g.id, Some(x)).map_err(internal)?;
    }
    app.store.audit("scim", "group.create", &g.address);
    Ok((StatusCode::CREATED, group_json(app, &g, base)))
}

fn replace_group(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let g = group_by_id(app, id)?;
    let name = body["displayName"].as_str().map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&g.name).to_string();
    app.store.update_group(g.id, &name, &g.who).map_err(|e| bad(e.to_string()))?;
    app.store.set_group_members(g.id, &member_addresses(app, &body["members"])).map_err(|e| bad(e.to_string()))?;
    if let Some(x) = body["externalId"].as_str() {
        app.store.set_scim_external("group", g.id, Some(x)).map_err(internal)?;
    }
    app.store.audit("scim", "group.update", &g.address);
    Ok((StatusCode::OK, group_json(app, &group_by_id(app, id)?, base)))
}

fn patch_group(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let g = group_by_id(app, id)?;
    let ops = body["Operations"].as_array().ok_or_else(|| bad("Operations missing"))?;
    let mut members = app.store.group_members(g.id).map_err(internal)?;
    let mut name = g.name.clone();
    for op in ops {
        let kind = op["op"].as_str().unwrap_or_default().to_ascii_lowercase();
        let path = op["path"].as_str().unwrap_or_default().trim().to_string();
        let lp = path.to_ascii_lowercase();
        let value = &op["value"];
        match kind.as_str() {
            "add" | "replace" if lp == "members" => {
                let add = member_addresses(app, value);
                if kind == "replace" {
                    members = add;
                } else {
                    for a in add {
                        if !members.contains(&a) {
                            members.push(a);
                        }
                    }
                }
            }
            "add" | "replace" if lp == "displayname" => name = text(value).filter(|n| !n.is_empty()).unwrap_or(name),
            "add" | "replace" if lp.is_empty() => {
                if let Some(n) = value["displayName"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
                    name = n.to_string();
                }
                if value.get("members").is_some() {
                    members = member_addresses(app, &value["members"]);
                }
            }
            "remove" if lp == "members" => {
                if value.is_array() {
                    let gone = member_addresses(app, value);
                    members.retain(|m| !gone.contains(m));
                } else {
                    members.clear();
                }
            }
            // `members[value eq "12"]`
            "remove" if lp.starts_with("members[") => {
                let id = path.split('"').nth(1).unwrap_or_default();
                let gone = member_addresses(app, &json!([{ "value": id }]));
                members.retain(|m| !gone.contains(m));
            }
            "add" | "replace" if lp == "externalid" => {
                app.store.set_scim_external("group", g.id, text(value).filter(|x| !x.is_empty()).as_deref()).map_err(internal)?;
            }
            _ => return Err(bad(format!("unsupported operation {kind} {path}"))),
        }
    }
    if name != g.name {
        app.store.update_group(g.id, &name, &g.who).map_err(|e| bad(e.to_string()))?;
    }
    app.store.set_group_members(g.id, &members).map_err(|e| bad(e.to_string()))?;
    app.store.audit("scim", "group.update", &g.address);
    Ok((StatusCode::OK, group_json(app, &group_by_id(app, id)?, base)))
}

fn delete_group(app: &Shared, id: &str) -> Res {
    let g = group_by_id(app, id)?;
    app.store.delete_group(g.id).map_err(internal)?;
    app.store.set_scim_external("group", g.id, None).map_err(internal)?;
    app.store.audit("scim", "group.delete", &g.address);
    Ok((StatusCode::NO_CONTENT, Value::Null))
}

#[cfg(test)]
mod tests;
