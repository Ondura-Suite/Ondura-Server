//! Presence in Ondura Meet: whether someone is online, away, busy or
//! offline.
//!
//! Clients that are signed in report every minute (`POST /presence`, a
//! heartbeat): the web app while it is open, Ondura Meet on the desktop
//! also without a window. A heartbeat says whether the person is idle (no
//! input for some minutes). From that the server derives the status:
//!
//! * `offline`: no heartbeat for [`GONE_AFTER`] seconds, or chosen
//!   ("appear offline");
//! * `busy`: chosen, or in a call;
//! * `away`: chosen, or idle for [`AWAY_AFTER`] seconds on every client;
//! * `online` otherwise.
//!
//! Like Teams, a status can say more ([`Detail`]): someone busy because of a
//! call is "in a call", in a meeting room (or a webinar) "in a meeting", and
//! someone with a busy appointment in their calendar right now is "in a
//! meeting" too, even without joining anything.
//!
//! The chosen status (`busy`, `away`, `offline`; `auto` clears it) is kept
//! in the database, the heartbeats only in memory.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Result, bail};

use crate::db::params;
use crate::store::Store;

/// Without a heartbeat for this long someone is offline (clients report
/// every 60 s).
pub const GONE_AFTER: i64 = 150;
/// Idle for this long on every client: away.
pub const AWAY_AFTER: i64 = 300;

/// What someone chose; `auto` follows their activity.
pub const CHOICES: [&str; 4] = ["auto", "busy", "away", "offline"];

#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    /// Last heartbeat.
    at: i64,
    /// Last heartbeat that wasn't idle.
    active: i64,
}

fn seen() -> &'static Mutex<HashMap<i64, Seen>> {
    static S: std::sync::OnceLock<Mutex<HashMap<i64, Seen>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// A heartbeat of a client of `user`.
pub fn beat(user: i64, idle: bool, now: i64) {
    let mut m = seen().lock().unwrap_or_else(|e| e.into_inner());
    let s = m.entry(user).or_default();
    s.at = now;
    if !idle || s.active == 0 {
        // The first heartbeat of an idle client starts the clock for away.
        s.active = if idle { now - AWAY_AFTER / 2 } else { now };
    }
    // Forget who left long ago.
    if m.len() > 10_000 {
        m.retain(|_, s| s.at >= now - GONE_AFTER);
    }
}

/// A client signed out (or quit): offline at once unless another reports.
pub fn leave(user: i64) {
    seen().lock().unwrap_or_else(|e| e.into_inner()).remove(&user);
}

/// The status shown to others, from the chosen one, the heartbeats and
/// whether the person is in a call.
pub fn status(choice: &str, user: i64, in_call: bool, now: i64) -> &'static str {
    let s = seen().lock().unwrap_or_else(|e| e.into_inner()).get(&user).copied().unwrap_or_default();
    derive(choice, s, in_call, now)
}

/// What someone is doing, as far as the server knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// In a call in a conversation.
    Call,
    /// In a meeting room or a webinar.
    Meeting,
    /// A busy appointment in their calendar right now.
    Appointment,
}

/// The status and what it says more (`call`, `meeting` or empty).
/// `calendar` is asked only when it could matter.
pub fn status_detail(choice: &str, user: i64, doing: Option<Detail>, calendar: impl FnOnce() -> bool, now: i64) -> (&'static str, &'static str) {
    let s = seen().lock().unwrap_or_else(|e| e.into_inner()).get(&user).copied().unwrap_or_default();
    let status = derive(choice, s, doing.is_some(), now);
    if status == "offline" {
        return (status, "");
    }
    match doing {
        Some(Detail::Call) if choice == "auto" => ("busy", "call"),
        Some(Detail::Meeting | Detail::Appointment) if choice == "auto" => ("busy", "meeting"),
        None if choice == "auto" && calendar() => ("busy", "meeting"),
        _ => (status, ""),
    }
}

/// Seconds a look at someone's calendar is reused.
const CALENDAR_FOR: i64 = 60;

fn calendar_seen() -> &'static Mutex<HashMap<i64, (i64, bool)>> {
    static S: std::sync::OnceLock<Mutex<HashMap<i64, (i64, bool)>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Whether `user` has a busy appointment now (not a whole-day one), from a
/// cache that `look` fills at most once a minute per person.
pub fn in_appointment(user: i64, now: i64, look: impl FnOnce() -> bool) -> bool {
    if let Some((at, busy)) = calendar_seen().lock().unwrap_or_else(|e| e.into_inner()).get(&user).copied()
        && at > now - CALENDAR_FOR
    {
        return busy;
    }
    let busy = look();
    let mut m = calendar_seen().lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > 10_000 {
        m.retain(|_, (at, _)| *at > now - CALENDAR_FOR);
    }
    m.insert(user, (now, busy));
    busy
}

fn derive(choice: &str, s: Seen, in_call: bool, now: i64) -> &'static str {
    if s.at < now - GONE_AFTER || choice == "offline" {
        return "offline";
    }
    match choice {
        "busy" => "busy",
        "away" => "away",
        _ if in_call => "busy",
        _ if s.active < now - AWAY_AFTER => "away",
        _ => "online",
    }
}

impl Store {
    /// The status someone chose (`auto` when none).
    pub fn presence_choice(&self, user_id: i64) -> Result<String> {
        Ok(self.db_read().query_opt("SELECT status FROM presence WHERE user_id = ?1", [user_id], |r| r.get(0))?.unwrap_or_else(|| "auto".into()))
    }

    /// The choices of several people (those without one are left out).
    pub fn presence_choices(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        let mut out = HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let db = self.db_read();
        for id in ids {
            if let Some(s) = db.query_opt("SELECT status FROM presence WHERE user_id = ?1", [*id], |r| r.get::<_, String>(0))? {
                out.insert(*id, s);
            }
        }
        Ok(out)
    }

    pub fn set_presence_choice(&self, user_id: i64, status: &str) -> Result<()> {
        if !CHOICES.contains(&status) {
            bail!("unknown status {status}");
        }
        if status == "auto" {
            self.db().execute("DELETE FROM presence WHERE user_id = ?1", [user_id])?;
        } else {
            self.db().execute("INSERT INTO presence (user_id, status) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET status = excluded.status", params![user_id, status])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_status() {
        let now = 10_000;
        let here = Seen { at: now - 30, active: now - 30 };
        assert_eq!(derive("auto", here, false, now), "online");
        assert_eq!(derive("auto", here, true, now), "busy");
        assert_eq!(derive("busy", here, false, now), "busy");
        assert_eq!(derive("away", here, true, now), "away");
        assert_eq!(derive("offline", here, false, now), "offline");
        assert_eq!(derive("auto", Seen { at: now - 30, active: now - AWAY_AFTER - 1 }, false, now), "away");
        assert_eq!(derive("busy", Seen { at: now - GONE_AFTER - 1, active: now - GONE_AFTER - 1 }, false, now), "offline");
        assert_eq!(derive("auto", Seen::default(), false, now), "offline");
    }

    #[test]
    fn heartbeats() {
        let now = crate::store::now();
        // Ids far from those of test stores.
        beat(-9001, false, now);
        assert_eq!(status("auto", -9001, false, now), "online");
        beat(-9002, true, now);
        assert_eq!(status("auto", -9002, false, now), "online");
        // Still there, but no input since.
        beat(-9002, true, now + AWAY_AFTER);
        assert_eq!(status("auto", -9002, false, now + AWAY_AFTER), "away");
        beat(-9002, false, now + AWAY_AFTER + 60);
        assert_eq!(status("auto", -9002, false, now + AWAY_AFTER + 60), "online");
        leave(-9001);
        assert_eq!(status("auto", -9001, false, now), "offline");
    }

    #[test]
    fn says_what_someone_is_doing() {
        let now = crate::store::now();
        beat(-9101, false, now);
        assert_eq!(status_detail("auto", -9101, None, || false, now), ("online", ""));
        assert_eq!(status_detail("auto", -9101, Some(Detail::Call), || false, now), ("busy", "call"));
        assert_eq!(status_detail("auto", -9101, Some(Detail::Meeting), || false, now), ("busy", "meeting"));
        assert_eq!(status_detail("auto", -9101, None, || true, now), ("busy", "meeting"));
        // A chosen status wins; offline says nothing more.
        assert_eq!(status_detail("away", -9101, Some(Detail::Call), || true, now), ("away", ""));
        assert_eq!(status_detail("offline", -9101, None, || true, now), ("offline", ""));
        assert_eq!(status_detail("auto", -9102, None, || true, now), ("offline", ""));
        // The calendar is looked at once a minute.
        assert!(in_appointment(-9101, now, || true));
        assert!(in_appointment(-9101, now + 10, || false));
        assert!(!in_appointment(-9101, now + CALENDAR_FOR + 1, || false));
        leave(-9101);
    }

    #[test]
    fn choices_are_kept() {
        let (s, u) = crate::store::test_store();
        assert_eq!(s.presence_choice(u.id).unwrap(), "auto");
        s.set_presence_choice(u.id, "busy").unwrap();
        s.set_presence_choice(u.id, "away").unwrap();
        assert_eq!(s.presence_choice(u.id).unwrap(), "away");
        assert_eq!(s.presence_choices(&[u.id, u.id + 1]).unwrap().get(&u.id).map(String::as_str), Some("away"));
        s.set_presence_choice(u.id, "auto").unwrap();
        assert_eq!(s.presence_choice(u.id).unwrap(), "auto");
        assert!(s.set_presence_choice(u.id, "nap").is_err());
    }
}
