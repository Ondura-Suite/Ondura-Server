//! What the web app and the Admin Center share for their looks and
//! languages: the icon set and the picture dialog (put into both pages), the accent colours, and
//! the language packs.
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

/// A page with the icon set and the picture dialog put in where it says `<!--ondura:icons-->`.
fn with_icons(page: &str) -> String {
    page.replacen("<!--ondura:icons-->", &format!("<script>\n{ICONS}</script>\n<script>\n{CROP}</script>"), 1).replace("<script>", SCRIPT_TAG)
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

    /// Every listed language beyond English and German has a pack for both
    /// pages, each pack is a flat object of non-empty texts, and all packs of
    /// a page have the same keys (so none is behind the others).
    #[test]
    fn packs_are_complete() {
        for ui in [Ui::WebApp, Ui::Admin] {
            let mut keys: Option<Vec<String>> = None;
            for (code, _) in LANGUAGES.iter().filter(|(c, _)| !matches!(*c, "en" | "de")) {
                let json = pack(ui, code).unwrap_or_else(|| panic!("no pack for {code}"));
                let map: BTreeMap<String, String> =
                    serde_json::from_str(json).unwrap_or_else(|e| panic!("pack {code}: {e}"));
                assert!(map.values().all(|v| !v.trim().is_empty()), "pack {code} has an empty text");
                let k: Vec<String> = map.into_keys().collect();
                match &keys {
                    None => keys = Some(k),
                    Some(first) => assert_eq!(first, &k, "pack {code} has other keys"),
                }
            }
        }
        assert!(pack(Ui::WebApp, "en").is_none() && pack(Ui::Admin, "xx").is_none());
    }

    #[test]
    fn pages_get_the_icons() {
        let page = super::with_icons("<head><!--ondura:icons--></head>");
        assert!(page.contains("const ICON = {") && page.contains("function cropPicture(") && !page.contains("ondura:icons"));
    }
}
