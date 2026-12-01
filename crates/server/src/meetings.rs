//! Meeting rooms: a link people open to meet in a call, with or without an
//! account (see [`crate::calls`]). A calendar event carries the link in its
//! description, so invitees outside the server get it too.

use anyhow::{Result, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

/// Most rooms one person has.
pub const MAX_ROOMS: i64 = 5_000;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MeetingRoom {
    pub id: i64,
    #[serde(skip)]
    pub token: String,
    pub owner_id: i64,
    pub title: String,
    pub created: i64,
}

/// The place of a room's call in [`crate::calls::Hub`].
pub fn place(room: &MeetingRoom) -> i64 {
    -room.id
}

/// A new random room token (128 bits, hex).
pub fn new_token() -> String {
    let mut b = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Whether a text looks like a room token.
pub fn is_token(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Store {
    pub fn create_meeting_room(&self, owner: i64, title: &str) -> Result<MeetingRoom> {
        let title: String = title.trim().chars().filter(|c| !c.is_control()).take(200).collect();
        let n: i64 = self.db().query_row("SELECT COUNT(*) FROM meeting_rooms WHERE owner_id = ?1", [owner], |r| r.get(0))?;
        if n >= MAX_ROOMS {
            bail!("You have too many meeting links.");
        }
        let token = new_token();
        let at = now();
        let id: i64 = self.db().query_row("INSERT INTO meeting_rooms (token, owner_id, title, created) VALUES (?1, ?2, ?3, ?4) RETURNING id", params![token.clone(), owner, title.clone(), at], |r| r.get(0))?;
        Ok(MeetingRoom { id, token, owner_id: owner, title, created: at })
    }

    pub fn meeting_room(&self, token: &str) -> Result<Option<MeetingRoom>> {
        if !is_token(token) {
            return Ok(None);
        }
        self.db_read()
            .query_row("SELECT id, token, owner_id, title, created FROM meeting_rooms WHERE token = ?1", [token], |r| {
                Ok(MeetingRoom { id: r.get(0)?, token: r.get(1)?, owner_id: r.get(2)?, title: r.get(3)?, created: r.get(4)? })
            })
            .optional()
    }

    pub fn meeting_room_by_id(&self, id: i64) -> Result<Option<MeetingRoom>> {
        self.db_read()
            .query_row("SELECT id, token, owner_id, title, created FROM meeting_rooms WHERE id = ?1", [id], |r| {
                Ok(MeetingRoom { id: r.get(0)?, token: r.get(1)?, owner_id: r.get(2)?, title: r.get(3)?, created: r.get(4)? })
            })
            .optional()
    }

    pub fn rename_meeting_room(&self, id: i64, title: &str) -> Result<()> {
        let title: String = title.trim().chars().filter(|c| !c.is_control()).take(200).collect();
        self.db().execute("UPDATE meeting_rooms SET title = ?2 WHERE id = ?1", params![id, title])?;
        Ok(())
    }

    pub fn delete_meeting_room(&self, id: i64) -> Result<()> {
        self.delete_webinar(id)?;
        self.db().execute("DELETE FROM meeting_rooms WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooms() {
        let (s, u) = crate::store::test_store();
        let r = s.create_meeting_room(u.id, "  Wochenrunde\n ").unwrap();
        assert!(is_token(&r.token) && r.title == "Wochenrunde" && place(&r) == -r.id);
        assert_eq!(s.meeting_room(&r.token).unwrap(), Some(r.clone()));
        assert!(s.meeting_room("nope").unwrap().is_none());
        assert!(s.meeting_room(&new_token()).unwrap().is_none());
        assert!(!is_token(&r.token.to_uppercase()));
        s.rename_meeting_room(r.id, "Weekly").unwrap();
        assert_eq!(s.meeting_room(&r.token).unwrap().unwrap().title, "Weekly");
        s.delete_meeting_room(r.id).unwrap();
        assert!(s.meeting_room(&r.token).unwrap().is_none());
    }
}
