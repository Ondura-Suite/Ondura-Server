//! Taking a message apart.
//!
//! The loop is the one of mail-parser (`parsers/message.rs`, MIT or
//! Apache-2.0) and made of the library's own readers for headers, parts and
//! encodings, so ordinary mail comes out the same; `as_the_library_does`
//! compares the two. It is here because the library does whatever a message
//! asks for, and a message can come from anyone:
//!
//! * 50 MB of parts that hold nothing take gigabytes of memory. Here a
//!   message ends after `MAX_PARTS` parts and `MAX_HEADS` of headers.
//! * Every part can name a separator that never comes, and each is looked
//!   for to the end of the message, which takes hours. Here one that wasn't
//!   found isn't looked for again, and there may be `MAX_MISSING` of them.
//! * The library opens attached messages, and what is attached to those, and
//!   so on. Here they stay closed, a file like any other. When an attached
//!   message is nothing but another one, the library also counts the file
//!   after it as theirs, and it shows up nowhere.

use std::borrow::Cow;
use std::collections::HashSet;

use mail_parser::decoders::charsets::map::charset_decoder;
use mail_parser::parsers::MessageStream;
use mail_parser::{Encoding, GetHeader, Header, HeaderName, HeaderValue, Message, MessageParser, MessagePart, PartType};

/// Parts of a message, the multiparts around them included.
pub const MAX_PARTS: usize = 10_000;
/// The header of a message or a part. Thousands of recipients fit in.
pub const MAX_HEAD: usize = 1024 * 1024;
/// Fields of one header, and of all headers of a message together.
pub const MAX_FIELDS: usize = 5_000;
const MAX_ALL_FIELDS: usize = 100_000;
/// All headers of a message together.
const MAX_HEADS: usize = 4 * 1024 * 1024;
/// A Content-Type or Content-Disposition field. Its parameters can come in
/// numbered pieces, each of which is looked up among all others.
const MAX_TYPE: usize = 64 * 1024;
/// RFC 2046 allows a separator 70 characters.
const MAX_BOUNDARY: usize = 250;
/// Separators that are named and never come.
const MAX_MISSING: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Mixed,
    Alternative,
    Related,
    Digest,
    Plain,
    Html,
    OtherText,
    /// Pictures, sound and film.
    Media,
    Message,
    Other,
}

/// (is it a multipart, may it be shown with the text, is it text, what it is)
fn kind_of(headers: &Vec<Header<'_>>, within: Kind) -> (bool, bool, bool, Kind) {
    let Some(ct) = headers.header_value(&HeaderName::ContentType).and_then(HeaderValue::as_content_type) else {
        return if within == Kind::Digest { (false, false, false, Kind::Message) } else { (false, true, true, Kind::Plain) };
    };
    match (ct.ctype(), ct.subtype()) {
        ("multipart", sub) => {
            let kind = match sub {
                Some("mixed") => Kind::Mixed,
                Some("alternative") => Kind::Alternative,
                Some("related") => Kind::Related,
                Some("digest") => Kind::Digest,
                _ => Kind::Other,
            };
            (true, false, false, kind)
        }
        ("text", Some("plain")) => (false, true, true, Kind::Plain),
        ("text", Some("html")) => (false, true, true, Kind::Html),
        ("text", _) => (false, false, true, Kind::OtherText),
        ("image" | "audio" | "video", _) => (false, true, false, Kind::Media),
        ("message", Some("rfc822" | "global")) => (false, false, false, Kind::Message),
        _ => (false, false, false, Kind::Other),
    }
}

/// The message, or the multipart, whose parts are being read.
struct Level {
    kind: Kind,
    boundary: Option<Vec<u8>>,
    in_alternative: bool,
    seen: usize,
    html_before: usize,
    text_before: usize,
    need_html: bool,
    need_text: bool,
    part: usize,
    children: Vec<u32>,
}

/// The header that starts at the beginning of `raw`: its length with the
/// blank line, its fields, and whether it is one a message may have. A
/// longer one is measured up to the last field that still belongs.
fn measure(raw: &[u8]) -> (usize, usize, bool) {
    let mut at = 0;
    let mut fields = 0;
    let mut in_field = false;
    // Where the field began, if it is one with parameters.
    let mut typed: Option<usize> = None;
    let mut last = 0;
    for line in raw.split_inclusive(|b| *b == b'\n') {
        let folded = in_field && matches!(line.first(), Some(b' ' | b'\t'));
        if !folded {
            last = at;
            if typed.take().is_some_and(|from| at - from > MAX_TYPE) {
                return (at, fields, false);
            }
            let Some(from) = line.iter().position(|b| !b.is_ascii_whitespace()) else {
                if line.ends_with(b"\n") {
                    return (at + line.len(), fields, true);
                }
                at += line.len();
                continue;
            };
            // A colon with a name in front makes it a field, and so does the
            // end of the message.
            let named = line[from..].iter().position(|b| *b != b':' && !b.is_ascii_whitespace()).map(|n| from + n);
            let colon = named.and_then(|n| match line[n..].iter().position(|b| *b == b':') {
                Some(c) => Some((n, n + c)),
                None => (!line.ends_with(b"\n")).then_some((n, line.len())),
            });
            in_field = colon.is_some();
            if let Some((n, c)) = colon {
                fields += 1;
                let mut name = line[n..c].iter().filter(|b| !b.is_ascii_whitespace()).map(u8::to_ascii_lowercase);
                typed = name.by_ref().take(8).eq(*b"content-").then_some(at);
            }
        }
        if fields > MAX_FIELDS || at + line.len() > MAX_HEAD {
            return (last, fields, false);
        }
        at += line.len();
    }
    let fits = typed.is_none_or(|from| at - from <= MAX_TYPE);
    (at, fields, fits)
}

/// A message taken apart.
pub struct Parts<'x> {
    pub message: Message<'x>,
    /// Nothing was left out. No real message comes near the limits.
    pub whole: bool,
}

pub fn take_apart(raw: &[u8]) -> Option<Parts<'_>> {
    let conf = MessageParser::default();
    let mut stream = MessageStream::new(raw);
    let mut message = Message::default();
    let mut level = Level { kind: Kind::Message, boundary: None, in_alternative: false, seen: 0, html_before: 0, text_before: 0, need_html: true, need_text: true, part: 0, children: Vec::new() };
    let mut outer: Vec<Level> = Vec::new();
    let mut headers: Vec<Header<'_>> = Vec::new();
    let mut whole = true;
    let (mut fields, mut heads) = (0, 0);
    let mut missing: HashSet<Vec<u8>> = HashSet::new();

    'parts: loop {
        let offset_header = stream.offset();
        let (length, n, fits) = measure(&raw[offset_header..]);
        fields += n;
        heads += length;
        if !fits || fields > MAX_ALL_FIELDS || heads > MAX_HEADS || message.parts.len() >= MAX_PARTS {
            whole = false;
            // Who wrote it and about what is worth knowing all the same.
            if message.parts.is_empty() {
                MessageStream::new(&raw[..length]).parse_headers(&conf, &mut headers);
            }
            break;
        }
        if !stream.parse_headers(&conf, &mut headers) {
            break;
        }
        let offset_body = stream.offset();
        level.seen += 1;
        level.children.push(message.parts.len() as u32);

        let (is_multipart, mut inline, mut is_text, mut kind) = kind_of(&headers, level.kind);
        let content_type = headers.header_value(&HeaderName::ContentType).and_then(HeaderValue::as_content_type);
        if is_multipart && let Some(b) = content_type.and_then(|c| c.attribute("boundary")) {
            let b = b.as_bytes();
            let found = if b.len() > MAX_BOUNDARY {
                whole = false;
                false
            } else if missing.contains(b) {
                false
            } else if stream.seek_next_part(b) {
                true
            } else {
                missing.insert(b.to_vec());
                if missing.len() > MAX_MISSING {
                    whole = false;
                    headers.clear();
                    level.children.pop();
                    break;
                }
                false
            };
            if found {
                let inner = Level {
                    kind,
                    boundary: Some(b.to_vec()),
                    in_alternative: level.in_alternative || kind == Kind::Alternative,
                    seen: 0,
                    html_before: message.html_body.len(),
                    text_before: message.text_body.len(),
                    need_html: level.need_html,
                    need_text: level.need_text,
                    part: message.parts.len(),
                    children: Vec::new(),
                };
                message.parts.push(MessagePart {
                    headers: std::mem::take(&mut headers),
                    offset_header: offset_header as u32,
                    offset_body: offset_body as u32,
                    ..Default::default()
                });
                outer.push(std::mem::replace(&mut level, inner));
                stream.skip_crlf();
                continue;
            }
            // Without its separator it is one piece of text.
            kind = Kind::OtherText;
            is_text = true;
        }

        let mut encoding = match headers.header_value(&HeaderName::ContentTransferEncoding) {
            Some(HeaderValue::Text(e)) if e.eq_ignore_ascii_case("base64") => Encoding::Base64,
            Some(HeaderValue::Text(e)) if e.eq_ignore_ascii_case("quoted-printable") => Encoding::QuotedPrintable,
            _ => Encoding::None,
        };
        let until = level.boundary.as_deref().unwrap_or_default();
        let (mut offset_end, mut bytes): (usize, Cow<'_, [u8]>) = match encoding {
            Encoding::Base64 => stream.decode_base64_mime(until),
            Encoding::QuotedPrintable => stream.decode_quoted_printable_mime(until),
            _ => stream.mime_part(until),
        };
        // Wrongly encoded, or without an end: taken as it stands.
        let broken = offset_end == usize::MAX;
        if broken {
            if kind != Kind::Message || encoding != Encoding::None {
                is_text = true;
                if kind != Kind::Plain {
                    kind = Kind::OtherText;
                }
            }
            encoding = Encoding::None;
            inline = false;
            let (end, found) = stream.seek_part_end(level.boundary.as_deref());
            offset_end = end;
            bytes = raw.get(offset_body..end).unwrap_or_default().into();
            if !found {
                level.boundary = None;
            }
        }

        let attached = headers.header_value(&HeaderName::ContentDisposition).is_some_and(|d| d.as_content_type().is_some_and(|c| c.is_attachment()));
        let named = content_type.is_some_and(|c| c.has_attribute("name"));
        let only_text = level.seen == 1 && level.kind == Kind::Message && kind == Kind::Plain && broken;
        let inline = (inline && !attached && (level.seen == 1 || (level.kind != Kind::Related && (kind == Kind::Media || !named)))) || only_text;
        let (in_html, in_text) = if level.kind == Kind::Alternative {
            (kind == Kind::Html, kind == Kind::Plain)
        } else if inline {
            if level.in_alternative && (level.need_text || level.need_html) {
                match kind {
                    Kind::Html => level.need_text = false,
                    Kind::Plain => level.need_html = false,
                    _ => {}
                }
            }
            (level.need_html, level.need_text)
        } else {
            (false, false)
        };
        let id = message.parts.len() as u32;
        let shown = if kind == Kind::Message { (false, false) } else { (in_html, in_text) };
        if shown.0 {
            message.html_body.push(id);
        }
        if shown.1 {
            message.text_body.push(id);
        }
        let is_html = kind == Kind::Html;
        if !is_text || (is_html && !shown.0) || (!is_html && !shown.1) {
            message.attachments.push(id);
        }
        let body = if is_text {
            let decoder = content_type.and_then(|c| c.attribute("charset")).and_then(|c| charset_decoder(c.as_bytes()));
            let text: Cow<'_, str> = match (bytes, decoder) {
                (bytes, Some(decode)) => decode(&bytes).into(),
                (Cow::Owned(v), None) => String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()).into(),
                (Cow::Borrowed(v), None) => String::from_utf8_lossy(v),
            };
            if is_html { PartType::Html(text) } else { PartType::Text(text) }
        } else if inline && kind != Kind::Message {
            PartType::InlineBinary(bytes)
        } else {
            PartType::Binary(bytes)
        };
        message.parts.push(MessagePart {
            headers: std::mem::take(&mut headers),
            encoding,
            is_encoding_problem: broken,
            body,
            offset_header: offset_header as u32,
            offset_body: offset_body as u32,
            offset_end: offset_end as u32,
        });

        if level.boundary.is_none() {
            if stream.offset() >= raw.len() {
                break;
            }
            continue;
        }
        // After the last part of a multipart comes the next of the one around.
        while stream.is_multipart_end() {
            if level.kind == Kind::Alternative && level.need_html && level.need_text {
                let (html, text) = (message.html_body.len(), message.text_body.len());
                if level.text_before == text && level.html_before != html {
                    message.text_body.extend_from_slice(&message.html_body[level.html_before..]);
                } else if level.html_before == html && level.text_before != text {
                    message.html_body.extend_from_slice(&message.text_body[level.text_before..]);
                }
            }
            let done = std::mem::take(&mut level.children);
            let part = level.part;
            let mut next = None;
            if let Some(around) = outer.pop() {
                level = around;
                next = level.boundary.as_deref().and_then(|b| stream.seek_next_part_offset(b));
            }
            if let Some(p) = message.parts.get_mut(part) {
                p.body = PartType::Multipart(done);
                p.offset_end = next.unwrap_or_else(|| stream.offset()) as u32;
            }
            if next.is_none() {
                break 'parts;
            }
        }
    }

    // What had no proper end.
    while let Some(around) = outer.pop() {
        if let Some(p) = message.parts.get_mut(level.part) {
            p.offset_end = stream.offset() as u32;
            p.body = PartType::Multipart(std::mem::take(&mut level.children));
        }
        level = around;
    }
    message.raw_message = raw.into();
    if let Some(first) = message.parts.first_mut() {
        first.offset_end = raw.len() as u32;
    } else if !headers.is_empty() || !whole {
        // Nothing but a header.
        message.parts.push(MessagePart {
            headers,
            is_encoding_problem: true,
            body: PartType::Text("".into()),
            offset_body: raw.len() as u32,
            offset_end: raw.len() as u32,
            ..Default::default()
        });
    } else {
        return None;
    }
    Some(Parts { message, whole })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::MimeHeaders;

    /// Pieces of mail in an order that chance decides.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % sides
        }

        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.roll(of.len())]
        }

        /// The header lines and the content of a part.
        fn part(&mut self, depth: usize, out: &mut String) {
            let multipart = depth < 4 && self.roll(3) == 0;
            let odd = self.roll(12) == 0;
            let mut lines: Vec<String> = Vec::new();
            let boundary = format!("{}{depth}{}", self.pick(&["b", "=_b", "--b", "b b"]), self.roll(3));
            if multipart {
                let sub = self.pick(&["mixed", "alternative", "related", "Mixed", "ALTERNATIVE", "signed", "digest"]);
                lines.push(match self.roll(8) {
                    0 => format!("Content-Type: multipart/{sub};\r\n\tboundary=\"{boundary}\""),
                    1 => format!("Content-Type: multipart/{sub}; charset=x; Boundary=\"{boundary}\" (note)"),
                    2 if odd => format!("Content-Type: multipart/{sub}"),
                    _ => format!("Content-Type: multipart/{sub}; boundary=\"{boundary}\""),
                });
            } else if self.roll(6) > 0 {
                let t = self.pick(&["text/plain", "text/html", "text/html; charset=utf-8", "text/plain; charset=iso-8859-1", "text/calendar", "text/plain; name=a.txt", "TEXT/HTML; name=\"a b.html\"", "image/png", "image/png; name=a.png", "application/pdf; name=\"\u{e4}.pdf\"", "application/octet-stream", "audio/x", "message/delivery-status", "text", ""]);
                lines.push(format!("Content-Type: {t}"));
            }
            if self.roll(3) == 0 {
                lines.push(format!("Content-Disposition: {}", self.pick(&["inline", "attachment", "attachment; filename=x.y", "inline; filename=\"=?utf-8?Q?=C3=A4?=.png\"", "Attachment;\r\n filename*=utf-8''%c3%a4"])));
            }
            if self.roll(4) == 0 {
                lines.push(format!("Content-ID: <{}@x>", self.roll(9)));
            }
            let encoding = self.roll(5);
            if encoding < 3 && (!multipart || odd) {
                lines.push(format!("Content-Transfer-Encoding: {}", ["base64", "quoted-printable", "7bit"][encoding]));
            }
            if odd {
                lines.push(self.pick(&["no colon here", ": nothing", "X-Fold: a\r\n \r\n b", " X-Space : 1", "Content-Type: text/plain", "\u{c}X: 1"]).to_string());
            }
            while lines.len() > 1 && self.roll(3) == 0 {
                let line = lines.remove(0);
                lines.push(line);
            }
            for l in lines {
                out.push_str(&l);
                out.push_str("\r\n");
            }
            out.push_str("\r\n");
            if multipart {
                if self.roll(3) == 0 {
                    out.push_str("This is a message in several parts.\r\n");
                }
                if self.roll(15) > 0 {
                    for _ in 0..=self.roll(4) {
                        out.push_str(&format!("--{boundary}{}", self.pick(&["\r\n", "\r\n", "\r\n", " \r\n", "\n"])));
                        self.part(depth + 1, out);
                        out.push_str(self.pick(&["\r\n", "\r\n", "\r\n", "\n", ""]));
                    }
                }
                if self.roll(10) > 0 {
                    out.push_str(&format!("--{boundary}--{}", self.pick(&["\r\n", "\r\n", "", "\r\nafter the end\r\n"])));
                }
                return;
            }
            for _ in 0..self.roll(4) {
                let text = match encoding {
                    0 if !odd => self.pick(&["SGFsbG8=\r\n", "SGFsbG8gV2VsdA==\r\n", "AAEC\r\n", "\r\n"]),
                    1 => self.pick(&["Gr=C3=BC=C3=9Fe\r\n", "one =\r\nline\r\n", "=41=4\r\n", "x  \r\n"]),
                    _ => self.pick(&["Hello\r\n", "<p>Hi</p>\r\n", "\u{e4}\u{f6}\r\n", "-- \r\nMax\r\n", "--b\r\n", "\r\n", "no line end"]),
                };
                out.push_str(text);
            }
        }
    }

    fn message(seed: u64) -> String {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut raw = String::from(dice.pick(&["From: Max <max@example.com>\r\nSubject: =?utf-8?Q?Gr=C3=BC=C3=9Fe?=\r\n", "Received: from a by b;\r\n Mon, 7 Dec 2026 10:00:00 +0000\r\nTo: a@x.example, \"B, C\" <b@x.example>\r\nMIME-Version: 1.0\r\n", ""]));
        dice.part(0, &mut raw);
        if dice.roll(20) == 0 {
            let at = raw.len() / 2 + dice.roll(raw.len() / 2 + 1);
            raw.truncate((0..=at).rev().find(|i| raw.is_char_boundary(*i)).unwrap_or(0));
        }
        if dice.roll(6) == 0 { raw.replace("\r\n", "\n") } else { raw }
    }

    /// Everything a reader of mail looks at.
    fn seen(m: &Message<'_>) -> String {
        let parts: Vec<String> = m.parts.iter().map(|p| format!("{:?} {:?} {:?} {} {}..{} {:?}", p.headers, p.body, p.encoding, p.is_encoding_problem, p.offset_header, p.offset_body, p.offset_end)).collect();
        format!("html {:?} text {:?} attached {:?}\n{}", m.html_body, m.text_body, m.attachments, parts.join("\n"))
    }

    #[test]
    fn as_the_library_does() {
        let (mut several, mut nested, mut problems) = (0, 0, 0);
        for seed in 1..=20_000 {
            let raw = message(seed);
            // The library leaves the arithmetic of odd line ends to chance,
            // and stops at them in a test build.
            let Ok(theirs) = std::panic::catch_unwind(|| MessageParser::default().parse(raw.as_bytes())) else { continue };
            let ours = take_apart(raw.as_bytes());
            assert!(ours.as_ref().is_none_or(|p| p.whole));
            let (Some(theirs), Some(ours)) = (&theirs, ours.map(|p| p.message)) else {
                assert!(theirs.is_none(), "{raw:?}");
                continue;
            };
            // The messages of a digest are open there and closed here.
            if raw.contains("multipart/digest") {
                nested += 1;
                continue;
            }
            assert_eq!(seen(&ours), seen(theirs), "\n{raw}");
            several += (ours.parts.len() > 3) as usize;
            problems += ours.parts.iter().any(|p| p.is_encoding_problem) as usize;
        }
        assert!(several > 2_000 && nested > 100 && problems > 100, "{several} {nested} {problems}");
    }

    fn files(raw: &str) -> Vec<(String, String)> {
        let m = take_apart(raw.as_bytes()).unwrap().message;
        m.attachments().map(|p| (p.attachment_name().unwrap_or_default().to_string(), String::from_utf8_lossy(p.contents()).into_owned())).collect()
    }

    #[test]
    fn attached_messages_stay_closed() {
        let file = |name: &str, text: &str| (name.to_string(), text.to_string());
        // A digest: the messages come without a type of their own.
        let digest = "Content-Type: multipart/digest; boundary=d\r\n\r\n--d\r\n\r\nSubject: one\r\n\r\n1\r\n--d\r\n\r\nSubject: two\r\n\r\n2\r\n--d--\r\n";
        assert_eq!(files(digest), [file("", "Subject: one\r\n\r\n1"), file("", "Subject: two\r\n\r\n2")]);
        // A message that is nothing but another one, and a file after it.
        let inner = "Subject: a\r\nContent-Type: message/rfc822\r\n\r\nSubject: b\r\n\r\nhi";
        let raw = format!("Content-Type: multipart/mixed; boundary=o\r\n\r\n--o\r\nContent-Type: message/rfc822; name=a.eml\r\n\r\n{inner}\r\n--o\r\nContent-Type: application/x; name=a.exe\r\n\r\nMZ\r\n--o--\r\n");
        assert_eq!(files(&raw), [file("a.eml", inner), file("a.exe", "MZ")]);
        // Encoded, as it shouldn't be, and cut off before its end.
        let encoded = "Content-Type: multipart/mixed; boundary=o\r\n\r\n--o\r\nContent-Type: message/rfc822; name=a.eml\r\nContent-Transfer-Encoding: base64\r\n\r\nU3ViamVjdDogYg0KDQpoaQ==\r\n--o--\r\n";
        assert_eq!(files(encoded), [file("a.eml", "Subject: b\r\n\r\nhi")]);
        let cut = "Content-Type: multipart/mixed; boundary=o\r\n\r\n--o\r\nContent-Type: message/rfc822; name=a.eml\r\n\r\nSubject: b\r\n\r\nhi";
        assert_eq!(files(cut), [file("a.eml", "Subject: b\r\n\r\nhi")]);
    }

    #[test]
    fn what_no_real_message_asks_for() {
        let head = "From: a@example.com\r\nSubject: hi\r\n";
        let mixed = "Content-Type: multipart/mixed; boundary=b\r\n\r\n";
        let nothing = format!("{head}{mixed}{}", "--b\r\n\r\n".repeat(200_000));
        let missing: String = (0..2_000).map(|i| format!("--b\r\nContent-Type: multipart/mixed; boundary=z{i}\r\n\r\nx\r\n")).collect();
        let again = "--b\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\nx\r\n".repeat(9_000);
        let nested: String = (0..20_000).map(|i| format!("--b{}\r\nContent-Type: multipart/mixed; boundary=b{}\r\n\r\n", if i == 0 { String::new() } else { i.to_string() }, i + 1)).collect();
        let cases = [
            ("parts that hold nothing", nothing, false),
            ("separators that never come", format!("{head}{mixed}{missing}--b--\r\n"), false),
            ("one that never comes, named again and again", format!("{head}{mixed}{again}--b--\r\n"), true),
            ("multiparts in multiparts", format!("{head}{mixed}{nested}"), false),
            ("fields of the message", format!("{head}{}\r\nHello", "a:\r\n".repeat(1_000_000)), false),
            ("fields of a part", format!("{head}{mixed}--b\r\n{}\r\nHello\r\n--b--\r\n", "a:\r\n".repeat(1_000_000)), false),
            ("a long field", format!("{head}To: {}x@example.com\r\n\r\nHello", "g:a@b.c;, ".repeat(1_000_000)), false),
            ("a type in pieces", format!("{head}Content-Type: text/plain{}\r\n\r\nHello", (0..100_000).map(|i| format!("; a{i}*0=b")).collect::<String>()), false),
            ("a separator of dashes", format!("{head}Content-Type: multipart/mixed; boundary=\"{}c\"\r\n\r\n{}", "-".repeat(200_000), "-".repeat(2_000_000)), false),
            // What real mail can look like.
            ("recipients", format!("{head}To: {}x@example.com\r\n\r\nHello", "Somebody Else <somebody.else@example.com>,\r\n ".repeat(15_000)), true),
            ("files", format!("{head}{mixed}{}--b--\r\n", "--b\r\nContent-Type: application/pdf; name=a.pdf\r\nContent-Disposition: attachment; filename=a.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n".repeat(5_000)), true),
            ("attached messages", format!("{head}{mixed}{}--b--\r\n", format!("--b\r\nContent-Type: message/rfc822\r\n\r\n{}\r\nHello\r\n", "X-Header: with some text in it\r\n".repeat(400)).repeat(1_000)), true),
            ("lines", format!("{head}\r\n{}", "-- a line of a list\r\n".repeat(500_000)), true),
        ];
        for (what, raw, whole) in cases {
            let t = std::time::Instant::now();
            let p = take_apart(raw.as_bytes()).unwrap();
            assert_eq!(p.whole, whole, "{what}");
            assert!(p.message.parts.len() <= MAX_PARTS, "{what}");
            assert_eq!((p.message.subject(), p.message.from().and_then(|f| f.first()).and_then(|f| f.address())), (Some("hi"), Some("a@example.com")), "{what}");
            assert!(t.elapsed().as_secs() < 20, "{what}: {:?}", t.elapsed());
        }
    }

    #[test]
    fn headers_are_measured_as_they_are_read() {
        for seed in 1..=20_000u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let raw: String = (0..dice.roll(12)).map(|_| dice.pick(&["a", ":", " ", "\t", "\r\n", "\r\n", "\n", "\r", "\u{c}", "To: x@y.z", "Content-Type: a/b; c=\"", "\"", "(", "Date: 1"])).collect();
            let mut stream = MessageStream::new(raw.as_bytes());
            let mut headers = Vec::new();
            let ended = stream.parse_headers(&MessageParser::default(), &mut headers);
            let (length, fields, fits) = measure(raw.as_bytes());
            assert!(fits && fields >= headers.len(), "{raw:?}: {fields} {}", headers.len());
            assert_eq!(length, if ended { stream.offset() } else { raw.len() }, "{raw:?}");
        }
    }
}
