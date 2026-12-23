//! Keys the server makes for itself and keeps in files of the data folder.

use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};

/// The key (as text) in the file at `path`; the first time `make` gives one,
/// which is kept there for the server alone to read.
///
/// A new one is made only where there is none. A file that can't be read
/// right now (too many open files, another owner after a restore) still
/// holds the key everything so far was made with: another one written over
/// it would lose all of that for good.
pub fn load_or_make(path: &Path, make: impl FnOnce() -> Result<String>) -> Result<String> {
    // Requests that come together would each make one.
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => return Ok(text.trim().to_string()),
        // Nothing in it, as when the disk was full: no key to lose.
        Ok(_) => std::fs::remove_file(path).with_context(|| format!("replace {}", path.display()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }
    let text = make()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).with_context(|| format!("create {}", path.display()))?;
    if let Err(e) = file.write_all(text.as_bytes()).and_then(|()| file.sync_all()) {
        // Half a key would count as a damaged one from now on.
        let _ = std::fs::remove_file(path);
        return Err(e).with_context(|| format!("write {}", path.display()));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_key_is_made_once_and_never_replaced() {
        let dir = std::env::temp_dir().join(format!("ondura-keyfile-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("some.key");
        assert_eq!(load_or_make(&path, || Ok("first".into())).unwrap(), "first");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let never = || -> Result<String> { panic!("there is a key already") };
        assert_eq!(load_or_make(&path, never).unwrap(), "first");
        // What can't be read stays as it is: here bytes that aren't text,
        // and a folder in place of the file.
        std::fs::write(&path, b"\xff\xfe").unwrap();
        assert!(load_or_make(&path, never).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"\xff\xfe");
        assert!(load_or_make(&dir, never).is_err());
        // An empty file holds no key.
        std::fs::write(&path, b"\n").unwrap();
        assert_eq!(load_or_make(&path, || Ok("second".into())).unwrap(), "second");
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
