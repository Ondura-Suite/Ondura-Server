//! TLS for all listeners. The certificate is reloaded automatically when
//! the files change (Let's Encrypt renewals need no restart).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use rustls::ServerConfig;
use rustls::crypto::ring::sign::any_supported_type;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tracing::{info, warn};

#[derive(Debug)]
struct Reloading {
    cert: PathBuf,
    key: PathBuf,
    current: RwLock<(Arc<CertifiedKey>, Option<SystemTime>)>,
}

impl Reloading {
    fn open(cert: &Path, key: &Path) -> Result<Self> {
        let ck = load(cert, key)?;
        let pair = is_pair(&ck);
        if !pair {
            warn!(cert = %cert.display(), key = %key.display(), "the TLS key doesn't belong to the certificate: encrypted connections fail until both files are right");
        }
        // Without a time the files are read again at every tick.
        Ok(Reloading { cert: cert.to_path_buf(), key: key.to_path_buf(), current: RwLock::new((Arc::new(ck), mtime(cert).filter(|_| pair))) })
    }

    /// Reads the files again when the certificate is a new one.
    fn reload(&self) {
        let changed = mtime(&self.cert);
        if changed == self.current.read().unwrap_or_else(|e| e.into_inner()).1 {
            return;
        }
        match load(&self.cert, &self.key) {
            // Only one of the two files is new so far.
            Ok(ck) if !is_pair(&ck) => warn!(cert = %self.cert.display(), "TLS certificate changed, but the key belongs to another one: what was in use before stays"),
            Ok(ck) => {
                *self.current.write().unwrap_or_else(|e| e.into_inner()) = (Arc::new(ck), changed);
                info!(cert = %self.cert.display(), "TLS certificate reloaded");
            }
            Err(e) => warn!("TLS certificate changed but could not be loaded: {e:#}"),
        }
    }
}

impl ResolvesServerCert for Reloading {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap_or_else(|e| e.into_inner()).0.clone())
    }
}

/// Make sure a certificate and key exist at the configured paths. If either is
/// missing, generate a self-signed certificate for `hostname`, so the server
/// can start even before a real certificate (e.g. from certbot) is in place.
/// The real certificate, once dropped in, is picked up automatically by the
/// reloader.
///
/// What is there already isn't lost. A key without a certificate may be
/// waiting for the one a CA is about to issue for it, so it is used; and a
/// file that can't be used goes on as `<name>.old`.
pub fn ensure_self_signed(cert: &Path, key: &Path, hostnames: &[&str]) -> Result<()> {
    let there = |p: &Path| p.try_exists().with_context(|| format!("open {}", p.display()));
    let (has_cert, has_key) = (there(cert)?, there(key)?);
    if has_cert && has_key {
        return Ok(());
    }
    let waiting = has_key.then(|| std::fs::read_to_string(key).ok().and_then(|pem| rcgen::KeyPair::from_pem(&pem).ok())).flatten();
    let pair = match &waiting {
        Some(k) => k,
        None => &rcgen::KeyPair::generate().context("generate a TLS key")?,
    };
    let made = rcgen::CertificateParams::new(hostnames.iter().map(|h| h.to_string()).collect::<Vec<_>>()).and_then(|p| p.self_signed(pair)).context("generate self-signed certificate")?;
    for path in [cert, key] {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
    }
    let aside = |p: &Path| {
        let mut old = p.as_os_str().to_owned();
        old.push(".old");
        warn!(file = %p.display(), "kept as {}: there is no usable pair of certificate and key", old.display());
        std::fs::rename(p, &old).with_context(|| format!("rename {}", p.display()))
    };
    if has_cert {
        aside(cert)?;
    }
    if waiting.is_none() {
        if has_key {
            aside(key)?;
        }
        write_private_key(key, &pair.serialize_pem())?;
    }
    std::fs::write(cert, made.pem()).with_context(|| format!("write {}", cert.display()))?;
    warn!(
        hostnames = %hostnames.join(", "),
        cert = %cert.display(),
        "no TLS certificate found; generated a self-signed certificate so the server can start — replace it with a real one (e.g. via certbot), it will be picked up automatically"
    );
    Ok(())
}

/// Write a private key with owner-only permissions (0600).
fn write_private_key(path: &Path, pem: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(pem.as_bytes())?;
    Ok(())
}

fn load(cert: &Path, key: &Path) -> Result<CertifiedKey> {
    let pem = std::fs::read(cert).with_context(|| format!("open {}", cert.display()))?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem)
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("read certificates from {}", cert.display()))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificate in {}", cert.display()));
    }
    let pem = std::fs::read(key).with_context(|| format!("open {}", key.display()))?;
    let key = match PrivateKeyDer::from_pem_slice(&pem) {
        Err(pem::Error::NoItemsFound) => return Err(anyhow!("no private key in {}", key.display())),
        k => k.with_context(|| format!("read private key from {}", key.display()))?,
    };
    let signing = any_supported_type(&key).map_err(|e| anyhow!("unsupported private key: {e}"))?;
    Ok(CertifiedKey::new(certs, signing))
}

/// Whether certificate and key belong to each other. With a pair that
/// doesn't, every connection would fail.
fn is_pair(ck: &CertifiedKey) -> bool {
    !matches!(ck.keys_match(), Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::KeyMismatch)))
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub type Reloader = Arc<dyn Fn() + Send + Sync>;

/// Server TLS configuration with automatic reloading.
pub fn server_config(cert: &Path, key: &Path, alpn: &[&[u8]]) -> Result<(Arc<ServerConfig>, Reloader)> {
    let resolver = Arc::new(Reloading::open(cert, key)?);
    let mut cfg = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("{e}"))?
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok((Arc::new(cfg), Arc::new(move || resolver.reload())))
}

/// Check the certificate files every few minutes.
pub fn spawn_reloader(reloaders: Vec<Reloader>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tick.tick().await;
            for r in &reloaders {
                r();
            }
        }
    });
}

/// Client configuration for outgoing connections: verified against the
/// Mozilla roots, or with any certificate, as for opportunistic TLS towards
/// MX hosts that nothing better is known about.
pub fn client_config(verify: bool) -> Arc<rustls::ClientConfig> {
    if !verify {
        return client_config_with(|_, _| Ok(()));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(client_builder().with_root_certificates(roots).with_no_client_auth())
}

/// The same, but the server's certificates (its own first, then those it
/// sends along) are for `check` to judge, and nobody else looks at them. That
/// the server has the key to its own is made sure in any case.
pub fn client_config_with(check: impl Fn(&[CertificateDer<'_>], UnixTime) -> std::result::Result<(), rustls::Error> + Send + Sync + 'static) -> Arc<rustls::ClientConfig> {
    Arc::new(client_builder().dangerous().with_custom_certificate_verifier(Arc::new(Judge(Box::new(check)))).with_no_client_auth())
}

fn client_builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions().expect("protocol versions")
}

type Check = dyn Fn(&[CertificateDer<'_>], UnixTime) -> std::result::Result<(), rustls::Error> + Send + Sync;

struct Judge(Box<Check>);

impl std::fmt::Debug for Judge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Judge")
    }
}

impl rustls::client::danger::ServerCertVerifier for Judge {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let all: Vec<CertificateDer<'_>> = std::iter::once(end_entity).chain(intermediates).map(|c| CertificateDer::from(c.as_ref())).collect();
        (self.0)(&all, now)?;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_loads_self_signed() {
        let dir = std::env::temp_dir().join(format!("ondura-tls-test-{}", std::process::id()));
        let cert = dir.join("fullchain.pem");
        let key = dir.join("privkey.pem");
        let _ = std::fs::remove_dir_all(&dir);

        // First call generates both files.
        ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
        assert!(cert.exists() && key.exists());
        // The generated material must parse as a usable certificate/key.
        load(&cert, &key).unwrap();

        // Key file is owner-only (0600).
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);

        // Second call is a no-op: it must not overwrite the existing cert.
        let before = std::fs::read(&cert).unwrap();
        ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
        assert_eq!(std::fs::read(&cert).unwrap(), before);

        // A key that waits for its certificate stays the key.
        let own = std::fs::read(&key).unwrap();
        std::fs::remove_file(&cert).unwrap();
        ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), own);
        assert!(is_pair(&load(&cert, &key).unwrap()));
        // What can't be used is kept aside.
        let lone = std::fs::read(&cert).unwrap();
        std::fs::remove_file(&key).unwrap();
        ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
        assert_eq!(std::fs::read(dir.join("fullchain.pem.old")).unwrap(), lone);
        assert!(is_pair(&load(&cert, &key).unwrap()) && std::fs::read(&key).unwrap() != own);
        std::fs::write(&key, "not a key").unwrap();
        std::fs::remove_file(&cert).unwrap();
        ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
        assert_eq!(std::fs::read(dir.join("privkey.pem.old")).unwrap(), b"not a key");
        assert!(is_pair(&load(&cert, &key).unwrap()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_certificate_waits_for_its_key() {
        let dir = std::env::temp_dir().join(format!("ondura-tls-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pair = |name: &str| {
            let (cert, key) = (dir.join(name).join("cert.pem"), dir.join(name).join("key.pem"));
            ensure_self_signed(&cert, &key, &["mail.example.com"]).unwrap();
            (cert, key)
        };
        let (cert, key) = pair("used");
        let (next_cert, next_key) = pair("next");
        let copy = |from: &Path, to: &Path, time: u64| {
            std::fs::write(to, std::fs::read(from).unwrap()).unwrap();
            let f = std::fs::File::options().write(true).open(to).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(time)).unwrap();
        };
        let served = |r: &Reloading| r.current.read().unwrap().0.cert[0].to_vec();
        let first = Reloading::open(&cert, &key).unwrap();
        let before = served(&first);

        // The certificate is there already, the key isn't: nothing changes,
        // until the key has come as well.
        copy(&next_cert, &cert, 1_000);
        first.reload();
        assert_eq!(served(&first), before);
        // Started just then, the server takes the pair once it is one.
        let second = Reloading::open(&cert, &key).unwrap();
        assert!(!is_pair(&second.current.read().unwrap().0));
        copy(&next_key, &key, 1_000);
        for r in [&first, &second] {
            r.reload();
            assert_ne!(served(r), before);
            assert!(is_pair(&r.current.read().unwrap().0));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
