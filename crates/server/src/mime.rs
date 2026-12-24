//! Reading and writing RFC 5322 / MIME messages.

use std::borrow::Cow;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chrono::Utc;
use mail_parser::{Address as MpAddress, HeaderValue, Message, MimeHeaders, PartType};

use crate::model::{Importance, Person};

/// Index data of a message, stored next to the raw MIME.
#[derive(Debug, Clone, Default)]
pub struct MailMeta {
    pub subject: String,
    pub from: Option<Person>,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    pub bcc: Vec<Person>,
    pub reply_to: Vec<Person>,
    pub date: Option<i64>,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    /// Space-joined `References` message-ids, oldest first (threading).
    pub references: Option<String>,
    pub importance: Importance,
    pub preview: String,
    /// Full plaintext body plus attachment filenames, for server-side search.
    pub search_text: String,
    pub has_attachments: bool,
    /// Exchange message class (`IPM.Note`, `IPM.Schedule.Meeting.Request`, …).
    pub message_class: String,
    /// iCalendar data of a meeting message.
    pub calendar: Option<String>,
}

impl MailMeta {
    /// As it is kept beside the message for lists of messages. A sender can
    /// put megabytes into a header, and each of these is read again for every
    /// row, whenever a folder is opened; the message itself keeps all of it.
    pub fn for_lists(mut self) -> MailMeta {
        const TEXT: usize = 2_000;
        const ADDRESSES: usize = 400_000;
        let cut = |s: &mut String, most: usize| {
            if let Some((i, _)) = s.char_indices().nth(most) {
                s.truncate(i);
            }
        };
        cut(&mut self.subject, TEXT);
        let mut room = ADDRESSES;
        for p in self.from.iter_mut().chain(&mut self.to).chain(&mut self.cc).chain(&mut self.bcc).chain(&mut self.reply_to) {
            cut(&mut p.name, 300);
        }
        for list in [&mut self.reply_to, &mut self.to, &mut self.cc, &mut self.bcc] {
            let mut n = 0;
            list.retain(|p| {
                let takes = p.name.len() + p.email.len() + 30;
                let fits = n < 5_000 && p.email.len() <= 1_000 && takes <= room;
                if fits {
                    n += 1;
                    room -= takes;
                }
                fits
            });
        }
        for id in [&mut self.message_id, &mut self.in_reply_to].into_iter().flatten() {
            cut(id, TEXT);
        }
        // The message that began the thread, and the last ones.
        if let Some(refs) = self.references.as_mut().filter(|r| r.len() > 16_000) {
            let ids: Vec<&str> = refs.split(' ').filter(|id| id.len() <= TEXT).collect();
            let mut room = 12_000usize;
            let last = ids.iter().rev().take_while(|id| {
                room = room.saturating_sub(id.len() + 1);
                room > 0
            });
            let last = last.count();
            *refs = ids.first().into_iter().chain(&ids[(ids.len() - last).max(1).min(ids.len())..]).copied().collect::<Vec<_>>().join(" ");
        }
        self.calendar = self.calendar.and_then(crate::ical::condensed);
        if self.calendar.is_none() && self.message_class.starts_with("IPM.Schedule.") {
            self.message_class = "IPM.Note".into();
        }
        self
    }
}

/// A header's text as one line. An encoded word can decode to anything,
/// line breaks included, and what is kept here is later written into
/// protocol answers (IMAP, XML) and headers of replies, where a line break
/// from the sender would start a line of the sender's own.
pub fn one_line(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string()
}

/// An address or message id without control characters.
fn no_controls(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

fn persons(addr: Option<&MpAddress<'_>>) -> Vec<Person> {
    let Some(addr) = addr else { return vec![] };
    addr.iter()
        .filter_map(|a| {
            let email = tidy_address(no_controls(a.address()?));
            if email.is_empty() {
                return None;
            }
            Some(Person { name: a.name().map(one_line).unwrap_or_default(), email })
        })
        .collect()
}

/// An address the way it is meant: `eva@ example.com` and `eva@example.com.`
/// are the same one, also for whoever has blocked it.
fn tidy_address(address: String) -> String {
    let Some((local, domain)) = address.rsplit_once('@') else { return address };
    let plain = !domain.starts_with('.') && !domain.ends_with('.') && domain.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'));
    match domain_name(domain) {
        Some(d) if !plain => format!("{}@{d}", local.trim()),
        _ => address,
    }
}

/// The name of a domain in the DNS, or an IP address in brackets. `None` if
/// there can't be a domain with this name.
pub fn domain_name(text: &str) -> Option<String> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    if let Some(ip) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        let ip = ip.to_ascii_lowercase();
        if ip.parse::<Ipv4Addr>().is_ok() || ip.strip_prefix("ipv6:").unwrap_or(&ip).parse::<Ipv6Addr>().is_ok() {
            return Some(format!("[{ip}]"));
        }
    }
    let name = text.trim_matches(|c: char| !c.is_alphanumeric() && !c.is_control());
    let name = idna::domain_to_ascii(name).ok()?;
    let fits = |l: &str| (1..=63).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    (name.len() <= 253 && name.split('.').all(fits)).then(|| name.to_ascii_lowercase())
}

fn text_list(v: &HeaderValue<'_>) -> Vec<String> {
    match v {
        HeaderValue::Text(t) => vec![t.to_string()],
        HeaderValue::TextList(l) => l.iter().map(|s| s.to_string()).collect(),
        _ => vec![],
    }
}

/// Parse a message. Every reader of mail goes through here, never to the
/// library itself: see [`mimeparts`](crate::mimeparts) for what a message
/// from anyone could ask of it.
pub(crate) fn parse(raw: &[u8]) -> Option<Message<'_>> {
    crate::mimeparts::take_apart(raw).map(|p| p.message)
}

/// RFC 5321, 6.3: a message that came through this many servers goes round
/// in a circle.
const MAX_HOPS: usize = 100;

/// Why a message isn't taken, as an SMTP reply: reading it asks for more
/// than any real one does, or it is passed on between servers that forward
/// it to each other, for ever.
pub fn refusal(raw: &[u8]) -> Option<&'static str> {
    let parts = crate::mimeparts::take_apart(raw)?;
    if !parts.whole {
        return Some("554 5.6.0 Message has too many parts or header lines");
    }
    let hops = parts.message.header_values(mail_parser::HeaderName::Received).count();
    (hops > MAX_HOPS).then_some("554 5.4.6 Too many hops")
}

pub fn parse_meta(raw: &[u8]) -> MailMeta {
    let Some(msg) = parse(raw) else {
        return MailMeta { message_class: "IPM.Note".into(), ..Default::default() };
    };
    let importance = match msg
        .header_raw("Importance")
        .or_else(|| msg.header_raw("X-Priority"))
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some(v) if v.starts_with("high") || v.starts_with('1') || v.starts_with('2') => Importance::High,
        Some(v) if v.starts_with("low") || v.starts_with('4') || v.starts_with('5') => Importance::Low,
        _ => Importance::Normal,
    };
    let calendar = msg
        .parts
        .iter()
        .find(|p| p.is_content_type("text", "calendar"))
        .and_then(|p| match &p.body {
            PartType::Text(t) => Some(t.to_string()),
            PartType::Binary(b) | PartType::InlineBinary(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        });
    let message_class = match &calendar {
        Some(ics) => {
            let method = ics
                .lines()
                .find_map(|l| l.strip_prefix("METHOD:"))
                .map(|m| m.trim().to_ascii_uppercase())
                .unwrap_or_default();
            match method.as_str() {
                "REQUEST" => "IPM.Schedule.Meeting.Request".to_string(),
                "CANCEL" => "IPM.Schedule.Meeting.Canceled".to_string(),
                "REPLY" => {
                    let partstat = ics.lines().find_map(|l| l.split(";PARTSTAT=").nth(1)).map(|s| s.split([';', ':']).next().unwrap_or("").to_ascii_uppercase());
                    match partstat.as_deref() {
                        Some("ACCEPTED") => "IPM.Schedule.Meeting.Resp.Pos".into(),
                        Some("DECLINED") => "IPM.Schedule.Meeting.Resp.Neg".into(),
                        _ => "IPM.Schedule.Meeting.Resp.Tent".into(),
                    }
                }
                // A proposal for another time (Outlook files it as a tentative answer).
                "COUNTER" => "IPM.Schedule.Meeting.Resp.Tent".into(),
                // The organizer turned a proposal down.
                "DECLINECOUNTER" => "IPM.Schedule.Meeting.Notification.DeclineCounter".into(),
                _ => "IPM.Note".into(),
            }
        }
        None if msg.is_content_type("multipart", "signed") => "IPM.Note.SMIME.MultipartSigned".into(),
        None if msg.content_type().is_some_and(|c| c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("pkcs7-mime"))) => "IPM.Note.SMIME".into(),
        None => "IPM.Note".into(),
    };
    let preview = preview_of(&msg);
    // S/MIME signatures and encrypted bodies aren't attachments to the reader.
    let smime = |a: &mail_parser::MessagePart| {
        ["pkcs7-signature", "x-pkcs7-signature", "pkcs7-mime", "x-pkcs7-mime"].iter().any(|t| a.is_content_type("application", t))
    };
    let has_attachments = msg.attachments().any(|a| !a.is_content_type("text", "calendar") && !is_inline_image(a) && !smime(a));
    MailMeta {
        subject: one_line(msg.subject().unwrap_or_default()),
        from: persons(msg.from()).into_iter().next(),
        to: persons(msg.to()),
        cc: persons(msg.cc()),
        bcc: persons(msg.bcc()),
        reply_to: persons(msg.reply_to()),
        date: msg.date().map(|d| d.to_timestamp()),
        message_id: msg.message_id().map(|m| format!("<{}>", no_controls(m).trim_matches(['<', '>']))),
        in_reply_to: text_list(msg.in_reply_to()).into_iter().next().map(|m| format!("<{}>", no_controls(&m).trim_matches(['<', '>']))),
        references: {
            let refs: Vec<String> = text_list(msg.references()).into_iter().map(|m| format!("<{}>", no_controls(&m).trim_matches(['<', '>']))).collect();
            if refs.is_empty() { None } else { Some(refs.join(" ")) }
        },
        importance,
        preview,
        search_text: search_text_of(&msg),
        has_attachments,
        message_class,
        calendar,
    }
}

fn is_inline_image(p: &mail_parser::MessagePart<'_>) -> bool {
    p.content_id().is_some() && p.content_disposition().is_none_or(|d| d.ctype().eq_ignore_ascii_case("inline")) && p.content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("image"))
}


fn preview_of(msg: &mail_parser::Message<'_>) -> String {
    collapsed(&shown_text(msg), 255)
}

/// The plain text body, or what the HTML one says.
fn shown_text<'a>(msg: &'a mail_parser::Message<'_>) -> Cow<'a, str> {
    msg.body_text(0).or_else(|| msg.body_html(0).map(|h| html_to_text(&h).into())).unwrap_or_default()
}

/// The first `most` characters of a text with single spaces.
fn collapsed(text: &str, most: usize) -> String {
    let mut out = String::new();
    let mut left = most;
    for word in text.split_whitespace() {
        for c in (!out.is_empty()).then_some(' ').into_iter().chain(word.chars()) {
            if left == 0 {
                return out;
            }
            out.push(c);
            left -= 1;
        }
    }
    out
}

/// Full searchable text of a message: the plaintext body (or HTML converted to
/// text) plus attachment filenames, capped so one huge message can't bloat the
/// index. Used for server-side search across all protocols.
fn search_text_of(msg: &mail_parser::Message<'_>) -> String {
    let mut text = shown_text(msg).into_owned();
    for a in msg.attachments() {
        if let Some(name) = a.attachment_name() {
            text.push(' ');
            text.push_str(name);
        }
    }
    collapsed(&text, 64 * 1024)
}

/// The authors a message names: every address of every From line. There
/// should be one; with several, each reader program shows another one.
pub fn authors(raw: &[u8]) -> Vec<Person> {
    let Some(msg) = parse(raw) else { return vec![] };
    msg.header_values(mail_parser::HeaderName::From).flat_map(|v| persons(v.as_address())).collect()
}

/// What people are shown for authors without an address.
pub fn author_names(raw: &[u8]) -> Vec<String> {
    let Some(msg) = parse(raw) else { return vec![] };
    let all = msg.header_values(mail_parser::HeaderName::From).filter_map(|v| v.as_address()).flat_map(|a| a.iter());
    all.filter(|a| a.address().is_none_or(|a| !a.contains('@'))).filter_map(|a| a.name()).map(one_line).collect()
}

/// The unfolded lines that some program could take for From.
pub fn from_lines(raw: &[u8]) -> Vec<String> {
    let lines = fields(raw).into_iter().filter_map(|f| {
        let field = String::from_utf8_lossy(&raw[f]);
        field.split_once(':').filter(|(name, _)| is_name(name, "From")).map(|(_, value)| value.replace(['\r', '\n'], ""))
    });
    lines.collect()
}

/// Whether some program takes the name in front of a colon for this one:
/// `From :` is the same header (RFC 5322, 4.5), and some leave out characters
/// that no name can have.
fn is_name(written: &str, name: &str) -> bool {
    written.bytes().filter(u8::is_ascii_graphic).map(|b| b.to_ascii_lowercase()).eq(name.bytes().map(|b| b.to_ascii_lowercase()))
}

/// The Sender header (who sent the message on behalf of From), if any.
pub fn sender(raw: &[u8]) -> Option<Person> {
    let msg = parse(raw)?;
    persons(msg.sender()).into_iter().next()
}

/// Bodies of a message: (plain text, HTML).
pub fn bodies(raw: &[u8]) -> (Option<String>, Option<String>) {
    let Some(msg) = parse(raw) else {
        return (Some(String::from_utf8_lossy(raw).into_owned()), None);
    };
    // Several inline body parts (e.g. a disclaimer added after the message)
    // are shown one after the other, as mail programs do.
    let html_parts: Vec<String> = msg
        .html_bodies()
        .filter_map(|p| match &p.body {
            PartType::Html(h) => Some(h.to_string()),
            PartType::Text(t) => Some(format!("<div style=\"white-space:pre-wrap\">{}</div>", t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))),
            _ => None,
        })
        .collect();
    let has_html = msg.html_bodies().any(|p| matches!(p.body, PartType::Html(_)));
    let html = (has_html && !html_parts.is_empty()).then(|| html_parts.join("<hr>"));
    let text_parts: Vec<String> = msg
        .text_bodies()
        .filter_map(|p| match &p.body {
            PartType::Text(t) => Some(t.to_string()),
            PartType::Html(h) => Some(html_to_text(h)),
            _ => None,
        })
        .collect();
    let text = (!text_parts.is_empty()).then(|| text_parts.join("\n\n"));
    let text = text.or_else(|| html.as_deref().map(html_to_text));
    (text, html)
}

#[derive(Debug, Clone)]
pub struct AttachmentInfo {
    /// Index among the attachments of the message (stable for a given MIME).
    pub index: usize,
    pub name: String,
    pub content_type: String,
    pub size: usize,
    pub content_id: Option<String>,
    pub inline: bool,
}

/// The attachments of a message with their content, one after the other
/// until `f` has seen enough (`false`). Whoever needs several of them takes
/// this: a message can hold a hundred thousand, and `attachment_data` reads
/// all of it for each.
pub fn each_attachment(raw: &[u8], mut f: impl FnMut(AttachmentInfo, &[u8]) -> bool) {
    let Some(msg) = parse(raw) else { return };
    for (index, p) in msg.attachments().enumerate().filter(|(_, p)| !p.is_content_type("text", "calendar")) {
        let content_type = p
            .content_type()
            .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
            .unwrap_or_else(|| "application/octet-stream".into());
        let info = AttachmentInfo {
            index,
            name: p.attachment_name().map(str::to_string).unwrap_or_else(|| format!("attachment-{}", index + 1)),
            content_type,
            size: p.contents().len(),
            content_id: p.content_id().map(|c| c.trim_matches(['<', '>']).to_string()),
            inline: is_inline_image(p),
        };
        if !f(info, p.contents()) {
            return;
        }
    }
}

pub fn attachments(raw: &[u8]) -> Vec<AttachmentInfo> {
    let mut out = Vec::new();
    each_attachment(raw, |info, _| {
        out.push(info);
        true
    });
    out
}

pub fn attachment_data(raw: &[u8], index: usize) -> Option<(AttachmentInfo, Vec<u8>)> {
    let mut found = None;
    each_attachment(raw, |info, data| {
        if info.index == index {
            found = Some((info, data.to_vec()));
        }
        found.is_none()
    });
    found
}

/// Very small HTML → text conversion for previews and plain-text bodies.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let mut tag = String::new();
    let mut skip_depth = 0usize;
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let t = tag.trim().to_ascii_lowercase();
                let name: String = t.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                let closing = t.starts_with('/');
                if name == "style" || name == "script" || name == "head" {
                    if closing {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else if !t.ends_with('/') {
                        skip_depth += 1;
                    }
                }
                if matches!(name.as_str(), "br" | "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "table") && !out.ends_with('\n') {
                    out.push('\n');
                }
                tag.clear();
            } else {
                tag.push(c);
            }
            continue;
        }
        if c == '<' {
            in_tag = true;
            continue;
        }
        if skip_depth > 0 {
            continue;
        }
        if c == '&' {
            let mut entity = String::new();
            while let Some(&n) = chars.peek() {
                if n == ';' || entity.len() > 8 {
                    break;
                }
                entity.push(n);
                chars.next();
            }
            if chars.peek() == Some(&';') {
                chars.next();
            }
            let decoded: String = match entity.as_str() {
                "amp" => "&".into(),
                "lt" => "<".into(),
                "gt" => ">".into(),
                "quot" => "\"".into(),
                "apos" | "#39" => "'".into(),
                "nbsp" | "#160" => " ".into(),
                _ => entity
                    .strip_prefix('#')
                    .and_then(|num| num.strip_prefix('x').map_or_else(|| num.parse().ok(), |h| u32::from_str_radix(h, 16).ok()))
                    .and_then(char::from_u32)
                    .map(String::from)
                    .unwrap_or_default(),
            };
            out.push_str(&decoded);
            continue;
        }
        out.push(c);
    }
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    let mut s = lines.join("\n");
    while s.contains("\n\n\n") {
        s = s.replace("\n\n\n", "\n\n");
    }
    s.trim().to_string()
}

pub fn text_to_html(text: &str) -> String {
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!("<html><body><div style=\"font-family:sans-serif\">{}</div></body></html>", escaped.replace('\n', "<br>\n"))
}

// ----------------------------------------------------------------- writing

/// RFC 2047 encoding of a header value when it is not plain ASCII.
pub fn encode_word(s: &str) -> String {
    // Encode when non-ASCII or when any control character is present, so a
    // crafted value can never introduce CR/LF (header injection) into a header.
    if s.is_ascii() && !s.chars().any(|c| c.is_control()) {
        return s.to_string();
    }
    format!("=?UTF-8?B?{}?=", B64.encode(s.as_bytes()))
}

/// Remove CR and LF from a header value to prevent header injection. Used for
/// values (addresses, message-ids, custom headers) that are not RFC 2047 words.
pub fn strip_crlf(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

pub fn format_person(p: &Person) -> String {
    // The address itself never carries CR/LF; a display name with control or
    // non-ASCII characters is emitted as an RFC 2047 encoded-word.
    let email = strip_crlf(&p.email);
    if p.name.is_empty() {
        format!("<{email}>")
    } else if !p.name.is_ascii() || p.name.chars().any(|c| c.is_control()) {
        format!("{} <{email}>", encode_word(&p.name))
    } else if !p.name.contains(['"', ',', ';', '<', '>', '@', '(', ')']) {
        format!("{} <{email}>", p.name)
    } else {
        format!("\"{}\" <{email}>", p.name.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

pub fn format_list(list: &[Person]) -> String {
    list.iter().map(format_person).collect::<Vec<_>>().join(", ")
}

pub fn new_message_id(hostname: &str) -> String {
    format!("<{}@{}>", uuid::Uuid::new_v4().simple(), hostname)
}

pub fn rfc2822_now() -> String {
    Utc::now().to_rfc2822()
}

pub(crate) fn wrap_base64(data: &[u8]) -> String {
    let enc = B64.encode(data);
    let mut out = String::with_capacity(enc.len() + enc.len() / 76 * 2);
    for chunk in enc.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        out.push_str("\r\n");
    }
    out
}

/// A message built by the server (meeting invitations, replies, bounces, …).
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    pub from: Person,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
    /// (method, iCalendar body)
    pub calendar: Option<(String, String)>,
    /// (content type, raw bytes) attached as a whole message/file.
    pub attachment: Option<(String, String, Vec<u8>)>,
    pub headers: Vec<(String, String)>,
    pub in_reply_to: Option<String>,
    pub multipart_report: Option<String>,
    /// Further attachments.
    pub files: Vec<File>,
}

#[derive(Debug, Clone, Default)]
pub struct File {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
    pub content_id: Option<String>,
    pub inline: bool,
}

/// A file name for a `name=`/`filename=` quoted-string: an ASCII name with
/// `\` and `"` escaped, otherwise an RFC 2047 encoded-word (whose characters
/// are safe inside quotes). So no bare `"` (parameter break) and no CR/LF
/// (header injection) can slip through a name chosen elsewhere, e.g. the name
/// of a shared file that is attached or forwarded.
fn header_filename(name: &str) -> String {
    if name.is_ascii() && !name.chars().any(|c| c.is_control()) {
        name.replace('\\', "\\\\").replace('"', "\\\"")
    } else {
        encode_word(name)
    }
}

/// A media type safe to place in a header value: control characters (CR/LF)
/// and quotes removed, never empty.
fn header_content_type(ct: &str) -> String {
    let ct: String = ct.chars().filter(|c| !c.is_control() && *c != '"').collect();
    if ct.trim().is_empty() { "application/octet-stream".to_string() } else { ct }
}

impl File {
    /// The file as a part of a message. Every place that puts files into one
    /// comes through here: name, type and id may stem from someone else.
    fn part(&self) -> String {
        let id = |c: &String| c.chars().filter(|c| !c.is_control() && !matches!(c, '<' | '>')).collect::<String>();
        let cid = self.content_id.as_ref().map(|c| format!("Content-ID: <{}>\r\n", id(c))).unwrap_or_default();
        format!(
            "Content-Type: {}; name=\"{}\"\r\nContent-Disposition: {}; filename=\"{}\"\r\n{cid}Content-Transfer-Encoding: base64\r\n\r\n{}",
            header_content_type(&self.content_type),
            header_filename(&self.name),
            if self.inline { "inline" } else { "attachment" },
            header_filename(&self.name),
            wrap_base64(&self.data)
        )
    }
}

impl Outgoing {
    pub fn build(&self, hostname: &str) -> Vec<u8> {
        let mut h = String::new();
        h.push_str(&format!("From: {}\r\n", format_person(&self.from)));
        if !self.to.is_empty() {
            h.push_str(&format!("To: {}\r\n", format_list(&self.to)));
        }
        if !self.cc.is_empty() {
            h.push_str(&format!("Cc: {}\r\n", format_list(&self.cc)));
        }
        h.push_str(&format!("Subject: {}\r\n", encode_word(&self.subject)));
        h.push_str(&format!("Date: {}\r\n", rfc2822_now()));
        h.push_str(&format!("Message-ID: {}\r\n", new_message_id(hostname)));
        if let Some(r) = &self.in_reply_to {
            let r = strip_crlf(r);
            h.push_str(&format!("In-Reply-To: {r}\r\nReferences: {r}\r\n"));
        }
        for (k, v) in &self.headers {
            // Defence in depth: never let a header name or value break the line.
            h.push_str(&format!("{}: {}\r\n", strip_crlf(k), strip_crlf(v)));
        }
        h.push_str("MIME-Version: 1.0\r\n");

        let text_part = format!("Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}", wrap_base64(self.text.as_bytes()));
        let mut alternatives = vec![text_part];
        if let Some(html) = &self.html {
            alternatives.push(format!("Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}", wrap_base64(html.as_bytes())));
        }
        if let Some((method, ics)) = &self.calendar {
            alternatives.push(format!(
                "Content-Type: text/calendar; charset=utf-8; method={method}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
                wrap_base64(ics.as_bytes())
            ));
        }
        let body = if alternatives.len() == 1 {
            alternatives.remove(0)
        } else {
            let b = format!("alt-{}", uuid::Uuid::new_v4().simple());
            let mut s = format!("Content-Type: multipart/alternative; boundary=\"{b}\"\r\n\r\n");
            for part in &alternatives {
                s.push_str(&format!("--{b}\r\n{part}"));
            }
            s.push_str(&format!("--{b}--\r\n"));
            s
        };
        let mut extra: Vec<String> = Vec::new();
        if let Some((ctype, name, data)) = &self.attachment {
            extra.push(if ctype.starts_with("message/") || ctype.starts_with("text/rfc822") {
                format!("Content-Type: {ctype}\r\nContent-Disposition: inline\r\n\r\n{}\r\n", String::from_utf8_lossy(data))
            } else {
                File { name: name.clone(), content_type: ctype.clone(), data: data.clone(), content_id: None, inline: false }.part()
            });
        }
        extra.extend(self.files.iter().map(File::part));
        let body = if extra.is_empty() {
            body
        } else {
            let b = format!("mix-{}", uuid::Uuid::new_v4().simple());
            let outer = match &self.multipart_report {
                Some(r) => format!("multipart/report; report-type={r}"),
                None => "multipart/mixed".to_string(),
            };
            let mut s = format!("Content-Type: {outer}; boundary=\"{b}\"\r\n\r\n--{b}\r\n{body}");
            for p in extra {
                s.push_str(&format!("--{b}\r\n{p}"));
            }
            s.push_str(&format!("--{b}--\r\n"));
            s
        };
        let mut out = h.into_bytes();
        out.extend_from_slice(body.as_bytes());
        out
    }
}

/// Attachments of a message as files (to rebuild it).
pub fn files_of(raw: &[u8]) -> Vec<File> {
    let mut out = Vec::new();
    each_attachment(raw, |info, data| {
        out.push(File { name: info.name, content_type: info.content_type, data: data.to_vec(), content_id: info.content_id, inline: info.inline });
        true
    });
    out
}

/// The same message with a different set of attachments.
pub fn with_files(raw: &[u8], files: Vec<File>, hostname: &str) -> Vec<u8> {
    let meta = parse_meta(raw);
    let (text, html) = bodies(raw);
    let mut headers = Vec::new();
    if !meta.bcc.is_empty() {
        headers.push(("Bcc".to_string(), format_list(&meta.bcc)));
    }
    Outgoing {
        from: meta.from.unwrap_or_default(),
        to: meta.to,
        cc: meta.cc,
        subject: meta.subject,
        text: text.unwrap_or_default(),
        html,
        headers,
        files,
        in_reply_to: meta.in_reply_to,
        ..Default::default()
    }
    .build(hostname)
}

/// Remove the Bcc header from a message before it leaves the server.
pub fn strip_bcc(raw: &[u8]) -> Vec<u8> {
    without_fields(raw, |name, _| name.eq_ignore_ascii_case("bcc") || name.eq_ignore_ascii_case("resent-bcc")).into_owned()
}

/// Offset just past the first empty line, which ends the header (or the end).
/// Mail that was imported may mix both kinds of line ends, and what one
/// program takes for the text must not be the header for another.
pub fn find_header_end(raw: &[u8]) -> usize {
    let mut end = 0;
    for line in raw.split_inclusive(|b| *b == b'\n') {
        end += line.len();
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    end
}

/// Whether the header section contains `name`.
pub fn has_header(raw: &[u8], name: &str) -> bool {
    let head = String::from_utf8_lossy(&raw[..find_header_end(raw)]);
    let prefix = format!("{}:", name.to_ascii_lowercase());
    head.lines().any(|l| l.to_ascii_lowercase().starts_with(&prefix))
}

/// Remove every occurrence of a header (with its folded lines).
pub fn remove_header(raw: &[u8], name: &str) -> Vec<u8> {
    let end = find_header_end(raw);
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut out = String::with_capacity(head.len());
    let mut skipping = false;
    for line in head.split_inclusive('\n') {
        if skipping && (line.starts_with(' ') || line.starts_with('\t')) {
            continue;
        }
        skipping = line.split_once(':').is_some_and(|(n, _)| is_name(n, name));
        if !skipping {
            out.push_str(line);
        }
    }
    let mut v = out.into_bytes();
    v.extend_from_slice(&raw[end..]);
    v
}

/// Prepend header lines to a message.
pub fn prepend_headers(raw: &[u8], headers: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 256);
    for (k, v) in headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(raw);
    out
}

/// Fill in Date and Message-ID when a client left them out.
pub fn complete_headers(raw: &[u8], hostname: &str) -> Vec<u8> {
    let mut add = Vec::new();
    if !has_header(raw, "Date") {
        add.push(("Date".to_string(), rfc2822_now()));
    }
    if !has_header(raw, "Message-ID") {
        add.push(("Message-ID".to_string(), new_message_id(hostname)));
    }
    if !has_header(raw, "MIME-Version") {
        add.push(("MIME-Version".to_string(), "1.0".to_string()));
    }
    if add.is_empty() { raw.to_vec() } else { prepend_headers(raw, &add) }
}

/// Normalise line endings to CRLF (SMTP requires it, some clients send LF).
pub fn crlf(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 40);
    let mut prev = 0u8;
    for &b in raw {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
}

/// The message with whole line ends only, the way the next server gets it.
/// A lone carriage return is text to some programs and a line end to others,
/// and sending has to make it one (`smtp::outbound`): a header line or a file
/// behind it would be there for some and not for others. In the header it
/// becomes a space, in the text a line end, as a lone line feed does
/// anywhere. Checks have to read this, or they judge another message than
/// the one people get.
pub fn settle_lines(raw: &[u8]) -> Cow<'_, [u8]> {
    let whole = raw.iter().enumerate().all(|(i, b)| match b {
        b'\r' => raw.get(i + 1) == Some(&b'\n'),
        b'\n' => i > 0 && raw[i - 1] == b'\r',
        _ => true,
    });
    if whole {
        return Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 40);
    // An empty line ends the header.
    let (mut header, mut empty) = (true, false);
    let mut i = 0;
    while i < raw.len() {
        let returns = raw[i..].iter().take_while(|b| **b == b'\r').count();
        i += returns;
        if raw.get(i) == Some(&b'\n') {
            // Some programs write several carriage returns before the line
            // feed: that is one line end.
            i += 1;
            out.extend_from_slice(b"\r\n");
            header &= !empty;
            empty = true;
        } else if returns > 0 {
            for _ in 0..returns {
                out.extend_from_slice(if header { b" " } else { b"\r\n" });
            }
            empty = false;
        } else {
            out.push(raw[i]);
            i += 1;
            empty = false;
        }
    }
    Cow::Owned(out)
}

/// Where each header field lies.
fn fields(raw: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut fields: Vec<std::ops::Range<usize>> = Vec::new();
    let mut at = 0;
    for line in raw[..find_header_end(raw)].split_inclusive(|b| *b == b'\n') {
        match fields.last_mut() {
            Some(f) if line.starts_with(b" ") || line.starts_with(b"\t") => f.end += line.len(),
            _ => fields.push(at..at + line.len()),
        }
        at += line.len();
    }
    fields
}

/// Where each header field lies, and whether `test` picks it, asked with its
/// name and unfolded value.
fn picked_fields(raw: &[u8], test: impl Fn(&str, &str) -> bool) -> Vec<(std::ops::Range<usize>, bool)> {
    let picked = |f: &std::ops::Range<usize>| {
        let field = String::from_utf8_lossy(&raw[f.clone()]);
        field.split_once(':').is_some_and(|(n, v)| test(n.trim(), &v.split_whitespace().collect::<Vec<_>>().join(" ")))
    };
    fields(raw).into_iter().map(|f| (f.clone(), picked(&f))).collect()
}

/// Whether the message has a header field `test` picks.
pub fn has_field(raw: &[u8], test: impl Fn(&str, &str) -> bool) -> bool {
    picked_fields(raw, test).iter().any(|(_, picked)| *picked)
}

/// The message without the header fields `drop` picks. What stays keeps its
/// bytes: a header may hold text in another charset.
pub fn without_fields(raw: &[u8], drop: impl Fn(&str, &str) -> bool) -> Cow<'_, [u8]> {
    let end = find_header_end(raw);
    let mut fields = picked_fields(raw, drop);
    let all = fields.len();
    fields.retain(|(_, picked)| !picked);
    if fields.len() == all {
        return Cow::Borrowed(raw);
    }
    let mut out: Vec<u8> = fields.into_iter().flat_map(|(f, _)| &raw[f]).copied().collect();
    out.extend_from_slice(&raw[end..]);
    Cow::Owned(out)
}

/// All recipient addresses (To, Cc, Bcc) of a message.
pub fn recipients(raw: &[u8]) -> Vec<String> {
    let meta = parse_meta(raw);
    let mut seen = std::collections::HashSet::new();
    let all = meta.to.iter().chain(&meta.cc).chain(&meta.bcc).map(|p| p.email.to_ascii_lowercase());
    all.filter(|e| e.contains('@') && seen.insert(e.clone())).collect()
}

/// Wrap the original message for a reply/forward created by the server
/// (ActiveSync SmartReply/SmartForward without ReplaceMime): the client's
/// new message plus the original as attachment (forward) or quoted text (reply).
pub fn combine_with_original(new_raw: &[u8], original: &[u8], forward: bool) -> Vec<u8> {
    let header_end = find_header_end(new_raw);
    let head = &new_raw[..header_end];
    // Keep only the top-level headers that are not about content.
    let head_str = String::from_utf8_lossy(head);
    let mut kept = String::new();
    let mut skipping = false;
    for line in head_str.split_inclusive('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            let l = line.to_ascii_lowercase();
            skipping = l.starts_with("content-type:") || l.starts_with("content-transfer-encoding:") || l.starts_with("mime-version:");
        }
        if !skipping {
            kept.push_str(line);
        }
    }
    let (new_text, new_html) = bodies(new_raw);
    let (orig_text, orig_html) = bodies(original);
    let orig_meta = parse_meta(original);
    let header_block = format!(
        "From: {}\nSent: {}\nTo: {}\nSubject: {}",
        orig_meta.from.as_ref().map(format_person).unwrap_or_default(),
        orig_meta.date.and_then(|d| chrono::DateTime::from_timestamp(d, 0)).map(|d| d.to_rfc2822()).unwrap_or_default(),
        format_list(&orig_meta.to),
        orig_meta.subject
    );
    let text = format!("{}\n\n-----Original Message-----\n{}\n\n{}", new_text.unwrap_or_default(), header_block, orig_text.unwrap_or_default());
    let html = format!(
        "{}<hr><div>{}</div><br>{}",
        new_html.unwrap_or_else(|| text_to_html(&text_before_original(&text))),
        header_block.replace('&', "&amp;").replace('<', "&lt;").replace('\n', "<br>"),
        orig_html.unwrap_or_else(|| text_to_html(&orig_text_of(original)))
    );
    let b = format!("alt-{}", uuid::Uuid::new_v4().simple());
    let alt = format!(
        "Content-Type: multipart/alternative; boundary=\"{b}\"\r\n\r\n--{b}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}--{b}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}--{b}--\r\n",
        wrap_base64(text.as_bytes()),
        wrap_base64(html.as_bytes())
    );
    // Attachments of the client's own message and, for forwards, of the original.
    let mut parts = vec![alt];
    for source in if forward { vec![new_raw, original] } else { vec![new_raw] } {
        parts.extend(files_of(source).iter().map(File::part));
    }
    let body = if parts.len() == 1 {
        parts.remove(0)
    } else {
        let m = format!("mix-{}", uuid::Uuid::new_v4().simple());
        let mut s = format!("Content-Type: multipart/mixed; boundary=\"{m}\"\r\n\r\n");
        for p in &parts {
            s.push_str(&format!("--{m}\r\n{p}"));
        }
        s.push_str(&format!("--{m}--\r\n"));
        s
    };
    let mut out = kept.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes();
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    out.extend_from_slice(body.as_bytes());
    out
}

fn text_before_original(text: &str) -> String {
    text.split("\n\n-----Original Message-----").next().unwrap_or_default().to_string()
}

fn orig_text_of(raw: &[u8]) -> String {
    bodies(raw).0.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_tidied() {
        for odd in ["<eva@example.com>", "<eva@ example.com>", "<eva@\r\n example.com>", "eva@ example.com", "<eva@example.com.>", "eva@example.com.", "<eva@.example.com>", "<eva@example.com >", "<eva@\"example.com\">", "Eva <eva@example.com..>"] {
            let raw = format!("From: {odd}\r\nTo: {odd}\r\n\r\nx");
            let meta = parse_meta(raw.as_bytes());
            assert_eq!((meta.from.unwrap().email.as_str(), meta.to[0].email.as_str()), ("eva@example.com", "eva@example.com"), "{odd:?}");
        }
        // What isn't odd stays as it is written, and so does what is no domain.
        for as_is in ["Eva@Example.COM", "eva@m\u{fc}ller.example", "eva@[192.0.2.1]", "eva@localhost", "eva@a..b", "eva@a b.example"] {
            let raw = format!("From: <{as_is}>\r\n\r\nx");
            assert_eq!(parse_meta(raw.as_bytes()).from.unwrap().email, as_is);
        }
    }

    #[test]
    fn display_name_cannot_inject_headers() {
        // A CRLF in a display name must be encoded, not emitted raw.
        let evil = Person { name: "Foo\r\nBcc: victim@evil.test".into(), email: "a@b.com".into() };
        let line = format_person(&evil);
        assert!(!line.contains('\n'), "{line}");
        assert!(!line.contains("Bcc:"), "{line}");
        // A CRLF smuggled into the address is stripped.
        let evil2 = Person { name: String::new(), email: "a@b.com\r\nBcc: x@y".into() };
        assert_eq!(format_person(&evil2), "<a@b.comBcc: x@y>");
    }

    #[test]
    fn build_strips_crlf_from_custom_headers() {
        let out = Outgoing {
            from: Person { name: "Me".into(), email: "me@x.com".into() },
            to: vec![Person { name: String::new(), email: "you@x.com".into() }],
            cc: vec![],
            subject: "Hi".into(),
            text: "body".into(),
            html: None,
            calendar: None,
            attachment: None,
            headers: vec![("X-Test".into(), "ok\r\nBcc: evil@x".into())],
            in_reply_to: None,
            multipart_report: None,
            files: vec![],
        };
        let raw = String::from_utf8(out.build("example.com")).unwrap();
        let head = raw.split("\r\n\r\n").next().unwrap();
        assert!(!head.lines().any(|l| l.starts_with("Bcc:")), "{head}");
        assert!(head.contains("X-Test: okBcc: evil@x"));
    }

    const SAMPLE: &[u8] = b"From: Max Becker <max@example.com>\r\nTo: Niklas <niklas@mirranet.de>, anna@mirranet.de\r\nBcc: secret@example.com\r\nSubject: =?UTF-8?B?w5xiZXJzaWNodA==?=\r\nDate: Sun, 22 Nov 2026 18:00:00 +0100\r\nMessage-ID: <abc@example.com>\r\nImportance: high\r\nContent-Type: multipart/mixed; boundary=X\r\n\r\n--X\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hallo &amp; willkommen</p><style>p{}</style>\r\n--X\r\nContent-Type: application/pdf; name=a.pdf\r\nContent-Disposition: attachment; filename=a.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n--X--\r\n";

    #[test]
    fn meta_of_sample() {
        let m = parse_meta(SAMPLE);
        assert_eq!(m.subject, "Übersicht");
        assert_eq!(m.from.unwrap().email, "max@example.com");
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.importance, Importance::High);
        assert!(m.has_attachments);
        assert_eq!(m.preview, "Hallo & willkommen");
        assert_eq!(m.message_id.as_deref(), Some("<abc@example.com>"));
        assert_eq!(recipients(SAMPLE), vec!["niklas@mirranet.de", "anna@mirranet.de", "secret@example.com"]);
        let a = attachments(SAMPLE);
        assert_eq!(a[0].name, "a.pdf");
        assert_eq!(attachment_data(SAMPLE, 0).unwrap().1, b"%PDF");
    }

    #[test]
    fn messages_nested_without_end_are_cut_off() {
        let mut raw = String::from("From: a@example.com\r\nSubject: deep\r\n");
        for _ in 0..100_000 {
            raw.push_str("Content-Type: message/rfc822\r\n\r\n");
        }
        raw.push_str("Content-Type: text/plain\r\n\r\nhi\r\n");
        // Parsing and letting go of it must not overflow the stack.
        let meta = parse_meta(raw.as_bytes());
        assert_eq!(meta.subject, "deep");
        let _ = (bodies(raw.as_bytes()), attachments(raw.as_bytes()), attachment_data(raw.as_bytes(), 0), sender(raw.as_bytes()));
        // An ordinary forwarded message is a file.
        let fwd = b"Subject: fwd\r\nContent-Type: message/rfc822\r\n\r\nSubject: inner\r\n\r\nhi\r\n";
        assert_eq!(attachment_data(fwd, 0).unwrap().1, b"Subject: inner\r\n\r\nhi\r\n");
    }

    /// A mail with another one attached, as most programs send it.
    fn with_attached_mail(inner: &str, eol: &str) -> String {
        format!(
            "From: a@example.com\r\nTo: b@example.com\r\nBcc: hidden@example.com\r\nSubject: outer\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=o\r\n\r\n--o\r\n\r\nfor your eyes only\r\n--o\r\nContent-Type: message/rfc822; name=inner.eml\r\nContent-Disposition: attachment; filename=inner.eml\r\n\r\n{inner}\r\n--o\r\nContent-Type: application/pdf; name=a.pdf\r\nContent-Disposition: attachment; filename=a.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n--o--\r\n"
        )
        .replace("\r\n", eol)
    }

    #[test]
    fn an_attached_message_is_only_itself() {
        let plain = "From: c@example.com\r\nSubject: inner\r\n\r\nHi\r\n";
        let parts = "From: c@example.com\r\nSubject: inner\r\nContent-Type: multipart/mixed; boundary=i\r\n\r\n--i\r\n\r\nHi\r\n--i\r\nContent-Type: image/png\r\n\r\nx\r\n--i--\r\n";
        let nested = format!("Subject: middle\r\nContent-Type: message/rfc822\r\n\r\n{plain}");
        let bare = "Subject: inner\r\n\r\nno line end";
        for inner in [plain, parts, &nested, bare] {
            for eol in ["\r\n", "\n"] {
                let raw = with_attached_mail(inner, eol);
                let inner = inner.replace("\r\n", eol);
                let list = attachments(raw.as_bytes());
                assert_eq!(list.iter().map(|a| (a.name.as_str(), a.size)).collect::<Vec<_>>(), [("inner.eml", inner.len()), ("a.pdf", 4)], "{inner}");
                let (info, data) = attachment_data(raw.as_bytes(), list[0].index).unwrap();
                assert_eq!((info.content_type.as_str(), String::from_utf8(data).unwrap()), ("message/rfc822", inner.clone()));
            }
            // What goes on to others with it holds nothing of the mail around it.
            let raw = with_attached_mail(inner, "\r\n");
            let forward = combine_with_original(b"To: d@example.com\r\nSubject: Fwd\r\n\r\nlook\r\n", raw.as_bytes(), true);
            let files = files_of(&forward);
            assert_eq!(files[0].data, inner.as_bytes());
            assert!(!String::from_utf8_lossy(&files[0].data).contains("hidden@"));
        }
    }

    #[test]
    fn strips_bcc() {
        let s = String::from_utf8(strip_bcc(SAMPLE)).unwrap();
        assert!(!s.contains("secret@"));
        assert!(s.contains("Subject:"));
        // However it is written, and nothing else changes.
        let raw = b"To: a@b.c\r\nBcc : secret@x\r\n\tsecret@y\r\nSubject: caf\xe9 \xc3\xa4\r\nRESENT-BCC:secret@z\r\n\r\nBcc: text\r\n";
        assert_eq!(strip_bcc(raw), b"To: a@b.c\r\nSubject: caf\xe9 \xc3\xa4\r\n\r\nBcc: text\r\n");
        assert_eq!(strip_bcc("\u{e4}cc: a\r\n\r\n".as_bytes()), "\u{e4}cc: a\r\n\r\n".as_bytes());
        // The first empty line ends the header, however its lines end.
        for (raw, end) in [("A: b\r\n\r\nx\r\n\r\n", 8), ("A: b\n\nx\r\n\r\n", 6), ("A: b\n\r\nx\n\n", 7), ("A: b\r\n\nx\n\n", 7), ("\r\nx\r\n\r\n", 2), ("\nx", 1), ("A: b\r\n", 6), ("A: b", 4), ("", 0)] {
            assert_eq!(find_header_end(raw.as_bytes()), end, "{raw:?}");
        }
        assert_eq!(strip_bcc(b"To: a\nBcc: b\r\n\r\nBcc: text\n\r\n\r\n"), b"To: a\n\r\nBcc: text\n\r\n\r\n");
    }

    #[test]
    fn builds_messages() {
        let o = Outgoing {
            from: Person::new("Niklas Linz", "niklas@mirranet.de"),
            to: vec![Person::new("", "max@example.com")],
            subject: "Einladung: Jour fixe".into(),
            text: "Hallo".into(),
            calendar: Some(("REQUEST".into(), "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n".into())),
            ..Default::default()
        };
        let raw = o.build("mail.mirranet.de");
        let m = parse_meta(&raw);
        assert_eq!(m.subject, "Einladung: Jour fixe");
        assert_eq!(m.message_class, "IPM.Schedule.Meeting.Request");
        assert!(m.calendar.unwrap().contains("METHOD:REQUEST"));
    }

    #[test]
    fn html_conversion() {
        assert_eq!(html_to_text("<html><head><title>x</title></head><body>A<br>B&nbsp;&#x41;</body></html>"), "A\nB A");
    }

    #[test]
    fn attachment_name_cannot_break_the_header() {
        // A name chosen elsewhere (a shared file, a forwarded part) must not
        // break out of the quoted filename or add a header line.
        let o = Outgoing {
            from: Person::new("", "me@example.com"),
            to: vec![Person::new("", "you@example.com")],
            subject: "x".into(),
            files: vec![File {
                name: "evil\".exe\r\nX-Injected: 1".into(),
                content_type: "application/x\"\r\nX-Evil: 1".into(),
                data: b"hi".to_vec(),
                content_id: None,
                inline: false,
            }],
            ..Default::default()
        };
        let raw = String::from_utf8(o.build("mail.example.com")).unwrap();
        // No CR/LF from the name or type started a new header line.
        assert!(!raw.contains("\r\nX-Injected") && !raw.contains("\r\nX-Evil"), "header injection:\n{raw}");
        // The CR/LF name became an encoded-word inside the quotes.
        assert!(raw.contains("filename=\"=?UTF-8?B?"));
        // A plain ASCII quote in a name is escaped, not left bare.
        assert_eq!(super::header_filename("a\"b.txt"), "a\\\"b.txt");
        // The media type keeps no quote and no line break.
        assert!(!super::header_content_type("application/x\"\r\ny").contains(['"', '\r', '\n']));
    }

    #[test]
    fn lines_are_settled() {
        let settled = |s: &str| String::from_utf8(settle_lines(s.as_bytes()).into_owned()).unwrap();
        let fine = "A: 1\r\n b\r\n\r\nText\r\n.\r\n";
        assert!(matches!(settle_lines(fine.as_bytes()), Cow::Borrowed(b) if b == fine.as_bytes()));
        // Lone line feeds end a line, a lone carriage return only in the text.
        assert_eq!(settled("A: 1\nB: 2\rC: 3\n\nx\ry\nz"), "A: 1\r\nB: 2 C: 3\r\n\r\nx\r\ny\r\nz");
        assert_eq!(settled("A: 1\r\rhidden\r\nB: 2\r\n\r\nx"), "A: 1  hidden\r\nB: 2\r\n\r\nx");
        // Several before a line feed are one line end, also around the header.
        assert_eq!(settled("A: 1\r\r\nB: 2\r\r\n\r\r\nx\r\r\ny"), "A: 1\r\nB: 2\r\n\r\nx\r\ny");
        assert_eq!(settled("A: 1\r"), "A: 1 ");
        assert_eq!(settled(""), "");
        // As sent: nothing is left for the next server to read differently.
        for odd in ["A: 1\r\n\r\n\r\r\rx\r", "\r\n\rA: 1\n\r\n\rB", "\n\n\r"] {
            let s = settled(odd);
            assert!(!s.replace("\r\n", "").contains(['\r', '\n']), "{odd:?} {s:?}");
        }
    }

    /// The same when a phone forwards a mail and the server puts the original's
    /// files into it.
    #[test]
    fn forwarded_attachments_keep_their_header() {
        let new = b"From: me@example.com\r\nTo: you@example.com\r\nSubject: Fwd\r\n\r\nSee below.";
        let original = b"From: x@other.example\r\nSubject: Files\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nHi\r\n--b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"offer.pdf\\\"; filename=\\\"b.exe\"\r\nContent-ID: <a\rX-Two: 2>\r\n\r\nPDF\r\n--b--\r\n";
        let name = "offer.pdf\"; filename=\"b.exe";
        assert_eq!(attachments(original)[0].name, name);
        let out = combine_with_original(new, original, true);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(attachments(&out).iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), [name], "{text}");
        assert!(text.contains("filename=\"offer.pdf\\\"; filename=\\\"b.exe\""), "{text}");
        assert!(!out.windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n'), "{text:?}");
        // And when the server builds the whole message.
        let file = File { name: "a.png".into(), content_type: "image/png".into(), data: b"x".to_vec(), content_id: Some("pic>\r\nX-Two: <2".into()), inline: true };
        let part = file.part();
        assert_eq!(part.lines().take_while(|l| !l.is_empty()).count(), 4, "{part}");
    }
}
