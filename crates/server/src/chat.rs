//! Chat: one-to-one and group conversations between accounts, in the web
//! app. Messages are plain text (links are shown as links) or, with `fmt`,
//! formatted text in Ondura's small Markdown dialect (see [`plain`]);
//! people see a conversation's messages from when they joined it.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, Tx, params};
use crate::store::{Store, now, sql_list};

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
    /// Someone on another Ondura server (see `federation`); their id is
    /// the negative id of the contact.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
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
    /// A file sent with the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<ChatFile>,
    /// The message this one answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<ChatQuote>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ChatReaction>,
    /// A poll asked with the message, as the reader sees it (see `polls`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<serde_json::Value>,
    /// The body is formatted text (Markdown dialect), not plain text.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fmt: bool,
    /// 1 important, 2 urgent (notified again every two minutes for twenty
    /// minutes until read).
    #[serde(skip_serializing_if = "is_zero")]
    pub importance: i64,
    /// The message this one passes on: { author, created, chat, text, fmt }.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward: Option<serde_json::Value>,
    /// The reader saved it (filled in for the reader only).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub saved: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// How a new message is sent besides its text.
#[derive(Debug, Clone, Default)]
pub struct SendOpts {
    pub reply_to: Option<i64>,
    pub fmt: bool,
    pub importance: i64,
    pub forward: Option<serde_json::Value>,
    /// The message waited to be sent later (its id in the queue).
    pub waiting: Option<i64>,
    /// A poll asked with the message (see `polls`).
    pub poll: Option<serde_json::Value>,
}

/// The start of an answered message.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChatQuote {
    pub id: i64,
    pub author: String,
    /// Up to 200 characters (empty when deleted).
    pub text: String,
    pub deleted: bool,
    pub file: bool,
}

/// One kind of reaction to a message and who gave it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChatReaction {
    pub emoji: String,
    pub users: Vec<i64>,
}

/// The quick reactions offered first; any other emoji can be given too.
pub const REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🙏"];

/// Whether a text is one emoji (possibly with skin tone, joiners or flags)
/// and nothing else.
pub fn is_emoji(e: &str) -> bool {
    let picture = |c| matches!(c, '©' | '®' | '\u{203C}' | '\u{2049}' | '\u{2100}'..='\u{2BFF}' | '\u{3030}' | '\u{303D}' | '\u{3297}' | '\u{3299}' | '\u{1F000}'..='\u{1FAFF}');
    // Joiner, variation, and the letters that make the flag of a region.
    let joins = |c| matches!(c, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}' | '\u{E0020}'..='\u{E007F}');
    // 1️⃣, #️⃣
    let key = e.strip_suffix('\u{20E3}').map(|k| k.trim_end_matches('\u{FE0F}')).is_some_and(|k| k.len() == 1 && k.contains(|c: char| c.is_ascii_digit() || c == '#' || c == '*'));
    key || (e.len() <= 32 && e.chars().count() <= 10 && e.starts_with(picture) && e.chars().all(|c| picture(c) || joins(c)))
}

/// Different reactions of one person to one message.
const MAX_REACTIONS: i64 = 20;

/// How long a deleted message can be brought back by its author.
pub const UNDO_DELETE_SECS: i64 = 3600;

/// The text of a formatted message without its marks, for notifications,
/// previews and searching.
pub fn plain(body: &str, fmt: bool) -> String {
    if !fmt {
        return body.to_string();
    }
    let mut out = Vec::new();
    let mut code = false;
    for line in body.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            code = !code;
            continue;
        }
        if code {
            out.push(line.to_string());
            continue;
        }
        if t == "---" {
            continue;
        }
        let mut l = t;
        for p in ["### ", "## ", "# ", "> ", "- ", "* "] {
            if let Some(r) = l.strip_prefix(p) {
                l = r;
                break;
            }
        }
        if let Some(i) = l.find(". ").filter(|&i| i > 0 && i < 4 && l[..i].bytes().all(|b| b.is_ascii_digit())) {
            l = &l[i + 2..];
        }
        out.push(inline_plain(l));
    }
    out.join("\n").trim().to_string()
}

fn inline_plain(l: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = l.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let rest: String = chars[i..].iter().take(8).collect();
        if rest.starts_with("http://") || rest.starts_with("https://") {
            // Web addresses as they are.
            while i < chars.len() && !chars[i].is_whitespace() {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        match c {
            '\\' if i + 1 < chars.len() => {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            '`' => {
                // Code as it is.
                if let Some(e) = chars[i + 1..].iter().position(|&x| x == '`') {
                    out.extend(&chars[i + 1..i + 1 + e]);
                    i += e + 2;
                    continue;
                }
            }
            '*' | '_' | '~' | '[' => {}
            ']' if chars.get(i + 1) == Some(&'(') => {
                // Skip the link target.
                while i < chars.len() && chars[i] != ')' {
                    i += 1;
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatFile {
    pub id: i64,
    pub name: String,
    pub content_type: String,
    pub size: i64,
}

/// A message someone has not read yet, for notifications.
#[derive(Debug, Clone)]
pub struct ChatNotice {
    pub chat: i64,
    pub id: i64,
    pub author: String,
    pub text: String,
    /// Name of the conversation (empty for most direct ones).
    pub name: String,
    pub direct: bool,
    /// A site's channel.
    pub channel: bool,
}

/// Largest file sent in a conversation.
pub const MAX_FILE: usize = 25 * 1024 * 1024;

/// A conversation in someone's list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    #[serde(flatten)]
    pub chat: Chat,
    pub members: Vec<ChatMember>,
    pub last: Option<ChatMessage>,
    pub unread: i64,
    /// Kept at the top of the person's list.
    pub pinned: bool,
    /// No notifications for new messages.
    pub muted: bool,
    /// Marked unread by the person (shown as unread without a count).
    pub marked_unread: bool,
    /// Notifications: 0 all, 1 only when mentioned (muted = none).
    pub notify: i64,
    /// The group's picture (a data URL, empty for none).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub picture: String,
}

/// A message waiting to be sent at a chosen time.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scheduled {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub body: String,
    pub fmt: bool,
    pub importance: i64,
    pub reply_to: i64,
    pub at: i64,
}

/// Largest group picture (a small JPEG or PNG as a data URL).
pub const MAX_PICTURE: usize = 96 * 1024;
/// Most messages someone can have waiting to be sent.
pub const MAX_SCHEDULED: i64 = 100;

/// What someone changes about a conversation in their own list.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChatPrefs {
    pub pinned: Option<bool>,
    pub muted: Option<bool>,
    /// `true` marks it unread, `false` read.
    pub unread: Option<bool>,
    /// Hide it from the list until a new message comes.
    pub hidden: Option<bool>,
    /// 0 all notifications, 1 only mentions.
    pub notify: Option<i64>,
}

pub const MAX_BODY: usize = 8000;

/// How deep quotes in quotes go in a formatted message. Apps draw every level
/// inside the one before: a line of thousands of `>` ended the chat in
/// everyone's app.
pub const MAX_QUOTES: usize = 8;

/// A formatted message with its quotes no deeper than [`MAX_QUOTES`] (code
/// blocks stay as they are).
fn flat_quotes(body: &str) -> String {
    let mut code = false;
    let line = |l: &str| {
        if l.starts_with("```") {
            code = !code;
        }
        if code || !l.starts_with('>') {
            return l.to_string();
        }
        let (mut rest, mut depth) = (l, 0);
        let mut out = String::with_capacity(l.len());
        while let Some(r) = rest.strip_prefix('>') {
            let after = r.strip_prefix(' ').unwrap_or(r);
            if depth < MAX_QUOTES {
                out.push_str(&rest[..rest.len() - after.len()]);
            }
            (rest, depth) = (after, depth + 1);
        }
        out + rest
    };
    body.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

/// What people may do with their own chat messages (Admin Center →
/// Settings → Meet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MeetSettings {
    pub allow_edit: bool,
    /// Minutes after sending during which a message can be edited (0 = always).
    pub edit_minutes: u32,
    pub allow_delete: bool,
    /// Minutes after sending during which a message can be deleted (0 = always).
    pub delete_minutes: u32,
    /// Sending files and pictures.
    pub allow_files: bool,
    /// Largest file in MB (1 to 25).
    pub max_file_mb: u32,
    pub allow_polls: bool,
    /// Others see who has read what ("Seen").
    pub read_receipts: bool,
    /// Others see that someone is writing.
    pub typing: bool,
    /// Most people in a group conversation (2 to 250).
    pub max_group: u32,
    /// Previews (title, picture) of links in messages, fetched by the server.
    pub link_previews: bool,
    /// Sending messages later at a chosen time.
    pub schedule_send: bool,
    /// Seconds a call rings before it stops unanswered (10 to 120).
    pub ring_seconds: u32,
}

impl Default for MeetSettings {
    fn default() -> Self {
        MeetSettings { allow_edit: true, edit_minutes: 0, allow_delete: true, delete_minutes: 120, allow_files: true, max_file_mb: 25, allow_polls: true, read_receipts: true, typing: true, max_group: MAX_MEMBERS as u32, link_previews: true, schedule_send: true, ring_seconds: crate::calls::RING_SECONDS as u32 }
    }
}

impl MeetSettings {
    /// Values in their ranges (as the Admin Center stores them).
    pub fn clean(self) -> Self {
        MeetSettings { edit_minutes: self.edit_minutes.min(525_600), delete_minutes: self.delete_minutes.min(525_600), max_file_mb: self.max_file_mb.clamp(1, (MAX_FILE / 1024 / 1024) as u32), max_group: self.max_group.clamp(2, MAX_MEMBERS as u32), ring_seconds: self.ring_seconds.clamp(10, 120), ..self }
    }

    /// Largest file in bytes.
    pub fn max_file(&self) -> usize {
        (self.clean().max_file_mb as usize) * 1024 * 1024
    }

    /// Why a message sent at `created` can't be edited (or deleted) at `now`.
    pub fn refuse(&self, delete: bool, created: i64, now: i64) -> Option<String> {
        let (allowed, minutes) = if delete { (self.allow_delete, self.delete_minutes) } else { (self.allow_edit, self.edit_minutes) };
        let what = if delete { "deleted" } else { "edited" };
        if !allowed {
            return Some(format!("Messages can't be {what} on this server."));
        }
        if minutes > 0 && now - created > i64::from(minutes) * 60 {
            let span = if minutes % 60 == 0 { format!("{} hours", minutes / 60) } else { format!("{minutes} minutes") };
            return Some(format!("Messages can only be {what} within {span} of sending."));
        }
        None
    }
}
/// GIFs in chats (Admin Center → Settings → Meet): searched at GIPHY by
/// the server, which also fetches the picture someone picks and sends it as
/// a file, so the apps never talk to GIPHY themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GifSettings {
    pub enabled: bool,
    /// The GIPHY API key (empty: only GIFs people have themselves).
    pub giphy_key: String,
    /// Highest GIPHY content rating: g, pg, pg-13 or r.
    pub rating: String,
}

impl Default for GifSettings {
    fn default() -> Self {
        GifSettings { enabled: true, giphy_key: String::new(), rating: "g".into() }
    }
}

impl GifSettings {
    pub fn clean(mut self) -> Self {
        self.giphy_key = self.giphy_key.trim().chars().filter(|c| c.is_ascii_alphanumeric()).take(100).collect();
        if !["g", "pg", "pg-13", "r"].contains(&self.rating.as_str()) {
            self.rating = "g".into();
        }
        self
    }

    /// Whether the search can be offered.
    pub fn search(&self) -> bool {
        self.enabled && !self.giphy_key.is_empty()
    }
}

/// Whether a text is a GIPHY id (letters and digits).
pub fn is_gif_id(id: &str) -> bool {
    (4..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub const MAX_MEMBERS: usize = 250;
/// Pinned messages a conversation keeps.
pub const MAX_PINS: usize = 3;
pub const MAX_CHATS: i64 = 2000;
/// Bytes of group pictures in a list of conversations.
const MAX_PICTURES: i64 = 4 << 20;

/// Whether a message mentions someone: `@` and their first name, the part
/// of their address before the `@`, or the whole address.
pub fn mentions(text: &str, name: &str, email: &str) -> bool {
    let lower = text.to_lowercase();
    let email = email.to_lowercase();
    // Picked from the suggestions: @[Name](address), or @[Everyone](everyone).
    if !email.is_empty() && (lower.contains(&format!("]({email})")) || lower.contains("](everyone)")) {
        return true;
    }
    let first = name.split_whitespace().next().unwrap_or("").to_lowercase();
    let local = email.split('@').next().unwrap_or("").to_string();
    [first, local, email].iter().filter(|w| !w.is_empty()).any(|w| {
        let pat = format!("@{w}");
        lower.match_indices(&pat).any(|(i, _)| {
            let before = lower[..i].chars().next_back();
            let after = lower[i + pat.len()..].chars().next();
            before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !(c.is_alphanumeric() || c == '@' || c == '.' && lower[i + pat.len() + 1..].chars().next().is_some_and(char::is_alphanumeric)))
        })
    })
}

// --------------------------------------------------------- waking pollers

/// Who has news in their conversations. Everybody's apps wait for a change and
/// load their list again after it, so a change wakes only the people it
/// concerns: one busy conversation would otherwise keep the apps of the whole
/// server loading.
pub(crate) struct News {
    bell: tokio::sync::Notify,
    marks: Mutex<Marks>,
}

struct Marks {
    /// The change counter. It starts with the time in milliseconds, so that it
    /// is ahead of whatever the apps know from before a restart.
    seq: i64,
    /// The start, or a change that may concern anybody.
    all: i64,
    /// Everyone's last change.
    of: HashMap<i64, i64>,
}

impl Default for News {
    fn default() -> Self {
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_millis() as i64);
        News { bell: tokio::sync::Notify::new(), marks: Mutex::new(Marks { seq: start, all: start, of: HashMap::new() }) }
    }
}

impl News {
    fn marks(&self) -> MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// There is something new for these people (`None`: maybe for anybody).
    fn ring(&self, people: Option<&[i64]>) {
        let mut marks = self.marks();
        marks.seq += 1;
        let seq = marks.seq;
        match people {
            // People from other servers have negative ids; nobody waits for them here.
            Some(people) => marks.of.extend(people.iter().filter(|p| **p > 0).map(|p| (*p, seq))),
            None => {
                marks.all = seq;
                marks.of.clear();
            }
        }
        drop(marks);
        self.bell.notify_waiters();
    }

    /// The change counter once there is something new for `user` since `seen`.
    fn since(&self, user: i64, seen: i64) -> Option<i64> {
        let marks = self.marks();
        let last = marks.of.get(&user).map_or(marks.all, |s| (*s).max(marks.all));
        (last > seen || seen > marks.seq).then_some(marks.seq)
    }
}

/// Starts a conversation of these people.
fn new_chat(tx: &Tx<'_>, kind: &str, name: &str, by: i64, members: &[i64]) -> Result<i64> {
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM chat_members WHERE user_id = ?1", [by], |r| r.get(0))?;
    if n >= MAX_CHATS {
        bail!("You have too many conversations.");
    }
    let t = now();
    let id: i64 = tx.query_row("INSERT INTO chats (kind, name, created_by, created) VALUES (?1, ?2, ?3, ?4) RETURNING id", params![kind, name, by, t], |r| r.get(0))?;
    for m in members {
        tx.execute("INSERT INTO chat_members (chat_id, user_id, last_read, joined) VALUES (?1, ?2, 0, ?3)", params![id, *m, t])?;
    }
    Ok(id)
}

/// Someone joins a conversation; whoever is in it already stays as they are.
fn join_chat(tx: &Tx<'_>, chat_id: i64, user_id: i64, joined: i64, most: usize) -> Result<()> {
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM chat_members WHERE chat_id = ?1 AND user_id <> ?2", [chat_id, user_id], |r| r.get(0))?;
    if n as usize >= most {
        bail!("A conversation can have at most {most} people.");
    }
    tx.execute("INSERT INTO chat_members (chat_id, user_id, last_read, joined) VALUES (?1, ?2, 0, ?3) ON CONFLICT (chat_id, user_id) DO NOTHING", params![chat_id, user_id, joined])?;
    Ok(())
}

/// Takes a conversation away with everything in it.
fn forget_chat(tx: &Tx<'_>, chat_id: i64) -> Result<()> {
    for table in ["chat_members", "chat_files", "chat_reactions", "chat_replies", "chat_poll_votes", "chat_polls", "chat_saved", "chat_pins", "chat_scheduled", "chat_messages", "chat_notes", "site_channels"] {
        tx.execute(&format!("DELETE FROM {table} WHERE chat_id = ?1"), [chat_id])?;
    }
    tx.execute("UPDATE meeting_rooms SET chat_id = 0 WHERE chat_id = ?1", [chat_id])?;
    tx.execute("DELETE FROM chats WHERE id = ?1", [chat_id])?;
    Ok(())
}

/// The people of this server in a conversation.
fn people_in(tx: &Tx<'_>, chat_id: i64) -> Result<Vec<i64>> {
    tx.query_all("SELECT user_id FROM chat_members WHERE chat_id = ?1 AND user_id > 0", [chat_id], |r| r.get(0))
}

impl Store {
    /// Something changed in a conversation: the apps of its people look again.
    pub(crate) fn chat_changed(&self, chat_id: i64) {
        match self.db_read().query_all("SELECT user_id FROM chat_members WHERE chat_id = ?1 AND user_id > 0", [chat_id], |r| r.get(0)) {
            Ok(people) => self.news.ring(Some(&people)),
            // Rather everybody once too often than a change nobody hears of.
            Err(e) => {
                tracing::warn!("who is in conversation {chat_id}: {e:#}");
                self.news.ring(None);
            }
        }
    }

    /// Something changed in someone's own view of their conversations.
    pub(crate) fn chats_changed_for(&self, user_id: i64) {
        self.news.ring(Some(&[user_id]));
    }

    /// The current change counter.
    pub fn chat_seq(&self) -> i64 {
        self.news.marks().seq
    }

    /// Wait until something in `user_id`'s conversations changes after
    /// `seen`, at most `timeout`: the new counter, or `seen` again.
    pub async fn chat_wait(&self, user_id: i64, seen: i64, timeout: Duration) -> i64 {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let rung = self.news.bell.notified();
            if let Some(seq) = self.news.since(user_id, seen) {
                return seq;
            }
            if tokio::time::timeout_at(deadline, rung).await.is_err() {
                return seen;
            }
        }
    }
}

pub(crate) const MSG_COLS: &str = "m.id, m.chat_id, m.user_id, COALESCE(NULLIF(u.name, ''), u.email, NULLIF(fc.name, ''), fc.address, ''), m.body, m.created, m.edited, m.deleted, f.id, f.name, f.content_type, f.size, m.fmt, m.importance, m.fwd";
pub(crate) const MSG_FROM: &str = "chat_messages m LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id LEFT JOIN chat_files f ON f.message_id = m.id";

const MEMBER_COLS: &str = "m.user_id, COALESCE(u.email, fc.address), COALESCE(u.name, fc.name), m.last_read";
const MEMBER_FROM: &str = "chat_members m LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id WHERE (u.id IS NOT NULL OR fc.id IS NOT NULL)";
const MEMBER_ORDER: &str = "LOWER(COALESCE(NULLIF(u.name, ''), u.email, NULLIF(fc.name, ''), fc.address))";

fn member_row(r: &crate::db::Row) -> Result<ChatMember> {
    let user_id: i64 = r.get(0)?;
    Ok(ChatMember { user_id, email: r.get(1)?, name: r.get(2)?, last_read: r.get(3)?, external: user_id < 0 })
}

pub(crate) fn msg_row(r: &crate::db::Row) -> Result<ChatMessage> {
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
        file: match r.get::<_, Option<i64>>(8)? {
            Some(id) if deleted == 0 => Some(ChatFile { id, name: r.get(9)?, content_type: r.get(10)?, size: r.get(11)? }),
            _ => None,
        },
        reply: None,
        reactions: Vec::new(),
        poll: None,
        fmt: r.get::<_, i64>(12)? != 0,
        importance: r.get(13)?,
        forward: match r.get::<_, String>(14)? {
            f if f.is_empty() || deleted != 0 => None,
            f => serde_json::from_str(&f).ok(),
        },
        saved: false,
    })
}

impl Store {
    pub fn chat(&self, id: i64) -> Result<Option<Chat>> {
        self.db_read()
            .query_row("SELECT id, kind, name, created_by, created FROM chats WHERE id = ?1", [id], |r| Ok(Chat { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, created_by: r.get(3)?, created: r.get(4)? }))
            .optional()
    }

    pub fn chat_members(&self, chat_id: i64) -> Result<Vec<ChatMember>> {
        self.db_read().query_all(&format!("SELECT {MEMBER_COLS} FROM {MEMBER_FROM} AND m.chat_id = ?1 ORDER BY {MEMBER_ORDER}"), [chat_id], member_row)
    }

    /// A meeting chat's shared notes: text, when and by whom last changed.
    pub fn chat_notes(&self, chat_id: i64) -> Result<(String, i64, String)> {
        Ok(self
            .db_read()
            .query_row("SELECT body, updated, updated_by FROM chat_notes WHERE chat_id = ?1", [chat_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?
            .unwrap_or_default())
    }

    /// Saves notes that were read as they stood at `base`. `None`: someone
    /// else has changed them since.
    pub fn save_chat_notes(&self, chat_id: i64, body: &str, by: &str, base: Option<i64>) -> Result<Option<i64>> {
        self.room_for(body.len())?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let (text, updated): (String, i64) = tx.query_row("SELECT body, updated FROM chat_notes WHERE chat_id = ?1", [chat_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or_default();
        if base.is_some_and(|b| b != updated) && text != body {
            return Ok(None);
        }
        // Later than before, also within the same second: who has read the
        // ones before hasn't seen these.
        let at = now().max(updated + 1);
        tx.execute(
            "INSERT INTO chat_notes (chat_id, body, updated, updated_by) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (chat_id) DO UPDATE SET body = excluded.body, updated = excluded.updated, updated_by = excluded.updated_by",
            params![chat_id, body, at, by],
        )?;
        tx.commit()?;
        Ok(Some(at))
    }

    /// When `user` joined the conversation, if they are in it.
    pub fn chat_joined(&self, chat_id: i64, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT joined FROM chat_members WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id], |r| r.get(0)).optional()
    }

    /// The direct conversation of two people, made when needed.
    pub fn direct_chat(&self, a: i64, b: i64) -> Result<i64> {
        if a == b {
            bail!("A conversation needs someone else.");
        }
        const FIND: &str = "SELECT c.id FROM chat_members x JOIN chat_members y ON y.chat_id = x.chat_id AND y.user_id = ?2 JOIN chats c ON c.id = x.chat_id WHERE x.user_id = ?1 AND c.kind = 'direct' ORDER BY c.id LIMIT 1";
        if let Some(id) = self.db_read().query_opt(FIND, [a, b], |r| r.get(0))? {
            return Ok(id);
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        // Both may write to each other for the first time at the same moment.
        if let Some(id) = tx.query_opt(FIND, [a, b], |r| r.get(0))? {
            return Ok(id);
        }
        let id = new_chat(&tx, "direct", "", a, &[a, b])?;
        tx.commit()?;
        drop(db);
        self.news.ring(Some(&[a, b]));
        Ok(id)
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
        let mut db = self.db();
        let tx = db.transaction()?;
        let id = new_chat(&tx, "group", &name, by, &all)?;
        tx.commit()?;
        drop(db);
        self.news.ring(Some(&all));
        Ok(id)
    }

    pub fn add_chat_member(&self, chat_id: i64, user_id: i64) -> Result<()> {
        self.add_chat_member_from(chat_id, user_id, now(), MAX_MEMBERS)
    }

    /// Someone joins and sees what was written from `joined` on; `most`
    /// people can be in the conversation.
    pub fn add_chat_member_from(&self, chat_id: i64, user_id: i64, joined: i64, most: usize) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        join_chat(&tx, chat_id, user_id, joined, most)?;
        tx.commit()?;
        drop(db);
        self.chat_changed(chat_id);
        Ok(())
    }

    /// Someone leaves; a conversation nobody is in goes away.
    pub fn leave_chat(&self, chat_id: i64, user_id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let people = people_in(&tx, chat_id)?;
        tx.execute("DELETE FROM chat_members WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id])?;
        // People from other servers don't keep a conversation.
        if people_in(&tx, chat_id)?.is_empty() {
            forget_chat(&tx, chat_id)?;
        }
        tx.commit()?;
        drop(db);
        self.news.ring(Some(&people));
        Ok(())
    }

    /// Remove a conversation with everything in it (the caller removes its
    /// files from disk).
    pub fn delete_chat(&self, chat_id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let people = people_in(&tx, chat_id)?;
        forget_chat(&tx, chat_id)?;
        tx.commit()?;
        drop(db);
        self.news.ring(Some(&people));
        Ok(())
    }

    pub fn rename_chat(&self, chat_id: i64, name: &str) -> Result<()> {
        let name: String = name.trim().chars().take(100).collect();
        self.db().execute("UPDATE chats SET name = ?2 WHERE id = ?1 AND kind IN ('group', 'channel', 'meeting')", params![chat_id, &name])?;
        self.chat_changed(chat_id);
        Ok(())
    }

    pub fn post_chat_message(&self, chat_id: i64, user_id: i64, body: &str) -> Result<ChatMessage> {
        self.post_chat_reply(chat_id, user_id, body, None)
    }

    /// A message, possibly answering another one of the same conversation.
    pub fn post_chat_reply(&self, chat_id: i64, user_id: i64, body: &str, reply_to: Option<i64>) -> Result<ChatMessage> {
        self.post_chat(chat_id, user_id, body, SendOpts { reply_to, ..Default::default() })
    }

    /// A message with everything it can carry (see [`SendOpts`]).
    pub fn post_chat(&self, chat_id: i64, user_id: i64, body: &str, o: SendOpts) -> Result<ChatMessage> {
        let reply_to = o.reply_to;
        if let Some(r) = reply_to
            && self.chat_message(r)?.is_none_or(|m| m.chat_id != chat_id)
        {
            bail!("The message you answer is not in this conversation.");
        }
        let body = body.trim_end();
        if body.trim().is_empty() && o.forward.is_none() {
            bail!("The message is empty.");
        }
        if body.len() > MAX_BODY {
            bail!("The message is too long.");
        }
        self.room_for(body.len())?;
        let body = &if o.fmt { flat_quotes(body) } else { body.to_string() };
        let t = now();
        let id: i64 = {
            let mut db = self.db();
            let tx = db.transaction()?;
            // One that waited leaves the queue in the same step: it is neither
            // lost nor sent twice, whatever happens in between.
            if let Some(waiting) = o.waiting
                && tx.execute("DELETE FROM chat_scheduled WHERE id = ?1", [waiting])? == 0
            {
                bail!("The message doesn't wait any more.");
            }
            let fwd = o.forward.as_ref().map(|f| f.to_string()).unwrap_or_default();
            let id = tx.query_row(
                "INSERT INTO chat_messages (chat_id, user_id, body, created, edited, deleted, fmt, importance, fwd) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, ?7) RETURNING id",
                params![chat_id, user_id, body, t, o.fmt as i64, o.importance.clamp(0, 2), &fwd],
                |r| r.get(0),
            )?;
            // Writing reads everything before.
            tx.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, id])?;
            if let Some(r) = reply_to {
                tx.execute("INSERT INTO chat_replies (message_id, chat_id, reply_to) VALUES (?1, ?2, ?3)", params![id, chat_id, r])?;
            }
            if let Some(spec) = &o.poll {
                tx.execute("INSERT INTO chat_polls (message_id, chat_id, spec, closed) VALUES (?1, ?2, ?3, 0)", params![id, chat_id, spec.to_string()])?;
            }
            tx.commit()?;
            id
        };
        self.chat_changed(chat_id);
        let mut v = vec![self.chat_message(id)?.ok_or_else(|| anyhow::anyhow!("message vanished"))?];
        self.add_extras(&mut v)?;
        Ok(v.remove(0))
    }

    /// A message carrying a file (stored by the caller under the returned
    /// file id).
    pub fn post_chat_file(&self, chat_id: i64, user_id: i64, name: &str, content_type: &str, size: i64, text: &str) -> Result<(ChatMessage, i64)> {
        self.post_chat_file_with(chat_id, user_id, name, content_type, size, text, SendOpts::default())
    }

    /// A file message with formatting, importance or a forwarded original.
    #[allow(clippy::too_many_arguments)]
    pub fn post_chat_file_with(&self, chat_id: i64, user_id: i64, name: &str, content_type: &str, size: i64, text: &str, o: SendOpts) -> Result<(ChatMessage, i64)> {
        let name: String = name.trim().chars().filter(|c| !c.is_control() && *c != '/' && *c != '\\').take(200).collect();
        if name.is_empty() {
            bail!("The file needs a name.");
        }
        if text.len() > MAX_BODY {
            bail!("The message is too long.");
        }
        self.room_for(text.len())?;
        let text = &if o.fmt { flat_quotes(text) } else { text.to_string() };
        let t = now();
        let (id, fid): (i64, i64) = {
            let mut db = self.db();
            let tx = db.transaction()?;
            let fwd = o.forward.as_ref().map(|f| f.to_string()).unwrap_or_default();
            let id: i64 = tx.query_row(
                "INSERT INTO chat_messages (chat_id, user_id, body, created, edited, deleted, fmt, importance, fwd) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, ?7) RETURNING id",
                params![chat_id, user_id, text.trim_end(), t, o.fmt as i64, o.importance.clamp(0, 2), &fwd],
                |r| r.get(0),
            )?;
            let ct: String = content_type.chars().take(100).collect();
            let fid: i64 = tx.query_row("INSERT INTO chat_files (chat_id, message_id, name, content_type, size) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id", params![chat_id, id, &name, &ct, size], |r| r.get(0))?;
            tx.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, id])?;
            tx.commit()?;
            (id, fid)
        };
        self.chat_changed(chat_id);
        Ok((self.chat_message(id)?.ok_or_else(|| anyhow::anyhow!("message vanished"))?, fid))
    }

    /// A file of a conversation: (chat, message, name, content type).
    pub fn chat_file(&self, id: i64) -> Result<Option<(i64, i64, String, String)>> {
        self.db_read()
            .query_row("SELECT f.chat_id, f.message_id, f.name, f.content_type FROM chat_files f JOIN chat_messages m ON m.id = f.message_id WHERE f.id = ?1 AND m.deleted = 0", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()
    }

    /// The ids of a message's files (to remove them from disk).
    pub fn chat_message_files(&self, message_id: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id FROM chat_files WHERE message_id = ?1")?;
        st.query_map([message_id], |r| r.get(0))
    }

    pub fn chat_message(&self, id: i64) -> Result<Option<ChatMessage>> {
        self.db_read()
            .query_row(&format!("SELECT {MSG_COLS} FROM {MSG_FROM} WHERE m.id = ?1"), [id], msg_row)
            .optional()
    }

    /// Change or remove a message (its author only, checked by the caller).
    pub fn edit_chat_message(&self, id: i64, body: Option<&str>) -> Result<()> {
        self.edit_chat_message_fmt(id, body, None)
    }

    /// Change a message, saying whether its text is formatted (`None` keeps
    /// it), or remove it. A removed message keeps its text and file for
    /// [`UNDO_DELETE_SECS`] so its author can take the deletion back (see
    /// [`Store::restore_chat_message`]); nobody else sees them meanwhile.
    pub fn edit_chat_message_fmt(&self, id: i64, body: Option<&str>, fmt: Option<bool>) -> Result<()> {
        match body {
            Some(b) => {
                let b = b.trim_end();
                if b.trim().is_empty() || b.len() > MAX_BODY {
                    bail!("The message is empty or too long.");
                }
                let formatted = match fmt {
                    Some(f) => f,
                    None => self.chat_message(id)?.is_some_and(|m| m.fmt),
                };
                let b = &if formatted { flat_quotes(b) } else { b.to_string() };
                self.db().execute("UPDATE chat_messages SET body = ?2, edited = ?3, fmt = ?4 WHERE id = ?1 AND deleted = 0", params![id, b, now(), formatted as i64])?;
            }
            None => {
                let mut db = self.db();
                let tx = db.transaction()?;
                tx.execute("UPDATE chat_messages SET deleted = 1, edited = ?2 WHERE id = ?1 AND deleted = 0", params![id, now()])?;
                tx.execute("DELETE FROM chat_pins WHERE message_id = ?1", [id])?;
                tx.commit()?;
            }
        }
        self.chat_message_changed(id)
    }

    /// The apps of the people who see this message look again.
    fn chat_message_changed(&self, id: i64) -> Result<()> {
        let chat: Option<i64> = self.db_read().query_opt("SELECT chat_id FROM chat_messages WHERE id = ?1", [id], |r| r.get(0))?;
        chat.into_iter().for_each(|c| self.chat_changed(c));
        Ok(())
    }

    /// Bring back a message deleted less than [`UNDO_DELETE_SECS`] ago.
    pub fn restore_chat_message(&self, id: i64) -> Result<bool> {
        let n = self.db().execute("UPDATE chat_messages SET deleted = 0 WHERE id = ?1 AND deleted = 1 AND edited >= ?2", params![id, now() - UNDO_DELETE_SECS])?;
        self.chat_message_changed(id)?;
        Ok(n > 0)
    }

    /// Wipe what deleted messages kept for undoing, a portion of them; returns
    /// (chat, file id) of the files to remove from disk, and whether there may
    /// be more. A wiped message is marked with 2, so it isn't looked at again.
    pub fn purge_deleted_chat_messages(&self) -> Result<(Vec<(i64, i64)>, bool)> {
        const PORTION: usize = 500;
        let mut db = self.db();
        let tx = db.transaction()?;
        let gone: Vec<i64> = tx.query_all("SELECT id FROM chat_messages WHERE deleted = 1 AND edited < ?1 ORDER BY edited LIMIT ?2", [now() - UNDO_DELETE_SECS, PORTION as i64], |r| r.get(0))?;
        if gone.is_empty() {
            return Ok(Default::default());
        }
        let list = sql_list(&gone);
        let files = tx.query_all(&format!("SELECT chat_id, id FROM chat_files WHERE message_id IN ({list})"), params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for table in ["chat_files", "chat_reactions", "chat_saved", "chat_poll_votes"] {
            tx.execute(&format!("DELETE FROM {table} WHERE message_id IN ({list})"), params![])?;
        }
        tx.execute(&format!("UPDATE chat_messages SET body = '', fwd = '', deleted = 2 WHERE id IN ({list})"), params![])?;
        tx.commit()?;
        Ok((files, gone.len() == PORTION))
    }

    /// The text of a message, deleted or not (for undoing a deletion).
    pub fn chat_message_deleted_at(&self, id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT edited FROM chat_messages WHERE id = ?1 AND deleted = 1", [id], |r| r.get(0)).optional()
    }

    /// Save a message for oneself (Teams' "Save this message") or take it
    /// back out of the saved list.
    pub fn save_chat_message(&self, message_id: i64, chat_id: i64, user_id: i64, on: bool) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM chat_saved WHERE user_id = ?1 AND message_id = ?2", params![user_id, message_id])?;
        if on {
            db.execute("INSERT INTO chat_saved (user_id, message_id, chat_id, created) VALUES (?1, ?2, ?3, ?4)", params![user_id, message_id, chat_id, now()])?;
        }
        drop(db);
        self.chats_changed_for(user_id);
        Ok(())
    }

    /// Marks those of these messages of one conversation that someone saved.
    pub fn fill_saved(&self, user_id: i64, v: &mut [ChatMessage]) -> Result<()> {
        let ids: Vec<i64> = v.iter().map(|m| m.id).collect();
        for part in ids.chunks(500) {
            let saved: HashSet<i64> = self.db_read().query_all(&format!("SELECT message_id FROM chat_saved WHERE user_id = ?1 AND message_id IN ({})", sql_list(part)), [user_id], |r| r.get(0))?.into_iter().collect();
            v.iter_mut().filter(|m| saved.contains(&m.id)).for_each(|m| m.saved = true);
        }
        Ok(())
    }

    /// Someone's saved messages, the latest saved first, in conversations
    /// they are still in.
    pub fn saved_chat_messages(&self, user_id: i64) -> Result<Vec<(ChatMessage, i64)>> {
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {MSG_COLS}, s.created FROM chat_saved s JOIN chat_messages m ON m.id = s.message_id JOIN chat_members cm ON cm.chat_id = m.chat_id AND cm.user_id = ?1 LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id LEFT JOIN chat_files f ON f.message_id = m.id \
             WHERE s.user_id = ?1 AND m.deleted = 0 AND m.created >= cm.joined ORDER BY s.created DESC LIMIT 500"
        ))?;
        st.query_map([user_id], |r| Ok((msg_row(r)?, r.get(15)?)))
    }

    /// Pin a message at the top of its conversation for everyone, or unpin
    /// it. At most [`MAX_PINS`] stay pinned; the oldest pin goes.
    pub fn pin_chat_message(&self, message_id: i64, chat_id: i64, user_id: i64, on: bool) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM chat_pins WHERE chat_id = ?1 AND message_id = ?2", params![chat_id, message_id])?;
        if on {
            tx.execute("INSERT INTO chat_pins (chat_id, message_id, user_id, created) VALUES (?1, ?2, ?3, ?4)", params![chat_id, message_id, user_id, now()])?;
            let old: Vec<i64> = tx.query_all("SELECT message_id FROM chat_pins WHERE chat_id = ?1 ORDER BY created DESC, message_id DESC", [chat_id], |r| r.get(0))?;
            for m in old.iter().skip(MAX_PINS) {
                tx.execute("DELETE FROM chat_pins WHERE chat_id = ?1 AND message_id = ?2", params![chat_id, m])?;
            }
        }
        tx.commit()?;
        drop(db);
        self.chat_changed(chat_id);
        Ok(())
    }

    /// The pinned messages of a conversation, newest pin first, with who
    /// pinned them.
    pub fn chat_pins(&self, chat_id: i64) -> Result<Vec<(ChatMessage, String, i64)>> {
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {MSG_COLS}, COALESCE(NULLIF(pu.name, ''), pu.email, ''), p.created FROM chat_pins p JOIN chat_messages m ON m.id = p.message_id LEFT JOIN users pu ON pu.id = p.user_id LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id LEFT JOIN chat_files f ON f.message_id = m.id \
             WHERE p.chat_id = ?1 AND m.deleted = 0 ORDER BY p.created DESC, p.message_id DESC"
        ))?;
        st.query_map([chat_id], |r| Ok((msg_row(r)?, r.get(15)?, r.get(16)?)))
    }

    /// Mark a conversation unread from one message on ("Mark as unread"
    /// on a message).
    pub fn unread_from(&self, chat_id: i64, user_id: i64, message_id: i64) -> Result<()> {
        let db = self.db();
        let before: i64 = db.query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages WHERE chat_id = ?1 AND id < ?2", params![chat_id, message_id], |r| r.get(0))?;
        db.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, before])?;
        drop(db);
        self.chats_changed_for(user_id);
        Ok(())
    }

    /// Urgent messages someone has not read, sent in the last twenty
    /// minutes: (chat, message id, created, author, text, chat name, direct).
    pub fn urgent_unread(&self, user_id: i64, since: i64) -> Result<Vec<(ChatNotice, i64)>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT x.chat_id, x.id, COALESCE(NULLIF(u.name, ''), u.email, ''), x.body, c.name, c.kind, x.fmt, x.created FROM chat_messages x JOIN chat_members m ON m.chat_id = x.chat_id AND m.user_id = ?1 JOIN chats c ON c.id = x.chat_id LEFT JOIN users u ON u.id = x.user_id \
             WHERE x.importance = 2 AND x.created >= ?2 AND x.id > m.last_read AND x.user_id <> ?1 AND x.deleted = 0 AND x.created >= m.joined ORDER BY x.id LIMIT 50",
        )?;
        st.query_map(params![user_id, since], |r| {
            let kind: String = r.get(5)?;
            Ok((
                ChatNotice { chat: r.get(0)?, id: r.get(1)?, author: r.get(2)?, text: plain(&r.get::<_, String>(3)?, r.get::<_, i64>(6)? != 0), name: r.get(4)?, direct: kind == "direct", channel: kind == "channel" },
                r.get(7)?,
            ))
        })
    }

    /// Every file and picture sent in a conversation since `joined`, newest
    /// first: `pictures` picks images (GIFs too) or, when false, the other
    /// files. For the Files and Photos tabs.
    pub fn chat_files_of(&self, chat_id: i64, joined: i64, pictures: bool, before: i64, limit: i64) -> Result<Vec<ChatMessage>> {
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {MSG_COLS} FROM chat_files f JOIN chat_messages m ON m.id = f.message_id LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id \
             WHERE f.chat_id = ?1 AND m.created >= ?2 AND m.deleted = 0 AND (?3 = 0 OR f.message_id < ?3) \
             AND (CASE WHEN f.content_type IN ('image/png', 'image/jpeg', 'image/gif', 'image/webp') THEN 1 ELSE 0 END) = ?4 ORDER BY f.message_id DESC LIMIT ?5"
        ))?;
        st.query_map(params![chat_id, joined, before, i64::from(pictures), limit], msg_row)
    }

    /// The conversation of a meeting room, made when the first person with
    /// an account joins; everyone with an account who joins is added.
    pub fn join_meeting_chat(&self, room: &crate::meetings::MeetingRoom, user_id: i64) -> Result<i64> {
        const FIND: &str = "SELECT c.id FROM meeting_rooms r JOIN chats c ON c.id = r.chat_id AND c.kind = 'meeting' WHERE r.id = ?1";
        if let Some(id) = self.db_read().query_opt(FIND, [room.id], |r| r.get(0))?
            && self.chat_joined(id, user_id)?.is_some()
        {
            self.unhide_chat(id, user_id)?;
            return Ok(id);
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        // The first two may come at the same moment.
        let id = match tx.query_opt(FIND, [room.id], |r| r.get(0))? {
            Some(id) => {
                join_chat(&tx, id, user_id, now(), MAX_MEMBERS)?;
                id
            }
            None => {
                let name = if room.title.trim().is_empty() { "Meeting" } else { &room.title };
                let id = new_chat(&tx, "meeting", name, user_id, &[user_id])?;
                tx.execute("UPDATE meeting_rooms SET chat_id = ?2 WHERE id = ?1", params![room.id, id])?;
                id
            }
        };
        tx.commit()?;
        drop(db);
        self.chat_changed(id);
        Ok(id)
    }

    /// The meeting room a meeting conversation belongs to.
    pub fn meeting_room_of_chat(&self, chat_id: i64) -> Result<Option<crate::meetings::MeetingRoom>> {
        Ok(self.meeting_rooms_of_chats(&[chat_id])?.remove(&chat_id))
    }

    /// Messages of a conversation since `joined`, older than `before` (0 =
    /// newest), oldest first.
    pub fn chat_messages(&self, chat_id: i64, joined: i64, before: i64, limit: i64) -> Result<Vec<ChatMessage>> {
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {MSG_COLS} FROM {MSG_FROM} WHERE m.chat_id = ?1 AND m.created >= ?2 AND (?3 = 0 OR m.id < ?3) ORDER BY m.id DESC LIMIT ?4"
        ))?;
        let mut v = st.query_map(params![chat_id, joined, before, limit], msg_row)?;
        drop(st);
        drop(db);
        v.reverse();
        self.add_extras(&mut v)?;
        Ok(v)
    }

    /// Fill in what messages answer and their reactions.
    pub(crate) fn add_extras(&self, v: &mut [ChatMessage]) -> Result<()> {
        let ids: Vec<i64> = v.iter().map(|m| m.id).collect();
        let quote = |r: &crate::db::Row| {
            let id: i64 = r.get(0)?;
            let deleted: i64 = r.get(8)?;
            let text: String = if deleted != 0 { String::new() } else { plain(&r.get::<_, String>(5)?, r.get::<_, i64>(13)? != 0).chars().take(200).collect() };
            Ok((id, ChatQuote { id: r.get(1)?, author: r.get(4)?, text, deleted: deleted != 0, file: deleted == 0 && r.get::<_, Option<i64>>(9)?.is_some() }))
        };
        let mut quotes: HashMap<i64, ChatQuote> = HashMap::new();
        let mut reactions: HashMap<i64, Vec<ChatReaction>> = HashMap::new();
        for part in ids.chunks(500) {
            let list = sql_list(part);
            let db = self.db_read();
            quotes.extend(db.query_all(
                &format!("SELECT r.message_id, {MSG_COLS} FROM chat_replies r JOIN chat_messages m ON m.id = r.reply_to LEFT JOIN users u ON u.id = m.user_id LEFT JOIN fed_contacts fc ON fc.id = -m.user_id LEFT JOIN chat_files f ON f.message_id = m.id WHERE r.message_id IN ({list})"),
                params![],
                quote,
            )?);
            let given: Vec<(i64, String, i64)> = db.query_all(&format!("SELECT message_id, emoji, user_id FROM chat_reactions WHERE message_id IN ({list}) ORDER BY created, user_id"), params![], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            for (message, emoji, user) in given {
                let all = reactions.entry(message).or_default();
                match all.iter_mut().find(|r| r.emoji == emoji) {
                    Some(r) => r.users.push(user),
                    None => all.push(ChatReaction { emoji, users: vec![user] }),
                }
            }
        }
        for m in v.iter_mut() {
            m.reply = quotes.remove(&m.id);
            if !m.deleted {
                m.reactions = reactions.remove(&m.id).unwrap_or_default();
            }
        }
        Ok(())
    }

    /// Give or take back a reaction; returns whether it is now given.
    pub fn toggle_chat_reaction(&self, message_id: i64, user_id: i64, emoji: &str) -> Result<bool> {
        if !is_emoji(emoji) {
            bail!("Unknown reaction.");
        }
        let m = self.chat_message(message_id)?.filter(|m| !m.deleted).ok_or_else(|| anyhow::anyhow!("The message is gone."))?;
        let db = self.db();
        let gone = db.execute("DELETE FROM chat_reactions WHERE message_id = ?1 AND user_id = ?2 AND emoji = ?3", params![message_id, user_id, emoji])?;
        if gone == 0 {
            let own: i64 = db.query_row("SELECT COUNT(*) FROM chat_reactions WHERE message_id = ?1 AND user_id = ?2", params![message_id, user_id], |r| r.get(0))?;
            if own >= MAX_REACTIONS {
                bail!("You have already added {MAX_REACTIONS} reactions to this message.");
            }
            db.execute("INSERT INTO chat_reactions (message_id, chat_id, user_id, emoji, created) VALUES (?1, ?2, ?3, ?4, ?5)", params![message_id, m.chat_id, user_id, emoji, now()])?;
        }
        drop(db);
        self.chat_changed(m.chat_id);
        Ok(gone == 0)
    }

    /// Mark everything read; returns whether anything was unread.
    pub fn mark_chat_read(&self, chat_id: i64, user_id: i64) -> Result<bool> {
        let db = self.db();
        let last: i64 = db.query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        let marked = db.execute("UPDATE chat_members SET marked_unread = 0 WHERE chat_id = ?1 AND user_id = ?2 AND marked_unread <> 0", params![chat_id, user_id])? > 0;
        let read = db.execute("UPDATE chat_members SET last_read = ?3 WHERE chat_id = ?1 AND user_id = ?2 AND last_read < ?3", params![chat_id, user_id, last])? > 0;
        drop(db);
        if marked {
            self.chats_changed_for(user_id);
        }
        Ok(read)
    }

    /// Pin, mute, mark unread or hide a conversation in someone's own list.
    pub fn set_chat_prefs(&self, chat_id: i64, user_id: i64, p: ChatPrefs) -> Result<()> {
        if p.unread == Some(false) {
            self.mark_chat_read(chat_id, user_id)?;
        }
        let db = self.db();
        if let Some(on) = p.pinned {
            db.execute("UPDATE chat_members SET pinned = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, on as i64])?;
        }
        if let Some(on) = p.muted {
            db.execute("UPDATE chat_members SET muted = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, on as i64])?;
        }
        if let Some(n) = p.notify {
            db.execute("UPDATE chat_members SET notify = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, n.clamp(0, 1)])?;
        }
        if p.unread == Some(true) {
            db.execute("UPDATE chat_members SET marked_unread = 1 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id])?;
        }
        if let Some(on) = p.hidden {
            // Hidden until a message newer than the newest one now comes.
            let last: i64 = db.query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
            let mark = if on { last.max(1) } else { 0 };
            db.execute("UPDATE chat_members SET hidden = ?3 WHERE chat_id = ?1 AND user_id = ?2", params![chat_id, user_id, mark])?;
        }
        drop(db);
        self.chats_changed_for(user_id);
        Ok(())
    }

    /// Delete a conversation for one person (like Teams' "Delete chat"):
    /// its messages so far are gone for them and it leaves their list until
    /// someone writes again. The others keep everything.
    pub fn clear_chat_for(&self, chat_id: i64, user_id: i64) -> Result<()> {
        let db = self.db();
        let last: i64 = db.query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        // `joined` marks where someone's view of the conversation starts.
        let from: i64 = db.query_row("SELECT COALESCE(MAX(created), 0) FROM chat_messages WHERE chat_id = ?1", [chat_id], |r| r.get(0))?;
        db.execute(
            "UPDATE chat_members SET joined = ?3, last_read = ?4, hidden = ?5, marked_unread = 0 WHERE chat_id = ?1 AND user_id = ?2",
            params![chat_id, user_id, (now().max(from)) + 1, last, last.max(1)],
        )?;
        drop(db);
        self.chats_changed_for(user_id);
        Ok(())
    }

    /// Someone's conversations, the latest first. Every app of everybody in a
    /// conversation asks for them after each message there, so a few questions
    /// answer for all of them together. The last messages come without what
    /// they answer and without reactions.
    pub fn chats_for(&self, user_id: i64) -> Result<Vec<ChatSummary>> {
        struct Row {
            of: ChatSummary,
            joined: i64,
            hidden: i64,
            newest: i64,
            picture: i64,
        }
        let db = self.db_read();
        let mut rows = db.query_all(
            "SELECT c.id, c.kind, c.name, c.created_by, c.created, m.joined, m.pinned, m.muted, m.hidden, m.marked_unread, m.notify, LENGTH(c.picture), \
             COALESCE((SELECT MAX(x.id) FROM chat_messages x WHERE x.chat_id = c.id), 0) AS newest \
             FROM chat_members m JOIN chats c ON c.id = m.chat_id WHERE m.user_id = ?1 ORDER BY newest DESC, c.id DESC",
            [user_id],
            |r| {
                let chat = Chat { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, created_by: r.get(3)?, created: r.get(4)? };
                let of = ChatSummary { chat, members: Vec::new(), last: None, unread: 0, pinned: r.get(6)?, muted: r.get(7)?, marked_unread: r.get(9)?, notify: r.get(10)?, picture: String::new() };
                Ok(Row { of, joined: r.get(5)?, hidden: r.get(8)?, picture: r.get(11)?, newest: r.get(12)? })
            },
        )?;
        // Hidden (or deleted for this person) until someone writes again.
        rows.retain(|r| r.hidden == 0 || r.newest > r.hidden);
        // Others can add one to any number of conversations.
        let mut n = 0;
        rows.retain(|r| {
            n += 1;
            n <= MAX_CHATS || r.of.pinned
        });
        let ids: Vec<i64> = rows.iter().map(|r| r.of.chat.id).collect();
        // Their pictures come along as long as they are small together.
        let mut pictures = 0;
        let with_picture: Vec<i64> = rows
            .iter()
            .filter(|r| {
                pictures += r.picture;
                r.picture > 0 && pictures <= MAX_PICTURES
            })
            .map(|r| r.of.chat.id)
            .collect();
        let mut picture: HashMap<i64, String> = HashMap::new();
        for part in with_picture.chunks(500) {
            picture.extend(db.query_all(&format!("SELECT id, picture FROM chats WHERE id IN ({})", sql_list(part)), params![], |r| Ok((r.get(0)?, r.get(1)?)))?);
        }
        let mut last: HashMap<i64, ChatMessage> = HashMap::new();
        let newest: Vec<i64> = rows.iter().map(|r| r.newest).filter(|m| *m > 0).collect();
        for part in newest.chunks(500) {
            last.extend(db.query_all(&format!("SELECT {MSG_COLS} FROM {MSG_FROM} WHERE m.id IN ({})", sql_list(part)), params![], msg_row)?.into_iter().map(|m| (m.chat_id, m)));
        }
        let unread: HashMap<i64, i64> = db
            .query_all(
                "SELECT x.chat_id, COUNT(*) FROM chat_members m JOIN chat_messages x ON x.chat_id = m.chat_id AND x.id > m.last_read \
                 WHERE m.user_id = ?1 AND x.user_id <> ?1 AND x.created >= m.joined AND x.deleted = 0 GROUP BY x.chat_id",
                [user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .into_iter()
            .collect();
        let mut members: HashMap<i64, Vec<ChatMember>> = HashMap::new();
        for part in ids.chunks(500) {
            let of = |r: &crate::db::Row| Ok((r.get(4)?, member_row(r)?));
            for (chat, m) in db.query_all(&format!("SELECT {MEMBER_COLS}, m.chat_id FROM {MEMBER_FROM} AND m.chat_id IN ({}) ORDER BY m.chat_id, {MEMBER_ORDER}", sql_list(part)), params![], of)? {
                members.entry(chat).or_default().push(m);
            }
        }
        drop(db);
        let whole = |r: Row| {
            let id = r.of.chat.id;
            let unread = unread.get(&id).copied().unwrap_or(0);
            let last = last.remove(&id).filter(|m| m.created >= r.joined);
            ChatSummary { members: members.remove(&id).unwrap_or_default(), last, unread, marked_unread: r.of.marked_unread && unread == 0, picture: picture.remove(&id).unwrap_or_default(), ..r.of }
        };
        Ok(rows.into_iter().map(whole).collect())
    }

    /// The meeting rooms these conversations belong to.
    pub fn meeting_rooms_of_chats(&self, chats: &[i64]) -> Result<HashMap<i64, crate::meetings::MeetingRoom>> {
        let mut rooms = HashMap::new();
        for part in chats.chunks(500) {
            let of = |r: &crate::db::Row| Ok((r.get(5)?, crate::meetings::room_row(r)?));
            rooms.extend(self.db_read().query_all(&format!("SELECT id, token, owner_id, title, created, chat_id FROM meeting_rooms WHERE chat_id IN ({})", sql_list(part)), params![], of)?);
        }
        Ok(rooms)
    }

    /// Of these people, those who switched their read receipts off.
    pub fn without_receipts(&self, people: &[i64]) -> Result<HashSet<i64>> {
        let mut off = HashSet::new();
        for part in people.chunks(500) {
            // Few did: only their settings are read.
            let rows: Vec<(i64, String)> = self.db_read().query_all(&format!("SELECT id, settings FROM users WHERE id IN ({}) AND settings LIKE '%\"readReceipts\":false%'", sql_list(part)), params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for (id, settings) in rows {
                if !crate::store::lenient::<crate::store::UserSettings>(&settings, "settings of an account")?.meet.read_receipts {
                    off.insert(id);
                }
            }
        }
        Ok(off)
    }

    /// Unread messages newer than `after` from others, for notifications.
    pub fn chat_to_notify(&self, user_id: i64, after: i64) -> Result<Vec<ChatNotice>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT x.chat_id, x.id, COALESCE(NULLIF(u.name, ''), u.email, NULLIF(fc.name, ''), fc.address, ''), x.body, c.name, c.kind, x.fmt, m.notify FROM chat_messages x JOIN chat_members m ON m.chat_id = x.chat_id AND m.user_id = ?1 JOIN chats c ON c.id = x.chat_id LEFT JOIN users u ON u.id = x.user_id LEFT JOIN fed_contacts fc ON fc.id = -x.user_id \
             WHERE x.id > ?2 AND x.id > m.last_read AND x.user_id <> ?1 AND x.deleted = 0 AND x.created >= m.joined AND m.muted = 0 ORDER BY x.id LIMIT 200",
        )?;
        let all: Vec<(ChatNotice, String, bool)> = st.query_map(params![user_id, after], |r| {
            let body: String = r.get(3)?;
            Ok((ChatNotice { chat: r.get(0)?, id: r.get(1)?, author: r.get(2)?, text: plain(&body, r.get::<_, i64>(6)? != 0), name: r.get(4)?, direct: r.get::<_, String>(5)? == "direct", channel: r.get::<_, String>(5)? == "channel" }, body, r.get::<_, i64>(7)? != 0))
        })?;
        drop(st);
        // "Only mentions": the rest stays quiet.
        let me: Option<(String, String)> = db.query_row("SELECT name, email FROM users WHERE id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let (name, email) = me.unwrap_or_default();
        Ok(all.into_iter().filter(|(n, body, only)| !only || n.direct || mentions(body, &name, &email)).map(|(n, ..)| n).collect())
    }

    /// The group's picture.
    pub fn set_chat_picture(&self, chat_id: i64, data: &str) -> Result<()> {
        if data.len() > MAX_PICTURE {
            bail!("The picture is too large.");
        }
        self.db().execute("UPDATE chats SET picture = ?2 WHERE id = ?1", params![chat_id, data])?;
        self.chat_changed(chat_id);
        Ok(())
    }

    pub fn chat_picture(&self, chat_id: i64) -> Result<String> {
        Ok(self.db_read().query_row("SELECT picture FROM chats WHERE id = ?1", [chat_id], |r| r.get(0)).optional()?.unwrap_or_default())
    }

    /// A message to send later.
    pub fn schedule_chat(&self, s: &Scheduled) -> Result<i64> {
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM chat_scheduled WHERE user_id = ?1", [s.user_id], |r| r.get(0))?;
        if n >= MAX_SCHEDULED {
            bail!("You have too many scheduled messages.");
        }
        let id = db.query_row(
            "INSERT INTO chat_scheduled (chat_id, user_id, body, fmt, importance, reply_to, at, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
            params![s.chat_id, s.user_id, &s.body, s.fmt as i64, s.importance, s.reply_to, s.at, now()],
            |r| r.get(0),
        )?;
        drop(db);
        self.chats_changed_for(s.user_id);
        Ok(id)
    }

    /// Someone's waiting messages (in one conversation, or all with 0).
    pub fn scheduled_chat(&self, user_id: i64, chat_id: i64) -> Result<Vec<Scheduled>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, chat_id, user_id, body, fmt, importance, reply_to, at FROM chat_scheduled WHERE user_id = ?1 AND (?2 = 0 OR chat_id = ?2) ORDER BY at, id")?;
        st.query_map(params![user_id, chat_id], scheduled_row)
    }

    /// Change when a waiting message goes, or drop it (`at` 0).
    pub fn reschedule_chat(&self, id: i64, user_id: i64, at: i64) -> Result<bool> {
        let n = if at == 0 {
            self.db().execute("DELETE FROM chat_scheduled WHERE id = ?1 AND user_id = ?2", params![id, user_id])?
        } else {
            self.db().execute("UPDATE chat_scheduled SET at = ?3 WHERE id = ?1 AND user_id = ?2", params![id, user_id, at])?
        };
        self.chats_changed_for(user_id);
        Ok(n > 0)
    }

    /// Messages whose time has come. They stay in the queue until they are
    /// posted ([`SendOpts::waiting`]) or given up.
    pub fn due_scheduled(&self, until: i64) -> Result<Vec<Scheduled>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, chat_id, user_id, body, fmt, importance, reply_to, at FROM chat_scheduled WHERE at <= ?1 ORDER BY at, id LIMIT 200")?;
        st.query_map([until], scheduled_row)
    }

    /// A link's preview, if fetched within `max_age` seconds.
    pub fn link_preview(&self, url: &str, max_age: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT data FROM link_previews WHERE url = ?1 AND fetched >= ?2", params![url, now() - max_age], |r| r.get(0)).optional()
    }

    /// Keeps a link's preview, with its picture: the newest 2,000 of them.
    pub fn set_link_preview(&self, url: &str, data: &str) -> Result<()> {
        let db = self.db();
        db.execute("INSERT INTO link_previews (url, data, fetched) VALUES (?1, ?2, ?3) ON CONFLICT (url) DO UPDATE SET data = excluded.data, fetched = excluded.fetched", params![url, data, now()])?;
        // Old previews go.
        db.execute("DELETE FROM link_previews WHERE fetched < ?1 OR url NOT IN (SELECT url FROM link_previews ORDER BY fetched DESC, url LIMIT 2000)", [now() - 30 * 86_400])?;
        Ok(())
    }

    /// The newest message id of all conversations.
    pub fn chat_last_id(&self) -> Result<i64> {
        self.db_read().query_row("SELECT COALESCE(MAX(id), 0) FROM chat_messages", params![], |r| r.get(0))
    }

    pub fn chat_push_mark(&self, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT last_id FROM chat_push WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    pub fn set_chat_push_mark(&self, user_id: i64, last: i64) -> Result<()> {
        self.db().execute("INSERT INTO chat_push (user_id, last_id) VALUES (?1, ?2) ON CONFLICT (user_id) DO UPDATE SET last_id = excluded.last_id", params![user_id, last])?;
        Ok(())
    }

    /// How many unread messages someone has in all conversations (one for
    /// each conversation marked unread without unread messages).
    pub fn chat_unread(&self, user_id: i64) -> Result<i64> {
        let db = self.db_read();
        let n: i64 = db.query_row(
            "SELECT COUNT(*) FROM chat_messages x JOIN chat_members m ON m.chat_id = x.chat_id AND m.user_id = ?1 WHERE x.id > m.last_read AND x.user_id <> ?1 AND x.created >= m.joined AND x.deleted = 0",
            [user_id],
            |r| r.get(0),
        )?;
        let marked: i64 = db.query_row(
            "SELECT COUNT(*) FROM chat_members m WHERE m.user_id = ?1 AND m.marked_unread <> 0 AND NOT EXISTS (SELECT 1 FROM chat_messages x WHERE x.chat_id = m.chat_id AND x.id > m.last_read AND x.user_id <> ?1 AND x.created >= m.joined AND x.deleted = 0)",
            [user_id],
            |r| r.get(0),
        )?;
        Ok(n + marked)
    }

    /// Show a conversation hidden from someone's list again (they opened it).
    pub fn unhide_chat(&self, chat_id: i64, user_id: i64) -> Result<()> {
        if self.db().execute("UPDATE chat_members SET hidden = 0 WHERE chat_id = ?1 AND user_id = ?2 AND hidden <> 0", params![chat_id, user_id])? > 0 {
            self.chats_changed_for(user_id);
        }
        Ok(())
    }
}

fn scheduled_row(r: &crate::db::Row) -> Result<Scheduled> {
    Ok(Scheduled { id: r.get(0)?, chat_id: r.get(1)?, user_id: r.get(2)?, body: r.get(3)?, fmt: r.get::<_, i64>(4)? != 0, importance: r.get(5)?, reply_to: r.get(6)?, at: r.get(7)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_text_as_plain_text() {
        let md = "# Plan\n**Bitte** lesen, @[Anna Muster](anna@example.com): `a*b` https://x.de/a_b\n- eins\n> zitat\n```\nlet *x*\n```\n2 \\* 3";
        assert_eq!(plain(md, true), "Plan\nBitte lesen, @Anna Muster: a*b https://x.de/a_b\neins\nzitat\nlet *x*\n2 * 3");
        assert_eq!(plain("a *b*", false), "a *b*");
        assert!(mentions("Hallo @[Anna Muster](anna@example.com)", "Anna Muster", "anna@example.com"));
        assert!(mentions("@[Alle](everyone) bitte", "Max", "max@example.com"));
        assert!(is_emoji("👍🏽") && is_emoji("🏳️‍🌈") && !is_emoji("ab") && !is_emoji("<b>") && !is_emoji(""));
    }

    #[test]
    fn quotes_end_at_a_depth() {
        assert_eq!(flat_quotes("> a\n>> b\n> > > c\nd > e"), "> a\n>> b\n> > > c\nd > e");
        assert_eq!(flat_quotes(&(">".repeat(4000) + "tief")), ">".repeat(MAX_QUOTES) + "tief");
        assert_eq!(flat_quotes(&format!("x\n{}y", "> ".repeat(2000))), format!("x\n{}y", "> ".repeat(MAX_QUOTES)));
        // Code is kept to the letter.
        let code = format!("```\n{}\n```", ">".repeat(20));
        assert_eq!(flat_quotes(&code), code);

        let (s, a) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let c = s.group_chat("Messe", a.id, &[anna.id]).unwrap();
        let deep = ">".repeat(5000) + "x";
        let flat = ">".repeat(MAX_QUOTES) + "x";
        let m = s.post_chat(c, a.id, &deep, SendOpts { fmt: true, ..Default::default() }).unwrap();
        assert_eq!(m.body, flat);
        s.edit_chat_message(m.id, Some(&deep)).unwrap();
        assert_eq!(s.chat_message(m.id).unwrap().unwrap().body, flat);
        // Plain text has no quotes.
        let m = s.post_chat(c, a.id, &deep, SendOpts::default()).unwrap();
        assert_eq!(m.body, deep);
        s.edit_chat_message(m.id, Some(&deep)).unwrap();
        assert_eq!(s.chat_message(m.id).unwrap().unwrap().body, deep);
    }

    #[test]
    fn conversations() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let max = s.create_user("max@example.com", "Max", "pw", "user").unwrap();
        assert!(s.direct_chat(u.id, u.id).is_err());
        let d = s.direct_chat(u.id, anna.id).unwrap();
        // The same two people keep their conversation.
        assert_eq!(s.direct_chat(anna.id, u.id).unwrap(), d);
        let seq = s.chat_seq();
        let m = s.post_chat_message(d, u.id, "Hallo Anna  ").unwrap();
        assert!(s.chat_seq() > seq);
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

    #[test]
    fn files_and_notices() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let g = s.group_chat("Messe", u.id, &[anna.id]).unwrap();
        assert!(s.post_chat_file(g, u.id, " / ", "image/png", 10, "").is_err());
        let (m, fid) = s.post_chat_file(g, u.id, "plan/a.png", "image/png", 10, "Hier @anna").unwrap();
        let f = m.file.clone().unwrap();
        assert_eq!((f.id, f.name.as_str(), m.body.as_str()), (fid, "plana.png", "Hier @anna"));
        assert_eq!(s.chat_file(fid).unwrap().unwrap(), (g, m.id, "plana.png".to_string(), "image/png".to_string()));
        assert_eq!(s.chat_messages(g, 0, 0, 50).unwrap()[0].file.as_ref().map(|f| f.id), Some(fid));
        // Anna is told about what she has not read; answering counts as read.
        let n = s.chat_to_notify(anna.id, 0).unwrap();
        assert_eq!(n.iter().map(|x| (x.text.as_str(), x.direct)).collect::<Vec<_>>(), [("Hier @anna", false)]);
        assert!(s.chat_to_notify(anna.id, m.id).unwrap().is_empty());
        assert!(s.chat_to_notify(u.id, 0).unwrap().is_empty());
        s.post_chat_message(g, anna.id, "Danke").unwrap();
        assert!(s.chat_to_notify(anna.id, 0).unwrap().is_empty());
        assert_eq!(s.chat_to_notify(u.id, 0).unwrap().len(), 1);
        assert_eq!(s.chat_push_mark(anna.id).unwrap(), None);
        s.set_chat_push_mark(anna.id, s.chat_last_id().unwrap()).unwrap();
        s.set_chat_push_mark(anna.id, 7).unwrap();
        assert_eq!(s.chat_push_mark(anna.id).unwrap(), Some(7));
        // A deleted message takes its file along.
        assert_eq!(s.chat_message_files(m.id).unwrap(), [fid]);
        s.edit_chat_message(m.id, None).unwrap();
        assert!(s.chat_file(fid).unwrap().is_none());
    }

    #[test]
    fn replies_and_reactions() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let d = s.direct_chat(u.id, anna.id).unwrap();
        let other = s.group_chat("X", u.id, &[anna.id]).unwrap();
        let q = s.post_chat_message(d, u.id, "Hast du die Folien fertig?").unwrap();
        let elsewhere = s.post_chat_message(other, u.id, "x").unwrap();
        // Answers stay in their conversation.
        assert!(s.post_chat_reply(d, anna.id, "Ja", Some(elsewhere.id)).is_err());
        assert!(s.post_chat_reply(d, anna.id, "Ja", Some(999_999)).is_err());
        let r = s.post_chat_reply(d, anna.id, "Ja, gleich", Some(q.id)).unwrap();
        assert_eq!(r.reply, Some(ChatQuote { id: q.id, author: "Niklas Linz".into(), text: "Hast du die Folien fertig?".into(), deleted: false, file: false }));
        // Reactions: a fixed set, given and taken back.
        for text in ["ok", "", "你好", "👍\u{202E}", "👍 ", "\u{200D}", "1", "👍<", "12\u{20E3}"] {
            assert!(s.toggle_chat_reaction(q.id, anna.id, text).is_err(), "{text:?}");
        }
        for emoji in ["👩🏽‍💻", "🇩🇪", "🏴\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}", "1️⃣", "#️⃣", "™️", "©️", "‼️", "✅"] {
            assert!(super::is_emoji(emoji), "{emoji}");
        }
        assert!(s.toggle_chat_reaction(q.id, anna.id, "👍").unwrap());
        assert!(s.toggle_chat_reaction(q.id, u.id, "👍").unwrap());
        assert!(s.toggle_chat_reaction(q.id, u.id, "❤️").unwrap());
        s.db().execute("UPDATE chat_reactions SET created = created + 1 WHERE emoji = ?1", ["❤️"]).unwrap();
        let mut list = s.chat_messages(d, 0, 0, 50).unwrap();
        list[0].reactions[0].users.sort_unstable();
        assert_eq!(list[0].reactions, [ChatReaction { emoji: "👍".into(), users: vec![u.id, anna.id] }, ChatReaction { emoji: "❤️".into(), users: vec![u.id] }]);
        assert_eq!(list[1].reply.as_ref().map(|x| x.id), Some(q.id));
        assert!(!s.toggle_chat_reaction(q.id, u.id, "❤️").unwrap());
        assert_eq!(s.chat_messages(d, 0, 0, 50).unwrap()[0].reactions.len(), 1);
        // A deleted message shows as such in answers and loses its reactions.
        s.edit_chat_message(q.id, None).unwrap();
        let list = s.chat_messages(d, 0, 0, 50).unwrap();
        assert!(list[0].reactions.is_empty() && list[1].reply.as_ref().is_some_and(|x| x.deleted && x.text.is_empty()));
        assert!(s.toggle_chat_reaction(q.id, u.id, "👍").is_err());
        // One message doesn't take any number of them.
        let many: Vec<String> = ('\u{1F600}'..='\u{1F614}').map(String::from).collect();
        assert!(many[..20].iter().all(|e| s.toggle_chat_reaction(r.id, anna.id, e).unwrap()) && s.toggle_chat_reaction(r.id, anna.id, &many[20]).is_err());
        assert!(s.toggle_chat_reaction(r.id, u.id, &many[20]).unwrap());
        // Reading tells whether there was anything new.
        assert!(!s.mark_chat_read(d, anna.id).unwrap());
        s.post_chat_message(d, u.id, "Danke").unwrap();
        assert!(s.mark_chat_read(d, anna.id).unwrap());
    }

    #[test]
    fn finds_mentions() {
        assert!(mentions("Kannst du @Anna kurz schauen?", "Anna Becker", "anna@example.com"));
        assert!(mentions("@anna.b bitte", "", "anna.b@example.com"));
        assert!(mentions("cc @anna@example.com.", "", "anna@example.com"));
        assert!(!mentions("@Annabell bitte", "Anna Becker", "anna@example.com"));
        assert!(!mentions("mail an x@anna", "Anna", "anna@example.com"));
        assert!(!mentions("Anna kommt", "Anna", "anna@example.com"));
    }

    #[tokio::test]
    async fn a_change_wakes_those_it_concerns() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let max = s.create_user("max@example.com", "Max", "pw", "user").unwrap();
        let d = s.direct_chat(u.id, anna.id).unwrap();
        let seen = s.chat_seq();
        let (s2, s3) = (s.clone(), s.clone());
        let waiting = tokio::spawn(async move { s2.chat_wait(u.id, seen, Duration::from_secs(20)).await });
        let other = tokio::spawn(async move { s3.chat_wait(max.id, seen, Duration::from_millis(300)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        s.post_chat_message(d, anna.id, "Ping").unwrap();
        let seq = waiting.await.unwrap();
        assert!(seq > seen);
        // It isn't about Max: nothing to load again.
        assert_eq!(other.await.unwrap(), seen);
        let short = Duration::from_millis(20);
        assert_eq!(s.chat_wait(u.id, seq, short).await, seq);
        // What one does in one's own list is news for one's other apps only.
        s.set_chat_prefs(d, anna.id, ChatPrefs { muted: Some(true), ..Default::default() }).unwrap();
        assert_eq!(s.chat_wait(u.id, seq, short).await, seq);
        assert!(s.chat_wait(anna.id, seq, short).await > seq);
        // Who goes hears of it as well, and so does everybody when it can't be
        // told who is concerned.
        let seq = s.chat_seq();
        s.leave_chat(d, u.id).unwrap();
        assert!(s.chat_wait(u.id, seq, short).await > seq && s.chat_wait(anna.id, seq, short).await > seq);
        let seq = s.chat_seq();
        s.news.ring(None);
        assert!(s.chat_wait(max.id, seq, short).await > seq);
        // What an app knows from before a restart, or from nowhere, is old.
        for before in [-1, 0, 4711, s.chat_seq() + 1000] {
            assert_eq!(s.chat_wait(max.id, before, short).await, s.chat_seq());
        }
    }

    #[test]
    fn the_list_of_conversations() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let max = s.create_user("max@example.com", "Max", "pw", "user").unwrap();
        let d = s.direct_chat(anna.id, u.id).unwrap();
        let g = s.group_chat("Messe", anna.id, &[u.id, max.id]).unwrap();
        let empty = s.group_chat("Leer", anna.id, &[u.id]).unwrap();
        s.set_chat_picture(g, "data:image/png;base64,AAAA").unwrap();
        for t in ["eins", "zwei", "drei"] {
            s.post_chat_message(g, anna.id, t).unwrap();
        }
        let gone = s.post_chat_message(g, max.id, "weg").unwrap();
        s.edit_chat_message(gone.id, None).unwrap();
        s.post_chat_message(d, u.id, "Hallo").unwrap();
        let list = s.chats_for(u.id).unwrap();
        assert_eq!(list.iter().map(|c| c.chat.id).collect::<Vec<_>>(), [d, g, empty]);
        let names = |c: &ChatSummary| c.members.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
        assert_eq!((names(&list[0]), names(&list[1])), (vec!["Anna".to_string(), "Niklas Linz".into()], vec!["Anna".into(), "Max".into(), "Niklas Linz".into()]));
        assert_eq!((list[0].unread, list[1].unread, list[2].unread), (0, 3, 0));
        assert_eq!((list[0].picture.as_str(), list[1].picture.as_str()), ("", "data:image/png;base64,AAAA"));
        let last = |c: &ChatSummary| c.last.as_ref().map(|m| (m.author.clone(), m.body.clone(), m.deleted));
        assert_eq!((last(&list[0]), last(&list[1]), last(&list[2])), (Some(("Niklas Linz".into(), "Hallo".into(), false)), Some(("Max".into(), String::new(), true)), None));
        // Nothing from before someone came.
        let late = s.create_user("late@example.com", "Late", "pw", "user").unwrap();
        s.add_chat_member_from(g, late.id, now() + 10, 10).unwrap();
        let list = s.chats_for(late.id).unwrap();
        assert_eq!((list.len(), list[0].unread, list[0].last.is_none()), (1, 0, true));
        assert!(s.add_chat_member_from(g, late.id, 0, 4).is_ok() && s.add_chat_member_from(empty, late.id, 0, 2).is_err());
        // The first message to each other makes one conversation.
        assert_eq!((s.direct_chat(u.id, anna.id).unwrap(), s.chats_for(u.id).unwrap().len()), (d, 3));
    }

    #[test]
    fn deleted_messages_are_wiped_once() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let d = s.direct_chat(u.id, anna.id).unwrap();
        let (m, file) = s.post_chat_file(d, u.id, "plan.pdf", "application/pdf", 3, "Der Plan").unwrap();
        let fresh = s.post_chat_message(d, u.id, "eben").unwrap();
        s.save_chat_message(m.id, d, anna.id, true).unwrap();
        s.toggle_chat_reaction(m.id, anna.id, "👍").unwrap();
        for id in [m.id, fresh.id] {
            s.edit_chat_message(id, None).unwrap();
        }
        assert_eq!(s.purge_deleted_chat_messages().unwrap(), (vec![], false));
        s.db().execute("UPDATE chat_messages SET edited = edited - ?2 WHERE id = ?1", params![m.id, UNDO_DELETE_SECS + 1]).unwrap();
        assert_eq!(s.purge_deleted_chat_messages().unwrap(), (vec![(d, file)], false));
        assert_eq!(s.purge_deleted_chat_messages().unwrap(), (vec![], false));
        let left = |sql: &str| s.db_read().query_row::<i64>(sql, params![], |r| r.get(0)).unwrap();
        assert_eq!((left("SELECT COUNT(*) FROM chat_files"), left("SELECT COUNT(*) FROM chat_saved"), left("SELECT COUNT(*) FROM chat_messages WHERE body = 'Der Plan'")), (0, 0, 0));
        assert!(s.chat_message(m.id).unwrap().unwrap().deleted && !s.restore_chat_message(m.id).unwrap());
        assert!(s.restore_chat_message(fresh.id).unwrap() && s.chat_message(fresh.id).unwrap().unwrap().body == "eben");
    }

    #[test]
    fn notes_of_two_at_the_same_moment() {
        let (s, u) = crate::store::test_store();
        let c = s.join_meeting_chat(&s.create_meeting_room(u.id, "Planung").unwrap(), u.id).unwrap();
        let first = s.save_chat_notes(c, "eins", "Anna", Some(0)).unwrap().unwrap();
        // Read before those were there, also within the same second.
        assert_eq!(s.save_chat_notes(c, "zwei", "Max", Some(0)).unwrap(), None);
        let second = s.save_chat_notes(c, "eins, zwei", "Max", Some(first)).unwrap().unwrap();
        assert!(second > first && s.save_chat_notes(c, "drei", "Anna", Some(first)).unwrap().is_none());
        assert_eq!(s.chat_notes(c).unwrap(), ("eins, zwei".into(), second, "Max".into()));
    }

    #[test]
    fn list_preferences() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna2@example.com", "Anna", "pw", "user").unwrap();
        let d = s.direct_chat(u.id, anna.id).unwrap();
        s.post_chat_message(d, anna.id, "Hallo").unwrap();
        let mine = |s: &Store| s.chats_for(u.id).unwrap().into_iter().find(|c| c.chat.id == d);
        // Pin and mute: muted conversations bring no notifications.
        s.set_chat_prefs(d, u.id, ChatPrefs { pinned: Some(true), muted: Some(true), ..Default::default() }).unwrap();
        let c = mine(&s).unwrap();
        assert!(c.pinned && c.muted);
        assert!(s.chat_to_notify(u.id, 0).unwrap().iter().all(|n| n.chat != d));
        // Read, then marked unread: counts as one.
        s.mark_chat_read(d, u.id).unwrap();
        assert_eq!(s.chat_unread(u.id).unwrap(), 0);
        s.set_chat_prefs(d, u.id, ChatPrefs { unread: Some(true), ..Default::default() }).unwrap();
        assert!(mine(&s).unwrap().marked_unread);
        assert_eq!(s.chat_unread(u.id).unwrap(), 1);
        s.mark_chat_read(d, u.id).unwrap();
        assert!(!mine(&s).unwrap().marked_unread);
        // Hidden until someone writes again.
        s.set_chat_prefs(d, u.id, ChatPrefs { hidden: Some(true), ..Default::default() }).unwrap();
        assert!(mine(&s).is_none());
        assert!(s.chats_for(anna.id).unwrap().iter().any(|c| c.chat.id == d));
        s.post_chat_message(d, anna.id, "Noch da?").unwrap();
        assert!(mine(&s).is_some());
        // Deleted for me: earlier messages are gone for me only.
        s.clear_chat_for(d, u.id).unwrap();
        assert!(mine(&s).is_none());
        let joined = s.chat_joined(d, u.id).unwrap().unwrap();
        assert!(s.chat_messages(d, joined, 0, 50).unwrap().is_empty());
        assert_eq!(s.chat_messages(d, s.chat_joined(d, anna.id).unwrap().unwrap(), 0, 50).unwrap().len(), 2);
        // Opening it again brings it back, empty.
        s.unhide_chat(d, u.id).unwrap();
        assert!(mine(&s).unwrap().last.is_none());
    }
}
