//! Reading what a document says.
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
use std::time::{Duration, Instant};

/// Pages of a scanned PDF read with OCR at most, and the time for them all.
const OCR_PAGES: u32 = 30;
const OCR_TIME: Duration = Duration::from_secs(600);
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
    let started = Instant::now();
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

pub fn is_pdf(name: &str, content_type: &str) -> bool {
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
fn ocr_image(path: &Path, limit: Duration) -> Option<String> {
    let langs = ocr_languages()?;
    // One processor: with more, Tesseract takes far longer in sum.
    let out = run(crate::sandbox::command("tesseract", &[path], &[]).env("OMP_THREAD_LIMIT", "1").arg(path).arg("-").arg("-l").arg(langs), limit.min(Duration::from_secs(180)))?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read a scanned PDF: its pages as pictures, then OCR.
fn ocr_pdf(path: &Path, work: &Path) -> Option<String> {
    ocr_languages()?;
    if !have_pdftoppm() {
        return None;
    }
    let started = Instant::now();
    let _ = std::fs::remove_dir_all(work);
    std::fs::create_dir_all(work).ok()?;
    // As sharp as a scan (300 dpi and a little more for A4), however large
    // the PDF says that its pages are.
    let args = ["-scale-to", "4000", "-gray", "-png", "-f", "1", "-l", &OCR_PAGES.to_string()];
    let made = run(crate::sandbox::command("pdftoppm", &[path], &[work]).args(args).arg(path).arg(work.join("p")), OCR_TIME / 2).is_some_and(|o| o.status.success());
    let mut pages: Vec<PathBuf> = std::fs::read_dir(work).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| made && p.extension().is_some_and(|e| e == "png")).collect();
    pages.sort();
    let mut text = String::new();
    for p in &pages {
        let Some(left) = OCR_TIME.checked_sub(started.elapsed()) else { break };
        if let Some(t) = ocr_image(p, left) {
            text.push_str(&t);
            text.push('\n');
        }
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_dir_all(work);
    made.then_some(text)
}

/// What a file says by itself, and whether it is a scan this server can
/// read ([`ocr`]).
pub fn text_of(data: &[u8], name: &str, content_type: &str) -> (String, bool) {
    let text = crate::dlp::attachment_text(name, content_type, data).unwrap_or_default();
    let scan = if is_pdf(name, content_type) {
        have_pdftoppm() && text.trim().chars().count() < SCAN_CHARS_PER_PAGE * pdf_pages(data).min(OCR_PAGES as usize)
    } else {
        is_image(name, content_type)
    };
    (text, scan && ocr_available())
}

/// Reads a scan. Slow: done in the background.
pub fn ocr(path: &Path, name: &str, content_type: &str, work: &Path) -> Option<String> {
    if is_pdf(name, content_type) { ocr_pdf(path, work) } else { ocr_image(path, OCR_TIME) }
}
