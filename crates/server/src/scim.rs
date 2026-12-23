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
//!   display name on the first domain; members are accounts and other lists.
//!   What an administrator added to a list and the provider can't know (an
//!   address outside, a shared mailbox, a list of their own) stays on it.
//!
//! What can't be looked up is an error (5xx, tried again later), never "isn't
//! there" or an empty list: providers write back what they read.
//!
//! Requests carry `Authorization: Bearer <token>`; the token is made in the
//! Admin Center and only its SHA-256 is stored. Ids from the provider
//! (`externalId`) are kept in `scim_links`.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::Shared;
use crate::db::{OptionalExtension, Val, params};
use crate::directory::Profile;
use crate::groups::{Group, MAX_MEMBERS, Member, Who};
use crate::store::{Store, User, now, shown_name, sql_list};
use crate::webmail::mail_api::{decode, query_param};
use crate::webmail::{for_people, internal};

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const ENTERPRISE: &str = "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User";
const LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const MAX_PAGE: usize = 200;
/// Members in one answer: groups beyond them come with the next page.
const MOST_MEMBERS: usize = if cfg!(test) { 6 } else { 20_000 };
/// A request (a group with 2,000 members takes some 400 KB).
const MAX_BODY: usize = 8 << 20;
/// Characters of a provider's id.
const MAX_EXTERNAL: usize = 1000;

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
    crate::blocking(|| respond(route(app, method, raw_path, query, body)))
}

fn route(app: &Shared, method: &Method, raw_path: &str, query: &str, body: &Bytes) -> Res {
    let rest = raw_path.splitn(4, '/').nth(3).unwrap_or_default();
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let (first, id) = (parts.next().unwrap_or_default().to_ascii_lowercase(), parts.next());
    if parts.next().is_some() {
        return Err(err(StatusCode::NOT_FOUND, "Not found"));
    }
    let base = format!("https://{}/scim/v2", app.hostname());
    match (method.as_str(), first.as_str(), id) {
        ("GET", "serviceproviderconfig", None) => Ok((StatusCode::OK, service_provider_config())),
        ("GET", "resourcetypes", None) => Ok((StatusCode::OK, resource_types(&base))),
        ("GET", "schemas", None) => Ok((StatusCode::OK, json!({ "schemas": [LIST_SCHEMA], "totalResults": 0, "Resources": [] }))),
        ("GET", "users", None) => list_users(app, query, &base),
        ("POST", "users", None) => create_user(app, &object(body)?, &base),
        ("GET", "users", Some(id)) => Ok((StatusCode::OK, user_json(&app.store, id, &base)?)),
        ("PUT", "users", Some(id)) => replace_user(app, id, &object(body)?, &base),
        ("PATCH", "users", Some(id)) => patch_user(app, id, &object(body)?, &base),
        ("DELETE", "users", Some(id)) => delete_user(app, id),
        ("GET", "groups", None) => list_groups(app, query, &base),
        ("POST", "groups", None) => create_group(app, &object(body)?, &base),
        ("GET", "groups", Some(id)) => group_json(&app.store, id, with_members(query), &base).map(|v| (StatusCode::OK, v)),
        ("PUT", "groups", Some(id)) => replace_group(app, id, &object(body)?, &base),
        ("PATCH", "groups", Some(id)) => patch_group(app, id, &object(body)?, &base),
        ("DELETE", "groups", Some(id)) => delete_group(app, id),
        _ => Err(err(StatusCode::NOT_FOUND, "Not found")),
    }
}

/// The body of a request. (Taken for empty, one that can't be read would
/// empty the profile or the list it was sent for.)
fn object(body: &Bytes) -> Result<Value, (StatusCode, String)> {
    if body.len() > MAX_BODY {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large."));
    }
    serde_json::from_slice::<Value>(body).ok().filter(Value::is_object).ok_or_else(|| bad("The request needs a JSON object."))
}

static NOTHING: Value = Value::Null;

/// An attribute; their names are the same in upper and lower case (RFC 7643,
/// 2.1).
fn field<'a>(v: &'a Value, name: &str) -> &'a Value {
    let Some(o) = v.as_object() else { return &NOTHING };
    o.get(name).or_else(|| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)).unwrap_or(&NOTHING)
}

/// The value of an attribute that has one. Some providers wrap it into a
/// list with one entry (`[{ "value": … }]`).
fn one(v: &Value) -> &Value {
    let v = match v.as_array() {
        Some(a) if a.len() == 1 => &a[0],
        _ => v,
    };
    v.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case("value"))).map_or(v, |(_, inner)| inner)
}

/// The path of an attribute in lower case, without the schema it is part of
/// (`ent:` stands for the enterprise extension).
fn plain_path(path: &str) -> String {
    let p = path.trim().to_ascii_lowercase();
    for (schema, short) in [(USER_SCHEMA, ""), (GROUP_SCHEMA, ""), (ENTERPRISE, "ent:")] {
        if let Some(rest) = p.strip_prefix(&schema.to_ascii_lowercase()).and_then(|r| r.strip_prefix(':')) {
            return format!("{short}{rest}");
        }
    }
    p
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

    /// The provider's ids of these accounts (`user`) or lists (`group`).
    fn scim_externals(&self, kind: &str, ids: &[i64]) -> anyhow::Result<HashMap<i64, String>> {
        let mut all = HashMap::new();
        for some in ids.chunks(500) {
            let sql = format!("SELECT local_id, external_id FROM scim_links WHERE kind = ?1 AND local_id IN ({})", sql_list(some));
            all.extend(self.db_read().query_all(&sql, [kind], |r| Ok((r.get(0)?, r.get(1)?)))?);
        }
        Ok(all)
    }

    /// The provisioning of an account ends (`DELETE`): it isn't offered any
    /// more. Who it was is kept, see [`create_user`].
    fn scim_end(&self, user_id: i64) -> anyhow::Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let was: Option<String> = tx.query_row("SELECT external_id FROM scim_links WHERE kind = 'user' AND local_id = ?1", [user_id], |r| r.get(0)).optional()?;
        tx.execute(
            "INSERT INTO scim_links (kind, local_id, external_id, created) VALUES ('ended', ?1, ?2, ?3) ON CONFLICT (kind, local_id) DO UPDATE SET external_id = excluded.external_id",
            params![user_id, was.unwrap_or_default(), now()],
        )?;
        tx.execute("DELETE FROM scim_links WHERE kind = 'user' AND local_id = ?1", [user_id])?;
        tx.commit()
    }

    /// The members of these lists a provider can know: accounts offered to
    /// it, and lists it looks after itself.
    fn scim_members(&self, groups: &[i64], base: &str) -> anyhow::Result<HashMap<i64, Vec<Value>>> {
        let mut all: HashMap<i64, Vec<Value>> = HashMap::new();
        for some in groups.chunks(500) {
            let these = sql_list(some);
            let sql = format!(
                "SELECT m.group_id, 'User', users.id, users.name FROM mail_group_members m JOIN users ON users.email = m.address WHERE m.group_id IN ({these}) AND {OFFERED} \
                 UNION SELECT m.group_id, 'User', users.id, users.name FROM mail_group_members m JOIN aliases a ON a.address = m.address JOIN users ON users.id = a.user_id WHERE m.group_id IN ({these}) AND {OFFERED} \
                 UNION SELECT m.group_id, 'Group', g.id, g.name FROM mail_group_members m JOIN mail_groups g ON g.address = m.address JOIN scim_links l ON l.kind = 'group' AND l.local_id = g.id WHERE m.group_id IN ({these}) AND g.kind = 'list' \
                 ORDER BY 1, 2, 3"
            );
            for (group, kind, id, name) in self.db_read().query_all(&sql, params![], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))? {
                all.entry(group).or_default().push(json!({ "value": id.to_string(), "type": kind, "display": name, "$ref": format!("{base}/{kind}s/{id}") }));
            }
        }
        Ok(all)
    }
}

// ------------------------------------------------------------ filters

/// `attribute eq "value"` (the only filter identity providers need here).
/// Anything else is refused: answered with an empty list, it would make the
/// provider create what is there already.
fn eq_filter(query: &str) -> Result<Option<(String, String)>, (StatusCode, String)> {
    let Some(f) = query_param(query, "filter").map(decode) else { return Ok(None) };
    let unsupported = || bad("Only filters like `attribute eq \"value\"` are supported.");
    // The attribute ends at the first blank outside of brackets.
    let mut open = 0i32;
    let blank = |c: char| {
        open += i32::from(c == '[') - i32::from(c == ']');
        open <= 0 && c.is_whitespace()
    };
    let (attr, rest) = f.trim().split_once(blank).ok_or_else(unsupported)?;
    let (op, value) = rest.trim().split_once(char::is_whitespace).ok_or_else(unsupported)?;
    let value = value.trim();
    let value = if value.starts_with('"') { serde_json::from_str::<String>(value).ok() } else { Some(value.to_string()).filter(|v| !v.contains(char::is_whitespace)) };
    match value {
        Some(value) if op.eq_ignore_ascii_case("eq") => Ok(Some((plain_path(attr), value))),
        _ => Err(unsupported()),
    }
}

fn paging(query: &str) -> (usize, usize) {
    let q = |k| query_param(query, k).and_then(|v| v.parse::<usize>().ok());
    (q("startIndex").unwrap_or(1).clamp(1, i32::MAX as usize), q("count").unwrap_or(100).min(MAX_PAGE))
}

/// Whether the members of groups are asked for.
fn with_members(query: &str) -> bool {
    let names = |key| query_param(query, key).map(|v| decode(v).split(',').any(|a| plain_path(a) == "members"));
    !names("excludedAttributes").unwrap_or(false) && names("attributes").unwrap_or(true)
}

fn list(items: Vec<Value>, total: usize, start: usize) -> Value {
    json!({ "schemas": [LIST_SCHEMA], "totalResults": total, "startIndex": start, "itemsPerPage": items.len(), "Resources": items })
}

// ------------------------------------------------------------ users

/// The accounts a provider sees: people, without those it has taken back
/// (`DELETE`).
const OFFERED: &str = "users.kind = 'user' AND NOT EXISTS (SELECT 1 FROM scim_links ended WHERE ended.kind = 'ended' AND ended.local_id = users.id)";

fn user_by_id(store: &Store, id: &str) -> Result<User, (StatusCode, String)> {
    let gone = || err(StatusCode::NOT_FOUND, "No such user");
    let id: i64 = id.parse().map_err(|_| gone())?;
    store.users_where(&format!("users.id = {id} AND {OFFERED}"), params![]).map_err(internal)?.pop().ok_or_else(gone)
}

fn user_json(store: &Store, id: &str, base: &str) -> Result<Value, (StatusCode, String)> {
    let u = user_by_id(store, id)?;
    Ok(users_json(store, &[u], base).map_err(internal)?.remove(0))
}

fn users_json(store: &Store, users: &[User], base: &str) -> anyhow::Result<Vec<Value>> {
    let ids: Vec<i64> = users.iter().map(|u| u.id).collect();
    let mut profiles = store.profiles_of(&ids)?;
    let managers = store.names_of(&profiles.values().map(|p| p.manager_id).filter(|m| *m != 0).collect::<HashSet<_>>().into_iter().collect::<Vec<_>>())?;
    let mut external = store.scim_externals("user", &ids)?;
    let described = users.iter().map(|u| {
        let p = profiles.remove(&u.id).unwrap_or_default();
        let (given, family) = crate::directory::split_name(&u.name);
        let manager = managers.get(&p.manager_id).map(|(_, name)| json!({ "value": p.manager_id.to_string(), "displayName": name }));
        let phones: Vec<Value> = [(&p.phone, "work"), (&p.mobile, "mobile")].into_iter().filter(|(n, _)| !n.is_empty()).map(|(n, kind)| json!({ "value": n, "type": kind })).collect();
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
            ENTERPRISE: { "department": p.department, "manager": manager },
            "meta": { "resourceType": "User", "location": format!("{base}/Users/{}", u.id) },
        });
        if let Some(x) = external.remove(&u.id) {
            v["externalId"] = json!(x);
        }
        v
    });
    Ok(described.collect())
}

fn list_users(app: &Shared, query: &str, base: &str) -> Res {
    let store = &app.store;
    let (start, count) = paging(query);
    let (only, value) = match eq_filter(query)? {
        None => (String::new(), None),
        Some((attr, value)) => match attr.as_str() {
            // By any of its addresses.
            "username" | "emails" | "emails.value" | "emails[type eq \"work\"].value" => {
                let id = store.resolve_address(&value).map_err(internal)?.filter(|(_, exact)| *exact).map_or(0, |(id, _)| id);
                (format!(" AND users.id = {id}"), None)
            }
            "externalid" => (" AND users.id IN (SELECT l.local_id FROM scim_links l WHERE l.kind = 'user' AND l.external_id = ?1)".into(), Some(value)),
            "id" => (format!(" AND users.id = {}", value.parse::<i64>().unwrap_or(0)), None),
            "displayname" => (" AND users.name = ?1".into(), Some(value)),
            _ => return Err(bad(format!("Filtering by {attr} isn't supported."))),
        },
    };
    let these = || value.iter().map(Val::from).collect::<Vec<Val>>();
    let total: i64 = store.db_read().query_one(&format!("SELECT COUNT(*) FROM users WHERE {OFFERED}{only}"), these(), |r| r.get(0)).map_err(internal)?;
    let users = store.users_where(&format!("{OFFERED}{only} ORDER BY users.id LIMIT {count} OFFSET {}", start - 1), these()).map_err(internal)?;
    Ok((StatusCode::OK, list(users_json(store, &users, base).map_err(internal)?, total as usize, start)))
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
    a.iter().find(|e| field(e, "type").as_str().is_some_and(|t| t.eq_ignore_ascii_case(kind))).or_else(|| if kind == "work" { a.iter().find(|e| *field(e, "primary") == json!(true)).or(a.first()) } else { None })
}

impl UserChange {
    /// One attribute by its SCIM path (as in PATCH).
    fn set(&mut self, path: &str, v: &Value) -> Result<(), (StatusCode, String)> {
        let single = || text(one(v));
        match plain_path(path).as_str() {
            "username" => self.user_name = single(),
            "displayname" => self.display_name = single(),
            "name" => {
                let v = one(v);
                if let Some(f) = text(field(v, "formatted")).filter(|f| !f.is_empty()) {
                    self.display_name.get_or_insert(f);
                }
                for (part, name) in [(&mut self.given, "givenName"), (&mut self.family, "familyName")] {
                    if !field(v, name).is_null() {
                        *part = text(field(v, name));
                    }
                }
            }
            "name.givenname" => self.given = single(),
            "name.familyname" => self.family = single(),
            "name.formatted" => self.display_name = single().filter(|s| !s.is_empty()).or(self.display_name.take()),
            // (Passed over, somebody who has left would stay switched on.)
            "active" => self.active = Some(boolean(one(v)).ok_or_else(|| bad("active has to be true or false."))?),
            "title" => self.title = single(),
            "externalid" => {
                self.external_id = single();
                too_long(self.external_id.as_deref())?;
            }
            "emails" => {
                if let Some(e) = typed(v, "work").map(|e| field(e, "value")).and_then(text) {
                    self.user_name.get_or_insert(e);
                }
            }
            "phonenumbers" => {
                self.phone = typed(v, "work").map(|e| field(e, "value")).and_then(text).or(self.phone.take());
                self.mobile = typed(v, "mobile").map(|e| field(e, "value")).and_then(text).or(self.mobile.take());
            }
            "phonenumbers[type eq \"work\"].value" => self.phone = single(),
            "phonenumbers[type eq \"mobile\"].value" => self.mobile = single(),
            "addresses" => {
                let place = typed(v, "work").map(|e| Some(field(e, "formatted")).filter(|f| !f.is_null()).unwrap_or(field(e, "streetAddress")));
                self.office = place.and_then(text).or(self.office.take());
            }
            "addresses[type eq \"work\"].formatted" | "addresses[type eq \"work\"].streetaddress" => self.office = single(),
            "ent:department" | "department" => self.department = single(),
            // `{ "value": "12" }`, that in a list, or the id alone.
            "ent:manager" | "ent:manager.value" | "manager" => self.manager = single(),
            p if p.eq_ignore_ascii_case(ENTERPRISE) => {
                for (k, x) in v.as_object().into_iter().flatten().filter(|(k, _)| !k.contains(':')) {
                    self.set(&format!("{ENTERPRISE}:{k}"), x)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A whole resource (POST, PUT) or a PATCH value without path.
    fn merge_object(&mut self, v: &Value) -> Result<(), (StatusCode, String)> {
        for (k, x) in v.as_object().into_iter().flatten() {
            // An `active` without a value isn't there (RFC 7643, 2.5).
            if !(x.is_null() && plain_path(k) == "active") {
                self.set(k, x)?;
            }
        }
        Ok(())
    }
}

fn too_long(external: Option<&str>) -> Result<(), (StatusCode, String)> {
    if external.is_some_and(|x| x.chars().count() > MAX_EXTERNAL) { Err(bad(format!("externalId can have {MAX_EXTERNAL} characters."))) } else { Ok(()) }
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

fn switch_off(store: &Store, u: &User) -> Result<(), (StatusCode, String)> {
    if store.is_last_admin(u).map_err(internal)? {
        return Err(bad(format!("{} is the last administrator, so the account stays on. Make somebody else an administrator in the Admin Center first.", u.email)));
    }
    store.update_user(u.id, None, None, None, Some(false)).map_err(internal)
}

fn apply(store: &Store, user: &User, c: &UserChange) -> Result<(), (StatusCode, String)> {
    // First, whatever becomes of the rest: who is to go, goes.
    if c.active == Some(false) {
        switch_off(store, user)?;
    }
    if let Some(n) = c.user_name.as_ref().map(|n| n.to_ascii_lowercase()).filter(|n| !n.is_empty() && *n != user.email) {
        let n = crate::store::normalize_address(&n).map_err(internal)?;
        match store.resolve_address(&n).map_err(internal)? {
            Some((id, true)) if id != user.id => return Err(err(StatusCode::CONFLICT, format!("{n} belongs to another account"))),
            Some((_, true)) => {}
            _ => store.add_alias(&n, user.id).map_err(internal)?,
        }
        store.set_primary_address(user.id, &n).map_err(internal)?;
    }
    if let Some(name) = display(c, &user.name).map(|n| shown_name(&n)).filter(|n| !n.is_empty() && *n != user.name) {
        store.update_user(user.id, Some(&name), None, None, None).map_err(internal)?;
    }
    let before = store.profile(user.id).map_err(internal)?;
    let mut p = before.clone();
    for (field, value) in [(&mut p.title, &c.title), (&mut p.department, &c.department), (&mut p.office, &c.office), (&mut p.phone, &c.phone), (&mut p.mobile, &c.mobile)] {
        if let Some(v) = value {
            *field = v.clone();
        }
    }
    if let Some(m) = &c.manager {
        // (By their account number; an address stands for itself.)
        let account = match m.parse::<i64>() {
            Ok(id) => store.user(id).map_err(internal)?,
            Err(_) => None,
        };
        p.manager_id = account.as_ref().map_or(0, |u| u.id);
        p.manager = account.map(|u| u.email).unwrap_or_else(|| if m.contains('@') { m.clone() } else { String::new() });
    }
    let p = Profile::cleaned(p);
    if p != before {
        store.set_profile(user.id, &p).map_err(internal)?;
    }
    if let Some(x) = &c.external_id {
        store.set_scim_external("user", user.id, (!x.is_empty()).then_some(x.as_str())).map_err(internal)?;
    }
    if c.active == Some(true) && !user.enabled {
        store.update_user(user.id, None, None, None, Some(true)).map_err(internal)?;
    }
    Ok(())
}

fn create_user(app: &Shared, body: &Value, base: &str) -> Res {
    let store = &app.store;
    let mut c = UserChange::default();
    c.merge_object(body)?;
    let email = c.user_name.clone().unwrap_or_default().to_ascii_lowercase();
    if !email.contains('@') {
        return Err(bad("userName must be an e-mail address of one of this server's domains."));
    }
    let there = match store.resolve_address(&email).map_err(internal)? {
        Some((id, true)) => store.user(id).map_err(internal)?,
        _ => None,
    };
    if let Some(u) = there {
        let ended = if u.kind == "user" { store.scim_external("ended", u.id).map_err(internal)? } else { None };
        // An account that was provisioned before and ended comes back. Not
        // for somebody else, who only got the address: they would get the
        // mails of the one who had it before.
        let Some(was) = ended else { return Err(err(StatusCode::CONFLICT, format!("{email} already exists"))) };
        let somebody_else = !was.is_empty() && c.external_id.as_ref().is_some_and(|x| !x.is_empty() && *x != was);
        if somebody_else && !u.enabled {
            let why = "is the mailbox of somebody who left. If this is the same person, switch the account on in the Admin Center and try again; if not, delete it there or give it another address.";
            return Err(err(StatusCode::CONFLICT, format!("{email} {why}")));
        }
        apply(store, &u, &UserChange { active: c.active.or(Some(true)), ..c })?;
        store.set_scim_external("ended", u.id, None).map_err(internal)?;
        store.audit("scim", "mailbox.update", &format!("{} (provisioned again)", u.email));
        return Ok((StatusCode::CREATED, user_json(store, &u.id.to_string(), base)?));
    }
    if store.group_by_address(&email).map_err(internal)?.is_some() {
        return Err(err(StatusCode::CONFLICT, format!("{email} is the address of a list")));
    }
    let name = display(&c, "").unwrap_or_else(|| email.split('@').next().unwrap_or_default().to_string());
    let u = store.create_user(&email, &name, &new_token(), "user").map_err(internal)?;
    store.audit("scim", "mailbox.create", &u.email);
    apply(store, &u, &UserChange { user_name: None, ..c })?;
    Ok((StatusCode::CREATED, user_json(store, &u.id.to_string(), base)?))
}

fn replace_user(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let u = user_by_id(&app.store, id)?;
    let mut c = UserChange::default();
    c.merge_object(body)?;
    // PUT replaces: what's missing is emptied (but the account stays on).
    for f in [&mut c.title, &mut c.department, &mut c.office, &mut c.phone, &mut c.mobile, &mut c.manager] {
        f.get_or_insert_with(String::new);
    }
    changed(app, &u, &c, base)
}

fn patch_user(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let u = user_by_id(&app.store, id)?;
    let mut c = UserChange::default();
    for op in operations(body)? {
        match (op.kind.as_str(), op.path) {
            ("add" | "replace", Some(path)) => c.set(path, op.value)?,
            ("add" | "replace", None) => c.merge_object(op.value)?,
            ("remove", Some(path)) => c.set(path, &Value::Null)?,
            (kind, _) => return Err(bad(format!("unsupported operation {kind}"))),
        }
    }
    changed(app, &u, &c, base)
}

fn changed(app: &Shared, u: &User, c: &UserChange, base: &str) -> Res {
    let done = apply(&app.store, u, c);
    app.store.audit("scim", if c.active == Some(false) { "mailbox.disable" } else { "mailbox.update" }, &format!("{}{}", u.email, if done.is_err() { " (refused in part)" } else { "" }));
    done?;
    Ok((StatusCode::OK, user_json(&app.store, &u.id.to_string(), base)?))
}

fn delete_user(app: &Shared, id: &str) -> Res {
    let u = user_by_id(&app.store, id)?;
    switch_off(&app.store, &u)?;
    app.store.scim_end(u.id).map_err(internal)?;
    app.store.audit("scim", "mailbox.disable", &format!("{} (deprovisioned)", u.email));
    Ok((StatusCode::NO_CONTENT, Value::Null))
}

/// One step of a PATCH.
struct Operation<'a> {
    kind: String,
    path: Option<&'a str>,
    value: &'a Value,
}

fn operations(body: &Value) -> Result<Vec<Operation<'_>>, (StatusCode, String)> {
    let all = field(body, "Operations").as_array().ok_or_else(|| bad("Operations missing"))?;
    Ok(all
        .iter()
        .map(|op| Operation {
            kind: field(op, "op").as_str().unwrap_or_default().chars().take(20).collect::<String>().to_ascii_lowercase(),
            path: field(op, "path").as_str().map(str::trim).filter(|p| !p.is_empty()),
            value: field(op, "value"),
        })
        .collect())
}

// ------------------------------------------------------------ groups

fn group_by_id(store: &Store, id: &str) -> Result<Group, (StatusCode, String)> {
    let gone = || err(StatusCode::NOT_FOUND, "No such group");
    let id: i64 = id.parse().map_err(|_| gone())?;
    store.group(id).map_err(internal)?.filter(|g| g.kind == "list").ok_or_else(gone)
}

fn group_json(store: &Store, id: &str, members: bool, base: &str) -> Result<Value, (StatusCode, String)> {
    let g = group_by_id(store, id)?;
    Ok(groups_json(store, &[g], members, base).map_err(internal)?.remove(0))
}

fn groups_json(store: &Store, groups: &[Group], members: bool, base: &str) -> anyhow::Result<Vec<Value>> {
    let ids: Vec<i64> = groups.iter().map(|g| g.id).collect();
    let mut on = if members { store.scim_members(&ids, base)? } else { HashMap::new() };
    let mut external = store.scim_externals("group", &ids)?;
    let described = groups.iter().map(|g| {
        let mut v = json!({
            "schemas": [GROUP_SCHEMA], "id": g.id.to_string(), "displayName": g.name,
            "emails": [{ "value": g.address, "type": "work", "primary": true }],
            "meta": { "resourceType": "Group", "location": format!("{base}/Groups/{}", g.id) },
        });
        if members {
            v["members"] = Value::Array(on.remove(&g.id).unwrap_or_default());
        }
        if let Some(x) = external.remove(&g.id) {
            v["externalId"] = json!(x);
        }
        v
    });
    Ok(described.collect())
}

fn list_groups(app: &Shared, query: &str, base: &str) -> Res {
    let store = &app.store;
    let (start, count) = paging(query);
    let (only, value) = match eq_filter(query)? {
        None => (String::new(), None),
        Some((attr, value)) => match attr.as_str() {
            "displayname" => (" AND name = ?1".into(), Some(value)),
            "externalid" => (" AND id IN (SELECT l.local_id FROM scim_links l WHERE l.kind = 'group' AND l.external_id = ?1)".into(), Some(value)),
            "id" => (format!(" AND id = {}", value.parse::<i64>().unwrap_or(0)), None),
            _ => return Err(bad(format!("Filtering by {attr} isn't supported."))),
        },
    };
    let these = || value.iter().map(Val::from).collect::<Vec<Val>>();
    let total: i64 = store.db_read().query_one(&format!("SELECT COUNT(*) FROM mail_groups WHERE kind = 'list'{only}"), these(), |r| r.get(0)).map_err(internal)?;
    let mut groups = store.groups_where(&format!("kind = 'list'{only} ORDER BY id LIMIT {count} OFFSET {}", start - 1), these()).map_err(internal)?;
    let members = with_members(query);
    if members {
        // A page may be shorter than asked for (RFC 7644, 3.4.2.4).
        let sizes = store.group_sizes(&groups.iter().map(|g| g.id).collect::<Vec<_>>()).map_err(internal)?;
        let mut sum = 0;
        let fit = groups.iter().take_while(|g| {
            sum += sizes.get(&g.id).copied().unwrap_or(0);
            sum <= MOST_MEMBERS
        });
        let fit = fit.count().max(1);
        groups.truncate(fit);
    }
    Ok((StatusCode::OK, list(groups_json(store, &groups, members, base).map_err(internal)?, total as usize, start)))
}

/// Whom a request names as a member. Accounts and lists are numbered on
/// their own; which one is meant says the `type` or the address (`$ref`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reference {
    id: i64,
    /// `None`: the request doesn't say.
    list: Option<bool>,
}

fn references(v: &Value) -> Result<Vec<Reference>, (StatusCode, String)> {
    let all = match v {
        Value::Null => &[],
        Value::Array(a) => a.as_slice(),
        one => std::slice::from_ref(one),
    };
    let mut found = Vec::with_capacity(all.len());
    for m in all {
        let link = field(m, "$ref").as_str().unwrap_or_default().trim_end_matches('/');
        let id = text(if m.is_object() { field(m, "value") } else { m }).filter(|id| !id.is_empty()).or_else(|| link.rsplit('/').next().filter(|id| !id.is_empty()).map(str::to_string));
        let id = id.ok_or_else(|| bad("Every member needs a value: the id of a user or a group."))?;
        let kind = field(m, "type").as_str().map(|t| t.eq_ignore_ascii_case("group"));
        let list = kind.or_else(|| (!link.is_empty()).then(|| link.to_ascii_lowercase().contains("/groups/")));
        // (An id that isn't a number is nobody's here.)
        found.extend(id.parse().ok().map(|id| Reference { id, list }));
    }
    Ok(found)
}

/// Those of them who are here, with their addresses. (Somebody whose account
/// was deleted in the Admin Center doesn't keep the others from a list.)
fn known(store: &Store, all: &[Reference]) -> anyhow::Result<Vec<(Who, String)>> {
    let ids = |list: bool| all.iter().filter(|r| (r.list == Some(true)) == list).map(|r| r.id).collect::<HashSet<_>>().into_iter().collect::<Vec<i64>>();
    let mut found = Vec::new();
    for some in ids(false).chunks(500) {
        found.extend(store.users_where(&format!("kind = 'user' AND id IN ({})", sql_list(some)), params![])?.into_iter().map(|u| (Who::Person(u.id), u.email)));
    }
    for some in ids(true).chunks(500) {
        found.extend(store.groups_where(&format!("kind = 'list' AND id IN ({})", sql_list(some)), params![])?.into_iter().map(|g| (Who::List(g.id), g.address)));
    }
    Ok(found)
}

/// What a request does to the members of a list.
#[derive(Debug)]
enum Step {
    Add(Vec<(Who, String)>),
    Remove(Vec<Reference>),
    /// Exactly these.
    Replace(Vec<(Who, String)>),
}

/// The addresses on a list after `steps`. "Exactly these" is about those a
/// provider can know: all accounts, and the lists it looks after (`its`).
fn members_after(before: &[Member], its: &HashSet<i64>, steps: Vec<Step>) -> Vec<String> {
    let key = |who: Who, address: &str| (who, if who == Who::Other { address.to_string() } else { String::new() });
    let mut on: BTreeMap<(Who, String), String> = before.iter().map(|m| (key(m.who, &m.address), m.address.clone())).collect();
    for step in steps {
        let new = match step {
            Step::Add(new) => new,
            Step::Replace(new) => {
                on.retain(|(who, _), _| match who {
                    Who::Person(_) => false,
                    Who::List(id) => !its.contains(id),
                    Who::Other => true,
                });
                new
            }
            Step::Remove(all) => {
                for r in all {
                    let person = r.list != Some(true) && on.remove(&key(Who::Person(r.id), "")).is_some();
                    if !person && r.list != Some(false) {
                        on.remove(&key(Who::List(r.id), ""));
                    }
                }
                continue;
            }
        };
        for (who, address) in new {
            on.entry(key(who, &address)).or_insert(address);
        }
    }
    on.into_values().collect()
}

fn change_members(store: &Store, group: i64, steps: Vec<Step>) -> Result<(), (StatusCode, String)> {
    if steps.is_empty() {
        return Ok(());
    }
    let its: HashSet<i64> = store.db_read().query_all("SELECT local_id FROM scim_links WHERE kind = 'group'", params![], |r| r.get(0)).map_err(internal)?.into_iter().collect();
    store.change_group_members(group, |before| members_after(before, &its, steps)).map_err(internal)?;
    Ok(())
}

/// The name a request gives a group, if any.
fn group_name(v: &Value) -> Option<String> {
    text(one(field(v, "displayName"))).map(|n| shown_name(&n)).filter(|n| !n.is_empty())
}

/// The provider's id in a request (`None`: there is none, or none any more).
fn group_external(v: &Value) -> Result<Option<String>, (StatusCode, String)> {
    let x = text(one(v)).filter(|x| !x.is_empty());
    too_long(x.as_deref())?;
    Ok(x)
}

/// A free list address: the one the provider sends, or one made from the
/// display name.
fn group_address(store: &Store, body: &Value, name: &str) -> Result<String, (StatusCode, String)> {
    if let Some(a) = typed(field(body, "emails"), "work").and_then(|e| field(e, "value").as_str()).map(|a| a.trim().to_ascii_lowercase()).filter(|a| a.contains('@')) {
        if crate::groups::is_special(&a) {
            return Err(bad(format!("{a} can only be given to a list in the Admin Center.")));
        }
        return Ok(a);
    }
    let domain = store.domains().map_err(internal)?.into_iter().next().ok_or_else(|| bad("The server has no domain yet."))?;
    let plain: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let mut slug = plain.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    slug.truncate(60);
    let slug = match slug.trim_end_matches('-') {
        "" => "group".to_string(),
        s if crate::groups::is_special(s) => format!("{s}-group"),
        s => s.to_string(),
    };
    for n in 0..100 {
        let a = if n == 0 { format!("{slug}@{domain}") } else { format!("{slug}-{n}@{domain}") };
        if store.resolve_address(&a).map_err(internal)?.is_none_or(|(_, exact)| !exact) && store.group_by_address(&a).map_err(internal)?.is_none() {
            return Ok(a);
        }
    }
    Err(err(StatusCode::CONFLICT, "no free address for the group"))
}

fn create_group(app: &Shared, body: &Value, base: &str) -> Res {
    let store = &app.store;
    let name = group_name(body).ok_or_else(|| bad("displayName missing"))?;
    // Everything that can be refused, before anything is made: with each
    // new try there would be another list.
    let external = group_external(field(body, "externalId"))?;
    if let Some(x) = &external
        && store.db_read().query_row("SELECT 1 FROM scim_links WHERE kind = 'group' AND external_id = ?1 LIMIT 1", [x], |_| Ok(())).optional().map_err(internal)?.is_some()
    {
        return Err(err(StatusCode::CONFLICT, "There is a group with this externalId already."));
    }
    let members = known(store, &references(field(body, "members"))?).map_err(internal)?;
    if members.len() > MAX_MEMBERS {
        return Err(bad(format!("A group has at most {MAX_MEMBERS} members.")));
    }
    let address = group_address(store, body, &name)?;
    let g = store.add_group(&address, &name, "list", "org", 0, 0).map_err(|e| if for_people(&e).is_some() { err(StatusCode::CONFLICT, e.to_string()) } else { internal(e) })?;
    let filled = change_members(store, g.id, vec![Step::Add(members)]).and_then(|()| store.set_scim_external("group", g.id, external.as_deref()).map_err(internal));
    if let Err(e) = filled {
        let _ = store.delete_group(g.id);
        return Err(e);
    }
    store.audit("scim", "group.create", &g.address);
    Ok((StatusCode::CREATED, group_json(store, &g.id.to_string(), true, base)?))
}

fn replace_group(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let store = &app.store;
    let g = group_by_id(store, id)?;
    let external = group_external(field(body, "externalId"))?;
    let members = known(store, &references(field(body, "members"))?).map_err(internal)?;
    change_members(store, g.id, vec![Step::Replace(members)])?;
    if let Some(name) = group_name(body).filter(|n| *n != g.name) {
        store.update_group(g.id, &name, &g.who).map_err(internal)?;
    }
    if external.is_some() {
        store.set_scim_external("group", g.id, external.as_deref()).map_err(internal)?;
    }
    store.audit("scim", "group.update", &g.address);
    Ok((StatusCode::OK, group_json(store, id, true, base)?))
}

fn patch_group(app: &Shared, id: &str, body: &Value, base: &str) -> Res {
    let store = &app.store;
    let g = group_by_id(store, id)?;
    let (mut name, mut external, mut steps) = (None, None, Vec::new());
    for op in operations(body)? {
        let path = op.path.map(plain_path).unwrap_or_default();
        let unsupported = || bad(format!("unsupported operation {} {}", op.kind, path.chars().take(100).collect::<String>()));
        let these = |v: &Value| known(store, &references(v)?).map_err(internal);
        match (op.kind.as_str(), path.as_str()) {
            ("add", "members") => steps.push(Step::Add(these(op.value)?)),
            ("replace", "members") => steps.push(Step::Replace(these(op.value)?)),
            // Without a value all of them; Entra ID names those it means.
            ("remove", "members") if op.value.is_null() => steps.push(Step::Replace(vec![])),
            ("remove", "members") => steps.push(Step::Remove(references(op.value)?)),
            ("remove", p) if p.starts_with("members[") => steps.push(Step::Remove(vec![named_in(p).ok_or_else(unsupported)?])),
            ("add" | "replace", "displayname") => name = text(one(op.value)).map(|n| shown_name(&n)).filter(|n| !n.is_empty()).or(name),
            ("add" | "replace" | "remove", "externalid") => external = Some(group_external(op.value)?),
            ("add" | "replace", "") if op.value.is_object() => {
                name = group_name(op.value).or(name);
                let members = field(op.value, "members");
                if !members.is_null() {
                    let members = these(members)?;
                    steps.push(if op.kind == "add" { Step::Add(members) } else { Step::Replace(members) });
                }
                if !field(op.value, "externalId").is_null() {
                    external = Some(group_external(field(op.value, "externalId"))?);
                }
            }
            _ => return Err(unsupported()),
        }
    }
    change_members(store, g.id, steps)?;
    if let Some(name) = name.filter(|n| *n != g.name) {
        store.update_group(g.id, &name, &g.who).map_err(internal)?;
    }
    if let Some(external) = external {
        store.set_scim_external("group", g.id, external.as_deref()).map_err(internal)?;
    }
    store.audit("scim", "group.update", &g.address);
    Ok((StatusCode::OK, group_json(store, id, true, base)?))
}

/// The member in `members[value eq "12"]`. Anything else isn't understood,
/// and says so: the provider would think that somebody is off the list.
fn named_in(path: &str) -> Option<Reference> {
    let inside = path.strip_prefix("members[")?.strip_suffix(']')?.trim();
    let (attr, rest) = inside.split_once(char::is_whitespace)?;
    let (op, value) = rest.trim().split_once(char::is_whitespace)?;
    let id = value.trim().trim_matches('"').parse().ok()?;
    (attr == "value" && op == "eq").then_some(Reference { id, list: None })
}

fn delete_group(app: &Shared, id: &str) -> Res {
    let g = group_by_id(&app.store, id)?;
    app.store.delete_group(g.id).map_err(internal)?;
    app.store.audit("scim", "group.delete", &g.address);
    Ok((StatusCode::NO_CONTENT, Value::Null))
}

#[cfg(test)]
mod tests;
