//! Apps that sign in through the browser: the Nextcloud clients (Login
//! Flow v2, see `nextcloud.rs`) and the Ondura apps (see `app_login.rs`).
//!
//! The app starts a request and gets two tokens: one for the page it opens
//! in the browser, one to fetch the result with. On the page the person
//! signs in or confirms, and the app then fetches an app password.
//!
//! Nothing is kept of a request nobody has answered (see `tickets`), so
//! strangers can start as many as they like. An answer stays in memory until
//! the app has fetched it, and the app password is only made then: none is
//! ever written down readable, and a request whose app never comes back
//! leaves none behind.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use anyhow::Result;

use crate::store::{Store, now};
use crate::tickets;

/// How long the page can be used, in seconds.
const OPEN_FOR: i64 = 20 * 60;
/// How long the app can fetch the result, counted from the answer.
const KEPT_FOR: i64 = 40 * 60;
const PURPOSE: &str = "app sign-in";
const RESULT: &str = "app sign-in result";

/// What an app gets when its request is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// A new app password with this name.
    New(String),
    /// The same as sixteen letters (like those made in the settings).
    NewShort(String),
    /// The app password the person signed in with: the app keeps using that
    /// one. An app password doesn't make further ones.
    Given(String),
}

impl Grant {
    /// The app password for the account, made now if it is to be a new one.
    pub fn redeem(self, store: &Store, user: i64) -> Result<String> {
        match self {
            Grant::New(name) => store.create_app_password(user, &name),
            Grant::NewShort(name) => Ok(store.create_mail_app_password(user, &name)?.replace(' ', "")),
            Grant::Given(password) => Ok(password),
        }
    }
}

struct Answer {
    /// Whose account and what the app gets; `None` once it was fetched.
    result: Option<(i64, Grant)>,
    until: i64,
}

/// Requests that were answered: page token → answer.
static ANSWERS: Mutex<Option<HashMap<String, Answer>>> = Mutex::new(None);

fn answers<T>(f: impl FnOnce(&mut HashMap<String, Answer>) -> T) -> T {
    let mut g = ANSWERS.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    let at = now();
    map.retain(|_, a| a.until > at);
    f(map)
}

/// A new request from an app at `ip`: the token of the page and the one the
/// app fetches the result with.
pub fn start(ip: IpAddr) -> (String, String) {
    let page = tickets::issue(PURPOSE, OPEN_FOR, &ip.to_canonical().to_string());
    let poll = format!("{page}.{}", tickets::secret(RESULT, &page));
    (page, poll)
}

/// Where a request that still waits for an answer was started.
pub fn waiting(page: &str) -> Option<IpAddr> {
    let ip = tickets::open(PURPOSE, page)?.parse().ok()?;
    answers(|a| !a.contains_key(page)).then_some(ip)
}

/// The person allowed the request: `false` when it no longer waits.
/// `None` closes it (the app got its password another way).
pub fn answer(page: &str, result: Option<(i64, Grant)>) -> bool {
    if tickets::open(PURPOSE, page).is_none() {
        return false;
    }
    answers(|a| {
        if a.contains_key(page) {
            return false;
        }
        a.insert(page.to_string(), Answer { result, until: now() + KEPT_FOR });
        true
    })
}

/// The app asks for its result: `(login name, app password)`, once, as soon
/// as the request was allowed.
pub fn fetch(store: &Store, poll: &str) -> Result<Option<(String, String)>> {
    let Some((page, secret)) = poll.rsplit_once('.') else { return Ok(None) };
    if !tickets::is_secret(RESULT, page, secret) {
        return Ok(None);
    }
    let Some((id, grant)) = answers(|a| a.get_mut(page).and_then(|a| a.result.take())) else { return Ok(None) };
    let Some(user) = store.user(id)?.filter(|u| u.enabled) else { return Ok(None) };
    Ok(Some((user.email, grant.redeem(store, id)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 9));

    #[test]
    fn a_request_is_answered_and_fetched_once() {
        let (s, u) = crate::store::test_store();
        let (page, poll) = start(IP);
        assert_eq!(waiting(&page), Some(IP));
        assert!(fetch(&s, &poll).unwrap().is_none(), "not allowed yet");
        assert!(answer(&page, Some((u.id, Grant::New("Nextcloud client".into())))));
        assert_eq!(waiting(&page), None);
        assert!(s.app_passwords(u.id).unwrap().is_empty(), "made when it is fetched");
        // The page's token doesn't fetch the result, nor does a made-up one.
        assert!(fetch(&s, &page).unwrap().is_none());
        assert!(fetch(&s, &format!("{page}.{}", crate::tickets::secret("other", &page))).unwrap().is_none());
        let (name, password) = fetch(&s, &poll).unwrap().unwrap();
        assert_eq!(name, u.email);
        assert_eq!(s.app_password_user(&password).unwrap(), Some(u.id));
        assert!(fetch(&s, &poll).unwrap().is_none(), "once");
        assert!(!answer(&page, Some((u.id, Grant::New("again".into())))), "answered already");
        assert_eq!(s.app_passwords(u.id).unwrap().len(), 1);
    }

    #[test]
    fn closed_and_made_up_requests_give_nothing() {
        let (s, u) = crate::store::test_store();
        let (page, poll) = start(IP);
        assert!(answer(&page, None));
        assert_eq!(waiting(&page), None);
        assert!(fetch(&s, &poll).unwrap().is_none());
        assert_eq!(waiting("nope"), None);
        assert!(!answer("nope", Some((u.id, Grant::New("x".into())))));
        assert!(fetch(&s, "nope").unwrap().is_none() && fetch(&s, "").unwrap().is_none() && fetch(&s, ".").unwrap().is_none());
        // An account switched off in between gets nothing.
        let (page, poll) = start(IP);
        assert!(answer(&page, Some((u.id, Grant::NewShort("Ondura".into())))));
        s.update_user(u.id, None, None, None, Some(false)).unwrap();
        assert!(fetch(&s, &poll).unwrap().is_none());
        assert!(s.app_passwords(u.id).unwrap().is_empty());
    }
}
