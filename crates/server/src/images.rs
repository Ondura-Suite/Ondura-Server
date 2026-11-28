//! Pictures pasted into notes and documents. Each is stored under a random
//! token and served at `/mail/api/image/<token>` to signed-in accounts; the
//! Markdown renderer only shows pictures from that address.

use anyhow::{bail, Result};

use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

/// Largest picture accepted.
pub const MAX_BYTES: usize = 5 * 1024 * 1024;
/// Pictures one account may keep.
pub const MAX_PER_ACCOUNT: i64 = 1000;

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
        self.db().query_row("SELECT content_type, data FROM user_images WHERE token = ?1", [token], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }

    /// Bytes of pictures an account has stored.
    pub fn images_size(&self, user_id: i64) -> Result<i64> {
        self.db().query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM user_images WHERE user_id = ?1", [user_id], |r| r.get(0))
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
    }
}
