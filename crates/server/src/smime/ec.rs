//! Elliptic-curve Diffie-Hellman on NIST P-256 and P-384, for S/MIME
//! messages encrypted to EC certificates (`ring` only offers ephemeral
//! keys, but reading such a message needs the stored static key).
//!
//! Field arithmetic is Montgomery multiplication on 64-bit limbs; points use
//! Jacobian coordinates. Scalar multiplication is a Montgomery ladder over a
//! fixed number of bits with branch-free swaps, and the scalar is first
//! padded with the group order so its length doesn't depend on its value.
//! Peer points are checked to lie on the curve before use.

use anyhow::{Result, bail};

use super::oids;
use super::rsa::{from_be, select, sub, to_be};

type Limbs = Vec<u64>;

/// Arithmetic modulo an odd prime.
struct Field {
    p: Limbs,
    n0inv: u64,
    r2: Limbs,
    k: usize,
}

impl Field {
    fn new(p: &[u8]) -> Self {
        let k = p.len().div_ceil(8);
        let p = from_be(p, k);
        let mut x: u64 = 1;
        for _ in 0..7 {
            x = x.wrapping_mul(2u64.wrapping_sub(p[0].wrapping_mul(x)));
        }
        let n0inv = x.wrapping_neg();
        let mut f = Self { p, n0inv, r2: Vec::new(), k };
        let mut r = vec![0u64; k];
        r[0] = 1;
        for _ in 0..(2 * 64 * k) {
            r = f.add(&r, &r);
        }
        f.r2 = r;
        f
    }

    fn add(&self, a: &[u64], b: &[u64]) -> Limbs {
        let mut out = vec![0u64; self.k];
        let mut carry = 0u64;
        for i in 0..self.k {
            let (s1, c1) = a[i].overflowing_add(b[i]);
            let (s2, c2) = s1.overflowing_add(carry);
            out[i] = s2;
            carry = (c1 | c2) as u64;
        }
        let mut d = vec![0u64; self.k];
        let borrow = sub(&out, &self.p, &mut d);
        select(&mut out, &d, carry | (borrow ^ 1));
        out
    }

    fn sub(&self, a: &[u64], b: &[u64]) -> Limbs {
        let mut out = vec![0u64; self.k];
        let borrow = sub(a, b, &mut out);
        let mut fixed = out.clone();
        let mut carry = 0u64;
        for (f, p) in fixed.iter_mut().zip(&self.p) {
            let (s1, c1) = f.overflowing_add(*p);
            let (s2, c2) = s1.overflowing_add(carry);
            *f = s2;
            carry = (c1 | c2) as u64;
        }
        select(&mut out, &fixed, borrow);
        out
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
            let mut c: u128 = (t[0] as u128 + (m as u128) * (self.p[0] as u128)) >> 64;
            for j in 1..k {
                let v = t[j] as u128 + (m as u128) * (self.p[j] as u128) + c;
                t[j - 1] = v as u64;
                c = v >> 64;
            }
            let v = t[k] as u128 + c;
            t[k - 1] = v as u64;
            t[k] = t[k + 1] + (v >> 64) as u64;
        }
        let mut out = t[..k].to_vec();
        let mut d = vec![0u64; k];
        let borrow = sub(&out, &self.p, &mut d);
        select(&mut out, &d, (t[k] != 0) as u64 | (borrow ^ 1));
        out
    }

    fn to_mont(&self, a: &[u64]) -> Limbs {
        self.mul(a, &self.r2)
    }

    fn out_of_mont(&self, a: &[u64]) -> Limbs {
        let mut one = vec![0u64; self.k];
        one[0] = 1;
        self.mul(a, &one)
    }

    /// Inverse by Fermat (`a^(p-2)`); `a` in Montgomery form.
    fn inv(&self, a: &[u64]) -> Limbs {
        let mut e = self.p.clone();
        e[0] -= 2;
        let mut acc = self.to_mont(&{
            let mut one = vec![0u64; self.k];
            one[0] = 1;
            one
        });
        for i in (0..64 * self.k).rev() {
            acc = self.mul(&acc, &acc);
            let t = self.mul(&acc, a);
            select(&mut acc, &t, (e[i / 64] >> (i % 64)) & 1);
        }
        acc
    }

    fn is_zero(&self, a: &[u64]) -> bool {
        a.iter().all(|x| *x == 0)
    }
}

pub struct Curve {
    f: Field,
    /// Coordinate size in bytes.
    pub len: usize,
    b: Limbs,
    order: Vec<u8>,
    pub oid: &'static str,
}

const P256: [&str; 4] = [
    "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
    "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
    "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
    "",
];
const P384: [&str; 4] = [
    "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
    "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
    "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
    "",
];

/// Jacobian point in Montgomery form; `z == 0` is the point at infinity.
#[derive(Clone)]
struct Point {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

impl Curve {
    pub fn by_oid(oid: &str) -> Result<Self> {
        let (c, len, oid) = match oid {
            oids::P256 => (P256, 32, oids::P256),
            oids::P384 => (P384, 48, oids::P384),
            _ => bail!("This elliptic curve isn't supported (only P-256 and P-384)."),
        };
        let h = |s: &str| hex::decode(s).expect("curve constant");
        let f = Field::new(&h(c[0]));
        let b = f.to_mont(&from_be(&h(c[1]), f.k));
        Ok(Self { f, len, b, order: h(c[2]), oid })
    }

    /// An uncompressed point (`04 || x || y`), checked to be on the curve.
    fn decode(&self, point: &[u8]) -> Result<Point> {
        if point.len() != 1 + 2 * self.len || point[0] != 4 {
            bail!("unsupported EC point");
        }
        let (xb, yb) = point[1..].split_at(self.len);
        let raw_x = from_be(xb, self.f.k);
        let raw_y = from_be(yb, self.f.k);
        let mut d = vec![0u64; self.f.k];
        if sub(&raw_x, &self.f.p, &mut d) == 0 || sub(&raw_y, &self.f.p, &mut d) == 0 {
            bail!("invalid EC point");
        }
        let (x, y) = (self.f.to_mont(&raw_x), self.f.to_mont(&raw_y));
        // y^2 = x^3 - 3x + b
        let f = &self.f;
        let x3 = f.mul(&f.mul(&x, &x), &x);
        let three_x = f.add(&f.add(&x, &x), &x);
        let rhs = f.add(&f.sub(&x3, &three_x), &self.b);
        if f.mul(&y, &y) != rhs {
            bail!("The EC point isn't on the curve.");
        }
        Ok(Point { x, y, z: f.to_mont(&{
            let mut one = vec![0u64; f.k];
            one[0] = 1;
            one
        }) })
    }

    fn double(&self, p: &Point) -> Point {
        let f = &self.f;
        let delta = f.mul(&p.z, &p.z);
        let gamma = f.mul(&p.y, &p.y);
        let beta = f.mul(&p.x, &gamma);
        let t = f.mul(&f.sub(&p.x, &delta), &f.add(&p.x, &delta));
        let alpha = f.add(&f.add(&t, &t), &t);
        let beta4 = f.add(&f.add(&beta, &beta), &f.add(&beta, &beta));
        let beta8 = f.add(&beta4, &beta4);
        let x3 = f.sub(&f.mul(&alpha, &alpha), &beta8);
        let yz = f.add(&p.y, &p.z);
        let z3 = f.sub(&f.sub(&f.mul(&yz, &yz), &gamma), &delta);
        let g2 = f.mul(&gamma, &gamma);
        let g4 = f.add(&g2, &g2);
        let g8 = f.add(&f.add(&g4, &g4), &f.add(&g4, &g4));
        let y3 = f.sub(&f.mul(&alpha, &f.sub(&beta4, &x3)), &g8);
        Point { x: x3, y: y3, z: z3 }
    }

    fn add(&self, p: &Point, q: &Point) -> Point {
        let f = &self.f;
        if f.is_zero(&p.z) {
            return q.clone();
        }
        if f.is_zero(&q.z) {
            return p.clone();
        }
        let z1z1 = f.mul(&p.z, &p.z);
        let z2z2 = f.mul(&q.z, &q.z);
        let u1 = f.mul(&p.x, &z2z2);
        let u2 = f.mul(&q.x, &z1z1);
        let s1 = f.mul(&f.mul(&p.y, &q.z), &z2z2);
        let s2 = f.mul(&f.mul(&q.y, &p.z), &z1z1);
        let h = f.sub(&u2, &u1);
        let r = f.sub(&s2, &s1);
        if f.is_zero(&h) {
            // Only reachable with negligible probability in the ladder.
            return if f.is_zero(&r) { self.double(p) } else { Point { x: p.x.clone(), y: p.y.clone(), z: vec![0; f.k] } };
        }
        let hh = f.mul(&h, &h);
        let hhh = f.mul(&h, &hh);
        let v = f.mul(&u1, &hh);
        let x3 = f.sub(&f.sub(&f.mul(&r, &r), &hhh), &f.add(&v, &v));
        let y3 = f.sub(&f.mul(&r, &f.sub(&v, &x3)), &f.mul(&s1, &hhh));
        let z3 = f.mul(&f.mul(&p.z, &q.z), &h);
        Point { x: x3, y: y3, z: z3 }
    }

    fn swap(&self, a: &mut Point, b: &mut Point, bit: u64) {
        for (x, y) in [(&mut a.x, &mut b.x), (&mut a.y, &mut b.y), (&mut a.z, &mut b.z)] {
            let ta = x.clone();
            select(x, y, bit);
            select(y, &ta, bit);
        }
    }

    /// `k * P` in affine coordinates.
    fn mul(&self, scalar: &[u8], p: &Point) -> Result<(Vec<u8>, Vec<u8>)> {
        // k + n (or k + 2n) has exactly bitlen(n) + 1 bits.
        let k = self.order.len().div_ceil(8) + 1;
        let n = from_be(&self.order, k);
        let add = |a: &[u64], b: &[u64]| -> Limbs {
            let mut out = vec![0u64; k];
            let mut carry = 0u64;
            for i in 0..k {
                let (s1, c1) = a[i].overflowing_add(b[i]);
                let (s2, c2) = s1.overflowing_add(carry);
                out[i] = s2;
                carry = (c1 | c2) as u64;
            }
            out
        };
        let bits = self.order.len() * 8;
        let mut s = add(&from_be(scalar, k), &n);
        let top = |v: &[u64]| (v[bits / 64] >> (bits % 64)) & 1;
        let s2 = add(&s, &n);
        let need = top(&s) ^ 1;
        select(&mut s, &s2, need);
        // The top bit is set: start from P and 2P.
        let mut r0 = p.clone();
        let mut r1 = self.double(p);
        for i in (0..bits).rev() {
            let bit = (s[i / 64] >> (i % 64)) & 1;
            self.swap(&mut r0, &mut r1, bit);
            r1 = self.add(&r0, &r1);
            r0 = self.double(&r0);
            self.swap(&mut r0, &mut r1, bit);
        }
        let f = &self.f;
        if f.is_zero(&r0.z) {
            bail!("invalid scalar");
        }
        let zi = f.inv(&r0.z);
        let zi2 = f.mul(&zi, &zi);
        let x = f.out_of_mont(&f.mul(&r0.x, &zi2));
        let y = f.out_of_mont(&f.mul(&r0.y, &f.mul(&zi2, &zi)));
        Ok((to_be(&x, self.len), to_be(&y, self.len)))
    }

    /// The public point for a private scalar (`04 || x || y`).
    pub fn public(&self, scalar: &[u8]) -> Result<Vec<u8>> {
        let (x, y) = self.mul(scalar, &self.generator())?;
        let mut out = vec![4u8];
        out.extend_from_slice(&x);
        out.extend_from_slice(&y);
        Ok(out)
    }

    fn generator(&self) -> Point {
        let (gx, gy) = match self.oid {
            oids::P256 => ("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296", "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"),
            _ => (
                "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
                "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
            ),
        };
        let mut pt = vec![4u8];
        pt.extend(hex::decode(gx).expect("gx"));
        pt.extend(hex::decode(gy).expect("gy"));
        self.decode(&pt).expect("generator on curve")
    }

    /// The ECDH shared secret of our private scalar and a peer's public
    /// point.
    pub fn ecdh(&self, scalar: &[u8], peer: &[u8]) -> Result<Vec<u8>> {
        if scalar.len() > self.len || scalar.iter().all(|b| *b == 0) {
            bail!("invalid EC private key");
        }
        let p = self.decode(peer)?;
        Ok(self.mul(scalar, &p)?.0)
    }
}

/// ANSI X9.63 key derivation (as RFC 5753 uses it): `len` bytes from
/// `Hash(Z || counter || shared_info)`.
pub fn kdf_x963(hash: &'static ring::digest::Algorithm, z: &[u8], shared_info: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut counter: u32 = 1;
    while out.len() < len {
        let mut ctx = ring::digest::Context::new(hash);
        ctx.update(z);
        ctx.update(&counter.to_be_bytes());
        ctx.update(shared_info);
        out.extend_from_slice(ctx.finish().as_ref());
        counter += 1;
    }
    out.truncate(len);
    out
}

/// AES key wrap (RFC 3394).
pub fn aes_wrap(kek: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    if !key.len().is_multiple_of(8) || key.len() < 16 {
        bail!("bad key to wrap");
    }
    let aes = super::aes::Aes::new(kek)?;
    let n = key.len() / 8;
    let mut a = [0xa6u8; 8];
    let mut r: Vec<[u8; 8]> = key.chunks(8).map(|c| c.try_into().expect("8 bytes")).collect();
    for j in 0..6 {
        for (i, ri) in r.iter_mut().enumerate() {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(ri);
            aes.encrypt_block(&mut b);
            let t = (n * j + i + 1) as u64;
            a.copy_from_slice(&b[..8]);
            for (x, y) in a.iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            ri.copy_from_slice(&b[8..]);
        }
    }
    let mut out = a.to_vec();
    for ri in r {
        out.extend_from_slice(&ri);
    }
    Ok(out)
}

/// AES key unwrap (RFC 3394); fails when the integrity check doesn't hold.
pub fn aes_unwrap(kek: &[u8], wrapped: &[u8]) -> Result<Vec<u8>> {
    if !wrapped.len().is_multiple_of(8) || wrapped.len() < 24 {
        bail!("bad wrapped key");
    }
    let aes = super::aes::Aes::new(kek)?;
    let n = wrapped.len() / 8 - 1;
    let mut a: [u8; 8] = wrapped[..8].try_into()?;
    let mut r: Vec<[u8; 8]> = wrapped[8..].chunks(8).map(|c| c.try_into().expect("8 bytes")).collect();
    for j in (0..6).rev() {
        for i in (0..n).rev() {
            let t = (n * j + i + 1) as u64;
            for (x, y) in a.iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(&r[i]);
            aes.decrypt_block(&mut b);
            a.copy_from_slice(&b[..8]);
            r[i].copy_from_slice(&b[8..]);
        }
    }
    if !super::ct_eq(&a, &[0xa6; 8]) {
        bail!("The key couldn't be unwrapped.");
    }
    Ok(r.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_wrap_matches_rfc3394() {
        // RFC 3394, 4.1 and 4.6.
        let kek = hex::decode("000102030405060708090A0B0C0D0E0F").unwrap();
        let key = hex::decode("00112233445566778899AABBCCDDEEFF").unwrap();
        let w = aes_wrap(&kek, &key).unwrap();
        assert_eq!(hex::encode_upper(&w), "1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5");
        assert_eq!(aes_unwrap(&kek, &w).unwrap(), key);
        let kek = hex::decode("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F").unwrap();
        let key = hex::decode("00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F").unwrap();
        assert_eq!(hex::encode_upper(aes_wrap(&kek, &key).unwrap()), "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21");
        let mut bad = aes_wrap(&kek, &key).unwrap();
        bad[3] ^= 1;
        assert!(aes_unwrap(&kek, &bad).is_err());
    }

    #[test]
    fn ecdh_agrees_with_ring() {
        use ring::agreement::{ECDH_P256, ECDH_P384, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
        let rng = ring::rand::SystemRandom::new();
        for (oid, alg) in [(oids::P256, &ECDH_P256), (oids::P384, &ECDH_P384)] {
            let c = Curve::by_oid(oid).unwrap();
            for _ in 0..3 {
                let mut scalar = vec![0u8; c.len];
                rand::fill(&mut scalar[..]);
                scalar[0] &= 0x7f;
                let ours = c.public(&scalar).unwrap();
                let theirs = EphemeralPrivateKey::generate(alg, &rng).unwrap();
                let their_pub = theirs.compute_public_key().unwrap();
                let mine = c.ecdh(&scalar, their_pub.as_ref()).unwrap();
                let z = agree_ephemeral(theirs, &UnparsedPublicKey::new(alg, &ours), |z| z.to_vec()).unwrap();
                assert_eq!(mine, z);
            }
            // Points off the curve are refused.
            let mut bad = c.public(&[7]).unwrap();
            let last = bad.len() - 1;
            bad[last] ^= 1;
            assert!(c.ecdh(&[5], &bad).is_err());
        }
        // NIST: 1*G for P-256 is G itself.
        let c = Curve::by_oid(oids::P256).unwrap();
        assert_eq!(hex::encode(&c.public(&[1]).unwrap()[1..33]), "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");
    }
}
