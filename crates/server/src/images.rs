//! Pictures pasted into notes and documents. Each is stored under a random
//! token and served at `/mail/api/image/<token>` to signed-in accounts; the
//! Markdown renderer only shows pictures from that address.

use std::collections::HashSet;

use anyhow::{bail, Result};

use crate::db::{params, OptionalExtension};
use crate::store::{at_once, now, Store};

/// Largest picture accepted.
pub const MAX_BYTES: usize = 5 * 1024 * 1024;
/// Pictures one account may keep.
pub const MAX_PER_ACCOUNT: i64 = 1000;

/// Everything that can show a picture: the table, which of its rows, their
/// key and the text. (Signatures as well, see [`Store::purge_unused_images`].)
const SHOWN: [(&str, &str, &str, &str); 9] = [
    ("items", "kind = 'note'", "id, id", "data"),
    ("collab_docs", "1 = 1", "id, id", "content"),
    ("collab_ops", "1 = 1", "doc_id, revision", "op"),
    ("collab_snapshots", "1 = 1", "doc_id, revision", "content"),
    ("scheduled_mail", "1 = 1", "id, id", "body"),
    ("site_pages", "1 = 1", "id, id", "body"),
    ("site_templates", "1 = 1", "id, id", "data"),
    ("page_templates", "1 = 1", "id, id", "body"),
    ("mail_templates", "1 = 1", "id, id", "html"),
];

/// Takes the pictures out of `tokens` that `text` mentions.
fn without_mentioned(tokens: &mut HashSet<String>, text: &str) {
    for run in text.split(|c: char| !c.is_ascii_hexdigit()).filter(|r| r.len() >= 32) {
        for i in 0..=run.len() - 32 {
            tokens.remove(&run[i..i + 32]);
        }
    }
}

/// The image type from the file's first bytes (SVG and anything else is
/// refused, so a picture can never carry script).
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

impl Store {
    /// Store a picture for `user_id`; returns its token.
    pub fn add_image(&self, user_id: i64, data: &[u8]) -> Result<String> {
        if data.len() > MAX_BYTES {
            bail!("The picture is larger than 5 MB.");
        }
        let Some(ct) = sniff(data) else { bail!("Only PNG, JPEG, GIF and WebP pictures can be added.") };
        let db = self.db();
        let count: i64 = db.query_row("SELECT COUNT(*) FROM user_images WHERE user_id = ?1", [user_id], |r| r.get(0))?;
        if count >= MAX_PER_ACCOUNT {
            bail!("Too many pictures.");
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        db.execute(
            "INSERT INTO user_images (token, user_id, content_type, data, size, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![&token, user_id, ct, data, data.len() as i64, now()],
        )?;
        Ok(token)
    }

    /// A picture's content type and bytes.
    pub fn image(&self, token: &str) -> Result<Option<(String, Vec<u8>)>> {
        if !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        self.db_read().query_row("SELECT content_type, data FROM user_images WHERE token = ?1", [token], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }

    /// Delete pictures older than `min_age` seconds that no note and no
    /// document (current text or its history) mentions any more. Returns how
    /// many were removed.
    pub fn purge_unused_images(&self, min_age: i64) -> Result<usize> {
        let cutoff = now() - min_age;
        let mut unused: HashSet<String> = self.db_read().query_all("SELECT token FROM user_images WHERE created < ?1", [cutoff], |r| r.get(0))?.into_iter().collect();
        // Everything that can show a picture is gone through once, in pieces
        // and without keeping others from writing: there may be gigabytes of
        // it, and thousands of pictures.
        for (table, which, key, text) in SHOWN {
            let (first, second) = key.split_once(", ").unwrap_or((key, key));
            let next = |what: &str| format!("SELECT {what} FROM {table} WHERE {which} AND ({first} > ?1 OR ({first} = ?1 AND {second} > ?2)) ORDER BY {first}, {second} LIMIT ?3");
            let (sizes, texts) = (next(&format!("octet_length({text})")), next(&format!("{key}, {text}")));
            let (mut at, mut then) = (i64::MIN, i64::MIN);
            while !unused.is_empty() {
                let sizes: Vec<i64> = self.db_read().query_all(&sizes, params![at, then, 500], |r| r.get(0))?;
                let page: Vec<(i64, i64, String)> = self.db_read().query_all(&texts, params![at, then, at_once(sizes.into_iter()) as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                let Some(last) = page.last() else { break };
                (at, then) = (last.0, last.1);
                for (_, _, text) in &page {
                    without_mentioned(&mut unused, text);
                }
            }
        }
        let signed: Vec<i64> = self.db_read().query_all("SELECT DISTINCT user_id FROM mail_signatures", params![], |r| r.get(0))?;
        for user in signed {
            for html in self.signatures(user)?.values() {
                without_mentioned(&mut unused, html);
            }
        }
        let db = self.db();
        for token in &unused {
            db.execute("DELETE FROM user_images WHERE token = ?1", [token])?;
        }
        Ok(unused.len())
    }

    /// Before an account goes: its pictures that content staying behind
    /// still shows pass to that content's owner (a document's owner, a
    /// site's owner, another person's note or signature), so they aren't
    /// deleted with the account. Run after documents and libraries were
    /// handed over.
    pub fn hand_over_images(&self, user_id: i64) -> Result<usize> {
        let tokens: Vec<String> = self.db().prepare("SELECT token FROM user_images WHERE user_id = ?1")?.query_map([user_id], |r| r.get(0))?;
        let mut kept = 0;
        for token in tokens {
            let pattern = format!("%/mail/api/image/{token}%");
            let heir: Option<i64> = self
                .db_read()
                .query_row(
                    "SELECT owner_id FROM collab_docs WHERE owner_id <> ?2 AND content LIKE ?1
                     UNION ALL SELECT m.user_id FROM site_pages p JOIN site_members m ON m.site_id = p.site_id AND m.role = 'owner' WHERE m.user_id <> ?2 AND p.body LIKE ?1
                     UNION ALL SELECT user_id FROM mail_signatures WHERE user_id <> ?2 AND html LIKE ?1
                     UNION ALL SELECT user_id FROM items WHERE kind = 'note' AND user_id <> ?2 AND data LIKE ?1
                     LIMIT 1",
                    params![&pattern, user_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(heir) = heir {
                self.db().execute("UPDATE user_images SET user_id = ?2 WHERE token = ?1", params![&token, heir])?;
                kept += 1;
            }
        }
        Ok(kept)
    }

    /// Bytes of pictures an account has stored.
    pub fn images_size(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM user_images WHERE user_id = ?1", [user_id], |r| r.get(0))
    }
}

#[cfg(test)]
mod tests {
    use crate::app::App;

    #[test]
    fn pictures_are_checked_and_served_by_token() {
        let (app, user) = App::test();
        let png = b"\x89PNG\r\n\x1a\n rest";
        let t = app.store.add_image(user.id, png).unwrap();
        assert_eq!(app.store.image(&t).unwrap().unwrap().0, "image/png");
        assert!(app.store.add_image(user.id, b"<svg onload=alert(1)>").is_err());
        assert!(app.store.add_image(user.id, &vec![0xff; super::MAX_BYTES + 1]).is_err());
        assert!(app.store.image("' OR 1=1 --").unwrap().is_none());
        assert_eq!(app.store.images_size(user.id).unwrap(), png.len() as i64);

        // Unused and old enough: removed. Mentioned in a note: kept.
        let kept = app.store.add_image(user.id, png).unwrap();
        let notes = app.store.folder_by_role(user.id, "notes").unwrap().unwrap();
        let data = serde_json::json!({ "subject": "x", "body": format!("![p](/mail/api/image/{kept})") }).to_string();
        app.store.insert_pim(user.id, notes.id, crate::model::ItemKind::Note, &data, None, "test").unwrap();
        assert_eq!(app.store.purge_unused_images(3600).unwrap(), 0);
        assert_eq!(app.store.purge_unused_images(-10).unwrap(), 1);
        assert!(app.store.image(&t).unwrap().is_none());
        assert!(app.store.image(&kept).unwrap().is_some());

        // Shown only by a signature, a template or an earlier text of a
        // document: kept as well.
        let s = &app.store;
        let [signed, template, earlier] = [0; 3].map(|_| s.add_image(user.id, png).unwrap());
        s.set_signature(user.id, &user.email, &format!("<img src=\"/mail/api/image/{signed}\">")).unwrap();
        s.db().execute("INSERT INTO mail_templates (user_id, name, html) VALUES (?1, 'x', ?2)", crate::db::params![user.id, format!("/mail/api/image/{template}")]).unwrap();
        let doc = s.create_doc(user.id, "Plan").unwrap();
        for i in 0..30 {
            s.apply_op(doc, user.id, i, &serde_json::json!([i, "x"])).unwrap();
        }
        let link = format!("![x](/mail/api/image/{earlier})");
        s.apply_op(doc, user.id, 30, &serde_json::json!([30, link])).unwrap();
        s.apply_op(doc, user.id, 31, &serde_json::json!([30, -(link.len() as i64)])).unwrap();
        assert_eq!(s.purge_unused_images(-10).unwrap(), 0);
        s.delete_doc(doc).unwrap();
        assert_eq!(s.purge_unused_images(-10).unwrap(), 1);
        assert!(s.image(&earlier).unwrap().is_none() && s.image(&signed).unwrap().is_some());
    }

    #[test]
    fn mentioned_pictures_are_found_in_any_text() {
        let token = |n: u8| format!("{n:02x}").repeat(16);
        let left = |text: &str| {
            let mut all = std::collections::HashSet::from([token(1), token(2), token(0xab)]);
            super::without_mentioned(&mut all, text);
            all.len()
        };
        assert_eq!(left("nothing here, ü 0123456789abcdef"), 3);
        assert_eq!(left(&format!("ä({}) and \\/{}\"", token(1), token(2))), 1);
        assert_eq!(left(&format!("ff{}ff", token(0xab))), 2);
    }

    #[test]
    fn pictures_in_shared_content_outlive_their_uploader() {
        let (app, owner) = App::test();
        let s = &app.store;
        let png = b"\x89PNG\r\n\x1a\n rest";
        let bob = s.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let lib = s.create_library(owner.id, "Team").unwrap();
        s.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
        let (_, doc) = s.create_drive_doc(lib, None, "Plan", bob.id).unwrap();
        let in_doc = s.add_image(bob.id, png).unwrap();
        s.apply_op(doc, bob.id, 0, &serde_json::json!([format!("![x](/mail/api/image/{in_doc})")])).unwrap();
        let site = s.create_site(owner.id, "Site", "").unwrap();
        let on_page = s.add_image(bob.id, png).unwrap();
        s.save_site_page(site, None, &crate::sites::PageInput { title: "P", body: &format!("![y](/mail/api/image/{on_page})"), news: false, layout: None }, "Bob").unwrap();
        let unused = s.add_image(bob.id, png).unwrap();
        s.delete_user(bob.id).unwrap();
        assert!(s.image(&in_doc).unwrap().is_some() && s.image(&on_page).unwrap().is_some());
        assert!(s.image(&unused).unwrap().is_none());
        assert_eq!(s.images_size(owner.id).unwrap(), 2 * png.len() as i64);
    }
}
