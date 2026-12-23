//! What files say, for finding them by their content in Files search.
//!
//! A job reads the text of files (Office and OpenDocument files, PDF, RTF,
//! HTML, plain text; see `dlp::attachment_text`) when they are new or
//! changed and keeps it lower-cased in `drive_text`; collaborative documents
//! are searched in their own text. Search matches names or that text.

use anyhow::Result;
use crate::db::{params, OptionalExtension};
use crate::store::Store;

/// Files larger than this aren't read.
const MAX_FILE: i64 = 25 * 1024 * 1024;
/// Text kept per file.
const MAX_TEXT: usize = 300_000;

/// A file waiting to be read.
pub struct Pending {
    pub id: i64,
    pub drive: i64,
    pub name: String,
    pub content_type: String,
    /// Which contents they are (see [`crate::cloud::Item::mark`]).
    pub mark: i64,
}

/// Text made fit for matching: lower case, runs of white space as one space.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_TEXT));
    let mut space = true;
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_whitespace() || c.is_control() {
            if !space {
                out.push(' ');
                space = true;
            }
        } else {
            out.push(c);
            space = false;
        }
        if out.len() >= MAX_TEXT {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Some words around where `needle` (lower case) is in `text`.
pub fn snippet(text: &str, needle: &str) -> Option<String> {
    let at = text.find(needle)?;
    let mut start = at.saturating_sub(60);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (at + needle.len() + 80).min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    let mut s = text[start..end].to_string();
    if start > 0 {
        s = format!("…{}", s.trim_start());
    }
    if end < text.len() {
        s = format!("{}…", s.trim_end());
    }
    Some(s)
}

impl Store {
    /// Files whose text is missing or that of other contents, newest first.
    pub fn files_to_read(&self, limit: i64) -> Result<Vec<Pending>> {
        let db = self.db_read();
        let mark = "CASE WHEN i.stamp > 0 THEN i.stamp ELSE i.updated END";
        let st = db.prepare(&format!(
            "SELECT i.id, i.drive_id, i.name, i.content_type, {mark} FROM drive_items i LEFT JOIN drive_text t ON t.item_id = i.id \
             WHERE i.kind = 'file' AND i.trashed = 0 AND i.size <= ?1 AND (t.item_id IS NULL OR t.updated <> {mark}) \
             ORDER BY i.updated DESC LIMIT ?2",
        ))?;
        st.query_map(params![MAX_FILE, limit], |r| Ok(Pending { id: r.get(0)?, drive: r.get(1)?, name: r.get(2)?, content_type: r.get(3)?, mark: r.get(4)? }))
    }

    /// Keep the text of the contents of a file with this mark.
    pub fn set_file_text(&self, item: i64, mark: i64, text: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO drive_text (item_id, updated, text) VALUES (?1, ?2, ?3) ON CONFLICT (item_id) DO UPDATE SET updated = excluded.updated, text = excluded.text",
            params![item, mark, normalize(text)],
        )?;
        Ok(())
    }

    /// A file's kept text.
    pub fn file_text(&self, item: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT text FROM drive_text WHERE item_id = ?1", [item], |r| r.get(0)).optional()
    }

    /// Forget the text of files that are gone.
    pub fn prune_file_text(&self) -> Result<()> {
        // Looked for on a reading connection: nobody can write meanwhile
        // on the other one, and mostly there are none.
        let gone: Vec<i64> = self.db_read().query_all("SELECT t.item_id FROM drive_text t WHERE NOT EXISTS (SELECT 1 FROM drive_items i WHERE i.id = t.item_id)", params![], |r| r.get(0))?;
        for some in gone.chunks(500) {
            self.db().execute(&format!("DELETE FROM drive_text WHERE item_id IN ({})", crate::store::sql_list(some)), params![])?;
        }
        Ok(())
    }
}

/// Read the text of up to `limit` new or changed files (blocking), for at
/// most a minute; the rest waits for the next run.
pub fn index_files(app: &crate::app::Shared, limit: i64) -> usize {
    let Ok(list) = app.store.files_to_read(limit) else { return 0 };
    let started = std::time::Instant::now();
    let mut n = 0;
    for f in list {
        if started.elapsed() > std::time::Duration::from_secs(60) {
            break;
        }
        let path = crate::webmail::drive_api::file_path(app, f.drive, f.id);
        // A file nothing can read counts as read, or it would come first
        // every time and the others never.
        let read = || {
            let _tries = crate::services::Tries::start(&app.cfg.data_dir, &format!("text-{}-{}", f.id, f.mark))?;
            crate::dlp::attachment_text(&f.name, &f.content_type, &std::fs::read(&path).ok()?)
        };
        let text = crate::services::held("reading a file's text", read).flatten().unwrap_or_default();
        if app.store.set_file_text(f.id, f.mark, &text).is_ok() {
            n += 1;
        }
    }
    let _ = app.store.prune_file_text();
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_snippets() {
        assert_eq!(normalize("Hallo\n\n  WELT\tÄÖÜ "), "hallo welt äöü");
        let t = normalize(&format!("{} Messestand Angebot {}", "vorher ".repeat(20), "nachher ".repeat(20)));
        let s = snippet(&t, "messestand").unwrap();
        assert!(s.starts_with('…') && s.ends_with('…') && s.contains("messestand angebot"), "{s}");
        assert!(snippet(&t, "fehlt").is_none());
    }
}
