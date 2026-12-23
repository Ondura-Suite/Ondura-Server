//! Quick polls in Ondura Meet conversations and channels: a question with
//! options, asked as a message, answered with one click and shown with its
//! results as they come in.
//!
//! A poll is a chat message (its text is the question) with a row in
//! `chat_polls` (`spec`: the options, `multi` for more than one choice,
//! `anon` when nobody sees who voted; `closed` once its author ends it) and
//! the votes in `chat_poll_votes`. Readers get the counts, their own
//! choices and — unless the poll is anonymous — who chose what.

use std::collections::HashMap;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::chat::{ChatMessage, SendOpts};
use crate::db::{OptionalExtension, params};
use crate::store::{Store, now, sql_list};

pub const MAX_OPTIONS: usize = 12;

/// A poll's question and options as kept: trimmed, unique, 2–12 options.
pub fn clean(question: &str, options: &[String], multi: bool, anon: bool) -> Result<(String, Value)> {
    let q: String = question.trim().chars().take(500).collect();
    if q.is_empty() {
        bail!("A poll needs a question.");
    }
    let mut opts: Vec<String> = Vec::new();
    for o in options {
        let o: String = o.trim().chars().take(200).collect();
        if !o.is_empty() && !opts.contains(&o) {
            opts.push(o);
        }
    }
    if opts.len() < 2 {
        bail!("A poll needs at least two options.");
    }
    if opts.len() > MAX_OPTIONS {
        bail!("A poll has at most {MAX_OPTIONS} options.");
    }
    Ok((q, json!({ "opts": opts, "multi": multi, "anon": anon })))
}

impl Store {
    /// Ask a poll in a conversation: a message with the question.
    pub fn post_chat_poll(&self, chat_id: i64, user_id: i64, question: &str, options: &[String], multi: bool, anon: bool) -> Result<ChatMessage> {
        let (q, spec) = clean(question, options, multi, anon)?;
        self.post_chat(chat_id, user_id, &format!("📊 {q}"), SendOpts { poll: Some(spec), ..Default::default() })
    }

    fn chat_poll_row(&self, message_id: i64) -> Result<Option<(i64, Value, bool)>> {
        self.db_read()
            .query_row("SELECT chat_id, spec, closed FROM chat_polls WHERE message_id = ?1", [message_id], |r| {
                let spec: String = r.get(1)?;
                Ok((r.get(0)?, serde_json::from_str(&spec).unwrap_or(Value::Null), r.get::<_, i64>(2)? != 0))
            })
            .optional()
    }

    /// Vote: the chosen options replace the earlier choice (none takes it back).
    pub fn vote_chat_poll(&self, message_id: i64, user_id: i64, choices: &[usize]) -> Result<()> {
        let (chat_id, spec, closed) = self.chat_poll_row(message_id)?.ok_or_else(|| anyhow::anyhow!("The poll is gone."))?;
        if closed {
            bail!("This poll is closed.");
        }
        let n = spec["opts"].as_array().map_or(0, Vec::len);
        let mut choices: Vec<usize> = choices.iter().copied().filter(|c| *c < n).collect();
        choices.sort_unstable();
        choices.dedup();
        if spec["multi"] != true && choices.len() > 1 {
            bail!("Choose one option.");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        // Its author may end it at this moment.
        if tx.execute("UPDATE chat_polls SET closed = 0 WHERE message_id = ?1 AND closed = 0", [message_id])? == 0 {
            bail!("This poll is closed.");
        }
        tx.execute("DELETE FROM chat_poll_votes WHERE message_id = ?1 AND user_id = ?2", params![message_id, user_id])?;
        for c in choices {
            tx.execute("INSERT INTO chat_poll_votes (message_id, chat_id, user_id, choice, created) VALUES (?1, ?2, ?3, ?4, ?5)", params![message_id, chat_id, user_id, c as i64, now()])?;
        }
        tx.commit()?;
        drop(db);
        self.chat_changed(chat_id);
        Ok(())
    }

    /// End a poll (its author); no more votes are taken.
    pub fn close_chat_poll(&self, message_id: i64) -> Result<()> {
        let chat: Option<i64> = self.db().query_opt("UPDATE chat_polls SET closed = 1 WHERE message_id = ?1 RETURNING chat_id", [message_id], |r| r.get(0))?;
        chat.into_iter().for_each(|c| self.chat_changed(c));
        Ok(())
    }

    /// Fill in the polls asked with these messages, as `viewer` sees them.
    pub fn fill_polls(&self, viewer: i64, v: &mut [ChatMessage]) -> Result<()> {
        let ids: Vec<i64> = v.iter().map(|m| m.id).collect();
        let mut polls: HashMap<i64, (String, i64)> = HashMap::new();
        for part in ids.chunks(500) {
            polls.extend(self.db_read().query_all(&format!("SELECT message_id, spec, closed FROM chat_polls WHERE message_id IN ({})", sql_list(part)), params![], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?);
        }
        let asked: Vec<i64> = polls.keys().copied().collect();
        let mut votes: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        for part in asked.chunks(500) {
            let given: Vec<(i64, i64, i64)> = self.db_read().query_all(&format!("SELECT message_id, user_id, choice FROM chat_poll_votes WHERE message_id IN ({}) ORDER BY created, user_id", sql_list(part)), params![], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            given.into_iter().for_each(|(m, user, choice)| votes.entry(m).or_default().push((user, choice)));
        }
        for m in v.iter_mut().filter(|m| !m.deleted) {
            let Some((spec, closed)) = polls.get(&m.id) else { continue };
            let votes = votes.remove(&m.id).unwrap_or_default();
            let spec: Value = serde_json::from_str(spec).unwrap_or(Value::Null);
            let n = spec["opts"].as_array().map_or(0, Vec::len);
            let anon = spec["anon"] == true;
            let mine: Vec<i64> = votes.iter().filter(|(u, _)| *u == viewer).map(|(_, c)| *c).collect();
            let mut counts = vec![0i64; n];
            let mut who: Vec<Vec<i64>> = vec![Vec::new(); n];
            let mut people = std::collections::HashSet::new();
            for (u, c) in &votes {
                if let Some(slot) = counts.get_mut(*c as usize) {
                    *slot += 1;
                    people.insert(*u);
                    if !anon {
                        who[*c as usize].push(*u);
                    }
                }
            }
            let mut p = json!({ "question": m.body.trim_start_matches("📊 "), "opts": spec["opts"], "multi": spec["multi"], "anon": anon, "closed": *closed != 0, "counts": counts, "voters": people.len(), "mine": mine });
            if !anon {
                p["who"] = json!(who);
            }
            m.poll = Some(p);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polls_are_voted_and_shown() {
        let s = Store::open_memory().unwrap();
        s.add_domain("example.com").unwrap();
        let a = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let b = s.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let c = s.group_chat("Team", a.id, &[b.id]).unwrap();
        assert!(s.post_chat_poll(c, a.id, "Mittag?", &["Pizza".into()], false, false).is_err());
        let m = s.post_chat_poll(c, a.id, " Mittag? ", &["Pizza".into(), "Salat".into(), "Pizza".into(), " ".into()], false, false).unwrap();
        s.vote_chat_poll(m.id, a.id, &[0]).unwrap();
        s.vote_chat_poll(m.id, b.id, &[1]).unwrap();
        s.vote_chat_poll(m.id, b.id, &[0, 9]).unwrap();
        assert!(s.vote_chat_poll(m.id, b.id, &[0, 1]).is_err(), "one choice only");
        let mut v = s.chat_messages(c, 0, 0, 10).unwrap();
        s.fill_polls(b.id, &mut v).unwrap();
        let p = v[0].poll.as_ref().unwrap();
        assert_eq!(p["question"], "Mittag?");
        assert_eq!(p["opts"], json!(["Pizza", "Salat"]));
        assert_eq!(p["counts"], json!([2, 0]));
        assert_eq!(p["mine"], json!([0]));
        assert_eq!(p["who"][0], json!([a.id, b.id]));
        // Anonymous and multiple choice; closed takes no votes.
        let m2 = s.post_chat_poll(c, b.id, "Wann?", &["Mo".into(), "Di".into(), "Mi".into()], true, true).unwrap();
        s.vote_chat_poll(m2.id, a.id, &[0, 2]).unwrap();
        s.close_chat_poll(m2.id).unwrap();
        assert!(s.vote_chat_poll(m2.id, b.id, &[1]).is_err());
        let mut v = s.chat_messages(c, 0, 0, 10).unwrap();
        s.fill_polls(b.id, &mut v).unwrap();
        let p = v[1].poll.as_ref().unwrap();
        assert!(p.get("who").is_none() && p["closed"] == true && p["counts"] == json!([1, 0, 1]) && p["voters"] == 1);
        s.delete_chat(c).unwrap();
        assert!(s.chat_poll_row(m.id).unwrap().is_none());
    }
}
