//! Sign-ins under way that the server doesn't have to remember.
//!
//! Some sign-ins begin with a request anyone may make: the challenge for a
//! passkey, the way to a single sign-on provider, an app that wants to sign
//! in through the browser. What comes back later has to belong to a start at
//! this server that isn't long ago. A ticket says so by itself: random
//! bytes, the time it ends, a note, and a keyed hash over all of it and what
//! it is for. Nothing is kept for one, so a flood of starts neither fills
//! the memory nor pushes out the sign-ins of others.
//!
//! The key is made when the server starts: tickets from before it are no
//! longer good, and the person starts the sign-in again.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use ring::hmac;

use crate::store::now;

const MAC: usize = 32;
const RANDOM: usize = 16;
/// Longer than any ticket that is issued.
const MAX_LEN: usize = 512;

fn key() -> &'static hmac::Key {
    static KEY: OnceLock<hmac::Key> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut b = [0u8; 32];
        rand::fill(&mut b);
        hmac::Key::new(hmac::HMAC_SHA256, &b)
    })
}

/// What is hashed: a mark for the use of the key, `purpose` with its length
/// (so it can't run into what follows), and `data`.
fn message(mark: u8, purpose: &str, data: &[u8]) -> Vec<u8> {
    let mut m = vec![mark];
    m.extend_from_slice(&(purpose.len() as u64).to_be_bytes());
    m.extend_from_slice(purpose.as_bytes());
    m.extend_from_slice(data);
    m
}

/// A new ticket for `purpose`, good for `seconds`. `note` travels with it
/// and comes back from [`open`]; whoever holds the ticket can read it.
pub fn issue(purpose: &str, seconds: i64, note: &str) -> String {
    let mut body = vec![0u8; RANDOM];
    rand::fill(&mut body[..]);
    body.extend_from_slice(&(now() + seconds).to_be_bytes());
    body.extend_from_slice(note.as_bytes());
    let mut all = hmac::sign(key(), &message(0, purpose, &body)).as_ref().to_vec();
    all.extend_from_slice(&body);
    B64URL.encode(all)
}

/// The end and the note of a ticket issued for `purpose`, however old.
fn read(purpose: &str, ticket: &str) -> Option<(i64, String)> {
    if ticket.len() > MAX_LEN {
        return None;
    }
    let all = B64URL.decode(ticket).ok()?;
    let (mac, body) = all.split_at_checked(MAC)?;
    hmac::verify(key(), &message(0, purpose, body), mac).ok()?;
    let until = i64::from_be_bytes(body.get(RANDOM..RANDOM + 8)?.try_into().ok()?);
    Some((until, String::from_utf8_lossy(&body[RANDOM + 8..]).into_owned()))
}

/// The note of a ticket that was issued for `purpose` and is still good.
pub fn open(purpose: &str, ticket: &str) -> Option<String> {
    read(purpose, ticket).filter(|(until, _)| *until > now()).map(|(_, note)| note)
}

/// Uses a ticket up: `false` when it isn't good (any more) or was used
/// before. Called once everything else about the answer is checked, so only
/// good answers are remembered and nobody can fill the list with others.
pub fn spend(purpose: &str, ticket: &str) -> bool {
    static SPENT: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);
    let at = now();
    let Some((until, _)) = read(purpose, ticket).filter(|(until, _)| *until > at) else { return false };
    let mut g = SPENT.lock().unwrap_or_else(|e| e.into_inner());
    let spent = g.get_or_insert_with(HashMap::new);
    spent.retain(|_, until| *until > at);
    spent.insert(ticket.to_string(), until).is_none()
}

/// A value that belongs to a ticket and that only this server can work out;
/// `what` tells several of them apart.
pub fn secret(what: &str, ticket: &str) -> String {
    B64URL.encode(hmac::sign(key(), &message(1, what, ticket.as_bytes())).as_ref())
}

/// Whether `given` is the [`secret`] of a ticket.
pub fn is_secret(what: &str, ticket: &str, given: &str) -> bool {
    B64URL.decode(given).is_ok_and(|mac| hmac::verify(key(), &message(1, what, ticket.as_bytes()), &mac).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_are_good_for_what_they_were_issued_for() {
        let t = issue("sign-in", 60, "192.0.2.7");
        assert_eq!(open("sign-in", &t).as_deref(), Some("192.0.2.7"));
        assert_eq!(open("sign-in", &t).as_deref(), Some("192.0.2.7"), "looking doesn't use it up");
        assert!(open("sign-i", &t).is_none() && open("other", &t).is_none());
        assert!(open("sign-in", &issue("sign-in", 0, "")).is_none(), "over");
        // Nothing about it can be changed.
        let raw = B64URL.decode(&t).unwrap();
        for i in 0..raw.len() {
            let mut b = raw.clone();
            b[i] ^= 1;
            assert!(open("sign-in", &B64URL.encode(b)).is_none(), "byte {i}");
        }
        for odd in ["", "x", "…", &t[..t.len() - 1], &format!("{t}="), &format!("{t}AAAA"), &"A".repeat(100_000)] {
            assert!(open("sign-in", odd).is_none(), "{odd:.20}");
        }
        assert_ne!(t, issue("sign-in", 60, "192.0.2.7"));
        // SAML allows a relay state 80 characters.
        assert!(issue("saml", 600, "").len() <= 80);
    }

    #[test]
    fn a_ticket_is_spent_once() {
        let t = issue("once", 60, "");
        assert!(!spend("other", &t));
        assert!(spend("once", &t));
        assert!(!spend("once", &t));
        assert!(!spend("once", &issue("once", 0, "")));
    }

    #[test]
    fn secrets_belong_to_one_ticket() {
        let (a, b) = (issue("x", 60, ""), issue("x", 60, ""));
        let s = secret("nonce", &a);
        assert_eq!(s, secret("nonce", &a));
        assert!(is_secret("nonce", &a, &s));
        assert!(!is_secret("nonce", &b, &s) && !is_secret("verifier", &a, &s) && !is_secret("nonce", &a, ""));
        // What PKCE asks of a verifier: 43 to 128 plain characters.
        assert_eq!(s.len(), 43);
    }
}
