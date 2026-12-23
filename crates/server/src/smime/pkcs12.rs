//! Reading PKCS#12 (.p12/.pfx) files: the private key and certificates,
//! protected with PBES2 (PBKDF2 + AES, today's default) or the older
//! SHA-1/3DES scheme. The integrity MAC is checked first, so a wrong
//! password gives a clear error.

use anyhow::{Result, anyhow, bail};

use super::aes::{Aes, Cipher, TripleDes};
use super::asn1::{self, Node};
use super::oids;

pub struct Contents {
    /// PKCS#8 PrivateKeyInfo DER.
    pub keys: Vec<Vec<u8>>,
    pub certs: Vec<Vec<u8>>,
}

/// Rounds of the key derivation all parts of a file may ask for together.
/// Usual are a few thousand up to about a million; a file with many parts
/// that each ask for the most would keep a core busy for hours.
const MAX_ROUNDS: u64 = 20_000_000;

/// The rounds a part asks for, taken from what is `left`.
fn rounds(n: u64, left: &mut u64) -> Result<u32> {
    let n = n.max(1);
    *left = left.checked_sub(n).ok_or_else(|| anyhow!("The file is encrypted in a way that isn't supported."))?;
    Ok(u32::try_from(n)?)
}

pub fn parse(data: &[u8], password: &str) -> Result<Contents> {
    let mut left = MAX_ROUNDS;
    let pfx = asn1::parse(data).map_err(|_| anyhow!("This is not a PKCS#12 file."))?;
    let auth_safe = pfx.child(1)?;
    if auth_safe.child(0)?.oid()? != oids::DATA {
        bail!("Only password-protected PKCS#12 files are supported.");
    }
    let safe_bytes = auth_safe.child(1)?.child(0)?.bytes();
    if let Ok(mac) = pfx.child(2) {
        check_mac(mac, &safe_bytes, password, &mut left)?;
    }
    let safe = asn1::parse(&safe_bytes)?;
    let mut out = Contents { keys: Vec::new(), certs: Vec::new() };
    for ci in &safe.children {
        let kind = ci.child(0)?.oid()?;
        let content = match kind.as_str() {
            oids::DATA => ci.child(1)?.child(0)?.bytes(),
            oids::ENCRYPTED_DATA => {
                let ed = ci.child(1)?.child(0)?;
                let eci = ed.child(1)?;
                let alg = eci.child(1)?;
                let enc = eci.find_context(0).ok_or_else(|| anyhow!("empty encrypted data"))?.bytes();
                decrypt(alg, &enc, password, &mut left)?
            }
            _ => continue,
        };
        let bags = asn1::parse(&content)?;
        for bag in &bags.children {
            let value = bag.child(1)?.child(0)?;
            match bag.child(0)?.oid()?.as_str() {
                oids::KEY_BAG => out.keys.push(value.raw.to_vec()),
                oids::SHROUDED_KEY_BAG => out.keys.push(decrypt(value.child(0)?, &value.child(1)?.bytes(), password, &mut left)?),
                oids::CERT_BAG if value.child(0)?.oid()? == oids::X509_CERT => out.certs.push(value.child(1)?.child(0)?.bytes()),
                _ => {}
            }
        }
    }
    if out.keys.is_empty() {
        bail!("The file holds no private key.");
    }
    Ok(out)
}

fn check_mac(mac: &Node, data: &[u8], password: &str, left: &mut u64) -> Result<()> {
    let di = mac.child(0)?;
    let hash = di.child(0)?.child(0)?.oid()?;
    let want = di.child(1)?.bytes();
    let salt = mac.child(1)?.bytes();
    let iter = mac.child(2).and_then(|n| n.small_int()).unwrap_or(1);
    let (alg, len) = match hash.as_str() {
        oids::SHA1 => (ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, 20),
        oids::SHA256 => (ring::hmac::HMAC_SHA256, 32),
        oids::SHA512 => (ring::hmac::HMAC_SHA512, 64),
        _ => bail!("The file uses an integrity check that isn't supported."),
    };
    let key = kdf(&hash, &salt, rounds(iter, left)?, password, 3, len)?;
    let tag = ring::hmac::sign(&ring::hmac::Key::new(alg, &key), data);
    if !super::ct_eq(tag.as_ref(), &want) {
        bail!("The password is wrong.");
    }
    Ok(())
}

fn decrypt(alg: &Node, data: &[u8], password: &str, left: &mut u64) -> Result<Vec<u8>> {
    match alg.child(0)?.oid()?.as_str() {
        oids::PBES2 => {
            let params = alg.child(1)?;
            let kdf_alg = params.child(0)?;
            if kdf_alg.child(0)?.oid()? != oids::PBKDF2 {
                bail!("unsupported key derivation");
            }
            let kp = kdf_alg.child(1)?;
            let salt = kp.child(0)?.bytes();
            let iter = rounds(kp.child(1)?.small_int()?, left)?;
            let prf = kp.children.iter().find(|c| c.tag == asn1::SEQUENCE).and_then(|p| p.child(0).ok()?.oid().ok()).unwrap_or_else(|| oids::HMAC_SHA1.to_string());
            let enc = params.child(1)?;
            let iv = enc.child(1)?.bytes();
            let (key_len, aes) = match enc.child(0)?.oid()?.as_str() {
                oids::AES256_CBC => (32, true),
                oids::AES192_CBC => (24, true),
                oids::AES128_CBC => (16, true),
                oids::DES_EDE3_CBC => (24, false),
                _ => bail!("The file is encrypted with a cipher that isn't supported."),
            };
            let prf = match prf.as_str() {
                oids::HMAC_SHA256 => ring::pbkdf2::PBKDF2_HMAC_SHA256,
                oids::HMAC_SHA512 => ring::pbkdf2::PBKDF2_HMAC_SHA512,
                oids::HMAC_SHA1 => ring::pbkdf2::PBKDF2_HMAC_SHA1,
                _ => bail!("unsupported key derivation"),
            };
            let mut key = vec![0u8; key_len];
            let iter = std::num::NonZeroU32::new(iter).ok_or_else(|| anyhow!("bad iteration count"))?;
            ring::pbkdf2::derive(prf, iter, &salt, password.as_bytes(), &mut key);
            let cipher = if aes { Cipher::Aes(Aes::new(&key)?) } else { Cipher::TripleDes(Box::new(TripleDes::new(&key)?)) };
            cipher.cbc_decrypt(&iv, data).map_err(|_| anyhow!("The password is wrong."))
        }
        oids::PBE_SHA1_3DES => {
            let params = alg.child(1)?;
            let salt = params.child(0)?.bytes();
            let iter = rounds(params.child(1)?.small_int()?, left)?;
            let key = kdf(oids::SHA1, &salt, iter, password, 1, 24)?;
            let iv = kdf(oids::SHA1, &salt, iter, password, 2, 8)?;
            Cipher::TripleDes(Box::new(TripleDes::new(&key)?)).cbc_decrypt(&iv, data).map_err(|_| anyhow!("The password is wrong."))
        }
        oids::PBE_SHA1_RC2_40 | oids::PBE_SHA1_RC2_128 => {
            bail!("The file uses the old RC2 encryption. Export it again with AES-256 (e.g. `openssl pkcs12 -export` without -legacy, or \"AES256-SHA256\" in Windows).")
        }
        _ => bail!("The file is encrypted in a way that isn't supported."),
    }
}

/// The PKCS#12 key derivation (RFC 7292 appendix B) with SHA-1 or SHA-256.
fn kdf(hash: &str, salt: &[u8], iter: u32, password: &str, id: u8, n: usize) -> Result<Vec<u8>> {
    let alg = match hash {
        oids::SHA1 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        oids::SHA256 => &ring::digest::SHA256,
        oids::SHA512 => &ring::digest::SHA512,
        _ => bail!("unsupported hash"),
    };
    let v = if hash == oids::SHA512 { 128 } else { 64 };
    // The password as BMPString with a trailing zero character.
    let mut pw: Vec<u8> = password.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
    pw.extend_from_slice(&[0, 0]);
    let fill = |src: &[u8]| -> Vec<u8> {
        if src.is_empty() {
            return Vec::new();
        }
        let len = v * src.len().div_ceil(v);
        src.iter().cycle().take(len).copied().collect()
    };
    let mut i_buf = fill(salt);
    i_buf.extend(fill(&pw));
    let d = vec![id; v];
    let mut out = Vec::new();
    while out.len() < n {
        let mut ctx = ring::digest::Context::new(alg);
        ctx.update(&d);
        ctx.update(&i_buf);
        let mut a = ctx.finish().as_ref().to_vec();
        for _ in 1..iter {
            a = ring::digest::digest(alg, &a).as_ref().to_vec();
        }
        out.extend_from_slice(&a);
        if out.len() >= n {
            break;
        }
        let b: Vec<u8> = a.iter().cycle().take(v).copied().collect();
        for chunk in i_buf.chunks_mut(v) {
            let mut carry = 1u16;
            for k in (0..v).rev() {
                let s = chunk[k] as u16 + b[k] as u16 + carry;
                chunk[k] = s as u8;
                carry = s >> 8;
            }
        }
    }
    out.truncate(n);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::{cert::Cert, PrivateKey, testdata};

    #[test]
    fn reads_aes_and_legacy_files() {
        for data in [testdata::p12_aes(), testdata::p12_legacy()] {
            let c = parse(&data, "geheim").unwrap();
            assert_eq!(c.keys.len(), 1);
            let cert = Cert::parse(&c.certs[0]).unwrap();
            assert_eq!(cert.emails, vec!["niklas@example.com".to_string()]);
            let key = PrivateKey::from_der(&c.keys[0]).unwrap();
            assert!(key.matches(&Cert::parse(&testdata::cert_der()).unwrap()));
            let err = parse(&data, "falsch").err().unwrap().to_string();
            assert!(err.contains("password"), "{err}");
        }
    }

    /// Every part states its own rounds; together they have a limit.
    #[test]
    fn a_whole_file_shares_the_rounds() {
        let part = |rounds: u64| {
            let kdf = asn1::seq(&[asn1::oid(oids::PBKDF2), asn1::seq(&[asn1::octets(b"salz"), asn1::small_uint(rounds)])]);
            let cipher = asn1::seq(&[asn1::oid(oids::AES256_CBC), asn1::octets(&[0; 16])]);
            let alg = asn1::seq(&[asn1::oid(oids::PBES2), asn1::seq(&[kdf, cipher])]);
            let value = asn1::explicit(0, &asn1::seq(&[alg, asn1::octets(&[0; 16])]));
            asn1::seq(&[asn1::oid(oids::SHROUDED_KEY_BAG), value])
        };
        let file = |parts: &[Vec<u8>]| {
            let data = |d: &[u8]| asn1::seq(&[asn1::oid(oids::DATA), asn1::explicit(0, &asn1::octets(d))]);
            asn1::seq(&[asn1::small_uint(3), data(&asn1::seq(&[data(&asn1::seq(parts))]))])
        };
        let error = |f: &[u8]| parse(f, "x").err().unwrap().to_string();
        assert!(error(&file(&[part(1000)])).contains("password"), "only the content is wrong");
        for rounds in [MAX_ROUNDS + 1, u64::from(u32::MAX) + 1, 1 << 62] {
            assert!(error(&file(&[part(rounds)])).contains("isn't supported"));
        }
        let mut left = 100;
        assert_eq!((rounds(60, &mut left).unwrap(), rounds(0, &mut left).unwrap(), left), (60, 1, 39));
        assert!(rounds(40, &mut left).is_err());
    }
}
