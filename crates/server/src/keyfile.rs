//! Keys the server makes for itself and keeps in files of the data folder.

use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, fchown};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};

/// The key (as text) in the file at `path`; none where there's no file, or
/// nothing in it, as when the disk was full.
pub fn load(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_string()).filter(|t| !t.is_empty())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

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
    if let Some(text) = load(path)? {
        return Ok(text);
    }
    if path.exists() {
        // Nothing in it: no key to lose.
        std::fs::remove_file(path).with_context(|| format!("replace {}", path.display()))?;
    }
    let text = make()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).with_context(|| format!("create {}", path.display()))?;
    // A command that root runs makes it for the service, which has to read it.
    if let Some(owner) = path.parent().and_then(|dir| std::fs::metadata(dir).ok()).filter(|d| d.uid() != 0)
        && file.metadata().is_ok_and(|f| f.uid() == 0)
    {
        fchown(&file, Some(owner.uid()), Some(owner.gid())).with_context(|| format!("hand {} to the service", path.display()))?;
    }
    if let Err(e) = file.write_all(text.as_bytes()).and_then(|()| file.sync_all()) {
        // Half a key would count as a damaged one from now on.
        let _ = std::fs::remove_file(path);
        return Err(e).with_context(|| format!("write {}", path.display()));
    }
    Ok(text)
}

/// A key that seals (AES-256-GCM) what lies in the database, so that a copy of
/// the database alone doesn't give it away.
pub struct SealKey(LessSafeKey);

impl SealKey {
    /// A new one, as text for its file.
    pub fn make() -> String {
        let mut key = [0u8; 32];
        rand::fill(&mut key);
        B64.encode(key)
    }

    pub fn from_text(text: &str) -> Result<SealKey> {
        let key = B64.decode(text).ok().and_then(|k| UnboundKey::new(&AES_256_GCM, &k).ok()).context("not a key")?;
        Ok(SealKey(LessSafeKey::new(key)))
    }

    /// The key in the file at `path`, made the first time.
    pub fn load(path: &Path) -> Result<SealKey> {
        Self::from_text(&load_or_make(path, || Ok(Self::make()))?).with_context(|| format!("{} is damaged", path.display()))
    }

    /// `about` says what it is and whose. It opens only as that again, so
    /// nothing sealed can be put in the place of something else.
    pub fn seal(&self, about: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        rand::fill(&mut nonce);
        let mut text = plain.to_vec();
        self.0.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(about), &mut text).map_err(|_| anyhow!("sealing failed"))?;
        Ok([&nonce[..], &text].concat())
    }

    pub fn open(&self, about: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        let Some((nonce, text)) = sealed.split_first_chunk::<12>() else { bail!("nothing sealed") };
        let mut text = text.to_vec();
        let plain = self.0.open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::from(about), &mut text).map_err(|_| anyhow!("sealed with another key"))?;
        Ok(plain.to_vec())
    }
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

    #[test]
    fn what_is_sealed_opens_only_with_its_key_and_as_what_it_is() {
        let key = SealKey::from_text(&SealKey::make()).unwrap();
        let sealed = key.seal(b"anna", b"secret").unwrap();
        assert_eq!(key.open(b"anna", &sealed).unwrap(), b"secret");
        assert_ne!(key.seal(b"anna", b"secret").unwrap(), sealed);
        assert!(key.open(b"ben", &sealed).is_err());
        assert!(SealKey::from_text(&SealKey::make()).unwrap().open(b"anna", &sealed).is_err());
        for n in 0..sealed.len() {
            assert!(key.open(b"anna", &sealed[..n]).is_err());
            let mut other = sealed.clone();
            other[n] ^= 1;
            assert!(key.open(b"anna", &other).is_err());
        }
        assert!(SealKey::from_text("").is_err() && SealKey::from_text("c2hvcnQ=").is_err() && SealKey::from_text("?").is_err());
    }
}
