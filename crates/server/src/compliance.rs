//! Online archive and litigation hold for mailboxes.
//!
//! **Online archive**: a mailbox with an archive gets a folder *Online
//! Archive*; once a day, mail older than the set number of days moves from
//! its folders into the same folder path below it (not drafts, outbox,
//! deleted items or junk). The archive has a size limit of its own and
//! doesn't count towards the mailbox's quota. Its folders are ordinary
//! folders, so every mail app shows them. Turning the archive off keeps the
//! folders and mail; they count towards the quota again.
//!
//! **Litigation hold**: while a mailbox is on hold, whatever is deleted from
//! it for good — by the person, a mail app, emptying a folder, deleting a
//! folder or a retention policy — is copied into `held_items` first, out of
//! the person's sight. Admins search and export them (single `.eml` files or
//! one mbox). A mailbox on hold can't be deleted, and held items can only be
//! removed after the hold ends. Calendar, contacts, tasks and notes are held
//! like mail (their data as JSON). A message whose content is replaced (a
//! mail app takes its attachments out) is kept as it was, too; drafts aren't.
//!
//! The copying is done by the store's delete statements themselves
//! ([`hold_copy`]), in the same transaction.

use anyhow::{Result, anyhow, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::model::FolderClass;
use crate::store::{Store, now};

/// Messages moved per run, across all mailboxes.
const BATCH: i64 = 5_000;
pub const ROOT_NAME: &str = "Online Archive";
pub const ROOT_ROLE: &str = "online_archive";

/// Copies items about to be deleted when their mailbox is on hold: those
/// whose `column` (`i.id` or `i.folder_id`) is `?1`; `?2` time, `?3` writer.
/// Copies of shared things for mail apps aren't the person's own and stay out.
pub(crate) fn hold_copy(column: &str) -> String {
    format!(
        "INSERT INTO held_items (user_id, kind, folder, subject, sender, received, deleted_at, writer, data, mime, size) \
         SELECT i.user_id, i.kind, COALESCE(f.name, ''), i.subject, COALESCE(i.sender, ''), i.received, ?2, ?3, i.data, i.mime, i.size \
         FROM items i LEFT JOIN folders f ON f.id = i.folder_id WHERE {column} = ?1 \
         AND EXISTS (SELECT 1 FROM litigation_holds h WHERE h.user_id = i.user_id) AND i.folder_id NOT IN ({})",
        crate::store::MIRROR_FOLDERS
    )
}

/// Folders of online archives (excluded from the quota).
pub(crate) const ARCHIVE_FOLDERS: &str = "SELECT folder_id FROM online_archive_folders";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OnlineArchive {
    pub after_days: i64,
    /// MB, 0 = no limit.
    pub quota_mb: i64,
    pub since: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Hold {
    pub since: i64,
    pub by: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldItem {
    pub id: i64,
    pub kind: String,
    pub folder: String,
    pub subject: String,
    pub sender: String,
    pub received: i64,
    pub deleted_at: i64,
    pub writer: String,
    pub size: i64,
}

const HELD_COLUMNS: &str = "id, kind, folder, subject, sender, received, deleted_at, writer, size";

/// The sender as people read it (items keep it as JSON).
fn sender_text(raw: &str) -> String {
    match serde_json::from_str::<crate::model::Person>(raw) {
        Ok(p) if p.name.is_empty() => p.email,
        Ok(p) => format!("{} <{}>", p.name, p.email),
        Err(_) => raw.to_string(),
    }
}

fn held_row(r: &crate::db::Row) -> Result<HeldItem> {
    let sender: String = r.get(4)?;
    Ok(HeldItem { id: r.get(0)?, kind: r.get(1)?, folder: r.get(2)?, subject: r.get(3)?, sender: sender_text(&sender), received: r.get(5)?, deleted_at: r.get(6)?, writer: r.get(7)?, size: r.get(8)? })
}

impl Store {
    // ------------------------------------------------------------ archive

    pub fn online_archive(&self, user: i64) -> Result<Option<OnlineArchive>> {
        self.db_read()
            .query_row("SELECT after_days, quota_mb, since FROM online_archives WHERE user_id = ?1", [user], |r| Ok(OnlineArchive { after_days: r.get(0)?, quota_mb: r.get(1)?, since: r.get(2)? }))
            .optional()
    }

    /// Turns the archive on (or changes it), or off with `None`.
    pub fn set_online_archive(&self, user: i64, set: Option<(i64, i64)>) -> Result<()> {
        match set {
            Some((days, quota)) => {
                if !(1..=36_500).contains(&days) {
                    bail!("Move mail after 1 to 36500 days.");
                }
                if !(0..=10_000_000).contains(&quota) {
                    bail!("The archive size is up to 10,000,000 MB.");
                }
                let n = self.db().execute("UPDATE online_archives SET after_days = ?2, quota_mb = ?3 WHERE user_id = ?1", params![user, days, quota])?;
                if n == 0 {
                    self.db().execute("INSERT INTO online_archives (user_id, after_days, quota_mb, since) VALUES (?1, ?2, ?3, ?4)", params![user, days, quota, now()])?;
                }
                self.archive_root(user)?;
            }
            None => {
                let mut db = self.db();
                let tx = db.transaction()?;
                tx.execute("DELETE FROM online_archives WHERE user_id = ?1", [user])?;
                tx.execute("DELETE FROM online_archive_folders WHERE user_id = ?1", [user])?;
                tx.commit()?;
            }
        }
        Ok(())
    }

    /// Bytes in the archive's folders.
    pub fn archive_used(&self, user: i64) -> Result<i64> {
        self.db_read().query_row(
            &format!("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM items WHERE user_id = ?1 AND folder_id IN ({ARCHIVE_FOLDERS})"),
            [user],
            |r| r.get(0),
        )
    }

    fn live_folder(&self, id: i64) -> Result<Option<crate::store::Folder>> {
        Ok(self.folder(id)?.filter(|f| !f.deleted))
    }

    /// The archive's top folder, made when missing.
    pub fn archive_root(&self, user: i64) -> Result<crate::store::Folder> {
        let known: Option<i64> = self.db().query_row("SELECT folder_id FROM online_archive_folders WHERE user_id = ?1 AND source_id = 0", [user], |r| r.get(0)).optional()?;
        if let Some(id) = known
            && let Some(f) = self.live_folder(id)?
        {
            return Ok(f);
        }
        let root = self.folder_by_role(user, "msgfolderroot")?.ok_or_else(|| anyhow!("mailbox without root folder"))?;
        let f = match self.folders(user)?.into_iter().find(|f| f.parent_id == Some(root.id) && f.name == ROOT_NAME && !f.deleted) {
            Some(f) => f,
            None => self.create_folder(user, None, ROOT_NAME, FolderClass::Mail, "archive")?,
        };
        self.db().execute("DELETE FROM online_archive_folders WHERE user_id = ?1 AND source_id = 0", [user])?;
        self.db().execute("INSERT INTO online_archive_folders (folder_id, user_id, source_id) VALUES (?1, ?2, 0)", params![f.id, user])?;
        Ok(f)
    }

    /// The archive folder that mirrors `source` (same path below the
    /// archive's top folder), made when missing.
    fn archive_folder_for(&self, user: i64, source: i64) -> Result<i64> {
        let known: Option<i64> = self.db().query_row("SELECT folder_id FROM online_archive_folders WHERE user_id = ?1 AND source_id = ?2", params![user, source], |r| r.get(0)).optional()?;
        if let Some(id) = known
            && self.live_folder(id)?.is_some()
        {
            return Ok(id);
        }
        let all = self.folders(user)?;
        let src = all.iter().find(|f| f.id == source).ok_or_else(|| anyhow!("folder not found"))?;
        let parent = match src.parent_id.and_then(|p| all.iter().find(|f| f.id == p)) {
            Some(p) if p.role.as_deref() != Some("msgfolderroot") => self.archive_folder_for(user, p.id)?,
            _ => self.archive_root(user)?.id,
        };
        let id = match all.iter().find(|f| f.parent_id == Some(parent) && f.name.eq_ignore_ascii_case(&src.name) && !f.deleted) {
            Some(f) => f.id,
            None => self.create_folder(user, Some(parent), &src.name, FolderClass::Mail, "archive")?.id,
        };
        self.db().execute("DELETE FROM online_archive_folders WHERE user_id = ?1 AND source_id = ?2", params![user, source])?;
        self.db().execute("INSERT INTO online_archive_folders (folder_id, user_id, source_id) VALUES (?1, ?2, ?3)", params![id, user, source])?;
        Ok(id)
    }

    /// Moves old mail into the archives (all mailboxes, or one). Returns how
    /// many messages moved.
    pub fn run_online_archive(&self, only: Option<i64>, at: i64) -> Result<usize> {
        let list: Vec<(i64, i64, i64)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT user_id, after_days, quota_mb FROM online_archives ORDER BY user_id")?;
            st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        };
        let mut moved = 0usize;
        for (user, days, quota_mb) in list.into_iter().filter(|(u, _, _)| only.is_none_or(|o| o == *u)) {
            if moved as i64 >= BATCH {
                break;
            }
            let mut used = self.archive_used(user)?;
            let limit = quota_mb * 1024 * 1024;
            let rows: Vec<(i64, i64, i64)> = {
                let db = self.db_read();
                let st = db.prepare(&format!(
                    "SELECT i.id, i.folder_id, i.size FROM items i JOIN folders f ON f.id = i.folder_id WHERE i.user_id = ?1 AND i.kind = 'mail' AND f.deleted = 0 \
                     AND COALESCE(f.role, '') NOT IN ('drafts', 'outbox', 'deleteditems', 'junkemail', 'msgfolderroot') \
                     AND i.folder_id NOT IN ({ARCHIVE_FOLDERS}) AND i.folder_id NOT IN ({}) AND i.received < ?2 ORDER BY i.received LIMIT ?3",
                    crate::store::MIRROR_FOLDERS
                ))?;
                st.query_map(params![user, at - days * 86_400, BATCH - moved as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            };
            for (id, folder, size) in rows {
                if limit > 0 && used + size > limit {
                    tracing::warn!(user, "online archive is full");
                    break;
                }
                let target = self.archive_folder_for(user, folder)?;
                self.move_item(id, target, "archive")?;
                used += size;
                moved += 1;
            }
        }
        Ok(moved)
    }

    // ------------------------------------------------------------ hold

    pub fn hold(&self, user: i64) -> Result<Option<Hold>> {
        self.db_read().query_row("SELECT since, by_email, note FROM litigation_holds WHERE user_id = ?1", [user], |r| Ok(Hold { since: r.get(0)?, by: r.get(1)?, note: r.get(2)? })).optional()
    }

    /// Puts a mailbox on hold (or changes the note), or ends the hold.
    pub fn set_hold(&self, user: i64, note: Option<&str>, by: &str) -> Result<()> {
        match note {
            Some(n) => {
                let n: String = n.trim().chars().filter(|c| !c.is_control()).take(500).collect();
                let changed = self.db().execute("UPDATE litigation_holds SET note = ?2 WHERE user_id = ?1", params![user, n.clone()])?;
                if changed == 0 {
                    self.db().execute("INSERT INTO litigation_holds (user_id, since, by_email, note) VALUES (?1, ?2, ?3, ?4)", params![user, now(), by, n])?;
                }
            }
            None => {
                self.db().execute("DELETE FROM litigation_holds WHERE user_id = ?1", [user])?;
            }
        }
        Ok(())
    }

    /// Held items of a mailbox, newest deletion first; `q` searches subject,
    /// sender and folder.
    pub fn held_items(&self, user: i64, q: &str, offset: i64, limit: i64) -> Result<(Vec<HeldItem>, i64)> {
        let like = format!("%{}%", q.trim().to_lowercase());
        let db = self.db_read();
        let total: i64 = db.query_row(
            "SELECT COUNT(*) FROM held_items WHERE user_id = ?1 AND (LOWER(subject) LIKE ?2 OR LOWER(sender) LIKE ?2 OR LOWER(folder) LIKE ?2)",
            params![user, like.clone()],
            |r| r.get(0),
        )?;
        let st = db.prepare(&format!(
            "SELECT {HELD_COLUMNS} FROM held_items WHERE user_id = ?1 AND (LOWER(subject) LIKE ?2 OR LOWER(sender) LIKE ?2 OR LOWER(folder) LIKE ?2) ORDER BY deleted_at DESC, id DESC LIMIT ?3 OFFSET ?4"
        ))?;
        let rows = st.query_map(params![user, like, limit, offset], held_row)?;
        Ok((rows, total))
    }

    /// A held item's message (mail) or data (other items).
    pub fn held_content(&self, user: i64, id: i64) -> Result<Option<(HeldItem, Vec<u8>)>> {
        let db = self.db_read();
        db.query_row(&format!("SELECT {HELD_COLUMNS}, mime, data FROM held_items WHERE id = ?1 AND user_id = ?2"), params![id, user], |r| {
            let item = held_row(r)?;
            let mime: Option<Vec<u8>> = r.get(9)?;
            let data: Option<String> = r.get(10)?;
            Ok((item, mime.unwrap_or_else(|| data.unwrap_or_default().into_bytes())))
        })
        .optional()
    }

    /// Ids of a mailbox's held mail, oldest first (for the export).
    pub fn held_mail_ids(&self, user: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id FROM held_items WHERE user_id = ?1 AND kind = 'mail' ORDER BY received, id")?;
        st.query_map([user], |r| r.get(0))
    }

    /// Removes held items, only after the hold ended.
    pub fn delete_held_items(&self, user: i64) -> Result<u64> {
        if self.hold(user)?.is_some() {
            bail!("The mailbox is on hold.");
        }
        self.db().execute("DELETE FROM held_items WHERE user_id = ?1", [user])
    }
}

/// A message as it stands in an mbox file: a `From ` line that names `who`
/// and when it came, and `>From` quoting.
pub fn mbox(who: &str, received: i64, raw: &[u8]) -> Vec<u8> {
    let when = chrono::DateTime::from_timestamp(received, 0).map(|d| d.format("%a %b %e %H:%M:%S %Y").to_string()).unwrap_or_default();
    let mut out = Vec::with_capacity(raw.len() + 200);
    out.extend_from_slice(format!("From {who} {when}\n").as_bytes());
    for line in raw.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let unquoted = line.iter().position(|b| *b != b'>').is_some_and(|p| line[p..].starts_with(b"From "));
        if unquoted {
            out.push(b'>');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.push(b'\n');
    out
}

/// The held messages `ids` of a mailbox as one mbox file.
pub fn held_mbox(store: &Store, user: i64, ids: &[i64], put: crate::filebody::Put) -> Result<()> {
    for id in ids {
        if let Some((it, raw)) = store.held_content(user, *id)?
            && !put(mbox("MAILER-DAEMON", it.received, &raw))
        {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NewMail;

    fn mail(s: &Store, user: i64, folder: i64, subject: &str, received: i64) -> i64 {
        let raw = format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nFrom here on.\r\n");
        s.insert_mail(NewMail { user_id: user, folder_id: folder, mime: raw.as_bytes(), flags: 0, received, writer: "test" }).unwrap()
    }

    #[test]
    fn online_archive_moves_old_mail() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let u = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let projects = s.create_folder(u.id, Some(inbox.id), "Projekte", FolderClass::Mail, "t").unwrap();
        let drafts = s.folder_by_role(u.id, "drafts").unwrap().unwrap();
        let t = 1_800_000_000;
        let old = mail(&s, u.id, projects.id, "old", t - 400 * 86_400);
        let new = mail(&s, u.id, inbox.id, "new", t - 10 * 86_400);
        let draft = mail(&s, u.id, drafts.id, "draft", t - 400 * 86_400);
        let before = s.used_bytes(u.id).unwrap();
        s.set_online_archive(u.id, Some((365, 0))).unwrap();
        assert_eq!(s.run_online_archive(None, t).unwrap(), 1);
        let moved = s.item(old).unwrap().unwrap();
        let path = |id: i64| {
            let all = s.folders(u.id).unwrap();
            let mut names = Vec::new();
            let mut cur = all.iter().find(|f| f.id == id);
            while let Some(f) = cur.filter(|f| f.role.as_deref() != Some("msgfolderroot")) {
                names.push(f.name.clone());
                cur = f.parent_id.and_then(|p| all.iter().find(|x| x.id == p));
            }
            names.reverse();
            names.join("/")
        };
        assert_eq!(path(moved.folder_id), format!("{ROOT_NAME}/{}/Projekte", inbox.name));
        assert_eq!(s.item(new).unwrap().unwrap().folder_id, inbox.id);
        assert_eq!(s.item(draft).unwrap().unwrap().folder_id, drafts.id);
        // The archive doesn't count towards the quota.
        assert!(s.used_bytes(u.id).unwrap() < before && s.archive_used(u.id).unwrap() > 0);
        // A full archive takes nothing more.
        let old2 = mail(&s, u.id, inbox.id, "old2", t - 500 * 86_400);
        s.set_online_archive(u.id, Some((365, 0))).unwrap();
        s.db().execute("UPDATE online_archives SET quota_mb = 1", params![]).unwrap();
        s.db().execute("UPDATE items SET size = 2000000 WHERE id = ?1", [old2]).unwrap();
        assert_eq!(s.run_online_archive(None, t).unwrap(), 0);
        // Turned off: the folders stay and count again.
        s.set_online_archive(u.id, None).unwrap();
        assert_eq!(s.archive_used(u.id).unwrap(), 0);
        assert_eq!(s.item(old).unwrap().unwrap().folder_id, moved.folder_id);
    }

    #[test]
    fn hold_keeps_what_is_deleted() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let u = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let a = mail(&s, u.id, inbox.id, "before hold", 1000);
        s.delete_item(a, "test").unwrap();
        s.set_hold(u.id, Some("Case 42"), "admin@example.com").unwrap();
        assert_eq!(s.hold(u.id).unwrap().unwrap().note, "Case 42");
        let b = mail(&s, u.id, inbox.id, "Vertrag", 2000);
        s.delete_item(b, "imap").unwrap();
        let f = s.create_folder(u.id, None, "Alt", FolderClass::Mail, "t").unwrap();
        mail(&s, u.id, f.id, "in folder", 3000);
        s.delete_folder(f.id, "ews").unwrap();
        let junk = s.folder_by_role(u.id, "junkemail").unwrap().unwrap();
        mail(&s, u.id, junk.id, "spam", 4000);
        s.empty_folder(junk.id, false, "web").unwrap();
        let (list, total) = s.held_items(u.id, "", 0, 50).unwrap();
        assert_eq!(total, 3);
        assert_eq!(list.iter().map(|h| h.subject.as_str()).collect::<Vec<_>>(), ["spam", "in folder", "Vertrag"]);
        assert_eq!(s.held_items(u.id, "vertr", 0, 50).unwrap().1, 1);
        let (h, raw) = s.held_content(u.id, list[2].id).unwrap().unwrap();
        assert_eq!((h.folder.as_str(), h.writer.as_str()), (inbox.name.as_str(), "imap"));
        assert!(String::from_utf8_lossy(&raw).contains("Subject: Vertrag"));
        // The mbox quotes body lines starting with "From ".
        let mut mb = Vec::new();
        held_mbox(&s, u.id, &s.held_mail_ids(u.id).unwrap(), &mut |piece| {
            mb.extend(piece);
            true
        })
        .unwrap();
        let text = String::from_utf8_lossy(&mb);
        assert_eq!(text.matches("\nFrom MAILER-DAEMON").count() + usize::from(text.starts_with("From MAILER-DAEMON")), 3);
        assert!(text.contains(">From here on."));
        // Written over or emptied of its attachments: kept as it was. A draft
        // isn't, but what is only now declared one is.
        let c = mail(&s, u.id, inbox.id, "Rechnung", 5000);
        s.replace_mime(c, b"Subject: nichts\r\n\r\n", "ews").unwrap();
        assert_eq!(s.held_items(u.id, "rechnung", 0, 50).unwrap().1, 1);
        let d = mail(&s, u.id, inbox.id, "Mahnung", 6000);
        s.update_flags(d, crate::model::flags::DRAFT, 0, None, "imap").unwrap();
        s.replace_mime(d, b"Subject: Mahnung 2\r\n\r\n", "web").unwrap();
        s.replace_mime(d, b"Subject: Mahnung 3\r\n\r\n", "web").unwrap();
        let (list, total) = s.held_items(u.id, "mahnung", 0, 50).unwrap();
        assert_eq!((total, list[0].subject.as_str(), list[0].size), (1, "Mahnung", s.held_content(u.id, list[0].id).unwrap().unwrap().1.len() as i64));
        // Held: no deleting the account or the held items.
        assert!(s.delete_user(u.id).is_err());
        assert!(s.delete_held_items(u.id).is_err());
        s.set_hold(u.id, None, "").unwrap();
        assert_eq!(s.delete_held_items(u.id).unwrap(), 5);
    }
}
