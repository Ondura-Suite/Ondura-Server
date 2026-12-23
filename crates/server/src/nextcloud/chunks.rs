//! Large files, which the Nextcloud apps upload in pieces.
//!
//! - `MKCOL /remote.php/dav/uploads/<user>/<upload>` begins one.
//! - `PUT …/<upload>/<piece>` stores a piece, `DELETE` removes it again.
//! - `PROPFIND …/<upload>` tells which pieces are there, so that an app can go
//!   on after a break.
//! - `MOVE …/<upload>/.file` puts them together in the order of their names
//!   and stores them as the file that `Destination` names.
//! - `DELETE …/<upload>` gives up.
//!
//! What was begun counts against the account's storage like a file, and goes
//! after two days without a new piece.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;

use super::webdav::{self, collection, Answer, Ctx, Halt, List};
use super::DAV_UPLOADS;
use crate::antivirus::Verdict;
use crate::app::Shared;
use crate::drive_view::NoRoom;
use crate::filestore::New;
use crate::http::Taken;
use crate::xml::escape;

/// The most uploads an account has begun and not finished.
const MOST_UPLOADS: usize = 200;
/// The most pieces of one, as many as Nextcloud takes.
const MOST_PIECES: usize = 10_000;
/// The most pieces of all uploads of an account.
const MOST_IN_ALL: usize = 20_000;

const DAY: Duration = Duration::from_secs(86_400);

fn root(app: &Shared) -> PathBuf {
    app.cfg.cloud.files_dir(&app.cfg.data_dir).join("_chunks")
}

/// The name of an upload or a piece on the disk. The apps take numbers and
/// random ids; other characters are written out, so that two names never
/// become the same one and none leads out of the folder.
fn disk_name(name: &str) -> Answer<String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
    let name: String = name.bytes().map(|b| if plain(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect();
    if name.is_empty() || name.starts_with('.') || name.len() > 200 { Err(StatusCode::BAD_REQUEST.into()) } else { Ok(name) }
}

struct Piece {
    name: String,
    path: PathBuf,
    size: u64,
}

/// The pieces in the folder of an upload.
fn pieces(upload: &Path) -> io::Result<Vec<Piece>> {
    let mut all = Vec::new();
    for e in fs::read_dir(upload)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        // What begins with a dot isn't complete yet.
        if name.starts_with('.') {
            continue;
        }
        match e.metadata() {
            Ok(m) => all.push(Piece { name, path: e.path(), size: m.len() }),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    all.sort_by(|a, b| by_number(&a.name, &b.name));
    Ok(all)
}

/// The order of the pieces: numbers by their value, whether there are zeros in
/// front or not (`2` before `10`), and the names around them as text.
fn by_number(a: &str, b: &str) -> Ordering {
    let parts = |name: &str| -> Vec<(usize, String)> {
        name.as_bytes()
            .chunk_by(|x, y| x.is_ascii_digit() == y.is_ascii_digit())
            .map(|part| {
                let text = String::from_utf8_lossy(part).into_owned();
                // As many digits first, then the digits. Text is longer than
                // any number.
                if part[0].is_ascii_digit() { (text.trim_start_matches('0').len(), text.trim_start_matches('0').to_string()) } else { (usize::MAX, text) }
            })
            .collect()
    };
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

/// What an account has begun to upload.
#[derive(Default)]
struct Begun {
    uploads: Vec<(PathBuf, SystemTime)>,
    pieces: usize,
    size: u64,
}

fn begun(account: &Path) -> io::Result<Begun> {
    let mut all = Begun::default();
    let dirs = match fs::read_dir(account) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(all),
        dirs => dirs?,
    };
    for upload in dirs {
        let path = upload?.path();
        // One that is finished meanwhile doesn't count any more.
        let Ok(changed) = fs::metadata(&path).and_then(|m| m.modified()) else { continue };
        for p in pieces(&path).unwrap_or_default() {
            all.pieces += 1;
            all.size += p.size;
        }
        all.uploads.push((path, changed));
    }
    Ok(all)
}

fn unchanged_for(changed: SystemTime, time: Duration) -> bool {
    changed.elapsed().is_ok_and(|age| age > time)
}

/// Remove uploads that were begun but not touched for two days: a client that
/// gave up leaves them behind.
pub fn purge(app: &Shared) {
    let Ok(accounts) = fs::read_dir(root(app)) else { return };
    for account in accounts.flatten() {
        for (upload, changed) in begun(&account.path()).unwrap_or_default().uploads {
            if unchanged_for(changed, 2 * DAY) {
                remove(&upload);
            }
        }
    }
}

fn remove(upload: &Path) {
    if let Err(e) = fs::remove_dir_all(upload)
        && e.kind() != ErrorKind::NotFound
    {
        tracing::warn!("the upload {} wasn't removed: {e}", upload.display());
    }
}

/// An upload that is being put together. That takes a while for many
/// gigabytes, and an app that doesn't want to wait so long asks again.
struct Joining(PathBuf);

static JOINING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

impl Joining {
    /// `None` when that is being done already.
    fn begin(upload: &Path) -> Option<Joining> {
        let mut all = JOINING.lock().unwrap_or_else(|e| e.into_inner());
        all.insert(upload.to_path_buf()).then(|| Joining(upload.to_path_buf()))
    }

    fn is_on(upload: &Path) -> bool {
        JOINING.lock().unwrap_or_else(|e| e.into_inner()).contains(upload)
    }
}

impl Drop for Joining {
    fn drop(&mut self) {
        JOINING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

pub(super) fn handle(c: &Ctx, m: &str, rest: &str, headers: &HeaderMap, body: &Bytes) -> Answer {
    // rest = "<user>/<upload>[/<piece>]"
    let parts: Vec<String> = rest.split('/').filter(|s| !s.is_empty()).map(super::pct_decode).collect();
    if m == "OPTIONS" {
        return Ok(webdav::options());
    }
    let (name, piece) = match parts.as_slice() {
        [_, name] => (name, None),
        [_, name, piece] => (name, Some(piece)),
        _ => return Err(StatusCode::NOT_FOUND.into()),
    };
    let account = root(c.app).join(c.user.id.to_string());
    let name = disk_name(name)?;
    let upload = account.join(&name);
    if Joining::is_on(&upload) {
        return Err(busy());
    }
    match (m, piece) {
        // Some apps begin an upload once more when they go on with it.
        ("MKCOL", None) => {
            if !upload.is_dir() {
                begin(&upload, begun(&account)?)?;
            }
            Ok(StatusCode::CREATED.into_response())
        }
        ("PUT", Some(piece)) => put(c, &account, &upload, &disk_name(piece)?, body),
        // To the file that is made of them, `.file`.
        ("MOVE", _) => join(c, &upload, headers),
        ("DELETE", None) => {
            remove(&upload);
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        // An app that goes on after a break takes back what it can't use.
        ("DELETE", Some(piece)) => match fs::remove_file(upload.join(disk_name(piece)?)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(StatusCode::NO_CONTENT.into_response()),
        },
        ("PROPFIND", None) => {
            let href = format!("{DAV_UPLOADS}{}/{name}/", super::pct_encode_path(&c.user.email));
            let mut out = List::new();
            out.push(&collection(&href))?;
            for p in pieces(&upload).map_err(|e| if e.kind() == ErrorKind::NotFound { StatusCode::NOT_FOUND.into() } else { Halt::from(e) })? {
                // On the disk they have the names an address has.
                out.push(&format!(
                    "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{}</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                    escape(&format!("{href}{}", p.name)),
                    p.size
                ))?;
            }
            Ok(out.send())
        }
        _ => Err(StatusCode::METHOD_NOT_ALLOWED.into()),
    }
}

/// Told as "later", not as "gone": the app would send all of it again.
fn busy() -> Halt {
    Halt::Said(Box::new((StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "30")], "The upload is being put together.").into_response()))
}

fn full(what: &str) -> Halt {
    (StatusCode::INSUFFICIENT_STORAGE, what.to_string()).into()
}

fn begin(upload: &Path, all: Begun) -> Answer<()> {
    let mut count = all.uploads.len();
    if count >= MOST_UPLOADS {
        // What nobody has gone on with since yesterday makes room.
        for (old, _) in all.uploads.iter().filter(|(_, changed)| unchanged_for(*changed, DAY)) {
            remove(old);
            count -= 1;
        }
    }
    if count >= MOST_UPLOADS {
        return Err(full("There are too many unfinished uploads."));
    }
    Ok(fs::create_dir_all(upload)?)
}

fn put(c: &Ctx, account: &Path, upload: &Path, name: &str, body: &Bytes) -> Answer {
    let place = upload.join(name);
    let all = begun(account)?;
    // One that is sent again takes the place of the first.
    let before = fs::metadata(&place).map(|m| m.len()).ok();
    if before.is_none() && (all.pieces >= MOST_IN_ALL || pieces(upload).map_or(0, |p| p.len()) >= MOST_PIECES) {
        return Err(full("There are too many pieces."));
    }
    // Unfinished uploads take room too: without that the limit could be passed
    // by never finishing them.
    let waiting = i64::try_from(all.size - before.unwrap_or(0).min(all.size)).unwrap_or(i64::MAX);
    if !c.app.store.fits(c.personal, 0, waiting.saturating_add(i64::try_from(body.len()).unwrap_or(i64::MAX)))? {
        return Err(full("Not enough storage."));
    }
    // Some don't say that they begin.
    if !upload.is_dir() {
        begin(upload, all)?;
    }
    New::of(upload, body)?.put(&place)?;
    Ok(StatusCode::CREATED.into_response())
}

fn join(c: &Ctx, upload: &Path, headers: &HeaderMap) -> Answer {
    let Some(_joining) = Joining::begin(upload) else { return Err(busy()) };
    let pieces = pieces(upload).map_err(|e| if e.kind() == ErrorKind::NotFound { StatusCode::NOT_FOUND.into() } else { Halt::from(e) })?;
    let size = pieces.iter().fold(0u64, |n, p| n.saturating_add(p.size));
    // The app says how long all of it is. When a piece is missing, what is
    // there is no file.
    let said = headers.get("OC-Total-Length").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if said.unwrap_or(size) != size || (pieces.is_empty() && said.is_none()) {
        return Err((StatusCode::BAD_REQUEST, "The upload isn't complete.".to_string()).into());
    }
    let mut infected = false;
    let stored = webdav::store_joined(c, i64::try_from(size).unwrap_or(i64::MAX), headers, |dir, name| {
        let new = match pieces.as_slice() {
            [one] => New::like(dir, &one.path)?,
            all => New::written(dir, size, |f| all.iter().try_for_each(|p| io::copy(&mut File::open(&p.path)?, f).map(|_| ())))?,
        };
        // The whole file is checked for viruses when it isn't too large for that.
        if size <= u64::from(c.app.antivirus().max_mb) * 1024 * 1024 {
            let _room = Taken::of(new.size()).ok_or_else(|| anyhow::Error::from(NoRoom))?;
            let found = crate::antivirus::check_new(c.app, &c.user.email, name, &new.contents()?);
            infected = matches!(found, Verdict::Infected(_));
            found.refuses_file().map_err(|why| (StatusCode::FORBIDDEN, why))?;
        }
        Ok(new)
    });
    // Otherwise the app can try again without sending everything once more.
    let over = matches!(&stored, Err(Halt::Said(r)) if r.status() == StatusCode::INSUFFICIENT_STORAGE);
    if stored.is_ok() || infected || over {
        remove(upload);
    }
    stored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_go_by_their_numbers() {
        let sorted = |names: &[&str]| {
            let mut names = names.to_vec();
            names.sort_by(|a, b| by_number(a, b));
            names.join(" ")
        };
        assert_eq!(sorted(&["10", "2", "1", "00003"]), "1 2 00003 10");
        assert_eq!(sorted(&["00010485760-00020971519", "00000000000-00010485759", "00020971520-00020971600"]), "00000000000-00010485759 00010485760-00020971519 00020971520-00020971600");
        assert_eq!(sorted(&["10485760-20971519", "0-10485759", "9-10"]), "0-10485759 9-10 10485760-20971519");
        assert_eq!(sorted(&["part-10", "part-9", "part", "7"]), "7 part part-9 part-10");
        // Longer than any number type.
        let long = format!("1{}", "0".repeat(60));
        assert_eq!(sorted(&[&long, "2", "02"]), format!("02 2 {long}"));
    }

    #[test]
    fn names_stay_in_their_folder_and_apart() {
        let name = |n: &str| disk_name(n).ok();
        assert_eq!(name("web-file-upload-1f.2_3~4").as_deref(), Some("web-file-upload-1f.2_3~4"));
        assert_eq!(name("a/../b c").as_deref(), Some("a%2F..%2Fb%20c"));
        assert_ne!(name("ä1"), name("ö1"));
        for bad in ["", ".", "..", "../x", ".new-1", &"a".repeat(201), &"ä".repeat(50)] {
            assert_eq!(name(bad), None, "{bad}");
        }
    }
}
