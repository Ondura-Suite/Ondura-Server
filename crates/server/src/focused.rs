//! Focused Inbox and Quick Steps.
//!
//! Every message delivered to the inbox is sorted into *Focused* or *Other*
//! when it arrives: a person's own rule for the sender wins; mail from the
//! organization or from a contact is Focused; newsletters, mailing lists and
//! automatic messages are Other; anything else is Focused. The split is kept
//! in `mail_other` and only shown when the person turns Focused Inbox on.
//!
//! Quick Steps are named lists of actions on messages that a person runs with
//! one click; the web app carries them out with the ordinary mail calls.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::{params, OptionalExtension};
use crate::store::{Item, Store};

/// Sender rules one account may keep.
pub const MAX_SENDER_RULES: i64 = 5000;

/// Whether a message looks like bulk or automatic mail: list headers,
/// `Precedence: bulk`, `Auto-Submitted`, or a no-reply style sender.
pub fn looks_bulk(raw: &[u8], from: &str) -> bool {
    let local = from.split('@').next().unwrap_or_default().to_ascii_lowercase();
    if ["noreply", "no-reply", "donotreply", "do-not-reply", "mailer-daemon", "newsletter", "notification", "news@", "marketing", "bounce"]
        .iter()
        .any(|p| local.contains(p.trim_end_matches('@')))
    {
        return true;
    }
    let head = String::from_utf8_lossy(&raw[..crate::mime::find_header_end(raw)]).to_ascii_lowercase();
    head.lines().any(|line| {
        line.starts_with("list-id:")
            || line.starts_with("list-unsubscribe:")
            || line.strip_prefix("precedence:").is_some_and(|v| matches!(v.trim(), "bulk" | "list" | "junk"))
            || line.strip_prefix("auto-submitted:").is_some_and(|v| v.trim() != "no")
            || line.starts_with("x-campaign")
            || line.starts_with("feedback-id:")
    })
}

fn sender_of(item: &Item) -> String {
    item.sender.as_ref().map(|p| p.email.trim().to_ascii_lowercase()).unwrap_or_default()
}

/// One step of a Quick Step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Action {
    /// Move to a folder (by id).
    Move { folder: i64 },
    Archive,
    Delete,
    MarkRead,
    MarkUnread,
    Flag,
    Unflag,
    Categorize { category: String },
    /// Open a reply, reply-all or a forward (optionally to a given address).
    Reply,
    ReplyAll,
    Forward {
        #[serde(default)]
        to: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct QuickStep {
    pub id: i64,
    pub name: String,
    pub actions: Vec<Action>,
}

impl Store {
    // ------------------------------------------------------------ focused

    /// A person's rule for a sender: `Some(true)` always Focused,
    /// `Some(false)` always Other.
    pub fn sender_rule(&self, user_id: i64, sender: &str) -> Result<Option<bool>> {
        self.db_read()
            .query_row(
                "SELECT focused FROM focused_senders WHERE user_id = ?1 AND sender = ?2",
                params![user_id, sender.trim().to_ascii_lowercase()],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()
    }

    pub fn sender_rules(&self, user_id: i64) -> Result<Vec<(String, bool)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT sender, focused FROM focused_senders WHERE user_id = ?1 ORDER BY sender")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))
    }

    /// Set or clear (`None`) the rule for a sender.
    pub fn set_sender_rule(&self, user_id: i64, sender: &str, focused: Option<bool>) -> Result<()> {
        let sender = sender.trim().to_ascii_lowercase();
        if sender.is_empty() || sender.len() > 320 {
            bail!("invalid sender");
        }
        let db = self.db();
        if focused.is_some() {
            let count: i64 = db.query_row("SELECT COUNT(*) FROM focused_senders WHERE user_id = ?1 AND sender <> ?2", params![user_id, &sender], |r| r.get(0))?;
            if count >= MAX_SENDER_RULES {
                bail!("Too many sender rules; remove some first.");
            }
        }
        match focused {
            Some(f) => db.execute(
                "INSERT INTO focused_senders (user_id, sender, focused) VALUES (?1, ?2, ?3) ON CONFLICT (user_id, sender) DO UPDATE SET focused = excluded.focused",
                params![user_id, sender, f as i64],
            )?,
            None => db.execute("DELETE FROM focused_senders WHERE user_id = ?1 AND sender = ?2", params![user_id, sender])?,
        };
        Ok(())
    }

    pub fn set_other(&self, item_id: i64, other: bool) -> Result<()> {
        let db = self.db();
        if other {
            db.execute("INSERT INTO mail_other (item_id) VALUES (?1) ON CONFLICT (item_id) DO NOTHING", [item_id])?;
        } else {
            db.execute("DELETE FROM mail_other WHERE item_id = ?1", [item_id])?;
        }
        Ok(())
    }

    pub fn is_other(&self, item_id: i64) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM mail_other WHERE item_id = ?1", [item_id], |_| Ok(())).optional()?.is_some())
    }

    /// Sort a freshly delivered inbox message. `known` says whether the sender
    /// is in the organization or the person's contacts.
    pub fn classify_delivered(&self, user_id: i64, item_id: i64, raw: &[u8], known: bool) -> Result<bool> {
        let Some(item) = self.item(item_id)? else { return Ok(false) };
        let from = sender_of(&item);
        let other = match self.sender_rule(user_id, &from)? {
            Some(focused) => !focused,
            None => !known && looks_bulk(raw, &from),
        };
        if other {
            self.set_other(item_id, true)?;
        }
        Ok(other)
    }

    /// Messages of a folder in the Focused (`other == false`) or Other view.
    pub fn items_split(&self, folder_id: i64, other: bool, offset: i64, limit: i64) -> Result<Vec<Item>> {
        let cols = crate::store::list_columns();
        let cond = if other { "EXISTS" } else { "NOT EXISTS" };
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {cols} FROM items i WHERE i.folder_id = ?1 AND {cond} (SELECT 1 FROM mail_other o WHERE o.item_id = i.id) \
             ORDER BY i.received DESC, i.id DESC LIMIT ?2 OFFSET ?3"
        ))?;
        st.query_map(params![folder_id, limit, offset], crate::store::item_row)
    }

    /// Unread messages of a folder in the Other view.
    pub fn other_unread(&self, folder_id: i64) -> Result<i64> {
        self.db_read().query_row(
            "SELECT COUNT(*) FROM items i JOIN mail_other o ON o.item_id = i.id WHERE i.folder_id = ?1 AND i.flags & 1 = 0",
            [folder_id],
            |r| r.get(0),
        )
    }

    /// Move messages between Focused and Other; with `always`, remember the
    /// choice for their senders and sort the rest of the inbox the same way.
    pub fn move_to_view(&self, user_id: i64, ids: &[i64], other: bool, always: bool) -> Result<usize> {
        let mut senders = Vec::new();
        for id in ids {
            let Some(item) = self.item(*id)?.filter(|i| i.user_id == user_id) else { continue };
            self.set_other(item.id, other)?;
            let s = sender_of(&item);
            if always && !s.is_empty() && !senders.contains(&s) {
                senders.push(s);
            }
        }
        if senders.is_empty() {
            return Ok(0);
        }
        for s in &senders {
            self.set_sender_rule(user_id, s, Some(!other))?;
        }
        let Some(inbox) = self.folder_by_role(user_id, "inbox")? else { return Ok(0) };
        let mut changed = 0;
        for ids in self.mail_from(inbox.id, &senders)?.chunks(500) {
            let ids = crate::store::sql_list(ids);
            let change = if other {
                format!("INSERT INTO mail_other (item_id) SELECT id FROM items WHERE id IN ({ids}) ON CONFLICT (item_id) DO NOTHING")
            } else {
                format!("DELETE FROM mail_other WHERE item_id IN ({ids})")
            };
            changed += self.db().execute(&change, params![])? as usize;
        }
        Ok(changed)
    }

    // --------------------------------------------------------- quick steps

    pub fn quick_steps(&self, user_id: i64) -> Result<Vec<QuickStep>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, actions FROM quick_steps WHERE user_id = ?1 ORDER BY pos, id")?;
        st.query_map([user_id], |r| {
            let raw: String = r.get(2)?;
            Ok(QuickStep { id: r.get(0)?, name: r.get(1)?, actions: serde_json::from_str(&raw).unwrap_or_default() })
        })
    }

    /// Create (`id` None) or replace a Quick Step of `user_id`.
    pub fn save_quick_step(&self, user_id: i64, id: Option<i64>, name: &str, actions: &[Action]) -> Result<i64> {
        let name: String = name.trim().chars().take(60).collect();
        if name.is_empty() {
            bail!("Give the Quick Step a name.");
        }
        if actions.is_empty() || actions.len() > 10 {
            bail!("A Quick Step has one to ten actions.");
        }
        let json = serde_json::to_string(actions)?;
        if json.len() > 10_000 {
            bail!("The Quick Step is too long.");
        }
        let db = self.db();
        match id {
            Some(id) => {
                let n = db.execute("UPDATE quick_steps SET name = ?1, actions = ?2 WHERE id = ?3 AND user_id = ?4", params![name, json, id, user_id])?;
                if n == 0 {
                    bail!("no such Quick Step");
                }
                Ok(id)
            }
            None => {
                let count: i64 = db.query_row("SELECT COUNT(*) FROM quick_steps WHERE user_id = ?1", [user_id], |r| r.get(0))?;
                if count >= 20 {
                    bail!("At most 20 Quick Steps.");
                }
                db.query_row(
                    "INSERT INTO quick_steps (user_id, name, actions, pos) VALUES (?1, ?2, ?3, ?4) RETURNING id",
                    params![user_id, name, json, count],
                    |r| r.get(0),
                )
            }
        }
    }

    pub fn delete_quick_step(&self, user_id: i64, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM quick_steps WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
        Ok(())
    }
}

/// Quick Step actions from JSON, dropping unknown ones.
pub fn parse_actions(v: &Value) -> Vec<Action> {
    v.as_array().map(|a| a.iter().filter_map(|x| serde_json::from_value(x.clone()).ok()).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::store::NewMail;

    fn mail(app: &crate::app::Shared, user: i64, folder: i64, from: &str, extra: &str) -> (i64, Vec<u8>) {
        let raw = format!("From: {from}\r\nTo: me@example.com\r\nSubject: Hi\r\n{extra}\r\nBody\r\n").into_bytes();
        let id = app.store.insert_mail(NewMail { user_id: user, folder_id: folder, mime: &raw, flags: 0, received: 1, writer: "test" }).unwrap();
        (id, raw)
    }

    #[test]
    fn bulk_detection() {
        assert!(looks_bulk(b"List-Id: <x.example.com>\r\n\r\n", "a@b.de"));
        assert!(looks_bulk(b"Precedence: bulk\r\n\r\n", "a@b.de"));
        assert!(looks_bulk(b"Auto-Submitted: auto-generated\r\n\r\n", "a@b.de"));
        assert!(!looks_bulk(b"Auto-Submitted: no\r\n\r\n", "a@b.de"));
        assert!(looks_bulk(b"\r\n", "no-reply@shop.de"));
        assert!(!looks_bulk(b"Subject: Hello\r\n\r\n", "anna@shop.de"));
    }

    #[test]
    fn inbox_is_split_and_sender_rules_stick() {
        let (app, user) = App::test();
        let s = &app.store;
        let inbox = s.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let (news, raw) = mail(&app, user.id, inbox.id, "news@shop.de", "List-Unsubscribe: <mailto:u@shop.de>");
        assert!(s.classify_delivered(user.id, news, &raw, false).unwrap());
        let (person, raw2) = mail(&app, user.id, inbox.id, "anna@shop.de", "");
        assert!(!s.classify_delivered(user.id, person, &raw2, false).unwrap());
        // Known senders stay Focused even when the mail looks bulk.
        let (known, raw3) = mail(&app, user.id, inbox.id, "team@example.com", "Precedence: list");
        assert!(!s.classify_delivered(user.id, known, &raw3, true).unwrap());
        assert_eq!(s.items_split(inbox.id, true, 0, 50).unwrap().iter().map(|i| i.id).collect::<Vec<_>>(), vec![news]);
        assert_eq!(s.items_split(inbox.id, false, 0, 50).unwrap().len(), 2);
        assert_eq!(s.other_unread(inbox.id).unwrap(), 1);

        // "Always move to Focused" for the shop's newsletter sender.
        let (news2, raw4) = mail(&app, user.id, inbox.id, "news@shop.de", "List-Id: <n.shop.de>");
        s.classify_delivered(user.id, news2, &raw4, false).unwrap();
        assert_eq!(s.move_to_view(user.id, &[news], false, true).unwrap(), 1);
        assert!(!s.is_other(news2).unwrap());
        assert_eq!(s.sender_rules(user.id).unwrap(), vec![("news@shop.de".to_string(), true)]);
        let (news3, raw5) = mail(&app, user.id, inbox.id, "News@Shop.de", "List-Id: <n.shop.de>");
        assert!(!s.classify_delivered(user.id, news3, &raw5, false).unwrap());
        s.set_sender_rule(user.id, "news@shop.de", None).unwrap();
        assert!(s.sender_rules(user.id).unwrap().is_empty());
    }

    #[test]
    fn quick_steps_round_trip() {
        let (app, user) = App::test();
        let s = &app.store;
        let acts = parse_actions(&serde_json::json!([
            { "type": "markRead" }, { "type": "categorize", "category": "Kunde" }, { "type": "move", "folder": 7 }, { "type": "bogus" }
        ]));
        assert_eq!(acts.len(), 3);
        assert!(s.save_quick_step(user.id, None, "  ", &acts).is_err());
        assert!(s.save_quick_step(user.id, None, "X", &[]).is_err());
        let id = s.save_quick_step(user.id, None, "An Kunde", &acts).unwrap();
        s.save_quick_step(user.id, Some(id), "Kunde erledigt", &acts[..1]).unwrap();
        let other = s.create_user("o@example.com", "O", "pw", "user").unwrap();
        assert!(s.save_quick_step(other.id, Some(id), "steal", &acts).is_err());
        let list = s.quick_steps(user.id).unwrap();
        assert_eq!((list[0].name.as_str(), list[0].actions.len()), ("Kunde erledigt", 1));
        s.delete_quick_step(other.id, id).unwrap();
        assert_eq!(s.quick_steps(user.id).unwrap().len(), 1);
        s.delete_quick_step(user.id, id).unwrap();
        assert!(s.quick_steps(user.id).unwrap().is_empty());
    }
}
