//! Room details: where a room is, how many people it seats and what it is
//! equipped with. Used by the room finder when booking a meeting.

use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoomInfo {
    pub building: String,
    pub floor: String,
    /// Seats; 0 when not set.
    pub capacity: u32,
    /// Free-form equipment list ("Beamer", "Video conference", …).
    pub equipment: Vec<String>,
    /// Longest meeting the room accepts, in minutes (0: no limit).
    pub max_minutes: u32,
    /// How many days ahead the room can be booked (0: no limit).
    pub window_days: u32,
    /// Addresses or `@domain`s allowed to book; empty: everyone.
    pub bookers: Vec<String>,
}

impl RoomInfo {
    /// Trim the fields, cap lengths and drop empty or repeated equipment.
    pub fn cleaned(mut self) -> RoomInfo {
        let cap = |s: &str, n: usize| s.trim().chars().take(n).collect::<String>();
        self.building = cap(&self.building, 80);
        self.floor = cap(&self.floor, 40);
        self.capacity = self.capacity.min(10_000);
        let mut seen = Vec::<String>::new();
        for e in &self.equipment {
            let e = cap(e, 40);
            if !e.is_empty() && !seen.iter().any(|x| x.eq_ignore_ascii_case(&e)) && seen.len() < 20 {
                seen.push(e);
            }
        }
        self.equipment = seen;
        self.max_minutes = self.max_minutes.min(7 * 24 * 60);
        self.window_days = self.window_days.min(3650);
        let mut bookers = Vec::<String>::new();
        for b in &self.bookers {
            let b = b.trim().to_ascii_lowercase();
            if b.contains('@') && b.len() <= 254 && !b.contains(char::is_whitespace) && !bookers.contains(&b) && bookers.len() < 200 {
                bookers.push(b);
            }
        }
        self.bookers = bookers;
        self
    }

    /// Why the room turns a booking down, if it does: too long, too far
    /// ahead, or the organizer may not book it. `None` when the policy allows
    /// it (conflicts are checked separately).
    pub fn refusal(&self, organizer: &str, start: i64, end: i64, now: i64) -> Option<String> {
        if self.max_minutes > 0 && end - start > self.max_minutes as i64 * 60 {
            return Some(format!("This room can be booked for at most {} minutes.", self.max_minutes));
        }
        if self.window_days > 0 && start > now + self.window_days as i64 * 86_400 {
            return Some(format!("This room can be booked at most {} days ahead.", self.window_days));
        }
        let org = organizer.to_ascii_lowercase();
        let domain = org.split_once('@').map(|(_, d)| format!("@{d}")).unwrap_or_default();
        if !self.bookers.is_empty() && !self.bookers.iter().any(|b| *b == org || *b == domain) {
            return Some("You are not allowed to book this room.".into());
        }
        None
    }

    /// Whether the room fits a booking: in `building` (if given), with at
    /// least `seats` seats (rooms without a capacity always match) and all of
    /// `needs` among its equipment.
    pub fn fits(&self, building: &str, seats: u32, needs: &[String]) -> bool {
        (building.is_empty() || self.building.eq_ignore_ascii_case(building))
            && (self.capacity == 0 || self.capacity >= seats)
            && needs.iter().all(|n| self.equipment.iter().any(|e| e.eq_ignore_ascii_case(n)))
    }
}

impl Store {
    pub fn room_info(&self, user_id: i64) -> Result<RoomInfo> {
        let data: Option<String> = self.db().query_row("SELECT data FROM room_info WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()?;
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or_default())
    }

    /// Details of every room that has any, by account id.
    pub fn room_infos(&self) -> Result<HashMap<i64, RoomInfo>> {
        let db = self.db();
        let st = db.prepare("SELECT user_id, data FROM room_info")?;
        let rows: Vec<(i64, String)> = st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.into_iter().filter_map(|(id, d)| serde_json::from_str(&d).ok().map(|i| (id, i))).collect())
    }

    pub fn set_room_info(&self, user_id: i64, info: &RoomInfo) -> Result<()> {
        let data = serde_json::to_string(info)?;
        self.db().execute(
            "INSERT INTO room_info (user_id, data, updated) VALUES (?1, ?2, ?3) \
             ON CONFLICT (user_id) DO UPDATE SET data = excluded.data, updated = excluded.updated",
            params![user_id, &data, now()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_details_are_cleaned_and_matched() {
        let info = RoomInfo { building: " Haus A ".into(), floor: "2".into(), capacity: 8, equipment: vec!["Beamer".into(), " beamer".into(), "".into(), "Video".into()], ..Default::default() }.cleaned();
        assert_eq!(info.building, "Haus A");
        assert_eq!(info.equipment, vec!["Beamer", "Video"]);
        assert!(info.fits("", 8, &[]));
        assert!(info.fits("haus a", 4, &["video".into()]));
        assert!(!info.fits("Haus B", 4, &[]));
        assert!(!info.fits("", 9, &[]));
        assert!(!info.fits("", 2, &["Whiteboard".into()]));
        assert!(RoomInfo::default().fits("", 50, &[]));
    }

    #[test]
    fn booking_policy() {
        let r = RoomInfo { max_minutes: 120, window_days: 30, bookers: vec![" Chef@Firma.de ".into(), "@team.de".into(), "nonsense".into()], ..Default::default() }.cleaned();
        assert_eq!(r.bookers, vec!["chef@firma.de", "@team.de"]);
        let now = 1_000_000;
        assert!(r.refusal("chef@firma.de", now + 3600, now + 3600 + 7200, now).is_none());
        assert!(r.refusal("anna@team.de", now, now + 3600, now).is_none());
        assert!(r.refusal("x@firma.de", now, now + 3600, now).unwrap().contains("not allowed"));
        assert!(r.refusal("chef@firma.de", now, now + 7201, now).unwrap().contains("120 minutes"));
        assert!(r.refusal("chef@firma.de", now + 31 * 86_400, now + 31 * 86_400 + 60, now).unwrap().contains("30 days"));
        assert!(RoomInfo::default().refusal("a@b.de", now + 999 * 86_400, now + 999 * 86_400 + 86_400 * 3, now).is_none());
    }
}
