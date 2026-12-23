//! Damaged files and damaged text forms must not bring the Office readers
//! and writers down: they answer with an error or a file, never a panic.
//! (The text forms come from the browser, so anyone who may edit a file can
//! put anything into them.)

const FILES: [(&str, &[u8]); 9] = [
    ("pdf", include_bytes!("testdata/forms.pdf")),
    ("pdf", include_bytes!("testdata/forms-objstm.pdf")),
    ("pdf", include_bytes!("testdata/tagged.pdf")),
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

/// What the editor does with a PDF and its text form: writes it back, also
/// without its first page, and with a part of every page redacted.
fn edit_pdf(d: &[u8], t: &str) {
    let _ = crate::pdfedit::write_onto(d, t);
    let first = t.lines().position(|l| l.starts_with("P "));
    let fewer: Vec<&str> = t.lines().enumerate().filter(|(i, _)| Some(*i) != first).map(|(_, l)| l).collect();
    let _ = crate::pdfedit::write_onto(d, &fewer.join("\n"));
    let marks: String = (0..3).map(|p| format!("\nA {{\"id\":\"m{p}\",\"p\":{p},\"k\":\"redact\",\"q\":[60,790,200,790,60,600,200,600]}}")).collect();
    let _ = crate::pdfedit::redact(d, &format!("{t}{marks}"), &no_uploads);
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
                        edit_pdf(&d, &t);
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
                "pdf" => edit_pdf(data, &t),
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

/// Runs `f` and notes where it panicked, if it did.
fn noting(fails: &mut std::collections::BTreeSet<String>, f: impl FnOnce() + std::panic::UnwindSafe) {
    static AT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(|i| {
        *AT.lock().unwrap_or_else(|e| e.into_inner()) = i.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
    }));
    let r = std::panic::catch_unwind(f);
    std::panic::set_hook(old);
    if r.is_err() {
        fails.insert(AT.lock().unwrap_or_else(|e| e.into_inner()).clone());
    }
}

/// What the readers and writers do with a file or text form of `kind`.
fn run_all(kind: &str, d: &[u8]) {
    let _ = crate::officeprev::preview(kind, d);
    let _ = crate::dlp::attachment_text(&format!("a.{kind}"), "", d);
    match kind {
        "pdf" => {
            if let Ok(t) = crate::pdfedit::read_pdf(d) {
                edit_pdf(d, &t);
            }
            let _ = crate::pdfedit::view_copy(d);
        }
        "docx" => {
            if let Ok(t) = crate::docxfile::read_docx(d) {
                let _ = crate::docxfile::write_onto(d, &t);
            }
        }
        "pptx" => {
            if let Ok(t) = crate::pptxfile::read_pptx(d) {
                let _ = crate::pptxfile::write_onto(d, &t, &no_uploads);
            }
        }
        "xlsx" => {
            if let Ok(b) = crate::sheetfile::read_xlsx(d) {
                let _ = crate::xlsxkeep::write_onto(d, &b, &Default::default());
            }
            let _ = (crate::sheetlook::extras(d), crate::sheetlook::editable_charts(d), crate::sheetpivot::file_pivots(d), crate::sheetnotes::file_notes(d));
        }
        "ods" => {
            if let Ok((b, v)) = crate::odf::read_ods(d) {
                let _ = crate::odswrite::write_ods(&b, &v);
            }
        }
        "odt" => {
            let _ = (crate::odf::odt_text(d), crate::odf::odt_keeps(d), crate::odf::odt_to_docx(d));
            if let Ok(t) = crate::odf::odt_session_text(d) {
                let _ = crate::odtwrite::write_odt(&t, &no_uploads);
            }
        }
        _ => {
            let _ = (crate::odf::odp_to_pptx(d), crate::odf::odp_effects(d), crate::odf::odp_motion_kept(d));
            if let Ok((_, t)) = crate::odf::odp_session(d) {
                let _ = crate::odpwrite::write_odp(&t, &no_uploads);
            }
        }
    }
}

/// Every number a file names, made huge, one name at a time: a count,
/// width or span from the file must not decide how much memory is set
/// aside or how long a loop runs (running out of memory ends the server).
#[test]
fn readers_survive_huge_numbers() {
    let files: Vec<(&str, &[u8])> = FILES.into_iter().chain([("odp", &include_bytes!("testdata/libreoffice.odp")[..]), ("xlsx", &include_bytes!("testdata/libreoffice-chart.xlsx")[..]), ("pptx", &include_bytes!("testdata/table.pptx")[..]), ("odt", &include_bytes!("testdata/pictures-comments.odt")[..])]).collect();
    let attr = regex::Regex::new(r#"([A-Za-z:_-]+)="-?[0-9]+(?:\.[0-9]+)?(?:cm|mm|in|pt|%)?""#).unwrap();
    let pdf_key = regex::bytes::Regex::new(r"/([A-Za-z]+)\s+[0-9]+\b").unwrap();
    let mut tried = 0;
    let mut fails = std::collections::BTreeSet::new();
    for (kind, data) in files {
        if kind == "pdf" {
            let names: std::collections::BTreeSet<Vec<u8>> = pdf_key.captures_iter(data).map(|c| c[1].to_vec()).collect();
            for name in names {
                for big in ["4000000000", "99999999999999999999"] {
                    let key = regex::bytes::Regex::new(&format!(r"/{}\s+[0-9]+\b", String::from_utf8_lossy(&name))).unwrap();
                    let d = key.replace_all(data, format!("/{} {big}", String::from_utf8_lossy(&name)).as_bytes()).into_owned();
                    tried += 1;
                    noting(&mut fails, move || run_all(kind, &d));
                }
            }
            continue;
        }
        let zip = crate::zipread::Archive::open(data).unwrap();
        let parts: Vec<(String, Vec<u8>)> = zip.names().map(str::to_string).collect::<Vec<_>>().into_iter().filter_map(|n| zip.read(&n).ok().flatten().map(|b| (n, b))).collect();
        let mut names = std::collections::BTreeSet::new();
        for (n, b) in &parts {
            if (n.ends_with(".xml") || n.ends_with(".rels"))
                && let Ok(t) = std::str::from_utf8(b)
            {
                names.extend(attr.captures_iter(t).map(|c| c[1].to_string()));
            }
        }
        for name in names {
            let key = regex::Regex::new(&format!(r#"{}="-?[0-9]+(?:\.[0-9]+)?((?:cm|mm|in|pt|%)?)""#, regex::escape(&name))).unwrap();
            for big in ["4000000000", "99999999999999999999"] {
                let out: Vec<crate::zipread::OutEntry> = parts
                    .iter()
                    .map(|(n, b)| match std::str::from_utf8(b) {
                        Ok(t) if n.ends_with(".xml") || n.ends_with(".rels") => crate::zipread::OutEntry::new(n, key.replace_all(t, format!("{name}=\"{big}$1\"")).as_bytes()),
                        _ => crate::zipread::OutEntry::new(n, b),
                    })
                    .collect();
                tried += 1;
                let d = crate::zipread::write(&out);
                noting(&mut fails, move || run_all(kind, &d));
            }
        }
    }
    assert!(tried > 300, "only {tried} numbers found in the sample files");
    assert!(fails.is_empty(), "panics at {fails:#?}");
}

/// The same for the text forms the browser sends back.
#[test]
fn writers_survive_huge_numbers() {
    let prop = regex::Regex::new(r#"([A-Za-z_]+)(=|":)-?[0-9]+(?:\.[0-9]+)?"#).unwrap();
    let area = regex::Regex::new(r"\b([A-Z]{1,3}[0-9]+):[A-Z]{1,3}[0-9]+\b").unwrap();
    let mut tried = 0;
    let mut fails = std::collections::BTreeSet::new();
    let files: Vec<(&str, &[u8])> = FILES.into_iter().chain([("odp", &include_bytes!("testdata/libreoffice.odp")[..]), ("pptx", &include_bytes!("testdata/table.pptx")[..]), ("odt", &include_bytes!("testdata/pictures-comments.odt")[..]), ("docx", &include_bytes!("testdata/comments.docx")[..])]).collect();
    for (kind, data) in files {
        let text = match kind {
            "pdf" => crate::pdfedit::read_pdf(data).unwrap(),
            "pptx" => crate::pptxfile::read_pptx(data).unwrap(),
            "docx" => crate::docxfile::read_docx(data).unwrap(),
            "xlsx" => crate::sheetfile::read_xlsx(data).unwrap().to_text(),
            "ods" => crate::odf::read_ods(data).unwrap().0.to_text(),
            "odt" => crate::odf::odt_session_text(data).unwrap(),
            _ => crate::odf::odp_session(data).unwrap().1,
        };
        // The sheet form names areas and has numbers in tab-separated fields.
        if kind == "xlsx" || kind == "ods" {
            let mut variants = vec![area.replace_all(&text, "$1:XFD1048576").into_owned(), area.replace_all(&text, "$1:ZZZ4000000000").into_owned()];
            let fields: std::collections::BTreeSet<(String, usize)> = text.lines().flat_map(|l| { let f: Vec<&str> = l.split('\t').collect(); (1..f.len()).filter(|k| f[*k].parse::<f64>().is_ok()).map(|k| (f[0].to_string(), k)).collect::<Vec<_>>() }).collect();
            for (tag, k) in fields {
                for big in ["4000000000", "1048576", "-1"] {
                    variants.push(text.lines().map(|l| { let mut f: Vec<&str> = l.split('\t').collect(); if f[0] == tag && k < f.len() && f[k].parse::<f64>().is_ok() { f[k] = big; } f.join("\t") }).collect::<Vec<_>>().join("\n"));
                }
            }
            for t in variants {
                tried += 1;
                noting(&mut fails, move || {
                    let b = crate::sheetfile::Book::parse(&t);
                    let _ = crate::sheetfile::write_xlsx(&b, &Default::default());
                    let _ = crate::odswrite::write_ods(&b, &Default::default());
                    if kind == "xlsx" {
                        let _ = crate::xlsxkeep::write_onto(data, &b, &Default::default());
                    }
                    let _ = b.to_text();
                });
            }
        }
        let names: std::collections::BTreeSet<(String, String)> = prop.captures_iter(&text).map(|c| (c[1].to_string(), c[2].to_string())).collect();
        for (name, sep) in names {
            let key = regex::Regex::new(&format!(r#"\b{}{}-?[0-9]+(?:\.[0-9]+)?"#, regex::escape(&name), regex::escape(&sep))).unwrap();
            for big in ["4000000000", "99999999999999999999", "-1"] {
                let t = key.replace_all(&text, format!("{name}{sep}{big}")).into_owned();
                tried += 1;
                noting(&mut fails, move || match kind {
                    "pdf" => edit_pdf(data, &t),
                    "pptx" => {
                        let _ = crate::pptxfile::write_onto(data, &t, &no_uploads);
                    }
                    "docx" => {
                        let _ = crate::docxfile::write_onto(data, &t);
                    }
                    "xlsx" | "ods" => {
                        let b = crate::sheetfile::Book::parse(&t);
                        let _ = crate::sheetfile::write_xlsx(&b, &Default::default());
                        let _ = crate::odswrite::write_ods(&b, &Default::default());
                        if kind == "xlsx" {
                            let _ = crate::xlsxkeep::write_onto(data, &b, &Default::default());
                        }
                    }
                    "odt" => {
                        let _ = crate::odtwrite::write_odt(&t, &no_uploads);
                    }
                    _ => {
                        let _ = crate::odpwrite::write_odp(&t, &no_uploads);
                    }
                });
            }
        }
    }
    assert!(tried > 100, "only {tried} numbers found in the text forms");
    assert!(fails.is_empty(), "panics at {fails:#?}");
}
