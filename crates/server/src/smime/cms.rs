//! CMS (RFC 5652) as S/MIME uses it: detached and enveloping SignedData,
//! and EnvelopedData with RSA key transport.

use anyhow::{Result, anyhow, bail};

use super::aes::{Aes, Cipher, TripleDes};
use super::asn1::{self, Node};
use super::cert::{self, Cert};
use super::oids;
use super::key::PrivateKey;

/// Detached SignedData over `content`, signed with SHA-256.
pub fn sign(content: &[u8], signer: &Cert, chain: &[Cert], key: &PrivateKey, now: i64) -> Result<Vec<u8>> {
    let digest_oid = key.digest_oid();
    let hash = ring::digest::digest(if digest_oid == oids::SHA384 { &ring::digest::SHA384 } else { &ring::digest::SHA256 }, content);
    let attr = |oid: &str, value: Vec<u8>| asn1::seq(&[asn1::oid(oid), asn1::set_of(&[value])]);
    // What we can decrypt, strongest first (RFC 8551 SMIMECapabilities).
    let caps = asn1::seq(&[
        asn1::alg(oids::AES256_GCM, None),
        asn1::alg(oids::AES256_CBC, None),
        asn1::alg(oids::AES128_GCM, None),
        asn1::alg(oids::AES128_CBC, None),
        asn1::alg(oids::DES_EDE3_CBC, None),
    ]);
    let attrs = vec![
        attr(oids::CONTENT_TYPE, asn1::oid(oids::DATA)),
        attr(oids::SIGNING_TIME, asn1::utc_time(now)),
        attr(oids::MESSAGE_DIGEST, asn1::octets(hash.as_ref())),
        attr(oids::SMIME_CAPABILITIES, caps),
    ];
    let signed_set = asn1::set_of(&attrs);
    let (sig_alg, sig) = key.sign_attrs(&signed_set)?;
    // The attributes go in as [0] IMPLICIT: same content, other tag.
    let mut signed_attrs = signed_set.clone();
    signed_attrs[0] = 0xa0;
    let signer_info = asn1::seq(&[
        asn1::small_uint(1),
        signer.issuer_and_serial(),
        asn1::alg(digest_oid, None),
        signed_attrs,
        sig_alg,
        asn1::octets(&sig),
    ]);
    let mut certs = vec![signer.der.clone()];
    certs.extend(chain.iter().filter(|c| c.der != signer.der).map(|c| c.der.clone()));
    let signed_data = asn1::seq(&[
        asn1::small_uint(1),
        asn1::set_of(&[asn1::alg(digest_oid, None)]),
        asn1::seq(&[asn1::oid(oids::DATA)]),
        asn1::implicit(0, true, &certs.concat()),
        asn1::set_of(&[signer_info]),
    ]);
    Ok(asn1::seq(&[asn1::oid(oids::SIGNED_DATA), asn1::explicit(0, &signed_data)]))
}

/// `Verified::problem` when it isn't what was signed (any more).
pub const CHANGED: &str = "The message was changed after it was signed.";
pub const MISMATCH: &str = "The signature doesn't match.";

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
    let content_type = encap.child(0)?.oid()?;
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
        // Two texts with the same SHA-1 or MD5 hash can be made: one gets
        // signed, the other is shown.
        let old = matches!(hash_alg.as_str(), oids::SHA1 | oids::MD5);
        v.problem = Some(if old { "The signature was made with an outdated method that can be forged." } else { "The signature uses a hash that isn't supported." }.into());
        return Ok(v);
    };
    // Signed attributes, then signature algorithm and value. (The signer in
    // front of them can be a [0] as well: the key identifier.)
    let rest = si.children.get(3..).unwrap_or_default();
    let attrs = rest.iter().find(|c| c.context() == Some(0));
    let rest: Vec<&Node> = rest.iter().filter(|c| c.context().is_none()).collect();
    let (Some(sig_alg), Some(sig)) = (rest.first(), rest.get(1)) else { bail!("malformed signer") };
    let sig_alg = sig_alg.child(0)?.oid()?;
    let sig = sig.bytes();
    let signed_bytes = match attrs {
        Some(a) => {
            let mut digest_ok = false;
            let mut type_ok = true;
            for at in &a.children {
                let id = at.child(0)?.oid()?;
                let val = at.child(1)?.child(0)?;
                match id.as_str() {
                    oids::MESSAGE_DIGEST => digest_ok = super::ct_eq(&val.bytes(), &digest),
                    oids::CONTENT_TYPE => type_ok = val.oid().is_ok_and(|t| t == content_type),
                    oids::SIGNING_TIME => v.signing_time = val.time().ok(),
                    _ => {}
                }
            }
            if !digest_ok || !type_ok {
                v.problem = Some(CHANGED.into());
                return Ok(v);
            }
            let mut b = a.raw.to_vec();
            b[0] = asn1::SET;
            b
        }
        // Without attributes the signature is over the content itself. The
        // attributes of another signature mustn't pass as such content.
        None if is_attributes(&v.content) => {
            v.problem = Some(MISMATCH.into());
            return Ok(v);
        }
        None => v.content.clone(),
    };
    v.valid = cert::verify_with(&signer.key, &sig_alg, Some(&hash_alg), &signed_bytes, &sig);
    if !v.valid {
        v.problem = Some(MISMATCH.into());
    }
    Ok(v)
}

/// Whether the data are the signed attributes of a signature.
fn is_attributes(data: &[u8]) -> bool {
    let known = |a: &Node| a.child(0).and_then(|i| i.oid()).is_ok_and(|i| i == oids::MESSAGE_DIGEST || i == oids::CONTENT_TYPE);
    data.first() == Some(&asn1::SET) && asn1::parse(data).is_ok_and(|s| s.children.iter().any(known))
}

fn matches_sid(c: &Cert, sid: &Node) -> bool {
    if sid.context() == Some(0) {
        return c.key_id.as_deref() == Some(sid.content);
    }
    let (Ok(issuer), Ok(serial)) = (sid.child(0), sid.child(1)) else { return false };
    issuer.raw == c.issuer_raw.as_slice() && serial.content == c.serial.as_slice()
}

/// The ECC-CMS-SharedInfo the KDF of RFC 5753 mixes in.
fn shared_info(wrap_oid: &str, ukm: Option<&[u8]>, key_bits: u32) -> Vec<u8> {
    let mut parts = vec![asn1::alg(wrap_oid, None)];
    if let Some(u) = ukm {
        parts.push(asn1::explicit(0, &asn1::octets(u)));
    }
    parts.push(asn1::explicit(2, &asn1::octets(&key_bits.to_be_bytes())));
    asn1::seq(&parts)
}

/// The hash a key agreement scheme's KDF uses.
fn kdf_hash(scheme: &str) -> Option<&'static ring::digest::Algorithm> {
    match scheme {
        oids::ECDH_SHA1_KDF => Some(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY),
        oids::ECDH_SHA256_KDF => Some(&ring::digest::SHA256),
        oids::ECDH_SHA384_KDF => Some(&ring::digest::SHA384),
        oids::ECDH_SHA512_KDF => Some(&ring::digest::SHA512),
        _ => None,
    }
}

/// KeyAgreeRecipientInfo for an EC recipient: an ephemeral key, ECDH with
/// the recipient's key, the X9.63 KDF with SHA-256, and AES-256 key wrap.
fn key_agree_info(r: &Cert, curve: &str, point: &[u8], cek: &[u8]) -> Result<Vec<u8>> {
    use ring::agreement::{ECDH_P256, ECDH_P384, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
    let alg = if curve == oids::P384 { &ECDH_P384 } else { &ECDH_P256 };
    let rng = ring::rand::SystemRandom::new();
    let eph = EphemeralPrivateKey::generate(alg, &rng).map_err(|_| anyhow!("key generation failed"))?;
    let eph_pub = eph.compute_public_key().map_err(|_| anyhow!("key generation failed"))?.as_ref().to_vec();
    let info = shared_info(oids::AES256_WRAP, None, 256);
    let kek = agree_ephemeral(eph, &UnparsedPublicKey::new(alg, point), |z| super::ec::kdf_x963(&ring::digest::SHA256, z, &info, 32))
        .map_err(|_| anyhow!("The EC key of {} can't be used.", r.emails.first().cloned().unwrap_or_default()))?;
    let wrapped = super::ec::aes_wrap(&kek, cek)?;
    let originator = asn1::implicit(1, true, &[asn1::alg(oids::EC_PUBLIC_KEY, None), asn1::tlv(asn1::BIT_STRING, &[&[0u8][..], &eph_pub].concat())].concat());
    Ok(asn1::implicit(
        1,
        true,
        &[
            asn1::small_uint(3),
            asn1::explicit(0, &originator),
            asn1::alg(oids::ECDH_SHA256_KDF, Some(asn1::alg(oids::AES256_WRAP, None))),
            asn1::seq(&[asn1::seq(&[r.issuer_and_serial(), asn1::octets(&wrapped)])]),
        ]
        .concat(),
    ))
}

/// EnvelopedData of `content` for the given recipients with AES-256-CBC:
/// key transport for RSA certificates, key agreement (ECDH) for EC ones.
pub fn encrypt(content: &[u8], recipients: &[Cert]) -> Result<Vec<u8>> {
    let mut cek = [0u8; 32];
    let mut iv = [0u8; 16];
    rand::fill(&mut cek);
    rand::fill(&mut iv);
    let mut infos = Vec::new();
    let mut agree = false;
    for r in recipients {
        match &r.key {
            cert::Key::Rsa(k) => infos.push(asn1::seq(&[asn1::small_uint(0), r.issuer_and_serial(), asn1::alg(oids::RSA, Some(asn1::null())), asn1::octets(&k.encrypt(&cek)?)])),
            cert::Key::Ec(curve, point) if curve == oids::P256 || curve == oids::P384 => {
                infos.push(key_agree_info(r, curve, point, &cek)?);
                agree = true;
            }
            _ => bail!("The certificate of {} has a key that can't be used for encryption.", r.emails.first().cloned().unwrap_or_else(|| r.subject.clone())),
        }
    }
    let ct = Cipher::Aes(Aes::new(&cek)?).cbc_encrypt(&iv, content);
    let eci = asn1::seq(&[asn1::oid(oids::DATA), asn1::alg(oids::AES256_CBC, Some(asn1::octets(&iv))), asn1::implicit(0, false, &ct)]);
    // Version 2 when a key agreement recipient is present (RFC 5652, 6.1).
    let ed = asn1::seq(&[asn1::small_uint(if agree { 2 } else { 0 }), asn1::set_of(&infos), eci]);
    Ok(asn1::seq(&[asn1::oid(oids::ENVELOPED_DATA), asn1::explicit(0, &ed)]))
}

/// The kind of CMS structure.
pub fn content_type(p7: &[u8]) -> Option<String> {
    asn1::parse(p7).ok()?.child(0).ok()?.oid().ok()
}

/// How many key blocks addressed to the reader are opened in one message.
/// A sender uses one for each certificate of the recipient.
const MAX_KEY_TRIES: usize = 8;

/// Decrypt EnvelopedData with one of the given keys.
pub fn decrypt(p7: &[u8], keys: &[(Cert, PrivateKey)]) -> Result<Vec<u8>> {
    let ci = asn1::parse(p7)?;
    let auth = match ci.child(0)?.oid()?.as_str() {
        oids::ENVELOPED_DATA => false,
        oids::AUTH_ENVELOPED_DATA => true,
        _ => bail!("not an encrypted message"),
    };
    let ed = ci.child(1)?.child(0)?;
    // An optional [0] originatorInfo comes after the version.
    let rest: Vec<&Node> = ed.children.iter().skip(1).filter(|c| c.context() != Some(0)).collect();
    let (Some(infos), Some(eci)) = (rest.first(), rest.get(1)) else { bail!("malformed encrypted message") };
    let alg = eci.child(1)?;
    let data = eci.find_context(0).ok_or_else(|| anyhow!("the encrypted content is missing"))?.bytes();
    // AuthEnvelopedData (RFC 5083): AES-GCM, authenticated attributes as
    // additional data, and the tag in `mac`.
    let gcm = if auth {
        let params = alg.child(1)?;
        let nonce = params.child(0)?.bytes();
        let icv = params.child(1).and_then(|n| n.small_int()).unwrap_or(12);
        let aad = ed.find_context(1).map(|a| {
            let mut b = a.raw.to_vec();
            b[0] = asn1::SET;
            b
        });
        let mac = ed.children.iter().skip(3).find(|c| c.tag == asn1::OCTET_STRING).map(|n| n.bytes()).ok_or_else(|| anyhow!("the message's tag is missing"))?;
        if icv != 16 || mac.len() != 16 || nonce.len() != 12 {
            bail!("This message uses an AES-GCM variant that isn't supported (tag of {icv} bytes).");
        }
        Some((nonce, aad.unwrap_or_default(), mac))
    } else {
        None
    };
    let iv = if auth { Vec::new() } else { alg.child(1).map(|n| n.bytes()).unwrap_or_default() };
    let (key_len, kind) = match alg.child(0)?.oid()?.as_str() {
        oids::AES256_CBC if !auth => (32, 0),
        oids::AES192_CBC if !auth => (24, 0),
        oids::AES128_CBC if !auth => (16, 0),
        oids::DES_EDE3_CBC if !auth => (24, 1),
        oids::AES256_GCM if auth => (32, 2),
        oids::AES128_GCM if auth => (16, 2),
        _ => bail!("This message uses a cipher that isn't supported."),
    };
    let mut addressed = false;
    // Content keys to try: from key transport (RSA) and key agreement (EC).
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    // Each try is private key work, and the sender decides how many key
    // blocks carry the reader's certificate.
    let mut tries = 0;
    'infos: for ri in &infos.children {
        if ri.tag == asn1::SEQUENCE {
            let rid = ri.child(1)?;
            for (c, k) in keys {
                let PrivateKey::Rsa(k) = k else { continue };
                if matches_sid(c, rid) {
                    addressed = true;
                    if tries == MAX_KEY_TRIES {
                        break 'infos;
                    }
                    tries += 1;
                    candidates.push(k.decrypt_key(&ri.child(3)?.bytes(), key_len));
                }
            }
        } else if ri.context() == Some(1) {
            for (c, k) in keys {
                let PrivateKey::Ec(k) = k else { continue };
                if tries == MAX_KEY_TRIES {
                    break 'infos;
                }
                let mut hit = false;
                let cek = agreed_key(ri, c, k, &mut hit)?;
                if hit {
                    addressed = true;
                    tries += 1;
                }
                candidates.extend(cek);
            }
        }
    }
    for cek in candidates.into_iter().filter(|k| k.len() == key_len) {
        if let Some((nonce, aad, mac)) = &gcm {
            if let Some(plain) = gcm_open(&cek, nonce, aad, &data, mac) {
                return Ok(plain);
            }
            continue;
        }
        let cipher = if kind == 0 { Cipher::Aes(Aes::new(&cek)?) } else { Cipher::TripleDes(Box::new(TripleDes::new(&cek)?)) };
        if let Ok(plain) = cipher.cbc_decrypt(&iv, &data) {
            return Ok(plain);
        }
    }
    if addressed {
        bail!("The message could not be decrypted.");
    }
    bail!("The message wasn't encrypted for any of your certificates.")
}

/// The content key from a KeyAgreeRecipientInfo addressed to `c` (RFC
/// 5753: the originator's ephemeral key, ECDH, the X9.63 KDF and AES key
/// wrap). `None` when it isn't for this certificate or can't be opened.
fn agreed_key(kari: &Node, c: &Cert, k: &super::key::EcKey, addressed: &mut bool) -> Result<Option<Vec<u8>>> {
    let mut fields = kari.children.iter().skip(1);
    let Some(orig) = fields.next().filter(|n| n.context() == Some(0)) else { return Ok(None) };
    let mut next = fields.next();
    let ukm = match next {
        Some(n) if n.context() == Some(1) => {
            let u = n.child(0)?.bytes();
            next = fields.next();
            Some(u)
        }
        _ => None,
    };
    let (Some(kea), Some(keys)) = (next, fields.next()) else { return Ok(None) };
    // Only an ephemeral originator key ([1] OriginatorPublicKey).
    let Some(okey) = orig.child(0).ok().filter(|o| o.context() == Some(1)) else { return Ok(None) };
    let point = okey.child(1)?.bit_string()?;
    let Some(hash) = kdf_hash(&kea.child(0)?.oid()?) else { return Ok(None) };
    let wrap_oid = kea.child(1)?.child(0)?.oid()?;
    let kek_len = match wrap_oid.as_str() {
        oids::AES128_WRAP => 16,
        oids::AES192_WRAP => 24,
        oids::AES256_WRAP => 32,
        _ => return Ok(None),
    };
    for rek in &keys.children {
        let rid = rek.child(0)?;
        // [0] RecipientKeyIdentifier holds the key id inside.
        let hit = if rid.context() == Some(0) { rid.child(0).is_ok_and(|id| c.key_id.as_deref() == Some(id.content)) } else { matches_sid(c, rid) };
        if !hit {
            continue;
        }
        *addressed = true;
        let Ok(z) = k.agree(&point) else { return Ok(None) };
        let info = shared_info(&wrap_oid, ukm.as_deref(), kek_len as u32 * 8);
        let kek = super::ec::kdf_x963(hash, &z, &info, kek_len);
        return Ok(super::ec::aes_unwrap(&kek, &rek.child(1)?.bytes()).ok());
    }
    Ok(None)
}

/// AES-GCM with a 16-byte tag; `None` when the key or data don't fit.
fn gcm_open(key: &[u8], nonce: &[u8], aad: &[u8], data: &[u8], tag: &[u8]) -> Option<Vec<u8>> {
    use ring::aead::{AES_128_GCM, AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
    let alg = if key.len() == 32 { &AES_256_GCM } else { &AES_128_GCM };
    let key = LessSafeKey::new(UnboundKey::new(alg, key).ok()?);
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let mut buf = data.to_vec();
    buf.extend_from_slice(tag);
    key.open_in_place(nonce, Aad::from(aad), &mut buf).ok().map(|p| p.to_vec())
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

    /// A signature with some of the signer's fields replaced: `(index, new)`.
    fn with_fields(p7: &[u8], change: &[(usize, Vec<u8>)]) -> Vec<u8> {
        let ci = asn1::parse(p7).unwrap();
        let sd = ci.child(1).unwrap().child(0).unwrap();
        let info = sd.child(4).unwrap().child(0).unwrap();
        let fields: Vec<Vec<u8>> = info.children.iter().enumerate().map(|(i, c)| change.iter().find(|(at, _)| *at == i).map_or_else(|| c.raw.to_vec(), |(_, new)| new.clone())).collect();
        let mut all: Vec<u8> = sd.children[..4].iter().flat_map(|c| c.raw.to_vec()).collect();
        all.extend(asn1::set_of(&[asn1::seq(&fields)]));
        asn1::seq(&[asn1::oid(oids::SIGNED_DATA), asn1::explicit(0, &asn1::tlv(asn1::SEQUENCE, &all))])
    }

    #[test]
    fn a_signer_named_by_the_key_identifier() {
        // Some programs name the certificate by its key (RFC 5652, 5.3).
        let (c, k) = me();
        let p7 = sign(b"Hallo", &c, &[], &k, 1_800_000_000).unwrap();
        let by_key = with_fields(&p7, &[(1, asn1::implicit(0, false, c.key_id.as_deref().unwrap()))]);
        let v = verify(&by_key, Some(b"Hallo")).unwrap();
        assert!(v.valid && v.signing_time == Some(1_800_000_000), "{:?}", v.problem);
        assert!(!verify(&by_key, Some(b"Hallo!")).unwrap().valid);
        let nobody = with_fields(&p7, &[(1, asn1::implicit(0, false, b"another key"))]);
        assert!(verify(&nobody, Some(b"Hallo")).unwrap().signer.is_none());
    }

    #[test]
    fn hashes_that_can_be_forged_do_not_count() {
        let (c, k) = me();
        let key = super::super::rsa::PrivateKey::from_der(&testdata::key_der()).unwrap();
        let p7 = sign(b"Hallo", &c, &[], &k, 1_800_000_000).unwrap();
        for (oid, algorithm) in [(oids::SHA1, &ring::digest::SHA1_FOR_LEGACY_USE_ONLY), (oids::SHA256, &ring::digest::SHA256)] {
            // The same signature as an older program makes it.
            let hash = |d: &[u8]| ring::digest::digest(algorithm, d).as_ref().to_vec();
            let attr = |oid: &str, value: Vec<u8>| asn1::seq(&[asn1::oid(oid), asn1::set_of(&[value])]);
            let attrs = asn1::set_of(&[attr(oids::CONTENT_TYPE, asn1::oid(oids::DATA)), attr(oids::MESSAGE_DIGEST, asn1::octets(&hash(b"Hallo")))]);
            let value = key.sign(&super::super::rsa::digest_info(oid, &hash(&attrs))).unwrap();
            let mut signed = attrs;
            signed[0] = 0xa0;
            let p7 = with_fields(&p7, &[(2, asn1::alg(oid, None)), (3, signed), (4, asn1::alg(oids::RSA, None)), (5, asn1::octets(&value))]);
            let v = verify(&p7, Some(b"Hallo")).unwrap();
            assert_eq!(v.valid, oid == oids::SHA256, "{:?}", v.problem);
            assert_eq!(v.problem.is_some_and(|p| p.contains("outdated")), oid == oids::SHA1);
        }
    }

    #[test]
    fn attributes_do_not_pass_as_content() {
        // The attributes of a signature, handed out as the content of a
        // second one without any: the key did sign those bytes.
        let (c, k) = me();
        let real = sign(b"Hallo", &c, &[], &k, 1_800_000_000).unwrap();
        let ci = asn1::parse(&real).unwrap();
        let sd = ci.child(1).unwrap().child(0).unwrap();
        let info = sd.child(4).unwrap().child(0).unwrap();
        let part = |i: usize| info.child(i).unwrap().raw.to_vec();
        let mut content = part(3);
        content[0] = asn1::SET;
        let bare = asn1::seq(&[part(0), part(1), part(2), part(4), part(5)]);
        let all = [sd.child(0).unwrap().raw, sd.child(1).unwrap().raw, sd.child(2).unwrap().raw, sd.child(3).unwrap().raw, &asn1::set_of(&[bare])].concat();
        let forged = asn1::seq(&[asn1::oid(oids::SIGNED_DATA), asn1::explicit(0, &asn1::tlv(asn1::SEQUENCE, &all))]);
        let v = verify(&forged, Some(&content)).unwrap();
        assert!(!v.valid && v.problem.is_some());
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

    /// An encrypted message with `junk` key blocks addressed to `c` that
    /// open nothing, then the real one.
    fn crowded(c: &Cert, junk: usize) -> Vec<u8> {
        let real = encrypt(b"secret entity", std::slice::from_ref(c)).unwrap();
        let ci = asn1::parse(&real).unwrap();
        let ed = ci.child(1).unwrap().child(0).unwrap();
        let bad = asn1::seq(&[asn1::small_uint(0), c.issuer_and_serial(), asn1::alg(oids::RSA, Some(asn1::null())), asn1::octets(&[7u8; 256])]);
        let mut infos = vec![bad; junk];
        infos.push(ed.child(1).unwrap().child(0).unwrap().raw.to_vec());
        // Not `set_of`: that would sort the real one to the front.
        let set = asn1::tlv(asn1::SET, &infos.concat());
        let ed = asn1::seq(&[asn1::small_uint(0), set, ed.child(2).unwrap().raw.to_vec()]);
        asn1::seq(&[asn1::oid(oids::ENVELOPED_DATA), asn1::explicit(0, &ed)])
    }

    #[test]
    fn only_a_few_key_blocks_are_opened() {
        let (c, k) = me();
        // A sender with a spare certificate of the recipient is fine. (A wrong
        // key comes out with a valid padding once in 256 times, so one of a few
        // messages has to open, not each.)
        assert!((0..5).any(|_| decrypt(&crowded(&c, 2), &[me()]).is_ok_and(|e| e == b"secret entity")));
        // Hundreds of blocks for one certificate are a way to keep the
        // server busy with private key work, nothing else: the real one
        // behind them isn't reached.
        assert_ne!(decrypt(&crowded(&c, 400), &[(c, k)]).ok().as_deref(), Some(&b"secret entity"[..]));
    }

    #[test]
    fn gcm_messages_are_checked() {
        use base64::Engine;
        let body = testdata::ENC_GCM.split("\n\n").nth(1).unwrap().replace('\n', "");
        let p7 = base64::engine::general_purpose::STANDARD.decode(body).unwrap();
        assert_eq!(content_type(&p7).as_deref(), Some(oids::AUTH_ENVELOPED_DATA));
        assert!(!decrypt(&p7, &[me()]).unwrap().is_empty());
        // Any changed byte near the end (ciphertext or tag) fails the check.
        let mut bad = p7.clone();
        let n = bad.len() - 5;
        bad[n] ^= 1;
        assert!(decrypt(&bad, &[me()]).is_err());
    }
}
