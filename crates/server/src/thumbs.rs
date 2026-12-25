//! Preview pictures (thumbnails) of pictures, PDF and Office files in Files.
//!
//! Pictures (JPEG, PNG, GIF, WebP, BMP) are scaled down in the server
//! itself; HEIC/HEIF and AVIF photos are decoded with libheif's `heif-dec`
//! and videos get a frame from `ffmpeg` (both optional). The tiles in Files,
//! the picture galleries of sites and the Nextcloud preview endpoint use them,
//! so that a list of photos doesn't load the photos themselves.
//!
//! PDFs are rendered with `pdftoppm` (poppler-utils, optional). Office and
//! OpenDocument files need nothing outside the server: a drawing of the first
//! page from their text, or the picture the file carries (`officeprev`).
//!
//! Results are cached under `<data_dir>/thumbs/<item>-<mark>.<png|jpg|svg>`;
//! a failed attempt leaves a `.fail` marker so it isn't retried until the
//! file changes.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::app::Shared;
use crate::cloud::Item;
use crate::services::Tries;

/// Width of the longer side of a preview, in pixels.
const SIZE: u32 = 480;
/// Largest file rendered (bigger ones keep their icon).
const MAX_SOURCE: u64 = 100 * 1024 * 1024;

/// What kind of preview a file can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Pdf,
    Office,
}

const OFFICE_EXT: &[&str] = &["docx", "odt", "rtf", "xlsx", "ods", "pptx", "odp", "whiteboard"];

/// The kind of preview for a file, by its type and name.
pub fn source(content_type: &str, name: &str) -> Option<Source> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if content_type.eq_ignore_ascii_case("application/pdf") || ext == "pdf" {
        return Some(Source::Pdf);
    }
    OFFICE_EXT.contains(&ext.as_str()).then_some(Source::Office)
}

fn tool_available(cmd: &str, arg: &str) -> bool {
    std::process::Command::new(cmd).arg(arg).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok()
}

pub(crate) fn have_pdftoppm() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| tool_available("pdftoppm", "-v"))
}

/// Whether this server can make a preview for files of this kind.
pub fn supported(_app: &Shared, s: Source) -> bool {
    match s {
        Source::Pdf => have_pdftoppm(),
        Source::Office => true,
    }
}

const CACHE_EXT: [(&str, &str); 3] = [("png", "image/png"), ("jpg", "image/jpeg"), ("svg", "image/svg+xml")];

pub(crate) fn limiter() -> &'static Semaphore {
    static S: OnceLock<Semaphore> = OnceLock::new();
    S.get_or_init(|| Semaphore::new(2))
}

fn cache_dir(app: &Shared) -> PathBuf {
    app.cfg.data_dir.join("thumbs")
}

/// The cached preview of an item (file and content type), made now if
/// needed. `None` when the file has no preview (unsupported type or tool, or
/// rendering failed).
pub async fn thumbnail(app: &Shared, it: &Item, source_file: &Path) -> Option<(PathBuf, &'static str)> {
    let kind = source(&it.content_type, &it.name)?;
    if it.kind != "file" || !supported(app, kind) {
        return None;
    }
    let dir = cache_dir(app);
    let cached = || CACHE_EXT.iter().map(|(ext, ct)| (dir.join(format!("{}-{}.{ext}", it.id, it.mark)), *ct)).find(|(p, _)| p.exists());
    let fail = dir.join(format!("{}-{}.fail", it.id, it.mark));
    if let Some(hit) = cached() {
        return Some(hit);
    }
    if fail.exists() || std::fs::metadata(source_file).map(|m| m.len() > MAX_SOURCE).unwrap_or(true) {
        return None;
    }
    let _permit = limiter().acquire().await.ok()?;
    if let Some(hit) = cached() {
        return Some(hit);
    }
    std::fs::create_dir_all(&dir).ok()?;
    let Some(_tries) = Tries::start(&app.cfg.data_dir, &format!("preview-{}-{}", it.id, it.mark)) else {
        let _ = std::fs::write(&fail, b"");
        return None;
    };
    let png = dir.join(format!("{}-{}.png", it.id, it.mark));
    let mut ok = false;
    if kind == Source::Pdf {
        ok = render_pdf(source_file, &png).await;
    } else {
        let ext = it.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        let data = std::fs::read(source_file).ok()?;
        let pic = tokio::task::spawn_blocking(move || crate::officejob::preview(&ext, &data)).await.ok().flatten();
        if let Some((content_type, pic)) = pic {
            let ext = CACHE_EXT.iter().find(|(_, ct)| *ct == content_type).map(|(e, _)| *e).unwrap_or("png");
            ok = std::fs::write(dir.join(format!("{}-{}.{ext}", it.id, it.mark)), &pic).is_ok();
        }
    }
    let made = cached();
    // Earlier versions of this item's preview are no longer needed.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let prefix = format!("{}-", it.id);
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && made.as_ref().is_none_or(|(p, _)| e.path() != *p) && e.path() != fail {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    if ok && made.is_some() {
        made
    } else {
        let _ = std::fs::write(&fail, b"");
        None
    }
}

/// Picture types this server can scale down itself (no outside programs).
const IMAGE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp", "image/bmp"];
/// HEIF pictures (iPhone photos) and AVIF, decoded with libheif's
/// `heif-dec` (`heif-convert` before libheif 1.18), optional.
const HEIF_TYPES: &[&str] = &["image/heic", "image/heif", "image/heic-sequence", "image/heif-sequence", "image/avif"];
/// Largest picture scaled down (bigger ones keep their icon). Videos have no
/// limit: only the frame that is shown is read.
const MAX_IMAGE: u64 = 60 * 1024 * 1024;
/// The sizes picture previews are made in: small for lists, middle for the
/// tiles in Files, large for a picture looked at on its own.
const IMAGE_SIZES: [u32; 3] = [256, 512, 1024];

/// What a picture preview is made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// A picture the server decodes itself.
    Image,
    /// A HEIF/HEIC or AVIF picture (`heif-dec`).
    Heif,
    /// A video: a frame from its first seconds (`ffmpeg`).
    Video,
}

/// The kind of picture preview a file can have, by its type and name,
/// whether or not the tool it needs is there.
pub fn picture_kind(content_type: &str, name: &str) -> Option<Picture> {
    let ct = crate::cloud::effective_type(name, content_type.to_string()).to_ascii_lowercase();
    if IMAGE_TYPES.contains(&ct.as_str()) {
        Some(Picture::Image)
    } else if HEIF_TYPES.contains(&ct.as_str()) {
        Some(Picture::Heif)
    } else if ct.starts_with("video/") {
        Some(Picture::Video)
    } else {
        None
    }
}

/// libheif's command-line decoder, if one is installed.
fn heif_tool() -> Option<&'static str> {
    static V: OnceLock<Option<&'static str>> = OnceLock::new();
    *V.get_or_init(|| ["heif-dec", "heif-convert"].into_iter().find(|c| tool_available(c, "--version")))
}

pub(crate) fn have_ffmpeg() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| tool_available("ffmpeg", "-version"))
}

/// Longer side of the picture previews in the web app's tiles (sharp on
/// screens with twice the pixels).
pub const TILE: u32 = 512;

/// Whether this server can make picture previews of this kind.
pub fn picture_supported(kind: Picture) -> bool {
    match kind {
        Picture::Image => true,
        Picture::Heif => heif_tool().is_some(),
        Picture::Video => have_ffmpeg(),
    }
}

/// Whether a file is a picture or video this server can make previews of.
pub fn is_image(content_type: &str, name: &str) -> bool {
    picture_kind(content_type, name).is_some_and(picture_supported)
}

/// Whether a file has a preview at all: a picture or video, or a PDF or
/// Office file this server can render.
pub fn has_preview(app: &Shared, it: &Item) -> bool {
    it.kind == "file" && (is_image(&it.content_type, &it.name) || source(&it.content_type, &it.name).is_some_and(|s| supported(app, s)))
}

/// A scaled-down picture of a picture or video whose longer side is at most
/// `want` pixels (rounded up to one of the fixed sizes), turned upright by
/// its orientation. Cached as `<item>-<mark>-<size>.<jpg|png>` next to
/// the other previews.
pub async fn image_preview(app: &Shared, it: &Item, source_file: &Path, want: u32) -> Option<(PathBuf, &'static str)> {
    let kind = picture_kind(&it.content_type, &it.name)?;
    if it.kind != "file" || !picture_supported(kind) {
        return None;
    }
    let size = IMAGE_SIZES.iter().copied().find(|s| *s >= want).unwrap_or(IMAGE_SIZES[IMAGE_SIZES.len() - 1]);
    let dir = cache_dir(app);
    let base = format!("{}-{}-{size}", it.id, it.mark);
    let cached = || [("jpg", "image/jpeg"), ("png", "image/png")].into_iter().map(|(ext, ct)| (dir.join(format!("{base}.{ext}")), ct)).find(|(p, _)| p.exists());
    let fail = dir.join(format!("{base}.fail"));
    if let Some(hit) = cached() {
        return Some(hit);
    }
    let too_big = kind != Picture::Video && std::fs::metadata(source_file).map(|m| m.len() > MAX_IMAGE).unwrap_or(true);
    if fail.exists() || too_big || !source_file.exists() {
        return None;
    }
    let _permit = limiter().acquire().await.ok()?;
    if let Some(hit) = cached() {
        return Some(hit);
    }
    std::fs::create_dir_all(&dir).ok()?;
    let Some(_tries) = Tries::start(&app.cfg.data_dir, &format!("preview-{base}")) else {
        let _ = std::fs::write(&fail, b"");
        return None;
    };
    // HEIF and videos are first turned into a full-size picture by the
    // outside program, in a private temporary directory.
    let tmp = std::env::temp_dir().join(format!("ondura-thumb-{}-{}", it.id, uuid::Uuid::new_v4().simple()));
    let decoded = match kind {
        Picture::Image => Some(source_file.to_path_buf()),
        Picture::Heif => decode_heif(source_file, &tmp).await,
        Picture::Video => video_frame(source_file, &tmp).await,
    };
    let made = match decoded {
        Some(src) => tokio::task::spawn_blocking(move || scale_image(&src, size)).await.ok().flatten(),
        None => None,
    };
    let _ = std::fs::remove_dir_all(&tmp);
    let Some((data, alpha)) = made else {
        let _ = std::fs::write(&fail, b"");
        return None;
    };
    let (ext, ct) = if alpha { ("png", "image/png") } else { ("jpg", "image/jpeg") };
    let out = dir.join(format!("{base}.{ext}"));
    std::fs::write(&out, data).ok()?;
    // Previews of earlier contents of this file are no longer needed.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let prefix = format!("{}-", it.id);
        let current = format!("{}-{}-", it.id, it.mark);
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && !name.starts_with(&current) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    Some((out, ct))
}

/// Longer side of the previews of pictures in chats (shown up to 320 px wide,
/// sharp on screens with twice the pixels).
const CHAT_SIZE: u32 = 640;
/// Pictures up to this size are sent as they are.
const CHAT_SMALL: u64 = 64 * 1024;

/// Where the preview of a chat picture is kept (next to the picture), and the
/// marker that there is none.
fn chat_preview_paths(picture: &Path) -> [(PathBuf, &'static str); 3] {
    [("thumb.jpg", "image/jpeg"), ("thumb.png", "image/png"), ("thumb.none", "")].map(|(ext, ct)| (picture.with_extension(ext), ct))
}

/// A small version of a picture sent in a chat, made now if needed. `None`
/// when the picture itself should be shown: it is small already, it moves
/// (GIF, animated WebP and PNG), or it can't be scaled down.
pub async fn chat_preview(app: &Shared, picture: &Path, content_type: &str) -> Option<(PathBuf, &'static str)> {
    if !["image/jpeg", "image/png", "image/webp"].contains(&content_type) {
        return None;
    }
    let len = std::fs::metadata(picture).ok()?.len();
    if len <= CHAT_SMALL || len > MAX_IMAGE {
        return None;
    }
    let [jpg, png, none] = chat_preview_paths(picture);
    let cached = || [&jpg, &png].into_iter().find(|(p, _)| p.exists()).cloned();
    if let Some(hit) = cached() {
        return Some(hit);
    }
    if none.0.exists() {
        return None;
    }
    let _permit = limiter().acquire().await.ok()?;
    if let Some(hit) = cached() {
        return Some(hit);
    }
    let name = |p: Option<&Path>| p.and_then(Path::file_name).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tries = Tries::start(&app.cfg.data_dir, &format!("chat-preview-{}-{}", name(picture.parent()), name(Some(picture))));
    let made = match tries {
        Some(_tries) => {
            let src = picture.to_path_buf();
            tokio::task::spawn_blocking(move || if moves(&src) { None } else { scale_image(&src, CHAT_SIZE) }).await.ok().flatten()
        }
        None => None,
    };
    let Some((data, alpha)) = made.filter(|(d, _)| (d.len() as u64) < len) else {
        let _ = std::fs::write(&none.0, b"");
        return None;
    };
    let out = if alpha { png } else { jpg };
    // Written aside first: a picture asked for meanwhile is never half there.
    let part = picture.with_extension("thumb.part");
    std::fs::write(&part, data).and_then(|_| std::fs::rename(&part, &out.0)).ok()?;
    Some(out)
}

/// Remove the preview of a chat picture (when the picture is removed).
pub fn forget_chat_preview(picture: &Path) {
    for (p, _) in chat_preview_paths(picture) {
        let _ = std::fs::remove_file(p);
    }
}

/// The preview of a document in the archive (see `dms`): the first page of a
/// PDF, or a small version of the picture it is. Made once and kept as
/// `<kept>.png` or `<kept>.jpg`, since a document's file never changes; what
/// can't be made isn't tried again (`<kept>.none`).
pub async fn document_preview(app: &Shared, source: &Path, kept: &Path, pdf: bool) -> Option<(PathBuf, &'static str)> {
    let [png, jpg, none, part] = DOCUMENT_PREVIEW.map(|ext| kept.with_extension(ext));
    let made = || [(&png, "image/png"), (&jpg, "image/jpeg")].into_iter().find(|(p, _)| p.exists()).map(|(p, ct)| (p.clone(), ct));
    if let Some(hit) = made() {
        return Some(hit);
    }
    if none.exists() || (pdf && !have_pdftoppm()) || !std::fs::metadata(source).is_ok_and(|m| m.len() <= MAX_SOURCE) {
        return None;
    }
    let _permit = limiter().acquire().await.ok()?;
    if let Some(hit) = made() {
        return Some(hit);
    }
    std::fs::create_dir_all(kept.parent()?).ok()?;
    let tries = Tries::start(&app.cfg.data_dir, &format!("document-preview-{}", kept.file_name()?.to_string_lossy()));
    // Written aside first: a preview asked for meanwhile is never half there.
    let out = if tries.is_none() {
        None
    } else if pdf {
        render_pdf(source, &part).await.then_some(&png)
    } else {
        let src = source.to_path_buf();
        let small = tokio::task::spawn_blocking(move || scale_image(&src, SIZE)).await.ok().flatten();
        small.filter(|(data, _)| std::fs::write(&part, data).is_ok()).map(|(_, alpha)| if alpha { &png } else { &jpg })
    };
    if out.is_none_or(|to| std::fs::rename(&part, to).is_err()) {
        let _ = std::fs::write(&none, b"");
    }
    if !source.exists() {
        // Deleted for good meanwhile: nothing of it stays.
        forget_document_preview(kept);
    }
    made()
}

/// The files of a document's preview, by their extensions; the last is what
/// is being made.
const DOCUMENT_PREVIEW: [&str; 4] = ["png", "jpg", "none", "part"];

/// Remove the preview of a document (when it is deleted for good).
pub fn forget_document_preview(kept: &Path) {
    // `fail`: what an earlier version noted.
    for ext in DOCUMENT_PREVIEW.into_iter().chain(["fail"]) {
        let _ = std::fs::remove_file(kept.with_extension(ext));
    }
}

/// Whether a WebP or PNG picture is animated.
fn moves(src: &Path) -> bool {
    let webp = || image::codecs::webp::WebPDecoder::new(std::io::BufReader::new(std::fs::File::open(src).ok()?)).ok();
    webp().is_some_and(|d| d.has_animation()) || open_png(src).is_some_and(|d| d.is_apng().unwrap_or(false))
}

/// What a PNG says about itself. Opening one unpacks its colour profile, as
/// a rule a few kilobytes: without a limit it would take whatever the file
/// makes of it.
fn open_png(src: &Path) -> Option<image::codecs::png::PngDecoder<std::io::BufReader<std::fs::File>>> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(16 * 1024 * 1024);
    image::codecs::png::PngDecoder::with_limits(std::io::BufReader::new(std::fs::File::open(src).ok()?), limits).ok()
}

/// Decode a HEIF/AVIF picture (its primary image, rotated as stored) to a
/// PNG in `tmp`.
async fn decode_heif(src: &Path, tmp: &Path) -> Option<PathBuf> {
    let tool = heif_tool()?;
    std::fs::create_dir_all(tmp).ok()?;
    let out = tmp.join("picture.png");
    let mut c = Command::from(crate::sandbox::command(tool, &[src], &[tmp]));
    c.arg(src).arg(&out);
    (run(&mut c, Duration::from_secs(30)).await && out.exists()).then_some(out)
}

/// A frame of a video, one second in (the very first frame of a video that
/// is shorter, or when that fails), as a JPEG in `tmp`. ffmpeg turns it
/// upright by the video's rotation.
async fn video_frame(src: &Path, tmp: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(tmp).ok()?;
    let out = tmp.join("frame.jpg");
    for at in ["1", "0"] {
        let mut c = Command::from(crate::sandbox::command("ffmpeg", &[src], &[tmp]));
        // Local files only: a file that is really a playlist or a stream
        // description must not make ffmpeg open network addresses.
        // For one frame two threads do; each has pictures of its own in memory.
        c.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-protocol_whitelist", "file", "-threads", "2", "-ss", at, "-i"])
            .arg(src)
            .args(["-frames:v", "1", "-vf", "scale='min(1024,iw)':-2", "-q:v", "3", "-f", "image2"])
            .arg(&out);
        if run(&mut c, Duration::from_secs(30)).await && std::fs::metadata(&out).is_ok_and(|m| m.len() > 0) {
            return Some(out);
        }
    }
    None
}

/// Decode a picture, turn it upright and scale it to fit `size`. Returns the
/// encoded preview (PNG when the picture has transparency, JPEG otherwise).
fn scale_image(src: &Path, size: u32) -> Option<(Vec<u8>, bool)> {
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::open(src).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    // Decoding sets aside what the picture says it takes, however few bytes
    // it has: at most half a gigabyte.
    image::Limits::default().reserve(decoder.total_bytes()).ok()?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let img = image::DynamicImage::from_decoder(decoder).ok()?;
    let mut small = if img.width() > size || img.height() > size { img.thumbnail(size, size) } else { img };
    small.apply_orientation(orientation);
    let mut out = std::io::Cursor::new(Vec::new());
    if small.color().has_alpha() {
        small.write_to(&mut out, image::ImageFormat::Png).ok()?;
        Some((out.into_inner(), true))
    } else {
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
        small.to_rgb8().write_with_encoder(enc).ok()?;
        Some((out.into_inner(), false))
    }
}

/// Remove an item's cached previews (when it is deleted for good).
pub fn forget(app: &Shared, item_id: i64) {
    let Ok(entries) = std::fs::read_dir(cache_dir(app)) else { return };
    let prefix = format!("{item_id}-");
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

async fn run(cmd: &mut Command, limit: Duration) -> bool {
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    match cmd.spawn() {
        Ok(mut child) => matches!(tokio::time::timeout(limit, child.wait()).await, Ok(Ok(s)) if s.success()),
        Err(_) => false,
    }
}

async fn render_pdf(source_file: &Path, png: &Path) -> bool {
    // Work in a private temporary directory.
    let tmp = std::env::temp_dir().join(format!("ondura-thumb-{}", uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&tmp).is_err() {
        return false;
    }
    let out = tmp.join("page");
    let mut c = Command::from(crate::sandbox::command("pdftoppm", &[source_file], &[&tmp]));
    c.args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to", &SIZE.to_string()]).arg(source_file).arg(&out);
    let ok = run(&mut c, Duration::from_secs(20)).await
        && std::fs::rename(tmp.join("page.png"), png).or_else(|_| std::fs::copy(tmp.join("page.png"), png).map(|_| ())).is_ok();
    let _ = std::fs::remove_dir_all(&tmp);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG of this many pixels a side, with further chunks before the
    /// (empty) picture.
    fn png(side: u32, more: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let crc = |b: &[u8]| {
            let mut c = !0u32;
            for x in b {
                c ^= u32::from(*x);
                for _ in 0..8 {
                    c = if c & 1 == 1 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
                }
            }
            !c
        };
        let chunk = |kind: &[u8], data: &[u8]| {
            let body = [kind, data].concat();
            [&(data.len() as u32).to_be_bytes()[..], &body, &crc(&body).to_be_bytes()].concat()
        };
        let head = [&side.to_be_bytes()[..], &side.to_be_bytes(), &[16, 6, 0, 0, 0]].concat();
        let mut out = [b"\x89PNG\r\n\x1a\n".to_vec(), chunk(b"IHDR", &head)].concat();
        for (kind, data) in more {
            out.extend(chunk(&kind[..], data));
        }
        [out, chunk(b"IDAT", &[0x78, 0x9c, 3, 0, 0, 0, 0, 1]), chunk(b"IEND", b"")].concat()
    }

    /// `258 * n + 1` zero bytes, packed as tightly as a PNG allows.
    fn packed_zeros(n: usize) -> Vec<u8> {
        let mut bits = vec![true, true, false];
        let mut code = |v: u32, n: u32| bits.extend((0..n).rev().map(|i| v >> i & 1 == 1));
        code(0x30, 8);
        for _ in 0..n {
            // 258 more of the byte before.
            code(0b1100_0101, 8);
            code(0, 5);
        }
        code(0, 7);
        let packed = bits.chunks(8).map(|c| c.iter().enumerate().map(|(i, b)| u8::from(*b) << i).sum());
        let sum = ((258 * n + 1) % 65521) as u32;
        [0x78, 0x9c].into_iter().chain(packed).chain((sum << 16 | 1).to_be_bytes()).collect()
    }

    /// Looking whether a picture moves unpacks no more than a few megabytes
    /// of its colour profile, however tightly that is packed.
    #[test]
    fn a_picture_that_moves() {
        let dir = std::env::temp_dir().join(format!("ondura-moves-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let look = |more: &[(&[u8; 4], Vec<u8>)]| {
            let p = dir.join("p.png");
            std::fs::write(&p, png(8, more)).unwrap();
            let profile = image::ImageDecoder::icc_profile(&mut open_png(&p).unwrap()).unwrap();
            (moves(&p), profile.map_or(0, |p| p.len()))
        };
        let frames = (b"acTL", [2u32.to_be_bytes(), 0u32.to_be_bytes()].concat());
        let profile = |n: usize| (b"iCCP", [&b"p\0\0"[..], &packed_zeros(n)].concat());
        assert_eq!(look(&[]), (false, 0));
        assert_eq!(look(std::slice::from_ref(&frames)), (true, 0));
        assert_eq!(look(&[frames.clone(), profile(400)]), (true, 258 * 400 + 1));
        assert_eq!(look(&[frames, profile(80_000)]), (true, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A picture says in a few bytes how large it is. What it takes to
    /// decode it is looked at first: memory that can't be had ends the
    /// server, not only the preview.
    #[test]
    fn huge_pictures_have_no_preview() {
        let gif = b"GIF89a\xff\xff\xff\xff\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\xff\xff\xff\xff\0\x02\x02L\x01\0;".to_vec();
        let bmp = [&b"BM\x36\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0"[..], &60_000i32.to_le_bytes(), &60_000i32.to_le_bytes(), &[1, 0, 32, 0], &[0; 24]].concat();
        let dir = std::env::temp_dir().join(format!("ondura-huge-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, data) in [("a.png", png(200_000, &[])), ("b.png", png(20_000, &[])), ("c.gif", gif), ("d.bmp", bmp)] {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            let limit = image::ImageReader::open(&p).unwrap().with_guessed_format().unwrap().into_decoder().map(|d| image::ImageDecoder::total_bytes(&d));
            assert!(limit.is_ok_and(|n| n > 1 << 30), "{name} says how large it is");
            assert!(scale_image(&p, 256).is_none(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_kinds() {
        assert_eq!(source("application/pdf", "x"), Some(Source::Pdf));
        assert_eq!(source("application/octet-stream", "Bericht.PDF"), Some(Source::Pdf));
        assert_eq!(source("application/vnd.openxmlformats-officedocument.wordprocessingml.document", "Brief.docx"), Some(Source::Office));
        assert_eq!(source("", "Tabelle.ods"), Some(Source::Office));
        assert_eq!(source("text/plain", "notes.txt"), None);
        assert_eq!(source("image/png", "a.png"), None);
    }

    #[test]
    fn picture_kinds() {
        assert_eq!(picture_kind("application/octet-stream", "IMG_1.JPG"), Some(Picture::Image));
        assert_eq!(picture_kind("", "IMG_2.HEIC"), Some(Picture::Heif));
        assert_eq!(picture_kind("image/avif", "a"), Some(Picture::Heif));
        assert_eq!(picture_kind("application/octet-stream", "clip.MOV"), Some(Picture::Video));
        assert_eq!(picture_kind("video/mp4", "x"), Some(Picture::Video));
        assert_eq!(picture_kind("application/pdf", "a.pdf"), None);
    }

    /// Make a test file with an outside program; `false` when it isn't there.
    fn make(cmd: &str, args: &[&str]) -> bool {
        std::process::Command::new(cmd).args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    }

    #[tokio::test]
    async fn video_and_heic_previews() {
        let (app, _user) = crate::app::App::test();
        let dir = app.cfg.data_dir.join("media-src");
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        if have_ffmpeg() && make("ffmpeg", &["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=640x360:rate=10:duration=2", "-pix_fmt", "yuv420p", video.to_str().unwrap()]) {
            let it = Item { id: 70, drive_id: 1, parent_id: None, kind: "file".into(), name: "clip.mp4".into(), size: 1, content_type: "video/mp4".into(), doc_id: None, updated: 5, mark: 5, contents: 0 };
            assert!(has_preview(&app, &it));
            let (jpg, ct) = image_preview(&app, &it, &video, 200).await.expect("video preview");
            assert_eq!(ct, "image/jpeg");
            let pic = image::open(&jpg).unwrap();
            assert_eq!((pic.width(), pic.height()), (256, 144));
            // Not a video after all: tried once.
            std::fs::write(&video, b"nope").unwrap();
            let broken = Item { mark: 6, ..it };
            assert!(image_preview(&app, &broken, &video, 200).await.is_none());
            assert!(app.cfg.data_dir.join("thumbs/70-6-256.fail").exists());
        }
        let png = dir.join("p.png");
        let heic = dir.join("p.heic");
        image::RgbImage::from_pixel(400, 200, image::Rgb([200, 30, 30])).save(&png).unwrap();
        if heif_tool().is_some() && make("heif-enc", &["-o", heic.to_str().unwrap(), png.to_str().unwrap()]) {
            let it = Item { id: 71, drive_id: 1, parent_id: None, kind: "file".into(), name: "p.heic".into(), size: 1, content_type: "application/octet-stream".into(), doc_id: None, updated: 5, mark: 5, contents: 0 };
            let (jpg, _) = image_preview(&app, &it, &heic, 1000).await.expect("heic preview");
            let pic = image::open(&jpg).unwrap();
            assert_eq!((pic.width(), pic.height()), (400, 200));
        }
    }

    #[tokio::test]
    async fn pdf_preview_is_made_and_cached() {
        if !have_pdftoppm() {
            return;
        }
        let (app, user) = crate::app::App::test();
        let dir = app.cfg.data_dir.join("pdf-src");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.pdf");
        std::fs::write(&src, minimal_pdf()).unwrap();
        let it = Item { id: 42, drive_id: 1, parent_id: None, kind: "file".into(), name: "a.pdf".into(), size: 1, content_type: "application/pdf".into(), doc_id: None, updated: 5, mark: 5, contents: 0 };
        let (png, ct) = thumbnail(&app, &it, &src).await.expect("preview");
        assert_eq!(ct, "image/png");
        assert!(std::fs::read(&png).unwrap().starts_with(b"\x89PNG"));
        // A changed file gets a new preview; the old one goes.
        let newer = Item { mark: 6, ..it.clone() };
        let (png2, _) = thumbnail(&app, &newer, &src).await.unwrap();
        assert!(png2.exists() && !png.exists());
        // Broken files are tried once.
        std::fs::write(&src, b"not a pdf").unwrap();
        let broken = Item { mark: 7, ..it };
        assert!(thumbnail(&app, &broken, &src).await.is_none());
        assert!(app.cfg.data_dir.join("thumbs/42-7.fail").exists());
        forget(&app, 42);
        assert!(!app.cfg.data_dir.join("thumbs/42-7.fail").exists());
        let _ = user;
    }

    #[tokio::test]
    async fn office_preview_without_outside_programs() {
        let (app, _) = crate::app::App::test();
        let dir = app.cfg.data_dir.join("office-src");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.rtf");
        std::fs::write(&src, br"{\rtf1\ansi Angebot\par Zeile}").unwrap();
        let it = Item { id: 43, drive_id: 1, parent_id: None, kind: "file".into(), name: "Angebot.rtf".into(), size: 1, content_type: "application/rtf".into(), doc_id: None, updated: 1, mark: 1, contents: 0 };
        let (path, ct) = thumbnail(&app, &it, &src).await.expect("preview");
        assert_eq!(ct, "image/svg+xml");
        assert!(std::fs::read_to_string(path).unwrap().contains(">Angebot</text>"));
        // Old binary formats have no preview.
        std::fs::write(&src, b"\xd0\xcf\x11\xe0 binary").unwrap();
        let doc = Item { id: 44, name: "alt.doc".into(), content_type: "application/msword".into(), ..it };
        assert!(thumbnail(&app, &doc, &src).await.is_none());
    }

    /// A one-page PDF with a line of text.
    fn minimal_pdf() -> Vec<u8> {
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Length 44 >>\nstream\nBT /F1 24 Tf 20 100 Td (Ondura) Tj ET\nendstream",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }
}
