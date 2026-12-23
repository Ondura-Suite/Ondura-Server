//! The activity feed: short notices for an account about things other people
//! did that concern it — a mention in a comment, a document, folder, library or
//! calendar shared with it, an approval to decide or a decision on its file.
//! The web app shows them behind the bell in the top bar.
//!
//! Each notice stores who did it, what it is about and an in-app link; the web
//! app writes the sentence in the reader's language from `kind`.

use anyhow::Result;
use serde::Serialize;

use crate::db::params;
use crate::store::{Store, UserSettings, lenient, now, sql_list};

/// How many notices are kept per account; older ones are dropped.
const KEEP: i64 = 200;

#[derive(Debug, Clone, Serialize)]
pub struct Activity {
    pub id: i64,
    /// `mention`, `doc_shared`, `notebook_shared`, `folder_access`, `library_member`,
    /// `calendar_shared`, `approval_requested`, `approved`, `rejected`, `booking`,
    /// `booking_ask` and others: the web app has a sentence `act_<kind>` for each.
    pub kind: String,
    /// Display name of the person who caused it.
    pub actor: String,
    /// What it is about (document, folder, library or file name).
    pub subject: String,
    /// Extra text, e.g. the comment or the reviewer's note.
    pub detail: String,
    /// Where it leads inside the web app.
    pub link: String,
    pub created: i64,
    pub read: bool,
    /// The acting account's address, for a picture ("" when unknown).
    #[serde(rename = "actorEmail")]
    pub actor_email: String,
}

/// Names and titles come from other people, also on other servers.
fn short(s: &str) -> String {
    s.chars().take(300).collect()
}

impl Store {
    /// Record a notice for `user_id`. `actor_id` is never notified about their
    /// own actions.
    /// `by` is the acting account's id and display name.
    pub fn add_activity(&self, user_id: i64, by: (i64, &str), kind: &str, subject: &str, detail: &str, link: &str) -> Result<()> {
        let (actor_id, actor) = by;
        // Messages from other servers carry no local account (-1).
        if user_id <= 0 || user_id == actor_id {
            return Ok(());
        }
        // Meet: what the person turned off (Settings > Notifications), and
        // nothing from people they blocked.
        if kind.starts_with("chat_") {
            let prefs = self.settings(user_id)?.meet;
            if !prefs.wants(kind) || prefs.blocked.contains(&actor_id) {
                return Ok(());
            }
        }
        let (actor, subject, detail) = (short(actor), short(subject), short(detail));
        let db = self.db();
        db.execute(
            "INSERT INTO activity (user_id, kind, actor, subject, detail, link, created, seen, actor_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            params![user_id, kind, actor, subject, detail, link, now(), actor_id],
        )?;
        db.execute(
            "DELETE FROM activity WHERE user_id = ?1 AND id NOT IN (SELECT id FROM activity WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2)",
            params![user_id, KEEP],
        )?;
        Ok(())
    }

    /// The same notice of a conversation for all of these people: `@Everyone`
    /// in a channel is a whole site, so they are told in a few steps.
    pub fn add_activity_for(&self, people: &[i64], by: (i64, &str), kind: &str, subject: &str, detail: &str, link: &str) -> Result<()> {
        let (actor_id, actor) = by;
        let (actor, subject, detail) = (short(actor), short(subject), short(detail));
        for part in people.chunks(500) {
            let who: Vec<(i64, String)> = self.db_read().query_all(&format!("SELECT id, settings FROM users WHERE id <> ?1 AND id IN ({})", sql_list(part)), [actor_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut told = Vec::new();
            for (id, settings) in who {
                let prefs = lenient::<UserSettings>(&settings, "settings of an account")?.meet;
                if prefs.wants(kind) && !prefs.blocked.contains(&actor_id) {
                    told.push(id);
                }
            }
            if told.is_empty() {
                continue;
            }
            let told = sql_list(&told);
            let db = self.db();
            db.execute(
                &format!("INSERT INTO activity (user_id, kind, actor, subject, detail, link, created, seen, actor_id) SELECT id, ?1, ?2, ?3, ?4, ?5, ?6, 0, ?7 FROM users WHERE id IN ({told})"),
                params![kind, &actor, &subject, &detail, link, now(), actor_id],
            )?;
            // The oldest go now and then, not for everybody with each message.
            let full: Vec<i64> = db.query_all(&format!("SELECT user_id FROM activity WHERE user_id IN ({told}) GROUP BY user_id HAVING COUNT(*) > ?1"), [KEEP + 50], |r| r.get(0))?;
            for id in full {
                db.execute("DELETE FROM activity WHERE user_id = ?1 AND id NOT IN (SELECT id FROM activity WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2)", [id, KEEP])?;
            }
        }
        Ok(())
    }

    /// The newest notices for an account.
    pub fn activities(&self, user_id: i64, limit: i64) -> Result<Vec<Activity>> {
        let db = self.db_read();
        let st = db.prepare("SELECT a.id, a.kind, a.actor, a.subject, a.detail, a.link, a.created, a.seen, COALESCE(u.email, '') FROM activity a LEFT JOIN users u ON u.id = a.actor_id WHERE a.user_id = ?1 ORDER BY a.id DESC LIMIT ?2")?;
        st.query_map(params![user_id, limit], |r| {
            Ok(Activity {
                id: r.get(0)?,
                kind: r.get(1)?,
                actor: r.get(2)?,
                subject: r.get(3)?,
                detail: r.get(4)?,
                link: r.get(5)?,
                created: r.get(6)?,
                read: r.get::<_, i64>(7)? != 0,
                actor_email: r.get(8)?,
            })
        })
    }

    pub fn unread_activities(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT COUNT(*) FROM activity WHERE user_id = ?1 AND seen = 0", [user_id], |r| r.get(0))
    }

    /// Mark one notice (or, with `None`, all of them) as read.
    pub fn mark_activity_read(&self, user_id: i64, id: Option<i64>) -> Result<()> {
        match id {
            Some(id) => self.db().execute("UPDATE activity SET seen = 1 WHERE user_id = ?1 AND id = ?2", params![user_id, id])?,
            None => self.db().execute("UPDATE activity SET seen = 1 WHERE user_id = ?1", [user_id])?,
        };
        Ok(())
    }
}

/// A person's display name for notices.
pub fn display_name(u: &crate::store::User) -> String {
    if u.name.trim().is_empty() { u.email.clone() } else { u.name.clone() }
}

#[cfg(test)]
mod tests {
    use crate::app::App;

    #[test]
    fn notices_are_listed_newest_first_and_marked_read() {
        let (app, user) = App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        s.add_activity(user.id, (anna.id, "Anna"), "doc_shared", "Plan", "", "/files#doc=1").unwrap();
        s.add_activity(user.id, (anna.id, "Anna"), "mention", "Plan", "@niklas look", "/files#doc=1").unwrap();
        // Own actions don't notify.
        s.add_activity(user.id, (user.id, "Me"), "mention", "Plan", "", "").unwrap();
        let list = s.activities(user.id, 10).unwrap();
        assert_eq!(list.iter().map(|a| a.kind.as_str()).collect::<Vec<_>>(), ["mention", "doc_shared"]);
        assert_eq!(s.unread_activities(user.id).unwrap(), 2);
        s.mark_activity_read(user.id, Some(list[0].id)).unwrap();
        assert_eq!(s.unread_activities(user.id).unwrap(), 1);
        // Someone else's id doesn't touch this account's notices.
        s.mark_activity_read(anna.id, None).unwrap();
        assert_eq!(s.unread_activities(user.id).unwrap(), 1);
        s.mark_activity_read(user.id, None).unwrap();
        assert_eq!(s.unread_activities(user.id).unwrap(), 0);
    }

    #[test]
    fn only_the_newest_are_kept() {
        let (app, user) = App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        for i in 0..(super::KEEP + 5) {
            s.add_activity(user.id, (anna.id, "Anna"), "doc_shared", &format!("Doc {i}"), "", "").unwrap();
        }
        let list = s.activities(user.id, 1000).unwrap();
        assert_eq!(list.len() as i64, super::KEEP);
        assert_eq!(list[0].subject, format!("Doc {}", super::KEEP + 4));
    }
}
