//! Charts made in the spreadsheet editor, written into the xlsx file.
//!
//! In the text form a chart is a `G` line: sheet id, chart id and a JSON
//! object (see `sheetfile`):
//!
//! ```json
//! { "kind": "col|bar|line|area|pie|doughnut|scatter", "stacked": false, "title": "…",
//!   "from": [row, col, dy, dx], "w": px, "h": px,
//!   "series": [{ "name": "…", "nameRef": REF, "cat": REF, "val": REF }] }
//! ```
//!
//! A REF is `{ "sheet": id, "r1", "c1", "r2", "c2" }` (zero-based, as the
//! sheet is now). Writing puts each chart into its own chart part, anchored
//! in the sheet's drawing (made when the sheet has none).
//!
//! Charts of the file the editor can change come in as `G` lines too, with
//! `x` (where they are in the file, see `sheetlook`) and `to` (their
//! two-cell anchor). Until the editor marks one `edited`, the file's chart
//! stays as it is (with its own look); an edited one is written anew in its
//! place, and one whose line is gone is taken out of the drawing.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::Value;

use crate::sheetfile::{col_name, Book};
use crate::xlsxkeep::{close_of, events, get_attr, local, prefix_of, rels_of, rels_path, EvKind};
use crate::xml::escape as x;
use crate::zipread::Archive;

const COLORS: [&str; 8] = ["4472C4", "ED7D31", "A5A5A5", "FFC000", "5B9BD5", "70AD47", "264478", "9E480E"];
const CHART_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn num(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0) as i64
}

/// A REF as a formula (`'Sheet 1'!$A$2:$A$5`), when its sheet exists.
fn formula(r: &Value, book: &Book) -> Option<String> {
    let sheet = book.sheets.iter().find(|s| Some(s.id.as_str()) == r.get("sheet").and_then(Value::as_str))?;
    let (r1, c1, r2, c2) = (num(r, "r1").max(0) as u32, num(r, "c1").max(0) as u32, num(r, "r2").max(0) as u32, num(r, "c2").max(0) as u32);
    let name = if sheet.name.chars().all(|c| c.is_alphanumeric() || c == '_') && !sheet.name.starts_with(|c: char| c.is_ascii_digit()) {
        sheet.name.clone()
    } else {
        format!("'{}'", sheet.name.replace('\'', "''"))
    };
    let cell = |r: u32, c: u32| format!("${}${}", col_name(c), r + 1);
    Some(if (r1, c1) == (r2, c2) { format!("{name}!{}", cell(r1, c1)) } else { format!("{name}!{}:{}", cell(r1.min(r2), c1.min(c2)), cell(r1.max(r2), c1.max(c2))) })
}

/// The chart part for a chart's JSON.
/// Where a series' data comes from, as chart XML: its `c:tx`, the inside of
/// its `c:cat` (or `c:xVal`) and of its `c:val`, and how many points it has.
pub(crate) struct SerSrc {
    tx: String,
    cat: Option<String>,
    val: String,
    n: i64,
}

/// A chart part for a sheet chart: series from cell ranges.
pub(crate) fn chart_xml(spec: &Value, book: &Book) -> String {
    chart_with(spec, &|s: &Value| {
        let val = s.get("val").and_then(|v| formula(v, book))?;
        let tx = match (s.get("nameRef").and_then(|v| formula(v, book)), s.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())) {
            (Some(f), _) => format!("<c:tx><c:strRef><c:f>{}</c:f></c:strRef></c:tx>", x(&f)),
            (None, Some(n)) => format!("<c:tx><c:v>{}</c:v></c:tx>", x(n)),
            _ => String::new(),
        };
        let v = s.get("val").cloned().unwrap_or_default();
        let n = ((num(&v, "r2") - num(&v, "r1")).abs() + 1) * ((num(&v, "c2") - num(&v, "c1")).abs() + 1);
        let scatter = spec.get("kind").and_then(Value::as_str) == Some("scatter");
        let cat = s.get("cat").and_then(|v| formula(v, book)).map(|f| if scatter { format!("<c:numRef><c:f>{}</c:f></c:numRef>", x(&f)) } else { format!("<c:strRef><c:f>{}</c:f></c:strRef>", x(&f)) });
        Some(SerSrc { tx, cat, val: format!("<c:numRef><c:f>{}</c:f></c:numRef>", x(&val)), n })
    })
}

/// A chart part whose data is in it (presentations): `cats` and each
/// series' `name` and `vals` written as literals.
pub(crate) fn chart_xml_values(spec: &Value) -> String {
    let cats: Vec<String> = spec.get("cats").and_then(Value::as_array).map(|a| a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default();
    let pts = |v: &[String]| -> String { v.iter().enumerate().map(|(i, s)| format!("<c:pt idx=\"{i}\"><c:v>{}</c:v></c:pt>", x(s))).collect() };
    chart_with(spec, &|s: &Value| {
        let vals: Vec<String> = s.get("vals").and_then(Value::as_array)?.iter().map(|v| v.as_f64().unwrap_or(0.0).to_string()).collect();
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        let tx = if name.is_empty() { String::new() } else { format!("<c:tx><c:v>{}</c:v></c:tx>", x(name)) };
        let numeric = cats.iter().all(|c| c.trim().parse::<f64>().is_ok());
        let cat = (!cats.is_empty()).then(|| if numeric { format!("<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>{}</c:numLit>", cats.len(), pts(&cats)) } else { format!("<c:strLit><c:ptCount val=\"{}\"/>{}</c:strLit>", cats.len(), pts(&cats)) });
        Some(SerSrc { tx, cat, n: vals.len() as i64, val: format!("<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>{}</c:numLit>", vals.len(), pts(&vals)) })
    })
}

fn chart_with(spec: &Value, source: &dyn Fn(&Value) -> Option<SerSrc>) -> String {
    let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("col");
    let stacked = spec.get("stacked").and_then(Value::as_bool).unwrap_or(false);
    let title = spec.get("title").and_then(Value::as_str).unwrap_or("").trim();
    let series = spec.get("series").and_then(Value::as_array).cloned().unwrap_or_default();
    // Pie and doughnut: one ring of slices, no axes. Scatter: `cat` holds the x values.
    let pie = matches!(kind, "pie" | "doughnut");
    let scatter = kind == "scatter";
    let mut sers = String::new();
    for (i, s) in series.iter().take(32).enumerate() {
        let Some(src) = source(s) else { continue };
        let tx = &src.tx;
        let color = s.get("color").and_then(Value::as_str).map(|c| c.trim_start_matches('#').to_ascii_uppercase()).filter(|c| c.len() == 6 && c.chars().all(|h| h.is_ascii_hexdigit())).unwrap_or_else(|| COLORS[i % COLORS.len()].to_string());
        let sp = if pie {
            // Each slice its own colour (without, some readers draw nothing).
            (0..src.n.clamp(0, 64)).map(|k| format!("<c:dPt><c:idx val=\"{k}\"/><c:bubble3D val=\"0\"/><c:spPr><a:solidFill><a:srgbClr val=\"{}\"/></a:solidFill><a:ln w=\"12700\"><a:solidFill><a:srgbClr val=\"FFFFFF\"/></a:solidFill></a:ln></c:spPr></c:dPt>", COLORS[k as usize % COLORS.len()])).collect()
        } else if scatter {
            format!("<c:spPr><a:ln w=\"19050\"><a:noFill/></a:ln></c:spPr><c:marker><c:symbol val=\"circle\"/><c:size val=\"6\"/><c:spPr><a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill><a:ln><a:noFill/></a:ln></c:spPr></c:marker>")
        } else if kind == "line" {
            format!("<c:spPr><a:ln w=\"28575\" cap=\"rnd\"><a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill><a:round/></a:ln></c:spPr><c:marker><c:symbol val=\"none\"/></c:marker>")
        } else {
            format!("<c:spPr><a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill></c:spPr>")
        };
        let extra = if matches!(kind, "col" | "bar") { "<c:invertIfNegative val=\"0\"/>" } else { "" };
        let cat = src.cat.as_ref().map(|c| format!("<c:cat>{c}</c:cat>")).unwrap_or_default();
        let smooth = if matches!(kind, "line" | "scatter") { "<c:smooth val=\"0\"/>" } else { "" };
        if scatter {
            let xs = src.cat.as_ref().map(|c| format!("<c:xVal>{c}</c:xVal>")).unwrap_or_default();
            sers.push_str(&format!("<c:ser><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>{tx}{sp}{xs}<c:yVal>{}</c:yVal>{smooth}</c:ser>", src.val));
        } else {
            sers.push_str(&format!("<c:ser><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>{tx}{sp}{extra}{cat}<c:val>{}</c:val>{smooth}</c:ser>", src.val));
        }
    }
    let grouping = if stacked { "stacked" } else if matches!(kind, "line" | "area") { "standard" } else { "clustered" };
    let axes_ids = "<c:axId val=\"500000001\"/><c:axId val=\"500000002\"/>";
    let plot = match kind {
        "pie" => format!("<c:pieChart><c:varyColors val=\"1\"/>{sers}<c:firstSliceAng val=\"0\"/></c:pieChart>"),
        "doughnut" => format!("<c:doughnutChart><c:varyColors val=\"1\"/>{sers}<c:firstSliceAng val=\"0\"/><c:holeSize val=\"50\"/></c:doughnutChart>"),
        "scatter" => format!("<c:scatterChart><c:scatterStyle val=\"lineMarker\"/><c:varyColors val=\"0\"/>{sers}{axes_ids}</c:scatterChart>"),
        "line" => format!("<c:lineChart><c:grouping val=\"{grouping}\"/><c:varyColors val=\"0\"/>{sers}<c:marker val=\"1\"/>{axes_ids}</c:lineChart>"),
        "area" => format!("<c:areaChart><c:grouping val=\"{grouping}\"/><c:varyColors val=\"0\"/>{sers}{axes_ids}</c:areaChart>"),
        k => format!(
            "<c:barChart><c:barDir val=\"{}\"/><c:grouping val=\"{grouping}\"/><c:varyColors val=\"0\"/>{sers}<c:gapWidth val=\"150\"/>{}{axes_ids}</c:barChart>",
            if k == "bar" { "bar" } else { "col" },
            if stacked { "<c:overlap val=\"100\"/>" } else { "" }
        ),
    };
    let grid = "<c:majorGridlines><c:spPr><a:ln w=\"9525\"><a:solidFill><a:srgbClr val=\"D9D9D9\"/></a:solidFill></a:ln></c:spPr></c:majorGridlines>";
    let val_ax = |id: &str, pos: &str, cross: &str, lines: &str| format!("<c:valAx><c:axId val=\"{id}\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:delete val=\"0\"/><c:axPos val=\"{pos}\"/>{lines}<c:numFmt formatCode=\"General\" sourceLinked=\"1\"/><c:majorTickMark val=\"none\"/><c:minorTickMark val=\"none\"/><c:tickLblPos val=\"nextTo\"/><c:crossAx val=\"{cross}\"/><c:crosses val=\"autoZero\"/><c:crossBetween val=\"midCat\"/></c:valAx>");
    let axes = if pie {
        String::new()
    } else if scatter {
        val_ax("500000001", "b", "500000002", "") + &val_ax("500000002", "l", "500000001", grid)
    } else {
        let (cat_pos, val_pos) = if kind == "bar" { ("l", "b") } else { ("b", "l") };
        format!(
            "<c:catAx><c:axId val=\"500000001\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:delete val=\"0\"/><c:axPos val=\"{cat_pos}\"/><c:numFmt formatCode=\"General\" sourceLinked=\"1\"/><c:majorTickMark val=\"none\"/><c:minorTickMark val=\"none\"/><c:tickLblPos val=\"nextTo\"/><c:crossAx val=\"500000002\"/><c:crosses val=\"autoZero\"/><c:auto val=\"1\"/><c:lblAlgn val=\"ctr\"/><c:lblOffset val=\"100\"/><c:noMultiLvlLbl val=\"0\"/></c:catAx>\
             <c:valAx><c:axId val=\"500000002\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:delete val=\"0\"/><c:axPos val=\"{val_pos}\"/><c:majorGridlines><c:spPr><a:ln w=\"9525\"><a:solidFill><a:srgbClr val=\"D9D9D9\"/></a:solidFill></a:ln></c:spPr></c:majorGridlines><c:numFmt formatCode=\"General\" sourceLinked=\"1\"/><c:majorTickMark val=\"none\"/><c:minorTickMark val=\"none\"/><c:tickLblPos val=\"nextTo\"/><c:crossAx val=\"500000001\"/><c:crosses val=\"autoZero\"/><c:crossBetween val=\"between\"/></c:valAx>"
        )
    };
    let title_xml = if title.is_empty() {
        "<c:autoTitleDeleted val=\"1\"/>".to_string()
    } else {
        format!("<c:title><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:pPr><a:defRPr sz=\"1400\" b=\"0\"/></a:pPr><a:r><a:rPr lang=\"de-DE\" sz=\"1400\" b=\"0\"/><a:t>{}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val=\"0\"/></c:title><c:autoTitleDeleted val=\"0\"/>", x(title))
    };
    let legend = if series.len() > 1 || pie { "<c:legend><c:legendPos val=\"b\"/><c:overlay val=\"0\"/></c:legend>" } else { "" };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<c:chartSpace xmlns:c=\"{CHART_NS}\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"{REL_NS}\"><c:roundedCorners val=\"0\"/><c:chart>{title_xml}<c:plotArea><c:layout/>{plot}{axes}</c:plotArea>{legend}<c:plotVisOnly val=\"1\"/><c:dispBlanksAs val=\"gap\"/></c:chart></c:chartSpace>"
    )
}

/// The anchor of a chart in a drawing (prefixes `xdr:` and `a:` given).
fn anchor_xml(spec: &Value, rid: &str, id: u32, xdr: &str, a: &str) -> String {
    let from = spec.get("from").and_then(Value::as_array).cloned().unwrap_or_default();
    let at = |i: usize| from.get(i).and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as u64;
    let to = spec.get("to").and_then(Value::as_array).filter(|t| t.len() == 4 && spec.get("w").is_none());
    let name = spec.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Chart {id}"));
    let frame = format!(
        "<{xdr}graphicFrame macro=\"\"><{xdr}nvGraphicFramePr><{xdr}cNvPr id=\"{id}\" name=\"{}\"/><{xdr}cNvGraphicFramePr/></{xdr}nvGraphicFramePr><{xdr}xfrm><{a}off x=\"0\" y=\"0\"/><{a}ext cx=\"0\" cy=\"0\"/></{xdr}xfrm>\
         <{a}graphic><{a}graphicData uri=\"{CHART_NS}\"><c:chart xmlns:c=\"{CHART_NS}\" xmlns:r=\"{REL_NS}\" r:id=\"{rid}\"/></{a}graphicData></{a}graphic></{xdr}graphicFrame><{xdr}clientData/>",
        x(&name)
    );
    if let Some(to) = to {
        let t = |i: usize| to[i].as_f64().unwrap_or(0.0).max(0.0) as u64;
        return format!(
            "<{xdr}twoCellAnchor><{xdr}from><{xdr}col>{}</{xdr}col><{xdr}colOff>{}</{xdr}colOff><{xdr}row>{}</{xdr}row><{xdr}rowOff>{}</{xdr}rowOff></{xdr}from><{xdr}to><{xdr}col>{}</{xdr}col><{xdr}colOff>{}</{xdr}colOff><{xdr}row>{}</{xdr}row><{xdr}rowOff>{}</{xdr}rowOff></{xdr}to>{frame}</{xdr}twoCellAnchor>",
            at(1), at(3) * 9525, at(0), at(2) * 9525, t(1), t(3) * 9525, t(0), t(2) * 9525
        );
    }
    let w = spec.get("w").and_then(Value::as_f64).unwrap_or(480.0).clamp(60.0, 4000.0) as u64;
    let h = spec.get("h").and_then(Value::as_f64).unwrap_or(288.0).clamp(40.0, 4000.0) as u64;
    format!(
        "<{xdr}oneCellAnchor><{xdr}from><{xdr}col>{}</{xdr}col><{xdr}colOff>{}</{xdr}colOff><{xdr}row>{}</{xdr}row><{xdr}rowOff>{}</{xdr}rowOff></{xdr}from><{xdr}ext cx=\"{}\" cy=\"{}\"/>{frame}</{xdr}oneCellAnchor>",
        at(1),
        at(3) * 9525,
        at(0),
        at(2) * 9525,
        w * 9525,
        h * 9525
    )
}

/// A drawing without the anchors numbered in `gone` (counting the anchors
/// of its root in order).
fn without_anchors(xml: &str, gone: &[usize]) -> Result<String> {
    let evs = events(xml)?;
    let Some(root) = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "wsDr")) else { return Ok(xml.to_string()) };
    let end = close_of(&evs, root);
    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..evs[root].end]);
    let (mut k, mut n, mut last) = (root + 1, 0usize, evs[root].end);
    while k < end {
        let (name, open) = match &evs[k].kind {
            EvKind::Open { name, .. } => (name.clone(), true),
            EvKind::Empty { name, .. } => (name.clone(), false),
            _ => {
                k += 1;
                continue;
            }
        };
        let e = if open { close_of(&evs, k) } else { k };
        out.push_str(&xml[last..evs[k].start]);
        if !(local(name.as_bytes()).ends_with("Anchor") && gone.contains(&n)) {
            out.push_str(&xml[evs[k].start..evs[e].end]);
        }
        if local(name.as_bytes()).ends_with("Anchor") {
            n += 1;
        }
        last = evs[e].end;
        k = e + 1;
    }
    out.push_str(&xml[last..]);
    Ok(out)
}

/// Elements of a worksheet that come after `drawing`.
const AFTER_DRAWING: [&str; 9] = ["legacyDrawing", "legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls", "webPublishItems", "tableParts", "extLst"];

pub(crate) fn free_name(zip: &Archive, changed: &BTreeMap<String, String>, stem: &str, ext: &str) -> String {
    let mut n = 1;
    loop {
        let name = format!("{stem}{n}.{ext}");
        if !zip.names().any(|z| z == name) && !changed.contains_key(&name) {
            return name;
        }
        n += 1;
    }
}

pub(crate) fn add_rel(rels: Option<String>, id: &str, ty: &str, target: &str) -> String {
    let rel = format!("<Relationship Id=\"{id}\" Type=\"{REL_NS}/{ty}\" Target=\"{}\"/>", x(target));
    match rels {
        Some(mut r) if r.contains("</Relationships>") => {
            let at = r.rfind("</Relationships>").unwrap_or(r.len());
            r.insert_str(at, &rel);
            r
        }
        _ => format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{rel}</Relationships>"),
    }
}

pub(crate) fn free_rid(rels: Option<&str>, stem: &str) -> String {
    let used: Vec<String> = rels.map(rels_of).unwrap_or_default().into_iter().map(|(id, _, _)| id).collect();
    (1..).map(|n| format!("{stem}{n}")).find(|id| !used.contains(id)).unwrap_or_default()
}

/// Put the editor's charts of the sheets (`(sheet id, sheet part)`) into
/// the package being written: chart parts, the sheets' drawings, their
/// relationships and content types.
pub(crate) fn add_charts(zip: &Archive, orig: &[u8], changed: &mut BTreeMap<String, String>, book: &Book, parts: &[(String, String)], uploads: crate::docxfile::Uploads) -> Result<Vec<(String, Vec<u8>)>> {
    let mut media: Vec<(String, Vec<u8>)> = Vec::new();
    let text = |changed: &BTreeMap<String, String>, n: &str| -> Result<Option<String>> {
        Ok(match changed.get(n) {
            Some(t) => Some(t.clone()),
            None => zip.text(n)?,
        })
    };
    let mut types: Vec<(String, &str)> = Vec::new();
    // The file's charts the editor took over, by sheet.
    let taken = if book.own_charts { crate::sheetlook::editable_charts(orig) } else { Default::default() };
    for (sid, part) in parts {
        let Some(sheet) = book.sheets.iter().find(|s| &s.id == sid) else { continue };
        let x_of = |spec: &Value| spec.get("x").and_then(Value::as_str).map(str::to_string);
        let edited = |spec: &Value| spec.get("edited").and_then(Value::as_bool).unwrap_or(false);
        let kept: Vec<String> = sheet.charts.iter().filter(|c| !edited(&c.spec)).filter_map(|c| x_of(&c.spec)).collect();
        // Anchors to take out (drawing → anchor numbers): changed or deleted ones.
        let mut gone: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for c in taken.get(sid).into_iter().flatten() {
            let Some(xid) = x_of(&c.spec).filter(|x| !kept.contains(x)) else { continue };
            if let Some((d, n)) = xid.rsplit_once('#')
                && let Ok(n) = n.parse::<usize>()
            {
                gone.entry(d.to_string()).or_default().push(n);
            }
        }
        for (d, ns) in &gone {
            if let Some(xml) = text(changed, d)? {
                changed.insert(d.clone(), without_anchors(&xml, ns)?);
            }
        }
        // Charts to write: new ones and edited ones; pictures put in.
        let charts: Vec<&crate::sheetfile::NewChart> = sheet.charts.iter().filter(|c| x_of(&c.spec).is_none() || edited(&c.spec)).collect();
        let pictures: Vec<(&crate::sheetfile::NewChart, Vec<u8>, &str)> = sheet
            .pictures
            .iter()
            .filter_map(|p| {
                let name = p.spec.get("src").and_then(Value::as_str)?.strip_prefix("upload:")?;
                let bytes = uploads(name)?;
                let ext = name.rsplit('.').next().filter(|e| matches!(*e, "png" | "jpeg" | "jpg" | "gif"))?;
                Some((p, bytes, ext))
            })
            .collect();
        if charts.is_empty() && pictures.is_empty() {
            continue;
        }
        let Some(mut sheet_xml) = text(changed, part)? else { continue };
        let sheet_rels_name = rels_path(part);
        let sheet_rels = text(changed, &sheet_rels_name)?;
        // The sheet's drawing, or a new one.
        let existing = sheet_rels.as_deref().map(rels_of).unwrap_or_default().into_iter().find(|(_, ty, _)| ty.ends_with("/drawing")).map(|(_, _, t)| crate::sheetfile::part_path(part, &t));
        let drawing = match existing.clone().filter(|d| zip.names().any(|n| n == d) || changed.contains_key(d)) {
            Some(d) => d,
            None => {
                let d = free_name(zip, changed, "xl/drawings/drawing", "xml");
                let rid = free_rid(sheet_rels.as_deref(), "rIdG");
                changed.insert(sheet_rels_name.clone(), add_rel(sheet_rels.clone(), &rid, "drawing", &format!("../drawings/{}", d.rsplit('/').next().unwrap_or(""))));
                changed.insert(d.clone(), "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"></xdr:wsDr>".into());
                types.push((d.clone(), "application/vnd.openxmlformats-officedocument.drawing+xml"));
                // The sheet points at it, in its place among the sheet's parts.
                let evs = events(&sheet_xml)?;
                let root = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "worksheet"));
                let p = root.and_then(|i| match &evs[i].kind {
                    EvKind::Open { name, .. } => Some(prefix_of(name.as_bytes())),
                    _ => None,
                }).unwrap_or_default();
                let mut at = None;
                if let Some(r) = root {
                    let end = close_of(&evs, r);
                    let mut k = r + 1;
                    while k < end {
                        let (name, open) = match &evs[k].kind {
                            EvKind::Open { name, .. } => (name.clone(), true),
                            EvKind::Empty { name, .. } => (name.clone(), false),
                            _ => {
                                k += 1;
                                continue;
                            }
                        };
                        if AFTER_DRAWING.contains(&local(name.as_bytes()).as_str()) {
                            at = Some(evs[k].start);
                            break;
                        }
                        k = if open { close_of(&evs, k) } else { k } + 1;
                    }
                    at = at.or(Some(evs[end].start));
                }
                let el = format!("<{p}drawing xmlns:r=\"{REL_NS}\" r:id=\"{rid}\"/>");
                if let Some(at) = at {
                    sheet_xml.insert_str(at, &el);
                    changed.insert(part.clone(), sheet_xml.clone());
                }
                d
            }
        };
        let mut dxml = text(changed, &drawing)?.unwrap_or_default();
        let drels_name = rels_path(&drawing);
        let mut drels = text(changed, &drels_name)?;
        // Prefixes the drawing uses, and the next shape id.
        let devs = events(&dxml)?;
        let (mut xdr, mut a) = ("xdr:".to_string(), "a:".to_string());
        let mut next_id = 1u32;
        for e in &devs {
            if let EvKind::Open { name, attrs } | EvKind::Empty { name, attrs } = &e.kind {
                if local(name.as_bytes()) == "wsDr" {
                    xdr = prefix_of(name.as_bytes());
                    a = attrs.iter().find(|(k, v)| k.starts_with("xmlns:") && v == "http://schemas.openxmlformats.org/drawingml/2006/main").map(|(k, _)| format!("{}:", &k[6..])).unwrap_or_else(|| "a:".into());
                }
                if let Some(id) = get_attr(attrs, "id").and_then(|v| v.parse::<u32>().ok())
                    && local(name.as_bytes()) == "cNvPr"
                {
                    next_id = next_id.max(id + 1);
                }
            }
        }
        if !dxml.contains(&format!("xmlns:{}", a.trim_end_matches(':'))) {
            // The drawing's root lacks the drawing namespace the anchors use.
            a = "a:".into();
        }
        let mut anchors = String::new();
        for ch in charts {
            let cpart = free_name(zip, changed, "xl/charts/chart", "xml");
            changed.insert(cpart.clone(), chart_xml(&ch.spec, book));
            types.push((cpart.clone(), "application/vnd.openxmlformats-officedocument.drawingml.chart+xml"));
            let rid = free_rid(drels.as_deref(), "rIdC");
            drels = Some(add_rel(drels, &rid, "chart", &format!("../charts/{}", cpart.rsplit('/').next().unwrap_or(""))));
            anchors.push_str(&anchor_xml(&ch.spec, &rid, next_id, &xdr, &a));
            next_id += 1;
        }
        for (p, bytes, ext) in pictures {
            let mpath = free_name(zip, changed, "xl/media/image", ext);
            // Taken so the next free name differs, then written as bytes.
            changed.insert(mpath.clone(), String::new());
            media.push((mpath.clone(), bytes));
            let rid = free_rid(drels.as_deref(), "rIdP");
            drels = Some(add_rel(drels, &rid, "image", &format!("../media/{}", mpath.rsplit('/').next().unwrap_or(""))));
            anchors.push_str(&picture_xml(&p.spec, &rid, next_id, &xdr, &a));
            next_id += 1;
            types.push((format!("ext:{ext}"), if ext == "png" { "image/png" } else if ext == "gif" { "image/gif" } else { "image/jpeg" }));
        }
        let close = format!("</{xdr}wsDr>");
        let at = dxml.rfind(&close).unwrap_or(dxml.len());
        let anchors = if a == "a:" && !dxml.contains("xmlns:a=") { anchors.replace(&format!("<{xdr}graphicFrame "), &format!("<{xdr}graphicFrame xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" ")) } else { anchors };
        dxml.insert_str(at, &anchors);
        changed.insert(drawing.clone(), dxml);
        if let Some(r) = drels {
            changed.insert(drels_name, r);
        }
    }
    // The placeholders that kept media names apart go; the media is written as bytes.
    for (n, _) in &media {
        changed.remove(n);
    }
    if !types.is_empty()
        && let Some(mut ct) = text(changed, "[Content_Types].xml")?
        && let Some(at) = ct.rfind("</Types>")
    {
        let lower = ct.to_ascii_lowercase();
        let mut add = String::new();
        for (p, t) in &types {
            match p.strip_prefix("ext:") {
                Some(e) if !lower.contains(&format!("extension=\"{e}\"")) && !add.contains(&format!("Extension=\"{e}\"")) => add.push_str(&format!("<Default Extension=\"{e}\" ContentType=\"{t}\"/>")),
                Some(_) => {}
                None => add.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"{t}\"/>", x(p))),
            }
        }
        ct.insert_str(at, &add);
        changed.insert("[Content_Types].xml".into(), ct);
    }
    Ok(media)
}

/// The anchor of a picture put in (prefixes `xdr:` and `a:` given).
fn picture_xml(spec: &Value, rid: &str, id: u32, xdr: &str, a: &str) -> String {
    let from = spec.get("from").and_then(Value::as_array).cloned().unwrap_or_default();
    let at = |i: usize| from.get(i).and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as u64;
    let w = spec.get("w").and_then(Value::as_f64).unwrap_or(200.0).clamp(8.0, 4000.0) as u64;
    let h = spec.get("h").and_then(Value::as_f64).unwrap_or(150.0).clamp(8.0, 4000.0) as u64;
    format!(
        "<{xdr}oneCellAnchor><{xdr}from><{xdr}col>{}</{xdr}col><{xdr}colOff>{}</{xdr}colOff><{xdr}row>{}</{xdr}row><{xdr}rowOff>{}</{xdr}rowOff></{xdr}from><{xdr}ext cx=\"{}\" cy=\"{}\"/>\
         <{xdr}pic><{xdr}nvPicPr><{xdr}cNvPr id=\"{id}\" name=\"Picture {id}\"/><{xdr}cNvPicPr><{a}picLocks noChangeAspect=\"1\"/></{xdr}cNvPicPr></{xdr}nvPicPr>\
         <{xdr}blipFill><{a}blip xmlns:r=\"{REL_NS}\" r:embed=\"{rid}\"/><{a}stretch><{a}fillRect/></{a}stretch></{xdr}blipFill>\
         <{xdr}spPr><{a}xfrm><{a}off x=\"0\" y=\"0\"/><{a}ext cx=\"0\" cy=\"0\"/></{a}xfrm><{a}prstGeom prst=\"rect\"><{a}avLst/></{a}prstGeom></{xdr}spPr></{xdr}pic><{xdr}clientData/></{xdr}oneCellAnchor>",
        at(1),
        at(3) * 9525,
        at(0),
        at(2) * 9525,
        w * 9525,
        h * 9525
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheetfile::{read_xlsx, write_xlsx};

    const CHART_FILE: &[u8] = include_bytes!("testdata/libreoffice-chart.xlsx");

    fn book_with_chart(kind: &str) -> Book {
        let text = format!(
            "S\t1\tUmsatz 2026\nC\t1\tA1\tMonat\t\nC\t1\tB1\tNord\t\nC\t1\tC1\tSüd\t\nC\t1\tA2\tJan\t\nC\t1\tB2\t10\t\nC\t1\tC2\t7\t\nC\t1\tA3\tFeb\t\nC\t1\tB3\t12\t\nC\t1\tC3\t9\t\n\
             G\t1\tk1\t{}\n",
            serde_json::json!({ "kind": kind, "title": "Umsatz & Co", "from": [0, 4, 0, 0], "w": 480, "h": 288,
                "series": [
                    { "nameRef": { "sheet": "1", "r1": 0, "c1": 1, "r2": 0, "c2": 1 }, "cat": { "sheet": "1", "r1": 1, "c1": 0, "r2": 2, "c2": 0 }, "val": { "sheet": "1", "r1": 1, "c1": 1, "r2": 2, "c2": 1 } },
                    { "nameRef": { "sheet": "1", "r1": 0, "c1": 2, "r2": 0, "c2": 2 }, "cat": { "sheet": "1", "r1": 1, "c1": 0, "r2": 2, "c2": 0 }, "val": { "sheet": "1", "r1": 1, "c1": 2, "r2": 2, "c2": 2 } }
                ] })
        );
        Book::parse(&text)
    }

    #[test]
    fn charts_made_in_the_editor_go_into_the_file() {
        for kind in ["col", "bar", "line", "area", "pie", "doughnut", "scatter"] {
            let book = book_with_chart(kind);
            assert_eq!(book.sheets[0].charts.len(), 1);
            assert_eq!(Book::parse(&book.to_text()).sheets[0].charts, book.sheets[0].charts);
            let orig = write_xlsx(&Book::parse("S\t1\tUmsatz 2026\n"), &Default::default());
            let out = crate::xlsxkeep::write_onto(&orig, &book, &Default::default()).unwrap();
            let zip = Archive::open(&out).unwrap();
            let chart = zip.text("xl/charts/chart1.xml").unwrap().unwrap();
            assert!(chart.contains("<c:f>&apos;Umsatz 2026&apos;!$B$2:$B$3</c:f>") && chart.contains("Umsatz &amp; Co"), "{chart}");
            assert!(zip.text("xl/worksheets/sheet1.xml").unwrap().unwrap().contains("r:id=\"rIdG1\"/>"));
            assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("/xl/charts/chart1.xml"));
            // The file's own reader of charts finds it with its data.
            let extras = crate::sheetlook::extras(&out).unwrap();
            let ch = &extras["sheets"]["1"]["charts"][0];
            assert_eq!(ch["kind"], if kind == "col" { "col" } else { kind }, "{extras}");
            assert_eq!(ch["series"].as_array().unwrap().len(), 2);
            assert_eq!(ch["from"][1].as_f64(), Some(4.0));
            assert!(read_xlsx(&out).is_ok());
        }
        // The file's own chart: kept as it is until edited, then written anew; gone when deleted.
        let taken = crate::sheetlook::editable_charts(CHART_FILE);
        assert_eq!(taken["1"].len(), 1);
        assert_eq!(taken["1"][0].spec["x"], "xl/drawings/drawing1.xml#0");
        let mut book = read_xlsx(CHART_FILE).unwrap();
        book.sheets[0].charts = taken["1"].clone();
        book.own_charts = true;
        let book = Book::parse(&book.to_text());
        assert!(book.own_charts);
        // Without the mark (documents from before), the file's charts stay whatever the lines say.
        let mut old = book.clone();
        old.own_charts = false;
        old.sheets[0].charts.clear();
        let out = crate::xlsxkeep::write_onto(CHART_FILE, &old, &Default::default()).unwrap();
        assert_eq!(crate::sheetlook::extras(&out).unwrap()["sheets"]["1"]["charts"].as_array().unwrap().len(), 1);
        let same = crate::xlsxkeep::write_onto(CHART_FILE, &book, &Default::default()).unwrap();
        let chart_of = |d: &[u8]| Archive::open(d).unwrap().text("xl/charts/chart1.xml").unwrap();
        assert_eq!(chart_of(&same), chart_of(CHART_FILE));
        assert_eq!(crate::sheetlook::extras(&same).unwrap()["sheets"]["1"]["charts"].as_array().unwrap().len(), 1);
        let mut edited = book.clone();
        let spec = &mut edited.sheets[0].charts[0].spec;
        spec["kind"] = "line".into();
        spec["edited"] = true.into();
        let out = crate::xlsxkeep::write_onto(CHART_FILE, &edited, &Default::default()).unwrap();
        let charts = crate::sheetlook::extras(&out).unwrap()["sheets"]["1"]["charts"].clone();
        assert_eq!(charts.as_array().unwrap().len(), 1, "{charts}");
        assert_eq!(charts[0]["kind"], "line");
        assert_eq!(charts[0]["from"], crate::sheetlook::extras(CHART_FILE).unwrap()["sheets"]["1"]["charts"][0]["from"]);
        let mut deleted = book.clone();
        deleted.sheets[0].charts.clear();
        let out = crate::xlsxkeep::write_onto(CHART_FILE, &deleted, &Default::default()).unwrap();
        assert!(crate::sheetlook::extras(&out).unwrap()["sheets"]["1"]["charts"].as_array().is_none_or(Vec::is_empty));
        // Pictures put in: into the drawing and the media folder.
        let png: &[u8] = b"\x89PNG\r\n\x1a\nfake";
        let mut book = book_with_chart("col");
        book.sheets[0].pictures.push(crate::sheetfile::NewChart { id: "p1".into(), spec: serde_json::json!({ "src": "upload:u1.png", "from": [8, 1, 0, 0], "w": 120, "h": 80 }) });
        let text = book.to_text();
        assert!(text.contains("I\t1\tp1\t"));
        let book = Book::parse(&text);
        let orig = write_xlsx(&Book::parse("S\t1\tUmsatz 2026\n"), &Default::default());
        let uploads = |n: &str| (n == "u1.png").then(|| png.to_vec());
        let out = crate::xlsxkeep::write_onto_with(&orig, &book, &Default::default(), &uploads).unwrap();
        let zip = Archive::open(&out).unwrap();
        assert_eq!(zip.read("xl/media/image1.png").unwrap().unwrap(), png);
        assert!(zip.text("[Content_Types].xml").unwrap().unwrap().contains("Extension=\"png\""));
        let extras = crate::sheetlook::extras(&out).unwrap();
        assert_eq!(extras["sheets"]["1"]["pics"][0]["src"], "xl/media/image1.png", "{extras}");
        assert_eq!(extras["sheets"]["1"]["charts"].as_array().unwrap().len(), 1);
        // A sheet that has a drawing already: the chart joins it.
        let mut book = read_xlsx(CHART_FILE).unwrap();
        book.sheets[0].charts = taken["1"].clone();
        book.sheets[0].charts.extend(book_with_chart("line").sheets[0].charts.clone());
        let out = crate::xlsxkeep::write_onto(CHART_FILE, &book, &Default::default()).unwrap();
        let extras = crate::sheetlook::extras(&out).unwrap();
        assert_eq!(extras["sheets"]["1"]["charts"].as_array().unwrap().len(), 2, "{extras}");
    }
}
