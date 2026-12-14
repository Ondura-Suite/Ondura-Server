//! Installable web apps (PWA): every app of the web app – and the Admin
//! Center – can be put on a phone's home screen or installed on a computer
//! as an app of its own, with its own icon, name and window.
//!
//! Each app has a web app manifest at `/mail/pwa/<app>.webmanifest`
//! (`/admin/pwa/admin.webmanifest` for the Admin Center), with the home
//! screen icons next to it (`<app>-192.png`, `-512.png`, `-maskable.png` and
//! the Apple touch icon `-180.png`, rendered from the app logos by
//! `scripts/pwa-icons.js`). The pages link the manifest of the app they show
//! (`pwaLinks()` in `webmail/index.html`) together with the tags Safari on
//! iPhone and iPad reads for "Add to Home Screen".
//!
//! The manifest's addresses depend on the host name it is asked for: on an
//! app's own host name (`[http.apps]`) the app lives at `/`, elsewhere under
//! its path. `?l=<language>` picks the language of the names.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::App;

/// An installable app: its key (as in the file names), the feature that
/// switches it on (`features.rs`), its path on the main host name, the key
/// of its name in the web app's texts, and its English and German names.
struct PwaApp {
    key: &'static str,
    feature: Option<&'static str>,
    path: &'static str,
    text: &'static str,
    en: &'static str,
    de: &'static str,
}

const APPS: &[PwaApp] = &[
    PwaApp { key: "hub", feature: None, path: "/", text: "", en: "", de: "" },
    PwaApp { key: "mail", feature: None, path: "/mail", text: "mail", en: "Mail", de: "E-Mail" },
    PwaApp { key: "files", feature: Some("files"), path: "/files", text: "files", en: "Files", de: "Dateien" },
    PwaApp { key: "sites", feature: Some("sites"), path: "/sites", text: "sharepoint", en: "Sites", de: "Sites" },
    PwaApp { key: "tasks", feature: Some("tasks"), path: "/tasks", text: "tasks", en: "Tasks", de: "Aufgaben" },
    PwaApp { key: "notes", feature: Some("notes"), path: "/notes", text: "notes", en: "Notes", de: "Notizen" },
    PwaApp { key: "meet", feature: Some("meet"), path: "/meet", text: "chat", en: "Meet", de: "Meet" },
    PwaApp { key: "forms", feature: Some("forms"), path: "/forms", text: "forms", en: "Forms", de: "Formulare" },
    PwaApp { key: "bookings", feature: Some("bookings"), path: "/bookings", text: "bookings", en: "Bookings", de: "Buchungen" },
    PwaApp { key: "admin", feature: None, path: "/admin/", text: "admin", en: "Admin Center", de: "Admin Center" },
];

macro_rules! icons {
    ($($key:literal),*) => {
        /// The icon files: name and content.
        const ICONS: &[(&str, &[u8])] = &[$(
            (concat!($key, "-180.png"), include_bytes!(concat!("icons/", $key, "-180.png"))),
            (concat!($key, "-192.png"), include_bytes!(concat!("icons/", $key, "-192.png"))),
            (concat!($key, "-512.png"), include_bytes!(concat!("icons/", $key, "-512.png"))),
            (concat!($key, "-maskable.png"), include_bytes!(concat!("icons/", $key, "-maskable.png"))),
        )*];
    };
}
icons!("hub", "mail", "files", "sites", "tasks", "notes", "meet", "forms", "bookings", "admin");

/// Page background (the splash screen) and title bar, light theme.
const BACKGROUND: &str = "#f5f6f8";
const THEME: &str = "#ffffff";

/// The name of an app in a language; the web app's language packs have
/// every other language than English and German.
fn label(a: &PwaApp, lang: &str) -> String {
    match lang {
        "de" => a.de.to_string(),
        "en" | "" => a.en.to_string(),
        code => crate::i18n::text(crate::i18n::Ui::WebApp, code, a.text).unwrap_or_else(|| a.en.to_string()),
    }
}

/// The app's address on the host name asked for: `/` on its own host name.
fn base(app: &App, a: &PwaApp, host: &str) -> String {
    if app.cfg.app_of_host(host) == Some(a.key) { "/".to_string() } else { a.path.to_string() }
}

fn manifest(app: &App, a: &PwaApp, host: &str, lang: &str) -> serde_json::Value {
    let brand = crate::branding::name(app);
    let (name, short) = if a.key == "hub" { (brand.clone(), brand.clone()) } else { (format!("{brand} {}", label(a, lang)), label(a, lang)) };
    let start = base(app, a, host);
    let icons = |k: &str| {
        json!([
            { "src": format!("{k}-192.png"), "sizes": "192x192", "type": "image/png", "purpose": "any" },
            { "src": format!("{k}-512.png"), "sizes": "512x512", "type": "image/png", "purpose": "any" },
            { "src": format!("{k}-maskable.png"), "sizes": "512x512", "type": "image/png", "purpose": "maskable" },
        ])
    };
    let mut m = json!({
        "id": start,
        "name": name,
        "short_name": short,
        "start_url": start,
        // Every app covers the whole site: sign-in (`/auth`) and the links
        // between the apps stay in the app's window instead of a browser view.
        "scope": "/",
        "display": "standalone",
        "background_color": BACKGROUND,
        "theme_color": THEME,
        "icons": icons(a.key),
    });
    if !lang.is_empty() {
        m["lang"] = json!(lang);
    }
    // The hub's shortcuts (long press on the icon) open the apps that are on.
    if a.key == "hub" {
        let shortcuts: Vec<_> = APPS
            .iter()
            .filter(|x| x.key != "hub" && x.key != "admin" && x.feature.is_none_or(|f| crate::features::on(app, f)))
            // An app with a host name of its own is sent there from its path.
            .map(|x| {
                json!({ "name": label(x, lang), "url": x.path, "icons": [{ "src": format!("{}-192.png", x.key), "sizes": "192x192", "type": "image/png" }] })
            })
            .collect();
        m["shortcuts"] = json!(shortcuts);
    }
    m
}

/// A file under `<prefix>/pwa/`: a manifest or an icon. `only` limits the
/// apps served (the Admin Center serves its own only).
pub fn response(app: &App, file: &str, query: &str, headers: &HeaderMap, only: Option<&str>) -> Option<Response> {
    if let Some(key) = file.strip_suffix(".webmanifest") {
        let a = APPS.iter().find(|a| a.key == key && only.is_none_or(|o| o == key))?;
        if a.feature.is_some_and(|f| !crate::features::on(app, f)) {
            return Some(StatusCode::NOT_FOUND.into_response());
        }
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let lang = query.split('&').find_map(|p| p.strip_prefix("l=")).filter(|l| crate::i18n::LANGUAGES.iter().any(|(c, _)| c == l)).unwrap_or("");
        let body = manifest(app, a, host, lang).to_string();
        let mut r = (StatusCode::OK, body).into_response();
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/manifest+json"));
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return Some(r);
    }
    let (_, data) = ICONS.iter().find(|(n, _)| *n == file && only.is_none_or(|o| n.starts_with(&format!("{o}-"))))?;
    let mut r = (StatusCode::OK, *data).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    // The icons change only with the server version.
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_app_has_its_icons() {
        for a in APPS {
            for s in ["180", "192", "512", "maskable"] {
                let name = format!("{}-{s}.png", a.key);
                let (_, data) = ICONS.iter().find(|(n, _)| *n == name).unwrap_or_else(|| panic!("{name} missing"));
                assert!(data.starts_with(b"\x89PNG"), "{name}");
            }
        }
    }

    #[test]
    fn manifests_follow_the_host_name() {
        let (app, _) = App::test();
        let mut cfg: crate::config::Config = toml::from_str("hostname = \"mail.example.com\"\n[http.apps]\nfiles = \"files.example.com\"\n").unwrap();
        cfg.data_dir = app.cfg.data_dir.clone();
        app.cfg.replace(cfg);
        let get = |file: &str, host: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            response(&app, file, "l=de", &h, None).unwrap()
        };
        let json = |r: Response| -> serde_json::Value {
            let b = futures::executor::block_on(axum::body::to_bytes(r.into_body(), 1 << 20)).unwrap();
            serde_json::from_slice(&b).unwrap()
        };
        let m = json(get("tasks.webmanifest", "mail.example.com"));
        assert_eq!((m["start_url"].as_str(), m["scope"].as_str(), m["short_name"].as_str(), m["name"].as_str()), (Some("/tasks"), Some("/"), Some("Aufgaben"), Some("Ondura Aufgaben")));
        assert_eq!(json(get("files.webmanifest", "files.example.com"))["start_url"], "/");
        assert_eq!(json(get("files.webmanifest", "mail.example.com"))["start_url"], "/files");
        assert!(json(get("hub.webmanifest", "mail.example.com"))["shortcuts"].as_array().is_some_and(|s| s.len() > 3));
        let icon = get("meet-180.png", "mail.example.com");
        assert_eq!(icon.headers()[header::CONTENT_TYPE], "image/png");
        // The Admin Center serves its own files only.
        assert!(response(&app, "meet.webmanifest", "", &HeaderMap::new(), Some("admin")).is_none());
        assert!(response(&app, "admin-180.png", "", &HeaderMap::new(), Some("admin")).is_some());
        assert!(response(&app, "../index.html", "", &HeaderMap::new(), None).is_none());
    }

    #[test]
    fn names_in_every_language() {
        for (code, _) in crate::i18n::LANGUAGES {
            for a in APPS.iter().filter(|a| a.key != "hub") {
                assert!(!label(a, code).is_empty(), "{} in {code}", a.key);
            }
        }
        assert_eq!(label(&APPS[1], "de"), "E-Mail");
        assert_eq!(label(&APPS[4], "fr"), "Tâches");
    }
}
