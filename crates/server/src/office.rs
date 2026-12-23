//! Files opened in the browser for editing: spreadsheets (xlsx, csv), Word
//! documents (docx), presentations (pptx) and PDF files (pages, annotations,
//! forms; see `pdfedit`).
//!
//! While a file is open, its content lives in a collaborative document (the
//! text form of `sheetfile`, `docxfile`, `pptxfile` or `pdfedit`), so several
//! people edit it at once through the usual document connection. Editors write the file back as they go; the
//! file in the drive stays the real thing, so other apps, WebDAV and mail
//! apps see the same content.
//!
//! A session remembers which document holds a file and the file's signature
//! (size and CRC) when it was last read or written. Opening a file whose
//! signature still matches joins the running document; a file changed
//! elsewhere is read again into a new one.

use anyhow::Result;

use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

/// The document holding an open file.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub item_id: i64,
    pub doc_id: i64,
    pub sig: String,
    /// Document revision last written to the file.
    pub saved_rev: i64,
    /// When the file was last written (0 = not yet).
    pub saved_at: i64,
}

/// Size and CRC of file content, to notice changes made elsewhere.
pub fn signature(data: &[u8]) -> String {
    format!("{}-{:08x}", data.len(), crate::collab::markdown::crc32(data))
}

/// The kind of file by its name, when it can be edited in the browser.
pub fn format_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    match ext.as_str() {
        // Files with macros are edited like the plain kinds; the writers patch
        // the opened package, so the macro project and its content types stay.
        "xlsx" | "xlsm" => Some("xlsx"),
        "docx" | "docm" => Some("docx"),
        "csv" => Some("csv"),
        "pdf" => Some("pdf"),
        "pptx" | "pptm" => Some("pptx"),
        "ods" => Some("ods"),
        "odt" => Some("odt"),
        "odp" => Some("odp"),
        "whiteboard" => Some("whiteboard"),
        _ => None,
    }
}

impl Store {
    pub fn office_session(&self, item_id: i64) -> Result<Option<Session>> {
        self.db_read()
            .query_row("SELECT item_id, doc_id, sig, saved_rev, saved_at FROM office_sessions WHERE item_id = ?1", [item_id], |r| {
                Ok(Session { item_id: r.get(0)?, doc_id: r.get(1)?, sig: r.get(2)?, saved_rev: r.get(3)?, saved_at: r.get(4)? })
            })
            .optional()
    }

    /// The file a document holds, if it is an open file's document.
    pub fn office_item_for_doc(&self, doc_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT item_id FROM office_sessions WHERE doc_id = ?1", [doc_id], |r| r.get(0)).optional()
    }

    /// Start a session for a file with a new document holding `content`.
    /// A previous session's document is deleted.
    pub fn start_office_session(&self, item_id: i64, owner: i64, name: &str, content: &str, sig: &str) -> Result<i64> {
        let old = self.office_session(item_id)?;
        let doc = self.create_doc(owner, name)?;
        {
            let db = self.db();
            db.execute("UPDATE collab_docs SET content = ?1 WHERE id = ?2", params![content, doc])?;
            db.execute("DELETE FROM office_sessions WHERE item_id = ?1", [item_id])?;
            db.execute("INSERT INTO office_sessions (item_id, doc_id, sig, saved_rev, saved_at) VALUES (?1, ?2, ?3, 0, 0)", params![item_id, doc, sig])?;
        }
        if let Some(old) = old {
            self.delete_doc(old.doc_id)?;
        }
        Ok(doc)
    }

    /// Record that the file now holds revision `rev` of its document.
    pub fn office_saved(&self, item_id: i64, sig: &str, rev: i64) -> Result<()> {
        self.db().execute("UPDATE office_sessions SET sig = ?1, saved_rev = ?2, saved_at = ?3 WHERE item_id = ?4", params![sig, rev, now(), item_id])?;
        Ok(())
    }

    /// When a document last changed.
    pub fn doc_updated(&self, doc: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT updated FROM collab_docs WHERE id = ?1", [doc], |r| r.get(0)).optional()
    }

    /// Every open file's session.
    pub fn office_sessions(&self) -> Result<Vec<Session>> {
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, doc_id, sig, saved_rev, saved_at FROM office_sessions")?;
        let rows = st.query_map([] as [i64; 0], |r| Ok(Session { item_id: r.get(0)?, doc_id: r.get(1)?, sig: r.get(2)?, saved_rev: r.get(3)?, saved_at: r.get(4)? }))?;
        Ok(rows)
    }

    /// Drop the sessions (and documents) of files that no longer exist;
    /// returns the documents that went.
    pub fn prune_office_sessions(&self) -> Result<Vec<i64>> {
        let gone: Vec<(i64, i64)> = {
            let db = self.db_read();
            let st = db.prepare("SELECT s.item_id, s.doc_id FROM office_sessions s WHERE NOT EXISTS (SELECT 1 FROM drive_items i WHERE i.id = s.item_id)")?;
            st.query_map([] as [i64; 0], |r| Ok((r.get(0)?, r.get(1)?)))?
        };
        for (item, doc) in &gone {
            self.db().execute("DELETE FROM office_sessions WHERE item_id = ?1", [item])?;
            self.delete_doc(*doc)?;
        }
        Ok(gone.into_iter().map(|(_, d)| d).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let drive = s.ensure_personal_drive(user.id).unwrap();
        let item = s.create_drive_file(drive, None, "Budget.xlsx", 10, "application/octet-stream", user.id).unwrap();
        assert_eq!(format_of("Budget.XLSX"), Some("xlsx"));
        assert_eq!(format_of("a.ods"), Some("ods"));
        assert_eq!(format_of("a.odt"), Some("odt"));
        assert_eq!(format_of("a.odp"), Some("odp"));
        assert_eq!(format_of("a.odg"), None);
        assert_eq!(format_of("Brief.docx"), Some("docx"));
        assert_eq!(format_of("Makro.docm"), Some("docx"));
        assert_eq!(format_of("Makro.XLSM"), Some("xlsx"));
        assert_eq!(format_of("Makro.pptm"), Some("pptx"));
        let doc = s.start_office_session(item, user.id, "Budget.xlsx", "S\t1\tTabelle1\n", "10-0").unwrap();
        assert_eq!(s.office_item_for_doc(doc).unwrap(), Some(item));
        assert_eq!(s.doc(doc).unwrap().unwrap().content, "S\t1\tTabelle1\n");
        // Access follows the file: the owner of the drive writes.
        assert!(s.doc_access(user.id, doc).unwrap().unwrap().write);
        s.office_saved(item, "11-1", 3).unwrap();
        let sess = s.office_session(item).unwrap().unwrap();
        assert_eq!((sess.sig.as_str(), sess.saved_rev), ("11-1", 3));
        assert!(sess.saved_at > 0);
        // A new session replaces the document.
        let doc2 = s.start_office_session(item, user.id, "Budget.xlsx", "", "12-2").unwrap();
        assert!(s.doc(doc).unwrap().is_none());
        assert_eq!(s.office_session(item).unwrap().unwrap().saved_rev, 0);
        s.delete_drive_item(item).unwrap();
        assert!(s.doc_access(user.id, doc2).unwrap().is_none());
        assert_eq!(s.prune_office_sessions().unwrap(), vec![doc2]);
        assert!(s.doc(doc2).unwrap().is_none());
    }
}
