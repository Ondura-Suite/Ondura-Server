//! Shared notebooks in mail apps (ActiveSync, EWS): each notebook someone
//! can open appears in their mailbox as a notes folder under *Notes*, with
//! one note per page (title, text, section). The folder and its notes are
//! kept in step with the notebook both ways (see [`crate::copies`]):
//!
//! - pages that changed in Ondura (or were added, renamed, moved, deleted)
//!   update the notes;
//! - notes changed, added or deleted in a mail app change the pages, for
//!   people who may edit the notebook. For viewers the notes are put back,
//!   and a new one goes to their own notes, as does one the notebook has no
//!   room for.
//!
//! The web app keeps these folders out of its own notes, where the notebooks
//! show themselves.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;

use crate::copies::{Copy, Kind, Shown, allowed, folder_for, remove_folder};
use crate::db::params;
use crate::model::{FolderClass, ItemKind, Note};
use crate::store::{Item, Store, User};

/// The pages of a notebook as notes.
struct Pages<'a> {
    store: &'a Store,
    user: &'a User,
    notebook: i64,
    /// The folder of the person's own notes.
    own: i64,
    can_write: bool,
}

impl Shown for Pages<'_> {
    const KIND: Kind = Kind { items: "notebook_mirror_items", of: "page_id", unused: "doc_rev", item: ItemKind::Note, class: FolderClass::Notes, writer: "notebook" };

    fn there(&self) -> Result<BTreeMap<i64, String>> {
        // (Comments are added, deleted and resolved, never changed.)
        let pages = self.store.db_read().query_all(
            "SELECT p.id, p.section, d.name, p.pinned, d.revision, COUNT(c.id), CAST(COALESCE(SUM(c.id), 0) AS BIGINT), COALESCE(MAX(c.id), 0) \
             FROM notebook_pages p JOIN collab_docs d ON d.id = p.doc_id LEFT JOIN collab_comments c ON c.doc_id = d.id AND c.resolved = 0 \
             WHERE p.notebook_id = ?1 GROUP BY p.id, p.section, d.name, p.pinned, d.id, d.revision",
            [self.notebook],
            |r| {
                let number = |i: usize| r.get::<_, i64>(i);
                let text = (r.get::<_, String>(1)?, r.get::<_, String>(2)?);
                Ok((number(0)?, (text, [number(3)?, number(4)?, number(5)?, number(6)?, number(7)?])))
            },
        )?;
        let host = crate::model::public_host();
        Ok(pages.into_iter().map(|(id, shows)| (id, crate::caldav::digest_hex(serde_json::json!([host, shows]).to_string().as_bytes()))).collect())
    }

    fn copy(&self, id: i64) -> Result<Option<Copy>> {
        let Some(p) = self.store.notebook_page(id)? else { return Ok(None) };
        let Some(doc) = self.store.doc(p.doc_id)? else { return Ok(None) };
        let comments = self.store.doc_comments(p.doc_id)?;
        let note = Note { subject: p.title, body: to_app_text(&doc.content, &comments), section: p.section, pinned: p.pinned, ..Default::default() };
        Ok(Some(Copy { data: serde_json::to_string(&note)?, uid: None }))
    }

    async fn deleted(&self, id: i64) -> Result<()> {
        if self.can_write {
            self.store.delete_notebook_page(id)?;
        }
        Ok(())
    }

    async fn changed(&self, id: i64, item: &Item) -> Result<()> {
        let Some(n) = item.note().filter(|_| self.can_write) else { return Ok(()) };
        let Some(p) = self.store.notebook_page(id)? else { return Ok(()) };
        let (title, section) = (n.subject.trim(), n.section.trim());
        let title = Some(title).filter(|t| !t.is_empty() && *t != p.title);
        allowed(self.store.update_notebook_page(id, title, Some(section).filter(|s| *s != p.section), None, None))?;
        let by = if self.user.name.is_empty() { "Mail app" } else { &self.user.name };
        if allowed(crate::collab::server::replace_text(self.store, p.doc_id, self.user.id, by, &from_app_text(&n.body)))?.is_none() {
            // Too long for a page: what they wrote stays with them.
            self.store.insert_pim(self.user.id, self.own, ItemKind::Note, &serde_json::to_string(&n)?, None, Self::KIND.writer)?;
        }
        Ok(())
    }

    async fn added(&self, item: &Item) -> Result<Option<i64>> {
        let Some(n) = item.note().filter(|_| self.can_write) else { return Ok(None) };
        Ok(allowed(self.store.add_notebook_page(self.notebook, &n.section, &n.subject, &from_app_text(&n.body), self.user.id))?.map(|p| p.id))
    }
}

impl Store {
    /// The folders of a person's notebook copies.
    pub fn notebook_mirror_folders(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().query_all("SELECT notebook_id, folder_id FROM notebook_mirror_folders WHERE user_id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Brings someone's notebook copies in line with their notebooks.
    pub async fn mirror_notebooks(&self, user: &User) -> Result<()> {
        let kind = &Pages::KIND;
        let Some(notes) = self.folder_by_role(user.id, "notes")? else { return Ok(()) };
        let entries = self.notebooks_for(user.id)?;
        let mapped: HashMap<i64, i64> = self.notebook_mirror_folders(user.id)?.into_iter().collect();
        let open: HashSet<i64> = entries.iter().map(|e| e.notebook.id).collect();
        // Notebooks the person can no longer open.
        for (notebook, folder) in mapped.iter().filter(|(n, _)| !open.contains(n)) {
            remove_folder(self, user.id, *folder, kind)?;
            let mut db = self.db();
            let tx = db.transaction()?;
            tx.execute("DELETE FROM notebook_mirror_items WHERE folder_id = ?1", [folder])?;
            tx.execute("DELETE FROM notebook_mirror_folders WHERE notebook_id = ?1 AND user_id = ?2", params![notebook, user.id])?;
            tx.commit()?;
        }
        for e in &entries {
            let name = if e.site_name.is_empty() { e.notebook.name.clone() } else { format!("{} – {}", e.notebook.name, e.site_name) };
            let was = mapped.get(&e.notebook.id).copied();
            let Some((folder, new)) = folder_for(self, user.id, was, notes.id, &crate::store::as_folder_name(&name), kind)? else { continue };
            if new {
                let mut db = self.db();
                let tx = db.transaction()?;
                tx.execute("DELETE FROM notebook_mirror_items WHERE folder_id = ?1", [was.unwrap_or(0)])?;
                tx.execute(
                    "INSERT INTO notebook_mirror_folders (notebook_id, user_id, folder_id) VALUES (?1, ?2, ?3) ON CONFLICT (notebook_id, user_id) DO UPDATE SET folder_id = excluded.folder_id",
                    params![e.notebook.id, user.id, folder],
                )?;
                tx.commit()?;
            }
            let pages = Pages { store: self, user, notebook: e.notebook.id, own: notes.id, can_write: e.role != "viewer" };
            crate::copies::keep(self, user.id, folder, notes.id, &pages).await?;
        }
        Ok(())
    }
}

/// Where the comments of a page start in its copy for mail apps; this part is
/// shown there but not written back.
const COMMENTS_MARK: &str = "\n\n———— Comments (answer in Ondura) ————\n";

/// A page's text as mail apps get it: pictures as full addresses (they open
/// in a browser signed in to Ondura) and the open comments at the end.
fn to_app_text(text: &str, comments: &[crate::collab::docstore::Comment]) -> String {
    let mut out = match crate::model::public_host() {
        Some(h) => text.replace("](/mail/api/image/", &format!("](https://{h}/mail/api/image/")),
        None => text.to_string(),
    };
    let open: Vec<&crate::collab::docstore::Comment> = comments.iter().filter(|c| !c.resolved).collect();
    if !open.is_empty() {
        out.push_str(COMMENTS_MARK);
        for c in open {
            let who = if c.author.is_empty() { c.email.as_str() } else { c.author.as_str() };
            let quote = if c.parent_id.is_none() && !c.quote.trim().is_empty() { format!(" (on “{}”)", c.quote.trim().chars().take(60).collect::<String>()) } else { String::new() };
            let indent = if c.parent_id.is_some() { "  ↳ " } else { "- " };
            out.push_str(&format!("{indent}{who}{quote}: {}\n", c.body.trim().replace('\n', " ")));
        }
    }
    out
}

/// A note's text from a mail app as the page keeps it: the comments part
/// dropped and picture addresses short again.
fn from_app_text(text: &str) -> String {
    let body = text.split(COMMENTS_MARK.trim_start_matches('\n')).next().unwrap_or(text).trim_end_matches('\n');
    let body = if text.contains(COMMENTS_MARK.trim_start_matches('\n')) { body.to_string() } else { text.to_string() };
    match crate::model::public_host() {
        Some(h) => body.replace(&format!("](https://{h}/mail/api/image/"), "](/mail/api/image/"),
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn notebooks_in_mail_apps() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let nb = s.create_notebook(u.id, "Projekt Nord", 0).unwrap();
        s.set_notebook_member(nb, anna.id, true).unwrap();
        let p1 = s.add_notebook_page(nb, "Planung", "Kickoff", "# Agenda\n- Ziele", u.id).unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        let folders = s.notebook_mirror_folders(anna.id).unwrap();
        assert_eq!(folders.len(), 1);
        let folder = s.folder(folders[0].1).unwrap().unwrap();
        assert_eq!((folder.name.as_str(), folder.class), ("Projekt Nord", FolderClass::Notes));
        assert!(s.is_mirror_folder(folder.id).unwrap());
        let notes = |f: i64| s.items(f, 0, 100).unwrap().into_iter().map(|i| (i.id, i.note().unwrap())).collect::<Vec<_>>();
        let list = notes(folder.id);
        assert_eq!((list.len(), list[0].1.subject.as_str(), list[0].1.body.as_str(), list[0].1.section.as_str()), (1, "Kickoff", "# Agenda\n- Ziele", "Planung"));
        // Nothing changed: nothing written.
        let before = s.item(list[0].0).unwrap().unwrap().modseq;
        s.mirror_notebooks(&anna).await.unwrap();
        assert_eq!(s.item(list[0].0).unwrap().unwrap().modseq, before);
        // A change in Ondura reaches the note.
        let doc = s.doc(p1.doc_id).unwrap().unwrap();
        s.apply_op(p1.doc_id, u.id, doc.revision, &serde_json::json!([doc.content.len() as i64, "\n- Termine"])).unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert!(notes(folder.id)[0].1.body.ends_with("- Termine"));
        // A change in the mail app reaches the page.
        let (iid, mut n) = notes(folder.id).remove(0);
        n.body = "# Agenda\n- Ziele\n- Budget".into();
        n.subject = "Kickoff-Treffen".into();
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        let page = s.notebook_page(p1.id).unwrap().unwrap();
        assert_eq!((page.title.as_str(), s.doc(p1.doc_id).unwrap().unwrap().content.as_str()), ("Kickoff-Treffen", "# Agenda\n- Ziele\n- Budget"));
        // A note added in the app becomes a page; one deleted removes its page.
        let new = Note { subject: "Ideen".into(), body: "Messe".into(), ..Default::default() };
        let nid = s.insert_pim(anna.id, folder.id, ItemKind::Note, &serde_json::to_string(&new).unwrap(), None, "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        let pages = s.notebook_pages(nb).unwrap();
        assert!(pages.iter().any(|p| p.title == "Ideen"));
        s.delete_item(nid, "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert_eq!(s.notebook_pages(nb).unwrap().len(), 1);
        // The owner gets a copy too; a page deleted in Ondura leaves both.
        s.mirror_notebooks(&u).await.unwrap();
        let owner_folder = s.notebook_mirror_folders(u.id).unwrap()[0].1;
        assert_eq!(notes(owner_folder).len(), 1);
        s.delete_notebook_page(p1.id).unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        s.mirror_notebooks(&u).await.unwrap();
        assert!(notes(folder.id).is_empty() && notes(owner_folder).is_empty());
        // Viewers can't change pages from the app: their notes are put back.
        let p2 = s.add_notebook_page(nb, "", "Regeln", "Bitte lesen", u.id).unwrap();
        s.set_notebook_member(nb, anna.id, false).unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        let (iid, mut n) = notes(folder.id).remove(0);
        n.body = "geändert".into();
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert_eq!(s.doc(p2.doc_id).unwrap().unwrap().content, "Bitte lesen");
        assert_eq!(notes(folder.id)[0].1.body, "Bitte lesen");
        s.delete_item(iid, "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert_eq!(s.notebook_pages(nb).unwrap().len(), 1);
        assert_eq!(notes(folder.id).len(), 1);
        // Leaving the notebook removes the folder.
        s.remove_notebook_member(nb, anna.id).unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert!(s.notebook_mirror_folders(anna.id).unwrap().is_empty());
        assert!(s.folder(folder.id).unwrap().is_none_or(|f| f.deleted));
    }

    #[tokio::test]
    async fn pictures_and_comments_in_mail_apps() {
        crate::model::set_public_host("ondura.example");
        let h = crate::model::public_host().unwrap().to_string();
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let nb = s.create_notebook(u.id, "Projekt", 0).unwrap();
        s.set_notebook_member(nb, anna.id, true).unwrap();
        let p = s.add_notebook_page(nb, "", "Messe", "Stand\n![Plan](/mail/api/image/abc123)", u.id).unwrap();
        s.add_comment(p.doc_id, u.id, None, 0, 5, "Größer bestellen?").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        let folder = s.notebook_mirror_folders(anna.id).unwrap()[0].1;
        let (iid, mut n) = s.items(folder, 0, 10).unwrap().into_iter().map(|i| (i.id, i.note().unwrap())).next().unwrap();
        assert!(n.body.contains(&format!("](https://{h}/mail/api/image/abc123)")) && n.body.contains("Größer bestellen?"), "{}", n.body);
        // Edited in the app: the page gets the text, not the comments, and short picture addresses.
        n.body = n.body.replacen("Stand", "Stand 6×4", 1);
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(&anna).await.unwrap();
        assert_eq!(s.doc(p.doc_id).unwrap().unwrap().content, "Stand 6×4\n![Plan](/mail/api/image/abc123)");
    }

    #[tokio::test]
    async fn a_reused_item_id_is_a_new_note() {
        let (s, u) = crate::store::test_store();
        let nb = s.create_notebook(u.id, "Wiki", 0).unwrap();
        let p = s.add_notebook_page(nb, "", "Alt", "Text", u.id).unwrap();
        s.mirror_notebooks(&u).await.unwrap();
        let folder = s.notebook_mirror_folders(u.id).unwrap()[0].1;
        let old = s.items(folder, 0, 10).unwrap()[0].id;
        // Deleted and a new note added before the next run (it may get the same id).
        s.delete_item(old, "eas").unwrap();
        let n = Note { subject: "Neu".into(), body: "Inhalt".into(), ..Default::default() };
        s.insert_pim(u.id, folder, ItemKind::Note, &serde_json::to_string(&n).unwrap(), None, "eas").unwrap();
        s.mirror_notebooks(&u).await.unwrap();
        let pages = s.notebook_pages(nb).unwrap();
        assert_eq!(pages.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), ["Neu"]);
        assert_eq!(s.doc(pages[0].doc_id).unwrap().unwrap().content, "Inhalt");
        assert_ne!(p.title, pages[0].title);
    }
}
