//! Shared notebooks: notebooks several people write in together. A notebook
//! is either shared by its owner with chosen people (viewers or editors) or
//! belongs to a site, whose members get their site role. Each page is a
//! collaborative document, so pages are edited together in real time with
//! the document editor (presence, comments, history).
//!
//! Personal notes stay in the mailbox's Notes folder; [`Store::notes_to_notebook`]
//! moves a personal notebook into a shared one.

use anyhow::{bail, Result};
use serde::Serialize;

use crate::cloud::Role;
use crate::collab::docstore::{change_doc, new_doc};
use crate::db::{params, OptionalExtension, Tx};
use crate::store::{now, Store};

/// Most pages per notebook, members per notebook and notebooks per person.
pub const MAX_PAGES: i64 = 2000;
pub const MAX_MEMBERS: i64 = 200;
pub const MAX_NOTEBOOKS: i64 = 200;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notebook {
    pub id: i64,
    pub name: String,
    pub owner_id: i64,
    /// The site it belongs to, or 0 for a notebook shared with people.
    pub site_id: i64,
    pub created: i64,
    pub created_by: i64,
}

/// A notebook as one person sees it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookEntry {
    #[serde(flatten)]
    pub notebook: Notebook,
    pub role: &'static str,
    /// May rename and delete it, and (for shared ones) manage members.
    pub can_manage: bool,
    pub owner_name: String,
    pub site_name: String,
    pub pages: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookPage {
    pub id: i64,
    pub notebook_id: i64,
    pub section: String,
    pub title: String,
    pub doc_id: i64,
    pub pinned: bool,
    /// The start of the text, for the page list and search.
    pub excerpt: String,
    pub created: i64,
    pub created_by: String,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookMember {
    pub user_id: i64,
    pub email: String,
    pub name: String,
    pub role: &'static str,
}

const NB_COLS: &str = "id, name, owner_id, site_id, created, created_by";

fn nb_row(r: &crate::db::Row) -> Result<Notebook> {
    Ok(Notebook { id: r.get(0)?, name: r.get(1)?, owner_id: r.get(2)?, site_id: r.get(3)?, created: r.get(4)?, created_by: r.get(5)? })
}

fn clean_name(name: &str, what: &str) -> Result<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(100).collect();
    if name.is_empty() {
        bail!("The {what} needs a name.");
    }
    Ok(name)
}

fn manages(user_id: i64, nb: &Notebook, role: Option<Role>) -> bool {
    if nb.site_id > 0 { role == Some(Role::Owner) || (nb.created_by == user_id && role.is_some_and(|r| r.can_write())) } else { nb.owner_id == user_id }
}

fn clean_section(s: &str) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(80).collect()
}

/// The plain start of a Markdown text.
fn excerpt_of(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(200).collect()
}

/// A page as lists show it, with the beginning of its text only: a notebook
/// can have thousands of long pages.
const PAGE: &str = "SELECT p.id, p.notebook_id, p.section, d.name, p.doc_id, p.pinned, substr(d.content, 1, 4000), p.created, COALESCE(NULLIF(u.name, ''), u.email, ''), d.updated \
     FROM notebook_pages p JOIN collab_docs d ON d.id = p.doc_id LEFT JOIN users u ON u.id = p.created_by";

fn page_row(r: &crate::db::Row) -> Result<NotebookPage> {
    Ok(NotebookPage {
        id: r.get(0)?,
        notebook_id: r.get(1)?,
        section: r.get(2)?,
        title: r.get(3)?,
        doc_id: r.get(4)?,
        pinned: r.get::<_, i64>(5)? != 0,
        excerpt: excerpt_of(&r.get::<_, String>(6)?),
        created: r.get(7)?,
        created_by: r.get(8)?,
        updated: r.get(9)?,
    })
}

/// Whether one more page fits into a notebook.
fn check_room(tx: &Tx, notebook_id: i64) -> Result<()> {
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM notebook_pages WHERE notebook_id = ?1", [notebook_id], |r| r.get(0))?;
    if n >= MAX_PAGES {
        bail!("This notebook has too many pages.");
    }
    Ok(())
}

impl Store {
    pub fn notebook(&self, id: i64) -> Result<Option<Notebook>> {
        self.db_read().query_row(&format!("SELECT {NB_COLS} FROM notebooks WHERE id = ?1"), [id], nb_row).optional()
    }

    /// A person's role in a notebook: the owner, a member, or the site role.
    pub fn notebook_role(&self, user_id: i64, nb: &Notebook) -> Result<Option<Role>> {
        if nb.site_id > 0 {
            return self.site_role(nb.site_id, user_id);
        }
        if nb.owner_id == user_id {
            return Ok(Some(Role::Owner));
        }
        let role: Option<String> = self.db_read().query_row("SELECT role FROM notebook_members WHERE notebook_id = ?1 AND user_id = ?2", params![nb.id, user_id], |r| r.get(0)).optional()?;
        Ok(role.map(|r| if r == "viewer" { Role::Viewer } else { Role::Editor }))
    }

    /// Whether someone may rename or delete a notebook (and manage its
    /// members): the owner of a shared one; for a site, its owners and the
    /// person who made it while they can still write there.
    pub fn notebook_can_manage(&self, user_id: i64, nb: &Notebook) -> Result<bool> {
        Ok(manages(user_id, nb, self.notebook_role(user_id, nb)?))
    }

    /// Create a notebook, shared (site 0) or for a site.
    pub fn create_notebook(&self, owner_id: i64, name: &str, site_id: i64) -> Result<i64> {
        let name = clean_name(name, "notebook")?;
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM notebooks WHERE owner_id = ?1", [owner_id], |r| r.get(0))?;
        if n >= MAX_NOTEBOOKS {
            bail!("You have too many notebooks.");
        }
        db.query_row(
            "INSERT INTO notebooks (name, owner_id, site_id, created, created_by) VALUES (?1, ?2, ?3, ?4, ?2) RETURNING id",
            params![&name, owner_id, site_id, now()],
            |r| r.get(0),
        )
    }

    pub fn rename_notebook(&self, id: i64, name: &str) -> Result<()> {
        let name = clean_name(name, "notebook")?;
        self.db().execute("UPDATE notebooks SET name = ?2 WHERE id = ?1", params![id, &name])?;
        Ok(())
    }

    /// Delete a notebook with its pages.
    pub fn delete_notebook(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM collab_docs WHERE id IN (SELECT doc_id FROM notebook_pages WHERE notebook_id = ?1)", [id])?;
        tx.execute("DELETE FROM notebook_pages WHERE notebook_id = ?1", [id])?;
        tx.execute("DELETE FROM notebook_members WHERE notebook_id = ?1", [id])?;
        tx.execute("DELETE FROM page_templates WHERE notebook_id = ?1", [id])?;
        tx.execute("DELETE FROM notebooks WHERE id = ?1", [id])?;
        tx.commit()
    }

    pub fn site_notebook_ids(&self, site_id: i64) -> Result<Vec<i64>> {
        self.db_read().prepare("SELECT id FROM notebooks WHERE site_id = ?1")?.query_map([site_id], |r| r.get(0))
    }

    /// Remove the notebooks of a site (when the site goes).
    pub fn delete_site_notebooks(&self, site_id: i64) -> Result<()> {
        for id in self.site_notebook_ids(site_id)? {
            self.delete_notebook(id)?;
        }
        Ok(())
    }

    /// The notebooks someone can open: their own, those shared with them and
    /// those of their sites.
    pub fn notebooks_for(&self, user_id: i64) -> Result<Vec<NotebookEntry>> {
        let mut out = self.notebook_entries(user_id, None)?;
        out.sort_by_cached_key(|e| (e.notebook.site_id > 0, e.site_name.to_lowercase(), e.notebook.name.to_lowercase()));
        Ok(out)
    }

    /// One notebook as someone who can open it sees it.
    pub fn notebook_for(&self, user_id: i64, id: i64) -> Result<Option<NotebookEntry>> {
        Ok(self.notebook_entries(user_id, Some(id))?.pop())
    }

    fn notebook_entries(&self, user_id: i64, only: Option<i64>) -> Result<Vec<NotebookEntry>> {
        // (The roles are those of [`Store::notebook_role`].)
        let list = self.db_read().query_all(
            "SELECT n.id, n.name, n.owner_id, n.site_id, n.created, n.created_by, \
                CASE WHEN n.site_id > 0 THEN sm.role WHEN n.owner_id = ?1 THEN 'owner' WHEN nm.role = 'viewer' THEN 'viewer' ELSE 'editor' END, \
                COALESCE(NULLIF(u.name, ''), u.email, ''), COALESCE(s.name, ''), \
                (SELECT COUNT(*) FROM notebook_pages p WHERE p.notebook_id = n.id), \
                (SELECT CAST(COALESCE(MAX(d.updated), 0) AS BIGINT) FROM notebook_pages p JOIN collab_docs d ON d.id = p.doc_id WHERE p.notebook_id = n.id) \
             FROM notebooks n LEFT JOIN users u ON u.id = n.owner_id LEFT JOIN sites s ON s.id = n.site_id \
                LEFT JOIN site_members sm ON sm.site_id = n.site_id AND sm.user_id = ?1 LEFT JOIN notebook_members nm ON nm.notebook_id = n.id AND nm.user_id = ?1 \
             WHERE (n.owner_id = ?1 AND n.site_id = 0 OR n.id IN (SELECT notebook_id FROM notebook_members WHERE user_id = ?1) \
                OR n.site_id IN (SELECT site_id FROM site_members WHERE user_id = ?1)) AND (?2 = 0 OR n.id = ?2)",
            params![user_id, only.unwrap_or(0)],
            |r| Ok((nb_row(r)?, r.get::<_, Option<String>>(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get::<_, i64>(10)?)),
        )?;
        let entry = |(nb, role, owner_name, site_name, pages, updated): (Notebook, Option<String>, String, String, i64, i64)| {
            let role = Role::parse(&role?);
            Some(NotebookEntry { role: role.as_str(), can_manage: manages(user_id, &nb, Some(role)), owner_name, site_name, pages, updated: updated.max(nb.created), notebook: nb })
        };
        Ok(list.into_iter().filter_map(entry).collect())
    }

    /// Before an account goes: its site notebooks pass to another owner of
    /// the site (or another member), so they stay with the site. Its own
    /// shared notebooks go with it.
    pub fn hand_over_notebooks(&self, user_id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let books: Vec<(i64, i64)> = tx.query_all("SELECT id, site_id FROM notebooks WHERE owner_id = ?1 AND site_id > 0", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for (id, site) in books {
            let heir: Option<i64> = tx
                .query_row(
                    "SELECT user_id FROM site_members WHERE site_id = ?1 AND user_id <> ?2 ORDER BY CASE role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, user_id LIMIT 1",
                    params![site, user_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(heir) = heir else { continue };
            tx.execute("UPDATE notebooks SET owner_id = ?2 WHERE id = ?1", params![id, heir])?;
            tx.execute("UPDATE collab_docs SET owner_id = ?2 WHERE id IN (SELECT doc_id FROM notebook_pages WHERE notebook_id = ?1)", params![id, heir])?;
        }
        tx.commit()
    }

    // -------------------------------------------------------------- members

    pub fn notebook_members(&self, id: i64) -> Result<Vec<NotebookMember>> {
        let db = self.db_read();
        let st = db.prepare("SELECT m.user_id, u.email, u.name, m.role FROM notebook_members m JOIN users u ON u.id = m.user_id WHERE m.notebook_id = ?1 ORDER BY LOWER(u.email)")?;
        st.query_map([id], |r| Ok(NotebookMember { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, role: if r.get::<_, String>(3)? == "viewer" { "viewer" } else { "editor" } }))
    }

    pub fn set_notebook_member(&self, id: i64, user_id: i64, can_write: bool) -> Result<()> {
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM notebook_members WHERE notebook_id = ?1", [id], |r| r.get(0))?;
        let exists: Option<i64> = db.query_row("SELECT user_id FROM notebook_members WHERE notebook_id = ?1 AND user_id = ?2", params![id, user_id], |r| r.get(0)).optional()?;
        if exists.is_none() && n >= MAX_MEMBERS {
            bail!("This notebook is shared with too many people.");
        }
        db.execute(
            "INSERT INTO notebook_members (notebook_id, user_id, role) VALUES (?1, ?2, ?3) ON CONFLICT (notebook_id, user_id) DO UPDATE SET role = excluded.role",
            params![id, user_id, if can_write { "editor" } else { "viewer" }],
        )?;
        Ok(())
    }

    pub fn remove_notebook_member(&self, id: i64, user_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM notebook_members WHERE notebook_id = ?1 AND user_id = ?2", params![id, user_id])?;
        Ok(())
    }

    // ---------------------------------------------------------------- pages

    /// A notebook's pages: by section, pinned first, newest change first.
    pub fn notebook_pages(&self, id: i64) -> Result<Vec<NotebookPage>> {
        self.db_read().query_all(&format!("{PAGE} WHERE p.notebook_id = ?1 ORDER BY LOWER(p.section), p.pinned DESC, d.updated DESC, p.id DESC"), [id], page_row)
    }

    pub fn notebook_page(&self, id: i64) -> Result<Option<NotebookPage>> {
        self.db_read().query_opt(&format!("{PAGE} WHERE p.id = ?1"), [id], page_row)
    }

    /// The notebook a page document belongs to.
    pub fn notebook_for_doc(&self, doc_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT notebook_id FROM notebook_pages WHERE doc_id = ?1", [doc_id], |r| r.get(0)).optional()
    }

    /// Add a page; `body` becomes the document's first text.
    pub fn add_notebook_page(&self, notebook_id: i64, section: &str, title: &str, body: &str, by: i64) -> Result<NotebookPage> {
        let title = clean_name(title, "page").unwrap_or_else(|_| "Untitled".into());
        let mut db = self.db();
        let tx = db.transaction()?;
        check_room(&tx, notebook_id)?;
        // The document belongs to the notebook's owner, so it lives as long as
        // the notebook; edits are recorded under the person writing.
        let Some(owner) = tx.query_opt("SELECT owner_id FROM notebooks WHERE id = ?1", [notebook_id], |r| r.get(0))? else { bail!("The notebook no longer exists.") };
        let doc = new_doc(&tx, owner, &title)?;
        if !body.is_empty() {
            change_doc(&tx, doc, by, 0, &serde_json::json!([body]))?;
        }
        let id: i64 = tx.query_row(
            "INSERT INTO notebook_pages (notebook_id, section, doc_id, pinned, created, created_by) VALUES (?1, ?2, ?3, 0, ?4, ?5) RETURNING id",
            params![notebook_id, clean_section(section), doc, now(), by],
            |r| r.get(0),
        )?;
        tx.commit()?;
        drop(db);
        self.notebook_page(id)?.ok_or_else(|| anyhow::anyhow!("page missing"))
    }

    /// Change a page's title, section, pin or notebook (a notebook the caller
    /// checked).
    pub fn update_notebook_page(&self, id: i64, title: Option<&str>, section: Option<&str>, pinned: Option<bool>, notebook: Option<i64>) -> Result<()> {
        let title = title.map(|t| clean_name(t, "page")).transpose()?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let page: Option<(i64, i64)> = tx.query_opt("SELECT doc_id, notebook_id FROM notebook_pages WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let Some((doc, from)) = page else { bail!("no such page") };
        if let Some(t) = title {
            tx.execute("UPDATE collab_docs SET name = ?2 WHERE id = ?1", params![doc, &t])?;
        }
        if let Some(s) = section {
            tx.execute("UPDATE notebook_pages SET section = ?2 WHERE id = ?1", params![id, clean_section(s)])?;
        }
        if let Some(p) = pinned {
            tx.execute("UPDATE notebook_pages SET pinned = ?2 WHERE id = ?1", params![id, p as i64])?;
        }
        if let Some(n) = notebook.filter(|n| *n != from) {
            check_room(&tx, n)?;
            tx.execute("UPDATE notebook_pages SET notebook_id = ?2 WHERE id = ?1", params![id, n])?;
            tx.execute("UPDATE collab_docs SET owner_id = (SELECT owner_id FROM notebooks WHERE id = ?2) WHERE id = ?1", params![doc, n])?;
        }
        tx.commit()
    }

    /// Rename a section: every page in it moves to the new name.
    pub fn rename_notebook_section(&self, notebook_id: i64, from: &str, to: &str) -> Result<u64> {
        self.db().execute("UPDATE notebook_pages SET section = ?3 WHERE notebook_id = ?1 AND section = ?2", params![notebook_id, from, clean_section(to)])
    }

    pub fn delete_notebook_page(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM collab_docs WHERE id = (SELECT doc_id FROM notebook_pages WHERE id = ?1)", [id])?;
        tx.execute("DELETE FROM notebook_pages WHERE id = ?1", [id])?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_notebooks() {
        let (s, owner) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap().id;
        let ben = s.create_user("ben@example.com", "Ben", "pw-pw-pw-2", "user").unwrap().id;
        let nb = s.create_notebook(owner.id, "  Projekt X ", 0).unwrap();
        let book = s.notebook(nb).unwrap().unwrap();
        assert_eq!(book.name, "Projekt X");
        assert_eq!(s.notebook_role(owner.id, &book).unwrap(), Some(Role::Owner));
        assert_eq!(s.notebook_role(anna, &book).unwrap(), None);
        s.set_notebook_member(nb, anna, true).unwrap();
        s.set_notebook_member(nb, ben, false).unwrap();
        assert_eq!(s.notebook_role(anna, &book).unwrap(), Some(Role::Editor));
        assert_eq!(s.notebook_role(ben, &book).unwrap(), Some(Role::Viewer));
        assert!(s.notebook_can_manage(owner.id, &book).unwrap() && !s.notebook_can_manage(anna, &book).unwrap());
        assert_eq!(s.notebook_members(nb).unwrap().len(), 2);

        let p = s.add_notebook_page(nb, "Planung", "Kickoff", "# Agenda\n\n- Ziele", anna).unwrap();
        assert_eq!((p.title.as_str(), p.section.as_str(), p.excerpt.as_str()), ("Kickoff", "Planung", "# Agenda - Ziele"));
        // The page is a document the members can open.
        assert_eq!(s.notebook_for_doc(p.doc_id).unwrap(), Some(nb));
        assert!(s.doc_access(ben, p.doc_id).unwrap().is_some_and(|a| a.read && !a.write));
        assert!(s.doc_access(anna, p.doc_id).unwrap().is_some_and(|a| a.write));
        let stranger = s.create_user("x@example.com", "X", "pw-pw-pw-3", "user").unwrap().id;
        assert!(s.doc_access(stranger, p.doc_id).unwrap().is_none());

        s.add_notebook_page(nb, "Planung", "Budget", "", owner.id).unwrap();
        let q = s.add_notebook_page(nb, "", "Ideen", "", owner.id).unwrap();
        s.update_notebook_page(q.id, Some("Ideen & Notizen"), Some("Sammlung"), Some(true), None).unwrap();
        let q = s.notebook_page(q.id).unwrap().unwrap();
        assert_eq!((q.title.as_str(), q.section.as_str(), q.pinned), ("Ideen & Notizen", "Sammlung", true));
        assert_eq!(s.rename_notebook_section(nb, "Planung", "Plan").unwrap(), 2);
        let pages = s.notebook_pages(nb).unwrap();
        assert_eq!(pages.iter().map(|p| p.section.as_str()).collect::<Vec<_>>(), ["Plan", "Plan", "Sammlung"]);

        let list = s.notebooks_for(anna).unwrap();
        assert_eq!((list.len(), list[0].role, list[0].pages, list[0].can_manage), (1, "editor", 3, false));
        assert!(s.notebooks_for(stranger).unwrap().is_empty());

        // Removing a member closes the pages to them.
        s.remove_notebook_member(nb, ben).unwrap();
        assert!(s.doc_access(ben, p.doc_id).unwrap().is_none());

        s.delete_notebook_page(q.id).unwrap();
        assert_eq!(s.notebook_pages(nb).unwrap().len(), 2);
        s.delete_notebook(nb).unwrap();
        assert!(s.doc(p.doc_id).unwrap().is_none());
        assert!(s.notebooks_for(anna).unwrap().is_empty());
    }

    #[test]
    fn a_full_notebook_takes_no_more_pages() {
        let (s, owner) = crate::store::test_store();
        let (from, full) = (s.create_notebook(owner.id, "Klein", 0).unwrap(), s.create_notebook(owner.id, "Voll", 0).unwrap());
        let page = s.add_notebook_page(from, "", "Idee", "Text", owner.id).unwrap();
        let fill = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?4) SELECT ?1, '', ?2, 0, 1, ?3 FROM n";
        s.db()
            .execute(&format!("INSERT INTO notebook_pages (notebook_id, section, doc_id, pinned, created, created_by) {fill}"), params![full, page.doc_id, owner.id, MAX_PAGES])
            .unwrap();
        assert!(s.add_notebook_page(full, "", "Neu", "", owner.id).is_err());
        assert!(s.update_notebook_page(page.id, Some("Verschoben"), None, None, Some(full)).is_err());
        // Nothing of it was done.
        let p = s.notebook_page(page.id).unwrap().unwrap();
        assert_eq!((p.notebook_id, p.title.as_str()), (from, "Idee"));
    }

    #[test]
    fn site_notebooks_follow_the_site() {
        let (s, owner) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap().id;
        let site = s.create_site(owner.id, "Team", "").unwrap();
        s.set_site_member(site, anna, Role::Editor).unwrap();
        let nb = s.create_notebook(anna, "Teamnotizen", site).unwrap();
        let book = s.notebook(nb).unwrap().unwrap();
        // Site members get their site role; the creator and site owners manage it.
        assert_eq!(s.notebook_role(anna, &book).unwrap(), Some(Role::Editor));
        assert!(s.notebook_can_manage(anna, &book).unwrap() && s.notebook_can_manage(owner.id, &book).unwrap());
        let p = s.add_notebook_page(nb, "", "Protokoll", "Hallo", anna).unwrap();
        assert!(s.doc_access(owner.id, p.doc_id).unwrap().is_some_and(|a| a.write));
        let list = s.notebooks_for(owner.id).unwrap();
        assert_eq!((list[0].site_name.as_str(), list[0].role), ("Team", "owner"));
        s.set_site_member(site, anna, Role::Viewer).unwrap();
        assert!(!s.notebook_can_manage(anna, &s.notebook(nb).unwrap().unwrap()).unwrap());
        // Writing a page gives no rights of its own: as a viewer Anna only reads it.
        assert!(s.doc_access(anna, p.doc_id).unwrap().is_some_and(|a| a.read && !a.write));
        // When Anna's account goes, the notebook stays with the site.
        s.delete_user(anna).unwrap();
        assert_eq!(s.notebook(nb).unwrap().unwrap().owner_id, owner.id);
        assert_eq!(s.doc(p.doc_id).unwrap().unwrap().content, "Hallo");
        s.delete_site(site).unwrap();
        assert!(s.notebook(nb).unwrap().is_none() && s.doc(p.doc_id).unwrap().is_none());
    }
}
