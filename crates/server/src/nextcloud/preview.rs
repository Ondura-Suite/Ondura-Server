//! Preview pictures the way Nextcloud serves them, so the apps show
//! thumbnails in lists, the photo grid and the desktop client's dialogs.
//!
//! - `GET /index.php/core/preview?fileId=<id>&x=<w>&y=<h>` (current apps)
//! - `GET /index.php/core/preview.png?file=<path>&x=<w>&y=<h>` (by path)
//! - `GET /index.php/apps/files/api/v1/thumbnail/<w>/<h>/<path>` (older apps)
//!
//! Pictures are scaled down by the server ([`crate::thumbs::image_preview`]);
//! PDF and Office files get the preview the web app shows. Anything else is
//! `404`, and the apps show the file type's icon.

use axum::http::{header, HeaderValue, StatusCode};

use super::webdav::{names, Answer, Ctx};
use super::{form_value, shares, DAV_FILES};
use crate::app::Shared;
use crate::cloud::Item;
use crate::store::User;

const PREVIEW: &str = "/index.php/core/preview";
const PREVIEW_PNG: &str = "/index.php/core/preview.png";
const THUMBNAIL: &str = "/index.php/apps/files/api/v1/thumbnail/";

pub(super) fn is_preview_path(p: &str) -> bool {
    p == PREVIEW || p == PREVIEW_PNG || p.starts_with(THUMBNAIL)
}

/// The file a request is about, and how large its picture is to be. Only what the
/// account may open, and not from the recycle bin.
fn wanted(app: &Shared, user: &User, path: &str, query: &str) -> Answer<(Item, u32)> {
    let c = Ctx::new(app, user, DAV_FILES)?;
    let size = |v: Option<&str>| v.and_then(|v| v.parse::<u32>().ok()).unwrap_or(256);
    let (it, want) = if let Some(rest) = path.strip_prefix(THUMBNAIL) {
        // <w>/<h>/<path of the file>
        let mut parts = rest.splitn(3, '/');
        let want = size(parts.next()).max(size(parts.next()));
        (shares::item_at(&c, &names(parts.next().unwrap_or("")))?, want)
    } else {
        let want = size(form_value(query, "x").as_deref()).max(size(form_value(query, "y").as_deref()));
        let it = match (form_value(query, "fileId").and_then(|v| v.parse().ok()), form_value(query, "file")) {
            (Some(id), _) => c.open(id)?,
            (None, Some(file)) => shares::item_at(&c, &file)?,
            _ => return Err(StatusCode::NOT_FOUND.into()),
        };
        (it, want)
    };
    if it.kind != "file" {
        return Err(StatusCode::NOT_FOUND.into());
    }
    Ok((it, want.clamp(16, 4096)))
}

pub(super) async fn handle(app: &Shared, user: &User, path: &str, query: &str) -> Answer {
    let (it, want) = crate::blocking(|| wanted(app, user, path, query))?;
    let source = crate::webmail::drive_api::file_path(app, it.drive_id, it.id);
    let made = if crate::thumbs::is_image(&it.content_type, &it.name) {
        crate::thumbs::image_preview(app, &it, &source, want).await
    } else {
        crate::thumbs::thumbnail(app, &it, &source).await
    };
    let (file, kind) = made.ok_or(StatusCode::NOT_FOUND)?;
    let mut r = crate::filebody::answer(&file).ok_or(StatusCode::NOT_FOUND)?;
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}-{}-{want}\"", it.id, it.mark)) {
        h.insert(header::ETAG, v);
    }
    // An SVG preview (Office files) never runs script in this origin.
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    Ok(r)
}
