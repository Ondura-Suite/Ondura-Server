//! Redaction: what is marked (`Redact` annotations, kind `redact` in the
//! editor) is taken out of the file for real, not just covered.
//!
//! On each page with marks: the glyphs inside the marked areas are removed
//! from the page's text ([`pagetext::strip`]), pictures and form XObjects
//! overlapping them are removed ([`pagetext::drop_pictures`]), and black
//! boxes are drawn over the areas. Annotations and form fields overlapping
//! a mark go (a field's value too). The file is then written anew with only
//! the objects still in use, so neither earlier revisions nor the removed
//! content stay in it. Vector drawings under a mark stay (covered).

use super::*;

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
    for (i, page) in model.pages.iter().enumerate() {
        let Some(bx) = boxes.get(&i) else { continue };
        let res = pdf.rdict(page.resources.as_ref());
        let content = pagetext::page_content(&pdf, &page.dict)?;
        let (content, _) = pagetext::strip(&pdf, &content, &res, bx)?;
        let (content, _) = pagetext::drop_pictures(&pdf, &content, &res, bx)?;
        let mut out = b"q\n".to_vec();
        out.extend_from_slice(&content);
        out.extend_from_slice(b"\nQ\nq 0 0 0 rg\n");
        for b in bx {
            out.extend_from_slice(format!("{} {} {} {} re f\n", n(b[0]), n(b[1]), n(b[2] - b[0]), n(b[3] - b[1])).as_bytes());
        }
        out.extend_from_slice(b"Q\n");
        let stream = ch.add(Obj::Stream(Dict::default().with("Filter", Obj::name_of("FlateDecode")), pagetext::zlib(&out)));
        let mut d = page.dict.clone();
        d.set("Contents", stream);
        d.set("Resources", Obj::Dict(res));
        let mut keep = Vec::new();
        for a in &page.annots {
            let num = if let Obj::Ref(n, _) = a { Some(*n) } else { None };
            if num.is_some_and(|n| dropped.contains(&n)) {
                continue;
            }
            let ad = pdf.rdict(Some(a));
            if pdf.rect(ad.get("Rect")).is_some_and(|r| bx.iter().any(|b| pagetext::overlaps(r, *b))) {
                if let Some(n) = num {
                    dropped.insert(n);
                }
                continue;
            }
            keep.push(a.clone());
        }
        d.set("Annots", Obj::Array(keep));
        ch.set(&pdf, page.num, Obj::Dict(d));
    }
    // Form fields whose widget went: their values go too, and they leave the form.
    let gone_fields: HashSet<u32> = model.fields.iter().filter(|f| f.widgets.iter().any(|w| dropped.contains(w))).map(|f| f.num).collect();
    for f in &gone_fields {
        if let Obj::Dict(mut fd) = pdf.get(*f) {
            fd.remove("V");
            ch.set(&pdf, *f, Obj::Dict(fd));
        }
    }
    if !gone_fields.is_empty()
        && let Some(Obj::Ref(root_num, _)) = pdf.trailer.get("Root").cloned()
    {
        let mut root = pdf.rdict(Some(&Obj::Ref(root_num, 0)));
        let (form_num, mut form) = match root.get("AcroForm") {
            Some(Obj::Ref(n, _)) => (Some(*n), pdf.rdict(Some(&Obj::Ref(*n, 0)))),
            other => (None, pdf.rdict(other)),
        };
        let fields: Vec<Obj> = form.get("Fields").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(<[Obj]>::to_vec)).unwrap_or_default();
        form.set("Fields", Obj::Array(fields.into_iter().filter(|o| !matches!(o, Obj::Ref(n, _) if gone_fields.contains(n) || dropped.contains(n))).collect()));
        match form_num {
            Some(n) => ch.set(&pdf, n, Obj::Dict(form)),
            None => {
                root.set("AcroForm", Obj::Dict(form));
                ch.set(&pdf, root_num, Obj::Dict(root));
            }
        }
    }
    Ok((rewrite(&pdf, &ch, &dropped), count))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A one-page PDF with two lines of Helvetica text and a note on the first.
    pub(crate) fn sample() -> Vec<u8> {
        let content = b"BT /F1 12 Tf 72 700 Td (Geheim 4711) Tj ET BT /F1 12 Tf 72 650 Td (Oeffentlich) Tj ET";
        let objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [6 0 R] >>".to_vec(),
            [format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(), content, b"\nendstream"].concat(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            b"<< /Type /Annot /Subtype /Text /Rect [80 700 100 720] /Contents (Notiz zu 4711) >>".to_vec(),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offs = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offs.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let x = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f\r\n", objs.len() + 1).as_bytes());
        for o in offs {
            out.extend_from_slice(format!("{o:010} 00000 n\r\n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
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
        let pdf = Pdf::load(&out).unwrap();
        let model = Model::read(&pdf).unwrap();
        let content = String::from_utf8_lossy(&pagetext::page_content(&pdf, &model.pages[0].dict).unwrap()).into_owned();
        assert!(!content.contains("Geheim") && !content.contains("4711"), "{content}");
        assert!(content.contains("Oeffentlich") && content.contains("re f"), "{content}");
        // The note over the area went, no mark is left, and nothing of the
        // old content is anywhere in the file.
        assert!(model.annots.is_empty());
        let raw = String::from_utf8_lossy(&out);
        assert!(!raw.contains("Geheim") && !raw.contains("4711"));
        assert!(redact(&out, &read_pdf(&out).unwrap(), &no_sources).is_err());
    }
}
