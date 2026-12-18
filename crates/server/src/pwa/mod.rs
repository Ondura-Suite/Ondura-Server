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
    PwaApp { key: "dms", feature: Some("dms"), path: "/dms", text: "dms", en: "Archive", de: "Archiv" },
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
icons!("hub", "mail", "files", "sites", "tasks", "notes", "meet", "forms", "bookings", "dms", "admin");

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

/// The installed app's name: "<brand> <app>" ("Ondura Mail"), the brand alone for the hub.
fn full_name(app: &App, a: &PwaApp, lang: &str) -> String {
    let brand = crate::branding::name(app);
    if a.key == "hub" { brand } else { format!("{brand} {}", label(a, lang)) }
}

/// The app a page of the web app shows: by its own host name, else by the path.
fn app_of_page(app: &App, path: &str, host: &str) -> &'static PwaApp {
    let key = app.cfg.app_of_host(host).or_else(|| crate::apphosts::app_of_path(path).and_then(|(a, _)| a)).unwrap_or("hub");
    APPS.iter().find(|a| a.key == key).unwrap_or(&APPS[0])
}

/// The language for the names: the one chosen in the apps (the shared
/// `ondura_lang` cookie), else the browser's.
fn page_lang(headers: &HeaderMap) -> String {
    let known = |l: &str| {
        let l = l.trim().to_ascii_lowercase();
        let l = if l == "no" || l == "nn" { "nb".to_string() } else { l };
        crate::i18n::LANGUAGES.iter().find(|(c, _)| *c == l).map(|(c, _)| c.to_string())
    };
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().strip_prefix("ondura_lang="))
        .find_map(known);
    cookie
        .or_else(|| {
            let al = headers.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok())?;
            al.split(',').find_map(|p| known(p.split([';', '-', '_']).next().unwrap_or("")))
        })
        .unwrap_or_else(|| "en".into())
}

/// The web app's page with the manifest, icon and name of the app it shows
/// put in: Safari on iPhone and iPad reads them when the page loads, not
/// after the page changed them.
pub fn page_for(app: &App, page: &str, path: &str, headers: &HeaderMap) -> String {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let a = app_of_page(app, path, host);
    let lang = page_lang(headers);
    let name = full_name(app, a, &lang).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    page.replacen("/mail/pwa/hub.webmanifest\"", &format!("/mail/pwa/{}.webmanifest?l={lang}\"", a.key), 1)
        .replacen("/mail/pwa/hub-180.png\"", &format!("/mail/pwa/{}-180.png\"", a.key), 1)
        .replacen("id=\"pwaTitle\" content=\"Ondura\"", &format!("id=\"pwaTitle\" content=\"{name}\""), 1)
}

fn manifest(app: &App, a: &PwaApp, host: &str, lang: &str) -> serde_json::Value {
    // The home screen shows the full name too ("Ondura Mail", not "Mail").
    let name = full_name(app, a, lang);
    let short = name.clone();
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
        assert_eq!((m["start_url"].as_str(), m["scope"].as_str(), m["short_name"].as_str(), m["name"].as_str()), (Some("/tasks"), Some("/"), Some("Ondura Aufgaben"), Some("Ondura Aufgaben")));
        // The page carries the app's tags from the start (Safari reads no later change).
        let page = "<link rel=\"manifest\" id=\"pwaManifest\" href=\"/mail/pwa/hub.webmanifest\">\n<link rel=\"apple-touch-icon\" id=\"pwaIcon\" href=\"/mail/pwa/hub-180.png\">\n<meta name=\"apple-mobile-web-app-title\" id=\"pwaTitle\" content=\"Ondura\">";
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("mail.example.com"));
        h.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("de-DE,de;q=0.9,en;q=0.8"));
        let out = page_for(&app, page, "/mail/calendar", &h);
        assert!(out.contains("/mail/pwa/mail.webmanifest?l=de\"") && out.contains("mail-180.png") && out.contains("content=\"Ondura E-Mail\""), "{out}");
        h.insert(header::COOKIE, HeaderValue::from_static("x=1; ondura_lang=fr"));
        assert!(page_for(&app, page, "/chat", &h).contains("content=\"Ondura Meet\""));
        h.insert(header::HOST, HeaderValue::from_static("files.example.com"));
        assert!(page_for(&app, page, "/12", &h).contains("content=\"Ondura Fichiers\""));
        h.insert(header::HOST, HeaderValue::from_static("mail.example.com"));
        assert!(page_for(&app, page, "/", &h).contains("content=\"Ondura\""));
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
