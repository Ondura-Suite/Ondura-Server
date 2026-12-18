//! The calls list of Ondura Meet (Teams: "Calls" → "History"): every call in
//! a conversation that someone made, took, missed or declined, and the
//! people they keep for quick calls ("Speed dial").
//!
//! The calls themselves live in memory ([`crate::calls`]); this keeps one
//! row per person and call. Meeting rooms and breakout rooms aren't listed.
//! Call ids start again when the server restarts, so a call is known by its
//! id and its start time.

use anyhow::Result;
use serde::Serialize;

use crate::db::params;
use crate::store::Store;

/// Rows kept per person; older ones are dropped.
const KEEP: i64 = 500;
/// Most people on someone's speed dial.
pub const MAX_SPEED_DIAL: i64 = 30;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallEntry {
    pub id: i64,
    pub call_id: i64,
    pub chat_id: i64,
    /// One's own call (as opposed to one that rang).
    pub outgoing: bool,
    pub video: bool,
    pub started: i64,
    /// When one took part (0 = never).
    pub answered: i64,
    pub ended: i64,
    pub declined: bool,
    /// Rang and was neither taken nor declined.
    pub missed: bool,
}

/// Whether a call belongs in the list (a conversation's main call).
pub fn listed(c: &crate::calls::Call) -> bool {
    c.chat > 0 && c.parent == 0
}

impl Store {
    /// A call starts: one's own row (`outgoing`) or one for someone it rings.
    pub fn log_call(&self, user_id: i64, c: &crate::calls::Call, outgoing: bool, answered: i64) -> Result<()> {
        let db = self.db();
        let have: Option<i64> = db.query_opt("SELECT id FROM call_log WHERE user_id = ?1 AND call_id = ?2 AND started = ?3", params![user_id, c.id, c.started], |r| r.get(0))?;
        if have.is_some() {
            return Ok(());
        }
        db.execute(
            "INSERT INTO call_log (user_id, call_id, chat_id, outgoing, video, started, answered, ended, declined) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0)",
            params![user_id, c.id, c.chat, i64::from(outgoing), i64::from(c.video), c.started, answered],
        )?;
        db.execute("DELETE FROM call_log WHERE user_id = ?1 AND id NOT IN (SELECT id FROM call_log WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2)", params![user_id, KEEP])?;
        Ok(())
    }

    /// Someone took part in a call (answered, or joined it running).
    pub fn log_call_joined(&self, user_id: i64, c: &crate::calls::Call, now: i64) -> Result<()> {
        self.log_call(user_id, c, false, now)?;
        self.db().execute("UPDATE call_log SET answered = ?4 WHERE user_id = ?1 AND call_id = ?2 AND started = ?3 AND answered = 0", params![user_id, c.id, c.started, now])?;
        Ok(())
    }

    pub fn log_call_declined(&self, user_id: i64, c: &crate::calls::Call) -> Result<()> {
        self.db().execute("UPDATE call_log SET declined = 1 WHERE user_id = ?1 AND call_id = ?2 AND started = ?3 AND answered = 0", params![user_id, c.id, c.started])?;
        Ok(())
    }

    /// Someone left (`user_id`), or the call is over (`None`: everyone's row).
    pub fn log_call_ended(&self, c: &crate::calls::Call, user_id: Option<i64>, now: i64) -> Result<()> {
        match user_id {
            Some(u) => self.db().execute("UPDATE call_log SET ended = ?4 WHERE call_id = ?1 AND started = ?2 AND user_id = ?3 AND ended = 0", params![c.id, c.started, u, now])?,
            None => self.db().execute("UPDATE call_log SET ended = ?3 WHERE call_id = ?1 AND started = ?2 AND ended = 0", params![c.id, c.started, now])?,
        };
        Ok(())
    }

    /// Someone's calls, newest first (`before`: an id to page back from).
    pub fn call_history(&self, user_id: i64, before: Option<i64>, limit: i64) -> Result<Vec<CallEntry>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT id, call_id, chat_id, outgoing, video, started, answered, ended, declined FROM call_log
             WHERE user_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        st.query_map(params![user_id, before.unwrap_or(i64::MAX), limit], |r| {
            let outgoing = r.get::<_, i64>(3)? != 0;
            let answered: i64 = r.get(6)?;
            let declined = r.get::<_, i64>(8)? != 0;
            Ok(CallEntry {
                id: r.get(0)?,
                call_id: r.get(1)?,
                chat_id: r.get(2)?,
                outgoing,
                video: r.get::<_, i64>(4)? != 0,
                started: r.get(5)?,
                answered,
                ended: r.get(7)?,
                declined,
                missed: !outgoing && answered == 0 && !declined,
            })
        })
    }

    /// Drops one entry (or, with `None`, the whole list).
    pub fn forget_calls(&self, user_id: i64, id: Option<i64>) -> Result<()> {
        match id {
            Some(id) => self.db().execute("DELETE FROM call_log WHERE user_id = ?1 AND id = ?2", params![user_id, id])?,
            None => self.db().execute("DELETE FROM call_log WHERE user_id = ?1", [user_id])?,
        };
        Ok(())
    }

    /// The people on someone's speed dial, in the order they were added.
    pub fn speed_dial(&self, user_id: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT email FROM call_speed_dial WHERE user_id = ?1 ORDER BY pos, email")?;
        st.query_map([user_id], |r| r.get(0))
    }

    pub fn set_speed_dial(&self, user_id: i64, email: &str, on: bool) -> Result<()> {
        let email = email.trim().to_lowercase();
        let db = self.db();
        if !on {
            db.execute("DELETE FROM call_speed_dial WHERE user_id = ?1 AND email = ?2", params![user_id, email])?;
            return Ok(());
        }
        let n: i64 = db.query_row("SELECT COUNT(*) FROM call_speed_dial WHERE user_id = ?1", [user_id], |r| r.get(0))?;
        if n >= MAX_SPEED_DIAL {
            anyhow::bail!("Speed dial holds at most {MAX_SPEED_DIAL} people.");
        }
        let pos: i64 = db.query_row("SELECT COALESCE(MAX(pos), 0) + 1 FROM call_speed_dial WHERE user_id = ?1", [user_id], |r| r.get(0))?;
        db.execute("INSERT INTO call_speed_dial (user_id, email, pos) VALUES (?1, ?2, ?3) ON CONFLICT (user_id, email) DO NOTHING", params![user_id, email, pos])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keeps_the_calls_list() {
        let (s, u) = crate::store::test_store();
        let other = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap().id;
        let c = crate::calls::Call { id: 7, chat: 3, started_by: u.id, started: 100, video: true, ..Default::default() };
        s.log_call(u.id, &c, true, 100).unwrap();
        s.log_call(other, &c, false, 0).unwrap();
        // A second start of the same call changes nothing.
        s.log_call(u.id, &c, true, 100).unwrap();
        s.log_call_ended(&c, None, 200).unwrap();
        // The same id after a restart is another call.
        let again = crate::calls::Call { id: 7, chat: 3, started: 900, ..Default::default() };
        s.log_call(other, &again, false, 0).unwrap();
        s.log_call_joined(other, &again, 910).unwrap();
        let mine = s.call_history(u.id, None, 10).unwrap();
        assert_eq!(mine.len(), 1);
        assert!(mine[0].outgoing && !mine[0].missed && mine[0].video && mine[0].ended == 200);
        let theirs = s.call_history(other, None, 10).unwrap();
        assert!(!theirs[0].missed && theirs[0].answered == 910 && theirs[1].missed);
        s.forget_calls(other, Some(theirs[0].id)).unwrap();
        // Declined is not missed; taken is neither.
        let d = crate::calls::Call { id: 8, chat: 3, started: 150, ..Default::default() };
        s.log_call(other, &d, false, 0).unwrap();
        s.log_call_declined(other, &d).unwrap();
        let t = crate::calls::Call { id: 9, chat: 3, started: 160, ..Default::default() };
        s.log_call(other, &t, false, 0).unwrap();
        s.log_call_joined(other, &t, 300).unwrap();
        let h = s.call_history(other, None, 10).unwrap();
        assert_eq!(h.iter().map(|e| (e.call_id, e.missed, e.declined, e.answered)).collect::<Vec<_>>(), [(9, false, false, 300), (8, false, true, 0), (7, true, false, 0)]);
        assert_eq!(s.call_history(other, Some(h[0].id), 10).unwrap().len(), 2);
        s.forget_calls(other, Some(h[0].id)).unwrap();
        assert_eq!(s.call_history(other, None, 10).unwrap().len(), 2);
        s.forget_calls(other, None).unwrap();
        assert!(s.call_history(other, None, 10).unwrap().is_empty());
        // Speed dial.
        s.set_speed_dial(u.id, "Anna@Example.com", true).unwrap();
        s.set_speed_dial(u.id, "max@example.com", true).unwrap();
        s.set_speed_dial(u.id, "anna@example.com", true).unwrap();
        assert_eq!(s.speed_dial(u.id).unwrap(), ["anna@example.com", "max@example.com"]);
        s.set_speed_dial(u.id, "anna@example.com", false).unwrap();
        assert_eq!(s.speed_dial(u.id).unwrap(), ["max@example.com"]);
    }
}
