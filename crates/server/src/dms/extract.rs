//! Reading what a document says, and its preview picture.
//!
//! Text comes from the file itself where it has some (PDF with text, Office
//! and OpenDocument files, RTF, HTML, plain text; see `dlp::attachment_text`).
//! Scans (pictures, and PDFs without text) are read with OCR when the
//! server has Tesseract (`tesseract`, package tesseract-ocr, with the
//! language packs wanted, e.g. tesseract-ocr-deu) and, for PDFs,
//! `pdftoppm` (poppler-utils). Without them a scan is filed without text:
//! it can still be found by its title and labels, and is learned from by
//! them only.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

/// Pages of a scanned PDF read with OCR at most.
const OCR_PAGES: u32 = 30;
/// A PDF with less text than this per page counts as a scan.
const SCAN_CHARS_PER_PAGE: usize = 40;

/// Most text taken from a tool.
const MAX_ANSWER: u64 = 32 << 20;

fn run(cmd: &mut Command, limit: Duration) -> Option<std::process::Output> {
    use std::io::Read;
    let mut child = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
    let out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.take(MAX_ANSWER).read_to_end(&mut buf);
        buf
    });
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = reader.join().unwrap_or_default();
                return Some(std::process::Output { status, stdout, stderr: Vec::new() });
            }
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// The Tesseract languages to read with: German and English when installed,
/// else what is there (but not the orientation data).
pub fn ocr_languages() -> Option<&'static str> {
    static LANGS: OnceLock<Option<String>> = OnceLock::new();
    LANGS
        .get_or_init(|| {
            let out = Command::new("tesseract").arg("--list-langs").output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
            let have: Vec<&str> = text.lines().skip(1).map(str::trim).filter(|l| !l.is_empty() && *l != "osd" && !l.contains(' ')).collect();
            if have.is_empty() {
                return None;
            }
            let wanted: Vec<&str> = ["deu", "eng"].into_iter().filter(|l| have.contains(l)).collect();
            Some(if wanted.is_empty() { have.iter().take(2).copied().collect::<Vec<_>>().join("+") } else { wanted.join("+") })
        })
        .as_deref()
}

pub fn have_pdftoppm() -> bool {
    crate::thumbs::have_pdftoppm()
}

/// Whether scans can be read (shown in the app).
pub fn ocr_available() -> bool {
    ocr_languages().is_some()
}

fn is_pdf(name: &str, content_type: &str) -> bool {
    content_type.eq_ignore_ascii_case("application/pdf") || name.to_ascii_lowercase().ends_with(".pdf")
}

pub fn is_image(name: &str, content_type: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    (content_type.starts_with("image/") && !content_type.contains("svg")) || matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp" | "gif" | "webp")
}

/// Pages of a PDF, counted from its page objects (good enough for the
/// "is it a scan" test).
fn pdf_pages(data: &[u8]) -> usize {
    let needle = b"/Type/Page";
    let spaced = b"/Type /Page";
    let count = |n: &[u8]| data.windows(n.len()).enumerate().filter(|(i, w)| *w == n && data.get(i + n.len()) != Some(&b's')).count();
    (count(needle) + count(spaced)).max(1)
}

/// Read a picture with Tesseract.
fn ocr_image(path: &Path) -> Option<String> {
    let langs = ocr_languages()?;
    let out = run(crate::sandbox::command("tesseract", &[path], &[]).arg(path).arg("-").arg("-l").arg(langs), Duration::from_secs(180))?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read a scanned PDF: its pages as pictures, then OCR.
fn ocr_pdf(path: &Path, work: &Path) -> Option<String> {
    ocr_languages()?;
    if !have_pdftoppm() {
        return None;
    }
    std::fs::create_dir_all(work).ok()?;
    let prefix = work.join("p");
    let ok = run(crate::sandbox::command("pdftoppm", &[path], &[work]).args(["-r", "300", "-gray", "-png", "-f", "1", "-l", &OCR_PAGES.to_string()]).arg(path).arg(&prefix), Duration::from_secs(300))?;
    if !ok.status.success() {
        return None;
    }
    let mut pages: Vec<PathBuf> = std::fs::read_dir(work).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "png")).collect();
    pages.sort();
    let mut text = String::new();
    for p in pages {
        if let Some(t) = ocr_image(&p) {
            text.push_str(&t);
            text.push('\n');
        }
        let _ = std::fs::remove_file(&p);
    }
    let _ = std::fs::remove_dir_all(work);
    Some(text)
}

/// What a stored file says. `ocr`: also read scans (slow; done in the
/// background). Returns the text and whether OCR is still wanted.
pub fn text_of(path: &Path, name: &str, content_type: &str, ocr: bool, work: &Path) -> (String, bool) {
    let Ok(data) = std::fs::read(path) else { return (String::new(), false) };
    let text = crate::dlp::attachment_text(name, content_type, &data).unwrap_or_default();
    let scan = if is_pdf(name, content_type) {
        text.trim().chars().count() < SCAN_CHARS_PER_PAGE * pdf_pages(&data).min(OCR_PAGES as usize)
    } else {
        is_image(name, content_type)
    };
    if !scan || !ocr_available() || (is_pdf(name, content_type) && !have_pdftoppm()) {
        return (text, false);
    }
    if !ocr {
        return (text, true);
    }
    let read = if is_pdf(name, content_type) { ocr_pdf(path, work) } else { ocr_image(path) };
    match read {
        Some(t) if t.trim().len() > text.trim().len() => (t, false),
        _ => (text, false),
    }
}

/// A preview picture of a document's first page (PNG), made once and kept.
/// What can't be made isn't tried again (`<id>.fail`): a document's file
/// never changes.
pub fn thumbnail(src: &Path, dest: &Path, name: &str, content_type: &str) -> Option<PathBuf> {
    if dest.exists() {
        return Some(dest.to_path_buf());
    }
    let fail = dest.with_extension("fail");
    if fail.exists() || (is_pdf(name, content_type) && !have_pdftoppm()) {
        return None;
    }
    let _ = std::fs::create_dir_all(dest.parent()?);
    let made = make_thumbnail(src, dest, name, content_type);
    if made.is_none() {
        let _ = std::fs::write(fail, b"");
    }
    made
}

fn make_thumbnail(src: &Path, dest: &Path, name: &str, content_type: &str) -> Option<PathBuf> {
    if is_pdf(name, content_type) {
        // In a directory of its own: next to the picture are everyone's.
        let dir = std::env::temp_dir().join(format!("ondura-page-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).ok()?;
        let out = run(crate::sandbox::command("pdftoppm", &[src], &[&dir]).args(["-png", "-f", "1", "-l", "1", "-singlefile", "-scale-to", "480"]).arg(src).arg(dir.join("page")), Duration::from_secs(60));
        let made = out.is_some_and(|o| o.status.success()) && std::fs::copy(dir.join("page.png"), dest).is_ok();
        let _ = std::fs::remove_dir_all(&dir);
        return made.then(|| dest.to_path_buf());
    }
    if is_image(name, content_type) {
        let img = image::open(src).ok()?;
        img.thumbnail(480, 480).save_with_format(dest, image::ImageFormat::Png).ok()?;
        return Some(dest.to_path_buf());
    }
    None
}
