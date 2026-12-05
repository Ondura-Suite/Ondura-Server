//! What the web app and the Admin Center share for their looks and
//! languages: the icon set (put into both pages), the accent colours, and
//! the language packs.
//!
//! English and German are part of the pages themselves. Every other
//! language is a JSON file per page under `i18n/<page>/<code>.json` with the
//! same keys as the English texts; the page fetches it when that language is
//! chosen, and any key it lacks falls back to English.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The icon set (see `webmail/icons.js`).
const ICONS: &str = include_str!("webmail/icons.js");

/// Accent colours of the web app (`""` is the default Ondura blue).
pub const ACCENTS: &[&str] = &["", "teal", "violet", "green", "orange", "graphite"];

/// The languages the web app and the Admin Center can be shown in, with
/// their own names.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("de", "Deutsch"),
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
    let _ = (ui, code);
    None
}

pub fn pack_response(ui: Ui, code: &str) -> Response {
    match pack(ui, code) {
        Some(json) => {
            let mut r = (StatusCode::OK, json).into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
            // Packs change only with the server version.
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
            r
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A page with the icon set put in where it says `<!--ondura:icons-->`.
pub fn with_icons(page: &str) -> String {
    page.replacen("<!--ondura:icons-->", &format!("<script>\n{ICONS}</script>"), 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn pages_get_the_icons() {
        let page = super::with_icons("<head><!--ondura:icons--></head>");
        assert!(page.contains("const ICON = {") && !page.contains("ondura:icons"));
    }
}
