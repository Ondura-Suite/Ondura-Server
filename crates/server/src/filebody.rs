//! Stored files as response bodies.
//!
//! A file in Files can be several gigabytes, and a folder download a
//! gigabyte of them. Read into memory first, a handful of downloads at once
//! (through a public link even without an account) took all the memory the
//! machine has, and the kernel then stops the whole server. Everything here
//! goes from disk to the connection piece by piece: a download holds one
//! piece, however large the file and however slowly it is read.

use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use tokio::io::AsyncReadExt as _;

/// How much of a file is read at once.
const PIECE: u64 = 64 * 1024;

/// The whole file. Returns its length too, for `Content-Length`.
pub fn whole(path: &Path) -> std::io::Result<(Body, u64)> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    Ok((pieces(file, len), len))
}

/// The file as an answer that says how long it is; `None` when the file
/// can't be opened.
pub fn answer(path: &Path) -> Option<Response> {
    let (body, len) = whole(path).ok()?;
    let mut r = Response::new(body);
    r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    Some(r)
}

/// `Content-Disposition` of a download with this name: plain ASCII for old
/// programs, and the name itself as RFC 6266 writes it.
pub fn attachment_name(name: &str) -> HeaderValue {
    let plain: String = name.chars().map(|c| if c == ' ' || c.is_ascii_graphic() && c != '"' && c != '\\' { c } else { '_' }).collect();
    let full: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{full}")).unwrap_or(HeaderValue::from_static("attachment"))
}

/// What all answers share: a part of the program, a page made once. Such an
/// answer takes no memory of its own, however many people ask for it and
/// however slowly they fetch it.
pub fn shared(pieces: Vec<Bytes>) -> Response {
    let len: usize = pieces.iter().map(Bytes::len).sum();
    let mut r = Response::new(Body::from_stream(futures::stream::iter(pieces.into_iter().map(Ok::<_, std::convert::Infallible>))));
    r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    r
}

/// Takes what a download is made of; `false` when nobody fetches it any more.
pub type Put<'a> = &'a mut dyn FnMut(Vec<u8>) -> bool;

/// A download that is put together while it is sent, such as the export of a
/// mailbox. `make` has a thread of its own and waits there until a piece has
/// been fetched. Whole messages are in memory meanwhile, so there is one at
/// a time for the account `whose`, and there are four in all.
pub fn made(whose: i64, name: &str, kind: &'static str, make: impl FnOnce(Put) -> anyhow::Result<()> + Send + 'static) -> Response {
    static RUNNING: Mutex<Vec<i64>> = Mutex::new(Vec::new());
    struct Running(i64);
    impl Drop for Running {
        fn drop(&mut self) {
            RUNNING.lock().unwrap_or_else(|e| e.into_inner()).retain(|w| *w != self.0);
        }
    }
    {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if running.len() >= 4 || running.contains(&whose) {
            return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "60")], "Another export is still running. Please try again when it is done.").into_response();
        }
        running.push(whose);
    }
    let running = Running(whose);
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(1);
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _running = running;
        let mut put = |piece: Vec<u8>| runtime.block_on(tx.send_timeout(Ok(piece.into()), Duration::from_secs(600))).is_ok();
        if let Err(e) = make(&mut put) {
            // The connection breaks off, so half of it isn't taken for all.
            tracing::warn!("a download broke off: {e:#}");
            let _ = runtime.block_on(tx.send_timeout(Err(std::io::Error::other("failed")), Duration::from_secs(600)));
        }
    });
    let mut r = Response::new(Body::from_stream(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) })));
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "@.-_+ ".contains(c) { c } else { '_' }).collect();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

/// `len` bytes of the file from `start` on.
pub fn part(path: &Path, start: u64, len: u64) -> std::io::Result<Body> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if start.checked_add(len).is_none_or(|end| end > size) {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    file.seek(std::io::SeekFrom::Start(start))?;
    Ok(pieces(file, len))
}

/// The next `left` bytes of `file`. A file that ends early (cut while it is
/// sent) ends the answer with an error, so that the download fails instead
/// of looking complete.
fn pieces(file: std::fs::File, left: u64) -> Body {
    let file = tokio::fs::File::from_std(file);
    Body::from_stream(futures::stream::unfold((file, left), |(mut file, left)| async move {
        if left == 0 {
            return None;
        }
        let mut buf = vec![0u8; left.min(PIECE) as usize];
        match file.read(&mut buf).await {
            Ok(0) => Some((Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)), (file, 0))),
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Bytes::from(buf)), (file, left - n as u64)))
            }
            Err(e) => Some((Err(e), (file, 0))),
        }
    }))
}

// ------------------------------------------------------------------ zip

/// One file of an archive that is written while it is sent.
pub struct Entry {
    /// The name in the archive, with `/` between folders.
    pub name: String,
    pub path: PathBuf,
    /// The file's size when the archive was planned.
    pub size: u64,
}

/// CRC-32 as zip uses it, over data that comes in pieces.
#[derive(Clone, Copy)]
pub struct Crc(u32);

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

impl Crc {
    pub fn new() -> Crc {
        Crc(0xFFFF_FFFF)
    }

    pub fn add(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
        self.0 = c;
    }

    pub fn sum(self) -> u32 {
        !self.0
    }
}

impl Default for Crc {
    fn default() -> Crc {
        Crc::new()
    }
}

/// 1980-01-01 00:00, the earliest DOS timestamp: entries carry no time.
const ZIP_TIME: (u16, u16) = (0, 0x21);

/// The record in front of an entry's data (stored, not compressed).
pub fn zip_local(name: &str, crc: u32, len: u32) -> Vec<u8> {
    let name = name.as_bytes();
    let mut out = Vec::with_capacity(30 + name.len());
    out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
    out.extend_from_slice(&0u16.to_le_bytes()); // stored
    out.extend_from_slice(&ZIP_TIME.0.to_le_bytes());
    out.extend_from_slice(&ZIP_TIME.1.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name);
    out
}

/// An entry's line in the directory at the end of the archive.
pub fn zip_central(name: &str, crc: u32, len: u32, offset: u32) -> Vec<u8> {
    let name = name.as_bytes();
    let mut out = Vec::with_capacity(46 + name.len());
    out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes()); // version made by
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0800u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&ZIP_TIME.0.to_le_bytes());
    out.extend_from_slice(&ZIP_TIME.1.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0u8; 8]); // extra, comment, disk, internal attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(name);
    out
}

/// The record that ends an archive of `entries` files whose directory is
/// `central_len` bytes at `central_at`.
pub fn zip_end(entries: u16, central_len: u32, central_at: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(22);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]); // disk numbers
    out.extend_from_slice(&entries.to_le_bytes());
    out.extend_from_slice(&entries.to_le_bytes());
    out.extend_from_slice(&central_len.to_le_bytes());
    out.extend_from_slice(&central_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// What an archive may hold: sizes and positions are 32-bit, the number of
/// entries 16-bit, names too.
pub const ZIP_MAX_BYTES: u64 = u32::MAX as u64;
pub const ZIP_MAX_ENTRIES: usize = u16::MAX as usize;

/// How long the archive of these entries is.
pub fn zip_len(entries: &[Entry]) -> u64 {
    entries.iter().map(|e| 30 + 46 + 2 * e.name.len() as u64 + e.size).sum::<u64>() + 22
}

/// A zip archive of the entries, stored uncompressed and written while it is
/// sent. `None` when it would not fit the format. Each file is read twice,
/// once for its checksum (which stands in front of the data) and once to be
/// sent; one that changes in between ends the download with an error.
/// Nothing is read before the answer is: a download nobody reads costs
/// nothing.
pub fn zip(entries: Vec<Entry>) -> Option<(Body, u64)> {
    let len = zip_len(&entries);
    if len > ZIP_MAX_BYTES || entries.len() > ZIP_MAX_ENTRIES || entries.iter().any(|e| e.name.len() > u16::MAX as usize) {
        return None;
    }
    let writer = ZipWriter { entries, next: 0, open: None, central: Vec::new(), at: 0, done: false };
    let stream = futures::stream::unfold(writer, |mut w| async move {
        match w.piece().await {
            Ok(Some(piece)) => Some((Ok(Bytes::from(piece)), w)),
            Ok(None) => None,
            Err(e) => {
                w.next = w.entries.len();
                w.open = None;
                w.done = true;
                Some((Err(e), w))
            }
        }
    });
    Some((Body::from_stream(stream), len))
}

struct ZipWriter {
    entries: Vec<Entry>,
    /// The entry that is written next.
    next: usize,
    /// The file being sent and how much of it is left.
    open: Option<(tokio::fs::File, u64)>,
    /// The directory, collected for the end.
    central: Vec<u8>,
    /// How much has been written.
    at: u64,
    done: bool,
}

impl ZipWriter {
    /// The next piece of the archive, `None` after the last.
    async fn piece(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if let Some((file, left)) = &mut self.open {
            let mut buf = vec![0u8; (*left).min(PIECE) as usize];
            let n = file.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::Error::other("a file changed while it was downloaded"));
            }
            buf.truncate(n);
            *left -= n as u64;
            if *left == 0 {
                self.open = None;
            }
            return Ok(Some(buf));
        }
        if let Some(e) = self.entries.get(self.next) {
            let (name, path, size) = (e.name.clone(), e.path.clone(), e.size);
            self.next += 1;
            let crc = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || checksum(&path, size)).await.map_err(std::io::Error::other)??
            };
            let local = zip_local(&name, crc, size as u32);
            self.central.extend_from_slice(&zip_central(&name, crc, size as u32, self.at as u32));
            self.at += local.len() as u64 + size;
            if size > 0 {
                self.open = Some((tokio::fs::File::open(&path).await?, size));
            }
            return Ok(Some(local));
        }
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let mut end = std::mem::take(&mut self.central);
        let record = zip_end(self.entries.len() as u16, end.len() as u32, self.at as u32);
        end.extend_from_slice(&record);
        Ok(Some(end))
    }
}

/// The checksum of the first `size` bytes of a file.
fn checksum(path: &Path, size: u64) -> std::io::Result<u32> {
    let mut file = std::fs::File::open(path)?;
    let mut crc = Crc::new();
    let mut buf = vec![0u8; PIECE as usize];
    let mut left = size;
    while left > 0 {
        let want = left.min(PIECE) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        crc.add(&buf[..n]);
        left -= n as u64;
    }
    Ok(crc.sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(body: Body) -> Result<Vec<u8>, axum::Error> {
        axum::body::to_bytes(body, usize::MAX).await.map(|b| b.to_vec())
    }

    #[test]
    fn downloads_have_a_name() {
        assert_eq!(attachment_name("Umfrage für \"alle\"\r\n.csv"), "attachment; filename=\"Umfrage f_r _alle___.csv\"; filename*=UTF-8''Umfrage%20f%C3%BCr%20%22alle%22%0D%0A.csv");
    }

    /// A folder of its own for one test, removed when the test is over.
    struct Scratch(PathBuf);

    impl Scratch {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("ondura-filebody-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn file(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }

    #[tokio::test]
    async fn an_export_is_made_while_it_is_fetched() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let made_so_far = Arc::new(AtomicUsize::new(0));
        let endless = |whose: i64| {
            let n = made_so_far.clone();
            made(whose, "a\"b.zip", "application/zip", move |put| {
                while put(vec![1; 1000]) {
                    n.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            })
        };
        let first = endless(-1);
        assert_eq!(first.headers()["content-disposition"], "attachment; filename=\"a_b.zip\"");
        // It waits for whoever fetches it, and isn't made twice at once.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(made_so_far.load(Ordering::Relaxed) <= 2);
        assert_eq!(endless(-1).status(), 503);
        // Broken off, there is room for the next one.
        drop(first);
        while endless(-1).status() == 503 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Complete, or not at all.
        let all = made(-2, "x", "text/plain", |put| {
            put(b"one ".to_vec());
            put(b"two".to_vec());
            Ok(())
        });
        assert_eq!(read(all.into_body()).await.unwrap(), b"one two");
        let half = made(-3, "x", "text/plain", |put| {
            put(b"one ".to_vec());
            anyhow::bail!("the database is gone")
        });
        assert!(read(half.into_body()).await.is_err());
    }

    #[test]
    fn the_checksum_is_the_one_zip_uses() {
        let mut c = Crc::new();
        c.add(b"1234");
        c.add(b"56789");
        assert_eq!(c.sum(), 0xCBF4_3926);
        assert_eq!(Crc::new().sum(), 0);
    }

    #[tokio::test]
    async fn a_file_comes_whole_or_in_part() {
        let dir = scratch();
        let data: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        let p = file(dir.path(), "a", &data);
        let (body, len) = whole(&p).unwrap();
        assert_eq!(len, data.len() as u64);
        assert_eq!(read(body).await.unwrap(), data);
        assert_eq!(read(part(&p, 70_000, 150_001).unwrap()).await.unwrap(), data[70_000..220_001]);
        assert_eq!(read(part(&p, 299_999, 1).unwrap()).await.unwrap(), data[299_999..]);
        assert!(read(part(&p, 5, 0).unwrap()).await.unwrap().is_empty());
        // Past the end, also with numbers that wrap.
        assert!(part(&p, 299_999, 2).is_err());
        assert!(part(&p, u64::MAX, 2).is_err());
        assert!(whole(&dir.path().join("missing")).is_err());
    }

    #[tokio::test]
    async fn a_file_cut_while_it_is_sent_fails_the_download() {
        let dir = scratch();
        let p = file(dir.path(), "a", &vec![7u8; 200_000]);
        let (body, _) = whole(&p).unwrap();
        std::fs::write(&p, b"short").unwrap();
        assert!(read(body).await.is_err());
    }

    #[tokio::test]
    async fn the_archive_is_the_same_as_one_built_in_memory() {
        let dir = scratch();
        let big: Vec<u8> = (0..500_000u32).map(|n| (n * 7 % 256) as u8).collect();
        let parts: [(&str, &[u8]); 4] = [("a.txt", b"hello"), ("Ordner/b.bin", &big), ("leer.txt", b""), ("Ordner/Üb ung.txt", "grüße".as_bytes())];
        let entries: Vec<Entry> = parts.iter().enumerate().map(|(n, (name, data))| Entry { name: name.to_string(), path: file(dir.path(), &n.to_string(), data), size: data.len() as u64 }).collect();
        let expected = crate::collab::markdown::zip_stored(&parts);
        assert_eq!(zip_len(&entries), expected.len() as u64);
        let (body, len) = zip(entries).unwrap();
        assert_eq!(len, expected.len() as u64);
        let got = read(body).await.unwrap();
        assert!(got == expected, "the streamed archive differs");
        // And it reads back.
        let z = crate::zipread::Archive::open(&got).unwrap();
        assert_eq!(z.read("Ordner/b.bin").unwrap(), Some(big.clone()));
        assert_eq!(z.read("Ordner/Üb ung.txt").unwrap(), Some("grüße".as_bytes().to_vec()));
    }

    #[tokio::test]
    async fn an_archive_whose_file_changed_fails_the_download() {
        let dir = scratch();
        let p = file(dir.path(), "a", &vec![1u8; 100_000]);
        let entries = vec![Entry { name: "a".into(), path: p.clone(), size: 100_000 }];
        std::fs::write(&p, b"now shorter").unwrap();
        let (body, _) = zip(entries).unwrap();
        assert!(read(body).await.is_err());
        // One that is gone as well.
        let (body, _) = zip(vec![Entry { name: "b".into(), path: dir.path().join("gone"), size: 3 }]).unwrap();
        assert!(read(body).await.is_err());
    }

    #[tokio::test]
    async fn an_archive_too_large_for_the_format_is_not_started() {
        let entries = vec![Entry { name: "a".into(), path: PathBuf::from("/nowhere"), size: ZIP_MAX_BYTES }];
        assert!(zip(entries).is_none());
    }

    /// The point of all this: a download nobody reads holds a few pieces,
    /// not the file.
    #[tokio::test]
    async fn a_download_nobody_reads_holds_one_piece() {
        use futures::StreamExt as _;
        let dir = scratch();
        let p = file(dir.path(), "a", &vec![3u8; 4 * 1024 * 1024]);
        let (body, _) = zip(vec![Entry { name: "a".into(), path: p.clone(), size: 4 * 1024 * 1024 }]).unwrap();
        let mut stream = body.into_data_stream();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(&first[..4], b"PK\x03\x04");
        // What is left of the file has not been read: with its contents gone
        // now, reading on fails at once.
        std::fs::write(&p, b"").unwrap();
        let mut got = first.len() as u64;
        let mut failed = false;
        while let Some(piece) = stream.next().await {
            match piece {
                Ok(b) => got += b.len() as u64,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed, "the whole file had been read ahead");
        assert!(got <= 31 + PIECE, "{got} bytes were read ahead");
    }
}
