//! Page templates for notes and notebook pages: saved by a person for
//! themselves, or for a shared notebook so all its members can use them.
//! The built-in templates live in the web app.

use anyhow::{Result, bail};
use serde::Serialize;

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageTemplate {
    pub id: i64,
    pub owner_id: i64,
    /// 0 for a personal template.
    pub notebook_id: i64,
    pub name: String,
    pub body: String,
    pub created: i64,
}

/// Most templates per person (personal) and per notebook.
pub const MAX_PER_OWNER: i64 = 100;
pub const MAX_PER_NOTEBOOK: i64 = 200;
pub const MAX_BODY: usize = 100 * 1024;

const COLUMNS: &str = "id, owner_id, notebook_id, name, body, created";

fn row(r: &crate::db::Row) -> Result<PageTemplate> {
    Ok(PageTemplate { id: r.get(0)?, owner_id: r.get(1)?, notebook_id: r.get(2)?, name: r.get(3)?, body: r.get(4)?, created: r.get(5)? })
}

impl Store {
    /// Save a template: personal when `notebook` is 0.
    pub fn add_page_template(&self, owner: i64, notebook: i64, name: &str, body: &str) -> Result<i64> {
        let name: String = name.trim().chars().take(100).collect();
        if name.is_empty() {
            bail!("A template needs a name.");
        }
        if body.len() > MAX_BODY {
            bail!("The page is too long for a template.");
        }
        let db = self.db();
        let n: i64 = if notebook == 0 {
            db.query_row("SELECT COUNT(*) FROM page_templates WHERE owner_id = ?1 AND notebook_id = 0", [owner], |r| r.get(0))?
        } else {
            db.query_row("SELECT COUNT(*) FROM page_templates WHERE notebook_id = ?1", [notebook], |r| r.get(0))?
        };
        if n >= if notebook == 0 { MAX_PER_OWNER } else { MAX_PER_NOTEBOOK } {
            bail!("There are too many templates.");
        }
        db.query_row(
            "INSERT INTO page_templates (owner_id, notebook_id, name, body, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![owner, notebook, &name, body, now()],
            |r| r.get(0),
        )
    }

    /// How long the texts of a person's own templates and those of a notebook
    /// (0 for none) are together.
    pub fn page_templates_size(&self, owner: i64, notebook: i64) -> Result<i64> {
        self.db_read().query_row(
            "SELECT CAST(COALESCE(SUM(LENGTH(body)), 0) AS BIGINT) FROM page_templates WHERE (owner_id = ?1 AND notebook_id = 0) OR (notebook_id = ?2 AND notebook_id > 0)",
            params![owner, notebook],
            |r| r.get(0),
        )
    }

    /// The person's own templates.
    pub fn personal_page_templates(&self, owner: i64) -> Result<Vec<PageTemplate>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLUMNS} FROM page_templates WHERE owner_id = ?1 AND notebook_id = 0 ORDER BY LOWER(name), id"))?;
        st.query_map([owner], row)
    }

    /// The templates of a shared notebook.
    pub fn notebook_page_templates(&self, notebook: i64) -> Result<Vec<PageTemplate>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLUMNS} FROM page_templates WHERE notebook_id = ?1 ORDER BY LOWER(name), id"))?;
        st.query_map([notebook], row)
    }

    pub fn page_template(&self, id: i64) -> Result<Option<PageTemplate>> {
        self.db_read().query_row(&format!("SELECT {COLUMNS} FROM page_templates WHERE id = ?1"), [id], row).optional()
    }

    pub fn delete_page_template(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM page_templates WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_personal_or_per_notebook() {
        let (s, u) = crate::store::test_store();
        let book = s.create_notebook(u.id, "Team", 0).unwrap();
        assert!(s.add_page_template(u.id, 0, "  ", "x").is_err());
        assert!(s.add_page_template(u.id, 0, "Groß", &"x".repeat(MAX_BODY + 1)).is_err());
        let mine = s.add_page_template(u.id, 0, "Tagebuch", "# {date}").unwrap();
        let shared = s.add_page_template(u.id, book, "Protokoll", "## Teilnehmer").unwrap();
        assert_eq!(s.personal_page_templates(u.id).unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [mine]);
        assert_eq!(s.notebook_page_templates(book).unwrap()[0].name, "Protokoll");
        // Templates of a notebook go with it; personal ones with the account.
        s.delete_notebook(book).unwrap();
        assert!(s.page_template(shared).unwrap().is_none());
        s.delete_page_template(mine).unwrap();
        assert!(s.personal_page_templates(u.id).unwrap().is_empty());
        s.add_page_template(u.id, 0, "Bleibt nicht", "").unwrap();
        s.delete_user(u.id).unwrap();
        assert!(s.personal_page_templates(u.id).unwrap().is_empty());
    }
}
