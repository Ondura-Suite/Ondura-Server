//! Preview pictures (thumbnails) of PDF and Office files in Files.
//!
//! PDFs are rendered with `pdftoppm` (poppler-utils, optional). Office and
//! OpenDocument files need nothing outside the server: the picture the file
//! carries, or a drawing of the first page from its text (`officeprev`).
//! With `[cloud] office_previews` on and LibreOffice installed, they are
//! rendered by LibreOffice instead, which looks exactly like the file (and is
//! the only way for the old binary formats doc, xls and ppt).
//!
//! Results are cached under `<data_dir>/thumbs/<item>-<updated>.<png|jpg|svg>`;
//! a failed attempt leaves a `.fail` marker so it isn't retried until the
//! file changes.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::app::Shared;
use crate::cloud::Item;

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

const OFFICE_EXT: &[&str] = &["docx", "doc", "odt", "rtf", "xlsx", "xls", "ods", "pptx", "ppt", "odp"];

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

fn have_pdftoppm() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| tool_available("pdftoppm", "-v"))
}

fn have_soffice() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| tool_available("soffice", "--version"))
}

/// Whether LibreOffice renders Office previews on this server.
fn use_libreoffice(app: &Shared) -> bool {
    app.cfg.cloud.office_previews && have_pdftoppm() && have_soffice()
}

/// Whether this server can make a preview for files of this kind.
pub fn supported(_app: &Shared, s: Source) -> bool {
    match s {
        Source::Pdf => have_pdftoppm(),
        Source::Office => true,
    }
}

const CACHE_EXT: [(&str, &str); 3] = [("png", "image/png"), ("jpg", "image/jpeg"), ("svg", "image/svg+xml")];

fn limiter() -> &'static Semaphore {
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
    let cached = || CACHE_EXT.iter().map(|(ext, ct)| (dir.join(format!("{}-{}.{ext}", it.id, it.updated)), *ct)).find(|(p, _)| p.exists());
    let fail = dir.join(format!("{}-{}.fail", it.id, it.updated));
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
    let png = dir.join(format!("{}-{}.png", it.id, it.updated));
    let mut ok = (kind == Source::Pdf || use_libreoffice(app)) && render(kind, it, source_file, &png).await;
    if !ok && kind == Source::Office {
        // Without LibreOffice (or when it failed): the server's own preview.
        let ext = it.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        let data = std::fs::read(source_file).ok()?;
        let pic = tokio::task::spawn_blocking(move || crate::officeprev::preview(&ext, &data)).await.ok().flatten();
        if let Some(pic) = pic {
            let ext = CACHE_EXT.iter().find(|(_, ct)| *ct == pic.content_type).map(|(e, _)| *e).unwrap_or("png");
            ok = std::fs::write(dir.join(format!("{}-{}.{ext}", it.id, it.updated)), &pic.data).is_ok();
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

async fn render(kind: Source, it: &Item, source_file: &Path, png: &Path) -> bool {
    // Work in a private temporary directory; the tools only ever see copies
    // with a plain name.
    let tmp = std::env::temp_dir().join(format!("ondura-thumb-{}-{}", it.id, uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&tmp).is_err() {
        return false;
    }
    let ok = async {
        let pdf = match kind {
            Source::Pdf => source_file.to_path_buf(),
            Source::Office => {
                let ext = it.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
                let input = tmp.join(format!("source.{ext}"));
                std::fs::copy(source_file, &input).ok()?;
                let profile = tmp.join("profile");
                let mut c = Command::new("soffice");
                c.arg(format!("-env:UserInstallation=file://{}", profile.display()))
                    .args(["--headless", "--norestore", "--nolockcheck", "--convert-to", "pdf", "--outdir"])
                    .arg(&tmp)
                    .arg(&input)
                    .env("HOME", &tmp);
                if !run(&mut c, Duration::from_secs(60)).await {
                    return None;
                }
                tmp.join("source.pdf")
            }
        };
        let out = tmp.join("page");
        let mut c = Command::new("pdftoppm");
        c.args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to", &SIZE.to_string()]).arg(&pdf).arg(&out);
        if !run(&mut c, Duration::from_secs(20)).await {
            return None;
        }
        std::fs::rename(tmp.join("page.png"), png).or_else(|_| std::fs::copy(tmp.join("page.png"), png).map(|_| ())).ok()
    }
    .await
    .is_some();
    let _ = std::fs::remove_dir_all(&tmp);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_kinds() {
        assert_eq!(source("application/pdf", "x"), Some(Source::Pdf));
        assert_eq!(source("application/octet-stream", "Bericht.PDF"), Some(Source::Pdf));
        assert_eq!(source("application/vnd.openxmlformats-officedocument.wordprocessingml.document", "Brief.docx"), Some(Source::Office));
        assert_eq!(source("", "Tabelle.ods"), Some(Source::Office));
        assert_eq!(source("text/plain", "notes.txt"), None);
        assert_eq!(source("image/png", "a.png"), None);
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
        let it = Item { id: 42, drive_id: 1, parent_id: None, kind: "file".into(), name: "a.pdf".into(), size: 1, content_type: "application/pdf".into(), doc_id: None, updated: 5 };
        let (png, ct) = thumbnail(&app, &it, &src).await.expect("preview");
        assert_eq!(ct, "image/png");
        assert!(std::fs::read(&png).unwrap().starts_with(b"\x89PNG"));
        // A changed file gets a new preview; the old one goes.
        let newer = Item { updated: 6, ..it.clone() };
        let (png2, _) = thumbnail(&app, &newer, &src).await.unwrap();
        assert!(png2.exists() && !png.exists());
        // Broken files are tried once.
        std::fs::write(&src, b"not a pdf").unwrap();
        let broken = Item { updated: 7, ..it };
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
        let it = Item { id: 43, drive_id: 1, parent_id: None, kind: "file".into(), name: "Angebot.rtf".into(), size: 1, content_type: "application/rtf".into(), doc_id: None, updated: 1 };
        let (path, ct) = thumbnail(&app, &it, &src).await.expect("preview");
        assert_eq!(ct, "image/svg+xml");
        assert!(std::fs::read_to_string(path).unwrap().contains(">Angebot</text>"));
        // Old binary formats need LibreOffice.
        std::fs::write(&src, b"\xd0\xcf\x11\xe0 binary").unwrap();
        let doc = Item { id: 44, name: "alt.doc".into(), ..it };
        if !use_libreoffice(&app) {
            assert!(thumbnail(&app, &doc, &src).await.is_none());
        }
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
