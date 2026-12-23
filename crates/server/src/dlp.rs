//! Finding sensitive data in message text for transport rules: IBANs
//! (checked with their country's length and the ISO 7064 mod-97 check) and
//! payment card numbers (known issuer prefixes and the Luhn check).

use std::time::{Duration, Instant};

use crate::zipread::{Archive, Budget};

/// IBAN lengths by country (ISO 13616 registry).
const IBAN_LENGTHS: &[(&str, usize)] = &[
    ("AD", 24), ("AE", 23), ("AL", 28), ("AT", 20), ("AZ", 28), ("BA", 20), ("BE", 16), ("BG", 22), ("BH", 22), ("BR", 29),
    ("CH", 21), ("CR", 22), ("CY", 28), ("CZ", 24), ("DE", 22), ("DK", 18), ("DO", 28), ("EE", 20), ("EG", 29), ("ES", 24),
    ("FI", 18), ("FO", 18), ("FR", 27), ("GB", 22), ("GE", 22), ("GI", 23), ("GL", 18), ("GR", 27), ("GT", 28), ("HR", 21),
    ("HU", 28), ("IE", 22), ("IL", 23), ("IS", 26), ("IT", 27), ("JO", 30), ("KW", 30), ("KZ", 20), ("LB", 28), ("LI", 21),
    ("LT", 20), ("LU", 20), ("LV", 21), ("MC", 27), ("MD", 24), ("ME", 22), ("MK", 19), ("MR", 27), ("MT", 31), ("MU", 30),
    ("NL", 18), ("NO", 15), ("PK", 24), ("PL", 28), ("PS", 29), ("PT", 25), ("QA", 29), ("RO", 24), ("RS", 22), ("SA", 24),
    ("SE", 24), ("SI", 19), ("SK", 24), ("SM", 27), ("TN", 24), ("TR", 26), ("UA", 29), ("VA", 22), ("VG", 24), ("XK", 20),
];

fn iban_valid(s: &[u8]) -> bool {
    // Move the first four characters to the end; letters count as 10..35.
    let mut rem: u32 = 0;
    for &c in s[4..].iter().chain(&s[..4]) {
        let v = match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'A'..=b'Z' => (c - b'A') as u32 + 10,
            _ => return false,
        };
        rem = if v >= 10 { (rem * 100 + v) % 97 } else { (rem * 10 + v) % 97 };
    }
    rem == 1
}

/// The IBANs in a text, written together or in groups split by single
/// spaces (case-insensitive).
pub fn ibans(text: &str) -> Vec<String> {
    let up: Vec<u8> = text.bytes().map(|b| b.to_ascii_uppercase()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= up.len() {
        let start_ok = i == 0 || !up[i - 1].is_ascii_alphanumeric();
        let head = &up[i..i + 4];
        if !(start_ok && head[0].is_ascii_uppercase() && head[1].is_ascii_uppercase() && head[2].is_ascii_digit() && head[3].is_ascii_digit()) {
            i += 1;
            continue;
        }
        let country = std::str::from_utf8(&head[..2]).unwrap_or("");
        let Some(&(_, len)) = IBAN_LENGTHS.iter().find(|(c, _)| *c == country) else {
            i += 1;
            continue;
        };
        // Gather characters, allowing single spaces between groups.
        let mut chars = Vec::with_capacity(len);
        let mut j = i;
        while j < up.len() && chars.len() < len {
            let c = up[j];
            if c.is_ascii_alphanumeric() {
                chars.push(c);
            } else if c == b' ' && j + 1 < up.len() && up[j + 1].is_ascii_alphanumeric() && chars.len() % 4 == 0 {
                // A group separator.
            } else {
                break;
            }
            j += 1;
        }
        let ends = j >= up.len() || !up[j].is_ascii_alphanumeric();
        if chars.len() == len && ends && iban_valid(&chars) {
            out.push(String::from_utf8_lossy(&chars).into_owned());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn luhn(d: &[u8]) -> bool {
    let mut sum = 0u32;
    for (k, &x) in d.iter().rev().enumerate() {
        let mut v = (x - b'0') as u32;
        if k % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum.is_multiple_of(10)
}

/// Whether the number starts like a card of a known issuer with a fitting
/// length (Visa, Mastercard, American Express, Discover, Diners, JCB,
/// Maestro, UnionPay).
fn card_prefix(d: &[u8]) -> bool {
    let n = d.len();
    let p = |k: usize| std::str::from_utf8(&d[..k.min(n)]).ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    match d[0] {
        b'4' => n == 13 || n == 16 || n == 19,
        b'5' => (51..=55).contains(&p(2)) && n == 16 || matches!(p(2), 50 | 56..=58) && (12..=19).contains(&n),
        b'2' => (2221..=2720).contains(&p(4)) && n == 16,
        b'3' => matches!(p(2), 34 | 37) && n == 15 || (3528..=3589).contains(&p(4)) && (16..=19).contains(&n) || matches!(p(2), 36 | 38 | 39 | 30) && (14..=19).contains(&n),
        b'6' => (p(4) == 6011 || p(2) == 65 || (644..=649).contains(&p(3)) || p(2) == 62 || p(2) == 67) && (16..=19).contains(&n),
        _ => false,
    }
}

/// The payment card numbers in a text: 13 to 19 digits, written together or
/// in groups split by single spaces or hyphens.
pub fn cards(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || (i > 0 && (b[i - 1].is_ascii_alphanumeric())) {
            i += 1;
            continue;
        }
        let mut digits = Vec::new();
        let mut j = i;
        let mut sep: Option<u8> = None;
        while j < b.len() && digits.len() <= 19 {
            let c = b[j];
            if c.is_ascii_digit() {
                digits.push(c);
            } else if (c == b' ' || c == b'-') && sep.is_none_or(|s| s == c) && j + 1 < b.len() && b[j + 1].is_ascii_digit() && !digits.is_empty() {
                sep = Some(c);
            } else {
                break;
            }
            j += 1;
        }
        let ends = j >= b.len() || !b[j].is_ascii_alphanumeric();
        if (13..=19).contains(&digits.len()) && ends && card_prefix(&digits) && luhn(&digits) {
            out.push(String::from_utf8_lossy(&digits).into_owned());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// How many items of the given kinds (`iban`, `card`) a text holds.
pub fn count(text: &str, kinds: &[String]) -> usize {
    kinds
        .iter()
        .map(|k| match k.as_str() {
            "iban" => ibans(text).len(),
            "card" => cards(text).len(),
            _ => 0,
        })
        .sum()
}

// ------------------------------------------------------------ attachments

/// Attachments larger than this are not searched.
const MAX_ATTACHMENT: usize = 25 * 1024 * 1024;
/// Text taken from all attachments of a message.
const MAX_TEXT: usize = 8 * 1024 * 1024;
/// Bytes that the archives of a message, or one file, are unpacked to.
const MAX_UNPACKED: usize = 256 * 1024 * 1024;
/// Messages attached to attached messages are read this deep.
const MAX_MESSAGES: usize = 3;

/// After this no further file of a message is looked into.
const MAX_TIME: Duration = Duration::from_secs(60);

/// What reading the attachments of one message may take. An archive can hold
/// a thousand times its size, and hundreds of files that take seconds each,
/// while the message waits.
struct Effort {
    unpack: Budget,
    until: Instant,
}

impl Effort {
    fn new() -> Effort {
        Effort { unpack: Budget::new(MAX_UNPACKED), until: Instant::now() + MAX_TIME }
    }

    fn over(&self) -> bool {
        Instant::now() > self.until
    }
}

/// The text of an XML part: text in runs (`t`, `r`, `span`, …) joins up,
/// other elements are separated by a space.
fn xml_text(xml: &str) -> String {
    use quick_xml::events::Event;
    let mut r = quick_xml::Reader::from_str(xml);
    let mut out = String::new();
    loop {
        match r.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(Event::Text(t)) => out.push_str(&t.into_inner()),
            Ok(Event::CData(t)) => out.push_str(&t.into_inner()),
            Ok(Event::GeneralRef(g)) => match g.resolve_char_ref().ok().flatten() {
                Some(c) => out.push(c),
                None => out.push_str(match g.as_ref() {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => "",
                }),
            },
            Ok(Event::End(e)) => {
                let n = e.local_name();
                let local: &str = n.as_ref();
                if !matches!(local, "t" | "r" | "span" | "s") {
                    out.push(' ');
                }
            }
            Ok(Event::Empty(e)) => {
                let n = e.local_name();
                let local: &str = n.as_ref();
                if matches!(local, "tab" | "br" | "line-break") {
                    out.push(' ');
                }
            }
            _ => {}
        }
        if out.len() > MAX_TEXT {
            break;
        }
    }
    out
}

/// Text of an Office or OpenDocument file (all pages, sheets and slides).
fn office_text(data: &[u8], effort: &Effort) -> Option<String> {
    let zip = Archive::open_within(data, effort.unpack.clone()).ok()?;
    let names: Vec<String> = zip
        .names()
        .filter(|n| {
            matches!(*n, "word/document.xml" | "xl/sharedStrings.xml" | "content.xml")
                || n.starts_with("word/header") && n.ends_with(".xml")
                || n.starts_with("word/footer") && n.ends_with(".xml")
                || n.starts_with("xl/worksheets/") && n.ends_with(".xml")
                || n.starts_with("ppt/slides/slide") && n.ends_with(".xml")
        })
        .map(str::to_string)
        .take(500)
        .collect();
    if names.is_empty() {
        return None;
    }
    let mut out = String::new();
    for n in names {
        if let Ok(Some(xml)) = zip.text(&n) {
            out.push_str(&xml_text(&xml));
            out.push('\n');
        }
        if out.len() > MAX_TEXT {
            break;
        }
    }
    Some(out)
}

/// Text of a PDF with `pdftotext` (poppler-utils), at most 20 seconds.
fn pdf_text(data: &[u8]) -> Option<String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = crate::sandbox::command("pdftotext", &[], &[]).args(["-q", "-enc", "UTF-8", "-", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let input = data.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::Read::take(&mut stdout, MAX_TEXT as u64), &mut buf);
        buf
    });
    crate::netlimit::give_back();
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < std::time::Duration::from_secs(20) => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let _ = writer.join();
    let out = reader.join().ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// The text of one attachment, when its kind can be read.
pub fn attachment_text(name: &str, content_type: &str, data: &[u8]) -> Option<String> {
    text_within(name, content_type, data, &Effort::new())
}

fn text_within(name: &str, content_type: &str, data: &[u8], effort: &Effort) -> Option<String> {
    if data.len() > MAX_ATTACHMENT || effort.over() {
        return None;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let ct = content_type.to_ascii_lowercase();
    if ct == "application/pdf" || ext == "pdf" {
        return pdf_text(data);
    }
    if matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "docm" | "xlsm") {
        return office_text(data, effort);
    }
    if ext == "zip" || ct == "application/zip" || ct == "application/x-zip-compressed" {
        return zip_text(data, 0, effort);
    }
    if ext == "rtf" {
        return Some(crate::officeprev::rtf_paragraphs(data).into_iter().map(|(t, _)| t).collect::<Vec<_>>().join("\n"));
    }
    if ct.starts_with("text/html") || ext == "html" || ext == "htm" {
        return Some(crate::mime::html_to_text(&String::from_utf8_lossy(data)));
    }
    if ct.starts_with("text/") || matches!(ext.as_str(), "txt" | "csv" | "tsv" | "md" | "log" | "json" | "xml" | "vcf" | "ics") {
        return Some(String::from_utf8_lossy(data).into_owned());
    }
    None
}

/// The text of the files inside a ZIP archive (and of archives in it, one
/// level deep): at most 200 files and `MAX_TEXT` of text; encrypted or
/// broken entries are skipped.
fn zip_text(data: &[u8], depth: usize, effort: &Effort) -> Option<String> {
    let zip = Archive::open_within(data, effort.unpack.clone()).ok()?;
    let names: Vec<String> = zip.names().filter(|n| !n.ends_with('/')).take(200).map(str::to_string).collect();
    let mut out = String::new();
    // The names of the files count too (a file called "passwords.txt").
    for n in &names {
        out.push_str(n);
        out.push('\n');
    }
    for n in &names {
        if out.len() > MAX_TEXT {
            break;
        }
        let Ok(Some(inner)) = zip.read(n) else { continue };
        let ext = n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        let t = if ext == "zip" {
            if depth > 0 { None } else { zip_text(&inner, depth + 1, effort) }
        } else {
            text_within(n, "", &inner, effort)
        };
        if let Some(t) = t {
            out.push_str(&t);
            out.push('\n');
        }
    }
    Some(out)
}

/// The text of all readable attachments of a message.
pub fn attachments_text(raw: &[u8]) -> String {
    let mut out = String::new();
    files_text(raw, 0, &Effort::new(), &mut 50, &mut out);
    out
}

/// The same for a message `depth` messages deep: one that is attached counts
/// with its text and its own attachments, or whatever a rule keeps in would
/// only have to be forwarded as a file first.
fn files_text(raw: &[u8], depth: usize, effort: &Effort, left: &mut usize, out: &mut String) {
    crate::mime::each_attachment(raw, |info, data| {
        if info.inline {
            return true;
        }
        let ct = info.content_type.to_ascii_lowercase();
        if matches!(ct.as_str(), "message/rfc822" | "message/global") || info.name.to_ascii_lowercase().ends_with(".eml") {
            if depth < MAX_MESSAGES && data.len() <= MAX_ATTACHMENT {
                let (text, html) = crate::mime::bodies(data);
                out.push_str(&crate::mime::parse_meta(data).subject);
                out.push('\n');
                out.push_str(&text.or_else(|| html.map(|h| crate::mime::html_to_text(&h))).unwrap_or_default());
                out.push('\n');
                files_text(data, depth + 1, effort, left, out);
            }
        } else if let Some(t) = text_within(&info.name, &info.content_type, data, effort) {
            out.push_str(&t);
            out.push('\n');
        }
        *left = left.saturating_sub(1);
        *left > 0 && out.len() <= MAX_TEXT
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_ibans() {
        // Well-known example IBANs.
        let t = "Bitte an DE89 3704 0044 0532 0130 00 überweisen, oder GB82WEST12345698765432; nicht DE89 3704 0044 0532 0130 01.";
        assert_eq!(ibans(t), ["DE89370400440532013000", "GB82WEST12345698765432"]);
        assert_eq!(ibans("at611904300234573201 und CH9300762011623852957"), ["AT611904300234573201", "CH9300762011623852957"]);
        // Too long, inside a word, or an unknown country.
        assert!(ibans("DE8937040044053201300012").is_empty());
        assert!(ibans("XDE89370400440532013000").is_empty());
        assert!(ibans("ZZ89370400440532013000").is_empty());
    }

    #[test]
    fn finds_card_numbers() {
        let t = "Visa 4111 1111 1111 1111, MC 5555-5555-5555-4444, Amex 378282246310005, Bestellnummer 4111111111111112, Telefon 0049 6894 1234567.";
        assert_eq!(cards(t), ["4111111111111111", "5555555555554444", "378282246310005"]);
        // Mixed separators are not one number; nor are digits in words.
        assert!(cards("4111 1111-1111 1111").is_empty());
        assert!(cards("ID4111111111111111").is_empty());
        assert_eq!(count("4111111111111111 DE89370400440532013000", &["iban".into(), "card".into()]), 2);
    }

    #[test]
    fn reads_attached_messages() {
        use base64::Engine;
        let b64 = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let file = format!("Content-Type: text/csv; name=k.csv\r\nContent-Disposition: attachment; filename=k.csv\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n", b64("Karte;4111 1111 1111 1111"));
        let inner = format!("Subject: Zahlen\r\nContent-Type: multipart/mixed; boundary=i\r\n\r\n--i\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--i\r\n{file}--i--\r\n", b64("IBAN DE89 3704 0044 0532 0130 00"));
        let attached = |inner: &str| format!("Subject: Fwd\r\nContent-Type: multipart/mixed; boundary=o{0}\r\n\r\n--o{0}\r\n\r\nsee below\r\n--o{0}\r\nContent-Type: message/rfc822\r\n\r\n{inner}\r\n--o{0}--\r\n", inner.len());
        let once = attached(&inner);
        let t = attachments_text(once.as_bytes());
        assert!(t.contains("Zahlen") && cards(&t).len() == 1 && ibans(&t).len() == 1, "{t}");
        // Sent as a file, and in a message in a message.
        let as_file = format!("Content-Type: multipart/mixed; boundary=f\r\n\r\n--f\r\nContent-Type: application/octet-stream; name=Mail.EML\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--f--\r\n", b64(&inner));
        for raw in [as_file, attached(&once), attached(&attached(&once))] {
            assert_eq!(cards(&attachments_text(raw.as_bytes())).len(), 1, "{raw}");
        }
        // It ends somewhere.
        let mut deep = inner;
        for _ in 0..12 {
            deep = attached(&deep);
        }
        assert!(cards(&attachments_text(deep.as_bytes())).is_empty());
    }

    #[test]
    fn reads_attachments() {
        // A small Word file made in memory: the number is split over runs.
        let doc = "<w:document xmlns:w=\"w\"><w:body><w:p><w:r><w:t>Karte 4111 </w:t></w:r><w:r><w:t>1111 1111 1111</w:t></w:r></w:p><w:p><w:r><w:t>IBAN DE89 3704 0044 0532 0130 00</w:t></w:r></w:p></w:body></w:document>";
        let zip = crate::zipread::tests_support::stored_zip(&[("word/document.xml", doc.as_bytes())]);
        let t = attachment_text("Bestellung.docx", "application/octet-stream", &zip).unwrap();
        assert_eq!((cards(&t).len(), ibans(&t).len()), (1, 1), "{t}");
        // Cells of a sheet stay apart.
        let sheet = "<worksheet><sheetData><row><c><v>4111111111111111</v></c><c><v>42</v></c></row></sheetData></worksheet>";
        let zip = crate::zipread::tests_support::stored_zip(&[("xl/worksheets/sheet1.xml", sheet.as_bytes())]);
        assert_eq!(cards(&attachment_text("Liste.xlsx", "", &zip).unwrap()).len(), 1);
        assert_eq!(attachment_text("a.csv", "text/csv", b"Name;Karte\nMax;5555 5555 5555 4444").map(|t| cards(&t).len()), Some(1));
        assert!(attachment_text("bild.png", "image/png", b"\x89PNG").is_none());
        // Inside a ZIP archive, and an archive in it.
        let docx = crate::zipread::tests_support::stored_zip(&[("word/document.xml", doc.as_bytes())]);
        let inner = crate::zipread::tests_support::stored_zip(&[("liste.csv", b"Karte;4111 1111 1111 1111")]);
        let outer = crate::zipread::tests_support::stored_zip(&[("ordner/", b""), ("brief.docx", &docx), ("mehr.zip", &inner), ("bild.png", b"\x89PNG")]);
        let t = attachment_text("Anhang.zip", "application/zip", &outer).unwrap();
        assert!(t.contains("brief.docx") && t.contains("liste.csv"), "{t}");
        assert_eq!((ibans(&t).len(), cards(&t).len()), (1, 2), "{t}");
        // A PDF, when pdftotext is there.
        use base64::Engine;
        let pdf = base64::engine::general_purpose::STANDARD.decode("JVBERi0xLjQKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyAvUGFnZXMgMiAwIFIgPj4KZW5kb2JqCjIgMCBvYmoKPDwgL1R5cGUgL1BhZ2VzIC9LaWRzIFszIDAgUl0gL0NvdW50IDEgPj4KZW5kb2JqCjMgMCBvYmoKPDwgL1R5cGUgL1BhZ2UgL1BhcmVudCAyIDAgUiAvTWVkaWFCb3ggWzAgMCAzMDAgMTAwXSAvQ29udGVudHMgNCAwIFIgL1Jlc291cmNlcyA8PCAvRm9udCA8PCAvRjEgNSAwIFIgPj4gPj4gPj4KZW5kb2JqCjQgMCBvYmoKPDwgL0xlbmd0aCA1NSA+PgpzdHJlYW0KQlQgL0YxIDEyIFRmIDEwIDUwIFRkIChLYXJ0ZSA0MTExIDExMTEgMTExMSAxMTExKSBUaiBFVAplbmRzdHJlYW0KZW5kb2JqCjUgMCBvYmoKPDwgL1R5cGUgL0ZvbnQgL1N1YnR5cGUgL1R5cGUxIC9CYXNlRm9udCAvSGVsdmV0aWNhID4+CmVuZG9iagp4cmVmCjAgNgowMDAwMDAwMDAwIDY1NTM1IGYgCjAwMDAwMDAwMDkgMDAwMDAgbiAKMDAwMDAwMDA1OCAwMDAwMCBuIAowMDAwMDAwMTE1IDAwMDAwIG4gCjAwMDAwMDAyNDEgMDAwMDAgbiAKMDAwMDAwMDM0NiAwMDAwMCBuIAp0cmFpbGVyCjw8IC9TaXplIDYgL1Jvb3QgMSAwIFIgPj4Kc3RhcnR4cmVmCjQxNgolJUVPRgo=").unwrap();
        if std::process::Command::new("pdftotext").arg("-v").output().is_ok() {
            assert_eq!(attachment_text("k.pdf", "application/pdf", &pdf).map(|t| cards(&t).len()), Some(1));
        }
        // A message with a text attachment.
        let raw = b"From: a@x.de\r\nSubject: Liste\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nAnbei.\r\n--b\r\nContent-Type: text/csv; name=k.csv\r\nContent-Disposition: attachment; filename=k.csv\r\n\r\nMax;4111111111111111\r\n--b--\r\n";
        assert_eq!(cards(&attachments_text(raw)).len(), 1);
    }

    #[test]
    fn archives_in_archives_have_an_end() {
        use crate::zipread::{write, OutEntry};
        // Eight megabytes of nothing, once and then in many copies.
        let xml = format!("<a{}/>", " ".repeat(8 << 20));
        let doc = write(&[OutEntry::new("word/document.xml", xml.as_bytes())]);
        let docs: Vec<_> = (0..100).map(|i| OutEntry::new(&format!("{i}.docx"), &doc)).collect();
        let effort = Effort::new();
        text_within("a.zip", "", &write(&docs), &effort);
        assert!(effort.unpack.left() < 8 << 20);
        // Nothing is begun after the time is over.
        let late = Effort { until: Instant::now() - Duration::from_secs(1), ..Effort::new() };
        assert_eq!(text_within("a.txt", "", b"Hallo", &late), None);
    }
}
