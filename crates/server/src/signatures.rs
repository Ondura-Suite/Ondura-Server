//! Formatted mail signatures, one per sending address (the empty address is
//! the default), and the HTML clean-up applied to them before they are
//! stored.

use std::collections::BTreeMap;

use anyhow::{bail, Result};

use crate::db::params;
use crate::store::{Refused, Store, now};

/// Largest signature accepted (HTML, after cleaning).
pub const MAX_BYTES: usize = 100 * 1024;
/// The same as it is sent: what a word processor copies along goes away.
const MAX_SENT: usize = 20 * MAX_BYTES;
/// Signatures one account can have. (Any plus address is an address of its
/// own.)
const MOST: i64 = 100;

const TOO_LARGE: Refused = Refused("The signature is too large (pictures should be uploaded, not pasted).");

const ALLOWED_TAGS: &[&str] = &[
    "a", "b", "i", "u", "s", "strong", "em", "br", "p", "div", "span", "font", "img", "ul", "ol", "li", "table", "tbody", "thead", "tr", "td", "th",
    "hr", "small", "sub", "sup", "blockquote", "h1", "h2", "h3", "h4",
];
/// Elements dropped together with everything inside them.
const DROP_WITH_CONTENT: &[&str] = &["script", "style", "iframe", "object", "embed", "template", "svg", "math", "noscript", "textarea", "select", "title", "head"];
const VOID_TAGS: &[&str] = &["br", "hr", "img"];

/// Reduce `html` to plain formatting: a fixed set of tags, no event handlers,
/// links only to web, mail and phone addresses, pictures only from this
/// server's picture store, `https:` or inline `data:` images.
pub fn clean_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        push_text(&mut out, &rest[..lt]);
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map(|i| &after[i + 3..]).unwrap_or("");
            continue;
        }
        let Some(end) = tag_end(rest) else {
            out.push_str("&lt;");
            rest = &rest[1..];
            continue;
        };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        let closing = tag.starts_with('/');
        let body = tag.trim_start_matches('/');
        let name_len = body.find(|c: char| c.is_whitespace() || c == '/' || c == '>').unwrap_or(body.len());
        let name = body[..name_len].to_ascii_lowercase();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
            // `<` not starting a tag (e.g. "a < b"): keep it as text.
            out.push_str("&lt;");
            push_text(&mut out, tag);
            out.push_str("&gt;");
            continue;
        }
        if !closing && DROP_WITH_CONTENT.contains(&name.as_str()) {
            // (Looked for in place: a copy for each of thousands would take
            // the square of their number.)
            let end = rest.match_indices("</").map(|(i, _)| &rest[i + 2..]).find(|t| t.get(..name.len()).is_some_and(|n| n.eq_ignore_ascii_case(&name)));
            rest = end.and_then(|t| t.split_once('>')).map_or("", |(_, after)| after);
            continue;
        }
        if !ALLOWED_TAGS.contains(&name.as_str()) {
            continue;
        }
        if closing {
            if !VOID_TAGS.contains(&name.as_str()) {
                out.push_str(&format!("</{name}>"));
            }
            continue;
        }
        out.push('<');
        out.push_str(&name);
        for (k, v) in attributes(&body[name_len..]) {
            if let Some(v) = allowed_attribute(&name, &k, &v) {
                out.push_str(&format!(" {k}=\"{}\"", escape_attr(&v)));
            }
        }
        out.push('>');
    }
    push_text(&mut out, rest);
    out
}

/// Text between tags: kept as written, except a stray `<` or `>`. The `<`
/// matters for the "not a tag" branch below, which hands back a run the tag
/// scanner skipped over (a quoted value may hold a `<` that starts a tag).
fn push_text(out: &mut String, s: &str) {
    out.push_str(&s.replace('<', "&lt;").replace('>', "&gt;"));
}

/// Index of the `>` closing the tag that starts `s`, skipping quoted values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

fn attributes(s: &str) -> Vec<(String, String)> {
    let mut list = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if start == i {
            break;
        }
        let key = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = s[vs..i].to_string();
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = s[vs..i].to_string();
            }
        }
        list.push((key, decode_entities(&value)));
    }
    list
}

fn decode_entities(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Whether a picture address may be shown: this server's picture store, the
/// web over TLS, or an inline picture.
pub fn is_allowed_image(src: &str) -> bool {
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    src.strip_prefix("/mail/api/image/").is_some_and(hex)
        || src.starts_with("https://")
        || ["data:image/png;base64,", "data:image/jpeg;base64,", "data:image/gif;base64,", "data:image/webp;base64,"].iter().any(|p| src.starts_with(p))
}

fn allowed_attribute(tag: &str, key: &str, value: &str) -> Option<String> {
    // Control characters and spaces can hide a scheme ("java\tscript:").
    let compact: String = value.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect();
    let lower = compact.to_ascii_lowercase();
    match (tag, key) {
        ("a", "href") => ["http://", "https://", "mailto:", "tel:"].iter().any(|p| lower.starts_with(p)).then_some(compact),
        ("img", "src") => is_allowed_image(&compact).then_some(compact),
        ("img", "alt" | "width" | "height") | (_, "title") => Some(value.to_string()),
        ("font", "color" | "face" | "size") => value.chars().all(|c| c.is_ascii_alphanumeric() || " #,-_.".contains(c)).then(|| value.to_string()),
        ("td" | "th", "colspan" | "rowspan" | "width" | "align" | "valign") | ("table", "width" | "cellpadding" | "cellspacing" | "border") | ("p" | "div", "align") => {
            value.chars().all(|c| c.is_ascii_alphanumeric() || c == '%').then(|| value.to_string())
        }
        (_, "style") => {
            let bad = ["url(", "expression", "javascript", "@import", "behavior", "binding", "\\", "<", "position"];
            (!bad.iter().any(|b| lower.contains(b))).then(|| value.to_string())
        }
        _ => None,
    }
}

impl Store {
    /// An account's signatures by sending address (`""` is the default).
    pub fn signatures(&self, user_id: i64) -> Result<BTreeMap<String, String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT address, html FROM mail_signatures WHERE user_id = ?1 ORDER BY address")?;
        Ok(st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))?.into_iter().collect())
    }

    /// Store a signature for one address, cleaned; an empty one removes it.
    pub fn set_signature(&self, user_id: i64, address: &str, html: &str) -> Result<()> {
        let address = address.trim().to_ascii_lowercase();
        if html.len() > MAX_SENT {
            bail!(TOO_LARGE);
        }
        let html = clean_html(html);
        let db = self.db();
        if html.trim().is_empty() {
            db.execute("DELETE FROM mail_signatures WHERE user_id = ?1 AND address = ?2", params![user_id, &address])?;
            return Ok(());
        }
        if html.len() > MAX_BYTES {
            bail!(TOO_LARGE);
        }
        let others: i64 = db.query_row("SELECT COUNT(*) FROM mail_signatures WHERE user_id = ?1 AND address <> ?2", params![user_id, &address], |r| r.get(0))?;
        if others >= MOST {
            bail!("Too many signatures; remove some first.");
        }
        db.execute(
            "INSERT INTO mail_signatures (user_id, address, html, updated) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (user_id, address) DO UPDATE SET html = excluded.html, updated = excluded.updated",
            params![user_id, &address, &html, now()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_html_is_cleaned() {
        assert_eq!(clean_html("<b>Niklas</b><br><i>Ondura</i>"), "<b>Niklas</b><br><i>Ondura</i>");
        assert_eq!(clean_html("<img src=x onerror=alert(1)>"), "<img>");
        assert_eq!(clean_html("<a href=\"javascript:alert(1)\">x</a>"), "<a>x</a>");
        assert_eq!(clean_html("<a href=\"java\tscript:alert(1)\">x</a>"), "<a>x</a>");
        assert_eq!(clean_html("<a href='https://ondura.de/?a=1&amp;b=2' onclick=x>site</a>"), "<a href=\"https://ondura.de/?a=1&amp;b=2\">site</a>");
        assert_eq!(clean_html("hi<script>alert(1)</script> there"), "hi there");
        assert_eq!(clean_html("<style>body{}</style><p style=\"color:red\">x</p>"), "<p style=\"color:red\">x</p>");
        assert_eq!(clean_html("<p style=\"background:url(x)\">x</p>"), "<p>x</p>");
        assert_eq!(clean_html("<svg><script>x</script></svg>ok"), "ok");
        assert_eq!(clean_html("<iframe src=x></iframe><form><input>ok</form>"), "ok");
        assert_eq!(clean_html("1 < 2 and 3 > 2"), "1 &lt; 2 and 3 &gt; 2");
        assert_eq!(clean_html("<!-- note -->x<b"), "x&lt;b");
        assert_eq!(clean_html("a <b <i>x</i>"), "a &lt;b <i>x</i>");
        assert_eq!(clean_html("<img src=\"/mail/api/image/abc123\" alt='\"logo\"'>"), "<img src=\"/mail/api/image/abc123\" alt=\"&quot;logo&quot;\">");
        assert_eq!(clean_html("<img src=\"http://tracker/x.gif\">"), "<img>");
        assert_eq!(clean_html("<font color=\"#123456\" face=\"Arial\">x</font>"), "<font color=\"#123456\" face=\"Arial\">x</font>");
        assert_eq!(clean_html("<div \"onmouseover=x\">a</div>"), "<div>a</div>");
        // Something in quotes after a `<` that starts no tag is text, too.
        assert_eq!(clean_html("<? \"<img src=x onerror=alert(1) \"><b>x</b>"), "&lt;? \"&lt;img src=x onerror=alert(1) \"&gt;<b>x</b>");
    }

    #[test]
    fn signatures_have_limits() {
        let (s, user) = crate::store::test_store();
        // Thousands of dropped elements are looked through once.
        let from = std::time::Instant::now();
        assert_eq!(clean_html(&"<svg></SVG>".repeat(100_000)), "");
        assert_eq!(clean_html(&format!("a{}b", "<style>x</y></style >".repeat(50_000))), "ab");
        assert!(from.elapsed() < std::time::Duration::from_secs(10), "{:?}", from.elapsed());
        assert_eq!(clean_html("a<title>b</titl"), "a");
        for html in ["x".repeat(MAX_BYTES + 1), format!("<!--{}-->x", "y".repeat(MAX_SENT))] {
            assert_eq!(s.set_signature(user.id, "", &html).unwrap_err().to_string(), TOO_LARGE.0);
        }
        s.set_signature(user.id, "", &format!("<!--{}-->x", "y".repeat(MAX_BYTES))).unwrap();
        for i in 1..MOST {
            s.set_signature(user.id, &format!("niklas+{i}@example.com"), "x").unwrap();
        }
        assert!(s.set_signature(user.id, "niklas+one@example.com", "x").is_err());
        s.set_signature(user.id, "niklas+1@example.com", "y").unwrap();
        s.set_signature(user.id, "niklas+1@example.com", "").unwrap();
        s.set_signature(user.id, "niklas+one@example.com", "x").unwrap();
        assert_eq!(s.signatures(user.id).unwrap().len(), MOST as usize);
    }
}
