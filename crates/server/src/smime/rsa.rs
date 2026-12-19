//! RSA with PKCS#1 v1.5 padding: signing, verifying, and the key transport
//! used by S/MIME encryption. Arithmetic is Montgomery multiplication on
//! 64-bit limbs; exponentiation uses a fixed 4-bit window with a constant
//! table scan and a branch-free final subtraction, so the work done doesn't
//! depend on the secret exponent's bits.

use anyhow::{Result, bail};
use super::asn1;

type Limbs = Vec<u64>;

/// The largest modulus worked with (16,384 bits) and the longest public
/// exponent (64 bits). Both come from certificates in mail, and the work
/// grows with the square of the first and with the length of the second.
const MAX_MODULUS: usize = 2048;
const MAX_PUBLIC_EXPONENT: usize = 8;

pub(super) fn from_be(b: &[u8], k: usize) -> Limbs {
    let mut out = vec![0u64; k];
    for (i, byte) in b.iter().rev().enumerate() {
        if i / 8 < k {
            out[i / 8] |= (*byte as u64) << (8 * (i % 8));
        }
    }
    out
}

pub(super) fn to_be(a: &[u64], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for i in 0..len {
        let limb = i / 8;
        if limb < a.len() {
            out[len - 1 - i] = (a[limb] >> (8 * (i % 8))) as u8;
        }
    }
    out
}

/// `a - b` over k limbs; returns the borrow (1 when a < b).
pub(super) fn sub(a: &[u64], b: &[u64], out: &mut [u64]) -> u64 {
    let mut borrow = 0u64;
    for i in 0..out.len() {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        out[i] = d2;
        borrow = (b1 | b2) as u64;
    }
    borrow
}

/// `dst = if take { src } else { dst }` without a branch on `take`.
pub(super) fn select(dst: &mut [u64], src: &[u64], take: u64) {
    let mask = take.wrapping_neg();
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*d & !mask) | (*s & mask);
    }
}

/// Montgomery arithmetic modulo an odd `n`.
struct Mont {
    n: Limbs,
    n0inv: u64,
    r2: Limbs,
    k: usize,
}

impl Mont {
    fn new(n_be: &[u8]) -> Result<Self> {
        let n_be: Vec<u8> = n_be.iter().copied().skip_while(|b| *b == 0).collect();
        if n_be.len() < 64 || n_be.len() > MAX_MODULUS || n_be.last().is_none_or(|b| b & 1 == 0) {
            bail!("unsupported RSA modulus");
        }
        let k = n_be.len().div_ceil(8);
        let n = from_be(&n_be, k);
        // Inverse of n[0] mod 2^64 by Newton's iteration, then negated.
        let mut x: u64 = 1;
        for _ in 0..7 {
            x = x.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(x)));
        }
        let n0inv = x.wrapping_neg();
        // R^2 mod n by doubling 1 as often as R^2 has bits.
        let mut r = vec![0u64; k];
        r[0] = 1;
        let mut t = vec![0u64; k];
        for _ in 0..(2 * 64 * k) {
            let mut carry = 0u64;
            for limb in r.iter_mut() {
                let v = *limb;
                *limb = (v << 1) | carry;
                carry = v >> 63;
            }
            let borrow = sub(&r, &n, &mut t);
            // Take r - n when r overflowed or r >= n.
            select(&mut r, &t, carry | (borrow ^ 1));
        }
        Ok(Self { n, n0inv, r2: r, k })
    }

    fn mul(&self, a: &[u64], b: &[u64]) -> Limbs {
        let k = self.k;
        let mut t = vec![0u64; k + 2];
        for &bi in b.iter().take(k) {
            let mut c: u128 = 0;
            for j in 0..k {
                let v = t[j] as u128 + (a[j] as u128) * (bi as u128) + c;
                t[j] = v as u64;
                c = v >> 64;
            }
            let v = t[k] as u128 + c;
            t[k] = v as u64;
            t[k + 1] = (v >> 64) as u64;
            let m = t[0].wrapping_mul(self.n0inv);
            let mut c: u128 = (t[0] as u128 + (m as u128) * (self.n[0] as u128)) >> 64;
            for j in 1..k {
                let v = t[j] as u128 + (m as u128) * (self.n[j] as u128) + c;
                t[j - 1] = v as u64;
                c = v >> 64;
            }
            let v = t[k] as u128 + c;
            t[k - 1] = v as u64;
            t[k] = t[k + 1] + (v >> 64) as u64;
        }
        let mut out = t[..k].to_vec();
        let mut d = vec![0u64; k];
        let borrow = sub(&out, &self.n, &mut d);
        select(&mut out, &d, (t[k] != 0) as u64 | (borrow ^ 1));
        out
    }

    /// `base^exp mod n`; `base` must be below n.
    fn pow(&self, base: &[u64], exp: &[u8]) -> Limbs {
        let mut one = vec![0u64; self.k];
        one[0] = 1;
        let mut table = vec![self.mul(&one, &self.r2)];
        let b = self.mul(base, &self.r2);
        for i in 1..16 {
            let next = self.mul(&table[i - 1], &b);
            table.push(next);
        }
        let mut acc = table[0].clone();
        for byte in exp {
            for nibble in [byte >> 4, byte & 0x0f] {
                for _ in 0..4 {
                    acc = self.mul(&acc, &acc);
                }
                let mut pick = vec![0u64; self.k];
                for (i, entry) in table.iter().enumerate() {
                    select(&mut pick, entry, (i as u8 == nibble) as u64);
                }
                acc = self.mul(&acc, &pick);
            }
        }
        self.mul(&acc, &one)
    }

    /// Whether the big-endian value is below n.
    fn below(&self, v: &[u8]) -> bool {
        if v.iter().skip_while(|b| **b == 0).count() > self.k * 8 {
            return false;
        }
        let a = from_be(v, self.k);
        let mut d = vec![0u64; self.k];
        sub(&a, &self.n, &mut d) == 1
    }
}

/// An RSA public key.
#[derive(Debug, Clone)]
pub struct PublicKey {
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

impl PublicKey {
    /// From the content of a SubjectPublicKeyInfo's BIT STRING (RSAPublicKey).
    pub fn from_pkcs1(der: &[u8]) -> Result<Self> {
        let s = asn1::parse(der)?;
        Ok(Self { n: s.child(0)?.uint_bytes()?.to_vec(), e: s.child(1)?.uint_bytes()?.to_vec() })
    }

    pub fn size(&self) -> usize {
        self.n.iter().skip_while(|b| **b == 0).count()
    }

    fn raw(&self, v: &[u8]) -> Result<Vec<u8>> {
        if self.e.iter().skip_while(|b| **b == 0).count() > MAX_PUBLIC_EXPONENT {
            bail!("unsupported RSA exponent");
        }
        let m = Mont::new(&self.n)?;
        if !m.below(v) {
            bail!("value out of range");
        }
        Ok(to_be(&m.pow(&from_be(v, m.k), &self.e), self.size()))
    }

    /// PKCS#1 v1.5 encryption (key transport).
    pub fn encrypt(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let k = self.size();
        if msg.len() + 11 > k {
            bail!("message too long for the key");
        }
        let mut em = vec![0u8, 2];
        em.extend(nonzero_random(k - 3 - msg.len()));
        em.push(0);
        em.extend_from_slice(msg);
        self.raw(&em)
    }

    /// PKCS#1 v1.5 signature check over a DigestInfo.
    pub fn verify(&self, digest_info: &[u8], sig: &[u8]) -> bool {
        let k = self.size();
        if sig.len() != k || k < digest_info.len() + 11 {
            return false;
        }
        let Ok(em) = self.raw(sig) else { return false };
        let mut want = vec![0u8, 1];
        want.extend(std::iter::repeat_n(0xff, k - 3 - digest_info.len()));
        want.push(0);
        want.extend_from_slice(digest_info);
        super::ct_eq(&em, &want)
    }
}

/// An RSA private key.
pub struct PrivateKey {
    pub public: PublicKey,
    d: Vec<u8>,
}

impl PrivateKey {
    /// From PKCS#8 PrivateKeyInfo or a bare PKCS#1 RSAPrivateKey.
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let s = asn1::parse(der)?;
        // PKCS#8: version, AlgorithmIdentifier, OCTET STRING { RSAPrivateKey }.
        if s.children.len() >= 3 && s.child(1)?.tag == asn1::SEQUENCE {
            let alg = s.child(1)?.child(0)?.oid()?;
            if alg != super::oids::RSA {
                bail!("only RSA keys can be used for S/MIME here");
            }
            return Self::from_der(&s.child(2)?.bytes());
        }
        if s.children.len() < 4 {
            bail!("not an RSA private key");
        }
        let public = PublicKey { n: s.child(1)?.uint_bytes()?.to_vec(), e: s.child(2)?.uint_bytes()?.to_vec() };
        let d = s.child(3)?.uint_bytes()?.to_vec();
        if d.len() > public.n.len() + 8 {
            bail!("not an RSA private key");
        }
        Ok(Self { public, d })
    }

    fn raw(&self, v: &[u8]) -> Result<Vec<u8>> {
        let m = Mont::new(&self.public.n)?;
        if !m.below(v) {
            bail!("value out of range");
        }
        Ok(to_be(&m.pow(&from_be(v, m.k), &self.d), self.public.size()))
    }

    /// Sign a DigestInfo with PKCS#1 v1.5 padding.
    pub fn sign(&self, digest_info: &[u8]) -> Result<Vec<u8>> {
        let k = self.public.size();
        if k < digest_info.len() + 11 {
            bail!("key too short");
        }
        let mut em = vec![0u8, 1];
        em.extend(std::iter::repeat_n(0xff, k - 3 - digest_info.len()));
        em.push(0);
        em.extend_from_slice(digest_info);
        let sig = self.raw(&em)?;
        // Guard against faults: the signature must check out.
        if !self.public.verify(digest_info, &sig) {
            bail!("signing failed");
        }
        Ok(sig)
    }

    /// Decrypt a key-transport block that should hold `want` bytes. A bad
    /// block yields random bytes instead of an error, so a failure shows up
    /// only later and alike for every bad input.
    pub fn decrypt_key(&self, ct: &[u8], want: usize) -> Vec<u8> {
        let mut fallback = vec![0u8; want];
        rand::fill(&mut fallback[..]);
        let Ok(em) = self.raw(ct) else { return fallback };
        let k = em.len();
        // Find the separator without stopping early.
        let mut sep = 0usize;
        let mut found = 0u8;
        for (i, b) in em.iter().enumerate().skip(2) {
            let is_zero = (*b == 0) as u8 & (found ^ 1);
            sep |= i * is_zero as usize;
            found |= is_zero;
        }
        let ok = em[0] == 0 && em[1] == 2 && found == 1 && sep >= 10 && k - sep - 1 == want;
        if ok { em[sep + 1..].to_vec() } else { fallback }
    }
}

fn nonzero_random(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    rand::fill(&mut out[..]);
    for b in out.iter_mut() {
        while *b == 0 {
            let mut one = [0u8; 1];
            rand::fill(&mut one);
            *b = one[0];
        }
    }
    out
}

/// DigestInfo for a SHA-256 hash.
pub fn digest_info_sha256(hash: &[u8]) -> Vec<u8> {
    asn1::seq(&[asn1::alg(super::oids::SHA256, Some(asn1::null())), asn1::octets(hash)])
}

/// DigestInfo for a hash named by its OID.
pub fn digest_info(hash_oid: &str, hash: &[u8]) -> Vec<u8> {
    asn1::seq(&[asn1::alg(hash_oid, Some(asn1::null())), asn1::octets(hash)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn montgomery_matches_small_numbers() {
        // n = 2^521 - 1 is odd; check 3^5 and a square against plain arithmetic.
        let mut n = vec![0x01u8];
        n.extend(vec![0xff; 65]);
        let m = Mont::new(&n).unwrap();
        let r = to_be(&m.pow(&from_be(&[3], m.k), &[5]), 66);
        assert_eq!(r.iter().skip_while(|b| **b == 0).copied().collect::<Vec<_>>(), vec![243]);
        let r = to_be(&m.pow(&from_be(&[1, 0, 0], m.k), &[2]), 66);
        assert_eq!(r.iter().skip_while(|b| **b == 0).copied().collect::<Vec<_>>(), vec![1, 0, 0, 0, 0]);
    }

    #[test]
    fn oversized_keys_are_refused_at_once() {
        // A certificate in a mail can carry any numbers: a modulus of 64 KiB
        // or an exponent of 64 KiB would keep a thread busy for a long time.
        let di = digest_info_sha256(&[7u8; 32]);
        let started = std::time::Instant::now();
        let mut n = vec![0xffu8; 64 * 1024];
        n[0] = 0x80;
        assert!(!PublicKey { n: n.clone(), e: vec![1, 0, 1] }.verify(&di, &vec![1u8; n.len()]));
        let key = PrivateKey::from_der(&super::super::testdata::key_der()).unwrap();
        let sig = key.sign(&di).unwrap();
        assert!(!PublicKey { n: key.public.n.clone(), e: vec![0xff; 64 * 1024] }.verify(&di, &sig));
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
        // The usual sizes still work.
        assert!(key.public.verify(&di, &sig));
    }

    #[test]
    fn sign_verify_encrypt_decrypt() {
        let key = PrivateKey::from_der(&super::super::testdata::key_der()).unwrap();
        let di = digest_info_sha256(&[7u8; 32]);
        let sig = key.sign(&di).unwrap();
        assert!(key.public.verify(&di, &sig));
        assert!(!key.public.verify(&digest_info_sha256(&[8u8; 32]), &sig));
        let ct = key.public.encrypt(&[42u8; 32]).unwrap();
        assert_eq!(key.decrypt_key(&ct, 32), vec![42u8; 32]);
        assert_ne!(key.decrypt_key(&ct, 16), vec![42u8; 16]);
        let mut bad = ct.clone();
        bad[10] ^= 1;
        assert_ne!(key.decrypt_key(&bad, 32), vec![42u8; 32]);
    }
}
