//! CMS (RFC 5652) as S/MIME uses it: detached and enveloping SignedData,
//! and EnvelopedData with RSA key transport.

use anyhow::{Result, anyhow, bail};

use super::aes::{Aes, Cipher, TripleDes};
use super::asn1::{self, Node};
use super::cert::{self, Cert};
use super::oids;
use super::rsa::{self, PrivateKey};

/// Detached SignedData over `content`, signed with SHA-256.
pub fn sign(content: &[u8], signer: &Cert, chain: &[Cert], key: &PrivateKey, now: i64) -> Result<Vec<u8>> {
    let hash = ring::digest::digest(&ring::digest::SHA256, content);
    let attr = |oid: &str, value: Vec<u8>| asn1::seq(&[asn1::oid(oid), asn1::set_of(&[value])]);
    // What we can decrypt, strongest first (RFC 8551 SMIMECapabilities).
    let caps = asn1::seq(&[asn1::alg(oids::AES256_CBC, None), asn1::alg(oids::AES128_CBC, None), asn1::alg(oids::DES_EDE3_CBC, None)]);
    let attrs = vec![
        attr(oids::CONTENT_TYPE, asn1::oid(oids::DATA)),
        attr(oids::SIGNING_TIME, asn1::utc_time(now)),
        attr(oids::MESSAGE_DIGEST, asn1::octets(hash.as_ref())),
        attr(oids::SMIME_CAPABILITIES, caps),
    ];
    let signed_set = asn1::set_of(&attrs);
    let to_sign = ring::digest::digest(&ring::digest::SHA256, &signed_set);
    let sig = key.sign(&rsa::digest_info_sha256(to_sign.as_ref()))?;
    // The attributes go in as [0] IMPLICIT: same content, other tag.
    let mut signed_attrs = signed_set.clone();
    signed_attrs[0] = 0xa0;
    let signer_info = asn1::seq(&[
        asn1::small_uint(1),
        signer.issuer_and_serial(),
        asn1::alg(oids::SHA256, None),
        signed_attrs,
        asn1::alg(oids::RSA, Some(asn1::null())),
        asn1::octets(&sig),
    ]);
    let mut certs = vec![signer.der.clone()];
    certs.extend(chain.iter().filter(|c| c.der != signer.der).map(|c| c.der.clone()));
    let signed_data = asn1::seq(&[
        asn1::small_uint(1),
        asn1::set_of(&[asn1::alg(oids::SHA256, None)]),
        asn1::seq(&[asn1::oid(oids::DATA)]),
        asn1::implicit(0, true, &certs.concat()),
        asn1::set_of(&[signer_info]),
    ]);
    Ok(asn1::seq(&[asn1::oid(oids::SIGNED_DATA), asn1::explicit(0, &signed_data)]))
}

/// The outcome of checking a signature.
#[derive(Debug, Clone)]
pub struct Verified {
    pub signer: Option<Cert>,
    /// The signed content (the detached content, or the enveloped one).
    pub content: Vec<u8>,
    pub signing_time: Option<i64>,
    /// The signature matches the content and the signer's key.
    pub valid: bool,
    /// Certificates that came with the message (signer's chain).
    pub certs: Vec<Cert>,
    pub problem: Option<String>,
}

/// Check SignedData. `detached` is the content for a multipart/signed
/// message; without it the content is taken from inside the structure.
pub fn verify(p7: &[u8], detached: Option<&[u8]>) -> Result<Verified> {
    let ci = asn1::parse(p7)?;
    if ci.child(0)?.oid()? != oids::SIGNED_DATA {
        bail!("not a signed message");
    }
    let sd = ci.child(1)?.child(0)?;
    let encap = sd.child(2)?;
    let content = match detached {
        Some(c) => c.to_vec(),
        None => encap.find_context(0).map(|e| e.child(0).map(|o| o.bytes()).unwrap_or_default()).ok_or_else(|| anyhow!("the signed content is missing"))?,
    };
    let certs: Vec<Cert> = sd.find_context(0).map(|s| s.children.iter().filter_map(|c| Cert::parse(c.raw).ok()).collect()).unwrap_or_default();
    let infos = sd.children.last().ok_or_else(|| anyhow!("no signer"))?;
    let si = infos.children.first().ok_or_else(|| anyhow!("no signer"))?;
    let sid = si.child(1)?;
    let signer = certs.iter().find(|c| matches_sid(c, sid)).cloned();
    let mut v = Verified { signer: signer.clone(), content, signing_time: None, valid: false, certs: certs.clone(), problem: None };
    let Some(signer) = signer else {
        v.problem = Some("The signer's certificate is not included.".into());
        return Ok(v);
    };
    let hash_alg = si.child(2)?.child(0)?.oid()?;
    let Some(digest) = cert::digest(&hash_alg, &v.content) else {
        v.problem = Some("The signature uses a hash that isn't supported.".into());
        return Ok(v);
    };
    // Signed attributes, then signature algorithm and value.
    let attrs = si.find_context(0);
    let rest: Vec<&Node> = si.children.iter().skip(3).filter(|c| c.context().is_none()).collect();
    let (Some(sig_alg), Some(sig)) = (rest.first(), rest.get(1)) else { bail!("malformed signer") };
    let sig_alg = sig_alg.child(0)?.oid()?;
    let sig = sig.bytes();
    let signed_bytes = match attrs {
        Some(a) => {
            let mut digest_ok = false;
            for at in &a.children {
                let id = at.child(0)?.oid()?;
                let val = at.child(1)?.child(0)?;
                match id.as_str() {
                    oids::MESSAGE_DIGEST => digest_ok = super::ct_eq(&val.bytes(), &digest),
                    oids::SIGNING_TIME => v.signing_time = val.time().ok(),
                    _ => {}
                }
            }
            if !digest_ok {
                v.problem = Some("The message was changed after it was signed.".into());
                return Ok(v);
            }
            let mut b = a.raw.to_vec();
            b[0] = asn1::SET;
            b
        }
        None => v.content.clone(),
    };
    v.valid = cert::verify_with(&signer.key, &sig_alg, Some(&hash_alg), &signed_bytes, &sig);
    if !v.valid {
        v.problem = Some("The signature doesn't match.".into());
    }
    Ok(v)
}

fn matches_sid(c: &Cert, sid: &Node) -> bool {
    if sid.context() == Some(0) {
        return c.key_id.as_deref() == Some(sid.content);
    }
    let (Ok(issuer), Ok(serial)) = (sid.child(0), sid.child(1)) else { return false };
    issuer.raw == c.issuer_raw.as_slice() && serial.content == c.serial.as_slice()
}

/// EnvelopedData of `content` for the given recipients (RSA keys only),
/// with AES-256-CBC.
pub fn encrypt(content: &[u8], recipients: &[Cert]) -> Result<Vec<u8>> {
    let mut cek = [0u8; 32];
    let mut iv = [0u8; 16];
    rand::fill(&mut cek);
    rand::fill(&mut iv);
    let mut infos = Vec::new();
    for r in recipients {
        let cert::Key::Rsa(k) = &r.key else { bail!("The certificate of {} has no RSA key.", r.emails.first().cloned().unwrap_or_else(|| r.subject.clone())) };
        infos.push(asn1::seq(&[asn1::small_uint(0), r.issuer_and_serial(), asn1::alg(oids::RSA, Some(asn1::null())), asn1::octets(&k.encrypt(&cek)?)]));
    }
    let ct = Cipher::Aes(Aes::new(&cek)?).cbc_encrypt(&iv, content);
    let eci = asn1::seq(&[asn1::oid(oids::DATA), asn1::alg(oids::AES256_CBC, Some(asn1::octets(&iv))), asn1::implicit(0, false, &ct)]);
    let ed = asn1::seq(&[asn1::small_uint(0), asn1::set_of(&infos), eci]);
    Ok(asn1::seq(&[asn1::oid(oids::ENVELOPED_DATA), asn1::explicit(0, &ed)]))
}

/// The kind of CMS structure.
pub fn content_type(p7: &[u8]) -> Option<String> {
    asn1::parse(p7).ok()?.child(0).ok()?.oid().ok()
}

/// Decrypt EnvelopedData with one of the given keys.
pub fn decrypt(p7: &[u8], keys: &[(Cert, PrivateKey)]) -> Result<Vec<u8>> {
    let ci = asn1::parse(p7)?;
    match ci.child(0)?.oid()?.as_str() {
        oids::ENVELOPED_DATA => {}
        oids::AUTH_ENVELOPED_DATA => bail!("This message uses AES-GCM encryption, which isn't supported yet."),
        _ => bail!("not an encrypted message"),
    }
    let ed = ci.child(1)?.child(0)?;
    // An optional [0] originatorInfo comes after the version.
    let rest: Vec<&Node> = ed.children.iter().skip(1).filter(|c| c.context() != Some(0)).collect();
    let (Some(infos), Some(eci)) = (rest.first(), rest.get(1)) else { bail!("malformed encrypted message") };
    let alg = eci.child(1)?;
    let iv = alg.child(1).map(|n| n.bytes()).unwrap_or_default();
    let data = eci.find_context(0).ok_or_else(|| anyhow!("the encrypted content is missing"))?.bytes();
    let (key_len, aes) = match alg.child(0)?.oid()?.as_str() {
        oids::AES256_CBC => (32, true),
        oids::AES192_CBC => (24, true),
        oids::AES128_CBC => (16, true),
        oids::DES_EDE3_CBC => (24, false),
        _ => bail!("This message uses a cipher that isn't supported."),
    };
    let mut addressed = false;
    for ri in &infos.children {
        // KeyTransRecipientInfo only (SEQUENCE); key agreement isn't supported.
        if ri.tag != asn1::SEQUENCE {
            continue;
        }
        let rid = ri.child(1)?;
        for (c, k) in keys {
            if !matches_sid(c, rid) {
                continue;
            }
            addressed = true;
            let cek = k.decrypt_key(&ri.child(3)?.bytes(), key_len);
            let cipher = if aes { Cipher::Aes(Aes::new(&cek)?) } else { Cipher::TripleDes(Box::new(TripleDes::new(&cek)?)) };
            if let Ok(plain) = cipher.cbc_decrypt(&iv, &data) {
                return Ok(plain);
            }
        }
    }
    if addressed {
        bail!("The message could not be decrypted.");
    }
    bail!("The message wasn't encrypted for any of your certificates.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smime::testdata;

    fn me() -> (Cert, PrivateKey) {
        (Cert::parse(&testdata::cert_der()).unwrap(), PrivateKey::from_der(&testdata::key_der()).unwrap())
    }

    #[test]
    fn sign_and_verify_round_trip() {
        let (c, k) = me();
        let p7 = sign(b"Content-Type: text/plain\r\n\r\nHi\r\n", &c, &[], &k, 1_800_000_000).unwrap();
        let v = verify(&p7, Some(b"Content-Type: text/plain\r\n\r\nHi\r\n")).unwrap();
        assert!(v.valid, "{:?}", v.problem);
        assert_eq!(v.signing_time, Some(1_800_000_000));
        assert_eq!(v.signer.unwrap().emails[0], "niklas@example.com");
        let bad = verify(&p7, Some(b"Content-Type: text/plain\r\n\r\nHo\r\n")).unwrap();
        assert!(!bad.valid && bad.problem.unwrap().contains("changed"));
    }

    #[test]
    fn encrypt_and_decrypt_round_trip() {
        let (c, k) = me();
        let anna = Cert::parse(&testdata::cert2_der()).unwrap();
        let p7 = encrypt(b"secret entity", &[c.clone(), anna.clone()]).unwrap();
        assert_eq!(content_type(&p7).as_deref(), Some(oids::ENVELOPED_DATA));
        assert_eq!(decrypt(&p7, &[(c, k)]).unwrap(), b"secret entity");
        let anna_key = PrivateKey::from_der(&testdata::key2_der()).unwrap();
        assert_eq!(decrypt(&p7, &[(anna, anna_key)]).unwrap(), b"secret entity");
        let only_anna = encrypt(b"x", &[Cert::parse(&testdata::cert2_der()).unwrap()]).unwrap();
        assert!(decrypt(&only_anna, &[me()]).unwrap_err().to_string().contains("wasn't encrypted for"));
    }
}
