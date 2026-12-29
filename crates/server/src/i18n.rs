//! What the web app and the Admin Center share for their looks and
//! languages: the icon set, the picture dialog and the movement (put into
//! both pages), the accent colours, and the language packs.
//!
//! English and German are part of the pages themselves. Every other
//! language is a JSON file per page under `i18n/<page>/<code>.json` with the
//! same keys as the English texts; the page fetches it when that language is
//! chosen, and any key it lacks falls back to English.

use axum::body::Bytes;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The icon set (see `webmail/icons.js`).
const ICONS: &str = include_str!("webmail/icons.js");

/// The dialog that fits a picture into its frame (see `webmail/crop.js`).
const CROP: &str = include_str!("webmail/crop.js");

/// How things open, close and change places (see `webmail/motion.js`).
const MOTION: &str = include_str!("webmail/motion.js");
const MOTION_CSS: &str = include_str!("webmail/motion.css");

/// Accent colours of the web app (`""` is the default Ondura blue).
pub const ACCENTS: &[&str] = &["", "teal", "violet", "green", "orange", "graphite"];

/// The languages the web app and the Admin Center can be shown in, with
/// their own names.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("de", "Deutsch"),
    ("fr", "Français"),
    ("es", "Español"),
    ("it", "Italiano"),
    ("nl", "Nederlands"),
    ("pt", "Português"),
    ("pl", "Polski"),
    ("cs", "Čeština"),
    ("ru", "Русский"),
    ("uk", "Українська"),
    ("tr", "Türkçe"),
    ("sv", "Svenska"),
    ("da", "Dansk"),
    ("nb", "Norsk bokmål"),
    ("fi", "Suomi"),
];

/// Which page a language pack is for.
#[derive(Clone, Copy)]
pub enum Ui {
    WebApp,
    Admin,
}

/// The language pack of a page, if there is one (not for English and
/// German, which the pages carry).
fn pack(ui: Ui, code: &str) -> Option<&'static str> {
    macro_rules! packs {
        ($($code:literal),*) => {
            match (ui, code) {
                $((Ui::WebApp, $code) => Some(include_str!(concat!("i18n/webmail/", $code, ".json"))),
                  (Ui::Admin, $code) => Some(include_str!(concat!("i18n/admin/", $code, ".json"))),)*
                _ => None,
            }
        };
    }
    packs!("fr", "es", "it", "nl", "pt", "pl", "cs", "ru", "uk", "tr", "sv", "da", "nb", "fi")
}

pub fn pack_response(ui: Ui, code: &str) -> Response {
    match pack(ui, code) {
        Some(json) => {
            let mut r = crate::filebody::shared(vec![Bytes::from_static(json.as_bytes())]);
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
            // Packs change only with the server version.
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
            r
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// One text of a language pack (not for English and German).
pub fn text(ui: Ui, code: &str, key: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(pack(ui, code)?).ok()?;
    v.get(key)?.as_str().map(str::to_string)
}

/// A page with what both share put in where it says `<!--ondura:icons-->`.
fn with_icons(page: &str) -> String {
    let shared = format!("<style>\n{MOTION_CSS}</style>\n<script>\n{ICONS}</script>\n<script>\n{CROP}</script>\n<script>\n{MOTION}</script>");
    page.replacen("<!--ondura:icons-->", &shared, 1).replace("<script>", SCRIPT_TAG)
}

/// How a page's own scripts are marked until it is sent (see [`Page::answer`]).
const SCRIPT_TAG: &str = "<script nonce=\"ondura-script-nonce\">";

/// One of the two large pages, with the icon set. Its beginning, up to the
/// styles, is made for every request; the rest is there once for all
/// answers: people ask for the page without signing in, and with 2 MB for
/// each of them a stranger who asks often and fetches nothing would soon
/// have all the memory there is.
pub struct Page {
    /// Up to the styles: names, icons, colours.
    pub head: String,
    /// The rest, cut where a script begins.
    rest: Vec<Bytes>,
}

impl Page {
    pub fn new(html: &str) -> Page {
        let html = with_icons(html);
        let (head, rest) = html.split_at(html.find("<style>").unwrap_or(0));
        Page { head: head.to_string(), rest: rest.split(SCRIPT_TAG).map(|p| Bytes::copy_from_slice(p.as_bytes())).collect() }
    }

    /// The page with `head` as its beginning, and the Content-Security-Policy
    /// that goes with it (`rules`: what it says besides scripts). Only the
    /// page's own scripts run: each answer names them with a fresh random
    /// value, so script that reaches the page some other way (markup in a
    /// document, a mail, a name) is not run by the browser, and neither are
    /// `on…` attributes or `javascript:` links.
    pub fn answer(&self, head: String, rules: &str) -> Response {
        let nonce = crate::forms::token();
        let tag = Bytes::from(format!("<script nonce=\"{nonce}\">"));
        let mut pieces = vec![Bytes::from(head)];
        for (i, p) in self.rest.iter().enumerate() {
            if i > 0 {
                pieces.push(tag.clone());
            }
            pieces.push(p.clone());
        }
        let mut r = crate::filebody::shared(pieces);
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
        let csp = format!("default-src 'self'; script-src 'self' 'nonce-{nonce}' 'wasm-unsafe-eval'; object-src 'none'; base-uri 'none'; form-action 'self'; {rules}");
        if let Ok(v) = HeaderValue::from_str(&csp) {
            h.insert(header::CONTENT_SECURITY_POLICY, v);
        }
        r
    }
}

/// How a Content-Security-Policy names the one fixed script of a page: only
/// this very text runs there.
pub fn script_hash(script: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    format!("'sha256-{}'", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(script.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::{LANGUAGES, Ui, pack};
    use std::collections::BTreeMap;

    /// The texts a page carries itself: its script holds a list of
    /// `name: "text"` for English and one for German.
    fn texts_of_the_page(page: &str, code: &str) -> BTreeMap<String, String> {
        let (_, lists) = page.split_once("\nconst T = {").expect("the page has texts");
        let (_, mut rest) = lists.split_once(&format!("\n  {code}: {{\n")).expect("the page has this language");
        let mut texts = BTreeMap::new();
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
            if rest.starts_with("//") {
                rest = rest.split_once('\n').expect("a comment ends with its line").1;
            } else if rest.starts_with('}') {
                return texts;
            } else {
                let (name, after) = rest.split_once(": \"").expect("a name and its text");
                // The text ends at the first quote that isn't escaped.
                let mut end = 0;
                while after.as_bytes()[end] != b'"' {
                    end += if after.as_bytes()[end] == b'\\' { 2 } else { 1 };
                }
                texts.insert(name.trim_matches('"').to_string(), after[..end].to_string());
                rest = &after[end + 1..];
            }
        }
    }

    /// What the page puts in for `{name}` in a text.
    fn placeholders(text: &str) -> Vec<&str> {
        let mut found: Vec<&str> = text
            .split('{')
            .skip(1)
            .filter_map(|part| part.split_once('}'))
            .map(|(name, _)| name)
            .filter(|name| name.chars().all(|c| c.is_ascii_alphanumeric()))
            .collect();
        found.sort_unstable();
        found
    }

    /// Every listed language beyond English has all texts of both pages (what
    /// is missing would appear in English), none of them is empty, and each
    /// has the same placeholders as the English one.
    #[test]
    fn packs_are_complete() {
        for (ui, page) in [(Ui::WebApp, include_str!("webmail/index.html")), (Ui::Admin, include_str!("admin/index.html"))] {
            let english = texts_of_the_page(page, "en");
            assert!(english.len() > 1000, "only {} texts found", english.len());
            for (code, _) in LANGUAGES.iter().filter(|(c, _)| *c != "en") {
                let texts = match pack(ui, code) {
                    Some(json) => serde_json::from_str(json).unwrap_or_else(|e| panic!("pack {code}: {e}")),
                    None => texts_of_the_page(page, code),
                };
                let missing: Vec<&String> = english.keys().filter(|k| !texts.contains_key(*k)).collect();
                assert!(missing.is_empty(), "{code} lacks {missing:?}");
                for (name, text) in &texts {
                    let original = english.get(name).unwrap_or_else(|| panic!("{code}: the page has no {name}"));
                    assert!(!text.trim().is_empty(), "{code}: {name} is empty");
                    assert_eq!(placeholders(text), placeholders(original), "{code}: {name}");
                }
            }
        }
        assert!(pack(Ui::WebApp, "en").is_none() && pack(Ui::Admin, "xx").is_none());
    }

    #[test]
    fn pages_get_the_icons() {
        let page = super::with_icons("<head><!--ondura:icons--></head>");
        assert!(page.contains("const ICON = {") && page.contains("function cropPicture(") && page.contains("const motion = ") && !page.contains("ondura:icons"));
    }
}
