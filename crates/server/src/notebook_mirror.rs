//! Shared notebooks in mail apps (ActiveSync, EWS): each notebook someone
//! can open appears in their mailbox as a notes folder under *Notes*, with
//! one note per page (title, text, section). The folder and its notes are
//! kept in step with the notebook both ways:
//!
//! - pages that changed in Ondura (or were added, renamed, moved, deleted)
//!   update the notes;
//! - notes changed, added or deleted in a mail app change the pages, for
//!   people who may edit the notebook; for viewers the notes are put back.
//!
//! The run happens when a mail app talks to the server and every 30 seconds
//! for everyone with such folders (see [`crate::calendar_mirror::mirror_soon`]). The web app keeps these folders out of its
//! own notes, where the notebooks show themselves.

use anyhow::Result;
use std::collections::HashMap;

use crate::db::params;
use crate::model::{FolderClass, ItemKind, Note};
use crate::store::Store;

/// Who changes notes here, so own writes are told apart from the apps'.
const WRITER: &str = "notebook";

/// Whether a mail item is still the one a copy row was written to: ids of
/// deleted items can be handed out again, and such a newer item was created
/// after the last own write.
pub(crate) fn same_item(item: &crate::store::Item, written_modseq: i64) -> bool {
    written_modseq == 0 || item.created_modseq <= written_modseq
}

struct Row {
    item_id: i64,
    page_id: i64,
    doc_rev: i64,
    item_modseq: i64,
}

impl Store {
    /// The folders of a person's notebook copies.
    pub fn notebook_mirror_folders(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT notebook_id, folder_id FROM notebook_mirror_folders WHERE user_id = ?1")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Everyone with notebook copies.
    pub fn notebook_mirror_users(&self) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT DISTINCT user_id FROM notebook_mirror_folders")?;
        st.query_map(params![], |r| r.get(0))
    }

    fn drop_mirror_folder(&self, notebook_id: i64, user_id: i64, folder_id: i64) -> Result<()> {
        if self.folder(folder_id)?.is_some_and(|f| !f.deleted && f.user_id == user_id) {
            let _ = self.delete_folder(folder_id, WRITER);
        }
        let db = self.db();
        db.execute("DELETE FROM notebook_mirror_items WHERE folder_id = ?1", [folder_id])?;
        db.execute("DELETE FROM notebook_mirror_folders WHERE notebook_id = ?1 AND user_id = ?2", params![notebook_id, user_id])?;
        Ok(())
    }

    /// Bring someone's notebook copies in line with their notebooks.
    pub fn mirror_notebooks(&self, user_id: i64) -> Result<()> {
        let Some(user) = self.user(user_id)? else { return Ok(()) };
        if !user.mailbox || user.kind != "user" {
            return Ok(());
        }
        let Some(notes) = self.folder_by_role(user_id, "notes")? else { return Ok(()) };
        let entries = self.notebooks_for(user_id)?;
        let mut mapped: HashMap<i64, i64> = self.notebook_mirror_folders(user_id)?.into_iter().collect();
        // Notebooks the person can no longer open.
        for (nb, folder) in mapped.clone() {
            if !entries.iter().any(|e| e.notebook.id == nb) {
                self.drop_mirror_folder(nb, user_id, folder)?;
                mapped.remove(&nb);
            }
        }
        for e in &entries {
            let want = if e.site_name.is_empty() { e.notebook.name.clone() } else { format!("{} – {}", e.notebook.name, e.site_name) };
            let want = crate::store::as_folder_name(&want);
            let folder = match mapped.get(&e.notebook.id).and_then(|f| self.folder(*f).ok().flatten()).filter(|f| !f.deleted && f.user_id == user_id && f.class == FolderClass::Notes) {
                Some(f) => {
                    // Follow a renamed notebook (a free name only).
                    if !f.name.starts_with(&want) {
                        let _ = self.update_folder(f.id, Some(&want), None);
                    }
                    f.id
                }
                None => {
                    // Gone (deleted in an app) or new: a folder with a free name.
                    if let Some(old) = mapped.get(&e.notebook.id) {
                        self.db().execute("DELETE FROM notebook_mirror_items WHERE folder_id = ?1", [*old])?;
                    }
                    let mut made = None;
                    for n in 1..20 {
                        let name = if n == 1 { want.clone() } else { format!("{want} ({n})") };
                        if let Ok(f) = self.create_folder(user_id, Some(notes.id), &name, FolderClass::Notes, WRITER) {
                            made = Some(f.id);
                            break;
                        }
                    }
                    let Some(id) = made else { continue };
                    self.db().execute(
                        "INSERT INTO notebook_mirror_folders (notebook_id, user_id, folder_id) VALUES (?1, ?2, ?3) ON CONFLICT (notebook_id, user_id) DO UPDATE SET folder_id = excluded.folder_id",
                        params![e.notebook.id, user_id, id],
                    )?;
                    id
                }
            };
            self.mirror_pages(user_id, &user.name, e.notebook.id, folder, e.role != "viewer")?;
        }
        Ok(())
    }

    fn mirror_pages(&self, user_id: i64, user_name: &str, notebook_id: i64, folder: i64, can_write: bool) -> Result<()> {
        let rows: Vec<Row> = {
            let db = self.db();
            let st = db.prepare("SELECT item_id, page_id, doc_rev, item_modseq FROM notebook_mirror_items WHERE folder_id = ?1")?;
            st.query_map([folder], |r| Ok(Row { item_id: r.get(0)?, page_id: r.get(1)?, doc_rev: r.get(2)?, item_modseq: r.get(3)? }))?
        };
        let items: HashMap<i64, crate::store::Item> = self.items(folder, 0, crate::notebooks::MAX_PAGES + 100)?.into_iter().filter(|i| i.kind == ItemKind::Note).map(|i| (i.id, i)).collect();
        let by = if user_name.is_empty() { "Mail app" } else { user_name };
        // 1. What the mail app changed.
        let mut kept: Vec<Row> = Vec::new();
        for row in rows {
            let page = self.notebook_page(row.page_id)?.filter(|p| p.notebook_id == notebook_id);
            match (items.get(&row.item_id).filter(|i| same_item(i, row.item_modseq)), page) {
                (None, Some(p)) if can_write => {
                    // Deleted in the app.
                    self.delete_notebook_page(p.id)?;
                    self.forget_mirror_item(row.item_id)?;
                }
                (None, _) => self.forget_mirror_item(row.item_id)?,
                (Some(item), Some(p)) if item.modseq > row.item_modseq && can_write => {
                    if let Some(n) = item.note() {
                        let title = if n.subject.trim().is_empty() { p.title.clone() } else { n.subject.trim().to_string() };
                        let section = n.section.trim().to_string();
                        let _ = self.update_notebook_page(p.id, (title != p.title).then_some(title.as_str()), (section != p.section).then_some(section.as_str()), None, None);
                        crate::collab::server::replace_text(self, p.doc_id, user_id, by, &from_app_text(&n.body))?;
                    }
                    kept.push(Row { doc_rev: -1, ..row });
                }
                _ => kept.push(row),
            }
        }
        // Notes added in the app become pages.
        let known: Vec<i64> = kept.iter().map(|r| r.item_id).collect();
        for item in items.values().filter(|i| !known.contains(&i.id)) {
            if can_write
                && let Some(n) = item.note()
                && let Ok(p) = self.add_notebook_page(notebook_id, &n.section, &n.subject, &from_app_text(&n.body), user_id)
            {
                kept.push(Row { item_id: item.id, page_id: p.id, doc_rev: -1, item_modseq: 0 });
                self.db().execute(
                    "INSERT INTO notebook_mirror_items (item_id, folder_id, page_id, doc_rev, item_modseq) VALUES (?1, ?2, ?3, -1, 0)",
                    params![item.id, folder, p.id],
                )?;
            } else {
                self.delete_item(item.id, WRITER)?;
            }
        }
        // 2. What changed in the notebook.
        let pages = self.notebook_pages(notebook_id)?;
        for p in &pages {
            let Some(doc) = self.doc(p.doc_id)? else { continue };
            let comments = self.doc_comments(p.doc_id).unwrap_or_default();
            let note = Note { subject: p.title.clone(), body: to_app_text(&doc.content, &comments), section: p.section.clone(), pinned: p.pinned, ..Default::default() };
            let data = serde_json::to_string(&note)?;
            let row = kept.iter().find(|r| r.page_id == p.id);
            let item_id = match row {
                Some(r) => {
                    let item = items.get(&r.item_id);
                    let stale = r.doc_rev != doc.revision || item.is_none_or(|i| i.modseq != r.item_modseq || i.note().is_none_or(|n| n.subject != note.subject || n.section != note.section || n.pinned != note.pinned || n.body != note.body));
                    if !stale {
                        continue;
                    }
                    if item.is_some() {
                        self.update_pim(r.item_id, &data, WRITER)?;
                        r.item_id
                    } else {
                        self.insert_pim(user_id, folder, ItemKind::Note, &data, None, WRITER)?
                    }
                }
                None => self.insert_pim(user_id, folder, ItemKind::Note, &data, None, WRITER)?,
            };
            let modseq = self.item(item_id)?.map(|i| i.modseq).unwrap_or(0);
            self.db().execute(
                "INSERT INTO notebook_mirror_items (item_id, folder_id, page_id, doc_rev, item_modseq) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (item_id) DO UPDATE SET page_id = excluded.page_id, doc_rev = excluded.doc_rev, item_modseq = excluded.item_modseq",
                params![item_id, folder, p.id, doc.revision, modseq],
            )?;
        }
        // Pages gone from the notebook.
        for r in kept.iter().filter(|r| !pages.iter().any(|p| p.id == r.page_id)) {
            if items.contains_key(&r.item_id) {
                self.delete_item(r.item_id, WRITER)?;
            }
            self.forget_mirror_item(r.item_id)?;
        }
        Ok(())
    }

    fn forget_mirror_item(&self, item_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM notebook_mirror_items WHERE item_id = ?1", [item_id])?;
        Ok(())
    }

    /// Whether a folder holds a notebook copy (kept out of the web app's notes).
    pub fn is_notebook_mirror(&self, folder_id: i64) -> Result<bool> {
        use crate::db::OptionalExtension;
        Ok(self.db_read().query_row("SELECT 1 FROM notebook_mirror_folders WHERE folder_id = ?1", [folder_id], |r| r.get::<_, i64>(0)).optional()?.is_some())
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

    #[test]
    fn notebooks_in_mail_apps() {
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let nb = s.create_notebook(u.id, "Projekt Nord", 0).unwrap();
        s.set_notebook_member(nb, anna.id, true).unwrap();
        let p1 = s.add_notebook_page(nb, "Planung", "Kickoff", "# Agenda\n- Ziele", u.id).unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        let folders = s.notebook_mirror_folders(anna.id).unwrap();
        assert_eq!(folders.len(), 1);
        let folder = s.folder(folders[0].1).unwrap().unwrap();
        assert_eq!((folder.name.as_str(), folder.class), ("Projekt Nord", FolderClass::Notes));
        assert!(s.is_notebook_mirror(folder.id).unwrap());
        let notes = |f: i64| s.items(f, 0, 100).unwrap().into_iter().map(|i| (i.id, i.note().unwrap())).collect::<Vec<_>>();
        let list = notes(folder.id);
        assert_eq!((list.len(), list[0].1.subject.as_str(), list[0].1.body.as_str(), list[0].1.section.as_str()), (1, "Kickoff", "# Agenda\n- Ziele", "Planung"));
        // Nothing changed: nothing written.
        let before = s.item(list[0].0).unwrap().unwrap().modseq;
        s.mirror_notebooks(anna.id).unwrap();
        assert_eq!(s.item(list[0].0).unwrap().unwrap().modseq, before);
        // A change in Ondura reaches the note.
        let doc = s.doc(p1.doc_id).unwrap().unwrap();
        s.apply_op(p1.doc_id, u.id, doc.revision, &serde_json::json!([doc.content.len() as i64, "\n- Termine"])).unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert!(notes(folder.id)[0].1.body.ends_with("- Termine"));
        // A change in the mail app reaches the page.
        let (iid, mut n) = notes(folder.id).remove(0);
        n.body = "# Agenda\n- Ziele\n- Budget".into();
        n.subject = "Kickoff-Treffen".into();
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        let page = s.notebook_page(p1.id).unwrap().unwrap();
        assert_eq!((page.title.as_str(), s.doc(p1.doc_id).unwrap().unwrap().content.as_str()), ("Kickoff-Treffen", "# Agenda\n- Ziele\n- Budget"));
        // A note added in the app becomes a page; one deleted removes its page.
        let new = Note { subject: "Ideen".into(), body: "Messe".into(), ..Default::default() };
        let nid = s.insert_pim(anna.id, folder.id, ItemKind::Note, &serde_json::to_string(&new).unwrap(), None, "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        let pages = s.notebook_pages(nb).unwrap();
        assert!(pages.iter().any(|p| p.title == "Ideen"));
        s.delete_item(nid, "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert_eq!(s.notebook_pages(nb).unwrap().len(), 1);
        // The owner gets a copy too; a page deleted in Ondura leaves both.
        s.mirror_notebooks(u.id).unwrap();
        let owner_folder = s.notebook_mirror_folders(u.id).unwrap()[0].1;
        assert_eq!(notes(owner_folder).len(), 1);
        s.delete_notebook_page(p1.id).unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        s.mirror_notebooks(u.id).unwrap();
        assert!(notes(folder.id).is_empty() && notes(owner_folder).is_empty());
        // Viewers can't change pages from the app: their notes are put back.
        let p2 = s.add_notebook_page(nb, "", "Regeln", "Bitte lesen", u.id).unwrap();
        s.set_notebook_member(nb, anna.id, false).unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        let (iid, mut n) = notes(folder.id).remove(0);
        n.body = "geändert".into();
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert_eq!(s.doc(p2.doc_id).unwrap().unwrap().content, "Bitte lesen");
        assert_eq!(notes(folder.id)[0].1.body, "Bitte lesen");
        s.delete_item(iid, "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert_eq!(s.notebook_pages(nb).unwrap().len(), 1);
        assert_eq!(notes(folder.id).len(), 1);
        // Leaving the notebook removes the folder.
        s.remove_notebook_member(nb, anna.id).unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert!(s.notebook_mirror_folders(anna.id).unwrap().is_empty());
        assert!(s.folder(folder.id).unwrap().is_none_or(|f| f.deleted));
    }

    #[test]
    fn pictures_and_comments_in_mail_apps() {
        crate::model::set_public_host("ondura.example");
        let h = crate::model::public_host().unwrap().to_string();
        let (s, u) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let nb = s.create_notebook(u.id, "Projekt", 0).unwrap();
        s.set_notebook_member(nb, anna.id, true).unwrap();
        let p = s.add_notebook_page(nb, "", "Messe", "Stand\n![Plan](/mail/api/image/abc123)", u.id).unwrap();
        s.add_comment(p.doc_id, u.id, None, 0, 5, "Größer bestellen?").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        let folder = s.notebook_mirror_folders(anna.id).unwrap()[0].1;
        let (iid, mut n) = s.items(folder, 0, 10).unwrap().into_iter().map(|i| (i.id, i.note().unwrap())).next().unwrap();
        assert!(n.body.contains(&format!("](https://{h}/mail/api/image/abc123)")) && n.body.contains("Größer bestellen?"), "{}", n.body);
        // Edited in the app: the page gets the text, not the comments, and short picture addresses.
        n.body = n.body.replacen("Stand", "Stand 6×4", 1);
        s.update_pim(iid, &serde_json::to_string(&n).unwrap(), "eas").unwrap();
        s.mirror_notebooks(anna.id).unwrap();
        assert_eq!(s.doc(p.doc_id).unwrap().unwrap().content, "Stand 6×4\n![Plan](/mail/api/image/abc123)");
    }

    #[test]
    fn a_reused_item_id_is_a_new_note() {
        let (s, u) = crate::store::test_store();
        let nb = s.create_notebook(u.id, "Wiki", 0).unwrap();
        let p = s.add_notebook_page(nb, "", "Alt", "Text", u.id).unwrap();
        s.mirror_notebooks(u.id).unwrap();
        let folder = s.notebook_mirror_folders(u.id).unwrap()[0].1;
        let old = s.items(folder, 0, 10).unwrap()[0].id;
        // Deleted and a new note added before the next run (it may get the same id).
        s.delete_item(old, "eas").unwrap();
        let n = Note { subject: "Neu".into(), body: "Inhalt".into(), ..Default::default() };
        s.insert_pim(u.id, folder, ItemKind::Note, &serde_json::to_string(&n).unwrap(), None, "eas").unwrap();
        s.mirror_notebooks(u.id).unwrap();
        let pages = s.notebook_pages(nb).unwrap();
        assert_eq!(pages.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), ["Neu"]);
        assert_eq!(s.doc(pages[0].doc_id).unwrap().unwrap().content, "Inhalt");
        assert_ne!(p.title, pages[0].title);
    }
}
