//! Apps of the web app under host names of their own (`[http.apps]`, e.g.
//! `files = "files.example.com"`).
//!
//! Every host name serves the same router; only the web app's pages differ.
//! On an app's host the app's path prefix is left out (`files.example.com/12`
//! is `/files/12` on the main host), and every other path the server doesn't
//! know serves the web app, which maps the address back (`curPath()` in
//! `webmail/index.html`). An app's address on another host redirects to the
//! host it belongs to, so links built with the main host name (mails,
//! notifications, the Ondura apps) keep working. The API, the assets and the
//! protocols (ActiveSync, EWS, DAV …) answer under the same paths on every
//! host, so the web app only ever talks to its own origin.

use crate::config::{APPS, Config};

/// Paths the server answers itself on every host name: never pages of an app.
const SERVER_PATHS: &[&str] = &[
    "/mail/",
    "/api",
    "/collab",
    "/admin",
    "/.well-known",
    "/docs",
    "/caldav",
    "/carddav",
    "/remote.php",
    "/ocs",
    "/status.php",
    "/index.php",
    "/scim",
    "/app-login",
    "/autodiscover",
    "/microsoft-server-activesync",
    "/ews",
    "/ondura-server",
];

/// Paths that only work on the main host name: sign-in with a provider
/// (its answer comes back to the main host) and the Admin Center.
const MAIN_ONLY: &[&str] = &["/admin", "/mail/api/oidc/start", "/mail/api/saml/start"];

/// The app a page path on the main host belongs to and the length of its
/// prefix: `Some((None, _))` for pages that stay on the main host (booking
/// pages), `None` for paths that are not pages of an app.
pub(crate) fn app_of_path(path: &str) -> Option<(Option<&'static str>, usize)> {
    let lower = path.to_ascii_lowercase();
    if matches!(lower.trim_end_matches('/'), "/mail" | "/mail/calendar" | "/mail/contacts") {
        return Some((Some("mail"), "/mail".len()));
    }
    let seg = lower.strip_prefix('/')?.split('/').next().unwrap_or("");
    let app = match seg {
        "sharepoint" => "sites",
        "chat" => "meet",
        "book" => return Some((None, 0)),
        s => APPS.iter().find(|(a, p)| *a != "mail" && &p[1..] == s).map(|(a, _)| *a)?,
    };
    Some((Some(app), 1 + seg.len()))
}

/// Where a GET for `path` on `host` belongs, if elsewhere: the full URL to
/// redirect to (`scheme` is that of the request).
pub fn redirect(cfg: &Config, scheme: &str, host: &str, path: &str, query: &str) -> Option<String> {
    if cfg.http.apps.is_empty() {
        return None;
    }
    let here = cfg.app_of_host(host);
    let port = port_of(host);
    let q = if query.is_empty() { String::new() } else { format!("?{query}") };
    let main = |p: &str| format!("{scheme}://{}{port}{p}{q}", cfg.hostname);
    if here.is_some() && MAIN_ONLY.iter().any(|m| path == *m || path.starts_with(&format!("{m}/"))) {
        return Some(main(path));
    }
    let (app, prefix) = app_of_path(path)?;
    match app.and_then(|a| cfg.http.apps.get(a).map(|h| (a, h))) {
        // The app has a host name of its own: there, without the prefix.
        Some((_, target)) => {
            let rest = &path[prefix..];
            let rest = if rest.is_empty() { "/" } else { rest };
            Some(format!("{scheme}://{target}{port}{rest}{q}"))
        }
        // An app without a host of its own, asked for on an app's host.
        None if here.is_some() => Some(main(path)),
        None => None,
    }
}

/// Whether `path` on `host` is a page of the web app on an app's own host.
pub fn serves_app(cfg: &Config, host: &str, path: &str) -> bool {
    cfg.app_of_host(host).is_some() && !SERVER_PATHS.iter().any(|p| path == p.trim_end_matches('/') || path.starts_with(p.trim_end_matches('/')) && path[p.trim_end_matches('/').len()..].starts_with(['/', '.']))
}

/// The `<meta>` that tells the web app the host names, put into its page.
pub fn meta(cfg: &Config) -> Option<String> {
    if cfg.http.apps.is_empty() {
        return None;
    }
    let json = serde_json::json!({ "main": cfg.hostname, "apps": cfg.http.apps });
    let attr = json.to_string().replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    Some(format!("<meta name=\"ondura-hosts\" content=\"{attr}\">"))
}

/// The sign-in page: `/auth` on the host name, or the host of its own
/// (`[http.apps] auth = "login.example.com"`). `scheme` and `port` (`:8443`
/// or empty) are those of the request.
pub fn auth_url(cfg: &Config, scheme: &str, port: &str) -> String {
    match cfg.http.apps.get("auth") {
        Some(host) => format!("{scheme}://{host}{port}/"),
        None => format!("{scheme}://{}{port}/auth", cfg.hostname),
    }
}

/// `url` if it is an address of this server (a path, or a URL with one of
/// its host names): where to go after signing in. Anything else could send
/// the person to a stranger's page.
pub fn safe_return(cfg: &Config, url: &str) -> Option<String> {
    let url = url.trim();
    // Browsers drop tabs and line breaks from an address and read `\` as
    // `/`, so `/<tab>/evil.example` would lead to another site.
    if url.contains(|c: char| c.is_control() || c == '\\') {
        return None;
    }
    if url.starts_with('/') && !url.starts_with("//") {
        return Some(url.to_string());
    }
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    (!host.is_empty() && !host.contains('@') && cfg.is_own_host(host)).then(|| url.to_string())
}

/// `:port` of a `Host` header, or nothing.
fn port_of(host: &str) -> &str {
    let bare = crate::config::strip_port(host);
    &host[bare.len()..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let mut c: Config = toml::from_str("hostname = \"ondura.example.com\"\n[http]\napps = { mail = \"mail.ondura.example.com\", files = \"files.ondura.example.com\" }").unwrap();
        c.http.apps.values_mut().for_each(|h| *h = h.to_ascii_lowercase());
        c
    }

    #[test]
    fn redirects() {
        let c = cfg();
        let r = |host: &str, path: &str, q: &str| redirect(&c, "https", host, path, q);
        // The main host sends an app's pages to the app's host.
        assert_eq!(r("ondura.example.com", "/files/12", "v=recent").as_deref(), Some("https://files.ondura.example.com/12?v=recent"));
        assert_eq!(r("ondura.example.com", "/files", "").as_deref(), Some("https://files.ondura.example.com/"));
        assert_eq!(r("ondura.example.com", "/mail/calendar", "").as_deref(), Some("https://mail.ondura.example.com/calendar"));
        assert_eq!(r("ondura.example.com", "/mail", "").as_deref(), Some("https://mail.ondura.example.com/"));
        // The API and the assets stay.
        assert_eq!(r("ondura.example.com", "/mail/api/me", ""), None);
        assert_eq!(r("ondura.example.com", "/mail/logo.svg", ""), None);
        // Apps without a host of their own stay on the main host …
        assert_eq!(r("ondura.example.com", "/tasks", ""), None);
        assert_eq!(r("ondura.example.com", "/", ""), None);
        // … and go back there from an app's host, with the port kept.
        assert_eq!(r("files.ondura.example.com:8443", "/tasks", "").as_deref(), Some("https://ondura.example.com:8443/tasks"));
        assert_eq!(r("files.ondura.example.com", "/book/abc", "").as_deref(), Some("https://ondura.example.com/book/abc"));
        assert_eq!(r("files.ondura.example.com", "/mail", "").as_deref(), Some("https://mail.ondura.example.com/"));
        // An app's own pages on its host: no redirect.
        assert_eq!(r("files.ondura.example.com", "/12", ""), None);
        assert_eq!(r("mail.ondura.example.com", "/calendar", ""), None);
        // Sign-in with a provider and the Admin Center live on the main host.
        assert_eq!(r("files.ondura.example.com", "/admin/", "").as_deref(), Some("https://ondura.example.com/admin/"));
        assert_eq!(r("mail.ondura.example.com", "/mail/api/oidc/start", "").as_deref(), Some("https://ondura.example.com/mail/api/oidc/start"));
        // Without app hosts nothing changes.
        let plain: Config = toml::from_str("hostname = \"ondura.example.com\"").unwrap();
        assert_eq!(redirect(&plain, "https", "ondura.example.com", "/files/1", ""), None);
    }

    #[test]
    fn sign_in_page_and_return() {
        let c = cfg();
        assert_eq!(auth_url(&c, "https", ""), "https://ondura.example.com/auth");
        let mut own = c.clone();
        own.http.apps.insert("auth".into(), "login.ondura.example.com".into());
        assert_eq!(auth_url(&own, "https", ":8443"), "https://login.ondura.example.com:8443/");
        // The main host's /auth goes to the sign-in host.
        assert_eq!(redirect(&own, "https", "ondura.example.com", "/auth", "return=x").as_deref(), Some("https://login.ondura.example.com/?return=x"));
        for ok in ["/mail/calendar", "https://files.ondura.example.com/12", "https://ondura.example.com:8443/tasks?x=1#y"] {
            assert_eq!(safe_return(&c, ok).as_deref(), Some(ok), "{ok}");
        }
        for no in ["//evil.example/x", "https://evil.example/", "https://ondura.example.com@evil.example/", "javascript:alert(1)", "https://ondura.example.com.evil.example/", "/\t/evil.example", "/\n//evil.example", "/\\evil.example", "/mail\\..\\x", "https://ondura.example.com\\@evil.example"] {
            assert_eq!(safe_return(&c, no), None, "{no}");
        }
    }

    #[test]
    fn app_pages() {
        let c = cfg();
        assert!(serves_app(&c, "files.ondura.example.com", "/"));
        assert!(serves_app(&c, "files.ondura.example.com", "/12"));
        assert!(serves_app(&c, "mail.ondura.example.com", "/calendar"));
        assert!(serves_app(&c, "mail.ondura.example.com", "/apix"));
        assert!(!serves_app(&c, "files.ondura.example.com", "/mail/api/me"));
        assert!(!serves_app(&c, "files.ondura.example.com", "/api/v1/me"));
        assert!(!serves_app(&c, "files.ondura.example.com", "/collab/ws"));
        assert!(!serves_app(&c, "files.ondura.example.com", "/.well-known/acme-challenge/x"));
        assert!(!serves_app(&c, "files.ondura.example.com", "/status.php"));
        assert!(!serves_app(&c, "ondura.example.com", "/12"));
    }

    #[test]
    fn known_hosts() {
        let mut c = cfg();
        let local = |d: &str| Ok(d == "example.com");
        // Off: everything, as before.
        assert!(c.host_allowed("1.2.3.4", local).unwrap());
        c.http.only_known_hosts = true;
        c.http.extra_hosts = vec!["old.example.net".into()];
        for ok in ["ondura.example.com", "ONDURA.example.com:443", "files.ondura.example.com", "autodiscover.example.com", "old.example.net", "localhost:8080", "127.0.0.1", "[::1]:443"] {
            assert!(c.host_allowed(ok, local).unwrap(), "{ok}");
        }
        for no in ["1.2.3.4", "1.2.3.4:443", "evil.example.org", "autodiscover.example.org", "", "[2001:db8::1]", "tasks.ondura.example.com"] {
            assert!(!c.host_allowed(no, local).unwrap(), "{no}");
        }
        // Without an answer from the database it is neither.
        assert!(c.host_allowed("autodiscover.example.com", |_| anyhow::bail!("away")).is_err());
    }

    #[test]
    fn cookie_domain_and_hosts() {
        let c = cfg();
        assert_eq!(c.cookie_domain().as_deref(), Some("ondura.example.com"));
        assert_eq!(c.app_of_host("Files.Ondura.Example.com:443"), Some("files"));
        assert!(c.is_own_host("ondura.example.com:80"));
        let mut siblings = c.clone();
        siblings.http.apps.insert("files".into(), "files.example.com".into());
        assert_eq!(siblings.cookie_domain().as_deref(), Some("example.com"));
        let mut apart = c.clone();
        apart.http.apps.insert("files".into(), "files.example.org".into());
        assert_eq!(apart.cookie_domain(), None);
        let plain: Config = toml::from_str("hostname = \"ondura.example.com\"").unwrap();
        assert_eq!(plain.cookie_domain(), None);
        assert!(meta(&c).unwrap().contains("&quot;files&quot;:&quot;files.ondura.example.com&quot;"));
    }
}
