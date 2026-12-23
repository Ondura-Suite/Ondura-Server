//! Digital signatures in PDF files, with the S/MIME certificate of the
//! account (see [`crate::smime`]).
//!
//! Signing adds, as an incremental update (so earlier signatures stay
//! valid), a signature field with a `/Sig` value: `adbe.pkcs7.detached`, a
//! CMS SignedData over the file's bytes except the signature itself
//! (`/ByteRange`), made by [`crate::smime::cms::sign`]. The field is
//! invisible or shows a box with the signer's name and the time. Checking
//! reads every signature field, verifies the CMS over its byte range and
//! says whether the file was changed after signing.

use super::*;
use crate::smime::cert::{self, Cert};
use crate::smime::cms;
use crate::smime::key::PrivateKey;

/// Room for the signature (bytes; written as hex, twice as long).
const SIG_MAX: usize = 16_384;
const RANGE_MARK: [i64; 4] = [0, 1_111_111_111, 2_222_222_222, 3_333_333_333];

/// Where a visible signature goes: page index and box (PDF points).
pub struct Place {
    pub page: usize,
    pub rect: [f64; 4],
}

/// Signs `orig`. `name` is shown (and stored) as the signer's name.
#[allow(clippy::too_many_arguments)]
pub fn sign(orig: &[u8], signer: &Cert, chain: &[Cert], key: &PrivateKey, at: i64, name: &str, reason: &str, place: Option<Place>) -> Result<Vec<u8>> {
    let pdf = Pdf::load(orig).context("reading the PDF")?;
    if pdf.rebuilt {
        bail!("The file is damaged; save it once before signing.");
    }
    let model = Model::read(&pdf)?;
    let Some(Obj::Ref(root_num, _)) = pdf.trailer.get("Root").cloned() else { bail!("the catalog is missing") };
    let mut ch = Changes::new(&pdf);
    let mut v = Dict::default()
        .with("Type", Obj::name_of("Sig"))
        .with("Filter", Obj::name_of("Adobe.PPKLite"))
        .with("SubFilter", Obj::name_of("adbe.pkcs7.detached"))
        .with("ByteRange", Obj::Array(RANGE_MARK.iter().map(|x| Obj::Int(*x)).collect()))
        .with("Contents", Obj::Str(vec![b'0'; SIG_MAX * 2]))
        .with("M", Obj::Str(pdf_date(at).into_bytes()))
        .with("Name", text_obj(name));
    if !reason.trim().is_empty() {
        v.set("Reason", text_obj(reason.trim()));
    }
    let v = ch.add(Obj::Dict(v));
    let page_i = place.as_ref().map_or(0, |p| p.page).min(model.pages.len() - 1);
    let page = &model.pages[page_i];
    let rect = place.as_ref().map_or([0.0; 4], |p| p.rect);
    let existing = pdf.rdict(pdf.rdict(Some(&Obj::Ref(root_num, 0))).get("AcroForm")).get("Fields").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(<[Obj]>::len)).unwrap_or(0);
    let mut field = Dict::default()
        .with("Type", Obj::name_of("Annot"))
        .with("Subtype", Obj::name_of("Widget"))
        .with("FT", Obj::name_of("Sig"))
        .with("T", text_obj(&format!("Signature{}", existing + 1)))
        .with("V", v)
        .with("F", Obj::Int(132))
        .with("Rect", Obj::reals(&rect))
        .with("P", Obj::Ref(page.num, pdf.generation(page.num)));
    // What a visible signature shows.
    let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
    let body = if w > 1.0 && h > 1.0 {
        let fs = (h / 4.0).clamp(5.0, 11.0);
        let when = chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default();
        let mut s = format!("q 0.2 0.3 0.7 RG 1 w 0.5 0.5 {} {} re S Q\nBT /OHelv {} Tf 0.1 0.1 0.1 rg ", n(w - 1.0), n(h - 1.0), n(fs));
        let lines = [format!("Digitally signed by {name}"), when, reason.trim().to_string()];
        let mut y = h - fs - 3.0;
        for l in lines.iter().filter(|l| !l.is_empty()) {
            s.push_str(&format!("1 0 0 1 4 {} Tm ", n(y)));
            let mut fitted = l.clone();
            while text_width(&fitted, fs) > w - 8.0 && fitted.chars().count() > 3 {
                fitted.pop();
            }
            s.push_str(&String::from_utf8_lossy(&{
                let mut b = Vec::new();
                write_str(&mut b, &win_ansi(&fitted));
                b
            }));
            s.push_str(" Tj ");
            y -= fs * 1.25;
        }
        s.push_str("ET\n");
        s.into_bytes()
    } else {
        Vec::new()
    };
    let font = ch.helvetica();
    let ap = ch.add(form_xobject([0.0, 0.0, w.max(0.0), h.max(0.0)], Dict::default().with("Font", Obj::Dict(Dict::default().with("OHelv", font))), body));
    field.set("AP", Obj::Dict(Dict::default().with("N", ap)));
    let field = ch.add(Obj::Dict(field));
    // On the page…
    let mut pd = page.dict.clone();
    let mut annots = page.annots.clone();
    annots.push(field.clone());
    pd.set("Annots", Obj::Array(annots));
    ch.set(&pdf, page.num, Obj::Dict(pd));
    // …and in the form.
    let mut root = pdf.rdict(Some(&Obj::Ref(root_num, 0)));
    let (form_num, mut form) = match root.get("AcroForm") {
        Some(Obj::Ref(n, _)) => (Some(*n), pdf.rdict(Some(&Obj::Ref(*n, 0)))),
        other => (None, pdf.rdict(other)),
    };
    let mut fields: Vec<Obj> = form.get("Fields").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(<[Obj]>::to_vec)).unwrap_or_default();
    fields.push(field);
    form.set("Fields", Obj::Array(fields));
    form.set("SigFlags", Obj::Int(3));
    match form_num {
        Some(n) => ch.set(&pdf, n, Obj::Dict(form)),
        None => {
            root.set("AcroForm", Obj::Dict(form));
            ch.set(&pdf, root_num, Obj::Dict(root));
        }
    }
    let mut out = incremental(&pdf, &ch);
    // Fill in the byte range and the signature.
    let from = orig.len();
    let placeholder = [b"(".as_slice(), &vec![b'0'; SIG_MAX * 2], b")"].concat();
    let c0 = find(&out, &placeholder, from).ok_or_else(|| anyhow!("signature placeholder not found"))?;
    let c1 = c0 + placeholder.len();
    let mark = format!("[{} {} {} {}]", RANGE_MARK[0], RANGE_MARK[1], RANGE_MARK[2], RANGE_MARK[3]);
    let r0 = find(&out, mark.as_bytes(), from).ok_or_else(|| anyhow!("byte range placeholder not found"))?;
    let range = format!("[0 {} {} {}]", c0, c1, out.len() - c1);
    let range = format!("{range:<width$}", width = mark.len());
    out[r0..r0 + mark.len()].copy_from_slice(range.as_bytes());
    out[c0] = b'<';
    out[c1 - 1] = b'>';
    let signed = [&out[..c0], &out[c1..]].concat();
    let p7 = crate::smime::cms::sign(&signed, signer, chain, key, at)?;
    if p7.len() > SIG_MAX {
        bail!("The signature is too large.");
    }
    let hexed = hex::encode_upper(&p7);
    out[c0 + 1..c0 + 1 + hexed.len()].copy_from_slice(hexed.as_bytes());
    Ok(out)
}

/// A signature found in a file.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInfo {
    pub field: String,
    pub name: String,
    pub signer: String,
    pub email: String,
    pub issuer: String,
    pub time: Option<i64>,
    pub reason: String,
    /// The signature matches the signed bytes and the certificate.
    pub valid: bool,
    /// Nothing was added to the file after signing.
    pub whole: bool,
    /// The certificate leads to one the administrator trusts. Without that
    /// the names are what the signer wrote into a certificate of their own.
    pub trusted: bool,
    /// The certificate wasn't valid when it was used.
    pub expired: bool,
    /// Why it doesn't hold: `changed` (what was signed), `parts` (some of
    /// the file isn't covered) or `other`, with `problem` in words.
    pub cause: Option<&'static str>,
    pub problem: Option<String>,
}

/// Signatures checked in one file; each is over the whole of it.
const MAX_SIGNATURES: usize = 100;

/// The bytes a signature is over: everything in front of its own value, the
/// hex string of /Contents, and everything from there up to an end. Whatever
/// else the range left out would pass as signed without being it.
fn signed_range(data: &[u8], range: &[Obj], contents: &[u8]) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let [Obj::Int(0), Obj::Int(gap), Obj::Int(after), Obj::Int(rest)] = range else { return None };
    let (gap, after) = (usize::try_from(*gap).ok()?, usize::try_from(*after).ok()?);
    let end = after.checked_add(usize::try_from(*rest).ok()?).filter(|e| *e <= data.len())?;
    let hex = data.get(gap..after)?.strip_prefix(b"<")?.strip_suffix(b">")?;
    let digits: Option<Vec<u8>> = hex.iter().filter(|b| !b.is_ascii_whitespace()).map(|b| (*b as char).to_digit(16).map(|d| d as u8)).collect();
    let own = digits?.chunks(2).map(|c| c[0] << 4 | c.get(1).unwrap_or(&0)).eq(contents.iter().copied());
    (own && data[..gap].trim_ascii_end().ends_with(b"/Contents")).then_some((0..gap, after..end))
}

/// The signatures of a file, checked; `roots` are the certificates the
/// administrator trusts.
pub fn signatures(data: &[u8], roots: &[Cert]) -> Result<Vec<SignatureInfo>> {
    let pdf = Pdf::load(data)?;
    let root = pdf.rdict(pdf.trailer.get("Root"));
    let form = pdf.rdict(root.get("AcroForm"));
    let mut todo: Vec<(Obj, String)> = form.get("Fields").map(|o| pdf.resolve(o)).and_then(|o| o.array().map(<[Obj]>::to_vec)).unwrap_or_default().into_iter().map(|o| (o, String::new())).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some((o, parent)) = todo.pop() {
        if let Obj::Ref(n, _) = o
            && !seen.insert(n)
        {
            continue;
        }
        if seen.len() > 5000 || out.len() == MAX_SIGNATURES {
            break;
        }
        let d = pdf.rdict(Some(&o));
        let t = text_at(&pdf, &d, "T");
        let full = if parent.is_empty() { t.clone() } else if t.is_empty() { parent.clone() } else { format!("{parent}.{t}") };
        if let Some(kids) = d.get("Kids").map(|k| pdf.resolve(k)).and_then(|k| k.array().map(<[Obj]>::to_vec)) {
            todo.extend(kids.into_iter().map(|k| (k, full.clone())));
        }
        if d.get("FT").and_then(Obj::name) != Some("Sig") {
            continue;
        }
        let v = pdf.rdict(d.get("V"));
        let Some(Obj::Str(contents)) = v.get("Contents").map(|c| pdf.resolve(c)) else { continue };
        let range: Vec<Obj> = v.get("ByteRange").map(|r| pdf.resolve(r)).and_then(|r| r.array().map(|a| a.iter().map(|x| pdf.resolve(x)).collect())).unwrap_or_default();
        let mut info = SignatureInfo { field: full, name: text_at(&pdf, &v, "Name"), reason: text_at(&pdf, &v, "Reason"), signer: String::new(), email: String::new(), issuer: String::new(), time: None, valid: false, whole: false, trusted: false, expired: false, cause: None, problem: None };
        let Some((before, after)) = signed_range(data, &range, &contents) else {
            info.problem = Some("The signature leaves out parts of the file.".into());
            info.cause = Some("parts");
            out.push(info);
            continue;
        };
        info.whole = data[after.end..].iter().all(|b| b.is_ascii_whitespace());
        let signed = [&data[before], &data[after]].concat();
        // The DER inside the zero padding.
        let p7 = der_prefix(&contents).unwrap_or(&contents);
        match cms::verify(p7, Some(&signed)) {
            Ok(r) => {
                if let Some(c) = &r.signer {
                    info.signer = c.subject.clone();
                    info.email = c.emails.first().cloned().unwrap_or_default();
                    info.issuer = c.issuer.clone();
                }
                info.time = r.signing_time;
                info.valid = r.valid;
                if !r.valid {
                    let changed = r.problem.as_deref().is_some_and(|p| p == cms::CHANGED || p == cms::MISMATCH);
                    info.cause = Some(if changed { "changed" } else { "other" });
                } else if let Some(c) = &r.signer {
                    let at = r.signing_time.unwrap_or_else(crate::store::now);
                    info.expired = !c.valid_at(at);
                    info.trusted = cert::chains_to(c, &r.certs, roots, at);
                }
                info.problem = r.problem;
            }
            Err(e) => {
                info.problem = Some(e.to_string());
                info.cause = Some("other");
            }
        }
        out.push(info);
    }
    Ok(out)
}

/// A DER value at the start of `b` (signatures come padded with zeros).
fn der_prefix(b: &[u8]) -> Option<&[u8]> {
    if b.len() < 2 || b[0] != 0x30 {
        return None;
    }
    let (len, head) = match b[1] {
        l if l < 0x80 => (l as usize, 2),
        0x81 => (*b.get(2)? as usize, 3),
        0x82 => (((*b.get(2)? as usize) << 8) | *b.get(3)? as usize, 4),
        0x83 => (((*b.get(2)? as usize) << 16) | ((*b.get(3)? as usize) << 8) | *b.get(4)? as usize, 5),
        _ => return None,
    };
    b.get(..head + len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_check() {
        use crate::smime::testdata as td;
        let id = crate::smime::Identity { cert: Cert::parse(&td::cert_der()).unwrap(), chain: Vec::new(), key_der: td::key_der() };
        let orig = super::super::redact::tests::sample();
        let key = id.key().unwrap();
        let t = crate::store::now();
        let one = sign(&orig, &id.cert, &id.chain, &key, t, "Anna Becker", "Freigabe", Some(Place { page: 0, rect: [300.0, 100.0, 500.0, 150.0] })).unwrap();
        let sigs = signatures(&one, &[]).unwrap();
        assert_eq!(sigs.len(), 1);
        assert!(sigs[0].valid && sigs[0].whole && !sigs[0].expired && sigs[0].cause.is_none(), "{:?}", sigs[0]);
        // Who signed is only known with a certificate the server trusts.
        assert!(!sigs[0].trusted);
        assert!(!signatures(&one, &[Cert::parse(&td::cert2_der()).unwrap()]).unwrap()[0].trusted);
        assert!(signatures(&one, std::slice::from_ref(&id.cert)).unwrap()[0].trusted);
        assert_eq!((sigs[0].name.as_str(), sigs[0].reason.as_str()), ("Anna Becker", "Freigabe"));
        // The page and its text are still there, the field is read as signed.
        let st = State::parse(&read_pdf(&one).unwrap());
        assert!(st.file.signed && st.pages.len() == 1);
        // A second signature keeps the first valid; a later edit is noticed.
        let two = sign(&one, &id.cert, &id.chain, &key, t, "Anna Becker", "", None).unwrap();
        let sigs = signatures(&two, &[]).unwrap();
        assert_eq!(sigs.len(), 2);
        assert!(sigs.iter().all(|s| s.valid));
        assert_eq!(sigs.iter().filter(|s| s.whole).count(), 1);
        // Changed bytes inside the signed range: no longer valid.
        let mut bad = one.clone();
        let p = find(&bad, b"Oeffentlich", 0).unwrap();
        bad[p] = b'X';
        let found = signatures(&bad, std::slice::from_ref(&id.cert)).unwrap();
        assert!(!found[0].valid && !found[0].trusted && found[0].cause == Some("changed"), "{:?}", found[0]);
    }

    #[test]
    fn nothing_but_the_signature_is_left_out() {
        use crate::smime::testdata as td;
        let cert = Cert::parse(&td::cert_der()).unwrap();
        let key = PrivateKey::from_der(&td::key_der()).unwrap();
        let file = sign(&super::super::redact::tests::sample(), &cert, &[], &key, crate::store::now(), "Anna", "", None).unwrap();
        let at = find(&file, b"/ByteRange [", 0).or_else(|| find(&file, b"/ByteRange[", 0)).unwrap();
        let open = at + find(&file[at..], b"[", 0).unwrap();
        let close = open + find(&file[open..], b"]", 0).unwrap() + 1;
        let numbers: Vec<i64> = String::from_utf8_lossy(&file[open + 1..close - 1]).split_whitespace().map(|n| n.parse().unwrap()).collect();
        let [_, gap, after, rest] = numbers[..] else { panic!() };
        let end = file.len() as i64;
        // The file with another range, and other bytes where the gap ends.
        let with = |range: [i64; 4], change: &dyn Fn(&mut Vec<u8>)| {
            let mut f = file.clone();
            let text = format!("{:<1$}", format!("[{} {} {} {}]", range[0], range[1], range[2], range[3]), close - open);
            assert_eq!(text.len(), close - open);
            f[open..close].copy_from_slice(text.as_bytes());
            change(&mut f);
            signatures(&f, &[]).unwrap().into_iter().map(|s| (s.valid, s.problem.is_some())).collect::<Vec<_>>()
        };
        let none = |_: &mut Vec<u8>| ();
        assert_eq!(with([0, gap, after, rest], &none), [(true, false)]);
        // Something slipped in behind the signature, in front of it, or in
        // front of the file.
        let extra = b" /Extra (slipped in) ";
        let slip = |f: &mut Vec<u8>| drop(f.splice(after as usize..after as usize, *extra));
        for (range, change) in [
            ([0, gap, after + extra.len() as i64, rest], &slip as &dyn Fn(&mut Vec<u8>)),
            ([0, gap - 10, after, rest], &none),
            ([0, gap, after + 10, rest - 10], &none),
            ([1, gap - 1, after, rest], &none),
            // Ranges that overlap, run backwards, past the end or nowhere.
            ([0, after, gap, rest], &none),
            ([0, gap, after, rest + 1], &none),
            ([0, gap, after, -1], &none),
            ([0, -1, after, rest], &none),
            ([0, end, end, 0], &none),
            ([0, 0, 0, end], &none),
            ([0, gap, 99_999, 999], &none),
        ] {
            assert_eq!(with(range, change), [(false, true)], "{range:?}");
        }
        // The signed bytes stay as they are, and in the middle comes a page
        // and a second value for the signature, which steps over both.
        let hex = &file[gap as usize..after as usize];
        let start = file[..gap as usize].windows(6).rposition(|w| w == b" 0 obj").unwrap();
        let number = file[..start].iter().rev().take_while(|b| b.is_ascii_digit()).count();
        let number = String::from_utf8_lossy(&file[start - number..start]).into_owned();
        let wrapped = |from: usize| {
            let head = format!(" >> endobj\n97 0 obj << /Type /Page >> endobj\n{number} 0 obj << /Type /Sig /ByteRange [0 {gap} {from} {rest}] /Contents ");
            let extra = [head.as_bytes(), hex, b" >> endobj\n98 0 obj <<"].concat();
            (after as usize + extra.len(), [&file[..after as usize], &extra, &file[after as usize..]].concat())
        };
        let from = wrapped(wrapped(after as usize).0).0;
        let (length, forged) = wrapped(from);
        assert_eq!(length, from);
        let found = signatures(&forged, &[]).unwrap();
        assert!(found.len() == 1 && !found[0].valid && found[0].problem.is_some(), "{found:?}");
        // Something else than digits in the signature's own string.
        assert!(with([0, gap, after, rest], &|f: &mut Vec<u8>| f[after as usize - 40] = b'(').iter().all(|(valid, _)| !valid));
        // The signature cut out of another place than its /Contents.
        let to = find(&file, b"/Type /Sig", 0).or_else(|| find(&file, b"/Type/Sig", 0)).unwrap();
        let moved = with([0, to as i64, to as i64 + hex.len() as i64, end - to as i64 - hex.len() as i64], &|f: &mut Vec<u8>| {
            f.splice(gap as usize..after as usize, []);
            f.splice(to..to, hex.iter().copied());
        });
        assert!(moved.iter().all(|(valid, _)| !valid));
    }
}
