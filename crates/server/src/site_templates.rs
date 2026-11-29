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
