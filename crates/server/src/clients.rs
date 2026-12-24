//! Which Ondura desktop clients use the server: for the Admin Center's
//! overview (connected now, version, the account they are signed in with).
//!
//! An Ondura client sends with every request to the client API (`/api/v1`)
//! the `X-Ondura-Client` header (`Ondura/1.1.105`) and, since core 1.1.106,
//! a few more that say which installation it is:
//!
//! * `X-Ondura-Device`: a random id of the installation (all its apps share it);
//! * `X-Ondura-Device-Name`: the computer's name (percent-encoded);
//! * `X-Ondura-Platform`: operating system and architecture (`windows x86_64`);
//! * `X-Ondura-Main-Account`: `1` on requests of the client's main account (the
//!   first Ondura account signed in there), `0` for its other accounts; the
//!   Mail app's requests leave it out. A client may have more than one
//!   account on this server; the overview groups them by installation and
//!   names the main one.
//!
//! * `X-Ondura-Updates`: whether the person let this server's organisation
//!   manage the client's updates: `allow`, `deny`, `ask` (not asked yet),
//!   `store` (Microsoft Store app, the Store updates it) or `manual` (can't
//!   install updates by itself).
//!
//! Older clients send only the version; they are told apart by address.
//!
//! **Pushed updates.** An admin can ask clients that allowed it to update to
//! a version ([`push`]). The answers of the client API to such a client then
//! carry `X-Ondura-Update: <version>`; the client fetches that release from
//! Ondura's own release feed (GitHub), checks its signature and installs it
//! like an automatic update. The server never hands out files. The request
//! ends once the client reports the version (or a newer one). Where the
//! computer has an agent (`agents`), it is told at once and installs the
//! version also while no Ondura app is open.
//!
//! The last request of each installation and account is kept in memory and
//! written to the table `client_devices` at most every few minutes, so busy
//! clients (long polls) cost no write per request. A client counts as
//! connected while it has the push WebSocket open or made a request in the
//! last [`CONNECTED_FOR`] seconds.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use anyhow::Result;
use axum::http::HeaderMap;
use serde::Serialize;

use crate::db::params;
use crate::store::Store;

/// A request within this many seconds: connected (Meet in the background
/// long-polls every minute, the Drive sync checks every few minutes).
pub const CONNECTED_FOR: i64 = 330;
/// Write a client that keeps asking at most this often.
const WRITE_EVERY: i64 = 300;
/// Clients not seen for this long are forgotten.
const KEEP_FOR: i64 = 90 * 86_400;
/// Most installations kept in memory at once.
const MAX_LIVE: usize = 20_000;
/// Most installations kept of one account: a client makes up its id itself.
const MAX_PER_USER: usize = 50;

/// An installation whose computer this server manages.
const MANAGED: &str = "EXISTS (SELECT 1 FROM managed_devices m WHERE m.user_id = client_devices.user_id AND m.installation = client_devices.device_id)";

/// What a client may say about updates managed by the server.
pub const UPDATE_CHOICES: [&str; 5] = ["allow", "deny", "ask", "store", "manual"];

/// `a` is a newer version than `b` (`1.1.10` > `1.1.9`; suffixes ignored).
pub fn newer(a: &str, b: &str) -> bool {
    let p = |v: &str| v.trim().trim_start_matches('v').split(['-', '+']).next().unwrap_or("").split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (x, y) = (p(a), p(b));
    for i in 0..x.len().max(y.len()) {
        let (m, n) = (x.get(i).copied().unwrap_or(0), y.get(i).copied().unwrap_or(0));
        if m != n {
            return m > n;
        }
    }
    false
}

/// A version as an admin may ask for one: digits and dots.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 20 && v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// What a request says about the client that sent it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hello {
    pub device: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    /// What the person chose for updates managed by this server (see the
    /// module docs); empty when the client doesn't say.
    pub updates: String,
    /// `None`: the request doesn't say.
    pub main: Option<bool>,
}

/// Header text as kept: printable, trimmed, at most `max` characters.
fn clean(v: Option<&str>, max: usize) -> String {
    v.unwrap_or_default().chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

impl Hello {
    /// From the request headers; `None` when it isn't an Ondura client.
    pub fn from_headers(headers: &HeaderMap, ip: std::net::IpAddr) -> Option<Hello> {
        let h = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let client = h("X-Ondura-Client")?;
        // "Ondura/1.1.105", "Ondura-Mail/1.1.105": the part after the slash.
        let version = clean(client.rsplit_once('/').map(|(_, v)| v), 32);
        let device = clean(h("X-Ondura-Device"), 64);
        let device = if device.is_empty() { format!("ip:{}", ip.to_canonical()) } else { device };
        // The client percent-encodes the computer's name (it may be non-ASCII).
        let name = h("X-Ondura-Device-Name").map(crate::admin::urldecode);
        let updates = h("X-Ondura-Updates").filter(|v| UPDATE_CHOICES.contains(v)).unwrap_or_default().to_string();
        Some(Hello { device, name: clean(name.as_deref(), 80), platform: clean(h("X-Ondura-Platform"), 40), version, updates, main: h("X-Ondura-Main-Account").map(|v| v == "1") })
    }
}

#[derive(Debug, Clone, Default)]
struct Live {
    hello: Hello,
    /// Whether it is the main account there, once a request said so.
    main: Option<bool>,
    ip: String,
    last: i64,
    written: i64,
    sockets: u32,
}

type Key = (i64, String);

fn live() -> &'static Mutex<HashMap<Key, Live>> {
    static L: std::sync::OnceLock<Mutex<HashMap<Key, Live>>> = std::sync::OnceLock::new();
    L.get_or_init(Default::default)
}

/// A request of `user` from the client `hello`. Writes to the database
/// only when something changed or the last write is a while ago.
pub fn seen(store: &Store, user: i64, hello: &Hello, ip: std::net::IpAddr) {
    let now = crate::store::now();
    let ip = ip.to_canonical().to_string();
    let write = {
        let mut m = live().lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(&(user, hello.device.clone())) {
            if m.len() >= MAX_LIVE {
                m.retain(|_, l| l.sockets > 0 || l.last >= now - CONNECTED_FOR);
                if m.len() >= MAX_LIVE {
                    return;
                }
            }
            // The account's one not heard of for the longest makes room.
            if m.keys().filter(|k| k.0 == user).count() >= MAX_PER_USER {
                let Some(old) = m.iter().filter(|(k, l)| k.0 == user && l.sockets == 0).min_by_key(|(_, l)| l.last).map(|(k, _)| k.clone()) else { return };
                m.remove(&old);
            }
        }
        let l = m.entry((user, hello.device.clone())).or_default();
        // The Mail app's own requests don't say whether the account is the
        // main one: what the account's other requests said stays.
        let main = hello.main.or(l.main);
        let changed = l.hello.version != hello.version || l.hello.name != hello.name || l.hello.platform != hello.platform || l.ip != ip || l.main != main || (!hello.updates.is_empty() && l.hello.updates != hello.updates);
        l.hello = hello.clone();
        l.main = main;
        l.ip = ip;
        l.last = now;
        let write = changed || now - l.written >= WRITE_EVERY;
        if write {
            l.written = now;
        }
        write.then(|| (l.hello.clone(), main, l.ip.clone()))
    };
    if let Some((h, main, ip)) = write {
        if !h.device.starts_with("ip:") {
            live().lock().unwrap_or_else(|e| e.into_inner()).remove(&(user, format!("ip:{ip}")));
        }
        if let Err(e) = crate::blocking(|| store.save_client(user, &h, main, &ip, now)) {
            tracing::warn!("keeping the client failed: {e:#}");
        }
    }
    // Asked to update and now there: the request is done.
    let key = (user, hello.device.clone());
    if let Some(want) = pushed(store, &key)
        && !newer(&want, &hello.version)
    {
        if let Err(e) = crate::blocking(|| store.set_client_push(std::slice::from_ref(&key), "", "", now)) {
            tracing::warn!("ending the update request failed: {e:#}");
        }
        pushes(store).remove(&key);
    }
}

/// Versions admins asked installations to update to, read from the database
/// once. Per account: what one says about an installation is nothing
/// another one's client has to follow.
fn pushes(store: &Store) -> std::sync::MutexGuard<'static, HashMap<Key, String>> {
    static P: std::sync::OnceLock<Mutex<HashMap<Key, String>>> = std::sync::OnceLock::new();
    P.get_or_init(|| Mutex::new(crate::blocking(|| store.client_pushes()).unwrap_or_else(|e| {
        tracing::warn!("reading update requests failed: {e:#}");
        HashMap::new()
    })))
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

fn pushed(store: &Store, key: &Key) -> Option<String> {
    pushes(store).get(key).cloned()
}

/// The version an answer to this client tells it to install
/// (`X-Ondura-Update`): only when it allowed it and is older.
pub fn update_for(store: &Store, user: i64, hello: &Hello) -> Option<String> {
    if hello.updates != "allow" {
        return None;
    }
    pushed(store, &(user, hello.device.clone())).filter(|v| newer(v, &hello.version))
}

/// Asks `devices` to update to `version` (empty: cancels the request).
/// Only installations that allowed it are asked; the number asked.
pub fn push(store: &Store, devices: &[String], version: &str, by: &str) -> Result<usize> {
    let now = crate::store::now();
    let asked: Vec<Key> = store.clients(0)?.into_iter().filter(|c| devices.contains(&c.device) && (version.is_empty() || c.updates == "allow")).map(|c| (c.user_id, c.device)).collect();
    store.set_client_push(&asked, version, by, now)?;
    let mut p = pushes(store);
    for key in &asked {
        if version.is_empty() {
            p.remove(key);
        } else {
            p.insert(key.clone(), version.to_string());
        }
    }
    drop(p);
    crate::agents::update_asked(store, devices)?;
    Ok(devices.iter().filter(|d| asked.iter().any(|(_, a)| a == *d)).count())
}

/// The account, the device and a hash of what it presents.
type SignIn = (i64, String, [u8; 32]);

/// Which app passwords installations and phones sign in with, noted once
/// each, for as long as the server runs.
fn sign_ins() -> std::sync::MutexGuard<'static, HashSet<SignIn>> {
    static S: std::sync::OnceLock<Mutex<HashSet<SignIn>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes the app password a request of this device came with, so that an
/// administrator can sign the device out.
pub fn signed_in_with(store: &Store, user: i64, device: &str, headers: &HeaderMap) {
    use sha2::Digest;
    let Some((_, password)) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(crate::auth::parse_basic) else { return };
    let password = crate::auth::normalize_app_password(&password);
    if device.starts_with("ip:") || password.len() < 16 {
        return;
    }
    let key = (user, device.to_string(), sha2::Sha256::digest(password.as_bytes()).into());
    if sign_ins().contains(&key) {
        return;
    }
    match crate::blocking(|| store.note_sign_in(user, device, &password)) {
        // The account's own password: asked again only after a restart.
        Ok(_) => {
            let mut known = sign_ins();
            if known.len() >= MAX_LIVE {
                known.clear();
            }
            known.insert(key);
        }
        Err(e) => tracing::warn!("noting how a device signs in failed: {e:#}"),
    }
}

/// The push WebSocket of a client opened (`true`) or closed.
pub fn socket(user: i64, device: &str, open: bool) {
    let mut m = live().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = m.get_mut(&(user, device.to_string())) {
        if open {
            l.sockets += 1;
        } else {
            l.sockets = l.sockets.saturating_sub(1);
            l.last = crate::store::now();
        }
    }
}

/// Versions of the Ondura desktop apps published on GitHub, newest first
/// (for the admin's choice; empty when GitHub can't be reached). Kept for
/// an hour.
pub async fn releases() -> Vec<String> {
    static CACHE: Mutex<(i64, Vec<String>)> = Mutex::new((0, Vec::new()));
    let now = crate::store::now();
    {
        let c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if now - c.0 < 3600 && !c.1.is_empty() {
            return c.1.clone();
        }
    }
    let url = "https://api.github.com/repos/Ondura-Suite/Ondura-Core/releases?per_page=30";
    let list = match tokio::time::timeout(std::time::Duration::from_secs(10), crate::fetch::get_bytes(url, 4 << 20, "application/vnd.github+json")).await {
        Ok(Ok(body)) => parse_releases(&body),
        Ok(Err(e)) => {
            tracing::info!("listing client releases failed: {e:#}");
            Vec::new()
        }
        Err(_) => Vec::new(),
    };
    if !list.is_empty() {
        *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = (now, list.clone());
    }
    list
}

fn parse_releases(body: &[u8]) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let mut out: Vec<String> = v
        .as_array()
        .map(|a| a.iter().filter(|r| r["draft"] != true && r["prerelease"] != true).filter_map(|r| r["tag_name"].as_str()).map(|t| t.trim_start_matches('v').to_string()).filter(|t| valid_version(t)).collect())
        .unwrap_or_default();
    out.sort_by(|a, b| if newer(a, b) { std::cmp::Ordering::Less } else if newer(b, a) { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal });
    out.dedup();
    out
}

/// One installation and account, as the overview lists it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub user_id: i64,
    pub device: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    pub main: bool,
    pub ip: String,
    pub updates: String,
    /// The version an admin asked it to update to (empty: none).
    pub push_version: String,
    pub push_at: i64,
    pub push_by: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub connected: bool,
    /// When an administrator signed it out of the account, 0: it is signed in.
    pub signed_out: i64,
    /// The computer's agent, when this server manages it (see `agents`).
    pub managed: Option<crate::agents::Managed>,
}

/// The clients seen in the last [`KEEP_FOR`], with what memory knows on top.
pub fn list(store: &Store) -> Result<Vec<Client>> {
    let now = crate::store::now();
    let mut out = store.clients(now - KEEP_FOR)?;
    // An older client known by its address that now reports its id (an
    // old process of it may still be running for a moment): shown once.
    let ids: Vec<(i64, String)> = out.iter().filter(|c| !c.device.starts_with("ip:")).map(|c| (c.user_id, c.ip.clone())).collect();
    out.retain(|c| !c.device.starts_with("ip:") || !ids.iter().any(|(u, ip)| *u == c.user_id && (*ip == c.ip || c.last_seen < now - CONNECTED_FOR)));
    let mut managed = crate::agents::by_client(store)?;
    let m = live().lock().unwrap_or_else(|e| e.into_inner());
    for c in &mut out {
        if let Some(l) = m.get(&(c.user_id, c.device.clone())) {
            c.last_seen = c.last_seen.max(l.last);
            c.connected = l.sockets > 0 || l.last >= now - CONNECTED_FOR;
            c.main = l.main.unwrap_or(c.main);
        } else {
            c.connected = c.last_seen >= now - CONNECTED_FOR;
        }
        c.managed = managed.remove(&(c.user_id, c.device.clone()));
    }
    Ok(out)
}

impl Store {
    fn save_client(&self, user: i64, h: &Hello, main: Option<bool>, ip: &str, now: i64) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO client_devices (user_id, device_id, name, platform, version, main, ip, first_seen, last_seen, updates) VALUES (?1, ?2, ?3, ?4, ?5, CASE WHEN ?6 = 1 THEN 1 ELSE 0 END, ?7, ?8, ?8, ?9)
             ON CONFLICT (user_id, device_id) DO UPDATE SET name = CASE WHEN excluded.name = '' THEN client_devices.name ELSE excluded.name END,
             platform = CASE WHEN excluded.platform = '' THEN client_devices.platform ELSE excluded.platform END,
             version = excluded.version, main = CASE WHEN ?6 < 0 THEN client_devices.main ELSE excluded.main END, ip = excluded.ip, last_seen = excluded.last_seen,
             updates = CASE WHEN excluded.updates = '' THEN client_devices.updates ELSE excluded.updates END",
            params![user, &h.device, &h.name, &h.platform, &h.version, main.map_or(-1, i64::from), ip, now, &h.updates],
        )?;
        // (Managed computers stay until somebody ends that.)
        db.execute(&format!("DELETE FROM client_devices WHERE last_seen < ?1 AND NOT {MANAGED}"), params![now - KEEP_FOR])?;
        db.execute(
            &format!("DELETE FROM client_devices WHERE user_id = ?1 AND NOT {MANAGED} AND device_id NOT IN (SELECT device_id FROM client_devices WHERE user_id = ?1 ORDER BY last_seen DESC, device_id LIMIT ?2)"),
            params![user, MAX_PER_USER as i64],
        )?;
        // The account's entries from before its client reported an id (an
        // older version, known only by its address): from this address it
        // is this computer now; from another one (the address changed, or
        // the computer was updated meanwhile) as soon as it isn't
        // connected any more. One still connected stays: a second computer.
        if !h.device.starts_with("ip:") {
            db.execute(
                "DELETE FROM client_devices WHERE user_id = ?1 AND device_id LIKE 'ip:%' AND (device_id = ?2 OR last_seen < ?3)",
                params![user, format!("ip:{ip}"), now - CONNECTED_FOR],
            )?;
        }
        Ok(())
    }

    /// Clients seen since `since`, newest first.
    pub fn clients(&self, since: i64) -> Result<Vec<Client>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT user_id, device_id, name, platform, version, main, ip, first_seen, last_seen, updates, push_version, push_at, push_by, signed_out FROM client_devices WHERE last_seen >= ?1 OR {MANAGED} ORDER BY last_seen DESC"))?;
        st.query_map([since], |r| {
            Ok(Client {
                user_id: r.get(0)?,
                device: r.get(1)?,
                name: r.get(2)?,
                platform: r.get(3)?,
                version: r.get(4)?,
                main: r.get::<_, i64>(5)? != 0,
                ip: r.get(6)?,
                first_seen: r.get(7)?,
                last_seen: r.get(8)?,
                updates: r.get(9)?,
                push_version: r.get(10)?,
                push_at: r.get(11)?,
                push_by: r.get(12)?,
                signed_out: r.get(13)?,
                connected: false,
                managed: None,
            })
        })
    }

    /// Installations asked to update, with the version.
    fn client_pushes(&self) -> Result<HashMap<Key, String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT user_id, device_id, push_version FROM client_devices WHERE push_version <> ''")?;
        Ok(st.query_map([0i64; 0], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?.into_iter().collect())
    }

    fn set_client_push(&self, clients: &[Key], version: &str, by: &str, now: i64) -> Result<()> {
        let db = self.db();
        for (user, device) in clients {
            db.execute(
                "UPDATE client_devices SET push_version = ?1, push_at = ?2, push_by = ?3 WHERE user_id = ?4 AND device_id = ?5",
                params![version, if version.is_empty() { 0 } else { now }, by, user, device],
            )?;
        }
        Ok(())
    }

    fn note_sign_in(&self, user: i64, device: &str, password: &str) -> Result<()> {
        if self.app_password_user(password)? != Some(user) {
            return Ok(());
        }
        let db = self.db();
        db.execute("INSERT INTO device_sign_ins (user_id, device_id, token) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING", params![user, device, crate::store::kept_token(password)])?;
        db.execute("UPDATE client_devices SET signed_out = 0 WHERE user_id = ?1 AND device_id = ?2 AND signed_out <> 0", params![user, device])?;
        Ok(())
    }

    /// Signs a computer or phone out of the account: the app passwords it
    /// signed in with stop working, and with them its open connections.
    /// Nothing on the device is touched. The number of app passwords; none
    /// when it signs in with the account's own password.
    pub fn sign_out_device(&self, user: i64, device: &str) -> Result<usize> {
        let tokens: Vec<String> = self.db_read().query_all("SELECT token FROM device_sign_ins WHERE user_id = ?1 AND device_id = ?2", params![user, device], |r| r.get(0))?;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            for t in &tokens {
                tx.execute("DELETE FROM app_passwords WHERE user_id = ?1 AND token = ?2", params![user, t])?;
            }
            if !tokens.is_empty() {
                tx.execute("UPDATE client_devices SET signed_out = ?1 WHERE user_id = ?2 AND device_id = ?3", params![crate::store::now(), user, device])?;
            }
            tx.commit()?;
        }
        crate::auth::forget(user);
        Ok(tokens.len())
    }

    /// Forget a client (the Admin Center's "remove"); its computer is no
    /// longer managed, and the agent there switches itself off.
    pub fn remove_client(&self, user: i64, device: &str) -> Result<()> {
        self.end_management(user, device)?;
        self.db().execute("DELETE FROM client_devices WHERE user_id = ?1 AND device_id = ?2", params![user, device])?;
        self.db().execute("DELETE FROM device_sign_ins WHERE user_id = ?1 AND device_id = ?2", params![user, device])?;
        sign_ins().retain(|(u, d, _)| *u != user || d != device);
        live().lock().unwrap_or_else(|e| e.into_inner()).remove(&(user, device.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip() -> std::net::IpAddr {
        std::net::IpAddr::from([192, 0, 2, 4])
    }

    #[test]
    fn headers_say_which_client() {
        let mut h = HeaderMap::new();
        assert!(Hello::from_headers(&h, ip()).is_none());
        h.insert("X-Ondura-Client", HeaderValue::from_static("Ondura/1.1.105"));
        let old = Hello::from_headers(&h, ip()).unwrap();
        assert_eq!((old.version.as_str(), old.device.as_str(), old.main), ("1.1.105", "ip:192.0.2.4", None));
        h.insert("X-Ondura-Device", HeaderValue::from_static("4f1c"));
        h.insert("X-Ondura-Device-Name", HeaderValue::from_static("  NIKLAS-PC "));
        h.insert("X-Ondura-Platform", HeaderValue::from_static("windows x86_64"));
        h.insert("X-Ondura-Main-Account", HeaderValue::from_static("1"));
        let new = Hello::from_headers(&h, ip()).unwrap();
        assert_eq!(new, Hello { device: "4f1c".into(), name: "NIKLAS-PC".into(), platform: "windows x86_64".into(), version: "1.1.105".into(), updates: String::new(), main: Some(true) });
        h.insert("X-Ondura-Device-Name", HeaderValue::from_str(&"x".repeat(500)).unwrap());
        assert_eq!(Hello::from_headers(&h, ip()).unwrap().name.len(), 80);
        h.insert("X-Ondura-Device-Name", HeaderValue::from_static("Niklas%E2%80%99 MacBook"));
        assert_eq!(Hello::from_headers(&h, ip()).unwrap().name, "Niklas’ MacBook");
    }

    #[test]
    fn clients_are_kept_and_listed() {
        let (store, user) = crate::store::test_store();
        let hello = Hello { device: "dev-a".into(), name: "PC".into(), platform: "linux x86_64".into(), version: "1.1.106".into(), updates: String::new(), main: Some(true) };
        seen(&store, user.id, &hello, ip());
        // A request of the Mail app (no main mark) keeps the mark.
        seen(&store, user.id, &Hello { main: None, ..hello.clone() }, ip());
        let all = list(&store).unwrap();
        let c = all.iter().find(|c| c.device == "dev-a").unwrap();
        assert!(c.connected && c.main);
        assert_eq!((c.version.as_str(), c.name.as_str(), c.ip.as_str()), ("1.1.106", "PC", "192.0.2.4"));
        // An update is written at once.
        seen(&store, user.id, &Hello { version: "1.1.107".into(), ..hello.clone() }, ip());
        assert_eq!(store.clients(0).unwrap().iter().find(|c| c.device == "dev-a").unwrap().version, "1.1.107");
        store.remove_client(user.id, "dev-a").unwrap();
        assert!(list(&store).unwrap().iter().all(|c| c.device != "dev-a"));
        // No longer the main account there.
        seen(&store, user.id, &Hello { main: Some(false), ..hello }, ip());
        assert!(!list(&store).unwrap()[0].main);
    }

    #[test]
    fn releases_are_read_from_github() {
        let body = br#"[{"tag_name":"v1.1.105","draft":false,"prerelease":false},{"tag_name":"v1.1.107","draft":false,"prerelease":false},{"tag_name":"v1.2.0-rc1","prerelease":true},{"tag_name":"v1.1.106","draft":true}]"#;
        assert_eq!(parse_releases(body), vec!["1.1.107".to_string(), "1.1.105".to_string()]);
    }

    #[test]
    fn an_old_entry_by_address_goes_once_the_computer_reports_its_id() {
        let (store, user) = crate::store::test_store();
        let addr = std::net::IpAddr::from([192, 0, 2, 99]);
        let old = Hello { device: "ip:192.0.2.99".into(), version: "1.1.105".into(), ..Default::default() };
        seen(&store, user.id, &old, addr);
        assert!(list(&store).unwrap().iter().any(|c| c.device == old.device));
        seen(&store, user.id, &Hello { device: "dev-new".into(), version: "1.1.106".into(), main: Some(true), ..Default::default() }, addr);
        let all = list(&store).unwrap();
        assert!(all.iter().all(|c| c.device != old.device) && all.iter().any(|c| c.device == "dev-new"));
        assert!(store.clients(0).unwrap().iter().all(|c| c.device != old.device));
        // Last seen from another address, a while ago (the address changed
        // overnight): gone too; one still connected elsewhere stays.
        let t = crate::store::now();
        store.save_client(user.id, &Hello { device: "ip:198.51.100.1".into(), version: "1.1.105".into(), ..Default::default() }, None, "198.51.100.1", t - 3600).unwrap();
        store.save_client(user.id, &Hello { device: "ip:198.51.100.2".into(), version: "1.1.105".into(), ..Default::default() }, None, "198.51.100.2", t).unwrap();
        let shown = list(&store).unwrap();
        assert!(shown.iter().all(|c| c.device != "ip:198.51.100.1") && shown.iter().any(|c| c.device == "ip:198.51.100.2"));
        store.save_client(user.id, &Hello { device: "dev-new".into(), version: "1.1.106".into(), ..Default::default() }, Some(true), "192.0.2.99", t).unwrap();
        let kept: Vec<String> = store.clients(0).unwrap().into_iter().map(|c| c.device).collect();
        assert!(!kept.contains(&"ip:198.51.100.1".to_string()) && kept.contains(&"ip:198.51.100.2".to_string()));
    }

    #[test]
    fn an_account_has_a_bounded_number_of_clients() {
        let (store, user) = crate::store::test_store();
        for n in 0..MAX_PER_USER + 30 {
            seen(&store, user.id, &Hello { device: format!("made-up-{n}"), version: "1.1.106".into(), ..Default::default() }, ip());
        }
        assert_eq!(store.clients(0).unwrap().len(), MAX_PER_USER);
        assert!(live().lock().unwrap().keys().filter(|k| k.0 == user.id).count() <= MAX_PER_USER);
    }

    #[test]
    fn versions_compare() {
        assert!(newer("1.1.10", "1.1.9") && !newer("1.1.9", "1.1.9") && !newer("1.0.0", "1.1.0"));
        assert!(valid_version("1.1.107") && !valid_version("1.1") && !valid_version("1.1.x") && !valid_version("../1.1.1"));
    }

    #[test]
    fn updates_are_pushed_only_with_consent() {
        let (store, user) = crate::store::test_store();
        let yes = Hello { device: "dev-yes".into(), version: "1.1.106".into(), updates: "allow".into(), main: Some(true), ..Default::default() };
        let no = Hello { device: "dev-no".into(), version: "1.1.106".into(), updates: "deny".into(), main: Some(true), ..Default::default() };
        seen(&store, user.id, &yes, ip());
        seen(&store, user.id, &no, ip());
        assert_eq!(push(&store, &["dev-yes".into(), "dev-no".into()], "1.1.108", "admin@example.com").unwrap(), 1);
        assert_eq!(update_for(&store, user.id, &yes).as_deref(), Some("1.1.108"));
        assert_eq!(update_for(&store, user.id, &no), None);
        // Taken back by the person: no longer told.
        assert_eq!(update_for(&store, user.id, &Hello { updates: "deny".into(), ..yes.clone() }), None);
        // Another account that names the same installation neither gets the
        // request nor ends it.
        let other = store.create_user("ben@example.com", "Ben", "pw", "user").unwrap().id;
        seen(&store, other, &Hello { version: "9.9.9".into(), ..yes.clone() }, ip());
        assert_eq!(update_for(&store, other, &yes), None);
        assert_eq!(update_for(&store, user.id, &yes).as_deref(), Some("1.1.108"));
        let c = store.clients(0).unwrap().into_iter().find(|c| c.device == "dev-yes" && c.user_id == user.id).unwrap();
        assert_eq!((c.push_version.as_str(), c.updates.as_str(), c.push_by.as_str()), ("1.1.108", "allow", "admin@example.com"));
        // Updated: the request is done.
        let done = Hello { version: "1.1.108".into(), ..yes };
        seen(&store, user.id, &done, ip());
        assert_eq!(update_for(&store, user.id, &done), None);
        assert!(store.clients(0).unwrap().iter().all(|c| c.push_version.is_empty()));
    }
}
