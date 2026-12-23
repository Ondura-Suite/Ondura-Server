//! Site templates: a new site with libraries, lists, a notebook and a first
//! page laid out with web parts, in one go. Names come in German or English.

use anyhow::{Result, bail};

use crate::sites::{ListColumn, PageInput, PageLayout, PageSection, WebPart};
use crate::store::Store;

/// The templates offered: id, German and English name and description.
pub const TEMPLATES: &[(&str, &str, &str, &str, &str)] = &[
    ("team", "Team", "Team", "Dokumente, Aufgabenliste, Teamnotizen und eine Startseite", "Documents, a task list, team notes and a home page"),
    ("project", "Projekt", "Project", "Projektdokumente, Meilensteine, Risiken, Projektnotizen und eine Übersicht", "Project documents, milestones, risks, project notes and an overview"),
    ("event", "Veranstaltung", "Event", "Material, Anmeldungen, Aufgaben und eine Seite mit Bildern und Terminen", "Material, registrations, tasks and a page with pictures and dates"),
];

fn col(id: &str, name: &str, kind: &str, choices: &[&str]) -> ListColumn {
    ListColumn { id: id.into(), name: name.into(), kind: kind.into(), choices: choices.iter().map(|c| c.to_string()).collect(), ..Default::default() }
}

fn part(kind: &str) -> WebPart {
    WebPart { kind: kind.into(), limit: 5, ..Default::default() }
}

fn text(t: &str) -> WebPart {
    WebPart { kind: "text".into(), text: t.into(), ..Default::default() }
}

fn section(kind: &str, emphasis: bool, columns: Vec<Vec<WebPart>>) -> PageSection {
    PageSection { kind: kind.into(), emphasis, columns }
}

/// Make a site from template `id` for `owner`; returns its id.
pub fn create(store: &Store, owner: i64, owner_name: &str, id: &str, name: &str, description: &str, de: bool) -> Result<i64> {
    let l = |g: &'static str, e: &'static str| if de { g } else { e };
    if !TEMPLATES.iter().any(|t| t.0 == id) {
        bail!("unknown site template");
    }
    let site = store.create_site(owner, name, description)?;
    let lib = |n: &str| -> Result<i64> {
        let d = store.create_library(owner, n)?;
        store.add_site_drive(site, d)?;
        Ok(d)
    };
    let status = [l("Neu", "New"), l("In Arbeit", "In progress"), l("Erledigt", "Done")];
    let tasks = |store: &Store| store.save_site_list(site, None, l("Aufgaben", "Tasks"), vec![
        col("status", l("Status", "Status"), "choice", &status),
        col("owner", l("Verantwortlich", "Owner"), "person", &[]),
        col("due", l("Fällig", "Due"), "date", &[]),
    ]);
    let notebook = |n: &str| store.create_notebook(owner, n, site);
    let mut files = part("files");
    let layout = match id {
        "team" => {
            files.drive = lib(l("Dokumente", "Documents"))?;
            let mut list = part("list");
            list.list = tasks(store)?;
            let mut nb = part("notebook");
            nb.notebook = notebook(l("Teamnotizen", "Team notes"))?;
            PageLayout {
                sections: vec![
                    section("left", false, vec![
                        vec![text(l("## Willkommen\n\nWas dieses Team macht, wen man fragt und wo was liegt.", "## Welcome\n\nWhat this team does, who to ask and where things are.")), part("news"), list],
                        vec![part("events"), WebPart { limit: 8, ..part("people") }],
                    ]),
                    section("two", true, vec![vec![files], vec![nb]]),
                ],
            }
        }
        "project" => {
            files.drive = lib(l("Projektdokumente", "Project documents"))?;
            let ms = store.save_site_list(site, None, l("Meilensteine", "Milestones"), vec![
                col("date", l("Datum", "Date"), "date", &[]),
                col("state", l("Status", "Status"), "choice", &[l("Offen", "Open"), l("Erreicht", "Reached")]),
                col("owner", l("Verantwortlich", "Owner"), "person", &[]),
            ])?;
            let levels = [l("niedrig", "low"), l("mittel", "medium"), l("hoch", "high")];
            let risks = store.save_site_list(site, None, l("Risiken", "Risks"), vec![
                col("likely", l("Wahrscheinlichkeit", "Likelihood"), "choice", &levels),
                col("impact", l("Auswirkung", "Impact"), "choice", &levels),
                col("action", l("Maßnahme", "Action"), "note", &[]),
            ])?;
            let mut milestones = part("list");
            milestones.list = ms;
            let mut risk = part("list");
            risk.list = risks;
            let mut nb = part("notebook");
            nb.notebook = notebook(l("Projektnotizen", "Project notes"))?;
            PageLayout {
                sections: vec![
                    section("one", false, vec![vec![text(l("## Ziel\n\nWas das Projekt erreichen soll und bis wann.\n\n## Stand\n\n- ", "## Goal\n\nWhat the project should achieve and by when.\n\n## Status\n\n- "))]]),
                    section("two", false, vec![vec![milestones, risk], vec![part("events"), files]]),
                    section("two", true, vec![vec![part("people")], vec![nb]]),
                ],
            }
        }
        _ => {
            let material = lib(l("Material", "Material"))?;
            files.drive = material;
            let regs = store.save_site_list(site, None, l("Anmeldungen", "Registrations"), vec![
                col("email", l("E-Mail", "E-mail"), "text", &[]),
                col("company", l("Firma", "Company"), "text", &[]),
                col("confirmed", l("Bestätigt", "Confirmed"), "yesno", &[]),
            ])?;
            let mut reg = part("list");
            reg.list = regs;
            let mut todo = part("list");
            todo.list = tasks(store)?;
            let mut gallery = part("gallery");
            gallery.drive = material;
            gallery.limit = 12;
            PageLayout {
                sections: vec![
                    section("left", false, vec![vec![text(l("## Die Veranstaltung\n\nWann, wo und für wen.", "## The event\n\nWhen, where and for whom.")), gallery], vec![part("events"), part("news")]]),
                    section("two", true, vec![vec![reg], vec![todo, files]]),
                ],
            }
        }
    };
    let lists: Vec<i64> = store.site_lists(site)?.iter().map(|l| l.id).collect();
    let drives = store.site_drives(site)?;
    let books = store.site_notebook_ids(site)?;
    let layout = layout.cleaned(&lists, &drives, &books)?;
    let title = TEMPLATES.iter().find(|t| t.0 == id).map(|t| if de { t.1 } else { t.2 }).unwrap_or("Start");
    store.save_site_page(site, None, &PageInput { title: &format!("{} – {}", name.trim(), title), body: "", news: false, layout: Some(&layout) }, owner_name)?;
    Ok(site)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_template_makes_a_whole_site() {
        let (s, owner) = crate::store::test_store();
        for (id, ..) in TEMPLATES {
            let site = create(&s, owner.id, "Niklas", id, &format!("Site {id}"), "", true).unwrap();
            assert!(!s.site_drives(site).unwrap().is_empty());
            assert!(!s.site_lists(site).unwrap().is_empty());
            let pages = s.site_pages(site).unwrap();
            let page = s.site_page(pages[0].id).unwrap().unwrap();
            let layout = page.layout.unwrap();
            // Every web part points at something of this site.
            let parts: Vec<&WebPart> = layout.sections.iter().flat_map(|x| x.columns.iter().flatten()).collect();
            assert!(parts.iter().filter(|p| p.kind == "list").all(|p| p.list > 0));
            assert!(parts.iter().filter(|p| p.kind == "files" || p.kind == "gallery").all(|p| p.drive > 0));
            assert!(parts.iter().filter(|p| p.kind == "notebook").all(|p| p.notebook > 0));
            assert!(!page.body.is_empty());
        }
        assert_eq!(s.site_lists(create(&s, owner.id, "N", "project", "P2", "", false).unwrap()).unwrap()[0].name, "Milestones");
        assert!(create(&s, owner.id, "N", "nope", "X", "", true).is_err());
    }
}

// ------------------------------------------------------------ saved templates

use serde::{Deserialize, Serialize};

use crate::db::{OptionalExtension, params};
use crate::store::Refused;

/// What a saved template keeps of a site. Web parts refer to the site's
/// libraries, lists, views and notebooks by position (1-based) in these
/// lists, so a new site gets its own copies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Blueprint {
    pub libraries: Vec<LibrarySpec>,
    pub lists: Vec<ListSpec>,
    pub notebooks: Vec<NotebookSpec>,
    pub pages: Vec<PageSpec>,
}

impl Blueprint {
    fn counts(&self) -> [usize; 4] {
        [self.libraries.len(), self.lists.len(), self.notebooks.len(), self.pages.len()]
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LibrarySpec {
    pub name: String,
    /// Top-level folders, without those that have their own permissions
    /// (everybody on the server sees what a template holds).
    pub folders: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ListSpec {
    pub name: String,
    pub columns: Vec<ListColumn>,
    /// Shared views: (name, default, spec).
    pub views: Vec<(String, bool, crate::sites::ListViewSpec)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotebookSpec {
    pub name: String,
    /// (section, title, text, pinned)
    pub pages: Vec<(String, String, String, bool)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PageSpec {
    pub title: String,
    pub body: String,
    pub news: bool,
    pub layout: Option<PageLayout>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedTemplate {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub created_by: i64,
    pub created_by_name: String,
    pub created: i64,
    /// What it holds, for the picker: libraries, lists, notebooks, pages.
    pub counts: [usize; 4],
}

/// Most saved templates on a server and of one person, and the largest one.
pub const MAX_SAVED: i64 = 200;
const MAX_SAVED_BY_ONE: i64 = 50;
pub const MAX_BLUEPRINT_BYTES: usize = 2 * 1024 * 1024;
const TOO_LARGE: Refused = Refused("This site is too large for a template.");

fn position(ids: &[i64], id: i64) -> i64 {
    ids.iter().position(|x| *x == id).map_or(0, |i| i as i64 + 1)
}

impl Store {
    /// What a site is made of, as a blueprint. With `notebook_pages` the
    /// notebooks keep their pages' text.
    pub fn site_blueprint(&self, site: i64, viewer: i64, notebook_pages: bool) -> Result<Blueprint> {
        let mut bp = Blueprint::default();
        // The texts are what makes a site large.
        let texts: i64 = self.db_read().query_row(
            "SELECT CAST((SELECT COALESCE(SUM(LENGTH(body)), 0) FROM site_pages WHERE site_id = ?1 AND news = 0) + (SELECT COALESCE(SUM(LENGTH(d.content)), 0) FROM notebooks n \
             JOIN notebook_pages p ON p.notebook_id = n.id JOIN collab_docs d ON d.id = p.doc_id WHERE n.site_id = ?1 AND ?2 = 1) AS BIGINT)",
            params![site, notebook_pages as i64],
            |r| r.get(0),
        )?;
        if texts > MAX_BLUEPRINT_BYTES as i64 {
            bail!(TOO_LARGE);
        }
        let drives = self.site_drives(site)?;
        for d in &drives {
            let db = self.db_read();
            let name: String = db.query_row("SELECT name FROM drives WHERE id = ?1", [d], |r| r.get(0)).optional()?.unwrap_or_default();
            let folders = db.query_all(
                "SELECT name FROM drive_items i WHERE drive_id = ?1 AND parent_id IS NULL AND kind = 'folder' AND trashed = 0 \
                 AND NOT EXISTS (SELECT 1 FROM drive_restricted x WHERE x.item_id = i.id) ORDER BY LOWER(name) LIMIT 100",
                [d],
                |r| r.get(0),
            )?;
            bp.libraries.push(LibrarySpec { name, folders });
        }
        let lists = self.site_lists(site)?;
        let mut view_ids: Vec<Vec<i64>> = Vec::new();
        for l in &lists {
            let views: Vec<crate::sites::ListView> = self.list_views(l.id, viewer)?.into_iter().filter(|v| v.shared).collect();
            view_ids.push(views.iter().map(|v| v.id).collect());
            bp.lists.push(ListSpec { name: l.name.clone(), columns: l.columns.clone(), views: views.into_iter().map(|v| (v.name, v.is_default, v.spec)).collect() });
        }
        let list_ids: Vec<i64> = lists.iter().map(|l| l.id).collect();
        let books = self.site_notebook_ids(site)?;
        for b in &books {
            let Some(nb) = self.notebook(*b)? else { continue };
            let mut pages = Vec::new();
            if notebook_pages {
                for p in self.notebook_pages(*b)? {
                    let text = self.doc(p.doc_id)?.map(|d| d.content).unwrap_or_default();
                    pages.push((p.section, p.title, text, p.pinned));
                }
            }
            bp.notebooks.push(NotebookSpec { name: nb.name, pages });
        }
        for p in self.site_pages(site)? {
            if p.news {
                continue;
            }
            let full = self.site_page(p.id)?.unwrap_or(p);
            let layout = full.layout.map(|mut l| {
                for part in l.sections.iter_mut().flat_map(|s| s.columns.iter_mut().flatten()) {
                    if part.list > 0 {
                        let li = position(&list_ids, part.list);
                        if part.view > 0 {
                            part.view = view_ids.get((li - 1).max(0) as usize).map_or(0, |v| position(v, part.view));
                        }
                        part.list = li;
                    }
                    if part.drive > 0 {
                        part.drive = position(&drives, part.drive);
                        part.folder = 0;
                    }
                    if part.notebook > 0 {
                        part.notebook = position(&books, part.notebook);
                    }
                }
                l
            });
            bp.pages.push(PageSpec { title: full.title, body: full.body, news: false, layout });
        }
        Ok(bp)
    }

    pub fn save_site_template(&self, name: &str, description: &str, bp: &Blueprint, by: i64) -> Result<i64> {
        let name: String = name.trim().chars().take(100).collect();
        if name.is_empty() {
            bail!("A template needs a name.");
        }
        let data = serde_json::to_string(bp)?;
        if data.len() > MAX_BLUEPRINT_BYTES {
            bail!(TOO_LARGE);
        }
        let db = self.db();
        let (n, own): (i64, i64) = db.query_row(
            "SELECT COUNT(*), CAST(COALESCE(SUM(CASE WHEN created_by = ?1 THEN 1 ELSE 0 END), 0) AS BIGINT) FROM site_templates",
            [by],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if n >= MAX_SAVED || own >= MAX_SAVED_BY_ONE {
            bail!("There are too many site templates.");
        }
        db.query_row(
            "INSERT INTO site_templates (name, description, data, created_by, created, counts) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![&name, description.trim().chars().take(500).collect::<String>(), &data, by, crate::store::now(), serde_json::to_string(&bp.counts())?],
            |r| r.get(0),
        )
    }

    pub fn saved_site_templates(&self) -> Result<Vec<SavedTemplate>> {
        // Templates saved by an earlier release: what they hold is noted now.
        let unknown: Vec<i64> = self.db_read().query_all("SELECT id FROM site_templates WHERE counts = ''", params![], |r| r.get(0))?;
        for id in unknown {
            if let Some((_, bp)) = self.saved_site_template(id)? {
                self.db().execute("UPDATE site_templates SET counts = ?2 WHERE id = ?1", params![id, serde_json::to_string(&bp.counts())?])?;
            }
        }
        self.db_read().query_all(
            "SELECT t.id, t.name, t.description, t.created_by, COALESCE(NULLIF(u.name, ''), u.email, ''), t.created, t.counts FROM site_templates t LEFT JOIN users u ON u.id = t.created_by ORDER BY LOWER(t.name), t.id",
            params![],
            |r| {
                Ok(SavedTemplate {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    description: r.get(2)?,
                    created_by: r.get(3)?,
                    created_by_name: r.get(4)?,
                    created: r.get(5)?,
                    counts: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                })
            },
        )
    }

    pub fn saved_site_template(&self, id: i64) -> Result<Option<(i64, Blueprint)>> {
        let row: Option<(i64, String)> = self.db_read().query_row("SELECT created_by, data FROM site_templates WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(row.map(|(by, d)| (by, serde_json::from_str(&d).unwrap_or_default())))
    }

    pub fn delete_site_template(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_templates WHERE id = ?1", [id])?;
        Ok(())
    }
}

/// Make a site from a blueprint for `owner`; returns its id.
pub fn create_from_blueprint(store: &Store, owner: i64, owner_name: &str, bp: &Blueprint, name: &str, description: &str) -> Result<i64> {
    let site = store.create_site(owner, name, description)?;
    let mut drives = Vec::new();
    for l in &bp.libraries {
        let d = store.create_library(owner, &l.name)?;
        store.add_site_drive(site, d)?;
        for f in l.folders.iter().take(100) {
            store.create_drive_folder(d, None, f, owner)?;
        }
        drives.push(d);
    }
    let mut lists = Vec::new();
    let mut views: Vec<Vec<i64>> = Vec::new();
    for l in &bp.lists {
        let id = store.save_site_list(site, None, &l.name, l.columns.clone())?;
        let mut vs = Vec::new();
        for (vname, default, spec) in &l.views {
            vs.push(store.save_list_view(None, id, owner, (vname, true, *default), spec)?);
        }
        lists.push(id);
        views.push(vs);
    }
    let mut books = Vec::new();
    for nb in &bp.notebooks {
        let id = store.create_notebook(owner, &nb.name, site)?;
        for (section, title, text, pinned) in &nb.pages {
            let p = store.add_notebook_page(id, section, title, text, owner)?;
            if *pinned {
                store.update_notebook_page(p.id, None, None, Some(true), None)?;
            }
        }
        books.push(id);
    }
    let pick = |ids: &[i64], pos: i64| if pos > 0 { ids.get(pos as usize - 1).copied().unwrap_or(0) } else { 0 };
    for p in &bp.pages {
        let layout = match &p.layout {
            Some(l) => {
                let mut l = l.clone();
                for part in l.sections.iter_mut().flat_map(|s| s.columns.iter_mut().flatten()) {
                    let li = part.list;
                    part.list = pick(&lists, li);
                    part.view = if part.view > 0 && li > 0 { views.get(li as usize - 1).map_or(0, |v| pick(v, part.view)) } else { part.view.min(0) };
                    part.drive = pick(&drives, part.drive);
                    part.notebook = pick(&books, part.notebook);
                }
                // Parts whose target didn't come along are dropped; files
                // (and so embedded documents) never do.
                for s in &mut l.sections {
                    for col in &mut s.columns {
                        col.retain(|w| !((w.kind == "list" && w.list == 0) || ((w.kind == "files" || w.kind == "gallery") && w.drive == 0) || (w.kind == "notebook" && w.notebook == 0) || w.kind == "document"));
                    }
                }
                Some(l.cleaned(&lists, &drives, &books)?)
            }
            None => None,
        };
        store.save_site_page(site, None, &PageInput { title: &p.title, body: &p.body, news: false, layout: layout.as_ref() }, owner_name)?;
    }
    Ok(site)
}

#[cfg(test)]
mod saved_tests {
    use super::*;

    #[test]
    fn a_site_becomes_a_template_and_a_new_site() {
        let (s, owner) = crate::store::test_store();
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let site = create(&s, owner.id, "Niklas", "project", "Messe", "", true).unwrap();
        let lib = s.site_drives(site).unwrap()[0];
        s.create_drive_folder(lib, None, "Verträge", owner.id).unwrap();
        let list = s.site_lists(site).unwrap()[0].id;
        let view = s.save_list_view(None, list, owner.id, ("Offen", true, true), &crate::sites::ListViewSpec { filter: "state:Offen".into(), ..Default::default() }).unwrap();
        // The overview shows the list in that view.
        let page = s.site_pages(site).unwrap()[0].id;
        let mut layout = s.site_page(page).unwrap().unwrap().layout.unwrap();
        for p in layout.sections.iter_mut().flat_map(|x| x.columns.iter_mut().flatten()).filter(|p| p.list == list) {
            p.view = view;
        }
        s.save_site_page(site, Some(page), &PageInput { title: "Übersicht", body: "", news: false, layout: Some(&layout) }, "N").unwrap();
        let nb = s.site_notebook_ids(site).unwrap()[0];
        s.add_notebook_page(nb, "Start", "Checkliste", "- Stand buchen", owner.id).unwrap();
        s.save_site_page(site, None, &PageInput { title: "News", body: "x", news: true, layout: None }, "N").unwrap();

        let bp = s.site_blueprint(site, owner.id, true).unwrap();
        assert_eq!((bp.libraries.len(), bp.lists.len(), bp.notebooks.len(), bp.pages.len()), (1, 2, 1, 1));
        assert_eq!(bp.libraries[0].folders, ["Verträge"]);
        let id = s.save_site_template("Messeprojekt", "Für Messen", &bp, owner.id).unwrap();
        assert_eq!(s.saved_site_templates().unwrap()[0].counts, [1, 2, 1, 1]);

        // Someone else makes a site from it: own copies, references fixed.
        let (_, bp) = s.saved_site_template(id).unwrap().unwrap();
        let copy = create_from_blueprint(&s, anna.id, "Anna", &bp, "Messe 2028", "").unwrap();
        let new_list = s.site_lists(copy).unwrap()[0].id;
        assert_ne!(new_list, list);
        let new_view = s.list_views(new_list, anna.id).unwrap()[0].clone();
        assert!(new_view.is_default && new_view.spec.filter == "state:Offen");
        let new_page = s.site_page(s.site_pages(copy).unwrap()[0].id).unwrap().unwrap();
        let parts: Vec<WebPart> = new_page.layout.unwrap().sections.into_iter().flat_map(|x| x.columns.into_iter().flatten()).collect();
        assert!(parts.iter().any(|p| p.list == new_list && p.view == new_view.id));
        assert!(parts.iter().filter(|p| p.kind == "files").all(|p| s.site_drives(copy).unwrap().contains(&p.drive)));
        let new_nb = s.site_notebook_ids(copy).unwrap()[0];
        assert_eq!(s.notebook_pages(new_nb).unwrap()[0].title, "Checkliste");
        let new_lib = s.site_drives(copy).unwrap()[0];
        assert_eq!(s.drive_items(new_lib, None).unwrap()[0].name, "Verträge");
        assert_eq!(s.site_role(copy, anna.id).unwrap(), Some(crate::cloud::Role::Owner));
        s.delete_site_template(id).unwrap();
        assert!(s.saved_site_templates().unwrap().is_empty());
    }
}
