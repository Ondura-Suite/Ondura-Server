//! The contents of stored files on the disk.
//!
//! New contents are written beside the old ones and then take their place in
//! one step. A reader gets the old file or the new one, never a part, and
//! what was there stays when the disk is full or the server stops in the
//! middle. For the same reason an earlier version of a file, or a copy of it,
//! can be the same file on the disk under a second name (a hard link), which
//! takes neither time nor room, however large it is.
//!
//! That only holds while nobody writes *into* a file that is there, so the
//! contents of files are changed through this module and nowhere else.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How the names of files begin that aren't in their place yet.
const UNFINISHED: &str = ".new-";

/// New contents that aren't in their place yet. When they never get there,
/// they are removed.
pub struct New {
    path: PathBuf,
    size: u64,
}

impl New {
    /// `data`, to go somewhere in the folder `dir`.
    pub fn of(dir: &Path, data: &[u8]) -> io::Result<New> {
        New::written(dir, data.len() as u64, |f| f.write_all(data))
    }

    /// What `write` writes, which is as much as `size` says.
    pub fn written(dir: &Path, size: u64, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<New> {
        fs::create_dir_all(dir)?;
        room_for(dir, size)?;
        let new = New::begun(dir, size);
        let mut file = File::options().write(true).create_new(true).open(&new.path)?;
        write(&mut file)?;
        if file.metadata()?.len() != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the contents aren't complete"));
        }
        // On the disk before they take a place: after a power cut there
        // would be an empty file where the old one was.
        file.sync_data()?;
        Ok(new)
    }

    /// Contents that come bit by bit and are never in memory as a whole.
    /// `size`: how much there will be, where that is known.
    pub fn arriving(dir: &Path, size: Option<u64>) -> io::Result<Arriving> {
        fs::create_dir_all(dir)?;
        room_for(dir, size.unwrap_or(0))?;
        let new = New::begun(dir, 0);
        let file = File::options().write(true).create_new(true).open(&new.path)?;
        Ok(Arriving { new, file, dir: dir.to_path_buf(), size, looked: 0 })
    }

    /// The contents of a file that is there, once more.
    pub fn like(dir: &Path, there: &Path) -> io::Result<New> {
        let size = fs::metadata(there)?.len();
        fs::create_dir_all(dir)?;
        let new = New::begun(dir, size);
        // File systems without hard links get a copy.
        if fs::hard_link(there, &new.path).is_ok() {
            return Ok(new);
        }
        New::written(dir, size, |f| io::copy(&mut File::open(there)?, f).map(|_| ()))
    }

    fn begun(dir: &Path, size: u64) -> New {
        New { path: dir.join(format!("{UNFINISHED}{}", uuid::Uuid::new_v4().simple())), size }
    }

    /// Read again, for what looks into them before they are stored.
    pub fn contents(&self) -> io::Result<Vec<u8>> {
        fs::read(&self.path)
    }

    pub fn size(&self) -> i64 {
        i64::try_from(self.size).unwrap_or(i64::MAX)
    }

    /// Puts the contents in their place, over what is there.
    pub fn put(&mut self, place: &Path) -> io::Result<()> {
        fs::rename(&self.path, place)
    }
}

/// New contents of which not everything has come yet.
pub struct Arriving {
    new: New,
    file: File,
    dir: PathBuf,
    size: Option<u64>,
    /// How much had come when the room on the disk was last looked at.
    looked: u64,
}

impl Arriving {
    /// How often that is done: others fill the disk meanwhile.
    const LOOK: u64 = 64 << 20;

    pub fn add(&mut self, data: &[u8]) -> io::Result<()> {
        let size = self.new.size + data.len() as u64;
        if size >= self.looked + Self::LOOK {
            room_for(&self.dir, data.len() as u64)?;
            self.looked = size;
        }
        self.file.write_all(data)?;
        self.new.size = size;
        Ok(())
    }

    /// All of it has come; an error when that isn't as much as was said.
    pub fn done(self) -> io::Result<New> {
        if self.size.is_some_and(|size| size != self.new.size) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the contents aren't complete"));
        }
        self.file.sync_data()?;
        Ok(self.new)
    }
}

impl Drop for New {
    fn drop(&mut self) {
        // Once they are in their place there is nothing under this name any
        // more, except when the same file was there already: then the system
        // does nothing.
        let _ = fs::remove_file(&self.path);
    }
}

/// Adds to the end of a file, for what is written as it is made. Returns the
/// size it then has.
pub fn append(place: &Path, data: &[u8]) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let dir = place.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let meta = fs::metadata(place)?;
    if meta.nlink() > 1 {
        // A version or a copy has the same contents, and keeps them.
        let mut own = New::written(dir, meta.len(), |f| io::copy(&mut File::open(place)?, f).map(|_| ()))?;
        own.put(place)?;
    }
    room_for(dir, data.len() as u64)?;
    let mut file = File::options().append(true).open(place)?;
    if let Err(e) = file.write_all(data) {
        let _ = file.set_len(meta.len());
        return Err(e);
    }
    Ok(file.metadata()?.len())
}

/// Refuses what would fill the disk. The database and the mail are often on
/// the same one, and without room for them the server stands still for
/// everybody.
fn room_for(dir: &Path, size: u64) -> io::Result<()> {
    room_beside(dir, size, 1)
}

/// The same for mail on its way into the database. Mail goes on for longer
/// than files do.
pub fn room_for_mail(dir: &Path, size: u64) -> io::Result<()> {
    room_beside(dir, size, 4)
}

/// Whether `size` bytes fit, with one `part` of what stays free of others.
fn room_beside(dir: &Path, size: u64, part: u64) -> io::Result<()> {
    // (Not every file system says how large it is.)
    let Some((free, total)) = crate::health::disk_space(dir).filter(|(_, total)| *total > 0) else { return Ok(()) };
    if free >= size.saturating_add(kept_free(total) / part) {
        return Ok(());
    }
    // Strangers can be the reason as often as they like.
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
        *said = Some(Instant::now());
        tracing::error!("no room for {size} more bytes in {}: {free} of {total} are free", dir.display());
    }
    Err(io::ErrorKind::StorageFull.into())
}

/// What stays free of a disk of this size.
fn kept_free(total: u64) -> u64 {
    (total / 20).min(1 << 30)
}

/// Whether something wasn't stored because the disk is full.
pub fn is_full(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|e| e.downcast_ref::<io::Error>()).any(|e| matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded))
}

/// Whose turn it is to change the contents of a file, keep a version of them
/// or move them. Held for as long as that takes, never while something is
/// written or waited for.
pub fn turn(item: i64) -> MutexGuard<'static, ()> {
    static TURNS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    TURNS[item.rem_euclid(TURNS.len() as i64) as usize].lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes what a server that was stopped left behind of files it was storing.
pub fn tidy(app: &crate::app::App) {
    let (data, files) = (&app.cfg.data_dir, app.cfg.cloud.files_dir(&app.cfg.data_dir));
    for root in [data.clone(), data.join("dms"), files.join("chat-files"), files.join("site-files"), files.join("form-files"), files] {
        tidy_below(&root);
    }
}

/// The same in each folder in `root`, a day after it was written.
fn tidy_below(root: &Path) {
    let Ok(dirs) = fs::read_dir(root) else { return };
    for dir in dirs.flatten().filter(|d| d.file_type().is_ok_and(|t| t.is_dir())) {
        let Ok(files) = fs::read_dir(dir.path()) else { continue };
        for f in files.flatten().filter(|f| f.file_name().to_string_lossy().starts_with(UNFINISHED)) {
            let old = f.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 86_400);
            if old {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own that goes with the test.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let dir = std::env::temp_dir().join(format!("ondura-filestore-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir(&dir).unwrap();
            Tmp(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn contents_take_their_place_as_a_whole() {
        let tmp = Tmp::new();
        let dir = tmp.path().join("7");
        let place = dir.join("1");
        New::of(&dir, b"one").unwrap().put(&place).unwrap();
        // Someone still reads the old contents.
        let mut old = File::open(&place).unwrap();
        New::of(&dir, b"second").unwrap().put(&place).unwrap();
        assert_eq!(io::read_to_string(&mut old).unwrap(), "one");
        assert_eq!(fs::read(&place).unwrap(), b"second");
        // What breaks off, or isn't as long as it said, changes nothing.
        assert!(New::written(&dir, 5, |f| f.write_all(b"ab").and(Err(io::ErrorKind::BrokenPipe.into()))).is_err());
        assert!(New::written(&dir, 5, |f| f.write_all(b"ab")).is_err());
        drop(New::of(&dir, b"never used").unwrap());
        assert_eq!(fs::read(&place).unwrap(), b"second");
        assert_eq!(names(&dir), ["1"]);
        // Nor does what the disk has no room for.
        let e = New::written(&dir, 1 << 60, |_| Ok(())).err().unwrap();
        assert!(is_full(&anyhow::Error::from(e).context("storing")));
        assert_eq!(names(&dir), ["1"]);
        assert_eq!((kept_free(10 << 30), kept_free(1 << 40)), (512 << 20, 1 << 30));
        // A file system that doesn't say how large it is takes everything.
        assert!(room_for(Path::new("/proc"), 1 << 60).is_ok());
    }

    #[test]
    fn contents_come_bit_by_bit() {
        let tmp = Tmp::new();
        let place = tmp.path().join("1");
        for size in [None, Some(6)] {
            let mut file = New::arriving(tmp.path(), size).unwrap();
            file.add(b"abc").unwrap();
            file.add(b"def").unwrap();
            let mut new = file.done().unwrap();
            assert_eq!(new.size(), 6);
            new.put(&place).unwrap();
            assert_eq!(fs::read(&place).unwrap(), b"abcdef");
        }
        // What isn't complete, or given up, leaves nothing behind.
        let mut short = New::arriving(tmp.path(), Some(7)).unwrap();
        short.add(b"abc").unwrap();
        assert!(short.done().is_err());
        drop(New::arriving(tmp.path(), None).unwrap());
        assert!(New::arriving(tmp.path(), Some(1 << 60)).is_err());
        assert_eq!(names(tmp.path()), ["1"]);
    }

    #[test]
    fn versions_and_copies_keep_their_contents() {
        use std::os::unix::fs::MetadataExt;
        let tmp = Tmp::new();
        let (file, copy) = (tmp.path().join("1"), tmp.path().join("copies/2"));
        New::of(tmp.path(), b"text").unwrap().put(&file).unwrap();
        let mut like = New::like(&tmp.path().join("copies"), &file).unwrap();
        assert_eq!(like.size(), 4);
        like.put(&copy).unwrap();
        drop(like);
        assert_eq!(fs::metadata(&file).unwrap().ino(), fs::metadata(&copy).unwrap().ino());
        // The same once more: nothing is left behind.
        New::like(&tmp.path().join("copies"), &file).unwrap().put(&copy).unwrap();
        assert_eq!(names(&tmp.path().join("copies")), ["2"]);
        // Adding to one leaves the other as it is, and goes on in place.
        assert_eq!(append(&file, b" and more").unwrap(), 13);
        assert_eq!(append(&file, b"!").unwrap(), 14);
        assert_eq!(fs::read(&file).unwrap(), b"text and more!");
        assert_eq!(fs::read(&copy).unwrap(), b"text");
        assert!(New::like(tmp.path(), &tmp.path().join("gone")).is_err());
        assert!(append(&tmp.path().join("gone"), b"x").is_err());
    }

    #[test]
    fn leftovers_go_after_a_day() {
        let tmp = Tmp::new();
        let dir = tmp.path().join("3");
        fs::create_dir(&dir).unwrap();
        for name in ["5", ".new-old", ".new-fresh"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        for name in ["5", ".new-old"] {
            File::options().write(true).open(dir.join(name)).unwrap().set_modified(long_ago).unwrap();
        }
        tidy_below(tmp.path());
        assert_eq!(names(&dir), [".new-fresh", "5"]);
    }
}
