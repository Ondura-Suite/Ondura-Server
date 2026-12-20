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
//! Older clients send only the version; they are told apart by address.
//!
//! The last request of each installation and account is kept in memory and
//! written to the table `client_devices` at most every few minutes, so busy
//! clients (long polls) cost no write per request. A client counts as
//! connected while it has the push WebSocket open or made a request in the
//! last [`CONNECTED_FOR`] seconds.

use std::collections::HashMap;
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

/// What a request says about the client that sent it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hello {
    pub device: String,
    pub name: String,
    pub platform: String,
    pub version: String,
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
        Some(Hello { device, name: clean(name.as_deref(), 80), platform: clean(h("X-Ondura-Platform"), 40), version, main: h("X-Ondura-Main-Account").map(|v| v == "1") })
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
        if m.len() >= MAX_LIVE && !m.contains_key(&(user, hello.device.clone())) {
            m.retain(|_, l| l.sockets > 0 || l.last >= now - CONNECTED_FOR);
            if m.len() >= MAX_LIVE {
                return;
            }
        }
        let l = m.entry((user, hello.device.clone())).or_default();
        // The Mail app's own requests don't say whether the account is the
        // main one: what the account's other requests said stays.
        let main = hello.main.or(l.main);
        let changed = l.hello.version != hello.version || l.hello.name != hello.name || l.hello.platform != hello.platform || l.ip != ip || l.main != main;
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
    if let Some((h, main, ip)) = write
        && let Err(e) = crate::blocking(|| store.save_client(user, &h, main, &ip, now))
    {
        tracing::warn!("keeping the client failed: {e:#}");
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
    pub first_seen: i64,
    pub last_seen: i64,
    pub connected: bool,
}

/// The clients seen in the last [`KEEP_FOR`], with what memory knows on top.
pub fn list(store: &Store) -> Result<Vec<Client>> {
    let now = crate::store::now();
    let mut out = store.clients(now - KEEP_FOR)?;
    let m = live().lock().unwrap_or_else(|e| e.into_inner());
    for c in &mut out {
        if let Some(l) = m.get(&(c.user_id, c.device.clone())) {
            c.last_seen = c.last_seen.max(l.last);
            c.connected = l.sockets > 0 || l.last >= now - CONNECTED_FOR;
            c.main = l.main.unwrap_or(c.main);
        } else {
            c.connected = c.last_seen >= now - CONNECTED_FOR;
        }
    }
    Ok(out)
}

impl Store {
    fn save_client(&self, user: i64, h: &Hello, main: Option<bool>, ip: &str, now: i64) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO client_devices (user_id, device_id, name, platform, version, main, ip, first_seen, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, CASE WHEN ?6 = 1 THEN 1 ELSE 0 END, ?7, ?8, ?8)
             ON CONFLICT (user_id, device_id) DO UPDATE SET name = CASE WHEN excluded.name = '' THEN client_devices.name ELSE excluded.name END,
             platform = CASE WHEN excluded.platform = '' THEN client_devices.platform ELSE excluded.platform END,
             version = excluded.version, main = CASE WHEN ?6 < 0 THEN client_devices.main ELSE excluded.main END, ip = excluded.ip, last_seen = excluded.last_seen",
            params![user, &h.device, &h.name, &h.platform, &h.version, main.map_or(-1, i64::from), ip, now],
        )?;
        db.execute("DELETE FROM client_devices WHERE last_seen < ?1", params![now - KEEP_FOR])?;
        Ok(())
    }

    /// Clients seen since `since`, newest first.
    pub fn clients(&self, since: i64) -> Result<Vec<Client>> {
        let db = self.db_read();
        let st = db.prepare("SELECT user_id, device_id, name, platform, version, main, ip, first_seen, last_seen FROM client_devices WHERE last_seen >= ?1 ORDER BY last_seen DESC")?;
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
                connected: false,
            })
        })
    }

    /// Forget a client (the Admin Center's "remove").
    pub fn remove_client(&self, user: i64, device: &str) -> Result<()> {
        self.db().execute("DELETE FROM client_devices WHERE user_id = ?1 AND device_id = ?2", params![user, device])?;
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
        assert_eq!(new, Hello { device: "4f1c".into(), name: "NIKLAS-PC".into(), platform: "windows x86_64".into(), version: "1.1.105".into(), main: Some(true) });
        h.insert("X-Ondura-Device-Name", HeaderValue::from_str(&"x".repeat(500)).unwrap());
        assert_eq!(Hello::from_headers(&h, ip()).unwrap().name.len(), 80);
        h.insert("X-Ondura-Device-Name", HeaderValue::from_static("Niklas%E2%80%99 MacBook"));
        assert_eq!(Hello::from_headers(&h, ip()).unwrap().name, "Niklas’ MacBook");
    }

    #[test]
    fn clients_are_kept_and_listed() {
        let (store, user) = crate::store::test_store();
        let hello = Hello { device: "dev-a".into(), name: "PC".into(), platform: "linux x86_64".into(), version: "1.1.106".into(), main: Some(true) };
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
}
