//! Pivot tables of spreadsheets, as the editor keeps them.
//!
//! In the text form a pivot table is a `P` line: sheet id (where it stands),
//! pivot id and a JSON object:
//!
//! - `src`: the sheet id of the data, `a`: its area `[r1, c1, r2, c2]`
//!   (headings in the first row);
//! - `at`: the table's top left cell `[row, col]`, `n`: its size `[rows, cols]`
//!   as last laid out;
//! - `rows`: the column (offset in the area) whose values make the rows,
//!   `cols` (optional) the one whose values make the columns, `val` the one
//!   summarised with `fn`: `sum`, `count`, `average`, `max` or `min`;
//! - `dn`, `rh`, `ch`, `gt`: captions of the data field, the row and column
//!   headings and the grand totals;
//! - `x`: the part the table came from in the file.
//!
//! The editor lays the table out in cells itself (values, refreshed when
//! asked). Writing turns each table into a real pivot table of the file: a
//! pivot cache over the data area (`refreshOnLoad`, no saved records) and a
//! pivot table part with its fields, items and location, so Excel and
//! LibreOffice treat it as one and can refresh it.
//!
//! A document that starts with `O pivots` took the file's pivot tables over
//! (only when each of them is of this simple kind: one row field, at most
//! one column field, one data field over a worksheet area). A table whose
//! line is unchanged stays as it is; a changed or deleted one is taken out
//! of its sheet, and a changed one written anew. Without `O pivots` the
//! file's pivot tables stay as they are.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde_json::{json, Value};

use crate::sheetchart::{add_rel, free_name, free_rid};
use crate::sheetfile::{cell_name, part_path, parse_ref, typed_value, Book, NewChart};
use crate::xlsxkeep::{rels_of, rels_path};
use crate::xml::{escape as x, Node};
use crate::zipread::Archive;

const FUNCS: [&str; 5] = ["sum", "count", "average", "max", "min"];
const PIVOT_TABLE_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml";
const PIVOT_CACHE_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml";

/// A value of the data: number or text.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    N(f64),
    S(String),
}

impl Item {
    fn key(&self) -> String {
        match self {
            Item::N(n) => format!("n{n}"),
            Item::S(s) => format!("s{}", s.to_lowercase()),
        }
    }
}

fn sort_items(items: &mut [Item]) {
    items.sort_by(|a, b| match (a, b) {
        (Item::N(x), Item::N(y)) => x.total_cmp(y),
        (Item::N(_), Item::S(_)) => std::cmp::Ordering::Less,
        (Item::S(_), Item::N(_)) => std::cmp::Ordering::Greater,
        (Item::S(x), Item::S(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
    });
}

/// A pivot table's spec, read from its JSON.
#[derive(Debug, Clone)]
struct Spec {
    src: String,
    area: (u32, u32, u32, u32),
    at: (u32, u32),
    rows: u32,
    cols: Option<u32>,
    val: u32,
    func: String,
    dn: String,
    rh: String,
    ch: String,
    gt: String,
}

fn spec_of(v: &Value) -> Option<Spec> {
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).map(|x| x as u32);
    let a = v.get("a")?.as_array()?;
    let at = v.get("at")?.as_array()?;
    let area = (n(a.first())?, n(a.get(1))?, n(a.get(2))?, n(a.get(3))?);
    if area.2 <= area.0 || area.3 < area.1 || area.3 - area.1 > 16_383 || area.2 - area.0 > 1_048_575 {
        return None;
    }
    let width = area.3 - area.1;
    let s = |k: &str, d: &str| v.get(k).and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(d).to_string();
    let func = s("fn", "sum");
    let spec = Spec {
        src: v.get("src")?.as_str()?.to_string(),
        area,
        at: (n(at.first())?, n(at.get(1))?),
        rows: n(v.get("rows")).filter(|c| *c <= width)?,
        cols: n(v.get("cols")).filter(|c| *c <= width),
        val: n(v.get("val")).filter(|c| *c <= width)?,
        func: if FUNCS.contains(&func.as_str()) { func } else { "sum".into() },
        dn: s("dn", ""),
        rh: s("rh", "Row Labels"),
        ch: s("ch", "Column Labels"),
        gt: s("gt", "Grand Total"),
    };
    if spec.cols == Some(spec.rows) {
        return None;
    }
    Some(spec)
}

fn value_at(book: &Book, values: &HashMap<String, HashMap<String, Value>>, sid: &str, r: u32, c: u32) -> Option<Item> {
    let sheet = book.sheets.iter().find(|s| s.id == sid)?;
    let v = match values.get(sid).and_then(|m| m.get(&cell_name(r, c))) {
        Some(v) => v.clone(),
        None => {
            let raw = &sheet.cells.get(&(r, c))?.raw;
            if raw.starts_with('=') {
                return None;
            }
            typed_value(raw)?
        }
    };
    match v {
        Value::Number(n) => n.as_f64().map(Item::N),
        Value::String(s) if !s.is_empty() => Some(Item::S(s)),
        Value::Bool(b) => Some(Item::S(if b { "TRUE" } else { "FALSE" }.into())),
        _ => None,
    }
}

/// A pivot table worked out from the data.
struct Table {
    names: Vec<String>,
    row_items: Vec<Item>,
    col_items: Vec<Item>,
    /// Values of the source columns (for the cache's shared items).
    rows_total: usize,
    numbers: (f64, f64, bool),
}

fn work_out(book: &Book, values: &HashMap<String, HashMap<String, Value>>, sp: &Spec) -> Table {
    let (r1, c1, r2, c2) = sp.area;
    let mut names: Vec<String> = Vec::new();
    for c in c1..=c2 {
        let base = match value_at(book, values, &sp.src, r1, c) {
            Some(Item::S(s)) => s,
            Some(Item::N(n)) => num(n),
            None => format!("Column{}", c - c1 + 1),
        };
        let mut name = base.clone();
        let mut k = 2;
        while names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            name = format!("{base}{k}");
            k += 1;
        }
        names.push(name);
    }
    let mut row_items: Vec<Item> = Vec::new();
    let mut col_items: Vec<Item> = Vec::new();
    let mut seen_r = HashSet::new();
    let mut seen_c = HashSet::new();
    let mut recs = 0;
    let mut numbers = (f64::INFINITY, f64::NEG_INFINITY, false);
    for r in r1 + 1..=r2 {
        let Some(rk) = value_at(book, values, &sp.src, r, c1 + sp.rows) else { continue };
        let ck = match sp.cols {
            Some(cc) => match value_at(book, values, &sp.src, r, c1 + cc) {
                Some(v) => Some(v),
                None => continue,
            },
            None => None,
        };
        let v = value_at(book, values, &sp.src, r, c1 + sp.val);
        if let Some(Item::N(n)) = &v {
            numbers = (numbers.0.min(*n), numbers.1.max(*n), true);
        }
        if seen_r.insert(rk.key()) {
            row_items.push(rk);
        }
        if let Some(c) = ck
            && seen_c.insert(c.key())
        {
            col_items.push(c);
        }
        recs += 1;
    }
    sort_items(&mut row_items);
    sort_items(&mut col_items);
    Table { names, row_items, col_items, rows_total: recs, numbers }
}

fn num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

fn item_xml(it: &Item) -> String {
    match it {
        Item::N(n) => format!("<n v=\"{}\"/>", num(*n)),
        Item::S(s) => format!("<s v=\"{}\"/>", x(s)),
    }
}

fn shared_items(items: &[Item]) -> String {
    let all_num = !items.is_empty() && items.iter().all(|i| matches!(i, Item::N(_)));
    let attrs = if all_num {
        let lo = items.iter().filter_map(|i| if let Item::N(n) = i { Some(*n) } else { None }).fold(f64::INFINITY, f64::min);
        let hi = items.iter().filter_map(|i| if let Item::N(n) = i { Some(*n) } else { None }).fold(f64::NEG_INFINITY, f64::max);
        let int = items.iter().all(|i| matches!(i, Item::N(n) if n.fract() == 0.0));
        format!(" containsSemiMixedTypes=\"0\" containsString=\"0\" containsNumber=\"1\"{} minValue=\"{}\" maxValue=\"{}\"", if int { " containsInteger=\"1\"" } else { "" }, num(lo), num(hi))
    } else if items.iter().any(|i| matches!(i, Item::N(_))) {
        " containsMixedTypes=\"1\" containsNumber=\"1\"".to_string()
    } else {
        String::new()
    };
    format!("<sharedItems{attrs} count=\"{}\">{}</sharedItems>", items.len(), items.iter().map(item_xml).collect::<String>())
}

fn cache_xml(book: &Book, sp: &Spec, t: &Table) -> String {
    let src_name = book.sheets.iter().find(|s| s.id == sp.src).map(|s| s.name.clone()).unwrap_or_default();
    let (r1, c1, r2, c2) = sp.area;
    let mut fields = String::new();
    for (i, name) in t.names.iter().enumerate() {
        let i = i as u32;
        let items = if i == sp.rows {
            shared_items(&t.row_items)
        } else if Some(i) == sp.cols {
            shared_items(&t.col_items)
        } else if i == sp.val && t.numbers.2 {
            format!("<sharedItems containsString=\"0\" containsBlank=\"1\" containsNumber=\"1\" minValue=\"{}\" maxValue=\"{}\"/>", num(t.numbers.0), num(t.numbers.1))
        } else {
            "<sharedItems/>".to_string()
        };
        fields.push_str(&format!("<cacheField name=\"{}\" numFmtId=\"0\">{items}</cacheField>", x(name)));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<pivotCacheDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" saveData=\"0\" refreshOnLoad=\"1\" createdVersion=\"6\" refreshedVersion=\"6\" minRefreshableVersion=\"3\" recordCount=\"{}\"><cacheSource type=\"worksheet\"><worksheetSource ref=\"{}:{}\" sheet=\"{}\"/></cacheSource><cacheFields count=\"{}\">{fields}</cacheFields></pivotCacheDefinition>",
        t.rows_total,
        cell_name(r1, c1),
        cell_name(r2, c2),
        x(&src_name),
        t.names.len()
    )
}

/// Rows and columns the table takes.
fn size_of(sp: &Spec, t: &Table) -> (u32, u32) {
    match sp.cols {
        None => (t.row_items.len() as u32 + 2, 2),
        Some(_) => (t.row_items.len() as u32 + 3, t.col_items.len() as u32 + 2),
    }
}

fn data_name(sp: &Spec, t: &Table) -> String {
    if !sp.dn.is_empty() {
        return sp.dn.clone();
    }
    let f = match sp.func.as_str() {
        "count" => "Count",
        "average" => "Average",
        "max" => "Max",
        "min" => "Min",
        _ => "Sum",
    };
    format!("{f} of {}", t.names.get(sp.val as usize).cloned().unwrap_or_default())
}

fn table_xml(sp: &Spec, t: &Table, name: &str, cache_id: u32) -> String {
    let (h, w) = size_of(sp, t);
    let (r0, c0) = sp.at;
    let location = format!(
        "<location ref=\"{}:{}\" firstHeaderRow=\"1\" firstDataRow=\"{}\" firstDataCol=\"1\"/>",
        cell_name(r0, c0),
        cell_name(r0 + h - 1, c0 + w - 1),
        if sp.cols.is_some() { 2 } else { 1 }
    );
    let axis_items = |n: usize| format!("<items count=\"{}\">{}<item t=\"default\"/></items>", n + 1, (0..n).map(|i| format!("<item x=\"{i}\"/>")).collect::<String>());
    let mut fields = String::new();
    for i in 0..t.names.len() as u32 {
        if i == sp.rows {
            fields.push_str(&format!("<pivotField axis=\"axisRow\" showAll=\"0\">{}</pivotField>", axis_items(t.row_items.len())));
        } else if Some(i) == sp.cols {
            fields.push_str(&format!("<pivotField axis=\"axisCol\" showAll=\"0\">{}</pivotField>", axis_items(t.col_items.len())));
        } else if i == sp.val {
            fields.push_str("<pivotField dataField=\"1\" showAll=\"0\"/>");
        } else {
            fields.push_str("<pivotField showAll=\"0\"/>");
        }
    }
    let line_items = |n: usize| {
        let mut s = if n == 0 { String::new() } else { "<i><x/></i>".to_string() };
        for i in 1..n {
            s.push_str(&format!("<i><x v=\"{i}\"/></i>"));
        }
        s.push_str("<i t=\"grand\"><x/></i>");
        s
    };
    let row_items = format!("<rowFields count=\"1\"><field x=\"{}\"/></rowFields><rowItems count=\"{}\">{}</rowItems>", sp.rows, t.row_items.len() + 1, line_items(t.row_items.len()));
    let col_part = match sp.cols {
        Some(c) => format!("<colFields count=\"1\"><field x=\"{c}\"/></colFields><colItems count=\"{}\">{}</colItems>", t.col_items.len() + 1, line_items(t.col_items.len())),
        None => "<colItems count=\"1\"><i/></colItems>".to_string(),
    };
    let subtotal = if sp.func == "sum" { String::new() } else { format!(" subtotal=\"{}\"", sp.func) };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<pivotTableDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" name=\"{}\" cacheId=\"{cache_id}\" applyNumberFormats=\"0\" applyBorderFormats=\"0\" applyFontFormats=\"0\" applyPatternFormats=\"0\" applyAlignmentFormats=\"0\" applyWidthHeightFormats=\"1\" dataCaption=\"Values\" grandTotalCaption=\"{}\" updatedVersion=\"6\" minRefreshableVersion=\"3\" useAutoFormatting=\"1\" itemPrintTitles=\"1\" createdVersion=\"6\" indent=\"0\" outline=\"1\" outlineData=\"1\" multipleFieldFilters=\"0\" rowHeaderCaption=\"{}\"{}>{location}<pivotFields count=\"{}\">{fields}</pivotFields>{row_items}{col_part}<dataFields count=\"1\"><dataField name=\"{}\" fld=\"{}\"{subtotal} baseField=\"0\" baseItem=\"0\"/></dataFields><pivotTableStyleInfo name=\"PivotStyleLight16\" showRowHeaders=\"1\" showColHeaders=\"1\" showRowStripes=\"0\" showColStripes=\"0\" showLastColumn=\"1\"/></pivotTableDefinition>",
        x(name),
        x(&sp.gt),
        x(&sp.rh),
        if sp.cols.is_some() { format!(" colHeaderCaption=\"{}\"", x(&sp.ch)) } else { String::new() },
        t.names.len(),
        x(&data_name(sp, t)),
        sp.val
    )
}

// ---------------------------------------------------------------- reading

/// The file's pivot tables: (sheet part, pivot table part, cache part, the
/// table read as a spec when it is of the simple kind).
fn file_tables(zip: &Archive) -> Vec<(String, String, Option<String>, Option<Value>)> {
    let mut out = Vec::new();
    let Ok(Some(wb)) = zip.text("xl/workbook.xml") else { return out };
    let Ok(wbn) = Node::parse(&wb) else { return out };
    let wb_rels = zip.text("xl/_rels/workbook.xml.rels").ok().flatten().map(|r| rels_of(&r)).unwrap_or_default();
    // Sheet parts in order, with their names; sheet ids are "1".."n" in that order.
    let mut sheets: Vec<(String, String)> = Vec::new();
    if let Some(root) = wbn.children.first()
        && let Some(list) = root.child("sheets")
    {
        for s in list.children_named("sheet") {
            let Some(rid) = s.attr("id") else { continue };
            if let Some((_, _, t)) = wb_rels.iter().find(|(i, _, _)| i == rid) {
                sheets.push((part_path("xl/workbook.xml", t), s.attr("name").unwrap_or("").to_string()));
            }
        }
    }
    for (part, _) in &sheets {
        let Ok(Some(rx)) = zip.text(&rels_path(part)) else { continue };
        for (_, ty, target) in rels_of(&rx) {
            if !ty.ends_with("/pivotTable") {
                continue;
            }
            let tp = part_path(part, &target);
            let cache = zip.text(&rels_path(&tp)).ok().flatten().and_then(|r| rels_of(&r).into_iter().find(|(_, t, _)| t.ends_with("/pivotCacheDefinition")).map(|(_, _, t)| part_path(&tp, &t)));
            let spec = cache.as_ref().and_then(|c| simple_spec(zip, &tp, c, &sheets));
            out.push((part.clone(), tp, cache, spec));
        }
    }
    out
}

fn simple_spec(zip: &Archive, table: &str, cache: &str, sheets: &[(String, String)]) -> Option<Value> {
    let t = Node::parse(&zip.text(table).ok()??).ok()?;
    let t = t.children.first()?;
    let c = Node::parse(&zip.text(cache).ok()??).ok()?;
    let c = c.children.first()?;
    let src = c.child("cacheSource")?;
    if src.attr("type") != Some("worksheet") {
        return None;
    }
    let ws = src.child("worksheetSource")?;
    let sheet_name = ws.attr("sheet")?;
    let (a, b) = ws.attr("ref")?.split_once(':')?;
    let ((r1, c1), (r2, c2)) = (parse_ref(a)?, parse_ref(b)?);
    let src_id = sheets.iter().position(|(_, n)| n == sheet_name)? + 1;
    let loc = t.child("location")?;
    let (la, _) = loc.attr("ref")?.split_once(':').or_else(|| loc.attr("ref").map(|r| (r, r)))?;
    let (lr, lc) = parse_ref(la)?;
    let (lb, _) = loc.attr("ref").and_then(|r| r.split_once(':')).map(|(_, b)| (b, ())).unwrap_or((la, ()));
    let (lr2, lc2) = parse_ref(lb)?;
    if t.child("pageFields").is_some() || t.child("filters").is_some() {
        return None;
    }
    let fields = |n: &str| -> Option<Vec<i64>> { Some(t.child(n).map(|f| f.children_named("field").filter_map(|x| x.attr("x")?.parse().ok()).collect()).unwrap_or_default()) };
    let rows = fields("rowFields")?;
    let cols = fields("colFields")?;
    let data: Vec<&Node> = t.child("dataFields").map(|d| d.children_named("dataField").collect()).unwrap_or_default();
    if rows.len() != 1 || cols.len() > 1 || cols.first().is_some_and(|c| *c < 0) || data.len() != 1 || rows[0] < 0 {
        return None;
    }
    let func = data[0].attr("subtotal").unwrap_or("sum");
    if !FUNCS.contains(&func) || data[0].attr("showDataAs").is_some() {
        return None;
    }
    let width = (c2 - c1) as i64;
    let val: i64 = data[0].attr("fld")?.parse().ok()?;
    if rows[0] > width || val > width || cols.first().is_some_and(|c| *c > width) {
        return None;
    }
    let mut spec = json!({
        "src": src_id.to_string(),
        "a": [r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)],
        "at": [lr, lc],
        "n": [lr2 - lr + 1, lc2 - lc + 1],
        "rows": rows[0],
        "val": val,
        "fn": func,
        "dn": data[0].attr("name").unwrap_or(""),
        "rh": t.attr("rowHeaderCaption").unwrap_or("Row Labels"),
        "gt": t.attr("grandTotalCaption").unwrap_or("Grand Total"),
        "x": table,
    });
    if let Some(c) = cols.first() {
        spec["cols"] = json!(c);
        spec["ch"] = json!(t.attr("colHeaderCaption").unwrap_or("Column Labels"));
    }
    Some(spec)
}

/// Whether the editor can take the file's pivot tables over: each is of the
/// simple kind.
pub fn can_own(data: &[u8]) -> bool {
    let Ok(zip) = Archive::open(data) else { return false };
    file_tables(&zip).iter().all(|(_, _, _, s)| s.is_some())
}

/// The file's pivot tables by sheet id, as `P` lines hold them.
pub fn file_pivots(data: &[u8]) -> HashMap<String, Vec<NewChart>> {
    let mut out: HashMap<String, Vec<NewChart>> = HashMap::new();
    let Ok(zip) = Archive::open(data) else { return out };
    let order: Vec<String> = sheet_parts(&zip);
    for (k, (sheet, _, _, spec)) in file_tables(&zip).into_iter().enumerate() {
        let (Some(spec), Some(pos)) = (spec, order.iter().position(|p| *p == sheet)) else { continue };
        out.entry((pos + 1).to_string()).or_default().push(NewChart { id: format!("f{}", k + 1), spec });
    }
    out
}

fn sheet_parts(zip: &Archive) -> Vec<String> {
    let Ok(Some(wb)) = zip.text("xl/workbook.xml") else { return Vec::new() };
    let wb_rels = zip.text("xl/_rels/workbook.xml.rels").ok().flatten().map(|r| rels_of(&r)).unwrap_or_default();
    let Ok(n) = Node::parse(&wb) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(list) = n.children.first().and_then(|r| r.child("sheets")) {
        for s in list.children_named("sheet") {
            if let Some((_, _, t)) = s.attr("id").and_then(|rid| wb_rels.iter().find(|(i, _, _)| i == rid)) {
                out.push(part_path("xl/workbook.xml", t));
            }
        }
    }
    out
}

// ---------------------------------------------------------------- writing

fn current(zip: &Archive, changed: &BTreeMap<String, String>, name: &str) -> Option<String> {
    changed.get(name).cloned().or_else(|| zip.text(name).ok().flatten())
}

/// A relationships part without the relationship `id`.
fn without_rel(rels: &str, id: &str) -> String {
    let mut out = rels.to_string();
    let needle = format!("Id=\"{id}\"");
    let mut from = 0;
    while let Some(p) = out[from..].find("<Relationship").map(|p| p + from) {
        let end = out[p..].find('>').map(|e| p + e + 1).unwrap_or(out.len());
        let elem_end = if out[p..end].ends_with("/>") { end } else { out[end..].find("</Relationship>").map(|e| end + e + 15).unwrap_or(end) };
        if out[p..end].contains(&needle) {
            out.replace_range(p..elem_end, "");
            break;
        }
        from = end;
    }
    out
}

/// Put the editor's pivot tables of the sheets (`(sheet id, sheet part)`)
/// into the package being written, and take changed or deleted ones of the
/// file out.
pub(crate) fn write_pivots(zip: &Archive, changed: &mut BTreeMap<String, String>, dropped: &mut HashSet<String>, book: &Book, values: &HashMap<String, HashMap<String, Value>>, parts: &[(String, String)]) -> Result<()> {
    let wanted: Vec<(&str, &NewChart)> = book.sheets.iter().flat_map(|s| s.pivots.iter().map(move |p| (s.id.as_str(), p))).collect();
    let mut keep: HashSet<String> = HashSet::new();
    let mut gone: Vec<String> = Vec::new();
    if book.own_pivots {
        for (sheet, table, _, spec) in file_tables(zip) {
            let Some(spec) = spec else { continue };
            let sid = parts.iter().find(|(_, p)| *p == sheet).map(|(s, _)| s.as_str());
            if wanted.iter().any(|(s, p)| Some(*s) == sid && p.spec == spec) {
                keep.insert(table);
                continue;
            }
            // Changed or deleted: out of its sheet.
            let rels_name = rels_path(&sheet);
            if let Some(rx) = current(zip, changed, &rels_name) {
                for (id, ty, target) in rels_of(&rx) {
                    if ty.ends_with("/pivotTable") && part_path(&sheet, &target) == table {
                        changed.insert(rels_name.clone(), without_rel(&rx, &id));
                    }
                }
            }
            dropped.insert(table.clone());
            dropped.insert(rels_path(&table));
            gone.push(table);
        }
    }
    // New ones (and changed ones of the file, written anew).
    let mut workbook = current(zip, changed, "xl/workbook.xml").unwrap_or_default();
    let mut wb_rels = current(zip, changed, "xl/_rels/workbook.xml.rels");
    let mut types: Vec<(String, &str)> = Vec::new();
    let mut next_cache = {
        let mut m = 0;
        let mut from = 0;
        while let Some(p) = workbook[from..].find("cacheId=\"").map(|p| p + from + 9) {
            m = m.max(workbook[p..].split('"').next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0));
            from = p;
        }
        m + 1
    };
    let mut caches = String::new();
    let mut count = 0;
    for (sid, p) in &wanted {
        if p.spec.get("x").and_then(Value::as_str).is_some_and(|t| keep.contains(t)) {
            continue;
        }
        let Some(sp) = spec_of(&p.spec) else { continue };
        if !book.sheets.iter().any(|s| s.id == sp.src) {
            continue;
        }
        let Some((_, sheet)) = parts.iter().find(|(s, _)| s == sid) else { continue };
        let t = work_out(book, values, &sp);
        if t.row_items.is_empty() || (sp.cols.is_some() && t.col_items.is_empty()) {
            continue;
        }
        count += 1;
        let table = free_name(zip, changed, "xl/pivotTables/pivotTable", "xml");
        let cache = free_name(zip, changed, "xl/pivotCache/pivotCacheDefinition", "xml");
        let cache_id = next_cache;
        next_cache += 1;
        changed.insert(cache.clone(), cache_xml(book, &sp, &t));
        changed.insert(table.clone(), table_xml(&sp, &t, &format!("PivotTable{count}"), cache_id));
        let tn = table.rsplit('/').next().unwrap_or_default().to_string();
        let cn = cache.rsplit('/').next().unwrap_or_default().to_string();
        changed.insert(rels_path(&table), add_rel(None, "rId1", "pivotCacheDefinition", &format!("../pivotCache/{cn}")));
        let srels_name = rels_path(sheet);
        let srels = current(zip, changed, &srels_name);
        let rid = free_rid(srels.as_deref(), "rIdV");
        changed.insert(srels_name, add_rel(srels, &rid, "pivotTable", &format!("../pivotTables/{tn}")));
        let wrid = free_rid(wb_rels.as_deref(), "rIdV");
        wb_rels = Some(add_rel(wb_rels, &wrid, "pivotCacheDefinition", &format!("pivotCache/{cn}")));
        caches.push_str(&format!("<pivotCache cacheId=\"{cache_id}\" r:id=\"{wrid}\"/>"));
        types.push((table, PIVOT_TABLE_TYPE));
        types.push((cache, PIVOT_CACHE_TYPE));
    }
    if !caches.is_empty() {
        if !workbook.contains("xmlns:r=") {
            workbook = workbook.replacen("<workbook ", "<workbook xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" ", 1);
        }
        if let Some(p) = workbook.find("</pivotCaches>") {
            workbook.insert_str(p, &caches);
        } else {
            // After calcPr and the elements before pivotCaches, before what follows it.
            let after = ["smartTagPr", "smartTagTypes", "webPublishing", "fileRecoveryPr", "webPublishObjects", "extLst"];
            let at = after.iter().filter_map(|e| workbook.find(&format!("<{e}"))).min().or_else(|| workbook.rfind("</workbook>")).unwrap_or(workbook.len());
            workbook.insert_str(at, &format!("<pivotCaches>{caches}</pivotCaches>"));
        }
        changed.insert("xl/workbook.xml".into(), workbook);
        if let Some(r) = wb_rels {
            changed.insert("xl/_rels/workbook.xml.rels".into(), r);
        }
    }
    if (!types.is_empty() || !gone.is_empty())
        && let Some(mut ct) = current(zip, changed, "[Content_Types].xml")
    {
        for g in &gone {
            let needle = format!("PartName=\"/{g}\"");
            if let Some(p) = ct.find(&needle)
                && let Some(s) = ct[..p].rfind('<')
                && let Some(e) = ct[p..].find("/>")
            {
                ct.replace_range(s..p + e + 2, "");
            }
        }
        if let Some(at) = ct.rfind("</Types>") {
            let add: String = types.iter().map(|(p, t)| format!("<Override PartName=\"/{}\" ContentType=\"{t}\"/>", x(p))).collect();
            ct.insert_str(at, &add);
        }
        changed.insert("[Content_Types].xml".into(), ct);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheetfile::{read_xlsx, write_xlsx};

    fn data_book() -> Book {
        let mut text = String::from("O\tpivots\nS\t1\tData\nC\t1\tA1\tRegion\t\nC\t1\tB1\tYear\t\nC\t1\tC1\tAmount\t\n");
        let rows = [("North", 2024, 10), ("South", 2024, 5), ("North", 2025, 7), ("West", 2025, 1), ("South", 2025, 4)];
        for (i, (r, y, a)) in rows.iter().enumerate() {
            text.push_str(&format!("C\t1\tA{n}\t{r}\t\nC\t1\tB{n}\t{y}\t\nC\t1\tC{n}\t{a}\t\n", n = i + 2));
        }
        text.push_str("S\t2\tPivot\n");
        Book::parse(&text)
    }

    #[test]
    fn works_out_items() {
        let book = data_book();
        let sp = spec_of(&json!({"src": "1", "a": [0, 0, 5, 2], "at": [0, 0], "rows": 0, "cols": 1, "val": 2, "fn": "sum"})).unwrap();
        let t = work_out(&book, &HashMap::new(), &sp);
        assert_eq!(t.names, ["Region", "Year", "Amount"]);
        assert_eq!(t.row_items, vec![Item::S("North".into()), Item::S("South".into()), Item::S("West".into())]);
        assert_eq!(t.col_items, vec![Item::N(2024.0), Item::N(2025.0)]);
        assert_eq!((t.rows_total, t.numbers), (5, (1.0, 10.0, true)));
        assert_eq!(size_of(&sp, &t), (6, 4));
        assert!(spec_of(&json!({"src": "1", "a": [0, 0, 5, 2], "at": [0, 0], "rows": 0, "cols": 0, "val": 2})).is_none());
    }

    #[test]
    fn written_as_real_pivot_tables_and_taken_over() {
        let mut book = data_book();
        let spec = json!({"src": "1", "a": [0, 0, 5, 2], "at": [0, 0], "n": [6, 4], "rows": 0, "cols": 1, "val": 2, "fn": "sum", "dn": "Summe von Amount"});
        let orig = write_xlsx(&Book::parse("S\t1\tData\nS\t2\tPivot\n"), &HashMap::new());
        book.sheets[1].pivots.push(NewChart { id: "p1".into(), spec: spec.clone() });
        let out = crate::xlsxkeep::write_onto(&orig, &book, &HashMap::new()).unwrap();
        let zip = Archive::open(&out).unwrap();
        let table = zip.text("xl/pivotTables/pivotTable1.xml").unwrap().unwrap();
        assert!(table.contains("<location ref=\"A1:D6\"") && table.contains("Summe von Amount") && table.contains("axisCol"), "{table}");
        let cache = zip.text("xl/pivotCache/pivotCacheDefinition1.xml").unwrap().unwrap();
        assert!(cache.contains("<worksheetSource ref=\"A1:C6\" sheet=\"Data\"/>") && cache.contains("<s v=\"North\"/>"), "{cache}");
        assert!(zip.text("xl/workbook.xml").unwrap().unwrap().contains("<pivotCaches><pivotCache cacheId=\"1\""));
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("pivotTable1.xml"));
        // Read back: the same spec (with where it is), so writing again keeps it.
        assert!(can_own(&out));
        let back = file_pivots(&out);
        let got = &back["2"][0].spec;
        assert_eq!(got["x"], "xl/pivotTables/pivotTable1.xml");
        let mut want = spec.clone();
        want["x"] = json!("xl/pivotTables/pivotTable1.xml");
        want["rh"] = json!("Row Labels");
        want["ch"] = json!("Column Labels");
        want["gt"] = json!("Grand Total");
        assert_eq!(got, &want);
        let mut again = read_xlsx(&out).unwrap();
        again.own_pivots = true;
        again.sheets[1].pivots = back["2"].clone();
        let same = crate::xlsxkeep::write_onto(&out, &again, &HashMap::new()).unwrap();
        let z2 = Archive::open(&same).unwrap();
        assert_eq!(z2.names().filter(|n| n.starts_with("xl/pivotTables/") && n.ends_with(".xml")).count(), 1);
        // Removed: the table goes.
        again.sheets[1].pivots.clear();
        let none = crate::xlsxkeep::write_onto(&out, &again, &HashMap::new()).unwrap();
        let z3 = Archive::open(&none).unwrap();
        assert!(z3.text("xl/pivotTables/pivotTable1.xml").unwrap().is_none());
        assert!(!z3.text("xl/worksheets/_rels/sheet2.xml.rels").unwrap().unwrap_or_default().contains("pivotTable"));
        assert!(!z3.text("[Content_Types].xml").unwrap().unwrap().contains("pivotTable1.xml"));
    }
}
