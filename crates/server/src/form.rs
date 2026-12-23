//! Forms with files (`multipart/form-data`, RFC 7578), as the Paperless and
//! Nextcloud Notes apps upload with them.
//!
//! A form is read before anyone is signed in (the sign-in of the Paperless
//! apps can be one), so nothing in it may cost more than going through it
//! once: its parts are borrowed, not copied, and their number is limited.

use axum::http::{HeaderMap, header};

/// Parts that are read; more have no use here.
const MAX_PARTS: usize = 200;
/// How much is said about a part, at most.
const MAX_HEAD: usize = 16 * 1024;

/// One field of a form, or a file in it.
pub struct Part<'a> {
    pub name: String,
    /// The name of the file, when it is one.
    pub file: Option<String>,
    /// Empty when the form doesn't say.
    pub content_type: String,
    pub data: &'a [u8],
}

pub struct Form<'a>(Vec<Part<'a>>);

/// Whether the body of a request is a form with files.
pub fn is_form(headers: &HeaderMap) -> bool {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    ct.get(..19).is_some_and(|c| c.eq_ignore_ascii_case("multipart/form-data"))
}

impl<'a> Form<'a> {
    pub fn read(headers: &HeaderMap, body: &'a [u8]) -> Option<Form<'a>> {
        let boundary = is_form(headers).then(|| param(headers.get(header::CONTENT_TYPE)?.to_str().ok()?, "boundary"))??;
        // RFC 2046, 5.1.1.
        if !(1..=70).contains(&boundary.len()) {
            return None;
        }
        Some(Form(parts(body, format!("--{boundary}").as_bytes()).into_iter().filter_map(part).collect()))
    }

    /// The text of a field.
    pub fn text(&self, name: &str) -> Option<String> {
        self.texts(name).next()
    }

    /// The texts of a field that is there several times.
    pub fn texts(&self, name: &str) -> impl Iterator<Item = String> {
        self.0.iter().filter(move |p| p.name == name && p.file.is_none()).map(|p| String::from_utf8_lossy(p.data).trim().to_string())
    }

    /// The file of this name, or else the first one there is.
    pub fn file(&self, name: &str) -> Option<&Part<'a>> {
        let mut files = self.0.iter().filter(|p| p.file.is_some());
        files.clone().find(|p| p.name == name).or_else(|| files.next())
    }
}

/// What is between the lines that begin with `delim`, without the line ends
/// that belong to those.
fn parts<'a>(body: &'a [u8], delim: &[u8]) -> Vec<&'a [u8]> {
    let mut parts = Vec::new();
    // Where the part begins that is gone through.
    let mut open = None;
    let mut line = 0;
    while line < body.len() && parts.len() < MAX_PARTS {
        let next = body[line..].iter().position(|b| *b == b'\n').map_or(body.len(), |at| line + at + 1);
        if body[line..next].starts_with(delim) {
            if let Some(from) = open {
                let part: &[u8] = &body[from..line];
                parts.push(part.strip_suffix(b"\r\n").or_else(|| part.strip_suffix(b"\n")).unwrap_or(part));
            }
            open = Some(next);
        }
        line = next;
    }
    parts
}

fn part(bytes: &[u8]) -> Option<Part<'_>> {
    let end = bytes.get(..MAX_HEAD).unwrap_or(bytes).windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&bytes[..end]);
    let field = |name: &str| head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim());
    let disposition = field("content-disposition")?;
    Some(Part {
        name: param(disposition, "name")?,
        file: param(disposition, "filename"),
        content_type: field("content-type").unwrap_or_default().to_string(),
        data: &bytes[end + 4..],
    })
}

/// A parameter of a header field: `form-data; name="a"; filename="b; c.pdf"`.
fn param(field: &str, name: &str) -> Option<String> {
    let mut rest = field.split_once(';')?.1;
    loop {
        let (key, value) = rest.split_once('=')?;
        let (value, after) = match value.trim_start().strip_prefix('"') {
            Some(quoted) => unquote(quoted),
            None => {
                let (value, after) = value.split_once(';').unwrap_or((value, ""));
                (value.trim().to_string(), after)
            }
        };
        // Before the name there may be others that have no value.
        if key.rsplit(';').next().is_some_and(|k| k.trim().eq_ignore_ascii_case(name)) {
            return Some(value);
        }
        rest = after;
    }
}

/// The text up to the closing quote, and what follows. A backslash stands
/// in front of a quote or another backslash; in front of anything else it is
/// one (`C:\Scans\a.pdf`).
fn unquote(text: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return (out, &text[at + 1..]),
            '\\' => out.push(chars.next_if(|(_, n)| matches!(n, '"' | '\\')).map_or('\\', |(_, n)| n)),
            c => out.push(c),
        }
    }
    (out, "")
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(ct: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ct).unwrap());
        h
    }

    #[test]
    fn fields_and_files_are_found() {
        let h = headers("Multipart/Form-Data; charset=utf-8; boundary=\"X;Z\"");
        let body = "ignored\r\n--X;Z\r\nContent-Disposition: form-data; name=\"tags\"\r\n\r\n 1 \r\n--X;Z\r\ncontent-disposition: form-data; name=tags\r\n\r\n2\r\n\
                    --X;Z\r\nContent-Type: application/pdf\r\nContent-Disposition: form-data; x; name=\"document\"; filename=\"Rechnung; \\\"Strom\\\" C:\\Mai.pdf\"\r\n\r\none --X;Z\r\n\r\n\r\n\
                    --X;Z\r\n\r\nnothing said\r\n--X;Z--\r\nafter\r\n";
        let form = Form::read(&h, body.as_bytes()).unwrap();
        assert_eq!(form.texts("tags").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!((form.text("tags").as_deref(), form.text("document")), (Some("1"), None));
        let file = form.file("document").unwrap();
        assert_eq!((file.file.as_deref(), file.content_type.as_str()), (Some("Rechnung; \"Strom\" C:\\Mai.pdf"), "application/pdf"));
        // What only looks like the end of the part belongs to the file.
        assert_eq!(file.data, b"one --X;Z\r\n\r\n");
        assert_eq!(form.file("other").unwrap().name, "document");
        assert_eq!(form.0.len(), 3);
        for other in ["text/plain; boundary=X", "multipart/form-data", "multipart/form-data; boundary=", "multipart/form-data; boundary=\""] {
            assert!(Form::read(&headers(other), b"--\r\n--\r\n").is_none(), "{other}");
        }
        assert!(Form::read(&headers(&format!("multipart/form-data; boundary={}", "x".repeat(71))), b"--").is_none());
    }

    #[test]
    fn no_form_costs_more_than_going_through_it() {
        let started = std::time::Instant::now();
        let h = headers("multipart/form-data; boundary=XyZ");
        // Nothing but ends, thousands of files, heads that never end.
        assert!(Form::read(&h, &b"--XyZ\n".repeat(1_000_000)).unwrap().0.is_empty());
        let many = "--XyZ\r\nContent-Disposition: form-data; name=\"a\"; filename=\"b\"\r\n\r\nx\r\n".repeat(100_000);
        assert_eq!(Form::read(&h, many.as_bytes()).unwrap().0.len(), MAX_PARTS);
        let heads = format!("--XyZ\r\nContent-Disposition: form-data; {}\r\n", "a;".repeat(20_000)).repeat(200);
        assert!(Form::read(&h, heads.as_bytes()).unwrap().0.is_empty());
        let odd = format!("--XyZ\r\nContent-Disposition: form-data; {}\r\n\r\nx\r\n", "a=\"\\\";\"".repeat(2_000)).repeat(200);
        assert!(Form::read(&h, odd.as_bytes()).unwrap().0.is_empty());
        // Lines that nearly are an end.
        let long = "x".repeat(70);
        assert!(Form::read(&headers(&format!("multipart/form-data; boundary={long}")), format!("--{}y", &long[1..]).repeat(100_000).as_bytes()).unwrap().0.is_empty());
        assert!(started.elapsed().as_secs() < 5);
    }
}
