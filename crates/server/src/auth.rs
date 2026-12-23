//! Password hashing and login checks.
//!
//! ActiveSync and EWS clients send credentials with every request, so
//! successful logins are cached for a few minutes (keyed by a salted hash of
//! the password) to avoid running Argon2 on each request. Failed logins are
//! rate limited per account (however its name was typed) and client address.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::store::{Store, User};

const CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_FAILURES: u32 = 10;
/// Global cap on failures from one IP across all accounts, to blunt password
/// spraying (many accounts, few guesses each) from a single source.
const MAX_IP_FAILURES: u32 = 50;
const FAILURE_WINDOW: Duration = Duration::from_secs(900);

/// Password hashing at once. Argon2 takes 19 MiB and both a processor's
/// time for each password, and every sign-in attempt runs it, also for a
/// name that doesn't exist: without a limit, sign-ins from many addresses
/// at once (each address is limited, their number is not) could take
/// gigabytes. More than the processors can work on at once gains nothing
/// anyway, so the rest wait their turn.
struct Hashing;

static HASHING: (std::sync::Mutex<usize>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

impl Hashing {
    fn turn() -> Hashing {
        let most = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 16);
        let mut busy = HASHING.0.lock().unwrap_or_else(|e| e.into_inner());
        while *busy >= most {
            busy = HASHING.1.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy += 1;
        Hashing
    }
}

impl Drop for Hashing {
    fn drop(&mut self) {
        *HASHING.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        HASHING.1.notify_one();
    }
}

pub fn hash_password(password: &str) -> Result<String> {
    if password.is_empty() {
        return Err(anyhow!("password must not be empty"));
    }
    let _turn = Hashing::turn();
    let hash = Argon2::default().hash_password(password.as_bytes()).map_err(|e| anyhow!("password hashing failed: {e}"))?;
    Ok(hash.to_string())
}

pub fn verify_hash(password: &str, hash: &str) -> bool {
    let _turn = Hashing::turn();
    Argon2::default().verify_password(password.as_bytes(), hash).is_ok()
}

struct State {
    secret: [u8; 32],
    /// user id → (password digest, expires)
    cache: HashMap<i64, (Vec<u8>, Instant)>,
    /// (account or name, ip) → (failures, first failure)
    failures: HashMap<LockKey, (u32, Instant)>,
    /// ip → (failures across all accounts, first failure)
    ip_failures: HashMap<IpAddr, (u32, Instant)>,
    /// Checks from an address still running, counted like failures until
    /// they end, so a burst of parallel guesses can't slip past the limit.
    ip_pending: HashMap<IpAddr, u32>,
}

/// One password check from an address in progress (see `State::ip_pending`).
struct Pending(IpAddr);

impl Drop for Pending {
    fn drop(&mut self) {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = st.ip_pending.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                st.ip_pending.remove(&self.0);
            }
        }
    }
}

/// Whose failures are counted, and the address they come from.
type LockKey = (LockName, Option<IpAddr>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LockName {
    /// An account: all the names that lead to it (its addresses, the bare
    /// local part, `DOMAIN\name`) share one count, else each spelling would
    /// give another ten guesses.
    Account(i64),
    /// A name without an account.
    Unknown(String),
    /// The person signed in, asked for the password again.
    Own(i64),
}

/// What failed sign-ins under the name `login` count for.
fn lock_name(user: Option<&User>, login: &str) -> LockName {
    match user {
        Some(u) => LockName::Account(u.id),
        // Cut to what an address can have, so made-up names take no memory.
        None => LockName::Unknown(login.trim().chars().take(320).collect::<String>().to_ascii_lowercase()),
    }
}

/// The address failed sign-ins are counted for. One subscriber line has a
/// whole IPv6 /64 (or more) to send from, so guesses from any of its
/// addresses count together; an IPv4-mapped address counts as IPv4.
pub fn limit_address(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(m) => IpAddr::V4(m),
            None => {
                let s = v.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

/// Checks of one name from one address run one after the other: each sees
/// the failures of the one before, and after a right password the others
/// find it cached instead of checking it again.
fn key_lock(key: &LockKey) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<LockKey, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut m = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = m.get(key).and_then(Weak::upgrade) {
        return l;
    }
    m.retain(|_, w| w.strong_count() > 0);
    let l = Arc::new(Mutex::new(()));
    m.insert(key.clone(), Arc::downgrade(&l));
    l
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        let mut secret = [0u8; 32];
        rand::fill(&mut secret);
        Mutex::new(State { secret, cache: HashMap::new(), failures: HashMap::new(), ip_failures: HashMap::new(), ip_pending: HashMap::new() })
    })
}

/// What the cache keeps of a password that was right. The stored hash is
/// part of it: a check that began before the password was changed and ends
/// after it must not let the old password in again.
fn digest(secret: &[u8], password: &str, stored: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(secret);
    h.update(Sha256::digest(stored.as_bytes()));
    h.update(password.as_bytes());
    h.finalize().to_vec()
}

/// Drop cached logins of a user (password change, disabled account).
pub fn forget(user_id: i64) {
    state().lock().unwrap_or_else(|e| e.into_inner()).cache.remove(&user_id);
}

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("invalid user name or password")]
    Invalid,
    #[error("too many failed logins, try again later")]
    Locked,
    #[error("account disabled")]
    Disabled,
    #[error("sign-in from this network is not allowed for this account")]
    Network,
    /// The password is right, but apps sign in with app passwords only
    /// (two-step sign-in required, or chosen by the account).
    #[error("this account signs in to apps with app passwords only")]
    AppPasswordNeeded,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl LoginError {
    /// What to say when it may work later, with the same password. The mail
    /// protocols have an answer of their own for that: told that the password
    /// is wrong, an app would ask for a new one.
    pub fn later(&self) -> Option<&'static str> {
        match self {
            LoginError::Locked => Some("Too many failed sign-ins, try again later"),
            LoginError::Internal(_) => Some("The sign-in can't be checked right now, try again later"),
            _ => None,
        }
    }
}

/// Check a login (address, alias or unique local part) and password.
pub fn login(store: &Store, login: &str, password: &str, ip: Option<IpAddr>) -> std::result::Result<User, LoginError> {
    let counted = ip.map(limit_address);
    let key = (lock_name(store.user_for_login(login)?.as_ref(), login), counted);
    let lock = key_lock(&key);
    let _turn = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _pending = {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        st.failures.retain(|_, (_, first)| first.elapsed() < FAILURE_WINDOW);
        st.ip_failures.retain(|_, (_, first)| first.elapsed() < FAILURE_WINDOW);
        if st.failures.get(&key).is_some_and(|(n, _)| *n >= MAX_FAILURES) {
            return Err(LoginError::Locked);
        }
        match counted.filter(|i| !shared_address(*i)) {
            Some(ip) => {
                if st.ip_failures.get(&ip).map_or(0, |(n, _)| *n) + st.ip_pending.get(&ip).copied().unwrap_or(0) >= MAX_IP_FAILURES {
                    return Err(LoginError::Locked);
                }
                *st.ip_pending.entry(ip).or_insert(0) += 1;
                Some(Pending(ip))
            }
            None => None,
        }
    };
    let user = store.user_for_login(login)?;
    let Some(user) = user else {
        // Same cost as a real check, so user names cannot be probed by timing.
        let _ = verify_hash(password, "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$Hl4SJ1t3H6Lw3cY5u9iV7w1J3oQ2mXgWl1M9cYV7a8s");
        fail(key, login);
        return Err(LoginError::Invalid);
    };
    if !user.enabled {
        return Err(LoginError::Disabled);
    }
    if user.kind != "user" {
        // Shared and room mailboxes are opened with delegate rights only.
        fail(key, login);
        return Err(LoginError::Invalid);
    }
    if !crate::signin::allowed_from(store, user.id, ip)? {
        return Err(LoginError::Network);
    }
    {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        let d = digest(&st.secret, password, &user.password);
        if let Some((cached, expires)) = st.cache.get(&user.id)
            && *cached == d
            && *expires > Instant::now()
        {
            return Ok(user);
        }
    }
    if right_password(store, &user, password)? {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        let d = digest(&st.secret, password, &user.password);
        st.cache.insert(user.id, (d, Instant::now() + CACHE_TTL));
        st.failures.remove(&key);
        // The failures from the address stay: signing in to an account of
        // one's own must not reset the count of guesses at others.
        Ok(user)
    } else {
        fail(key, login);
        Err(LoginError::Invalid)
    }
}

/// Whether this is the account's password. Accounts synced from LDAP / AD
/// have it checked there; an error when the directory can't be asked.
fn right_password(store: &Store, user: &User, password: &str) -> Result<bool> {
    Ok(crate::dirsync::check_password(store, user.id, password)?.unwrap_or_else(|| verify_hash(password, &user.password)))
}

/// Check the account password of someone already signed in (changing the
/// password, two-step sign-in, passkeys). Wrong ones count like failed
/// sign-ins, so a taken-over session can't be used to guess it.
pub fn check_own_password(store: &Store, user: &User, password: &str) -> std::result::Result<bool, LoginError> {
    let key = (LockName::Own(user.id), None);
    let lock = key_lock(&key);
    let _turn = lock.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        st.failures.retain(|_, (_, first)| first.elapsed() < FAILURE_WINDOW);
        if st.failures.get(&key).is_some_and(|(n, _)| *n >= MAX_FAILURES) {
            return Err(LoginError::Locked);
        }
    }
    if right_password(store, user, password)? {
        state().lock().unwrap_or_else(|e| e.into_inner()).failures.remove(&key);
        Ok(true)
    } else {
        fail(key, &user.email);
        Ok(false)
    }
}

/// Bring an app password to its stored form: they are shown in groups
/// (`abcd efgh ijkl mnop`), and apps may keep the spaces or dashes.
pub fn normalize_app_password(p: &str) -> String {
    p.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_ascii_lowercase()
}

/// Sign-in for the Ondura client API (`/api/v1`). It reaches everything the
/// web app does, account security included, so an account with two-step
/// sign-in gets in there with an app password only (the client then signs in
/// through the browser), not with the account password alone.
pub fn login_client(store: &Store, login_name: &str, password: &str, ip: Option<IpAddr>) -> std::result::Result<User, LoginError> {
    let user = login_app(store, login_name, password, ip)?;
    if store.totp_enabled(user.id)? {
        let pw = normalize_app_password(password);
        let own = pw.len() >= 16 && store.app_password_user(&pw)? == Some(user.id);
        if !own {
            return Err(LoginError::AppPasswordNeeded);
        }
    }
    Ok(user)
}

/// Sign-in for mail and sync apps (IMAP, POP3, SMTP, ActiveSync, EWS, the
/// Nextcloud and Ondura clients): an app password of the account, or the
/// account password unless the account allows only app passwords there
/// ([`Store::apps_need_app_password`]).
/// Browser sign-ins use [`login`] (and a second step where it is turned on).
pub fn login_app(store: &Store, login_name: &str, password: &str, ip: Option<IpAddr>) -> std::result::Result<User, LoginError> {
    let user = store.user_for_login(login_name)?;
    let key = (lock_name(user.as_ref(), login_name), ip.map(limit_address));
    if let Some(u) = &user
        && !crate::signin::allowed_from(store, u.id, ip)?
    {
        return Err(LoginError::Network);
    }
    // A valid app password signs in even while failed guesses have locked
    // this name or address: app passwords are random and long, so the lock
    // (which slows guessing of account passwords) has nothing to protect
    // there. Behind NAT or a tunnel every client shares one address, and
    // strangers guessing a public address must not stop the owner's apps.
    let app_pw = normalize_app_password(password);
    // The app password names its account. The name given with it only has
    // to agree when it still names an account: an app signed in under an
    // address that was since renamed or removed (a new primary address)
    // keeps working until it learns the new one.
    let app_owner = if app_pw.len() >= 16 { store.app_password_user(&app_pw)? } else { None };
    let app_user = match (&user, app_owner) {
        (Some(u), Some(owner)) if u.id == owner => Some(u.clone()),
        (None, Some(owner)) => store.user(owner)?,
        _ => None,
    };
    if let Some(u) = app_user {
        if !crate::signin::allowed_from(store, u.id, ip)? {
            return Err(LoginError::Network);
        }
        if !u.enabled {
            return Err(LoginError::Disabled);
        }
        if u.kind == "user" {
            store.touch_app_password(&app_pw);
            return Ok(u);
        }
    }
    {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        if st.failures.get(&key).is_some_and(|(n, first)| *n >= MAX_FAILURES && first.elapsed() < FAILURE_WINDOW) {
            return Err(LoginError::Locked);
        }
    }
    // Accounts with two-step sign-in (turned on or required) use app
    // passwords in apps: an app cannot be asked for the second step.
    let app_password_only = match &user {
        Some(u) => store.apps_need_app_password(u.id)?,
        None => false,
    };
    if app_password_only {
        // Only who knows the password learns why (the Ondura client then
        // signs in through the browser); a wrong one counts as a failure.
        return match login(store, login_name, password, ip) {
            Ok(_) => Err(LoginError::AppPasswordNeeded),
            Err(e) => Err(e),
        };
    }
    login(store, login_name, password, ip)
}

/// [`login_app`] for a connection that stays open.
pub fn login_connection(store: &Store, login_name: &str, password: &str, ip: Option<IpAddr>) -> std::result::Result<(User, Standing), LoginError> {
    let user = login_app(store, login_name, password, ip)?;
    let standing = Standing::of_password(store, &user, password, ip)?;
    Ok((user, standing))
}

/// What the sign-in of a connection that stays open rests on (IMAP, POP3,
/// SMTP, the clients' push socket), to look at again from time to time. A
/// connection must not outlive what opened it: a changed password, a revoked
/// app password, an ended session or an account turned off closes it.
#[derive(Debug, Clone)]
pub struct Standing {
    user: i64,
    ip: Option<IpAddr>,
    by: By,
}

#[derive(Debug, Clone)]
enum By {
    /// The account password, as the hash stored for it.
    Password(String),
    /// An app password, in its stored form.
    App(String),
    /// A session of the web app.
    Session(String),
}

impl Standing {
    /// How often an open connection asks whether its sign-in still stands.
    pub const RECHECK: Duration = if cfg!(test) { Duration::from_millis(1) } else { Duration::from_secs(30) };

    /// Of `user`, who just signed in with `password` (their own or an app
    /// password).
    pub fn of_password(store: &Store, user: &User, password: &str, ip: Option<IpAddr>) -> Result<Standing> {
        let app = normalize_app_password(password);
        let is_app = app.len() >= 16 && store.app_password_user(&app)? == Some(user.id);
        Ok(Standing { user: user.id, ip, by: if is_app { By::App(app) } else { By::Password(user.password.clone()) } })
    }

    /// Of `user`, signed in to the web app with the session `token`.
    pub fn of_session(user: &User, token: String, ip: Option<IpAddr>) -> Standing {
        Standing { user: user.id, ip, by: By::Session(token) }
    }

    /// The account as it is now, if the sign-in still stands. An error when
    /// that can't be told: nobody is signed out because of it, but nothing
    /// new begins either.
    pub fn user(&self, store: &Store) -> Result<Option<User>> {
        let Some(user) = store.user(self.user)?.filter(|u| u.enabled && u.kind == "user") else { return Ok(None) };
        let stands = match &self.by {
            By::Password(hash) => *hash == user.password && !store.apps_need_app_password(user.id)?,
            By::App(pw) => store.app_password_user(pw)? == Some(user.id),
            By::Session(token) => store.web_session_user(token)?.is_some_and(|u| u.id == user.id),
        };
        Ok((stands && crate::signin::allowed_from(store, user.id, self.ip)?).then_some(user))
    }

    /// The same for the mail protocols, which take a mailbox too.
    pub fn mailbox_user(&self, store: &Store) -> Result<Option<User>> {
        Ok(self.user(store)?.filter(|u| u.mailbox))
    }
}

/// A private, loopback or carrier-grade NAT address: many people can reach
/// the server from it at once (a router, a NAT or tunnel in front of the
/// server, a proxy), so a limit on all sign-ins from it would lock out
/// everyone behind it. The limit per name still applies.
pub fn shared_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || (v.octets()[0] == 100 && (v.octets()[1] & 0xc0) == 64),
        IpAddr::V6(v) => {
            v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80 || v.to_ipv4_mapped().is_some_and(|m| shared_address(IpAddr::V4(m)))
        }
    }
}

/// Count a failure; `login` is the name as it was typed, for the log.
fn fail(key: LockKey, login: &str) {
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    let ip = key.1;
    let n = {
        let e = st.failures.entry(key).or_insert((0, Instant::now()));
        e.0 += 1;
        e.0
    };
    // Say once when a lock starts, so an administrator can see who is locked
    // and from where (all clients showing one private address means a NAT or
    // tunnel in front hides their real addresses).
    if n == MAX_FAILURES {
        tracing::warn!("sign-in for {login} from {} locked for {} minutes after {n} failed attempts", ip.map(|i| i.to_string()).unwrap_or_else(|| "-".into()), FAILURE_WINDOW.as_secs() / 60);
    }
    if let Some(ip) = ip.filter(|i| !shared_address(*i)) {
        let e = st.ip_failures.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        if e.0 == MAX_IP_FAILURES {
            tracing::warn!("sign-ins from {ip} locked for {} minutes after {MAX_IP_FAILURES} failed attempts on any account", FAILURE_WINDOW.as_secs() / 60);
        }
    }
}

/// Parse an HTTP `Authorization: Basic …` header into (login, password).
pub fn parse_basic(header: &str) -> Option<(String, String)> {
    let b64 = header.trim().strip_prefix("Basic ").or_else(|| header.trim().strip_prefix("basic "))?;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    let s = String::from_utf8(raw).ok()?;
    let (user, pass) = s.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

/// Random password for new mailboxes created without one.
pub fn random_password() -> String {
    const CHARS: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    // Bytes at or above the largest multiple of the alphabet's size are
    // drawn again, so every character is equally likely.
    let limit = (256 / CHARS.len() * CHARS.len()) as u8;
    let mut out = String::with_capacity(16);
    while out.len() < 16 {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes);
        out.extend(bytes.iter().filter(|b| **b < limit).map(|b| CHARS[*b as usize % CHARS.len()] as char).take(16 - out.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_guesses_stop_at_the_limit() {
        let (s, _) = crate::store::test_store();
        let s = std::sync::Arc::new(s);
        let ip: IpAddr = "203.0.113.200".parse().unwrap();
        let checked = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|sc| {
            for i in 0..40 {
                let (s, checked) = (s.clone(), &checked);
                sc.spawn(move || {
                    if matches!(login(&s, "niklas@example.com", &format!("wrong{i}"), Some(ip)), Err(LoginError::Invalid)) {
                        checked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(checked.into_inner(), MAX_FAILURES);
    }

    #[test]
    fn a_sign_in_stands_as_long_as_what_it_rests_on() {
        let (s, u) = crate::store::test_store();
        let of = |pw: &str| Standing::of_password(&s, &s.user(u.id).unwrap().unwrap(), pw, None).unwrap();
        let by_password = of("secret");
        let app_pw = s.create_mail_app_password(u.id, "Phone").unwrap();
        let by_app = of(&app_pw);
        let token = s.create_session(u.id, 3600).unwrap();
        let by_session = Standing::of_session(&u, token.clone(), None);
        assert!([&by_password, &by_app, &by_session].iter().all(|x| x.mailbox_user(&s).unwrap().is_some()));

        // Another password: what was opened with the old one ends.
        s.set_password(u.id, "neu-und-lang").unwrap();
        assert!(by_password.user(&s).unwrap().is_none());
        assert!(by_app.user(&s).unwrap().is_some() && by_session.user(&s).unwrap().is_some());
        // So does an app password taken back, and a session ended.
        let id = s.app_passwords(u.id).unwrap()[0].0.clone();
        assert!(s.delete_app_password(u.id, &id).unwrap());
        assert!(by_app.user(&s).unwrap().is_none());
        s.delete_session(&token).unwrap();
        assert!(by_session.user(&s).unwrap().is_none());

        // An account whose apps have to use app passwords from now on.
        let by_password = of("neu-und-lang");
        assert!(by_password.user(&s).unwrap().is_some());
        let mut set = s.settings(u.id).unwrap();
        set.app_passwords_only = true;
        s.set_settings(u.id, &set).unwrap();
        assert!(by_password.user(&s).unwrap().is_none());
        set.app_passwords_only = false;
        s.set_settings(u.id, &set).unwrap();

        // No mailbox any more: the mail protocols end, the rest doesn't.
        s.set_mailbox(u.id, false).unwrap();
        assert!(by_password.mailbox_user(&s).unwrap().is_none() && by_password.user(&s).unwrap().is_some());
        // Turned off, everything ends, and turning it on again brings no session back.
        let token = s.create_session(u.id, 3600).unwrap();
        s.update_user(u.id, None, None, None, Some(false)).unwrap();
        assert!(by_password.user(&s).unwrap().is_none());
        s.update_user(u.id, None, None, None, Some(true)).unwrap();
        assert!(s.session_user(&token).unwrap().is_none());
    }

    #[test]
    fn every_spelling_of_a_name_shares_one_limit() {
        let (s, u) = crate::store::test_store();
        s.add_alias("chef@example.com", u.id).unwrap();
        // A tunnel's address: only the limit per account applies there.
        let ip: IpAddr = "10.77.0.1".parse().unwrap();
        let names = ["niklas@example.com", "niklas", "NIKLAS@example.com ", "x\\niklas@example.com", "a\\b\\niklas", "<niklas@example.com>", "chef@example.com", "chef@example.com\t"];
        let checked = (0..40).filter(|i| matches!(login(&s, names[i % names.len()], &format!("wrong{i}"), Some(ip)), Err(LoginError::Invalid))).count();
        assert_eq!(checked, MAX_FAILURES as usize);
        for n in names {
            assert!(matches!(login(&s, n, "secret", Some(ip)), Err(LoginError::Locked)), "{n}");
            assert!(matches!(login_app(&s, n, "secret", Some(ip)), Err(LoginError::Locked)), "{n}");
        }
        // Addresses that only take mail for the account sign in nowhere, so
        // guesses at them don't lock their owner out either.
        s.add_alias("@example.com", u.id).unwrap();
        let ip: IpAddr = "10.77.0.2".parse().unwrap();
        for i in 0..MAX_FAILURES + 5 {
            assert!(matches!(login(&s, &format!("info{i}@example.com"), "secret", Some(ip)), Err(LoginError::Invalid)));
            assert!(matches!(login(&s, &format!("niklas+{i}@example.com"), "secret", Some(ip)), Err(LoginError::Invalid)));
        }
        assert!(login(&s, "niklas@example.com", "secret", Some(ip)).is_ok());
    }

    #[test]
    fn a_changed_password_ends_what_the_cache_knows() {
        let (s, u) = crate::store::test_store();
        let secret = [7u8; 32];
        let before = s.user(u.id).unwrap().unwrap().password;
        s.set_password(u.id, "neu-und-lang").unwrap();
        let after = s.user(u.id).unwrap().unwrap().password;
        // A check that began before the change ends with the old hash.
        assert_ne!(digest(&secret, "secret", &before), digest(&secret, "secret", &after));
        assert_eq!(digest(&secret, "secret", &before), digest(&secret, "secret", &before));
    }

    #[test]
    fn one_limit_for_an_ipv6_network() {
        let (s, _) = crate::store::test_store();
        // Guesses at one name from many addresses of one /64 ...
        for i in 0..MAX_FAILURES {
            let ip: IpAddr = format!("2a01:4f8:aa:bb::{:x}", i + 1).parse().unwrap();
            assert!(matches!(login(&s, "niklas@example.com", "wrong", Some(ip)), Err(LoginError::Invalid)));
        }
        // ... lock the name for all of it, not for the next /64.
        assert!(matches!(login(&s, "niklas@example.com", "wrong", Some("2a01:4f8:aa:bb:1:2:3:4".parse().unwrap())), Err(LoginError::Locked)));
        assert!(matches!(login(&s, "niklas@example.com", "wrong", Some("2a01:4f8:aa:bc::1".parse().unwrap())), Err(LoginError::Invalid)));
        assert_eq!(limit_address("::ffff:203.0.113.5".parse().unwrap()), "203.0.113.5".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn random_passwords_use_the_alphabet() {
        for _ in 0..200 {
            let p = random_password();
            assert_eq!(p.len(), 16);
            assert!(p.chars().all(|c| c.is_ascii_alphanumeric() && !"lIO01".contains(c)), "{p}");
        }
    }

    #[test]
    fn login_flow() {
        let (s, u) = crate::store::test_store();
        assert_eq!(login(&s, "niklas@example.com", "secret", None).unwrap().id, u.id);
        // Cached path.
        assert_eq!(login(&s, "NIKLAS@example.com", "secret", None).unwrap().id, u.id);
        assert!(matches!(login(&s, "niklas@example.com", "wrong", None), Err(LoginError::Invalid)));
        s.set_password(u.id, "neu").unwrap();
        assert!(login(&s, "niklas@example.com", "secret", None).is_err());
        assert!(login(&s, "niklas", "neu", None).is_ok());
        assert_eq!(parse_basic("Basic bmlrbGFzOnNlY3JldA==").unwrap(), ("niklas".into(), "secret".into()));
    }

    #[test]
    fn old_primary_address_still_signs_in() {
        let (s, u) = crate::store::test_store();
        let app = s.create_app_password(u.id, "Ondura Drive").unwrap();
        s.add_alias("niklas.linz@example.com", u.id).unwrap();
        s.set_primary_address(u.id, "niklas.linz@example.com").unwrap();
        for who in ["niklas@example.com", "niklas.linz@example.com"] {
            assert_eq!(login_app(&s, who, "secret", None).unwrap().id, u.id, "{who} password");
            assert_eq!(login_app(&s, who, &app, None).unwrap().id, u.id, "{who} app");
        }
        // The old address removed: the app password still signs in; the
        // account password needs a current address.
        s.remove_alias("niklas@example.com").unwrap();
        assert_eq!(login_app(&s, "niklas@example.com", &app, None).unwrap().id, u.id);
        assert!(login_app(&s, "niklas@example.com", "secret", None).is_err());
        // Never under another account's name.
        let other = s.create_user("other@example.com", "Other", "pw", "user").unwrap();
        assert!(login_app(&s, &other.email, &app, None).is_err());
    }

    #[test]
    fn no_address_wide_limit_behind_a_nat() {
        let (s, _u) = crate::store::test_store();
        let gw: IpAddr = "10.99.0.1".parse().unwrap();
        // Guesses on many names from the gateway's address...
        for i in 0..MAX_IP_FAILURES + 5 {
            let _ = login_app(&s, &format!("bot{i}@example.com"), "x", Some(gw));
        }
        // ...don't lock out the people behind it.
        assert!(login_app(&s, "niklas@example.com", "secret", Some(gw)).is_ok());
        assert!(shared_address("100.64.1.2".parse().unwrap()) && shared_address("fd00::1".parse().unwrap()));
        assert!(!shared_address("178.105.24.89".parse().unwrap()));
    }

    #[test]
    fn app_passwords_sign_in_while_locked() {
        let (s, u) = crate::store::test_store();
        let ip: IpAddr = "10.30.0.1".parse().unwrap();
        let app = s.create_app_password(u.id, "Ondura Drive").unwrap();
        for _ in 0..MAX_FAILURES {
            let _ = login_app(&s, "niklas@example.com", "wrong", Some(ip));
        }
        assert!(matches!(login_app(&s, "niklas@example.com", "secret", Some(ip)), Err(LoginError::Locked)));
        assert_eq!(login_app(&s, "niklas@example.com", &app, Some(ip)).unwrap().id, u.id);
        // A wrong app-password-shaped guess is still refused as locked.
        assert!(matches!(login_app(&s, "niklas@example.com", "abcdefghijklmnopqrst", Some(ip)), Err(LoginError::Locked)));
    }

    #[test]
    fn global_ip_cap_blunts_spraying() {
        let (s, _u) = crate::store::test_store();
        let ip: IpAddr = "198.51.100.7".parse().unwrap();
        // Fail against many distinct (non-existent) accounts from one IP; each
        // stays under the per-account cap but trips the global per-IP cap.
        for n in 0..MAX_IP_FAILURES {
            let who = format!("ghost{n}@example.com");
            assert!(matches!(login(&s, &who, "x", Some(ip)), Err(LoginError::Invalid)));
        }
        // The next attempt from this IP is locked even for a fresh account.
        assert!(matches!(login(&s, "another@example.com", "x", Some(ip)), Err(LoginError::Locked)));
        // A different IP is unaffected.
        let ip2: IpAddr = "203.0.113.9".parse().unwrap();
        assert!(matches!(login(&s, "another@example.com", "x", Some(ip2)), Err(LoginError::Invalid)));
    }
}
