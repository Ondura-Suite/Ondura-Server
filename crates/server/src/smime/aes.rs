//! AES (FIPS 197) and 3DES block ciphers in CBC mode with PKCS#7 padding,
//! for CMS content encryption and PKCS#12 key bags. `ring` only offers AEAD
//! modes, while S/MIME mail is encrypted with CBC.

use anyhow::{Result, bail};

// ------------------------------------------------------------------- AES

const SBOX: [u8; 256] = {
    // Built at compile time from the multiplicative inverse in GF(2^8) and
    // the affine map, so the table can't contain a typo.
    let mut s = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let inv = if i == 0 { 0 } else { gf_inv(i as u8) };
        let mut x = inv;
        let mut r = inv;
        let mut k = 0;
        while k < 4 {
            x = x.rotate_left(1);
            r ^= x;
            k += 1;
        }
        s[i] = r ^ 0x63;
        i += 1;
    }
    s
};

const INV_SBOX: [u8; 256] = {
    let mut inv = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        inv[SBOX[i] as usize] = i as u8;
        i += 1;
    }
    inv
};

const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

const fn gf_inv(a: u8) -> u8 {
    // a^254 = a^-1 in GF(2^8).
    let mut r = 1u8;
    let mut base = a;
    let mut e = 254u32;
    while e > 0 {
        if e & 1 != 0 {
            r = gf_mul(r, base);
        }
        base = gf_mul(base, base);
        e >>= 1;
    }
    r
}

/// An expanded AES key (128, 192 or 256 bits).
pub struct Aes {
    rounds: usize,
    keys: Vec<[u8; 16]>,
}

impl Aes {
    pub fn new(key: &[u8]) -> Result<Self> {
        let nk = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => bail!("bad AES key length"),
        };
        let rounds = nk + 6;
        let total = 4 * (rounds + 1);
        let mut w: Vec<[u8; 4]> = key.chunks(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
        let mut rcon = 1u8;
        for i in nk..total {
            let mut t = w[i - 1];
            if i % nk == 0 {
                t = [SBOX[t[1] as usize] ^ rcon, SBOX[t[2] as usize], SBOX[t[3] as usize], SBOX[t[0] as usize]];
                rcon = gf_mul(rcon, 2);
            } else if nk > 6 && i % nk == 4 {
                t = [SBOX[t[0] as usize], SBOX[t[1] as usize], SBOX[t[2] as usize], SBOX[t[3] as usize]];
            }
            let p = w[i - nk];
            w.push([p[0] ^ t[0], p[1] ^ t[1], p[2] ^ t[2], p[3] ^ t[3]]);
        }
        let keys = w.chunks(4).map(|c| {
            let mut k = [0u8; 16];
            for (j, word) in c.iter().enumerate() {
                k[4 * j..4 * j + 4].copy_from_slice(word);
            }
            k
        });
        Ok(Self { rounds, keys: keys.collect() })
    }

    pub fn encrypt_block(&self, b: &mut [u8; 16]) {
        xor16(b, &self.keys[0]);
        for r in 1..=self.rounds {
            for x in b.iter_mut() {
                *x = SBOX[*x as usize];
            }
            shift_rows(b);
            if r != self.rounds {
                mix_columns(b);
            }
            xor16(b, &self.keys[r]);
        }
    }

    pub fn decrypt_block(&self, b: &mut [u8; 16]) {
        xor16(b, &self.keys[self.rounds]);
        for r in (0..self.rounds).rev() {
            inv_shift_rows(b);
            for x in b.iter_mut() {
                *x = INV_SBOX[*x as usize];
            }
            xor16(b, &self.keys[r]);
            if r != 0 {
                inv_mix_columns(b);
            }
        }
    }
}

fn xor16(b: &mut [u8; 16], k: &[u8; 16]) {
    for i in 0..16 {
        b[i] ^= k[i];
    }
}

fn shift_rows(s: &mut [u8; 16]) {
    let t = *s;
    for c in 0..4 {
        for r in 0..4 {
            s[4 * c + r] = t[4 * ((c + r) % 4) + r];
        }
    }
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    let t = *s;
    for c in 0..4 {
        for r in 0..4 {
            s[4 * ((c + r) % 4) + r] = t[4 * c + r];
        }
    }
}

fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let a = [s[4 * c], s[4 * c + 1], s[4 * c + 2], s[4 * c + 3]];
        s[4 * c] = gf_mul(a[0], 2) ^ gf_mul(a[1], 3) ^ a[2] ^ a[3];
        s[4 * c + 1] = a[0] ^ gf_mul(a[1], 2) ^ gf_mul(a[2], 3) ^ a[3];
        s[4 * c + 2] = a[0] ^ a[1] ^ gf_mul(a[2], 2) ^ gf_mul(a[3], 3);
        s[4 * c + 3] = gf_mul(a[0], 3) ^ a[1] ^ a[2] ^ gf_mul(a[3], 2);
    }
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let a = [s[4 * c], s[4 * c + 1], s[4 * c + 2], s[4 * c + 3]];
        s[4 * c] = gf_mul(a[0], 14) ^ gf_mul(a[1], 11) ^ gf_mul(a[2], 13) ^ gf_mul(a[3], 9);
        s[4 * c + 1] = gf_mul(a[0], 9) ^ gf_mul(a[1], 14) ^ gf_mul(a[2], 11) ^ gf_mul(a[3], 13);
        s[4 * c + 2] = gf_mul(a[0], 13) ^ gf_mul(a[1], 9) ^ gf_mul(a[2], 14) ^ gf_mul(a[3], 11);
        s[4 * c + 3] = gf_mul(a[0], 11) ^ gf_mul(a[1], 13) ^ gf_mul(a[2], 9) ^ gf_mul(a[3], 14);
    }
}

// ------------------------------------------------------------------- DES

const IP: [u8; 64] = [
    58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6, 64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61, 53, 45, 37, 29, 21, 13, 5,
    63, 55, 47, 39, 31, 23, 15, 7,
];
const FP: [u8; 64] = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30, 37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27, 34, 2, 42, 10, 50, 18, 58,
    26, 33, 1, 41, 9, 49, 17, 57, 25,
];
const E: [u8; 48] = [32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17, 18, 19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1];
const P: [u8; 32] = [16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9, 19, 13, 30, 6, 22, 11, 4, 25];
const PC1: [u8; 56] = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60, 52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 28, 20, 12, 4,
];
const PC2: [u8; 48] = [14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41, 52, 31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32];
const SHIFTS: [u8; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
const S: [[u8; 64]; 8] = [
    [14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12, 11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2, 4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13],
    [15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1, 10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1, 3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9],
    [10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5, 14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13, 0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12],
    [7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2, 12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6, 10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14],
    [2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15, 10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7, 1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3],
    [12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13, 14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12, 9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13],
    [4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5, 12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8, 1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12],
    [13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6, 11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7, 4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11],
];

/// Pick bits of `v` (numbered from 1 at the most significant of `width`).
fn permute(v: u64, table: &[u8], width: u32) -> u64 {
    table.iter().fold(0u64, |acc, &p| (acc << 1) | ((v >> (width - p as u32)) & 1))
}

struct Des {
    subkeys: [u64; 16],
}

impl Des {
    fn new(key: &[u8]) -> Self {
        let k = u64::from_be_bytes(key[..8].try_into().unwrap_or([0; 8]));
        let cd = permute(k, &PC1, 64);
        let (mut c, mut d) = ((cd >> 28) as u32 & 0x0fff_ffff, cd as u32 & 0x0fff_ffff);
        let mut subkeys = [0u64; 16];
        for (i, s) in SHIFTS.iter().enumerate() {
            c = ((c << s) | (c >> (28 - s))) & 0x0fff_ffff;
            d = ((d << s) | (d >> (28 - s))) & 0x0fff_ffff;
            subkeys[i] = permute(((c as u64) << 28) | d as u64, &PC2, 56);
        }
        Self { subkeys }
    }

    fn crypt(&self, block: u64, decrypt: bool) -> u64 {
        let v = permute(block, &IP, 64);
        let (mut l, mut r) = ((v >> 32) as u32, v as u32);
        for i in 0..16 {
            let k = self.subkeys[if decrypt { 15 - i } else { i }];
            let x = permute(r as u64, &E, 32) ^ k;
            let mut out = 0u32;
            for (j, sbox) in S.iter().enumerate() {
                let six = ((x >> (42 - 6 * j)) & 0x3f) as usize;
                let row = ((six & 0x20) >> 4) | (six & 1);
                let col = (six >> 1) & 0xf;
                out = (out << 4) | sbox[row * 16 + col] as u32;
            }
            let f = permute(out as u64, &P, 32) as u32;
            (l, r) = (r, l ^ f);
        }
        permute(((r as u64) << 32) | l as u64, &FP, 64)
    }
}

/// Triple DES (EDE) with a 24-byte key.
pub struct TripleDes {
    k: [Des; 3],
}

impl TripleDes {
    pub fn new(key: &[u8]) -> Result<Self> {
        if key.len() != 24 {
            bail!("bad 3DES key length");
        }
        Ok(Self { k: [Des::new(&key[..8]), Des::new(&key[8..16]), Des::new(&key[16..])] })
    }

    fn encrypt_block(&self, b: &mut [u8; 8]) {
        let v = u64::from_be_bytes(*b);
        let v = self.k[2].crypt(self.k[1].crypt(self.k[0].crypt(v, false), true), false);
        *b = v.to_be_bytes();
    }

    fn decrypt_block(&self, b: &mut [u8; 8]) {
        let v = u64::from_be_bytes(*b);
        let v = self.k[0].crypt(self.k[1].crypt(self.k[2].crypt(v, true), false), true);
        *b = v.to_be_bytes();
    }
}

// ------------------------------------------------------------------- CBC

/// A content cipher used in CMS and PKCS#12.
pub enum Cipher {
    Aes(Aes),
    TripleDes(Box<TripleDes>),
}

impl Cipher {
    fn block(&self) -> usize {
        match self {
            Cipher::Aes(_) => 16,
            Cipher::TripleDes(_) => 8,
        }
    }

    fn enc(&self, b: &mut [u8]) {
        match self {
            Cipher::Aes(a) => {
                let mut x: [u8; 16] = b.try_into().unwrap_or([0; 16]);
                a.encrypt_block(&mut x);
                b.copy_from_slice(&x);
            }
            Cipher::TripleDes(d) => {
                let mut x: [u8; 8] = b.try_into().unwrap_or([0; 8]);
                d.encrypt_block(&mut x);
                b.copy_from_slice(&x);
            }
        }
    }

    fn dec(&self, b: &mut [u8]) {
        match self {
            Cipher::Aes(a) => {
                let mut x: [u8; 16] = b.try_into().unwrap_or([0; 16]);
                a.decrypt_block(&mut x);
                b.copy_from_slice(&x);
            }
            Cipher::TripleDes(d) => {
                let mut x: [u8; 8] = b.try_into().unwrap_or([0; 8]);
                d.decrypt_block(&mut x);
                b.copy_from_slice(&x);
            }
        }
    }

    /// CBC encryption with PKCS#7 padding.
    pub fn cbc_encrypt(&self, iv: &[u8], data: &[u8]) -> Vec<u8> {
        let bs = self.block();
        let pad = bs - data.len() % bs;
        let mut out = data.to_vec();
        out.extend(std::iter::repeat_n(pad as u8, pad));
        let mut prev = iv[..bs].to_vec();
        for chunk in out.chunks_mut(bs) {
            for (c, p) in chunk.iter_mut().zip(&prev) {
                *c ^= p;
            }
            self.enc(chunk);
            prev.copy_from_slice(chunk);
        }
        out
    }

    /// CBC decryption; fails when the padding is wrong (usually a wrong key).
    pub fn cbc_decrypt(&self, iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        let bs = self.block();
        if iv.len() < bs || data.is_empty() || !data.len().is_multiple_of(bs) {
            bail!("bad encrypted data");
        }
        let mut out = data.to_vec();
        let mut prev = iv[..bs].to_vec();
        for chunk in out.chunks_mut(bs) {
            let cur = chunk.to_vec();
            self.dec(chunk);
            for (c, p) in chunk.iter_mut().zip(&prev) {
                *c ^= p;
            }
            prev = cur;
        }
        let pad = *out.last().unwrap_or(&0) as usize;
        if pad == 0 || pad > bs || out[out.len() - pad..].iter().any(|b| *b as usize != pad) {
            bail!("could not decrypt (wrong key or password)");
        }
        out.truncate(out.len() - pad);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> Vec<u8> {
        hex::decode(s.replace(' ', "")).unwrap()
    }

    #[test]
    fn aes_fips197_vectors() {
        let pt: [u8; 16] = h("00112233445566778899aabbccddeeff").try_into().unwrap();
        for (key, ct) in [
            ("000102030405060708090a0b0c0d0e0f", "69c4e0d86a7b0430d8cdb78070b4c55a"),
            ("000102030405060708090a0b0c0d0e0f1011121314151617", "dda97ca4864cdfe06eaf70a0ec0d7191"),
            ("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f", "8ea2b7ca516745bfeafc49904b496089"),
        ] {
            let a = Aes::new(&h(key)).unwrap();
            let mut b = pt;
            a.encrypt_block(&mut b);
            assert_eq!(hex::encode(b), ct);
            a.decrypt_block(&mut b);
            assert_eq!(b, pt);
        }
    }

    #[test]
    fn aes_cbc_sp800_38a() {
        // F.2.5 CBC-AES256.Encrypt, first two blocks.
        let key = h("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let iv = h("000102030405060708090a0b0c0d0e0f");
        let pt = h("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let c = Cipher::Aes(Aes::new(&key).unwrap());
        let ct = c.cbc_encrypt(&iv, &pt);
        assert_eq!(hex::encode(&ct[..32]), "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d");
        assert_eq!(c.cbc_decrypt(&iv, &ct).unwrap(), pt);
        let other = Cipher::Aes(Aes::new(&[1; 32]).unwrap());
        assert!(other.cbc_decrypt(&iv, &ct).is_err() || other.cbc_decrypt(&iv, &ct).unwrap() != pt);
    }

    #[test]
    fn des_vectors() {
        // Classic test vector: key 133457799BBCDFF1, plaintext 0123456789ABCDEF.
        let d = Des::new(&h("133457799bbcdff1"));
        let ct = d.crypt(0x0123456789abcdef, false);
        assert_eq!(ct, 0x85e813540f0ab405);
        assert_eq!(d.crypt(ct, true), 0x0123456789abcdef);
        // 3DES with three equal keys is single DES.
        let t = TripleDes::new(&h("133457799bbcdff1133457799bbcdff1133457799bbcdff1")).unwrap();
        let mut b = 0x0123456789abcdefu64.to_be_bytes();
        t.encrypt_block(&mut b);
        assert_eq!(u64::from_be_bytes(b), 0x85e813540f0ab405);
        let c = Cipher::TripleDes(Box::new(TripleDes::new(&h("0123456789abcdef23456789abcdef01456789abcdef0123")).unwrap()));
        let ct = c.cbc_encrypt(&[9; 8], b"The quick brown fox");
        assert_eq!(c.cbc_decrypt(&[9; 8], &ct).unwrap(), b"The quick brown fox");
    }
}
