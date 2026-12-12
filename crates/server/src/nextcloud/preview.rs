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
use axum::response::{IntoResponse, Response};

use super::{form_value, pct_decode, shares};
use crate::app::Shared;
use crate::store::User;

const PREVIEW: &str = "/index.php/core/preview";
const PREVIEW_PNG: &str = "/index.php/core/preview.png";
const THUMBNAIL: &str = "/index.php/apps/files/api/v1/thumbnail/";

pub(super) fn is_preview_path(p: &str) -> bool {
    p == PREVIEW || p == PREVIEW_PNG || p.starts_with(THUMBNAIL)
}

pub(super) async fn handle(app: &Shared, user: &User, path: &str, query: &str) -> Response {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let num = |k: &str| form_value(query, k).and_then(|v| v.parse::<u32>().ok());
    let (item, want) = if let Some(rest) = path.strip_prefix(THUMBNAIL) {
        // <w>/<h>/<path of the file>
        let mut parts = rest.splitn(3, '/');
        let w = parts.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(256);
        let h = parts.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(256);
        let file: String = parts.next().unwrap_or("").split('/').map(pct_decode).collect::<Vec<_>>().join("/");
        (shares::item_at(app, user, &file), w.max(h))
    } else {
        let want = num("x").unwrap_or(256).max(num("y").unwrap_or(256));
        let item = match form_value(query, "fileId").and_then(|v| v.parse::<i64>().ok()) {
            Some(id) => app.store.drive_item(id).ok().flatten(),
            None => form_value(query, "file").and_then(|f| shares::item_at(app, user, &f)),
        };
        (item, want)
    };
    // Only what the account may open, and not from the recycle bin.
    let Some(it) = item.and_then(|it| crate::webmail::drive_api::can_open(app, user, it.id)) else { return not_found() };
    if it.kind != "file" {
        return not_found();
    }
    let source = crate::webmail::drive_api::file_path(app, it.drive_id, it.id);
    let made = if crate::thumbs::is_image(&it.content_type, &it.name) {
        crate::thumbs::image_preview(app, &it, &source, want.clamp(16, 4096)).await
    } else {
        crate::thumbs::thumbnail(app, &it, &source).await
    };
    let Some((file, ct)) = made else { return not_found() };
    let Ok(data) = std::fs::read(&file) else { return not_found() };
    let mut r = (StatusCode::OK, data).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}-{}-{want}\"", it.id, it.updated)) {
        h.insert(header::ETAG, v);
    }
    // An SVG preview (Office files) never runs script in this origin.
    h.insert("Content-Security-Policy", HeaderValue::from_static("sandbox; default-src 'none'; style-src 'unsafe-inline'"));
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    r
}
