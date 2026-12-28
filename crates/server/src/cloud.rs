//! Cloud storage: personal drives and shared libraries (an Office-365 /
//! Sites layer) that hold folders, uploaded files and collaborative
//! documents. File contents live on disk under the configured directory; this
//! module owns the metadata in the database. The HTTP surface is in
//! `webmail::drive_api`, and the whole feature is gated behind `[cloud] enabled`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{bail, Result};
use serde::Serialize;

use crate::db::{like_literal, params, OptionalExtension, Tx};
use crate::store::{now, sql_list, Refused, Store};

/// Levels of folders inside each other. Permissions, labels and the recycle
/// bin are asked for at every level above an item.
pub const MAX_DEPTH: usize = 100;
const TOO_DEEP: &str = "Folders can be at most 100 levels deep.";
const TAKEN: &str = "There is something with this name already.";
/// For something that was deleted meanwhile, or is in the recycle bin.
pub const GONE: Refused = Refused("This isn't there any more.");
/// How much of what somebody looks for in Files counts.
const MAX_QUERY: usize = 200;

/// An item (`?1`) and the folders it is in, from the inside out, and whether
/// each of them was put into the recycle bin.
const WAY_UP: &str = "WITH RECURSIVE up(id, parent_id, trashed, depth) AS (SELECT id, parent_id, trashed, 0 FROM drive_items WHERE id = ?1 \
     UNION ALL SELECT d.id, d.parent_id, d.trashed, up.depth + 1 FROM drive_items d JOIN up ON d.id = up.parent_id WHERE up.depth < 1000) \
     SELECT id, trashed FROM up ORDER BY depth";

/// `sub(id)`: an item (`?1`) and everything in it, also what is in the
/// recycle bin. A plain `UNION` takes each item once, so it has an end
/// whatever the table says.
pub(crate) const SUBTREE: &str = "WITH RECURSIVE sub(id) AS (SELECT id FROM drive_items WHERE id = ?1 UNION SELECT d.id FROM drive_items d JOIN sub ON d.parent_id = sub.id)";
/// The same without what is in the recycle bin.
const LIVE: &str = "WITH RECURSIVE sub(id) AS (SELECT id FROM drive_items WHERE id = ?1 AND trashed = 0 UNION SELECT d.id FROM drive_items d JOIN sub ON d.parent_id = sub.id WHERE d.trashed = 0)";

/// A member's role in a drive, from least to most privileged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Editor,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Editor => "editor",
            Role::Owner => "owner",
        }
    }
    /// The role a request names; `None` when there is no such role.
    pub fn named(s: &str) -> Option<Role> {
        match s {
            "owner" => Some(Role::Owner),
            "editor" => Some(Role::Editor),
            "viewer" => Some(Role::Viewer),
            _ => None,
        }
    }
    /// A stored role; one this version doesn't know may only read.
    pub fn parse(s: &str) -> Role {
        Role::named(s).unwrap_or(Role::Viewer)
    }
    /// Whether this role may change contents (create, upload, edit, delete).
    pub fn can_write(self) -> bool {
        matches!(self, Role::Editor | Role::Owner)
    }
    /// Whether this role may manage the drive itself (members, rename, remove).
    pub fn can_admin(self) -> bool {
        self == Role::Owner
    }
}

/// A drive the current user can see: their personal drive or a shared library.
#[derive(Debug, Clone, Serialize)]
pub struct Drive {
    pub id: i64,
    /// `personal` or `library`.
    pub kind: String,
    pub name: String,
    pub owner_id: i64,
    /// The current user's role in this drive.
    pub role: String,
}

/// One entry inside a drive: a folder, an uploaded file, or a collab document.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: i64,
    pub drive_id: i64,
    pub parent_id: Option<i64>,
    /// `folder`, `file` or `doc`.
    pub kind: String,
    pub name: String,
    pub size: i64,
    pub content_type: String,
    pub doc_id: Option<i64>,
    /// When it was last changed, as people see it. Sync clients set it to
    /// the time the file has on the computer, so it can go back, or stay the
    /// same although the contents are new.
    pub updated: i64,
    /// Another number after every change (see [`stamp`]). What is made from
    /// the contents or kept beside them (ETags, previews, the text for the
    /// search) goes by this.
    #[serde(skip)]
    pub mark: i64,
    /// Another number whenever a file gets new contents, and only then: a new
    /// name, place or date leaves it. Sync clients see by it whether there is
    /// something to download. 0 for files that didn't change since there are
    /// such numbers. For a folder 1 when its date came from a computer
    /// ([`Store::date_items`]), 0 when it is the time it was made here.
    #[serde(skip)]
    pub contents: i64,
}

/// Where an item is: from the top of its drive down to itself.
#[derive(Debug, Default)]
pub struct Way {
    pub ids: Vec<i64>,
    pub names: Vec<String>,
    /// It or a folder it is in is in the recycle bin.
    pub trashed: bool,
}

/// The mark a change leaves on an item: the time in microseconds, and never
/// the same number twice.
fn stamp() -> i64 {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = chrono::Utc::now().timestamp_micros();
    if LAST.fetch_max(now, Ordering::Relaxed) < now { now } else { LAST.fetch_add(1, Ordering::Relaxed) + 1 }
}

/// The column of an item's mark: items that didn't change since there are
/// marks go by the time of their last change.
pub(crate) const MARK: &str = "CASE WHEN stamp > 0 THEN stamp ELSE updated END";

/// Who contents are from.
#[derive(Debug, Clone, Copy)]
pub enum Author {
    Account(i64),
    /// Someone without an account, on a share link this account made.
    Guest(i64),
}

impl Author {
    /// The account that stands for them.
    pub fn account(self) -> i64 {
        match self {
            Author::Account(id) | Author::Guest(id) => id,
        }
    }
}

impl From<i64> for Author {
    fn from(account: i64) -> Author {
        Author::Account(account)
    }
}

/// What is known about the contents of a file.
pub struct Contents<'a> {
    pub size: i64,
    pub content_type: &'a str,
    pub by: Author,
    /// The time the file has where it comes from, when a sync client tells it.
    pub time: Option<i64>,
}

/// The time of a file as a client tells it. Dates that can't be meant (the
/// first day of 1970 is what broken clocks and archives give) aren't taken.
pub fn file_time(t: i64) -> Option<i64> {
    (86_400 < t && t < 253_402_300_800).then_some(t)
}

/// A recently updated item together with the drive it lives in.
#[derive(Debug, Clone, Serialize)]
pub struct RecentItem {
    #[serde(flatten)]
    pub item: Item,
    pub drive_id: i64,
    pub drive_name: String,
    pub drive_kind: String,
}

/// A document shared directly with a user, for the "Shared with me" view.
#[derive(Debug, Clone, Serialize)]
pub struct SharedDoc {
    pub doc_id: i64,
    pub name: String,
    pub item_id: i64,
    pub owner: String,
    pub updated: i64,
}

/// A share link on a file or folder.
#[derive(Debug, Clone, Serialize)]
pub struct ItemLink {
    pub token: String,
    pub can_write: bool,
    pub created: i64,
    /// Unix time the link stops working, or `None` for no expiry.
    pub expires: Option<i64>,
}

/// What the organisation allows for public share links (Admin Center →
/// Settings). Applies to links on files, folders and libraries.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LinkPolicy {
    /// Public links can be made and opened at all. Off: existing links stop
    /// working until it is turned on again.
    pub enabled: bool,
    /// Links may let guests change or upload files (edit links, file drops).
    pub allow_upload: bool,
    /// New links need a password.
    pub require_password: bool,
    /// New links expire after at most this many days; `0` for no limit.
    pub max_expiry_days: u32,
}

impl Default for LinkPolicy {
    fn default() -> Self {
        LinkPolicy { enabled: true, allow_upload: true, require_password: false, max_expiry_days: 0 }
    }
}

impl LinkPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.max_expiry_days > 3650 {
            bail!("Links can expire after at most 3650 days.");
        }
        Ok(())
    }

    /// The expiry a new or changed link gets for the one asked for (`None`:
    /// never): a time in the past is refused, and with a maximum set the
    /// expiry is that at the latest.
    pub fn expiry(&self, wanted: Option<i64>) -> Result<Option<i64>> {
        let now = now();
        if wanted.is_some_and(|t| t <= now) {
            bail!("The expiry date has to be in the future.");
        }
        if self.max_expiry_days == 0 {
            return Ok(wanted);
        }
        let latest = now + self.max_expiry_days as i64 * 86_400;
        Ok(Some(wanted.map_or(latest, |t| t.min(latest))))
    }
}

/// A stored previous version of a file's contents.
#[derive(Debug, Clone, Serialize)]
pub struct FileVersion {
    pub id: i64,
    pub item_id: i64,
    pub size: i64,
    pub content_type: String,
    pub created: i64,
    pub created_by: i64,
}

/// A member of a shared library.
#[derive(Debug, Clone, Serialize)]
pub struct Member {
    pub user_id: i64,
    pub email: String,
    pub name: String,
    pub role: String,
}

pub(crate) fn item_from_row(r: &crate::db::Row) -> Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        drive_id: r.get(1)?,
        parent_id: r.get(2)?,
        kind: r.get(3)?,
        name: r.get(4)?,
        size: r.get(5)?,
        content_type: {
            let ct: String = r.get(6)?;
            let name: String = r.get(4)?;
            effective_type(&name, ct)
        },
        doc_id: r.get(7)?,
        updated: r.get(8)?,
        mark: match r.get(9)? {
            0 => r.get(8)?,
            stamp => stamp,
        },
        contents: r.get(10)?,
    })
}

/// The type a file is handled as. Clients that upload without a type (sync
/// clients, WebDAV) leave `application/octet-stream`; then the name's
/// extension decides, so pictures, PDFs and text still preview. Files stored
/// that way earlier are covered too, as this applies whenever an item is read.
pub fn effective_type(name: &str, ct: String) -> String {
    let generic = ct.is_empty() || ct.eq_ignore_ascii_case("application/octet-stream") || ct.eq_ignore_ascii_case("binary/octet-stream");
    if !generic {
        return ct;
    }
    type_for_name(name).map(str::to_string).unwrap_or(ct)
}

/// A content type for a file name's extension, for the common types.
pub fn type_for_name(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "3gp" => "video/3gpp",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        _ => return None,
    })
}

#[cfg(test)]
mod type_tests {
    use super::*;
    #[test]
    fn guesses_generic_types_from_the_name() {
        assert_eq!(effective_type("Bild.JPG", "application/octet-stream".into()), "image/jpeg");
        assert_eq!(effective_type("a.png", String::new()), "image/png");
        assert_eq!(effective_type("a.png", "image/x-custom".into()), "image/x-custom");
        assert_eq!(effective_type("daten.bin", "application/octet-stream".into()), "application/octet-stream");
        assert_eq!(effective_type("ohne", "application/octet-stream".into()), "application/octet-stream");
    }
}

pub(crate) const ITEM_COLUMNS: &str = "id, drive_id, parent_id, kind, name, size, content_type, doc_id, updated, stamp, contents";

/// Takes somebody out of a library, as part of `tx`. A folder with its own
/// permissions has a list that began as a copy of the members: they are off
/// that too, or they would go on seeing just those folders.
pub(crate) fn leave_library(tx: &Tx, drive_id: i64, user_id: i64) -> Result<()> {
    tx.execute("DELETE FROM drive_members WHERE drive_id = ?1 AND user_id = ?2", params![drive_id, user_id])?;
    tx.execute("DELETE FROM drive_item_acl WHERE user_id = ?2 AND item_id IN (SELECT id FROM drive_items WHERE drive_id = ?1)", params![drive_id, user_id])?;
    Ok(())
}

/// How many owners a library has besides `user_id`.
pub(crate) fn owners_besides(tx: &Tx, drive_id: i64, user_id: i64) -> Result<i64> {
    tx.query_row("SELECT COUNT(*) FROM drive_members WHERE drive_id = ?1 AND role = 'owner' AND user_id <> ?2", params![drive_id, user_id], |r| r.get(0))
}

impl Store {
    // -------------------------------------------------------------- drives

    /// Return the id of the user's personal drive, creating it on first use.
    pub fn ensure_personal_drive(&self, user_id: i64) -> Result<i64> {
        let db = self.db();
        if let Some(id) = db
            .query_row("SELECT id FROM drives WHERE kind = 'personal' AND owner_id = ?1", [user_id], |r| r.get::<_, i64>(0))
            .optional()?
        {
            return Ok(id);
        }
        let ts = now();
        let id: i64 = db.query_row(
            "INSERT INTO drives (kind, name, owner_id, created, updated) VALUES ('personal', 'My Files', ?1, ?2, ?2) RETURNING id",
            params![user_id, ts],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Every drive the user can see: their personal drive first, then the
    /// shared libraries they are a member of, by name.
    pub fn list_drives(&self, user_id: i64) -> Result<Vec<Drive>> {
        let personal = self.ensure_personal_drive(user_id)?;
        let db = self.db_read();
        let st = db.prepare(
            "SELECT d.id, d.kind, d.name, d.owner_id, \
                    CASE WHEN d.kind = 'personal' THEN 'owner' ELSE COALESCE(m.role, '') END AS role \
             FROM drives d \
             LEFT JOIN drive_members m ON m.drive_id = d.id AND m.user_id = ?1 \
             WHERE (d.kind = 'personal' AND d.owner_id = ?1) OR m.user_id = ?1 \
             ORDER BY CASE WHEN d.kind = 'personal' THEN 0 ELSE 1 END, LOWER(d.name), d.id",
        )?;
        let mut drives: Vec<Drive> = st.query_map([user_id], |r| {
            Ok(Drive { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, owner_id: r.get(3)?, role: r.get(4)? })
        })?;
        // Guard against the rare case the personal row sorted oddly.
        drives.sort_by_key(|d| (if d.id == personal { 0 } else { 1 }, d.name.to_lowercase()));
        Ok(drives)
    }

    /// Create a shared library owned by `user_id`; returns its id.
    pub fn create_library(&self, user_id: i64, name: &str) -> Result<i64> {
        let name = Some(library_name(name)).filter(|n| !n.is_empty()).unwrap_or_else(|| "New library".into());
        let ts = now();
        let mut db = self.db();
        let tx = db.transaction()?;
        let id: i64 = tx.query_row(
            "INSERT INTO drives (kind, name, owner_id, created, updated) VALUES ('library', ?1, ?2, ?3, ?3) RETURNING id",
            params![name, user_id, ts],
            |r| r.get(0),
        )?;
        tx.execute("INSERT INTO drive_members (drive_id, user_id, role) VALUES (?1, ?2, 'owner')", params![id, user_id])?;
        tx.commit()?;
        Ok(id)
    }

    /// Rename a drive (library). Personal drives keep their name.
    pub fn rename_drive(&self, drive_id: i64, name: &str) -> Result<()> {
        let name = library_name(name);
        if name.is_empty() {
            bail!(Refused("The name is empty."));
        }
        self.db().execute("UPDATE drives SET name = ?1, updated = ?2 WHERE id = ?3 AND kind = 'library'", params![name, now(), drive_id])?;
        Ok(())
    }

    /// Delete a shared library and everything in it. Returns the ids of the
    /// file items whose on-disk contents the caller must remove.
    pub fn delete_library(&self, drive_id: i64) -> Result<Vec<i64>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let files = tx.query_all("SELECT id FROM drive_items WHERE drive_id = ?1 AND kind = 'file'", [drive_id], |r| r.get::<_, i64>(0))?;
        // collab_docs referenced by doc items, then the drive (items cascade).
        tx.execute(
            "DELETE FROM collab_docs WHERE id IN (SELECT doc_id FROM drive_items WHERE drive_id = ?1 AND doc_id IS NOT NULL)",
            [drive_id],
        )?;
        tx.execute("DELETE FROM drives WHERE id = ?1 AND kind = 'library'", [drive_id])?;
        tx.commit()?;
        drop(db);
        crate::drive_changes::bump(drive_id);
        Ok(files)
    }

    /// The user's role in a drive, or `None` if they have no access.
    pub fn role_in_drive(&self, user_id: i64, drive_id: i64) -> Result<Option<Role>> {
        let db = self.db_read();
        let row: Option<(String, i64)> = db
            .query_row("SELECT kind, owner_id FROM drives WHERE id = ?1", [drive_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .optional()?;
        let Some((kind, owner_id)) = row else { return Ok(None) };
        if kind == "personal" {
            return Ok(if owner_id == user_id { Some(Role::Owner) } else { None });
        }
        let role: Option<String> = db
            .query_row("SELECT role FROM drive_members WHERE drive_id = ?1 AND user_id = ?2", params![drive_id, user_id], |r| r.get(0))
            .optional()?;
        Ok(role.map(|r| Role::parse(&r)))
    }

    // ------------------------------------------------------------- members

    pub fn drive_members(&self, drive_id: i64) -> Result<Vec<Member>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT u.id, u.email, u.name, m.role FROM drive_members m \
             JOIN users u ON u.id = m.user_id WHERE m.drive_id = ?1 \
             ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, LOWER(u.email)",
        )?;
        st.query_map([drive_id], |r| Ok(Member { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, role: r.get(3)? }))
    }

    /// Adds or changes a member of a library. Its last owner stays one.
    pub fn set_drive_member(&self, drive_id: i64, user_id: i64, role: Role) -> Result<()> {
        self.change_members(drive_id, |tx| {
            tx.execute(
                "INSERT INTO drive_members (drive_id, user_id, role) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (drive_id, user_id) DO UPDATE SET role = excluded.role",
                params![drive_id, user_id, role.as_str()],
            )?;
            Ok(())
        })
    }

    /// Takes somebody out of a library. Its last owner stays.
    pub fn remove_drive_member(&self, drive_id: i64, user_id: i64) -> Result<()> {
        self.change_members(drive_id, |tx| leave_library(tx, drive_id, user_id))
    }

    fn change_members(&self, drive_id: i64, change: impl FnOnce(&Tx) -> Result<()>) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        change(&tx)?;
        if owners_besides(&tx, drive_id, 0)? == 0 {
            bail!(Refused("A library needs at least one owner."));
        }
        tx.commit()?;
        drop(db);
        crate::drive_changes::bump(drive_id);
        Ok(())
    }

    // --------------------------------------------------------------- items

    /// List the direct children of a folder (or the drive root when `parent`
    /// is `None`), folders first and then by name.
    pub fn drive_items(&self, drive_id: i64, parent: Option<i64>) -> Result<Vec<Item>> {
        let db = self.db_read();
        let order = "ORDER BY CASE kind WHEN 'folder' THEN 0 ELSE 1 END, LOWER(name), id";
        match parent {
            None => {
                let st = db.prepare(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE drive_id = ?1 AND parent_id IS NULL AND trashed = 0 {order}"))?;
                st.query_map([drive_id], item_from_row)
            }
            Some(p) => {
                let st = db.prepare(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE drive_id = ?1 AND parent_id = ?2 AND trashed = 0 {order}"))?;
                st.query_map(params![drive_id, p], item_from_row)
            }
        }
    }

    /// Every item of a drive that is not in the recycle bin, in the order of
    /// [`Self::drive_items`] within each folder (one query for a whole tree).
    pub fn drive_items_all(&self, drive_id: i64) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE drive_id = ?1 AND trashed = 0 ORDER BY CASE kind WHEN 'folder' THEN 0 ELSE 1 END, LOWER(name), id"))?;
        st.query_map([drive_id], item_from_row)
    }

    /// Who made an item.
    pub fn item_creator(&self, id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT created_by FROM drive_items WHERE id = ?1", [id], |r| r.get(0)).optional()
    }

    pub fn drive_item(&self, id: i64) -> Result<Option<Item>> {
        let db = self.db_read();
        db.query_row(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE id = ?1"), [id], item_from_row).optional()
    }

    /// Whether an item sits in the recycle bin.
    pub fn is_trashed(&self, id: i64) -> Result<bool> {
        // Trashing a folder only marks the folder, so its contents are in the
        // trash too: walk up to the root.
        let db = self.db_read();
        let mut cur = Some(id);
        let mut hops = 0;
        while let Some(c) = cur {
            let Some((trashed, parent)) = db.query_row("SELECT trashed, parent_id FROM drive_items WHERE id = ?1", [c], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))).optional()? else {
                return Ok(true);
            };
            if trashed != 0 {
                return Ok(true);
            }
            cur = parent;
            hops += 1;
            if hops > 1024 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The drive_item that wraps a given collab document, if any.
    pub fn drive_item_for_doc(&self, doc_id: i64) -> Result<Option<Item>> {
        let db = self.db_read();
        db.query_row(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE doc_id = ?1"), [doc_id], item_from_row).optional()
    }

    /// Total bytes stored in a drive (sum of file sizes), for quota reporting.
    pub fn drive_total_size(&self, drive_id: i64) -> Result<i64> {
        self.db_read().query_row(
            "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM drive_items WHERE drive_id = ?1 AND kind = 'file'",
            [drive_id],
            |r| r.get(0),
        )
    }

    /// The storage quota that applies to a drive, when it is metered: a personal
    /// drive's owner quota (`0` = unlimited). Libraries are not metered, so this
    /// returns `None` for them.
    pub fn drive_quota(&self, drive_id: i64) -> Result<Option<i64>> {
        self.db_read()
            .query_row(
                "SELECT u.quota FROM drives d JOIN users u ON u.id = d.owner_id WHERE d.id = ?1 AND d.kind = 'personal'",
                [drive_id],
                |r| r.get(0),
            )
            .optional()
    }

    /// Find a direct child of a folder by exact name (case-sensitive), for
    /// path-based access such as WebDAV. Of several with the same name it is
    /// always the oldest.
    pub fn child_by_name(&self, drive_id: i64, parent: Option<i64>, name: &str) -> Result<Option<Item>> {
        let sql = format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND name = ?2 AND parent_id");
        let db = self.db_read();
        match parent {
            None => db.query_opt(&format!("{sql} IS NULL ORDER BY id LIMIT 1"), params![drive_id, name], item_from_row),
            Some(p) => db.query_opt(&format!("{sql} = ?3 ORDER BY id LIMIT 1"), params![drive_id, name, p], item_from_row),
        }
    }

    /// `name`, or `name (2).ext` and so on when the folder has it already.
    pub fn free_name(&self, drive_id: i64, parent: Option<i64>, name: &str) -> Result<String> {
        if self.child_by_name(drive_id, parent, name)?.is_none() {
            return Ok(name.to_string());
        }
        // All names at once: asking for one number after the other takes
        // longer with every file that comes under the same name.
        let sql = "SELECT name FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND parent_id";
        let there = match parent {
            None => self.db_read().query_all(&format!("{sql} IS NULL"), [drive_id], |r| r.get(0))?,
            Some(p) => self.db_read().query_all(&format!("{sql} = ?2"), params![drive_id, p], |r| r.get(0))?,
        };
        numbered(name, there)
    }

    /// Resolve a `/`-separated path to an item in a drive. An empty path means
    /// the drive root and returns `None`.
    pub fn resolve_path(&self, drive_id: i64, path: &str) -> Result<Option<Item>> {
        let mut parent = None;
        let mut last = None;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            match self.child_by_name(drive_id, parent, seg)? {
                Some(it) => {
                    parent = Some(it.id);
                    last = Some(it);
                }
                None => return Ok(None),
            }
        }
        Ok(last)
    }

    /// The items along a `/`-separated path down to the last one there is,
    /// from a folder on (which comes first), or from the drive root.
    pub fn way_down(&self, drive_id: i64, from: Option<Item>, path: &str) -> Result<Vec<Item>> {
        let mut way: Vec<Item> = from.into_iter().collect();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            match self.child_by_name(drive_id, way.last().map(|it| it.id), seg)? {
                Some(it) => way.push(it),
                None => break,
            }
        }
        Ok(way)
    }

    /// Ensure every folder along a `/`-separated path exists, creating missing
    /// ones; returns the id of the deepest folder (`None` for the root).
    pub fn ensure_folders(&self, drive_id: i64, path: &str, by: i64) -> Result<Option<i64>> {
        let mut parent = None;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let there = match self.child_by_name(drive_id, parent, seg)? {
                None => self.add_drive_folder(drive_id, parent, seg, by)?,
                Some(it) => Err((it.id, it.kind)),
            };
            parent = match there {
                Ok(new) => Some(new),
                Err((id, kind)) if kind == "folder" => Some(id),
                Err(_) => bail!(Refused("There is a file where a folder should be.")),
            };
        }
        Ok(parent)
    }

    /// What in a folder has this name (its id and kind). Asked in the
    /// transaction that then writes: of two uploads at the same moment, each
    /// would otherwise make a file of its own.
    fn taken(tx: &crate::db::Tx<'_>, drive_id: i64, parent: Option<i64>, name: &str) -> Result<Option<(i64, String)>> {
        let sql = "SELECT id, kind FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND name = ?2 AND parent_id";
        let row = |r: &crate::db::Row| Ok((r.get(0)?, r.get(1)?));
        match parent {
            None => tx.query_opt(&format!("{sql} IS NULL ORDER BY id LIMIT 1"), params![drive_id, name], row),
            Some(p) => tx.query_opt(&format!("{sql} = ?3 ORDER BY id LIMIT 1"), params![drive_id, name, p], row),
        }
    }

    /// What is kept about the contents of a file. `put` replaces them, before
    /// anyone can see that they are other ones, and in a library that requires
    /// approval they wait for it by then. Returns the file's new mark.
    pub fn set_contents(&self, id: i64, c: &Contents, put: impl FnOnce() -> Result<()>) -> Result<i64> {
        let drive_id = self.drive_of(id)?.ok_or(GONE)?;
        let status = self.status_of_new(drive_id, c.by)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        Self::check_live(&tx, id)?;
        // Not before it is its turn to write: a list that is read meanwhile
        // could have a higher mark, and not these contents.
        let mark = stamp();
        let n = tx.execute(
            "UPDATE drive_items SET size = ?1, content_type = ?2, updated = ?3, updated_by = ?4, stamp = ?5, contents = ?5 WHERE id = ?6",
            params![c.size, c.content_type, c.time.unwrap_or_else(now), c.by.account(), mark, id],
        )?;
        if n == 0 {
            bail!(GONE);
        }
        if let Some(status) = status {
            Self::set_status(&tx, &[id], status, c.by)?;
        }
        put()?;
        tx.commit()?;
        drop(db);
        self.item_changed(id);
        Ok(mark)
    }

    /// Set an item's modification time (WebDAV `lastmodified`), to preserve
    /// the original timestamp of an uploaded photo.
    pub fn set_item_mtime(&self, id: i64, mtime: i64) -> Result<()> {
        self.db().execute("UPDATE drive_items SET updated = ?1, stamp = ?2 WHERE id = ?3", params![mtime, stamp(), id])?;
        self.item_changed(id);
        Ok(())
    }

    /// Gives files and folders back the date they have on the computer they
    /// come from: `(id, contents, time)` each. Only an earlier date is taken,
    /// and only while a file still has the contents the date belongs to. The
    /// marks stay, since nothing has to be downloaded again. How many got one.
    pub fn date_items(&self, drive_id: i64, items: &[(i64, i64, i64)]) -> Result<u64> {
        let mut dated = 0;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            for (id, contents, time) in items {
                dated += tx.execute(
                    &format!("UPDATE drive_items SET stamp = {MARK}, updated = ?1, contents = CASE kind WHEN 'folder' THEN 1 ELSE contents END \
                         WHERE id = ?2 AND drive_id = ?3 AND (kind = 'folder' OR (kind = 'file' AND contents = ?4)) AND updated > ?1"),
                    params![time, id, drive_id, contents],
                )?;
            }
            tx.commit()?;
        }
        if dated > 0 {
            crate::drive_changes::bump(drive_id);
        }
        Ok(dated)
    }

    /// An item and the folders it is in, from the inside out.
    pub fn way_up(&self, item: i64) -> Result<Vec<i64>> {
        self.db_read().query_all(WAY_UP, [item], |r| r.get(0))
    }

    /// Whether `node` is `ancestor` or sits somewhere beneath it.
    pub fn is_within(&self, ancestor: i64, node: Option<i64>) -> Result<bool> {
        Ok(node.map(|n| self.way_up(n)).transpose()?.is_some_and(|way| way.contains(&ancestor)))
    }

    /// Whether an item is in the recycle bin, itself or with a folder it is in
    /// (which is all that is marked then). `None` when there is no such item.
    fn in_bin(tx: &crate::db::Tx<'_>, id: i64) -> Result<Option<bool>> {
        let way = tx.query_all(WAY_UP, [id], |r| r.get::<_, i64>(1))?;
        Ok((!way.is_empty()).then(|| way.iter().any(|t| *t != 0)))
    }

    /// Refuses to change something in the recycle bin, or to put something
    /// there: whoever does it doesn't know that it was deleted, and nobody
    /// would find it. Asked in the transaction that then writes.
    fn check_live(tx: &crate::db::Tx<'_>, id: i64) -> Result<()> {
        if Self::in_bin(tx, id)? != Some(false) {
            bail!(GONE);
        }
        Ok(())
    }

    /// Whether an item (a new folder: `None`) can go into the folder
    /// `parent`: not into itself or what is in it, and not ever deeper.
    /// Asked in the transaction that then writes: two people who move two
    /// folders into each other at the same moment would otherwise both be
    /// told yes, and what walks from one item to the next would never end.
    fn check_drive_place(tx: &crate::db::Tx<'_>, item: Option<i64>, parent: Option<i64>) -> Result<()> {
        let Some(parent) = parent else { return Ok(()) };
        Self::check_live(tx, parent)?;
        let way = tx.query_all(WAY_UP, [parent], |r| r.get::<_, i64>(0))?;
        // A folder counts with the folders in it.
        let mut own = 1;
        if let Some(item) = item {
            if way.contains(&item) {
                bail!(Refused("A folder can't be moved into itself."));
            }
            own = tx.query_row(
                "WITH RECURSIVE sub(id, depth) AS (SELECT id, 1 FROM drive_items WHERE id = ?1 AND kind = 'folder' \
                 UNION ALL SELECT d.id, sub.depth + 1 FROM drive_items d JOIN sub ON d.parent_id = sub.id WHERE d.kind = 'folder' AND sub.depth < 1000) \
                 SELECT CAST(COALESCE(MAX(depth), 0) AS BIGINT) FROM sub",
                [item],
                |r| r.get(0),
            )?;
        }
        if way.len() as i64 + own > MAX_DEPTH as i64 {
            bail!(Refused(TOO_DEEP));
        }
        Ok(())
    }

    /// Whether a drive has room for `new` bytes in place of `old`. A personal
    /// drive holds as much as its owner may store (0: any amount); libraries
    /// aren't metered.
    pub fn fits(&self, drive_id: i64, old: i64, new: i64) -> Result<bool> {
        Ok(match self.drive_quota(drive_id)? {
            Some(quota) if quota > 0 => self.drive_total_size(drive_id)?.saturating_sub(old).saturating_add(new) <= quota,
            _ => true,
        })
    }

    /// Refuses a name for an item that something else in the folder has.
    fn check_free(tx: &crate::db::Tx<'_>, id: i64, drive_id: i64, parent: Option<i64>, name: &str) -> Result<()> {
        if Self::taken(tx, drive_id, parent, name)?.is_some_and(|(there, _)| there != id) {
            bail!(Refused(TAKEN));
        }
        Ok(())
    }

    /// Move an item to a new parent folder and name in one step (WebDAV MOVE).
    /// Like on a computer, a new name or place leaves the date of a file.
    pub fn relocate_item(&self, id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<()> {
        self.place_item(id, parent, name, by, false)?.map(|_| ()).ok_or(Refused(TAKEN).into())
    }

    /// Gives an item a folder of its drive and a name there, and returns the
    /// name. When something else has it, `number` puts a number behind it;
    /// otherwise nothing is done (`None`).
    pub fn place_item(&self, id: i64, parent: Option<i64>, name: &str, by: i64, number: bool) -> Result<Option<String>> {
        let mut name = sanitize_name(name)?;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let at: Option<(i64, Option<i64>)> = tx.query_opt("SELECT drive_id, parent_id FROM drive_items WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let (drive_id, before) = at.ok_or(GONE)?;
            Self::check_live(&tx, id)?;
            if parent != before {
                Self::check_drive_place(&tx, Some(id), parent)?;
            }
            if Self::taken(&tx, drive_id, parent, &name)?.is_some_and(|(there, _)| there != id) {
                if !number {
                    return Ok(None);
                }
                let sql = "SELECT name FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND id != ?2 AND parent_id";
                let there = match parent {
                    None => tx.query_all(&format!("{sql} IS NULL"), params![drive_id, id], |r| r.get(0))?,
                    Some(p) => tx.query_all(&format!("{sql} = ?3"), params![drive_id, id, p], |r| r.get(0))?,
                };
                name = numbered(&name, there)?;
            }
            tx.execute(
                "UPDATE drive_items SET parent_id = ?1, name = ?2, updated_by = ?3, stamp = ?4 WHERE id = ?5",
                params![parent, name.as_str(), by, stamp(), id],
            )?;
            // Keep a wrapped collab document's title in step with the item name.
            tx.execute("UPDATE collab_docs SET name = ?1 WHERE id = (SELECT doc_id FROM drive_items WHERE id = ?2)", params![name.as_str(), id])?;
            tx.commit()?;
        }
        self.item_changed(id);
        Ok(Some(name))
    }

    fn touch_drive(db: &crate::db::Db, drive_id: i64) {
        let _ = db.execute("UPDATE drives SET updated = ?1 WHERE id = ?2", params![now(), drive_id]);
        crate::drive_changes::bump(drive_id);
    }

    /// Tells sync clients that the drive of `item` changed. Always after the
    /// change: who looks before it is written would take what was there for
    /// the new state, and not hear of it again.
    pub(crate) fn item_changed(&self, item: i64) {
        if let Ok(Some(drive)) = self.drive_of(item) {
            crate::drive_changes::bump(drive);
        }
    }

    /// The drive an item is in.
    fn drive_of(&self, item: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT drive_id FROM drive_items WHERE id = ?1", [item], |r| r.get(0)).optional()
    }

    pub fn create_drive_folder(&self, drive_id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<i64> {
        self.create_dated_folder(drive_id, parent, name, by, None)
    }

    /// The same with the date the folder has where it comes from.
    pub fn create_dated_folder(&self, drive_id: i64, parent: Option<i64>, name: &str, by: i64, time: Option<i64>) -> Result<i64> {
        let name = sanitize_name(name)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let id = Self::insert_dated_folder(&tx, drive_id, parent, &name, by, time)?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        Ok(id)
    }

    /// The same, unless there is a folder of that name: then that one (`Err`),
    /// except those in `not`. Two computers that make the same folder at the
    /// same moment have one in the end.
    pub fn open_dated_folder(&self, drive_id: i64, parent: Option<i64>, name: &str, by: i64, time: Option<i64>, not: &[i64]) -> Result<std::result::Result<i64, i64>> {
        let name = sanitize_name(name)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let sql = "SELECT id FROM drive_items WHERE drive_id = ?1 AND trashed = 0 AND kind = 'folder' AND name = ?2 AND parent_id";
        let there: Vec<i64> = match parent {
            None => tx.query_all(&format!("{sql} IS NULL ORDER BY id"), params![drive_id, name.as_str()], |r| r.get(0))?,
            Some(p) => tx.query_all(&format!("{sql} = ?3 ORDER BY id"), params![drive_id, name.as_str(), p], |r| r.get(0))?,
        };
        if let Some(there) = there.into_iter().find(|id| !not.contains(id)) {
            return Ok(Err(there));
        }
        let id = Self::insert_dated_folder(&tx, drive_id, parent, &name, by, time)?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        Ok(Ok(id))
    }

    fn insert_dated_folder(tx: &crate::db::Tx<'_>, drive_id: i64, parent: Option<i64>, name: &str, by: i64, time: Option<i64>) -> Result<i64> {
        let id = Self::insert_folder(tx, drive_id, parent, name, by)?;
        if let Some(time) = time {
            tx.execute("UPDATE drive_items SET updated = ?1, contents = 1 WHERE id = ?2", [time, id])?;
        }
        Ok(id)
    }

    /// A new folder, unless something there has that name: then its id and
    /// kind (`Err`).
    pub fn add_drive_folder(&self, drive_id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<std::result::Result<i64, (i64, String)>> {
        let name = sanitize_name(name)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        if let Some(there) = Self::taken(&tx, drive_id, parent, &name)? {
            return Ok(Err(there));
        }
        let id = Self::insert_folder(&tx, drive_id, parent, &name, by)?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        Ok(Ok(id))
    }

    fn insert_folder(tx: &crate::db::Tx<'_>, drive_id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<i64> {
        Self::check_drive_place(tx, None, parent)?;
        tx.query_row(
            "INSERT INTO drive_items (drive_id, parent_id, kind, name, created, created_by, updated, updated_by, stamp) \
             VALUES (?1, ?2, 'folder', ?3, ?4, ?5, ?4, ?5, ?6) RETURNING id",
            params![drive_id, parent, name, now(), by, stamp()],
            |r| r.get(0),
        )
    }

    /// Create a collaborative document as an item in a drive; returns the item
    /// id and the underlying collab document id.
    pub fn create_drive_doc(&self, drive_id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<(i64, i64)> {
        let name = sanitize_name(name)?;
        if parent.map(|p| self.is_trashed(p)).transpose()?.unwrap_or(false) {
            bail!(GONE);
        }
        let doc_id = self.create_doc(by, &name)?;
        let ts = now();
        let db = self.db();
        let id: i64 = db.query_row(
            "INSERT INTO drive_items (drive_id, parent_id, kind, name, doc_id, created, created_by, updated, updated_by, stamp) \
             VALUES (?1, ?2, 'doc', ?3, ?4, ?5, ?6, ?5, ?6, ?7) RETURNING id",
            params![drive_id, parent, name, doc_id, ts, by, stamp()],
            |r| r.get(0),
        )?;
        Self::touch_drive(&db, drive_id);
        Ok((id, doc_id))
    }

    /// Record a new file, unless something in the folder has that name
    /// (`None`). `put` puts its contents where they are kept, before anyone
    /// can see the file. In a library that requires approval it waits for it
    /// from the start. Returns its id and mark.
    pub fn add_drive_file(&self, drive_id: i64, parent: Option<i64>, name: &str, c: &Contents, put: impl FnOnce(i64) -> Result<()>) -> Result<Option<(i64, i64)>> {
        let name = sanitize_name(name)?;
        let status = self.status_of_new(drive_id, c.by)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        if Self::taken(&tx, drive_id, parent, &name)?.is_some() {
            return Ok(None);
        }
        let (id, mark) = Self::insert_file(&tx, drive_id, parent, &name, c)?;
        if let Some(status) = status {
            Self::set_status(&tx, &[id], status, c.by)?;
        }
        put(id)?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        Ok(Some((id, mark)))
    }

    fn insert_file(tx: &crate::db::Tx<'_>, drive_id: i64, parent: Option<i64>, name: &str, c: &Contents) -> Result<(i64, i64)> {
        if let Some(parent) = parent {
            Self::check_live(tx, parent)?;
        }
        let (ts, mark) = (now(), stamp());
        let id = tx.query_row(
            "INSERT INTO drive_items (drive_id, parent_id, kind, name, size, content_type, created, created_by, updated, updated_by, stamp, contents) \
             VALUES (?1, ?2, 'file', ?3, ?4, ?5, ?6, ?7, ?8, ?7, ?9, ?9) RETURNING id",
            params![drive_id, parent, name, c.size, c.content_type, ts, c.by.account(), c.time.unwrap_or(ts), mark],
            |r| r.get(0),
        )?;
        Ok((id, mark))
    }

    /// A file without contents on the disk.
    #[cfg(test)]
    pub fn create_drive_file(&self, drive_id: i64, parent: Option<i64>, name: &str, size: i64, content_type: &str, by: i64) -> Result<i64> {
        let name = sanitize_name(name)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let (id, _) = Self::insert_file(&tx, drive_id, parent, &name, &Contents { size, content_type, by: by.into(), time: None })?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        Ok(id)
    }

    pub fn rename_drive_item(&self, id: i64, name: &str, by: i64) -> Result<()> {
        let name = sanitize_name(name)?;
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            Self::check_live(&tx, id)?;
            tx.execute("UPDATE drive_items SET name = ?1, updated_by = ?2, stamp = ?3 WHERE id = ?4", params![name.as_str(), by, stamp(), id])?;
            // Keep a wrapped collab document's title in step with the item name.
            tx.execute("UPDATE collab_docs SET name = ?1 WHERE id = (SELECT doc_id FROM drive_items WHERE id = ?2)", params![name.as_str(), id])?;
            tx.commit()?;
        }
        self.item_changed(id);
        Ok(())
    }

    /// Move an item to a new parent folder (or the root when `parent` is
    /// `None`) within the same drive.
    pub fn move_drive_item(&self, id: i64, parent: Option<i64>, by: i64) -> Result<()> {
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            Self::check_live(&tx, id)?;
            Self::check_drive_place(&tx, Some(id), parent)?;
            tx.execute("UPDATE drive_items SET parent_id = ?1, updated_by = ?2, stamp = ?3 WHERE id = ?4", params![parent, by, stamp(), id])?;
            tx.commit()?;
        }
        self.item_changed(id);
        Ok(())
    }

    /// Total size of the files in an item's subtree (the item itself if a file).
    pub fn subtree_file_size(&self, id: i64) -> Result<i64> {
        self.db_read().query_row(&format!("{SUBTREE} SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM drive_items WHERE id IN (SELECT id FROM sub) AND kind = 'file'"), [id], |r| r.get(0))
    }

    /// Move an item (with its subtree) into another drive, under `parent` there
    /// and with a new name. Returns the ids of the files in the subtree, whose
    /// contents the caller moves to the new drive's directory. In a library
    /// that requires approval they wait for it like new ones.
    pub fn move_to_drive(&self, id: i64, drive_id: i64, parent: Option<i64>, name: &str, by: i64) -> Result<Vec<i64>> {
        let name = sanitize_name(name)?;
        let from = self.drive_of(id)?;
        let status = self.status_of_new(drive_id, by.into())?;
        let mut db = self.db();
        let tx = db.transaction()?;
        Self::check_live(&tx, id)?;
        Self::check_drive_place(&tx, Some(id), parent)?;
        Self::check_free(&tx, id, drive_id, parent, &name)?;
        let files = Self::subtree_files(&tx, id)?;
        if let Some(status) = status {
            Self::set_status(&tx, &files, status, by.into())?;
        }
        tx.execute(&format!("{SUBTREE} UPDATE drive_items SET drive_id = ?2 WHERE id IN (SELECT id FROM sub)"), params![id, drive_id])?;
        // Own permissions and metadata values belong to the old library.
        for table in ["drive_item_acl", "drive_restricted", "drive_item_fields"] {
            tx.execute(&format!("{SUBTREE} DELETE FROM {table} WHERE item_id IN (SELECT id FROM sub)"), [id])?;
        }
        tx.execute(
            "UPDATE drive_items SET parent_id = ?1, name = ?2, updated_by = ?3, stamp = ?4 WHERE id = ?5",
            params![parent, name.as_str(), by, stamp(), id],
        )?;
        tx.commit()?;
        Self::touch_drive(&db, drive_id);
        if let Some(from) = from {
            crate::drive_changes::bump(from);
        }
        Ok(files)
    }

    /// The files in an item's subtree (the item itself if it is one).
    fn subtree_files(tx: &crate::db::Tx<'_>, id: i64) -> Result<Vec<i64>> {
        tx.query_all(&format!("{SUBTREE} SELECT id FROM drive_items WHERE id IN (SELECT id FROM sub) AND kind = 'file'"), [id], |r| r.get(0))
    }

    /// Delete an item (recursively for folders). Returns the ids of the file
    /// items whose on-disk contents the caller must remove.
    pub fn delete_drive_item(&self, id: i64) -> Result<Vec<i64>> {
        Ok(self.delete_drive_item_if(id, |_| Ok(true))?.unwrap_or_default())
    }

    /// The same for something in the recycle bin, itself or with a folder it
    /// is in. `None` when somebody brought it back meanwhile: going through a
    /// full bin takes time.
    pub fn delete_from_bin(&self, id: i64) -> Result<Option<Vec<i64>>> {
        self.delete_drive_item_if(id, |tx| Ok(Self::in_bin(tx, id)? == Some(true)))
    }

    fn delete_drive_item_if(&self, id: i64, goes: impl Fn(&crate::db::Tx<'_>) -> Result<bool>) -> Result<Option<Vec<i64>>> {
        let from = self.drive_of(id)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        if !goes(&tx)? {
            return Ok(None);
        }
        let files = Self::subtree_files(&tx, id)?;
        tx.execute(&format!("{SUBTREE} DELETE FROM collab_docs WHERE id IN (SELECT doc_id FROM drive_items WHERE id IN (SELECT id FROM sub) AND kind = 'doc')"), [id])?;
        tx.execute(&format!("{SUBTREE} DELETE FROM drive_text WHERE item_id IN (SELECT id FROM sub)"), [id])?;
        tx.execute(&format!("{SUBTREE} DELETE FROM drive_items WHERE id IN (SELECT id FROM sub)"), [id])?;
        tx.commit()?;
        drop(db);
        if let Some(from) = from {
            crate::drive_changes::bump(from);
        }
        Ok(Some(files))
    }

    /// Move an item (and, implicitly, its subtree) to the recycle bin.
    pub fn trash_item(&self, id: i64, by: i64) -> Result<()> {
        self.trash_known(id, by, i64::MAX).map(|_| ())
    }

    /// The same, but not when it or something in it was changed, made or moved
    /// there after `known`: the highest mark ([`Item::mark`]) of what whoever
    /// deletes it saw. Returns whether it went.
    pub fn trash_known(&self, id: i64, by: i64, known: i64) -> Result<bool> {
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            if known < i64::MAX {
                let newest: i64 = tx.query_row(&format!("{LIVE} SELECT CAST(COALESCE(MAX({MARK}), 0) AS BIGINT) FROM drive_items WHERE id IN (SELECT id FROM sub)"), [id], |r| r.get(0))?;
                if newest > known {
                    return Ok(false);
                }
            }
            tx.execute("UPDATE drive_items SET trashed = 1, trashed_at = ?1, updated_by = ?2, stamp = ?3 WHERE id = ?4", params![now(), by, stamp(), id])?;
            tx.commit()?;
        }
        self.item_changed(id);
        if let Ok(Some(drive)) = self.drive_of(id) {
            crate::deletions::note(drive);
        }
        Ok(true)
    }

    /// Restore a trashed item. If the folder it was in is gone or in the
    /// recycle bin too, it comes back at the top of the drive. When something
    /// else has its name by now it gets a number: of two with one name, sync
    /// clients would only see one.
    pub fn restore_item(&self, id: i64) -> Result<()> {
        let Some(it) = self.drive_item(id)? else { bail!(GONE) };
        if self.trashed_at(id)?.is_none() {
            return Ok(());
        }
        let parent = match it.parent_id {
            Some(p) if !self.is_trashed(p)? => Some(p),
            _ => None,
        };
        let name = self.free_name(it.drive_id, parent, &it.name)?;
        self.db().execute(
            "UPDATE drive_items SET trashed = 0, trashed_at = NULL, parent_id = ?1, name = ?2, stamp = ?3 WHERE id = ?4",
            params![parent, name, stamp(), id],
        )?;
        self.item_changed(id);
        Ok(())
    }

    /// When an item was moved to the recycle bin; `None` when it isn't in there
    /// (or only with a folder it is in).
    pub fn trashed_at(&self, id: i64) -> Result<Option<i64>> {
        self.db_read().query_opt("SELECT COALESCE(trashed_at, updated) FROM drive_items WHERE id = ?1 AND trashed = 1", [id], |r| r.get(0))
    }

    /// The items currently in a drive's recycle bin, most recent first.
    #[cfg(test)]
    pub fn trashed_items(&self, drive_id: i64) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE drive_id = ?1 AND trashed = 1 ORDER BY trashed_at DESC, id DESC"))?;
        st.query_map([drive_id], item_from_row)
    }

    /// Recently updated files and documents across every drive the user can see
    /// (personal drive plus libraries they belong to), newest first. Each entry
    /// carries the drive it lives in so the UI can show its location.
    pub fn recent_items(&self, user_id: i64, limit: i64) -> Result<Vec<RecentItem>> {
        self.ensure_personal_drive(user_id)?;
        let cols: String = ITEM_COLUMNS.split(", ").map(|c| format!("i.{c}")).collect::<Vec<_>>().join(", ");
        let db = self.db_read();
        let st = db.prepare(&format!(
            "SELECT {cols}, d.id, d.name, d.kind FROM drive_items i \
             JOIN drives d ON d.id = i.drive_id \
             WHERE i.trashed = 0 AND i.kind != 'folder' \
               AND ((d.kind = 'personal' AND d.owner_id = ?1) \
                    OR d.id IN (SELECT drive_id FROM drive_members WHERE user_id = ?1)) \
             ORDER BY i.updated DESC LIMIT ?2"
        ))?;
        st.query_map(params![user_id, limit], |r| {
            Ok(RecentItem {
                item: item_from_row(r)?,
                drive_id: r.get(11)?,
                drive_name: r.get(12)?,
                drive_kind: r.get(13)?,
            })
        })
    }

    /// Search files, folders and documents by name or content (see
    /// `filetext`) across every drive the user can see. Folders are included
    /// so a matching folder can be opened.
    pub fn search_items(&self, user_id: i64, query: &str, limit: i64) -> Result<Vec<RecentItem>> {
        self.ensure_personal_drive(user_id)?;
        let cols: String = ITEM_COLUMNS.split(", ").map(|c| format!("i.{c}")).collect::<Vec<_>>().join(", ");
        // Comparing takes the length of the text times that of what is
        // looked for.
        let query: String = query.chars().take(MAX_QUERY).collect();
        // Escape LIKE wildcards in the user's query, then match it anywhere.
        let needle = format!("%{}%", like_literal(&query));
        let db = self.db_read();
        // From the drives down to the texts: only what the user has is read,
        // not what everybody's files say.
        let st = db.prepare(&format!(
            "SELECT {cols}, d.id, d.name, d.kind FROM drives d \
             JOIN drive_items i ON i.drive_id = d.id \
             LEFT JOIN drive_text t ON t.item_id = i.id \
             LEFT JOIN collab_docs c ON c.id = i.doc_id AND i.kind = 'doc' \
             WHERE i.trashed = 0 \
               AND ((d.kind = 'personal' AND d.owner_id = ?1) \
                    OR d.id IN (SELECT drive_id FROM drive_members WHERE user_id = ?1)) \
               AND (i.name LIKE ?2 ESCAPE '\\' OR t.text LIKE ?4 ESCAPE '\\' OR LOWER(c.content) LIKE ?4 ESCAPE '\\') \
             ORDER BY i.updated DESC LIMIT ?3"
        ))?;
        let lower = format!("%{}%", like_literal(&query.to_lowercase()));
        st.query_map(params![user_id, needle, limit, lower], |r| {
            Ok(RecentItem {
                item: item_from_row(r)?,
                drive_id: r.get(11)?,
                drive_name: r.get(12)?,
                drive_kind: r.get(13)?,
            })
        })
    }

    // --------------------------------------------------------- file versions

    /// Record the file's current contents as a new version and return its id.
    /// The caller copies the on-disk file to the version's path. Returns `None`
    /// if the item is not a file.
    pub fn snapshot_file_version(&self, item_id: i64, by: i64) -> Result<Option<i64>> {
        let db = self.db();
        let meta: Option<(String, i64, String)> = db
            .query_row("SELECT kind, size, content_type FROM drive_items WHERE id = ?1", [item_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
            .optional()?;
        let Some((kind, size, ct)) = meta else { return Ok(None) };
        if kind != "file" {
            return Ok(None);
        }
        let id: i64 = db.query_row(
            "INSERT INTO drive_file_versions (item_id, size, content_type, created, created_by) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![item_id, size, ct, now(), by],
            |r| r.get(0),
        )?;
        Ok(Some(id))
    }

    /// A file's stored versions, newest first.
    pub fn item_versions(&self, item_id: i64) -> Result<Vec<FileVersion>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, item_id, size, content_type, created, created_by FROM drive_file_versions WHERE item_id = ?1 ORDER BY created DESC, id DESC")?;
        st.query_map([item_id], |r| {
            Ok(FileVersion { id: r.get(0)?, item_id: r.get(1)?, size: r.get(2)?, content_type: r.get(3)?, created: r.get(4)?, created_by: r.get(5)? })
        })
    }

    /// Look up one stored version by its id.
    pub fn file_version(&self, version_id: i64) -> Result<Option<FileVersion>> {
        self.db_read()
            .query_row(
                "SELECT id, item_id, size, content_type, created, created_by FROM drive_file_versions WHERE id = ?1",
                [version_id],
                |r| Ok(FileVersion { id: r.get(0)?, item_id: r.get(1)?, size: r.get(2)?, content_type: r.get(3)?, created: r.get(4)?, created_by: r.get(5)? }),
            )
            .optional()
    }

    /// Drop a stored version's row (the caller removes its file).
    pub fn delete_file_version(&self, version_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM drive_file_versions WHERE id = ?1", [version_id])?;
        Ok(())
    }

    /// Trim a file's version history to the newest `keep`, returning the ids of
    /// the versions dropped so the caller can delete their files.
    pub fn prune_file_versions(&self, item_id: i64, keep: i64) -> Result<Vec<i64>> {
        let db = self.db();
        // All but the newest `keep` (no `LIMIT -1`: PostgreSQL refuses it).
        let st = db.prepare("SELECT id FROM drive_file_versions WHERE item_id = ?1 ORDER BY created DESC, id DESC")?;
        let all: Vec<i64> = st.query_map(params![item_id], |r| r.get(0))?;
        let gone: Vec<i64> = all.into_iter().skip(usize::try_from(keep).unwrap_or(0)).collect();
        for id in &gone {
            db.execute("DELETE FROM drive_file_versions WHERE id = ?1", [*id])?;
        }
        Ok(gone)
    }

    /// Drops the oldest versions in a drive until all of them together take at
    /// most `room` bytes. Returns the file and version ids of those dropped,
    /// whose contents the caller removes.
    pub fn trim_drive_versions(&self, drive_id: i64, room: i64) -> Result<Vec<(i64, i64)>> {
        let from = "FROM drive_file_versions v JOIN drive_items i ON i.id = v.item_id WHERE i.drive_id = ?1";
        let mut total: i64 = self.db_read().query_row(&format!("SELECT CAST(COALESCE(SUM(v.size), 0) AS BIGINT) {from}"), [drive_id], |r| r.get(0))?;
        if total <= room {
            return Ok(Vec::new());
        }
        let all = self.db_read().query_all(&format!("SELECT v.item_id, v.id, v.size {from} ORDER BY v.created, v.id"), [drive_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?;
        let mut gone = Vec::new();
        for (item, version, size) in all {
            if total <= room {
                break;
            }
            self.delete_file_version(version)?;
            total -= size;
            gone.push((item, version));
        }
        Ok(gone)
    }

    // ------------------------------------------------------------ share links

    /// Create a share link for a file or folder and return its token. The link
    /// grants view or edit access to anyone who holds it, signed in or not,
    /// until `expires` (a Unix time, or `None` for a link that never expires).
    pub fn create_item_link(&self, item_id: i64, can_write: bool, expires: Option<i64>, by: i64) -> Result<String> {
        let mut bytes = [0u8; 24];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        self.db().execute(
            "INSERT INTO drive_links (token, item_id, can_write, created, created_by, expires) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![&token, item_id, can_write as i64, now(), by, expires],
        )?;
        Ok(token)
    }

    /// Resolve a link token to the item it points at, if the link exists, has
    /// not expired, and the item is still live (not trashed).
    pub fn item_by_link(&self, token: &str) -> Result<Option<(Item, bool)>> {
        let row: Option<(i64, bool, Option<i64>)> = self
            .db_read()
            .query_row("SELECT item_id, can_write, expires FROM drive_links WHERE token = ?1", [token], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)))
            .optional()?;
        let Some((item_id, can_write, expires)) = row else { return Ok(None) };
        if expires.is_some_and(|e| e <= now()) {
            return Ok(None);
        }
        // A trashed item's links stop resolving until it is restored, also
        // when a folder above it went to the trash.
        if self.is_trashed(item_id)? {
            return Ok(None);
        }
        match self.drive_item(item_id)? {
            Some(it) => Ok(Some((it, can_write))),
            None => Ok(None),
        }
    }

    /// A share link's item id, regardless of trashed state (for authorizing
    /// changes to the link itself).
    pub fn item_link_item(&self, token: &str) -> Result<Option<i64>> {
        self.db_read()
            .query_row("SELECT item_id FROM drive_links WHERE token = ?1", [token], |r| r.get(0))
            .optional()
    }

    /// The account that created a share link (a guest's edits are attributed to
    /// the person who shared the link).
    pub fn item_link_creator(&self, token: &str) -> Result<Option<i64>> {
        self.db_read()
            .query_row("SELECT created_by FROM drive_links WHERE token = ?1", [token], |r| r.get(0))
            .optional()
    }

    /// An item's share links.
    pub fn item_links(&self, item_id: i64) -> Result<Vec<ItemLink>> {
        let db = self.db_read();
        let stmt = db.prepare("SELECT token, can_write, created, expires FROM drive_links WHERE item_id = ?1 ORDER BY created")?;
        stmt.query_map([item_id], |r| Ok(ItemLink { token: r.get(0)?, can_write: r.get::<_, i64>(1)? != 0, created: r.get(2)?, expires: r.get(3)? }))
    }

    /// The items of a drive that have a share link that still works, to mark
    /// them as shared in listings.
    pub fn linked_items(&self, drive_id: i64) -> Result<std::collections::HashSet<i64>> {
        let db = self.db_read();
        let stmt = db.prepare("SELECT DISTINCT l.item_id FROM drive_links l JOIN drive_items i ON i.id = l.item_id WHERE i.drive_id = ?1 AND (l.expires IS NULL OR l.expires > ?2)")?;
        Ok(stmt.query_map(params![drive_id, now()], |r| r.get::<_, i64>(0))?.into_iter().collect())
    }

    /// The share links an account made, with the item each is on (newest
    /// last).
    pub fn item_links_by(&self, user_id: i64) -> Result<Vec<(i64, ItemLink)>> {
        let db = self.db_read();
        let stmt = db.prepare("SELECT item_id, token, can_write, created, expires FROM drive_links WHERE created_by = ?1 ORDER BY created")?;
        stmt.query_map([user_id], |r| Ok((r.get(0)?, ItemLink { token: r.get(1)?, can_write: r.get::<_, i64>(2)? != 0, created: r.get(3)?, expires: r.get(4)? })))
    }

    pub fn set_item_link(&self, token: &str, can_write: bool, expires: Option<i64>) -> Result<()> {
        self.db().execute("UPDATE drive_links SET can_write = ?1, expires = ?2 WHERE token = ?3", params![can_write as i64, expires, token])?;
        Ok(())
    }

    pub fn revoke_item_link(&self, token: &str) -> Result<()> {
        self.db().execute("DELETE FROM drive_links WHERE token = ?1", [token])?;
        Ok(())
    }

    /// These items, as far as they are there.
    pub fn drive_items_with(&self, ids: &[i64]) -> Result<HashMap<i64, Item>> {
        let mut items = HashMap::new();
        for some in ids.chunks(500) {
            let found = self.db_read().query_all(&format!("SELECT {ITEM_COLUMNS} FROM drive_items WHERE id IN ({})", sql_list(some)), params![], item_from_row)?;
            items.extend(found.into_iter().map(|it| (it.id, it)));
        }
        Ok(items)
    }

    /// Where these items are in their drives.
    pub fn ways(&self, items: &[i64]) -> Result<HashMap<i64, Way>> {
        let mut ways: HashMap<i64, Way> = HashMap::new();
        for some in items.chunks(500) {
            let rows: Vec<(i64, i64, String, i64)> = self.db_read().query_all(
                &format!(
                    "WITH RECURSIVE up(item, id, parent_id, name, trashed, depth) AS ( \
                         SELECT id, id, parent_id, name, trashed, 0 FROM drive_items WHERE id IN ({}) \
                         UNION ALL SELECT up.item, d.id, d.parent_id, d.name, d.trashed, up.depth + 1 FROM drive_items d JOIN up ON d.id = up.parent_id WHERE up.depth < 1000) \
                     SELECT item, id, name, trashed FROM up ORDER BY item, depth DESC",
                    sql_list(some)
                ),
                params![],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            for (item, id, name, trashed) in rows {
                let way = ways.entry(item).or_default();
                way.ids.push(id);
                way.names.push(name);
                way.trashed |= trashed != 0;
            }
        }
        Ok(ways)
    }

    /// What the files in each of these items take together.
    pub fn sizes_below(&self, items: &[i64]) -> Result<HashMap<i64, i64>> {
        let mut sizes = HashMap::new();
        for some in items.chunks(500) {
            sizes.extend(self.db_read().query_all(
                &format!(
                    "WITH RECURSIVE sub(item, id) AS (SELECT id, id FROM drive_items WHERE id IN ({}) \
                         UNION SELECT sub.item, d.id FROM drive_items d JOIN sub ON d.parent_id = sub.id) \
                     SELECT sub.item, CAST(SUM(i.size) AS BIGINT) FROM drive_items i JOIN sub ON sub.id = i.id WHERE i.kind = 'file' GROUP BY sub.item",
                    sql_list(some)
                ),
                params![],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?);
        }
        Ok(sizes)
    }

    /// Breadcrumb trail from the drive root down to `id` (inclusive), each a
    /// `(id, name)` pair.
    pub fn drive_item_path(&self, id: i64) -> Result<Vec<(i64, String)>> {
        let mut trail = Vec::new();
        let mut cur = Some(id);
        let db = self.db_read();
        while let Some(c) = cur {
            let row: Option<(i64, String, Option<i64>)> = db
                .query_row("SELECT id, name, parent_id FROM drive_items WHERE id = ?1", [c], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match row {
                Some((iid, name, parent)) => {
                    trail.push((iid, name));
                    cur = parent;
                }
                None => break,
            }
            if trail.len() > 256 {
                break; // guard against a cycle
            }
        }
        trail.reverse();
        Ok(trail)
    }
}

/// `name` with the first number behind it that none of the names `there` has.
/// A long one is cut for it.
fn numbered(name: &str, there: Vec<String>) -> Result<String> {
    let there: std::collections::HashSet<String> = there.into_iter().collect();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 9 => name.split_at(i),
        _ => (name, ""),
    };
    let with = |n: u64| {
        let number = format!(" ({n}){ext}");
        let end = (0..=stem.len().min(MAX_NAME - number.len())).rev().find(|i| stem.is_char_boundary(*i)).unwrap_or(0);
        format!("{}{number}", stem[..end].trim_end())
    };
    let mut free = (2u64..).map(with).filter(|n| !there.contains(n));
    free.next().ok_or_else(|| anyhow::anyhow!("no name left"))
}

/// What no name holds: control characters, and the ones that turn the
/// letters after them around, so that `Rechnung[U+202E]fdp.exe` is shown as
/// `Rechnungexe.pdf`.
fn odd(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202D}' | '\u{202E}')
}

/// The longest name of an item, in bytes.
const MAX_NAME: usize = 255;

/// Reject names that would let an item escape its folder or break listings.
pub(crate) fn sanitize_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!(Refused("The name is empty."));
    }
    if name.len() > MAX_NAME || name.contains(['/', '\\']) || name.contains(odd) || name == "." || name == ".." {
        bail!(Refused("This name can't be used."));
    }
    Ok(name.to_string())
}

/// The name of a library; empty when nothing is left of it.
fn library_name(name: &str) -> String {
    name.chars().filter(|c| !odd(*c)).take(200).collect::<String>().trim().to_string()
}

/// A name for a file that brings its own, such as an attachment: what isn't
/// allowed is left out, and there is room for " (2)" behind it.
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !odd(*c)).map(|c| if matches!(c, '/' | '\\') { '_' } else { c }).collect();
    let name = name.trim();
    let (stem, ending) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 20 => name.split_at(dot),
        _ => (name, ""),
    };
    let end = (0..=stem.len().min(240 - ending.len())).rev().find(|i| stem.is_char_boundary(*i)).unwrap_or(0);
    match format!("{}{ending}", stem[..end].trim_end()) {
        n if n.trim_matches('.').is_empty() => "file".into(),
        n => n,
    }
}

#[cfg(test)]
mod tests {
    use super::Role;
    use crate::app::App;

    #[test]
    fn files_in_a_trashed_folder_count_as_trashed() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let folder = s.create_drive_folder(d, None, "Alt", user.id).unwrap();
        let inner = s.create_drive_folder(d, Some(folder), "Tief", user.id).unwrap();
        let file = s.create_drive_file(d, Some(inner), "a.pdf", 3, "application/pdf", user.id).unwrap();
        assert!(!s.is_trashed(file).unwrap());
        assert!(s.recent_items(user.id, 10).unwrap().iter().any(|r| r.item.id == file));
        s.trash_item(folder, user.id).unwrap();
        assert!(s.is_trashed(file).unwrap());
        s.restore_item(folder).unwrap();
        assert!(!s.is_trashed(file).unwrap());
    }

    /// Two folders moved into each other at the same moment: with both moves
    /// done, neither would be anywhere, and everything that walks up or down
    /// from them would never end.
    #[test]
    fn folders_moved_at_the_same_time_dont_hold_each_other() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        for i in 0..60 {
            let a = s.create_drive_folder(d, None, &format!("a{i}"), user.id).unwrap();
            let b = s.create_drive_folder(d, None, &format!("b{i}"), user.id).unwrap();
            let start = std::sync::Barrier::new(2);
            let moved = std::thread::scope(|t| {
                let one = t.spawn(|| {
                    start.wait();
                    s.move_drive_item(a, Some(b), user.id).is_ok()
                });
                let two = t.spawn(|| {
                    start.wait();
                    s.relocate_item(b, Some(a), "b", user.id).is_ok()
                });
                (one.join().unwrap(), two.join().unwrap())
            });
            assert!(moved.0 != moved.1, "round {i}: {moved:?}");
        }
    }

    #[test]
    fn names_that_mislead() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        for bad in ["Rechnung\u{202E}fdp.exe", "a\nb.txt", "a\u{85}b", "a/b", "a\\b", "..", " "] {
            assert!(s.create_drive_file(d, None, bad, 1, "x", user.id).is_err(), "{bad:?}");
        }
        // Arabic and Hebrew names bring marks of their own.
        for good in ["\u{200F}חשבון\u{200F}.pdf", "\u{2068}Max\u{2069}.vcf", ".profile", "Übersicht (2).xlsx"] {
            assert!(s.create_drive_file(d, None, good, 1, "x", user.id).is_ok(), "{good:?}");
            assert_eq!(super::clean_name(good), good);
        }
        assert_eq!(super::clean_name(" Angebot 12/2026\r\n\u{202E}.pdf"), "Angebot 12_2026.pdf");
        assert_eq!((super::clean_name(".."), super::clean_name("\u{1}")), ("file".into(), "file".into()));
        let long = super::clean_name(&format!("{}.docx", "ä".repeat(300)));
        assert!(long.len() <= 240 && long.ends_with("ä.docx") && s.create_drive_file(d, None, &long, 1, "x", user.id).is_ok(), "{long}");
        let lib = s.create_library(user.id, &format!("Einkauf / Lager\n{}", "x".repeat(1_000))).unwrap();
        let name = |id| s.list_drives(user.id).unwrap().into_iter().find(|x| x.id == id).unwrap().name;
        assert!(name(lib).starts_with("Einkauf / Lagerx") && name(lib).len() == 200);
        assert!(s.rename_drive(lib, "\u{202E}\n").is_err());
        s.rename_drive(lib, "Einkauf\u{202E}").unwrap();
        assert_eq!(name(lib), "Einkauf");
    }

    #[test]
    fn personal_drive_folders_files_and_docs() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        // The personal drive shows up for its owner.
        assert!(s.list_drives(user.id).unwrap().iter().any(|x| x.id == d && x.kind == "personal"));

        let folder = s.create_drive_folder(d, None, "Docs", user.id).unwrap();
        let (item, doc) = s.create_drive_doc(d, Some(folder), "Plan", user.id).unwrap();
        let file = s.create_drive_file(d, Some(folder), "a.txt", 3, "text/plain", user.id).unwrap();

        let items = s.drive_items(d, Some(folder)).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(s.drive_item(file).unwrap().unwrap().size, 3);
        // The document is a real collab doc the owner can edit.
        assert!(s.doc_access(user.id, doc).unwrap().unwrap().write);
        // Breadcrumb trail runs root -> folder -> item.
        assert_eq!(s.drive_item_path(item).unwrap(), vec![(folder, "Docs".into()), (item, "Plan".into())]);

        // Deleting the folder removes its children; the file id is returned for
        // on-disk cleanup, and the wrapped collab doc is gone.
        let files = s.delete_drive_item(folder).unwrap();
        assert_eq!(files, vec![file]);
        assert!(s.drive_item(item).unwrap().is_none());
        assert!(s.doc(doc).unwrap().is_none());
    }

    #[test]
    fn library_membership_controls_doc_access() {
        let (app, owner) = App::test();
        let s = &app.store;
        let bob = s.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let lib = s.create_library(owner.id, "Team").unwrap();
        assert_eq!(s.role_in_drive(owner.id, lib).unwrap().unwrap(), Role::Owner);
        assert!(s.role_in_drive(bob.id, lib).unwrap().is_none());

        let (_it, doc) = s.create_drive_doc(lib, None, "Shared", owner.id).unwrap();
        // A non-member cannot open a document stored in the library.
        assert!(s.doc_access(bob.id, doc).unwrap().is_none());

        s.set_drive_member(lib, bob.id, Role::Editor).unwrap();
        let acc = s.doc_access(bob.id, doc).unwrap().unwrap();
        assert!(acc.read && acc.write);
        assert!(s.list_drives(bob.id).unwrap().iter().any(|x| x.id == lib));

        // Downgrading to viewer makes the document read-only.
        s.set_drive_member(lib, bob.id, Role::Viewer).unwrap();
        let acc = s.doc_access(bob.id, doc).unwrap().unwrap();
        assert!(acc.read && !acc.write);

        // Whoever is taken out of the library is off the lists of its folders
        // too, which started as a copy of the members.
        let folder = s.create_drive_folder(lib, None, "Verträge", owner.id).unwrap();
        s.set_restricted(folder, true).unwrap();
        assert_eq!(s.item_role(bob.id, lib, Some(folder)).unwrap(), Some(Role::Viewer));
        s.remove_drive_member(lib, bob.id).unwrap();
        assert!(s.role_in_drive(bob.id, lib).unwrap().is_none());
        assert!(s.item_role(bob.id, lib, Some(folder)).unwrap().is_none() && s.folders_granted_to(bob.id).unwrap().is_empty());
        // Somebody can still be given a single folder.
        s.set_item_acl(folder, bob.id, Role::Viewer).unwrap();
        assert_eq!(s.folders_granted_to(bob.id).unwrap().len(), 1);

        // There is always an owner; of several, one can go.
        assert!(s.remove_drive_member(lib, owner.id).is_err() && s.set_drive_member(lib, owner.id, Role::Editor).is_err());
        assert_eq!(s.role_in_drive(owner.id, lib).unwrap().unwrap(), Role::Owner);
        s.set_drive_member(lib, bob.id, Role::Owner).unwrap();
        s.remove_drive_member(lib, owner.id).unwrap();
        assert!(s.role_in_drive(owner.id, lib).unwrap().is_none());
    }

    #[test]
    fn cannot_move_a_folder_into_itself() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let a = s.create_drive_folder(d, None, "A", user.id).unwrap();
        let b = s.create_drive_folder(d, Some(a), "B", user.id).unwrap();
        // Into itself or into a descendant is rejected (would create a cycle).
        assert!(s.move_drive_item(a, Some(a), user.id).is_err());
        assert!(s.move_drive_item(a, Some(b), user.id).is_err());
        assert!(s.relocate_item(a, Some(b), "A", user.id).is_err());
        // Moving a child up to the root is fine.
        assert!(s.move_drive_item(b, None, user.id).is_ok());
    }

    #[test]
    fn recycle_bin_trash_restore_and_empty() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let folder = s.create_drive_folder(d, None, "Docs", user.id).unwrap();
        let file = s.create_drive_file(d, Some(folder), "a.txt", 3, "text/plain", user.id).unwrap();

        // Trashing the folder hides it (and its subtree) from navigation but
        // keeps it findable by id and listed in the recycle bin.
        s.trash_item(folder, user.id).unwrap();
        assert!(s.drive_items(d, None).unwrap().is_empty());
        assert_eq!(s.trashed_items(d).unwrap().len(), 1);
        assert!(s.drive_item(folder).unwrap().is_some());
        // A new folder may reuse the freed name while the old one is trashed.
        let fresh = s.create_drive_folder(d, None, "Docs", user.id).unwrap();
        assert_ne!(fresh, folder);

        // Restoring brings the whole subtree back into view.
        s.restore_item(folder).unwrap();
        assert_eq!(s.drive_items(d, None).unwrap().len(), 2);
        assert_eq!(s.drive_items(d, Some(folder)).unwrap().len(), 1);
        assert!(s.trashed_items(d).unwrap().is_empty());

        // It came back beside the new one, under another name: of two with one
        // name, sync clients would only see one.
        assert_eq!(s.drive_item(folder).unwrap().unwrap().name, "Docs (2)");
        assert_eq!(s.child_by_name(d, None, "Docs").unwrap().unwrap().id, fresh);
        // What isn't in the bin stays what it is.
        s.restore_item(folder).unwrap();
        assert_eq!(s.drive_item(folder).unwrap().unwrap().name, "Docs (2)");

        // A file from a folder that is in the bin as well, somewhere above,
        // comes back where it can be found.
        let deep = s.create_drive_folder(d, Some(folder), "Deep", user.id).unwrap();
        let note = s.create_drive_file(d, Some(deep), "note.txt", 1, "text/plain", user.id).unwrap();
        s.trash_item(note, user.id).unwrap();
        s.trash_item(folder, user.id).unwrap();
        s.restore_item(note).unwrap();
        assert_eq!(s.drive_item(note).unwrap().unwrap().parent_id, None);
        assert!(!s.is_trashed(note).unwrap());

        // Deleting it for good takes the subtree along and tells the files.
        assert_eq!(s.delete_drive_item(folder).unwrap(), vec![file]);
        assert!(s.drive_item(folder).unwrap().is_none());
        assert!(s.trashed_items(d).unwrap().is_empty());
    }

    #[test]
    fn file_versions_snapshot_and_prune() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let file = s.create_drive_file(d, None, "a.txt", 3, "text/plain", user.id).unwrap();

        // A folder has no versions to snapshot.
        let folder = s.create_drive_folder(d, None, "F", user.id).unwrap();
        assert!(s.snapshot_file_version(folder, user.id).unwrap().is_none());

        // Snapshot the file a few times; each is recorded newest-first.
        for _ in 0..3 {
            assert!(s.snapshot_file_version(file, user.id).unwrap().is_some());
        }
        assert_eq!(s.item_versions(file).unwrap().len(), 3);

        // Pruning keeps the newest N and reports the rest for disk cleanup.
        let gone = s.prune_file_versions(file, 1).unwrap();
        assert_eq!(gone.len(), 2);
        assert_eq!(s.item_versions(file).unwrap().len(), 1);

        // A version resolves back to its item.
        let v = s.item_versions(file).unwrap()[0].clone();
        assert_eq!(s.file_version(v.id).unwrap().unwrap().item_id, file);
    }

    #[test]
    fn item_share_links_resolve_and_revoke() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let file = s.create_drive_file(d, None, "a.txt", 3, "text/plain", user.id).unwrap();

        let token = s.create_item_link(file, false, None, user.id).unwrap();
        let (it, can_write) = s.item_by_link(&token).unwrap().unwrap();
        assert_eq!(it.id, file);
        assert!(!can_write);
        assert_eq!(s.item_links(file).unwrap().len(), 1);

        // A trashed item's links stop resolving, and resolve again once restored.
        s.trash_item(file, user.id).unwrap();
        assert!(s.item_by_link(&token).unwrap().is_none());
        s.restore_item(file).unwrap();
        assert!(s.item_by_link(&token).unwrap().is_some());

        // The same when a folder above it is in the bin.
        let folder = s.create_drive_folder(d, None, "Docs", user.id).unwrap();
        let sub = s.create_drive_folder(d, Some(folder), "Sub", user.id).unwrap();
        let below = s.create_drive_file(d, Some(sub), "b.txt", 3, "text/plain", user.id).unwrap();
        let deep = s.create_item_link(below, false, None, user.id).unwrap();
        assert!(s.item_by_link(&deep).unwrap().is_some());
        s.trash_item(folder, user.id).unwrap();
        assert!(s.item_by_link(&deep).unwrap().is_none());

        // Revoking the link makes it a dead token.
        s.revoke_item_link(&token).unwrap();
        assert!(s.item_by_link(&token).unwrap().is_none());
        assert!(s.item_links(file).unwrap().is_empty());
    }

    #[test]
    fn search_matches_names_across_drives() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let lib = s.create_library(user.id, "Team").unwrap();
        s.create_drive_file(d, None, "budget-2026.xlsx", 1, "x", user.id).unwrap();
        s.create_drive_file(lib, None, "team budget.txt", 1, "x", user.id).unwrap();
        s.create_drive_file(d, None, "notes.md", 1, "x", user.id).unwrap();

        // The query matches by substring across the personal drive and library.
        let hits = s.search_items(user.id, "budget", 50).unwrap();
        assert_eq!(hits.len(), 2);
        // A wildcard in the query is treated literally, not as SQL LIKE syntax.
        assert!(s.search_items(user.id, "%", 50).unwrap().is_empty());
    }

    #[test]
    fn shared_with_me_lists_documents_shared_directly() {
        let (app, owner) = App::test();
        let s = &app.store;
        let bob = s.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let d = s.ensure_personal_drive(owner.id).unwrap();
        let (_it, doc) = s.create_drive_doc(d, None, "Plan", owner.id).unwrap();

        // Nothing is shared with Bob yet.
        assert!(s.docs_shared_with(bob.id).unwrap().is_empty());
        // Share the owner's document with Bob; it now appears for him, not the owner.
        s.share_doc(doc, bob.id, true).unwrap();
        let shared = s.docs_shared_with(bob.id).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].doc_id, doc);
        assert_eq!(shared[0].owner, "Niklas Linz");
        assert!(s.docs_shared_with(owner.id).unwrap().is_empty());
    }

    #[test]
    fn share_links_carry_edit_and_expiry() {
        use crate::store::now;
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let folder = s.create_drive_folder(d, None, "Shared", user.id).unwrap();

        // An edit link resolves with write access.
        let edit = s.create_item_link(folder, true, None, user.id).unwrap();
        assert!(s.item_by_link(&edit).unwrap().unwrap().1);

        // An already-expired link does not resolve; a future one does.
        let past = s.create_item_link(folder, false, Some(now() - 10), user.id).unwrap();
        assert!(s.item_by_link(&past).unwrap().is_none());
        let future = s.create_item_link(folder, false, Some(now() + 3600), user.id).unwrap();
        assert!(s.item_by_link(&future).unwrap().is_some());

        // Changing a link to view-only with no expiry takes effect.
        s.set_item_link(&edit, false, None).unwrap();
        assert!(!s.item_by_link(&edit).unwrap().unwrap().1);
        assert_eq!(s.item_link_creator(&edit).unwrap(), Some(user.id));
    }

    #[test]
    fn restoring_into_a_trashed_parent_lands_at_the_root() {
        let (app, user) = App::test();
        let s = &app.store;
        let d = s.ensure_personal_drive(user.id).unwrap();
        let folder = s.create_drive_folder(d, None, "Docs", user.id).unwrap();
        let child = s.create_drive_folder(d, Some(folder), "Sub", user.id).unwrap();
        // Trash the child on its own, then trash its parent too.
        s.trash_item(child, user.id).unwrap();
        s.trash_item(folder, user.id).unwrap();
        // Restoring only the child, whose parent is still in the bin, falls back
        // to the drive root rather than staying hidden under a trashed folder.
        s.restore_item(child).unwrap();
        let roots = s.drive_items(d, None).unwrap();
        assert!(roots.iter().any(|x| x.id == child));
        assert!(!roots.iter().any(|x| x.id == folder));
    }
}
