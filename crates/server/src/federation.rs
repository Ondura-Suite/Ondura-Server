//! Federation: Ondura servers of different organisations working together,
//! like external access between Microsoft 365 tenants. People find someone
//! on another Ondura server by their address, ask to chat, and chat once
//! the other person accepted; partner organisations an administrator trusts
//! skip the request and see each other's free/busy times.
//!
//! The shared layer (used by every federated feature):
//!
//! * **Server keys.** Every server has an Ed25519 key pair (`meta` key
//!   `federation_key`, made on first use). Its public key is published in
//!   the discovery document `GET /.well-known/ondura-federation`, with the
//!   server's address and the mail domains it serves.
//! * **Discovery.** To reach `someone@example.org` a server looks for the
//!   document of `example.org`: at the host an administrator entered for a
//!   trusted domain, else at the target of the `_autodiscover._tcp` SRV
//!   record, at `example.org` itself, `autodiscover.example.org` and
//!   `mail.example.org` (HTTPS only, certificate checked). The document must
//!   name the domain. Results are kept for an hour.
//! * **Signed calls.** Servers talk with `POST /federation/v1/<op>` and a
//!   JSON body that names the sending person (`from`). Each call carries
//!   `Ondura-Fed-Time` and `Ondura-Fed-Signature`: an Ed25519 signature over
//!   the method, path, the receiving host, the time and the SHA-256 of the
//!   body. The receiver finds the key of the sender's domain by discovery,
//!   so nobody can speak for a domain without controlling its server. Calls
//!   older than five minutes are refused.
//! * **Policy.** The Admin Center's `federation` settings: off, open to
//!   every Ondura server (contact needs a request the other person
//!   accepts), or only trusted domains; trusted domains connect directly
//!   (no request) and share free/busy; blocked domains (and their
//!   subdomains) are refused both ways.
//!
//! What runs over it: exact-address lookup (`lookup`), contact requests
//! (`contact`), one-to-one chat with edits and deletions (`message`,
//! `edit`) and free/busy (`freebusy`). Calls, files, polls and reactions
//! stay within an organisation for now.
//!
//! In a chat, the person on the other server is a member with the negative
//! id of their contact row (`chat_members.user_id = -fed_contacts.id`), so
//! conversations, unread counts and notifications work as for anyone else.
//! Outgoing calls go through `fed_outbox` and the `federation` service,
//! which retries for up to three days.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::task::JoinSet;

use crate::app::{App, Shared};
use crate::db::{OptionalExtension, params};
use crate::netlimit::{ConnGuard, ConnLimiter};
use crate::store::{Store, User, now};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Version of the protocol in the discovery document.
pub const PROTOCOL: u32 = 1;
pub(crate) const KEY_META: &str = "federation_key";
/// How old a signed call may be.
const MAX_SKEW: i64 = 300;
/// Largest body of a call.
pub const MAX_BODY: usize = 64 * 1024;
/// Messages kept from someone whose request isn't accepted yet.
const MAX_PENDING_MESSAGES: i64 = 20;
/// Requests one person has waiting at most, and of these from one domain:
/// a server can make up as many people as it likes.
const MAX_REQUESTS: i64 = 200;
const MAX_REQUESTS_FROM: i64 = 20;
/// How long the outbox keeps trying.
const GIVE_UP_AFTER: i64 = 3 * 86_400;

// ------------------------------------------------------------------ policy

/// Who this server federates with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// No federation at all.
    Off,
    /// Every Ondura server; contact needs an accepted request (except with
    /// trusted domains).
    #[default]
    Open,
    /// Only the trusted domains.
    TrustedOnly,
}

/// A partner domain: people there connect without a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedDomain {
    pub domain: String,
    /// The partner's server, when discovery can't find it (may be on the
    /// local network); empty = discover it.
    #[serde(default)]
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FederationSettings {
    pub mode: Mode,
    pub trusted: Vec<TrustedDomain>,
    /// Refused domains; a domain also blocks its subdomains.
    pub blocked: Vec<String>,
    /// Share free/busy times with trusted domains and accepted contacts.
    pub free_busy: bool,
}

impl Default for FederationSettings {
    fn default() -> Self {
        FederationSettings { mode: Mode::Open, trusted: Vec::new(), blocked: Vec::new(), free_busy: true }
    }
}

impl FederationSettings {
    /// Cleans the lists (lower case, no doubles) and refuses what can't be.
    pub fn validate(&mut self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        let mut trusted = Vec::new();
        for t in &self.trusted {
            let domain = crate::store::normalize_domain(&t.domain).map_err(|_| anyhow!("{:?} is not a domain.", t.domain))?;
            let host = t.host.trim().trim_end_matches('/').trim_start_matches("https://").to_ascii_lowercase();
            if !host.is_empty() && !is_host(&host) {
                bail!("{host:?} is not a host name.");
            }
            if seen.insert(domain.clone()) {
                trusted.push(TrustedDomain { domain, host });
            }
        }
        let mut blocked = Vec::new();
        for b in &self.blocked {
            let d = crate::store::normalize_domain(b).map_err(|_| anyhow!("{b:?} is not a domain."))?;
            if trusted.iter().any(|t| t.domain == d) {
                bail!("{d} can't be trusted and blocked at once.");
            }
            if !blocked.contains(&d) {
                blocked.push(d);
            }
        }
        if trusted.len() + blocked.len() > 1000 {
            bail!("At most 1000 domains.");
        }
        self.trusted = trusted;
        self.blocked = blocked;
        Ok(())
    }

    fn trusted_entry(&self, domain: &str) -> Option<&TrustedDomain> {
        self.trusted.iter().find(|t| t.domain == domain)
    }
}

/// What the policy says about a domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Off,
    Blocked,
    /// A partner: no requests, free/busy shared.
    Trusted,
    /// Allowed with an accepted request.
    Open,
}

impl Access {
    pub fn allowed(self) -> bool {
        matches!(self, Access::Trusted | Access::Open)
    }
}

pub fn access(s: &FederationSettings, domain: &str) -> Access {
    if s.mode == Mode::Off {
        return Access::Off;
    }
    let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if s.blocked.iter().any(|b| d == *b || d.ends_with(&format!(".{b}"))) {
        Access::Blocked
    } else if s.trusted_entry(&d).is_some() {
        Access::Trusted
    } else if s.mode == Mode::TrustedOnly {
        Access::Blocked
    } else {
        Access::Open
    }
}

/// The policy for a domain on this server; local domains are never
/// federated.
pub fn access_for(app: &App, domain: &str) -> Result<Access> {
    if app.store.is_local_domain(domain)? {
        return Ok(Access::Blocked);
    }
    Ok(access(&app.federation(), domain))
}

/// A server's plain name: a host or an address (IPv6 in brackets), with or
/// without a port. Nothing that would make another URL of `https://<name>/…`.
fn is_host(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-.:[]".contains(c))
}

/// A name from another server's answer, as far as anyone wants to read it.
fn short(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(200).collect()
}

fn domain_of(address: &str) -> String {
    address.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase()).unwrap_or_default()
}

/// Whether an address belongs to another organisation that may be reached:
/// a well-formed address of a domain this server doesn't serve.
pub fn is_external(app: &App, address: &str) -> Result<bool> {
    let Ok(a) = crate::store::normalize_address(address) else { return Ok(false) };
    Ok(!app.store.is_local_domain(&domain_of(&a))?)
}

// ------------------------------------------------------------- server key

fn keypair(store: &Store) -> Result<Ed25519KeyPair> {
    if let Some(raw) = store.meta_secret(KEY_META)? {
        let der = B64.decode(raw.trim())?;
        return Ed25519KeyPair::from_pkcs8(&der).map_err(|_| anyhow!("the federation key can't be read"));
    }
    let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).map_err(|_| anyhow!("no federation key could be made"))?;
    store.set_meta_secret(KEY_META, &B64.encode(doc.as_ref()))?;
    let raw = store.meta_secret(KEY_META)?.unwrap_or_default();
    Ed25519KeyPair::from_pkcs8(&B64.decode(raw.trim())?).map_err(|_| anyhow!("the federation key can't be read"))
}

/// This server's public key (base64).
pub fn public_key(store: &Store) -> Result<String> {
    Ok(B64.encode(keypair(store)?.public_key().as_ref()))
}

fn signed_text(method: &str, path: &str, host: &str, time: i64, body: &[u8]) -> String {
    format!("ondura-federation-v1\n{method}\n{path}\n{}\n{time}\n{}", host.to_ascii_lowercase(), hex::encode(sha2::Sha256::digest(body)))
}

fn sign(store: &Store, method: &str, path: &str, host: &str, time: i64, body: &[u8]) -> Result<String> {
    Ok(B64.encode(keypair(store)?.sign(signed_text(method, path, host, time, body).as_bytes()).as_ref()))
}

fn verify(key_b64: &str, method: &str, path: &str, host: &str, time: i64, body: &[u8], signature: &str) -> bool {
    let (Ok(key), Ok(sig)) = (B64.decode(key_b64.trim()), B64.decode(signature.trim())) else { return false };
    UnparsedPublicKey::new(&ED25519, key).verify(signed_text(method, path, host, time, body).as_bytes(), &sig).is_ok()
}

/// Whether federation is on at all.
pub fn enabled(app: &App) -> bool {
    app.federation().mode != Mode::Off
}

/// `GET /.well-known/ondura-federation` (none while federation is off).
pub fn discovery(app: &App) -> Option<Value> {
    if !enabled(app) {
        return None;
    }
    let host = app.hostname();
    let mut caps = vec!["lookup", "contact", "freebusy"];
    if crate::features::on(app, "meet") {
        caps.push("chat");
    }
    Some(json!({
        "protocol": PROTOCOL,
        "server": host,
        "base": format!("https://{host}"),
        "key": public_key(&app.store).ok()?,
        "domains": app.store.domains().unwrap_or_default(),
        "capabilities": caps,
    }))
}

// -------------------------------------------------------------- discovery

/// Another Ondura server: what a call needs of its discovery document.
#[derive(Debug, Clone)]
pub struct Remote {
    /// Its address, `https://<host>`.
    base: String,
    /// Its public key (base64).
    key: String,
    /// Entered by an administrator: may be on the local network.
    configured: bool,
}

/// What was found for a domain, and when.
#[derive(Clone)]
enum Found {
    Server(Remote),
    /// Nothing, and why.
    Nothing(String),
}

/// How long a found server is used before it is looked up again.
const KEEP_FOUND: Duration = Duration::from_secs(3600);
/// How long "no server there" is believed, and how soon a found server is
/// looked up again when its signature doesn't fit. Anyone can name any
/// domain in a call: without this each such call would send this server
/// out to that domain's hosts.
const KEEP_FAILED: Duration = Duration::from_secs(300);
/// Domains remembered. They are the callers' to choose.
const MAX_FOUND: usize = 2000;
/// Lookups on the network at one time, once for people here and partners,
/// and once for the calls of everybody else: a stranger's call names any
/// domain, and must not keep people here from finding a server.
const LOOKUPS_AT_ONCE: usize = 16;
/// Those of a stranger's address.
const LOOKUPS_PER_ADDRESS: usize = 3;
/// How long one host has to show the document.
#[cfg_attr(test, allow(dead_code))]
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// SRV targets looked at.
#[cfg_attr(test, allow(dead_code))]
const MAX_TARGETS: usize = 3;

fn cache() -> &'static Mutex<HashMap<String, (Instant, Found)>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, (Instant, Found)>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// What is known about `domain` and still good at `now`; `fresh` asks for a
/// new look, which a recent one answers as well.
fn recall(map: &HashMap<String, (Instant, Found)>, domain: &str, fresh: bool, now: Instant) -> Option<Result<Remote>> {
    let (at, found) = map.get(domain)?;
    let age = now.saturating_duration_since(*at);
    match found {
        Found::Server(r) if age < if fresh { KEEP_FAILED } else { KEEP_FOUND } => Some(Ok(r.clone())),
        Found::Nothing(why) if age < KEEP_FAILED => Some(Err(anyhow!("{why}"))),
        _ => None,
    }
}

fn remember(map: &mut HashMap<String, (Instant, Found)>, domain: &str, found: Found, now: Instant) {
    if map.len() >= MAX_FOUND && !map.contains_key(domain) {
        map.retain(|_, (at, f)| now.saturating_duration_since(*at) < if matches!(f, Found::Server(_)) { KEEP_FOUND } else { KEEP_FAILED });
        // Still full: the oldest go, failures first.
        while map.len() >= MAX_FOUND {
            let oldest = map.iter().min_by_key(|(_, (at, f))| (matches!(f, Found::Server(_)), *at)).map(|(d, _)| d.clone());
            match oldest {
                Some(d) => map.remove(&d),
                None => break,
            };
        }
    }
    map.insert(domain.to_string(), (now, found));
}

/// The servers a domain's SRV records name, best first: (priority, weight,
/// port, target).
#[cfg_attr(test, allow(dead_code))]
fn targets(mut records: Vec<(u16, u16, u16, String)>) -> Vec<String> {
    records.sort_by_key(|(priority, weight, ..)| (*priority, Reverse(*weight)));
    records
        .into_iter()
        .map(|(_, _, port, name)| (port, name.trim_end_matches('.').to_ascii_lowercase()))
        .filter(|(_, name)| is_host(name) && !name.contains(':'))
        .map(|(port, name)| if port == 443 { name } else { format!("{name}:{port}") })
        .take(MAX_TARGETS)
        .collect()
}

/// Where the discovery document of a domain may be, best first; `true` for
/// a host an administrator entered.
#[cfg_attr(test, allow(dead_code))]
async fn candidates(app: &App, domain: &str) -> Vec<(String, bool)> {
    if let Some(t) = app.federation().trusted_entry(domain).filter(|t| !t.host.is_empty()) {
        return vec![(t.host.clone(), true)];
    }
    let mut hosts = Vec::new();
    if let Some(dns) = &app.dns
        && let Ok(Ok(l)) = tokio::time::timeout(Duration::from_secs(5), dns.0.srv_lookup(format!("_autodiscover._tcp.{domain}."))).await
    {
        let records = l.answers().iter().filter_map(|r| match &r.data {
            hickory_resolver::proto::rr::RData::SRV(s) => Some((s.priority, s.weight, s.port, s.target.to_ascii())),
            _ => None,
        });
        hosts = targets(records.collect());
    }
    for h in [domain.to_string(), format!("autodiscover.{domain}"), format!("mail.{domain}")] {
        if !hosts.contains(&h) {
            hosts.push(h);
        }
    }
    hosts.into_iter().map(|h| (h, false)).collect()
}

/// Whose call asks for a lookup.
#[derive(Debug, Clone, Copy)]
pub enum Asker {
    /// Someone here, or a partner's server.
    Ours,
    /// Any other server, by its address.
    Stranger(IpAddr),
}

/// The leave to look something up on the network, until it is dropped.
#[allow(dead_code)]
enum Leave {
    Ours(tokio::sync::SemaphorePermit<'static>),
    Stranger(ConnGuard),
}

async fn leave_to_look(asker: Asker) -> Option<Leave> {
    static OURS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(LOOKUPS_AT_ONCE);
    static STRANGERS: LazyLock<ConnLimiter> = LazyLock::new(|| ConnLimiter::new(LOOKUPS_AT_ONCE, LOOKUPS_PER_ADDRESS));
    // Behind a proxy that doesn't pass addresses on, everybody has the same.
    static BEHIND_A_PROXY: LazyLock<ConnLimiter> = LazyLock::new(|| ConnLimiter::new(LOOKUPS_AT_ONCE, LOOKUPS_AT_ONCE));
    match asker {
        Asker::Ours => tokio::time::timeout(Duration::from_secs(10), OURS.acquire()).await.ok()?.ok().map(Leave::Ours),
        Asker::Stranger(ip) => if crate::auth::shared_address(ip) { &BEHIND_A_PROXY } else { &STRANGERS }.admit(ip).map(Leave::Stranger),
    }
}

/// The Ondura server of a domain (`fresh`: look again when the last look
/// is not a recent one).
pub async fn discover(#[cfg_attr(test, allow(unused_variables))] app: &App, domain: &str, fresh: bool, asker: Asker) -> Result<Remote> {
    let domain = domain.to_ascii_lowercase();
    if let Some(known) = recall(&cache().lock().unwrap_or_else(|e| e.into_inner()), &domain, fresh, Instant::now()) {
        return known;
    }
    let Some(_leave) = leave_to_look(asker).await else { bail!("too many servers are being looked up right now") };
    // Tests never go out to the network.
    #[cfg(test)]
    return tests::fake_discover(&domain).ok_or_else(|| anyhow!("no Ondura server found for {domain}"));
    #[cfg(not(test))]
    {
        let found = discover_online(app, &domain).await;
        let keep = match &found {
            Ok(r) => Found::Server(r.clone()),
            Err(e) => Found::Nothing(format!("{e:#}")),
        };
        remember(&mut cache().lock().unwrap_or_else(|e| e.into_inner()), &domain, keep, Instant::now());
        found
    }
}

/// Asks all hosts at once and takes the best one that serves the domain: one
/// that doesn't answer costs its few seconds only once.
#[cfg_attr(test, allow(dead_code))]
async fn discover_online(app: &App, domain: &str) -> Result<Remote> {
    let hosts = candidates(app, domain).await;
    let mut answers: Vec<Option<Result<Remote>>> = hosts.iter().map(|_| None).collect();
    let mut asked = JoinSet::new();
    for (n, (host, configured)) in hosts.into_iter().enumerate() {
        let domain = domain.to_string();
        asked.spawn(async move { (n, ask(&host, configured, &domain).await) });
    }
    while let Some(done) = asked.join_next().await {
        if let Ok((n, answer)) = done {
            answers[n] = Some(answer);
        }
        // Whatever the ones behind it say.
        if let Some(Some(Ok(_))) = answers.iter().find(|a| !matches!(a, Some(Err(_)))) {
            break;
        }
    }
    let mut last = anyhow!("no Ondura server found for {domain}");
    for answer in answers.into_iter().flatten() {
        match answer {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The discovery document of one host.
#[cfg_attr(test, allow(dead_code))]
async fn ask(host: &str, configured: bool, domain: &str) -> Result<Remote> {
    let url = format!("https://{host}/.well-known/ondura-federation");
    let get = async { if configured { crate::fetch::configured_request("GET", &url, &[], &[], 64 * 1024).await } else { crate::fetch::public_request("GET", &url, &[], &[], 64 * 1024).await } };
    let (status, body) = tokio::time::timeout(ANSWER_WITHIN, get).await.map_err(|_| anyhow!("{url}: no answer"))?.map_err(|e| anyhow!("{url}: {e}"))?;
    if status != 200 {
        bail!("{url}: status {status}");
    }
    read_document(&body, domain, configured).map_err(|e| anyhow!("{url}: {e}"))
}

/// What a discovery document says, when it is one of a server for `domain`.
fn read_document(body: &[u8], domain: &str, configured: bool) -> Result<Remote> {
    #[derive(Deserialize)]
    struct Document {
        base: String,
        key: String,
        #[serde(default)]
        domains: Vec<String>,
    }
    let d: Document = serde_json::from_slice(body).map_err(|_| anyhow!("not an Ondura federation document"))?;
    let key = d.key.trim().to_string();
    let host = d.base.strip_prefix("https://").map(|h| h.trim_end_matches('/')).filter(|h| is_host(h));
    match host {
        Some(host) if B64.decode(&key).is_ok_and(|k| k.len() == 32) && d.domains.iter().any(|s| s.eq_ignore_ascii_case(domain)) => Ok(Remote { base: format!("https://{host}"), key, configured }),
        _ => bail!("the server doesn't serve {domain}"),
    }
}

// ------------------------------------------------------------ signed calls

/// The answer of another server.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn error(&self) -> String {
        short(self.body["error"].as_str().unwrap_or(""))
    }
}

/// Calls `op` on the server of `domain`, signed by this server.
pub async fn call(app: &App, domain: &str, op: &str, body: &Value) -> Result<Answer> {
    let remote = discover(app, domain, false, Asker::Ours).await?;
    let path = format!("/federation/v1/{op}");
    let raw = serde_json::to_vec(body)?;
    let host = remote.base.trim_start_matches("https://").to_string();
    let time = now();
    let sig = sign(&app.store, "POST", &path, &host, time, &raw)?;
    #[cfg(test)]
    if let Some(a) = tests::fake_call(&remote.base, &path, &host, time, &sig, &raw).await {
        return Ok(a);
    }
    let headers = [("Content-Type", "application/json".to_string()), ("Ondura-Fed-Origin", app.hostname().to_string()), ("Ondura-Fed-Time", time.to_string()), ("Ondura-Fed-Signature", sig)];
    let url = format!("{}{path}", remote.base);
    let (status, body) = if remote.configured { crate::fetch::configured_request("POST", &url, &headers, &raw, MAX_BODY).await? } else { crate::fetch::public_request("POST", &url, &headers, &raw, MAX_BODY).await? };
    Ok(Answer { status, body: serde_json::from_slice(&body).unwrap_or(Value::Null) })
}

// ---------------------------------------------------------------- contacts

/// Someone on another server, as one person here knows them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: i64,
    pub user_id: i64,
    pub address: String,
    pub name: String,
    /// `pending_out` (asked, waiting), `pending_in` (they asked),
    /// `accepted`, `declined` (they didn't accept) or `blocked` (by me).
    pub state: String,
    pub created: i64,
    pub updated: i64,
}

const CONTACT_COLS: &str = "id, user_id, address, name, state, created, updated";

fn contact_row(r: &crate::db::Row) -> Result<Contact> {
    Ok(Contact { id: r.get(0)?, user_id: r.get(1)?, address: r.get(2)?, name: r.get(3)?, state: r.get(4)?, created: r.get(5)?, updated: r.get(6)? })
}

impl Store {
    pub fn fed_contact(&self, id: i64) -> Result<Option<Contact>> {
        self.db_read().query_row(&format!("SELECT {CONTACT_COLS} FROM fed_contacts WHERE id = ?1"), [id], contact_row).optional()
    }

    pub fn fed_contact_of(&self, user_id: i64, address: &str) -> Result<Option<Contact>> {
        self.db_read()
            .query_row(&format!("SELECT {CONTACT_COLS} FROM fed_contacts WHERE user_id = ?1 AND address = ?2"), params![user_id, address.to_ascii_lowercase()], contact_row)
            .optional()
    }

    pub fn fed_contacts(&self, user_id: i64) -> Result<Vec<Contact>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {CONTACT_COLS} FROM fed_contacts WHERE user_id = ?1 ORDER BY updated DESC"))?;
        st.query_map([user_id], contact_row)
    }

    /// Adds or updates someone; an empty name keeps the one known.
    pub fn save_fed_contact(&self, user_id: i64, address: &str, name: &str, state: &str) -> Result<Contact> {
        let address = address.to_ascii_lowercase();
        let name = short(name);
        let t = now();
        self.db().execute(
            "INSERT INTO fed_contacts (user_id, address, name, state, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?5) \
             ON CONFLICT (user_id, address) DO UPDATE SET state = excluded.state, updated = excluded.updated, name = CASE WHEN excluded.name = '' THEN fed_contacts.name ELSE excluded.name END",
            params![user_id, &address, &name, state, t],
        )?;
        self.chats_changed_for(user_id);
        self.fed_contact_of(user_id, &address)?.ok_or_else(|| anyhow!("contact vanished"))
    }

    pub fn set_fed_contact_state(&self, id: i64, state: &str) -> Result<()> {
        let of: Option<i64> = self.db().query_opt("UPDATE fed_contacts SET state = ?2, updated = ?3 WHERE id = ?1 RETURNING user_id", params![id, state, now()], |r| r.get(0))?;
        of.into_iter().for_each(|u| self.chats_changed_for(u));
        Ok(())
    }

    fn set_fed_contact_name(&self, id: i64, name: &str) -> Result<()> {
        let name = short(name);
        if !name.is_empty() {
            self.db().execute("UPDATE fed_contacts SET name = ?2 WHERE id = ?1 AND name <> ?2", params![id, &name])?;
        }
        Ok(())
    }

    /// Forgets someone, with what is still waiting to be sent to them.
    pub fn delete_fed_contact(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM fed_outbox WHERE contact_id = ?1", [id])?;
        let of: Option<i64> = tx.query_opt("DELETE FROM fed_contacts WHERE id = ?1 RETURNING user_id", [id], |r| r.get(0))?;
        tx.commit()?;
        drop(db);
        of.into_iter().for_each(|u| self.chats_changed_for(u));
        Ok(())
    }

    /// The person from another server in a conversation, if there is one.
    pub fn chat_fed_contact(&self, chat_id: i64) -> Result<Option<Contact>> {
        let id: Option<i64> = self.db_read().query_row("SELECT -user_id FROM chat_members WHERE chat_id = ?1 AND user_id < 0", [chat_id], |r| r.get(0)).optional()?;
        match id {
            Some(id) => self.fed_contact(id),
            None => Ok(None),
        }
    }

    /// The one-to-one conversation with a contact, made when needed.
    pub fn fed_contact_chat(&self, c: &Contact) -> Result<i64> {
        self.direct_chat(c.user_id, -c.id)
    }

    /// The message a contact sent with this uid. (Those written here have
    /// none: an empty one names nothing.)
    fn fed_message_for_uid(&self, contact_id: i64, uid: &str) -> Result<Option<i64>> {
        if uid.is_empty() {
            return Ok(None);
        }
        self.db_read().query_row("SELECT message_id FROM fed_messages WHERE contact_id = ?1 AND remote_uid = ?2", params![contact_id, uid], |r| r.get(0)).optional()
    }

    /// Whether another request to a person may wait, from this address.
    fn room_for_request(&self, user_id: i64, from: &str) -> Result<bool> {
        let same = format!("%@{}", crate::db::like_literal(&domain_of(from)));
        let (all, theirs): (i64, i64) = self.db_read().query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN address LIKE ?2 ESCAPE '\\' THEN 1 END) FROM fed_contacts WHERE user_id = ?1 AND state = 'pending_in'",
            params![user_id, same],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(all < MAX_REQUESTS && theirs < MAX_REQUESTS_FROM)
    }

    /// The uid another server knows a message by: `(uid, theirs)`.
    fn fed_uid_of(&self, message_id: i64) -> Result<Option<(String, bool)>> {
        let uid: Option<String> = self.db_read().query_row("SELECT remote_uid FROM fed_messages WHERE message_id = ?1", [message_id], |r| r.get(0)).optional()?;
        Ok(uid.map(|u| if u.is_empty() { (message_id.to_string(), false) } else { (u, true) }))
    }

    fn note_fed_message(&self, message_id: i64, contact_id: i64, remote_uid: &str) -> Result<()> {
        self.db().execute("INSERT INTO fed_messages (message_id, contact_id, remote_uid) VALUES (?1, ?2, ?3) ON CONFLICT (message_id) DO NOTHING", params![message_id, contact_id, remote_uid])?;
        Ok(())
    }

    fn queue_fed(&self, contact_id: i64, op: &str, body: &Value) -> Result<()> {
        let t = now();
        self.db().execute(
            "INSERT INTO fed_outbox (contact_id, op, body, attempts, next_try, created, last_error) VALUES (?1, ?2, ?3, 0, ?4, ?4, '')",
            params![contact_id, op, body.to_string(), t],
        )?;
        wake();
        Ok(())
    }

    /// Contacts whose oldest waiting call is due, longest waiting first. A
    /// contact's later calls wait behind it, so they arrive in order.
    fn due_fed(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT contact_id FROM fed_outbox WHERE next_try <= ?1 AND id IN (SELECT MIN(id) FROM fed_outbox GROUP BY contact_id) ORDER BY id")?;
        st.query_map([now()], |r| r.get(0))
    }

    /// The oldest call waiting for a contact, if it is due.
    fn next_fed(&self, contact_id: i64) -> Result<Option<Pending>> {
        let oldest = self
            .db_read()
            .query_row("SELECT id, op, body, attempts, created, next_try FROM fed_outbox WHERE contact_id = ?1 ORDER BY id LIMIT 1", [contact_id], |r| {
                Ok(Pending { id: r.get(0)?, op: r.get(1)?, body: r.get(2)?, attempts: r.get(3)?, created: r.get(4)?, next_try: r.get(5)? })
            })
            .optional()?;
        Ok(oldest.filter(|p| p.next_try <= now()))
    }

    /// What waits first for each contact comes again in `pause` seconds.
    fn pause_fed(&self, contacts: &[i64], pause: i64, error: &str) -> Result<()> {
        let db = self.db();
        for c in contacts {
            db.execute(
                "UPDATE fed_outbox SET attempts = attempts + 1, next_try = ?2, last_error = ?3 WHERE id = (SELECT MIN(id) FROM fed_outbox WHERE contact_id = ?1)",
                params![c, now() + pause, error],
            )?;
        }
        Ok(())
    }

    fn drop_fed(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM fed_outbox WHERE id = ?1", [id])?;
        Ok(())
    }

    /// How many calls wait to go out, and the oldest's last error.
    pub fn fed_outbox_state(&self) -> Result<(i64, String)> {
        let n: i64 = self.db_read().query_row("SELECT COUNT(*) FROM fed_outbox", params![], |r| r.get(0))?;
        let e: Option<String> = self.db_read().query_row("SELECT last_error FROM fed_outbox WHERE last_error <> '' ORDER BY id LIMIT 1", params![], |r| r.get(0)).optional()?;
        Ok((n, e.unwrap_or_default()))
    }
}

// ------------------------------------------------------------------ outbox

/// A call waiting in the outbox.
struct Pending {
    id: i64,
    op: String,
    body: String,
    attempts: i64,
    created: i64,
    next_try: i64,
}

fn bell() -> &'static tokio::sync::Notify {
    static N: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

fn wake() {
    bell().notify_one();
}

/// Servers called at once, and how long one of them has per turn.
const AT_ONCE: usize = 16;
const TURN: Duration = Duration::from_secs(60);

/// The `federation` service: sends what waits in the outbox, in order per
/// contact, retrying with growing pauses. A slow server holds up only what
/// goes there.
pub async fn run(app: Shared) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut under_way: HashMap<tokio::task::Id, String> = HashMap::new();
    loop {
        match due_by_server(&app) {
            Ok(due) => {
                for (domain, contacts) in due {
                    if under_way.len() < AT_ONCE && !under_way.values().any(|d| *d == domain) {
                        let (a, d) = (app.clone(), domain.clone());
                        under_way.insert(tasks.spawn(async move { send_to(&a, &d, &contacts).await }).id(), domain);
                    }
                }
            }
            Err(e) => tracing::warn!("federation outbox: {e:#}"),
        }
        tokio::select! {
            Some(done) = tasks.join_next_with_id() => {
                let (task, error) = match done {
                    Ok((id, r)) => (id, r.err().map(|e| format!("{e:#}"))),
                    Err(e) => (e.id(), Some(crate::services::failure(e))),
                };
                let domain = under_way.remove(&task).unwrap_or_default();
                if let Some(e) = error {
                    tracing::warn!("federation outbox for {domain}: {e}");
                    // Not again at once.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
            _ = bell().notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
    }
}

/// One pass over the outbox, one server after the other.
#[cfg(test)]
pub async fn send_due(app: &App) -> Result<()> {
    for (domain, contacts) in due_by_server(app)? {
        send_to(app, &domain, &contacts).await?;
    }
    Ok(())
}

/// Contacts with a call that is due, by their server, longest waiting first.
fn due_by_server(app: &App) -> Result<Vec<(String, Vec<i64>)>> {
    let mut out: Vec<(String, Vec<i64>)> = Vec::new();
    let mut place: HashMap<String, usize> = HashMap::new();
    for id in app.store.due_fed()? {
        let domain = app.store.fed_contact(id)?.map(|c| domain_of(&c.address)).unwrap_or_default();
        let at = *place.entry(domain.clone()).or_insert_with(|| {
            out.push((domain, Vec::new()));
            out.len() - 1
        });
        out[at].1.push(id);
    }
    Ok(out)
}

/// Sends what waits for these contacts, all on the server of `domain`.
async fn send_to(app: &App, domain: &str, contacts: &[i64]) -> Result<()> {
    let end = Instant::now() + TURN;
    for (n, &contact) in contacts.iter().enumerate() {
        while let Some(Pending { id, op, body, attempts, created, .. }) = app.store.next_fed(contact)? {
            if Instant::now() > end {
                return Ok(());
            }
            let Some(c) = app.store.fed_contact(contact)? else {
                app.store.drop_fed(id)?;
                continue;
            };
            let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let result = if access_for(app, domain)?.allowed() { call(app, domain, &op, &body).await } else { Err(anyhow!("federation with {domain} isn't allowed")) };
            let (err, unreachable) = match result {
                Ok(a) if a.ok() => {
                    app.store.drop_fed(id)?;
                    continue;
                }
                // They didn't accept (or blocked): nothing more goes there.
                Ok(a) if a.status == 403 && a.error() == "not accepted" => {
                    app.store.db().execute("DELETE FROM fed_outbox WHERE contact_id = ?1", [contact])?;
                    app.store.set_fed_contact_state(contact, "declined")?;
                    continue;
                }
                // 401: their server couldn't look this one up just now, or
                // the clocks differ. Both pass.
                Ok(a) if (400..500).contains(&a.status) && !matches!(a.status, 401 | 429) => {
                    tracing::warn!(to = %c.address, op, status = a.status, "federation call refused: {}", a.error());
                    app.store.drop_fed(id)?;
                    continue;
                }
                Ok(a) => (format!("status {}: {}", a.status, a.error()), false),
                Err(e) => (format!("{e:#}"), true),
            };
            if now() - created > GIVE_UP_AFTER {
                tracing::warn!(to = %c.address, op, "federation call given up: {err}");
                app.store.drop_fed(id)?;
                continue;
            }
            // A server that can't be reached isn't tried for each of its people.
            let who = if unreachable { &contacts[n..] } else { &contacts[n..=n] };
            app.store.pause_fed(who, (30i64 << attempts.min(7)).min(3600), &err)?;
            if unreachable {
                return Ok(());
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------- the person's side

/// Whether `who` may be found and written to from other servers.
fn reachable(u: &User) -> bool {
    u.kind == "user" && u.enabled && !u.hidden
}

/// GET /federation/lookup?address= — someone on another server, by their
/// exact address.
pub async fn lookup(app: &App, user: &User, address: &str) -> Result<Value> {
    let address = crate::store::normalize_address(address).map_err(|_| anyhow!("That isn't an address."))?;
    let domain = domain_of(&address);
    if app.store.is_local_domain(&domain)? {
        bail!("{address} is in this organisation.");
    }
    let acc = access_for(app, &domain)?;
    if !acc.allowed() {
        return Ok(json!({ "found": false, "allowed": false, "address": address }));
    }
    let known = app.store.fed_contact_of(user.id, &address)?;
    let a = call(app, &domain, "lookup", &json!({ "from": user.email, "fromName": user.name, "address": address })).await?;
    let found = a.ok() && a.body["found"].as_bool() == Some(true);
    Ok(json!({
        "found": found,
        "allowed": true,
        "address": address,
        "name": if found { short(a.body["name"].as_str().unwrap_or("")) } else { String::new() },
        "trusted": acc == Access::Trusted,
        "state": known.map(|c| c.state),
    }))
}

/// Starts a chat with someone on another server (POST /chat with their
/// address): asks them for contact unless that is settled. Returns the
/// conversation.
pub async fn open_chat(app: &App, user: &User, address: &str) -> Result<i64> {
    let address = crate::store::normalize_address(address).map_err(|_| anyhow!("That isn't an address."))?;
    let domain = domain_of(&address);
    if !crate::features::on(app, "meet") {
        bail!("Meet is off.");
    }
    if !access_for(app, &domain)?.allowed() {
        bail!("Chatting with people at {domain} isn't allowed on this server.");
    }
    if let Some(c) = app.store.fed_contact_of(user.id, &address)? {
        match c.state.as_str() {
            "blocked" => bail!("You blocked {address}. Unblock them first."),
            "accepted" | "pending_out" | "pending_in" => return app.store.fed_contact_chat(&c),
            _ => {}
        }
    }
    let a = call(app, &domain, "contact", &json!({ "from": user.email, "fromName": user.name, "to": address, "action": "request" })).await?;
    if a.status == 404 {
        bail!("There is no account for {address}.");
    }
    if !a.ok() {
        bail!("{} doesn't accept chats from this server{}.", domain, if a.error().is_empty() { String::new() } else { format!(" ({})", a.error()) });
    }
    let state = match a.body["state"].as_str() {
        Some("accepted") => "accepted",
        Some("declined") => "declined",
        _ => "pending_out",
    };
    let c = app.store.save_fed_contact(user.id, &address, a.body["name"].as_str().unwrap_or(""), state)?;
    app.store.audit(&user.email, "federation.request", &json!({ "to": address, "state": state }).to_string());
    app.store.fed_contact_chat(&c)
}

/// POST /federation/contact { address, action } — `accept`, `block` or
/// `unblock` someone from another server.
pub fn contact_action(app: &App, user: &User, address: &str, action: &str) -> Result<Value> {
    let address = address.trim().to_ascii_lowercase();
    let c = app.store.fed_contact_of(user.id, &address)?.ok_or_else(|| anyhow!("Unknown contact."))?;
    let notify = |what: &str| app.store.queue_fed(c.id, "contact", &json!({ "from": user.email, "fromName": user.name, "to": c.address, "action": what }));
    match action {
        "accept" => {
            if !access_for(app, &domain_of(&address))?.allowed() {
                bail!("Chatting with people at {} isn't allowed on this server.", domain_of(&address));
            }
            app.store.set_fed_contact_state(c.id, "accepted")?;
            notify("accept")?;
        }
        "block" => {
            app.store.set_fed_contact_state(c.id, "blocked")?;
            notify("decline")?;
        }
        // Back to not knowing them: a new message is a new request.
        "unblock" => {
            if let Some(chat) = app.store.chat_fed_contact_chat(c.id)? {
                app.store.leave_chat(chat, -c.id)?;
            }
            app.store.delete_fed_contact(c.id)?;
        }
        _ => bail!("unknown action"),
    }
    app.store.audit(&user.email, "federation.contact", &json!({ "contact": address, "action": action }).to_string());
    Ok(json!({ "ok": true }))
}

impl Store {
    fn chat_fed_contact_chat(&self, contact_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT chat_id FROM chat_members WHERE user_id = ?1", [-contact_id], |r| r.get(0)).optional()
    }
}

/// Checks before writing in a conversation with someone from another
/// server; accepting by writing back.
pub fn before_post(app: &App, user: &User, c: &Contact) -> Result<()> {
    if !access_for(app, &domain_of(&c.address))?.allowed() {
        bail!("Chatting with people at {} isn't allowed on this server.", domain_of(&c.address));
    }
    match c.state.as_str() {
        "blocked" => bail!("You blocked {}.", c.address),
        "declined" => bail!("{} hasn't accepted your request.", c.address),
        "pending_in" => {
            contact_action(app, user, &c.address, "accept")?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A message written here goes to the other server.
pub fn sent(app: &App, user: &User, c: &Contact, m: &crate::chat::ChatMessage) -> Result<()> {
    app.store.note_fed_message(m.id, c.id, "")?;
    let reply = match &m.reply {
        Some(q) => app.store.fed_uid_of(q.id)?.map(|(uid, theirs)| json!({ "uid": uid, "mine": !theirs })),
        None => None,
    };
    app.store.queue_fed(c.id, "message", &json!({ "from": user.email, "fromName": user.name, "to": c.address, "uid": m.id.to_string(), "body": m.body, "reply": reply }))
}

/// A message changed or removed here.
pub fn edited(app: &App, user: &User, c: &Contact, message_id: i64, body: Option<&str>) -> Result<()> {
    if let Some((uid, false)) = app.store.fed_uid_of(message_id)? {
        app.store.queue_fed(c.id, "edit", &json!({ "from": user.email, "to": c.address, "uid": uid, "body": body, "deleted": body.is_none() }))?;
    }
    Ok(())
}

/// Free/busy times of people on other servers (for scheduling); `None` for
/// addresses that can't be asked.
pub async fn remote_free_busy(app: &App, user: &User, emails: &[String], from: i64, to: i64) -> HashMap<String, Value> {
    let mut by_domain: HashMap<String, Vec<String>> = HashMap::new();
    for e in emails {
        let Ok(a) = crate::store::normalize_address(e) else { continue };
        let d = domain_of(&a);
        if access_for(app, &d).is_ok_and(Access::allowed) {
            by_domain.entry(d).or_default().push(a);
        }
    }
    let mut out = HashMap::new();
    for (domain, list) in by_domain {
        let Ok(a) = call(app, &domain, "freebusy", &json!({ "from": user.email, "emails": list, "start": from, "end": to })).await else { continue };
        for p in a.body["people"].as_array().into_iter().flatten() {
            // A server answers for the people it was asked about, no others.
            if let Some(e) = p["email"].as_str().map(str::to_ascii_lowercase).filter(|e| list.contains(e)) {
                let person = busy_person(&e, p, from, to);
                out.insert(e, person);
            }
        }
    }
    out
}

/// What another server says about someone's times, and only that: whatever
/// else its answer holds goes no further.
fn busy_person(email: &str, p: &Value, from: i64, to: i64) -> Value {
    let busy = p["busy"].as_array().into_iter().flatten().take(5000).filter_map(|b| {
        let (start, end) = (b["start"].as_i64()?, b["end"].as_i64()?);
        let status = b["status"].as_str().filter(|s| matches!(*s, "tentative" | "busy" | "oof" | "workingelsewhere")).unwrap_or("busy");
        (start < end && start < to && end > from).then(|| json!({ "start": start, "end": end, "status": status }))
    });
    json!({
        "email": email,
        "known": p["known"].as_bool() == Some(true),
        "name": short(p["name"].as_str().unwrap_or("")),
        "busy": busy.collect::<Vec<_>>(),
    })
}

// ------------------------------------------------------- the server's side

fn reply(status: u16, body: Value) -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_REQUEST), axum::Json(body)).into_response()
}

fn refuse(status: u16, msg: &str) -> axum::response::Response {
    reply(status, json!({ "error": msg }))
}

/// Lookups per sending domain and minute.
fn lookup_allowed(domain: &str) -> bool {
    static L: std::sync::OnceLock<Mutex<HashMap<String, (i64, u32)>>> = std::sync::OnceLock::new();
    let mut g = L.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let minute = now() / 60;
    // Counts of earlier minutes are of no use any more.
    if g.len() >= 1000 {
        g.retain(|_, e| e.0 == minute);
    }
    let e = g.entry(domain.to_string()).or_insert((minute, 0));
    if e.0 != minute {
        *e = (minute, 0);
    }
    e.1 += 1;
    e.1 <= 120
}

/// `POST /federation/v1/<op>` from another server at `ip`.
pub async fn handle(app: &Shared, method: &axum::http::Method, path: &str, headers: &axum::http::HeaderMap, body: &[u8], ip: IpAddr) -> axum::response::Response {
    if !enabled(app) {
        return refuse(404, "federation is off");
    }
    if method != axum::http::Method::POST {
        return refuse(405, "POST only");
    }
    if body.len() > MAX_BODY {
        return refuse(413, "too large");
    }
    let op = path.trim_start_matches("/federation/v1/").trim_end_matches('/');
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let time: i64 = header("ondura-fed-time").parse().unwrap_or(0);
    let sig = header("ondura-fed-signature");
    if now().abs_diff(time) > MAX_SKEW as u64 {
        return refuse(401, "the call is too old or the clocks differ");
    }
    let Ok(v) = crate::http::json::<Value>(body) else { return refuse(400, "invalid JSON") };
    let Some(from) = v["from"].as_str().and_then(|f| crate::store::normalize_address(f).ok()) else { return refuse(400, "from missing") };
    let domain = domain_of(&from);
    let acc = match access_for(app, &domain) {
        Ok(acc) => acc,
        Err(e) => {
            let (status, why) = ierr(e);
            return refuse(status, &why);
        }
    };
    if !acc.allowed() {
        return refuse(403, "federation with your domain isn't allowed");
    }
    // The sender's key, found again once if it changed.
    let path = format!("/federation/v1/{op}");
    let asker = if acc == Access::Trusted { Asker::Ours } else { Asker::Stranger(ip) };
    let mut good = false;
    for fresh in [false, true] {
        match discover(app, &domain, fresh, asker).await {
            Ok(r) if verify(&r.key, "POST", &path, app.hostname(), time, body, &sig) => {
                good = true;
                break;
            }
            Ok(_) => {}
            // Not their fault, or not for long: they try again.
            Err(e) => {
                tracing::info!(%domain, "federation: sender not found: {e:#}");
                return refuse(503, "the server of your domain can't be found right now");
            }
        }
    }
    if !good {
        return refuse(401, "the signature can't be checked");
    }
    let r = match op {
        "lookup" => in_lookup(app, &domain, &v),
        "contact" => in_contact(app, acc, &from, &v),
        "message" => in_message(app, acc, &from, &v),
        "edit" => in_edit(app, &from, &v),
        "freebusy" => in_free_busy(app, acc, &from, &v),
        _ => Err((404, "unknown operation".to_string())),
    };
    match r {
        Ok(body) => reply(200, body),
        Err((s, m)) => refuse(s, &m),
    }
}

type In = std::result::Result<Value, (u16, String)>;

fn ierr(e: anyhow::Error) -> (u16, String) {
    tracing::warn!("federation: {e:#}");
    (500, "internal error".to_string())
}

/// Not kept, and why. The other server asks again only when it wasn't the
/// message's fault.
fn not_kept(e: anyhow::Error) -> (u16, String) {
    match crate::webmail::for_people(&e) {
        Some(why) => (400, why),
        None => ierr(e),
    }
}

/// The local person a call is for, by one of their addresses. (Not whoever
/// takes the mail for addresses nobody has.)
fn target(app: &App, address: Option<&str>) -> std::result::Result<User, (u16, String)> {
    let a = address.and_then(|a| crate::store::normalize_address(a).ok()).ok_or((400, "to missing".to_string()))?;
    // (Only what is known for certain is a 404: the other server drops what
    // it had for somebody who isn't there.)
    if !app.store.is_local_domain(&domain_of(&a)).map_err(ierr)? {
        return Err((404, "no such person".into()));
    }
    app.store.user_of_address(&a).map_err(ierr)?.filter(reachable).ok_or((404, "no such person".into()))
}

fn in_lookup(app: &App, domain: &str, v: &Value) -> In {
    if !lookup_allowed(domain) {
        return Err((429, "too many lookups".into()));
    }
    match target(app, v["address"].as_str()) {
        Ok(u) => Ok(json!({ "found": true, "name": u.name, "email": u.email })),
        Err((status, _)) if status < 500 => Ok(json!({ "found": false })),
        Err(e) => Err(e),
    }
}

fn in_contact(app: &App, acc: Access, from: &str, v: &Value) -> In {
    if !crate::features::on(app, "meet") {
        return Err((403, "chat is off on this server".into()));
    }
    let u = target(app, v["to"].as_str())?;
    let name = v["fromName"].as_str().unwrap_or("");
    let known = app.store.fed_contact_of(u.id, from).map_err(ierr)?;
    let state = known.as_ref().map(|c| c.state.as_str()).unwrap_or("");
    let new_state = match v["action"].as_str().unwrap_or("") {
        "request" => match state {
            "blocked" => return Ok(json!({ "state": "declined", "name": u.name })),
            "accepted" | "pending_out" => "accepted",
            _ if acc == Access::Trusted => "accepted",
            _ => "pending_in",
        },
        // They accepted what we asked. (Not after a "decline": that may have
        // been a request of theirs, which only the person here accepts.)
        "accept" => match state {
            "pending_out" | "accepted" => "accepted",
            _ => return Ok(json!({ "state": state })),
        },
        "decline" => match state {
            "" | "blocked" => return Ok(json!({ "state": state })),
            _ => "declined",
        },
        _ => return Err((400, "unknown action".into())),
    };
    if new_state == "pending_in" && state != "pending_in" && !app.store.room_for_request(u.id, from).map_err(ierr)? {
        return Err((429, "too many requests are waiting".into()));
    }
    let c = app.store.save_fed_contact(u.id, from, name, new_state).map_err(ierr)?;
    if new_state != "declined" {
        app.store.fed_contact_chat(&c).map_err(ierr)?;
    }
    if new_state == "pending_in" && state != "pending_in" {
        let _ = app.store.add_activity(u.id, (0, if c.name.is_empty() { from } else { &c.name }), "chat_request", from, "", "/meet");
    }
    // What they see on their side.
    let theirs = match new_state {
        "pending_in" => "pending",
        s => s,
    };
    Ok(json!({ "state": theirs, "name": u.name }))
}

fn in_message(app: &App, acc: Access, from: &str, v: &Value) -> In {
    if !crate::features::on(app, "meet") {
        return Err((403, "chat is off on this server".into()));
    }
    let u = target(app, v["to"].as_str())?;
    let uid = v["uid"].as_str().filter(|s| !s.is_empty() && s.len() <= 64).ok_or((400, "uid missing".to_string()))?;
    let body = v["body"].as_str().unwrap_or("");
    let c = match app.store.fed_contact_of(u.id, from).map_err(ierr)? {
        Some(c) => c,
        None if acc != Access::Trusted && !app.store.room_for_request(u.id, from).map_err(ierr)? => return Err((429, "too many requests are waiting".into())),
        None => app.store.save_fed_contact(u.id, from, v["fromName"].as_str().unwrap_or(""), if acc == Access::Trusted { "accepted" } else { "pending_in" }).map_err(ierr)?,
    };
    match c.state.as_str() {
        "blocked" | "declined" => return Err((403, "not accepted".into())),
        _ => {}
    }
    app.store.set_fed_contact_name(c.id, v["fromName"].as_str().unwrap_or("")).map_err(ierr)?;
    if app.store.fed_message_for_uid(c.id, uid).map_err(ierr)?.is_some() {
        return Ok(json!({ "ok": true }));
    }
    let chat = app.store.fed_contact_chat(&c).map_err(ierr)?;
    if c.state == "pending_in" {
        let n: i64 = app.store.db_read().query_row("SELECT COUNT(*) FROM chat_messages WHERE chat_id = ?1 AND user_id = ?2", params![chat, -c.id], |r| r.get(0)).map_err(ierr)?;
        if n >= MAX_PENDING_MESSAGES {
            return Err((429, "wait until the request is accepted".into()));
        }
    }
    // The message answered, as this server knows it.
    let reply_to = match (v["reply"]["uid"].as_str(), v["reply"]["mine"].as_bool()) {
        (Some(r), Some(true)) => app.store.fed_message_for_uid(c.id, r).map_err(ierr)?,
        (Some(r), Some(false)) => match r.parse::<i64>() {
            Ok(id) => app.store.chat_message(id).map_err(ierr)?.filter(|m| m.chat_id == chat && m.user_id == u.id).map(|m| m.id),
            Err(_) => None,
        },
        _ => None,
    };
    let m = app.store.post_chat_reply(chat, -c.id, body, reply_to).map_err(not_kept)?;
    app.store.note_fed_message(m.id, c.id, uid).map_err(ierr)?;
    Ok(json!({ "ok": true }))
}

fn in_edit(app: &App, from: &str, v: &Value) -> In {
    let u = target(app, v["to"].as_str())?;
    let c = app.store.fed_contact_of(u.id, from).map_err(ierr)?.ok_or((403, "not accepted".to_string()))?;
    if c.state == "blocked" {
        return Err((403, "not accepted".into()));
    }
    let Some(id) = app.store.fed_message_for_uid(c.id, v["uid"].as_str().unwrap_or("")).map_err(ierr)? else { return Ok(json!({ "ok": true })) };
    // Only what they wrote themselves.
    if app.store.chat_message(id).map_err(ierr)?.is_none_or(|m| m.user_id != -c.id) {
        return Err((403, "not your message".into()));
    }
    let body = if v["deleted"].as_bool() == Some(true) { None } else { v["body"].as_str() };
    app.store.edit_chat_message(id, body).map_err(not_kept)?;
    Ok(json!({ "ok": true }))
}

fn in_free_busy(app: &Shared, acc: Access, from: &str, v: &Value) -> In {
    if !app.federation().free_busy {
        return Err((403, "free/busy isn't shared".into()));
    }
    let (start, end) = (v["start"].as_i64().unwrap_or(0), v["end"].as_i64().unwrap_or(0));
    if end <= start || end.saturating_sub(start) > 62 * 86_400 {
        return Err((400, "invalid range".into()));
    }
    let mut people = Vec::new();
    for e in v["emails"].as_array().into_iter().flatten().filter_map(|e| e.as_str()).take(50) {
        let person = match target(app, Some(e)) {
            Ok(u) if !u.mailbox => None,
            Ok(u) if acc == Access::Trusted => Some(u),
            Ok(u) => app.store.fed_contact_of(u.id, from).map_err(ierr)?.filter(|c| c.state == "accepted").map(|_| u),
            Err((status, _)) if status < 500 => None,
            Err(e) => return Err(e),
        };
        let Some(u) = person else {
            people.push(json!({ "email": e, "known": false }));
            continue;
        };
        let busy = crate::calendar::busy_times(app, u.id, start, end).map_err(ierr)?;
        people.push(json!({
            "email": e, "known": true, "name": u.name,
            "busy": busy.iter().map(|b| json!({ "start": b.start, "end": b.end, "status": format!("{:?}", b.status).to_ascii_lowercase() })).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "people": people }))
}

#[cfg(test)]
mod tests;
