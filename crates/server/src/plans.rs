//! Team plans: boards that belong to a library and
//! are shared by its members. A plan has buckets (columns) holding cards;
//! a card has assignees, a due date, a priority, a progress state, labels
//! and a checklist. Library viewers can read a plan, editors and owners can
//! change it.

use std::collections::HashMap;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::db::{params, OptionalExtension, Tx};
use crate::model::TaskStep;
use crate::sites::{can_be, NO_DATE};
use crate::store::{now, sql_list, Refused, Store};

/// How many named labels a plan has (colours are fixed by position).
pub const LABELS: usize = 6;

/// Plans of one library, tasks of one plan, comments on one task.
pub const MAX_PLANS: i64 = 200;
pub const MAX_CARDS: i64 = 5_000;
pub const MAX_COMMENTS: i64 = 500;
/// The texts of a plan's tasks together, in bytes: a look at the board loads
/// them all.
const MAX_PLAN_BYTES: i64 = if cfg!(test) { 300 * 1024 } else { 20 << 20 };
/// Tasks shown to the person they are assigned to, those due first.
const MAX_ASSIGNED: i64 = 1_000;
/// The largest template.
const MAX_TEMPLATE_BYTES: usize = 2 << 20;

const NO_CARD: Refused = Refused("There is no such task.");
const OTHER_BUCKET: Refused = Refused("That bucket is not part of the plan.");
const TOO_LARGE: Refused = Refused("This plan is too large for a template.");

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub id: i64,
    pub drive_id: i64,
    pub name: String,
    /// Names of the six labels; empty = unnamed.
    pub labels: Vec<String>,
    pub created: i64,
    pub created_by: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bucket {
    pub id: i64,
    pub name: String,
    pub pos: i64,
}

/// A card. `progress` is 0 (not started), 50 (in progress) or 100 (done);
/// `priority` is 0 urgent, 1 important, 2 medium, 3 low.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Card {
    pub id: i64,
    pub plan_id: i64,
    pub bucket_id: i64,
    pub title: String,
    pub notes: String,
    pub assignees: Vec<i64>,
    pub labels: Vec<u8>,
    pub checklist: Vec<TaskStep>,
    pub priority: u8,
    pub progress: u8,
    pub start: Option<i64>,
    pub due: Option<i64>,
    pub pos: i64,
    pub created: i64,
    pub created_by: i64,
    pub updated: i64,
    pub completed_at: Option<i64>,
    pub completed_by: Option<i64>,
    /// Tasks of the same plan this one waits for.
    pub depends_on: Vec<i64>,
}

/// A plan as the list of all plans shows it.
#[derive(Debug, Clone)]
pub struct PlanInfo {
    pub plan: Plan,
    pub library: String,
    /// The reader's role in the library.
    pub role: String,
    /// All tasks, the open ones and those past their due date.
    pub total: i64,
    pub open: i64,
    pub late: i64,
}

/// Most tasks one task can wait for.
pub const MAX_DEPS: usize = 20;

impl Default for Card {
    fn default() -> Self {
        Card {
            id: 0, plan_id: 0, bucket_id: 0, title: String::new(), notes: String::new(), assignees: Vec::new(), labels: Vec::new(),
            checklist: Vec::new(), priority: 2, progress: 0, start: None, due: None, pos: 0, created: 0, created_by: 0, updated: 0,
            completed_at: None, completed_by: None, depends_on: Vec::new(),
        }
    }
}

impl Card {
    /// Bring user input into range.
    pub fn clean(&mut self) {
        self.title = self.title.trim().chars().take(255).collect();
        if self.title.is_empty() {
            self.title = "Untitled".into();
        }
        self.notes = self.notes.chars().take(20_000).collect();
        self.priority = self.priority.min(3);
        self.progress = match self.progress {
            0 => 0,
            100.. => 100,
            _ => 50,
        };
        self.labels.retain(|l| (*l as usize) < LABELS);
        self.labels.sort_unstable();
        self.labels.dedup();
        self.checklist.truncate(50);
        for s in &mut self.checklist {
            s.text = s.text.trim().chars().take(255).collect();
        }
        self.checklist.retain(|s| !s.text.is_empty());
        self.assignees.sort_unstable();
        self.assignees.dedup();
        self.assignees.truncate(20);
        // A start after the due date moves to the due date.
        if let (Some(s), Some(d)) = (self.start, self.due)
            && s > d
        {
            self.start = Some(d);
        }
    }
}

/// A plan's structure without people or progress, to start new plans from.
/// Dates are days counted from the plan's start.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Template {
    pub labels: Vec<String>,
    pub buckets: Vec<TemplateBucket>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct TemplateBucket {
    pub name: String,
    pub cards: Vec<TemplateCard>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct TemplateCard {
    pub title: String,
    pub notes: String,
    pub labels: Vec<u8>,
    pub checklist: Vec<String>,
    pub priority: u8,
    pub start_day: Option<i64>,
    pub due_day: Option<i64>,
    /// Tasks it waits for, as positions in the template (buckets in order,
    /// then tasks in order, counting from 0).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct SavedTemplate {
    pub id: i64,
    pub drive_id: i64,
    pub name: String,
    pub template: Template,
}

/// A saved template as the list of templates shows it.
#[derive(Debug, Clone)]
pub struct TemplateInfo {
    pub id: i64,
    pub name: String,
    pub library: String,
    pub can_delete: bool,
    pub counts: TemplateCounts,
}

/// What a template holds, noted beside it so that a list of templates doesn't
/// have to load them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateCounts {
    pub buckets: usize,
    pub tasks: usize,
    pub has_dates: bool,
}

/// Limits for templates: buckets, cards, days ahead, templates per library.
pub const MAX_TEMPLATE_BUCKETS: usize = 30;
pub const MAX_TEMPLATE_CARDS: usize = 300;
pub const MAX_TEMPLATE_DAYS: i64 = 3 * 366;
pub const MAX_TEMPLATES: i64 = 100;

impl Template {
    pub fn check(&self) -> Result<()> {
        if self.buckets.is_empty() || self.buckets.len() > MAX_TEMPLATE_BUCKETS {
            bail!("A template needs between 1 and {MAX_TEMPLATE_BUCKETS} buckets.");
        }
        let cards: usize = self.buckets.iter().map(|b| b.cards.len()).sum();
        if cards > MAX_TEMPLATE_CARDS {
            bail!("A template can have at most {MAX_TEMPLATE_CARDS} tasks.");
        }
        let days_ok = |d: Option<i64>| d.is_none_or(|d| (0..=MAX_TEMPLATE_DAYS).contains(&d));
        if self.buckets.iter().flat_map(|b| &b.cards).any(|c| !days_ok(c.start_day) || !days_ok(c.due_day)) {
            bail!("Template dates are out of range.");
        }
        Ok(())
    }

    fn counts(&self) -> TemplateCounts {
        let cards = || self.buckets.iter().flat_map(|b| &b.cards);
        // With a date in it, the new plan needs a start day.
        TemplateCounts { buckets: self.buckets.len(), tasks: cards().count(), has_dates: cards().any(|c| c.start_day.is_some() || c.due_day.is_some()) }
    }
}

const CARD_COLUMNS: &str = "id, plan_id, bucket_id, title, notes, labels, checklist, priority, progress, start_at, due, pos, created, created_by, updated, completed_at, completed_by";

fn card_from_row(r: &crate::db::Row) -> Result<Card> {
    Ok(Card {
        id: r.get(0)?,
        plan_id: r.get(1)?,
        bucket_id: r.get(2)?,
        title: r.get(3)?,
        notes: r.get(4)?,
        assignees: Vec::new(),
        labels: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
        checklist: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        priority: r.get::<_, i64>(7)?.clamp(0, 3) as u8,
        progress: r.get::<_, i64>(8)?.clamp(0, 100) as u8,
        start: r.get(9)?,
        due: r.get(10)?,
        pos: r.get(11)?,
        created: r.get(12)?,
        created_by: r.get(13)?,
        updated: r.get(14)?,
        completed_at: r.get(15)?,
        completed_by: r.get(16)?,
        depends_on: Vec::new(),
    })
}

fn plan_from_row(r: &crate::db::Row) -> Result<Plan> {
    let mut labels: Vec<String> = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default();
    labels.resize(LABELS, String::new());
    Ok(Plan { id: r.get(0)?, drive_id: r.get(1)?, name: r.get(2)?, labels, created: r.get(4)?, created_by: r.get(5)? })
}

fn clean_name(name: &str, fallback: &str) -> String {
    let n: String = name.trim().chars().take(120).collect();
    if n.is_empty() { fallback.to_string() } else { n }
}

/// How many bytes of text a task is.
const TEXT: &str = "octet_length(title) + octet_length(notes) + octet_length(checklist)";

/// A new plan with its first bucket: (plan, bucket).
fn new_plan(tx: &Tx, drive_id: i64, name: &str, first_bucket: &str, by: i64) -> Result<(i64, i64)> {
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM plans WHERE drive_id = ?1", [drive_id], |r| r.get(0))?;
    if n >= MAX_PLANS {
        bail!("This library has too many plans.");
    }
    let id: i64 = tx.query_row(
        "INSERT INTO plans (drive_id, name, labels, created, created_by) VALUES (?1, ?2, '[]', ?3, ?4) RETURNING id",
        params![drive_id, clean_name(name, "Plan"), now(), by],
        |r| r.get(0),
    )?;
    Ok((id, new_bucket(tx, id, &clean_name(first_bucket, "To do"))?))
}

fn new_bucket(tx: &Tx, plan_id: i64, name: &str) -> Result<i64> {
    let (n, pos): (i64, i64) = tx.query_row("SELECT COUNT(*), COALESCE(MAX(pos), -1) + 1 FROM plan_buckets WHERE plan_id = ?1", [plan_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if n >= MAX_TEMPLATE_BUCKETS as i64 {
        bail!("A plan can have at most {MAX_TEMPLATE_BUCKETS} buckets.");
    }
    tx.query_row("INSERT INTO plan_buckets (plan_id, name, pos) VALUES (?1, ?2, ?3) RETURNING id", params![plan_id, clean_name(name, "Bucket"), pos], |r| r.get(0))
}

fn put_labels(tx: &Tx, plan_id: i64, labels: &[String]) -> Result<()> {
    let mut l: Vec<String> = labels.iter().take(LABELS).map(|s| s.trim().chars().take(40).collect()).collect();
    l.resize(LABELS, String::new());
    tx.execute("UPDATE plans SET labels = ?1 WHERE id = ?2", params![serde_json::to_string(&l)?, plan_id])?;
    Ok(())
}

/// Creates (`id` 0) or changes a card, all but what it waits for.
fn put_card(tx: &Tx, card: &Card, by: i64) -> Result<i64> {
    let mut c = card.clone();
    c.clean();
    if !c.start.is_none_or(can_be) || !c.due.is_none_or(can_be) {
        bail!(NO_DATE);
    }
    let plan: Option<i64> = tx.query_opt("SELECT plan_id FROM plan_buckets WHERE id = ?1", [c.bucket_id], |r| r.get(0))?;
    if plan != Some(c.plan_id) {
        bail!(OTHER_BUCKET);
    }
    struct Old {
        bucket: i64,
        pos: i64,
        done: Option<(Option<i64>, Option<i64>)>,
        size: i64,
    }
    let old = if c.id > 0 {
        let found = tx.query_opt(
            &format!("SELECT bucket_id, pos, progress, completed_at, completed_by, {TEXT} FROM plan_tasks WHERE id = ?1 AND plan_id = ?2"),
            params![c.id, c.plan_id],
            |r| {
                let done = if r.get::<_, i64>(2)? >= 100 { Some((r.get(3)?, r.get(4)?)) } else { None };
                Ok(Old { bucket: r.get(0)?, pos: r.get(1)?, done, size: r.get(5)? })
            },
        )?;
        Some(found.ok_or(NO_CARD)?)
    } else {
        None
    };
    let labels = serde_json::to_string(&c.labels)?;
    let checklist = serde_json::to_string(&c.checklist)?;
    let (n, texts): (i64, i64) = tx.query_row(&format!("SELECT COUNT(*), CAST(COALESCE(SUM({TEXT}), 0) AS BIGINT) FROM plan_tasks WHERE plan_id = ?1"), [c.plan_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let size = (c.title.len() + c.notes.len() + checklist.len()) as i64;
    let was = old.as_ref().map_or(0, |o| o.size);
    // A task can always get shorter.
    if old.is_none() && n >= MAX_CARDS || size > was && texts - was + size > MAX_PLAN_BYTES {
        bail!("This plan is full.");
    }
    let (completed_at, completed_by) = match (&old, c.progress) {
        (Some(Old { done: Some(done), .. }), 100) => *done,
        (_, 100) => (Some(now()), Some(by)),
        _ => (None, None),
    };
    let ts = now();
    // A new card goes on top, and so does one that comes from another bucket.
    let pos = match &old {
        Some(o) if o.bucket == c.bucket_id => o.pos,
        _ => tx.query_row("SELECT COALESCE(MIN(pos), 1) - 1 FROM plan_tasks WHERE bucket_id = ?1", [c.bucket_id], |r| r.get(0))?,
    };
    let id = if old.is_some() {
        tx.execute(
            "UPDATE plan_tasks SET bucket_id = ?1, title = ?2, notes = ?3, labels = ?4, checklist = ?5, priority = ?6, progress = ?7, \
             start_at = ?8, due = ?9, pos = ?10, updated = ?11, completed_at = ?12, completed_by = ?13 WHERE id = ?14",
            params![c.bucket_id, c.title, c.notes, labels, checklist, c.priority as i64, c.progress as i64, c.start, c.due, pos, ts, completed_at, completed_by, c.id],
        )?;
        tx.execute("DELETE FROM plan_assignees WHERE task_id = ?1", [c.id])?;
        c.id
    } else {
        tx.query_row(
            "INSERT INTO plan_tasks (plan_id, bucket_id, title, notes, labels, checklist, priority, progress, start_at, due, pos, created, created_by, updated, completed_at, completed_by) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?12, ?14, ?15) RETURNING id",
            params![c.plan_id, c.bucket_id, c.title, c.notes, labels, checklist, c.priority as i64, c.progress as i64, c.start, c.due, pos, ts, by, completed_at, completed_by],
            |r| r.get(0),
        )?
    };
    for u in &c.assignees {
        tx.execute("INSERT INTO plan_assignees (task_id, user_id) VALUES (?1, ?2)", params![id, *u])?;
    }
    Ok(id)
}

/// What a card waits for. `deps` are cards of the same plan.
fn put_deps(tx: &Tx, id: i64, deps: &[i64]) -> Result<()> {
    if !deps.is_empty() {
        tx.execute(&format!("INSERT INTO plan_task_deps (task_id, depends_on) SELECT ?1, id FROM plan_tasks WHERE id IN ({})", sql_list(deps)), [id])?;
    }
    Ok(())
}

/// Whether one of `deps` waits for `task`, itself or through others.
fn makes_loop(waits: &HashMap<i64, Vec<i64>>, task: i64, deps: &[i64]) -> bool {
    let mut stack = deps.to_vec();
    let mut seen = std::collections::HashSet::new();
    while let Some(n) = stack.pop() {
        if n == task {
            return true;
        }
        if seen.insert(n) {
            stack.extend(waits.get(&n).into_iter().flatten());
        }
    }
    false
}

/// Check what a task should wait for: tasks of the same plan, not itself and
/// nothing that (through others) waits for it.
fn check_deps(tx: &Tx, plan_id: i64, task: i64, deps: &[i64]) -> Result<()> {
    if deps.is_empty() {
        return Ok(());
    }
    if deps.len() > MAX_DEPS {
        bail!("A task can wait for at most {MAX_DEPS} others.");
    }
    let known: i64 = tx.query_row(&format!("SELECT COUNT(*) FROM plan_tasks WHERE plan_id = ?1 AND id IN ({})", sql_list(deps)), [plan_id], |r| r.get(0))?;
    if deps.contains(&task) || known != deps.len() as i64 {
        bail!("A task can only wait for other tasks of the same plan.");
    }
    let mut waits: HashMap<i64, Vec<i64>> = HashMap::new();
    for (t, d) in tx.query_all(&format!("{DEPS} WHERE t.plan_id = ?1"), [plan_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        waits.entry(t).or_default().push(d);
    }
    if makes_loop(&waits, task, deps) {
        bail!("That would make tasks wait for each other in a loop.");
    }
    Ok(())
}

const DEPS: &str = "SELECT x.task_id, x.depends_on FROM plan_task_deps x JOIN plan_tasks t ON t.id = x.task_id";
const PEOPLE: &str = "SELECT x.task_id, x.user_id FROM plan_assignees x JOIN plan_tasks t ON t.id = x.task_id";

/// Deletes the cards `which` names, with who does them and what waits for
/// them. (Comments and attachments go by themselves.)
fn drop_cards(tx: &Tx, which: &str, id: i64) -> Result<()> {
    let cards = format!("(SELECT id FROM plan_tasks WHERE {which})");
    tx.execute(&format!("DELETE FROM plan_assignees WHERE task_id IN {cards}"), [id])?;
    tx.execute(&format!("DELETE FROM plan_task_deps WHERE task_id IN {cards} OR depends_on IN {cards}"), [id])?;
    tx.execute(&format!("DELETE FROM plan_tasks WHERE {which}"), [id])?;
    Ok(())
}

/// Numbers the rows of a table from 0 in the order given.
fn put_in_order(tx: &Tx, table: &str, ids: &[i64]) -> Result<()> {
    for (n, part) in ids.chunks(500).enumerate() {
        let places: String = part.iter().enumerate().map(|(i, id)| format!(" WHEN {id} THEN {}", n * 500 + i)).collect();
        tx.execute(&format!("UPDATE {table} SET pos = CASE id{places} END WHERE id IN ({})", sql_list(part)), params![])?;
    }
    Ok(())
}

impl Store {
    // ---------------------------------------------------------------- plans

    /// A new plan in a library, with one bucket named `first_bucket`.
    pub fn create_plan(&self, drive_id: i64, name: &str, first_bucket: &str, by: i64) -> Result<i64> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let (id, _) = new_plan(&tx, drive_id, name, first_bucket, by)?;
        tx.commit()?;
        Ok(id)
    }

    /// A plan's structure as a template; dates count from its earliest one.
    pub fn plan_as_template(&self, plan_id: i64) -> Result<Template> {
        let plan = self.plan(plan_id)?.ok_or(Refused("There is no such plan."))?;
        let (n, texts) = self.plan_size(plan_id)?;
        if n > MAX_TEMPLATE_CARDS as i64 || texts > MAX_TEMPLATE_BYTES as i64 {
            bail!(TOO_LARGE);
        }
        let cards = self.cards(plan_id)?;
        let anchor = cards.iter().flat_map(|c| [c.start, c.due]).flatten().min();
        let day = |ts: Option<i64>| -> Option<i64> { Some((ts?.saturating_sub(anchor?) as f64 / 86_400.0).round() as i64) };
        let buckets = self.buckets(plan_id)?;
        let mut held: HashMap<i64, Vec<&Card>> = HashMap::new();
        for c in &cards {
            held.entry(c.bucket_id).or_default().push(c);
        }
        // Positions of the tasks in template order, for dependencies.
        let places: HashMap<i64, usize> = buckets.iter().flat_map(|b| held.get(&b.id).into_iter().flatten()).enumerate().map(|(i, c)| (c.id, i)).collect();
        let as_template = |c: &&Card| TemplateCard {
            title: c.title.clone(),
            notes: c.notes.clone(),
            labels: c.labels.clone(),
            checklist: c.checklist.iter().map(|s| s.text.clone()).collect(),
            priority: c.priority,
            start_day: day(c.start),
            due_day: day(c.due),
            after: c.depends_on.iter().filter_map(|d| places.get(d).copied()).collect(),
        };
        let buckets = buckets.iter().map(|b| TemplateBucket { name: b.name.clone(), cards: held.get(&b.id).into_iter().flatten().map(as_template).collect() }).collect();
        Ok(Template { labels: plan.labels.to_vec(), buckets })
    }

    /// A new plan from a template; dates are counted from `start` (a Unix
    /// time, usually noon of the chosen day).
    pub fn create_plan_from_template(&self, drive_id: i64, name: &str, t: &Template, start: i64, by: i64) -> Result<i64> {
        t.check()?;
        if !can_be(start) {
            bail!(NO_DATE);
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let (id, first) = new_plan(&tx, drive_id, name, &t.buckets[0].name, by)?;
        put_labels(&tx, id, &t.labels)?;
        let mut new_ids: Vec<i64> = vec![0; t.buckets.iter().map(|b| b.cards.len()).sum()];
        let mut offset = 0;
        for (i, b) in t.buckets.iter().enumerate() {
            let bucket = if i == 0 { first } else { new_bucket(&tx, id, &b.name)? };
            // Cards are put on top one by one, so add them bottom first.
            for (j, c) in b.cards.iter().enumerate().rev() {
                let card = Card {
                    plan_id: id,
                    bucket_id: bucket,
                    title: c.title.clone(),
                    notes: c.notes.clone(),
                    labels: c.labels.clone(),
                    checklist: c.checklist.iter().map(|s| TaskStep { text: s.clone(), done: false }).collect(),
                    priority: c.priority,
                    start: c.start_day.map(|d| start + d * 86_400),
                    due: c.due_day.map(|d| start + d * 86_400),
                    ..Default::default()
                };
                new_ids[offset + j] = put_card(&tx, &card, by)?;
            }
            offset += b.cards.len();
        }
        // Dependencies once every task exists; broken ones are left out.
        let mut waits: HashMap<i64, Vec<i64>> = HashMap::new();
        for (c, task) in t.buckets.iter().flat_map(|b| &b.cards).zip(&new_ids) {
            let mut deps: Vec<i64> = c.after.iter().take(MAX_DEPS).filter_map(|p| new_ids.get(*p).copied()).filter(|d| d != task).collect();
            deps.sort_unstable();
            deps.dedup();
            if !makes_loop(&waits, *task, &deps) {
                put_deps(&tx, *task, &deps)?;
                waits.insert(*task, deps);
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn save_plan_template(&self, drive_id: i64, name: &str, t: &Template, by: i64) -> Result<i64> {
        t.check()?;
        let name: String = name.trim().chars().take(120).collect();
        if name.is_empty() {
            bail!("A template needs a name.");
        }
        let data = serde_json::to_string(t)?;
        if data.len() > MAX_TEMPLATE_BYTES {
            bail!(TOO_LARGE);
        }
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM plan_templates WHERE drive_id = ?1", [drive_id], |r| r.get(0))?;
        if n >= MAX_TEMPLATES {
            bail!("This library has too many templates.");
        }
        db.query_row(
            "INSERT INTO plan_templates (drive_id, name, data, created, created_by, counts) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![drive_id, &name, data, now(), by, serde_json::to_string(&t.counts())?],
            |r| r.get(0),
        )
    }

    /// Templates of the libraries someone is a member of.
    pub fn plan_templates(&self, user_id: i64) -> Result<Vec<TemplateInfo>> {
        const MINE: &str = "FROM plan_templates t JOIN drives d ON d.id = t.drive_id AND d.kind = 'library' JOIN drive_members m ON m.drive_id = t.drive_id AND m.user_id = ?1";
        // Templates saved by an earlier release: what they hold is noted now.
        let unknown: Vec<i64> = self.db_read().query_all(&format!("SELECT t.id {MINE} WHERE t.counts = ''"), [user_id], |r| r.get(0))?;
        for id in unknown {
            if let Some(t) = self.plan_template(id)? {
                self.db().execute("UPDATE plan_templates SET counts = ?2 WHERE id = ?1", params![id, serde_json::to_string(&t.template.counts())?])?;
            }
        }
        self.db_read().query_all(&format!("SELECT t.id, t.name, d.name, m.role, t.counts {MINE} ORDER BY d.name, d.id, LOWER(t.name), t.id"), [user_id], |r| {
            let role: String = r.get(3)?;
            Ok(TemplateInfo { id: r.get(0)?, name: r.get(1)?, library: r.get(2)?, can_delete: role == "owner" || role == "editor", counts: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default() })
        })
    }

    pub fn plan_template(&self, id: i64) -> Result<Option<SavedTemplate>> {
        self.db_read().query_opt("SELECT id, drive_id, name, data FROM plan_templates WHERE id = ?1", [id], |r| {
            Ok(SavedTemplate { id: r.get(0)?, drive_id: r.get(1)?, name: r.get(2)?, template: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default() })
        })
    }

    pub fn delete_plan_template(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM plan_templates WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn plan(&self, id: i64) -> Result<Option<Plan>> {
        self.db_read().query_row("SELECT id, drive_id, name, labels, created, created_by FROM plans WHERE id = ?1", [id], plan_from_row).optional()
    }

    /// Plans of every library the account is a member of.
    pub fn plans_for(&self, user_id: i64) -> Result<Vec<PlanInfo>> {
        self.db_read().query_all(
            "SELECT p.id, p.drive_id, p.name, p.labels, p.created, p.created_by, d.name, m.role, COALESCE(n.n_all, 0), COALESCE(n.n_open, 0), COALESCE(n.n_late, 0) FROM plans p \
             JOIN drives d ON d.id = p.drive_id JOIN drive_members m ON m.drive_id = p.drive_id AND m.user_id = ?1 \
             LEFT JOIN (SELECT t.plan_id, COUNT(*) AS n_all, CAST(SUM(CASE WHEN t.progress < 100 THEN 1 ELSE 0 END) AS BIGINT) AS n_open, \
                 CAST(SUM(CASE WHEN t.progress < 100 AND t.due < ?2 THEN 1 ELSE 0 END) AS BIGINT) AS n_late \
                 FROM drive_members x JOIN plans q ON q.drive_id = x.drive_id JOIN plan_tasks t ON t.plan_id = q.id WHERE x.user_id = ?1 GROUP BY t.plan_id) n ON n.plan_id = p.id \
             ORDER BY d.name, p.name, p.id",
            params![user_id, now()],
            |r| Ok(PlanInfo { plan: plan_from_row(r)?, library: r.get(6)?, role: r.get(7)?, total: r.get(8)?, open: r.get(9)?, late: r.get(10)? }),
        )
    }

    pub fn rename_plan(&self, id: i64, name: &str) -> Result<()> {
        self.db().execute("UPDATE plans SET name = ?1 WHERE id = ?2", params![clean_name(name, "Plan"), id])?;
        Ok(())
    }

    pub fn set_plan_labels(&self, id: i64, labels: &[String]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        put_labels(&tx, id, labels)?;
        tx.commit()
    }

    pub fn delete_plan(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        drop_cards(&tx, "plan_id = ?1", id)?;
        tx.execute("DELETE FROM plan_buckets WHERE plan_id = ?1", [id])?;
        tx.execute("DELETE FROM plans WHERE id = ?1", [id])?;
        tx.commit()
    }

    // -------------------------------------------------------------- buckets

    pub fn buckets(&self, plan_id: i64) -> Result<Vec<Bucket>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, pos FROM plan_buckets WHERE plan_id = ?1 ORDER BY pos, id")?;
        st.query_map([plan_id], |r| Ok(Bucket { id: r.get(0)?, name: r.get(1)?, pos: r.get(2)? }))
    }

    /// The plan a bucket belongs to.
    pub fn bucket_plan(&self, bucket_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT plan_id FROM plan_buckets WHERE id = ?1", [bucket_id], |r| r.get(0)).optional()
    }

    pub fn add_bucket(&self, plan_id: i64, name: &str) -> Result<i64> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let id = new_bucket(&tx, plan_id, name)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn rename_bucket(&self, id: i64, name: &str) -> Result<()> {
        self.db().execute("UPDATE plan_buckets SET name = ?1 WHERE id = ?2", params![clean_name(name, "Bucket"), id])?;
        Ok(())
    }

    /// Put a bucket at `index` among its plan's buckets.
    pub fn move_bucket(&self, id: i64, index: usize) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut ids: Vec<i64> =
            tx.query_all("SELECT id FROM plan_buckets WHERE plan_id = (SELECT plan_id FROM plan_buckets WHERE id = ?1) AND id <> ?1 ORDER BY pos, id", [id], |r| r.get(0))?;
        ids.insert(index.min(ids.len()), id);
        put_in_order(&tx, "plan_buckets", &ids)?;
        tx.commit()
    }

    /// Delete a bucket and its cards. A plan keeps at least one bucket.
    pub fn delete_bucket(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM plan_buckets WHERE plan_id = (SELECT plan_id FROM plan_buckets WHERE id = ?1)", [id], |r| r.get(0))?;
        if n == 1 {
            bail!("A plan needs at least one bucket.");
        }
        drop_cards(&tx, "bucket_id = ?1", id)?;
        tx.execute("DELETE FROM plan_buckets WHERE id = ?1", [id])?;
        tx.commit()
    }

    // ---------------------------------------------------------------- cards

    /// Adds to cards who does them and what they wait for: `which` says which
    /// tasks `t` to look at.
    fn complete(&self, mut cards: Vec<Card>, which: &str, id: i64) -> Result<Vec<Card>> {
        let places: HashMap<i64, usize> = cards.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let db = self.db_read();
        let mut each = |sql: &str, add: fn(&mut Card, i64)| -> Result<()> {
            for (task, other) in db.query_all(&format!("{sql} WHERE {which} ORDER BY 1, 2"), [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
                if let Some(c) = places.get(&task).and_then(|i| cards.get_mut(*i)) {
                    add(c, other);
                }
            }
            Ok(())
        };
        each(PEOPLE, |c, user| c.assignees.push(user))?;
        each(DEPS, |c, task| c.depends_on.push(task))?;
        Ok(cards)
    }

    /// How many tasks a plan has and how many bytes their texts are.
    pub fn plan_size(&self, plan_id: i64) -> Result<(i64, i64)> {
        self.db_read().query_row(&format!("SELECT COUNT(*), CAST(COALESCE(SUM({TEXT} + 200), 0) AS BIGINT) FROM plan_tasks WHERE plan_id = ?1"), [plan_id], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn cards(&self, plan_id: i64) -> Result<Vec<Card>> {
        let cards = self.db_read().query_all(&format!("SELECT {CARD_COLUMNS} FROM plan_tasks WHERE plan_id = ?1 ORDER BY bucket_id, pos, id"), [plan_id], card_from_row)?;
        self.complete(cards, "t.plan_id = ?1", plan_id)
    }

    pub fn card(&self, id: i64) -> Result<Option<Card>> {
        let card = self.db_read().query_all(&format!("SELECT {CARD_COLUMNS} FROM plan_tasks WHERE id = ?1"), [id], card_from_row)?;
        Ok(self.complete(card, "t.id = ?1", id)?.pop())
    }

    /// Create (`card.id == 0`) or update a card; returns its id. The bucket
    /// must belong to the card's plan. Completion time and person follow the
    /// progress.
    pub fn save_card(&self, card: &Card, by: i64) -> Result<i64> {
        let mut deps = card.depends_on.clone();
        deps.sort_unstable();
        deps.dedup();
        let mut db = self.db();
        let tx = db.transaction()?;
        let id = put_card(&tx, card, by)?;
        let before: Vec<i64> = tx.query_all("SELECT depends_on FROM plan_task_deps WHERE task_id = ?1 ORDER BY depends_on", [id], |r| r.get(0))?;
        if deps != before {
            check_deps(&tx, card.plan_id, id, &deps)?;
            tx.execute("DELETE FROM plan_task_deps WHERE task_id = ?1", [id])?;
            put_deps(&tx, id, &deps)?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Put a card into `bucket` at `index` (0 = top).
    pub fn move_card(&self, id: i64, bucket: i64, index: usize) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let n = tx.execute(
            "UPDATE plan_tasks SET bucket_id = ?1, updated = ?2 WHERE id = ?3 AND plan_id = (SELECT plan_id FROM plan_buckets WHERE id = ?1)",
            params![bucket, now(), id],
        )?;
        if n == 0 {
            bail!(OTHER_BUCKET);
        }
        let mut ids: Vec<i64> = tx.query_all("SELECT id FROM plan_tasks WHERE bucket_id = ?1 AND id <> ?2 ORDER BY pos, id", params![bucket, id], |r| r.get(0))?;
        ids.insert(index.min(ids.len()), id);
        put_in_order(&tx, "plan_tasks", &ids)?;
        tx.commit()
    }

    pub fn delete_card(&self, id: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        drop_cards(&tx, "id = ?1", id)?;
        tx.commit()
    }

    /// Cards assigned to an account, in plans of libraries it is still a
    /// member of: (card, plan name). The open ones, and those done since
    /// `done_since`.
    pub fn cards_assigned_to(&self, user_id: i64, done_since: Option<i64>) -> Result<Vec<(Card, String)>> {
        let shown = format!("(t.progress < 100 OR t.completed_at >= {})", done_since.unwrap_or(i64::MAX));
        let cols = CARD_COLUMNS.split(", ").map(|c| format!("t.{c}")).collect::<Vec<_>>().join(", ");
        let rows = self.db_read().query_all(
            &format!(
                "SELECT {cols}, p.name FROM plan_tasks t JOIN plan_assignees a ON a.task_id = t.id AND a.user_id = ?1 \
                 JOIN plans p ON p.id = t.plan_id JOIN drive_members m ON m.drive_id = p.drive_id AND m.user_id = ?1 \
                 WHERE {shown} ORDER BY t.due IS NULL, t.due, t.id LIMIT {MAX_ASSIGNED}"
            ),
            [user_id],
            |r| Ok((card_from_row(r)?, r.get::<_, String>(17)?)),
        )?;
        let (cards, names): (Vec<Card>, Vec<String>) = rows.into_iter().unzip();
        let cards = self.complete(cards, &format!("{shown} AND t.id IN (SELECT task_id FROM plan_assignees WHERE user_id = ?1)"), user_id)?;
        Ok(cards.into_iter().zip(names).collect())
    }
}

/// A comment on a card.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: i64,
    pub user_id: i64,
    pub author: String,
    pub body: String,
    pub created: i64,
}

/// A file of the plan's library or a web link attached to a card.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: i64,
    /// The library item, for files and documents.
    pub item_id: Option<i64>,
    /// `file`, `doc` or `link`.
    pub kind: String,
    pub name: String,
    pub url: String,
    pub size: i64,
    /// The collaborative document behind a `doc` item.
    pub doc_id: Option<i64>,
}

impl Store {
    pub fn plan_comments(&self, task_id: i64) -> Result<Vec<Comment>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT c.id, c.user_id, CASE WHEN u.name = '' THEN u.email ELSE u.name END, c.body, c.created FROM plan_comments c \
             JOIN users u ON u.id = c.user_id WHERE c.task_id = ?1 ORDER BY c.id",
        )?;
        st.query_map([task_id], |r| Ok(Comment { id: r.get(0)?, user_id: r.get(1)?, author: r.get(2)?, body: r.get(3)?, created: r.get(4)? }))
    }

    pub fn add_plan_comment(&self, task_id: i64, user_id: i64, body: &str) -> Result<i64> {
        let body: String = body.trim().chars().take(4000).collect();
        if body.is_empty() {
            bail!("The comment is empty.");
        }
        let db = self.db();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM plan_comments WHERE task_id = ?1", [task_id], |r| r.get(0))?;
        if n >= MAX_COMMENTS {
            bail!("This task can't take more comments.");
        }
        db.query_row(
            "INSERT INTO plan_comments (task_id, user_id, body, created) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![task_id, user_id, body, now()],
            |r| r.get(0),
        )
    }

    /// (card id, author id) of a comment.
    pub fn plan_comment(&self, id: i64) -> Result<Option<(i64, i64)>> {
        self.db_read().query_row("SELECT task_id, user_id FROM plan_comments WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }

    pub fn delete_plan_comment(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM plan_comments WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn plan_attachments(&self, task_id: i64) -> Result<Vec<Attachment>> {
        let db = self.db_read();
        let st = db.prepare(
            "SELECT a.id, a.item_id, COALESCE(i.kind, 'link'), CASE WHEN a.item_id IS NULL THEN a.name ELSE i.name END, a.url, COALESCE(i.size, 0), i.doc_id \
             FROM plan_attachments a LEFT JOIN drive_items i ON i.id = a.item_id WHERE a.task_id = ?1 AND (a.item_id IS NULL OR i.trashed = 0) ORDER BY a.id",
        )?;
        st.query_map([task_id], |r| Ok(Attachment { id: r.get(0)?, item_id: r.get(1)?, kind: r.get(2)?, name: r.get(3)?, url: r.get(4)?, size: r.get(5)?, doc_id: r.get(6)? }))
    }

    /// Attach a library item (`item`) or a web link (`url`, `name`).
    pub fn add_plan_attachment(&self, task_id: i64, item: Option<i64>, url: &str, name: &str, by: i64) -> Result<i64> {
        let db = self.db();
        let count: i64 = db.query_row("SELECT COUNT(*) FROM plan_attachments WHERE task_id = ?1", [task_id], |r| r.get(0))?;
        if count >= 30 {
            bail!("A task can have at most 30 attachments.");
        }
        if let Some(i) = item {
            let dup: Option<i64> = db.query_row("SELECT id FROM plan_attachments WHERE task_id = ?1 AND item_id = ?2", params![task_id, i], |r| r.get(0)).optional()?;
            if let Some(d) = dup {
                return Ok(d);
            }
        }
        let name: String = name.trim().chars().take(200).collect();
        db.query_row(
            "INSERT INTO plan_attachments (task_id, item_id, url, name, created, created_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![task_id, item, url.trim(), name, now(), by],
            |r| r.get(0),
        )
    }

    /// The card an attachment belongs to.
    pub fn plan_attachment_task(&self, id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT task_id FROM plan_attachments WHERE id = ?1", [id], |r| r.get(0)).optional()
    }

    pub fn delete_plan_attachment(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM plan_attachments WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Comment and attachment counts per card of a plan.
    pub fn plan_card_counts(&self, plan_id: i64) -> Result<HashMap<i64, (i64, i64)>> {
        let db = self.db_read();
        let mut out: HashMap<i64, (i64, i64)> = HashMap::new();
        let st = db.prepare("SELECT c.task_id, COUNT(*) FROM plan_comments c JOIN plan_tasks t ON t.id = c.task_id WHERE t.plan_id = ?1 GROUP BY c.task_id")?;
        for (t, n) in st.query_map([plan_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            out.entry(t).or_default().0 = n;
        }
        let st = db.prepare("SELECT a.task_id, COUNT(*) FROM plan_attachments a JOIN plan_tasks t ON t.id = a.task_id WHERE t.plan_id = ?1 GROUP BY a.task_id")?;
        for (t, n) in st.query_map([plan_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            out.entry(t).or_default().1 = n;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn plans_have_limits() {
        let (app, user) = App::test();
        let s = &app.store;
        let lib = s.create_library(user.id, "Marketing").unwrap();
        let plan = s.create_plan(lib, "Messe", "Ideen", user.id).unwrap();
        let bucket = s.buckets(plan).unwrap()[0].id;
        let card = |notes: usize| Card { plan_id: plan, bucket_id: bucket, title: "T".into(), notes: "x".repeat(notes), ..Default::default() };
        // The texts together, and a card may always get shorter.
        let mut ids = Vec::new();
        while let Ok(id) = s.save_card(&card(20_000), user.id) {
            ids.push(id);
        }
        assert_eq!(ids.len() as i64, MAX_PLAN_BYTES / 20_003);
        s.save_card(&Card { id: ids[0], ..card(19_000) }, user.id).unwrap();
        assert!(s.save_card(&card(21_000), user.id).is_err());
        // Days no calendar has.
        assert!(s.save_card(&Card { due: Some(i64::MAX), ..card(1) }, user.id).is_err());
        let t = Template { buckets: vec![TemplateBucket { name: "A".into(), cards: vec![TemplateCard { due_day: Some(3), ..Default::default() }] }], ..Default::default() };
        assert!(s.create_plan_from_template(lib, "X", &t, i64::MAX - 5, user.id).is_err());
        assert_eq!(s.plans_for(user.id).unwrap().len(), 1);
        // Their number.
        let other = s.create_plan(lib, "Voll", "A", user.id).unwrap();
        let bucket = s.buckets(other).unwrap()[0].id;
        let fill = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?3) SELECT ?1, ?2, 'x', 1, 1, 1 FROM n";
        s.db().execute(&format!("INSERT INTO plan_tasks (plan_id, bucket_id, title, created, created_by, updated) {fill}"), params![other, bucket, MAX_CARDS]).unwrap();
        assert!(s.save_card(&Card { plan_id: other, bucket_id: bucket, title: "Y".into(), ..Default::default() }, user.id).is_err());
        assert!(s.plan_as_template(other).is_err());
        // Moving one numbers them all, in one step.
        let last = s.cards(other).unwrap().last().unwrap().id;
        s.move_card(last, bucket, 0).unwrap();
        let cards = s.cards(other).unwrap();
        assert_eq!((cards[0].id, cards.iter().map(|c| c.pos).collect::<Vec<_>>()), (last, (0..MAX_CARDS).collect::<Vec<_>>()));
        assert_eq!(s.plans_for(user.id).unwrap().iter().map(|p| p.total).collect::<Vec<_>>(), [ids.len() as i64, MAX_CARDS]);
    }

    #[test]
    fn plans_buckets_and_cards() {
        let (app, user) = App::test();
        let s = &app.store;
        let anna = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let lib = s.create_library(user.id, "Marketing").unwrap();
        s.set_drive_member(lib, anna.id, crate::cloud::Role::Editor).unwrap();
        let plan = s.create_plan(lib, "  Messe 2027 ", "Ideen", user.id).unwrap();
        assert_eq!(s.plan(plan).unwrap().unwrap().name, "Messe 2027");
        let todo = s.buckets(plan).unwrap()[0].id;
        let doing = s.add_bucket(plan, "In Arbeit").unwrap();
        assert_eq!(s.plans_for(anna.id).unwrap()[0].library, "Marketing");

        let mut c = Card { plan_id: plan, bucket_id: todo, title: "Stand buchen".into(), assignees: vec![anna.id, anna.id], labels: vec![1, 9, 1], priority: 9, progress: 30, ..Default::default() };
        let a = s.save_card(&c, user.id).unwrap();
        c.title = "Flyer".into();
        c.assignees = vec![];
        let b = s.save_card(&c, user.id).unwrap();
        let cards = s.cards(plan).unwrap();
        // New cards go on top.
        assert_eq!(cards.iter().map(|x| x.id).collect::<Vec<_>>(), vec![b, a]);
        let first = s.card(a).unwrap().unwrap();
        assert_eq!((first.assignees.clone(), first.labels.clone(), first.priority, first.progress), (vec![anna.id], vec![1], 3, 50));
        assert_eq!(s.cards_assigned_to(anna.id, None).unwrap()[0].1, "Messe 2027");

        // Done records when and who; the card leaves "assigned to me".
        let mut done = first.clone();
        done.progress = 100;
        s.save_card(&done, anna.id).unwrap();
        let d = s.card(a).unwrap().unwrap();
        assert_eq!(d.completed_by, Some(anna.id));
        assert!(s.cards_assigned_to(anna.id, None).unwrap().is_empty());

        // Moving between buckets and within one.
        s.move_card(b, doing, 0).unwrap();
        s.move_card(a, doing, 5).unwrap();
        let order: Vec<i64> = s.cards(plan).unwrap().into_iter().filter(|x| x.bucket_id == doing).map(|x| x.id).collect();
        assert_eq!(order, vec![b, a]);
        s.move_card(a, doing, 0).unwrap();
        let order: Vec<i64> = s.cards(plan).unwrap().into_iter().filter(|x| x.bucket_id == doing).map(|x| x.id).collect();
        assert_eq!(order, vec![a, b]);
        s.move_bucket(doing, 0).unwrap();
        assert_eq!(s.buckets(plan).unwrap()[0].id, doing);

        // A card can't be put into another plan's bucket.
        let other = s.create_plan(lib, "Other", "X", user.id).unwrap();
        let ob = s.buckets(other).unwrap()[0].id;
        assert!(s.move_card(a, ob, 0).is_err());
        assert!(s.save_card(&Card { plan_id: plan, bucket_id: ob, title: "x".into(), ..Default::default() }, user.id).is_err());

        // Comments and attachments go with the card.
        let cm = s.add_plan_comment(a, anna.id, "  Done by Friday? ").unwrap();
        assert!(s.add_plan_comment(a, anna.id, "  ").is_err());
        assert_eq!(s.plan_comments(a).unwrap()[0].body, "Done by Friday?");
        assert_eq!(s.plan_comment(cm).unwrap(), Some((a, anna.id)));
        let file = s.create_drive_file(lib, None, "brief.pdf", 10, "application/pdf", user.id).unwrap();
        s.add_plan_attachment(a, Some(file), "", "", user.id).unwrap();
        assert_eq!(s.add_plan_attachment(a, Some(file), "", "", user.id).unwrap(), s.plan_attachments(a).unwrap()[0].id);
        s.add_plan_attachment(a, None, "https://example.com/x", "Site", user.id).unwrap();
        let att = s.plan_attachments(a).unwrap();
        assert_eq!((att[0].name.as_str(), att[0].kind.as_str(), att[1].kind.as_str()), ("brief.pdf", "file", "link"));
        assert_eq!(s.plan_card_counts(plan).unwrap().get(&a), Some(&(1, 2)));
        s.trash_item(file, user.id).unwrap();
        assert_eq!(s.plan_attachments(a).unwrap().len(), 1);

        // Labels, bucket and plan deletion.
        s.set_plan_labels(plan, &["Druck".into(), " Online ".into()]).unwrap();
        assert_eq!(s.plan(plan).unwrap().unwrap().labels, vec!["Druck", "Online", "", "", "", ""]);
        s.delete_bucket(doing).unwrap();
        assert!(s.cards(plan).unwrap().is_empty());
        assert!(s.delete_bucket(todo).is_err());
        s.delete_plan(plan).unwrap();
        assert!(s.plan(plan).unwrap().is_none());
        assert_eq!(s.plans_for(user.id).unwrap().len(), 1);
    }
}
