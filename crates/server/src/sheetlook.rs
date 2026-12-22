//! What the spreadsheet editor shows but doesn't edit: charts, conditional
//! formats and filter ranges of an xlsx file, as JSON for the browser.
//!
//! Places are those of the file as opened; the editor moves them along with
//! the rows and columns inserted or deleted since (the `X` lines of the
//! document), and reads chart data and rule results from the cells it holds,
//! so they follow every edit.
//!
//! ```json
//! { "sheets": { "<sheet id>": {
//!     "charts": [{ "from": [row, col, dy, dx], "to": [row, col, dy, dx], "kind": "col|bar|line|area|pie|doughnut|scatter",
//!                  "stacked": bool, "title": "…", "x": "<drawing part>#<anchor>", "edit": bool,
//!                  "series": [{ "name": "…", "nameRef": REF, "cat": REF, "val": REF, "color": "#rrggbb" }] }],
//!     "cf": [{ "ranges": [[r1, c1, r2, c2]], "rules": [RULE] }],
//!     "dv": [{ "ranges": [[r1, c1, r2, c2]], "list": ["…"] | null, "ref": REF | null, "strict": bool, "title": "…", "error": "…" }],
//!     "notes": [{ "r", "c", "author": "…", "text": "…" }],
//!     "pics": [{ "from": [row, col, dy, dx], "to": [row, col, dy, dx], "src": "xl/media/…" }],
//!     "filter": [r1, c1, r2, c2] } } }
//! ```
//!
//! A REF is `{ "sheet": id, "r1", "c1", "r2", "c2" }` (zero-based). Charts
//! with `edit` are ones the editor can take over (simple kinds, every series
//! with its values on a sheet): they come into the document as `G` lines
//! (see `sheetchart`) and are left out of what is only shown. Rules have
//! `type` (`cellIs`, `containsText`, `notContainsText`, `beginsWith`,
//! `endsWith`, `top10`, `aboveAverage`, `duplicateValues`, `colorScale`,
//! `dataBar`), `op`, `f` (formulas as text), `text`, `rank`, `percent`,
//! `bottom`, `below`, and the look: `fill`, `font`, `b`, or the scale's
//! `colors` with their `kinds`/`vals`, or the bar's `color`.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};

use crate::sheetfile::{parse_ref, parse_xml, part_path};
use crate::xml::Node;
use crate::zipread::Archive;

fn rels(zip: &Archive, part: &str) -> HashMap<String, String> {
    let name = crate::xlsxkeep::rels_path(part);
    parse_xml(zip, &name)
        .ok()
        .flatten()
        .and_then(|d| d.child("Relationships").map(|r| r.children_named("Relationship").filter_map(|x| Some((x.attr("Id")?.to_string(), part_path(part, x.attr("Target")?)))).collect()))
        .unwrap_or_default()
}

/// "#rrggbb" from an ARGB or RGB colour attribute.
fn argb(n: Option<&Node>) -> Option<String> {
    let v = n?.attr("rgb")?;
    let v = if v.len() == 8 { v.get(2..)? } else { v };
    (v.len() == 6 && v.chars().all(|c| c.is_ascii_hexdigit())).then(|| format!("#{}", v.to_ascii_lowercase()))
}

fn srgb(n: Option<&Node>) -> Option<String> {
    let mut found = Vec::new();
    n?.find_all("srgbClr", &mut found);
    // The colour goes into the drawing as it is, so it has to be one.
    let v = found.first()?.attr("val")?;
    (v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("#{}", v.to_ascii_lowercase()))
}

/// A range like `B2:C9` or `Sheet 1!$A$1:$A$4` (sheet names from the workbook).
fn range(text: &str, sheets: &HashMap<String, String>, here: &str) -> Option<Value> {
    let (sheet, area) = match text.rsplit_once('!') {
        Some((s, a)) => (sheets.get(s.trim_matches('\'').replace("''", "'").as_str())?.clone(), a),
        None => (here.to_string(), text),
    };
    let clean = area.replace('$', "");
    let (a, b) = clean.split_once(':').unwrap_or((&clean, &clean));
    let (r1, c1) = parse_ref(a)?;
    let (r2, c2) = parse_ref(b)?;
    Some(json!({ "sheet": sheet, "r1": r1.min(r2), "c1": c1.min(c2), "r2": r1.max(r2), "c2": c1.max(c2) }))
}

fn area(text: &str) -> Option<[u32; 4]> {
    let clean = text.replace('$', "");
    let (a, b) = clean.split_once(':').unwrap_or((&clean, &clean));
    let (r1, c1) = parse_ref(a)?;
    let (r2, c2) = parse_ref(b)?;
    Some([r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)])
}

fn chart_json(doc: &Node, sheets: &HashMap<String, String>, here: &str) -> Option<Value> {
    let chart = doc.find("chart")?;
    let plot = chart.child("plotArea")?;
    let kinds = ["barChart", "bar3DChart", "lineChart", "line3DChart", "areaChart", "area3DChart", "pieChart", "pie3DChart", "doughnutChart", "scatterChart"];
    let group = plot.children.iter().find(|c| kinds.contains(&c.name.as_str()))?;
    let kind = match group.name.as_str() {
        "barChart" | "bar3DChart" => if group.child("barDir").and_then(|d| d.attr("val")) == Some("bar") { "bar" } else { "col" },
        "lineChart" | "line3DChart" => "line",
        "areaChart" | "area3DChart" => "area",
        "pieChart" | "pie3DChart" => "pie",
        "doughnutChart" => "doughnut",
        _ => "scatter",
    };
    let stacked = group.child("grouping").and_then(|g| g.attr("val")).is_some_and(|v| v.contains("tacked"));
    let mut series = Vec::new();
    for ser in group.children_named("ser") {
        let f = |n: Option<&Node>| n.and_then(|n| n.find("f")).map(|f| f.text.trim().to_string());
        let tx = ser.child("tx");
        let name = tx.and_then(|t| t.find("v")).map(|v| v.text.clone()).unwrap_or_default();
        let cat = f(ser.child("cat").or_else(|| ser.child("xVal")));
        let val = f(ser.child("val").or_else(|| ser.child("yVal")));
        let mut s = Map::new();
        s.insert("name".into(), json!(name));
        if let Some(r) = f(tx).and_then(|t| range(&t, sheets, here)) {
            s.insert("nameRef".into(), r);
        }
        if let Some(r) = cat.and_then(|t| range(&t, sheets, here)) {
            s.insert("cat".into(), r);
        }
        if let Some(r) = val.and_then(|t| range(&t, sheets, here)) {
            s.insert("val".into(), r);
        }
        if let Some(c) = srgb(ser.child("spPr")) {
            s.insert("color".into(), json!(c));
        }
        series.push(Value::Object(s));
    }
    let title = chart.child("title").map(|t| {
        let mut ts = Vec::new();
        t.find_all("t", &mut ts);
        ts.iter().map(|x| x.text.as_str()).collect::<String>()
    });
    Some(json!({ "kind": kind, "stacked": stacked, "title": title.unwrap_or_default(), "series": series }))
}

/// A chart part with the values it keeps itself (the caches of its series),
/// for drawing it where there are no cells to read (presentations):
/// `{ kind, stacked, title, cats: ["…"], series: [{ name, vals: [n], color }] }`.
pub fn chart_cached(xml: &str) -> Option<Value> {
    let doc = Node::parse(xml).ok()?;
    let mut base = chart_json(&doc, &HashMap::new(), "")?;
    let chart = doc.find("chart")?;
    let plot = chart.child("plotArea")?;
    let pts = |n: Option<&Node>| -> Vec<String> {
        let Some(n) = n else { return Vec::new() };
        let Some(cache) = n.find("numCache").or_else(|| n.find("strCache")).or_else(|| n.find("strLit")).or_else(|| n.find("numLit")) else { return Vec::new() };
        let count = cache.child("ptCount").and_then(|c| c.attr("val")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(1000);
        let mut out = vec![String::new(); count];
        for p in cache.children_named("pt") {
            let Some(i) = p.attr("idx").and_then(|v| v.parse::<usize>().ok()).filter(|i| *i < 1000) else { continue };
            if i >= out.len() {
                out.resize(i + 1, String::new());
            }
            out[i] = p.child("v").map(|v| v.text.clone()).unwrap_or_default();
        }
        out
    };
    let group = plot.children.iter().find(|c| c.name.ends_with("Chart"))?;
    let mut cats = Vec::new();
    let mut series = Vec::new();
    for (i, ser) in group.children_named("ser").enumerate() {
        if i == 0 {
            cats = pts(ser.child("cat").or_else(|| ser.child("xVal")));
        }
        let vals: Vec<f64> = pts(ser.child("val").or_else(|| ser.child("yVal"))).iter().map(|v| v.parse().unwrap_or(0.0)).collect();
        let mut s = Map::new();
        let name = base["series"].get(i).and_then(|x| x["name"].as_str()).map(str::to_string).filter(|n| !n.is_empty()).unwrap_or_else(|| pts(ser.child("tx")).join(" "));
        s.insert("name".into(), json!(name));
        s.insert("vals".into(), json!(vals));
        if let Some(c) = base["series"].get(i).and_then(|x| x.get("color")).cloned() {
            s.insert("color".into(), c);
        }
        series.push(Value::Object(s));
    }
    base["cats"] = json!(cats);
    base["series"] = Value::Array(series);
    Some(base)
}

fn rule_json(r: &Node, dxfs: &[Node]) -> Option<Value> {
    let kind = r.attr("type")?;
    let mut o = Map::new();
    o.insert("type".into(), json!(kind));
    for k in ["operator", "text", "rank", "percent", "bottom", "aboveAverage", "stopIfTrue"] {
        if let Some(v) = r.attr(k) {
            o.insert(if k == "operator" { "op".into() } else if k == "aboveAverage" { "above".into() } else { k.into() }, json!(v));
        }
    }
    let f: Vec<String> = r.children_named("formula").map(|f| f.text.trim().to_string()).collect();
    if !f.is_empty() {
        o.insert("f".into(), json!(f));
    }
    match kind {
        "colorScale" => {
            let cs = r.child("colorScale")?;
            o.insert("kinds".into(), json!(cs.children_named("cfvo").map(|c| c.attr("type").unwrap_or("min")).collect::<Vec<_>>()));
            o.insert("vals".into(), json!(cs.children_named("cfvo").map(|c| c.attr("val").unwrap_or("")).collect::<Vec<_>>()));
            o.insert("colors".into(), json!(cs.children_named("color").map(|c| argb(Some(c)).unwrap_or_else(|| "#ffffff".into())).collect::<Vec<_>>()));
        }
        "dataBar" => {
            o.insert("color".into(), json!(argb(r.child("dataBar").and_then(|d| d.child("color"))).unwrap_or_else(|| "#638ec6".into())));
        }
        _ => {
            let dxf = r.attr("dxfId").and_then(|d| d.parse::<usize>().ok()).and_then(|d| dxfs.get(d))?;
            let fill = dxf.child("fill").and_then(|f| f.child("patternFill"));
            if let Some(c) = argb(fill.and_then(|p| p.child("bgColor"))).or_else(|| argb(fill.and_then(|p| p.child("fgColor")))) {
                o.insert("fill".into(), json!(c));
            }
            let font = dxf.child("font");
            if let Some(c) = argb(font.and_then(|f| f.child("color"))) {
                o.insert("font".into(), json!(c));
            }
            if font.and_then(|f| f.child("b")).is_some_and(|b| b.attr("val") != Some("0")) {
                o.insert("b".into(), json!(true));
            }
        }
    }
    Some(Value::Object(o))
}

/// Charts, conditional formats and filters of an xlsx file (see the module comment).
pub fn extras(data: &[u8]) -> Result<Value> {
    let zip = Archive::open(data)?;
    let wb = parse_xml(&zip, "xl/workbook.xml")?.ok_or_else(|| anyhow!("not a spreadsheet"))?;
    let wb_rels = rels(&zip, "xl/workbook.xml");
    let list: Vec<&Node> = wb.find("sheets").map(|s| s.children_named("sheet").collect()).unwrap_or_default();
    let names: HashMap<String, String> = list.iter().enumerate().filter_map(|(n, s)| Some((s.attr("name")?.to_string(), (n + 1).to_string()))).collect();
    let dxfs: Vec<Node> = parse_xml(&zip, "xl/styles.xml")?.and_then(|d| d.find("dxfs").map(|x| x.children_named("dxf").cloned().collect())).unwrap_or_default();
    let mut out = Map::new();
    for (n, sh) in list.iter().enumerate() {
        let id = (n + 1).to_string();
        let Some(path) = sh.attr("id").and_then(|r| wb_rels.get(r)) else { continue };
        let Some(doc) = parse_xml(&zip, path)? else { continue };
        let Some(ws) = doc.child("worksheet") else { continue };
        let srels = rels(&zip, path);
        let mut charts = Vec::new();
        let mut pics = Vec::new();
        if let Some(dpath) = ws.child("drawing").and_then(|d| d.attr("id")).and_then(|r| srels.get(r))
            && let Some(dd) = parse_xml(&zip, dpath)?
        {
            let drels = rels(&zip, dpath);
            let root = dd.children.first();
            for (ai, anchor) in root.map(|r| r.children.iter().filter(|a| a.name.ends_with("Anchor")).collect::<Vec<_>>()).unwrap_or_default().into_iter().enumerate() {
                // Row, column, and the offsets into them in pixels.
                let pos = |n: Option<&Node>| -> Option<[f64; 4]> {
                    let n = n?;
                    let num = |k: &str| n.text_of(k).and_then(|v| v.parse::<f64>().ok());
                    Some([num("row")?, num("col")?, (num("rowOff").unwrap_or(0.0) / 9525.0).round(), (num("colOff").unwrap_or(0.0) / 9525.0).round()])
                };
                let Some(from) = pos(anchor.child("from")) else { continue };
                // A one-cell anchor has a size instead (in pixels, as offsets from its cell).
                let to = pos(anchor.child("to")).or_else(|| {
                    let ext = anchor.child("ext")?;
                    let w = (ext.attr("cx")?.parse::<f64>().ok()? / 9525.0).round();
                    let h = (ext.attr("cy")?.parse::<f64>().ok()? / 9525.0).round();
                    Some([from[0], from[1], from[2] + h, from[3] + w])
                });
                let Some(to) = to else { continue };
                // A picture: where it is in the package, for the editor to show.
                if let Some(pic) = anchor.find("pic")
                    && let Some(src) = pic.find("blip").and_then(|b| b.attr("embed")).and_then(|r| drels.get(r))
                {
                    pics.push(json!({ "from": from, "to": to, "src": src }));
                    continue;
                }
                let Some(cid) = anchor.find("chart").and_then(|c| c.attr("id")) else { continue };
                let Some(cpath) = drels.get(cid) else { continue };
                let Some(cd) = parse_xml(&zip, cpath)? else { continue };
                if let Some(mut c) = chart_json(&cd, &names, &id) {
                    c["from"] = json!(from);
                    c["to"] = json!(to);
                    c["x"] = json!(format!("{dpath}#{ai}"));
                    let simple = matches!(c["kind"].as_str(), Some("col" | "bar" | "line" | "area" | "pie" | "doughnut" | "scatter"));
                    let series = c["series"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    c["edit"] = json!(simple && !series.is_empty() && series.iter().all(|s| s.get("val").is_some()));
                    charts.push(c);
                }
            }
        }
        let mut cf = Vec::new();
        for f in ws.children_named("conditionalFormatting") {
            let ranges: Vec<[u32; 4]> = f.attr("sqref").unwrap_or("").split_whitespace().filter_map(area).collect();
            let mut rules: Vec<(i64, Value)> = f.children_named("cfRule").filter_map(|r| Some((r.attr("priority").and_then(|p| p.parse().ok()).unwrap_or(0), rule_json(r, &dxfs)?))).collect();
            rules.sort_by_key(|(p, _)| *p);
            if !ranges.is_empty() && !rules.is_empty() {
                cf.push(json!({ "ranges": ranges, "rules": rules.into_iter().map(|(_, r)| r).collect::<Vec<_>>() }));
            }
        }
        // Validation lists: values to choose from (written out or from cells).
        let mut dv = Vec::new();
        for v in ws.child("dataValidations").map(|d| d.children_named("dataValidation").collect::<Vec<_>>()).unwrap_or_default() {
            if v.attr("type") != Some("list") {
                continue;
            }
            let ranges: Vec<[u32; 4]> = v.attr("sqref").unwrap_or("").split_whitespace().filter_map(area).collect();
            let f = v.child("formula1").map(|f| f.text.trim().to_string()).unwrap_or_default();
            let (list, rref) = match f.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
                Some(items) => (Some(items.split(',').map(|x| x.trim().replace("\"\"", "\"")).filter(|x| !x.is_empty()).collect::<Vec<_>>()), None),
                None => (None, range(f.trim_start_matches('='), &names, &id)),
            };
            if ranges.is_empty() || (list.is_none() && rref.is_none()) {
                continue;
            }
            let strict = v.attr("errorStyle").is_none_or(|e| e == "stop") && v.attr("showErrorMessage").is_some_and(|x| x == "1" || x == "true");
            dv.push(json!({ "ranges": ranges, "list": list, "ref": rref, "strict": strict, "title": v.attr("errorTitle").unwrap_or(""), "error": v.attr("error").unwrap_or("") }));
        }
        // Notes (comments) on cells.
        let mut notes = Vec::new();
        for cpath in srels.values().filter(|p| p.rsplit('/').next().is_some_and(|f| f.starts_with("comments"))).cloned().collect::<Vec<_>>() {
            let Some(cd) = parse_xml(&zip, &cpath)? else { continue };
            let Some(root) = cd.child("comments") else { continue };
            let authors: Vec<String> = root.child("authors").map(|a| a.children_named("author").map(|x| x.text.clone()).collect()).unwrap_or_default();
            for cm in root.child("commentList").map(|l| l.children_named("comment").collect::<Vec<_>>()).unwrap_or_default() {
                let Some((r, c)) = cm.attr("ref").and_then(|x| parse_ref(x.split(':').next().unwrap_or(x))) else { continue };
                let mut ts = Vec::new();
                if let Some(t) = cm.child("text") {
                    t.find_all("t", &mut ts);
                }
                let text: String = ts.iter().map(|x| x.text.as_str()).collect();
                let author = cm.attr("authorId").and_then(|a| a.parse::<usize>().ok()).and_then(|a| authors.get(a)).cloned().unwrap_or_default();
                notes.push(json!({ "r": r, "c": c, "author": author, "text": text }));
            }
        }
        let filter = ws.child("autoFilter").and_then(|a| a.attr("ref")).and_then(area);
        // Sparklines: kind, colour and each one's data and cell.
        let mut sparks = Vec::new();
        for ext in ws.child("extLst").map(|e| e.children_named("ext").collect::<Vec<_>>()).unwrap_or_default() {
            let Some(groups) = ext.child("sparklineGroups") else { continue };
            for g in groups.children_named("sparklineGroup") {
                let color = g.child("colorSeries").and_then(|c| c.attr("rgb")).map(|c| c.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<String>()).unwrap_or_else(|| "376092".into());
                let items: Vec<[String; 2]> = g.child("sparklines").map(|l| l.children_named("sparkline").filter_map(|sp| Some([sp.child("f")?.text.trim().to_string(), sp.child("sqref")?.text.trim().to_string()])).collect()).unwrap_or_default();
                if !items.is_empty() {
                    sparks.push(json!({ "type": g.attr("type").unwrap_or("line"), "color": color, "markers": g.attr("markers").is_some_and(|m| m == "1" || m == "true"), "items": items }));
                }
            }
        }
        if !charts.is_empty() || !cf.is_empty() || filter.is_some() || !dv.is_empty() || !notes.is_empty() || !pics.is_empty() || !sparks.is_empty() {
            out.insert(id, json!({ "charts": charts, "cf": cf, "filter": filter, "dv": dv, "notes": notes, "pics": pics, "sparks": sparks }));
        }
    }
    Ok(json!({ "sheets": out }))
}

/// The charts of an xlsx file the editor takes over, by sheet id: as `G`
/// lines' charts (see `sheetchart`), keeping where they came from (`x`).
pub fn editable_charts(data: &[u8]) -> HashMap<String, Vec<crate::sheetfile::NewChart>> {
    let mut out: HashMap<String, Vec<crate::sheetfile::NewChart>> = HashMap::new();
    let Ok(v) = extras(data) else { return out };
    for (sid, sh) in v["sheets"].as_object().into_iter().flatten() {
        for (k, c) in sh["charts"].as_array().into_iter().flatten().enumerate() {
            if c["edit"] != json!(true) {
                continue;
            }
            let mut spec = c.clone();
            if let Some(o) = spec.as_object_mut() {
                o.remove("edit");
            }
            out.entry(sid.clone()).or_default().push(crate::sheetfile::NewChart { id: format!("f{sid}x{k}"), spec });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_is_a_colour() {
        let of = |val: &str| srgb(Some(&Node::parse(&format!("<c:spPr><a:solidFill><a:srgbClr val=\"{val}\"/></a:solidFill></c:spPr>")).unwrap()));
        assert_eq!(of("4472C4"), Some("#4472c4".into()));
        // The apps draw charts with it: nothing but a colour gets through.
        for bad in ["", "12345", "4472C4FF", "red", "000&quot;/&gt;&lt;b", "ä2345", "url(x)"] {
            assert_eq!(of(bad), None, "{bad}");
        }
    }

    #[test]
    fn chart_and_conditional_format_of_a_libreoffice_file() {
        let v = extras(include_bytes!("testdata/libreoffice-chart.xlsx")).unwrap();
        let s = &v["sheets"]["1"];
        let c = &s["charts"][0];
        assert_eq!(c["kind"], "col");
        assert_eq!(c["from"], json!([2.0, 4.0, 6.0, 84.0]));
        assert_eq!(c["series"].as_array().unwrap().len(), 2);
        assert_eq!(c["series"][0]["name"], "Umsatz");
        assert_eq!(c["series"][0]["val"], json!({ "sheet": "1", "r1": 1, "c1": 1, "r2": 4, "c2": 1 }));
        assert_eq!(c["series"][0]["color"], "#004586");
        let cf = &s["cf"][0];
        assert_eq!(cf["ranges"], json!([[1, 1, 4, 1]]));
        assert_eq!(cf["rules"][0]["type"], "cellIs");
        assert_eq!(cf["rules"][0]["op"], "greaterThan");
        assert_eq!(cf["rules"][0]["f"], json!(["110"]));
        assert_eq!(cf["rules"][0]["fill"], "#ccffcc");
        assert_eq!(cf["rules"][0]["font"], "#006600");
        assert_eq!(s["notes"][0], json!({ "r": 1, "c": 0, "author": s["notes"][0]["author"], "text": "Erster Monat" }));
        // Validation of a whole number between 0 and 1000 is no list.
        assert!(s["dv"].as_array().is_none_or(Vec::is_empty));
        // Lists, written out and from cells.
        let sheet = r#"<worksheet><sheetData/><dataValidations count="2"><dataValidation type="list" allowBlank="1" showErrorMessage="1" sqref="B2:B9 D2"><formula1>"Offen,In Arbeit,Erledigt"</formula1></dataValidation><dataValidation type="list" sqref="C2:C9"><formula1>$F$1:$F$3</formula1></dataValidation></dataValidations></worksheet>"#;
        let wb = r#"<workbook><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let rels = r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let file = crate::zipread::tests_support::stored_zip(&[("xl/workbook.xml", wb.as_bytes()), ("xl/_rels/workbook.xml.rels", rels.as_bytes()), ("xl/worksheets/sheet1.xml", sheet.as_bytes())]);
        let v = extras(&file).unwrap();
        let dv = &v["sheets"]["1"]["dv"];
        assert_eq!(dv[0]["ranges"], json!([[1, 1, 8, 1], [1, 3, 1, 3]]));
        assert_eq!(dv[0]["list"], json!(["Offen", "In Arbeit", "Erledigt"]));
        assert_eq!(dv[0]["strict"], true);
        assert_eq!(dv[1]["ref"], json!({ "sheet": "1", "r1": 0, "c1": 5, "r2": 2, "c2": 5 }));
        assert_eq!(dv[1]["strict"], false);
    }
}
