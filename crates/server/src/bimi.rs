//! The logo mail programs show next to the organization's mails (BIMI,
//! "Brand Indicators for Message Identification").
//!
//! Set by an admin under *Settings → Branding*, apart from the branding
//! logo: BIMI only takes an SVG in the "SVG Tiny Portable/Secure" profile
//! (square, `version="1.2" baseProfile="tiny-ps"`, a `<title>`, no
//! scripts, links, pictures or CSS, at most 32 KB). An uploaded SVG is
//! brought into that form where it can be ([`normalize`]): editor data,
//! scripts and animations are left out, CSS classes and `style` become
//! attributes, the drawing area is made square. What can't be carried
//! over without changing the picture (clip paths, masks, filters,
//! embedded pictures …) is refused with the reason.
//!
//! Until an admin sets one, the Ondura logo is used ([`DEFAULT`]). It is
//! served to everyone, without signing in, at [`PATH`] on the
//! server's host name; the DNS record `default._bimi.<domain>` points
//! there (see [`crate::dns::records`]).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use quick_xml::Reader;
use quick_xml::events::Event;

/// The `meta` key of the BIMI logo (the normalized SVG).
const KEY: &str = "branding.bimi";
/// Where the logo is served, on every host name of the server.
pub const PATH: &str = "/.well-known/bimi.svg";
/// Largest BIMI logo (after normalizing), as BIMI asks.
pub const MAX: usize = 32 * 1024;
/// Largest upload taken in (editors' SVGs shrink a lot when cleaned).
const MAX_UPLOAD: usize = 512 * 1024;

/// The public address of the logo.
pub fn url(hostname: &str) -> String {
    format!("https://{hostname}{PATH}")
}

/// The Ondura logo as SVG Tiny PS: served while no own logo is set. On a
/// full white square (mail programs cut it round); written by
/// `scripts/logos.py --server` in ondura-core.
pub const DEFAULT: &str = include_str!("bimi-default.svg");

/// The organization's own logo, if one is set.
pub fn logo(store: &crate::store::Store) -> Option<String> {
    store.get_meta(KEY).ok().flatten().filter(|v| !v.is_empty())
}

/// Store a new logo from an upload; `title` goes into `<title>` when the
/// SVG has none. An error says what is wrong with it.
pub fn set(app: &crate::app::App, data: &[u8], title: &str) -> anyhow::Result<()> {
    let svg = normalize(data, title)?;
    app.store.set_meta(KEY, &svg)
}

/// Go back to the Ondura logo.
pub fn remove(app: &crate::app::App) -> anyhow::Result<()> {
    app.store.set_meta(KEY, "")
}

/// The logo for anyone who asks: mail providers fetch it without signing in.
pub fn response(store: &crate::store::Store) -> Response {
    let svg = logo(store).unwrap_or_else(|| DEFAULT.to_string());
    let mut r = (StatusCode::OK, svg).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml"));
    h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
    r
}

/// Elements of SVG Tiny PS kept as they are.
const KEEP: &[&str] = &[
    "svg", "g", "defs", "title", "desc", "path", "rect", "circle", "ellipse", "line", "polyline", "polygon", "text", "tspan", "textArea", "tbreak", "use",
    "linearGradient", "radialGradient", "stop", "solidColor", "switch",
];
/// Elements left out without changing the picture.
const DROP: &[&str] = &[
    "script", "style", "metadata", "animate", "animateMotion", "animateColor", "animateTransform", "set", "discard", "handler", "listener", "prefetch",
    "audio", "video", "animation", "cursor",
];
/// Presentation attributes SVG Tiny 1.2 knows (what `style` and CSS turn into).
const PRESENTATION: &[&str] = &[
    "fill", "fill-opacity", "fill-rule", "stroke", "stroke-width", "stroke-linecap", "stroke-linejoin", "stroke-miterlimit", "stroke-dasharray",
    "stroke-dashoffset", "stroke-opacity", "opacity", "color", "display", "visibility", "font-family", "font-size", "font-style", "font-weight",
    "font-variant", "text-anchor", "stop-color", "stop-opacity", "solid-color", "solid-opacity", "vector-effect", "display-align", "line-increment",
    "text-align", "direction", "unicode-bidi", "color-rendering", "shape-rendering", "text-rendering", "image-rendering", "viewport-fill",
    "viewport-fill-opacity", "buffered-rendering", "pointer-events",
];
/// Other attributes kept.
const ATTRS: &[&str] = &[
    "id", "viewBox", "preserveAspectRatio", "transform", "d", "x", "y", "x1", "y1", "x2", "y2", "cx", "cy", "r", "rx", "ry", "fx", "fy", "width",
    "height", "points", "offset", "gradientUnits", "gradientTransform", "spreadMethod", "pathLength", "rotate", "dx", "dy", "xml:space", "xml:lang",
    "xlink:href", "requiredFeatures", "requiredExtensions", "requiredFormats", "requiredFonts", "systemLanguage", "focusable", "editable",
];

#[derive(Debug)]
enum Child {
    El(El),
    Text(String),
}

#[derive(Debug)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Child>,
}

impl El {
    fn attr(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
}

/// What the attributes of a logo may add up to while it is cleaned, in
/// bytes. The finished logo has 32 KB at most, but a class with many
/// declarations or a long value, used over and over, would make gigabytes
/// of a small file first. Senders name their logos themselves, and the
/// server reads one as soon as somebody's list shows the mail.
const ROOM: usize = 4 * 1024 * 1024;

struct Room(usize);

impl Room {
    fn take(&mut self, k: &str, v: &str) -> anyhow::Result<()> {
        // The two strings and their place in a list.
        self.0 = self.0.checked_sub(k.len() + v.len() + 64).ok_or_else(|| anyhow::anyhow!("The logo is too complicated. Simplify it (fewer points, no hidden layers) and try again."))?;
        Ok(())
    }
}

/// CSS declarations by class, in the order of the rules.
type Rules = std::collections::HashMap<String, Vec<(String, String)>>;

fn parse(svg: &str) -> anyhow::Result<El> {
    let mut reader = Reader::from_str(svg);
    let mut stack: Vec<El> = vec![El { name: String::new(), attrs: vec![], children: vec![] }];
    let start = |e: &quick_xml::events::BytesStart<'_>| -> El {
        let attrs = crate::xml::attributes(e)
            .filter_map(|a| Some((a.key.as_ref().to_string(), a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()?.into_owned())))
            .collect();
        El { name: e.name().as_ref().to_string(), attrs, children: vec![] }
    };
    let text = |stack: &mut Vec<El>, t: String| {
        if let Some(top) = stack.last_mut() {
            match top.children.last_mut() {
                Some(Child::Text(s)) => s.push_str(&t),
                _ => top.children.push(Child::Text(t)),
            }
        }
    };
    loop {
        match reader.read_event().map_err(|e| anyhow::anyhow!("The SVG file can't be read: {e}"))? {
            Event::Start(e) => {
                if stack.len() > crate::xml::MAX_DEPTH {
                    anyhow::bail!("the picture is nested too deeply");
                }
                stack.push(start(&e))
            }
            Event::Empty(e) => {
                let el = start(&e);
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::El(el));
                }
            }
            Event::End(_) => {
                let el = stack.pop().ok_or_else(|| anyhow::anyhow!("The SVG file can't be read."))?;
                match stack.last_mut() {
                    Some(top) => top.children.push(Child::El(el)),
                    None => anyhow::bail!("The SVG file can't be read."),
                }
            }
            Event::Text(t) => text(&mut stack, t.to_string()),
            Event::CData(t) => text(&mut stack, t.to_string()),
            Event::GeneralRef(r) => {
                let c = match &*r {
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => r.resolve_char_ref().ok().flatten(),
                };
                if let Some(c) = c {
                    text(&mut stack, c.to_string());
                }
            }
            Event::Eof => break,
            // Declarations, DOCTYPE (and its entities), comments and
            // processing instructions are left out.
            _ => {}
        }
    }
    let doc = stack.pop().filter(|_| stack.is_empty()).ok_or_else(|| anyhow::anyhow!("The SVG file can't be read."))?;
    doc.children
        .into_iter()
        .find_map(|c| match c {
            Child::El(e) if local(&e.name) == "svg" => Some(e),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("The file is not an SVG image."))
}

fn local(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, l)| l)
}

/// `a:b;c:d` (or the body of a CSS rule) as name/value pairs.
fn declarations(css: &str) -> Vec<(String, String)> {
    css.split(';')
        .filter_map(|d| {
            let (k, v) = d.split_once(':')?;
            let v = v.trim().trim_end_matches("!important").trim();
            Some((k.trim().to_ascii_lowercase(), v.to_string())).filter(|(k, v)| !k.is_empty() && !v.is_empty())
        })
        .collect()
}

/// Class rules of the `<style>` elements (`.a, .b { fill: red }`); other
/// selectors are not understood and left out.
fn class_rules(el: &El, out: &mut Rules, room: &mut Room) -> anyhow::Result<()> {
    for c in &el.children {
        if let Child::El(e) = c {
            if local(&e.name) == "style" {
                let css: String = e.children.iter().filter_map(|c| if let Child::Text(t) = c { Some(t.as_str()) } else { None }).collect();
                let css = strip_css_comments(&css);
                let mut rest = css.as_str();
                while let Some((sel, after)) = rest.split_once('{') {
                    let Some((body, next)) = after.split_once('}') else { break };
                    let decls: Vec<(String, String)> = declarations(body).into_iter().filter(|(k, _)| PRESENTATION.contains(&k.as_str())).collect();
                    for s in sel.split(',') {
                        if let Some(class) = s.trim().strip_prefix('.').filter(|c| c.chars().all(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_')) {
                            let all = out.entry(class.to_string()).or_default();
                            for (k, v) in &decls {
                                room.take(k, v)?;
                                all.push((k.clone(), v.clone()));
                            }
                        }
                    }
                    rest = next;
                }
            }
            class_rules(e, out, room)?;
        }
    }
    Ok(())
}

fn strip_css_comments(css: &str) -> String {
    let mut out = String::new();
    let mut rest = css;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = rest[i + 2..].split_once("*/").map_or("", |(_, r)| r);
    }
    out.push_str(rest);
    out
}

/// A reference to something outside the file (`url(http…)`, an `href`
/// that isn't `#id`).
fn external(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    l.find("url(").is_some_and(|i| !l[i + 4..].trim_start_matches(['\'', '"', ' ']).starts_with('#'))
}

/// Bring one element (not the root) into SVG Tiny PS; an error names what
/// can't be carried over.
fn clean(el: &mut El, rules: &Rules, room: &mut Room) -> anyhow::Result<()> {
    if local(&el.name) == "a" {
        // A link: its content stays, the link goes.
        el.name = "g".into();
    }
    // Attributes: CSS classes and `style` first (the element's own
    // attributes and `style` win over classes, like in CSS).
    let mut attrs: Vec<(String, String)> = Vec::new();
    // What comes later replaces what was there.
    let mut put = |k: &str, v: &str| -> anyhow::Result<()> {
        room.take(k, v)?;
        match attrs.iter_mut().find(|(n, _)| n == k) {
            Some(a) => a.1 = v.to_string(),
            None => attrs.push((k.to_string(), v.to_string())),
        }
        Ok(())
    };
    if let Some(classes) = el.attr("class") {
        let mut seen = std::collections::HashSet::new();
        for (k, v) in classes.split_whitespace().filter(|c| seen.insert(*c)).filter_map(|c| rules.get(c)).flatten() {
            put(k, v)?;
        }
    }
    let style = el.attr("style").map(declarations).unwrap_or_default();
    for (k, v) in std::mem::take(&mut el.attrs) {
        let k = if k == "href" { "xlink:href" } else { &k };
        if PRESENTATION.contains(&k) || ATTRS.contains(&k) {
            put(k, &v)?;
        }
    }
    for (k, v) in style {
        if PRESENTATION.contains(&k.as_str()) {
            put(&k, &v)?;
        }
    }
    attrs.retain(|(k, v)| !external(v) && !(k == "xlink:href" && !v.starts_with('#')));
    el.attrs = attrs;
    // Children.
    let mut kept = Vec::new();
    for c in std::mem::take(&mut el.children) {
        match c {
            Child::Text(t) => kept.push(Child::Text(t)),
            Child::El(mut e) => {
                let name = e.name.clone();
                if name.contains(':') || DROP.contains(&name.as_str()) {
                    // Editor data (inkscape:, sodipodi: …), scripts, animations.
                    continue;
                }
                if !KEEP.contains(&name.as_str()) && name != "a" {
                    anyhow::bail!(
                        "The logo uses <{name}>, which BIMI (SVG Tiny PS) doesn't allow. Save it without it, e.g. with clip paths and masks applied and pictures turned into paths."
                    );
                }
                clean(&mut e, rules, room)?;
                kept.push(Child::El(e));
            }
        }
    }
    el.children = kept;
    Ok(())
}

fn number(v: &str) -> Option<f64> {
    let v = v.trim().trim_end_matches("px").trim();
    v.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn fmt(n: f64) -> String {
    let s = format!("{:.3}", n);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn esc(s: &str, attr: bool) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' if attr => o.push_str("&quot;"),
            c if c.is_control() && !matches!(c, '\n' | '\t' | '\r') => {}
            c => o.push(c),
        }
    }
    o
}

fn write(el: &El, out: &mut String) {
    out.push('<');
    out.push_str(&el.name);
    for (k, v) in &el.attrs {
        out.push_str(&format!(" {k}=\"{}\"", esc(v, true)));
    }
    if el.children.is_empty() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    for c in &el.children {
        match c {
            Child::Text(t) => out.push_str(&esc(t, false)),
            Child::El(e) => write(e, out),
        }
    }
    out.push_str(&format!("</{}>", el.name));
}

/// Drop text that is only white space between elements (not inside text).
fn trim_space(el: &mut El) {
    let texty = matches!(el.name.as_str(), "text" | "tspan" | "textArea" | "title" | "desc");
    if !texty {
        el.children.retain(|c| !matches!(c, Child::Text(t) if t.trim().is_empty()));
    }
    for c in &mut el.children {
        if let Child::El(e) = c {
            trim_space(e);
        }
    }
}

/// An uploaded logo as SVG Tiny PS; an error says what is wrong.
pub fn normalize(data: &[u8], title: &str) -> anyhow::Result<String> {
    if data.is_empty() || data.len() > MAX_UPLOAD {
        anyhow::bail!("The BIMI logo must be an SVG file of at most 512 KB.");
    }
    if crate::branding::image_type(data) != Some("image/svg+xml") {
        anyhow::bail!("BIMI only takes an SVG logo (SVG Tiny PS), not PNG or JPEG.");
    }
    let text = std::str::from_utf8(data).map_err(|_| anyhow::anyhow!("The SVG file must be UTF-8 text."))?;
    let mut root = parse(text)?;
    let mut room = Room(ROOM);
    let mut rules = Rules::new();
    class_rules(&root, &mut rules, &mut room)?;

    // The drawing area, square: from viewBox, or else width and height.
    let vb: Option<[f64; 4]> = root.attr("viewBox").and_then(|v| {
        let n: Vec<f64> = v.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).filter_map(number).collect();
        <[f64; 4]>::try_from(n).ok()
    });
    let [mut x, mut y, mut w, mut h] = match vb {
        Some(v) => v,
        None => match (root.attr("width").and_then(number), root.attr("height").and_then(number)) {
            (Some(w), Some(h)) => [0.0, 0.0, w, h],
            _ => anyhow::bail!("The SVG needs a viewBox (or a width and height in pixels)."),
        },
    };
    if w <= 0.0 || h <= 0.0 {
        anyhow::bail!("The SVG's viewBox is empty.");
    }
    if (w - h).abs() > 1e-6 * w.max(h) {
        // Not square: the logo is centred in a square area.
        let s = w.max(h);
        x -= (s - w) / 2.0;
        y -= (s - h) / 2.0;
        w = s;
        h = s;
    }
    let had_title = root.children.iter().any(|c| matches!(c, Child::El(e) if e.name == "title" && e.children.iter().any(|c| matches!(c, Child::Text(t) if !t.trim().is_empty()))));
    let keep_root: Vec<(String, String)> = root
        .attrs
        .iter()
        .filter(|(k, _)| PRESENTATION.contains(&k.as_str()) || k == "preserveAspectRatio" || k == "xml:space" || k == "xml:lang" || k == "style" || k == "class")
        .cloned()
        .collect();
    root.attrs = keep_root;
    root.name = "svg".into();
    clean(&mut root, &rules, &mut room)?;
    root.attrs.retain(|(k, _)| PRESENTATION.contains(&k.as_str()) || k == "preserveAspectRatio" || k == "xml:space" || k == "xml:lang");
    let mut attrs = vec![
        ("xmlns".to_string(), "http://www.w3.org/2000/svg".to_string()),
        ("xmlns:xlink".to_string(), "http://www.w3.org/1999/xlink".to_string()),
        ("version".to_string(), "1.2".to_string()),
        ("baseProfile".to_string(), "tiny-ps".to_string()),
        ("viewBox".to_string(), format!("{} {} {} {}", fmt(x), fmt(y), fmt(w), fmt(h))),
    ];
    attrs.append(&mut root.attrs);
    root.attrs = attrs;
    // The title first; an empty one is replaced.
    root.children.retain(|c| !matches!(c, Child::El(e) if e.name == "title") || had_title);
    if let Some(i) = root.children.iter().position(|c| matches!(c, Child::El(e) if e.name == "title")) {
        let t = root.children.remove(i);
        root.children.insert(0, t);
    } else {
        let t = title.trim();
        let t = if t.is_empty() { "Logo" } else { t };
        root.children.insert(0, Child::El(El { name: "title".into(), attrs: vec![], children: vec![Child::Text(t.to_string())] }));
    }
    trim_space(&mut root);
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    write(&root, &mut out);
    out.push('\n');
    if out.len() > MAX {
        anyhow::bail!("The cleaned SVG is {} KB, BIMI allows at most 32 KB. Simplify the logo (fewer points, no hidden layers) and try again.", out.len().div_ceil(1024));
    }
    Ok(out)
}

// ---- logos of other senders ----
//
// Ondura Mail shows the BIMI logo of a sender's domain as its picture in the
// message list, for mail that passed DMARC under a policy of quarantine or
// reject ([`crate::model::flags::SENDER_VERIFIED`], set at delivery). The
// logo is looked up here: the record `default._bimi.<domain>` (or of the
// organizational domain), the SVG fetched from its `l=` address and brought
// into SVG Tiny PS with [`normalize`], so only harmless drawing reaches the
// browser. Answers are kept for a day, missing logos for six hours.

/// How long a found logo is kept.
const FOUND_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// How long a domain without a (usable) logo is not asked again.
const MISSING_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
/// Most domains remembered.
const CACHE_MAX: usize = 4000;

type Cache = std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<std::sync::Arc<String>>)>>;

fn cache() -> &'static Cache {
    static C: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// A domain name as asked for, or `None` when it isn't one.
pub fn clean_domain(d: &str) -> Option<String> {
    let d = d.trim().trim_end_matches('.').to_ascii_lowercase();
    let ok = d.len() <= 253
        && d.contains('.')
        && d.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    ok.then_some(d)
}

/// The `l=` address of a BIMI record (`v=BIMI1; l=https://…; a=…`).
pub fn record_location(txt: &str) -> Option<String> {
    let mut tags = txt.split(';').map(|t| t.trim()).filter(|t| !t.is_empty()).filter_map(|t| t.split_once('=')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim()));
    let (k, v) = tags.next()?;
    if k != "v" || !v.eq_ignore_ascii_case("BIMI1") {
        return None;
    }
    let l = tags.find(|(k, _)| k == "l").map(|(_, v)| v.to_string())?;
    // Only the first of a comma list; only https.
    let l = l.split(',').next().unwrap_or_default().trim().to_string();
    l.to_ascii_lowercase().starts_with("https://").then_some(l)
}

/// Where to look for the record: the domain, then its organizational
/// domain (the last two labels; good enough without a suffix list).
fn lookup_names(domain: &str) -> Vec<String> {
    let mut out = vec![format!("default._bimi.{domain}.")];
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() > 2 {
        out.push(format!("default._bimi.{}.", labels[labels.len() - 2..].join(".")));
    }
    out
}

async fn txt(dns: &mail_auth::MessageAuthenticator, name: &str) -> Vec<String> {
    match tokio::time::timeout(std::time::Duration::from_secs(5), dns.0.txt_lookup(name.to_string())).await {
        Ok(Ok(l)) => l
            .answers()
            .iter()
            .filter_map(|r| match &r.data {
                hickory_resolver::proto::rr::RData::TXT(t) => Some(t.txt_data.iter().map(|p| String::from_utf8_lossy(p).into_owned()).collect::<String>()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

async fn fetch_logo(app: &crate::app::App, domain: &str) -> Option<String> {
    let dns = app.dns.as_ref()?;
    for name in lookup_names(domain) {
        let records = txt(dns, &name).await;
        if records.is_empty() {
            continue;
        }
        // A record without a logo (`l=`) says the domain shows none.
        let url = records.iter().find_map(|r| record_location(r))?;
        let data = match crate::fetch::get_bytes(&url, MAX_UPLOAD, "image/svg+xml").await {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(%domain, %url, "BIMI logo not fetched: {e:#}");
                return None;
            }
        };
        return match crate::blocking(|| normalize(&data, domain)) {
            Ok(svg) if svg.len() <= MAX => Some(svg),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(%domain, %url, "BIMI logo not usable: {e:#}");
                None
            }
        };
    }
    None
}

/// The BIMI logo of a sender domain as clean SVG, or `None` without one.
/// The server's own domains answer with the organization's logo.
pub async fn sender_logo(app: &crate::app::App, domain: &str) -> Option<std::sync::Arc<String>> {
    let domain = clean_domain(domain)?;
    match app.store.is_local_domain(&domain) {
        Ok(false) => {}
        Ok(true) => return Some(std::sync::Arc::new(logo(&app.store).unwrap_or_else(|| DEFAULT.to_string()))),
        Err(e) => {
            tracing::warn!("sender logo: {e:#}");
            return None;
        }
    }
    if let Some((at, v)) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&domain) {
        let ttl = if v.is_some() { FOUND_TTL } else { MISSING_TTL };
        if at.elapsed() < ttl {
            return v.clone();
        }
    }
    let found = fetch_logo(app, &domain).await.map(std::sync::Arc::new);
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    if c.len() >= CACHE_MAX {
        let now = std::time::Instant::now();
        c.retain(|_, (at, v)| now.duration_since(*at) < if v.is_some() { FOUND_TTL } else { MISSING_TTL });
        if c.len() >= CACHE_MAX {
            c.clear();
        }
    }
    c.insert(domain, (std::time::Instant::now(), found.clone()));
    found
}

/// `GET /mail/api/bimi/<domain>`: the sender logo, or 404.
pub async fn sender_response(app: &crate::app::App, domain: &str) -> Response {
    match sender_logo(app, domain).await {
        Some(svg) => {
            let mut r = (StatusCode::OK, svg.as_str().to_string()).into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml"));
            h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"));
            h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
            r
        }
        None => {
            let mut r = StatusCode::NOT_FOUND.into_response();
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=21600"));
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Anyone who sends a mail names a logo, and the server cleans it as
    /// soon as the message is listed. A few hundred kilobytes must not
    /// become gigabytes there, nor keep a processor busy.
    #[test]
    fn a_small_logo_stays_small() {
        let svg = |css: &str, body: &str| format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><style>{css}</style>{body}</svg>");
        let n = 30_000usize;
        let many = [
            // A class with many declarations, used many times by one element.
            svg(&format!(".a{{{}}}", "fill:red;".repeat(n / 2)), &format!("<g class=\"{}\"/>", "a ".repeat(n))),
            // Many rules of one class.
            svg(&".a{fill:red}".repeat(n / 2), &format!("<g class=\"{}\"/>", "a ".repeat(n))),
            // Many classes with the same declarations.
            svg(&format!("{}.z{{{}}}", (0..n / 2).map(|i| format!(".c{i},")).collect::<String>(), "fill:red;".repeat(n / 3)), "<g class=\"z\"/>"),
            // A long value on many elements.
            svg(&format!(".a{{fill:{}}}", "x".repeat(n * 5)), &"<g class=\"a\"/>".repeat(n / 2)),
            svg(&format!(".a{{fill:url(http{})}}", "x".repeat(n * 5)), &"<g class=\"a\"/>".repeat(n / 2)),
            // An element with attributes only.
            svg("", &format!("<g {}/>", (0..n).map(|i| format!("a{i}=\"\" ")).collect::<String>())),
        ];
        for (i, s) in many.iter().enumerate() {
            assert!(s.len() <= MAX_UPLOAD, "{i}: {}", s.len());
            let t = std::time::Instant::now();
            let r = normalize(s.as_bytes(), "x");
            assert!(t.elapsed() < std::time::Duration::from_secs(3), "{i} took {:?}", t.elapsed());
            assert!(r.is_err() || r.is_ok_and(|v| v.len() <= MAX), "{i}");
        }
    }

    #[test]
    fn sender_records() {
        assert_eq!(record_location("v=BIMI1; l=https://example.org/logo.svg; a=https://example.org/vmc.pem").as_deref(), Some("https://example.org/logo.svg"));
        assert_eq!(record_location("v=BIMI1;l=https://a.org/x.svg,https://b.org/y.svg").as_deref(), Some("https://a.org/x.svg"));
        assert_eq!(record_location("v=BIMI1; l=; a="), None);
        assert_eq!(record_location("v=BIMI1; l=http://example.org/logo.svg"), None);
        assert_eq!(record_location("v=spf1 mx ~all"), None);
        assert_eq!(clean_domain("Mail.Example.ORG.").as_deref(), Some("mail.example.org"));
        assert_eq!(clean_domain("../etc"), None);
        assert_eq!(clean_domain("localhost"), None);
        assert_eq!(lookup_names("news.example.org"), vec!["default._bimi.news.example.org.".to_string(), "default._bimi.example.org.".to_string()]);
    }

    #[test]
    fn editor_svg_becomes_tiny_ps() {
        let src = br##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!-- Created with Inkscape -->
<!DOCTYPE svg [ <!ENTITY big "xxxxxxxx"> ]>
<svg xmlns="http://www.w3.org/2000/svg" xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"
     xmlns:sodipodi="http://sodipodi.sourceforge.net/DTD/sodipodi-0.dtd" width="200" height="100" x="0" y="0" version="1.1" onload="alert(1)">
  <sodipodi:namedview id="nv" inkscape:zoom="1"/>
  <metadata><rdf/></metadata>
  <style>/* c */ .cls-1, .cls-2 { fill: #0a5; stroke:none } #x { fill: red }</style>
  <script>alert(1)</script>
  <a href="https://example.com"><rect class="cls-1" x="0" y="0" width="200" height="100" style="opacity:0.5;cursor:pointer" inkscape:label="bg" onclick="x()"/></a>
  <use href="#p"/><use xlink:href="https://evil.example/x.svg#a"/>
  <path id="p" d="M0 0L10 10" fill="url(https://evil.example/g)" stroke="url(#g)"/>
  <text x="1" y="2">A &amp; B &#x41; &big;</text>
  <animate attributeName="x"/>
</svg>"##;
        let out = normalize(src, "Mirranet").unwrap();
        assert!(out.contains("<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" version=\"1.2\" baseProfile=\"tiny-ps\" viewBox=\"0 -50 200 200\"><title>Mirranet</title>"), "{out}");
        for bad in ["inkscape", "sodipodi", "metadata", "<style", "script", "alert", "onclick", "onload", "class=", "style=", "<a", "evil", "animate", "<!--", "DOCTYPE", "xxxx", "width=\"200\" height=\"100\" x"] {
            assert!(!out.contains(bad), "{bad} in {out}");
        }
        assert!(out.contains("<rect fill=\"#0a5\" stroke=\"none\" x=\"0\" y=\"0\" width=\"200\" height=\"100\" opacity=\"0.5\"/>"), "{out}");
        assert!(out.contains("<use xlink:href=\"#p\"/><use/>"), "{out}");
        assert!(out.contains("<path id=\"p\" d=\"M0 0L10 10\" stroke=\"url(#g)\"/>"), "{out}");
        assert!(out.contains("<text x=\"1\" y=\"2\">A &amp; B A </text>"), "{out}");
    }

    #[test]
    fn keeps_title_and_refuses_what_it_cannot_carry() {
        let out = normalize(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle r="3"/><title>Contoso</title></svg>"#, "X").unwrap();
        assert!(out.contains("viewBox=\"0 0 64 64\"><title>Contoso</title><circle r=\"3\"/></svg>"), "{out}");
        assert!(normalize(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><clipPath id="c"/></svg>"#, "X").unwrap_err().to_string().contains("<clipPath>"));
        assert!(normalize(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><image href="data:image/png;base64,AA"/></svg>"#, "X").is_err());
        assert!(normalize(b"\x89PNG\r\n\x1a\nabc", "X").unwrap_err().to_string().contains("SVG"));
        assert!(normalize(br#"<svg xmlns="http://www.w3.org/2000/svg"><path/></svg>"#, "X").unwrap_err().to_string().contains("viewBox"));
        let big = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><path d="{}"/></svg>"#, "M0 0 ".repeat(8000));
        assert!(normalize(big.as_bytes(), "X").unwrap_err().to_string().contains("32 KB"));
    }

    #[test]
    fn stored_and_served() {
        let (app, _) = crate::app::App::test();
        assert!(logo(&app.store).is_none());
        assert_eq!(response(&app.store).status(), StatusCode::OK);
        // The Ondura logo is already in the form normalize() gives.
        assert_eq!(normalize(DEFAULT.as_bytes(), "Ondura").unwrap(), DEFAULT);
        set(&app, br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#, "Contoso").unwrap();
        let r = response(&app.store);
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get(header::CONTENT_TYPE).unwrap(), "image/svg+xml");
        remove(&app).unwrap();
        assert!(logo(&app.store).is_none());
        assert_eq!(url("mail.example.com"), "https://mail.example.com/.well-known/bimi.svg");
    }
}
