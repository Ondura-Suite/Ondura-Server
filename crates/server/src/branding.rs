//! The organization's own branding: a name and a logo in place of
//! "Ondura" and the Ondura logo, in the web app, the Admin Center and on
//! their sign-in pages. Set by an admin under *Settings → Branding*.
//!
//! The name is a setting (`brand_name`); the logo is kept in the `meta`
//! table as `<content type>;<base64>`. Both pages carry the name in a
//! `<meta name="ondura-brand">` tag; the logo is served at the usual
//! `/mail/logo.svg` and `/admin/logo.svg` (whatever its type).

use axum::http::{HeaderValue, header};
use axum::response::Response;
use base64::Engine;



/// The `meta` key of the logo.
const LOGO_KEY: &str = "branding.logo";
/// Largest logo accepted.
pub const MAX_LOGO: usize = 512 * 1024;
/// The name shown when none is set.
pub const DEFAULT_NAME: &str = "Ondura";

/// Colours an admin can make the default: as the system, light, dark.
pub const THEMES: &[&str] = &["", "light", "dark"];

/// The organization's default look for people who haven't chosen their own:
/// colours (`""`, `light`, `dark`) and accent colour (`""` = Ondura blue).
/// A person's own choice in the web app's settings wins; there `""` means
/// "the default", `system` and `blue` the explicit choices.
pub fn look(app: &crate::app::App) -> (String, String) {
    let s = app.settings.read().unwrap_or_else(|e| e.into_inner());
    (s.default_theme.clone().unwrap_or_default(), s.default_accent.clone().unwrap_or_default())
}

/// The name shown in place of "Ondura".
/// The organisation as people should read it: the brand name an admin set,
/// else the server's host name.
pub fn org_name(app: &crate::app::App) -> String {
    app.brand_name().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| app.cfg.hostname.clone())
}

pub fn name(app: &crate::app::App) -> String {
    app.brand_name().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| DEFAULT_NAME.to_string())
}

/// A name an admin entered, cleaned; an error says what is wrong.
pub fn clean_name(name: &str) -> anyhow::Result<String> {
    let n: String = name.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
    if n.chars().count() > 40 {
        anyhow::bail!("Use at most 40 characters for the name.");
    }
    Ok(n)
}

/// The image type of `data`, judged by its content: PNG, JPEG, WebP, GIF or SVG.
pub fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        let head = String::from_utf8_lossy(&data[..data.len().min(2048)]).to_ascii_lowercase();
        head.contains("<svg").then_some("image/svg+xml")
    }
}

/// The custom logo: content type and bytes.
pub fn logo(app: &crate::app::App) -> Option<(String, Vec<u8>)> {
    let v = app.store.get_meta(LOGO_KEY).ok().flatten()?;
    let (ty, b64) = v.split_once(';')?;
    let data = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    Some((ty.to_string(), data))
}

/// Store a new logo; an error says what is wrong with it.
pub fn set_logo(app: &crate::app::App, data: &[u8]) -> anyhow::Result<&'static str> {
    if data.is_empty() || data.len() > MAX_LOGO {
        anyhow::bail!("The logo must be an image of at most 512 KB.");
    }
    let Some(ty) = image_type(data) else { anyhow::bail!("Use a PNG, JPEG, WebP, GIF or SVG image.") };
    app.store.set_meta(LOGO_KEY, &format!("{ty};{}", base64::engine::general_purpose::STANDARD.encode(data)))?;
    Ok(ty)
}

/// Go back to the Ondura logo.
pub fn remove_logo(app: &crate::app::App) -> anyhow::Result<()> {
    app.store.set_meta(LOGO_KEY, "")
}

/// The logo to show: the custom one, or `default` (the Ondura logo). An
/// uploaded SVG can't run scripts, even when opened on its own.
pub fn logo_response(app: &crate::app::App, default: &'static str) -> Response {
    let (ty, body): (String, Vec<u8>) = logo(app).unwrap_or_else(|| ("image/svg+xml".into(), default.as_bytes().to_vec()));
    picture_response(&ty, body, "no-cache")
}

/// A picture of the page's own. Opened on its own, an SVG can't run scripts.
pub fn picture_response(ty: &str, body: impl Into<axum::body::Body>, cache: &'static str) -> Response {
    let mut r = Response::new(body.into());
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ty).unwrap_or(HeaderValue::from_static("image/svg+xml")));
    h.insert("Content-Security-Policy", HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    r
}

/// `page` with the brand name put in: the `<meta name="ondura-brand">` tag
/// the scripts read, and the title; plus the default look as
/// `<meta name="ondura-look" content="theme;accent">` for the first paint.
pub fn page(app: &crate::app::App, page: &str) -> String {
    let name = name(app);
    let esc = name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    // Both come from fixed lists, so they need no escaping.
    let (theme, accent) = look(app);
    let mut out = page.replacen(
        "<head>\n",
        &format!("<head>\n<meta name=\"ondura-brand\" content=\"{esc}\">\n<meta name=\"ondura-look\" content=\"{theme};{accent}\">\n"),
        1,
    );
    if name != DEFAULT_NAME {
        out = out.replacen("<title>Ondura Server – Admin Center</title>", &format!("<title>{esc} – Admin Center</title>"), 1).replacen("<title>Ondura</title>", &format!("<title>{esc}</title>"), 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_images() {
        assert_eq!(clean_name("  Contoso\n ").unwrap(), "Contoso");
        assert!(clean_name(&"x".repeat(41)).is_err());
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(image_type(b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>"), Some("image/svg+xml"));
        assert_eq!(image_type(b"<html>"), None);
    }

    #[test]
    fn logo_and_page() {
        let (app, _) = crate::app::App::test();
        assert!(logo(&app).is_none());
        assert_eq!(set_logo(&app, b"\x89PNG\r\n\x1a\nabc").unwrap(), "image/png");
        assert_eq!(logo(&app).unwrap().0, "image/png");
        assert!(set_logo(&app, b"hello").is_err());
        remove_logo(&app).unwrap();
        assert!(logo(&app).is_none());
        let html = "<!doctype html>\n<head>\n<title>Ondura</title>";
        assert!(page(&app, html).contains("content=\"Ondura\""));
        app.update_settings(&crate::app::SettingsOverrides { brand_name: Some("Contoso <IT>".into()), ..Default::default() }).unwrap();
        let p = page(&app, html);
        assert!(p.contains("content=\"Contoso &lt;IT&gt;\"") && p.contains("<title>Contoso &lt;IT&gt;</title>"), "{p}");
        assert!(p.contains("<meta name=\"ondura-look\" content=\";\">"), "{p}");
        app.update_settings(&crate::app::SettingsOverrides { default_theme: Some("dark".into()), default_accent: Some("teal".into()), ..Default::default() }).unwrap();
        assert_eq!(look(&app), ("dark".to_string(), "teal".to_string()));
        assert!(page(&app, html).contains("<meta name=\"ondura-look\" content=\"dark;teal\">"));
    }
}
