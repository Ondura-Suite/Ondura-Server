//! Cell notes (comments) of spreadsheets, as the editor keeps them.
//!
//! In the text form a note is an `N` line: sheet id, cell, author and text.
//! A document that starts with `O notes` took the file's notes over when it
//! was opened (only when every note drawing of the file holds notes and
//! nothing else); for its sheets whose notes changed, the comments part and
//! the VML drawing that places the notes are written anew. Without
//! `O notes` the file's notes stay as they are.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;

use crate::sheetchart::{add_rel, free_name, free_rid};
use crate::sheetfile::{cell_name, part_path, Book};
use crate::xlsxkeep::{close_of, events, local, prefix_of, rels_of, rels_path, EvKind};
use crate::xml::escape as x;
use crate::zipread::Archive;

const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// Sheet elements that come after `legacyDrawing`.
const AFTER_LEGACY: [&str; 8] = ["legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls", "webPublishItems", "tableParts", "extLst"];

/// The note drawings of the sheets of a workbook (VML parts).
fn note_drawings(zip: &Archive) -> Vec<String> {
    let mut out = Vec::new();
    for n in zip.names().filter(|n| n.starts_with("xl/worksheets/_rels/") && n.ends_with(".rels")) {
        let sheet = n.replace("_rels/", "").trim_end_matches(".rels").to_string();
        if let Ok(Some(r)) = zip.text(n) {
            for (_, ty, t) in rels_of(&r) {
                if ty.ends_with("/vmlDrawing") {
                    out.push(part_path(&sheet, &t));
                }
            }
        }
    }
    out
}

/// Whether the editor can take the file's notes over: every note drawing
/// holds notes only (no buttons, check boxes or other shapes) and there are
/// no threaded comments.
pub fn can_own(data: &[u8]) -> bool {
    let Ok(zip) = Archive::open(data) else { return false };
    // Threaded comments (Excel 365) live in parts of their own that would no
    // longer match.
    if zip.names().any(|n| n.contains("threadedComment")) {
        return false;
    }
    note_drawings(&zip).iter().all(|p| match zip.text(p) {
        Ok(Some(v)) => v.matches("<v:shape ").count() == v.matches("ObjectType=\"Note\"").count(),
        _ => true,
    })
}

/// A sheet's notes: cell (row, column) → (author, text).
pub type Notes = BTreeMap<(u32, u32), (String, String)>;

/// The file's notes by sheet id.
pub fn file_notes(data: &[u8]) -> HashMap<String, Notes> {
    let mut out: HashMap<String, Notes> = HashMap::new();
    let Ok(v) = crate::sheetlook::extras(data) else { return out };
    for (sid, sh) in v["sheets"].as_object().into_iter().flatten() {
        for n in sh["notes"].as_array().into_iter().flatten() {
            let (Some(r), Some(c)) = (n["r"].as_u64(), n["c"].as_u64()) else { continue };
            out.entry(sid.clone()).or_default().insert((r as u32, c as u32), (n["author"].as_str().unwrap_or("").to_string(), n["text"].as_str().unwrap_or("").to_string()));
        }
    }
    out
}

fn comments_xml(notes: &Notes) -> String {
    let mut authors: Vec<&str> = Vec::new();
    for (a, _) in notes.values() {
        if !authors.contains(&a.as_str()) {
            authors.push(a);
        }
    }
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<comments xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><authors>");
    for a in &authors {
        s.push_str(&format!("<author>{}</author>", x(a)));
    }
    s.push_str("</authors><commentList>");
    for ((r, c), (a, t)) in notes {
        let id = authors.iter().position(|x| x == a).unwrap_or(0);
        s.push_str(&format!("<comment ref=\"{}\" authorId=\"{id}\"><text><r><rPr><sz val=\"9\"/><rFont val=\"Tahoma\"/><family val=\"2\"/></rPr><t xml:space=\"preserve\">{}</t></r></text></comment>", cell_name(*r, *c), x(t)));
    }
    s.push_str("</commentList></comments>");
    s
}

/// The drawing that places the notes (hidden boxes beside their cells).
fn vml(notes: &Notes, block: usize) -> String {
    let mut s = format!("<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\"><o:shapelayout v:ext=\"edit\"><o:idmap v:ext=\"edit\" data=\"{block}\"/></o:shapelayout><v:shapetype id=\"_x0000_t202\" coordsize=\"21600,21600\" o:spt=\"202\" path=\"m,l,21600r21600,l21600,xe\"><v:stroke joinstyle=\"miter\"/><v:path gradientshapeok=\"t\" o:connecttype=\"rect\"/></v:shapetype>");
    for (k, (r, c)) in notes.keys().enumerate() {
        let id = block * 1024 + k + 1;
        s.push_str(&format!("<v:shape id=\"_x0000_s{id}\" type=\"#_x0000_t202\" style=\"position:absolute;margin-left:80pt;margin-top:2pt;width:108pt;height:60pt;z-index:{};visibility:hidden\" fillcolor=\"#ffffe1\" o:insetmode=\"auto\"><v:fill color2=\"#ffffe1\"/><v:shadow on=\"t\" color=\"black\" obscured=\"t\"/><v:path o:connecttype=\"none\"/><v:textbox style=\"mso-direction-alt:auto\"><div style=\"text-align:left\"></div></v:textbox><x:ClientData ObjectType=\"Note\"><x:MoveWithCells/><x:SizeWithCells/><x:Anchor>{}, 15, {}, 2, {}, 15, {}, 16</x:Anchor><x:AutoFill>False</x:AutoFill><x:Row>{r}</x:Row><x:Column>{c}</x:Column></x:ClientData></v:shape>", k + 1, c + 1, r, c + 3, r + 4));
    }
    s.push_str("</xml>");
    s
}

/// Write the notes of the sheets (`(sheet id, sheet part)`) whose notes
/// changed: comments part, note drawing, relationships, the sheet's
/// `legacyDrawing` and content types.
pub(crate) fn write_notes(zip: &Archive, orig: &[u8], changed: &mut BTreeMap<String, String>, book: &Book, parts: &[(String, String)]) -> Result<()> {
    if !book.own_notes {
        return Ok(());
    }
    let text = |changed: &BTreeMap<String, String>, n: &str| -> Result<Option<String>> {
        Ok(match changed.get(n) {
            Some(t) => Some(t.clone()),
            None => zip.text(n)?,
        })
    };
    let before = file_notes(orig);
    let mut types: Vec<(String, &str)> = Vec::new();
    for (i, (sid, part)) in parts.iter().enumerate() {
        let Some(sheet) = book.sheets.iter().find(|s| &s.id == sid) else { continue };
        let empty = BTreeMap::new();
        if &sheet.notes == before.get(sid).unwrap_or(&empty) {
            continue;
        }
        let Some(mut sheet_xml) = text(changed, part)? else { continue };
        let rels_name = rels_path(part);
        let mut rels = text(changed, &rels_name)?;
        let have = rels.as_deref().map(rels_of).unwrap_or_default();
        let comments = match have.iter().find(|(_, t, _)| t.ends_with("/comments")) {
            Some((_, _, t)) => part_path(part, t),
            None => {
                let p = free_name(zip, changed, "xl/comments", "xml");
                let rid = free_rid(rels.as_deref(), "rIdN");
                rels = Some(add_rel(rels, &rid, "comments", &format!("../{}", p.trim_start_matches("xl/"))));
                types.push((p.clone(), "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"));
                p
            }
        };
        let drawing = match have.iter().find(|(_, t, _)| t.ends_with("/vmlDrawing")) {
            Some((_, _, t)) => part_path(part, t),
            None => {
                let p = free_name(zip, changed, "xl/drawings/vmlDrawing", "vml");
                let rid = free_rid(rels.as_deref(), "rIdN");
                rels = Some(add_rel(rels, &rid, "vmlDrawing", &format!("../drawings/{}", p.rsplit('/').next().unwrap_or(""))));
                types.push(("ext:vml".into(), "application/vnd.openxmlformats-officedocument.vmlDrawing"));
                // The sheet points at the drawing, in its place.
                if !sheet_xml.contains("legacyDrawing ") {
                    let evs = events(&sheet_xml)?;
                    if let Some(root) = evs.iter().position(|e| matches!(&e.kind, EvKind::Open { name, .. } if local(name.as_bytes()) == "worksheet")) {
                        let pre = match &evs[root].kind {
                            EvKind::Open { name, .. } => prefix_of(name.as_bytes()),
                            _ => String::new(),
                        };
                        let end = close_of(&evs, root);
                        let mut at = evs[end].start;
                        let mut k = root + 1;
                        while k < end {
                            let (name, open) = match &evs[k].kind {
                                EvKind::Open { name, .. } => (name.clone(), true),
                                EvKind::Empty { name, .. } => (name.clone(), false),
                                _ => {
                                    k += 1;
                                    continue;
                                }
                            };
                            if AFTER_LEGACY.contains(&local(name.as_bytes()).as_str()) {
                                at = evs[k].start;
                                break;
                            }
                            k = if open { close_of(&evs, k) } else { k } + 1;
                        }
                        sheet_xml.insert_str(at, &format!("<{pre}legacyDrawing xmlns:r=\"{REL_NS}\" r:id=\"{rid}\"/>"));
                        changed.insert(part.clone(), sheet_xml.clone());
                    }
                }
                p
            }
        };
        changed.insert(comments, comments_xml(&sheet.notes));
        changed.insert(drawing, vml(&sheet.notes, 100 + i));
        if let Some(r) = rels {
            changed.insert(rels_name, r);
        }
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheetfile::{read_xlsx, write_xlsx};

    #[test]
    fn notes_are_written() {
        // A file with a note at A2 ("Erster Monat"): changed, and one added.
        let file: &[u8] = include_bytes!("testdata/libreoffice-chart.xlsx");
        assert!(can_own(file));
        let mut book = read_xlsx(file).unwrap();
        book.own_notes = true;
        for (sid, n) in file_notes(file) {
            if let Some(s) = book.sheets.iter_mut().find(|s| s.id == sid) {
                s.notes = n;
            }
        }
        let s = &mut book.sheets[0];
        assert_eq!(s.notes.get(&(1, 0)).map(|n| n.1.as_str()), Some("Erster Monat"));
        s.notes.insert((1, 0), ("Anna".into(), "Januar, geändert".into()));
        s.notes.insert((2, 2), ("Niklas".into(), "Prüfen & melden".into()));
        let book = crate::sheetfile::Book::parse(&book.to_text());
        let out = crate::xlsxkeep::write_onto(file, &book, &Default::default()).unwrap();
        let back = file_notes(&out);
        let n = &back["1"];
        assert_eq!(n[&(1, 0)], ("Anna".to_string(), "Januar, geändert".to_string()));
        assert_eq!(n[&(2, 2)].1, "Prüfen & melden");
        assert!(read_xlsx(&out).is_ok());
        // A sheet without notes gets its parts.
        let plain = write_xlsx(&crate::sheetfile::Book::parse("S\t1\tTabelle\nC\t1\tA1\t5\t\n"), &Default::default());
        let mut b2 = read_xlsx(&plain).unwrap();
        b2.own_notes = true;
        b2.sheets[0].notes.insert((0, 0), ("Anna".into(), "Neu".into()));
        let out2 = crate::xlsxkeep::write_onto(&plain, &b2, &Default::default()).unwrap();
        assert_eq!(file_notes(&out2)["1"][&(0, 0)].1, "Neu");
        let zip = Archive::open(&out2).unwrap();
        let sheet = zip.text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(sheet.contains("legacyDrawing"), "{sheet}");
        let ct = zip.text("[Content_Types].xml").unwrap().unwrap();
        assert!(ct.contains("comments+xml") && ct.contains("Extension=\"vml\""));
    }

    #[test]
    fn conditional_formats_are_written() {
        let file: &[u8] = include_bytes!("testdata/libreoffice-chart.xlsx");
        let mut book = read_xlsx(file).unwrap();
        book.sheets[0].formats.push(crate::sheetfile::NewChart { id: "f1".into(), spec: serde_json::json!({ "ranges": [[1, 2, 4, 2]], "rules": [{ "type": "cellIs", "op": "greaterThan", "f": ["65"], "fill": "#ffc7ce", "font": "#9c0006" }] }) });
        book.sheets[0].formats.push(crate::sheetfile::NewChart { id: "f2".into(), spec: serde_json::json!({ "ranges": [[1, 1, 4, 1]], "rules": [{ "type": "colorScale", "colors": ["#f8696b", "#ffeb84", "#63be7b"] }] }) });
        book.sheets[0].formats.push(crate::sheetfile::NewChart { id: "f3".into(), spec: serde_json::json!({ "ranges": [[0, 0, 4, 0]], "rules": [{ "type": "containsText", "text": "Feb", "fill": "#c6efce" }] }) });
        let book = crate::sheetfile::Book::parse(&book.to_text());
        assert_eq!(book.sheets[0].formats.len(), 3);
        let out = crate::xlsxkeep::write_onto(file, &book, &Default::default()).unwrap();
        let v = crate::sheetlook::extras(&out).unwrap();
        let cf = v["sheets"]["1"]["cf"].as_array().unwrap();
        let rules: Vec<&serde_json::Value> = cf.iter().flat_map(|c| c["rules"].as_array().unwrap().iter()).collect();
        assert!(rules.iter().any(|r| r["type"] == "cellIs" && r["op"] == "greaterThan" && r["f"] == serde_json::json!(["65"]) && r["fill"] == "#ffc7ce"), "{cf:?}");
        assert!(rules.iter().any(|r| r["type"] == "colorScale"));
        assert!(rules.iter().any(|r| r["type"] == "containsText" && r["text"] == "Feb"));
        // The file's own rule stays.
        assert!(rules.iter().any(|r| r["f"] == serde_json::json!(["110"])));
        assert!(read_xlsx(&out).is_ok());
    }

    #[test]
    fn dropdown_lists_are_written() {
        let file: &[u8] = include_bytes!("testdata/libreoffice-chart.xlsx");
        let mut book = read_xlsx(file).unwrap();
        book.sheets[0].lists.push(((1, 5, 4, 5), vec!["Offen".into(), "In Arbeit".into(), "Erledigt".into()]));
        let book = crate::sheetfile::Book::parse(&book.to_text());
        assert_eq!(book.sheets[0].lists.len(), 1);
        let out = crate::xlsxkeep::write_onto(file, &book, &Default::default()).unwrap();
        let v = crate::sheetlook::extras(&out).unwrap();
        let dv = v["sheets"]["1"]["dv"].as_array().unwrap();
        assert!(dv.iter().any(|d| d["list"] == serde_json::json!(["Offen", "In Arbeit", "Erledigt"]) && d["ranges"] == serde_json::json!([[1, 5, 4, 5]])), "{dv:?}");
        // The file's own validation stays too.
        let count = |d: &[u8]| Archive::open(d).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap().matches("dataValidation ").count();
        assert_eq!(count(&out), count(file) + 1);
        let plain = write_xlsx(&crate::sheetfile::Book::parse("S\t1\tT\nC\t1\tA1\tx\t\nV\t1\tB2:B3\tja\u{1f}nein\n"), &Default::default());
        let b2 = crate::sheetfile::Book::parse("S\t1\tT\nC\t1\tA1\tx\t\nV\t1\tB2:B3\tja\u{1f}nein\n");
        let out2 = crate::xlsxkeep::write_onto(&plain, &b2, &Default::default()).unwrap();
        let sheet = Archive::open(&out2).unwrap().text("xl/worksheets/sheet1.xml").unwrap().unwrap();
        assert!(sheet.contains("<formula1>&quot;ja,nein&quot;</formula1>") || sheet.contains("<formula1>\"ja,nein\"</formula1>"), "{sheet}");
        assert!(read_xlsx(&out2).is_ok());
    }
}
