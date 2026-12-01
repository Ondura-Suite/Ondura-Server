//! Channels of sites in Ondura Meet: conversations (kind `channel`) whose
//! people are the site's members. Members see the whole history; joining a
//! site adds its channels, leaving it takes them away. Channel posts are not
//! pushed to phones unless they mention someone.

use anyhow::{Result, bail};

use crate::db::params;
use crate::store::{Store, now};

/// Most channels a site has.
pub const MAX_CHANNELS: i64 = 50;

impl Store {
    pub fn create_site_channel(&self, site_id: i64, by: i64, name: &str) -> Result<i64> {
        let name: String = name.trim().trim_start_matches('#').trim().chars().filter(|c| !c.is_control()).take(60).collect();
        if name.is_empty() {
            bail!("The channel needs a name.");
        }
        let at = now();
        let id: i64 = {
            let db = self.db();
            let n: i64 = db.query_row("SELECT COUNT(*) FROM site_channels WHERE site_id = ?1", [site_id], |r| r.get(0))?;
            if n >= MAX_CHANNELS {
                bail!("A site has at most {MAX_CHANNELS} channels.");
            }
            let taken: i64 = db.query_row(
                "SELECT COUNT(*) FROM site_channels s JOIN chats c ON c.id = s.chat_id WHERE s.site_id = ?1 AND LOWER(c.name) = LOWER(?2)",
                params![site_id, &name],
                |r| r.get(0),
            )?;
            if taken > 0 {
                bail!("The site already has a channel with that name.");
            }
            let id: i64 = db.query_row("INSERT INTO chats (kind, name, created_by, created) VALUES ('channel', ?1, ?2, ?3) RETURNING id", params![&name, by, at], |r| r.get(0))?;
            db.execute("INSERT INTO site_channels (chat_id, site_id, created) VALUES (?1, ?2, ?3)", params![id, site_id, at])?;
            // Everyone in the site sees all of it, from the start.
            db.execute("INSERT INTO chat_members (chat_id, user_id, last_read, joined) SELECT ?1, user_id, 0, 0 FROM site_members WHERE site_id = ?2", params![id, site_id])?;
            id
        };
        self.chat_changed();
        Ok(id)
    }

    /// A site's channels: (conversation, name), by name.
    pub fn site_channels(&self, site_id: i64) -> Result<Vec<(i64, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT c.id, c.name FROM site_channels s JOIN chats c ON c.id = s.chat_id WHERE s.site_id = ?1 ORDER BY LOWER(c.name)")?;
        st.query_map([site_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// The site a channel belongs to.
    pub fn channel_site(&self, chat_id: i64) -> Result<Option<i64>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT site_id FROM site_channels WHERE chat_id = ?1", [chat_id], |r| r.get(0)).optional()
    }

    /// Bring someone's channel memberships in line with their sites. New
    /// members start with everything so far read.
    pub fn sync_channels(&self, user_id: i64) -> Result<()> {
        let changed = {
            let db = self.db();
            let added = db.execute(
                "INSERT INTO chat_members (chat_id, user_id, last_read, joined) \
                 SELECT s.chat_id, ?1, COALESCE((SELECT MAX(x.id) FROM chat_messages x WHERE x.chat_id = s.chat_id), 0), 0 FROM site_channels s \
                 JOIN site_members m ON m.site_id = s.site_id AND m.user_id = ?1 \
                 WHERE NOT EXISTS (SELECT 1 FROM chat_members c WHERE c.chat_id = s.chat_id AND c.user_id = ?1)",
                [user_id],
            )?;
            let removed = db.execute(
                "DELETE FROM chat_members WHERE user_id = ?1 AND chat_id IN \
                 (SELECT s.chat_id FROM site_channels s WHERE NOT EXISTS (SELECT 1 FROM site_members m WHERE m.site_id = s.site_id AND m.user_id = ?1))",
                [user_id],
            )?;
            added + removed > 0
        };
        if changed {
            self.chat_changed();
        }
        Ok(())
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
}
