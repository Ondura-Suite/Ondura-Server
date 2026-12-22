//! Moving a whole mailbox out and in again.
//!
//! `GET /mailbox/export` streams a ZIP archive: one folder per mail folder
//! (sub-folders nested), one untouched `.eml` file per message, the arrival
//! time as each file's date, and `ondura-mailbox.json` at the end with what
//! a plain `.eml` can't carry: arrival times to the second, flags
//! (read, flagged, answered, …), categories and the folders' roles. Other
//! mail programs open the `.eml` files directly (or import the unpacked
//! folder tree); an Ondura mailbox reads all of it back.
//!
//! `POST /mailbox/import` takes one batch of messages for one folder; the web
//! app reads the archive (or an `.mbox` file from another program) in the
//! browser and sends it batch by batch, so no request comes near the body
//! limit. Arrival times are kept: from the manifest, else from the mbox
//! `From ` line, else from the message's `Date:` header. Messages whose
//! Message-ID is already in the target folder are skipped, so running an
//! import twice (or resuming one) adds nothing twice.
//!
//! Both run in the mailbox the web app has open, so with full access to a
//! shared mailbox one exports from it or imports into it.

use std::collections::HashSet;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::{Datelike, TimeZone, Timelike};
use serde::Deserialize;
use serde_json::json;

use super::{bad, internal, parse, ApiResult, WRITER};
use crate::app::Shared;
use crate::model::{flags, FolderClass};
use crate::store::{Folder, NewMail, Store, User};

/// Name of the manifest entry in an exported archive.
pub const MANIFEST: &str = "ondura-mailbox.json";

/// Flag names in the manifest and the import request, with their bits.
const FLAG_NAMES: &[(&str, i64)] = &[
    ("seen", flags::READ),
    ("flagged", flags::FLAGGED),
    ("answered", flags::ANSWERED),
    ("forwarded", flags::FORWARDED),
    ("draft", flags::DRAFT),
    ("complete", flags::COMPLETE),
];

/// Mail folder roles an archive may name.
const MAIL_ROLES: &[&str] = &["inbox", "drafts", "sentitems", "deleteditems", "junkemail", "outbox", "archive"];

/// Most messages and bytes (decoded) in one import request.
const MAX_BATCH: usize = 1000;
const MAX_BATCH_BYTES: usize = 48 * 1024 * 1024;

fn flag_names(bits: i64) -> Vec<&'static str> {
    FLAG_NAMES.iter().filter(|(_, b)| bits & b != 0).map(|(n, _)| *n).collect()
}

fn flag_bits(names: &[String]) -> i64 {
    names.iter().filter_map(|n| FLAG_NAMES.iter().find(|(k, _)| k.eq_ignore_ascii_case(n.trim_start_matches('\\')))).fold(0, |a, (_, b)| a | b)
}

/// One folder name as a path segment of the archive: `/` and `%` escaped,
/// and what the program that unpacks it could take for another place than
/// the folder it unpacks to (`..`, a backslash, a drive's colon).
fn seg_encode(name: &str) -> String {
    let dots = matches!(name, "." | "..");
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_control() || "%/\\:".contains(c) || (dots && c == '.') {
            out.push_str(&format!("%{:02X}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// A file name part made from a subject: no path or reserved characters, at
/// most 60 characters.
fn file_stem(subject: &str) -> String {
    let s: String = subject
        .chars()
        .map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let s: String = s.chars().take(60).collect();
    s.trim_end_matches(['.', ' ']).to_string()
}

// ------------------------------------------------------------------ zip

/// Writes a ZIP archive piece by piece (entries stored, as mail compresses
/// little and the files stay readable while streaming). Switches to ZIP64
/// records once the archive passes 4 GB or 65 535 entries.
struct ZipStream {
    offset: u64,
    central: Vec<u8>,
    count: u64,
}

fn dos_time(ts: i64) -> (u16, u16) {
    let Some(t) = chrono::Utc.timestamp_opt(ts, 0).single() else { return (0, 0x21) };
    if t.year() < 1980 || t.year() > 2107 {
        return (0, 0x21);
    }
    let time = ((t.hour() as u16) << 11) | ((t.minute() as u16) << 5) | ((t.second() as u16) / 2);
    let date = (((t.year() - 1980) as u16) << 9) | ((t.month() as u16) << 5) | (t.day() as u16);
    (time, date)
}

impl ZipStream {
    fn new() -> Self {
        ZipStream { offset: 0, central: Vec::new(), count: 0 }
    }

    /// The bytes of one entry (local header + data), and its central record
    /// kept for the end.
    fn entry(&mut self, name: &str, data: &[u8], mtime: i64) -> Vec<u8> {
        let (time, date) = dos_time(mtime);
        let crc = crate::collab::markdown::crc32(data);
        let len = data.len() as u32;
        let name_b = name.as_bytes();
        let mut out = Vec::with_capacity(30 + name_b.len() + data.len());
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_b);
        out.extend_from_slice(data);

        let big = self.offset >= 0xFFFF_FFFF;
        let c = &mut self.central;
        c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        c.extend_from_slice(&(if big { 45u16 } else { 20u16 }).to_le_bytes()); // made by
        c.extend_from_slice(&(if big { 45u16 } else { 20u16 }).to_le_bytes()); // needed
        c.extend_from_slice(&0x0800u16.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes());
        c.extend_from_slice(&time.to_le_bytes());
        c.extend_from_slice(&date.to_le_bytes());
        c.extend_from_slice(&crc.to_le_bytes());
        c.extend_from_slice(&len.to_le_bytes());
        c.extend_from_slice(&len.to_le_bytes());
        c.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        c.extend_from_slice(&(if big { 12u16 } else { 0u16 }).to_le_bytes()); // extra
        c.extend_from_slice(&[0u8; 6]); // comment, disk, internal attrs
        // External attributes: directories marked as such (MS-DOS bit).
        c.extend_from_slice(&(if name.ends_with('/') { 0x10u32 } else { 0u32 }).to_le_bytes());
        c.extend_from_slice(&(if big { 0xFFFF_FFFFu32 } else { self.offset as u32 }).to_le_bytes());
        c.extend_from_slice(name_b);
        if big {
            c.extend_from_slice(&1u16.to_le_bytes()); // ZIP64 extra
            c.extend_from_slice(&8u16.to_le_bytes());
            c.extend_from_slice(&self.offset.to_le_bytes());
        }
        self.offset += out.len() as u64;
        self.count += 1;
        out
    }

    /// Central directory and end records.
    fn finish(self) -> Vec<u8> {
        let mut out = self.central;
        let cd_offset = self.offset;
        let cd_len = out.len() as u64;
        let zip64 = self.count >= 0xFFFF || cd_offset >= 0xFFFF_FFFF || cd_len >= 0xFFFF_FFFF;
        if zip64 {
            let rec = cd_offset + cd_len;
            out.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
            out.extend_from_slice(&44u64.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&[0u8; 8]); // disk numbers
            out.extend_from_slice(&self.count.to_le_bytes());
            out.extend_from_slice(&self.count.to_le_bytes());
            out.extend_from_slice(&cd_len.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0x0706_4b50u32.to_le_bytes()); // locator
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&rec.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
        }
        let n = self.count.min(0xFFFF) as u16;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(cd_len.min(0xFFFF_FFFF) as u32).to_le_bytes());
        out.extend_from_slice(&(cd_offset.min(0xFFFF_FFFF) as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

// ------------------------------------------------------------------ export

/// The mail folders of a mailbox with their archive paths, parents first.
fn mail_folders(store: &Store, user_id: i64) -> anyhow::Result<Vec<(Folder, String)>> {
    let all = store.folders(user_id)?;
    let by_id: std::collections::HashMap<i64, &Folder> = all.iter().map(|f| (f.id, f)).collect();
    let mut out = Vec::new();
    for f in all.iter().filter(|f| f.class == FolderClass::Mail) {
        let mut segs = vec![seg_encode(&f.name)];
        let mut p = f.parent_id;
        let mut mail = true;
        let mut guard = 0;
        while let Some(pf) = p.and_then(|id| by_id.get(&id)) {
            if pf.class == FolderClass::Root || guard > 64 {
                break;
            }
            if pf.class != FolderClass::Mail {
                mail = false;
                break;
            }
            segs.push(seg_encode(&pf.name));
            p = pf.parent_id;
            guard += 1;
        }
        if mail {
            segs.reverse();
            out.push((f.clone(), segs.join("/")));
        }
    }
    out.sort_by_key(|a| a.1.to_lowercase());
    Ok(out)
}

/// Writes the whole archive of a mailbox to `sink`, in pieces of about
/// 256 KB. Stops early (Ok) when `sink` returns false: the download was
/// cancelled.
pub(crate) fn write_export(store: &Store, user: &User, mut sink: impl FnMut(Vec<u8>) -> bool) -> anyhow::Result<()> {
    let mut zip = ZipStream::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut folders_json = Vec::new();
    let mut messages_json = Vec::new();
    macro_rules! put {
        ($bytes:expr) => {{
            buf.extend_from_slice(&$bytes);
            if buf.len() >= 256 * 1024 && !sink(std::mem::take(&mut buf)) {
                return Ok(());
            }
        }};
    }
    let exported = crate::store::now();
    for (folder, path) in mail_folders(store, user.id)? {
        put!(zip.entry(&format!("{path}/"), &[], exported));
        folders_json.push(json!({ "path": path, "role": folder.role }));
        let mut names = HashSet::new();
        for (n, item) in store.mailbox_items(folder.id)?.into_iter().enumerate() {
            let Some(mime) = store.mime(item.id)? else { continue };
            let stem = file_stem(&item.subject);
            let mut name = if stem.is_empty() { format!("{path}/{:06}.eml", n + 1) } else { format!("{path}/{:06} {stem}.eml", n + 1) };
            if !names.insert(name.to_lowercase()) {
                name = format!("{path}/{:06}-{}.eml", n + 1, item.id);
            }
            put!(zip.entry(&name, &mime, item.received));
            let mut m = json!({ "file": name, "received": item.received, "flags": flag_names(item.flags) });
            if !item.categories.is_empty() {
                m["categories"] = json!(item.categories);
            }
            messages_json.push(m);
        }
    }
    let manifest = json!({
        "format": "ondura-mailbox",
        "version": 1,
        "mailbox": user.email,
        "exported": exported,
        "folders": folders_json,
        "messages": messages_json,
    });
    put!(zip.entry(MANIFEST, serde_json::to_vec_pretty(&manifest)?.as_slice(), exported));
    buf.extend_from_slice(&zip.finish());
    sink(buf);
    Ok(())
}

/// File name of a mailbox's archive: `<address> <date>.zip`.
fn archive_name(user: &User) -> String {
    let day = chrono::Utc::now().format("%Y-%m-%d");
    let who: String = user.email.chars().filter(|c| c.is_ascii_alphanumeric() || "@._-+".contains(*c)).collect();
    format!("{who} {day}.zip")
}

/// GET /mailbox/export — the mailbox as a ZIP archive, streamed.
pub(crate) fn export(app: &Shared, user: &User) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let store = app.store.clone();
    let who = user.clone();
    app.store.audit(&user.email, "mailbox.export", "");
    tokio::task::spawn_blocking(move || {
        let err_tx = tx.clone();
        if let Err(e) = write_export(&store, &who, |chunk| tx.blocking_send(Ok(Bytes::from(chunk))).is_ok()) {
            tracing::warn!("mailbox export of {} failed: {e:#}", who.email);
            let _ = err_tx.blocking_send(Err(std::io::Error::other(e.to_string())));
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let mut r = Body::from_stream(stream).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let name = archive_name(user);
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

// ------------------------------------------------------------------ import

/// The role a top-level folder of another program's archive most likely has,
/// by its name (English and German, as other programs name them).
pub(crate) fn guess_role(name: &str) -> Option<&'static str> {
    let n = name.trim().to_lowercase();
    let n = n.trim_start_matches("[gmail]/").trim_start_matches("inbox.");
    Some(match n {
        "inbox" | "posteingang" => "inbox",
        "drafts" | "draft" | "entwürfe" | "entwurf" => "drafts",
        "sent" | "sent items" | "sent messages" | "sent mail" | "gesendet" | "gesendete elemente" | "gesendete objekte" => "sentitems",
        "trash" | "deleted" | "deleted items" | "deleted messages" | "bin" | "papierkorb" | "gelöschte elemente" | "gelöschte objekte" => "deleteditems",
        "junk" | "junk email" | "junk e-mail" | "spam" => "junkemail",
        "outbox" | "postausgang" => "outbox",
        "archive" | "archiv" => "archive",
        _ => return None,
    })
}

/// The folder for a path of names (created where missing). `roles[i]` is
/// the role the source gave the i-th folder, if any.
fn resolve_folder(store: &Store, user_id: i64, path: &[String], roles: &[Option<String>]) -> anyhow::Result<Folder> {
    let root = store.folder_by_role(user_id, "msgfolderroot")?.ok_or_else(|| anyhow::anyhow!("mailbox without root folder"))?;
    let mut parent = root;
    for (i, name) in path.iter().enumerate() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if parent.role.as_deref() == Some("msgfolderroot") {
            let role = roles.get(i).cloned().flatten().filter(|r| MAIL_ROLES.contains(&r.as_str())).or_else(|| guess_role(name).map(str::to_string));
            if let Some(role) = role {
                parent = store.ensure_folder(user_id, &role)?;
                continue;
            }
        }
        let existing = store.folders(user_id)?.into_iter().find(|f| f.parent_id == Some(parent.id) && f.name.to_lowercase() == name.to_lowercase());
        parent = match existing {
            Some(f) => f,
            None => store.create_folder(user_id, Some(parent.id), name, FolderClass::Mail, WRITER)?,
        };
    }
    if parent.role.as_deref() == Some("msgfolderroot") {
        return store.ensure_folder(user_id, "inbox");
    }
    if parent.class != FolderClass::Mail {
        anyhow::bail!("{} is not a mail folder", parent.name);
    }
    Ok(parent)
}

/// The header block of a message (up to the first empty line).
fn header_block(raw: &[u8]) -> &[u8] {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").or_else(|| raw.windows(2).position(|w| w == b"\n\n")).unwrap_or(raw.len().min(64 * 1024));
    &raw[..end]
}

/// First value of a header field (unfolded), case-insensitive.
fn header_value(head: &[u8], field: &str) -> Option<String> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r')).peekable();
    while let Some(line) = lines.next() {
        let Some((k, v)) = line.split_once(':') else { continue };
        if !k.eq_ignore_ascii_case(field) || k.starts_with([' ', '\t']) {
            continue;
        }
        let mut v = v.trim().to_string();
        while let Some(next) = lines.peek().filter(|l| l.starts_with([' ', '\t'])) {
            v.push(' ');
            v.push_str(next.trim());
            lines.next();
        }
        return Some(v);
    }
    None
}

/// Flags another program wrote into the message (mbox `Status:` /
/// `X-Status:`, Thunderbird's `X-Mozilla-Status`, `X-Keywords`).
pub(crate) fn flags_from_headers(raw: &[u8]) -> i64 {
    let head = header_block(raw);
    let mut bits = 0;
    if let Some(s) = header_value(head, "Status")
        && s.contains('R')
    {
        bits |= flags::READ;
    }
    if let Some(s) = header_value(head, "X-Status") {
        if s.contains('A') {
            bits |= flags::ANSWERED;
        }
        if s.contains('F') {
            bits |= flags::FLAGGED;
        }
        if s.contains('T') {
            bits |= flags::DRAFT;
        }
    }
    if let Some(v) = header_value(head, "X-Mozilla-Status").and_then(|s| u32::from_str_radix(s.trim(), 16).ok()) {
        if v & 0x0001 != 0 {
            bits |= flags::READ;
        }
        if v & 0x0002 != 0 {
            bits |= flags::ANSWERED;
        }
        if v & 0x0004 != 0 {
            bits |= flags::FLAGGED;
        }
        if v & 0x1000 != 0 {
            bits |= flags::FORWARDED;
        }
    }
    if let Some(k) = header_value(head, "X-Keywords") {
        let k = k.to_lowercase();
        if k.contains("$forwarded") {
            bits |= flags::FORWARDED;
        }
        if k.contains("$answered") {
            bits |= flags::ANSWERED;
        }
    }
    bits
}

/// The time in the message's `Date:` header.
fn date_header(raw: &[u8]) -> Option<i64> {
    let v = header_value(header_block(raw), "Date")?;
    chrono::DateTime::parse_from_rfc2822(v.trim()).ok().map(|d| d.timestamp()).or_else(|| {
        // Drop a trailing "(CET)" comment and retry.
        let v = v.split('(').next()?.trim();
        chrono::DateTime::parse_from_rfc2822(v).ok().map(|d| d.timestamp())
    })
}

#[derive(Deserialize)]
pub(crate) struct ImportMessage {
    /// The message source, base64.
    mime: String,
    /// Arrival time (Unix seconds); else the `Date:` header, else now.
    #[serde(default)]
    received: Option<i64>,
    /// Flag names (`seen`, `flagged`, …); missing: read from the headers.
    #[serde(default)]
    flags: Option<Vec<String>>,
    #[serde(default)]
    categories: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct ImportBatch {
    /// The target folder as names from the top (`["Inbox", "Projects"]`).
    #[serde(default)]
    folder: Vec<String>,
    /// Roles of those folders in the source, where it named them.
    #[serde(default)]
    roles: Vec<Option<String>>,
    /// Or a folder of the mailbox by id (loose `.eml` files: the open folder).
    #[serde(default, rename = "folderId")]
    folder_id: Option<i64>,
    messages: Vec<ImportMessage>,
}

fn id_key(id: &str) -> String {
    format!("id:{}", id.trim().trim_matches(['<', '>']).to_lowercase())
}

/// What identifies a message without Message-ID (cron mail, some
/// notifications and drafts): subject, sender and arrival time.
fn fingerprint(subject: &str, from: Option<&str>, at: i64) -> String {
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    format!("fp:{subject}\u{1}{}\u{1}{at}", from.unwrap_or_default().to_lowercase())
}

/// The keys of the mail in a folder, for skipping what is there already.
fn known_ids(store: &Store, folder: i64) -> anyhow::Result<HashSet<String>> {
    let mut out = HashSet::new();
    for (mid, subject, sender, received) in store.folder_mail_keys(folder)? {
        let from = sender.and_then(|s| serde_json::from_str::<crate::model::Person>(&s).ok()).map(|p| p.email);
        out.insert(fingerprint(&subject, from.as_deref(), received));
        if let Some(mid) = mid {
            out.insert(id_key(&mid));
        }
    }
    Ok(out)
}

/// Stores one batch; returns `(imported, skipped, rejected, folder id)`.
pub(crate) fn import_batch(app: &Shared, user: &User, b: ImportBatch) -> Result<(usize, usize, usize, i64), (StatusCode, String)> {
    if b.messages.len() > MAX_BATCH {
        return Err(bad(format!("At most {MAX_BATCH} messages per request.")));
    }
    let store = &app.store;
    let folder = match b.folder_id {
        Some(id) => store.folder(id).map_err(internal)?.filter(|f| f.user_id == user.id && f.class == FolderClass::Mail).ok_or_else(super::not_found)?,
        None => resolve_folder(store, user.id, &b.folder, &b.roles).map_err(|e| bad(e.to_string()))?,
    };
    let mut seen = known_ids(store, folder.id).map_err(internal)?;
    let (mut imported, mut skipped, mut rejected, mut total) = (0, 0, 0, 0usize);
    let now = crate::store::now();
    // Oldest first, so IMAP UIDs ascend with the arrival times.
    let mut msgs: Vec<(Vec<u8>, ImportMessage)> = Vec::with_capacity(b.messages.len());
    for m in b.messages {
        let raw = B64.decode(m.mime.as_bytes()).map_err(|_| bad("A message is not valid base64."))?;
        total += raw.len();
        if total > MAX_BATCH_BYTES {
            return Err(bad("The batch is too large."));
        }
        msgs.push((raw, m));
    }
    let mut dated: Vec<(i64, Vec<u8>, ImportMessage)> = msgs
        .into_iter()
        .map(|(raw, m)| {
            let raw = crate::mime::crlf(&raw);
            let at = m.received.filter(|t| *t > 0).or_else(|| date_header(&raw)).unwrap_or(now).min(now + 86_400);
            (at, raw, m)
        })
        .collect();
    dated.sort_by_key(|(at, _, _)| *at);
    for (received, raw, m) in dated {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // Known by Message-ID, or without one by subject, sender and time.
        let meta = crate::mime::parse_meta(&raw);
        let key = match &meta.message_id {
            Some(id) => id_key(id),
            None => fingerprint(&meta.subject, meta.from.as_ref().map(|p| p.email.as_str()), received),
        };
        if !seen.insert(key) {
            skipped += 1;
            continue;
        }
        match crate::antivirus::check_stored_mail_now(app, &user.email, "mailbox import", &raw) {
            Ok(()) => {}
            Err(msg) if msg.contains("virus") => {
                rejected += 1;
                continue;
            }
            Err(msg) => return Err((StatusCode::SERVICE_UNAVAILABLE, msg)),
        }
        let bits = match &m.flags {
            Some(names) => flag_bits(names),
            None => flags_from_headers(&raw),
        };
        let id = store.insert_mail(NewMail { user_id: user.id, folder_id: folder.id, mime: &raw, flags: bits, received, writer: WRITER }).map_err(internal)?;
        if !m.categories.is_empty() {
            store.update_flags(id, 0, 0, Some(&m.categories), WRITER).map_err(internal)?;
        }
        imported += 1;
    }
    Ok((imported, skipped, rejected, folder.id))
}

/// POST /mailbox/import — one batch (see `ImportBatch`).
pub(crate) fn import(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: ImportBatch = parse(body)?;
    let path = b.folder.join("/");
    let (imported, skipped, rejected, folder) = import_batch(app, user, b)?;
    if imported > 0 {
        app.store.audit(&user.email, "mailbox.import", &format!("{imported} → {path}"));
    }
    Ok(json!({ "ok": true, "imported": imported, "skipped": skipped, "rejected": rejected, "folder": folder }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_round_trip() {
        let bits = flags::READ | flags::FLAGGED | flags::FORWARDED;
        let names: Vec<String> = flag_names(bits).into_iter().map(String::from).collect();
        assert_eq!(flag_bits(&names), bits);
        assert_eq!(flag_bits(&["\\Seen".into()]), flags::READ);
    }

    #[test]
    fn header_flags_and_dates() {
        let raw = b"From: a@b.c\r\nStatus: RO\r\nX-Status: AF\r\nDate: Tue, 3 Mar 2020 10:00:00 +0100 (CET)\r\n\r\nX-Status: T\r\n";
        assert_eq!(flags_from_headers(raw), flags::READ | flags::ANSWERED | flags::FLAGGED);
        assert_eq!(date_header(raw), Some(1_583_226_000));
        assert_eq!(flags_from_headers(b"X-Mozilla-Status: 1005\n\nbody"), flags::READ | flags::FLAGGED | flags::FORWARDED);
    }

    #[test]
    fn roles_by_name() {
        assert_eq!(guess_role("INBOX"), Some("inbox"));
        assert_eq!(guess_role("Gesendete Elemente"), Some("sentitems"));
        assert_eq!(guess_role("Trash"), Some("deleteditems"));
        assert_eq!(guess_role("Projekte"), None);
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_stem("Re: a/b \"c\"?\t "), "Re a b c");
        assert_eq!(seg_encode("a/b%c"), "a%2Fb%25c");
        assert_eq!(seg_encode("Größe 1.2 …"), "Größe 1.2 …");
        assert_eq!((seg_encode(".."), seg_encode("..\\x"), seg_encode("C:\n")), ("%2E%2E".into(), "..%5Cx".into(), "C%3A%0A".into()));
    }

    #[test]
    fn zip64_end_records_when_offsets_are_large() {
        let mut z = ZipStream::new();
        z.offset = 0x1_0000_0000;
        let _ = z.entry("a.eml", b"x", 0);
        let end = z.finish();
        assert!(end.windows(4).any(|w| w == 0x0606_4b50u32.to_le_bytes()));
        assert!(end.windows(4).any(|w| w == 0x0706_4b50u32.to_le_bytes()));
    }

    #[test]
    fn export_then_import_into_another_mailbox() {
        let (app, user) = crate::app::App::test();
        let store = &app.store;
        let inbox = store.folder_by_role(user.id, "inbox").unwrap().unwrap();
        let sub = store.create_folder(user.id, Some(inbox.id), "Projekte/2020", FolderClass::Mail, WRITER).unwrap();
        let old = 1_400_000_000;
        let a = b"From: a@example.com\r\nSubject: Alt\r\nMessage-ID: <a@x>\r\nDate: Tue, 3 Mar 2020 10:00:00 +0100\r\n\r\nHallo\r\n";
        let b = b"From: b@example.com\r\nSubject: Sub\r\nMessage-ID: <b@x>\r\n\r\nWelt\r\n";
        let ia = store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: a, flags: flags::READ | flags::FLAGGED, received: old, writer: "t" }).unwrap();
        store.update_flags(ia, 0, 0, Some(&["Work".to_string()]), "t").unwrap();
        store.insert_mail(NewMail { user_id: user.id, folder_id: sub.id, mime: b, flags: flags::ANSWERED, received: old + 60, writer: "t" }).unwrap();

        let mut zip = Vec::new();
        write_export(store, &user, |c| {
            zip.extend_from_slice(&c);
            true
        })
        .unwrap();
        let ar = crate::zipread::Archive::open(&zip).unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&ar.text(MANIFEST).unwrap().unwrap()).unwrap();
        let msgs = manifest["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(ar.names().any(|n| n == "Inbox/Projekte%2F2020/"));
        assert_eq!(ar.read(msgs[0]["file"].as_str().unwrap()).unwrap().unwrap(), a.to_vec());

        // Into another account, folder by folder as the web app does.
        let other = store.create_user("other@example.com", "Other", "pw-123456789", "user").unwrap();
        let import_all = || {
            let mut n = (0, 0);
            for m in msgs {
                let file = m["file"].as_str().unwrap();
                let dir = &file[..file.rfind('/').unwrap()];
                let folder: Vec<String> = dir.split('/').map(|s| s.replace("%2F", "/").replace("%25", "%")).collect();
                let roles: Vec<Option<String>> = (0..folder.len())
                    .map(|i| {
                        let p = dir.split('/').take(i + 1).collect::<Vec<_>>().join("/");
                        manifest["folders"].as_array().unwrap().iter().find(|f| f["path"] == p.as_str()).and_then(|f| f["role"].as_str().map(String::from))
                    })
                    .collect();
                let batch = ImportBatch {
                    folder,
                    roles,
                    folder_id: None,
                    messages: vec![ImportMessage {
                        mime: B64.encode(ar.read(file).unwrap().unwrap()),
                        received: m["received"].as_i64(),
                        flags: Some(m["flags"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect()),
                        categories: m["categories"].as_array().map(|c| c.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default(),
                    }],
                };
                let (i, s, _, _) = import_batch(&app, &other, batch).unwrap();
                n.0 += i;
                n.1 += s;
            }
            n
        };
        assert_eq!(import_all(), (2, 0));
        let o_inbox = store.folder_by_role(other.id, "inbox").unwrap().unwrap();
        let got = store.mailbox_items(o_inbox.id).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].received, old);
        assert_eq!(got[0].flags, flags::READ | flags::FLAGGED);
        assert_eq!(got[0].categories, vec!["Work".to_string()]);
        let o_sub = store.folders(other.id).unwrap().into_iter().find(|f| f.name == "Projekte/2020").unwrap();
        assert_eq!(o_sub.parent_id, Some(o_inbox.id));
        let got = store.mailbox_items(o_sub.id).unwrap();
        assert_eq!((got[0].received, got[0].flags), (old + 60, flags::ANSWERED));
        // A second run adds nothing.
        assert_eq!(import_all(), (0, 2));
    }

    #[test]
    fn mail_without_message_id_is_not_imported_twice() {
        let (app, user) = crate::app::App::test();
        let raw = b"From: cron@example.com\r\nSubject: Backup ok\r\nDate: Tue, 3 Mar 2020 10:00:00 +0100\r\n\r\nok\r\n";
        let batch = || ImportBatch { folder: vec!["Inbox".into()], roles: vec![], folder_id: None, messages: vec![ImportMessage { mime: B64.encode(raw), received: None, flags: None, categories: vec![] }] };
        assert_eq!(import_batch(&app, &user, batch()).unwrap().0, 1);
        let (n, skipped, _, _) = import_batch(&app, &user, batch()).unwrap();
        assert_eq!((n, skipped), (0, 1));
    }

    #[test]
    fn foreign_mail_keeps_its_date_and_flags() {
        let (app, user) = crate::app::App::test();
        let raw = b"From: a@example.com\nSubject: x\nStatus: RO\nDate: Tue, 3 Mar 2020 10:00:00 +0100\n\nbody\n";
        let batch = ImportBatch { folder: vec!["Sent".into()], roles: vec![], folder_id: None, messages: vec![ImportMessage { mime: B64.encode(raw), received: None, flags: None, categories: vec![] }] };
        let (n, _, _, fid) = import_batch(&app, &user, batch).unwrap();
        assert_eq!(n, 1);
        assert_eq!(app.store.folder(fid).unwrap().unwrap().role.as_deref(), Some("sentitems"));
        let it = &app.store.mailbox_items(fid).unwrap()[0];
        assert_eq!((it.received, it.flags), (1_583_226_000, flags::READ));
    }
}
