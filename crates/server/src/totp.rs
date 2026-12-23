//! Two-step sign-in with time-based one-time codes (TOTP, RFC 6238): six
//! digits from an authenticator app, a new one every 30 seconds, HMAC-SHA1 as
//! every common authenticator app expects.
//!
//! An account turns it on in two steps: `totp_begin` stores a new secret (not
//! yet active), and `totp_enable` activates it once the user has entered a
//! valid code from the app, returning ten one-time recovery codes. From then
//! on, signing in to the web app and the Admin Center with the account password
//! also needs a code (or a recovery code).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use ring::hmac;
use sha2::{Digest, Sha256};

use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

const STEP: i64 = 30;
const DIGITS: u32 = 6;
const RECOVERY_CODES: usize = 10;
/// Steps before and after now whose codes are taken: phones and servers
/// whose clocks are up to a minute apart still agree, and a code typed in
/// its last seconds still counts.
const WINDOW: i64 = 2;
/// After this many wrong codes in a row, codes are refused for a while.
const MAX_FAILURES: u32 = 5;
/// How long: the first three times this, then twice as long each time, up to
/// `LONGEST_LOCK`. Whoever is asked for a code has given the right password,
/// and with the same short break every time could go on trying for months
/// until one of a million codes fits.
const LOCK: Duration = Duration::from_secs(15 * 60);
const LONGEST_LOCK: Duration = Duration::from_secs(24 * 3600);
/// Wrong codes are forgotten with a right one, or when none has followed for
/// this long.
const FORGET: Duration = Duration::from_secs(7 * 24 * 3600);

/// Wrong codes since the last right one.
struct Failures {
    wrong: u32,
    last: Instant,
}

impl Failures {
    /// How much longer codes are refused.
    fn lock_left(&self) -> Option<Duration> {
        if self.wrong == 0 || !self.wrong.is_multiple_of(MAX_FAILURES) {
            return None;
        }
        lock_time(self.wrong / MAX_FAILURES).checked_sub(self.last.elapsed()).filter(|d| !d.is_zero())
    }
}

/// How long codes are refused the `nth` time in a row (from 1).
fn lock_time(nth: u32) -> Duration {
    LOCK.saturating_mul(1 << nth.saturating_sub(3).min(16)).min(LONGEST_LOCK)
}

/// Keyed by the account's secret (unique per setup).
static FAILURES: Mutex<Option<HashMap<String, Failures>>> = Mutex::new(None);

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in data {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(B32[((buf >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(B32[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.chars().filter(|c| !c.is_whitespace() && *c != '=') {
        let v = B32.iter().position(|&x| x as char == c.to_ascii_uppercase())? as u32;
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

/// The code for one time step (RFC 4226 HOTP with the step as counter).
pub fn code_at(secret: &[u8], step: i64) -> u32 {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let tag = hmac::sign(&key, &(step as u64).to_be_bytes());
    let h = tag.as_ref();
    let off = (h[h.len() - 1] & 0x0f) as usize;
    let bin = u32::from_be_bytes([h[off] & 0x7f, h[off + 1], h[off + 2], h[off + 3]]);
    bin % 10u32.pow(DIGITS)
}

fn hash_recovery(code: &str) -> String {
    let norm: String = code.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
    hex::encode(Sha256::digest(norm.as_bytes()))
}

/// The `otpauth://` URI authenticator apps import (also as a QR code).
pub fn otpauth_uri(issuer: &str, account: &str, secret_b32: &str) -> String {
    let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~@".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    format!("otpauth://totp/{}:{}?secret={secret_b32}&issuer={}&algorithm=SHA1&digits={DIGITS}&period={STEP}", enc(issuer), enc(account), enc(issuer))
}

/// Seconds until codes are taken again, while too many were wrong.
fn locked(key: &str) -> Option<u64> {
    let mut g = FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    map.retain(|_, f| f.last.elapsed() < FORGET);
    map.get(key).and_then(Failures::lock_left).map(|d| d.as_secs().max(1))
}

fn record(key: &str, ok: bool) {
    let mut g = FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if ok {
        map.remove(key);
    } else {
        let f = map.entry(key.to_string()).or_insert(Failures { wrong: 0, last: Instant::now() });
        f.wrong = f.wrong.saturating_add(1);
        f.last = Instant::now();
    }
}

/// Outcome of checking a sign-in code.
#[derive(Debug, PartialEq, Eq)]
pub enum CodeCheck {
    Ok,
    Wrong,
    /// A right code that was used already (each code signs in once, also
    /// across the web app and the Admin Center). Not counted as a guess.
    Used,
    /// Too many wrong codes recently; codes are taken again after this
    /// many seconds.
    Locked(u64),
}

/// How a code compares with the codes around now.
enum StepMatch {
    New(i64),
    Used,
    None,
}

/// What the key of an account is sealed as (see [`crate::secrets`]).
pub(crate) fn about(user_id: i64) -> String {
    format!("totp/{user_id}")
}

impl Store {
    /// Whether the account signs in with a code as well as its password.
    pub fn totp_enabled(&self, user_id: i64) -> Result<bool> {
        let v: Option<i64> = self.db_read().query_row("SELECT enabled FROM totp WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        Ok(v == Some(1))
    }

    /// How many unused recovery codes are left.
    pub fn totp_recovery_left(&self, user_id: i64) -> Result<usize> {
        let v: Option<String> = self.db_read().query_row("SELECT recovery FROM totp WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        Ok(v.map(|s| s.lines().filter(|l| !l.is_empty()).count()).unwrap_or(0))
    }

    /// Start setting up: a fresh secret, stored but not active yet. Returns it
    /// base32-encoded. Refused while two-step sign-in is on.
    pub fn totp_begin(&self, user_id: i64) -> Result<String> {
        if self.totp_enabled(user_id)? {
            bail!("two-step sign-in is already on");
        }
        let mut secret = [0u8; 20];
        rand::fill(&mut secret);
        let b32 = base32_encode(&secret);
        let kept = self.seal(&about(user_id), &b32)?;
        self.db().execute(
            "INSERT INTO totp (user_id, secret, enabled, recovery, last_step) VALUES (?1, ?2, 0, '', 0) \
             ON CONFLICT (user_id) DO UPDATE SET secret = excluded.secret, enabled = 0, recovery = '', last_step = 0",
            params![user_id, kept],
        )?;
        Ok(b32)
    }

    /// Finish setting up with a code from the app. Returns the recovery codes,
    /// which are shown once and stored only as hashes.
    pub fn totp_enable(&self, user_id: i64, code: &str) -> Result<Vec<String>> {
        let secret: Option<(String, i64)> = self.db().query_row("SELECT secret, enabled FROM totp WHERE user_id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((secret, 0)) = secret else { bail!("start the setup first") };
        let secret = self.unseal(&about(user_id), &secret)?;
        let StepMatch::New(step) = self.matching_step(&secret, code, 0) else { bail!("the code is not correct") };
        let codes: Vec<String> = (0..RECOVERY_CODES)
            .map(|_| {
                let mut b = [0u8; 5];
                rand::fill(&mut b);
                let s = base32_encode(&b).to_ascii_lowercase();
                format!("{}-{}", &s[..4], &s[4..8])
            })
            .collect();
        let hashes: Vec<String> = codes.iter().map(|c| hash_recovery(c)).collect();
        self.db().execute("UPDATE totp SET enabled = 1, recovery = ?1, last_step = ?2 WHERE user_id = ?3", params![hashes.join("\n"), step, user_id])?;
        Ok(codes)
    }

    /// Takes codes again after too many wrong ones: the password has been
    /// changed, so whoever tried them doesn't get that far any more.
    pub fn totp_unlock(&self, user_id: i64) -> Result<()> {
        let secret: Option<String> = self.db_read().query_row("SELECT secret FROM totp WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        if let Some(secret) = secret {
            record(&self.unseal(&about(user_id), &secret)?, true);
        }
        Ok(())
    }

    pub fn totp_disable(&self, user_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM totp WHERE user_id = ?1", [user_id])?;
        Ok(())
    }

    /// The step a code belongs to, within `WINDOW` steps of now. Only a step
    /// newer than `after` is new, so a code can't be used twice.
    fn matching_step(&self, secret_b32: &str, code: &str, after: i64) -> StepMatch {
        let code = code.trim().replace(' ', "");
        if code.len() != DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
            return StepMatch::None;
        }
        let (Ok(want), Some(secret)) = (code.parse::<u32>(), base32_decode(secret_b32)) else { return StepMatch::None };
        let cur = now() / STEP;
        let Some(step) = (cur - WINDOW..=cur + WINDOW).find(|s| code_at(&secret, *s) == want) else { return StepMatch::None };
        if step <= after {
            return StepMatch::Used;
        }
        if step != cur {
            // Worth knowing when codes stop working: a clock far off.
            tracing::debug!(offset_secs = (step - cur) * STEP, "Two-step code from a clock that is off");
        }
        StepMatch::New(step)
    }

    /// Check a sign-in code: a current code from the app, or an unused
    /// recovery code (which is then used up).
    pub fn totp_check(&self, user_id: i64, code: &str) -> Result<CodeCheck> {
        // One check at a time: each sees the wrong codes and the used step
        // of the one before, so guesses sent together can't get past the
        // limit and a code can't be used twice.
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, i64)> = self
            .db()
            .query_row("SELECT secret, recovery, last_step FROM totp WHERE user_id = ?1 AND enabled = 1", [user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((secret, recovery, last)) = row else { return Ok(CodeCheck::Ok) };
        let secret = self.unseal(&about(user_id), &secret)?;
        if let Some(secs) = locked(&secret) {
            return Ok(CodeCheck::Locked(secs));
        }
        match self.matching_step(&secret, code, last) {
            StepMatch::New(step) => {
                self.db().execute("UPDATE totp SET last_step = ?1 WHERE user_id = ?2", params![step, user_id])?;
                record(&secret, true);
                return Ok(CodeCheck::Ok);
            }
            StepMatch::Used => return Ok(CodeCheck::Used),
            StepMatch::None => {}
        }
        let h = hash_recovery(code);
        if code.trim().len() >= 8 && recovery.lines().any(|l| l == h) {
            let rest: Vec<&str> = recovery.lines().filter(|l| *l != h && !l.is_empty()).collect();
            self.db().execute("UPDATE totp SET recovery = ?1 WHERE user_id = ?2", params![rest.join("\n"), user_id])?;
            record(&secret, true);
            return Ok(CodeCheck::Ok);
        }
        record(&secret, false);
        Ok(CodeCheck::Wrong)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn rfc6238_reference_codes() {
        // RFC 6238 appendix B, SHA-1 key "12345678901234567890" (8 digits there;
        // the last six digits are the 6-digit code).
        let key = b"12345678901234567890";
        assert_eq!(code_at(key, 59 / 30), 287082);
        assert_eq!(code_at(key, 1111111109 / 30), 81804);
        assert_eq!(code_at(key, 2000000000 / 30), 279037);
    }

    #[test]
    fn base32_round_trip() {
        let data = b"\x00\x01hello world\xff";
        assert_eq!(base32_decode(&base32_encode(data)).unwrap(), data);
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
    }

    #[test]
    fn setup_sign_in_codes_and_recovery() {
        let (app, user) = App::test();
        let s = &app.store;
        assert!(!s.totp_enabled(user.id).unwrap());
        // Without being on, any code passes (nothing to check).
        assert_eq!(s.totp_check(user.id, "x").unwrap(), CodeCheck::Ok);
        let secret = s.totp_begin(user.id).unwrap();
        let key = base32_decode(&secret).unwrap();
        assert!(s.totp_enable(user.id, "12345").is_err());
        let codes = s.totp_enable(user.id, &format!("{:06}", code_at(&key, now() / STEP))).unwrap();
        assert_eq!(codes.len(), RECOVERY_CODES);
        assert!(s.totp_enabled(user.id).unwrap());
        assert!(s.totp_begin(user.id).is_err());

        // The code used to enable can't be used again; the next one works once.
        // A used code is told apart from a wrong one and not counted.
        for _ in 0..MAX_FAILURES + 1 {
            assert_eq!(s.totp_check(user.id, &format!("{:06}", code_at(&key, now() / STEP))).unwrap(), CodeCheck::Used);
        }
        let next = format!("{:06}", code_at(&key, now() / STEP + 1));
        assert_eq!(s.totp_check(user.id, &next).unwrap(), CodeCheck::Ok);
        assert_eq!(s.totp_check(user.id, &next).unwrap(), CodeCheck::Used);
        // A clock up to a minute ahead or behind still works; further off not.
        let ahead = format!("{:06}", code_at(&key, now() / STEP + WINDOW));
        assert_eq!(s.totp_check(user.id, &ahead).unwrap(), CodeCheck::Ok);
        let far = format!("{:06}", code_at(&key, now() / STEP + WINDOW + 2));
        if far != ahead {
            assert_eq!(s.totp_check(user.id, &far).unwrap(), CodeCheck::Wrong);
            record(&secret, true);
        }

        // A recovery code works once, in any case and with or without the dash.
        assert_eq!(s.totp_check(user.id, &codes[0].to_ascii_uppercase().replace('-', "")).unwrap(), CodeCheck::Ok);
        assert_eq!(s.totp_check(user.id, &codes[0]).unwrap(), CodeCheck::Wrong);
        assert_eq!(s.totp_recovery_left(user.id).unwrap(), RECOVERY_CODES - 1);

        // Too many wrong codes lock code checks for a while.
        for _ in 0..MAX_FAILURES {
            let _ = s.totp_check(user.id, "123456");
        }
        let locked_for = |s: &Store| match s.totp_check(user.id, &codes[1]).unwrap() {
            CodeCheck::Locked(n) => Duration::from_secs(n),
            other => panic!("{other:?}"),
        };
        let about = |left: Duration, all: Duration| left <= all && all - left < Duration::from_secs(60);
        assert!(about(locked_for(s), LOCK));
        // Each time codes are taken again five more are wrong: the breaks get
        // longer, and a right code starts over.
        for nth in 2..=12 {
            FAILURES.lock().unwrap().as_mut().unwrap().get_mut(&secret).unwrap().last -= lock_time(nth - 1);
            for _ in 0..MAX_FAILURES {
                assert_eq!(s.totp_check(user.id, "123456").unwrap(), CodeCheck::Wrong);
            }
            assert!(about(locked_for(s), lock_time(nth)), "{nth}");
        }
        assert_eq!([1, 3, 4, 5, 9, 10, u32::MAX].map(|n| lock_time(n).as_secs() / 60), [15, 15, 30, 60, 960, 1440, 1440]);
        // So does a new password.
        s.set_password(user.id, "neu-und-lang").unwrap();
        assert_eq!(s.totp_check(user.id, &codes[1]).unwrap(), CodeCheck::Ok);

        s.totp_disable(user.id).unwrap();
        assert!(!s.totp_enabled(user.id).unwrap());
    }

    #[test]
    fn otpauth_uri_is_escaped() {
        let u = otpauth_uri("Ondura mail.example.com", "niklas@example.com", "ABC");
        assert_eq!(u, "otpauth://totp/Ondura%20mail.example.com:niklas@example.com?secret=ABC&issuer=Ondura%20mail.example.com&algorithm=SHA1&digits=6&period=30");
    }

    #[test]
    fn client_api_needs_app_password_with_two_step() {
        use crate::auth::{LoginError, login_app, login_client};
        let (s, u) = crate::store::test_store();
        let app_pw = s.create_app_password(u.id, "Ondura").unwrap();
        assert_eq!(login_client(&s, "niklas@example.com", "secret", None).unwrap().id, u.id);
        let key = base32_decode(&s.totp_begin(u.id).unwrap()).unwrap();
        s.totp_enable(u.id, &format!("{:06}", code_at(&key, now() / STEP))).unwrap();
        // The account password alone no longer opens the full client API …
        assert!(matches!(login_client(&s, "niklas@example.com", "secret", None), Err(LoginError::AppPasswordNeeded)));
        assert!(matches!(login_client(&s, "niklas@example.com", "wrong", None), Err(LoginError::Invalid)));
        // … an app password does. Mail apps need one as well: they cannot
        // be asked for the code, so the password alone must not open them.
        assert_eq!(login_client(&s, "niklas@example.com", &app_pw, None).unwrap().id, u.id);
        assert!(matches!(login_app(&s, "niklas@example.com", "secret", None), Err(LoginError::AppPasswordNeeded)));
        assert!(matches!(login_app(&s, "niklas@example.com", "wrong", None), Err(LoginError::Invalid)));
        assert_eq!(login_app(&s, "niklas@example.com", &app_pw, None).unwrap().id, u.id);
        assert!(s.apps_need_app_password(u.id).unwrap());
        // Turned off again, the password works in mail apps as before.
        s.totp_disable(u.id).unwrap();
        assert_eq!(login_app(&s, "niklas@example.com", "secret", None).unwrap().id, u.id);
        assert!(!s.apps_need_app_password(u.id).unwrap());
    }
}
