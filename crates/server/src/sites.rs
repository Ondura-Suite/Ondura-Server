//! Sites: a home for a team with several document libraries and simple
//! lists.
//!
//! A site has members with the same roles as libraries (owner, editor,
//! viewer). Its libraries are ordinary libraries; the site's members are
//! kept as members of each of them (a library can have extra members of its
//! own). Lists are tables with typed columns whose rows (items) the site's
//! editors keep. Sites also have Markdown pages (some shown as news) and a
//! calendar of simple events.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cloud::Role;
use crate::db::{params, OptionalExtension};
use crate::store::{now, sql_list, Portions, Store};

/// Lists per site, columns per list and items per list.
pub const MAX_LISTS: i64 = 100;
pub const MAX_COLUMNS: usize = 30;
pub const MAX_ITEMS: i64 = 5000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Site {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteMember {
    pub user_id: i64,
    pub email: String,
    pub name: String,
    pub role: String,
}

/// A column of a list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ListColumn {
    /// Stable within the list; values are stored under it.
    pub id: String,
    pub name: String,
    /// `text`, `note`, `number`, `date`, `choice`, `person` or `yesno`.
    pub kind: String,
    /// Choices of a `choice` column.
    pub choices: Vec<String>,
    pub required: bool,
    /// Form: a heading shown above this field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
    /// Form: a hint below the field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// Form: the value new items start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Form: show the field only when another (choice or yes/no) column has
    /// a value — `<column id>:<value>`, `true`/`false` for yes/no.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub show_if: String,
}

/// The value of a column as text, for conditions and filters.
pub fn value_text(c: &ListColumn, v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) if c.kind == "yesno" => (other.as_bool() == Some(true)).to_string(),
        Some(other) => other.to_string(),
    }
}

/// Whether a field is shown in the form for these values.
pub fn field_shown(cols: &[ListColumn], c: &ListColumn, values: &BTreeMap<String, Value>) -> bool {
    let Some((col, want)) = c.show_if.split_once(':') else { return true };
    match cols.iter().find(|o| o.id == col) {
        Some(o) => value_text(o, values.get(col)) == want,
        None => true,
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct List {
    pub id: i64,
    pub site_id: i64,
    pub name: String,
    pub columns: Vec<ListColumn>,
    pub items: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListItem {
    pub id: i64,
    pub title: String,
    pub values: BTreeMap<String, Value>,
    pub created: i64,
    pub created_by: String,
    pub updated: i64,
    pub updated_by: String,
    /// Number of comments on the item.
    pub comments: i64,
    /// Number of attached files.
    pub files: i64,
}

/// A file attached to a list item (kept on disk under the cloud files
/// directory, `site-files/<site>/<id>`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemFile {
    pub id: i64,
    pub item_id: i64,
    pub site_id: i64,
    pub name: String,
    pub content_type: String,
    pub size: i64,
    pub created: i64,
    pub created_by: String,
}

/// Files per item, the largest file and all files of a site together.
pub const MAX_ITEM_FILES: i64 = 20;
pub const MAX_ITEM_FILE_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_SITE_FILE_BYTES: i64 = 2 * 1024 * 1024 * 1024;

/// A comment on a list item.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemComment {
    pub id: i64,
    pub author_id: i64,
    pub author: String,
    pub body: String,
    pub created: i64,
}

/// One field of an item that changed: the column's name at the time of the
/// change and the old and new value (`None` when empty).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FieldChange {
    pub field: String,
    pub from: Option<Value>,
    pub to: Option<Value>,
}

/// One entry of an item's history; `changes` is empty when the item was
/// created.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemVersion {
    pub by: String,
    pub at: i64,
    pub created: bool,
    pub changes: Vec<FieldChange>,
}

/// Comments per item, the longest comment and history entries kept per item.
pub const MAX_COMMENTS: i64 = 500;
pub const MAX_COMMENT_CHARS: usize = 4000;
pub const MAX_HISTORY: i64 = 200;

/// What changed between two versions of an item, in column order; values of
/// columns that no longer exist are left out.
pub fn diff_item(cols: &[ListColumn], old_title: &str, old: &BTreeMap<String, Value>, new_title: &str, new: &BTreeMap<String, Value>) -> Vec<FieldChange> {
    let mut out = Vec::new();
    if old_title != new_title {
        out.push(FieldChange { field: "Title".into(), from: Some(Value::from(old_title)), to: Some(Value::from(new_title)) });
    }
    let empty = |v: Option<&Value>| v.filter(|v| !v.is_null() && v.as_str() != Some("")).cloned();
    for c in cols {
        let (a, b) = (empty(old.get(&c.id)), empty(new.get(&c.id)));
        if a != b {
            out.push(FieldChange { field: c.name.clone(), from: a, to: b });
        }
    }
    out
}

const KINDS: &[&str] = &["text", "note", "number", "date", "choice", "person", "yesno"];

/// Check and tidy a list's columns: known kinds, names, ids (made from the
/// position when missing), choices for choice columns.
pub fn clean_columns(cols: Vec<ListColumn>) -> Result<Vec<ListColumn>> {
    if cols.len() > MAX_COLUMNS {
        bail!("A list has at most {MAX_COLUMNS} columns.");
    }
    let mut out: Vec<ListColumn> = Vec::new();
    for (i, mut c) in cols.into_iter().enumerate() {
        c.name = c.name.trim().chars().take(60).collect();
        if c.name.is_empty() {
            bail!("Every column needs a name.");
        }
        if !KINDS.contains(&c.kind.as_str()) {
            bail!("Unknown column type “{}”.", c.kind);
        }
        c.id = c.id.chars().filter(|ch| ch.is_ascii_alphanumeric()).take(16).collect();
        if c.id.is_empty() || out.iter().any(|o| o.id == c.id) {
            let mut n = i + 1;
            while out.iter().any(|o| o.id == format!("c{n}")) {
                n += 1;
            }
            c.id = format!("c{n}");
        }
        if c.kind == "choice" {
            c.choices = c.choices.iter().map(|x| x.trim().chars().take(60).collect::<String>()).filter(|x| !x.is_empty()).take(50).collect();
            c.choices.dedup();
            if c.choices.is_empty() {
                bail!("The choice column “{}” needs choices.", c.name);
            }
        } else {
            c.choices.clear();
        }
        c.section = c.section.trim().chars().take(80).collect();
        c.help = c.help.trim().chars().take(300).collect();
        out.push(c);
    }
    // Defaults and conditions once all ids are known.
    let snapshot = out.clone();
    for c in out.iter_mut() {
        if let Some(d) = c.default.take() {
            let mut probe = c.clone();
            probe.required = false;
            let vals = clean_values(std::slice::from_ref(&probe), BTreeMap::from([(c.id.clone(), d)])).map_err(|e| anyhow::anyhow!("Default value: {e}"))?;
            c.default = vals.get(&c.id).cloned();
        }
        if !c.show_if.is_empty() {
            let ok = c.show_if.split_once(':').is_some_and(|(col, val)| {
                col != c.id
                    && snapshot.iter().any(|o| {
                        o.id == col && ((o.kind == "choice" && o.choices.iter().any(|x| x == val)) || (o.kind == "yesno" && (val == "true" || val == "false")))
                    })
            });
            if !ok {
                bail!("The condition of “{}” must name a choice or yes/no column and one of its values.", c.name);
            }
        }
    }
    Ok(out)
}

/// Check an item's values against the columns; unknown columns are dropped,
/// empty values removed.
pub fn clean_values(cols: &[ListColumn], values: BTreeMap<String, Value>) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for c in cols {
        let v = values.get(&c.id).cloned().unwrap_or(Value::Null);
        let empty = v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
        if empty {
            if c.required && field_shown(cols, c, &values) {
                bail!("“{}” is required.", c.name);
            }
            continue;
        }
        let v = match c.kind.as_str() {
            "text" | "person" => Value::String(v.as_str().map(|s| s.trim().chars().take(255).collect()).unwrap_or_else(|| v.to_string())),
            "note" => Value::String(v.as_str().map(|s| s.chars().take(10_000).collect()).unwrap_or_default()),
            "number" => {
                let n = v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().replace(',', ".").parse().ok()));
                match n {
                    Some(n) if n.is_finite() => serde_json::json!(n),
                    _ => bail!("“{}” must be a number.", c.name),
                }
            }
            "date" => {
                let s = v.as_str().unwrap_or_default().trim();
                if chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_err() {
                    bail!("“{}” must be a date.", c.name);
                }
                Value::String(s.to_string())
            }
            "choice" => {
                let s = v.as_str().unwrap_or_default().trim();
                if !c.choices.iter().any(|x| x == s) {
                    bail!("“{s}” is not a choice of “{}”.", c.name);
                }
                Value::String(s.to_string())
            }
            "yesno" => Value::Bool(v.as_bool().unwrap_or_else(|| matches!(v.as_str(), Some("true" | "1" | "yes" | "ja")))),
            _ => continue,
        };
        out.insert(c.id.clone(), v);
    }
    Ok(out)
}

fn list_row(r: &crate::db::Row) -> Result<List> {
    let cols: String = r.get(3)?;
    Ok(List { id: r.get(0)?, site_id: r.get(1)?, name: r.get(2)?, columns: serde_json::from_str(&cols).unwrap_or_default(), items: r.get(4)? })
}

const LIST_COLS: &str = "l.id, l.site_id, l.name, l.columns, (SELECT COUNT(*) FROM site_list_items i WHERE i.list_id = l.id)";

/// A page of a site (Markdown); news pages show on the site's home.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub id: i64,
    pub site_id: i64,
    pub title: String,
    pub news: bool,
    pub body: String,
    pub created: i64,
    pub created_by: String,
    pub updated: i64,
    pub updated_by: String,
    /// Sections with web parts; without one the page is just its body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<PageLayout>,
}

/// How a page is laid out: sections of one to three columns, each holding
/// web parts. The body of such a page is the text of its text parts, so
/// excerpts and search keep working.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PageLayout {
    pub sections: Vec<PageSection>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PageSection {
    /// `one`, `two`, `three`, `left` (wide left column) or `right`.
    pub kind: String,
    /// Tinted background.
    pub emphasis: bool,
    pub columns: Vec<Vec<WebPart>>,
}

/// One web part. Which fields count depends on `kind`:
/// - `text`: `text` (Markdown)
/// - `list`: `list`, `view` (0 = the list's default view, -1 = all items), `limit`
/// - `news`, `events`: `limit`
/// - `files`, `gallery` (its pictures): `drive` (a library of the site),
///   `folder` (0 = top), `limit`
/// - `links`: `links`
/// - `people`: `people` (addresses; empty = the site's members), `limit`
/// - `notebook`: `notebook` (one of the site's notebooks), `limit`
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WebPart {
    pub kind: String,
    pub title: String,
    pub text: String,
    pub list: i64,
    pub view: i64,
    pub drive: i64,
    pub folder: i64,
    pub limit: i64,
    pub links: Vec<PageLink>,
    pub people: Vec<String>,
    pub notebook: i64,
    /// The library item a document part shows.
    pub item: i64,
    /// Height in pixels of an embedded PDF.
    pub height: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageLink {
    pub title: String,
    pub url: String,
}

pub const MAX_SECTIONS: usize = 20;
pub const MAX_PARTS_PER_COLUMN: usize = 10;
pub const MAX_LINKS: usize = 30;
pub const MAX_PEOPLE: usize = 50;

fn columns_of(kind: &str) -> Option<usize> {
    match kind {
        "one" => Some(1),
        "two" | "left" | "right" => Some(2),
        "three" => Some(3),
        _ => None,
    }
}

/// Links may go to web pages, mail addresses and paths on this server.
fn link_ok(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://") || l.starts_with("mailto:") || (url.starts_with('/') && !url.starts_with("//"))
}

impl PageLayout {
    /// Check the layout's shape and limits. `lists`, `drives` and
    /// `notebooks` are the site's own; parts may only show those.
    pub fn cleaned(mut self, lists: &[i64], drives: &[i64], notebooks: &[i64]) -> Result<Self> {
        if self.sections.is_empty() {
            bail!("A page needs at least one section.");
        }
        if self.sections.len() > MAX_SECTIONS {
            bail!("A page can have at most {MAX_SECTIONS} sections.");
        }
        let mut bytes = 0;
        for sec in &mut self.sections {
            let Some(n) = columns_of(&sec.kind) else { bail!("unknown section layout") };
            sec.columns.resize_with(n, Vec::new);
            for col in &mut sec.columns {
                if col.len() > MAX_PARTS_PER_COLUMN {
                    bail!("A column can hold at most {MAX_PARTS_PER_COLUMN} web parts.");
                }
                for part in col.iter_mut() {
                    part.title = part.title.trim().chars().take(150).collect();
                    let text = std::mem::take(&mut part.text);
                    let links = std::mem::take(&mut part.links);
                    let people = std::mem::take(&mut part.people);
                    let (list, view, drive, folder, notebook, item, height) = (part.list, part.view, part.drive, part.folder, part.notebook, part.item, part.height);
                    part.item = 0;
                    part.height = 0;
                    part.list = 0;
                    part.view = 0;
                    part.drive = 0;
                    part.folder = 0;
                    part.notebook = 0;
                    part.limit = part.limit.clamp(1, 50);
                    match part.kind.as_str() {
                        "text" => {
                            bytes += text.len();
                            part.text = text;
                            part.limit = 0;
                        }
                        "list" => {
                            if !lists.contains(&list) {
                                bail!("A list web part shows a list that isn't part of this site.");
                            }
                            (part.list, part.view) = (list, view.max(-1));
                        }
                        "news" | "events" => {}
                        "people" => {
                            if people.len() > MAX_PEOPLE {
                                bail!("A people web part can show at most {MAX_PEOPLE} people.");
                            }
                            for p in people {
                                let p = p.trim().to_ascii_lowercase();
                                if p.is_empty() || part.people.contains(&p) {
                                    continue;
                                }
                                if p.len() > 254 || !p.contains('@') || p.contains(char::is_whitespace) {
                                    bail!("“{p}” is not an e-mail address.");
                                }
                                part.people.push(p);
                            }
                        }
                        "notebook" => {
                            if !notebooks.contains(&notebook) {
                                bail!("A notebook web part shows a notebook that isn't part of this site.");
                            }
                            part.notebook = notebook;
                        }
                        "files" | "gallery" => {
                            if !drives.contains(&drive) {
                                bail!("A files web part shows a library that isn't part of this site.");
                            }
                            (part.drive, part.folder) = (drive, folder.max(0));
                        }
                        "document" => {
                            if !drives.contains(&drive) || item <= 0 {
                                bail!("A document web part shows a file that isn't part of this site.");
                            }
                            (part.drive, part.item) = (drive, item);
                            part.height = if height == 0 { 600 } else { height.clamp(200, 2000) };
                            part.limit = 0;
                        }
                        "links" => {
                            if links.len() > MAX_LINKS {
                                bail!("A links web part can hold at most {MAX_LINKS} links.");
                            }
                            for l in links {
                                let url = l.url.trim().to_string();
                                if url.is_empty() {
                                    continue;
                                }
                                if !link_ok(&url) {
                                    bail!("Links must start with https://, http://, mailto: or /.");
                                }
                                let title: String = l.title.trim().chars().take(150).collect();
                                bytes += url.len() + title.len();
                                part.links.push(PageLink { title, url });
                            }
                            part.limit = 0;
                        }
                        _ => bail!("unknown web part"),
                    }
                }
            }
        }
        if bytes > MAX_PAGE_BYTES {
            bail!("The page is too long.");
        }
        Ok(self)
    }

    /// The page's text for excerpts and search: the text parts in reading
    /// order (section by section, column by column).
    pub fn text(&self) -> String {
        let parts = self.sections.iter().flat_map(|s| s.columns.iter().flatten()).filter(|p| p.kind == "text" && !p.text.trim().is_empty());
        parts.map(|p| p.text.trim()).collect::<Vec<_>>().join("\n\n")
    }
}

/// What is saved of a page.
#[derive(Clone, Copy)]
pub struct PageInput<'a> {
    pub title: &'a str,
    /// Markdown; ignored when there is a layout.
    pub body: &'a str,
    pub news: bool,
    pub layout: Option<&'a PageLayout>,
}

/// What a saved list view shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ListViewSpec {
    /// `title`, `updated` or a column id.
    pub sort: String,
    pub descending: bool,
    /// Words to search for in every value.
    pub q: String,
    /// `<column id>:<value>`, or empty.
    pub filter: String,
    /// Column ids shown; empty shows all.
    pub columns: Vec<String>,
    /// Column id to group by, or empty.
    pub group: String,
}

impl ListViewSpec {
    /// Check the view against the list's columns.
    pub fn cleaned(mut self, cols: &[ListColumn]) -> Result<Self> {
        let known = |id: &str| cols.iter().any(|c| c.id == id);
        if !(matches!(self.sort.as_str(), "" | "title" | "updated") || known(&self.sort)) {
            bail!("unknown sort order");
        }
        if !self.filter.is_empty() && !self.filter.split_once(':').is_some_and(|(c, _)| known(c)) {
            bail!("invalid filter");
        }
        if !self.group.is_empty() && !known(&self.group) {
            bail!("unknown column to group by");
        }
        self.q = self.q.chars().take(200).collect();
        self.filter = self.filter.chars().take(300).collect();
        self.columns.retain(|c| known(c));
        self.columns.dedup();
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListView {
    pub id: i64,
    pub list_id: i64,
    pub owner_id: i64,
    pub name: String,
    pub shared: bool,
    pub is_default: bool,
    pub spec: ListViewSpec,
}

/// Views per list and person.
pub const MAX_LIST_VIEWS: i64 = 50;

fn view_row(r: &crate::db::Row) -> Result<ListView> {
    let data: String = r.get(6)?;
    Ok(ListView {
        id: r.get(0)?,
        list_id: r.get(1)?,
        owner_id: r.get(2)?,
        name: r.get(3)?,
        shared: r.get::<_, i64>(4)? != 0,
        is_default: r.get::<_, i64>(5)? != 0,
        spec: serde_json::from_str(&data).unwrap_or_default(),
    })
}

/// An event in a site's calendar. A repeating event is one series with
/// single changes in `exceptions`. Attendees get invitations by mail (see
/// [`SiteInvite`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteEvent {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub site_id: i64,
    pub title: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub notes: String,
    pub start: i64,
    pub end: i64,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub updated: i64,
    #[serde(default)]
    pub updated_by: String,
    /// How the event repeats (same format as calendar events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<crate::model::Recurrence>,
    /// For an occurrence of a series: the series' own start and end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_end: Option<i64>,
    /// For an occurrence: its start as the pattern gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence_start: Option<i64>,
    /// Single occurrences that were moved, changed or cancelled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<crate::model::Exception>,
    /// People invited by mail, with their answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<crate::model::Attendee>,
    /// Who sent the invitations (replies go there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organizer: Option<crate::model::Person>,
}

/// The invitations of a site event: organizer, attendees and the iTIP
/// sequence number of the last invitation sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteInvite {
    pub organizer: crate::model::Person,
    pub attendees: Vec<crate::model::Attendee>,
    pub sequence: u32,
}

/// Most people invited to one site event.
pub const MAX_ATTENDEES: usize = 200;

/// The iCalendar UID of a site event (also used by the subscription feed).
pub fn site_event_uid(site_id: i64, id: i64, host: &str) -> String {
    format!("site-{site_id}-{id}@{host}")
}

/// The site event a UID made by [`site_event_uid`] names: (site, event).
pub fn parse_site_event_uid(uid: &str) -> Option<(i64, i64)> {
    let rest = uid.strip_prefix("site-")?.split('@').next()?;
    let (site, id) = rest.split_once('-')?;
    Some((site.parse().ok()?, id.parse().ok()?))
}

/// Changed or cancelled occurrences kept per series.
pub const MAX_EXCEPTIONS: usize = 500;

/// Events per site and the longest an event may last.
pub const MAX_EVENTS: i64 = 5000;
pub const MAX_EVENT_DAYS: i64 = 366;

const EVENT_COLS: &str = "e.id, e.site_id, e.title, e.location, e.notes, e.start_at, e.end_at, e.all_day, e.created_by, e.updated, e.updated_by, r.data, x.data, i.data";
const EVENT_FROM: &str = "site_events e LEFT JOIN site_event_rules r ON r.event_id = e.id LEFT JOIN site_event_exceptions x ON x.event_id = e.id LEFT JOIN site_event_invites i ON i.event_id = e.id";

/// A series as a calendar event, to expand it the calendar's way.
pub fn series_model(e: &SiteEvent, rule: crate::model::Recurrence) -> crate::model::Event {
    crate::model::Event {
        subject: e.title.clone(),
        location: e.location.clone(),
        body: e.notes.clone(),
        start: e.start,
        end: e.end,
        all_day: e.all_day,
        tz: crate::model::default_tz().name().to_string(),
        recurrence: Some(rule),
        exceptions: e.exceptions.clone(),
        ..Default::default()
    }
}

fn event_row(r: &crate::db::Row) -> Result<SiteEvent> {
    let invite: Option<SiteInvite> = r.get::<_, Option<String>>(13)?.and_then(|d| serde_json::from_str(&d).ok());
    let (organizer, attendees) = invite.map_or((None, Vec::new()), |i| (Some(i.organizer), i.attendees));
    Ok(SiteEvent {
        attendees,
        organizer,
        id: r.get(0)?,
        site_id: r.get(1)?,
        title: r.get(2)?,
        location: r.get(3)?,
        notes: r.get(4)?,
        start: r.get(5)?,
        end: r.get(6)?,
        all_day: r.get::<_, i64>(7)? != 0,
        created_by: r.get(8)?,
        updated: r.get(9)?,
        updated_by: r.get(10)?,
        recurrence: r.get::<_, Option<String>>(11)?.and_then(|d| serde_json::from_str(&d).ok()),
        series_start: None,
        series_end: None,
        occurrence_start: None,
        exceptions: r.get::<_, Option<String>>(12)?.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or_default(),
    })
}

/// Plain text from the start of a Markdown page for news cards: headings,
/// pictures and markup are left out, links keep their text.
pub fn excerpt(body: &str, max: usize) -> String {
    let mut words = Vec::new();
    for line in body.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with("![") || l.starts_with("```") || l.starts_with('|') {
            continue;
        }
        let l = l.trim_start_matches(['-', '*', '+', '>', ' ']);
        let l = l.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches(['.', ')', ' ']);
        // [text](url) -> text
        let mut out = String::new();
        let mut rest = l;
        while let Some(i) = rest.find('[') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            match (after.find("]("), after.find(')')) {
                (Some(a), Some(b)) if a < b => {
                    out.push_str(&after[..a]);
                    rest = &after[b + 1..];
                }
                _ => {
                    out.push('[');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        let clean: String = out.chars().filter(|c| !matches!(c, '*' | '_' | '`' | '~')).collect();
        words.extend(clean.split_whitespace().map(str::to_string));
        if words.iter().map(|w| w.len() + 1).sum::<usize>() > max {
            break;
        }
    }
    let text = words.join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let cut: String = text.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(a, _)| a).to_string();
    cut + "…"
}

/// Pages per site and the longest page body.
pub const MAX_PAGES: i64 = 500;
pub const MAX_PAGE_BYTES: usize = 200 * 1024;

const PAGE_COLS: &str = "id, site_id, title, news, body, created, created_by, updated, updated_by";

fn page_row(r: &crate::db::Row) -> Result<Page> {
    Ok(Page {
        id: r.get(0)?,
        site_id: r.get(1)?,
        title: r.get(2)?,
        news: r.get::<_, i64>(3)? != 0,
        body: r.get(4)?,
        created: r.get(5)?,
        created_by: r.get(6)?,
        updated: r.get(7)?,
        updated_by: r.get(8)?,
        layout: None,
    })
}

const ITEM_COLS: &str = "i.id, i.title, i.data, i.created, i.created_by, i.updated, i.updated_by, (SELECT COUNT(*) FROM site_list_comments c WHERE c.item_id = i.id), (SELECT COUNT(*) FROM site_list_files f WHERE f.item_id = i.id)";

fn file_row(r: &crate::db::Row) -> Result<ItemFile> {
    Ok(ItemFile { id: r.get(0)?, item_id: r.get(1)?, site_id: r.get(2)?, name: r.get(3)?, content_type: r.get(4)?, size: r.get(5)?, created: r.get(6)?, created_by: r.get(7)? })
}

fn item_row(r: &crate::db::Row) -> Result<ListItem> {
    let data: String = r.get(2)?;
    Ok(ListItem {
        id: r.get(0)?,
        title: r.get(1)?,
        values: serde_json::from_str(&data).unwrap_or_default(),
        created: r.get(3)?,
        created_by: r.get(4)?,
        updated: r.get(5)?,
        updated_by: r.get(6)?,
        comments: r.get(7)?,
        files: r.get(8)?,
    })
}

impl Store {
    // ----------------------------------------------------------- list views

    /// The views someone sees in a list: shared ones, then their own.
    pub fn list_views(&self, list_id: i64, user_id: i64) -> Result<Vec<ListView>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, list_id, owner_id, name, shared, is_default, data FROM site_list_views WHERE list_id = ?1 AND (shared = 1 OR owner_id = ?2) ORDER BY shared DESC, name")?;
        st.query_map(params![list_id, user_id], view_row)
    }

    pub fn list_view(&self, id: i64) -> Result<Option<ListView>> {
        let found = self.db_read().query_row("SELECT id, list_id, owner_id, name, shared, is_default, data FROM site_list_views WHERE id = ?1", [id], view_row).optional()?;
        Ok(found)
    }

    /// Create (`id` None) or change a view; a new default replaces the old.
    /// `meta` is (name, shared, default).
    pub fn save_list_view(&self, id: Option<i64>, list_id: i64, owner_id: i64, meta: (&str, bool, bool), spec: &ListViewSpec) -> Result<i64> {
        let (name, shared, is_default) = meta;
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("A view needs a name.");
        }
        let data = serde_json::to_string(spec)?;
        let is_default = is_default && shared;
        let db = self.db();
        if is_default {
            db.execute("UPDATE site_list_views SET is_default = 0 WHERE list_id = ?1", [list_id])?;
        }
        if let Some(id) = id {
            db.execute("UPDATE site_list_views SET name = ?2, shared = ?3, is_default = ?4, data = ?5 WHERE id = ?1", params![id, &name, shared as i64, is_default as i64, &data])?;
            return Ok(id);
        }
        let n: i64 = db.query_row("SELECT COUNT(*) FROM site_list_views WHERE list_id = ?1 AND owner_id = ?2", params![list_id, owner_id], |r| r.get(0))?;
        if n >= MAX_LIST_VIEWS {
            bail!("Too many views in this list.");
        }
        db.query_row(
            "INSERT INTO site_list_views (list_id, owner_id, name, shared, is_default, data, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![list_id, owner_id, &name, shared as i64, is_default as i64, &data, now()],
            |r| r.get(0),
        )
    }

    pub fn delete_list_view(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_list_views WHERE id = ?1", [id])?;
        Ok(())
    }

    // --------------------------------------------------------------- events

    /// A site's events that may touch `from..to`, by start, series not
    /// expanded: single events that overlap, and every series that starts
    /// before `to`.
    pub fn site_event_series(&self, site_id: i64, from: i64, to: i64) -> Result<Portions<'_, SiteEvent>> {
        let rows = self.db_read().query_all(
            &format!(
                "SELECT e.id, octet_length(e.notes) + COALESCE(octet_length(x.data), 0) + COALESCE(octet_length(i.data), 0) FROM {EVENT_FROM} \
                 WHERE e.site_id = ?1 AND e.start_at < ?3 AND (e.end_at > ?2 OR r.data IS NOT NULL) ORDER BY e.start_at, e.id LIMIT {MAX_EVENTS}"
            ),
            params![site_id, from, to],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Portions::new(rows, |ids| {
            let sql = format!("SELECT {EVENT_COLS} FROM {EVENT_FROM} WHERE e.id IN ({}) ORDER BY e.start_at, e.id", sql_list(ids));
            self.db_read().query_all(&sql, params![], event_row)
        }))
    }

    /// A site's events that overlap `from..to`, with series expanded into
    /// their occurrences (in the server's time zone), by start.
    pub fn site_events(&self, site_id: i64, from: i64, to: i64) -> Result<Vec<SiteEvent>> {
        let mut out = Vec::new();
        // How much text comes along: a series brings its notes with each of
        // its occurrences. Beyond that they come without.
        let mut room = 16usize << 20;
        for e in self.site_event_series(site_id, from, to)? {
            if out.len() >= crate::calendar::MOST_SHOWN {
                break;
            }
            let mut e = e?;
            let series = std::mem::take(&mut e.exceptions);
            let shown = match e.recurrence.clone() {
                None => vec![e],
                Some(rule) => {
                    let model = series_model(&SiteEvent { exceptions: series, ..e.clone() }, rule);
                    let one = |o: crate::model::Occurrence| {
                        let x = o.exception.as_ref();
                        SiteEvent {
                            start: o.start,
                            end: o.end,
                            title: x.and_then(|x| x.subject.clone()).unwrap_or_else(|| e.title.clone()),
                            location: x.and_then(|x| x.location.clone()).unwrap_or_else(|| e.location.clone()),
                            notes: x.and_then(|x| x.body.clone()).unwrap_or_else(|| e.notes.clone()),
                            series_start: Some(e.start),
                            series_end: Some(e.end),
                            occurrence_start: Some(o.original_start),
                            // Only this occurrence's own change, if any.
                            exceptions: o.exception.into_iter().collect(),
                            ..e.clone()
                        }
                    };
                    model.occurrences(from, to).into_iter().map(one).collect()
                }
            };
            for mut e in shown {
                let size = e.notes.len() + 100 * e.attendees.len();
                if size > room {
                    e.notes.clear();
                    e.attendees.clear();
                }
                room = room.saturating_sub(size);
                out.push(e);
            }
        }
        out.sort_by_key(|e| (e.start, e.id));
        Ok(out)
    }

    pub fn site_event(&self, id: i64) -> Result<Option<SiteEvent>> {
        let found = self
            .db()
            .query_row(&format!("SELECT {EVENT_COLS} FROM {EVENT_FROM} WHERE e.id = ?1"), [id], event_row)
            .optional()?;
        Ok(found)
    }

    /// Add (`e.id` 0) or change an event of `site_id`.
    pub fn save_site_event(&self, site_id: i64, e: &SiteEvent, by: &str) -> Result<i64> {
        let title: String = e.title.trim().chars().take(255).collect();
        if title.is_empty() {
            bail!("An event needs a title.");
        }
        if e.end <= e.start {
            bail!("The end is before the start.");
        }
        if e.end - e.start > MAX_EVENT_DAYS * 86_400 {
            bail!("An event can last at most a year.");
        }
        let location: String = e.location.trim().chars().take(255).collect();
        let notes: String = e.notes.chars().take(10_000).collect();
        let rule = match &e.recurrence {
            Some(r) => {
                let mut r = r.clone();
                let local = chrono::DateTime::from_timestamp(e.start, 0).unwrap_or_default().with_timezone(&crate::model::default_tz()).naive_local();
                r.normalize(local);
                if r.interval > 999 || r.count.is_some_and(|c| c > 1000) {
                    bail!("The repeat pattern is out of range.");
                }
                if (e.end - e.start) > r.interval as i64 * 86_400 && r.freq == crate::model::Frequency::Daily {
                    bail!("A daily event can't last longer than its interval.");
                }
                Some(serde_json::to_string(&r)?)
            }
            None => None,
        };
        // A series whose time or pattern changes loses its single changes.
        let reset = e.id > 0
            && self.site_event(e.id)?.is_some_and(|old| old.start != e.start || old.end != e.end || old.recurrence.as_ref().map(serde_json::to_string).transpose().ok().flatten() != rule);
        let db = self.db();
        if reset || rule.is_none() {
            db.execute("DELETE FROM site_event_exceptions WHERE event_id = ?1", [e.id])?;
        }
        let id = if e.id > 0 {
            db.execute(
                "UPDATE site_events SET title = ?3, location = ?4, notes = ?5, start_at = ?6, end_at = ?7, all_day = ?8, updated = ?9, updated_by = ?10 WHERE id = ?1 AND site_id = ?2",
                params![e.id, site_id, &title, &location, &notes, e.start, e.end, e.all_day as i64, now(), by],
            )?;
            e.id
        } else {
            let n: i64 = db.query_row("SELECT COUNT(*) FROM site_events WHERE site_id = ?1", [site_id], |r| r.get(0))?;
            if n >= MAX_EVENTS {
                bail!("This site's calendar is full.");
            }
            db.query_row(
                "INSERT INTO site_events (site_id, title, location, notes, start_at, end_at, all_day, created_by, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?8) RETURNING id",
                params![site_id, &title, &location, &notes, e.start, e.end, e.all_day as i64, by, now()],
                |r| r.get(0),
            )?
        };
        db.execute("DELETE FROM site_event_rules WHERE event_id = ?1", [id])?;
        if let Some(rule) = rule {
            db.execute("INSERT INTO site_event_rules (event_id, data) VALUES (?1, ?2)", params![id, rule])?;
        }
        Ok(id)
    }

    /// Change or cancel one occurrence of a series (`original_start` as the
    /// pattern gives it). `None` takes back an earlier change.
    pub fn set_site_occurrence(&self, id: i64, original_start: i64, change: Option<crate::model::Exception>) -> Result<()> {
        self.set_site_occurrences(id, vec![(original_start, change)])
    }

    /// The same for several occurrences at once. What can't be done is left
    /// out; an error when that is all of it.
    pub fn set_site_occurrences(&self, id: i64, changes: Vec<(i64, Option<crate::model::Exception>)>) -> Result<()> {
        let Some(mut e) = self.site_event(id)? else { bail!("The event no longer exists.") };
        let Some(rule) = e.recurrence.clone() else { bail!("This event doesn't repeat.") };
        let mut list: BTreeMap<i64, crate::model::Exception> = std::mem::take(&mut e.exceptions).into_iter().map(|x| (x.original_start, x)).collect();
        let plain = series_model(&e, rule);
        let mut change = |original_start: i64, change: Option<crate::model::Exception>| {
            // The occurrence must be one the pattern makes.
            if !plain.occurrences(original_start.saturating_sub(1), original_start.saturating_add(1)).iter().any(|o| o.original_start == original_start) {
                bail!("There is no such occurrence.");
            }
            let Some(mut x) = change else {
                list.remove(&original_start);
                return Ok(());
            };
            x.original_start = original_start;
            if let (Some(s), Some(en)) = (x.start, x.end)
                && en <= s
            {
                bail!("The end is before the start.");
            }
            x.subject = x.subject.map(|t| t.trim().chars().take(255).collect::<String>()).filter(|t| !t.is_empty());
            x.location = x.location.map(|t| t.trim().chars().take(255).collect());
            x.body = x.body.map(|t| t.chars().take(10_000).collect());
            if list.len() >= MAX_EXCEPTIONS && !list.contains_key(&original_start) {
                bail!("This series has too many changed occurrences.");
            }
            list.insert(original_start, x);
            Ok(())
        };
        let (mut done, mut refused) = (false, None);
        for (original_start, x) in changes {
            match change(original_start, x) {
                Ok(()) => done = true,
                Err(e) => refused = Some(e),
            }
        }
        if let Some(e) = refused.filter(|_| !done) {
            return Err(e);
        }
        let list: Vec<crate::model::Exception> = list.into_values().collect();
        let text = serde_json::to_string(&list)?;
        if text.len() > 1 << 20 {
            bail!("The changed occurrences of this series are too long.");
        }
        let db = self.db();
        db.execute("DELETE FROM site_event_exceptions WHERE event_id = ?1", [id])?;
        if !list.is_empty() {
            db.execute("INSERT INTO site_event_exceptions (event_id, data) VALUES (?1, ?2)", params![id, text])?;
        }
        Ok(())
    }

    pub fn site_invite(&self, event_id: i64) -> Result<Option<SiteInvite>> {
        let data: Option<String> = self.db_read().query_row("SELECT data FROM site_event_invites WHERE event_id = ?1", [event_id], |r| r.get(0)).optional()?;
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
    }

    /// Keep (or with `None` drop) a site event's invitations.
    pub fn set_site_invite(&self, event_id: i64, invite: Option<&SiteInvite>) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM site_event_invites WHERE event_id = ?1", [event_id])?;
        if let Some(i) = invite {
            db.execute("INSERT INTO site_event_invites (event_id, data) VALUES (?1, ?2)", params![event_id, serde_json::to_string(i)?])?;
        }
        Ok(())
    }

    /// Record an attendee's answer to a site event's invitation; false when
    /// the address wasn't invited.
    pub fn site_invite_reply(&self, event_id: i64, email: &str, status: crate::model::Response) -> Result<bool> {
        let Some(mut inv) = self.site_invite(event_id)? else { return Ok(false) };
        let Some(a) = inv.attendees.iter_mut().find(|a| a.person.email.eq_ignore_ascii_case(email)) else { return Ok(false) };
        a.status = status;
        self.set_site_invite(event_id, Some(&inv))?;
        Ok(true)
    }

    pub fn delete_site_event(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM caldav_site_events WHERE event_id = ?1", [id])?;
        db.execute("DELETE FROM site_events WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---------------------------------------------------------------- feeds

    /// Someone's subscription link to a site's calendar (made on first use;
    /// `renew` replaces it, so the old link stops working).
    pub fn site_feed_token(&self, user_id: i64, site_id: i64, renew: bool) -> Result<String> {
        let db = self.db();
        if renew {
            db.execute("DELETE FROM site_feeds WHERE user_id = ?1 AND site_id = ?2", params![user_id, site_id])?;
        } else if let Some(t) = db.query_row("SELECT token FROM site_feeds WHERE user_id = ?1 AND site_id = ?2", params![user_id, site_id], |r| r.get::<_, String>(0)).optional()? {
            return Ok(t);
        }
        let mut bytes = [0u8; 24];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        db.execute("INSERT INTO site_feeds (token, user_id, site_id, created) VALUES (?1, ?2, ?3, ?4)", params![&token, user_id, site_id, now()])?;
        Ok(token)
    }

    /// The person and site a subscription link belongs to.
    pub fn site_feed(&self, token: &str) -> Result<Option<(i64, i64)>> {
        let found = self.db_read().query_row("SELECT user_id, site_id FROM site_feeds WHERE token = ?1", [token], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(found)
    }

    // ---------------------------------------------------------------- pages

    /// A site's pages, newest change first.
    pub fn site_pages(&self, site_id: i64) -> Result<Vec<Page>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {PAGE_COLS} FROM site_pages WHERE site_id = ?1 ORDER BY updated DESC"))?;
        st.query_map([site_id], page_row)
    }

    pub fn site_page(&self, id: i64) -> Result<Option<Page>> {
        let db = self.db_read();
        let Some(mut page) = db.query_row(&format!("SELECT {PAGE_COLS} FROM site_pages WHERE id = ?1"), [id], page_row).optional()? else {
            return Ok(None);
        };
        let layout: Option<String> = db.query_row("SELECT layout FROM site_page_layouts WHERE page_id = ?1", [id], |r| r.get(0)).optional()?;
        page.layout = layout.and_then(|l| serde_json::from_str(&l).ok());
        Ok(Some(page))
    }

    /// Save a page. With a layout the body becomes the text of its text
    /// parts; without one the page is plain Markdown again.
    pub fn save_site_page(&self, site_id: i64, id: Option<i64>, page: &PageInput, by: &str) -> Result<i64> {
        let PageInput { title, body, news, layout } = *page;
        let title: String = title.trim().chars().take(150).collect();
        if title.is_empty() {
            bail!("A page needs a title.");
        }
        let derived;
        let body = match layout {
            Some(l) => {
                derived = l.text();
                derived.as_str()
            }
            None => body,
        };
        if body.len() > MAX_PAGE_BYTES {
            bail!("The page is too long.");
        }
        let db = self.db();
        let id = match id {
            Some(id) => {
                db.execute(
                    "UPDATE site_pages SET title = ?3, body = ?4, news = ?5, updated = ?6, updated_by = ?7 WHERE id = ?1 AND site_id = ?2",
                    params![id, site_id, &title, body, news as i64, now(), by],
                )?;
                id
            }
            None => {
                let n: i64 = db.query_row("SELECT COUNT(*) FROM site_pages WHERE site_id = ?1", [site_id], |r| r.get(0))?;
                if n >= MAX_PAGES {
                    bail!("This site has too many pages.");
                }
                db.query_row(
                    "INSERT INTO site_pages (site_id, title, body, news, created, created_by, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6) RETURNING id",
                    params![site_id, &title, body, news as i64, now(), by],
                    |r| r.get(0),
                )?
            }
        };
        db.execute("DELETE FROM site_page_layouts WHERE page_id = ?1", [id])?;
        if let Some(l) = layout {
            db.execute("INSERT INTO site_page_layouts (page_id, layout) VALUES (?1, ?2)", params![id, serde_json::to_string(l)?])?;
        }
        Ok(id)
    }

    pub fn delete_site_page(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM site_page_layouts WHERE page_id = ?1", [id])?;
        db.execute("DELETE FROM site_pages WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---------------------------------------------------------------- sites

    pub fn create_site(&self, owner: i64, name: &str, description: &str) -> Result<i64> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("A site needs a name.");
        }
        let description: String = description.trim().chars().take(2000).collect();
        let db = self.db();
        let id: i64 = db.query_row(
            "INSERT INTO sites (name, description, created_by, created) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![&name, &description, owner, now()],
            |r| r.get(0),
        )?;
        db.execute("INSERT INTO site_members (site_id, user_id, role) VALUES (?1, ?2, 'owner')", params![id, owner])?;
        Ok(id)
    }

    pub fn update_site(&self, id: i64, name: &str, description: &str) -> Result<()> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("A site needs a name.");
        }
        let description: String = description.trim().chars().take(2000).collect();
        self.db().execute("UPDATE sites SET name = ?2, description = ?3 WHERE id = ?1", params![id, &name, &description])?;
        Ok(())
    }

    /// Remove a site and its lists; its libraries stay (with their members).
    pub fn delete_site(&self, id: i64) -> Result<()> {
        self.delete_site_notebooks(id)?;
        self.delete_site_channels(id)?;
        let db = self.db();
        db.execute("DELETE FROM caldav_site_events WHERE site_id = ?1", [id])?;
        db.execute("DELETE FROM sites WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn site(&self, id: i64) -> Result<Option<Site>> {
        let found = self
            .db()
            .query_row("SELECT id, name, description, created FROM sites WHERE id = ?1", [id], |r| Ok(Site { id: r.get(0)?, name: r.get(1)?, description: r.get(2)?, created: r.get(3)? }))
            .optional()?;
        Ok(found)
    }

    /// The sites someone is a member of, with their role.
    pub fn sites_for(&self, user_id: i64) -> Result<Vec<(Site, Role)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT s.id, s.name, s.description, s.created, m.role FROM sites s JOIN site_members m ON m.site_id = s.id WHERE m.user_id = ?1 ORDER BY LOWER(s.name)")?;
        st.query_map([user_id], |r| Ok((Site { id: r.get(0)?, name: r.get(1)?, description: r.get(2)?, created: r.get(3)? }, Role::parse(&r.get::<_, String>(4)?))))
    }

    pub fn site_role(&self, site_id: i64, user_id: i64) -> Result<Option<Role>> {
        let role: Option<String> = self.db_read().query_row("SELECT role FROM site_members WHERE site_id = ?1 AND user_id = ?2", params![site_id, user_id], |r| r.get(0)).optional()?;
        Ok(role.map(|r| Role::parse(&r)))
    }

    pub fn site_members(&self, site_id: i64) -> Result<Vec<SiteMember>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT u.id, u.email, u.name, m.role FROM site_members m JOIN users u ON u.id = m.user_id WHERE m.site_id = ?1 \
             ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, LOWER(u.email)",
        )?;
        st.query_map([site_id], |r| Ok(SiteMember { user_id: r.get(0)?, email: r.get(1)?, name: r.get(2)?, role: r.get(3)? }))
    }

    /// Add or change a member; the role carries over to the site's libraries.
    pub fn set_site_member(&self, site_id: i64, user_id: i64, role: Role) -> Result<()> {
        self.db().execute(
            "INSERT INTO site_members (site_id, user_id, role) VALUES (?1, ?2, ?3) ON CONFLICT (site_id, user_id) DO UPDATE SET role = excluded.role",
            params![site_id, user_id, role.as_str()],
        )?;
        for d in self.site_drives(site_id)? {
            self.set_drive_member(d, user_id, role)?;
        }
        self.sync_channels(user_id)?;
        Ok(())
    }

    /// Remove a member from the site and its libraries. The last owner stays.
    pub fn remove_site_member(&self, site_id: i64, user_id: i64) -> Result<()> {
        let owners: i64 = self.db().query_row("SELECT COUNT(*) FROM site_members WHERE site_id = ?1 AND role = 'owner' AND user_id <> ?2", params![site_id, user_id], |r| r.get(0))?;
        if owners == 0 {
            bail!("A site needs at least one owner.");
        }
        self.db().execute("DELETE FROM site_members WHERE site_id = ?1 AND user_id = ?2", params![site_id, user_id])?;
        for d in self.site_drives(site_id)? {
            self.remove_drive_member(d, user_id)?;
        }
        self.sync_channels(user_id)?;
        Ok(())
    }

    // ------------------------------------------------------------ libraries

    pub fn site_drives(&self, site_id: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT drive_id FROM site_drives WHERE site_id = ?1 ORDER BY pos, drive_id")?;
        st.query_map([site_id], |r| r.get(0))
    }

    /// The site a library belongs to, if any.
    pub fn drive_site(&self, drive_id: i64) -> Result<Option<i64>> {
        let found = self.db_read().query_row("SELECT site_id FROM site_drives WHERE drive_id = ?1", [drive_id], |r| r.get(0)).optional()?;
        Ok(found)
    }

    /// Put a library into a site; the site's members become its members.
    pub fn add_site_drive(&self, site_id: i64, drive_id: i64) -> Result<()> {
        if self.drive_site(drive_id)?.is_some_and(|s| s != site_id) {
            bail!("This library already belongs to another site.");
        }
        let pos: i64 = self.db().query_row("SELECT COALESCE(MAX(pos), 0) + 1 FROM site_drives WHERE site_id = ?1", [site_id], |r| r.get(0))?;
        self.db().execute("INSERT INTO site_drives (site_id, drive_id, pos) VALUES (?1, ?2, ?3) ON CONFLICT (drive_id) DO NOTHING", params![site_id, drive_id, pos])?;
        for m in self.site_members(site_id)? {
            // A library owner stays owner.
            if self.role_in_drive(m.user_id, drive_id)? != Some(Role::Owner) {
                self.set_drive_member(drive_id, m.user_id, Role::parse(&m.role))?;
            }
        }
        Ok(())
    }

    /// Take a library out of a site (its members stay).
    pub fn remove_site_drive(&self, site_id: i64, drive_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_drives WHERE site_id = ?1 AND drive_id = ?2", params![site_id, drive_id])?;
        Ok(())
    }

    // ---------------------------------------------------------------- lists

    pub fn site_lists(&self, site_id: i64) -> Result<Vec<List>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {LIST_COLS} FROM site_lists l WHERE l.site_id = ?1 ORDER BY LOWER(l.name)"))?;
        st.query_map([site_id], list_row)
    }

    pub fn site_list(&self, id: i64) -> Result<Option<List>> {
        let found = self.db_read().query_row(&format!("SELECT {LIST_COLS} FROM site_lists l WHERE l.id = ?1"), [id], list_row).optional()?;
        Ok(found)
    }

    /// Create or change a list. Values of removed columns stay stored but
    /// aren't shown.
    pub fn save_site_list(&self, site_id: i64, id: Option<i64>, name: &str, columns: Vec<ListColumn>) -> Result<i64> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("A list needs a name.");
        }
        let columns = serde_json::to_string(&clean_columns(columns)?)?;
        let db = self.db();
        match id {
            Some(id) => {
                db.execute("UPDATE site_lists SET name = ?2, columns = ?3 WHERE id = ?1", params![id, &name, &columns])?;
                Ok(id)
            }
            None => {
                let n: i64 = db.query_row("SELECT COUNT(*) FROM site_lists WHERE site_id = ?1", [site_id], |r| r.get(0))?;
                if n >= MAX_LISTS {
                    bail!("This site has too many lists.");
                }
                db.query_row("INSERT INTO site_lists (site_id, name, columns, created) VALUES (?1, ?2, ?3, ?4) RETURNING id", params![site_id, &name, &columns, now()], |r| r.get(0))
            }
        }
    }

    pub fn delete_site_list(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_lists WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn list_items(&self, list_id: i64) -> Result<Vec<ListItem>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {ITEM_COLS} FROM site_list_items i WHERE i.list_id = ?1 ORDER BY i.id"))?;
        st.query_map([list_id], item_row)
    }

    pub fn list_item(&self, id: i64) -> Result<Option<ListItem>> {
        let found = self.db_read().query_row(&format!("SELECT {ITEM_COLS} FROM site_list_items i WHERE i.id = ?1"), [id], item_row).optional()?;
        Ok(found)
    }

    // ---------------------------------------------------------------- files

    pub fn item_files(&self, item_id: i64) -> Result<Vec<ItemFile>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, item_id, site_id, name, content_type, size, created, created_by FROM site_list_files WHERE item_id = ?1 ORDER BY id")?;
        st.query_map([item_id], file_row)
    }

    pub fn item_file(&self, id: i64) -> Result<Option<ItemFile>> {
        let found = self.db_read().query_row("SELECT id, item_id, site_id, name, content_type, size, created, created_by FROM site_list_files WHERE id = ?1", [id], file_row).optional()?;
        Ok(found)
    }

    /// Record a new file; checks the limits. The caller writes the content.
    pub fn add_item_file(&self, item_id: i64, site_id: i64, name: &str, content_type: &str, size: i64, by: &str) -> Result<i64> {
        let name: String = name.trim().rsplit(['/', '\\']).next().unwrap_or("").chars().filter(|c| !c.is_control()).take(200).collect();
        let name = if name.is_empty() { "file".to_string() } else { name };
        if size as usize > MAX_ITEM_FILE_BYTES {
            bail!("The file is too large (at most 25 MB).");
        }
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM site_list_files WHERE item_id = ?1", [item_id], |r| r.get(0))?;
        if n >= MAX_ITEM_FILES {
            bail!("This item has too many files.");
        }
        let used: i64 = db.query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM site_list_files WHERE site_id = ?1", [site_id], |r| r.get(0))?;
        if used + size > MAX_SITE_FILE_BYTES {
            bail!("The site has no room for more list files.");
        }
        let ct: String = content_type.chars().filter(|c| !c.is_control()).take(100).collect();
        let id = db.query_row(
            "INSERT INTO site_list_files (item_id, site_id, name, content_type, size, created, created_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
            params![item_id, site_id, &name, &ct, size, now(), by],
            |r| r.get(0),
        )?;
        drop(db);
        self.add_item_history(item_id, by, &serde_json::to_string(&[FieldChange { field: "📎".into(), from: None, to: Some(Value::from(name)) }])?)?;
        Ok(id)
    }

    pub fn delete_item_file(&self, id: i64, by: &str) -> Result<()> {
        if let Some(f) = self.item_file(id)? {
            self.db().execute("DELETE FROM site_list_files WHERE id = ?1", [id])?;
            self.add_item_history(f.item_id, by, &serde_json::to_string(&[FieldChange { field: "📎".into(), from: Some(Value::from(f.name)), to: None }])?)?;
        }
        Ok(())
    }

    /// Ids of the files of an item, a list or a site (to remove them from
    /// disk together with the rows).
    pub fn files_below(&self, item: Option<i64>, list: Option<i64>, site: Option<i64>) -> Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let (sql, id) = match (item, list, site) {
            (Some(i), _, _) => ("SELECT id, site_id FROM site_list_files WHERE item_id = ?1", i),
            (_, Some(l), _) => ("SELECT f.id, f.site_id FROM site_list_files f JOIN site_list_items i ON i.id = f.item_id WHERE i.list_id = ?1", l),
            (_, _, Some(s)) => ("SELECT id, site_id FROM site_list_files WHERE site_id = ?1", s),
            _ => return Ok(Vec::new()),
        };
        let st = db.prepare(sql)?;
        st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    // ------------------------------------------------------------- comments

    pub fn item_comments(&self, item_id: i64) -> Result<Vec<ItemComment>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, author_id, author, body, created FROM site_list_comments WHERE item_id = ?1 ORDER BY id")?;
        st.query_map([item_id], |r| Ok(ItemComment { id: r.get(0)?, author_id: r.get(1)?, author: r.get(2)?, body: r.get(3)?, created: r.get(4)? }))
    }

    /// The item a comment belongs to and who wrote it.
    pub fn item_comment_owner(&self, id: i64) -> Result<Option<(i64, i64)>> {
        let found = self.db_read().query_row("SELECT item_id, author_id FROM site_list_comments WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(found)
    }

    pub fn add_item_comment(&self, item_id: i64, author_id: i64, author: &str, body: &str) -> Result<i64> {
        let body = body.trim();
        if body.is_empty() {
            bail!("The comment is empty.");
        }
        if body.chars().count() > MAX_COMMENT_CHARS {
            bail!("The comment is too long.");
        }
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM site_list_comments WHERE item_id = ?1", [item_id], |r| r.get(0))?;
        if n >= MAX_COMMENTS {
            bail!("This item has too many comments.");
        }
        db.query_row(
            "INSERT INTO site_list_comments (item_id, author_id, author, body, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![item_id, author_id, author, body, now()],
            |r| r.get(0),
        )
    }

    pub fn delete_item_comment(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_list_comments WHERE id = ?1", [id])?;
        Ok(())
    }

    // -------------------------------------------------------------- history

    /// An item's history, newest first.
    pub fn item_history(&self, item_id: i64) -> Result<Vec<ItemVersion>> {
        let db = self.db_read();
        let st = db.prepare("SELECT by_name, at, changes FROM site_list_history WHERE item_id = ?1 ORDER BY id DESC")?;
        st.query_map([item_id], |r| {
            let raw: String = r.get(2)?;
            let created = raw == "created";
            Ok(ItemVersion { by: r.get(0)?, at: r.get(1)?, created, changes: if created { Vec::new() } else { serde_json::from_str(&raw).unwrap_or_default() } })
        })
    }

    fn add_item_history(&self, item_id: i64, by: &str, changes: &str) -> Result<()> {
        let db = self.db();
        db.execute("INSERT INTO site_list_history (item_id, by_name, at, changes) VALUES (?1, ?2, ?3, ?4)", params![item_id, by, now(), changes])?;
        // Keep the newest entries and the one that records the creation.
        db.execute(
            "DELETE FROM site_list_history WHERE item_id = ?1 AND changes <> 'created' AND id NOT IN (SELECT id FROM site_list_history WHERE item_id = ?1 ORDER BY id DESC LIMIT ?2)",
            params![item_id, MAX_HISTORY],
        )?;
        Ok(())
    }

    /// The list an item belongs to.
    pub fn list_item_list(&self, item_id: i64) -> Result<Option<i64>> {
        let found = self.db_read().query_row("SELECT list_id FROM site_list_items WHERE id = ?1", [item_id], |r| r.get(0)).optional()?;
        Ok(found)
    }

    /// Add (`id` None) or change an item; values are checked against the
    /// list's columns.
    pub fn save_list_item(&self, list: &List, id: Option<i64>, title: &str, values: BTreeMap<String, Value>, by: &str) -> Result<i64> {
        let title: String = title.trim().chars().take(255).collect();
        if title.is_empty() {
            bail!("An item needs a title.");
        }
        let clean = clean_values(&list.columns, values)?;
        let values = serde_json::to_string(&clean)?;
        match id {
            Some(id) => {
                let Some(old) = self.list_item(id)? else { bail!("The item no longer exists.") };
                let changes = diff_item(&list.columns, &old.title, &old.values, &title, &clean);
                if changes.is_empty() {
                    return Ok(id);
                }
                self.db().execute(
                    "UPDATE site_list_items SET title = ?3, data = ?4, updated = ?5, updated_by = ?6 WHERE id = ?1 AND list_id = ?2",
                    params![id, list.id, &title, &values, now(), by],
                )?;
                self.add_item_history(id, by, &serde_json::to_string(&changes)?)?;
                Ok(id)
            }
            None => {
                if list.items >= MAX_ITEMS {
                    bail!("This list is full.");
                }
                let id: i64 = self.db().query_row(
                    "INSERT INTO site_list_items (list_id, title, data, created, created_by, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?5) RETURNING id",
                    params![list.id, &title, &values, now(), by],
                    |r| r.get(0),
                )?;
                self.add_item_history(id, by, "created")?;
                Ok(id)
            }
        }
    }

    pub fn delete_list_item(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM site_list_items WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn col(name: &str, kind: &str) -> ListColumn {
        ListColumn { name: name.into(), kind: kind.into(), ..Default::default() }
    }

    fn part(kind: &str) -> WebPart {
        WebPart { kind: kind.into(), ..Default::default() }
    }

    #[test]
    fn page_layouts_are_checked() {
        let mut text = part("text");
        text.text = "Hallo **Team**".into();
        text.limit = 9;
        let mut list = part("list");
        (list.list, list.view, list.limit, list.drive) = (4, -2, 500, 7);
        let mut links = part("links");
        links.links = vec![
            PageLink { title: " Wiki ".into(), url: "https://wiki.example".into() },
            PageLink { title: "".into(), url: "  ".into() },
            PageLink { title: "Intern".into(), url: "/sites".into() },
        ];
        let mut text2 = part("text");
        text2.text = "Zweiter Teil".into();
        let l = PageLayout {
            sections: vec![
                PageSection { kind: "left".into(), columns: vec![vec![text, list]], ..Default::default() },
                PageSection { kind: "one".into(), emphasis: true, columns: vec![vec![links], vec![part("news")]] },
                PageSection { kind: "three".into(), columns: vec![vec![], vec![], vec![text2]], ..Default::default() },
            ],
        };
        let c = l.clone().cleaned(&[4], &[], &[]).unwrap();
        // Columns follow the section kind: a missing one is added, an extra one dropped.
        assert_eq!(c.sections.iter().map(|s| s.columns.len()).collect::<Vec<_>>(), [2, 1, 3]);
        let lp = &c.sections[0].columns[0][1];
        assert_eq!((lp.list, lp.view, lp.limit, lp.drive), (4, -1, 50, 0));
        assert_eq!(c.sections[0].columns[0][0].limit, 0);
        let lk = &c.sections[1].columns[0][0].links;
        assert_eq!(lk.len(), 2);
        assert_eq!(lk[0].title, "Wiki");
        assert_eq!(c.text(), "Hallo **Team**\n\nZweiter Teil");
        // Parts may only show the site's own lists and libraries.
        assert!(l.clone().cleaned(&[5], &[], &[]).is_err());
        let mut files = part("files");
        files.drive = 3;
        let one = |p: WebPart| PageLayout { sections: vec![PageSection { kind: "one".into(), columns: vec![vec![p]], ..Default::default() }] };
        assert!(one(files.clone()).cleaned(&[], &[2], &[]).is_err());
        assert_eq!(one(files).cleaned(&[], &[3], &[]).unwrap().sections[0].columns[0][0].drive, 3);
        let mut doc = part("document");
        (doc.drive, doc.item, doc.height, doc.list) = (3, 0, 5000, 4);
        assert!(one(doc.clone()).cleaned(&[4], &[3], &[]).is_err());
        doc.item = 17;
        let d = one(doc.clone()).cleaned(&[4], &[3], &[]).unwrap().sections[0].columns[0][0].clone();
        assert_eq!((d.drive, d.item, d.height, d.list), (3, 17, 2000, 0));
        assert!(one(doc).cleaned(&[4], &[2], &[]).is_err());
        let mut bad = part("links");
        bad.links = vec![PageLink { title: "x".into(), url: "javascript:alert(1)".into() }];
        assert!(one(bad).cleaned(&[], &[], &[]).is_err());
        let mut proto = part("links");
        proto.links = vec![PageLink { title: "x".into(), url: "//evil.example".into() }];
        assert!(one(proto).cleaned(&[], &[], &[]).is_err());
        assert!(one(part("iframe")).cleaned(&[], &[], &[]).is_err());
        assert!(PageLayout::default().cleaned(&[], &[], &[]).is_err());
        let mut people = part("people");
        people.people = vec![" Anna@Example.com".into(), "anna@example.com".into(), "".into()];
        assert_eq!(one(people).cleaned(&[], &[], &[]).unwrap().sections[0].columns[0][0].people, ["anna@example.com"]);
        let mut nobody = part("people");
        nobody.people = vec!["kein mail".into()];
        assert!(one(nobody).cleaned(&[], &[], &[]).is_err());
        let mut nb = part("notebook");
        nb.notebook = 9;
        assert!(one(nb.clone()).cleaned(&[], &[], &[8]).is_err());
        assert_eq!(one(nb).cleaned(&[], &[], &[9]).unwrap().sections[0].columns[0][0].notebook, 9);
        let mut g = part("gallery");
        g.drive = 3;
        assert!(one(g).cleaned(&[], &[3], &[]).is_ok());
        let wide = PageLayout { sections: vec![PageSection { kind: "four".into(), ..Default::default() }] };
        assert!(wide.cleaned(&[], &[], &[]).is_err());
    }

    #[test]
    fn form_options_are_checked() {
        let mut kind = col("Art", "choice");
        kind.choices = vec!["Messe".into(), "Online".into()];
        kind.default = Some(json!("Online"));
        let mut hall = col("Halle", "text");
        hall.required = true;
        hall.show_if = "c1:Messe".into();
        hall.section = "  Vor Ort  ".into();
        let cols = clean_columns(vec![kind.clone(), hall.clone()]).unwrap();
        assert_eq!((cols[0].default.clone(), cols[1].section.as_str()), (Some(json!("Online")), "Vor Ort"));
        // A hidden required field may stay empty; a shown one may not.
        assert!(clean_values(&cols, BTreeMap::from([("c1".to_string(), json!("Online"))])).is_ok());
        assert!(clean_values(&cols, BTreeMap::from([("c1".to_string(), json!("Messe"))])).is_err());
        assert!(clean_values(&cols, BTreeMap::from([("c1".to_string(), json!("Messe")), ("c2".to_string(), json!("7"))])).is_ok());
        // Defaults must fit the column; conditions must name a choice and one of its values.
        let mut bad = kind.clone();
        bad.default = Some(json!("Vielleicht"));
        assert!(clean_columns(vec![bad, hall.clone()]).is_err());
        let mut cond = hall.clone();
        cond.show_if = "c1:Nie".into();
        assert!(clean_columns(vec![kind.clone(), cond]).is_err());
        let mut own = hall;
        own.show_if = "c2:x".into();
        assert!(clean_columns(vec![kind, own]).is_err());
    }

    #[test]
    fn item_changes_are_listed_in_column_order() {
        let mut a = col("Status", "choice");
        a.id = "c1".into();
        let mut b = col("Done", "yesno");
        b.id = "c2".into();
        let old = BTreeMap::from([("c1".to_string(), json!("Neu")), ("c2".to_string(), json!(false))]);
        let new = BTreeMap::from([("c1".to_string(), json!("")), ("c2".to_string(), json!(true))]);
        let d = diff_item(&[a.clone(), b.clone()], "A", &old, "B", &new);
        let fields: Vec<_> = d.iter().map(|c| (c.field.as_str(), c.from.clone(), c.to.clone())).collect();
        assert_eq!(fields, vec![("Title", Some(json!("A")), Some(json!("B"))), ("Status", Some(json!("Neu")), None), ("Done", Some(json!(false)), Some(json!(true)))]);
        assert!(diff_item(&[a, b], "A", &old, "A", &old).is_empty());
    }

    #[test]
    fn news_excerpt_is_plain_text() {
        let body = "# Title\n\nWe are at **booth 7** with [Anna](mailto:a@b.c).\n\n![pic](/x.png)\n- `one`\n- two";
        assert_eq!(excerpt(body, 200), "We are at booth 7 with Anna. one two");
        let long = "word ".repeat(100);
        let e = excerpt(&long, 30);
        assert!(e.ends_with('…') && e.chars().count() <= 31, "{e}");
    }

    #[test]
    fn columns_and_values_are_checked() {
        let cols = clean_columns(vec![col("Status", "choice"), col("Menge", "number")]);
        assert!(cols.is_err());
        let mut status = col("Status", "choice");
        status.choices = vec!["Offen".into(), " Erledigt ".into(), "".into()];
        status.required = true;
        let cols = clean_columns(vec![status, col("Menge", "number"), col("Fällig", "date"), col("Bezahlt", "yesno"), col("x", "html")]);
        assert!(cols.is_err());
        let mut status = col("Status", "choice");
        status.choices = vec!["Offen".into(), " Erledigt ".into()];
        status.required = true;
        let cols = clean_columns(vec![status, col("Menge", "number"), col("Fällig", "date"), col("Bezahlt", "yesno")]).unwrap();
        assert_eq!(cols.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["c1", "c2", "c3", "c4"]);
        assert_eq!(cols[0].choices, ["Offen", "Erledigt"]);
        let v = |x: Value| serde_json::from_value::<BTreeMap<String, Value>>(x).unwrap();
        let ok = clean_values(&cols, v(json!({ "c1": "Erledigt", "c2": "3,5", "c3": "2027-01-31", "c4": true, "zz": "dropped" }))).unwrap();
        assert_eq!(serde_json::to_value(&ok).unwrap(), json!({ "c1": "Erledigt", "c2": 3.5, "c3": "2027-01-31", "c4": true }));
        assert!(clean_values(&cols, v(json!({ "c2": 1 }))).is_err());
        assert!(clean_values(&cols, v(json!({ "c1": "Vielleicht" }))).is_err());
        assert!(clean_values(&cols, v(json!({ "c1": "Offen", "c2": "viel" }))).is_err());
        assert!(clean_values(&cols, v(json!({ "c1": "Offen", "c3": "31.01.2027" }))).is_err());
    }

    #[test]
    fn site_members_carry_over_to_libraries() {
        let (app, owner) = crate::app::App::test();
        let s = &app.store;
        let bob = s.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
        let site = s.create_site(owner.id, "Marketing", "Alles rund um Marketing").unwrap();
        let lib = s.create_library(owner.id, "Kampagnen").unwrap();
        s.add_site_drive(site, lib).unwrap();
        s.set_site_member(site, bob.id, Role::Editor).unwrap();
        assert_eq!(s.role_in_drive(bob.id, lib).unwrap(), Some(Role::Editor));
        // A library added later gets the members too.
        let lib2 = s.create_library(owner.id, "Logos").unwrap();
        s.add_site_drive(site, lib2).unwrap();
        assert_eq!(s.role_in_drive(bob.id, lib2).unwrap(), Some(Role::Editor));
        assert_eq!(s.site_drives(site).unwrap(), vec![lib, lib2]);
        // Not in two sites.
        let other = s.create_site(owner.id, "Vertrieb", "").unwrap();
        assert!(s.add_site_drive(other, lib).is_err());
        s.remove_site_member(site, bob.id).unwrap();
        assert_eq!(s.role_in_drive(bob.id, lib).unwrap(), None);
        assert!(s.remove_site_member(site, owner.id).is_err());
        // Deleting the site keeps its libraries.
        s.delete_site(site).unwrap();
        assert!(s.drive_site(lib).unwrap().is_none());
        assert_eq!(s.role_in_drive(owner.id, lib).unwrap(), Some(Role::Owner));
    }
}
