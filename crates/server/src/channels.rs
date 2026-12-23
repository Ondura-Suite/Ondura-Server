//! Channels of sites in Ondura Meet: conversations (kind `channel`) whose
//! people are the site's members. Members see the whole history; joining a
//! site adds its channels, leaving it takes them away. Channel posts are not
//! pushed to phones unless they mention someone.

use std::collections::HashMap;

use anyhow::{Result, bail};

use crate::db::{Tx, params};
use crate::chat::{ChatMessage, MSG_COLS, MSG_FROM, msg_row};
use crate::store::{Store, now};

/// Most channels a site has.
pub const MAX_CHANNELS: i64 = 50;

/// The channels of someone's sites (`?1`) that they aren't in yet.
const MISSING: &str = "FROM site_channels s JOIN site_members m ON m.site_id = s.site_id AND m.user_id = ?1 \
     WHERE NOT EXISTS (SELECT 1 FROM chat_members c WHERE c.chat_id = s.chat_id AND c.user_id = ?1)";

/// The channels someone is in without being in the site.
const LEFT: &str = "FROM chat_members WHERE user_id = ?1 AND chat_id IN \
     (SELECT s.chat_id FROM site_channels s WHERE NOT EXISTS (SELECT 1 FROM site_members m WHERE m.site_id = s.site_id AND m.user_id = ?1))";

/// Puts someone into the channels of their sites and takes them out of all
/// others, as part of `tx`. Whether that changed anything.
pub(crate) fn settle_channels(tx: &Tx, user_id: i64) -> Result<bool> {
    let added = tx.execute(
        &format!(
            "INSERT INTO chat_members (chat_id, user_id, last_read, joined) \
             SELECT s.chat_id, ?1, COALESCE((SELECT MAX(x.id) FROM chat_messages x WHERE x.chat_id = s.chat_id), 0), 0 {MISSING}"
        ),
        [user_id],
    )?;
    let removed = tx.execute(&format!("DELETE {LEFT}"), [user_id])?;
    Ok(added + removed > 0)
}

/// How many members a site has, and its channels by name: (conversation, name).
#[derive(Debug, Default)]
pub struct SiteChannels {
    pub members: i64,
    pub channels: Vec<(i64, String)>,
}

/// Replies shown of one post, and messages on a page of a channel.
const MOST_REPLIES: usize = if cfg!(test) { 20 } else { 500 };
const MOST_ON_PAGE: usize = if cfg!(test) { 30 } else { 2000 };

fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids
}

impl Store {
    pub fn create_site_channel(&self, site_id: i64, by: i64, name: &str) -> Result<i64> {
        let name: String = name.trim().trim_start_matches('#').trim().chars().filter(|c| !c.is_control()).take(60).collect();
        if name.is_empty() {
            bail!("The channel needs a name.");
        }
        let at = now();
        let mut db = self.db();
        let tx = db.transaction()?;
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM site_channels WHERE site_id = ?1", [site_id], |r| r.get(0))?;
        if n >= MAX_CHANNELS {
            bail!("A site has at most {MAX_CHANNELS} channels.");
        }
        let taken: i64 = tx.query_row(
            "SELECT COUNT(*) FROM site_channels s JOIN chats c ON c.id = s.chat_id WHERE s.site_id = ?1 AND LOWER(c.name) = LOWER(?2)",
            params![site_id, &name],
            |r| r.get(0),
        )?;
        if taken > 0 {
            bail!("The site already has a channel with that name.");
        }
        let id: i64 = tx.query_row("INSERT INTO chats (kind, name, created_by, created) VALUES ('channel', ?1, ?2, ?3) RETURNING id", params![&name, by, at], |r| r.get(0))?;
        tx.execute("INSERT INTO site_channels (chat_id, site_id, created) VALUES (?1, ?2, ?3)", params![id, site_id, at])?;
        // Everyone in the site sees all of it, from the start.
        tx.execute("INSERT INTO chat_members (chat_id, user_id, last_read, joined) SELECT ?1, user_id, 0, 0 FROM site_members WHERE site_id = ?2", params![id, site_id])?;
        tx.commit()?;
        drop(db);
        self.chat_changed(id);
        Ok(id)
    }

    /// A site's channels: (conversation, name), by name.
    pub fn site_channels(&self, site_id: i64) -> Result<Vec<(i64, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT c.id, c.name FROM site_channels s JOIN chats c ON c.id = s.chat_id WHERE s.site_id = ?1 ORDER BY LOWER(c.name)")?;
        st.query_map([site_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// The channels of all sites someone is in.
    pub fn channels_of_sites(&self, user_id: i64) -> Result<HashMap<i64, SiteChannels>> {
        let db = self.db_read();
        let mut sites: HashMap<i64, SiteChannels> = db
            .query_all(
                "SELECT x.site_id, COUNT(*) FROM site_members m JOIN site_members x ON x.site_id = m.site_id WHERE m.user_id = ?1 GROUP BY x.site_id",
                [user_id],
                |r| Ok((r.get(0)?, SiteChannels { members: r.get(1)?, channels: Vec::new() })),
            )?
            .into_iter()
            .collect();
        let channels: Vec<(i64, i64, String)> = db.query_all(
            "SELECT s.site_id, c.id, c.name FROM site_members m JOIN site_channels s ON s.site_id = m.site_id JOIN chats c ON c.id = s.chat_id WHERE m.user_id = ?1 ORDER BY LOWER(c.name), c.id",
            [user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        for (site, id, name) in channels {
            sites.entry(site).or_default().channels.push((id, name));
        }
        Ok(sites)
    }

    /// The site of each channel someone is in: its number and name.
    pub fn channel_sites(&self, user_id: i64) -> Result<HashMap<i64, (i64, String)>> {
        let sites = self.db_read().query_all(
            "SELECT c.chat_id, s.id, s.name FROM chat_members m JOIN site_channels c ON c.chat_id = m.chat_id JOIN sites s ON s.id = c.site_id WHERE m.user_id = ?1",
            [user_id],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
        )?;
        Ok(sites.into_iter().collect())
    }

    /// The site a channel belongs to.
    pub fn channel_site(&self, chat_id: i64) -> Result<Option<i64>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT site_id FROM site_channels WHERE chat_id = ?1", [chat_id], |r| r.get(0)).optional()
    }

    /// Bring someone's channel memberships in line with their sites. New
    /// members start with everything so far read.
    pub fn sync_channels(&self, user_id: i64) -> Result<()> {
        // Asked with every look at the chats; mostly there is nothing to do.
        let differ: i64 = self.db_read().query_row(&format!("SELECT (SELECT COUNT(*) {MISSING}) + (SELECT COUNT(*) {LEFT})"), [user_id], |r| r.get(0))?;
        if differ == 0 {
            return Ok(());
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        settle_channels(&tx, user_id)?;
        tx.commit()?;
        drop(db);
        self.chats_changed_for(user_id);
        Ok(())
    }

    /// The folder of a channel in its team's library, if it has one yet.
    pub fn channel_folder(&self, chat_id: i64) -> Result<Option<i64>> {
        use crate::db::OptionalExtension;
        let f: Option<Option<i64>> = self.db_read().query_row("SELECT folder_id FROM site_channels WHERE chat_id = ?1", [chat_id], |r| r.get(0)).optional()?;
        Ok(f.flatten())
    }

    pub fn set_channel_folder(&self, chat_id: i64, folder: i64) -> Result<()> {
        self.db().execute("UPDATE site_channels SET folder_id = ?2 WHERE chat_id = ?1", params![chat_id, folder])?;
        Ok(())
    }

    /// The post each reply of a conversation belongs to (reply -> post). A
    /// reply to a reply belongs to the same post.
    pub fn chat_threads(&self, chat_id: i64) -> Result<HashMap<i64, i64>> {
        let pairs: Vec<(i64, i64)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT message_id, reply_to FROM chat_replies WHERE chat_id = ?1")?;
            st.query_map([chat_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        let to: HashMap<i64, i64> = pairs.into_iter().collect();
        Ok(to
            .keys()
            .map(|&m| {
                let mut root = m;
                for _ in 0..50 {
                    match to.get(&root) {
                        Some(&up) if up != root => root = up,
                        _ => break,
                    }
                }
                (m, root)
            })
            .collect())
    }

    /// Messages of one conversation by id, oldest first, with their quotes
    /// and reactions.
    pub fn chat_messages_by_id(&self, chat_id: i64, ids: &[i64]) -> Result<Vec<ChatMessage>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list = ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let mut v = {
            let db = self.db_read();
            let st = db.prepare(&format!("SELECT {MSG_COLS} FROM {MSG_FROM} WHERE m.chat_id = ?1 AND m.id IN ({list}) ORDER BY m.id"))?;
            st.query_map([chat_id], msg_row)?
        };
        self.add_extras(&mut v)?;
        Ok(v)
    }

    /// One page of a channel, Teams style: the posts with the newest activity
    /// (a post or a reply to it) and their replies, the newest of a very long
    /// discussion. Returns the message ids and, when there are more, the
    /// cursor for the next page (posts whose last activity is older).
    pub fn channel_page(&self, chat_id: i64, joined: i64, cursor: i64, posts: usize) -> Result<(Vec<i64>, Option<i64>)> {
        let threads = self.chat_threads(chat_id)?;
        let ids: Vec<i64> = self.db_read().query_all("SELECT id FROM chat_messages WHERE chat_id = ?1 AND created >= ?2 ORDER BY id DESC", params![chat_id, joined], |r| r.get(0))?;
        let post_of = |id: i64| threads.get(&id).copied().unwrap_or(id);
        // A reply whose post is gone (or from before joining) counts as a post.
        let have: std::collections::HashSet<i64> = ids.iter().copied().collect();
        let root = |id: i64| if have.contains(&post_of(id)) { post_of(id) } else { id };
        let mut last: HashMap<i64, i64> = HashMap::new();
        for &id in &ids {
            let e = last.entry(root(id)).or_insert(id);
            *e = (*e).max(id);
        }
        let mut order: Vec<(i64, i64)> = last.into_iter().filter(|(_, a)| cursor == 0 || *a < cursor).collect();
        order.sort_by_key(|a| std::cmp::Reverse(a.1));
        let mut replies: HashMap<i64, Vec<i64>> = order.iter().take(posts).map(|(post, _)| (*post, Vec::new())).collect();
        for id in ids {
            if let Some(of) = replies.get_mut(&root(id))
                && of.len() < MOST_REPLIES
                && root(id) != id
            {
                of.push(id);
            }
        }
        let (mut out, mut next) = (Vec::new(), None);
        for (post, active) in &order {
            // The rest comes with the next page.
            let Some(of) = replies.remove(post).filter(|_| out.len() < MOST_ON_PAGE) else { return Ok((sorted(out), next)) };
            out.push(*post);
            out.extend(of);
            next = Some(*active);
        }
        Ok((sorted(out), None))
    }

    /// Remove all channels of a site; returns their ids (for files on disk).
    pub fn delete_site_channels(&self, site_id: i64) -> Result<Vec<i64>> {
        let ids: Vec<i64> = self.site_channels(site_id)?.into_iter().map(|(id, _)| id).collect();
        for id in &ids {
            self.delete_chat(*id)?;
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use crate::cloud::Role;

    #[test]
    fn channels_follow_the_site() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let max = s.create_user("max@example.com", "Max", "pw", "user").unwrap();
        let site = s.create_site(u.id, "Messe", "").unwrap();
        s.set_site_member(site, anna.id, Role::Editor).unwrap();
        assert!(s.create_site_channel(site, u.id, " # ").is_err());
        let ch = s.create_site_channel(site, u.id, "#Allgemein").unwrap();
        assert!(s.create_site_channel(site, u.id, "allgemein").is_err());
        assert_eq!(s.site_channels(site).unwrap(), [(ch, "Allgemein".to_string())]);
        assert_eq!(s.channel_site(ch).unwrap(), Some(site));
        assert_eq!(s.chat(ch).unwrap().unwrap().kind, "channel");
        // Everyone in the site is in; history from the start.
        let m = s.post_chat_message(ch, anna.id, "Hallo zusammen").unwrap();
        assert_eq!(s.chat_joined(ch, u.id).unwrap(), Some(0));
        assert_eq!(s.chat_unread(u.id).unwrap(), 1);
        // Joining the site adds the channel (read so far), leaving removes it.
        s.set_site_member(site, max.id, Role::Viewer).unwrap();
        assert_eq!(s.chat_joined(ch, max.id).unwrap(), Some(0));
        assert_eq!(s.chat_unread(max.id).unwrap(), 0);
        assert_eq!(s.chat_messages(ch, 0, 0, 10).unwrap()[0].id, m.id);
        s.remove_site_member(site, max.id).unwrap();
        assert!(s.chat_joined(ch, max.id).unwrap().is_none());
        // Deleting the site takes its channels along.
        s.delete_site(site).unwrap();
        assert!(s.chat(ch).unwrap().is_none());
    }

    #[test]
    fn long_discussions_in_a_channel() {
        let (s, u) = crate::store::test_store();
        let site = s.create_site(u.id, "Messe", "").unwrap();
        let ch = s.create_site_channel(site, u.id, "Allgemein").unwrap();
        let post = |t: String, to: Option<i64>| s.post_chat(ch, u.id, &t, crate::chat::SendOpts { reply_to: to, ..Default::default() }).unwrap().id;
        let posts: Vec<i64> = (0..3).map(|i| post(format!("Beitrag {i}"), None)).collect();
        let replies: Vec<Vec<i64>> = posts.iter().map(|p| (0..25).map(|i| post(format!("Antwort {i}"), Some(*p))).collect()).collect();
        // The newest replies of a post, and only as many posts as fit.
        let (page, next) = s.channel_page(ch, 0, 0, 20).unwrap();
        let shown = |i: usize| [&[posts[i]], &replies[i][5..]].concat();
        assert_eq!(page, [&[posts[1], posts[2]], &replies[1][5..], &replies[2][5..]].concat());
        let (page, end) = s.channel_page(ch, 0, next.unwrap(), 20).unwrap();
        assert_eq!((page, end), (shown(0), None));
        assert_eq!(s.chat_messages_by_id(ch, &shown(0)).unwrap().iter().filter(|m| m.reply.as_ref().is_some_and(|q| q.id == posts[0])).count(), 20);
    }

    #[test]
    fn channel_pages_go_by_activity() {
        let (s, u) = crate::store::test_store();
        let site = s.create_site(u.id, "Messe", "").unwrap();
        let ch = s.create_site_channel(site, u.id, "Allgemein").unwrap();
        let post = |t: &str, r: Option<i64>| s.post_chat(ch, u.id, t, crate::chat::SendOpts { reply_to: r, ..Default::default() }).unwrap().id;
        let a = post("A", None);
        let b = post("B", None);
        let c = post("C", None);
        // A reply to A (and a reply to that reply) brings A back to the top.
        let ra = post("re A", Some(a));
        let rra = post("re re A", Some(ra));
        assert_eq!(s.chat_threads(ch).unwrap().get(&rra), Some(&a));
        let (ids, next) = s.channel_page(ch, 0, 0, 2).unwrap();
        assert_eq!(ids, vec![a, c, ra, rra]);
        let (ids, next) = s.channel_page(ch, 0, next.unwrap(), 2).unwrap();
        assert_eq!((ids, next), (vec![b], None));
        assert!(s.channel_folder(ch).unwrap().is_none());
        s.set_channel_folder(ch, 7).unwrap();
        assert_eq!(s.channel_folder(ch).unwrap(), Some(7));
    }
}
