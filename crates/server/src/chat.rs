//! Chat: one-to-one and group conversations between accounts, in the web
//! app. Messages are plain text (links are shown as links); people see a
//! conversation's messages from when they joined it.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: i64,
    /// `direct` (two people) or `group`.
    pub kind: String,
    pub name: String,
    pub created_by: i64,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMember {
    pub user_id: i64,
    pub email: String,
    pub name: String,
    pub last_read: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub author: String,
    pub body: String,
    pub created: i64,
    pub edited: i64,
    pub deleted: bool,
}

/// A conversation in someone's list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    #[serde(flatten)]
    pub chat: Chat,
    pub members: Vec<ChatMember>,
    pub last: Option<ChatMessage>,
    pub unread: i64,
}

pub const MAX_BODY: usize = 8000;
pub const MAX_MEMBERS: usize = 250;
pub const MAX_CHATS: i64 = 2000;

// --------------------------------------------------------- waking pollers

static SEQ: AtomicI64 = AtomicI64::new(0);

fn bell() -> &'static tokio::sync::Notify {
    static N: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// Something changed in some conversation.
fn ring() {
    SEQ.fetch_add(1, Ordering::SeqCst);
    bell().notify_waiters();
}

/// The current change counter.
pub fn seq() -> i64 {
    SEQ.load(Ordering::SeqCst)
}

/// Wait until the change counter moves past `seen`, at most `timeout`.
pub async fn wait(seen: i64, timeout: Duration) -> i64 {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let n = bell().notified();
        let s = seq();
        if s != seen {
            return s;
        }
        if tokio::time::timeout_at(deadline, n).await.is_err() {
            return seq();
        }
    }
}

const MSG_COLS: &str = "m.id, m.chat_id, m.user_id, COALESCE(NULLIF(u.name, ''), u.email, ''), m.body, m.created, m.edited, m.deleted";

fn msg_row(r: &crate::db::Row) -> Result<ChatMessage> {
    let deleted: i64 = r.get(7)?;
    Ok(ChatMessage {
        id: r.get(0)?,
        chat_id: r.get(1)?,
        user_id: r.get(2)?,
        author: r.get(3)?,
        body: if deleted != 0 { String::new() } else { r.get(4)? },
        created: r.get(5)?,
        edited: r.get(6)?,
        deleted: deleted != 0,
    })
}

impl Store {
    pub fn chat(&self, id: i64) -> Result<Option<Chat>> {
        self.db()
            .query_row("SELECT id, kind, name, created_by, created FROM chats WHERE id = ?1", [id], |r| Ok(Chat { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, created_by: r.get(3)?, created: r.get(4)? }))
            .optional()
    }

    pub fn chat_members(&self, chat_id: i64) -> Result<Vec<ChatMember>> {
        let db = self.db();
        let st = db.prepare("SELECT m.user_id, u.email, u.name, m.last_read FROM chat_members m JOIN users u ON u.id = m.user_id WHERE m.chat_id = ?1 ORDER BY LOWER(COALESCE(NULLIF(u.name, ''), u.email))")?;
        st.query_map([chat_id], |r| Ok(ChatMember { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, last_read: r.get(3)? }))
    }

    /// When `user` joined the conversation, if they are in it.
    pub fn chat_joined(&self, chat_id: i64, user_id: i64) -> Result<Option<i64>> {
        self.db().query_row("SELECT joined FROM chat_members WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id], |r| r.get(0)).optional()
    }

    /// The direct conversation of two people, made when needed.
    pub fn direct_chat(&self, a: i64, b: i64) -> Result<i64> {
        if a == b {
            bail!("A conversation needs someone else.");
        }
        let found: Option<i64> = self
            .db()
            .query_row(
                "SELECT c.id FROM chats c WHERE c.kind = 'direct' AND EXISTS (SELECT 1 FROM chat_members m WHERE m.chat_id = c.id AND m.user_id = ?1) AND EXISTS (SELECT 1 FROM chat_members m WHERE m.chat_id = c.id AND m.user_id = ?2)",
                params![a, b],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = found {
            return Ok(id);
        }
        self.new_chat("direct", "", a, &[a, b])
    }

    /// A group conversation (the creator is in it).
    pub fn group_chat(&self, name: &str, by: i64, members: &[i64]) -> Result<i64> {
        let name: String = name.trim().chars().take(100).collect();
        let mut all = vec![by];
        for m in members {
            if !all.contains(m) {
                all.push(*m);
            }
        }
        if all.len() < 2 {
            bail!("A conversation needs someone else.");
        }
        if all.len() > MAX_MEMBERS {
            bail!("A conversation can have at most {MAX_MEMBERS} people.");
        }
        self.new_chat("group", &name, by, &all)
    }

    fn new_chat(&self, kind: &str, name: &str, by: i64, members: &[i64]) -> Result<i64> {
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM chat_members WHERE user_id = ?1", [by], |r| r.get(0))?;
        if n >= MAX_CHATS {
            bail!("You have too many conversations.");
        }
        let t = now();
        let id: i64 = db.query_row("INSERT INTO chats (kind, name, created_by, created) VALUES (?1, ?2, ?3, ?4) RETURNING id", params![kind, name, by, t], |r| r.get(0))?;
        for m in members {
            db.execute("INSERT INTO chat_members (chat_id, user_id, last_read, joined) VALUES (?1, ?2, 0, ?3)", params![id, *m, t])?;
        }
        drop(db);
        ring();
        Ok(id)
    }

    pub fn add_chat_member(&self, chat_id: i64, user_id: i64) -> Result<()> {
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM chat_members WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        if n as usize >= MAX_MEMBERS {
            bail!("A conversation can have at most {MAX_MEMBERS} people.");
        }
        db.execute(
            "INSERT INTO chat_members (chat_id, user_id, last_read, joined) VALUES (?1, ?2, 0, ?3) ON CONFLICT (chat_id, user_id) DO NOTHING",
            params![chat_id, user_id, now()],
        )?;
        drop(db);
        ring();
        Ok(())
    }

    /// Someone leaves; a conversation nobody is in goes away.
    pub fn leave_chat(&self, chat_id: i64, user_id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM chat_members WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id])?;
        let left: i64 = db.query_row("SELECT COUNT(*) FROM chat_members WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        if left == 0 {
            db.execute("DELETE FROM chat_messages WHERE chat_id = ?1", [chat_id])?;
            db.execute("DELETE FROM chats WHERE id = ?1", [chat_id])?;
        }
        drop(db);
        ring();
        Ok(())
    }

    pub fn rename_chat(&self, chat_id: i64, name: &str) -> Result<()> {
        let name: String = name.trim().chars().take(100).collect();
        self.db().execute("UPDATE chats SET name = ?2 WHERE id = ?1 AND kind = 'group'", params![chat_id, &name])?;
        ring();
        Ok(())
    }

    pub fn post_chat_message(&self, chat_id: i64, user_id: i64, body: &str) -> Result<ChatMessage> {
        let body = body.trim_end();
        if body.trim().is_empty() {
            bail!("The message is empty.");
        }
        if body.len() > MAX_BODY {
            bail!("The message is too long.");
        }
        let t = now();
        let id: i64 = {
            let db = self.db();
            let id = db.query_row("INSERT INTO chat_messages (chat_id, user_id, body, created, edited, deleted) VALUES (?1, ?2, ?3, ?4, 0, 0) RETURNING id", params![chat_id, user_id, body, t], |r| r.get(0))?;
            // Writing reads everything before.
            db.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, id])?;
            id
        };
        ring();
        self.chat_message(id)?.ok_or_else(|| anyhow::anyhow!("message vanished"))
    }

    pub fn chat_message(&self, id: i64) -> Result<Option<ChatMessage>> {
        self.db()
            .query_row(&format!("SELECT {MSG_COLS} FROM chat_messages m LEFT JOIN users u ON u.id = m.user_id WHERE m.id = ?1"), [id], msg_row)
            .optional()
    }

    /// Change or remove a message (its author only, checked by the caller).
    pub fn edit_chat_message(&self, id: i64, body: Option<&str>) -> Result<()> {
        match body {
            Some(b) => {
                let b = b.trim_end();
                if b.trim().is_empty() || b.len() > MAX_BODY {
                    bail!("The message is empty or too long.");
                }
                self.db().execute("UPDATE chat_messages SET body = ?2, edited = ?3 WHERE id = ?1 AND deleted = 0", params![id, b, now()])?;
            }
            None => {
                self.db().execute("UPDATE chat_messages SET body = '', deleted = 1, edited = ?2 WHERE id = ?1", params![id, now()])?;
            }
        }
        ring();
        Ok(())
    }

    /// Messages of a conversation since `joined`, older than `before` (0 =
    /// newest), oldest first.
    pub fn chat_messages(&self, chat_id: i64, joined: i64, before: i64, limit: i64) -> Result<Vec<ChatMessage>> {
        let db = self.db();
        let st = db.prepare(&format!(
            "SELECT {MSG_COLS} FROM chat_messages m LEFT JOIN users u ON u.id = m.user_id WHERE m.chat_id = ?1 AND m.created >= ?2 AND (?3 = 0 OR m.id < ?3) ORDER BY m.id DESC LIMIT ?4"
        ))?;
        let mut v = st.query_map(params![chat_id, joined, before, limit], msg_row)?;
        v.reverse();
        Ok(v)
    }

    pub fn mark_chat_read(&self, chat_id: i64, user_id: i64) -> Result<()> {
        let db = self.db();
        let last: i64 = db.query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        db.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2 AND last_read < ?3", params![chat_id, user_id, last])?;
        Ok(())
    }

    /// Someone's conversations, the latest first.
    pub fn chats_for(&self, user_id: i64) -> Result<Vec<ChatSummary>> {
        let rows: Vec<(i64, i64, i64)> = {
            let db = self.db();
            let st = db.prepare(
                "SELECT c.id, m.joined, m.last_read FROM chats c JOIN chat_members m ON m.chat_id = c.id AND m.user_id = ?1 ORDER BY COALESCE((SELECT MAX(x.id) FROM chat_messages x WHERE x.chat_id = c.id), 0) DESC, c.id DESC",
            )?;
            st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        };
        let mut out = Vec::new();
        for (id, joined, last_read) in rows {
            let Some(chat) = self.chat(id)? else { continue };
            let last = self.chat_messages(id, joined, 0, 1)?.into_iter().next();
            let unread: i64 = self.db().query_row(
                "SELECT COUNT(*) FROM chat_messages WHERE chat_id = ?1 AND id > ?2 AND user_id <> ?3 AND created >= ?4 AND deleted = 0",
                params![id, last_read, user_id, joined],
                |r| r.get(0),
            )?;
            out.push(ChatSummary { chat, members: self.chat_members(id)?, last, unread });
        }
        Ok(out)
    }

    /// How many unread messages someone has in all conversations.
    pub fn chat_unread(&self, user_id: i64) -> Result<i64> {
        self.db().query_row(
            "SELECT COUNT(*) FROM chat_messages x JOIN chat_members m ON m.chat_id = x.chat_id AND m.user_id = ?1 WHERE x.id > m.last_read AND x.user_id <> ?1 AND x.created >= m.joined AND x.deleted = 0",
            [user_id],
            |r| r.get(0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversations() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let max = s.create_user("max@example.com", "Max", "pw", "user").unwrap();
        assert!(s.direct_chat(u.id, u.id).is_err());
        let d = s.direct_chat(u.id, anna.id).unwrap();
        // The same two people keep their conversation.
        assert_eq!(s.direct_chat(anna.id, u.id).unwrap(), d);
        let seq0 = seq();
        let m = s.post_chat_message(d, u.id, "Hallo Anna  ").unwrap();
        assert!(seq() > seq0);
        assert_eq!((m.body.as_str(), m.author.as_str()), ("Hallo Anna", "Niklas Linz"));
        assert!(s.post_chat_message(d, u.id, "   ").is_err());
        assert_eq!((s.chat_unread(anna.id).unwrap(), s.chat_unread(u.id).unwrap()), (1, 0));
        s.mark_chat_read(d, anna.id).unwrap();
        assert_eq!(s.chat_unread(anna.id).unwrap(), 0);
        // A group; a late joiner sees only what came after.
        let g = s.group_chat(" Messe ", u.id, &[anna.id]).unwrap();
        s.post_chat_message(g, anna.id, "Vor Max").unwrap();
        s.db().execute("UPDATE chat_messages SET created = created - 100 WHERE chat_id = ?1", [g]).unwrap();
        s.add_chat_member(g, max.id).unwrap();
        s.post_chat_message(g, u.id, "Willkommen Max").unwrap();
        let joined = s.chat_joined(g, max.id).unwrap().unwrap();
        assert_eq!(s.chat_messages(g, joined, 0, 50).unwrap().iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["Willkommen Max"]);
        let list = s.chats_for(max.id).unwrap();
        assert_eq!((list.len(), list[0].chat.name.as_str(), list[0].unread, list[0].members.len()), (1, "Messe", 1, 3));
        // Editing and deleting.
        s.edit_chat_message(m.id, Some("Hallo Anna!")).unwrap();
        let e = s.chat_message(m.id).unwrap().unwrap();
        assert!(e.edited > 0 && e.body == "Hallo Anna!");
        s.edit_chat_message(m.id, None).unwrap();
        assert!(s.chat_message(m.id).unwrap().unwrap().deleted);
        // When everyone left, the conversation is gone.
        s.leave_chat(d, u.id).unwrap();
        assert!(s.chat(d).unwrap().is_some());
        s.leave_chat(d, anna.id).unwrap();
        assert!(s.chat(d).unwrap().is_none());
    }

    #[tokio::test]
    async fn waiting_wakes_on_a_message() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let d = s.direct_chat(u.id, anna.id).unwrap();
        let seen = seq();
        let s2 = s.clone();
        let h = tokio::spawn(async move { wait(seen, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        s2.post_chat_message(d, anna.id, "Ping").unwrap();
        assert!(h.await.unwrap() > seen);
        // Nothing new: back after the timeout.
        let now = seq();
        assert_eq!(wait(now, Duration::from_millis(30)).await, now);
    }
}
