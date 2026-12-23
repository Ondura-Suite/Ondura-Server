//! Webinars and town halls: a meeting room (see [`crate::meetings`]) with a
//! time, a description, presenters and an audience.
//!
//! Presenters (the room's owner and the addresses named) speak, show their
//! camera and screen; everyone else joins as an attendee who only watches
//! and listens. Attendees connect to the presenters only (not to each
//! other), so a webinar holds more people than a call. With registration on,
//! people outside sign up on the room's page with name and address and get a
//! personal link by mail (table `webinar_regs`). Questions go into a Q&A
//! that everyone sees and votes on, and presenters mark as answered or hide
//! (table `webinar_questions`).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

/// Attendees at most in one webinar.
pub const MAX_ATTENDEES: usize = 100;
/// Registrations at most per webinar.
pub const MAX_REGISTRATIONS: i64 = 2_000;
/// Questions at most per webinar, and from one person.
pub const MAX_QUESTIONS: i64 = 1_000;
pub const MAX_QUESTIONS_EACH: i64 = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Spec {
    pub start: i64,
    pub end: i64,
    pub description: String,
    /// Addresses of the presenters besides the owner.
    pub presenters: Vec<String>,
    /// People outside need to register.
    pub registration: bool,
    pub qa: bool,
}

impl Spec {
    pub fn clean(mut self) -> Result<Spec> {
        self.description = self.description.trim().chars().take(4000).collect();
        let mut p: Vec<String> = self.presenters.iter().map(|a| a.trim().to_ascii_lowercase()).filter(|a| a.contains('@') && a.len() <= 254).collect();
        p.sort();
        p.dedup();
        if p.len() > 15 {
            bail!("At most 15 presenters.");
        }
        self.presenters = p;
        if self.start <= 0 || self.end <= self.start {
            bail!("The webinar needs a start and an end after it.");
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub token: String,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub id: i64,
    /// Account or guest id of who asked.
    pub by: i64,
    pub author: String,
    pub text: String,
    pub votes: Vec<i64>,
    pub answered: bool,
    pub hidden: bool,
    pub created: i64,
}

impl Store {
    pub fn set_webinar(&self, room_id: i64, spec: &Spec) -> Result<()> {
        self.db().execute(
            "INSERT INTO webinars (room_id, spec) VALUES (?1, ?2) ON CONFLICT (room_id) DO UPDATE SET spec = excluded.spec",
            params![room_id, serde_json::to_string(spec)?],
        )?;
        Ok(())
    }

    pub fn webinar(&self, room_id: i64) -> Result<Option<Spec>> {
        let raw: Option<String> = self.db_read().query_row("SELECT spec FROM webinars WHERE room_id = ?1", [room_id], |r| r.get(0)).optional()?;
        Ok(raw.map(|r| serde_json::from_str(&r)).transpose()?)
    }

    /// Rooms of this owner that are webinars, with their spec.
    pub fn webinars_of(&self, owner: i64) -> Result<Vec<(crate::meetings::MeetingRoom, Spec, i64)>> {
        let ids: Vec<(i64, String)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT w.room_id, w.spec FROM webinars w JOIN meeting_rooms m ON m.id = w.room_id WHERE m.owner_id = ?1")?;
            st.query_map([owner], |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        let mut out = Vec::new();
        for (id, spec) in ids {
            if let (Some(room), Ok(spec)) = (self.meeting_room_by_id(id)?, serde_json::from_str::<Spec>(&spec)) {
                let regs: i64 = self.db_read().query_row("SELECT COUNT(*) FROM webinar_regs WHERE room_id = ?1", [id], |r| r.get(0))?;
                out.push((room, spec, regs));
            }
        }
        out.sort_by_key(|(_, s, _)| -s.start);
        Ok(out)
    }

    /// Register someone (again: the same registration).
    pub fn register(&self, room_id: i64, name: &str, email: &str) -> Result<Registration> {
        let email = email.trim().to_ascii_lowercase();
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(80).collect();
        if name.is_empty() || !email.contains('@') || email.len() > 254 || email.contains(char::is_whitespace) {
            bail!("Please give your name and e-mail address.");
        }
        if let Some(r) = self.registrations(room_id)?.into_iter().find(|r| r.email == email) {
            return Ok(r);
        }
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM webinar_regs WHERE room_id = ?1", [room_id], |r| r.get(0))?;
        if n >= MAX_REGISTRATIONS {
            bail!("The webinar is fully booked.");
        }
        let token = crate::meetings::new_token();
        let id: i64 = self.db().query_row(
            "INSERT INTO webinar_regs (room_id, name, email, token, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![room_id, name.as_str(), email.as_str(), token.as_str(), now()],
            |r| r.get(0),
        )?;
        Ok(Registration { id, name, email, token, created: now() })
    }

    pub fn registrations(&self, room_id: i64) -> Result<Vec<Registration>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, email, token, created FROM webinar_regs WHERE room_id = ?1 ORDER BY id")?;
        let rows = st.query_map([room_id], |r| Ok(Registration { id: r.get(0)?, name: r.get(1)?, email: r.get(2)?, token: r.get(3)?, created: r.get(4)? }))?;
        Ok(rows)
    }

    pub fn registration(&self, room_id: i64, token: &str) -> Result<Option<Registration>> {
        Ok(self.registrations(room_id)?.into_iter().find(|r| !token.is_empty() && r.token == token))
    }

    pub fn questions(&self, room_id: i64) -> Result<Vec<Question>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, by_id, author, text, votes, answered, hidden, created FROM webinar_questions WHERE room_id = ?1 ORDER BY id")?;
        let rows = st.query_map([room_id], |r| {
            let votes: String = r.get(4)?;
            Ok(Question {
                id: r.get(0)?,
                by: r.get(1)?,
                author: r.get(2)?,
                text: r.get(3)?,
                votes: serde_json::from_str(&votes).unwrap_or_default(),
                answered: r.get::<_, i64>(5)? != 0,
                hidden: r.get::<_, i64>(6)? != 0,
                created: r.get(7)?,
            })
        })?;
        Ok(rows)
    }

    pub fn ask(&self, room_id: i64, by: i64, author: &str, text: &str) -> Result<i64> {
        let text: String = text.trim().chars().take(1000).collect();
        if text.is_empty() {
            bail!("The question is empty.");
        }
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM webinar_questions WHERE room_id = ?1", [room_id], |r| r.get(0))?;
        let mine: i64 = self.db().query_row("SELECT COUNT(*) FROM webinar_questions WHERE room_id = ?1 AND by_id = ?2", params![room_id, by], |r| r.get(0))?;
        if n >= MAX_QUESTIONS || mine >= MAX_QUESTIONS_EACH {
            bail!("No more questions can be asked here.");
        }
        self.db().query_row(
            "INSERT INTO webinar_questions (room_id, by_id, author, text, votes, answered, hidden, created) VALUES (?1, ?2, ?3, ?4, '[]', 0, 0, ?5) RETURNING id",
            params![room_id, by, author, text, now()],
            |r| r.get(0),
        )
    }

    fn question(&self, room_id: i64, id: i64) -> Result<Question> {
        match self.questions(room_id)?.into_iter().find(|q| q.id == id) {
            Some(q) => Ok(q),
            None => bail!("No such question."),
        }
    }

    /// Vote for a question, or take the vote back.
    pub fn vote(&self, room_id: i64, id: i64, by: i64) -> Result<()> {
        let mut q = self.question(room_id, id)?;
        if q.votes.contains(&by) {
            q.votes.retain(|v| *v != by);
        } else {
            q.votes.push(by);
        }
        self.db().execute("UPDATE webinar_questions SET votes = ?1 WHERE id = ?2", params![serde_json::to_string(&q.votes)?, id])?;
        Ok(())
    }

    pub fn mark_question(&self, room_id: i64, id: i64, answered: Option<bool>, hidden: Option<bool>) -> Result<()> {
        let q = self.question(room_id, id)?;
        self.db().execute(
            "UPDATE webinar_questions SET answered = ?1, hidden = ?2 WHERE id = ?3",
            params![answered.unwrap_or(q.answered) as i64, hidden.unwrap_or(q.hidden) as i64, id],
        )?;
        Ok(())
    }

    pub fn delete_webinar(&self, room_id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM webinar_questions WHERE room_id = ?1", [room_id])?;
        db.execute("DELETE FROM webinar_regs WHERE room_id = ?1", [room_id])?;
        db.execute("DELETE FROM webinars WHERE room_id = ?1", [room_id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrations_and_questions() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let room = s.create_meeting_room(user.id, "Town Hall").unwrap();
        assert!(Spec { start: 10, end: 5, ..Default::default() }.clean().is_err());
        let spec = Spec { start: 100, end: 200, presenters: vec![" Anna@Example.com ".into(), "x".into()], registration: true, qa: true, ..Default::default() }.clean().unwrap();
        assert_eq!(spec.presenters, vec!["anna@example.com".to_string()]);
        s.set_webinar(room.id, &spec).unwrap();
        assert_eq!(s.webinar(room.id).unwrap().unwrap(), spec);
        let r = s.register(room.id, "Max", "Max@Other.org").unwrap();
        assert_eq!(s.register(room.id, "Max M.", "max@other.org").unwrap().token, r.token);
        assert!(s.register(room.id, "", "a@b.c").is_err());
        assert_eq!(s.registration(room.id, &r.token).unwrap().unwrap().name, "Max");
        assert!(s.registration(room.id, "").unwrap().is_none());
        assert_eq!(s.webinars_of(user.id).unwrap()[0].2, 1);
        let q = s.ask(room.id, -5, "Max", " Wann kommt das Update? ").unwrap();
        s.vote(room.id, q, 7).unwrap();
        s.vote(room.id, q, 8).unwrap();
        s.vote(room.id, q, 7).unwrap();
        s.mark_question(room.id, q, Some(true), None).unwrap();
        let all = s.questions(room.id).unwrap();
        assert_eq!((all[0].text.as_str(), all[0].votes.clone(), all[0].answered, all[0].hidden), ("Wann kommt das Update?", vec![8], true, false));
        // In the call, attendees reach the presenters but not each other.
        let hub = &app.calls;
        let (c, _) = hub.start(-room.id, user.id, &[user.id], true, 1).unwrap();
        hub.join_as(c.id, -10, true, 2).unwrap();
        let c = hub.join_as(c.id, -11, true, 3).unwrap();
        assert_eq!(c.attendees, vec![-10, -11]);
        assert!(hub.relay(c.id, -10, user.id, serde_json::json!({}), 4).is_ok());
        assert!(hub.relay(c.id, user.id, -11, serde_json::json!({}), 4).is_ok());
        assert!(hub.relay(c.id, -10, -11, serde_json::json!({}), 4).is_err());
        // -11 heard that the presenter is there but not of -10's arrival.
        let (sig, _, _) = hub.poll(-11, 0, 5);
        assert!(!sig.iter().any(|x| x.kind == "joined" && x.from == -10));
        // A webinar whose settings can't be read is no ordinary meeting, where
        // everybody may speak.
        s.db().execute("UPDATE webinars SET spec = '{' WHERE room_id = ?1", [room.id]).unwrap();
        assert!(s.webinar(room.id).is_err());
        s.delete_webinar(room.id).unwrap();
        assert!(s.webinar(room.id).unwrap().is_none());
    }
}
