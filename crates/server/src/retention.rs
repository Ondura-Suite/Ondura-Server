//! Retention policies: how long mail stays before the server removes it.
//! Deleted Items and Junk count from when a message is first seen there
//! (the daily run notes it), every other mail folder from the date the
//! message was received. Calendar, contacts, tasks and notes are not
//! touched.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::db::params;
use crate::store::Store;

/// Days to keep; 0 keeps forever.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Retention {
    pub deleted_days: u32,
    pub junk_days: u32,
    /// Mail in all other folders (inbox, sent, archive, own folders).
    pub mail_days: u32,
}

/// Most messages removed per folder kind and run, so a first run on a
/// large server is spread over a few days.
const BATCH: i64 = 20_000;

impl Retention {
    pub fn is_off(&self) -> bool {
        self.deleted_days == 0 && self.junk_days == 0 && self.mail_days == 0
    }
}

impl Store {
    /// Apply a policy at `at`; returns how many messages were removed.
    pub fn apply_retention(&self, r: &Retention, at: i64) -> Result<usize> {
        let mut removed = 0;
        for (role, days) in [("deleteditems", r.deleted_days), ("junkemail", r.junk_days)] {
            // Note when messages arrived in the folder; forget those that left.
            {
                let db = self.db();
                db.execute(
                    "INSERT INTO retention_seen (item_id, seen) SELECT i.id, ?2 FROM items i JOIN folders f ON f.id = i.folder_id WHERE f.role = ?1 AND i.kind = 'mail' AND NOT EXISTS (SELECT 1 FROM retention_seen s WHERE s.item_id = i.id)",
                    params![role, at],
                )?;
            }
            if days == 0 {
                continue;
            }
            let ids: Vec<i64> = {
                let db = self.db();
                let st = db.prepare(
                    "SELECT i.id FROM items i JOIN folders f ON f.id = i.folder_id JOIN retention_seen s ON s.item_id = i.id WHERE f.role = ?1 AND i.kind = 'mail' AND s.seen < ?2 ORDER BY s.seen LIMIT ?3",
                )?;
                st.query_map(params![role, at - days as i64 * 86_400, BATCH], |r| r.get(0))?
            };
            for id in ids {
                self.delete_item(id, "retention")?;
                removed += 1;
            }
        }
        if r.mail_days > 0 {
            let ids: Vec<i64> = {
                let db = self.db();
                let st = db.prepare(
                    "SELECT i.id FROM items i JOIN folders f ON f.id = i.folder_id WHERE i.kind = 'mail' AND COALESCE(f.role, '') NOT IN ('deleteditems', 'junkemail', 'drafts', 'outbox') AND i.received < ?1 ORDER BY i.received LIMIT ?2",
                )?;
                st.query_map(params![at - r.mail_days as i64 * 86_400, BATCH], |r| r.get(0))?
            };
            for id in ids {
                self.delete_item(id, "retention")?;
                removed += 1;
            }
        }
        // Notes about messages that are gone or moved out.
        self.db().execute(
            "DELETE FROM retention_seen WHERE NOT EXISTS (SELECT 1 FROM items i JOIN folders f ON f.id = i.folder_id WHERE i.id = retention_seen.item_id AND f.role IN ('deleteditems', 'junkemail'))",
            params![],
        )?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemKind;

    #[test]
    fn mail_goes_after_its_time() {
        let (s, u) = crate::store::test_store();
        let folder = |role: &str| s.folder_by_role(u.id, role).unwrap().unwrap().id;
        let put = |f: i64, received: i64| {
            let raw = b"From: a@example.com\r\nSubject: x\r\n\r\nHallo\r\n";
            s.insert_mail(crate::store::NewMail { user_id: u.id, folder_id: f, mime: raw, flags: 0, received, writer: "test" }).unwrap()
        };
        let day = 86_400;
        let t0 = 2_000_000_000;
        let old_inbox = put(folder("inbox"), t0 - 400 * day);
        let new_inbox = put(folder("inbox"), t0 - 10 * day);
        let old_draft = put(folder("drafts"), t0 - 400 * day);
        // An old message that only now lands in Deleted Items stays its 30 days.
        let trashed = put(folder("deleteditems"), t0 - 400 * day);
        let junk = put(folder("junkemail"), t0 - day);
        let r = Retention { deleted_days: 30, junk_days: 14, mail_days: 365 };
        assert_eq!(s.apply_retention(&r, t0).unwrap(), 1);
        assert!(s.item(old_inbox).unwrap().is_none());
        assert!(s.item(new_inbox).unwrap().is_some() && s.item(old_draft).unwrap().is_some() && s.item(trashed).unwrap().is_some());
        assert_eq!(s.apply_retention(&r, t0 + 15 * day).unwrap(), 1);
        assert!(s.item(junk).unwrap().is_none());
        // Taken out of Deleted Items in time, it stays.
        let kept = put(folder("deleteditems"), t0);
        s.apply_retention(&r, t0 + 15 * day).unwrap();
        s.move_item(kept, folder("inbox"), "test").unwrap();
        assert_eq!(s.apply_retention(&r, t0 + 31 * day).unwrap(), 1);
        assert!(s.item(trashed).unwrap().is_none() && s.item(kept).unwrap().is_some());
        // Off means nothing changes; other kinds of items are never touched.
        assert!(Retention::default().is_off());
        let cal = s.folder_by_role(u.id, "calendar").unwrap().unwrap().id;
        let ev = s.insert_pim(u.id, cal, ItemKind::Event, "{}", Some("x"), "test").unwrap();
        s.db().execute("UPDATE items SET received = 0 WHERE id = ?1", [ev]).unwrap();
        s.apply_retention(&r, t0 + 400 * day).unwrap();
        assert!(s.item(ev).unwrap().is_some());
    }
}
