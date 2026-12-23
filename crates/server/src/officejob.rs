//! Office files and PDFs are read and written in a process of their own.
//!
//! These readers take apart whatever people upload or share. A file made for
//! it can want more memory than the machine has, or keep a processor busy
//! without end, and inside the server that would be the end of it for
//! everyone. So each job runs in `ondura-server office-job`, which gets the
//! file on its standard input and answers on its standard output. It has no
//! files, no network and no environment, and limits for memory and time (see
//! [`sandbox::shut_in`]): at worst one request fails.
//!
//! Where no such process can be started (other systems, tests), the same
//! code runs right here.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

use crate::sheetfile::{read_csv, read_xlsx, write_xlsx, Book};
use crate::smime::cert::Cert;
use crate::smime::key::PrivateKey;
use crate::smime::Identity;
use crate::zipread::Archive;
use crate::{docxfile, odf, odpwrite, odswrite, odtwrite, pdfedit, pptxfile, sandbox, sheetlook, sheetnotes, sheetpivot, xlsxkeep};

/// The sub-command of this program that does one job.
pub const WORKER: &str = "office-job";

/// Most UTF-16 units of a document (see `collab::docstore`).
const MAX_TEXT: usize = 1_900_000;
/// Longer than the processor time a job has, for a machine under load.
const LONGEST: Duration = Duration::from_secs(150);

/// Why there is no result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Refused {
    /// The file has parts the editor can't keep.
    Parts,
    /// The document is too long for the editor, or takes too much to read.
    TooLarge,
    /// Too many files are being worked on.
    Busy,
    /// What the reader or writer says.
    Broken(String),
}

type Values = HashMap<String, HashMap<String, Value>>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Job {
    Open { format: String, stem: String },
    Write { format: String, kept: bool, uploads: Vec<String> },
    Keeps { format: String },
    Copy { ext: String },
    Revisions { odt: bool, accept: bool, only: Option<String> },
    Extras,
    Chart { path: String },
    Preview { ext: String },
    PdfView,
    PdfPages,
    PdfFromPicture,
    PdfJoin { names: Vec<String> },
    PdfRedact { uploads: Vec<String> },
    PdfSign { uploads: Vec<String>, seal: Seal },
    PdfSignatures,
}

/// How a PDF is signed.
#[derive(Debug, Serialize, Deserialize)]
pub struct Seal {
    pub name: String,
    pub reason: String,
    pub at: i64,
    /// Page and box of a signature that shows.
    pub place: Option<(usize, [f64; 4])>,
}

/// What a job came to: something short, and files.
#[derive(Debug, Default)]
struct Answer {
    note: Value,
    files: Vec<Vec<u8>>,
}

impl From<Vec<u8>> for Answer {
    fn from(file: Vec<u8>) -> Answer {
        Answer { note: Value::Null, files: vec![file] }
    }
}

impl From<Value> for Answer {
    fn from(note: Value) -> Answer {
        Answer { note, files: Vec::new() }
    }
}

fn broken(e: anyhow::Error) -> Refused {
    Refused::Broken(format!("{e:#}"))
}

// -------------------------------------------------------------- the jobs

/// A file opened for the editor.
pub struct Opened {
    /// The document's text form.
    pub text: String,
    /// What writing back starts from, when it isn't the file itself.
    pub kept: Option<Vec<u8>>,
}

pub fn open(who: &str, format: &str, stem: &str, data: &[u8]) -> Result<Opened, Refused> {
    let _turn = turn(who)?;
    let mut a = run(&Job::Open { format: format.into(), stem: stem.into() }, &[data])?;
    let kept = (a.files.len() > 1).then(|| a.files.remove(1));
    let text = a.files.pop().and_then(|t| String::from_utf8(t).ok()).unwrap_or_default();
    Ok(Opened { text, kept })
}

/// A document to write into its file.
pub struct ToWrite<'a> {
    pub format: &'a str,
    /// The file as it was opened (see `Opened::kept`), when there is a copy.
    pub kept: Option<Vec<u8>>,
    /// The file as it is now.
    pub now: &'a [u8],
    pub text: &'a str,
    /// What formulas came to: sheet id → cell → value.
    pub values: &'a Values,
    /// Pictures and PDFs added in the editor, by name.
    pub uploads: Vec<(String, Vec<u8>)>,
}

/// The file with the document in it, and what the log should say.
pub fn write(who: &str, w: ToWrite) -> Result<(Vec<u8>, Option<String>), Refused> {
    let _turn = turn(who)?;
    let values = serde_json::to_vec(w.values).map_err(|e| broken(e.into()))?;
    let mut files: Vec<&[u8]> = vec![w.kept.as_deref().unwrap_or_default(), w.now, w.text.as_bytes(), &values];
    files.extend(w.uploads.iter().map(|(_, d)| d.as_slice()));
    let job = Job::Write { format: w.format.into(), kept: w.kept.is_some(), uploads: names(&w.uploads) };
    let mut a = run(&job, &files)?;
    Ok((a.files.pop().unwrap_or_default(), a.note.as_str().map(str::to_string)))
}

fn names(files: &[(String, Vec<u8>)]) -> Vec<String> {
    files.iter().map(|(n, _)| n.clone()).collect()
}

/// Whether the editor can keep everything an OpenDocument file has.
pub fn keeps(who: &str, format: &str, data: &[u8]) -> Result<bool, Refused> {
    let _turn = turn(who)?;
    Ok(run(&Job::Keeps { format: format.into() }, &[data])?.note == true)
}

/// An OpenDocument file as an xlsx, docx or pptx file.
pub fn copy(who: &str, ext: &str, data: &[u8]) -> Result<Vec<u8>, Refused> {
    file(who, Job::Copy { ext: ext.into() }, &[data])
}

/// A text document with its tracked changes (or the one `only`) accepted or
/// rejected.
pub fn revisions(who: &str, odt: bool, accept: bool, only: Option<&str>, data: &[u8]) -> Result<Vec<u8>, Refused> {
    file(who, Job::Revisions { odt, accept, only: only.map(str::to_string) }, &[data])
}

/// Charts, conditional formats and filters of a workbook (`sheetlook`).
pub fn extras(who: &str, data: &[u8]) -> Result<Value, Refused> {
    note(who, Job::Extras, &[data])
}

/// A chart part with the values it keeps (`sheetlook::chart_cached`).
pub fn chart(who: &str, path: &str, data: &[u8]) -> Result<Value, Refused> {
    note(who, Job::Chart { path: path.into() }, &[data])
}

/// A picture of the first page, and its type. Not in turn with the others:
/// `thumbs` has its own limit.
pub fn preview(ext: &str, data: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut a = run(&Job::Preview { ext: ext.into() }, &[data]).ok()?;
    Some((a.note.as_str()?.to_string(), a.files.pop()?))
}

/// The copy of a PDF its pages are shown from (`pdfedit::view_copy`).
pub fn pdf_view(who: &str, data: &[u8]) -> Result<Vec<u8>, Refused> {
    file(who, Job::PdfView, &[data])
}

/// The pages of a PDF: `[{b: box, r: rotation}]`.
pub fn pdf_pages(who: &str, data: &[u8]) -> Result<Value, Refused> {
    note(who, Job::PdfPages, &[data])
}

/// A picture as a PDF of one page.
pub fn pdf_from_picture(who: &str, data: &[u8]) -> Result<Vec<u8>, Refused> {
    file(who, Job::PdfFromPicture, &[data])
}

/// One PDF from several files.
pub fn pdf_join(who: &str, parts: &[(String, Vec<u8>)]) -> Result<Vec<u8>, Refused> {
    let files: Vec<&[u8]> = parts.iter().map(|(_, d)| d.as_slice()).collect();
    file(who, Job::PdfJoin { names: names(parts) }, &files)
}

/// The edited PDF with its marks applied, and how many there were.
pub fn pdf_redact(who: &str, kept: &[u8], text: &str, uploads: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, u64), Refused> {
    let _turn = turn(who)?;
    let mut files: Vec<&[u8]> = vec![kept, text.as_bytes()];
    files.extend(uploads.iter().map(|(_, d)| d.as_slice()));
    let mut a = run(&Job::PdfRedact { uploads: names(uploads) }, &files)?;
    Ok((a.files.pop().unwrap_or_default(), a.note.as_u64().unwrap_or(0)))
}

/// The edited PDF, signed.
pub fn pdf_sign(who: &str, kept: &[u8], text: &str, uploads: &[(String, Vec<u8>)], by: &Identity, seal: Seal) -> Result<Vec<u8>, Refused> {
    let _turn = turn(who)?;
    let mut files: Vec<&[u8]> = vec![kept, text.as_bytes()];
    files.extend(uploads.iter().map(|(_, d)| d.as_slice()));
    files.push(&by.key_der);
    files.push(&by.cert.der);
    files.extend(by.chain.iter().map(|c| c.der.as_slice()));
    Ok(run(&Job::PdfSign { uploads: names(uploads), seal }, &files)?.files.pop().unwrap_or_default())
}

/// The signatures of a PDF, checked; `roots` are the certificates the
/// administrator trusts.
pub fn pdf_signatures(who: &str, data: &[u8], roots: &[Cert]) -> Result<Value, Refused> {
    let mut files = vec![data];
    files.extend(roots.iter().map(|c| c.der.as_slice()));
    note(who, Job::PdfSignatures, &files)
}

fn file(who: &str, job: Job, files: &[&[u8]]) -> Result<Vec<u8>, Refused> {
    let _turn = turn(who)?;
    Ok(run(&job, files)?.files.pop().unwrap_or_default())
}

fn note(who: &str, job: Job, files: &[&[u8]]) -> Result<Value, Refused> {
    let _turn = turn(who)?;
    Ok(run(&job, files)?.note)
}

fn work(job: &Job, files: &[&[u8]]) -> Result<Answer, Refused> {
    let file = |i: usize| files.get(i).copied().unwrap_or_default();
    let text = |i: usize| std::str::from_utf8(file(i)).map_err(|e| broken(e.into()));
    let data = file(0);
    Ok(match job {
        Job::Open { format, stem } => read(format, stem, data)?,
        Job::Write { format, kept, uploads } => {
            let values: Values = serde_json::from_slice(file(3)).map_err(|e| broken(e.into()))?;
            let added = added(uploads, &files[4.min(files.len())..]);
            let (out, note) = put(format, kept.then_some(data), file(1), text(2)?, &values, &|n| added.get(n).map(|d| d.to_vec()))?;
            Answer { note: json!(note), files: vec![out] }
        }
        Job::Keeps { format } => json!(can_keep(format, data)).into(),
        Job::Copy { ext } => match ext.as_str() {
            "ods" => odf::read_ods(data).map(|(book, values)| write_xlsx(&book, &values)),
            "odt" => odf::odt_to_docx(data),
            _ => odf::odp_to_pptx(data),
        }
        .map_err(broken)?
        .into(),
        Job::Revisions { odt: true, accept, only } => odtwrite::resolve_revisions(data, *accept, only.as_deref()).map_err(broken)?.into(),
        Job::Revisions { accept, only, .. } => docxfile::resolve_revisions(data, *accept, only.as_deref()).map_err(broken)?.into(),
        Job::Extras => sheetlook::extras(data).map_err(broken)?.into(),
        Job::Chart { path } => {
            let xml = Archive::open(data).and_then(|z| z.text(path)).map_err(broken)?;
            xml.and_then(|x| sheetlook::chart_cached(&x)).unwrap_or_default().into()
        }
        Job::Preview { ext } => match crate::officeprev::preview(ext, data) {
            Some(p) => Answer { note: json!(p.content_type), files: vec![p.data] },
            None => Answer::default(),
        },
        Job::PdfView => pdfedit::view_copy(data).map_err(broken)?.into(),
        Job::PdfPages => pdfedit::page_boxes(data).map_err(broken)?.iter().map(|(b, r)| json!({ "b": b, "r": r })).collect::<Value>().into(),
        Job::PdfFromPicture => pdfedit::create::from_picture(data).map_err(broken)?.into(),
        Job::PdfJoin { names } => {
            let parts: Vec<_> = names.iter().cloned().zip(files.iter().map(|f| f.to_vec())).collect();
            pdfedit::create::combine(&parts).map_err(broken)?.into()
        }
        Job::PdfRedact { uploads } => {
            let added = added(uploads, &files[2.min(files.len())..]);
            let (out, n) = pdfedit::redact(data, text(1)?, &|n| added.get(n).map(|d| d.to_vec())).map_err(broken)?;
            Answer { note: json!(n), files: vec![out] }
        }
        Job::PdfSign { uploads, seal } => {
            let own = files.get(2 + uploads.len()..).unwrap_or_default();
            let (Some(key), Some(certs)) = (own.first(), own.get(1..)) else { return Err(Refused::Broken("no certificate".into())) };
            let certs: Vec<Cert> = certs.iter().map(|d| Cert::parse(d)).collect::<Result<_, _>>().map_err(broken)?;
            let Some((signer, chain)) = certs.split_first() else { return Err(Refused::Broken("no certificate".into())) };
            let key = PrivateKey::from_der(key).map_err(broken)?;
            let added = added(uploads, &files[2..]);
            let current = pdfedit::write_with(data, text(1)?, &|n| added.get(n).map(|d| d.to_vec())).map_err(broken)?;
            let place = seal.place.map(|(page, rect)| pdfedit::Place { page, rect });
            pdfedit::sign(&current, signer, chain, &key, seal.at, &seal.name, &seal.reason, place).map_err(broken)?.into()
        }
        Job::PdfSignatures => {
            let roots: Vec<Cert> = files.iter().skip(1).filter_map(|d| Cert::parse(d).ok()).collect();
            json!(pdfedit::signatures(data, &roots).map_err(broken)?).into()
        }
    })
}

fn added<'a>(names: &'a [String], files: &[&'a [u8]]) -> HashMap<&'a str, &'a [u8]> {
    names.iter().map(String::as_str).zip(files.iter().copied()).collect()
}

fn can_keep(format: &str, data: &[u8]) -> bool {
    match format {
        _ if data.is_empty() => true,
        "ods" => odswrite::ods_keeps(data),
        "odt" => odf::odt_keeps(data),
        "odp" => odpwrite::odp_keeps(data),
        _ => true,
    }
}

/// The text form of a file, and what is kept of it for writing back when
/// that isn't the file itself.
fn read(format: &str, stem: &str, data: &[u8]) -> Result<Answer, Refused> {
    // OpenDocument files are edited as themselves only when the editor holds
    // them completely.
    if matches!(format, "ods" | "odt" | "odp") && !can_keep(format, data) {
        return Err(Refused::Parts);
    }
    let mut kept: Option<Vec<u8>> = None;
    let text = match format {
        "whiteboard" => crate::whiteboard::session_text(data),
        // An empty file (made elsewhere) starts as a new document.
        "docx" if data.is_empty() => docxfile::read_docx(kept.insert(docxfile::empty_docx())).map_err(broken)?,
        "pptx" | "odp" if data.is_empty() => pptxfile::read_pptx(kept.insert(pptxfile::empty_pptx())).map_err(broken)?,
        "odt" if data.is_empty() => docxfile::read_docx(&docxfile::empty_docx()).map_err(broken)?,
        "docx" => docxfile::read_docx(data).map_err(broken)?,
        "pptx" => pptxfile::read_pptx(data).map_err(broken)?,
        "odt" => odf::odt_session_text(data).map_err(broken)?,
        // A presentation edited as itself goes through the slide editor's
        // model; the copy kept for writing is that pptx (pictures come from
        // it, and the file's masters are kept in it).
        "odp" => {
            let (pptx, text) = odf::odp_session(data).map_err(broken)?;
            kept = Some(pptx);
            text
        }
        "pdf" => pdfedit::read_pdf(data).map_err(broken)?,
        _ => read_book(format, stem, data).map_err(broken)?.to_text(),
    };
    if text.encode_utf16().count() > MAX_TEXT {
        return Err(Refused::TooLarge);
    }
    let mut files = vec![text.into_bytes()];
    files.extend(kept);
    Ok(Answer { note: Value::Null, files })
}

fn read_book(format: &str, stem: &str, data: &[u8]) -> anyhow::Result<Book> {
    let mut book = match format {
        _ if data.is_empty() => Book::empty("Sheet1"),
        "ods" => odf::read_ods(data)?.0,
        "csv" => read_csv(data, stem)?,
        _ => read_xlsx(data)?,
    };
    if format != "xlsx" {
        return Ok(book);
    }
    // Charts the editor can change come in as its own.
    book.own_charts = true;
    for (sid, charts) in sheetlook::editable_charts(data) {
        if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
            sh.charts = charts;
        }
    }
    // Pivot tables, when each is of the kind the editor keeps.
    if sheetpivot::can_own(data) {
        book.own_pivots = true;
        for (sid, list) in sheetpivot::file_pivots(data) {
            if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
                sh.pivots = list;
            }
        }
    }
    // Notes too, when the file's note drawings hold nothing else.
    if sheetnotes::can_own(data) {
        book.own_notes = true;
        for (sid, notes) in sheetnotes::file_notes(data) {
            if let Some(sh) = book.sheets.iter_mut().find(|s| s.id == sid) {
                sh.notes = notes;
            }
        }
    }
    Ok(book)
}

/// The file with the document `text` written into it.
fn put(format: &str, kept: Option<&[u8]>, now: &[u8], text: &str, values: &Values, uploads: docxfile::Uploads) -> Result<(Vec<u8>, Option<String>), Refused> {
    let picture = |zip: Option<&Archive>, src: &str| match src.strip_prefix("upload:") {
        Some(name) => uploads(name),
        None => zip.and_then(|z| z.read(src).ok().flatten()),
    };
    let out = match format {
        "docx" => match kept {
            Some(k) => docxfile::write_with(k, text, uploads),
            None => docxfile::write_with(&docxfile::empty_docx(), text, uploads),
        },
        "pptx" => match kept {
            Some(k) => pptxfile::write_onto(k, text, uploads),
            None => pptxfile::write_onto(&pptxfile::empty_pptx(), text, uploads),
        },
        "pdf" => pdfedit::write_with(kept.unwrap_or_default(), text, uploads),
        "odp" => {
            let empty = pptxfile::empty_pptx();
            let zip = Archive::open(kept.unwrap_or(&empty)).map_err(broken)?;
            odpwrite::write_odp(text, &|src| picture(Some(&zip), src))
        }
        "odt" => {
            // Pictures come from the opened file or from uploads in the editor.
            let zip = kept.and_then(|k| Archive::open(k).ok());
            odtwrite::write_odt(text, &|src| if src.starts_with("Pictures/") || src.starts_with("upload:") || src == "meta.xml" { picture(zip.as_ref(), src) } else { None })
        }
        "whiteboard" => Ok(text.as_bytes().to_vec()),
        "ods" => odswrite::write_ods(&Book::parse(text), values),
        "csv" => Ok(csv_from_inputs(&Book::parse(text), now).into_bytes()),
        _ => {
            let book = Book::parse(text);
            match kept.map(|k| xlsxkeep::write_onto_with(k, &book, values, uploads)) {
                // Never lose the edit: without the file's extras rather than not at all.
                Some(Err(e)) => return Ok((write_xlsx(&book, values), Some(format!("writing onto the original failed ({e:#}); written plain")))),
                Some(out) => out,
                None => Ok(write_xlsx(&book, values)),
            }
        }
    };
    Ok((out.map_err(broken)?, None))
}

/// A csv file from the typed inputs of the first sheet (formulas as typed),
/// with the separator the file had.
fn csv_from_inputs(book: &Book, old: &[u8]) -> String {
    /// Fields of a table that is written out with all its empty ones.
    const MAX_FIELDS: u64 = 5_000_000;
    let first = String::from_utf8_lossy(old).lines().next().unwrap_or("").to_string();
    let sep = if first.matches(';').count() > first.matches(',').count() { ';' } else { ',' };
    let Some(sh) = book.sheets.first() else { return String::new() };
    let mut rows: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, &str>> = Default::default();
    for ((r, c), x) in &sh.cells {
        rows.entry(*r).or_default().insert(*c, x.raw.strip_prefix('\'').unwrap_or(&x.raw));
    }
    let Some(last) = rows.keys().next_back().copied() else { return String::new() };
    let widest = rows.values().filter_map(|r| r.keys().next_back()).max().copied().unwrap_or(0);
    let even = (last as u64 + 1) * (widest as u64 + 1) <= MAX_FIELDS;
    let mut out = String::new();
    for r in 0..=last {
        let row = rows.get(&r);
        let width = if even { widest } else { row.and_then(|r| r.keys().next_back()).copied().unwrap_or(0) };
        for c in 0..=width {
            if c > 0 {
                out.push(sep);
            }
            let v = row.and_then(|r| r.get(&c)).copied().unwrap_or("");
            if v.contains(sep) || v.contains('"') || v.contains('\n') {
                out.push_str(&format!("\"{}\"", v.replace('"', "\"\"")));
            } else {
                out.push_str(v);
            }
        }
        out.push_str("\r\n");
    }
    out
}

// ------------------------------------------------------------- the process

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Reply {
    Done(Value),
    Refused(Refused),
}

/// A head and files on their way between the two processes.
fn send(out: &mut impl Write, head: &impl Serialize, files: &[&[u8]]) -> std::io::Result<()> {
    let head = serde_json::to_vec(head)?;
    for part in std::iter::once(head.as_slice()).chain(files.iter().copied()) {
        out.write_all(&(part.len() as u64).to_le_bytes())?;
        out.write_all(part)?;
    }
    out.flush()
}

fn received<T: for<'a> Deserialize<'a>>(mut data: &[u8]) -> Option<(T, Vec<&[u8]>)> {
    let mut parts = Vec::new();
    while !data.is_empty() {
        let (len, rest) = data.split_first_chunk::<8>()?;
        let (part, rest) = rest.split_at_checked(u64::from_le_bytes(*len).try_into().ok()?)?;
        parts.push(part);
        data = rest;
    }
    let head = serde_json::from_slice(parts.first()?).ok()?;
    parts.remove(0);
    Some((head, parts))
}

/// `ondura-server office-job`: one job from the standard input, answered on
/// the standard output.
pub fn worker() -> anyhow::Result<()> {
    sandbox::shut_in();
    let mut input = Vec::new();
    std::io::stdin().lock().read_to_end(&mut input)?;
    let (job, files) = received::<Job>(&input).context("office-job: started by the server itself")?;
    let (head, files) = match work(&job, &files) {
        Ok(a) => (Reply::Done(a.note), a.files),
        Err(r) => (Reply::Refused(r), Vec::new()),
    };
    let files: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
    send(&mut std::io::stdout().lock(), &head, &files)?;
    // Letting go of a large document piece by piece would take its time too.
    std::process::exit(0)
}

fn run(job: &Job, files: &[&[u8]]) -> Result<Answer, Refused> {
    let Some(c) = sandbox::own(WORKER) else { return work(job, files) };
    match ask(c, job, files) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("an Office file or PDF could not be worked on ({job:?}): {e:#}");
            Err(Refused::TooLarge)
        }
    }
}

/// Starts the process for a job. An error when it ended without an answer.
fn ask(mut c: std::process::Command, job: &Job, files: &[&[u8]]) -> anyhow::Result<Result<Answer, Refused>> {
    // What is written is packed, and what is read is text of a limited
    // length: an answer beyond this is made to fill the memory.
    let most = files.iter().map(|f| f.len() as u64).sum::<u64>() * 2 + (128 << 20);
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting office-job")?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else { anyhow::bail!("office-job without pipes") };
    crate::netlimit::give_back();
    let (got, said) = std::thread::scope(|s| {
        s.spawn(move || send(&mut stdin, job, files));
        let said = s.spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.take(2000).read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let (tx, rx) = std::sync::mpsc::channel();
        s.spawn(move || {
            let mut answer = Vec::new();
            let _ = stdout.take(most).read_to_end(&mut answer);
            let _ = tx.send(answer);
        });
        let got = rx.recv_timeout(LONGEST).ok();
        if got.is_none() {
            let _ = child.kill();
        }
        (got, said.join().unwrap_or_default())
    });
    let status = child.wait()?;
    let Some((reply, files)) = got.as_deref().and_then(received::<Reply>) else {
        // A panic is a file the reader can't make sense of; what a limit
        // ended has nothing to say.
        if status.code() == Some(101) {
            tracing::warn!("office-job: {}", said.trim());
            return Ok(Err(Refused::Broken("the file is damaged".into())));
        }
        anyhow::bail!("{status} {}", said.trim());
    };
    Ok(match reply {
        Reply::Done(note) => Ok(Answer { note, files: files.into_iter().map(<[u8]>::to_vec).collect() }),
        Reply::Refused(r) => Err(r),
    })
}

// ------------------------------------------------------------- one's turn

/// Jobs at the same time, of all and of one person: each may take two
/// gigabytes and a minute.
const AT_ONCE: usize = 4;
const OF_ONE: usize = 2;
/// Requests let in at the same time, of all and of one person. Each may keep
/// a thread while it waits for its turn or for a file.
const LET_IN: usize = 96;
const LET_IN_OF_ONE: usize = 6;
const PATIENCE: Duration = Duration::from_secs(60);

/// A request on an open file that was let in, until it is dropped.
pub struct Entered(#[allow(dead_code)] OwnedSemaphorePermit, #[allow(dead_code)] SemaphorePermit<'static>);

/// Lets a request of `who` in, once few enough of them are; the others wait
/// here, without a thread. `None` when that takes too long.
pub async fn enter(who: &str) -> Option<Entered> {
    enter_within(who, PATIENCE).await
}

async fn enter_within(who: &str, patience: Duration) -> Option<Entered> {
    static ALL: Semaphore = Semaphore::const_new(LET_IN);
    static PEOPLE: Mutex<Option<HashMap<String, Weak<Semaphore>>>> = Mutex::new(None);
    let own = {
        let mut people = PEOPLE.lock().unwrap_or_else(|e| e.into_inner());
        let people = people.get_or_insert_default();
        people.get(who).and_then(Weak::upgrade).unwrap_or_else(|| {
            people.retain(|_, w| w.strong_count() > 0);
            let new = Arc::new(Semaphore::new(LET_IN_OF_ONE));
            people.insert(who.into(), Arc::downgrade(&new));
            new
        })
    };
    let both = async {
        let one = own.acquire_owned().await.ok()?;
        Some(Entered(one, ALL.acquire().await.ok()?))
    };
    tokio::time::timeout(patience, both).await.ok().flatten()
}

type Working = HashMap<String, usize>;

static WORKING: (Mutex<Option<Working>>, Condvar) = (Mutex::new(None), Condvar::new());

/// The right to have a job done, until it is dropped.
struct Turn(String);

fn turn(who: &str) -> Result<Turn, Refused> {
    let until = Instant::now() + PATIENCE;
    let mut held = WORKING.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let working = held.get_or_insert_default();
        if working.values().sum::<usize>() < AT_ONCE && working.get(who).is_none_or(|n| *n < OF_ONE) {
            *working.entry(who.into()).or_default() += 1;
            return Ok(Turn(who.into()));
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Refused::Busy);
        }
        held = WORKING.1.wait_timeout(held, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut held = WORKING.0.lock().unwrap_or_else(|e| e.into_inner());
        let working = held.get_or_insert_default();
        if let Some(n) = working.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                working.remove(&self.0);
            }
        }
        WORKING.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_understand_each_other() {
        let job = Job::Write { format: "docx".into(), kept: true, uploads: vec!["u1.png".into()] };
        let mut wire = Vec::new();
        send(&mut wire, &job, &[b"kept", b"", b"text"]).unwrap();
        let (got, files) = received::<Job>(&wire).unwrap();
        assert!(matches!(got, Job::Write { kept: true, .. }));
        assert_eq!(files, [&b"kept"[..], b"", b"text"]);
        // Cut off anywhere it is no message at all, or one with less in it.
        for n in 0..wire.len() {
            assert!(received::<Job>(&wire[..n]).is_none_or(|(_, f)| f.len() < 3), "{n}");
        }
        assert!(received::<Job>(&u64::MAX.to_le_bytes()).is_none());
    }

    #[test]
    fn a_file_goes_there_and_back() {
        for (format, file) in [("docx", docxfile::empty_docx()), ("pptx", pptxfile::empty_pptx()), ("xlsx", write_xlsx(&Book::empty("A"), &Default::default())), ("csv", b"a;b\r\n1;2\r\n".to_vec()), ("pdf", pdfedit::create::blank(200.0, 100.0))] {
            let o = open("a", format, "Test", &file).unwrap();
            assert!(o.kept.is_none(), "{format}");
            let kept = (format != "csv").then(|| file.clone());
            let (out, note) = write("a", ToWrite { format, kept, now: &file, text: &o.text, values: &Default::default(), uploads: vec![] }).unwrap();
            assert_eq!(note, None, "{format}");
            assert_eq!(open("a", format, "Test", &out).unwrap().text, o.text, "{format}");
        }
        for format in ["docx", "pptx", "odt", "ods", "odp", "xlsx"] {
            assert!(open("a", format, "Test", b"").is_ok(), "{format}");
            assert!(matches!(open("a", format, "Test", b"nothing of the kind"), Err(Refused::Broken(_) | Refused::Parts)), "{format}");
        }
        let far = "S\t1\tT\nC\t1\tXFD1048576\tx\t\nC\t1\tA1\ty\t\n";
        let (out, _) = write("a", ToWrite { format: "csv", kept: None, now: b"", text: far, values: &Default::default(), uploads: vec![] }).unwrap();
        assert!(out.starts_with(b"y\r\n\r\n") && out.len() < 3_000_000, "empty fields left out");
    }

    #[test]
    fn everyone_gets_a_turn() {
        let one = [turn("a").unwrap(), turn("a").unwrap()];
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| tx.send(turn("a").is_ok()));
            // Somebody else needn't wait for a third job of the first.
            drop(turn("b").unwrap());
            assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
            drop(one);
            assert!(rx.recv().unwrap());
        });
    }

    #[tokio::test]
    async fn one_person_does_not_fill_the_house() {
        let soon = Duration::from_millis(50);
        let mut of_one = Vec::new();
        for _ in 0..LET_IN_OF_ONE {
            of_one.push(enter_within("one", soon).await.unwrap());
        }
        assert!(enter_within("one", soon).await.is_none());
        assert!(enter_within("two", soon).await.is_some());
        of_one.pop();
        assert!(enter_within("one", soon).await.is_some());
    }
}
