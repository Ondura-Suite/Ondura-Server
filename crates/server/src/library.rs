//! Document-library features on top of the cloud drives (`cloud.rs`):
//! folder permissions that differ from the library's, check-out / check-in of
//! files, custom metadata columns, and share links for a whole library.
//!
//! Permissions: by default everything in a drive inherits the member roles of
//! the drive. A folder can be *restricted*; from then on its subtree uses the
//! folder's own access list instead. Library owners always keep full access, so
//! a library can never lock its owners out.

use anyhow::{bail, Result};
use serde::Serialize;

use crate::cloud::{Author, ItemLink, Member, Role, SUBTREE};
use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

/// A metadata column defined on a library.
#[derive(Debug, Clone, Serialize)]
pub struct Column {
    pub id: i64,
    pub name: String,
    /// `text`, `number`, `date`, `choice` or `yesno`.
    pub kind: String,
    pub choices: Vec<String>,
}

/// Who has a file checked out, and since when.
#[derive(Debug, Clone, Serialize)]
pub struct Checkout {
    pub user_id: i64,
    pub name: String,
    pub email: String,
    pub since: i64,
}

/// The approval state of a file in a library that requires approval.
#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    /// `pending`, `approved` or `rejected`.
    pub status: String,
    pub submitted_by: i64,
    pub submitted_at: i64,
    pub reviewed_by: Option<i64>,
    pub reviewed_at: Option<i64>,
    pub note: String,
}

/// A folder someone outside its library was given access to.
#[derive(Debug, Clone, Serialize)]
pub struct GrantedFolder {
    pub item_id: i64,
    pub drive_id: i64,
    pub drive_name: String,
    pub name: String,
    pub role: String,
    pub updated: i64,
}

pub const COLUMN_KINDS: [&str; 5] = ["text", "number", "date", "choice", "yesno"];

/// A document shared with someone:
/// `(doc_id, doc name, item id, user id, email, name, can_write)`.
pub type DocShare = (i64, String, Option<i64>, i64, String, String, bool);

/// Profile folders of a drive: item → (kind, computers with the time each
/// last reported it).
/// A computer that hasn't reported a profile folder for this long (the app
/// reports twice a day while it runs) no longer locks it.
pub const PROFILE_STALE: i64 = 30 * 86_400;

pub type ProfileFolders = std::collections::HashMap<i64, (String, Vec<(String, i64)>)>;

impl Store {
    /// `personal` or `library`, or `None` for an unknown drive.
    pub fn drive_kind(&self, drive_id: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT kind FROM drives WHERE id = ?1", [drive_id], |r| r.get(0)).optional()
    }

    pub fn drive_name(&self, drive_id: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT name FROM drives WHERE id = ?1", [drive_id], |r| r.get(0)).optional()
    }

    // ---------------------------------------------------------- permissions

    /// The nearest restricted folder at or above `item`, if any.
    pub fn restriction_of(&self, item: i64) -> Result<Option<i64>> {
        self.db_read()
            .query_row(
                "WITH RECURSIVE up(id, parent_id, depth) AS ( \
                     SELECT id, parent_id, 0 FROM drive_items WHERE id = ?1 \
                     UNION ALL SELECT d.id, d.parent_id, up.depth + 1 FROM drive_items d JOIN up ON d.id = up.parent_id WHERE up.depth < 1000) \
                 SELECT up.id FROM up JOIN drive_restricted r ON r.item_id = up.id ORDER BY up.depth LIMIT 1",
                [item],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn is_restricted(&self, item: i64) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM drive_restricted WHERE item_id = ?1", [item], |r| r.get::<_, i64>(0)).optional()?.is_some())
    }

    /// The folders of a drive that have their own permissions.
    pub fn restricted_folders(&self, drive_id: i64) -> Result<std::collections::HashSet<i64>> {
        let all = self.db_read().query_all("SELECT r.item_id FROM drive_restricted r JOIN drive_items i ON i.id = r.item_id WHERE i.drive_id = ?1", [drive_id], |r| r.get(0))?;
        Ok(all.into_iter().collect())
    }

    /// The user's effective role on `item` (or the drive root when `None`):
    /// the drive role, unless a restricted folder above decides otherwise.
    pub fn item_role(&self, user_id: i64, drive_id: i64, item: Option<i64>) -> Result<Option<Role>> {
        let drive_role = self.role_in_drive(user_id, drive_id)?;
        if drive_role.is_some_and(|r| r.can_admin()) {
            return Ok(drive_role);
        }
        let Some(item) = item else { return Ok(drive_role) };
        let Some(folder) = self.restriction_of(item)? else { return Ok(drive_role) };
        let role: Option<String> = self
            .db_read()
            .query_row("SELECT role FROM drive_item_acl WHERE item_id = ?1 AND user_id = ?2", params![folder, user_id], |r| r.get(0))
            .optional()?;
        Ok(role.map(|r| Role::parse(&r)))
    }

    /// Whether a folder has something in it that is closed to the user: a
    /// folder with its own permissions that they may not change. Deleting
    /// the folder above it, or moving it to another drive (which drops those
    /// permissions), would reach what they may not even see.
    pub fn holds_closed_folder(&self, user_id: i64, drive_id: i64, item: i64) -> Result<bool> {
        if self.role_in_drive(user_id, drive_id)?.is_some_and(|r| r.can_admin()) {
            return Ok(false);
        }
        let db = self.db_read();
        let st = db.prepare(&format!(
            "{SUBTREE} \
             SELECT a.role FROM sub JOIN drive_restricted r ON r.item_id = sub.id \
             LEFT JOIN drive_item_acl a ON a.item_id = sub.id AND a.user_id = ?2"
        ))?;
        let roles: Vec<Option<String>> = st.query_map(params![item, user_id], |r| r.get(0))?;
        Ok(roles.iter().any(|r| !r.as_deref().is_some_and(|r| Role::parse(r).can_write())))
    }

    /// Give a folder its own permissions (`on`), starting from a copy of the
    /// library's members, or make it inherit from the library again.
    pub fn set_restricted(&self, item: i64, on: bool) -> Result<()> {
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let kind: Option<String> = tx.query_opt("SELECT kind FROM drive_items WHERE id = ?1", [item], |r| r.get(0))?;
            if kind.as_deref() != Some("folder") {
                bail!("only folders can have their own permissions");
            }
            let is_on = tx.query_opt("SELECT 1 FROM drive_restricted WHERE item_id = ?1", [item], |r| r.get::<_, i64>(0))?.is_some();
            if on && !is_on {
                tx.execute("INSERT INTO drive_restricted (item_id) VALUES (?1)", [item])?;
                tx.execute(
                    "INSERT INTO drive_item_acl (item_id, user_id, role) \
                     SELECT ?1, m.user_id, m.role FROM drive_members m JOIN drive_items i ON i.drive_id = m.drive_id \
                     WHERE i.id = ?1 AND m.role <> 'owner'",
                    [item],
                )?;
            } else if !on {
                tx.execute("DELETE FROM drive_item_acl WHERE item_id = ?1", [item])?;
                tx.execute("DELETE FROM drive_restricted WHERE item_id = ?1", [item])?;
            }
            tx.commit()?;
        }
        self.item_changed(item);
        Ok(())
    }

    /// The access list of a restricted folder.
    pub fn item_acl(&self, item: i64) -> Result<Vec<Member>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT u.id, u.email, u.name, a.role FROM drive_item_acl a JOIN users u ON u.id = a.user_id \
             WHERE a.item_id = ?1 ORDER BY CASE a.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, LOWER(u.email)",
        )?;
        st.query_map([item], |r| Ok(Member { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, role: r.get(3)? }))
    }

    /// Every person on the access list of a folder in `drive_id` (live
    /// folders only), with the folder's id.
    pub fn acl_entries_in_drive(&self, drive_id: i64) -> Result<Vec<(i64, Member)>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT a.item_id, u.id, u.email, u.name, a.role FROM drive_item_acl a JOIN users u ON u.id = a.user_id \
             JOIN drive_items i ON i.id = a.item_id WHERE i.drive_id = ?1 AND i.trashed = 0 ORDER BY a.item_id, LOWER(u.email)",
        )?;
        st.query_map([drive_id], |r| Ok((r.get(0)?, Member { user_id: r.get(1)?, email: r.get(2)?, name: r.get(3)?, role: r.get(4)? })))
    }

    /// Documents `owner_id` owns that are shared with people.
    pub fn doc_shares_by_owner(&self, owner_id: i64) -> Result<Vec<DocShare>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT d.id, d.name, (SELECT i.id FROM drive_items i WHERE i.doc_id = d.id AND i.trashed = 0 LIMIT 1), u.id, u.email, u.name, s.can_write \
             FROM collab_shares s JOIN collab_docs d ON d.id = s.doc_id JOIN users u ON u.id = s.user_id WHERE d.owner_id = ?1 ORDER BY d.updated DESC, LOWER(u.email)",
        )?;
        st.query_map([owner_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get::<_, i64>(6)? != 0)))
    }

    pub fn set_item_acl(&self, item: i64, user_id: i64, role: Role) -> Result<()> {
        self.db().execute(
            "INSERT INTO drive_item_acl (item_id, user_id, role) VALUES (?1, ?2, ?3) \
             ON CONFLICT (item_id, user_id) DO UPDATE SET role = excluded.role",
            params![item, user_id, role.as_str()],
        )?;
        self.item_changed(item);
        Ok(())
    }

    pub fn remove_item_acl(&self, item: i64, user_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM drive_item_acl WHERE item_id = ?1 AND user_id = ?2", params![item, user_id])?;
        self.item_changed(item);
        Ok(())
    }

    /// Restricted folders the user was added to without being a member of the
    /// library, for "Shared with me".
    pub fn folders_granted_to(&self, user_id: i64) -> Result<Vec<GrantedFolder>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT i.id, i.drive_id, d.name, i.name, a.role, i.updated FROM drive_item_acl a \
             JOIN drive_restricted r ON r.item_id = a.item_id \
             JOIN drive_items i ON i.id = a.item_id \
             JOIN drives d ON d.id = i.drive_id \
             WHERE a.user_id = ?1 AND i.trashed = 0 \
               AND NOT EXISTS (SELECT 1 FROM drive_members m WHERE m.drive_id = i.drive_id AND m.user_id = ?1) \
             ORDER BY LOWER(i.name), i.id",
        )?;
        st.query_map([user_id], |r| {
            Ok(GrantedFolder { item_id: r.get(0)?, drive_id: r.get(1)?, drive_name: r.get(2)?, name: r.get(3)?, role: r.get(4)?, updated: r.get(5)? })
        })
    }

    // ------------------------------------------------------------ check-out

    /// Check a file out to `user_id`. Fails if someone else has it.
    pub fn check_out(&self, item: i64, user_id: i64) -> Result<()> {
        let db = self.db();
        let holder: Option<i64> = db.query_row("SELECT user_id FROM drive_checkouts WHERE item_id = ?1", [item], |r| r.get(0)).optional()?;
        match holder {
            Some(h) if h == user_id => Ok(()),
            Some(_) => bail!("checked out by someone else"),
            None => {
                db.execute("INSERT INTO drive_checkouts (item_id, user_id, since) VALUES (?1, ?2, ?3)", params![item, user_id, now()])?;
                Ok(())
            }
        }
    }

    pub fn check_in(&self, item: i64) -> Result<()> {
        self.db().execute("DELETE FROM drive_checkouts WHERE item_id = ?1", [item])?;
        Ok(())
    }

    pub fn checkout_of(&self, item: i64) -> Result<Option<Checkout>> {
        self.db_read()
            .query_row(
                "SELECT c.user_id, u.name, u.email, c.since FROM drive_checkouts c JOIN users u ON u.id = c.user_id WHERE c.item_id = ?1",
                [item],
                |r| Ok(Checkout { user_id: r.get(0)?, name: r.get(1)?, email: r.get(2)?, since: r.get(3)? }),
            )
            .optional()
    }

    /// Check-outs of the direct children of a folder (or the drive root).
    pub fn checkouts_in_folder(&self, drive_id: i64, parent: Option<i64>) -> Result<Vec<(i64, Checkout)>> {
        let db = self.db_read();
        let sql = "SELECT c.item_id, c.user_id, u.name, u.email, c.since FROM drive_checkouts c \
                   JOIN users u ON u.id = c.user_id JOIN drive_items i ON i.id = c.item_id WHERE i.drive_id = ?1 AND ";
        let row = |r: &crate::db::Row| Ok((r.get(0)?, Checkout { user_id: r.get(1)?, name: r.get(2)?, email: r.get(3)?, since: r.get(4)? }));
        match parent {
            None => db.prepare(&format!("{sql} i.parent_id IS NULL"))?.query_map([drive_id], row),
            Some(p) => db.prepare(&format!("{sql} i.parent_id = ?2"))?.query_map(params![drive_id, p], row),
        }
    }

    /// Whether `item` or anything below it is checked out by someone other than
    /// `user_id` (`None`: by anyone at all, for guests).
    pub fn locked_for(&self, item: i64, user_id: Option<i64>) -> Result<bool> {
        let found: Option<i64> = self
            .db_read()
            .query_row(
                &format!("{SUBTREE} SELECT 1 FROM drive_checkouts c JOIN sub ON c.item_id = sub.id WHERE c.user_id <> ?2 LIMIT 1"),
                params![item, user_id.unwrap_or(-1)],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    // -------------------------------------------------------------- columns

    pub fn drive_columns(&self, drive_id: i64) -> Result<Vec<Column>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, kind, choices FROM drive_columns WHERE drive_id = ?1 ORDER BY position, id")?;
        st.query_map([drive_id], |r| {
            let choices: String = r.get(3)?;
            Ok(Column { id: r.get(0)?, name: r.get(1)?, kind: r.get(2)?, choices: choices.lines().map(str::to_string).collect() })
        })
    }

    pub fn add_drive_column(&self, drive_id: i64, name: &str, kind: &str, choices: &[String]) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            bail!("invalid column name");
        }
        if !COLUMN_KINDS.contains(&kind) {
            bail!("unknown column type");
        }
        let choices: Vec<&str> = choices.iter().map(|c| c.trim()).filter(|c| !c.is_empty()).collect();
        if kind == "choice" && choices.is_empty() {
            bail!("a choice column needs choices");
        }
        let db = self.db();
        let pos: i64 = db.query_row("SELECT COALESCE(MAX(position), 0) + 1 FROM drive_columns WHERE drive_id = ?1", [drive_id], |r| r.get(0))?;
        db.query_row(
            "INSERT INTO drive_columns (drive_id, name, kind, choices, position) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![drive_id, name, kind, choices.join("\n"), pos],
            |r| r.get(0),
        )
    }

    pub fn delete_drive_column(&self, drive_id: i64, column_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM drive_columns WHERE id = ?1 AND drive_id = ?2", params![column_id, drive_id])?;
        Ok(())
    }

    /// Metadata values of the direct children of a folder: `(item, column, value)`.
    pub fn fields_in_folder(&self, drive_id: i64, parent: Option<i64>) -> Result<Vec<(i64, i64, String)>> {
        let db = self.db_read();
        let sql = "SELECT f.item_id, f.column_id, f.value FROM drive_item_fields f JOIN drive_items i ON i.id = f.item_id WHERE i.drive_id = ?1 AND ";
        let row = |r: &crate::db::Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
        match parent {
            None => db.prepare(&format!("{sql} i.parent_id IS NULL"))?.query_map([drive_id], row),
            Some(p) => db.prepare(&format!("{sql} i.parent_id = ?2"))?.query_map(params![drive_id, p], row),
        }
    }

    /// Set one metadata value on an item, checked against the column type. An
    /// empty value clears it.
    pub fn set_item_field(&self, item: i64, column_id: i64, value: &str) -> Result<()> {
        let db = self.db();
        let col: Option<(String, String)> = db
            .query_row(
                "SELECT c.kind, c.choices FROM drive_columns c JOIN drive_items i ON i.drive_id = c.drive_id WHERE c.id = ?1 AND i.id = ?2",
                params![column_id, item],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((kind, choices)) = col else { bail!("unknown column") };
        let value = value.trim();
        if value.is_empty() {
            db.execute("DELETE FROM drive_item_fields WHERE item_id = ?1 AND column_id = ?2", params![item, column_id])?;
            return Ok(());
        }
        let valid = match kind.as_str() {
            "number" => value.parse::<f64>().is_ok_and(f64::is_finite),
            "date" => valid_date(value),
            "choice" => choices.lines().any(|c| c == value),
            "yesno" => value == "1" || value == "0",
            _ => value.chars().count() <= 1000,
        };
        if !valid {
            bail!("invalid value");
        }
        db.execute(
            "INSERT INTO drive_item_fields (item_id, column_id, value) VALUES (?1, ?2, ?3) \
             ON CONFLICT (item_id, column_id) DO UPDATE SET value = excluded.value",
            params![item, column_id, value],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ approval

    /// Whether new and changed files in a library wait for an owner's approval.
    pub fn requires_approval(&self, drive_id: i64) -> Result<bool> {
        let v: Option<i64> = self.db_read().query_row("SELECT require_approval FROM drive_settings WHERE drive_id = ?1", [drive_id], |r| r.get(0)).optional()?;
        Ok(v.unwrap_or(0) != 0)
    }

    pub fn set_requires_approval(&self, drive_id: i64, on: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO drive_settings (drive_id, require_approval) VALUES (?1, ?2) \
             ON CONFLICT (drive_id) DO UPDATE SET require_approval = excluded.require_approval",
            params![drive_id, on as i64],
        )?;
        crate::drive_changes::bump(drive_id);
        Ok(())
    }

    pub fn approval_of(&self, item: i64) -> Result<Option<Approval>> {
        self.db_read()
            .query_row(
                "SELECT status, submitted_by, submitted_at, reviewed_by, reviewed_at, note FROM drive_approvals WHERE item_id = ?1",
                [item],
                |r| Ok(Approval { status: r.get(0)?, submitted_by: r.get(1)?, submitted_at: r.get(2)?, reviewed_by: r.get(3)?, reviewed_at: r.get(4)?, note: r.get(5)? }),
            )
            .optional()
    }

    /// Approval states of the direct children of a folder (or the drive root).
    pub fn approvals_in_folder(&self, drive_id: i64, parent: Option<i64>) -> Result<Vec<(i64, Approval)>> {
        let db = self.db_read();
        let sql = "SELECT a.item_id, a.status, a.submitted_by, a.submitted_at, a.reviewed_by, a.reviewed_at, a.note FROM drive_approvals a \
                   JOIN drive_items i ON i.id = a.item_id WHERE i.drive_id = ?1 AND ";
        let row = |r: &crate::db::Row| {
            Ok((r.get(0)?, Approval { status: r.get(1)?, submitted_by: r.get(2)?, submitted_at: r.get(3)?, reviewed_by: r.get(4)?, reviewed_at: r.get(5)?, note: r.get(6)? }))
        };
        match parent {
            None => db.prepare(&format!("{sql} i.parent_id IS NULL"))?.query_map([drive_id], row),
            Some(p) => db.prepare(&format!("{sql} i.parent_id = ?2"))?.query_map(params![drive_id, p], row),
        }
    }

    /// The approval state of what `by` puts into the files of a drive: it
    /// waits, except what comes from an owner. `None` where files need no
    /// approval.
    pub(crate) fn status_of_new(&self, drive_id: i64, by: Author) -> Result<Option<&'static str>> {
        if !self.requires_approval(drive_id)? {
            return Ok(None);
        }
        let owner = match by {
            Author::Account(id) => self.role_in_drive(id, drive_id)?.is_some_and(|r| r.can_admin()),
            // The owner who made the link hasn't seen it.
            Author::Guest(_) => false,
        };
        Ok(Some(if owner { "approved" } else { "pending" }))
    }

    pub(crate) fn set_status(tx: &crate::db::Tx<'_>, files: &[i64], status: &str, by: Author) -> Result<()> {
        let ts = now();
        let by = match by {
            Author::Account(id) => id,
            Author::Guest(_) => 0,
        };
        let (reviewed_by, reviewed_at) = if status == "approved" { (Some(by), Some(ts)) } else { (None, None) };
        for some in files.chunks(500) {
            let ids = crate::store::sql_list(some);
            tx.execute(
                &format!(
                    "INSERT INTO drive_approvals (item_id, status, submitted_by, submitted_at, reviewed_by, reviewed_at, note) \
                     SELECT id, ?1, ?2, ?3, ?4, ?5, '' FROM drive_items WHERE id IN ({ids}) \
                     ON CONFLICT (item_id) DO UPDATE SET status = excluded.status, submitted_by = excluded.submitted_by, submitted_at = excluded.submitted_at, \
                     reviewed_by = excluded.reviewed_by, reviewed_at = excluded.reviewed_at, note = ''"
                ),
                params![status, by, ts, reviewed_by, reviewed_at],
            )?;
        }
        Ok(())
    }

    /// An owner's decision on a waiting file.
    pub fn review_file(&self, item: i64, by: i64, approve: bool, note: &str) -> Result<()> {
        let n = self.db().execute(
            "UPDATE drive_approvals SET status = ?1, reviewed_by = ?2, reviewed_at = ?3, note = ?4 WHERE item_id = ?5",
            params![if approve { "approved" } else { "rejected" }, by, now(), note.trim(), item],
        )?;
        if n == 0 {
            bail!("nothing to approve");
        }
        self.item_changed(item);
        Ok(())
    }

    /// Whether a file is hidden from someone with read-only access because it
    /// is waiting for approval or was rejected. Files changed before approval
    /// was turned on (no record) count as approved.
    pub fn hidden_until_approved(&self, item: &crate::cloud::Item, role: Role) -> Result<bool> {
        if item.kind != "file" || role.can_write() || !self.requires_approval(item.drive_id)? {
            return Ok(false);
        }
        Ok(self.approval_of(item.id)?.is_some_and(|a| a.status != "approved"))
    }

    // ------------------------------------------------------- link passwords

    /// Protect a share link (item or library) with a password, or remove it
    /// with `None`. Stored as an Argon2 hash.
    pub fn set_link_password(&self, token: &str, password: Option<&str>) -> Result<()> {
        match password.filter(|p| !p.is_empty()) {
            Some(p) => {
                let hash = crate::auth::hash_password(p)?;
                self.db().execute(
                    "INSERT INTO link_passwords (token, hash) VALUES (?1, ?2) ON CONFLICT (token) DO UPDATE SET hash = excluded.hash",
                    params![token, hash],
                )?;
            }
            None => {
                self.db().execute("DELETE FROM link_passwords WHERE token = ?1", [token])?;
            }
        }
        Ok(())
    }

    pub fn link_password_hash(&self, token: &str) -> Result<Option<String>> {
        self.db_read().query_row("SELECT hash FROM link_passwords WHERE token = ?1", [token], |r| r.get(0)).optional()
    }

    // --------------------------------------------------------- link options

    /// Store a share link's options (item or library link). The download
    /// count is kept.
    pub fn set_link_options(&self, token: &str, o: &LinkOptions) -> Result<()> {
        self.db().execute(
            "INSERT INTO link_options (token, upload_only, hide_download, label, note) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (token) DO UPDATE SET upload_only = excluded.upload_only, hide_download = excluded.hide_download, label = excluded.label, note = excluded.note",
            params![token, o.upload_only as i64, o.hide_download as i64, o.label.as_str(), o.note.as_str()],
        )?;
        Ok(())
    }

    /// A share link's options; links made before options existed have the
    /// defaults.
    pub fn link_options(&self, token: &str) -> Result<LinkOptions> {
        Ok(self
            .db_read()
            .query_row("SELECT upload_only, hide_download, label, note, downloads FROM link_options WHERE token = ?1", [token], |r| {
                Ok(LinkOptions { upload_only: r.get::<_, i64>(0)? != 0, hide_download: r.get::<_, i64>(1)? != 0, label: r.get(2)?, note: r.get(3)?, downloads: r.get(4)? })
            })
            .optional()?
            .unwrap_or_default())
    }

    /// Count one download through a share link.
    pub fn count_link_download(&self, token: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO link_options (token, downloads) VALUES (?1, 1) ON CONFLICT (token) DO UPDATE SET downloads = link_options.downloads + 1",
            [token],
        )?;
        Ok(())
    }

    /// Drop what is kept beside a revoked link: its password and options.
    pub fn forget_link(&self, token: &str) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM link_passwords WHERE token = ?1", [token])?;
        db.execute("DELETE FROM link_options WHERE token = ?1", [token])?;
        Ok(())
    }

    // ------------------------------------------------------------ favorites

    pub fn set_favorite(&self, user_id: i64, item: i64, on: bool) -> Result<()> {
        if on {
            self.db().execute(
                "INSERT INTO drive_favorites (user_id, item_id, created) VALUES (?1, ?2, ?3) ON CONFLICT (user_id, item_id) DO NOTHING",
                params![user_id, item, now()],
            )?;
        } else {
            self.db().execute("DELETE FROM drive_favorites WHERE user_id = ?1 AND item_id = ?2", params![user_id, item])?;
        }
        Ok(())
    }

    /// The user's favorite items (live ones), most recently added first.
    pub fn favorites(&self, user_id: i64) -> Result<Vec<crate::cloud::Item>> {
        self.db_read().query_all(
            &format!(
                "SELECT {} FROM drive_favorites f JOIN drive_items i ON i.id = f.item_id WHERE f.user_id = ?1 AND i.trashed = 0 ORDER BY f.created DESC, i.id DESC",
                crate::cloud::ITEM_COLUMNS.split(", ").map(|c| format!("i.{c}")).collect::<Vec<_>>().join(", ")
            ),
            [user_id],
            crate::cloud::item_from_row,
        )
    }

    pub fn favorite_ids(&self, user_id: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id FROM drive_favorites WHERE user_id = ?1")?;
        st.query_map([user_id], |r| r.get(0))
    }

    // ------------------------------------------------------ profile folders

    /// Marks (or unmarks) a folder as the backup of a profile folder of a
    /// computer ("Back up important folders" of Ondura Drive).
    pub fn set_profile_folder(&self, item: i64, device: &str, kind: &str, on: bool) -> Result<()> {
        if on {
            self.db().execute(
                "INSERT INTO drive_profile_folders (item_id, device, kind, updated) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (item_id, device) DO UPDATE SET kind = excluded.kind, updated = excluded.updated",
                params![item, device, kind, now()],
            )?;
        } else {
            self.db().execute("DELETE FROM drive_profile_folders WHERE item_id = ?1 AND device = ?2", params![item, device])?;
        }
        Ok(())
    }

    /// The profile folders of a drive: item → (kind, computers with the time
    /// each last reported it).
    pub fn profile_folders(&self, drive_id: i64) -> Result<ProfileFolders> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT p.item_id, p.kind, p.device, p.updated FROM drive_profile_folders p JOIN drive_items i ON i.id = p.item_id \
             WHERE i.drive_id = ?1 AND i.trashed = 0 AND p.updated > ?2 ORDER BY p.updated DESC",
        )?;
        let rows: Vec<(i64, String, String, i64)> = st.query_map(params![drive_id, now() - PROFILE_STALE], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        let mut out = ProfileFolders::new();
        for (item, kind, device, updated) in rows {
            out.entry(item).or_insert_with(|| (kind, Vec::new())).1.push((device, updated));
        }
        Ok(out)
    }

    /// Whether a computer backs up a profile folder into this folder.
    pub fn is_profile_folder(&self, item: i64) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM drive_profile_folders WHERE item_id = ?1 AND updated > ?2 LIMIT 1", params![item, now() - PROFILE_STALE], |r| r.get::<_, i64>(0)).optional()?.is_some())
    }

    // -------------------------------------------------------- library links

    /// A share link for a whole library: anyone with it can browse (and, for
    /// an edit link, upload to) the library, except restricted folders.
    pub fn create_library_link(&self, drive_id: i64, can_write: bool, expires: Option<i64>, by: i64) -> Result<String> {
        let mut bytes = [0u8; 24];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        self.db().execute(
            "INSERT INTO library_links (token, drive_id, can_write, created, created_by, expires) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![&token, drive_id, can_write as i64, now(), by, expires],
        )?;
        Ok(token)
    }

    /// Resolve a library link: `(drive, library name, can_write, created_by)`,
    /// unless it has expired.
    pub fn library_by_link(&self, token: &str) -> Result<Option<(i64, String, bool, i64)>> {
        let row: Option<(i64, String, bool, i64, Option<i64>)> = self
            .db_read()
            .query_row(
                "SELECT l.drive_id, d.name, l.can_write, l.created_by, l.expires FROM library_links l JOIN drives d ON d.id = l.drive_id WHERE l.token = ?1",
                [token],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        Ok(row.filter(|r| !r.4.is_some_and(|e| e <= now())).map(|(d, n, w, by, _)| (d, n, w, by)))
    }

    /// The library a link belongs to, regardless of expiry.
    pub fn library_link_drive(&self, token: &str) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT drive_id FROM library_links WHERE token = ?1", [token], |r| r.get(0)).optional()
    }

    pub fn library_links(&self, drive_id: i64) -> Result<Vec<ItemLink>> {
        let db = self.db_read();
        let st = db.prepare("SELECT token, can_write, created, expires FROM library_links WHERE drive_id = ?1 ORDER BY created")?;
        st.query_map([drive_id], |r| Ok(ItemLink { token: r.get(0)?, can_write: r.get::<_, i64>(1)? != 0, created: r.get(2)?, expires: r.get(3)? }))
    }

    pub fn set_library_link(&self, token: &str, can_write: bool, expires: Option<i64>) -> Result<()> {
        self.db().execute("UPDATE library_links SET can_write = ?1, expires = ?2 WHERE token = ?3", params![can_write as i64, expires, token])?;
        Ok(())
    }

    pub fn revoke_library_link(&self, token: &str) -> Result<()> {
        self.db().execute("DELETE FROM library_links WHERE token = ?1", [token])?;
        Ok(())
    }
}

/// The options of a share link beyond its permission and expiry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkOptions {
    /// A file drop: guests can only upload into the folder and see nothing
    /// in it.
    pub upload_only: bool,
    /// Guests can view files in the browser but get no download button.
    pub hide_download: bool,
    /// A name for the link, shown to the people managing it.
    pub label: String,
    /// A note shown to guests on the link's page.
    pub note: String,
    /// How often a file was downloaded through the link.
    pub downloads: i64,
}

/// `YYYY-MM-DD` with a plausible month and day.
fn valid_date(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    if p.len() != 3 || p[0].len() != 4 || p[1].len() != 2 || p[2].len() != 2 {
        return false;
    }
    let (Ok(_), Ok(m), Ok(d)) = (p[0].parse::<u32>(), p[1].parse::<u32>(), p[2].parse::<u32>()) else { return false };
    (1..=12).contains(&m) && (1..=31).contains(&d)
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
