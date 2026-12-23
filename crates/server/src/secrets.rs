//! Secrets the server has to use again, so that it can't keep them as hashes:
//! the private keys for DKIM and federation, the keys of two-step sign-in, its
//! own passwords for other systems. In the database they are sealed with the
//! key in `<data_dir>/secrets.key`. A copy of the database alone, such as a
//! dump that got into other hands, gives none of them away.
//!
//! The database knows which key it is sealed with (not the key itself). With
//! another one, or none, the server says so and doesn't start: it would seal
//! what comes next with a new key, and the old one, put back later, would no
//! longer fit all.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use sha2::Digest;

use crate::app::SettingsOverrides;
use crate::db::{Backend, params};
use crate::keyfile::{self, SealKey};
use crate::smtp::dkim;
use crate::store::{DkimKey, Store};

/// Its place in the data folder.
const FILE: &str = "secrets.key";
/// Under this key `meta` has which key the database is sealed with.
const KNOWN: &str = "secrets_key";
/// What is sealed starts with this.
const SEALED: &str = "sealed:";
/// The secrets in `meta` that have a row of their own.
const META: [&str; 2] = [crate::federation::KEY_META, crate::turn::SECRET_KEY];

/// The key, once it was needed, and the folder it is in.
#[derive(Default)]
pub struct Secrets {
    dir: OnceLock<PathBuf>,
    key: OnceLock<SealKey>,
}

/// The key in the file, when it is the one of the database.
struct Found {
    key: SealKey,
    id: String,
    /// Whether the database knows it yet.
    known: bool,
}

/// What had to go with a lost key (see [`Store::reset_secrets`]).
pub struct Forgotten {
    /// New DKIM keys, whose records have to get into the DNS.
    pub dkim: Vec<DkimKey>,
    /// Accounts whose two-step sign-in is off now.
    pub two_step: Vec<String>,
    /// Settings of the Admin Center that lack their password now.
    pub settings: Vec<&'static str>,
}

/// Names a key without telling anything about it.
fn id_of(key: &str) -> String {
    hex::encode(&sha2::Sha256::digest(format!("ondura {FILE} {key}"))[..8])
}

pub(crate) fn is_sealed(kept: &str) -> bool {
    kept.starts_with(SEALED)
}

impl Store {
    /// The key is in this folder, the data folder.
    pub fn secrets_in(&self, data_dir: &Path) {
        let _ = self.secrets.dir.set(data_dir.to_path_buf());
    }

    /// A key of its own for the database of a test.
    #[cfg(test)]
    pub(crate) fn secrets_of_test(&self) {
        let _ = self.secrets.key.set(SealKey::from_text(&SealKey::make()).unwrap());
    }

    fn secrets_file(&self) -> Result<PathBuf> {
        Ok(self.secrets.dir.get().context("the data folder isn't known")?.join(FILE))
    }

    /// None when it is lost: the file is missing, or has another key than the
    /// database is sealed with.
    fn find_secrets_key(&self) -> Result<Option<Found>> {
        let path = self.secrets_file()?;
        let known = self.get_meta(KNOWN)?;
        let text = match keyfile::load(&path)? {
            Some(text) => text,
            None if known.is_some() => return Ok(None),
            None => keyfile::load_or_make(&path, || Ok(SealKey::make()))?,
        };
        let id = id_of(&text);
        if known.as_ref().is_some_and(|k| *k != id) {
            return Ok(None);
        }
        let key = SealKey::from_text(&text).with_context(|| format!("{} is damaged", path.display()))?;
        Ok(Some(Found { key, id, known: known.is_some() }))
    }

    fn secrets_key(&self) -> Result<&SealKey> {
        if let Some(key) = self.secrets.key.get() {
            return Ok(key);
        }
        let Some(Found { key, id, known }) = self.find_secrets_key()? else {
            bail!(
                "the keys and passwords in the database are sealed with another key than the one in {path}, or it is missing.\n  \
                 Put this file back from the backup of the data directory. If it is lost for good, start over without it:\n    \
                 sudo ondura-server secrets reset",
                path = self.secrets_file()?.display()
            );
        };
        if !known {
            self.set_meta(KNOWN, &id)?;
        }
        Ok(self.secrets.key.get_or_init(|| key))
    }

    /// Seals `plain`. `about` says what it is and whose, and has to be the
    /// same to open it again.
    pub(crate) fn seal(&self, about: &str, plain: &str) -> Result<String> {
        Ok(format!("{SEALED}{}", B64.encode(self.secrets_key()?.seal(about.as_bytes(), plain.as_bytes())?)))
    }

    /// Opens what [`Store::seal`] made. A text that isn't sealed, from a
    /// release up to 1.1.101, is what it is.
    pub(crate) fn unseal(&self, about: &str, kept: &str) -> Result<String> {
        let Some(sealed) = kept.strip_prefix(SEALED) else { return Ok(kept.to_string()) };
        let plain = self.secrets_key()?.open(about.as_bytes(), &B64.decode(sealed)?).map_err(|e| anyhow!("{about} in the database can't be opened: {e}"))?;
        Ok(String::from_utf8(plain)?)
    }

    /// A secret that has a row of its own in `meta`.
    pub(crate) fn meta_secret(&self, name: &str) -> Result<Option<String>> {
        self.get_meta(name)?.map(|kept| self.unseal(name, &kept)).transpose()
    }

    pub(crate) fn set_meta_secret(&self, name: &str, plain: &str) -> Result<()> {
        let kept = self.seal(name, plain)?;
        self.set_meta(name, &kept)
    }

    /// Seals what releases up to 1.1.101 kept readable. Only the server does
    /// this when it starts: a command may run while an old server is still at
    /// work, which couldn't read its keys any more.
    pub fn seal_secrets(&self) -> Result<()> {
        self.secrets_key()?;
        let mut sealed = 0;
        let keys: Vec<(String, String)> = self.db().query_all("SELECT domain, private_key FROM dkim", params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for (domain, key) in keys.iter().filter(|(_, key)| !is_sealed(key)) {
            let kept = self.seal(&dkim::about(domain), key)?;
            sealed += self.db().execute("UPDATE dkim SET private_key = ?1 WHERE domain = ?2 AND private_key = ?3", params![kept, domain, key])?;
        }
        let codes: Vec<(i64, String)> = self.db().query_all("SELECT user_id, secret FROM totp", params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for (user, secret) in codes.iter().filter(|(_, secret)| !is_sealed(secret)) {
            let kept = self.seal(&crate::totp::about(*user), secret)?;
            sealed += self.db().execute("UPDATE totp SET secret = ?1 WHERE user_id = ?2 AND secret = ?3", params![kept, user, secret])?;
        }
        for name in META {
            if let Some(plain) = self.get_meta(name)?.filter(|kept| !is_sealed(kept)) {
                self.set_meta_secret(name, &plain)?;
                sealed += 1;
            }
        }
        sealed += SettingsOverrides::seal_stored(self)?;
        if sealed > 0 {
            self.overwrite_old_rows().context("remove the readable ones from the files of the database")?;
            tracing::info!(sealed, "keys and passwords in the database are sealed now");
        }
        Ok(())
    }

    /// A row that is changed stays in the file as it was, until the database
    /// needs the room. So these tables, which are small, are written anew.
    fn overwrite_old_rows(&self) -> Result<()> {
        let mut db = self.db();
        let sqlite = db.backend() == Backend::Sqlite;
        for table in ["dkim", "totp", "meta"] {
            db.execute_batch(&if sqlite {
                format!(
                    "PRAGMA secure_delete = ON; BEGIN; CREATE TEMP TABLE again AS SELECT * FROM {table}; DELETE FROM {table}; \
                     INSERT INTO {table} SELECT * FROM again; DROP TABLE again; COMMIT; PRAGMA secure_delete = OFF"
                )
            } else {
                format!("VACUUM FULL {table}")
            })?;
        }
        if sqlite {
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
        Ok(())
    }

    /// Starts over when the key is lost for good: what was sealed with it is
    /// replaced where the server can do so by itself, and forgotten where not.
    pub fn reset_secrets(&self) -> Result<Forgotten> {
        if self.find_secrets_key()?.is_some() {
            bail!("{} is the key the database is sealed with: there's nothing to reset", self.secrets_file()?.display());
        }
        // The key that is there by now is as good as a new one.
        let path = self.secrets_file()?;
        let text = keyfile::load_or_make(&path, || Ok(SealKey::make()))?;
        let key = SealKey::from_text(&text).with_context(|| format!("{} is damaged; remove it first", path.display()))?;
        self.secrets.key.set(key).map_err(|_| anyhow!("the key is in use"))?;

        let domains: Vec<String> = self.db().query_all("SELECT domain FROM dkim WHERE private_key LIKE 'sealed:%' ORDER BY domain", params![], |r| r.get(0))?;
        let dkim = domains.iter().map(|d| dkim::generate(self, d)).collect::<Result<_>>()?;
        let two_step = self.db().query_all(
            "SELECT u.email FROM totp t JOIN users u ON u.id = t.user_id WHERE t.enabled = 1 AND t.secret LIKE 'sealed:%' ORDER BY u.email",
            params![],
            |r| r.get(0),
        )?;
        self.db().execute("DELETE FROM totp WHERE secret LIKE 'sealed:%'", params![])?;
        for name in META {
            self.db().execute("DELETE FROM meta WHERE key = ?1 AND value LIKE 'sealed:%'", params![name])?;
        }
        let settings = SettingsOverrides::forget_sealed(self)?;
        // Last: if this was interrupted, it can be done again.
        self.set_meta(KNOWN, &id_of(&text))?;
        Ok(Forgotten { dkim, two_step, settings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::db::OptionalExtension;
    use crate::totp::{CodeCheck, base32_decode, code_at};

    const MAIL: &[u8] = b"From: a@example.com\r\nSubject: Test\r\n\r\nHallo\r\n";

    /// The same database after a restart, with its key in `dir`.
    fn restarted(store: &Store, dir: &Path) -> Store {
        let mut store = store.clone();
        store.secrets = Default::default();
        store.secrets_in(dir);
        store
    }

    fn kept(s: &Store, sql: &str) -> String {
        s.db().query_row(sql, params![], |r| r.get(0)).optional().unwrap().unwrap_or_default()
    }

    /// All that is secret, as it is in the database.
    fn all_kept(s: &Store) -> Vec<String> {
        [
            "SELECT private_key FROM dkim",
            "SELECT secret FROM totp",
            "SELECT value FROM meta WHERE key = 'federation_key'",
            "SELECT value FROM meta WHERE key = 'turn_secret'",
            "SELECT value FROM meta WHERE key = 'server_settings'",
        ]
        .map(|sql| kept(s, sql))
        .to_vec()
    }

    /// The code an app shows now, or in half a minute.
    fn code(secret: &str, later: i64) -> String {
        format!("{:06}", code_at(&base32_decode(secret).unwrap(), crate::store::now() / 30 + later))
    }

    const SETTINGS: &str = r#"{"oidc":{"enabled":true,"issuer":"https://id.example.com","clientId":"ondura","clientSecret":"oidc-secret"},"ldap":{"enabled":true,"url":"ldaps://dc.example.com","bindPassword":"ldap-secret"},"ice":{"urls":["turn:t.example.com"],"username":"u","credential":"turn-secret"},"gifs":{"enabled":true,"giphyKey":"giphysecret","rating":"g"},"ofALaterVersion":{"x":1}}"#;

    #[test]
    fn what_older_releases_kept_readable_is_sealed() {
        let (app, user) = App::test();
        let s = restarted(&app.store, &app.cfg.data_dir);
        // As 1.1.101 kept it.
        let pair = dkim::generate(&s, "example.com").unwrap();
        let private = s.unseal(&dkim::about("example.com"), &pair.private_key).unwrap();
        s.set_dkim(&DkimKey { private_key: private.clone(), ..pair.clone() }).unwrap();
        let secret = s.totp_begin(user.id).unwrap();
        s.db().execute("UPDATE totp SET secret = ?1", params![&secret]).unwrap();
        s.totp_enable(user.id, &code(&secret, 0)).unwrap();
        let federation = crate::federation::public_key(&s).unwrap();
        let federation_key = s.meta_secret(META[0]).unwrap().unwrap();
        s.set_meta(META[0], &federation_key).unwrap();
        s.set_meta(META[1], &"ab".repeat(32)).unwrap();
        s.set_meta("server_settings", SETTINGS).unwrap();
        assert!(!all_kept(&s).iter().any(|k| k.contains(SEALED)));

        s.seal_secrets().unwrap();
        let sealed = all_kept(&s);
        for readable in [&private, &secret, &federation_key, &"ab".repeat(32), "oidc-secret", "ldap-secret", "turn-secret", "giphysecret"] {
            assert!(!sealed.iter().any(|k| k.contains(readable)), "{readable}");
        }
        assert_eq!(sealed.concat().matches(SEALED).count(), 8);
        // It is still the same.
        assert!(dkim::sign(&s, "example.com", MAIL).unwrap().is_some());
        assert_eq!(s.dkim("example.com").unwrap().unwrap().public_key, pair.public_key);
        assert_eq!(s.totp_check(user.id, &code(&secret, 1)).unwrap(), CodeCheck::Ok);
        assert_eq!(crate::federation::public_key(&s).unwrap(), federation);
        assert_eq!(s.meta_secret(META[1]).unwrap().unwrap(), "ab".repeat(32));
        let settings = SettingsOverrides::stored(&s).unwrap();
        assert_eq!((settings.oidc.unwrap().client_secret, settings.ldap.unwrap().bind_password), ("oidc-secret".into(), "ldap-secret".into()));
        assert_eq!((settings.ice.unwrap().credential, settings.gifs.unwrap().giphy_key), ("turn-secret".into(), "giphysecret".into()));
        assert!(sealed[4].contains("ofALaterVersion"));
        // Once is enough, and the next start opens it.
        let again = restarted(&s, &app.cfg.data_dir);
        again.seal_secrets().unwrap();
        assert_eq!(all_kept(&s), sealed);
        assert!(dkim::sign(&again, "example.com", MAIL).unwrap().is_some());
    }

    /// Nothing of it stays behind in the file of the database either.
    #[test]
    fn the_old_text_is_overwritten() {
        let dir = std::env::temp_dir().join(format!("ondura-secrets-{}", uuid::Uuid::new_v4().simple()));
        let file = dir.join("ondura.db");
        let s = Store::open(&file).unwrap();
        s.secrets_in(&dir);
        for n in 0..20 {
            s.add_domain(&format!("d{n}.example.com")).unwrap();
            let key = DkimKey { domain: format!("d{n}.example.com"), selector: "s".into(), private_key: "Readable".repeat(200), public_key: "p".into() };
            s.set_dkim(&key).unwrap();
            let user = s.create_user(&format!("u{n}@d{n}.example.com"), "U", "pw", "user").unwrap();
            s.db().execute("INSERT INTO totp (user_id, secret) VALUES (?1, ?2)", params![user.id, "Readable".repeat(4)]).unwrap();
        }
        s.set_meta(META[1], &"Readable".repeat(8)).unwrap();
        s.set_meta("server_settings", SETTINGS).unwrap();
        s.seal_secrets().unwrap();
        assert_eq!(s.unseal(&dkim::about("d7.example.com"), &s.dkim("d7.example.com").unwrap().unwrap().private_key).unwrap(), "Readable".repeat(200));
        assert_eq!(kept(&s, "SELECT CAST(COUNT(*) AS TEXT) FROM totp"), "20");
        assert_eq!(s.get_meta("schema_version").unwrap().unwrap(), "1");
        for ext in ["", "-wal"] {
            let bytes = std::fs::read(format!("{}{ext}", file.display())).unwrap_or_default();
            for old in ["ReadableReadable", "oidc-secret", "ldap-secret"] {
                assert!(!bytes.windows(old.len()).any(|w| w == old.as_bytes()), "{old} in the file{ext}");
            }
        }
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nothing_starts_with_the_wrong_key() {
        let (app, user) = App::test();
        let dir = &app.cfg.data_dir;
        let s = restarted(&app.store, dir);
        let old = dkim::generate(&s, "example.com").unwrap();
        let secret = s.totp_begin(user.id).unwrap();
        s.totp_enable(user.id, &code(&secret, 0)).unwrap();
        let federation = crate::federation::public_key(&s).unwrap();
        s.set_meta("server_settings", SETTINGS).unwrap();
        s.seal_secrets().unwrap();
        let file = dir.join(FILE);
        let right = std::fs::read(&file).unwrap();
        let before = all_kept(&s);
        // There is nothing to reset as long as the key is there.
        assert!(restarted(&s, dir).reset_secrets().is_err());

        // Gone, empty, another one, not a key: nothing is made in its place.
        let other = SealKey::make();
        for wrong in [None, Some(""), Some(other.as_str()), Some("?")] {
            match wrong {
                None => std::fs::remove_file(&file).unwrap(),
                Some(text) => std::fs::write(&file, text).unwrap(),
            }
            let s = restarted(&s, dir);
            let error = s.seal_secrets().unwrap_err().to_string();
            assert!(error.contains("secrets reset") && error.contains(&*file.to_string_lossy()), "{error}");
            assert!(s.totp_check(user.id, &code(&secret, 1)).is_err() && dkim::sign(&s, "example.com", MAIL).is_err());
            assert!(dkim::generate(&s, "example.org").is_err() && SettingsOverrides::stored(&s).is_err());
            assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), wrong);
        }
        assert_eq!(all_kept(&s), before);
        // Put back, all is well.
        std::fs::write(&file, &right).unwrap();
        let s = restarted(&s, dir);
        s.seal_secrets().unwrap();
        assert_eq!(s.totp_check(user.id, &code(&secret, 1)).unwrap(), CodeCheck::Ok);

        // Lost for good.
        std::fs::remove_file(&file).unwrap();
        let s = restarted(&s, dir);
        let gone = s.reset_secrets().unwrap();
        assert_eq!((gone.dkim.len(), gone.two_step, gone.settings), (1, vec![user.email.clone()], vec!["oidc", "ldap", "ice", "gifs"]));
        let s = restarted(&s, dir);
        s.seal_secrets().unwrap();
        assert!(dkim::sign(&s, "example.com", MAIL).unwrap().is_some());
        assert_ne!(s.dkim("example.com").unwrap().unwrap().public_key, old.public_key);
        assert!(!s.totp_enabled(user.id).unwrap());
        assert_ne!(crate::federation::public_key(&s).unwrap(), federation);
        let settings = SettingsOverrides::stored(&s).unwrap();
        let (oidc, ldap) = (settings.oidc.unwrap(), settings.ldap.unwrap());
        assert!(!oidc.enabled && oidc.client_secret.is_empty() && oidc.client_id == "ondura");
        assert!(!ldap.enabled && ldap.bind_password.is_empty() && !ldap.url.is_empty());
        assert!(settings.ice.unwrap().credential.is_empty());
    }
}
