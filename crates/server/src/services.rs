//! The server's services, each on its own: the network listeners (web,
//! SMTP, submission, IMAP, POP3), the background workers (mail delivery,
//! jobs, scheduled sending, maintenance) and the parts of the web server
//! that can be switched off on their own (ActiveSync, EWS, CalDAV/CardDAV,
//! Files, Meet).
//!
//! Every listener and worker runs under a supervisor of its own: when it
//! fails (a port that can't be bound, a panic) only that service is marked
//! failed and started again after a growing delay (5 s up to 5 min); the
//! others keep running. The Admin Center shows each service's state and can
//! stop, start and restart them one by one. Restarting a listener binds its
//! ports again; connections already open are kept. Services stopped by an
//! administrator stay stopped across server restarts (meta key
//! `services_stopped`).

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{info, warn};

use crate::app::Shared;

/// Key in `meta` with the services an administrator stopped.
const STOPPED_KEY: &str = "services_stopped";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Network listener(s) with a supervisor task.
    Listener,
    /// Background worker with a supervisor task.
    Worker,
    /// Part of the web server, switched by a check on each request.
    Web,
}

pub struct Def {
    pub id: &'static str,
    pub kind: Kind,
    /// Whether an administrator may stop it (the web server can't be: the
    /// Admin Center runs on it).
    pub stoppable: bool,
}

/// All services, in the order the Admin Center shows them.
pub const SERVICES: &[Def] = &[
    Def { id: "web", kind: Kind::Listener, stoppable: false },
    Def { id: "smtp", kind: Kind::Listener, stoppable: true },
    Def { id: "submission", kind: Kind::Listener, stoppable: true },
    Def { id: "delivery", kind: Kind::Worker, stoppable: true },
    Def { id: "imap", kind: Kind::Listener, stoppable: true },
    Def { id: "pop3", kind: Kind::Listener, stoppable: true },
    Def { id: "activesync", kind: Kind::Web, stoppable: true },
    Def { id: "ews", kind: Kind::Web, stoppable: true },
    Def { id: "dav", kind: Kind::Web, stoppable: true },
    Def { id: "files", kind: Kind::Web, stoppable: true },
    Def { id: "meet", kind: Kind::Web, stoppable: true },
    Def { id: "turn", kind: Kind::Listener, stoppable: true },
    Def { id: "jobs", kind: Kind::Worker, stoppable: true },
    Def { id: "scheduler", kind: Kind::Worker, stoppable: true },
    Def { id: "maintenance", kind: Kind::Worker, stoppable: true },
    Def { id: "federation", kind: Kind::Worker, stoppable: true },
];

pub fn def(id: &str) -> Option<&'static Def> {
    SERVICES.iter().find(|d| d.id == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    /// Failed; started again after a delay.
    Failed,
    /// Nothing to run: no ports for it in the configuration file.
    NotConfigured,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Failed => "failed",
            State::NotConfigured => "notConfigured",
        }
    }
}

struct Entry {
    state: State,
    /// When the current state began.
    since: i64,
    /// Automatic restarts after failures since the last start by hand.
    restarts: u32,
    error: String,
    task: Option<AbortHandle>,
    /// Bumped on every start and stop, so a supervisor that was replaced
    /// doesn't write its state over the new one's.
    generation: u64,
}

impl Default for Entry {
    fn default() -> Self {
        Entry { state: State::Running, since: crate::store::now(), restarts: 0, error: String::new(), task: None, generation: 0 }
    }
}

/// The services' states, kept in the [`crate::app::App`].
#[derive(Default)]
pub struct Registry {
    entries: Mutex<HashMap<&'static str, Entry>>,
}

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<&'static str, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a web-server part answers requests. Unknown or not yet
    /// started services count as running, so tests and tools that never
    /// start the services see everything on.
    pub fn is_on(&self, id: &str) -> bool {
        self.lock().get(id).is_none_or(|e| e.state != State::Stopped)
    }

    fn set(&self, id: &'static str, generation: u64, state: State, error: &str) {
        let mut g = self.lock();
        let e = g.entry(id).or_default();
        if e.generation != generation {
            return;
        }
        if e.state != state {
            e.since = crate::store::now();
        }
        e.state = state;
        e.error = error.to_string();
        if state == State::Failed {
            e.restarts += 1;
        }
    }
}

/// The services an administrator stopped. (Not being able to tell is an
/// error: what somebody switched off doesn't come back by itself.)
fn stopped_set(app: &Shared) -> Result<BTreeSet<String>> {
    match app.store.get_meta(STOPPED_KEY)? {
        Some(raw) => serde_json::from_str(&raw).context("read which services are stopped"),
        None => Ok(BTreeSet::new()),
    }
}

fn remember_stopped(app: &Shared, id: &str, stopped: bool) -> Result<()> {
    let mut set = stopped_set(app)?;
    if stopped {
        set.insert(id.to_string());
    } else {
        set.remove(id);
    }
    app.store.set_meta(STOPPED_KEY, &serde_json::to_string(&set)?)
}

/// Starts every service, except those an administrator stopped.
pub fn start_all(app: &Shared) -> Result<()> {
    let stopped = stopped_set(app)?;
    for d in SERVICES {
        if d.stoppable && stopped.contains(d.id) {
            let mut g = app.services.lock();
            let e = g.entry(d.id).or_default();
            e.state = State::Stopped;
            info!(service = d.id, "service stays stopped (stopped in the Admin Center)");
            continue;
        }
        launch(app, d);
    }
    Ok(())
}

/// Starts (or restarts) one service.
fn launch(app: &Shared, d: &'static Def) {
    let generation = {
        let mut g = app.services.lock();
        let e = g.entry(d.id).or_default();
        if let Some(t) = e.task.take() {
            t.abort();
        }
        e.generation += 1;
        e.state = State::Running;
        e.since = crate::store::now();
        e.error.clear();
        e.generation
    };
    if d.kind == Kind::Web {
        return;
    }
    if d.kind == Kind::Listener && addresses(app, d.id).is_empty() {
        app.services.set(d.id, generation, State::NotConfigured, "");
        return;
    }
    let handle = tokio::spawn(supervise(app.clone(), d.id, generation)).abort_handle();
    let mut g = app.services.lock();
    if let Some(e) = g.get_mut(d.id) {
        if e.generation == generation {
            e.task = Some(handle);
        } else {
            handle.abort();
        }
    }
}

async fn supervise(app: Shared, id: &'static str, generation: u64) {
    let mut delay = 5u64;
    loop {
        app.services.set(id, generation, State::Running, "");
        let started = std::time::Instant::now();
        let error = match run_once(&app, id).await {
            Ok(()) => "stopped by itself".to_string(),
            Err(e) => format!("{e:#}"),
        };
        // It ran for a while: not the failure from before.
        if started.elapsed() > std::time::Duration::from_secs(900) {
            delay = 5;
        }
        warn!(service = id, "service failed, starting again in {delay} s: {error}");
        app.services.set(id, generation, State::Failed, &error);
        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        delay = (delay * 2).min(300);
    }
}

/// Runs a service's tasks until the first of them ends or fails. Dropping
/// the set (when the supervisor is aborted) aborts them all.
async fn run_once(app: &Shared, id: &str) -> Result<()> {
    let mut set: JoinSet<Result<()>> = JoinSet::new();
    match id {
        "web" => {
            for addr in app.cfg.http.https.clone() {
                if app.https_tls.is_some() {
                    set.spawn(crate::http::serve_https(app.clone(), addr));
                }
            }
            for addr in app.cfg.http.http.clone() {
                set.spawn(crate::http::serve_http(app.clone(), addr));
            }
        }
        "smtp" => {
            for addr in app.cfg.smtp.inbound.clone() {
                set.spawn(crate::smtp::serve(app.clone(), addr, crate::smtp::Mode::Inbound));
            }
        }
        "submission" => {
            for addr in app.cfg.smtp.submission.clone() {
                set.spawn(crate::smtp::serve(app.clone(), addr, crate::smtp::Mode::Submission));
            }
            if app.smtp_tls.is_some() {
                for addr in app.cfg.smtp.submissions.clone() {
                    set.spawn(crate::smtp::serve(app.clone(), addr, crate::smtp::Mode::Submissions));
                }
            }
        }
        "imap" => {
            for addr in app.cfg.imap.imap.clone() {
                set.spawn(crate::imap::serve(app.clone(), addr, false));
            }
            if app.smtp_tls.is_some() {
                for addr in app.cfg.imap.imaps.clone() {
                    set.spawn(crate::imap::serve(app.clone(), addr, true));
                }
            }
        }
        "pop3" => {
            for addr in app.cfg.imap.pop3.clone() {
                set.spawn(crate::imap::pop3::serve(app.clone(), addr, false));
            }
            if app.smtp_tls.is_some() {
                for addr in app.cfg.imap.pop3s.clone() {
                    set.spawn(crate::imap::pop3::serve(app.clone(), addr, true));
                }
            }
        }
        "delivery" => {
            let app = app.clone();
            set.spawn(async move {
                crate::smtp::outbound::run(app).await;
                Ok(())
            });
        }
        "turn" => {
            for addr in app.cfg.turn.listen.clone() {
                set.spawn(crate::turn::serve(app.clone(), addr));
            }
        }
        "jobs" => {
            set.spawn(crate::jobs_loop(app.clone()));
            // The document archive: reading scans, assigning, learning.
            let dms = app.clone();
            set.spawn(async move {
                crate::dms::run(dms).await;
                Ok(())
            });
        }
        "scheduler" => {
            set.spawn(crate::scheduler_loop(app.clone()));
            set.spawn(crate::copies::run(app.clone()));
            set.spawn(crate::webpush::run(app.clone()));
        }
        "maintenance" => {
            set.spawn(crate::maintenance_loop(app.clone()));
        }
        "federation" => {
            set.spawn(crate::federation::run(app.clone()));
        }
        _ => bail!("unknown service {id}"),
    }
    while let Some(r) = set.join_next().await {
        match r {
            // A listener with nothing to do (e.g. HTTPS without a
            // certificate) ends at once; the others go on.
            Ok(Ok(())) => continue,
            Ok(Err(e)) => return Err(e),
            Err(e) if e.is_panic() => return Err(anyhow!("crashed: {}", failure(e))),
            Err(e) => return Err(anyhow!("{e}")),
        }
    }
    Ok(())
}

/// Runs one piece of background work in a task of its own. Most of it reads
/// what others wrote (mail, calendars, answers of other servers): what trips
/// over that ends here, and the loop goes on with the rest. `None` when the
/// work didn't get to its end. (It asks the database and reads files where it
/// stands, so it works beside the threads that see to all connections.)
pub async fn apart<R: Send + 'static>(what: &str, work: impl Future<Output = R> + Send + 'static) -> Option<R> {
    // Stopping the service drops the set and with it the work.
    let mut set = JoinSet::new();
    set.spawn(async move {
        let mut work = std::pin::pin!(work);
        std::future::poll_fn(|cx| crate::blocking(|| work.as_mut().poll(cx))).await
    });
    set.join_next().await?.map_err(|e| warn!("{what} broke off: {}", failure(e))).ok()
}

/// The same for work that blocks, on the thread that calls it.
pub fn held<R>(what: &str, work: impl FnOnce() -> R) -> Option<R> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|p| warn!("{what} broke off: {}", panic_text(p))).ok()
}

/// Work on a file from outside that could end the whole program: no memory
/// left, a stack too deep. After the third time it isn't tried again, or
/// the server would end soon after every start. The tries are counted in a
/// small file, which is gone once the work came to an end.
pub struct Tries(std::path::PathBuf);

impl Tries {
    /// `None`: it ended the program too often, the file counts as unreadable.
    pub fn start(data_dir: &std::path::Path, what: &str) -> Option<Tries> {
        let dir = data_dir.join("tries");
        let this = Tries(dir.join(what));
        let before = std::fs::read(&this.0).map_or(0, |b| b.len());
        if before >= 3 {
            warn!("{what} broke the server off {before} times and is left out");
            return None;
        }
        let _ = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&this.0, vec![b'x'; before + 1]));
        Some(this)
    }
}

impl Drop for Tries {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Why a task ended before its time.
pub fn failure(e: tokio::task::JoinError) -> String {
    match e.try_into_panic() {
        Ok(p) => panic_text(p),
        Err(_) => "stopped".into(),
    }
}

pub fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".into())
}

/// The addresses a listener binds, as configured.
fn addresses(app: &Shared, id: &str) -> Vec<String> {
    let tls = app.smtp_tls.is_some();
    let list = |v: &[std::net::SocketAddr]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    match id {
        "web" => {
            let mut v = if app.https_tls.is_some() { list(&app.cfg.http.https) } else { vec![] };
            v.extend(list(&app.cfg.http.http));
            v
        }
        "smtp" => list(&app.cfg.smtp.inbound),
        "submission" => {
            let mut v = list(&app.cfg.smtp.submission);
            if tls {
                v.extend(list(&app.cfg.smtp.submissions));
            }
            v
        }
        "imap" => {
            let mut v = list(&app.cfg.imap.imap);
            if tls {
                v.extend(list(&app.cfg.imap.imaps));
            }
            v
        }
        "pop3" => {
            let mut v = list(&app.cfg.imap.pop3);
            if tls {
                v.extend(list(&app.cfg.imap.pop3s));
            }
            v
        }
        "turn" => list(&app.cfg.turn.listen),
        _ => vec![],
    }
}

/// What an administrator can do with a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
}

impl Action {
    pub fn parse(s: &str) -> Option<Action> {
        match s {
            "start" => Some(Action::Start),
            "stop" => Some(Action::Stop),
            "restart" => Some(Action::Restart),
            _ => None,
        }
    }
}

/// Starts, stops or restarts a service for an administrator.
pub fn control(app: &Shared, id: &str, action: Action) -> Result<()> {
    let d = def(id).ok_or_else(|| anyhow!("Unknown service."))?;
    if action == Action::Stop && !d.stoppable {
        bail!("This service can't be stopped here: the Admin Center runs on it. Restart it instead.");
    }
    match action {
        Action::Stop => {
            remember_stopped(app, d.id, true)?;
            let mut g = app.services.lock();
            let e = g.entry(d.id).or_default();
            if let Some(t) = e.task.take() {
                t.abort();
            }
            e.generation += 1;
            e.state = State::Stopped;
            e.since = crate::store::now();
            e.error.clear();
            info!(service = d.id, "service stopped");
        }
        Action::Start | Action::Restart => {
            remember_stopped(app, d.id, false)?;
            app.services.lock().entry(d.id).or_default().restarts = 0;
            if d.id == "meet" && action == Action::Restart {
                // Calls live only in memory: a restart ends them.
                app.calls.reset();
            }
            if d.id == "web" {
                // Answer the Admin Center first: the request runs on it.
                let app = app.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    launch(&app, d);
                });
            } else {
                launch(app, d);
            }
            info!(service = d.id, ?action, "service started");
        }
    }
    Ok(())
}

/// Restarts a service after a configuration change, unless an administrator
/// stopped it. Tells whether it was restarted.
pub fn restart_if_wanted(app: &Shared, id: &str) -> bool {
    let Some(d) = def(id) else { return false };
    if app.services.lock().get(d.id).is_some_and(|e| e.state == State::Stopped) {
        return false;
    }
    if d.id == "web" {
        // The request asking for the reload may run on it: answer first.
        let app = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            launch(&app, d);
        });
    } else {
        launch(app, d);
    }
    true
}

/// All services with their state, for the Admin Center.
pub fn status_json(app: &Shared) -> Value {
    let g = app.services.lock();
    let list: Vec<Value> = SERVICES
        .iter()
        .map(|d| {
            let (state, since, restarts, error) = match g.get(d.id) {
                Some(e) => (e.state, e.since, e.restarts, e.error.clone()),
                None => (State::Running, 0, 0, String::new()),
            };
            json!({
                "id": d.id,
                "kind": match d.kind { Kind::Listener => "listener", Kind::Worker => "worker", Kind::Web => "web" },
                "state": state.as_str(),
                "since": since,
                "restarts": restarts,
                "error": error,
                "addresses": addresses(app, d.id),
                "stoppable": d.stoppable,
            })
        })
        .collect();
    json!({ "services": list, "uptime": crate::admin::started().elapsed().as_secs() })
}

/// Answer for a request to a web-server part that is stopped.
pub fn stopped_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::SERVICE_UNAVAILABLE, [(axum::http::header::RETRY_AFTER, "60")], "This service is stopped by the administrator.\n").into_response()
}

/// Which web-server part a request path (lower case) belongs to.
pub fn web_part(path: &str) -> Option<&'static str> {
    let under = |p: &str, prefix: &str| p == prefix || p.starts_with(&format!("{prefix}/"));
    if under(path, "/microsoft-server-activesync") {
        Some("activesync")
    } else if path.starts_with("/ews/") {
        Some("ews")
    } else if under(path, "/caldav") || under(path, "/carddav") || path == "/.well-known/caldav" || path == "/.well-known/carddav" {
        Some("dav")
    } else if under(path, "/files") || under(path, "/mail/api/cloud") || path == "/status.php" || path.starts_with("/remote.php") || path.starts_with("/ocs/") || path.starts_with("/index.php/login") {
        Some("files")
    } else if under(path, "/meet") || under(path, "/mail/api/meet") || under(path, "/mail/api/call") || path.starts_with("/mail/api/call/") {
        Some("meet")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What breaks off ends alone.
    #[tokio::test]
    async fn work_kept_apart() {
        assert_eq!(apart("a test", async { 1 }).await, Some(1));
        assert_eq!(apart("a test", async { "x".parse::<i32>().unwrap() }).await, None);
        assert_eq!((held("a test", || 1), held("a test", || "x".parse::<i32>().unwrap())), (Some(1), None));
    }

    #[test]
    fn web_parts() {
        assert_eq!(web_part("/microsoft-server-activesync"), Some("activesync"));
        assert_eq!(web_part("/ews/exchange.asmx"), Some("ews"));
        assert_eq!(web_part("/caldav/niklas/"), Some("dav"));
        assert_eq!(web_part("/mail/api/cloud/items"), Some("files"));
        assert_eq!(web_part("/remote.php/dav/files/x"), Some("files"));
        assert_eq!(web_part("/meet/abc"), Some("meet"));
        assert_eq!(web_part("/mail/api/call/start"), Some("meet"));
        assert_eq!(web_part("/mail/api/messages"), None);
        assert_eq!(web_part("/filesystem"), None);
    }

    #[tokio::test]
    async fn services_stop_start_and_stay_stopped() {
        let (app, _u) = crate::app::App::test();
        assert!(app.services.is_on("files"));
        control(&app, "files", Action::Stop).unwrap();
        assert!(!app.services.is_on("files"));
        // The web server can't be stopped from the Admin Center.
        assert!(control(&app, "web", Action::Stop).is_err());
        assert!(control(&app, "nope", Action::Start).is_err());
        // Stopped services stay stopped when the server starts again.
        assert!(stopped_set(&app).unwrap().contains("files"));
        control(&app, "files", Action::Start).unwrap();
        assert!(app.services.is_on("files"));
        assert!(stopped_set(&app).unwrap().is_empty());
        let v = status_json(&app);
        assert_eq!(v["services"].as_array().unwrap().len(), SERVICES.len());
    }

    #[tokio::test]
    async fn the_configuration_can_be_read_again() {
        let dir = std::env::temp_dir().join(format!("ondura-test-reload-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let base = format!("hostname = \"mail.example.com\"\ndata_dir = {:?}\n", dir.to_string_lossy());
        std::fs::write(&path, format!("{base}[smtp]\nmax_message_size = 1000000\n")).unwrap();
        let (test, _u) = crate::app::App::test();
        let cfg = crate::config::Config::load(&path).unwrap();
        let app = std::sync::Arc::new(crate::app::App { cfg: crate::app::LiveConfig::new(cfg), config_path: Some(path.clone()), store: test.store.clone(), settings: Default::default(), smtp_tls: None, https_tls: None, dns: None, dnssec: None, queue_wake: Default::default(), calls: Default::default(), copies: Default::default(), services: Default::default(), rooms: Default::default() });
        let held: &crate::config::Config = &app.cfg;
        // A new limit and a new host name: the limit applies, the name waits for a restart.
        std::fs::write(&path, format!("{}[smtp]\nmax_message_size = 2000000\n", base.replace("mail.example.com", "mx.example.com"))).unwrap();
        let r = app.reload_config().unwrap();
        assert_eq!(app.cfg.smtp.max_message_size, 2_000_000);
        assert_eq!(app.cfg.hostname, "mail.example.com");
        assert_eq!((r.changed.clone(), r.needs_restart.clone()), (vec!["smtp".to_string()], vec!["hostname".to_string()]));
        // References taken before stay valid.
        assert_eq!(held.smtp.max_message_size, 1_000_000);
        // A broken file changes nothing.
        std::fs::write(&path, "hostname = ").unwrap();
        assert!(app.reload_config().is_err());
        assert_eq!(app.cfg.smtp.max_message_size, 2_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_listener_is_marked_failed_and_others_keep_running() {
        let (app, _u) = crate::app::App::test();
        // A port that is taken: the service fails on its own.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = app.cfg.clone();
        cfg.imap.imap = vec![taken.local_addr().unwrap()];
        let app = std::sync::Arc::new(crate::app::App { cfg: crate::app::LiveConfig::new(cfg), config_path: None, store: app.store.clone(), settings: Default::default(), smtp_tls: None, https_tls: None, dns: None, dnssec: None, queue_wake: Default::default(), calls: Default::default(), copies: Default::default(), services: Default::default(), rooms: Default::default() });
        launch(&app, def("imap").unwrap());
        launch(&app, def("maintenance").unwrap());
        for _ in 0..50 {
            if app.services.lock().get("imap").is_some_and(|e| e.state == State::Failed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let g = app.services.lock();
        assert_eq!(g["imap"].state, State::Failed);
        assert!(g["imap"].error.contains("bind IMAP"), "{}", g["imap"].error);
        assert_eq!(g["maintenance"].state, State::Running);
    }
}
