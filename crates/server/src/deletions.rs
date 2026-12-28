//! Notices about many deleted files: when a lot of files of a drive go to
//! the recycle bin in a short time, somebody is told by mail. It may have
//! been a mistake, or a computer whose sync folder was damaged, and the
//! recycle bin only keeps them for a while.
//!
//! In a personal drive the owner gets the mail, whoever deleted the files; in
//! a library everybody who deleted that many gets one about their own. Files
//! in a deleted folder count like files deleted one by one, and what was
//! brought back doesn't count any more. A computer deletes files one after
//! the other, so the mail waits until it is quiet ([`QUIET`]), but not for
//! long ([`LONGEST`]).

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;

use crate::app::Shared;
use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

/// So many files deleted within a day are worth a mail.
pub const MANY: i64 = 50;
/// Seconds without another deletion before the mail goes out.
const QUIET: i64 = 180;
/// Seconds after which it goes out while files are still being deleted.
const LONGEST: i64 = 900;
/// Seconds between two mails about the same drive to the same person.
const PAUSE: i64 = 3600;
const DAY: i64 = 86_400;
/// Names listed in a mail.
const NAMES: i64 = 8;

/// When files of a drive were deleted that nobody was told about yet: the
/// first and the last time. `None` until the drives from before the start
/// were read from the database.
static TOUCHED: Mutex<Option<HashMap<i64, (i64, i64)>>> = Mutex::new(None);

/// Something in this drive went to the recycle bin.
pub(crate) fn note(drive: i64) {
    let at = now();
    if let Some(touched) = TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        touched.entry(drive).or_insert((at, at)).1 = at;
    }
}

/// Files somebody deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub drive: i64,
    pub drive_name: String,
    pub personal: bool,
    /// Who gets the mail.
    pub user: i64,
    pub files: i64,
    pub last: i64,
    /// Some of what was deleted, folders first.
    pub names: Vec<String>,
}

impl Store {
    /// Drives with something deleted after `since`, with the first and the
    /// last time.
    fn drives_deleted_in(&self, since: i64) -> Result<Vec<(i64, (i64, i64))>> {
        self.db_read().query_all(
            "SELECT drive_id, MIN(trashed_at), MAX(trashed_at) FROM drive_items WHERE trashed = 1 AND trashed_at > ?1 GROUP BY drive_id",
            [since],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
        )
    }

    /// Who is to be told now about deleted files of a drive, and whether to
    /// look again: somebody got a mail a short time ago.
    pub fn many_deleted(&self, drive: i64, at: i64) -> Result<(Vec<Deleted>, bool)> {
        let db = self.db_read();
        let Some((kind, name, owner)) = db
            .query_row("SELECT kind, name, owner_id FROM drives WHERE id = ?1", [drive], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
            .optional()?
        else {
            return Ok((Vec::new(), false));
        };
        let personal = kind == "personal";
        let people: Vec<i64> = if personal {
            vec![owner]
        } else {
            db.query_all("SELECT DISTINCT updated_by FROM drive_items WHERE drive_id = ?1 AND trashed = 1 AND trashed_at > ?2", [drive, at - DAY], |r| r.get(0))?
        };
        let (mut out, mut later) = (Vec::new(), false);
        for user in people {
            let told: Option<i64> = db.query_row("SELECT last_sent FROM drive_delete_notices WHERE drive_id = ?1 AND user_id = ?2", [drive, user], |r| r.get(0)).optional()?;
            if told.is_some_and(|t| t > at - PAUSE) {
                later = true;
                continue;
            }
            let since = told.unwrap_or(0).max(at - DAY);
            // Everybody's in a personal drive.
            let by = if personal { 0 } else { user };
            let (files, last): (i64, Option<i64>) = db.query_row(
                "WITH RECURSIVE sub(id, kind, at) AS (\
                   SELECT id, kind, trashed_at FROM drive_items WHERE drive_id = ?1 AND trashed = 1 AND trashed_at > ?2 AND (?3 = 0 OR updated_by = ?3) \
                   UNION ALL SELECT d.id, d.kind, sub.at FROM drive_items d JOIN sub ON d.parent_id = sub.id WHERE d.trashed = 0) \
                 SELECT COUNT(*), MAX(at) FROM sub WHERE kind != 'folder'",
                [drive, since, by],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if files < MANY {
                continue;
            }
            let names = db.query_all(
                "SELECT name FROM drive_items WHERE drive_id = ?1 AND trashed = 1 AND trashed_at > ?2 AND (?3 = 0 OR updated_by = ?3) \
                 ORDER BY CASE kind WHEN 'folder' THEN 0 ELSE 1 END, trashed_at DESC, id DESC LIMIT ?4",
                [drive, since, by, NAMES],
                |r| r.get(0),
            )?;
            out.push(Deleted { drive, drive_name: name.clone(), personal, user, files, last: last.unwrap_or(at), names });
        }
        Ok((out, later))
    }

    fn told_about_deleted(&self, d: &Deleted, at: i64) -> Result<()> {
        self.db().execute(
            "INSERT INTO drive_delete_notices (drive_id, user_id, last_sent) VALUES (?1, ?2, ?3) ON CONFLICT (drive_id, user_id) DO UPDATE SET last_sent = excluded.last_sent",
            params![d.drive, d.user, at],
        )?;
        Ok(())
    }
}

/// The drives where it is quiet again, or that waited long enough.
fn due(touched: &mut HashMap<i64, (i64, i64)>, at: i64) -> Vec<i64> {
    let drives: Vec<i64> = touched.iter().filter(|(_, (first, last))| at - last >= QUIET || at - first >= LONGEST).map(|(d, _)| *d).collect();
    for d in &drives {
        touched.remove(d);
    }
    drives
}

/// Send the mails that are due (run every few minutes).
pub async fn notify(app: &Shared) {
    let at = now();
    // What was deleted shortly before the server started. (And from here on,
    // while the database is asked.)
    let first = {
        let mut touched = TOUCHED.lock().unwrap_or_else(|e| e.into_inner());
        let first = touched.is_none();
        touched.get_or_insert_default();
        first
    };
    if first {
        let before = app.store.drives_deleted_in(at - DAY);
        let mut touched = TOUCHED.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(before) = before else {
            *touched = None;
            return;
        };
        for (drive, (first, last)) in before {
            let t = touched.get_or_insert_default().entry(drive).or_insert((first, last));
            *t = (t.0.min(first), t.1.max(last));
        }
    }
    let drives = TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(|t| due(t, at)).unwrap_or_default();
    for drive in drives {
        let (many, later) = match app.store.many_deleted(drive, at) {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!("looking for deleted files failed: {e:#}");
                (Vec::new(), true)
            }
        };
        if later {
            note(drive);
        }
        for d in many {
            tell(app, &d, at).await;
        }
    }
}

async fn tell(app: &Shared, d: &Deleted, at: i64) {
    let Ok(Some(user)) = app.store.user(d.user) else { return };
    if !user.enabled || !user.mailbox {
        return;
    }
    // Marked first, so a failure doesn't repeat the mail every few minutes.
    if app.store.told_about_deleted(d, at).is_err() {
        return;
    }
    let settings = app.store.settings(d.user).unwrap_or_default();
    let tz: chrono_tz::Tz = settings.time_zone.as_deref().and_then(|t| t.parse().ok()).or_else(|| app.cfg.time_zone.parse().ok()).unwrap_or(chrono_tz::UTC);
    let de = settings.language.as_deref().unwrap_or("en").starts_with("de");
    let (subject, text, html) = render(d, app.retention().bin_days, de, &format!("https://{}", app.hostname()), tz);
    let (name, from) = crate::quarantine::sender(app);
    let raw = crate::digest::message_from(app, &user, &name, &from, &subject, &text, &html);
    if let Err(e) = crate::smtp::delivery::deliver(app, d.user, &raw, Default::default()).await {
        tracing::warn!("notice about deleted files for {} failed: {e:#}", user.email);
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Subject, plain text and HTML of a mail.
fn render(d: &Deleted, bin_days: u32, de: bool, base: &str, tz: chrono_tz::Tz) -> (String, String, String) {
    let n = d.files;
    let last = chrono::DateTime::from_timestamp(d.last, 0).unwrap_or_default().with_timezone(&tz);
    let last = if de { last.format("%d.%m.%Y um %H:%M").to_string() } else { last.format("%Y-%m-%d at %H:%M").to_string() };
    let subject = if de { format!("{n} Dateien wurden gelöscht") } else { format!("{n} files were deleted") };
    let lead = match (de, d.personal) {
        (true, true) => format!("In deinem Ondura Drive sind viele Dateien gelöscht worden: {n} Stück, zuletzt am {last}."),
        (true, false) => format!("Mit deinem Konto sind in „{}“ viele Dateien gelöscht worden: {n} Stück, zuletzt am {last}.", d.drive_name),
        (false, true) => format!("Many files were deleted in your Ondura Drive: {n}, the last on {last}."),
        (false, false) => format!("Many files were deleted in “{}” with your account: {n}, the last on {last}.", d.drive_name),
    };
    let calm = if de { "Warst du das, musst du nichts tun." } else { "If this was you, there is nothing to do." };
    let help = match (de, bin_days) {
        (true, 0) => "Wenn nicht, hol sie aus dem Papierkorb zurück. Sieh auch auf deinen Computern nach, ob in Ondura Drive etwas nicht stimmt.".to_string(),
        (true, days) => format!("Wenn nicht, hol sie aus dem Papierkorb zurück: Dort bleiben sie {days} Tage. Sieh auch auf deinen Computern nach, ob in Ondura Drive etwas nicht stimmt."),
        (false, 0) => "If not, bring them back from the recycle bin. Also check on your computers whether something is wrong in Ondura Drive.".to_string(),
        (false, days) => format!("If not, bring them back from the recycle bin, where they stay for {days} days. Also check on your computers whether something is wrong in Ondura Drive."),
    };
    let (h_what, h_open) = if de { ("Darunter:", "Papierkorb öffnen") } else { ("Among them:", "Open recycle bin") };
    let open = if d.personal { format!("{base}/files?v=trash") } else { format!("{base}/sites/{}?v=trash", d.drive) };
    let list: String = d.names.iter().map(|n| format!("- {n}\n")).collect();
    let text = format!("{subject}\n\n{lead}\n{calm} {help}\n\n{h_what}\n{list}\n{h_open}: {open}\n");
    let items: String = d.names.iter().map(|n| format!("<li style=\"overflow-wrap:anywhere\">{}</li>", esc(n))).collect();
    let html = format!(
        "<div style=\"font-family:-apple-system,Segoe UI,Roboto,Helvetica,Arial,sans-serif;max-width:640px;color:#10162e\"><h1 style=\"font-size:20px;color:#2b55db\">{}</h1>\
         <p style=\"color:#3a4360\">{}</p><p style=\"color:#3a4360\">{} {}</p><p style=\"color:#4e5872;margin-bottom:4px\">{h_what}</p><ul style=\"color:#3a4360;margin-top:0\">{items}</ul>\
         <p style=\"margin-top:18px\"><a href=\"{}\" style=\"color:#2b55db;font-weight:600\">{h_open}</a></p></div>",
        esc(&subject),
        esc(&lead),
        esc(calm),
        esc(&help),
        esc(&open),
    );
    (subject, text, html)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(s: &Store, drive: i64, parent: Option<i64>, name: &str, by: i64) -> i64 {
        s.create_drive_file(drive, parent, name, 3, "text/plain", by).unwrap()
    }

    #[test]
    fn the_owner_is_told_once_about_many_files() {
        let (app, owner) = crate::app::App::test();
        let (s, u) = (&app.store, owner.id);
        let drive = s.ensure_personal_drive(u).unwrap();
        let folder = s.create_drive_folder(drive, None, "Photos <2024>", u).unwrap();
        for i in 0..MANY - 1 {
            file(s, drive, Some(folder), &format!("{i}.jpg"), u);
        }
        let one = file(s, drive, None, "one.txt", u);
        s.trash_item(folder, u).unwrap();
        // Later than everything here, however long it takes.
        let at = now() + 600;
        let none = (Vec::new(), false);
        assert_eq!(s.many_deleted(drive, at).unwrap(), none, "one too few");
        s.trash_item(one, u).unwrap();
        let (many, later) = s.many_deleted(drive, at).unwrap();
        assert!(!later);
        assert_eq!(many.len(), 1);
        assert_eq!((many[0].user, many[0].files), (u, MANY));
        assert_eq!(many[0].names, ["Photos <2024>", "one.txt"]);
        let (subject, text, html) = render(&many[0], 30, true, "https://mail.example.com", chrono_tz::UTC);
        assert_eq!(subject, "50 Dateien wurden gelöscht");
        assert!(text.contains("30 Tage") && text.contains("https://mail.example.com/files?v=trash"));
        assert!(html.contains("Photos &lt;2024&gt;"));
        // Brought back: nothing to tell.
        s.restore_item(folder).unwrap();
        assert_eq!(s.many_deleted(drive, at).unwrap(), none);
        s.trash_item(folder, u).unwrap();
        // Told: the same files don't count again.
        s.told_about_deleted(&many[0], at).unwrap();
        assert_eq!(s.many_deleted(drive, at + PAUSE + 1).unwrap(), none);
        // More of them a moment later: the mail about those waits.
        let more = s.create_drive_folder(drive, None, "More", u).unwrap();
        for i in 0..MANY {
            file(s, drive, Some(more), &format!("{i}.jpg"), u);
        }
        s.trash_item(more, u).unwrap();
        s.db().execute("UPDATE drive_items SET trashed_at = ?1 WHERE id = ?2", params![at + 60, more]).unwrap();
        assert_eq!(s.many_deleted(drive, at + 300).unwrap(), (Vec::new(), true));
        let (many, later) = s.many_deleted(drive, at + PAUSE + 1).unwrap();
        assert_eq!((many.len(), many[0].files, many[0].last, later), (1, MANY, at + 60, false));
    }

    #[test]
    fn it_waits_until_it_is_quiet() {
        let mut touched = HashMap::from([(1, (1000, 1000)), (2, (1000, 1170)), (3, (200, 1170))]);
        let mut now_due = due(&mut touched, 1180);
        now_due.sort();
        assert_eq!(now_due, [1, 3]);
        assert_eq!(touched.len(), 1);
        assert_eq!(due(&mut touched, 1170 + QUIET), [2]);
    }
}
