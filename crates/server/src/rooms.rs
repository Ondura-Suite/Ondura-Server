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
        self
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
        let info = RoomInfo { building: " Haus A ".into(), floor: "2".into(), capacity: 8, equipment: vec!["Beamer".into(), " beamer".into(), "".into(), "Video".into()] }.cleaned();
        assert_eq!(info.building, "Haus A");
        assert_eq!(info.equipment, vec!["Beamer", "Video"]);
        assert!(info.fits("", 8, &[]));
        assert!(info.fits("haus a", 4, &["video".into()]));
        assert!(!info.fits("Haus B", 4, &[]));
        assert!(!info.fits("", 9, &[]));
        assert!(!info.fits("", 2, &["Whiteboard".into()]));
        assert!(RoomInfo::default().fits("", 50, &[]));
    }
}
