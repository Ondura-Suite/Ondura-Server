//! Retention policies: how long mail and files stay before the server
//! removes them. Deleted Items and Junk count from when a message is first
//! seen there (the daily run notes it), every other mail folder from the date
//! the message was received. Calendar, contacts, tasks and notes are not
//! touched. In Files, items in a recycle bin count from when they were
//! deleted, previous versions of a file from when they were replaced.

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
    /// Items in the recycle bins of Files and libraries.
    pub bin_days: u32,
    /// Previous versions of files.
    pub version_days: u32,
}

/// Most messages removed per folder kind and run, so a first run on a
/// large server is spread over a few days.
const BATCH: i64 = 20_000;

impl Retention {
    /// Until an admin sets a policy: items in the recycle bins of Files and
    /// libraries are kept for 30 days, everything else forever.
    pub fn standard() -> Retention {
        Retention { bin_days: 30, ..Default::default() }
    }

    pub fn is_off(&self) -> bool {
        self.deleted_days == 0 && self.junk_days == 0 && self.mail_days == 0 && self.bin_days == 0 && self.version_days == 0
    }
}

/// What the file part of a run removed: (drive, item) of files whose
/// contents are gone, and (drive, item, version) of versions.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FilesRemoved {
    pub items: usize,
    pub files: Vec<(i64, i64)>,
    pub versions: Vec<(i64, i64, i64)>,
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
            let old: Vec<(i64, i64)> = self.db_read().query_all(
                "SELECT i.id, i.folder_id FROM items i JOIN folders f ON f.id = i.folder_id JOIN retention_seen s ON s.item_id = i.id WHERE f.role = ?1 AND i.kind = 'mail' AND s.seen < ?2 ORDER BY s.seen LIMIT ?3",
                params![role, at - days as i64 * 86_400, BATCH],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            // What somebody took out of there meanwhile stays.
            for (id, folder) in old {
                removed += usize::from(self.delete_item_in(id, folder, "retention")?);
            }
        }
        if r.mail_days > 0 {
            let old: Vec<(i64, i64)> = self.db_read().query_all(
                "SELECT i.id, i.folder_id FROM items i JOIN folders f ON f.id = i.folder_id WHERE i.kind = 'mail' AND COALESCE(f.role, '') NOT IN ('deleteditems', 'junkemail', 'drafts', 'outbox') AND i.received < ?1 ORDER BY i.received LIMIT ?2",
                params![at - r.mail_days as i64 * 86_400, BATCH],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            for (id, folder) in old {
                removed += usize::from(self.delete_item_in(id, folder, "retention")?);
            }
        }
        // Notes about messages that are gone or moved out.
        self.db().execute(
            "DELETE FROM retention_seen WHERE NOT EXISTS (SELECT 1 FROM items i JOIN folders f ON f.id = i.folder_id WHERE i.id = retention_seen.item_id AND f.role IN ('deleteditems', 'junkemail'))",
            params![],
        )?;
        Ok(removed)
    }

    /// Apply the file part of a policy at `at`. The caller removes the
    /// returned contents from disk.
    pub fn apply_file_retention(&self, r: &Retention, at: i64) -> Result<FilesRemoved> {
        let mut out = FilesRemoved::default();
        if r.version_days > 0 {
            out.versions = {
                let db = self.db_read();
                let st = db.prepare("SELECT i.drive_id, v.item_id, v.id FROM drive_file_versions v JOIN drive_items i ON i.id = v.item_id WHERE v.created < ?1 ORDER BY v.created LIMIT ?2")?;
                st.query_map(params![at - r.version_days as i64 * 86_400, BATCH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            };
            for (_, _, v) in &out.versions {
                self.delete_file_version(*v)?;
            }
        }
        if r.bin_days > 0 {
            let roots: Vec<(i64, i64)> = {
                let db = self.db_read();
                let st = db.prepare("SELECT drive_id, id FROM drive_items WHERE trashed = 1 AND trashed_at < ?1 ORDER BY trashed_at LIMIT ?2")?;
                st.query_map(params![at - r.bin_days as i64 * 86_400, BATCH], |r| Ok((r.get(0)?, r.get(1)?)))?
            };
            for (drive, id) in roots {
                // Gone already with a folder removed before it, or brought
                // back by somebody meanwhile.
                let Some(files) = self.delete_from_bin(id)? else { continue };
                out.items += 1;
                out.files.extend(files.into_iter().map(|f| (drive, f)));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemKind;

    #[test]
    fn what_was_taken_out_meanwhile_stays() {
        let (s, u) = crate::store::test_store();
        let folder = |role: &str| s.folder_by_role(u.id, role).unwrap().unwrap().id;
        let (trash, inbox) = (folder("deleteditems"), folder("inbox"));
        let mail = s.insert_mail(crate::store::NewMail { user_id: u.id, folder_id: trash, mime: b"Subject: x\r\n\r\nHallo\r\n", flags: 0, received: 1, writer: "test" }).unwrap();
        s.move_item(mail, inbox, "web").unwrap();
        assert!(!s.delete_item_in(mail, trash, "retention").unwrap() && s.item(mail).unwrap().is_some());
        assert!(s.delete_item_in(mail, inbox, "retention").unwrap() && s.item(mail).unwrap().is_none());
        assert!(!s.delete_item_in(mail, inbox, "retention").unwrap());
        // The same for files, with the folder they are in.
        let drive = s.ensure_personal_drive(u.id).unwrap();
        let old = s.create_drive_folder(drive, None, "Alt", u.id).unwrap();
        let file = s.create_drive_file(drive, Some(old), "a.txt", 1, "text/plain", u.id).unwrap();
        s.set_file_text(file, 1, "Angebot").unwrap();
        s.trash_item(old, u.id).unwrap();
        s.restore_item(old).unwrap();
        assert_eq!((s.delete_from_bin(old).unwrap(), s.delete_from_bin(file).unwrap()), (None, None));
        assert!(s.drive_item(file).unwrap().is_some());
        s.trash_item(old, u.id).unwrap();
        assert_eq!(s.delete_from_bin(file).unwrap(), Some(vec![file]));
        // What it says goes with it.
        assert_eq!(s.file_text(file).unwrap(), None);
        assert_eq!(s.delete_from_bin(old).unwrap(), Some(vec![]));
        assert_eq!(s.delete_from_bin(old).unwrap(), None);
    }

    #[test]
    fn texts_of_files_that_are_gone() {
        let (s, u) = crate::store::test_store();
        let drive = s.ensure_personal_drive(u.id).unwrap();
        let file = s.create_drive_file(drive, None, "a.txt", 1, "text/plain", u.id).unwrap();
        for item in [file, file + 1_000, file + 1_001] {
            s.set_file_text(item, 1, "Angebot").unwrap();
        }
        s.prune_file_text().unwrap();
        let texts = [file, file + 1_000, file + 1_001].map(|i| s.file_text(i).unwrap());
        assert_eq!(texts, [Some("angebot".into()), None, None]);
    }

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
        let r = Retention { deleted_days: 30, junk_days: 14, mail_days: 365, ..Default::default() };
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

    #[test]
    fn files_go_after_their_time() {
        let (s, u) = crate::store::test_store();
        let d = s.ensure_personal_drive(u.id).unwrap();
        let day = 86_400;
        let t0 = 2_000_000_000;
        let folder = s.create_drive_folder(d, None, "Alt", u.id).unwrap();
        let inner = s.create_drive_file(d, Some(folder), "in.txt", 3, "text/plain", u.id).unwrap();
        let fresh = s.create_drive_file(d, None, "neu.txt", 3, "text/plain", u.id).unwrap();
        let kept = s.create_drive_file(d, None, "bleibt.txt", 3, "text/plain", u.id).unwrap();
        s.trash_item(folder, u.id).unwrap();
        s.trash_item(fresh, u.id).unwrap();
        s.db().execute("UPDATE drive_items SET trashed_at = ?1 WHERE id = ?2", params![t0 - 40 * day, folder]).unwrap();
        s.db().execute("UPDATE drive_items SET trashed_at = ?1 WHERE id = ?2", params![t0 - 5 * day, fresh]).unwrap();
        let old_v = s.snapshot_file_version(kept, u.id).unwrap().unwrap();
        let new_v = s.snapshot_file_version(kept, u.id).unwrap().unwrap();
        s.db().execute("UPDATE drive_file_versions SET created = ?1 WHERE id = ?2", params![t0 - 100 * day, old_v]).unwrap();
        s.db().execute("UPDATE drive_file_versions SET created = ?1 WHERE id = ?2", params![t0 - day, new_v]).unwrap();
        // Off: nothing happens.
        assert_eq!(s.apply_file_retention(&Retention::default(), t0).unwrap(), FilesRemoved::default());
        let r = Retention { bin_days: 30, version_days: 90, ..Default::default() };
        let out = s.apply_file_retention(&r, t0).unwrap();
        assert_eq!((out.items, out.files, out.versions), (1, vec![(d, inner)], vec![(d, kept, old_v)]));
        assert!(s.drive_item(folder).unwrap().is_none() && s.drive_item(inner).unwrap().is_none());
        assert!(s.drive_item(fresh).unwrap().is_some() && s.drive_item(kept).unwrap().is_some());
        assert_eq!(s.item_versions(kept).unwrap().iter().map(|v| v.id).collect::<Vec<_>>(), [new_v]);
        // Mail retention leaves files alone, and the other way round.
        assert!(!r.is_off());
        assert_eq!(s.apply_retention(&r, t0 + 400 * day).unwrap(), 0);
    }
}
