//! Redaction: what is marked (`Redact` annotations, kind `redact` in the
//! editor) is taken out of the file for real, not just covered.
//!
//! On each page with marks: the glyphs inside the marked areas are removed
//! from the page's text ([`pagetext::strip`]), pictures overlapping them and
//! drawings inside them too ([`pagetext::drop_drawn`]); forms (pieces of
//! content drawn as one) that overlap them are replaced by copies cleaned
//! the same way. Black boxes are drawn over the areas. Annotations and form
//! fields overlapping a mark go (a field's value too), and so does what else
//! tells of the page: its small preview, texts for screen readers, the
//! copies programs keep of their own. The file is then written anew with
//! only the objects still in use, and those lists of pictures and fonts that
//! pages share only keep what is still drawn ([`clean::tidy`]). So neither
//! earlier revisions nor the removed content stay in it. Drawings that reach
//! beyond a mark stay (covered).

use super::pagetext::{M, Take};
use super::*;

/// Forms in forms are looked into this deep, and this many of them copied.
const MAX_DEPTH: usize = 12;
const MAX_COPIES: usize = 2000;

/// The marks of a page, applied to its content.
struct Eraser<'a> {
    pdf: &'a Pdf<'a>,
    ch: &'a mut Changes,
    boxes: &'a [[f64; 4]],
    /// Objects the content led to before.
    loose: &'a mut HashSet<u32>,
    copies: usize,
}

impl Eraser<'_> {
    /// The content without what the marks cover, and the resources it still
    /// uses. `at` is where it stands on the page.
    fn content(&mut self, content: &[u8], res: &Dict, at: M, depth: usize) -> Result<(Vec<u8>, Dict)> {
        let (pdf, boxes) = (self.pdf, self.boxes);
        let (content, _) = pagetext::strip(pdf, content, res, boxes, at, Take::Covered)?;
        let mut forms = pdf.rdict(res.get("XObject"));
        let had = forms.0.len();
        let content = pagetext::drop_drawn(pdf, &content, res, boxes, at, &mut |d, raw, at| {
            if depth >= MAX_DEPTH || self.copies >= MAX_COPIES {
                return Ok(None);
            }
            self.copies += 1;
            let own = match d.get("Resources") {
                Some(r) => {
                    self.loose.extend(clean::behind(pdf, self.ch, r, &clean::KINDS));
                    pdf.rdict(Some(r))
                }
                None => res.clone(),
            };
            let (content, own) = self.content(&decode(d, raw)?, &own, at, depth + 1)?;
            let mut d = d.clone();
            for key in ["DecodeParms", "DP", "PieceInfo", "Metadata", "LastModified", "AF", "Ref", "OPI"] {
                d.remove(key);
            }
            d.set("Resources", Obj::Dict(own));
            d.set("Filter", Obj::name_of("FlateDecode"));
            let copy = self.ch.add(Obj::Stream(d, pagetext::zlib(&content)));
            let name = (self.copies..).map(|i| format!("Red{i}")).find(|n| forms.get(n).is_none()).unwrap_or_default();
            forms.set(&name, copy);
            Ok(Some(name))
        })?;
        let mut res = res.clone();
        if forms.0.len() > had {
            res.set("XObject", Obj::Dict(forms));
        }
        // Texts that stand for the content, kept apart from it. (Layers stay.)
        let mut properties = pdf.rdict(res.get("Properties"));
        for (_, o) in &mut properties.0 {
            let d = pdf.rdict(Some(o));
            if !matches!(d.get("Type").and_then(Obj::name), Some("OCG" | "OCMD"))
                && let Some(plain) = pagetext::plain_properties(&d)
            {
                *o = Obj::Dict(plain);
            }
        }
        if !properties.0.is_empty() {
            res.set("Properties", Obj::Dict(properties));
        }
        let used = clean::used(pdf, self.ch, vec![content.clone()], &res);
        let res = clean::pruned(pdf, self.ch, &res, &used).unwrap_or(res);
        Ok((content, res))
    }
}

/// Applies the marks of the edited state `text` onto `orig`. Returns the new
/// file and how many areas were redacted.
pub fn redact(orig: &[u8], text: &str, sources: Sources) -> Result<(Vec<u8>, usize)> {
    let data = write_with(orig, text, sources)?;
    let pdf = Pdf::load(&data).context("reading the PDF")?;
    let model = Model::read(&pdf)?;
    let mut ch = Changes::new(&pdf);
    let mut dropped: HashSet<u32> = HashSet::new();
    let mut boxes: HashMap<usize, Vec<[f64; 4]>> = HashMap::new();
    for (num, a) in &model.annots {
        if a.k != "redact" {
            continue;
        }
        dropped.insert(*num);
        for q in quads(&a.q) {
            if let Some(b) = bbox_of(q.iter().copied(), 0.0) {
                boxes.entry(a.p).or_default().push(b);
            }
        }
    }
    if boxes.is_empty() {
        bail!("Nothing is marked for redaction.");
    }
    let count = boxes.values().map(Vec::len).sum();
    let mut pages: HashSet<u32> = HashSet::new();
    let mut loose: HashSet<u32> = HashSet::new();
    let mut in_use: HashSet<u32> = HashSet::new();
    for (i, page) in model.pages.iter().enumerate() {
        let Some(bx) = boxes.get(&i) else { continue };
        pages.insert(page.num);
        if let Some(r) = &page.resources {
            loose.extend(clean::behind(&pdf, &ch, r, &clean::KINDS));
        }
        let content = pagetext::page_content(&|o| pdf.resolve(o), &page.dict)?;
        let mut eraser = Eraser { pdf: &pdf, ch: &mut ch, boxes: bx, loose: &mut loose, copies: 0 };
        let (content, res) = eraser.content(&content, &pdf.rdict(page.resources.as_ref()), M::I, 0)?;
        let res = Obj::Dict(res);
        in_use.extend(clean::behind(&pdf, &ch, &res, &clean::KINDS));
        let mut out = b"q\n".to_vec();
        out.extend_from_slice(&content);
        out.extend_from_slice(b"\nQ\nq 0 0 0 rg\n");
        for b in bx {
            out.extend_from_slice(format!("{} {} {} {} re f\n", n(b[0]), n(b[1]), n(b[2] - b[0]), n(b[3] - b[1])).as_bytes());
        }
        out.extend_from_slice(b"Q\n");
        let stream = ch.add(Obj::Stream(Dict::default().with("Filter", Obj::name_of("FlateDecode")), pagetext::zlib(&out)));
        let mut d = page.dict.clone();
        // The page as it was, in small or as its program knows it.
        for key in ["Thumb", "PieceInfo", "Metadata", "LastModified", "AF"] {
            d.remove(key);
        }
        d.set("Contents", stream);
        d.set("Resources", res);
        d.set("Annots", Obj::Array(notes_left(&pdf, page, bx, &mut dropped)));
        ch.set(&pdf, page.num, Obj::Dict(d));
    }
    loose.retain(|n| !in_use.contains(n));
    // Form fields whose widget went: their values go too, and they leave the form.
    clean::drop_fields(&pdf, &mut ch, &mut dropped, None);
    clean::structure(&pdf, &mut ch, &mut dropped, &pages, Some(&loose));
    clean::drop_previews(&pdf, &mut ch, &model);
    clean::tidy(&pdf, &mut ch, &dropped, &loose, true)?;
    Ok((rewrite(&pdf, &ch, &dropped), count))
}

/// The annotations of a page that don't overlap a mark, nor belong to one
/// that does: its pop-up window, answers to it. The others are `dropped`.
fn notes_left(pdf: &Pdf, page: &Page, boxes: &[[f64; 4]], dropped: &mut HashSet<u32>) -> Vec<Obj> {
    let num = |o: Option<&Obj>| if let Some(Obj::Ref(n, _)) = o { Some(*n) } else { None };
    let mut keep = Vec::new();
    let mut belong: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut gone: Vec<u32> = Vec::new();
    for a in &page.annots {
        let d = pdf.rdict(Some(a));
        let me = num(Some(a));
        let marked = me.is_some_and(|n| dropped.contains(&n)) || pdf.rect(d.get("Rect")).is_some_and(|r| boxes.iter().any(|b| pagetext::overlaps(r, *b)));
        if marked {
            gone.extend(me);
            continue;
        }
        let parent = if d.get("Subtype").and_then(Obj::name) == Some("Popup") { d.get("Parent") } else { d.get("IRT") };
        if let (Some(me), Some(parent)) = (me, num(parent)) {
            belong.entry(parent).or_default().push(me);
        }
        keep.push(a.clone());
    }
    while let Some(n) = gone.pop() {
        gone.extend(belong.remove(&n).unwrap_or_default());
        dropped.insert(n);
    }
    keep.retain(|a| num(Some(a)).is_none_or(|n| !dropped.contains(&n)));
    keep
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PDF from its objects (numbered from 1; the first is the catalog).
    pub(crate) fn file(objects: &[String]) -> Vec<u8> {
        create::assemble(&objects.iter().map(|o| o.as_bytes().to_vec()).collect::<Vec<_>>())
    }

    pub(crate) fn stream(dict: &str, data: &str) -> String {
        format!("<< {dict} /Length {} >>\nstream\n{data}\nendstream", data.len())
    }

    /// A one-page PDF with two lines of Helvetica text and a note on the first.
    pub(crate) fn sample() -> Vec<u8> {
        file(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [6 0 R] >>".into(),
            stream("", "BT /F1 12 Tf 72 700 Td (Geheim 4711) Tj ET BT /F1 12 Tf 72 650 Td (Oeffentlich) Tj ET"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            "<< /Type /Annot /Subtype /Text /Rect [80 700 100 720] /Contents (Notiz zu 4711) >>".into(),
        ])
    }

    /// Everything a file holds, its streams unpacked.
    pub(crate) fn inside(data: &[u8]) -> String {
        let pdf = Pdf::load(data).unwrap();
        let mut out = Vec::new();
        for num in pdf.xref.keys() {
            let o = pdf.get(*num);
            if let Obj::Stream(d, raw) = &o {
                out.extend(decode(d, raw).unwrap_or_default());
            }
            write_obj(&mut out, &o, ALL);
        }
        String::from_utf8_lossy(&out).into_owned() + &String::from_utf8_lossy(data)
    }

    /// The text a page shows, in single-byte codes.
    fn shown(data: &[u8], page: usize) -> String {
        let pdf = Pdf::load(data).unwrap();
        let content = pagetext::page_content(&|o| pdf.resolve(o), &Model::read(&pdf).unwrap().pages[page].dict).unwrap();
        let mut out = String::new();
        pagetext::each(&content, |op| {
            let mut parts = op.args.clone();
            if let [Obj::Array(a)] = &op.args[..] {
                parts = a.clone();
            }
            for p in &parts {
                if let Obj::Str(s) = p {
                    out.extend(s.iter().map(|b| *b as char));
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }

    /// The file with these areas of its first page redacted.
    pub(crate) fn erased(orig: &[u8], areas: &[[f64; 4]]) -> Vec<u8> {
        let mut st = State::parse(&read_pdf(orig).unwrap());
        for (i, [x0, y0, x1, y1]) in areas.iter().copied().enumerate() {
            st.annots.push(Annot { id: format!("x{i}"), p: 0, k: "redact".into(), q: vec![x0, y1, x1, y1, x0, y0, x1, y0], ..Default::default() });
        }
        let (out, n) = redact(orig, &st.text(), &no_sources).unwrap();
        assert_eq!(n, areas.len());
        out
    }

    /// A page with this content and these resources; more objects from 5 on.
    fn page(content: &str, resources: &str, more: &[String]) -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << {resources} >> /Contents 4 0 R >>"),
            stream("", content),
        ];
        objects.extend_from_slice(more);
        file(&objects)
    }

    #[test]
    fn marked_text_is_gone() {
        let orig = sample();
        let mut st = State::parse(&read_pdf(&orig).unwrap());
        // Mark the first line.
        let w = text_width("Geheim 4711", 12.0);
        st.annots.push(Annot { id: "x".into(), p: 0, k: "redact".into(), q: vec![70.0, 714.0, 74.0 + w, 714.0, 70.0, 696.0, 74.0 + w, 696.0], ..Default::default() });
        let marked = write_onto(&orig, &st.text()).unwrap();
        // Marks are kept as Redact annotations until applied.
        assert!(State::parse(&read_pdf(&marked).unwrap()).annots.iter().any(|a| a.k == "redact"));
        let (out, n) = redact(&orig, &st.text(), &no_sources).unwrap();
        assert_eq!(n, 1);
        let content = inside(&out);
        assert!(!content.contains("Geheim") && !content.contains("4711"), "{content}");
        assert!(content.contains("Oeffentlich") && content.contains("re f"), "{content}");
        // The note over the area went, and no mark is left.
        assert!(Model::read(&Pdf::load(&out).unwrap()).unwrap().annots.is_empty());
        assert!(redact(&out, &read_pdf(&out).unwrap(), &no_sources).is_err());
    }

    /// Two pages with one list of pictures and fonts, as many programs write
    /// them, and all the places that tell of the first one's picture.
    #[test]
    fn marked_pictures_leave_the_file() {
        let picture = |data: &str| stream("/Type /XObject /Subtype /Image /Width 4 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8", data);
        let orig = file(&[
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 12 0 R /MarkInfo << /Marked true >> /Metadata 15 0 R /PieceInfo << /Prog << /Private (PIECE-SECRET) >> >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 6 0 R /Thumb 11 0 R /StructParents 0 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 7 0 R >>".into(),
            "<< /Font << /F1 8 0 R >> /XObject << /Im1 9 0 R /Im2 10 0 R /Fm1 14 0 R >> /Properties << /P0 << /ActualText (LIST-SECRET) >> /L0 << /Type /OCG /Name (Ebene) >> >> >>".into(),
            stream("", "/Span << /ActualText (ACTUAL-SECRET) /MCID 0 >> BDC q 100 0 0 50 72 600 cm /Im1 Do Q EMC /Span /P0 BDC EMC /OC /L0 BDC BT /F1 12 Tf 72 700 Td (Harmlos) Tj ET EMC"),
            stream("", "q 100 0 0 50 72 600 cm /Im2 Do Q /Fm1 Do BT /F1 12 Tf 72 700 Td (Zweite) Tj ET"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            picture("PICSECRT"),
            picture("PICOTHER"),
            picture("THUMBSEC"),
            "<< /Type /StructTreeRoot /K [13 0 R] >>".into(),
            "<< /S /Document /P 12 0 R /T (TITLE-SECRET) /K [ << /S /Figure /Pg 3 0 R /Alt (ALT-SECRET) /A << /O /Layout /BBox [72 600 172 650] /Summary (SUM-SECRET) >> /K 0 >> << /S /P /Pg 4 0 R /Alt (Andere) >> ] >>".into(),
            // A form without resources of its own takes the page's.
            stream("/Type /XObject /Subtype /Form /BBox [0 0 100 100]", "BT /F1 9 Tf 5 5 Td (Formular) Tj ET"),
            stream("/Type /Metadata /Subtype /XML", "<x><xmp:Thumbnails><xmpGImg:image>META-SECRET</xmpGImg:image></xmp:Thumbnails></x>"),
        ]);
        let out = erased(&orig, &[[70.0, 590.0, 180.0, 660.0]]);
        let all = inside(&out);
        for secret in ["PICSECRT", "THUMBSEC", "SECRET"] {
            assert!(!all.contains(secret), "{secret} is still in the file");
        }
        for kept in ["PICOTHER", "Harmlos", "Zweite", "Formular", "Andere", "Ebene", "/BBox [72 600 172 650]"] {
            assert!(all.contains(kept), "{kept} is gone");
        }
        // Each page has what it draws.
        let pdf = Pdf::load(&out).unwrap();
        let lists: Vec<Vec<String>> = Model::read(&pdf).unwrap().pages.iter().map(|p| pdf.rdict(pdf.rdict(p.resources.as_ref()).get("XObject")).0.into_iter().map(|(k, _)| k).collect()).collect();
        assert_eq!(lists, vec![vec![], vec!["Im2".to_string(), "Fm1".into()]]);
    }

    #[test]
    fn text_is_found_in_any_font() {
        // The word in the middle of a line in the standard fonts, which state no widths.
        for (name, encoding, line) in [("Times-Bold", "", "Konto Nr. 4711 bitte sperren"), ("Helvetica-Bold", "/Encoding /WinAnsiEncoding", "M\\374ller \\(\\304\\326\\) ist 4711 und mehr"), ("Times-Roman", "/Encoding << /Differences [1 /M /udieresis /l] >>", "\\1\\2\\3\\3er zahlt 4711 zur\\2ck")] {
            let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /{name} {encoding} >>");
            let orig = page(&format!("BT /F1 20 Tf 50 700 Td ({line}) Tj ET"), "/Font << /F1 5 0 R >>", std::slice::from_ref(&font));
            // As a viewer measures it.
            let pdf = Pdf::load(&orig).unwrap();
            let codes = shown(&orig, 0);
            let at = codes.find("4711").unwrap();
            let width = |t: &str| pagetext::tests::width(&pdf, &pdf.rdict(Some(&Obj::Ref(5, 0))), &t.chars().map(|c| c as u8).collect::<Vec<_>>()) * 20.0;
            let from = 50.0 + width(&codes[..at]);
            let out = erased(&orig, &[[from, 695.0, from + width("4711"), 715.0]]);
            assert_eq!(shown(&out, 0), codes.replace("4711", ""), "{name}");
        }
        // An encoding of its own with single bytes for a font of many characters.
        let cmap = "/CMapName /Own def /WMode 0 def 1 begincodespacerange <00> <ff> endcodespacerange 1 begincidrange <20> <7e> 100 endcidrange 1 begincidchar <41> 7 endcidchar";
        let more = [
            "<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding 6 0 R /DescendantFonts [7 0 R] >>".to_string(),
            stream("/Type /CMap", cmap),
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /X /DW 500 /W [7 [2000]] >>".into(),
        ];
        let orig = page("BT /F1 10 Tf 100 700 Td (AB secret) Tj 0 -20 Td (more) Tj ET", "/Font << /F1 5 0 R >>", &more);
        // "A" is 20 wide, the others 5: "secret" runs from 130 to 160.
        assert_eq!(shown(&erased(&orig, &[[130.0, 698.0, 160.0, 710.0]]), 0), "AB more");
        // One that is only named can't be measured: all of a line near a mark goes.
        let named = ["<< /Type /Font /Subtype /Type0 /BaseFont /X /Encoding /90ms-RKSJ-H /DescendantFonts [6 0 R] >>".to_string(), "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /X >>".into()];
        let orig = page("BT /F1 10 Tf 100 700 Td (secret) Tj (close) Tj 0 -20 Td (more) Tj ET", "/Font << /F1 5 0 R >>", &named);
        assert_eq!(shown(&erased(&orig, &[[120.0, 698.0, 130.0, 710.0]]), 0), "more");
        // A font set along with other things, and text without any.
        let state = ["<< /Type /ExtGState /Font [6 0 R 10] >>".to_string(), "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into()];
        let orig = page("BT /G gs 100 700 Td (A secret) Tj ET", "/ExtGState << /G 5 0 R >>", &state);
        assert_eq!(shown(&erased(&orig, &[[112.0, 698.0, 160.0, 710.0]]), 0), "A ");
        assert_eq!(shown(&erased(&page("BT 100 700 Td (secret) Tj ET", "", &[]), &[[90.0, 690.0, 160.0, 710.0]]), 0), "");
        // The upper half of the letters covered, and the line above only touched.
        let courier = ["<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_string()];
        let orig = page("BT /F1 10 Tf 100 710 Td (above) Tj 0 -10 Td (secret) Tj ET", "/Font << /F1 5 0 R >>", &courier);
        assert_eq!(shown(&erased(&orig, &[[99.0, 703.5, 140.0, 709.5]]), 0), "above");
    }

    /// Text drawn as shapes goes, lines and boxes that lead on stay.
    #[test]
    fn drawings_inside_a_mark_are_gone() {
        let letter = "100 700 m 100 706 l 103 710 106 706 106 700 c h 102 702 m 104 702 l 104 704 l h";
        let content = format!("Q q 0.9 g 50 690 300 30 re f {letter} 200 700 m 206 706 l 206 700 l h f 40 700 m 400 700 l S {letter} W n 0 0 612 792 re f Q q {letter} 210 700 m 220 700 l 220 710 l h W* n 0 0 612 792 re f 2 0 0 2 0 0 cm");
        let out = erased(&page(&content, "", &[]), &[[98.0, 698.0, 110.0, 712.0]]);
        let all = inside(&out);
        assert!(!all.contains("103 710 106 706"), "{all}");
        for kept in ["50 690 300 30 re", "200 700 m 206 706 l", "40 700 m 400 700 l S", "0 0 0 0 re", "210 700 m 220 700 l 220 710 l h W* n"] {
            assert!(all.contains(kept), "{kept}: {all}");
        }
        // What was saved is restored before the black boxes are drawn.
        let pdf = Pdf::load(&out).unwrap();
        let content = pagetext::page_content(&|o| pdf.resolve(o), &Model::read(&pdf).unwrap().pages[0].dict).unwrap();
        let (mut open, mut least) = (0, 0);
        pagetext::each(&content, |op| {
            open += i32::from(op.name == "q") - i32::from(op.name == "Q");
            least = least.min(open);
            assert!(op.name != "rg" || open == 1);
            Ok(())
        })
        .unwrap();
        assert_eq!((open, least), (0, 0));
        // Filled with a pattern that shows text.
        let pattern = [stream("/Type /Pattern /PatternType 1 /PaintType 1 /BBox [0 0 9 9] /XStep 9 /YStep 9 /Resources << >>", "BT /F1 9 Tf (WALLPAPER) Tj ET")];
        let out = erased(&page("/Pattern cs /P1 scn 50 600 300 300 re f 0 g 9 9 9 9 re f", "/Pattern << /P1 5 0 R >>", &pattern), &[[98.0, 698.0, 110.0, 712.0]]);
        assert!(!inside(&out).contains("WALLPAPER") && inside(&out).contains("9 9 9 9 re f"));
    }

    /// A page drawn as one form keeps all that isn't marked.
    #[test]
    fn forms_are_cleaned_inside() {
        let more = [
            stream("/Type /XObject /Subtype /Form /BBox [0 0 300 400] /Matrix [2 0 0 2 0 0] /PieceInfo << /X (PIECE-SECRET) >> /Resources << /Font << /F1 7 0 R >> /XObject << /Fm2 6 0 R /Fm3 6 0 R >> >>", "BT /F1 5 Tf 50 350 Td (Geheim 4711) Tj 0 -50 Td (Offen) Tj ET q 1 0 0 1 0 0 cm /Fm2 Do Q q 1 0 0 1 0 -200 cm /Fm3 Do Q"),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 300 400]", "BT /F1 5 Tf 50 340 Td (Kopfz. 4712) Tj ET"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        ];
        let orig = page("/Fm1 Do BT /F1 10 Tf 72 100 Td (Seite) Tj ET", "/Font << /F1 7 0 R >> /XObject << /Fm1 5 0 R >>", &more);
        // "4711" and the "4712" ten below it, twice as large on the page.
        let out = erased(&orig, &[[141.5, 675.0, 172.0, 712.0]]);
        let all = inside(&out);
        assert!(!all.contains("Geheim 4711") && !all.contains("PIECE-SECRET"), "{all}");
        // The same form further down wasn't marked and still shows its number.
        assert!(all.contains("<47656865696d20>") && all.contains("<4b6f70667a2e20>") && all.contains("(Offen)") && all.contains("(Kopfz. 4712)"), "{all}");
    }

    #[test]
    fn notes_and_fields_go_with_their_values() {
        let orig = file(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [8 0 R 11 0 R] /CO [9 0 R 11 0 R] /XFA (XFA-SECRET) >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Annots [5 0 R 6 0 R 7 0 R 10 0 R 11 0 R 12 0 R] >>".into(),
            stream("", ""),
            // An answer to an answer to the marked note, listed before it, and its window.
            "<< /Type /Annot /Subtype /Text /Rect [300 300 320 320] /Contents (REPLY-SECRET) /IRT 6 0 R >>".into(),
            "<< /Type /Annot /Subtype /Text /Rect [300 340 320 360] /Contents (REPLY-SECRET) /IRT 7 0 R >>".into(),
            "<< /Type /Annot /Subtype /Text /Rect [100 700 120 720] /Contents (NOTE-SECRET) >>".into(),
            // A field below a named one, which holds a value for all below it.
            "<< /T (person) /V (PARENT-SECRET) /Kids [9 0 R 13 0 R] >>".into(),
            "<< /T (name) /Parent 8 0 R /FT /Ch /V (VALUE-SECRET) /DV (VALUE-SECRET) /RV (VALUE-SECRET) /I [3] /Kids [10 0 R] >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 9 0 R /Rect [100 690 200 710] /MK << /CA (MK-SECRET) >> >>".into(),
            "<< /Type /Annot /Subtype /Widget /T (ort) /FT /Tx /V (Offen) /Rect [100 500 200 520] >>".into(),
            "<< /Type /Annot /Subtype /Popup /Parent 7 0 R /Rect [400 400 500 500] /Contents (POPUP-SECRET) >>".into(),
            "<< /T (leer) /Parent 8 0 R /FT /Tx /V (Bleibt) /Rect [0 0 1 1] >>".into(),
        ]);
        let out = erased(&orig, &[[95.0, 695.0, 210.0, 725.0]]);
        let all = inside(&out);
        assert!(!all.contains("SECRET"), "{all}");
        assert!(all.contains("(Offen)") && all.contains("(Bleibt)"), "{all}");
        let pdf = Pdf::load(&out).unwrap();
        let model = Model::read(&pdf).unwrap();
        assert_eq!(model.pages[0].annots, vec![Obj::Ref(11, 0)]);
        assert_eq!(model.fields.iter().map(|f| f.field.n.as_str()).collect::<Vec<_>>(), ["ort"]);
        let form = pdf.rdict(pdf.rdict(pdf.trailer.get("Root")).get("AcroForm"));
        assert_eq!((form.get("Fields"), form.get("CO")), (Some(&Obj::Array(vec![Obj::Ref(8, 0), Obj::Ref(11, 0)])), Some(&Obj::Array(vec![Obj::Ref(11, 0)]))));
    }
}
