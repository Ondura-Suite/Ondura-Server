//! Web Push: notifications to the browsers people allowed them in, also when
//! no Ondura tab is open.
//!
//! Browsers register a subscription (push service address plus keys) through
//! the web app. The server signs its requests with a VAPID key (ES256, kept in
//! `<data_dir>/vapid.key`) and encrypts each message for the browser
//! (RFC 8291, `aes128gcm`). A job every 30 seconds sends new notices from the
//! notification bell and calendar and task reminders that are due.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use futures::StreamExt;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use ring::{aead, agreement, hkdf};
use serde::{Deserialize, Serialize};

use crate::app::Shared;
use crate::db::params;
use crate::store::{now, Store};

/// Subscriptions one account may have (one per browser).
const MAX_PER_USER: i64 = 20;

/// `session` of a subscription from before they belonged to a session. The
/// web app registers its browser again whenever it is opened, which names the
/// session; until then any session ended takes these along, since nobody can
/// tell whose browser it was.
pub(crate) const FROM_BEFORE: &str = "before";
/// Seconds a browser gets notifications without the web app being opened
/// there. A session that ran out in between doesn't stop them, one that was
/// ended does.
const KEEP: i64 = 60 * 86_400;

/// The server's VAPID key pair.
pub struct Vapid {
    pair: EcdsaKeyPair,
}

impl Vapid {
    /// Load the key from `path`, or make and store a new one.
    pub fn load_or_create(path: &Path) -> Result<Vapid> {
        let rng = SystemRandom::new();
        let text = crate::keyfile::load_or_make(path, || {
            let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| anyhow!("key generation failed"))?;
            Ok(STANDARD.encode(doc.as_ref()))
        })?;
        let pkcs8 = STANDARD.decode(text).context("broken VAPID key file")?;
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).map_err(|_| anyhow!("invalid VAPID key"))?;
        Ok(Vapid { pair })
    }

    /// The public key as browsers want it (`applicationServerKey`).
    pub fn public_key(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.pair.public_key().as_ref())
    }

    /// The `Authorization` header for a request to `endpoint`.
    pub fn authorization(&self, endpoint: &str, contact: &str) -> Result<String> {
        let rest = endpoint.strip_prefix("https://").ok_or_else(|| anyhow!("push address must use https"))?;
        let aud = format!("https://{}", rest.split('/').next().unwrap_or_default());
        let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({ "aud": aud, "exp": now() + 12 * 3600, "sub": contact }))?);
        let signing = format!("{header}.{claims}");
        let sig = self.pair.sign(&SystemRandom::new(), signing.as_bytes()).map_err(|_| anyhow!("signing failed"))?;
        Ok(format!("vapid t={signing}.{}, k={}", URL_SAFE_NO_PAD.encode(sig.as_ref()), self.public_key()))
    }
}

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf_expand(prk: &hkdf::Prk, info: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    prk.expand(&[info], Len(len)).and_then(|okm| okm.fill(&mut out)).map_err(|_| anyhow!("hkdf failed"))?;
    Ok(out)
}

/// The content-encryption key and nonce of RFC 8291 for one message.
fn derive(ecdh_secret: &[u8], auth: &[u8], ua_public: &[u8], as_public: &[u8], salt: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(ecdh_secret);
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf_expand(&prk_key, &key_info, 32)?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    Ok((hkdf_expand(&prk, b"Content-Encoding: aes128gcm\0", 16)?, hkdf_expand(&prk, b"Content-Encoding: nonce\0", 12)?))
}

/// Encrypt `payload` for a browser (`p256dh` public key and `auth` secret,
/// both as the browser gives them, base64url).
pub fn encrypt(payload: &[u8], p256dh: &str, auth: &str) -> Result<Vec<u8>> {
    let ua_public = URL_SAFE_NO_PAD.decode(p256dh.trim_end_matches('=')).context("p256dh")?;
    let auth = URL_SAFE_NO_PAD.decode(auth.trim_end_matches('=')).context("auth")?;
    if ua_public.len() != 65 || auth.len() != 16 {
        bail!("invalid subscription keys");
    }
    if payload.len() > 3800 {
        bail!("message too long");
    }
    let rng = SystemRandom::new();
    let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| anyhow!("key generation failed"))?;
    let as_public = private.compute_public_key().map_err(|_| anyhow!("key generation failed"))?.as_ref().to_vec();
    let secret = agreement::agree_ephemeral(private, &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &ua_public), |s| s.to_vec())
        .map_err(|_| anyhow!("invalid browser key"))?;
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| anyhow!("rng failed"))?;
    let (cek, nonce) = derive(&secret, &auth, &ua_public, &as_public, &salt)?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| anyhow!("aead key"))?);
    let mut record = payload.to_vec();
    record.push(2); // last (and only) record
    key.seal_in_place_append_tag(aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| anyhow!("nonce"))?, aead::Aad::empty(), &mut record)
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = Vec::with_capacity(86 + record.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(&as_public);
    out.extend_from_slice(&record);
    Ok(out)
}

/// A browser's push subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// The web app's language in that browser (`de`, `en`).
    #[serde(default)]
    pub lang: String,
}

/// What the service worker shows.
#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub title: String,
    pub body: String,
    /// Opened when the notification is clicked.
    pub url: String,
    /// Notifications with the same tag replace each other.
    pub tag: String,
}

impl Store {
    /// Register a browser of the account, signed in with `session` (its
    /// token), or renew it. Ending that session ends its notifications (see
    /// `Store::end_session`): a browser that was signed out from elsewhere
    /// must not go on reading along.
    pub fn add_push_subscription(&self, user_id: i64, s: &Subscription, session: &str) -> Result<()> {
        let db = self.db();
        let count: i64 = db.query_row("SELECT COUNT(*) FROM push_subscriptions WHERE user_id = ?1 AND endpoint <> ?2", params![user_id, &s.endpoint], |r| r.get(0))?;
        if count >= MAX_PER_USER {
            // The oldest browser makes room.
            db.execute(
                "DELETE FROM push_subscriptions WHERE id = (SELECT id FROM push_subscriptions WHERE user_id = ?1 ORDER BY created LIMIT 1)",
                params![user_id],
            )?;
        }
        db.execute(
            "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth, lang, created, session) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT (endpoint) DO UPDATE SET user_id = excluded.user_id, p256dh = excluded.p256dh, auth = excluded.auth, lang = excluded.lang, session = excluded.session, created = excluded.created",
            params![user_id, &s.endpoint, &s.p256dh, &s.auth, &s.lang, now(), crate::store::kept_token(session)],
        )?;
        Ok(())
    }

    /// Subscriptions kept by releases up to 1.1.100 name no session: see
    /// [`FROM_BEFORE`].
    pub(crate) fn mark_old_push_subscriptions(&self) -> Result<()> {
        self.db().execute("UPDATE push_subscriptions SET session = ?1, created = ?2 WHERE session = ''", params![FROM_BEFORE, now()])?;
        Ok(())
    }

    /// Drop the subscriptions of browsers not used for [`KEEP`].
    pub(crate) fn prune_push_subscriptions(&self) -> Result<()> {
        self.db().execute("DELETE FROM push_subscriptions WHERE created <= ?1", [now() - KEEP])?;
        Ok(())
    }

    pub fn remove_push_subscription(&self, user_id: i64, endpoint: &str) -> Result<()> {
        self.db().execute("DELETE FROM push_subscriptions WHERE user_id = ?1 AND endpoint = ?2", params![user_id, endpoint])?;
        Ok(())
    }

    fn drop_push_endpoint(&self, endpoint: &str) -> Result<()> {
        self.db().execute("DELETE FROM push_subscriptions WHERE endpoint = ?1", params![endpoint])?;
        Ok(())
    }

    pub fn push_subscriptions(&self, user_id: i64) -> Result<Vec<Subscription>> {
        let db = self.db_read();
        let st = db.prepare("SELECT endpoint, p256dh, auth, lang FROM push_subscriptions WHERE user_id = ?1 AND created > ?2")?;
        st.query_map(params![user_id, now() - KEEP], |r| Ok(Subscription { endpoint: r.get(0)?, p256dh: r.get(1)?, auth: r.get(2)?, lang: r.get(3)? }))
    }

    /// Accounts with at least one subscription.
    pub fn push_users(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT DISTINCT user_id FROM push_subscriptions WHERE created > ?1")?;
        st.query_map([now() - KEEP], |r| r.get(0))
    }

    /// The newest notice already pushed to an account.
    fn push_mark(&self, user_id: i64) -> Result<Option<i64>> {
        use crate::db::OptionalExtension;
        let mark = self.db_read().query_row("SELECT last_activity FROM push_state WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        Ok(mark)
    }

    fn set_push_mark(&self, user_id: i64, last: i64) -> Result<()> {
        self.db().execute(
            "INSERT INTO push_state (user_id, last_activity) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET last_activity = excluded.last_activity",
            params![user_id, last],
        )?;
        Ok(())
    }
}

fn vapid(app: &Shared) -> Option<&'static Vapid> {
    static V: OnceLock<Vapid> = OnceLock::new();
    if let Some(v) = V.get() {
        return Some(v);
    }
    match Vapid::load_or_create(&app.cfg.data_dir.join("vapid.key")) {
        Ok(v) => Some(V.get_or_init(|| v)),
        Err(e) => {
            tracing::warn!("no web push right now: {e:#}");
            None
        }
    }
}

/// The public key browsers subscribe with, if push works on this server.
pub fn public_key(app: &Shared) -> Option<String> {
    vapid(app).map(|v| v.public_key())
}

/// Send a message to every browser of an account, worded for each browser's
/// language (`msg(true)` is German). Subscriptions the push service says are
/// gone are removed.
pub async fn send(app: &Shared, user_id: i64, msg: &(dyn Fn(bool) -> Message + Sync)) {
    send_all(app, user_id, &[both(msg)]).await;
}

/// A message in English and in German.
type Both = [Message; 2];

fn both(msg: &dyn Fn(bool) -> Message) -> Both {
    [msg(false), msg(true)]
}

/// Several messages in their order, to all browsers at once: a slow push
/// service holds up its own browser only.
async fn send_all(app: &Shared, user_id: i64, messages: &[Both]) {
    let Some(v) = vapid(app).filter(|_| !messages.is_empty()) else { return };
    let Ok(subs) = app.store.push_subscriptions(user_id) else { return };
    let to = |s: Subscription| async move {
        for m in messages {
            send_to(app, v, &s, &m[usize::from(s.lang.starts_with("de"))]).await;
        }
    };
    futures::future::join_all(subs.into_iter().map(to)).await;
}

/// The message as the browser gets it. A push message has little room, and
/// a notification shows two or three lines: a long subject or name is cut
/// instead of the message getting lost.
fn payload(msg: &Message) -> Result<Vec<u8>> {
    let cut = |s: &str, most: usize| -> String {
        let clean: String = s.chars().take(most + 1).map(|c| if c.is_control() { ' ' } else { c }).collect();
        if clean.chars().count() > most { clean.chars().take(most - 1).chain(['…']).collect() } else { clean }
    };
    let small = Message { title: cut(&msg.title, 200), body: cut(&msg.body, 400), url: msg.url.clone(), tag: msg.tag.clone() };
    Ok(serde_json::to_vec(&small)?)
}

async fn send_to(app: &Shared, v: &Vapid, s: &Subscription, msg: &Message) {
    let result = async {
        let body = encrypt(&payload(msg)?, &s.p256dh, &s.auth)?;
        let headers = [
            ("Authorization", v.authorization(&s.endpoint, &format!("mailto:postmaster@{}", app.cfg.hostname))?),
            ("Content-Encoding", "aes128gcm".to_string()),
            ("Content-Type", "application/octet-stream".to_string()),
            ("TTL", "86400".to_string()),
            ("Urgency", "normal".to_string()),
        ];
        crate::fetch::post(&s.endpoint, &headers, &body).await
    }
    .await;
    match result {
        Ok(404 | 410) => {
            let _ = app.store.drop_push_endpoint(&s.endpoint);
        }
        Ok(code) if !(200..300).contains(&code) => tracing::debug!(code, "push service refused a message"),
        Ok(_) => {}
        Err(e) => tracing::debug!("push failed: {e:#}"),
    }
}

/// Text of a notice for the notification (German and English, by the
/// account's language setting).
fn notice_text(kind: &str, actor: &str, subject: &str, de: bool) -> String {
    // The same wording as the notification bell in the web app.
    let tpl = match (kind, de) {
        ("room_request", false) => "{a}: “{s}” waits for your approval",
        ("room_request", true) => "{a}: „{s}“ wartet auf deine Freigabe",
        ("plan_comment", false) => "{a} commented on “{s}”",
        ("plan_comment", true) => "{a} hat „{s}“ kommentiert",
        ("plan_assigned", false) => "{a} assigned you “{s}” in a plan",
        ("plan_assigned", true) => "{a} hat dir „{s}“ in einem Plan zugewiesen",
        ("send_failed", false) => "A scheduled message “{s}” could not be sent and is back in Drafts",
        ("send_failed", true) => "Die geplante Nachricht „{s}“ konnte nicht gesendet werden und liegt wieder in den Entwürfen",
        ("task_assigned", false) => "{a} assigned you the task “{s}”",
        ("task_assigned", true) => "{a} hat dir die Aufgabe „{s}“ zugewiesen",
        ("task_completed", false) => "{a} completed the task “{s}”",
        ("task_completed", true) => "{a} hat die Aufgabe „{s}“ erledigt",
        ("mention", false) => "{a} mentioned you in “{s}”",
        ("mention", true) => "{a} hat dich in „{s}“ erwähnt",
        ("call_missed", false) => "Missed call from {a}",
        ("call_missed", true) => "Verpasster Anruf von {a}",
        ("chat_mention", false) => "{a} mentioned you in the chat “{s}”",
        ("chat_mention", true) => "{a} hat dich im Chat „{s}“ erwähnt",
        ("chat_reply", false) => "{a} replied to your message",
        ("chat_reply", true) => "{a} hat auf deine Nachricht geantwortet",
        ("chat_reaction", false) => "{a} reacted to your message",
        ("chat_reaction", true) => "{a} hat auf deine Nachricht reagiert",
        ("doc_shared", false) => "{a} shared “{s}” with you",
        ("doc_shared", true) => "{a} hat „{s}“ mit dir geteilt",
        ("folder_access", false) => "{a} gave you access to the folder “{s}”",
        ("folder_access", true) => "{a} hat dir Zugriff auf den Ordner „{s}“ gegeben",
        ("list_comment", false) => "{a} commented on “{s}”",
        ("list_comment", true) => "{a} hat „{s}“ kommentiert",
        ("notebook_shared", false) => "{a} shared the notebook “{s}” with you",
        ("notebook_shared", true) => "{a} hat das Notizbuch „{s}“ mit dir geteilt",
        ("site_member", false) => "{a} added you to the site “{s}”",
        ("site_member", true) => "{a} hat dich zur Website „{s}“ hinzugefügt",
        ("library_member", false) => "{a} added you to the library “{s}”",
        ("library_member", true) => "{a} hat dich zur Bibliothek „{s}“ hinzugefügt",
        ("calendar_shared", false) => "{a} shared their calendar with you",
        ("calendar_shared", true) => "{a} hat den Kalender mit dir geteilt",
        ("approval_requested", false) => "{a} submitted “{s}” for approval",
        ("approval_requested", true) => "{a} hat „{s}“ zur Freigabe eingereicht",
        ("approved", false) => "{a} approved “{s}”",
        ("approved", true) => "{a} hat „{s}“ freigegeben",
        ("rejected", false) => "{a} rejected “{s}”",
        ("rejected", true) => "{a} hat „{s}“ abgelehnt",
        _ => "{a}: {s}",
    };
    tpl.replace("{a}", actor).replace("{s}", subject)
}

/// Reminder times already pushed (item, occurrence start), so a reminder
/// goes out once even when the job runs late.
fn sent_reminders() -> &'static Mutex<HashMap<(i64, i64), i64>> {
    static S: OnceLock<Mutex<HashMap<(i64, i64), i64>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Something to remind someone of.
#[derive(Clone)]
struct Reminder {
    at: i64,
    /// The item, and which of its dates it is about.
    key: (i64, i64),
    title: String,
    body: String,
    url: &'static str,
}

/// The reminders of the next while, read once for all rounds until then: a
/// calendar can have thousands of series, and a round comes every half
/// minute.
struct Ahead {
    /// The calendars and tasks as they were (see [`Store::reminder_marks`]).
    of: Vec<(i64, i64, i64)>,
    from: i64,
    until: i64,
    list: Vec<Reminder>,
}

/// How far ahead they are read, how many of them, and for how long.
const AHEAD: i64 = 3600;
const MOST_REMINDERS: usize = 500;
const LONGEST_LOOK: Duration = Duration::from_secs(10);

impl Store {
    /// A person's calendars and tasks with the numbers of the last change and
    /// the last deletion in each.
    fn reminder_marks(&self, user_id: i64) -> Result<Vec<(i64, i64, i64)>> {
        self.db_read().query_all(
            "SELECT f.id, COALESCE((SELECT MAX(i.modseq) FROM items i WHERE i.folder_id = f.id), 0), COALESCE((SELECT MAX(t.modseq) FROM tombstones t WHERE t.folder_id = f.id), 0) \
             FROM folders f WHERE f.user_id = ?1 AND f.deleted = 0 AND (f.class = 'calendar' OR f.role = 'tasks') ORDER BY f.id",
            [user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    /// What someone has set a reminder for in `(since, until]`, the first
    /// ones first.
    fn reminders(&self, user_id: i64, since: i64, until: i64) -> Result<Vec<Reminder>> {
        let mut out = Vec::new();
        let end = Instant::now() + LONGEST_LOOK;
        for f in self.folders(user_id)? {
            if f.class == crate::model::FolderClass::Calendar {
                // Reminders are at most a week ahead of the event.
                for item in self.events_in_range(f.id, since, until + 7 * 86_400)?.take_while(|_| Instant::now() < end) {
                    let item = item?;
                    let Some(e) = item.event().filter(|e| !e.cancelled) else { continue };
                    for o in e.occurrences(since, until + 7 * 86_400) {
                        let minutes = o.exception.as_ref().and_then(|x| x.reminder).unwrap_or(e.reminder);
                        let Some(m) = minutes.filter(|m| *m >= 0) else { continue };
                        let at = o.start - i64::from(m) * 60;
                        if at > since && at <= until {
                            let when = chrono::DateTime::from_timestamp(o.start, 0).map(|d| d.with_timezone(&crate::model::default_tz()).format("%H:%M").to_string()).unwrap_or_default();
                            let body = if e.location.is_empty() { when } else { format!("{when} · {}", e.location) };
                            out.push(Reminder { at, key: (item.id, o.start), title: e.subject.clone(), body, url: "/mail/calendar" });
                        }
                    }
                }
            } else if f.role.as_deref() == Some("tasks") {
                for item in self.items_of_kind(&[f.id], crate::model::ItemKind::Task, 5000)?.take_while(|_| Instant::now() < end) {
                    let item = item?;
                    let Some(t) = item.task().filter(|t| !t.complete) else { continue };
                    if let Some(at) = t.reminder.filter(|at| *at > since && *at <= until) {
                        out.push(Reminder { at, key: (item.id, at), title: t.subject, body: String::new(), url: "/tasks" });
                    }
                }
            }
        }
        out.sort_by_key(|r| r.at);
        out.truncate(MOST_REMINDERS);
        Ok(out)
    }
}

/// Due reminders of one account in `(since, until]`.
fn due_reminders(store: &Store, user_id: i64, since: i64, until: i64) -> Result<Vec<Reminder>> {
    static KNOWN: Mutex<BTreeMap<(usize, i64), Ahead>> = Mutex::new(BTreeMap::new());
    let who = (std::ptr::from_ref(store) as usize, user_id);
    let due = |list: &[Reminder]| list.iter().filter(|r| r.at > since && r.at <= until).cloned().collect();
    let of = store.reminder_marks(user_id)?;
    {
        let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = known.get(&who).filter(|a| a.of == of && a.from <= since && until <= a.until) {
            return Ok(due(&a.list));
        }
    }
    let ahead = Ahead { of, from: since, until: until + AHEAD, list: store.reminders(user_id, since, until + AHEAD)? };
    let found = due(&ahead.list);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    known.retain(|_, a| a.until > since);
    known.insert(who, ahead);
    Ok(found)
}

/// When an urgent chat message was last pushed to someone again.
fn urgent_sent() -> &'static std::sync::Mutex<std::collections::HashMap<(i64, i64), i64>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(i64, i64), i64>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

/// Accounts served at once, and how long one of them may take.
const AT_ONCE: usize = 16;
const LONGEST: Duration = Duration::from_secs(60);

/// Notices and reminders to browsers and phones every half minute (part of
/// the service `scheduler`, beside the loop that sends scheduled mail: mail
/// doesn't wait until everybody's calendars have been looked at).
pub(crate) async fn run(app: Shared) -> Result<()> {
    let mut tick = crate::every(30);
    let mut since = crate::store::now();
    loop {
        tick.tick().await;
        let until = crate::store::now();
        match round(&app, since, until).await {
            Ok(()) => since = until,
            // What came due meanwhile follows, unless it is long past.
            Err(e) => {
                tracing::warn!("push notices: {e:#}");
                since = since.max(until - 600);
            }
        }
    }
}

/// One round: new notices and due reminders for every account with a
/// subscription. `since` is the end of the previous one.
async fn round(app: &Shared, since: i64, until: i64) -> Result<()> {
    let users = app.store.push_users()?;
    let one = |uid| {
        let app = app.clone();
        crate::services::apart("push notices", async move {
            let messages = waiting(&app, uid, since, until);
            let _ = tokio::time::timeout(LONGEST, send_all(&app, uid, &messages)).await;
        })
    };
    futures::stream::iter(users).map(one).buffer_unordered(AT_ONCE).for_each(|_| std::future::ready(())).await;
    Ok(())
}

/// What an account is to be told now. It counts as told from here on:
/// losing a notification is better than getting it every half minute.
fn waiting(app: &Shared, uid: i64, since: i64, until: i64) -> Vec<Both> {
    let mut out = Vec::new();
    if !matches!(app.store.user(uid), Ok(Some(u)) if u.enabled) {
        return out;
    }
    // Notices from the bell, newer than the last one pushed.
    if let Ok(list) = app.store.activities(uid, 20) {
        let newest = list.iter().map(|a| a.id).max().unwrap_or(0);
        // On the first run for an account nothing old is sent; it starts from here.
        if let Ok(Some(mark)) = app.store.push_mark(uid) {
            // Mentions and replies in chat come with the chat's own
            // notification; reactions only show in the activity.
            for a in list.iter().rev().filter(|a| a.id > mark && !a.read && !matches!(a.kind.as_str(), "chat_mention" | "chat_reply" | "chat_reaction")) {
                let url = if a.link.starts_with('/') { a.link.clone() } else { "/mail".into() };
                let msg = |de: bool| Message { title: notice_text(&a.kind, &a.actor, &a.subject, de), body: a.detail.clone(), url: url.clone(), tag: format!("activity-{}", a.id) };
                out.push(both(&msg));
            }
        }
        let _ = app.store.set_push_mark(uid, newest);
    }
    // Chat messages not read yet, one notification per conversation.
    if let Ok(mark) = app.store.chat_push_mark(uid) {
        let newest = app.store.chat_last_id().unwrap_or(0);
        if let Some(mark) = mark {
            let mut per_chat: Vec<(i64, String, String, usize)> = Vec::new();
            let me = app.store.user(uid).ok().flatten();
            let prefs = app.store.settings(uid).map(|s| s.meet).unwrap_or_default();
            for crate::chat::ChatNotice { chat, author, text, name, direct, channel, .. } in app.store.chat_to_notify(uid, mark).unwrap_or_default() {
                let mentioned = !direct && me.as_ref().is_some_and(|u| crate::chat::mentions(&text, &u.name, &u.email));
                // Channel posts reach phones only when they mention someone;
                // with message notifications off only mentions come.
                if (channel || !prefs.messages) && !(mentioned && prefs.mentions) {
                    continue;
                }
                let text = if prefs.previews { text } else { String::new() };
                let who = if mentioned { format!("@ {author}") } else { author.clone() };
                let title = if direct || name.is_empty() { who } else { format!("{who} · {name}") };
                let text = if !prefs.previews { "…".to_string() } else if text.is_empty() { "📎".to_string() } else { text.chars().take(200).collect() };
                match per_chat.iter_mut().find(|c| c.0 == chat) {
                    Some(c) => {
                        c.1 = title;
                        c.2 = text;
                        c.3 += 1;
                    }
                    None => per_chat.push((chat, title, text, 1)),
                }
            }
            // "Do not disturb": no chat notifications (urgent messages
            // still come again below, like Teams' priority notifications).
            let dnd = app.store.presence_choice(uid).is_ok_and(|c| c == "dnd");
            for (chat, title, text, n) in per_chat.into_iter().filter(|_| !dnd) {
                let msg = |de: bool| Message {
                    title: title.clone(),
                    body: if n > 1 { format!("{text} (+{} {})", n - 1, if de { "weitere" } else { "more" }) } else { text.clone() },
                    url: format!("/meet/{chat}"),
                    tag: format!("chat-{chat}"),
                };
                out.push(both(&msg));
            }
        }
        let _ = app.store.set_chat_push_mark(uid, newest);
    }
    // Urgent messages: again every two minutes for twenty minutes, until read.
    let now = crate::store::now();
    for (n, created) in app.store.urgent_unread(uid, now - 1200).unwrap_or_default() {
        {
            let mut sent = urgent_sent().lock().unwrap_or_else(|e| e.into_inner());
            if sent.get(&(uid, n.id)).is_some_and(|at| now - at < 115) || now - created < 100 {
                continue;
            }
            sent.insert((uid, n.id), now);
            sent.retain(|_, at| *at > now - 1800);
        }
        let title = if n.direct || n.name.is_empty() { format!("‼ {}", n.author) } else { format!("‼ {} · {}", n.author, n.name) };
        let msg = |de: bool| Message { title: title.clone(), body: format!("{}: {}", if de { "Dringend" } else { "Urgent" }, n.text.chars().take(200).collect::<String>()), url: format!("/meet/{}", n.chat), tag: format!("chat-{}", n.chat) };
        out.push(both(&msg));
    }
    let due = due_reminders(&app.store, uid, since, until).unwrap_or_else(|e| {
        tracing::warn!("reminders not looked up: {e:#}");
        Vec::new()
    });
    for Reminder { key, title, body, url, .. } in due {
        {
            let mut sent = sent_reminders().lock().unwrap_or_else(|e| e.into_inner());
            if sent.contains_key(&key) {
                continue;
            }
            sent.insert(key, until);
            sent.retain(|_, at| *at > until - 86_400);
        }
        let msg = |de: bool| Message { title: format!("{} {title}", if de { "Erinnerung:" } else { "Reminder:" }), body: body.clone(), url: url.into(), tag: format!("reminder-{}-{}", key.0, key.1) };
        out.push(both(&msg));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

    #[test]
    fn vapid_key_is_kept_and_signs() {
        let dir = std::env::temp_dir().join(format!("ondura-vapid-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("vapid.key");
        let a = Vapid::load_or_create(&path).unwrap();
        let b = Vapid::load_or_create(&path).unwrap();
        assert_eq!(a.public_key(), b.public_key());
        let auth = a.authorization("https://fcm.googleapis.com/fcm/send/abc", "mailto:postmaster@example.com").unwrap();
        let (t, k) = auth.strip_prefix("vapid t=").unwrap().split_once(", k=").unwrap();
        assert_eq!(k, a.public_key());
        let parts: Vec<&str> = t.split('.').collect();
        let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        let key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, URL_SAFE_NO_PAD.decode(k).unwrap());
        key.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &URL_SAFE_NO_PAD.decode(parts[2]).unwrap()).unwrap();
        assert!(a.authorization("http://x/y", "mailto:a@b").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn long_texts_still_arrive() {
        let msg = Message { title: "ü".repeat(5000), body: format!("Zeile 1\nZeile 2 {}", "語".repeat(5000)), url: "/mail".into(), tag: "mail-1".into() };
        let sent = payload(&msg).unwrap();
        assert!(sent.len() < 3000, "{}", sent.len());
        let v: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        assert!(v["title"].as_str().unwrap().ends_with('…') && v["body"].as_str().unwrap().starts_with("Zeile 1 Zeile 2 語"));
        let short = Message { title: "Hallo".into(), body: "x".repeat(400), url: "/mail".into(), tag: "t".into() };
        let v: serde_json::Value = serde_json::from_slice(&payload(&short).unwrap()).unwrap();
        assert_eq!((v["title"].as_str(), v["body"].as_str().map(str::len)), (Some("Hallo"), Some(400)));
    }

    #[test]
    fn messages_decrypt_in_the_browser() {
        // The browser's side: its key pair and auth secret.
        let rng = SystemRandom::new();
        let ua_private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_public = ua_private.compute_public_key().unwrap().as_ref().to_vec();
        let auth = [7u8; 16];
        let sealed = encrypt(b"{\"title\":\"Hallo\"}", &URL_SAFE_NO_PAD.encode(&ua_public), &URL_SAFE_NO_PAD.encode(auth)).unwrap();
        // Header: salt, record size, key id (the server's ephemeral key).
        let salt = &sealed[..16];
        assert_eq!(u32::from_be_bytes(sealed[16..20].try_into().unwrap()), 4096);
        assert_eq!(sealed[20], 65);
        let as_public = &sealed[21..86];
        let secret = agreement::agree_ephemeral(ua_private, &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public), |s| s.to_vec()).unwrap();
        let (cek, nonce) = derive(&secret, &auth, &ua_public, as_public, salt).unwrap();
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let mut record = sealed[86..].to_vec();
        let plain = key.open_in_place(aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(), aead::Aad::empty(), &mut record).unwrap();
        assert_eq!(plain, b"{\"title\":\"Hallo\"}\x02");
        // Broken keys are refused.
        assert!(encrypt(b"x", "AAAA", &URL_SAFE_NO_PAD.encode(auth)).is_err());
    }

    #[test]
    fn subscriptions_are_kept_per_browser() {
        let (app, user) = crate::app::App::test();
        let s = |n: i64| Subscription { endpoint: format!("https://push.example.org/{n}"), p256dh: "k".into(), auth: "a".into(), lang: "de".into() };
        let session = app.store.create_session(user.id, 3600).unwrap();
        app.store.add_push_subscription(user.id, &s(1), &session).unwrap();
        app.store.add_push_subscription(user.id, &s(1), &session).unwrap();
        assert_eq!(app.store.push_subscriptions(user.id).unwrap().len(), 1);
        for n in 2..=25 {
            app.store.add_push_subscription(user.id, &s(n), &session).unwrap();
        }
        assert_eq!(app.store.push_subscriptions(user.id).unwrap().len(), MAX_PER_USER as usize);
        assert_eq!(app.store.push_users().unwrap(), vec![user.id]);
        app.store.remove_push_subscription(user.id, "https://push.example.org/25").unwrap();
        assert_eq!(app.store.push_subscriptions(user.id).unwrap().len(), MAX_PER_USER as usize - 1);
    }

    #[test]
    fn a_browser_signed_out_gets_nothing_more() {
        let (app, user) = crate::app::App::test();
        let store = &app.store;
        let sub = |n: &str| Subscription { endpoint: format!("https://push.example.org/{n}"), p256dh: "k".into(), auth: "a".into(), lang: "de".into() };
        let ends = || store.push_subscriptions(user.id).unwrap().into_iter().map(|s| s.endpoint.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>();
        let sessions: Vec<String> = (0..4).map(|_| store.create_session(user.id, 3600).unwrap()).collect();
        for (n, t) in ["desk", "phone", "laptop", "lost"].iter().zip(&sessions) {
            store.add_push_subscription(user.id, &sub(n), t).unwrap();
        }
        // Signed out there, ended from elsewhere, all others ended.
        store.delete_session(&sessions[1]).unwrap();
        assert_eq!(ends(), ["desk", "laptop", "lost"]);
        assert!(store.end_session(user.id, &crate::store::session_id(&sessions[3])).unwrap());
        assert_eq!(ends(), ["desk", "laptop"]);
        store.end_other_sessions(user.id, &sessions[0]).unwrap();
        assert_eq!(ends(), ["desk"]);
        // A session that merely ran out doesn't stop them; not opening the web
        // app for two months does, and upkeep clears those away.
        store.db().execute("UPDATE sessions SET expires = 5", params![]).unwrap();
        store.prune(60).unwrap();
        assert_eq!(ends(), ["desk"]);
        let age = |days: i64| store.db().execute("UPDATE push_subscriptions SET created = ?1", params![now() - days * 86_400]).unwrap();
        age(61);
        assert!(ends().is_empty() && store.push_users().unwrap().is_empty());
        // Opening it there again brings them back, under the new session.
        let session = store.create_session(user.id, 3600).unwrap();
        store.add_push_subscription(user.id, &sub("desk"), &session).unwrap();
        assert_eq!(ends(), ["desk"]);
        age(61);
        store.prune(60).unwrap();
        let rows = || store.db().query_row("SELECT COUNT(*) FROM push_subscriptions", params![], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(rows(), 0);
        // From before they belonged to a session: they go on, until the first
        // session of the account is ended.
        store.add_push_subscription(user.id, &sub("phone"), &session).unwrap();
        store.db().execute("UPDATE push_subscriptions SET session = '', created = 5", params![]).unwrap();
        store.mark_old_push_subscriptions().unwrap();
        assert_eq!(ends(), ["phone"]);
        store.delete_session(&session).unwrap();
        assert_eq!(rows(), 0);
        // Turning the account off or "sign out everywhere" ends them all.
        let session = store.create_session(user.id, 3600).unwrap();
        store.add_push_subscription(user.id, &sub("desk"), &session).unwrap();
        store.end_other_sessions(user.id, "").unwrap();
        assert_eq!(rows(), 0);
    }

    #[test]
    fn reminders_come_due_once() {
        let (app, user) = crate::app::App::test();
        let cal = app.store.folder_by_role(user.id, "calendar").unwrap().unwrap();
        let start = 1_900_000_000;
        let e = crate::model::Event { uid: "r1".into(), subject: "Zahnarzt".into(), location: "Praxis".into(), start, end: start + 1800, reminder: Some(15), ..Default::default() };
        app.store.insert_pim(user.id, cal.id, crate::model::ItemKind::Event, &serde_json::to_string(&e).unwrap(), Some("r1"), "test").unwrap();
        let fire = start - 15 * 60;
        let due = |since: i64, until: i64| due_reminders(&app.store, user.id, since, until).unwrap().into_iter().map(|r| (r.title, r.body)).collect::<Vec<_>>();
        assert!(due(fire - 60, fire - 1).is_empty());
        let there = due(fire - 30, fire);
        assert_eq!((there.len(), there[0].0.as_str()), (1, "Zahnarzt"));
        assert!(there[0].1.ends_with("· Praxis"));
        assert!(due(fire, fire + 30).is_empty());
        assert_eq!(notice_text("doc_shared", "Anna", "Plan", true), "Anna hat „Plan“ mit dir geteilt");
    }

    /// Reminders are read ahead, and again as soon as something changes.
    #[test]
    fn reminders_follow_every_change() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let folder = |role: &str| s.folder_by_role(user.id, role).unwrap().unwrap().id;
        let now = 1_900_000_000;
        let due = |since: i64| due_reminders(s, user.id, since, since + 30).unwrap().into_iter().map(|r| r.title).collect::<Vec<_>>();
        assert!(due(now).is_empty());
        // A new event, and a task; then the event is put off, then deleted.
        let event = |start: i64| serde_json::to_string(&crate::model::Event { subject: "Termin".into(), start, end: start + 600, reminder: Some(0), ..Default::default() }).unwrap();
        let id = s.insert_pim(user.id, folder("calendar"), crate::model::ItemKind::Event, &event(now + 60), None, "test").unwrap();
        let task = crate::model::Task { subject: "Aufgabe".into(), reminder: Some(now + 50), ..Default::default() };
        s.insert_pim(user.id, folder("tasks"), crate::model::ItemKind::Task, &serde_json::to_string(&task).unwrap(), None, "test").unwrap();
        assert_eq!((due(now), due(now + 30)), (vec![], vec!["Aufgabe".to_string(), "Termin".to_string()]));
        s.update_pim(id, &event(now + 80), "test").unwrap();
        assert_eq!((due(now + 30), due(now + 60)), (vec!["Aufgabe".to_string()], vec!["Termin".to_string()]));
        s.delete_item(id, "test").unwrap();
        assert!(due(now + 60).is_empty());
        // As long as nothing changes nothing is read, up to an hour ahead.
        let away = s.take_away("items");
        assert!(due_reminders(s, user.id, now + 60, now + 90).is_err());
        drop(away);
        assert_eq!(due(now + 30), ["Aufgabe"]);
        assert!(due(now + 2 * AHEAD).is_empty());
    }
}
