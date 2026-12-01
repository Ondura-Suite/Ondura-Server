//! Saved views of a library: a name for a sort order, a filter, list or
//! tiles and the columns shown. Views are personal, or shared with everyone
//! in the library (made by its owners); one shared view can be the default.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::db::{params, OptionalExtension};
use crate::store::{now, Store};

/// Views per library and person (shared ones count for the owner who made
/// them).
pub const MAX_VIEWS: i64 = 50;

/// What a view shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ViewSpec {
    /// `name`, `modified`, `size` or `c<column id>`.
    pub sort: String,
    /// Sort the other way round.
    pub descending: bool,
    /// `<column id>:<value>`, or empty for everything.
    pub filter: String,
    /// Tiles instead of a list.
    pub grid: bool,
    /// Column ids shown in the list; empty shows all.
    pub columns: Vec<i64>,
}

impl ViewSpec {
    pub fn cleaned(mut self) -> Result<ViewSpec> {
        let sort_ok = matches!(self.sort.as_str(), "" | "name" | "modified" | "size") || self.sort.strip_prefix('c').is_some_and(|n| n.parse::<i64>().is_ok());
        if !sort_ok {
            bail!("unknown sort order");
        }
        if self.filter.len() > 300 || (!self.filter.is_empty() && !self.filter.split_once(':').is_some_and(|(c, _)| c.parse::<i64>().is_ok())) {
            bail!("invalid filter");
        }
        self.columns.dedup();
        self.columns.truncate(50);
        Ok(self)
    }
}

/// Name and visibility of a view being saved.
pub struct ViewMeta<'a> {
    pub name: &'a str,
    pub shared: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub id: i64,
    pub drive_id: i64,
    pub name: String,
    /// Everyone in the library sees it.
    pub shared: bool,
    /// The library opens with it.
    pub is_default: bool,
    /// Who made it.
    pub owner_id: i64,
    pub spec: ViewSpec,
}

fn row(r: &crate::db::Row) -> anyhow::Result<View> {
    let data: String = r.get(6)?;
    Ok(View {
        id: r.get(0)?,
        drive_id: r.get(1)?,
        owner_id: r.get(2)?,
        name: r.get(3)?,
        shared: r.get::<_, i64>(4)? != 0,
        is_default: r.get::<_, i64>(5)? != 0,
        spec: serde_json::from_str(&data).unwrap_or_default(),
    })
}

const COLS: &str = "id, drive_id, owner_id, name, shared, is_default, data";

impl Store {
    /// The views someone sees in a library: shared ones, then their own.
    pub fn library_views(&self, drive_id: i64, user_id: i64) -> Result<Vec<View>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {COLS} FROM library_views WHERE drive_id = ?1 AND (shared = 1 OR owner_id = ?2) ORDER BY shared DESC, name"))?;
        st.query_map(params![drive_id, user_id], row)
    }

    pub fn library_view(&self, id: i64) -> Result<Option<View>> {
        let found = self.db_read().query_row(&format!("SELECT {COLS} FROM library_views WHERE id = ?1"), [id], row).optional()?;
        Ok(found)
    }

    /// Create (`id` None) or change a view. Making a view the default clears
    /// the library's previous default.
    pub fn save_library_view(&self, id: Option<i64>, drive_id: i64, owner_id: i64, meta: ViewMeta, spec: &ViewSpec) -> Result<i64> {
        let ViewMeta { name, shared, is_default } = meta;
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("A view needs a name.");
        }
        let data = serde_json::to_string(spec)?;
        let is_default = is_default && shared;
        let db = self.db();
        if is_default {
            db.execute("UPDATE library_views SET is_default = 0 WHERE drive_id = ?1", [drive_id])?;
        }
        match id {
            Some(id) => {
                db.execute(
                    "UPDATE library_views SET name = ?2, shared = ?3, is_default = ?4, data = ?5 WHERE id = ?1",
                    params![id, &name, shared as i64, is_default as i64, &data],
                )?;
                Ok(id)
            }
            None => {
                let count: i64 = db.query_row("SELECT COUNT(*) FROM library_views WHERE drive_id = ?1 AND owner_id = ?2", params![drive_id, owner_id], |r| r.get(0))?;
                if count >= MAX_VIEWS {
                    bail!("Too many views in this library.");
                }
                let id = db.query_row(
                    "INSERT INTO library_views (drive_id, owner_id, name, shared, is_default, data, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                    params![drive_id, owner_id, &name, shared as i64, is_default as i64, &data, now()],
                    |r| r.get(0),
                )?;
                Ok(id)
            }
        }
    }

    pub fn delete_library_view(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM library_views WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_specs_are_checked() {
        assert!(ViewSpec { sort: "c12".into(), filter: "12:Offen".into(), ..Default::default() }.cleaned().is_ok());
        assert!(ViewSpec { sort: "drop table".into(), ..Default::default() }.cleaned().is_err());
        assert!(ViewSpec { filter: "x:1".into(), ..Default::default() }.cleaned().is_err());
    }
}
