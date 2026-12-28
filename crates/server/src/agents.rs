//! Managed computers: the Ondura agent, a service of the operating system
//! that keeps a direct line to this server, whether or not an Ondura app is
//! open.
//!
//! It runs only where the person at the computer agreed that this server's
//! organisation manages Ondura there. The Ondura app then enrolls the
//! computer with the person's sign-in (`POST /api/v1/device/enroll`) and
//! hands the agent an id and a secret of its own; the agent never has a
//! password of the account and reaches nothing but this module.
//!
//! * `POST /api/v1/device/enroll` → `{ id, secret }`. The computer belongs to
//!   the account; an account may have several.
//! * `POST /api/v1/device/check` `{ id }` → `{ managed }`: whether an
//!   administrator has ended the management meanwhile.
//! * `POST /api/v1/device/withdraw` `{ id }`: the person took it back.
//! * `GET /api/v1/agent/ws`, WebSocket, `Authorization: Bearer <id>.<secret>`.
//!   `410 Gone` with `X-Ondura-Agent: gone` says that the computer isn't
//!   managed any more; the agent switches itself off then.
//!
//! What the server can ask for is a fixed, short list: install a version of
//! Ondura (`{"type":"update","version":…}`; it still comes from Ondura's own
//! releases and is only installed with a valid signature) and send the
//! computer's data again (`{"type":"report"}`). There is no way to run
//! programs or to read files.
//!
//! The agent tells about the hardware and the operating system ([`Report`]),
//! nothing about the person: no user names, files or installed programs.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::app::Shared;
use crate::clients::Hello;
use crate::db::params;
use crate::http::{Line, Peer};
use crate::store::{Store, User, now};
use crate::webmail::{ApiResult, internal};
use crate::websocket::{Held, Next, Socket, too_many};

/// Most managed computers of one account; the one not heard of for the
/// longest makes room for a new one.
const MAX_PER_USER: i64 = 50;
/// How often a connected agent's right to be here is looked at again.
const RECHECK: Duration = Duration::from_secs(300);
/// The largest message of an agent.
const MAX_MESSAGE: usize = 32 << 10;

/// What an agent tells about its computer. Everything in it is what the
/// computer says about itself: text for the Admin Center, nothing to rely on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Report {
    pub computer: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub manufacturer: String,
    pub model: String,
    pub serial: String,
    pub board: String,
    pub bios: String,
    pub cpu: String,
    pub cores: u32,
    /// Bytes.
    pub memory: u64,
    pub disks: Vec<Disk>,
    /// The drive the system is on, in bytes.
    pub system_total: u64,
    pub system_free: u64,
    pub graphics: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Disk {
    pub model: String,
    /// Bytes.
    pub size: u64,
    /// `ssd`, `hdd` or empty.
    pub kind: String,
}

fn short(s: &mut String) {
    *s = s.chars().filter(|c| !c.is_control()).take(120).collect::<String>().trim().to_string();
}

impl Report {
    /// Cut to what is kept: short texts, short lists, sizes a browser's
    /// numbers and the database can hold.
    fn cut(mut self) -> Report {
        const MOST: u64 = 1 << 52;
        for s in [&mut self.computer, &mut self.os, &mut self.os_version, &mut self.arch, &mut self.manufacturer, &mut self.model, &mut self.serial, &mut self.board, &mut self.bios, &mut self.cpu] {
            short(s);
        }
        self.disks.truncate(16);
        for d in &mut self.disks {
            short(&mut d.model);
            if !matches!(d.kind.as_str(), "ssd" | "hdd") {
                d.kind.clear();
            }
            d.size = d.size.min(MOST);
        }
        self.graphics.truncate(8);
        self.graphics.iter_mut().for_each(short);
        for n in [&mut self.memory, &mut self.system_total, &mut self.system_free] {
            *n = (*n).min(MOST);
        }
        self
    }
}

/// A managed computer, as the Admin Center shows it with its client.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Managed {
    pub id: String,
    #[serde(skip)]
    pub user_id: i64,
    #[serde(skip)]
    pub installation: String,
    pub enrolled: i64,
    pub last_seen: i64,
    /// The agent has its line to the server open.
    pub online: bool,
    pub version: String,
    pub report: Report,
    /// When the data came, 0: not yet.
    pub reported: i64,
    /// Where an update stands: `waiting` (an Ondura app is open and installs
    /// it itself), `loading`, `installing`, `failed` or empty.
    pub state: String,
    pub state_text: String,
    pub state_at: i64,
}

/// Something an agent's connection has to look at.
#[derive(Debug, Clone, PartialEq)]
enum News {
    /// The update asked for changed, or the computer isn't managed any more.
    Look,
    Report,
}

fn news() -> &'static broadcast::Sender<(String, News)> {
    static N: OnceLock<broadcast::Sender<(String, News)>> = OnceLock::new();
    N.get_or_init(|| broadcast::channel(256).0)
}

/// Open connections by id of the computer.
fn online() -> std::sync::MutexGuard<'static, HashMap<String, u32>> {
    static O: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    O.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Counts a connection for as long as it lives.
struct Online(String);

impl Online {
    fn new(id: &str) -> Online {
        *online().entry(id.to_string()).or_default() += 1;
        Online(id.to_string())
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        let mut m = online();
        if let Some(n) = m.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.0);
            }
        }
    }
}

/// Tells the agents of these installations at once that an update was asked
/// for or taken back.
pub fn update_asked(store: &Store, devices: &[String]) -> Result<()> {
    for m in store.managed()? {
        if devices.contains(&m.installation) {
            let _ = news().send((m.id, News::Look));
        }
    }
    Ok(())
}

/// Asks the agent of a computer for its data; whether it is there to answer.
pub fn ask_report(id: &str) -> bool {
    online().contains_key(id) && news().send((id.to_string(), News::Report)).is_ok()
}

fn hash(secret: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(secret.as_bytes()))
}

fn random(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::fill(&mut b[..]);
    hex::encode(b)
}

const COLUMNS: &str = "id, user_id, installation, created, last_seen, version, report, reported, state, state_text, state_at";

fn managed_from_row(r: &crate::db::Row) -> Result<Managed> {
    Ok(Managed {
        id: r.get(0)?,
        user_id: r.get(1)?,
        installation: r.get(2)?,
        enrolled: r.get(3)?,
        last_seen: r.get(4)?,
        online: false,
        version: r.get(5)?,
        report: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        reported: r.get(7)?,
        state: r.get(8)?,
        state_text: r.get(9)?,
        state_at: r.get(10)?,
    })
}

impl Store {
    /// Enrolls the computer of the client `installation`; its id and secret.
    /// Enrolled before by the same account, the older entry goes.
    fn enroll(&self, user: i64, installation: &str) -> Result<(String, String)> {
        let (id, secret) = (random(16), random(32));
        let t = now();
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM managed_devices WHERE user_id = ?1 AND installation = ?2", params![user, installation])?;
        tx.execute(
            "DELETE FROM managed_devices WHERE user_id = ?1 AND id NOT IN (SELECT id FROM managed_devices WHERE user_id = ?1 ORDER BY last_seen DESC, id LIMIT ?2)",
            params![user, MAX_PER_USER - 1],
        )?;
        tx.execute(
            "INSERT INTO managed_devices (id, user_id, installation, secret, created, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![&id, user, installation, hash(&secret), t],
        )?;
        tx.commit()?;
        Ok((id, secret))
    }

    /// All managed computers.
    pub fn managed(&self) -> Result<Vec<Managed>> {
        let mut all = self.db_read().query_all(&format!("SELECT {COLUMNS} FROM managed_devices ORDER BY last_seen DESC"), params![], managed_from_row)?;
        let on = online();
        all.iter_mut().for_each(|m| m.online = on.contains_key(&m.id));
        Ok(all)
    }

    fn managed_by_id(&self, id: &str) -> Result<Option<(Managed, String)>> {
        let list = self.db_read().query_all(&format!("SELECT {COLUMNS}, secret FROM managed_devices WHERE id = ?1"), params![id], |r| Ok((managed_from_row(r)?, r.get(11)?)))?;
        Ok(list.into_iter().next())
    }

    /// Ends the management of a computer of `user`; whether there was one.
    fn withdraw(&self, user: i64, id: &str) -> Result<bool> {
        let gone = self.db().execute("DELETE FROM managed_devices WHERE user_id = ?1 AND id = ?2", params![user, id])? > 0;
        let _ = news().send((id.to_string(), News::Look));
        Ok(gone)
    }

    /// The same by the client's installation (the Admin Center's "remove").
    pub fn end_management(&self, user: i64, installation: &str) -> Result<()> {
        for m in self.managed()?.into_iter().filter(|m| m.user_id == user && m.installation == installation) {
            self.withdraw(user, &m.id)?;
        }
        Ok(())
    }

    fn agent_seen(&self, id: &str, version: &str) -> Result<()> {
        self.db().execute("UPDATE managed_devices SET last_seen = ?1, version = ?2 WHERE id = ?3", params![now(), version, id])?;
        Ok(())
    }

    fn agent_reported(&self, id: &str, report: &Report) -> Result<()> {
        self.db().execute("UPDATE managed_devices SET report = ?1, reported = ?2 WHERE id = ?3", params![serde_json::to_string(report)?, now(), id])?;
        Ok(())
    }

    fn agent_state(&self, id: &str, state: &str, text: &str) -> Result<()> {
        self.db().execute("UPDATE managed_devices SET state = ?1, state_text = ?2, state_at = ?3 WHERE id = ?4", params![state, text, now(), id])?;
        Ok(())
    }
}

/// `POST /api/v1/device/…`, for the signed-in Ondura app.
pub fn device_api(app: &Shared, user: &User, what: &str, headers: &HeaderMap, body: &Bytes, ip: std::net::IpAddr) -> ApiResult {
    #[derive(Deserialize)]
    struct Which {
        id: String,
    }
    let store = &app.store;
    let which = || crate::webmail::parse::<Which>(body).map(|w| w.id);
    match what {
        "enroll" => {
            // Known to the server by its request just now (`clients::seen`).
            let hello = Hello::from_headers(headers, ip).filter(|h| !h.device.starts_with("ip:"));
            let Some(hello) = hello else { return Err((StatusCode::BAD_REQUEST, "This client doesn't say which computer it is.".into())) };
            let (id, secret) = store.enroll(user.id, &hello.device).map_err(internal)?;
            store.audit(&user.email, "device.enroll", &format!("{} {id}", hello.name));
            Ok(json!({ "id": id, "secret": secret }))
        }
        "check" => {
            let found = store.managed_by_id(&which()?).map_err(internal)?;
            Ok(json!({ "managed": found.is_some_and(|(m, _)| m.user_id == user.id) }))
        }
        "withdraw" => {
            let id = which()?;
            let gone = store.withdraw(user.id, &id).map_err(internal)?;
            if gone {
                store.audit(&user.email, "device.withdraw", &id);
            }
            Ok(json!({ "withdrawn": gone }))
        }
        _ => Err((StatusCode::NOT_FOUND, "not found".into())),
    }
}

fn gone() -> Response {
    (StatusCode::GONE, [("X-Ondura-Agent", "gone")], "This computer is not managed by this server").into_response()
}

/// The agent's line to the server.
pub async fn ws_route(ws: WebSocketUpgrade, State(app): State<Shared>, Extension(peer): Extension<Peer>, Extension(line): Extension<Line>, headers: HeaderMap) -> Response {
    let ip = crate::http::client_ip(&app, peer.0, &headers);
    let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).and_then(|t| t.trim().split_once('.'));
    let Some((id, secret)) = token else { return (StatusCode::UNAUTHORIZED, "Not signed in").into_response() };
    let found = crate::blocking(|| {
        let Some((m, kept)) = app.store.managed_by_id(id)? else { return Ok(None) };
        anyhow::Ok(app.store.user(m.user_id)?.map(|u| (m, kept, u)))
    });
    let (managed, kept, user) = match found {
        Ok(Some(f)) => f,
        // Deleted here by the person, an administrator or with the account.
        Ok(None) => return gone(),
        // "Later", never "not managed".
        Err(e) => return crate::http::not_checked(&e),
    };
    if !crate::smime::ct_eq(hash(secret).as_bytes(), kept.as_bytes()) {
        return (StatusCode::UNAUTHORIZED, "Not signed in").into_response();
    }
    if !user.enabled {
        return (StatusCode::FORBIDDEN, "The account is switched off").into_response();
    }
    let Some(held) = Held::new(&app, line, ip, peer, Some(user.id)) else { return too_many() };
    // To the rest of the server it is the client it was enrolled by, one
    // that allowed updates.
    let Some(hello) = Hello::from_headers(&headers, ip) else { return (StatusCode::BAD_REQUEST, "Which version?").into_response() };
    let hello = Hello { device: managed.installation, updates: "allow".into(), main: None, ..hello };
    let id = managed.id;
    held.open(app.clone(), ws, MAX_MESSAGE, move |socket| async move {
        // Before anything is looked up: nothing that happens now is missed.
        let rx = news().subscribe();
        let counted = Online::new(&id);
        crate::clients::seen(&app.store, user.id, &hello, ip);
        crate::clients::socket(user.id, &hello.device, true);
        line_loop(&app, socket, &user, &id, &hello, rx).await;
        crate::clients::socket(user.id, &hello.device, false);
        drop(counted);
        note(crate::blocking(|| app.store.agent_seen(&id, &hello.version)));
    })
}

fn note(r: Result<()>) {
    if let Err(e) = r {
        tracing::warn!("managed computer: {e:#}");
    }
}

/// Where a connected computer stands.
#[derive(Debug, PartialEq)]
enum Standing {
    Managed,
    /// Its account is switched off, which may be for a day: the agent isn't
    /// told anything, and comes back until it is let in again.
    Off,
    Gone,
}

/// (An error is no "no".)
fn standing(app: &Shared, user: i64, id: &str) -> Standing {
    let look = || {
        if app.store.managed_by_id(id)?.is_none() {
            return anyhow::Ok(Standing::Gone);
        }
        Ok(app.store.user(user)?.map_or(Standing::Gone, |u| if u.enabled { Standing::Managed } else { Standing::Off }))
    };
    crate::blocking(look).unwrap_or(Standing::Managed)
}

async fn line_loop(app: &Shared, mut socket: Socket, user: &User, id: &str, hello: &Hello, mut rx: broadcast::Receiver<(String, News)>) {
    let store = &app.store;
    note(crate::blocking(|| store.agent_seen(id, &hello.version)));
    let mut recheck = tokio::time::interval(RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await;
    // The version the agent was last told to install.
    let mut told: Option<String> = None;
    let mut look = true;
    loop {
        if look {
            match standing(app, user.id, id) {
                Standing::Managed => {}
                Standing::Off => return,
                Standing::Gone => {
                    let _ = socket.send(json!({ "type": "gone" }).to_string()).await;
                    return;
                }
            }
            let want = crate::clients::update_for(store, user.id, hello);
            if want != told {
                // An empty version takes the request back.
                let message = json!({ "type": "update", "version": want.clone().unwrap_or_default() });
                if !socket.send(message.to_string()).await {
                    return;
                }
                told = want;
            }
            look = false;
        }
        let other = async {
            loop {
                tokio::select! {
                    n = rx.recv() => match n {
                        Ok((to, news)) if to == id => return Some(news),
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => return Some(News::Look),
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = recheck.tick() => {
                        note(crate::blocking(|| store.agent_seen(id, &hello.version)));
                        return Some(News::Look);
                    }
                }
            }
        };
        match socket.next(other).await {
            Next::Text(text) => note(crate::blocking(|| take(store, id, &text))),
            Next::Other(Some(News::Look)) => look = true,
            Next::Other(Some(News::Report)) => {
                if !socket.send(json!({ "type": "report" }).to_string()).await {
                    return;
                }
            }
            Next::Other(None) | Next::End => return,
        }
    }
}

/// A message of the agent.
fn take(store: &Store, id: &str, text: &str) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase")]
    enum Said {
        Report { report: Box<Report> },
        State { state: String, #[serde(default)] text: String },
    }
    // Something a newer agent says: nothing to do.
    let Ok(said) = serde_json::from_str::<Said>(text) else { return Ok(()) };
    match said {
        Said::Report { report } => store.agent_reported(id, &report.cut()),
        Said::State { state, text } => {
            let state = if matches!(state.as_str(), "waiting" | "loading" | "installing" | "failed") { state } else { String::new() };
            let mut text = text;
            short(&mut text);
            store.agent_state(id, &state, &text)
        }
    }
}

/// The managed computers by account and installation, to go with the list of
/// clients.
pub fn by_client(store: &Store) -> Result<HashMap<(i64, String), Managed>> {
    Ok(store.managed()?.into_iter().map(|m| ((m.user_id, m.installation.clone()), m)).collect())
}

/// For `GET /api/v1/client/updates`: this server knows agents.
pub fn offer(app: &Shared) -> Value {
    json!({ "organization": crate::branding::org_name(app), "host": app.cfg.hostname, "agent": true })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::app::App;
    use crate::netlimit::Pool;
    use crate::websocket::tests::Client;

    const BASIC: &str = "Basic bmlrbGFzQGV4YW1wbGUuY29tOnNlY3JldA==";

    async fn post(app: &Shared, pc: &str, what: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::post(format!("/api/v1/device/{what}"))
            .header("Authorization", BASIC)
            .header("X-Ondura-Client", "Ondura/1.1.109")
            // (What is in memory is one for all tests: each has its own computer.)
            .header("X-Ondura-Device", pc)
            .header("X-Ondura-Device-Name", "BUERO-PC")
            .header("X-Ondura-Updates", "allow")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = crate::http::router(app.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn agent(id: &str, secret: &str, version: &str) -> String {
        format!("X-Ondura-Client: Ondura-Agent/{version}\r\nX-Ondura-Device-Name: BUERO-PC\r\nX-Ondura-Platform: windows x86_64\r\nAuthorization: Bearer {id}.{secret}\r\n")
    }

    async fn until(what: impl Fn() -> bool) {
        for _ in 0..200 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("it doesn't happen");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_reports_and_is_asked_for_updates() {
        let (app, user) = App::test();
        let pool = Pool::connections(20, 20);
        let (status, v) = post(&app, "pc-1", "enroll", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        let (id, secret) = (v["id"].as_str().unwrap().to_string(), v["secret"].as_str().unwrap().to_string());
        // The secret itself is not in the database.
        assert_ne!(app.store.managed_by_id(&id).unwrap().unwrap().1, secret);
        let path = "/api/v1/agent/ws";
        let open = |h: String| { let (app, pool) = (app.clone(), pool.clone()); async move { Client::open(&app, &pool, path, &h).await } };
        assert_eq!(open("X-Ondura-Client: a/1\r\n".into()).await.err().as_deref(), Some("401"));
        assert_eq!(open(agent(&id, "wrong", "1.1.109")).await.err().as_deref(), Some("401"));
        assert_eq!(open(agent("unknown", &secret, "1.1.109")).await.err().as_deref(), Some("410"));

        let mut c = open(agent(&id, &secret, "1.1.109")).await.ok().unwrap();
        c.say(json!({ "type": "report", "report": { "computer": "BUERO-PC", "serial": "  5CG1234\u{7}XYZ ", "cpu": "x".repeat(500), "memory": u64::MAX, "disks": vec![json!({ "model": "Samsung", "size": 5, "kind": "odd" }); 40], "somethingNew": 1 } })).await;
        let client = || crate::clients::list(&app.store).unwrap().into_iter().find(|c| c.user_id == user.id).unwrap();
        until(|| client().managed.is_some_and(|m| m.reported > 0)).await;
        let shown = client();
        assert!(shown.connected && shown.updates == "allow");
        let m = shown.managed.unwrap();
        assert!(m.online && m.version == "1.1.109");
        assert_eq!((m.report.serial.as_str(), m.report.cpu.len(), m.report.disks.len(), m.report.disks[0].kind.as_str()), ("5CG1234XYZ", 120, 16, ""));

        // Asked for an update: told at once, and that it was taken back.
        crate::clients::push(&app.store, std::slice::from_ref(&shown.device), "1.1.110", "admin@example.com").unwrap();
        assert_eq!(c.next("update").await.unwrap()["version"], "1.1.110");
        crate::clients::push(&app.store, std::slice::from_ref(&shown.device), "", "admin@example.com").unwrap();
        assert_eq!(c.next("update").await.unwrap()["version"], "");
        crate::clients::push(&app.store, std::slice::from_ref(&shown.device), "1.1.110", "admin@example.com").unwrap();
        assert_eq!(c.next("update").await.unwrap()["version"], "1.1.110");
        assert!(ask_report(&id) && c.next("report").await.is_some());
        c.say(json!({ "type": "state", "state": "installing" })).await;
        until(|| client().managed.is_some_and(|m| m.state == "installing")).await;
        drop(c);
        until(|| client().managed.is_some_and(|m| !m.online)).await;

        // Back with the new version: the request is done.
        let mut c = open(agent(&id, &secret, "1.1.110")).await.ok().unwrap();
        until(|| client().push_version.is_empty()).await;
        assert_eq!(client().version, "1.1.110");

        // Removed in the Admin Center: told at once, refused from then on.
        app.store.remove_client(user.id, &shown.device).unwrap();
        assert!(c.next("gone").await.is_some());
        assert_eq!(open(agent(&id, &secret, "1.1.110")).await.err().as_deref(), Some("410"));
        assert_eq!(post(&app, "pc-1", "check", json!({ "id": id })).await.1["managed"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_takes_it_back_and_others_cant() {
        let (app, user) = App::test();
        let v = post(&app, "pc-2", "enroll", json!({})).await.1;
        let id = v["id"].as_str().unwrap();
        assert_eq!(post(&app, "pc-2", "check", json!({ "id": id })).await.1["managed"], true);
        let other = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        assert!(!app.store.withdraw(other.id, id).unwrap());
        // Enrolled again: one entry for the computer, the old secret is void.
        let again = post(&app, "pc-2", "enroll", json!({})).await.1;
        let mine = || app.store.managed().unwrap().into_iter().filter(|m| m.user_id == user.id).count();
        assert_eq!(mine(), 1);
        assert_eq!(post(&app, "pc-2", "check", json!({ "id": id })).await.1["managed"], false);
        assert_eq!(post(&app, "pc-2", "withdraw", json!({ "id": again["id"] })).await.1["withdrawn"], true);
        assert_eq!(mine(), 0);
    }

    /// An account that is switched off for a while: its computers stay
    /// managed, and come back with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_switched_off_account_is_no_end_of_management() {
        let (app, user) = App::test();
        let pool = Pool::connections(5, 5);
        let v = post(&app, "pc-4", "enroll", json!({})).await.1;
        let id = v["id"].as_str().unwrap();
        let headers = agent(id, v["secret"].as_str().unwrap(), "1.1.109");
        let mut c = Client::open(&app, &pool, "/api/v1/agent/ws", &headers).await.ok().unwrap();
        until(|| ask_report(id)).await;
        app.store.update_user(user.id, None, None, None, Some(false)).unwrap();
        let _ = news().send((id.to_string(), News::Look));
        assert_eq!(c.next("gone").await, None);
        assert_eq!(Client::open(&app, &pool, "/api/v1/agent/ws", &headers).await.err().as_deref(), Some("403"));
        app.store.update_user(user.id, None, None, None, Some(true)).unwrap();
        assert!(Client::open(&app, &pool, "/api/v1/agent/ws", &headers).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_error_is_no_end_of_management() {
        let (app, _) = App::test();
        let v = post(&app, "pc-3", "enroll", json!({})).await.1;
        let headers = agent(v["id"].as_str().unwrap(), v["secret"].as_str().unwrap(), "1.1.109");
        let _away = app.store.take_away("managed_devices");
        let pool = Pool::connections(5, 5);
        assert_eq!(Client::open(&app, &pool, "/api/v1/agent/ws", &headers).await.err().as_deref(), Some("503"));
    }

    /// Signed out by an administrator: the app password of that computer is
    /// void, that of another one isn't, and the agent stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_computer_is_signed_out_from_afar() {
        let (app, user) = App::test();
        let (one, two) = (app.store.create_mail_app_password(user.id, "PC").unwrap(), app.store.create_mail_app_password(user.id, "Laptop").unwrap());
        let me = async |password: &str, device: &str| {
            use base64::Engine;
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("niklas@example.com:{password}"));
            let req = Request::get("/api/v1/me").header("Authorization", format!("Basic {basic}")).header("X-Ondura-Client", "Ondura/1.1.109").header("X-Ondura-Device", device).body(Body::empty()).unwrap();
            crate::http::router(app.clone()).oneshot(req).await.unwrap().status()
        };
        assert_eq!((me(&one, "out-one").await, me(&two, "out-two").await), (StatusCode::OK, StatusCode::OK));
        assert_eq!(app.store.sign_out_device(user.id, "out-one").unwrap(), 1);
        assert_eq!((me(&one, "out-one").await, me(&two, "out-two").await), (StatusCode::UNAUTHORIZED, StatusCode::OK));
        let shown = |d: &str| crate::clients::list(&app.store).unwrap().into_iter().find(|c| c.device == d).unwrap();
        assert!(shown("out-one").signed_out > 0 && shown("out-two").signed_out == 0);
        // Signed in again with a new one.
        let again = app.store.create_mail_app_password(user.id, "PC").unwrap();
        assert_eq!(me(&again, "out-one").await, StatusCode::OK);
        assert_eq!(shown("out-one").signed_out, 0);
        // With the account's password there is nothing to take back.
        assert_eq!(me("secret", "out-three").await, StatusCode::OK);
        assert_eq!(app.store.sign_out_device(user.id, "out-three").unwrap(), 0);
    }

    #[test]
    fn an_account_has_a_bounded_number_of_computers() {
        let (store, user) = crate::store::test_store();
        for n in 0..MAX_PER_USER + 5 {
            store.enroll(user.id, &format!("pc{n}")).unwrap();
        }
        assert_eq!(store.managed().unwrap().len() as i64, MAX_PER_USER);
    }
}
