//! Private keys for S/MIME: RSA, or EC on P-256 / P-384. RSA keys sign and
//! take part in key transport; EC keys sign with ECDSA (`ring`) and take
//! part in key agreement (ECDH, see `ec.rs`).

use anyhow::{Result, anyhow, bail};

use super::asn1;
use super::cert::{self, Cert};
use super::ec::Curve;
use super::{oids, rsa};

pub enum PrivateKey {
    Rsa(rsa::PrivateKey),
    Ec(EcKey),
}

pub struct EcKey {
    /// Named curve OID.
    pub curve: &'static str,
    scalar: Vec<u8>,
    /// Uncompressed public point.
    pub public: Vec<u8>,
}

impl EcKey {
    pub fn curve(&self) -> Result<Curve> {
        Curve::by_oid(self.curve)
    }

    /// The ECDH shared secret with a peer's public point.
    pub fn agree(&self, peer: &[u8]) -> Result<Vec<u8>> {
        self.curve()?.ecdh(&self.scalar, peer)
    }
}

impl PrivateKey {
    /// From PKCS#8 PrivateKeyInfo, PKCS#1 RSAPrivateKey or SEC 1
    /// ECPrivateKey (which then must name its curve).
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let s = asn1::parse(der)?;
        if s.children.len() >= 3 && s.child(1)?.tag == asn1::SEQUENCE {
            let alg = s.child(1)?;
            return match alg.child(0)?.oid()?.as_str() {
                oids::RSA => Ok(Self::Rsa(rsa::PrivateKey::from_der(der)?)),
                oids::EC_PUBLIC_KEY => {
                    let curve = alg.child(1)?.oid()?;
                    Self::from_sec1(&s.child(2)?.bytes(), Some(&curve))
                }
                _ => bail!("Only RSA and EC keys can be used for S/MIME."),
            };
        }
        // SEC 1: version 1, OCTET STRING d, [0] curve, [1] public key.
        if s.child(0).is_ok_and(|v| v.small_int().ok() == Some(1)) && s.child(1).is_ok_and(|d| d.tag == asn1::OCTET_STRING) {
            return Self::from_sec1(der, None);
        }
        Ok(Self::Rsa(rsa::PrivateKey::from_der(der)?))
    }

    fn from_sec1(der: &[u8], curve: Option<&str>) -> Result<Self> {
        let s = asn1::parse(der)?;
        let d = s.child(1)?.bytes();
        let named = s.find_context(0).and_then(|c| c.child(0).ok()).and_then(|o| o.oid().ok());
        let curve_oid = curve.map(str::to_string).or(named).ok_or_else(|| anyhow!("The EC key doesn't name its curve."))?;
        let c = Curve::by_oid(&curve_oid)?;
        if d.len() > c.len {
            bail!("bad EC private key");
        }
        let mut scalar = vec![0u8; c.len - d.len()];
        scalar.extend_from_slice(&d);
        let public = match s.find_context(1).and_then(|p| p.child(0).ok()).and_then(|b| b.bit_string().ok()) {
            Some(p) => p,
            None => c.public(&scalar)?,
        };
        Ok(Self::Ec(EcKey { curve: c.oid, scalar, public }))
    }

    /// Whether this key belongs to the certificate.
    pub fn matches(&self, c: &Cert) -> bool {
        match (self, &c.key) {
            (Self::Rsa(k), cert::Key::Rsa(p)) => k.public.n == p.n,
            (Self::Ec(k), cert::Key::Ec(curve, point)) => curve == k.curve && *point == k.public,
            _ => false,
        }
    }

    /// Sign DER-encoded signed attributes: the signature algorithm (as an
    /// AlgorithmIdentifier) and the signature.
    pub fn sign_attrs(&self, data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        match self {
            Self::Rsa(k) => {
                let hash = ring::digest::digest(&ring::digest::SHA256, data);
                Ok((asn1::alg(oids::RSA, Some(asn1::null())), k.sign(&rsa::digest_info_sha256(hash.as_ref()))?))
            }
            Self::Ec(k) => {
                use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair};
                let (alg, sig_oid) = if k.curve == oids::P384 { (&ECDSA_P384_SHA384_ASN1_SIGNING, oids::ECDSA_SHA384) } else { (&ECDSA_P256_SHA256_ASN1_SIGNING, oids::ECDSA_SHA256) };
                let rng = ring::rand::SystemRandom::new();
                let pair = EcdsaKeyPair::from_private_key_and_public_key(alg, &k.scalar, &k.public, &rng).map_err(|_| anyhow!("The EC key can't sign."))?;
                let sig = pair.sign(&rng, data).map_err(|_| anyhow!("signing failed"))?;
                Ok((asn1::alg(sig_oid, None), sig.as_ref().to_vec()))
            }
        }
    }

    /// The digest that goes with the signature (SHA-384 for P-384 keys).
    pub fn digest_oid(&self) -> &'static str {
        match self {
            Self::Ec(k) if k.curve == oids::P384 => oids::SHA384,
            _ => oids::SHA256,
        }
    }
}

/// Whether S/MIME can sign and encrypt with a certificate's key.
pub fn usable(c: &Cert) -> bool {
    match &c.key {
        cert::Key::Rsa(_) => true,
        cert::Key::Ec(curve, _) => curve == oids::P256 || curve == oids::P384,
        cert::Key::Other(_) => false,
    }
}
