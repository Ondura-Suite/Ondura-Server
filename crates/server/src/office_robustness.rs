//! Damaged files and damaged text forms must not bring the Office readers
//! and writers down: they answer with an error or a file, never a panic.
//! (The text forms come from the browser, so anyone who may edit a file can
//! put anything into them.)

const FILES: [(&str, &[u8]); 8] = [
    ("pdf", include_bytes!("testdata/forms.pdf")),
    ("pdf", include_bytes!("testdata/forms-objstm.pdf")),
    ("pptx", include_bytes!("testdata/libreoffice.pptx")),
    ("docx", include_bytes!("testdata/libreoffice.docx")),
    ("xlsx", include_bytes!("testdata/libreoffice-chart.xlsx")),
    ("xlsx", include_bytes!("testdata/libreoffice-rich.xlsx")),
    ("ods", include_bytes!("testdata/libreoffice.ods")),
    ("odt", include_bytes!("testdata/libreoffice.odt")),
];

/// A small xorshift generator, so every run tries the same cases.
struct Rnd(u64);

impl Rnd {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn no_uploads(_: &str) -> Option<Vec<u8>> {
    None
}

#[test]
fn readers_survive_damaged_files() {
    let mut rnd = Rnd(12345);
    let mut fails = Vec::new();
    for (kind, data) in FILES {
        for round in 0..200 {
            let mut d = data.to_vec();
            if round % 3 == 0 {
                d.truncate(rnd.below(data.len()));
            } else {
                for _ in 0..1 + rnd.below(8) {
                    let i = rnd.below(d.len());
                    d[i] = rnd.next() as u8;
                }
            }
            let r = std::panic::catch_unwind(move || match kind {
                "pdf" => {
                    if let Ok(t) = crate::pdfedit::read_pdf(&d) {
                        let _ = crate::pdfedit::write_onto(&d, &t);
                        let _ = crate::pdfedit::view_copy(&d);
                    }
                }
                "pptx" => {
                    if let Ok(t) = crate::pptxfile::read_pptx(&d) {
                        let _ = crate::pptxfile::write_onto(&d, &t, &no_uploads);
                    }
                }
                "docx" => {
                    if let Ok(t) = crate::docxfile::read_docx(&d) {
                        let _ = crate::docxfile::write_onto(&d, &t);
                    }
                }
                "xlsx" => {
                    if let Ok(b) = crate::sheetfile::read_xlsx(&d) {
                        let _ = crate::xlsxkeep::write_onto(&d, &b, &Default::default());
                    }
                    let _ = crate::sheetlook::extras(&d);
                }
                "ods" => {
                    let _ = crate::odf::read_ods(&d);
                }
                _ => {
                    let _ = crate::odf::odt_to_docx(&d);
                }
            });
            if r.is_err() {
                fails.push(format!("{kind} round {round}"));
            }
        }
    }
    assert!(fails.is_empty(), "{fails:?}");
}

#[test]
fn writers_survive_damaged_text() {
    let mut rnd = Rnd(987654);
    let pieces = ["\t", "\n", ":", ";", "=", "-1", "999999999", "{", "}", "[", "]", "\"", ",", "x=", "t=", "cs=", "0", "\u{1e}", "\u{1f}", "S\t", "E\t", "P\t", "C\t1\tA1\t", "X\t1\trow\t0\t-5\t", "M\t1\tA1:ZZZ99999", "1e308", "NaN", "\"k\":\"pic\"", "null"];
    let mut fails = Vec::new();
    for (kind, data) in FILES.into_iter().filter(|(k, _)| !k.starts_with("od")) {
        let text = match kind {
            "pdf" => crate::pdfedit::read_pdf(data).unwrap(),
            "pptx" => crate::pptxfile::read_pptx(data).unwrap(),
            "docx" => crate::docxfile::read_docx(data).unwrap(),
            _ => crate::sheetfile::read_xlsx(data).unwrap().to_text(),
        };
        for round in 0..250 {
            let mut t: Vec<char> = text.chars().collect();
            for _ in 0..1 + rnd.below(6) {
                let i = rnd.below(t.len());
                match rnd.below(3) {
                    0 => {
                        for (j, c) in pieces[rnd.below(pieces.len())].chars().enumerate() {
                            t.insert((i + j).min(t.len()), c);
                        }
                    }
                    1 => {
                        let n = rnd.below(12);
                        t.drain(i..(i + n).min(t.len()));
                    }
                    _ => {
                        if i < t.len() {
                            t[i] = char::from_u32(rnd.below(128) as u32).unwrap_or('x');
                        }
                    }
                }
            }
            let t: String = t.into_iter().collect();
            let r = std::panic::catch_unwind(move || match kind {
                "pdf" => {
                    let _ = crate::pdfedit::write_onto(data, &t);
                }
                "pptx" => {
                    let _ = crate::pptxfile::write_onto(data, &t, &no_uploads);
                }
                "docx" => {
                    let _ = crate::docxfile::write_onto(data, &t);
                }
                _ => {
                    let b = crate::sheetfile::Book::parse(&t);
                    let _ = crate::xlsxkeep::write_onto(data, &b, &Default::default());
                    let _ = crate::sheetfile::write_xlsx(&b, &Default::default());
                }
            });
            if r.is_err() {
                fails.push(format!("{kind} round {round}"));
            }
        }
    }
    assert!(fails.is_empty(), "{fails:?}");
}

/// The package with a macro project, as a file with macros would have it.
fn with_macros(data: &[u8], main: &str, plain_type: &str, macro_type: &str) -> Vec<u8> {
    let zip = crate::zipread::Archive::open(data).unwrap();
    let (dir, file) = main.rsplit_once('/').unwrap();
    let rels = format!("{dir}/_rels/{file}.rels");
    let mut out = Vec::new();
    for name in zip.names().map(str::to_string).collect::<Vec<_>>() {
        let mut part = zip.read(&name).unwrap().unwrap();
        if name == "[Content_Types].xml" {
            let s = String::from_utf8(part).unwrap();
            assert!(s.contains(plain_type), "{main}: {s}");
            let s = s.replace(plain_type, macro_type).replace(
                "</Types>",
                &format!("<Override PartName=\"/{dir}/vbaProject.bin\" ContentType=\"application/vnd.ms-office.vbaProject\"/></Types>"),
            );
            part = s.into_bytes();
        } else if name == rels {
            let s = String::from_utf8(part).unwrap().replace(
                "</Relationships>",
                "<Relationship Id=\"rIdVba1\" Type=\"http://schemas.microsoft.com/office/2006/relationships/vbaProject\" Target=\"vbaProject.bin\"/></Relationships>",
            );
            part = s.into_bytes();
        }
        out.push(crate::zipread::OutEntry::new(&name, &part));
    }
    out.push(crate::zipread::OutEntry::new(&format!("{dir}/vbaProject.bin"), b"\xd0\xcf\x11\xe0 macro project"));
    crate::zipread::write(&out)
}

fn assert_macros_kept(file: &[u8], dir: &str, macro_type: &str) {
    let zip = crate::zipread::Archive::open(file).unwrap();
    assert_eq!(zip.read(&format!("{dir}/vbaProject.bin")).unwrap().as_deref(), Some(&b"\xd0\xcf\x11\xe0 macro project"[..]), "{dir}");
    let types = zip.text("[Content_Types].xml").unwrap().unwrap();
    assert!(types.contains(macro_type) && types.contains("vbaProject"), "{types}");
    let rels = zip.names().find(|n| n.starts_with(&format!("{dir}/_rels/"))).map(str::to_string).unwrap();
    assert!(zip.text(&rels).unwrap().unwrap().contains("vbaProject.bin"), "{rels}");
}

#[test]
fn files_with_macros_keep_them_when_saved() {
    let ct = "application/vnd.openxmlformats-officedocument.";
    let doc = with_macros(include_bytes!("testdata/libreoffice.docx"), "word/document.xml", &format!("{ct}wordprocessingml.document.main+xml"), "application/vnd.ms-word.document.macroEnabled.main+xml");
    let text = crate::docxfile::read_docx(&doc).unwrap();
    assert_macros_kept(&crate::docxfile::write_with(&doc, &text, &no_uploads).unwrap(), "word", "macroEnabled");

    let book = with_macros(include_bytes!("testdata/libreoffice-rich.xlsx"), "xl/workbook.xml", &format!("{ct}spreadsheetml.sheet.main+xml"), "application/vnd.ms-excel.sheet.macroEnabled.main+xml");
    let mut b = crate::sheetfile::read_xlsx(&book).unwrap();
    b = crate::sheetfile::Book::parse(&b.to_text());
    assert_macros_kept(&crate::xlsxkeep::write_onto_with(&book, &b, &Default::default(), &no_uploads).unwrap(), "xl", "macroEnabled");

    let deck = with_macros(include_bytes!("testdata/libreoffice.pptx"), "ppt/presentation.xml", &format!("{ct}presentationml.presentation.main+xml"), "application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml");
    let text = crate::pptxfile::read_pptx(&deck).unwrap();
    assert_macros_kept(&crate::pptxfile::write_onto(&deck, &text, &no_uploads).unwrap(), "ppt", "macroEnabled");
}

/// `open`…`close` nested `depth` times around `leaf`, put in front of the
/// first `anchor` of every XML part of the file that has one.
fn nested(data: &[u8], anchor: &str, open: &str, close: &str, leaf: &str, depth: usize) -> Option<Vec<u8>> {
    let zip = crate::zipread::Archive::open(data).ok()?;
    let names: Vec<String> = zip.names().map(str::to_string).collect();
    let mut hit = false;
    let mut out = Vec::new();
    for n in &names {
        let mut bytes = zip.read(n).ok()??;
        if (n.ends_with(".xml") || n.ends_with(".rels"))
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(at) = text.find(anchor)
        {
            hit = true;
            bytes = format!("{}{}{leaf}{}{}", &text[..at], open.repeat(depth), close.repeat(depth), &text[at..]).into_bytes();
        }
        out.push(crate::zipread::OutEntry::new(n, &bytes));
    }
    hit.then(|| crate::zipread::write(&out))
}

/// Files whose XML is nested as deep as the readers take it, and far
/// deeper: read with an error or a result, never with a stack that runs
/// out (which would end the whole server, not only the request).
#[test]
fn readers_survive_endless_nesting() {
    const P: &str = "<w:p><w:r><w:t>x</w:t></w:r></w:p>";
    const TP: &str = "<text:p>x</text:p>";
    // (kind, anchor, open, close, leaf)
    let cases: [(&str, &str, &str, &str, &str); 22] = [
        ("docx", "<w:p", "<w:tbl><w:tr><w:tc>", "</w:tc></w:tr></w:tbl>", P),
        ("docx", "<w:p", "<w:sdt><w:sdtContent>", "</w:sdtContent></w:sdt>", P),
        ("docx", "<w:p", "<w:p><w:r><w:pict><v:shape><v:textbox><w:txbxContent>", "</w:txbxContent></v:textbox></v:shape></w:pict></w:r></w:p>", P),
        ("docx", "<w:r", "<w:ins w:id=\"1\">", "</w:ins>", "<w:r><w:t>x</w:t></w:r>"),
        ("docx", "<w:r", "<w:hyperlink><w:smartTag>", "</w:smartTag></w:hyperlink>", "<w:r><w:t>x</w:t></w:r>"),
        ("docx", "<w:r", "<m:oMath><m:f><m:num>", "</m:num><m:den><m:r><m:t>2</m:t></m:r></m:den></m:f></m:oMath>", "<m:r><m:t>1</m:t></m:r>"),
        ("docx", "<w:body", "<x>", "</x>", ""),
        ("pptx", "<p:sp>", "<p:grpSp>", "</p:grpSp>", ""),
        ("pptx", "<p:sp>", "<mc:AlternateContent><mc:Choice>", "</mc:Choice></mc:AlternateContent>", ""),
        ("pptx", "<a:p>", "<a:p><a:r><a:rPr><a:hlinkClick>", "</a:hlinkClick></a:rPr></a:r></a:p>", ""),
        ("pptx", "<p:cSld", "<x>", "</x>", ""),
        ("xlsx", "<row", "<x>", "</x>", ""),
        ("xlsx", "<sheetData", "<extLst><ext>", "</ext></extLst>", ""),
        ("xlsx", "<c:plotArea", "<c:plotArea><c:barChart><c:ser>", "</c:ser></c:barChart></c:plotArea>", ""),
        ("xlsx", "<si>", "<si><r>", "</r></si>", "<t>x</t>"),
        ("ods", "<table:table-row", "<table:table-row><table:table-cell><table:table>", "</table:table></table:table-cell></table:table-row>", ""),
        ("ods", "<text:p", "<text:p><text:span>", "</text:span></text:p>", "x"),
        ("odt", "<text:p", "<text:section>", "</text:section>", TP),
        ("odt", "<text:p", "<text:list><text:list-item>", "</text:list-item></text:list>", TP),
        ("odt", "<text:p", "<table:table><table:table-row><table:table-cell>", "</table:table-cell></table:table-row></table:table>", TP),
        ("odt", "<text:p", "<text:p><draw:frame><draw:text-box>", "</draw:text-box></draw:frame></text:p>", TP),
        ("odp", "<draw:frame", "<draw:g>", "</draw:g>", ""),
    ];
    let files: Vec<(&str, &[u8])> = FILES.into_iter().chain([("odp", &include_bytes!("testdata/libreoffice.odp")[..]), ("docx", &include_bytes!("testdata/chart.docx")[..]), ("pptx", &include_bytes!("testdata/chart.pptx")[..])]).collect();
    let mut tried = 0;
    for (kind, anchor, open, close, leaf) in cases {
        let tags = open.matches('<').count();
        for (_, data) in files.iter().filter(|(k, _)| *k == kind) {
            for depth in [150 / tags, 20_000] {
                let Some(d) = nested(data, anchor, open, close, leaf, depth) else { continue };
                tried += 1;
                let _ = crate::officeprev::preview(kind, &d);
                let _ = crate::dlp::attachment_text(&format!("a.{kind}"), "", &d);
                match kind {
                    "docx" => {
                        if let Ok(t) = crate::docxfile::read_docx(&d) {
                            let _ = crate::docxfile::write_onto(&d, &t);
                        }
                    }
                    "pptx" => {
                        if let Ok(t) = crate::pptxfile::read_pptx(&d) {
                            let _ = crate::pptxfile::write_onto(&d, &t, &no_uploads);
                        }
                    }
                    "xlsx" => {
                        if let Ok(b) = crate::sheetfile::read_xlsx(&d) {
                            let _ = crate::xlsxkeep::write_onto(&d, &b, &Default::default());
                        }
                        let _ = (crate::sheetlook::extras(&d), crate::sheetlook::editable_charts(&d), crate::sheetpivot::file_pivots(&d), crate::sheetnotes::file_notes(&d));
                    }
                    "ods" => {
                        let _ = crate::odf::read_ods(&d);
                    }
                    "odt" => {
                        let _ = (crate::odf::odt_text(&d), crate::odf::odt_keeps(&d), crate::odf::odt_session_text(&d), crate::odf::odt_to_docx(&d));
                    }
                    _ => {
                        let _ = (crate::odf::odp_to_pptx(&d), crate::odf::odp_session(&d), crate::odf::odp_effects(&d), crate::odf::odp_motion_kept(&d));
                    }
                }
            }
        }
    }
    assert!(tried >= 30, "only {tried} cases found their place in the sample files");
}
