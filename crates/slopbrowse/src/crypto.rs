//! Web Crypto primitives: AES-CBC, AES-CTR, AES-GCM, AES-KW (128/192/256), HMAC, PBKDF2, HKDF,
//! X25519, Ed25519, NIST P-256/P-384/P-521 ECDSA/ECDH, RSA (RSA-OAEP, RSA-PSS, RSASSA-PKCS1-v1_5),
//! and ASN.1 DER SPKI/PKCS#8.
//!
//! Uses `ring` (hardware AES-NI / SHA-NI / AVX2 / NEON) for AES-128/256-GCM (96-bit IV, 128-bit tag),
//! SHA-1/256/384/512, HMAC, and PBKDF2, with pure-Rust fallbacks for non-standard AES-GCM parameters
//! (AES-192-GCM, non-96-bit IVs, truncated tags) and other algorithms.

const MAX_PBKDF2_ITERATIONS: u32 = 2_000_000;
const MAX_DERIVE_BYTES: usize = 1024 * 1024;

// AES S-Box (FIPS 197 §5.1.1).
#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

// AES Inverse S-Box (FIPS 197 §5.3.2).
#[rustfmt::skip]
const INV_SBOX: [u8; 256] = [
    0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
    0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
    0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
    0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
    0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
    0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
    0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
    0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
    0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
    0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
    0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
    0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
    0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
    0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
    0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
    0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

struct AesKey {
    round_keys: Vec<[u8; 16]>,
}

impl AesKey {
    fn new(key: &[u8]) -> Result<Self, &'static str> {
        let (nk, nr) = match key.len() {
            16 => (4, 10),
            24 => (6, 12),
            32 => (8, 14),
            _ => return Err("AES key length must be 128, 192, or 256 bits"),
        };
        let total_words = 4 * (nr + 1);
        let mut w = vec![[0u8; 4]; total_words];
        for i in 0..nk {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        for i in nk..total_words {
            let mut temp = w[i - 1];
            if i % nk == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[i / nk - 1],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
            } else if nk > 6 && i % nk == 4 {
                temp = [
                    SBOX[temp[0] as usize],
                    SBOX[temp[1] as usize],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                ];
            }
            for j in 0..4 {
                w[i][j] = w[i - nk][j] ^ temp[j];
            }
        }
        let mut round_keys = Vec::with_capacity(nr + 1);
        for r in 0..=nr {
            let mut rk = [0u8; 16];
            for c in 0..4 {
                rk[4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
            round_keys.push(rk);
        }
        Ok(AesKey { round_keys })
    }

    fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::is_x86_feature_detected!("aes") && std::is_x86_feature_detected!("sse2") {
            // SAFETY: CPU feature detection above verified AES-NI + SSE2 support.
            return unsafe { encrypt_block_aesni(&self.round_keys, input) };
        }
        let mut s = *input;
        xor_block(&mut s, &self.round_keys[0]);
        let nr = self.round_keys.len() - 1;
        for round in 1..nr {
            sub_bytes(&mut s);
            shift_rows(&mut s);
            mix_columns(&mut s);
            xor_block(&mut s, &self.round_keys[round]);
        }
        sub_bytes(&mut s);
        shift_rows(&mut s);
        xor_block(&mut s, &self.round_keys[nr]);
        s
    }

    fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::is_x86_feature_detected!("aes") && std::is_x86_feature_detected!("sse2") {
            // SAFETY: CPU feature detection above verified AES-NI + SSE2 support.
            return unsafe { decrypt_block_aesni(&self.round_keys, input) };
        }
        let nr = self.round_keys.len() - 1;
        let mut s = *input;
        xor_block(&mut s, &self.round_keys[nr]);
        for round in (1..nr).rev() {
            inv_shift_rows(&mut s);
            inv_sub_bytes(&mut s);
            xor_block(&mut s, &self.round_keys[round]);
            inv_mix_columns(&mut s);
        }
        inv_shift_rows(&mut s);
        inv_sub_bytes(&mut s);
        xor_block(&mut s, &self.round_keys[0]);
        s
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "aes", enable = "sse2")]
unsafe fn encrypt_block_aesni(round_keys: &[[u8; 16]], input: &[u8; 16]) -> [u8; 16] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    unsafe {
        let mut s = _mm_loadu_si128(input.as_ptr() as *const __m128i);
        let nr = round_keys.len() - 1;
        s = _mm_xor_si128(s, _mm_loadu_si128(round_keys[0].as_ptr() as *const __m128i));
        for rk in &round_keys[1..nr] {
            s = _mm_aesenc_si128(s, _mm_loadu_si128(rk.as_ptr() as *const __m128i));
        }
        s = _mm_aesenclast_si128(s, _mm_loadu_si128(round_keys[nr].as_ptr() as *const __m128i));
        let mut out = [0u8; 16];
        _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, s);
        out
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "aes", enable = "sse2")]
unsafe fn decrypt_block_aesni(round_keys: &[[u8; 16]], input: &[u8; 16]) -> [u8; 16] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    unsafe {
        let mut s = _mm_loadu_si128(input.as_ptr() as *const __m128i);
        let nr = round_keys.len() - 1;
        s = _mm_xor_si128(s, _mm_loadu_si128(round_keys[nr].as_ptr() as *const __m128i));
        for rk in round_keys[1..nr].iter().rev() {
            let k = _mm_aesimc_si128(_mm_loadu_si128(rk.as_ptr() as *const __m128i));
            s = _mm_aesdec_si128(s, k);
        }
        s = _mm_aesdeclast_si128(s, _mm_loadu_si128(round_keys[0].as_ptr() as *const __m128i));
        let mut out = [0u8; 16];
        _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, s);
        out
    }
}

fn xor_block(dst: &mut [u8; 16], src: &[u8; 16]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= *s;
    }
}

fn sub_bytes(s: &mut [u8; 16]) {
    for b in s.iter_mut() {
        *b = SBOX[*b as usize];
    }
}

fn shift_rows(s: &mut [u8; 16]) {
    // Column-major: row r, col c is index 4*c + r.
    let t = s[1];
    s[1] = s[5];
    s[5] = s[9];
    s[9] = s[13];
    s[13] = t;

    s.swap(2, 10);
    s.swap(6, 14);

    let t = s[15];
    s[15] = s[11];
    s[11] = s[7];
    s[7] = s[3];
    s[3] = t;
}

fn xtime(a: u8) -> u8 {
    (a << 1) ^ (((a >> 7) & 1) * 0x1b)
}

fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        let t = a0 ^ a1 ^ a2 ^ a3;
        s[i] = a0 ^ t ^ xtime(a0 ^ a1);
        s[i + 1] = a1 ^ t ^ xtime(a1 ^ a2);
        s[i + 2] = a2 ^ t ^ xtime(a2 ^ a3);
        s[i + 3] = a3 ^ t ^ xtime(a3 ^ a0);
    }
}

fn inv_sub_bytes(s: &mut [u8; 16]) {
    for b in s.iter_mut() {
        *b = INV_SBOX[*b as usize];
    }
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    let t = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t;

    s.swap(2, 10);
    s.swap(6, 14);

    let t = s[3];
    s[3] = s[7];
    s[7] = s[11];
    s[11] = s[15];
    s[15] = t;
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        s[i] = gf_mul(a0, 0x0e) ^ gf_mul(a1, 0x0b) ^ gf_mul(a2, 0x0d) ^ gf_mul(a3, 0x09);
        s[i + 1] = gf_mul(a0, 0x09) ^ gf_mul(a1, 0x0e) ^ gf_mul(a2, 0x0b) ^ gf_mul(a3, 0x0d);
        s[i + 2] = gf_mul(a0, 0x0d) ^ gf_mul(a1, 0x09) ^ gf_mul(a2, 0x0e) ^ gf_mul(a3, 0x0b);
        s[i + 3] = gf_mul(a0, 0x0b) ^ gf_mul(a1, 0x0d) ^ gf_mul(a2, 0x09) ^ gf_mul(a3, 0x0e);
    }
}

/// AES-CBC encrypt with PKCS#7 padding (NIST SP 800-38A, RFC 2315 §10.3).
pub fn aes_cbc_encrypt(key: &[u8], iv: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, &'static str> {
    if iv.len() != 16 {
        return Err("AES-CBC iv must be 16 bytes");
    }
    let aes = AesKey::new(key)?;
    let pad_len = 16 - (plaintext.len() % 16);
    let total_len = plaintext.len() + pad_len;
    let mut out = Vec::with_capacity(total_len);
    let mut prev: [u8; 16] = iv.try_into().unwrap();
    let full_blocks = plaintext.len() / 16;
    for b in 0..full_blocks {
        let mut block: [u8; 16] = plaintext[b * 16..(b + 1) * 16].try_into().unwrap();
        xor_block(&mut block, &prev);
        prev = aes.encrypt_block(&block);
        out.extend_from_slice(&prev);
    }
    let rem = &plaintext[full_blocks * 16..];
    let mut last = [pad_len as u8; 16];
    last[..rem.len()].copy_from_slice(rem);
    xor_block(&mut last, &prev);
    prev = aes.encrypt_block(&last);
    out.extend_from_slice(&prev);
    Ok(out)
}

/// AES-CBC decrypt with strict PKCS#7 padding validation.
pub fn aes_cbc_decrypt(key: &[u8], iv: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, &'static str> {
    if iv.len() != 16 {
        return Err("AES-CBC iv must be 16 bytes");
    }
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err("AES-CBC ciphertext length must be a non-zero multiple of 16 bytes");
    }
    let aes = AesKey::new(key)?;
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev: [u8; 16] = iv.try_into().unwrap();
    for chunk in ciphertext.chunks_exact(16) {
        let ct_block: [u8; 16] = chunk.try_into().unwrap();
        let mut pt_block = aes.decrypt_block(&ct_block);
        xor_block(&mut pt_block, &prev);
        prev = ct_block;
        out.extend_from_slice(&pt_block);
    }
    let pad = *out.last().unwrap() as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return Err("AES-CBC invalid padding");
    }
    let mut bad = 0u8;
    for &b in &out[out.len() - pad..] {
        bad |= b ^ (pad as u8);
    }
    if bad != 0 {
        return Err("AES-CBC invalid padding");
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// AES-CTR encrypt/decrypt with arbitrary counter length `1..=128` bits (Web Crypto §23.4).
pub fn aes_ctr_crypt(key: &[u8], counter: &[u8], length_bits: u32, data: &[u8]) -> Result<Vec<u8>, &'static str> {
    if counter.len() != 16 {
        return Err("AES-CTR counter must be 16 bytes");
    }
    if length_bits == 0 || length_bits > 128 {
        return Err("AES-CTR length must be between 1 and 128");
    }
    let aes = AesKey::new(key)?;
    let num_blocks = data.len().div_ceil(16);
    if length_bits < 64 && (num_blocks as u64) > (1u64 << length_bits) {
        return Err("AES-CTR counter overflow");
    }
    let cb = u128::from_be_bytes(counter.try_into().unwrap());
    let mask: u128 = if length_bits == 128 {
        u128::MAX
    } else {
        (1u128 << length_bits) - 1
    };
    let prefix = cb & !mask;
    let mut ctr = cb & mask;
    let mut out = vec![0u8; data.len()];
    for (dst, src) in out.chunks_mut(16).zip(data.chunks(16)) {
        let block_input = (prefix | ctr).to_be_bytes();
        let ks = aes.encrypt_block(&block_input);
        for (d, (s, k)) in dst.iter_mut().zip(src.iter().zip(ks.iter())) {
            *d = s ^ k;
        }
        ctr = ctr.wrapping_add(1) & mask;
    }
    Ok(out)
}

const AES_KW_IV: u64 = 0xA6A6_A6A6_A6A6_A6A6;

/// RFC 3394 AES Key Wrap with default IV `0xA6A6A6A6A6A6A6A6`.
pub fn aes_kw_wrap(kek: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, &'static str> {
    if plaintext.len() < 16 || plaintext.len() % 8 != 0 {
        return Err("AES-KW plaintext must be a multiple of 8 bytes and at least 16 bytes");
    }
    let aes = AesKey::new(kek)?;
    let n = plaintext.len() / 8;
    let mut a = AES_KW_IV;
    let mut r: Vec<[u8; 8]> = plaintext.chunks_exact(8).map(|c| c.try_into().unwrap()).collect();
    for j in 0..6u64 {
        for (i, ri) in r.iter_mut().enumerate() {
            let mut block = [0u8; 16];
            block[..8].copy_from_slice(&a.to_be_bytes());
            block[8..].copy_from_slice(ri);
            let b = aes.encrypt_block(&block);
            let t = (n as u64) * j + (i as u64) + 1;
            a = u64::from_be_bytes(b[..8].try_into().unwrap()) ^ t;
            ri.copy_from_slice(&b[8..]);
        }
    }
    let mut out = Vec::with_capacity(plaintext.len() + 8);
    out.extend_from_slice(&a.to_be_bytes());
    for ri in &r {
        out.extend_from_slice(ri);
    }
    Ok(out)
}

/// RFC 3394 AES Key Unwrap with default IV integrity verification.
pub fn aes_kw_unwrap(kek: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, &'static str> {
    if ciphertext.len() < 24 || ciphertext.len() % 8 != 0 {
        return Err("AES-KW ciphertext must be a multiple of 8 bytes and at least 24 bytes");
    }
    let aes = AesKey::new(kek)?;
    let n = (ciphertext.len() / 8) - 1;
    let mut a = u64::from_be_bytes(ciphertext[..8].try_into().unwrap());
    let mut r: Vec<[u8; 8]> = ciphertext[8..].chunks_exact(8).map(|c| c.try_into().unwrap()).collect();
    for j in (0..6u64).rev() {
        for i in (0..n).rev() {
            let t = (n as u64) * j + (i as u64) + 1;
            let mut block = [0u8; 16];
            block[..8].copy_from_slice(&(a ^ t).to_be_bytes());
            block[8..].copy_from_slice(&r[i]);
            let b = aes.decrypt_block(&block);
            a = u64::from_be_bytes(b[..8].try_into().unwrap());
            r[i].copy_from_slice(&b[8..]);
        }
    }
    if a != AES_KW_IV {
        return Err("AES-KW integrity check failed");
    }
    let mut out = Vec::with_capacity(ciphertext.len() - 8);
    for ri in &r {
        out.extend_from_slice(ri);
    }
    Ok(out)
}

/// Multiplication in GF(2^128) with polynomial x^128 + x^7 + x^2 + x + 1 (NIST SP 800-38D §6.3).
fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z: u128 = 0;
    let mut v = y;
    for i in 0..128 {
        if (x >> (127 - i)) & 1 == 1 {
            z ^= v;
        }
        let lsb = v & 1;
        v >>= 1;
        if lsb == 1 {
            v ^= 0xe100_0000_0000_0000_0000_0000_0000_0000;
        }
    }
    z
}

fn ghash_update(h: u128, acc: &mut u128, data: &[u8]) {
    for chunk in data.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        *acc = gf128_mul(*acc ^ u128::from_be_bytes(block), h);
    }
}

fn inc32(counter: &mut [u8; 16]) {
    let n = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]).wrapping_add(1);
    counter[12..16].copy_from_slice(&n.to_be_bytes());
}

fn gcm_j0(h: u128, iv: &[u8]) -> [u8; 16] {
    if iv.len() == 12 {
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(iv);
        j0[15] = 1;
        j0
    } else {
        let mut acc = 0u128;
        ghash_update(h, &mut acc, iv);
        let mut len_block = [0u8; 16];
        len_block[8..16].copy_from_slice(&((iv.len() as u64).wrapping_mul(8)).to_be_bytes());
        acc = gf128_mul(acc ^ u128::from_be_bytes(len_block), h);
        acc.to_be_bytes()
    }
}

fn gcm_gctr(aes: &AesKey, icb: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    let mut cb = *icb;
    for (dst, src) in out.chunks_mut(16).zip(data.chunks(16)) {
        let ks = aes.encrypt_block(&cb);
        for (d, (s, k)) in dst.iter_mut().zip(src.iter().zip(ks.iter())) {
            *d = s ^ k;
        }
        inc32(&mut cb);
    }
    out
}

fn gcm_tag(aes: &AesKey, h: u128, j0: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut s = 0u128;
    ghash_update(h, &mut s, aad);
    ghash_update(h, &mut s, ciphertext);
    let mut lens = [0u8; 16];
    lens[0..8].copy_from_slice(&((aad.len() as u64).wrapping_mul(8)).to_be_bytes());
    lens[8..16].copy_from_slice(&((ciphertext.len() as u64).wrapping_mul(8)).to_be_bytes());
    s = gf128_mul(s ^ u128::from_be_bytes(lens), h);
    let mut tag = s.to_be_bytes();
    let mask = aes.encrypt_block(j0);
    xor_block(&mut tag, &mask);
    tag
}

fn valid_tag_bytes(tag_bits: usize) -> Result<usize, &'static str> {
    match tag_bits {
        32 | 64 | 96 | 104 | 112 | 120 | 128 => Ok(tag_bits / 8),
        _ => Err("AES-GCM tagLength must be 32, 64, 96, 104, 112, 120, or 128"),
    }
}

/// AES-GCM encrypt: returns `ciphertext || tag`.
/// Uses hardware-accelerated `ring::aead` for standard AES-128/256-GCM with 96-bit IV and 128-bit tag,
/// falling back to the pure-Rust implementation for AES-192-GCM, non-96-bit IVs, or truncated tags.
pub fn aes_gcm_encrypt(key: &[u8], iv: &[u8], aad: &[u8], plaintext: &[u8], tag_bits: usize) -> Result<Vec<u8>, &'static str> {
    if iv.is_empty() {
        return Err("AES-GCM iv must not be empty");
    }
    let tag_len = valid_tag_bytes(tag_bits)?;
    if iv.len() == 12 && tag_bits == 128 && (key.len() == 16 || key.len() == 32) {
        let alg = if key.len() == 16 {
            &ring::aead::AES_128_GCM
        } else {
            &ring::aead::AES_256_GCM
        };
        let unbound = ring::aead::UnboundKey::new(alg, key).map_err(|_| "AES-GCM invalid key")?;
        let sealing_key = ring::aead::LessSafeKey::new(unbound);
        let nonce = ring::aead::Nonce::try_assume_unique_for_key(iv).map_err(|_| "AES-GCM invalid iv")?;
        let mut out = Vec::with_capacity(plaintext.len() + 16);
        out.extend_from_slice(plaintext);
        sealing_key
            .seal_in_place_append_tag(nonce, ring::aead::Aad::from(aad), &mut out)
            .map_err(|_| "AES-GCM encryption failed")?;
        return Ok(out);
    }
    aes_gcm_encrypt_fallback(key, iv, aad, plaintext, tag_len)
}

fn aes_gcm_encrypt_fallback(key: &[u8], iv: &[u8], aad: &[u8], plaintext: &[u8], tag_len: usize) -> Result<Vec<u8>, &'static str> {
    let aes = AesKey::new(key)?;
    let h = u128::from_be_bytes(aes.encrypt_block(&[0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let mut icb = j0;
    inc32(&mut icb);
    let mut out = gcm_gctr(&aes, &icb, plaintext);
    let tag = gcm_tag(&aes, h, &j0, aad, &out);
    out.extend_from_slice(&tag[..tag_len]);
    Ok(out)
}

/// AES-GCM decrypt: expects `ciphertext || tag`, verifies tag in constant time.
/// Uses hardware-accelerated `ring::aead` for standard AES-128/256-GCM with 96-bit IV and 128-bit tag,
/// falling back to the pure-Rust implementation for AES-192-GCM, non-96-bit IVs, or truncated tags.
pub fn aes_gcm_decrypt(key: &[u8], iv: &[u8], aad: &[u8], input: &[u8], tag_bits: usize) -> Result<Vec<u8>, &'static str> {
    if iv.is_empty() {
        return Err("AES-GCM iv must not be empty");
    }
    let tag_len = valid_tag_bytes(tag_bits)?;
    if input.len() < tag_len {
        return Err("ciphertext shorter than authentication tag");
    }
    if iv.len() == 12 && tag_bits == 128 && (key.len() == 16 || key.len() == 32) {
        let alg = if key.len() == 16 {
            &ring::aead::AES_128_GCM
        } else {
            &ring::aead::AES_256_GCM
        };
        let unbound = ring::aead::UnboundKey::new(alg, key).map_err(|_| "AES-GCM invalid key")?;
        let opening_key = ring::aead::LessSafeKey::new(unbound);
        let nonce = ring::aead::Nonce::try_assume_unique_for_key(iv).map_err(|_| "AES-GCM invalid iv")?;
        let mut in_out = input.to_vec();
        let plain_len = opening_key
            .open_in_place(nonce, ring::aead::Aad::from(aad), &mut in_out)
            .map_err(|_| "AES-GCM authentication failed")?
            .len();
        in_out.truncate(plain_len);
        return Ok(in_out);
    }
    aes_gcm_decrypt_fallback(key, iv, aad, input, tag_len)
}

fn aes_gcm_decrypt_fallback(key: &[u8], iv: &[u8], aad: &[u8], input: &[u8], tag_len: usize) -> Result<Vec<u8>, &'static str> {
    let (ciphertext, provided_tag) = input.split_at(input.len() - tag_len);
    let aes = AesKey::new(key)?;
    let h = u128::from_be_bytes(aes.encrypt_block(&[0u8; 16]));
    let j0 = gcm_j0(h, iv);
    let expected_tag = gcm_tag(&aes, h, &j0, aad, ciphertext);
    let mut diff = 0u8;
    for (a, b) in expected_tag[..tag_len].iter().zip(provided_tag.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err("AES-GCM authentication failed");
    }
    let mut icb = j0;
    inc32(&mut icb);
    Ok(gcm_gctr(&aes, &icb, ciphertext))
}

/// Hardware-accelerated SHA-1 / SHA-256 / SHA-384 / SHA-512 via `ring::digest`.
pub fn sha_digest(algorithm: &str, data: &[u8]) -> Option<Vec<u8>> {
    let alg = match algorithm.to_ascii_uppercase().as_str() {
        "SHA-1" => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        "SHA-256" => &ring::digest::SHA256,
        "SHA-384" => &ring::digest::SHA384,
        "SHA-512" => &ring::digest::SHA512,
        _ => return None,
    };
    Some(ring::digest::digest(alg, data).as_ref().to_vec())
}

fn hash_params(name: &str) -> Result<(&'static str, usize, usize), &'static str> {
    match name.to_ascii_uppercase().as_str() {
        "SHA-1" => Ok(("SHA-1", 64, 20)),
        "SHA-256" => Ok(("SHA-256", 64, 32)),
        "SHA-384" => Ok(("SHA-384", 128, 48)),
        "SHA-512" => Ok(("SHA-512", 128, 64)),
        _ => Err("unsupported hash algorithm"),
    }
}

pub fn hmac(hash_name: &str, key: &[u8], data: &[u8]) -> Result<Vec<u8>, &'static str> {
    let alg = match hash_name.to_ascii_uppercase().as_str() {
        "SHA-1" => ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        "SHA-256" => ring::hmac::HMAC_SHA256,
        "SHA-384" => ring::hmac::HMAC_SHA384,
        "SHA-512" => ring::hmac::HMAC_SHA512,
        _ => return Err("unsupported hash algorithm"),
    };
    let k = ring::hmac::Key::new(alg, key);
    Ok(ring::hmac::sign(&k, data).as_ref().to_vec())
}

/// PBKDF2-HMAC (RFC 2898 / RFC 8018).
pub fn pbkdf2(hash_name: &str, password: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Result<Vec<u8>, &'static str> {
    if iterations == 0 || iterations > MAX_PBKDF2_ITERATIONS {
        return Err("PBKDF2 iterations out of supported range");
    }
    if out_len > MAX_DERIVE_BYTES {
        return Err("PBKDF2 derived length too large");
    }
    let alg = match hash_name.to_ascii_uppercase().as_str() {
        "SHA-1" => ring::pbkdf2::PBKDF2_HMAC_SHA1,
        "SHA-256" => ring::pbkdf2::PBKDF2_HMAC_SHA256,
        "SHA-384" => ring::pbkdf2::PBKDF2_HMAC_SHA384,
        "SHA-512" => ring::pbkdf2::PBKDF2_HMAC_SHA512,
        _ => return Err("unsupported hash algorithm"),
    };
    if out_len == 0 {
        return Ok(Vec::new());
    }
    let iters = std::num::NonZeroU32::new(iterations).unwrap();
    let mut out = vec![0u8; out_len];
    ring::pbkdf2::derive(alg, iters, salt, password, &mut out);
    Ok(out)
}

/// HKDF-Extract + HKDF-Expand (RFC 5869).
pub fn hkdf(hash_name: &str, ikm: &[u8], salt: &[u8], info: &[u8], out_len: usize) -> Result<Vec<u8>, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    if out_len > 255 * hlen || out_len > MAX_DERIVE_BYTES {
        return Err("HKDF derived length exceeds 255 * HashLen");
    }
    let zero_salt;
    let actual_salt = if salt.is_empty() {
        zero_salt = vec![0u8; hlen];
        zero_salt.as_slice()
    } else {
        salt
    };
    let prk = hmac(canon, actual_salt, ikm)?;
    let n = out_len.div_ceil(hlen);
    let mut okm = Vec::with_capacity(n * hlen);
    let mut prev: Vec<u8> = Vec::new();
    let mut msg = Vec::with_capacity(hlen + info.len() + 1);
    for counter in 1..=(n as u8) {
        msg.clear();
        msg.extend_from_slice(&prev);
        msg.extend_from_slice(info);
        msg.push(counter);
        prev = hmac(canon, &prk, &msg)?;
        okm.extend_from_slice(&prev);
    }
    okm.truncate(out_len);
    Ok(okm)
}

// ---------------------------------------------------------------------------
// Fixed-width 576-bit unsigned integer & Montgomery modular arithmetic
// (supports all odd moduli < 2^522: Curve25519/Ed25519, NIST P-256/P-384/P-521).
// ---------------------------------------------------------------------------

const NLIMBS: usize = 9;
type Limbs = [u64; NLIMBS];

const ZERO: Limbs = [0; NLIMBS];
const ONE: Limbs = [1, 0, 0, 0, 0, 0, 0, 0, 0];

fn limbs_is_zero(a: &Limbs) -> bool {
    a.iter().all(|&x| x == 0)
}

fn limbs_cmp(a: &Limbs, b: &Limbs) -> std::cmp::Ordering {
    for i in (0..NLIMBS).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    std::cmp::Ordering::Equal
}

fn limbs_add_carry(a: &Limbs, b: &Limbs) -> (Limbs, bool) {
    let mut out = [0u64; NLIMBS];
    let mut carry = 0u128;
    for i in 0..NLIMBS {
        let sum = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
    }
    (out, carry != 0)
}

fn limbs_sub_borrow(a: &Limbs, b: &Limbs) -> (Limbs, bool) {
    let mut out = [0u64; NLIMBS];
    let mut borrow = 0u128;
    for i in 0..NLIMBS {
        let ai = a[i] as u128;
        let bi = (b[i] as u128) + borrow;
        if ai >= bi {
            out[i] = (ai - bi) as u64;
            borrow = 0;
        } else {
            out[i] = ((1u128 << 64) + ai - bi) as u64;
            borrow = 1;
        }
    }
    (out, borrow != 0)
}

fn limbs_shr1(a: &Limbs) -> Limbs {
    let mut out = [0u64; NLIMBS];
    for i in 0..NLIMBS {
        out[i] = a[i] >> 1;
        if i + 1 < NLIMBS {
            out[i] |= a[i + 1] << 63;
        }
    }
    out
}

fn limbs_bit(a: &Limbs, idx: usize) -> bool {
    let limb = idx / 64;
    if limb >= NLIMBS {
        return false;
    }
    ((a[limb] >> (idx % 64)) & 1) != 0
}

fn limbs_bit_len(a: &Limbs) -> usize {
    for i in (0..NLIMBS).rev() {
        if a[i] != 0 {
            return i * 64 + (64 - a[i].leading_zeros() as usize);
        }
    }
    0
}

fn limbs_from_be_bytes(bytes: &[u8]) -> Limbs {
    let mut out = [0u64; NLIMBS];
    let n = bytes.len();
    for (idx, &b) in bytes.iter().enumerate() {
        let pos = n - 1 - idx;
        let limb = pos / 8;
        if limb < NLIMBS {
            out[limb] |= (b as u64) << ((pos % 8) * 8);
        }
    }
    out
}

fn limbs_to_be_bytes(a: &Limbs, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for pos in 0..len {
        let limb = pos / 8;
        let byte = if limb < NLIMBS {
            ((a[limb] >> ((pos % 8) * 8)) & 0xff) as u8
        } else {
            0
        };
        out[len - 1 - pos] = byte;
    }
    out
}

fn limbs_from_le_bytes(bytes: &[u8]) -> Limbs {
    let mut out = [0u64; NLIMBS];
    for (pos, &b) in bytes.iter().enumerate() {
        let limb = pos / 8;
        if limb < NLIMBS {
            out[limb] |= (b as u64) << ((pos % 8) * 8);
        }
    }
    out
}

fn limbs_to_le_bytes_32(a: &Limbs) -> [u8; 32] {
    let mut out = [0u8; 32];
    for pos in 0..32 {
        out[pos] = ((a[pos / 8] >> ((pos % 8) * 8)) & 0xff) as u8;
    }
    out
}

fn limbs_from_hex(s: &str) -> Limbs {
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect();
    limbs_from_be_bytes(&bytes)
}

/// Montgomery modular arithmetic context for an odd modulus `m < 2^522`.
#[derive(Clone)]
struct ModCtx {
    m: Limbs,
    n0_inv: u64, // -m[0]^{-1} mod 2^64
    r: Limbs,    // 2^576 mod m (Montgomery representation of 1)
    r2: Limbs,   // 2^1152 mod m
}

impl ModCtx {
    fn new(m: Limbs) -> Self {
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(inv)));
        }
        let n0_inv = inv.wrapping_neg();

        // Compute R = 2^576 mod m and R^2 = 2^1152 mod m by repeated doubling.
        let mut cur = ONE;
        let mut r = ZERO;
        for bit in 0..(NLIMBS * 64 * 2) {
            if bit == NLIMBS * 64 {
                r = cur;
            }
            let (dbl, carry) = limbs_add_carry(&cur, &cur);
            cur = if carry || limbs_cmp(&dbl, &m) != std::cmp::Ordering::Less {
                limbs_sub_borrow(&dbl, &m).0
            } else {
                dbl
            };
        }
        ModCtx {
            m,
            n0_inv,
            r,
            r2: cur,
        }
    }

    fn add(&self, a: Limbs, b: Limbs) -> Limbs {
        let (sum, carry) = limbs_add_carry(&a, &b);
        if carry || limbs_cmp(&sum, &self.m) != std::cmp::Ordering::Less {
            limbs_sub_borrow(&sum, &self.m).0
        } else {
            sum
        }
    }

    fn sub(&self, a: Limbs, b: Limbs) -> Limbs {
        let (diff, borrow) = limbs_sub_borrow(&a, &b);
        if borrow {
            limbs_add_carry(&diff, &self.m).0
        } else {
            diff
        }
    }

    fn neg(&self, a: Limbs) -> Limbs {
        if limbs_is_zero(&a) {
            ZERO
        } else {
            limbs_sub_borrow(&self.m, &a).0
        }
    }

    /// CIOS Montgomery multiplication: returns `a * b * R^{-1} mod m`.
    fn mul(&self, a: Limbs, b: Limbs) -> Limbs {
        let mut t = [0u64; NLIMBS + 1];
        for &ai_u64 in &a {
            let ai = ai_u64 as u128;
            let mut carry = 0u128;
            for j in 0..NLIMBS {
                let prod = ai * (b[j] as u128) + (t[j] as u128) + carry;
                t[j] = prod as u64;
                carry = prod >> 64;
            }
            let sum = (t[NLIMBS] as u128) + carry;
            t[NLIMBS] = sum as u64;

            let u = t[0].wrapping_mul(self.n0_inv) as u128;
            let mut carry = (u * (self.m[0] as u128) + (t[0] as u128)) >> 64;
            for j in 1..NLIMBS {
                let prod = u * (self.m[j] as u128) + (t[j] as u128) + carry;
                t[j - 1] = prod as u64;
                carry = prod >> 64;
            }
            let sum = (t[NLIMBS] as u128) + carry;
            t[NLIMBS - 1] = sum as u64;
            t[NLIMBS] = (sum >> 64) as u64;
        }
        let mut out = [0u64; NLIMBS];
        out.copy_from_slice(&t[..NLIMBS]);
        if t[NLIMBS] != 0 || limbs_cmp(&out, &self.m) != std::cmp::Ordering::Less {
            limbs_sub_borrow(&out, &self.m).0
        } else {
            out
        }
    }

    fn sqr(&self, a: Limbs) -> Limbs {
        self.mul(a, a)
    }

    fn reduce_once(&self, mut a: Limbs) -> Limbs {
        while limbs_cmp(&a, &self.m) != std::cmp::Ordering::Less {
            a = limbs_sub_borrow(&a, &self.m).0;
        }
        a
    }

    fn to_mont(&self, a: Limbs) -> Limbs {
        let a = self.reduce_once(a);
        self.mul(a, self.r2)
    }

    fn from_mont(&self, a: Limbs) -> Limbs {
        self.mul(a, ONE)
    }

    fn from_u64(&self, v: u64) -> Limbs {
        let mut l = ZERO;
        l[0] = v;
        self.to_mont(l)
    }

    fn pow(&self, mut base_mont: Limbs, exp: &Limbs) -> Limbs {
        let mut res = self.r;
        let bits = limbs_bit_len(exp);
        for i in 0..bits {
            if limbs_bit(exp, i) {
                res = self.mul(res, base_mont);
            }
            base_mont = self.sqr(base_mont);
        }
        res
    }

    /// Modular inverse for prime modulus `m`: `a^(m - 2) mod m`.
    fn inv(&self, a_mont: Limbs) -> Limbs {
        let two = [2, 0, 0, 0, 0, 0, 0, 0, 0];
        let exp = limbs_sub_borrow(&self.m, &two).0;
        self.pow(a_mont, &exp)
    }

    /// Reduce an arbitrary big-endian byte slice modulo `m` (returns normal form `< m`).
    fn reduce_be_bytes(&self, bytes: &[u8]) -> Limbs {
        let mut acc = ZERO;
        for &byte in bytes {
            for bit in (0..8).rev() {
                acc = self.add(acc, acc);
                if ((byte >> bit) & 1) != 0 {
                    acc = self.add(acc, ONE);
                }
            }
        }
        acc
    }

    /// Reduce an arbitrary little-endian byte slice modulo `m` (returns normal form `< m`).
    fn reduce_le_bytes(&self, bytes: &[u8]) -> Limbs {
        let mut acc = ZERO;
        for &byte in bytes.iter().rev() {
            for bit in (0..8).rev() {
                acc = self.add(acc, acc);
                if ((byte >> bit) & 1) != 0 {
                    acc = self.add(acc, ONE);
                }
            }
        }
        acc
    }
}

fn fill_random(buf: &mut [u8]) -> Result<(), &'static str> {
    if slop_net::fill_secure_random(buf) {
        Ok(())
    } else {
        Err("CSPRNG failed")
    }
}

// ---------------------------------------------------------------------------
// Curve25519 / X25519 (RFC 7748) and Ed25519 (RFC 8032)
// ---------------------------------------------------------------------------

fn curve25519_fp() -> ModCtx {
    // p = 2^255 - 19
    ModCtx::new([
        0xffff_ffff_ffff_ffed,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0x7fff_ffff_ffff_ffff,
        0,
        0,
        0,
        0,
        0,
    ])
}

fn ed25519_fl() -> ModCtx {
    // L = 2^252 + 27742317777372353535851937790883648493
    ModCtx::new([
        0x5812_631a_5cf5_d3ed,
        0x14de_f9de_a2f7_9cd6,
        0x0000_0000_0000_0000,
        0x1000_0000_0000_0000,
        0,
        0,
        0,
        0,
        0,
    ])
}

fn x25519_scalar_mult(scalar: &[u8; 32], u_in: &[u8; 32]) -> [u8; 32] {
    let fp = curve25519_fp();
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;

    let mut u_bytes = *u_in;
    u_bytes[31] &= 127; // RFC 7748 §5: mask unused bit 255
    let x_1 = fp.to_mont(limbs_from_le_bytes(&u_bytes));
    let mut x_2 = fp.r;
    let mut z_2 = ZERO;
    let mut x_3 = x_1;
    let mut z_3 = fp.r;
    let a24 = fp.from_u64(121665);

    let mut swap: u8 = 0;
    for t in (0..255).rev() {
        let k_t = (k[t / 8] >> (t & 7)) & 1;
        swap ^= k_t;
        if swap != 0 {
            std::mem::swap(&mut x_2, &mut x_3);
            std::mem::swap(&mut z_2, &mut z_3);
        }
        swap = k_t;

        let a = fp.add(x_2, z_2);
        let aa = fp.sqr(a);
        let b = fp.sub(x_2, z_2);
        let bb = fp.sqr(b);
        let e = fp.sub(aa, bb);
        let c = fp.add(x_3, z_3);
        let d = fp.sub(x_3, z_3);
        let da = fp.mul(d, a);
        let cb = fp.mul(c, b);
        x_3 = fp.sqr(fp.add(da, cb));
        z_3 = fp.mul(x_1, fp.sqr(fp.sub(da, cb)));
        x_2 = fp.mul(aa, bb);
        z_2 = fp.mul(e, fp.add(aa, fp.mul(a24, e)));
    }
    if swap != 0 {
        std::mem::swap(&mut x_2, &mut x_3);
        std::mem::swap(&mut z_2, &mut z_3);
    }

    let res = fp.from_mont(fp.mul(x_2, fp.inv(z_2)));
    limbs_to_le_bytes_32(&res)
}

pub fn x25519_public_from_private(priv_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if priv_bytes.len() != 32 {
        return Err("X25519 private key must be 32 bytes");
    }
    let scalar: [u8; 32] = priv_bytes.try_into().unwrap();
    let mut base = [0u8; 32];
    base[0] = 9;
    Ok(x25519_scalar_mult(&scalar, &base).to_vec())
}

pub fn x25519_derive(priv_bytes: &[u8], pub_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if priv_bytes.len() != 32 || pub_bytes.len() != 32 {
        return Err("X25519 keys must be 32 bytes");
    }
    let scalar: [u8; 32] = priv_bytes.try_into().unwrap();
    let u_in: [u8; 32] = pub_bytes.try_into().unwrap();
    let secret = x25519_scalar_mult(&scalar, &u_in);
    let mut acc = 0u8;
    for &b in &secret {
        acc |= b;
    }
    if acc == 0 {
        return Err("X25519 shared secret is all zeros");
    }
    Ok(secret.to_vec())
}

#[derive(Clone, Copy)]
struct EdPoint {
    x: Limbs,
    y: Limbs,
    z: Limbs,
    t: Limbs,
}

struct Ed25519Ctx {
    fp: ModCtx,
    d: Limbs,
    d2: Limbs,
    sqrt_m1: Limbs,
    base: EdPoint,
}

impl Ed25519Ctx {
    fn new() -> Self {
        let fp = curve25519_fp();
        let d = fp.mul(fp.neg(fp.from_u64(121665)), fp.inv(fp.from_u64(121666)));
        let d2 = fp.add(d, d);
        // sqrt(-1) = 2^((p - 1) / 4) mod p
        let p_minus_1_div_4 = limbs_shr1(&limbs_shr1(&limbs_sub_borrow(&fp.m, &ONE).0));
        let sqrt_m1 = fp.pow(fp.from_u64(2), &p_minus_1_div_4);

        let by = fp.mul(fp.from_u64(4), fp.inv(fp.from_u64(5)));
        let mut by_bytes = limbs_to_le_bytes_32(&fp.from_mont(by));
        by_bytes[31] &= 0x7f; // positive (even) x coordinate
        let ctx_tmp = Ed25519Ctx {
            fp: fp.clone(),
            d,
            d2,
            sqrt_m1,
            base: EdPoint {
                x: ZERO,
                y: fp.r,
                z: fp.r,
                t: ZERO,
            },
        };
        let base = ctx_tmp.decode_point(&by_bytes).expect("Ed25519 base point");
        Ed25519Ctx {
            fp,
            d,
            d2,
            sqrt_m1,
            base,
        }
    }

    fn identity(&self) -> EdPoint {
        EdPoint {
            x: ZERO,
            y: self.fp.r,
            z: self.fp.r,
            t: ZERO,
        }
    }

    fn add(&self, p: EdPoint, q: EdPoint) -> EdPoint {
        let a = self.fp.mul(self.fp.sub(p.y, p.x), self.fp.sub(q.y, q.x));
        let b = self.fp.mul(self.fp.add(p.y, p.x), self.fp.add(q.y, q.x));
        let c = self.fp.mul(self.fp.mul(p.t, self.d2), q.t);
        let zz = self.fp.mul(p.z, q.z);
        let d = self.fp.add(zz, zz);
        let e = self.fp.sub(b, a);
        let f = self.fp.sub(d, c);
        let g = self.fp.add(d, c);
        let h = self.fp.add(b, a);
        EdPoint {
            x: self.fp.mul(e, f),
            y: self.fp.mul(g, h),
            t: self.fp.mul(e, h),
            z: self.fp.mul(f, g),
        }
    }

    fn double(&self, p: EdPoint) -> EdPoint {
        self.add(p, p)
    }

    fn scalar_mul(&self, scalar_le: &[u8; 32], mut p: EdPoint) -> EdPoint {
        let mut acc = self.identity();
        for bit in 0..256 {
            if ((scalar_le[bit / 8] >> (bit & 7)) & 1) != 0 {
                acc = self.add(acc, p);
            }
            p = self.double(p);
        }
        acc
    }

    fn eq_point(&self, p: EdPoint, q: EdPoint) -> bool {
        let x1z2 = self.fp.mul(p.x, q.z);
        let x2z1 = self.fp.mul(q.x, p.z);
        let y1z2 = self.fp.mul(p.y, q.z);
        let y2z1 = self.fp.mul(q.y, p.z);
        x1z2 == x2z1 && y1z2 == y2z1
    }

    fn is_small_order(&self, p: EdPoint) -> bool {
        let p8 = self.double(self.double(self.double(p)));
        self.eq_point(p8, self.identity())
    }

    fn encode_point(&self, p: EdPoint) -> [u8; 32] {
        let zinv = self.fp.inv(p.z);
        let x = self.fp.from_mont(self.fp.mul(p.x, zinv));
        let y = self.fp.from_mont(self.fp.mul(p.y, zinv));
        let mut out = limbs_to_le_bytes_32(&y);
        out[31] |= ((x[0] & 1) as u8) << 7;
        out
    }

    fn decode_point(&self, bytes: &[u8; 32]) -> Option<EdPoint> {
        let sign = (bytes[31] >> 7) & 1;
        let mut y_bytes = *bytes;
        y_bytes[31] &= 0x7f;
        let y_raw = limbs_from_le_bytes(&y_bytes);
        // RFC 8032 §5.1.3: reject non-canonical y >= p.
        if limbs_cmp(&y_raw, &self.fp.m) != std::cmp::Ordering::Less {
            return None;
        }
        let y = self.fp.to_mont(y_raw);
        let y2 = self.fp.sqr(y);
        let u = self.fp.sub(y2, self.fp.r);
        let v = self.fp.add(self.fp.mul(self.d, y2), self.fp.r);
        let v2 = self.fp.sqr(v);
        let v3 = self.fp.mul(v2, v);
        let v7 = self.fp.mul(self.fp.sqr(v3), v);
        let uv3 = self.fp.mul(u, v3);
        let uv7 = self.fp.mul(u, v7);
        // (p - 5) / 8
        let five = [5, 0, 0, 0, 0, 0, 0, 0, 0];
        let exp = limbs_shr1(&limbs_shr1(&limbs_shr1(&limbs_sub_borrow(&self.fp.m, &five).0)));
        let mut x = self.fp.mul(uv3, self.fp.pow(uv7, &exp));

        let vx2 = self.fp.mul(v, self.fp.sqr(x));
        if vx2 != u {
            if vx2 == self.fp.neg(u) {
                x = self.fp.mul(x, self.sqrt_m1);
            } else {
                return None;
            }
        }
        let x_norm = self.fp.from_mont(x);
        if limbs_is_zero(&x_norm) {
            if sign == 1 {
                return None;
            }
        } else if ((x_norm[0] & 1) as u8) != sign {
            x = self.fp.neg(x);
        }
        Some(EdPoint {
            x,
            y,
            z: self.fp.r,
            t: self.fp.mul(x, y),
        })
    }
}

pub fn ed25519_public_from_private(seed: &[u8]) -> Result<Vec<u8>, &'static str> {
    if seed.len() != 32 {
        return Err("Ed25519 private key must be 32 bytes");
    }
    let h = sha_digest("SHA-512", seed).ok_or("SHA-512 unavailable")?;
    let mut s: [u8; 32] = h[..32].try_into().unwrap();
    s[0] &= 248;
    s[31] &= 63;
    s[31] |= 64;
    let ctx = Ed25519Ctx::new();
    let a = ctx.scalar_mul(&s, ctx.base);
    Ok(ctx.encode_point(a).to_vec())
}

pub fn ed25519_sign(seed: &[u8], msg: &[u8]) -> Result<Vec<u8>, &'static str> {
    if seed.len() != 32 {
        return Err("Ed25519 private key must be 32 bytes");
    }
    let h = sha_digest("SHA-512", seed).ok_or("SHA-512 unavailable")?;
    let mut s_bytes: [u8; 32] = h[..32].try_into().unwrap();
    s_bytes[0] &= 248;
    s_bytes[31] &= 63;
    s_bytes[31] |= 64;
    let prefix = &h[32..64];

    let ctx = Ed25519Ctx::new();
    let fl = ed25519_fl();

    let a_bytes = ctx.encode_point(ctx.scalar_mul(&s_bytes, ctx.base));

    let mut r_in = Vec::with_capacity(32 + msg.len());
    r_in.extend_from_slice(prefix);
    r_in.extend_from_slice(msg);
    let r_hash = sha_digest("SHA-512", &r_in).ok_or("SHA-512 unavailable")?;
    let r_limbs = fl.reduce_le_bytes(&r_hash);
    let r_bytes_scalar = limbs_to_le_bytes_32(&r_limbs);
    let r_point = ctx.scalar_mul(&r_bytes_scalar, ctx.base);
    let r_enc = ctx.encode_point(r_point);

    let mut k_in = Vec::with_capacity(64 + msg.len());
    k_in.extend_from_slice(&r_enc);
    k_in.extend_from_slice(&a_bytes);
    k_in.extend_from_slice(msg);
    let k_hash = sha_digest("SHA-512", &k_in).ok_or("SHA-512 unavailable")?;
    let k_limbs = fl.reduce_le_bytes(&k_hash);

    let s_limbs = fl.reduce_le_bytes(&s_bytes);
    let ks = fl.from_mont(fl.mul(fl.to_mont(k_limbs), fl.to_mont(s_limbs)));
    let sig_s = fl.add(r_limbs, ks);
    let sig_s_bytes = limbs_to_le_bytes_32(&sig_s);

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&r_enc);
    out.extend_from_slice(&sig_s_bytes);
    Ok(out)
}

pub fn ed25519_verify(pub_bytes: &[u8], sig: &[u8], msg: &[u8]) -> bool {
    if pub_bytes.len() != 32 || sig.len() != 64 {
        return false;
    }
    let fl = ed25519_fl();
    let s_bytes: [u8; 32] = sig[32..64].try_into().unwrap();
    let s_limbs = limbs_from_le_bytes(&s_bytes);
    // Strict RFC 8032: reject S >= L.
    if limbs_cmp(&s_limbs, &fl.m) != std::cmp::Ordering::Less {
        return false;
    }

    let ctx = Ed25519Ctx::new();
    let pub_arr: [u8; 32] = pub_bytes.try_into().unwrap();
    let r_arr: [u8; 32] = sig[..32].try_into().unwrap();
    let Some(a_point) = ctx.decode_point(&pub_arr) else {
        return false;
    };
    let Some(r_point) = ctx.decode_point(&r_arr) else {
        return false;
    };
    // Reject small-order public key or R (WPT eddsa_small_order_points).
    if ctx.is_small_order(a_point) || ctx.is_small_order(r_point) {
        return false;
    }

    let mut k_in = Vec::with_capacity(64 + msg.len());
    k_in.extend_from_slice(&r_arr);
    k_in.extend_from_slice(&pub_arr);
    k_in.extend_from_slice(msg);
    let Some(k_hash) = sha_digest("SHA-512", &k_in) else {
        return false;
    };
    let k_limbs = fl.reduce_le_bytes(&k_hash);
    let k_scalar = limbs_to_le_bytes_32(&k_limbs);

    // Cofactorless check: S * B == R + k * A.
    let lhs = ctx.scalar_mul(&s_bytes, ctx.base);
    let rhs = ctx.add(r_point, ctx.scalar_mul(&k_scalar, a_point));
    ctx.eq_point(lhs, rhs)
}

pub fn okp_generate_keypair(alg_name: &str) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let len = okp_key_len(alg_name).ok_or("unsupported OKP algorithm")?;
    let mut priv_bytes = vec![0u8; len];
    fill_random(&mut priv_bytes)?;
    let pub_bytes = okp_public_from_private(alg_name, &priv_bytes)?;
    Ok((priv_bytes, pub_bytes))
}

pub fn okp_public_from_private(alg_name: &str, priv_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    match alg_name {
        "Ed25519" => ed25519_public_from_private(priv_bytes),
        "X25519" => x25519_public_from_private(priv_bytes),
        "Ed448" => ed448_public_from_private(priv_bytes),
        "X448" => x448_public_from_private(priv_bytes),
        _ => Err("unsupported OKP algorithm"),
    }
}

// ---------------------------------------------------------------------------
// NIST Prime Curves: P-256, P-384, P-521 (y^2 = x^3 - 3x + b mod p)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct JacPoint {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

struct NistCurve {
    coord_len: usize,
    bit_len: usize,
    fp: ModCtx,
    fn_ctx: ModCtx,
    b_mont: Limbs,
    gx_mont: Limbs,
    gy_mont: Limbs,
}

impl NistCurve {
    fn by_name(name: &str) -> Result<Self, &'static str> {
        let (coord_len, bit_len, p_hex, b_hex, n_hex, gx_hex, gy_hex) = match name {
            "P-256" => (
                32,
                256,
                "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
                "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
                "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
                "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
                "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
            ),
            "P-384" => (
                48,
                384,
                "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
                "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
                "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
                "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
                "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
            ),
            "P-521" => (
                66,
                521,
                "01ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "0051953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e156193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00",
                "01fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa51868783bf2f966b7fcc0148f709a5d03bb5c9b8899c47aebb6fb71e91386409",
                "00c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d3dbaa14b5e77efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5bd66",
                "011839296a789a3bc0045c8a5fb42c7d1bd998f54449579b446817afbd17273e662c97ee72995ef42640c550b9013fad0761353c7086a272c24088be94769fd16650",
            ),
            _ => return Err("unsupported namedCurve"),
        };
        let fp = ModCtx::new(limbs_from_hex(p_hex));
        let fn_ctx = ModCtx::new(limbs_from_hex(n_hex));
        let b_mont = fp.to_mont(limbs_from_hex(b_hex));
        let gx_mont = fp.to_mont(limbs_from_hex(gx_hex));
        let gy_mont = fp.to_mont(limbs_from_hex(gy_hex));
        Ok(NistCurve {
            coord_len,
            bit_len,
            fp,
            fn_ctx,
            b_mont,
            gx_mont,
            gy_mont,
        })
    }

    fn infinity(&self) -> JacPoint {
        JacPoint {
            x: self.fp.r,
            y: self.fp.r,
            z: ZERO,
        }
    }

    fn generator(&self) -> JacPoint {
        JacPoint {
            x: self.gx_mont,
            y: self.gy_mont,
            z: self.fp.r,
        }
    }

    /// Jacobian doubling for `a = -3` (dbl-2001-b).
    fn double(&self, p: JacPoint) -> JacPoint {
        if limbs_is_zero(&p.z) || limbs_is_zero(&p.y) {
            return self.infinity();
        }
        let fp = &self.fp;
        let delta = fp.sqr(p.z);
        let gamma = fp.sqr(p.y);
        let beta = fp.mul(p.x, gamma);
        let t1 = fp.mul(fp.sub(p.x, delta), fp.add(p.x, delta));
        let alpha = fp.add(fp.add(t1, t1), t1); // 3 * (X - delta) * (X + delta)

        let beta2 = fp.add(beta, beta);
        let beta4 = fp.add(beta2, beta2);
        let beta8 = fp.add(beta4, beta4);
        let x3 = fp.sub(fp.sqr(alpha), beta8);

        let z3 = fp.sub(fp.sub(fp.sqr(fp.add(p.y, p.z)), gamma), delta);
        let g2 = fp.sqr(gamma);
        let g2_2 = fp.add(g2, g2);
        let g2_4 = fp.add(g2_2, g2_2);
        let g2_8 = fp.add(g2_4, g2_4);
        let y3 = fp.sub(fp.mul(alpha, fp.sub(beta4, x3)), g2_8);

        JacPoint {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(&self, p: JacPoint, q: JacPoint) -> JacPoint {
        if limbs_is_zero(&p.z) {
            return q;
        }
        if limbs_is_zero(&q.z) {
            return p;
        }
        let fp = &self.fp;
        let z1z1 = fp.sqr(p.z);
        let z2z2 = fp.sqr(q.z);
        let u1 = fp.mul(p.x, z2z2);
        let u2 = fp.mul(q.x, z1z1);
        let s1 = fp.mul(p.y, fp.mul(q.z, z2z2));
        let s2 = fp.mul(q.y, fp.mul(p.z, z1z1));
        let h = fp.sub(u2, u1);
        let r = fp.sub(s2, s1);
        if limbs_is_zero(&h) {
            if limbs_is_zero(&r) {
                return self.double(p);
            }
            return self.infinity();
        }
        let hh = fp.sqr(h);
        let hhh = fp.mul(h, hh);
        let v = fp.mul(u1, hh);
        let x3 = fp.sub(fp.sub(fp.sqr(r), hhh), fp.add(v, v));
        let y3 = fp.sub(fp.mul(r, fp.sub(v, x3)), fp.mul(s1, hhh));
        let z3 = fp.mul(fp.mul(p.z, q.z), h);
        JacPoint {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn scalar_mul(&self, scalar: &Limbs, mut base: JacPoint) -> JacPoint {
        let mut acc = self.infinity();
        let bits = limbs_bit_len(scalar);
        for i in 0..bits {
            if limbs_bit(scalar, i) {
                acc = self.add(acc, base);
            }
            base = self.double(base);
        }
        acc
    }

    fn to_affine(&self, p: JacPoint) -> Option<(Limbs, Limbs)> {
        if limbs_is_zero(&p.z) {
            return None;
        }
        let zinv = self.fp.inv(p.z);
        let zinv2 = self.fp.sqr(zinv);
        let zinv3 = self.fp.mul(zinv2, zinv);
        let x = self.fp.from_mont(self.fp.mul(p.x, zinv2));
        let y = self.fp.from_mont(self.fp.mul(p.y, zinv3));
        Some((x, y))
    }

    fn is_on_curve(&self, x_raw: Limbs, y_raw: Limbs) -> bool {
        if limbs_cmp(&x_raw, &self.fp.m) != std::cmp::Ordering::Less
            || limbs_cmp(&y_raw, &self.fp.m) != std::cmp::Ordering::Less
        {
            return false;
        }
        let x = self.fp.to_mont(x_raw);
        let y = self.fp.to_mont(y_raw);
        let lhs = self.fp.sqr(y);
        let x3 = self.fp.mul(self.fp.sqr(x), x);
        let three_x = self.fp.add(self.fp.add(x, x), x);
        let rhs = self.fp.add(self.fp.sub(x3, three_x), self.b_mont);
        lhs == rhs
    }

    fn encode_uncompressed(&self, x: &Limbs, y: &Limbs) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 2 * self.coord_len);
        out.push(0x04);
        out.extend_from_slice(&limbs_to_be_bytes(x, self.coord_len));
        out.extend_from_slice(&limbs_to_be_bytes(y, self.coord_len));
        out
    }

    /// Decode SEC1 uncompressed (`0x04`) or compressed (`0x02`/`0x03`) point, validating on-curve.
    fn decode_sec1(&self, bytes: &[u8]) -> Result<(Limbs, Limbs), &'static str> {
        if bytes.is_empty() {
            return Err("empty EC point");
        }
        match bytes[0] {
            0x04 => {
                if bytes.len() != 1 + 2 * self.coord_len {
                    return Err("invalid uncompressed EC point length");
                }
                let x = limbs_from_be_bytes(&bytes[1..1 + self.coord_len]);
                let y = limbs_from_be_bytes(&bytes[1 + self.coord_len..]);
                if !self.is_on_curve(x, y) {
                    return Err("EC point is not on curve");
                }
                Ok((x, y))
            }
            0x02 | 0x03 => {
                if bytes.len() != 1 + self.coord_len {
                    return Err("invalid compressed EC point length");
                }
                let x_raw = limbs_from_be_bytes(&bytes[1..]);
                if limbs_cmp(&x_raw, &self.fp.m) != std::cmp::Ordering::Less {
                    return Err("EC point x coordinate out of range");
                }
                let x = self.fp.to_mont(x_raw);
                let x3 = self.fp.mul(self.fp.sqr(x), x);
                let three_x = self.fp.add(self.fp.add(x, x), x);
                let rhs = self.fp.add(self.fp.sub(x3, three_x), self.b_mont);
                // All three NIST primes satisfy p ≡ 3 (mod 4), so sqrt(rhs) = rhs^((p+1)/4) mod p.
                let (p_plus_1, _) = limbs_add_carry(&self.fp.m, &ONE);
                let exp = limbs_shr1(&limbs_shr1(&p_plus_1));
                let y_cand = self.fp.pow(rhs, &exp);
                if self.fp.sqr(y_cand) != rhs {
                    return Err("EC compressed point is not on curve");
                }
                let mut y_raw = self.fp.from_mont(y_cand);
                let want_odd = bytes[0] == 0x03;
                if ((y_raw[0] & 1) == 1) != want_odd {
                    y_raw = self.fp.neg(y_raw);
                }
                Ok((x_raw, y_raw))
            }
            _ => Err("unsupported EC point encoding"),
        }
    }

    fn validate_private_scalar(&self, d_bytes: &[u8]) -> Result<Limbs, &'static str> {
        if d_bytes.len() != self.coord_len {
            return Err("invalid EC private key length");
        }
        let d = limbs_from_be_bytes(d_bytes);
        if limbs_is_zero(&d) || limbs_cmp(&d, &self.fn_ctx.m) != std::cmp::Ordering::Less {
            return Err("EC private scalar out of range [1, n-1]");
        }
        Ok(d)
    }

    fn random_scalar(&self) -> Result<Limbs, &'static str> {
        let mut buf = vec![0u8; self.coord_len];
        let top_bits = self.bit_len % 8;
        let top_mask = if top_bits == 0 {
            0xffu8
        } else {
            (1u8 << top_bits) - 1
        };
        for _ in 0..256 {
            fill_random(&mut buf)?;
            buf[0] &= top_mask;
            let k = limbs_from_be_bytes(&buf);
            if !limbs_is_zero(&k) && limbs_cmp(&k, &self.fn_ctx.m) == std::cmp::Ordering::Less {
                return Ok(k);
            }
        }
        Err("failed to sample EC scalar")
    }

    fn hash_to_scalar(&self, hash_name: &str, msg: &[u8]) -> Result<Limbs, &'static str> {
        let (canon, _, _) = hash_params(hash_name)?;
        let digest = sha_digest(canon, msg).ok_or("unsupported hash algorithm")?;
        let d_bits = digest.len() * 8;
        if d_bits <= self.bit_len {
            Ok(self.fn_ctx.reduce_be_bytes(&digest))
        } else {
            // Leftmost `bit_len` bits (for P-256 and P-384, bit_len is a multiple of 8).
            let take = self.bit_len / 8;
            Ok(self.fn_ctx.reduce_be_bytes(&digest[..take]))
        }
    }
}

pub fn ec_generate_keypair(curve_name: &str) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let d = curve.random_scalar()?;
    let pub_pt = curve.scalar_mul(&d, curve.generator());
    let (x, y) = curve.to_affine(pub_pt).ok_or("generated point at infinity")?;
    Ok((
        limbs_to_be_bytes(&d, curve.coord_len),
        curve.encode_uncompressed(&x, &y),
    ))
}

pub fn ec_public_from_private(curve_name: &str, priv_d: &[u8]) -> Result<Vec<u8>, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let d = curve.validate_private_scalar(priv_d)?;
    let pub_pt = curve.scalar_mul(&d, curve.generator());
    let (x, y) = curve.to_affine(pub_pt).ok_or("public point at infinity")?;
    Ok(curve.encode_uncompressed(&x, &y))
}

pub fn ec_validate_public_point(curve_name: &str, sec1: &[u8]) -> Result<Vec<u8>, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let (x, y) = curve.decode_sec1(sec1)?;
    Ok(curve.encode_uncompressed(&x, &y))
}

pub fn ec_validate_jwk_private(
    curve_name: &str,
    d_bytes: &[u8],
    x_bytes: &[u8],
    y_bytes: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    if x_bytes.len() != curve.coord_len || y_bytes.len() != curve.coord_len {
        return Err("invalid EC JWK coordinate length");
    }
    let d = curve.validate_private_scalar(d_bytes)?;
    let x = limbs_from_be_bytes(x_bytes);
    let y = limbs_from_be_bytes(y_bytes);
    if !curve.is_on_curve(x, y) {
        return Err("EC JWK point is not on curve");
    }
    let derived = curve
        .to_affine(curve.scalar_mul(&d, curve.generator()))
        .ok_or("EC public point at infinity")?;
    if derived.0 != x || derived.1 != y {
        return Err("EC JWK public coordinates do not match private key d");
    }
    Ok(curve.encode_uncompressed(&x, &y))
}

pub fn ecdsa_sign(
    curve_name: &str,
    hash_name: &str,
    priv_d: &[u8],
    msg: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let d = curve.validate_private_scalar(priv_d)?;
    let z = curve.hash_to_scalar(hash_name, msg)?;
    let fn_ctx = &curve.fn_ctx;
    let d_mont = fn_ctx.to_mont(d);
    let z_mont = fn_ctx.to_mont(z);

    for _ in 0..128 {
        let k = curve.random_scalar()?;
        let pt = curve.scalar_mul(&k, curve.generator());
        let Some((x1, _)) = curve.to_affine(pt) else {
            continue;
        };
        let r = fn_ctx.reduce_once(x1);
        if limbs_is_zero(&r) {
            continue;
        }
        let r_mont = fn_ctx.to_mont(r);
        let k_inv = fn_ctx.inv(fn_ctx.to_mont(k));
        let s_mont = fn_ctx.mul(k_inv, fn_ctx.add(z_mont, fn_ctx.mul(r_mont, d_mont)));
        let s = fn_ctx.from_mont(s_mont);
        if limbs_is_zero(&s) {
            continue;
        }
        let mut sig = Vec::with_capacity(2 * curve.coord_len);
        sig.extend_from_slice(&limbs_to_be_bytes(&r, curve.coord_len));
        sig.extend_from_slice(&limbs_to_be_bytes(&s, curve.coord_len));
        return Ok(sig);
    }
    Err("ECDSA signing failed to find valid nonce")
}

pub fn ecdsa_verify(
    curve_name: &str,
    hash_name: &str,
    pub_sec1: &[u8],
    sig: &[u8],
    msg: &[u8],
) -> Result<bool, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let z = curve.hash_to_scalar(hash_name, msg)?;
    let (qx, qy) = curve.decode_sec1(pub_sec1)?;
    if sig.len() != 2 * curve.coord_len {
        return Ok(false);
    }
    let r = limbs_from_be_bytes(&sig[..curve.coord_len]);
    let s = limbs_from_be_bytes(&sig[curve.coord_len..]);
    let fn_ctx = &curve.fn_ctx;
    if limbs_is_zero(&r)
        || limbs_cmp(&r, &fn_ctx.m) != std::cmp::Ordering::Less
        || limbs_is_zero(&s)
        || limbs_cmp(&s, &fn_ctx.m) != std::cmp::Ordering::Less
    {
        return Ok(false);
    }
    let w = fn_ctx.inv(fn_ctx.to_mont(s));
    let u1 = fn_ctx.from_mont(fn_ctx.mul(fn_ctx.to_mont(z), w));
    let u2 = fn_ctx.from_mont(fn_ctx.mul(fn_ctx.to_mont(r), w));
    let q_pt = JacPoint {
        x: curve.fp.to_mont(qx),
        y: curve.fp.to_mont(qy),
        z: curve.fp.r,
    };
    let pt = curve.add(curve.scalar_mul(&u1, curve.generator()), curve.scalar_mul(&u2, q_pt));
    let Some((x1, _)) = curve.to_affine(pt) else {
        return Ok(false);
    };
    Ok(fn_ctx.reduce_once(x1) == r)
}

pub fn ecdh_derive(curve_name: &str, priv_d: &[u8], pub_sec1: &[u8]) -> Result<Vec<u8>, &'static str> {
    let curve = NistCurve::by_name(curve_name)?;
    let d = curve.validate_private_scalar(priv_d)?;
    let (qx, qy) = curve.decode_sec1(pub_sec1)?;
    let q_pt = JacPoint {
        x: curve.fp.to_mont(qx),
        y: curve.fp.to_mont(qy),
        z: curve.fp.r,
    };
    let shared = curve.scalar_mul(&d, q_pt);
    let (sx, _) = curve.to_affine(shared).ok_or("ECDH shared secret at infinity")?;
    Ok(limbs_to_be_bytes(&sx, curve.coord_len))
}

// ---------------------------------------------------------------------------
// Strict ASN.1 DER SPKI & PKCS#8 encode/decode for EC (P-256/384/521) & OKP (Ed25519/X25519)
// ---------------------------------------------------------------------------

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_P521: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x23];
const OID_X25519: &[u8] = &[0x2b, 0x65, 0x6e];
const OID_X448: &[u8] = &[0x2b, 0x65, 0x6f];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_ED448: &[u8] = &[0x2b, 0x65, 0x71];

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = Vec::with_capacity(1 + 4 + len);
    out.push(tag);
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(content);
    out
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(1 + bytes.len());
    content.push(0x00); // 0 unused bits
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

fn der_read_tlv<'a>(input: &'a [u8]) -> Result<(u8, &'a [u8], &'a [u8]), &'static str> {
    if input.len() < 2 {
        return Err("truncated ASN.1 DER");
    }
    let tag = input[0];
    let b1 = input[1];
    let (len, header_len) = if b1 < 0x80 {
        (b1 as usize, 2)
    } else {
        let n = (b1 & 0x7f) as usize;
        if n == 0 || n > 4 || input.len() < 2 + n {
            return Err("invalid ASN.1 DER length");
        }
        // Strict DER: leading zero byte forbidden, and multi-byte length must be >= 0x80.
        if input[2] == 0 {
            return Err("non-canonical ASN.1 DER length");
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | (input[2 + i] as usize);
        }
        if len < 0x80 {
            return Err("non-minimal ASN.1 DER length");
        }
        (len, 2 + n)
    };
    let end = header_len.checked_add(len).ok_or("ASN.1 DER length overflow")?;
    if end > input.len() {
        return Err("ASN.1 DER length exceeds input");
    }
    Ok((tag, &input[header_len..end], &input[end..]))
}

fn der_expect<'a>(input: &'a [u8], expected_tag: u8) -> Result<(&'a [u8], &'a [u8]), &'static str> {
    let (tag, content, rest) = der_read_tlv(input)?;
    if tag != expected_tag {
        return Err("unexpected ASN.1 DER tag");
    }
    Ok((content, rest))
}

fn curve_oid(name: &str) -> Option<&'static [u8]> {
    match name {
        "P-256" => Some(OID_P256),
        "P-384" => Some(OID_P384),
        "P-521" => Some(OID_P521),
        _ => None,
    }
}

fn okp_oid(name: &str) -> Option<&'static [u8]> {
    match name {
        "Ed25519" => Some(OID_ED25519),
        "X25519" => Some(OID_X25519),
        "Ed448" => Some(OID_ED448),
        "X448" => Some(OID_X448),
        _ => None,
    }
}

fn okp_key_len(name: &str) -> Option<usize> {
    match name {
        "Ed25519" | "X25519" => Some(32),
        "X448" => Some(56),
        "Ed448" => Some(57),
        _ => None,
    }
}

pub fn encode_spki(alg_or_curve: &str, pub_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if let Some(oid) = okp_oid(alg_or_curve) {
        let key_len = okp_key_len(alg_or_curve).unwrap_or(32);
        if pub_bytes.len() != key_len {
            return Err("OKP public key has invalid length");
        }
        let alg_id = der_tlv(0x30, &der_tlv(0x06, oid));
        let bs = der_bit_string(pub_bytes);
        let mut body = Vec::with_capacity(alg_id.len() + bs.len());
        body.extend_from_slice(&alg_id);
        body.extend_from_slice(&bs);
        return Ok(der_tlv(0x30, &body));
    }
    if let Some(coid) = curve_oid(alg_or_curve) {
        let canonical_pub = ec_validate_public_point(alg_or_curve, pub_bytes)?;
        let mut alg_body = Vec::new();
        alg_body.extend_from_slice(&der_tlv(0x06, OID_EC_PUBLIC_KEY));
        alg_body.extend_from_slice(&der_tlv(0x06, coid));
        let alg_id = der_tlv(0x30, &alg_body);
        let bs = der_bit_string(&canonical_pub);
        let mut body = Vec::with_capacity(alg_id.len() + bs.len());
        body.extend_from_slice(&alg_id);
        body.extend_from_slice(&bs);
        return Ok(der_tlv(0x30, &body));
    }
    Err("unsupported algorithm for SPKI")
}

pub fn decode_spki(alg_or_curve: &str, der: &[u8]) -> Result<Vec<u8>, &'static str> {
    let (spki, trailing) = der_expect(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after SPKI");
    }
    let (alg_id, rest) = der_expect(spki, 0x30)?;
    let (bit_str, rest) = der_expect(rest, 0x03)?;
    if !rest.is_empty() || bit_str.is_empty() || bit_str[0] != 0x00 {
        return Err("invalid SPKI subjectPublicKey BIT STRING");
    }
    let raw_pub = &bit_str[1..];

    if let Some(expected_oid) = okp_oid(alg_or_curve) {
        let key_len = okp_key_len(alg_or_curve).unwrap_or(32);
        let (oid, alg_rest) = der_expect(alg_id, 0x06)?;
        if !alg_rest.is_empty() || oid != expected_oid {
            return Err("SPKI AlgorithmIdentifier does not match OKP algorithm");
        }
        if raw_pub.len() != key_len {
            return Err("OKP SPKI public key has invalid length");
        }
        return Ok(raw_pub.to_vec());
    }
    if let Some(expected_coid) = curve_oid(alg_or_curve) {
        let (oid, alg_rest) = der_expect(alg_id, 0x06)?;
        if oid != OID_EC_PUBLIC_KEY {
            return Err("SPKI AlgorithmIdentifier is not id-ecPublicKey");
        }
        let (coid, alg_rest2) = der_expect(alg_rest, 0x06)?;
        if !alg_rest2.is_empty() || coid != expected_coid {
            return Err("SPKI curve OID does not match namedCurve");
        }
        return ec_validate_public_point(alg_or_curve, raw_pub);
    }
    Err("unsupported algorithm for SPKI")
}

pub fn encode_pkcs8(
    alg_or_curve: &str,
    priv_bytes: &[u8],
    pub_bytes: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if let Some(oid) = okp_oid(alg_or_curve) {
        let key_len = okp_key_len(alg_or_curve).unwrap_or(32);
        if priv_bytes.len() != key_len {
            return Err("OKP private key has invalid length");
        }
        let ver = der_tlv(0x02, &[0x00]);
        let alg_id = der_tlv(0x30, &der_tlv(0x06, oid));
        let inner_key = der_tlv(0x04, priv_bytes);
        let priv_oct = der_tlv(0x04, &inner_key);
        let mut body = Vec::with_capacity(ver.len() + alg_id.len() + priv_oct.len());
        body.extend_from_slice(&ver);
        body.extend_from_slice(&alg_id);
        body.extend_from_slice(&priv_oct);
        return Ok(der_tlv(0x30, &body));
    }
    if let Some(coid) = curve_oid(alg_or_curve) {
        let canonical_pub = if pub_bytes.is_empty() {
            ec_public_from_private(alg_or_curve, priv_bytes)?
        } else {
            ec_validate_public_point(alg_or_curve, pub_bytes)?
        };
        let mut ec_priv_body = Vec::new();
        ec_priv_body.extend_from_slice(&der_tlv(0x02, &[0x01])); // version = 1
        ec_priv_body.extend_from_slice(&der_tlv(0x04, priv_bytes));
        ec_priv_body.extend_from_slice(&der_tlv(0xa1, &der_bit_string(&canonical_pub)));
        let ec_priv = der_tlv(0x30, &ec_priv_body);

        let ver = der_tlv(0x02, &[0x00]);
        let mut alg_body = Vec::new();
        alg_body.extend_from_slice(&der_tlv(0x06, OID_EC_PUBLIC_KEY));
        alg_body.extend_from_slice(&der_tlv(0x06, coid));
        let alg_id = der_tlv(0x30, &alg_body);
        let priv_oct = der_tlv(0x04, &ec_priv);

        let mut body = Vec::with_capacity(ver.len() + alg_id.len() + priv_oct.len());
        body.extend_from_slice(&ver);
        body.extend_from_slice(&alg_id);
        body.extend_from_slice(&priv_oct);
        return Ok(der_tlv(0x30, &body));
    }
    Err("unsupported algorithm for PKCS#8")
}

pub fn decode_pkcs8(alg_or_curve: &str, der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let (pki, trailing) = der_expect(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after PKCS#8");
    }
    let (ver, rest) = der_expect(pki, 0x02)?;
    let version = match ver {
        [0x00] => 0u8,
        [0x01] => 1u8,
        _ => return Err("unsupported PKCS#8 version"),
    };
    let (alg_id, rest) = der_expect(rest, 0x30)?;
    let (priv_oct, mut outer_rest) = der_expect(rest, 0x04)?;

    // Optional [0] attributes
    if !outer_rest.is_empty() && outer_rest[0] == 0xa0 {
        let (_, r) = der_expect(outer_rest, 0xa0)?;
        outer_rest = r;
    }
    // Optional [1] IMPLICIT BIT STRING publicKey (only valid when version == 1)
    let mut outer_pub: Option<&[u8]> = None;
    if !outer_rest.is_empty() {
        if version != 1 || outer_rest[0] != 0x81 {
            return Err("unexpected trailing field in PKCS#8");
        }
        let (bs, r) = der_expect(outer_rest, 0x81)?;
        if !r.is_empty() || bs.is_empty() || bs[0] != 0x00 {
            return Err("invalid PKCS#8 v2 publicKey");
        }
        outer_pub = Some(&bs[1..]);
    }

    if let Some(expected_oid) = okp_oid(alg_or_curve) {
        let key_len = okp_key_len(alg_or_curve).unwrap_or(32);
        let (oid, alg_rest) = der_expect(alg_id, 0x06)?;
        if !alg_rest.is_empty() || oid != expected_oid {
            return Err("PKCS#8 AlgorithmIdentifier does not match OKP algorithm");
        }
        let (raw_priv, inner_rest) = der_expect(priv_oct, 0x04)?;
        if !inner_rest.is_empty() || raw_priv.len() != key_len {
            return Err("OKP PKCS#8 private key has invalid length");
        }
        let derived_pub = okp_public_from_private(alg_or_curve, raw_priv)?;
        if let Some(opub) = outer_pub {
            if opub != derived_pub.as_slice() {
                return Err("OKP PKCS#8 public key does not match private key");
            }
        }
        return Ok((raw_priv.to_vec(), derived_pub));
    }

    if let Some(expected_coid) = curve_oid(alg_or_curve) {
        let (oid, alg_rest) = der_expect(alg_id, 0x06)?;
        if oid != OID_EC_PUBLIC_KEY {
            return Err("PKCS#8 AlgorithmIdentifier is not id-ecPublicKey");
        }
        let (coid, alg_rest2) = der_expect(alg_rest, 0x06)?;
        if !alg_rest2.is_empty() || coid != expected_coid {
            return Err("PKCS#8 curve OID does not match namedCurve");
        }
        let (ec_priv, inner_trail) = der_expect(priv_oct, 0x30)?;
        if !inner_trail.is_empty() {
            return Err("trailing bytes after ECPrivateKey");
        }
        let (ec_ver, ec_rest) = der_expect(ec_priv, 0x02)?;
        if ec_ver != [0x01] {
            return Err("ECPrivateKey version must be 1");
        }
        let (d_bytes, mut ec_rest) = der_expect(ec_rest, 0x04)?;
        let derived_pub = ec_public_from_private(alg_or_curve, d_bytes)?;
        // Optional [0] EXPLICIT parameters (namedCurve OID)
        if !ec_rest.is_empty() && ec_rest[0] == 0xa0 {
            let (params, r) = der_expect(ec_rest, 0xa0)?;
            let (inner_coid, p_trail) = der_expect(params, 0x06)?;
            if !p_trail.is_empty() || inner_coid != expected_coid {
                return Err("ECPrivateKey parameters OID mismatch");
            }
            ec_rest = r;
        }
        // Optional [1] EXPLICIT BIT STRING publicKey
        if !ec_rest.is_empty() {
            let (pub_wrap, r) = der_expect(ec_rest, 0xa1)?;
            if !r.is_empty() {
                return Err("trailing bytes in ECPrivateKey");
            }
            let (bs, b_trail) = der_expect(pub_wrap, 0x03)?;
            if !b_trail.is_empty() || bs.is_empty() || bs[0] != 0x00 {
                return Err("invalid ECPrivateKey publicKey BIT STRING");
            }
            let inner_pub = ec_validate_public_point(alg_or_curve, &bs[1..])?;
            if inner_pub != derived_pub {
                return Err("ECPrivateKey publicKey does not match private scalar");
            }
        }
        if let Some(opub) = outer_pub {
            let outer_canonical = ec_validate_public_point(alg_or_curve, opub)?;
            if outer_canonical != derived_pub {
                return Err("PKCS#8 outer publicKey does not match private scalar");
            }
        }
        return Ok((d_bytes.to_vec(), derived_pub));
    }

    Err("unsupported algorithm for PKCS#8")
}

// ---------------------------------------------------------------------------
// Pure-Rust RSA (Dynamic BigUint, Montgomery ModExp, CRT, KeyGen,
// RSAES-OAEP, RSASSA-PSS, RSASSA-PKCS1-v1_5, SPKI/PKCS#8 DER, JWK validation)
// ---------------------------------------------------------------------------

const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// First 167 odd primes (3..=997) for fast prime-candidate sieving.
#[rustfmt::skip]
const SMALL_PRIMES: [u32; 167] = [
      3,   5,   7,  11,  13,  17,  19,  23,  29,  31,  37,  41,  43,  47,  53,  59,
     61,  67,  71,  73,  79,  83,  89,  97, 101, 103, 107, 109, 113, 127, 131, 137,
    139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193, 197, 199, 211, 223, 227,
    229, 233, 239, 241, 251, 257, 263, 269, 271, 277, 281, 283, 293, 307, 311, 313,
    317, 331, 337, 347, 349, 353, 359, 367, 373, 379, 383, 389, 397, 401, 409, 419,
    421, 431, 433, 439, 443, 449, 457, 461, 463, 467, 479, 487, 491, 499, 503, 509,
    521, 523, 541, 547, 557, 563, 569, 571, 577, 587, 593, 599, 601, 607, 613, 617,
    619, 631, 641, 643, 647, 653, 659, 661, 673, 677, 683, 691, 701, 709, 719, 727,
    733, 739, 743, 751, 757, 761, 769, 773, 787, 797, 809, 811, 821, 823, 827, 829,
    839, 853, 857, 859, 863, 877, 881, 883, 887, 907, 911, 919, 929, 937, 941, 947,
    953, 967, 971, 977, 983, 991, 997,
];

/// Dynamic-width unsigned integer stored in little-endian 64-bit limbs.
/// Invariant: no trailing zero limbs (`0` is represented by an empty `Vec`).
#[derive(Clone, PartialEq, Eq, Debug)]
struct BigUint {
    limbs: Vec<u64>,
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.limbs.len().cmp(&other.limbs.len()).then_with(|| {
            for (a, b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                match a.cmp(b) {
                    std::cmp::Ordering::Equal => continue,
                    ord => return ord,
                }
            }
            std::cmp::Ordering::Equal
        })
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl BigUint {
    fn zero() -> Self {
        BigUint { limbs: Vec::new() }
    }

    fn one() -> Self {
        BigUint { limbs: vec![1] }
    }

    fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else {
            BigUint { limbs: vec![v] }
        }
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn is_one(&self) -> bool {
        self.limbs.len() == 1 && self.limbs[0] == 1
    }

    fn is_odd(&self) -> bool {
        self.limbs.first().is_some_and(|&x| (x & 1) != 0)
    }

    fn is_even(&self) -> bool {
        !self.is_odd()
    }

    fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize),
        }
    }

    fn bit(&self, idx: usize) -> bool {
        let limb = idx / 64;
        if limb >= self.limbs.len() {
            return false;
        }
        ((self.limbs[limb] >> (idx % 64)) & 1) != 0
    }

    fn trailing_zeros(&self) -> usize {
        for (i, &w) in self.limbs.iter().enumerate() {
            if w != 0 {
                return i * 64 + w.trailing_zeros() as usize;
            }
        }
        0
    }

    fn from_be_bytes(bytes: &[u8]) -> Self {
        let first_nz = bytes.iter().position(|&b| b != 0);
        let Some(start) = first_nz else {
            return Self::zero();
        };
        let slice = &bytes[start..];
        let n = slice.len();
        let num_limbs = n.div_ceil(8);
        let mut limbs = vec![0u64; num_limbs];
        for (idx, &b) in slice.iter().enumerate() {
            let pos = n - 1 - idx;
            limbs[pos / 8] |= (b as u64) << ((pos % 8) * 8);
        }
        let mut out = BigUint { limbs };
        out.normalize();
        out
    }

    /// Minimal big-endian byte representation (returns `[0]` for zero).
    fn to_be_bytes(&self) -> Vec<u8> {
        if self.is_zero() {
            return vec![0];
        }
        let byte_len = self.bit_len().div_ceil(8);
        let mut out = vec![0u8; byte_len];
        for pos in 0..byte_len {
            let limb = pos / 8;
            let byte = ((self.limbs[limb] >> ((pos % 8) * 8)) & 0xff) as u8;
            out[byte_len - 1 - pos] = byte;
        }
        out
    }

    /// Fixed-length big-endian byte representation (RFC 8017 I2OSP).
    fn to_be_bytes_padded(&self, len: usize) -> Result<Vec<u8>, &'static str> {
        if self.bit_len() > len * 8 {
            return Err("integer too large for output length");
        }
        let mut out = vec![0u8; len];
        let max_bytes = self.limbs.len() * 8;
        let copy_bytes = len.min(max_bytes);
        for pos in 0..copy_bytes {
            let limb = pos / 8;
            let byte = ((self.limbs[limb] >> ((pos % 8) * 8)) & 0xff) as u8;
            out[len - 1 - pos] = byte;
        }
        Ok(out)
    }

    fn add(&self, other: &Self) -> Self {
        let n = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u128;
        for i in 0..n {
            let a = self.limbs.get(i).copied().unwrap_or(0) as u128;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u128;
            let sum = a + b + carry;
            out.push(sum as u64);
            carry = sum >> 64;
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        let mut res = BigUint { limbs: out };
        res.normalize();
        res
    }

    fn add_u64(&self, v: u64) -> Self {
        if v == 0 {
            return self.clone();
        }
        if self.is_zero() {
            return Self::from_u64(v);
        }
        let mut out = self.limbs.clone();
        let mut carry = v as u128;
        for w in &mut out {
            let sum = (*w as u128) + carry;
            *w = sum as u64;
            carry = sum >> 64;
            if carry == 0 {
                break;
            }
        }
        if carry != 0 {
            out.push(carry as u64);
        }
        BigUint { limbs: out }
    }

    /// Computes `self - other`, assuming `self >= other`.
    fn sub(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0u128;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as u128;
            let b = (other.limbs.get(i).copied().unwrap_or(0) as u128) + borrow;
            if a >= b {
                out.push((a - b) as u64);
                borrow = 0;
            } else {
                out.push(((1u128 << 64) + a - b) as u64);
                borrow = 1;
            }
        }
        let mut res = BigUint { limbs: out };
        res.normalize();
        res
    }

    fn sub_u64(&self, v: u64) -> Self {
        self.sub(&Self::from_u64(v))
    }

    fn shl(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let limb_shift = bits / 64;
        let bit_shift = bits % 64;
        let mut out = vec![0u64; limb_shift + self.limbs.len() + if bit_shift > 0 { 1 } else { 0 }];
        if bit_shift == 0 {
            out[limb_shift..limb_shift + self.limbs.len()].copy_from_slice(&self.limbs);
        } else {
            let mut carry = 0u64;
            for (i, &w) in self.limbs.iter().enumerate() {
                out[limb_shift + i] = (w << bit_shift) | carry;
                carry = w >> (64 - bit_shift);
            }
            if carry != 0 {
                out[limb_shift + self.limbs.len()] = carry;
            }
        }
        let mut res = BigUint { limbs: out };
        res.normalize();
        res
    }

    fn shr(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let limb_shift = bits / 64;
        if limb_shift >= self.limbs.len() {
            return Self::zero();
        }
        let bit_shift = bits % 64;
        let new_len = self.limbs.len() - limb_shift;
        let mut out = vec![0u64; new_len];
        if bit_shift == 0 {
            out.copy_from_slice(&self.limbs[limb_shift..]);
        } else {
            for i in 0..new_len {
                let lo = self.limbs[limb_shift + i] >> bit_shift;
                let hi = if limb_shift + i + 1 < self.limbs.len() {
                    self.limbs[limb_shift + i + 1] << (64 - bit_shift)
                } else {
                    0
                };
                out[i] = lo | hi;
            }
        }
        let mut res = BigUint { limbs: out };
        res.normalize();
        res
    }

    fn shr1_in_place(&mut self) {
        let len = self.limbs.len();
        for i in 0..len {
            let lo = self.limbs[i] >> 1;
            let hi = if i + 1 < len { self.limbs[i + 1] << 63 } else { 0 };
            self.limbs[i] = lo | hi;
        }
        self.normalize();
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a_u64) in self.limbs.iter().enumerate() {
            let a = a_u64 as u128;
            let mut carry = 0u128;
            for (j, &b_u64) in other.limbs.iter().enumerate() {
                let prod = (out[i + j] as u128) + a * (b_u64 as u128) + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + other.limbs.len()] = carry as u64;
        }
        let mut res = BigUint { limbs: out };
        res.normalize();
        res
    }

    fn rem_u32(&self, d: u32) -> u32 {
        let d128 = d as u128;
        let mut rem = 0u128;
        for &w in self.limbs.iter().rev() {
            rem = ((rem << 64) | (w as u128)) % d128;
        }
        rem as u32
    }

    fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        debug_assert!(!divisor.is_zero());
        if self < divisor {
            return (Self::zero(), self.clone());
        }
        if divisor.is_one() {
            return (self.clone(), Self::zero());
        }
        let n_bits = self.bit_len();
        let d_bits = divisor.bit_len();
        let shift = n_bits - d_bits;
        let mut q = vec![0u64; (shift / 64) + 1];
        let mut r = self.clone();
        let mut d = divisor.shl(shift);
        for i in (0..=shift).rev() {
            if r >= d {
                r = r.sub(&d);
                q[i / 64] |= 1u64 << (i % 64);
            }
            d.shr1_in_place();
        }
        let mut quo = BigUint { limbs: q };
        quo.normalize();
        (quo, r)
    }

    fn rem(&self, divisor: &Self) -> Self {
        self.div_rem(divisor).1
    }

    fn gcd(a: &Self, b: &Self) -> Self {
        let mut x = a.clone();
        let mut y = b.clone();
        while !y.is_zero() {
            let r = x.rem(&y);
            x = y;
            y = r;
        }
        x
    }

    /// Computes `a^{-1} mod m` via the Extended Euclidean Algorithm, or `None` if `gcd(a, m) != 1`.
    fn mod_inv(a: &Self, m: &Self) -> Option<Self> {
        if m.is_zero() || m.is_one() {
            return None;
        }
        let mut old_r = m.clone();
        let mut r = a.rem(m);
        if r.is_zero() {
            return None;
        }
        let mut old_t = Self::zero();
        let mut t = Self::one();
        let mut old_neg = true;
        let mut neg = false;
        while !r.is_zero() {
            let (q, new_r) = old_r.div_rem(&r);
            let new_t = old_t.add(&q.mul(&t));
            let new_neg = old_neg;
            old_r = r;
            r = new_r;
            old_t = t;
            t = new_t;
            old_neg = neg;
            neg = new_neg;
        }
        if !old_r.is_one() {
            return None;
        }
        let reduced = old_t.rem(m);
        if old_neg && !reduced.is_zero() {
            Some(m.sub(&reduced))
        } else {
            Some(reduced)
        }
    }
}

/// Dynamic-width Montgomery modular arithmetic context for any odd modulus `m > 1`.
struct DynMontCtx {
    k: usize,
    m: Vec<u64>,
    m_big: BigUint,
    n0_inv: u64,
    r: Vec<u64>,
    r2: Vec<u64>,
}

impl DynMontCtx {
    fn new(m_big: &BigUint) -> Self {
        debug_assert!(m_big.is_odd() && !m_big.is_one());
        let k = m_big.limbs.len();
        let m = m_big.limbs.clone();
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(inv)));
        }
        let n0_inv = inv.wrapping_neg();

        let r_big = BigUint::one().shl(64 * k).rem(m_big);
        let r2_big = r_big.mul(&r_big).rem(m_big);
        let mut r = vec![0u64; k];
        r[..r_big.limbs.len()].copy_from_slice(&r_big.limbs);
        let mut r2 = vec![0u64; k];
        r2[..r2_big.limbs.len()].copy_from_slice(&r2_big.limbs);

        DynMontCtx {
            k,
            m,
            m_big: m_big.clone(),
            n0_inv,
            r,
            r2,
        }
    }

    fn slice_ge(a: &[u64], b: &[u64]) -> bool {
        for i in (0..a.len()).rev() {
            if a[i] != b[i] {
                return a[i] > b[i];
            }
        }
        true
    }

    /// CIOS Montgomery multiplication: `out = a * b * R^{-1} mod m`.
    /// `t` must be a scratch buffer of length `self.k + 2`.
    fn mont_mul(&self, a: &[u64], b: &[u64], out: &mut [u64], t: &mut [u64]) {
        let k = self.k;
        t[..k + 2].fill(0);
        for &ai_u64 in &a[..k] {
            let ai = ai_u64 as u128;
            let mut carry = 0u128;
            for j in 0..k {
                let sum = (t[j] as u128) + ai * (b[j] as u128) + carry;
                t[j] = sum as u64;
                carry = sum >> 64;
            }
            let sum = (t[k] as u128) + carry;
            t[k] = sum as u64;
            t[k + 1] = (sum >> 64) as u64;

            let u = t[0].wrapping_mul(self.n0_inv) as u128;
            let sum0 = (t[0] as u128) + u * (self.m[0] as u128);
            let mut carry = sum0 >> 64;
            for j in 1..k {
                let sum = (t[j] as u128) + u * (self.m[j] as u128) + carry;
                t[j - 1] = sum as u64;
                carry = sum >> 64;
            }
            let sum = (t[k] as u128) + carry;
            t[k - 1] = sum as u64;
            t[k] = t[k + 1] + ((sum >> 64) as u64);
            t[k + 1] = 0;
        }
        if t[k] != 0 || Self::slice_ge(&t[..k], &self.m) {
            let mut borrow = 0u128;
            for j in 0..k {
                let tj = t[j] as u128;
                let mj = (self.m[j] as u128) + borrow;
                if tj >= mj {
                    out[j] = (tj - mj) as u64;
                    borrow = 0;
                } else {
                    out[j] = ((1u128 << 64) + tj - mj) as u64;
                    borrow = 1;
                }
            }
        } else {
            out[..k].copy_from_slice(&t[..k]);
        }
    }

    fn mod_pow(&self, base: &BigUint, exp: &BigUint) -> BigUint {
        if exp.is_zero() {
            return BigUint::one();
        }
        let base_red = if base >= &self.m_big {
            base.rem(&self.m_big)
        } else {
            base.clone()
        };
        if base_red.is_zero() {
            return BigUint::zero();
        }
        let k = self.k;
        let mut t = vec![0u64; k + 2];
        let mut base_limbs = vec![0u64; k];
        base_limbs[..base_red.limbs.len()].copy_from_slice(&base_red.limbs);

        let mut b_mont = vec![0u64; k];
        self.mont_mul(&base_limbs, &self.r2, &mut b_mont, &mut t);

        let mut acc = self.r.clone();
        let mut tmp = vec![0u64; k];
        let exp_bits = exp.bit_len();

        if exp_bits <= 32 {
            for bit in (0..exp_bits).rev() {
                self.mont_mul(&acc, &acc, &mut tmp, &mut t);
                std::mem::swap(&mut acc, &mut tmp);
                if exp.bit(bit) {
                    self.mont_mul(&acc, &b_mont, &mut tmp, &mut t);
                    std::mem::swap(&mut acc, &mut tmp);
                }
            }
        } else {
            // 4-bit fixed window exponentiation.
            let mut table: Vec<Vec<u64>> = Vec::with_capacity(16);
            table.push(self.r.clone());
            table.push(b_mont.clone());
            for i in 2..16 {
                let mut next = vec![0u64; k];
                self.mont_mul(&table[i - 1], &b_mont, &mut next, &mut t);
                table.push(next);
            }
            let top_win = (exp_bits - 1) / 4;
            for w in (0..=top_win).rev() {
                if w < top_win {
                    for _ in 0..4 {
                        self.mont_mul(&acc, &acc, &mut tmp, &mut t);
                        std::mem::swap(&mut acc, &mut tmp);
                    }
                }
                let base_bit = w * 4;
                let mut nib = 0usize;
                for j in 0..4 {
                    if exp.bit(base_bit + j) {
                        nib |= 1 << j;
                    }
                }
                if nib != 0 {
                    self.mont_mul(&acc, &table[nib], &mut tmp, &mut t);
                    std::mem::swap(&mut acc, &mut tmp);
                }
            }
        }

        let mut one_limbs = vec![0u64; k];
        one_limbs[0] = 1;
        let mut res_limbs = vec![0u64; k];
        self.mont_mul(&acc, &one_limbs, &mut res_limbs, &mut t);
        let mut out = BigUint { limbs: res_limbs };
        out.normalize();
        out
    }

    fn square_mod(&self, a: &BigUint) -> BigUint {
        let k = self.k;
        let mut t = vec![0u64; k + 2];
        let mut a_limbs = vec![0u64; k];
        a_limbs[..a.limbs.len()].copy_from_slice(&a.limbs);
        let mut a_mont = vec![0u64; k];
        self.mont_mul(&a_limbs, &self.r2, &mut a_mont, &mut t);
        let mut sq_mont = vec![0u64; k];
        self.mont_mul(&a_mont, &a_mont, &mut sq_mont, &mut t);
        let mut one_limbs = vec![0u64; k];
        one_limbs[0] = 1;
        let mut res = vec![0u64; k];
        self.mont_mul(&sq_mont, &one_limbs, &mut res, &mut t);
        let mut out = BigUint { limbs: res };
        out.normalize();
        out
    }
}

fn is_probable_prime(n: &BigUint, rounds: usize) -> Result<bool, &'static str> {
    if n.bit_len() < 2 {
        return Ok(false);
    }
    if n.limbs.len() == 1 && (n.limbs[0] == 2 || n.limbs[0] == 3) {
        return Ok(true);
    }
    if n.is_even() {
        return Ok(false);
    }
    let n_minus_1 = n.sub_u64(1);
    let n_minus_3 = n.sub_u64(3);
    let s = n_minus_1.trailing_zeros();
    let d = n_minus_1.shr(s);
    let ctx = DynMontCtx::new(n);
    let one = BigUint::one();
    let byte_len = n.bit_len().div_ceil(8);
    let mut rand_buf = vec![0u8; byte_len];

    for round in 0..rounds {
        let a = if round == 0 {
            BigUint::from_u64(2)
        } else {
            fill_random(&mut rand_buf)?;
            BigUint::from_be_bytes(&rand_buf).rem(&n_minus_3).add_u64(2)
        };
        let mut x = ctx.mod_pow(&a, &d);
        if x == one || x == n_minus_1 {
            continue;
        }
        let mut witness = true;
        for _ in 1..s {
            x = ctx.square_mod(&x);
            if x == n_minus_1 {
                witness = false;
                break;
            }
            if x == one {
                return Ok(false);
            }
        }
        if witness {
            return Ok(false);
        }
    }
    Ok(true)
}

fn generate_rsa_prime(bits: usize, e: &BigUint) -> Result<BigUint, &'static str> {
    let byte_len = bits.div_ceil(8);
    let top_bit_in_byte = (bits - 1) % 8;
    let e_u32 = if e.limbs.len() == 1 && e.limbs[0] <= u32::MAX as u64 {
        Some(e.limbs[0] as u32)
    } else {
        None
    };
    let mut buf = vec![0u8; byte_len];
    let mut rems = [0u32; SMALL_PRIMES.len()];

    loop {
        fill_random(&mut buf)?;
        // Mask unused high bits in the top byte and set top two bits so p*q has exact bit_len.
        let top_mask = if top_bit_in_byte == 7 {
            0xffu8
        } else {
            (1u8 << (top_bit_in_byte + 1)) - 1
        };
        buf[0] &= top_mask;
        buf[0] |= 1u8 << top_bit_in_byte;
        if top_bit_in_byte >= 1 {
            buf[0] |= 1u8 << (top_bit_in_byte - 1);
        } else if byte_len >= 2 {
            buf[1] |= 0x80;
        }
        buf[byte_len - 1] |= 1; // ensure odd

        let base = BigUint::from_be_bytes(&buf);
        for (i, &p) in SMALL_PRIMES.iter().enumerate() {
            rems[i] = base.rem_u32(p);
        }

        for delta in (0u32..4096).step_by(2) {
            let mut divisible = false;
            for (i, &p) in SMALL_PRIMES.iter().enumerate() {
                if (rems[i] + delta) % p == 0 {
                    divisible = true;
                    break;
                }
            }
            if divisible {
                continue;
            }
            let cand = base.add_u64(delta as u64);
            if cand.bit_len() != bits {
                break;
            }
            let coprime = if let Some(eu) = e_u32 {
                cand.rem_u32(eu) != 1
            } else {
                BigUint::gcd(&cand.sub_u64(1), e).is_one()
            };
            if !coprime {
                continue;
            }
            if is_probable_prime(&cand, 8)? {
                return Ok(cand);
            }
        }
    }
}

/// RSA private key components as minimal big-endian byte vectors (no leading zeros).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsaPrivateKey {
    pub n: Vec<u8>,
    pub e: Vec<u8>,
    pub d: Vec<u8>,
    pub p: Vec<u8>,
    pub q: Vec<u8>,
    pub dp: Vec<u8>,
    pub dq: Vec<u8>,
    pub qi: Vec<u8>,
}

/// Generate an RSA keypair with `modulus_bits` and `public_exponent` (big-endian bytes).
pub fn rsa_generate_keypair(
    modulus_bits: usize,
    public_exponent: &[u8],
) -> Result<RsaPrivateKey, &'static str> {
    if !(256..=8192).contains(&modulus_bits) {
        return Err("RSA modulusLength must be between 256 and 8192 bits");
    }
    let e = BigUint::from_be_bytes(public_exponent);
    if e.bit_len() < 2 || e.is_even() || e.bit_len() >= modulus_bits / 2 {
        return Err("invalid RSA publicExponent");
    }
    let p_bits = (modulus_bits + 1) / 2;
    let q_bits = modulus_bits - p_bits;

    loop {
        let mut p = generate_rsa_prime(p_bits, &e)?;
        let mut q = generate_rsa_prime(q_bits, &e)?;
        if p == q {
            continue;
        }
        if p < q {
            std::mem::swap(&mut p, &mut q);
        }
        let n = p.mul(&q);
        if n.bit_len() != modulus_bits {
            continue;
        }
        let p1 = p.sub_u64(1);
        let q1 = q.sub_u64(1);
        let g = BigUint::gcd(&p1, &q1);
        let lambda = p1.div_rem(&g).0.mul(&q1);
        let Some(d) = BigUint::mod_inv(&e, &lambda) else {
            continue;
        };
        let dp = d.rem(&p1);
        let dq = d.rem(&q1);
        let Some(qi) = BigUint::mod_inv(&q, &p) else {
            continue;
        };
        return Ok(RsaPrivateKey {
            n: n.to_be_bytes(),
            e: e.to_be_bytes(),
            d: d.to_be_bytes(),
            p: p.to_be_bytes(),
            q: q.to_be_bytes(),
            dp: dp.to_be_bytes(),
            dq: dq.to_be_bytes(),
            qi: qi.to_be_bytes(),
        });
    }
}

/// Validate RSA public key `(n, e)` and return canonical minimal big-endian bytes.
pub fn rsa_validate_public_key(n_bytes: &[u8], e_bytes: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let n = BigUint::from_be_bytes(n_bytes);
    let e = BigUint::from_be_bytes(e_bytes);
    if n.bit_len() < 16 || n.is_even() {
        return Err("invalid RSA modulus");
    }
    if e.bit_len() < 2 || e.is_even() || e >= n {
        return Err("invalid RSA public exponent");
    }
    Ok((n.to_be_bytes(), e.to_be_bytes()))
}

/// Validate RSA private key & CRT parameters (RFC 8017 / WebCrypto JWK & PKCS#8).
pub fn rsa_validate_private_key(
    n_bytes: &[u8],
    e_bytes: &[u8],
    d_bytes: &[u8],
    p_bytes: &[u8],
    q_bytes: &[u8],
    dp_bytes: &[u8],
    dq_bytes: &[u8],
    qi_bytes: &[u8],
) -> Result<RsaPrivateKey, &'static str> {
    let (n_can, e_can) = rsa_validate_public_key(n_bytes, e_bytes)?;
    let n = BigUint::from_be_bytes(&n_can);
    let e = BigUint::from_be_bytes(&e_can);
    let d = BigUint::from_be_bytes(d_bytes);
    let p = BigUint::from_be_bytes(p_bytes);
    let q = BigUint::from_be_bytes(q_bytes);
    let dp = BigUint::from_be_bytes(dp_bytes);
    let dq = BigUint::from_be_bytes(dq_bytes);
    let qi = BigUint::from_be_bytes(qi_bytes);

    if p.bit_len() < 2 || p.is_even() || q.bit_len() < 2 || q.is_even() || p == q {
        return Err("invalid RSA prime factors");
    }
    if p.mul(&q) != n {
        return Err("RSA private key p * q != n");
    }
    if d.is_zero() || d >= n {
        return Err("invalid RSA private exponent");
    }
    let p1 = p.sub_u64(1);
    let q1 = q.sub_u64(1);
    let g = BigUint::gcd(&p1, &q1);
    let lambda = p1.div_rem(&g).0.mul(&q1);
    if !e.mul(&d).rem(&lambda).is_one() {
        return Err("RSA private key e * d != 1 mod lcm(p-1, q-1)");
    }
    if dp != d.rem(&p1) {
        return Err("RSA private key dp != d mod (p-1)");
    }
    if dq != d.rem(&q1) {
        return Err("RSA private key dq != d mod (q-1)");
    }
    if qi >= p || !q.mul(&qi).rem(&p).is_one() {
        return Err("RSA private key qi != q^-1 mod p");
    }
    Ok(RsaPrivateKey {
        n: n_can,
        e: e_can,
        d: d.to_be_bytes(),
        p: p.to_be_bytes(),
        q: q.to_be_bytes(),
        dp: dp.to_be_bytes(),
        dq: dq.to_be_bytes(),
        qi: qi.to_be_bytes(),
    })
}

fn rsa_public_op(n: &BigUint, e: &BigUint, m: &BigUint) -> Result<BigUint, &'static str> {
    if m >= n {
        return Err("RSA representative out of range");
    }
    Ok(DynMontCtx::new(n).mod_pow(m, e))
}

fn rsa_private_op(key: &RsaPrivateKey, c: &BigUint) -> Result<BigUint, &'static str> {
    let n = BigUint::from_be_bytes(&key.n);
    if c >= &n {
        return Err("RSA representative out of range");
    }
    let p = BigUint::from_be_bytes(&key.p);
    let q = BigUint::from_be_bytes(&key.q);
    let dp = BigUint::from_be_bytes(&key.dp);
    let dq = BigUint::from_be_bytes(&key.dq);
    let qi = BigUint::from_be_bytes(&key.qi);
    if p.is_odd() && !p.is_one() && q.is_odd() && !q.is_one() {
        let m1 = DynMontCtx::new(&p).mod_pow(&c.rem(&p), &dp);
        let m2 = DynMontCtx::new(&q).mod_pow(&c.rem(&q), &dq);
        let m2_mod_p = m2.rem(&p);
        let diff = if m1 >= m2_mod_p {
            m1.sub(&m2_mod_p)
        } else {
            m1.add(&p).sub(&m2_mod_p)
        };
        let h = qi.mul(&diff).rem(&p);
        Ok(m2.add(&h.mul(&q)))
    } else {
        let d = BigUint::from_be_bytes(&key.d);
        Ok(DynMontCtx::new(&n).mod_pow(c, &d))
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// MGF1 mask generation function (RFC 8017 Appendix B.2.1).
fn mgf1(hash_name: &str, seed: &[u8], mask_len: usize) -> Result<Vec<u8>, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    let mut out = Vec::with_capacity(mask_len + hlen);
    let mut buf = Vec::with_capacity(seed.len() + 4);
    let mut counter = 0u32;
    while out.len() < mask_len {
        buf.clear();
        buf.extend_from_slice(seed);
        buf.extend_from_slice(&counter.to_be_bytes());
        let h = sha_digest(canon, &buf).ok_or("unsupported hash algorithm")?;
        out.extend_from_slice(&h);
        counter = counter.checked_add(1).ok_or("MGF1 mask too long")?;
    }
    out.truncate(mask_len);
    Ok(out)
}

/// RSAES-OAEP encrypt (RFC 8017 §7.1.1).
pub fn rsa_oaep_encrypt(
    hash_name: &str,
    n_bytes: &[u8],
    e_bytes: &[u8],
    label: &[u8],
    message: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    let n = BigUint::from_be_bytes(n_bytes);
    let e = BigUint::from_be_bytes(e_bytes);
    let k = n.bit_len().div_ceil(8);
    if k < 2 * hlen + 2 || message.len() > k - 2 * hlen - 2 {
        return Err("RSA-OAEP message too long for key size");
    }
    let l_hash = sha_digest(canon, label).ok_or("unsupported hash algorithm")?;
    let ps_len = k - message.len() - 2 * hlen - 2;
    let db_len = k - hlen - 1;
    let mut db = Vec::with_capacity(db_len);
    db.extend_from_slice(&l_hash);
    db.resize(hlen + ps_len, 0u8);
    db.push(0x01);
    db.extend_from_slice(message);

    let mut seed = vec![0u8; hlen];
    fill_random(&mut seed)?;

    let db_mask = mgf1(canon, &seed, db_len)?;
    for (d, m) in db.iter_mut().zip(&db_mask) {
        *d ^= *m;
    }
    let seed_mask = mgf1(canon, &db, hlen)?;
    for (s, m) in seed.iter_mut().zip(&seed_mask) {
        *s ^= *m;
    }

    let mut em = Vec::with_capacity(k);
    em.push(0x00);
    em.extend_from_slice(&seed);
    em.extend_from_slice(&db);

    let m = BigUint::from_be_bytes(&em);
    let c = rsa_public_op(&n, &e, &m)?;
    c.to_be_bytes_padded(k)
}

/// RSAES-OAEP decrypt (RFC 8017 §7.1.2).
pub fn rsa_oaep_decrypt(
    hash_name: &str,
    key: &RsaPrivateKey,
    label: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    let n = BigUint::from_be_bytes(&key.n);
    let k = n.bit_len().div_ceil(8);
    if ciphertext.len() != k || k < 2 * hlen + 2 {
        return Err("RSA-OAEP decryption error");
    }
    let c = BigUint::from_be_bytes(ciphertext);
    if c >= n {
        return Err("RSA-OAEP decryption error");
    }
    let m = rsa_private_op(key, &c)?;
    let em = m.to_be_bytes_padded(k).map_err(|_| "RSA-OAEP decryption error")?;
    let l_hash = sha_digest(canon, label).ok_or("unsupported hash algorithm")?;

    let y = em[0];
    let masked_seed = &em[1..1 + hlen];
    let masked_db = &em[1 + hlen..];

    let seed_mask = mgf1(canon, masked_db, hlen)?;
    let mut seed = masked_seed.to_vec();
    for (s, mk) in seed.iter_mut().zip(&seed_mask) {
        *s ^= *mk;
    }
    let db_mask = mgf1(canon, &seed, k - hlen - 1)?;
    let mut db = masked_db.to_vec();
    for (d, mk) in db.iter_mut().zip(&db_mask) {
        *d ^= *mk;
    }

    let mut bad = y;
    for (&a, &b) in db[..hlen].iter().zip(&l_hash) {
        bad |= a ^ b;
    }
    let mut sep_idx = None;
    for (i, &b) in db[hlen..].iter().enumerate() {
        if b == 0x00 {
            continue;
        }
        if b == 0x01 {
            sep_idx = Some(hlen + i);
        } else {
            bad |= 1;
        }
        break;
    }
    let Some(idx) = sep_idx else {
        return Err("RSA-OAEP decryption error");
    };
    if bad != 0 {
        return Err("RSA-OAEP decryption error");
    }
    Ok(db[idx + 1..].to_vec())
}

/// RSASSA-PSS sign (RFC 8017 §8.1.1 & §9.1.1).
pub fn rsa_pss_sign(
    hash_name: &str,
    key: &RsaPrivateKey,
    salt_len: usize,
    message: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    let n = BigUint::from_be_bytes(&key.n);
    let mod_bits = n.bit_len();
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let k = mod_bits.div_ceil(8);

    if salt_len > em_len || em_len < hlen + salt_len + 2 {
        return Err("RSA-PSS saltLength too large for key and hash");
    }
    let m_hash = sha_digest(canon, message).ok_or("unsupported hash algorithm")?;
    let mut salt = vec![0u8; salt_len];
    if salt_len > 0 {
        fill_random(&mut salt)?;
    }

    let mut m_prime = Vec::with_capacity(8 + hlen + salt_len);
    m_prime.extend_from_slice(&[0u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(&salt);
    let h = sha_digest(canon, &m_prime).ok_or("unsupported hash algorithm")?;

    let ps_len = em_len - salt_len - hlen - 2;
    let db_len = em_len - hlen - 1;
    let mut db = Vec::with_capacity(db_len);
    db.resize(ps_len, 0u8);
    db.push(0x01);
    db.extend_from_slice(&salt);

    let db_mask = mgf1(canon, &h, db_len)?;
    for (d, mk) in db.iter_mut().zip(&db_mask) {
        *d ^= *mk;
    }
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }

    let mut em = Vec::with_capacity(em_len);
    em.extend_from_slice(&db);
    em.extend_from_slice(&h);
    em.push(0xbc);

    let m = BigUint::from_be_bytes(&em);
    let s = rsa_private_op(key, &m)?;
    s.to_be_bytes_padded(k)
}

/// RSASSA-PSS verify (RFC 8017 §8.1.2 & §9.1.2).
pub fn rsa_pss_verify(
    hash_name: &str,
    n_bytes: &[u8],
    e_bytes: &[u8],
    salt_len: usize,
    signature: &[u8],
    message: &[u8],
) -> Result<bool, &'static str> {
    let (canon, _, hlen) = hash_params(hash_name)?;
    let n = BigUint::from_be_bytes(n_bytes);
    let e = BigUint::from_be_bytes(e_bytes);
    let mod_bits = n.bit_len();
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let k = mod_bits.div_ceil(8);

    if signature.len() != k {
        return Ok(false);
    }
    let s = BigUint::from_be_bytes(signature);
    if s >= n {
        return Ok(false);
    }
    let m = rsa_public_op(&n, &e, &s)?;
    let Ok(em) = m.to_be_bytes_padded(em_len) else {
        return Ok(false);
    };
    if salt_len > em_len || em_len < hlen + salt_len + 2 {
        return Ok(false);
    }
    if em[em_len - 1] != 0xbc {
        return Ok(false);
    }
    let db_len = em_len - hlen - 1;
    let masked_db = &em[..db_len];
    let h = &em[db_len..em_len - 1];
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 && (masked_db[0] & !(0xffu8 >> unused_bits)) != 0 {
        return Ok(false);
    }
    let db_mask = mgf1(canon, h, db_len)?;
    let mut db = masked_db.to_vec();
    for (d, mk) in db.iter_mut().zip(&db_mask) {
        *d ^= *mk;
    }
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }
    let ps_len = em_len - hlen - salt_len - 2;
    if db[..ps_len].iter().any(|&b| b != 0x00) || db[ps_len] != 0x01 {
        return Ok(false);
    }
    let salt = &db[ps_len + 1..];
    let m_hash = sha_digest(canon, message).ok_or("unsupported hash algorithm")?;
    let mut m_prime = Vec::with_capacity(8 + hlen + salt_len);
    m_prime.extend_from_slice(&[0u8; 8]);
    m_prime.extend_from_slice(&m_hash);
    m_prime.extend_from_slice(salt);
    let h_prime = sha_digest(canon, &m_prime).ok_or("unsupported hash algorithm")?;
    Ok(ct_eq(&h_prime, h))
}

fn pkcs1_digest_info_prefix(canon: &str) -> Result<&'static [u8], &'static str> {
    match canon {
        "SHA-1" => Ok(&[
            0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04,
            0x14,
        ]),
        "SHA-256" => Ok(&[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ]),
        "SHA-384" => Ok(&[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x02, 0x05, 0x00, 0x04, 0x30,
        ]),
        "SHA-512" => Ok(&[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x03, 0x05, 0x00, 0x04, 0x40,
        ]),
        _ => Err("unsupported hash algorithm"),
    }
}

fn emsa_pkcs1_v1_5_encode(hash_name: &str, message: &[u8], em_len: usize) -> Result<Vec<u8>, &'static str> {
    let (canon, _, _) = hash_params(hash_name)?;
    let prefix = pkcs1_digest_info_prefix(canon)?;
    let digest = sha_digest(canon, message).ok_or("unsupported hash algorithm")?;
    let t_len = prefix.len() + digest.len();
    if em_len < t_len + 11 {
        return Err("RSA modulus too short for PKCS#1 v1.5 signature");
    }
    let ps_len = em_len - t_len - 3;
    let mut em = Vec::with_capacity(em_len);
    em.push(0x00);
    em.push(0x01);
    em.resize(2 + ps_len, 0xff);
    em.push(0x00);
    em.extend_from_slice(prefix);
    em.extend_from_slice(&digest);
    Ok(em)
}

/// RSASSA-PKCS1-v1_5 sign (RFC 8017 §8.2.1).
pub fn rsa_pkcs1_sign(
    hash_name: &str,
    key: &RsaPrivateKey,
    message: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let n = BigUint::from_be_bytes(&key.n);
    let k = n.bit_len().div_ceil(8);
    let em = emsa_pkcs1_v1_5_encode(hash_name, message, k)?;
    let m = BigUint::from_be_bytes(&em);
    let s = rsa_private_op(key, &m)?;
    s.to_be_bytes_padded(k)
}

/// RSASSA-PKCS1-v1_5 verify (RFC 8017 §8.2.2).
pub fn rsa_pkcs1_verify(
    hash_name: &str,
    n_bytes: &[u8],
    e_bytes: &[u8],
    signature: &[u8],
    message: &[u8],
) -> Result<bool, &'static str> {
    let n = BigUint::from_be_bytes(n_bytes);
    let e = BigUint::from_be_bytes(e_bytes);
    let k = n.bit_len().div_ceil(8);
    if signature.len() != k {
        return Ok(false);
    }
    let s = BigUint::from_be_bytes(signature);
    if s >= n {
        return Ok(false);
    }
    let m = rsa_public_op(&n, &e, &s)?;
    let Ok(em) = m.to_be_bytes_padded(k) else {
        return Ok(false);
    };
    let Ok(expected) = emsa_pkcs1_v1_5_encode(hash_name, message, k) else {
        return Ok(false);
    };
    Ok(ct_eq(&em, &expected))
}

// ---------------------------------------------------------------------------
// Strict ASN.1 DER SPKI & PKCS#8 encode/decode for RSA (rsaEncryption)
// ---------------------------------------------------------------------------

fn der_uint(be_bytes: &[u8]) -> Vec<u8> {
    let start = be_bytes.iter().position(|&b| b != 0);
    let Some(idx) = start else {
        return der_tlv(0x02, &[0x00]);
    };
    let slice = &be_bytes[idx..];
    if (slice[0] & 0x80) != 0 {
        let mut content = Vec::with_capacity(1 + slice.len());
        content.push(0x00);
        content.extend_from_slice(slice);
        der_tlv(0x02, &content)
    } else {
        der_tlv(0x02, slice)
    }
}

fn der_read_uint<'a>(input: &'a [u8]) -> Result<(Vec<u8>, &'a [u8]), &'static str> {
    let (content, rest) = der_expect(input, 0x02)?;
    if content.is_empty() || (content[0] & 0x80) != 0 {
        return Err("invalid or negative ASN.1 DER INTEGER");
    }
    if content.len() > 1 && content[0] == 0x00 && (content[1] & 0x80) == 0 {
        return Err("non-minimal ASN.1 DER INTEGER");
    }
    let stripped = if content.len() > 1 && content[0] == 0x00 {
        &content[1..]
    } else {
        content
    };
    Ok((stripped.to_vec(), rest))
}

fn rsa_alg_id_der() -> Vec<u8> {
    let mut alg_body = Vec::new();
    alg_body.extend_from_slice(&der_tlv(0x06, OID_RSA_ENCRYPTION));
    alg_body.extend_from_slice(&der_tlv(0x05, &[]));
    der_tlv(0x30, &alg_body)
}

fn check_rsa_alg_id(alg_id: &[u8]) -> Result<(), &'static str> {
    let (oid, alg_rest) = der_expect(alg_id, 0x06)?;
    if oid != OID_RSA_ENCRYPTION {
        return Err("AlgorithmIdentifier is not rsaEncryption");
    }
    let (null_body, alg_rest2) = der_expect(alg_rest, 0x05)?;
    if !null_body.is_empty() || !alg_rest2.is_empty() {
        return Err("rsaEncryption AlgorithmIdentifier parameters must be NULL");
    }
    Ok(())
}

pub fn rsa_encode_spki(n_bytes: &[u8], e_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let (n, e) = rsa_validate_public_key(n_bytes, e_bytes)?;
    let mut pkcs1_body = Vec::new();
    pkcs1_body.extend_from_slice(&der_uint(&n));
    pkcs1_body.extend_from_slice(&der_uint(&e));
    let pkcs1 = der_tlv(0x30, &pkcs1_body);

    let alg_id = rsa_alg_id_der();
    let bs = der_bit_string(&pkcs1);
    let mut body = Vec::with_capacity(alg_id.len() + bs.len());
    body.extend_from_slice(&alg_id);
    body.extend_from_slice(&bs);
    Ok(der_tlv(0x30, &body))
}

pub fn rsa_decode_spki(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let (spki, trailing) = der_expect(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after RSA SPKI");
    }
    let (alg_id, rest) = der_expect(spki, 0x30)?;
    check_rsa_alg_id(alg_id)?;
    let (bit_str, rest) = der_expect(rest, 0x03)?;
    if !rest.is_empty() || bit_str.is_empty() || bit_str[0] != 0x00 {
        return Err("invalid RSA SPKI subjectPublicKey BIT STRING");
    }
    let (rsa_pub, inner_trail) = der_expect(&bit_str[1..], 0x30)?;
    if !inner_trail.is_empty() {
        return Err("trailing bytes after RSAPublicKey");
    }
    let (n, r) = der_read_uint(rsa_pub)?;
    let (e, r) = der_read_uint(r)?;
    if !r.is_empty() {
        return Err("trailing bytes in RSAPublicKey");
    }
    rsa_validate_public_key(&n, &e)
}

pub fn rsa_encode_pkcs8(key: &RsaPrivateKey) -> Result<Vec<u8>, &'static str> {
    let valid = rsa_validate_private_key(
        &key.n, &key.e, &key.d, &key.p, &key.q, &key.dp, &key.dq, &key.qi,
    )?;
    let mut rsa_body = Vec::new();
    rsa_body.extend_from_slice(&der_tlv(0x02, &[0x00])); // version = 0
    rsa_body.extend_from_slice(&der_uint(&valid.n));
    rsa_body.extend_from_slice(&der_uint(&valid.e));
    rsa_body.extend_from_slice(&der_uint(&valid.d));
    rsa_body.extend_from_slice(&der_uint(&valid.p));
    rsa_body.extend_from_slice(&der_uint(&valid.q));
    rsa_body.extend_from_slice(&der_uint(&valid.dp));
    rsa_body.extend_from_slice(&der_uint(&valid.dq));
    rsa_body.extend_from_slice(&der_uint(&valid.qi));
    let pkcs1 = der_tlv(0x30, &rsa_body);

    let ver = der_tlv(0x02, &[0x00]);
    let alg_id = rsa_alg_id_der();
    let priv_oct = der_tlv(0x04, &pkcs1);
    let mut body = Vec::with_capacity(ver.len() + alg_id.len() + priv_oct.len());
    body.extend_from_slice(&ver);
    body.extend_from_slice(&alg_id);
    body.extend_from_slice(&priv_oct);
    Ok(der_tlv(0x30, &body))
}

pub fn rsa_decode_pkcs8(der: &[u8]) -> Result<RsaPrivateKey, &'static str> {
    let (pki, trailing) = der_expect(der, 0x30)?;
    if !trailing.is_empty() {
        return Err("trailing bytes after RSA PKCS#8");
    }
    let (ver, rest) = der_expect(pki, 0x02)?;
    if ver != [0x00] {
        return Err("unsupported RSA PKCS#8 version");
    }
    let (alg_id, rest) = der_expect(rest, 0x30)?;
    check_rsa_alg_id(alg_id)?;
    let (priv_oct, mut outer_rest) = der_expect(rest, 0x04)?;
    if !outer_rest.is_empty() && outer_rest[0] == 0xa0 {
        let (_, r) = der_expect(outer_rest, 0xa0)?;
        outer_rest = r;
    }
    if !outer_rest.is_empty() {
        return Err("unexpected trailing field in RSA PKCS#8");
    }

    let (rsa_priv, inner_trail) = der_expect(priv_oct, 0x30)?;
    if !inner_trail.is_empty() {
        return Err("trailing bytes after RSAPrivateKey");
    }
    let (r_ver, r) = der_expect(rsa_priv, 0x02)?;
    if r_ver != [0x00] {
        return Err("RSAPrivateKey version must be 0");
    }
    let (n, r) = der_read_uint(r)?;
    let (e, r) = der_read_uint(r)?;
    let (d, r) = der_read_uint(r)?;
    let (p, r) = der_read_uint(r)?;
    let (q, r) = der_read_uint(r)?;
    let (dp, r) = der_read_uint(r)?;
    let (dq, r) = der_read_uint(r)?;
    let (qi, r) = der_read_uint(r)?;
    if !r.is_empty() {
        return Err("trailing bytes in RSAPrivateKey");
    }
    rsa_validate_private_key(&n, &e, &d, &p, &q, &dp, &dq, &qi)
}

// ---------------------------------------------------------------------------
// Keccak-p[1600, nr]: SHA-3 (FIPS 202), SHAKE, cSHAKE, KMAC (SP 800-185),
// TurboSHAKE & KangarooTwelve (RFC 9861)
// ---------------------------------------------------------------------------

const KECCAK_RC: [u64; 24] = [
    0x0000_0000_0000_0001, 0x0000_0000_0000_8082, 0x8000_0000_0000_808a, 0x8000_0000_8000_8000,
    0x0000_0000_0000_808b, 0x0000_0000_8000_0001, 0x8000_0000_8000_8081, 0x8000_0000_0000_8009,
    0x0000_0000_0000_008a, 0x0000_0000_0000_0088, 0x0000_0000_8000_8009, 0x0000_0000_8000_000a,
    0x0000_0000_8000_808b, 0x8000_0000_0000_008b, 0x8000_0000_0000_8089, 0x8000_0000_0000_8003,
    0x8000_0000_0000_8002, 0x8000_0000_0000_0080, 0x0000_0000_0000_800a, 0x8000_0000_8000_000a,
    0x8000_0000_8000_8081, 0x8000_0000_0000_8080, 0x0000_0000_8000_0001, 0x8000_0000_8000_8008,
];

const KECCAK_PI: [usize; 24] = [
    10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
];

const KECCAK_ROTL: [u32; 24] = [
    1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
];

fn keccak_p(state: &mut [u64; 25], start_round: usize) {
    for &rc in &KECCAK_RC[start_round..24] {
        // Theta
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                state[x + 5 * y] ^= d;
            }
        }
        // Rho and Pi
        let mut current = state[1];
        for i in 0..24 {
            let j = KECCAK_PI[i];
            let tmp = state[j];
            state[j] = current.rotate_left(KECCAK_ROTL[i]);
            current = tmp;
        }
        // Chi
        for y in (0..25).step_by(5) {
            let t = [state[y], state[y + 1], state[y + 2], state[y + 3], state[y + 4]];
            for x in 0..5 {
                state[y + x] = t[x] ^ ((!t[(x + 1) % 5]) & t[(x + 2) % 5]);
            }
        }
        // Iota
        state[0] ^= rc;
    }
}

fn keccak_sponge(rate: usize, start_round: usize, pad_byte: u8, input: &[u8], out_len: usize) -> Vec<u8> {
    let mut state = [0u64; 25];
    let mut pos = 0usize;
    for &b in input {
        state[pos / 8] ^= (b as u64) << ((pos % 8) * 8);
        pos += 1;
        if pos == rate {
            keccak_p(&mut state, start_round);
            pos = 0;
        }
    }
    // Domain separation / padding byte + final 0x80 bit at rate - 1
    state[pos / 8] ^= (pad_byte as u64) << ((pos % 8) * 8);
    let last = rate - 1;
    state[last / 8] ^= 0x80u64 << ((last % 8) * 8);
    keccak_p(&mut state, start_round);

    let mut out = Vec::with_capacity(out_len);
    let mut remaining = out_len;
    while remaining > 0 {
        let take = remaining.min(rate);
        for i in 0..take {
            out.push(((state[i / 8] >> ((i % 8) * 8)) & 0xff) as u8);
        }
        remaining -= take;
        if remaining > 0 {
            keccak_p(&mut state, start_round);
        }
    }
    out
}

pub fn sha3_digest(name: &str, data: &[u8]) -> Option<Vec<u8>> {
    match name.to_ascii_uppercase().as_str() {
        "SHA3-256" => Some(keccak_sponge(136, 0, 0x06, data, 32)),
        "SHA3-384" => Some(keccak_sponge(104, 0, 0x06, data, 48)),
        "SHA3-512" => Some(keccak_sponge(72, 0, 0x06, data, 64)),
        _ => None,
    }
}

pub fn shake128(data: &[u8], out_len: usize) -> Vec<u8> {
    keccak_sponge(168, 0, 0x1f, data, out_len)
}

pub fn shake256(data: &[u8], out_len: usize) -> Vec<u8> {
    keccak_sponge(136, 0, 0x1f, data, out_len)
}

fn sp800_185_left_encode(x: usize) -> Vec<u8> {
    let mut v = x;
    let mut bytes = Vec::with_capacity(9);
    loop {
        bytes.push((v & 0xff) as u8);
        v >>= 8;
        if v == 0 {
            break;
        }
    }
    bytes.reverse();
    let mut out = Vec::with_capacity(1 + bytes.len());
    out.push(bytes.len() as u8);
    out.extend_from_slice(&bytes);
    out
}

fn sp800_185_right_encode(x: usize) -> Vec<u8> {
    let mut v = x;
    let mut bytes = Vec::with_capacity(9);
    loop {
        bytes.push((v & 0xff) as u8);
        v >>= 8;
        if v == 0 {
            break;
        }
    }
    bytes.reverse();
    let len = bytes.len() as u8;
    bytes.push(len);
    bytes
}

fn sp800_185_encode_string(s: &[u8]) -> Vec<u8> {
    let mut out = sp800_185_left_encode(s.len().saturating_mul(8));
    out.extend_from_slice(s);
    out
}

fn sp800_185_bytepad(x: &[u8], w: usize) -> Vec<u8> {
    let mut out = sp800_185_left_encode(w);
    out.extend_from_slice(x);
    let rem = out.len() % w;
    if rem != 0 {
        out.resize(out.len() + (w - rem), 0);
    }
    out
}

/// NIST SP 800-185 cSHAKE128 / cSHAKE256.
pub fn cshake(
    bits: usize,
    func_name: &[u8],
    custom: &[u8],
    data: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let rate = match bits {
        128 => 168,
        256 => 136,
        _ => return Err("cSHAKE security strength must be 128 or 256"),
    };
    if out_len > MAX_DERIVE_BYTES {
        return Err("cSHAKE output length too large");
    }
    if func_name.is_empty() && custom.is_empty() {
        return Ok(keccak_sponge(rate, 0, 0x1f, data, out_len));
    }
    let mut ns = sp800_185_encode_string(func_name);
    ns.extend_from_slice(&sp800_185_encode_string(custom));
    let prefix = sp800_185_bytepad(&ns, rate);
    let mut full = Vec::with_capacity(prefix.len() + data.len());
    full.extend_from_slice(&prefix);
    full.extend_from_slice(data);
    Ok(keccak_sponge(rate, 0, 0x04, &full, out_len))
}

/// NIST SP 800-185 KMAC128 / KMAC256.
pub fn kmac(
    bits: usize,
    key: &[u8],
    custom: &[u8],
    data: &[u8],
    out_bits: usize,
) -> Result<Vec<u8>, &'static str> {
    let rate = match bits {
        128 => 168,
        256 => 136,
        _ => return Err("KMAC security strength must be 128 or 256"),
    };
    if out_bits % 8 != 0 {
        return Err("KMAC outputLength must be a multiple of 8");
    }
    let out_bytes = out_bits / 8;
    if out_bytes > MAX_DERIVE_BYTES {
        return Err("KMAC outputLength too large");
    }
    let key_pad = sp800_185_bytepad(&sp800_185_encode_string(key), rate);
    let suffix = sp800_185_right_encode(out_bits);
    let mut new_x = Vec::with_capacity(key_pad.len() + data.len() + suffix.len());
    new_x.extend_from_slice(&key_pad);
    new_x.extend_from_slice(data);
    new_x.extend_from_slice(&suffix);
    cshake(bits, b"KMAC", custom, &new_x, out_bytes)
}

/// RFC 9861 TurboSHAKE128 / TurboSHAKE256 (12-round Keccak-p[1600, 12]).
pub fn turboshake(
    bits: usize,
    domain_sep: u8,
    data: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let rate = match bits {
        128 => 168,
        256 => 136,
        _ => return Err("TurboSHAKE security strength must be 128 or 256"),
    };
    if domain_sep == 0x00 || domain_sep > 0x7f {
        return Err("TurboSHAKE domainSeparation must be between 0x01 and 0x7F");
    }
    if out_len > MAX_DERIVE_BYTES {
        return Err("TurboSHAKE output length too large");
    }
    Ok(keccak_sponge(rate, 12, domain_sep, data, out_len))
}

fn kt_length_encode(x: usize) -> Vec<u8> {
    if x == 0 {
        return vec![0x00];
    }
    let mut v = x;
    let mut bytes = Vec::with_capacity(9);
    while v > 0 {
        bytes.push((v & 0xff) as u8);
        v >>= 8;
    }
    bytes.reverse();
    let len = bytes.len() as u8;
    bytes.push(len);
    bytes
}

/// RFC 9861 KangarooTwelve (KT128 / KT256).
pub fn kangarootwelve(
    bits: usize,
    custom: &[u8],
    data: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let cv_len = match bits {
        128 => 32,
        256 => 64,
        _ => return Err("KangarooTwelve security strength must be 128 or 256"),
    };
    if out_len > MAX_DERIVE_BYTES {
        return Err("KangarooTwelve output length too large");
    }
    let c_len_enc = kt_length_encode(custom.len());
    let mut s = Vec::with_capacity(data.len() + custom.len() + c_len_enc.len());
    s.extend_from_slice(data);
    s.extend_from_slice(custom);
    s.extend_from_slice(&c_len_enc);

    const CHUNK: usize = 8192;
    if s.len() <= CHUNK {
        return turboshake(bits, 0x07, &s, out_len);
    }
    let s0 = &s[..CHUNK];
    let rest = &s[CHUNK..];
    let n = rest.len().div_ceil(CHUNK);
    let n_enc = kt_length_encode(n);
    let mut node = Vec::with_capacity(CHUNK + 8 + n * cv_len + n_enc.len() + 2);
    node.extend_from_slice(s0);
    node.extend_from_slice(&[0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for chunk in rest.chunks(CHUNK) {
        let cv = turboshake(bits, 0x0b, chunk, cv_len)?;
        node.extend_from_slice(&cv);
    }
    node.extend_from_slice(&n_enc);
    node.extend_from_slice(&[0xff, 0xff]);
    turboshake(bits, 0x06, &node, out_len)
}

// ---------------------------------------------------------------------------
// ChaCha20-Poly1305 AEAD (RFC 8439)
// ---------------------------------------------------------------------------

#[inline]
fn chacha_quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865;
    state[1] = 0x3320_646e;
    state[2] = 0x7962_2d32;
    state[3] = 0x6b20_6574;
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes(key[4 * i..4 * i + 4].try_into().unwrap());
    }
    state[12] = counter;
    state[13] = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
    state[14] = u32::from_le_bytes(nonce[4..8].try_into().unwrap());
    state[15] = u32::from_le_bytes(nonce[8..12].try_into().unwrap());

    let mut working = state;
    for _ in 0..10 {
        chacha_quarter_round(&mut working, 0, 4, 8, 12);
        chacha_quarter_round(&mut working, 1, 5, 9, 13);
        chacha_quarter_round(&mut working, 2, 6, 10, 14);
        chacha_quarter_round(&mut working, 3, 7, 11, 15);
        chacha_quarter_round(&mut working, 0, 5, 10, 15);
        chacha_quarter_round(&mut working, 1, 6, 11, 12);
        chacha_quarter_round(&mut working, 2, 7, 8, 13);
        chacha_quarter_round(&mut working, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = working[i].wrapping_add(state[i]);
        out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn chacha20_xor(key: &[u8; 32], start_counter: u32, nonce: &[u8; 12], data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    let mut ctr = start_counter;
    for (dst, src) in out.chunks_mut(64).zip(data.chunks(64)) {
        let ks = chacha20_block(key, ctr, nonce);
        for (d, (s, k)) in dst.iter_mut().zip(src.iter().zip(ks.iter())) {
            *d = s ^ k;
        }
        ctr = ctr.wrapping_add(1);
    }
    out
}

fn poly1305_mac(otk: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let r0 = (u32::from_le_bytes(otk[0..4].try_into().unwrap()) as u64) & 0x03ff_ffff;
    let r1 = ((u32::from_le_bytes(otk[3..7].try_into().unwrap()) >> 2) as u64) & 0x03ff_ff03;
    let r2 = ((u32::from_le_bytes(otk[6..10].try_into().unwrap()) >> 4) as u64) & 0x03ff_c0ff;
    let r3 = ((u32::from_le_bytes(otk[9..13].try_into().unwrap()) >> 6) as u64) & 0x03f0_3fff;
    let r4 = ((u32::from_le_bytes(otk[12..16].try_into().unwrap()) >> 8) as u64) & 0x000f_ffff;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u64, 0u64, 0u64, 0u64, 0u64);

    for chunk in msg.chunks(16) {
        let mut block = [0u8; 17];
        block[..chunk.len()].copy_from_slice(chunk);
        block[chunk.len()] = 1;

        h0 += (u32::from_le_bytes(block[0..4].try_into().unwrap()) as u64) & 0x03ff_ffff;
        h1 += ((u32::from_le_bytes(block[3..7].try_into().unwrap()) >> 2) as u64) & 0x03ff_ffff;
        h2 += ((u32::from_le_bytes(block[6..10].try_into().unwrap()) >> 4) as u64) & 0x03ff_ffff;
        h3 += ((u32::from_le_bytes(block[9..13].try_into().unwrap()) >> 6) as u64) & 0x03ff_ffff;
        h4 += ((u32::from_le_bytes(block[12..16].try_into().unwrap()) >> 8) as u64)
            | ((block[16] as u64) << 24);

        let d0 = (h0 as u128) * (r0 as u128)
            + (h1 as u128) * (s4 as u128)
            + (h2 as u128) * (s3 as u128)
            + (h3 as u128) * (s2 as u128)
            + (h4 as u128) * (s1 as u128);
        let mut d1 = (h0 as u128) * (r1 as u128)
            + (h1 as u128) * (r0 as u128)
            + (h2 as u128) * (s4 as u128)
            + (h3 as u128) * (s3 as u128)
            + (h4 as u128) * (s2 as u128);
        let mut d2 = (h0 as u128) * (r2 as u128)
            + (h1 as u128) * (r1 as u128)
            + (h2 as u128) * (r0 as u128)
            + (h3 as u128) * (s4 as u128)
            + (h4 as u128) * (s3 as u128);
        let mut d3 = (h0 as u128) * (r3 as u128)
            + (h1 as u128) * (r2 as u128)
            + (h2 as u128) * (r1 as u128)
            + (h3 as u128) * (r0 as u128)
            + (h4 as u128) * (s4 as u128);
        let mut d4 = (h0 as u128) * (r4 as u128)
            + (h1 as u128) * (r3 as u128)
            + (h2 as u128) * (r2 as u128)
            + (h3 as u128) * (r1 as u128)
            + (h4 as u128) * (r0 as u128);

        let mut c = (d0 >> 26) as u64;
        h0 = (d0 as u64) & 0x03ff_ffff;
        d1 += c as u128;
        c = (d1 >> 26) as u64;
        h1 = (d1 as u64) & 0x03ff_ffff;
        d2 += c as u128;
        c = (d2 >> 26) as u64;
        h2 = (d2 as u64) & 0x03ff_ffff;
        d3 += c as u128;
        c = (d3 >> 26) as u64;
        h3 = (d3 as u64) & 0x03ff_ffff;
        d4 += c as u128;
        c = (d4 >> 26) as u64;
        h4 = (d4 as u64) & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    }

    let mut c = h1 >> 26;
    h1 &= 0x03ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x03ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x03ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x03ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x03ff_ffff;
    h1 += c;

    let mut g0 = h0.wrapping_add(5);
    c = g0 >> 26;
    g0 &= 0x03ff_ffff;
    let mut g1 = h1.wrapping_add(c);
    c = g1 >> 26;
    g1 &= 0x03ff_ffff;
    let mut g2 = h2.wrapping_add(c);
    c = g2 >> 26;
    g2 &= 0x03ff_ffff;
    let mut g3 = h3.wrapping_add(c);
    c = g3 >> 26;
    g3 &= 0x03ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

    let mask = (g4 >> 63).wrapping_sub(1);
    g0 &= mask;
    g1 &= mask;
    g2 &= mask;
    g3 &= mask;
    let g4_m = g4 & mask;
    let nmask = !mask;
    h0 = (h0 & nmask) | g0;
    h1 = (h1 & nmask) | g1;
    h2 = (h2 & nmask) | g2;
    h3 = (h3 & nmask) | g3;
    h4 = (h4 & nmask) | g4_m;

    let f0 = ((h0 | (h1 << 26)) as u32) as u64
        + (u32::from_le_bytes(otk[16..20].try_into().unwrap()) as u64);
    let f1 = (((h1 >> 6) | (h2 << 20)) as u32) as u64
        + (u32::from_le_bytes(otk[20..24].try_into().unwrap()) as u64)
        + (f0 >> 32);
    let f2 = (((h2 >> 12) | (h3 << 14)) as u32) as u64
        + (u32::from_le_bytes(otk[24..28].try_into().unwrap()) as u64)
        + (f1 >> 32);
    let f3 = (((h3 >> 18) | (h4 << 8)) as u32) as u64
        + (u32::from_le_bytes(otk[28..32].try_into().unwrap()) as u64)
        + (f2 >> 32);

    let mut tag = [0u8; 16];
    tag[0..4].copy_from_slice(&(f0 as u32).to_le_bytes());
    tag[4..8].copy_from_slice(&(f1 as u32).to_le_bytes());
    tag[8..12].copy_from_slice(&(f2 as u32).to_le_bytes());
    tag[12..16].copy_from_slice(&(f3 as u32).to_le_bytes());
    tag
}

fn chacha20_poly1305_tag(otk: &[u8; 32], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let aad_pad = (16 - (aad.len() % 16)) % 16;
    let ct_pad = (16 - (ct.len() % 16)) % 16;
    let mut mac_data = Vec::with_capacity(aad.len() + aad_pad + ct.len() + ct_pad + 16);
    mac_data.extend_from_slice(aad);
    mac_data.resize(mac_data.len() + aad_pad, 0);
    mac_data.extend_from_slice(ct);
    mac_data.resize(mac_data.len() + ct_pad, 0);
    mac_data.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac_data.extend_from_slice(&(ct.len() as u64).to_le_bytes());
    poly1305_mac(otk, &mac_data)
}

pub fn chacha20_poly1305_encrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
    tag_bits: usize,
) -> Result<Vec<u8>, &'static str> {
    if key.len() != 32 {
        return Err("ChaCha20-Poly1305 key must be 32 bytes");
    }
    if iv.len() != 12 {
        return Err("ChaCha20-Poly1305 iv must be 12 bytes");
    }
    if tag_bits != 128 {
        return Err("ChaCha20-Poly1305 tagLength must be 128");
    }
    let key_arr: [u8; 32] = key.try_into().unwrap();
    let iv_arr: [u8; 12] = iv.try_into().unwrap();
    let block0 = chacha20_block(&key_arr, 0, &iv_arr);
    let otk: [u8; 32] = block0[..32].try_into().unwrap();
    let mut ct = chacha20_xor(&key_arr, 1, &iv_arr, plaintext);
    let tag = chacha20_poly1305_tag(&otk, aad, &ct);
    ct.extend_from_slice(&tag);
    Ok(ct)
}

pub fn chacha20_poly1305_decrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    input: &[u8],
    tag_bits: usize,
) -> Result<Vec<u8>, &'static str> {
    if key.len() != 32 {
        return Err("ChaCha20-Poly1305 key must be 32 bytes");
    }
    if iv.len() != 12 {
        return Err("ChaCha20-Poly1305 iv must be 12 bytes");
    }
    if tag_bits != 128 {
        return Err("ChaCha20-Poly1305 tagLength must be 128");
    }
    if input.len() < 16 {
        return Err("ChaCha20-Poly1305 ciphertext shorter than tag");
    }
    let (ct, provided_tag) = input.split_at(input.len() - 16);
    let key_arr: [u8; 32] = key.try_into().unwrap();
    let iv_arr: [u8; 12] = iv.try_into().unwrap();
    let block0 = chacha20_block(&key_arr, 0, &iv_arr);
    let otk: [u8; 32] = block0[..32].try_into().unwrap();
    let expected_tag = chacha20_poly1305_tag(&otk, aad, ct);
    if !ct_eq(&expected_tag, provided_tag) {
        return Err("ChaCha20-Poly1305 authentication failed");
    }
    Ok(chacha20_xor(&key_arr, 1, &iv_arr, ct))
}

// ---------------------------------------------------------------------------
// AES-OCB AEAD (RFC 7253)
// ---------------------------------------------------------------------------

fn ocb_double(b: [u8; 16]) -> [u8; 16] {
    let msb = b[0] >> 7;
    let mut out = [0u8; 16];
    for i in 0..15 {
        out[i] = (b[i] << 1) | (b[i + 1] >> 7);
    }
    out[15] = (b[15] << 1) ^ (msb * 0x87);
    out
}

fn ocb_l_i(l_dollar: [u8; 16], i: usize) -> [u8; 16] {
    let mut cur = ocb_double(l_dollar); // L_0
    let tz = i.trailing_zeros();
    for _ in 0..tz {
        cur = ocb_double(cur);
    }
    cur
}

fn ocb_init_offset(aes: &AesKey, iv: &[u8], tag_bits: usize) -> [u8; 16] {
    let mut nonce = [0u8; 16];
    nonce[0] = ((tag_bits % 128) as u8) << 1;
    nonce[15 - iv.len()] |= 1;
    nonce[16 - iv.len()..16].copy_from_slice(iv);
    let bottom = (nonce[15] & 0x3f) as usize;
    let mut top = nonce;
    top[15] &= 0xc0;
    let ktop = aes.encrypt_block(&top);
    let mut stretch = [0u8; 24];
    stretch[..16].copy_from_slice(&ktop);
    for i in 0..8 {
        stretch[16 + i] = ktop[i] ^ ktop[i + 1];
    }
    let byte_shift = bottom / 8;
    let bit_shift = bottom % 8;
    let mut offset = [0u8; 16];
    for i in 0..16 {
        offset[i] = if bit_shift == 0 {
            stretch[byte_shift + i]
        } else {
            (stretch[byte_shift + i] << bit_shift)
                | (stretch[byte_shift + i + 1] >> (8 - bit_shift))
        };
    }
    offset
}

fn ocb_hash(aes: &AesKey, l_star: [u8; 16], l_dollar: [u8; 16], aad: &[u8]) -> [u8; 16] {
    let mut sum = [0u8; 16];
    let mut offset = [0u8; 16];
    let full = aad.len() / 16;
    for i in 1..=full {
        let li = ocb_l_i(l_dollar, i);
        xor_block(&mut offset, &li);
        let mut blk: [u8; 16] = aad[(i - 1) * 16..i * 16].try_into().unwrap();
        xor_block(&mut blk, &offset);
        let enc = aes.encrypt_block(&blk);
        xor_block(&mut sum, &enc);
    }
    let rem = &aad[full * 16..];
    if !rem.is_empty() {
        xor_block(&mut offset, &l_star);
        let mut blk = [0u8; 16];
        blk[..rem.len()].copy_from_slice(rem);
        blk[rem.len()] = 0x80;
        xor_block(&mut blk, &offset);
        let enc = aes.encrypt_block(&blk);
        xor_block(&mut sum, &enc);
    }
    sum
}

fn valid_ocb_tag_bytes(tag_bits: usize) -> Result<usize, &'static str> {
    match tag_bits {
        64 | 96 | 128 => Ok(tag_bits / 8),
        _ => Err("AES-OCB tagLength must be 64, 96, or 128"),
    }
}

pub fn aes_ocb_encrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
    tag_bits: usize,
) -> Result<Vec<u8>, &'static str> {
    if iv.is_empty() || iv.len() > 15 {
        return Err("AES-OCB iv length must be between 1 and 15 bytes");
    }
    let tag_len = valid_ocb_tag_bytes(tag_bits)?;
    let aes = AesKey::new(key)?;
    let l_star = aes.encrypt_block(&[0u8; 16]);
    let l_dollar = ocb_double(l_star);
    let mut offset = ocb_init_offset(&aes, iv, tag_bits);
    let mut checksum = [0u8; 16];
    let mut out = Vec::with_capacity(plaintext.len() + tag_len);

    let full = plaintext.len() / 16;
    for i in 1..=full {
        let li = ocb_l_i(l_dollar, i);
        xor_block(&mut offset, &li);
        let p_i: [u8; 16] = plaintext[(i - 1) * 16..i * 16].try_into().unwrap();
        let mut x = p_i;
        xor_block(&mut x, &offset);
        let mut c_i = aes.encrypt_block(&x);
        xor_block(&mut c_i, &offset);
        out.extend_from_slice(&c_i);
        xor_block(&mut checksum, &p_i);
    }
    let rem = &plaintext[full * 16..];
    if !rem.is_empty() {
        xor_block(&mut offset, &l_star);
        let pad = aes.encrypt_block(&offset);
        for (j, &pb) in rem.iter().enumerate() {
            out.push(pb ^ pad[j]);
        }
        let mut p_star = [0u8; 16];
        p_star[..rem.len()].copy_from_slice(rem);
        p_star[rem.len()] = 0x80;
        xor_block(&mut checksum, &p_star);
    }
    let mut tag_in = checksum;
    xor_block(&mut tag_in, &offset);
    xor_block(&mut tag_in, &l_dollar);
    let mut tag = aes.encrypt_block(&tag_in);
    let hash_a = ocb_hash(&aes, l_star, l_dollar, aad);
    xor_block(&mut tag, &hash_a);
    out.extend_from_slice(&tag[..tag_len]);
    Ok(out)
}

pub fn aes_ocb_decrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    input: &[u8],
    tag_bits: usize,
) -> Result<Vec<u8>, &'static str> {
    if iv.is_empty() || iv.len() > 15 {
        return Err("AES-OCB iv length must be between 1 and 15 bytes");
    }
    let tag_len = valid_ocb_tag_bytes(tag_bits)?;
    if input.len() < tag_len {
        return Err("AES-OCB ciphertext shorter than tag");
    }
    let (ciphertext, provided_tag) = input.split_at(input.len() - tag_len);
    let aes = AesKey::new(key)?;
    let l_star = aes.encrypt_block(&[0u8; 16]);
    let l_dollar = ocb_double(l_star);
    let mut offset = ocb_init_offset(&aes, iv, tag_bits);
    let mut checksum = [0u8; 16];
    let mut out = Vec::with_capacity(ciphertext.len());

    let full = ciphertext.len() / 16;
    for i in 1..=full {
        let li = ocb_l_i(l_dollar, i);
        xor_block(&mut offset, &li);
        let mut x: [u8; 16] = ciphertext[(i - 1) * 16..i * 16].try_into().unwrap();
        xor_block(&mut x, &offset);
        let mut p_i = aes.decrypt_block(&x);
        xor_block(&mut p_i, &offset);
        out.extend_from_slice(&p_i);
        xor_block(&mut checksum, &p_i);
    }
    let rem = &ciphertext[full * 16..];
    if !rem.is_empty() {
        xor_block(&mut offset, &l_star);
        let pad = aes.encrypt_block(&offset);
        let mut p_star = [0u8; 16];
        for (j, &cb) in rem.iter().enumerate() {
            let pb = cb ^ pad[j];
            out.push(pb);
            p_star[j] = pb;
        }
        p_star[rem.len()] = 0x80;
        xor_block(&mut checksum, &p_star);
    }
    let mut tag_in = checksum;
    xor_block(&mut tag_in, &offset);
    xor_block(&mut tag_in, &l_dollar);
    let mut tag = aes.encrypt_block(&tag_in);
    let hash_a = ocb_hash(&aes, l_star, l_dollar, aad);
    xor_block(&mut tag, &hash_a);
    if !ct_eq(&tag[..tag_len], provided_tag) {
        return Err("AES-OCB authentication failed");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Curve448 / X448 (RFC 7748) and Ed448 (RFC 8032)
// ---------------------------------------------------------------------------

fn curve448_fp() -> ModCtx {
    // p = 2^448 - 2^224 - 1
    ModCtx::new([
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0xffff_fffe_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0,
        0,
    ])
}

fn ed448_fl() -> ModCtx {
    // L = 2^446 - 13818066809895115352007386748515426880336692474882178609894547503885
    ModCtx::new([
        0x2378_c292_ab58_44f3,
        0x216c_c272_8dc5_8f55,
        0xc44e_db49_aed6_3690,
        0xffff_ffff_7cca_23e9,
        0xffff_ffff_ffff_ffff,
        0xffff_ffff_ffff_ffff,
        0x3fff_ffff_ffff_ffff,
        0,
        0,
    ])
}

fn limbs_to_le_bytes_n(a: &Limbs, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for pos in 0..len {
        let limb = pos / 8;
        if limb < NLIMBS {
            out[pos] = ((a[limb] >> ((pos % 8) * 8)) & 0xff) as u8;
        }
    }
    out
}

fn x448_scalar_mult(scalar: &[u8; 56], u_in: &[u8; 56]) -> [u8; 56] {
    let fp = curve448_fp();
    let mut k = *scalar;
    k[0] &= 252;
    k[55] |= 128;

    let x_1 = fp.to_mont(fp.reduce_le_bytes(u_in));
    let mut x_2 = fp.r;
    let mut z_2 = ZERO;
    let mut x_3 = x_1;
    let mut z_3 = fp.r;
    let a24 = fp.from_u64(39081);

    let mut swap: u8 = 0;
    for t in (0..448).rev() {
        let k_t = (k[t / 8] >> (t & 7)) & 1;
        swap ^= k_t;
        if swap != 0 {
            std::mem::swap(&mut x_2, &mut x_3);
            std::mem::swap(&mut z_2, &mut z_3);
        }
        swap = k_t;

        let a = fp.add(x_2, z_2);
        let aa = fp.sqr(a);
        let b = fp.sub(x_2, z_2);
        let bb = fp.sqr(b);
        let e = fp.sub(aa, bb);
        let c = fp.add(x_3, z_3);
        let d = fp.sub(x_3, z_3);
        let da = fp.mul(d, a);
        let cb = fp.mul(c, b);
        x_3 = fp.sqr(fp.add(da, cb));
        z_3 = fp.mul(x_1, fp.sqr(fp.sub(da, cb)));
        x_2 = fp.mul(aa, bb);
        z_2 = fp.mul(e, fp.add(aa, fp.mul(a24, e)));
    }
    if swap != 0 {
        std::mem::swap(&mut x_2, &mut x_3);
        std::mem::swap(&mut z_2, &mut z_3);
    }

    let res = fp.from_mont(fp.mul(x_2, fp.inv(z_2)));
    let v = limbs_to_le_bytes_n(&res, 56);
    v.try_into().unwrap()
}

pub fn x448_public_from_private(priv_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if priv_bytes.len() != 56 {
        return Err("X448 private key must be 56 bytes");
    }
    let scalar: [u8; 56] = priv_bytes.try_into().unwrap();
    let mut base = [0u8; 56];
    base[0] = 5;
    Ok(x448_scalar_mult(&scalar, &base).to_vec())
}

pub fn x448_derive(priv_bytes: &[u8], pub_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if priv_bytes.len() != 56 || pub_bytes.len() != 56 {
        return Err("X448 keys must be 56 bytes");
    }
    let scalar: [u8; 56] = priv_bytes.try_into().unwrap();
    let u_in: [u8; 56] = pub_bytes.try_into().unwrap();
    let secret = x448_scalar_mult(&scalar, &u_in);
    let mut acc = 0u8;
    for &b in &secret {
        acc |= b;
    }
    if acc == 0 {
        return Err("X448 shared secret is all zeros");
    }
    Ok(secret.to_vec())
}

#[derive(Clone, Copy)]
struct Ed448Point {
    x: Limbs,
    y: Limbs,
    z: Limbs,
}

struct Ed448Ctx {
    fp: ModCtx,
    d: Limbs,
    base: Ed448Point,
}

impl Ed448Ctx {
    fn new() -> Self {
        let fp = curve448_fp();
        let d = fp.neg(fp.from_u64(39081));
        let bx = fp.to_mont(limbs_from_hex(
            "4f1970c66bed0ded221d15a622bf36da9e146570470f1767ea6de324a3d3a46412ae1af72ab66511433b80e18b00938e2626a82bc70cc05e",
        ));
        let by = fp.to_mont(limbs_from_hex(
            "693f46716eb6bc248876203756c9c7624bea73736ca3984087789c1e05a0c2d73ad3ff1ce67c39c4fdbd132c4ed7c8ad9808795bf230fa14",
        ));
        let base = Ed448Point { x: bx, y: by, z: fp.r };
        Ed448Ctx { fp, d, base }
    }

    fn identity(&self) -> Ed448Point {
        Ed448Point { x: ZERO, y: self.fp.r, z: self.fp.r }
    }

    fn add(&self, p: Ed448Point, q: Ed448Point) -> Ed448Point {
        let a = self.fp.mul(p.z, q.z);
        let b = self.fp.sqr(a);
        let c = self.fp.mul(p.x, q.x);
        let d = self.fp.mul(p.y, q.y);
        let e = self.fp.mul(self.d, self.fp.mul(c, d));
        let f = self.fp.sub(b, e);
        let g = self.fp.add(b, e);
        let h = self.fp.mul(self.fp.add(p.x, p.y), self.fp.add(q.x, q.y));
        let x3 = self.fp.mul(self.fp.mul(a, f), self.fp.sub(self.fp.sub(h, c), d));
        let y3 = self.fp.mul(self.fp.mul(a, g), self.fp.sub(d, c));
        let z3 = self.fp.mul(f, g);
        Ed448Point { x: x3, y: y3, z: z3 }
    }

    fn double(&self, p: Ed448Point) -> Ed448Point {
        self.add(p, p)
    }

    fn scalar_mul(&self, scalar_le: &[u8; 57], mut p: Ed448Point) -> Ed448Point {
        let mut acc = self.identity();
        for bit in 0..456 {
            if ((scalar_le[bit / 8] >> (bit & 7)) & 1) != 0 {
                acc = self.add(acc, p);
            }
            p = self.double(p);
        }
        acc
    }

    fn eq_point(&self, p: Ed448Point, q: Ed448Point) -> bool {
        let x1z2 = self.fp.mul(p.x, q.z);
        let x2z1 = self.fp.mul(q.x, p.z);
        let y1z2 = self.fp.mul(p.y, q.z);
        let y2z1 = self.fp.mul(q.y, p.z);
        x1z2 == x2z1 && y1z2 == y2z1
    }

    fn is_small_order(&self, p: Ed448Point) -> bool {
        let p4 = self.double(self.double(p));
        self.eq_point(p4, self.identity())
    }

    fn encode_point(&self, p: Ed448Point) -> [u8; 57] {
        let zinv = self.fp.inv(p.z);
        let x = self.fp.from_mont(self.fp.mul(p.x, zinv));
        let y = self.fp.from_mont(self.fp.mul(p.y, zinv));
        let mut out = [0u8; 57];
        let y_bytes = limbs_to_le_bytes_n(&y, 56);
        out[..56].copy_from_slice(&y_bytes);
        out[56] = ((x[0] & 1) as u8) << 7;
        out
    }

    fn decode_point(&self, bytes: &[u8; 57]) -> Option<Ed448Point> {
        // RFC 8032 §5.2.3: bits 0..6 of byte 56 must be 0, bit 7 is sign of x.
        if (bytes[56] & 0x7f) != 0 {
            return None;
        }
        let sign = (bytes[56] >> 7) & 1;
        let y_raw = limbs_from_le_bytes(&bytes[..56]);
        if limbs_cmp(&y_raw, &self.fp.m) != std::cmp::Ordering::Less {
            return None;
        }
        let y = self.fp.to_mont(y_raw);
        let y2 = self.fp.sqr(y);
        let u = self.fp.sub(y2, self.fp.r);
        let v = self.fp.sub(self.fp.mul(self.d, y2), self.fp.r);
        if limbs_is_zero(&v) {
            return None;
        }
        // p = 3 (mod 4), so sqrt(u/v) = (u * v^-1)^((p + 1) / 4)
        let p_plus_1_div_4 = limbs_shr1(&limbs_shr1(&limbs_add_carry(&self.fp.m, &ONE).0));
        let uv_inv = self.fp.mul(u, self.fp.inv(v));
        let mut x = self.fp.pow(uv_inv, &p_plus_1_div_4);
        if self.fp.mul(v, self.fp.sqr(x)) != u {
            return None;
        }
        let x_norm = self.fp.from_mont(x);
        if limbs_is_zero(&x_norm) {
            if sign == 1 {
                return None;
            }
        } else if ((x_norm[0] & 1) as u8) != sign {
            x = self.fp.neg(x);
        }
        Some(Ed448Point { x, y, z: self.fp.r })
    }
}

fn ed448_dom4(context: &[u8]) -> Result<Vec<u8>, &'static str> {
    if context.len() > 255 {
        return Err("Ed448 context length must be at most 255 bytes");
    }
    let mut out = Vec::with_capacity(10 + context.len());
    out.extend_from_slice(b"SigEd448");
    out.push(0x00); // phflag = 0 (pure Ed448)
    out.push(context.len() as u8);
    out.extend_from_slice(context);
    Ok(out)
}

pub fn ed448_public_from_private(seed: &[u8]) -> Result<Vec<u8>, &'static str> {
    if seed.len() != 57 {
        return Err("Ed448 private key must be 57 bytes");
    }
    let h = shake256(seed, 114);
    let mut s: [u8; 57] = h[..57].try_into().unwrap();
    s[0] &= 0xfc;
    s[55] |= 0x80;
    s[56] = 0x00;
    let ctx = Ed448Ctx::new();
    let a = ctx.scalar_mul(&s, ctx.base);
    Ok(ctx.encode_point(a).to_vec())
}

pub fn ed448_sign(seed: &[u8], msg: &[u8], context: &[u8]) -> Result<Vec<u8>, &'static str> {
    if seed.len() != 57 {
        return Err("Ed448 private key must be 57 bytes");
    }
    let dom = ed448_dom4(context)?;
    let h = shake256(seed, 114);
    let mut s_bytes: [u8; 57] = h[..57].try_into().unwrap();
    s_bytes[0] &= 0xfc;
    s_bytes[55] |= 0x80;
    s_bytes[56] = 0x00;
    let prefix = &h[57..114];

    let ctx = Ed448Ctx::new();
    let fl = ed448_fl();
    let a_bytes = ctx.encode_point(ctx.scalar_mul(&s_bytes, ctx.base));

    let mut r_in = Vec::with_capacity(dom.len() + 57 + msg.len());
    r_in.extend_from_slice(&dom);
    r_in.extend_from_slice(prefix);
    r_in.extend_from_slice(msg);
    let r_hash = shake256(&r_in, 114);
    let r_limbs = fl.reduce_le_bytes(&r_hash);
    let r_scalar: [u8; 57] = limbs_to_le_bytes_n(&r_limbs, 57).try_into().unwrap();
    let r_enc = ctx.encode_point(ctx.scalar_mul(&r_scalar, ctx.base));

    let mut k_in = Vec::with_capacity(dom.len() + 114 + msg.len());
    k_in.extend_from_slice(&dom);
    k_in.extend_from_slice(&r_enc);
    k_in.extend_from_slice(&a_bytes);
    k_in.extend_from_slice(msg);
    let k_hash = shake256(&k_in, 114);
    let k_limbs = fl.reduce_le_bytes(&k_hash);

    let s_limbs = fl.reduce_le_bytes(&s_bytes);
    let ks = fl.from_mont(fl.mul(fl.to_mont(k_limbs), fl.to_mont(s_limbs)));
    let sig_s = fl.add(r_limbs, ks);
    let sig_s_bytes = limbs_to_le_bytes_n(&sig_s, 57);

    let mut out = Vec::with_capacity(114);
    out.extend_from_slice(&r_enc);
    out.extend_from_slice(&sig_s_bytes);
    Ok(out)
}

pub fn ed448_verify(pub_bytes: &[u8], sig: &[u8], msg: &[u8], context: &[u8]) -> bool {
    if pub_bytes.len() != 57 || sig.len() != 114 || context.len() > 255 {
        return false;
    }
    let Ok(dom) = ed448_dom4(context) else {
        return false;
    };
    let fl = ed448_fl();
    let s_bytes: [u8; 57] = sig[57..114].try_into().unwrap();
    let s_limbs = limbs_from_le_bytes(&s_bytes);
    if limbs_cmp(&s_limbs, &fl.m) != std::cmp::Ordering::Less {
        return false;
    }
    let ctx = Ed448Ctx::new();
    let pub_arr: [u8; 57] = pub_bytes.try_into().unwrap();
    let r_arr: [u8; 57] = sig[..57].try_into().unwrap();
    let Some(a_point) = ctx.decode_point(&pub_arr) else {
        return false;
    };
    let Some(r_point) = ctx.decode_point(&r_arr) else {
        return false;
    };
    if ctx.is_small_order(a_point) || ctx.is_small_order(r_point) {
        return false;
    }
    let mut k_in = Vec::with_capacity(dom.len() + 114 + msg.len());
    k_in.extend_from_slice(&dom);
    k_in.extend_from_slice(&r_arr);
    k_in.extend_from_slice(&pub_arr);
    k_in.extend_from_slice(msg);
    let k_hash = shake256(&k_in, 114);
    let k_limbs = fl.reduce_le_bytes(&k_hash);
    let k_scalar: [u8; 57] = limbs_to_le_bytes_n(&k_limbs, 57).try_into().unwrap();

    let lhs = ctx.scalar_mul(&s_bytes, ctx.base);
    let rhs = ctx.add(r_point, ctx.scalar_mul(&k_scalar, a_point));
    ctx.eq_point(lhs, rhs)
}

// ---------------------------------------------------------------------------
// BLAKE2b (RFC 7693) & Argon2d / Argon2i / Argon2id (RFC 9106)
// ---------------------------------------------------------------------------

const BLAKE2B_IV: [u64; 8] = [
    0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
    0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for i in 0..16 {
        m[i] = u64::from_le_bytes(block[8 * i..8 * i + 8].try_into().unwrap());
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..16].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for round in 0..12 {
        let s = &BLAKE2B_SIGMA[round % 10];
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

fn blake2b(data: &[u8], out_len: usize) -> Vec<u8> {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0000 ^ (out_len as u64);
    let mut offset = 0usize;
    let mut t = 0u128;
    while data.len().saturating_sub(offset) > 128 {
        let blk: [u8; 128] = data[offset..offset + 128].try_into().unwrap();
        offset += 128;
        t += 128;
        blake2b_compress(&mut h, &blk, t, false);
    }
    let mut last_blk = [0u8; 128];
    let rem = &data[offset..];
    last_blk[..rem.len()].copy_from_slice(rem);
    t += rem.len() as u128;
    blake2b_compress(&mut h, &last_blk, t, true);

    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        out.push(((h[i / 8] >> ((i % 8) * 8)) & 0xff) as u8);
    }
    out
}

fn argon2_h_prime(input: &[u8], out_len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + input.len());
    buf.extend_from_slice(&(out_len as u32).to_le_bytes());
    buf.extend_from_slice(input);
    if out_len <= 64 {
        return blake2b(&buf, out_len);
    }
    let mut out = Vec::with_capacity(out_len);
    let mut v = blake2b(&buf, 64);
    out.extend_from_slice(&v[..32]);
    let mut rem = out_len - 32;
    while rem > 64 {
        v = blake2b(&v, 64);
        out.extend_from_slice(&v[..32]);
        rem -= 32;
    }
    let last = blake2b(&v, rem);
    out.extend_from_slice(&last);
    out
}

#[inline]
fn fblamka(x: u64, y: u64) -> u64 {
    let xl = x as u32 as u64;
    let yl = y as u32 as u64;
    x.wrapping_add(y).wrapping_add(2u64.wrapping_mul(xl.wrapping_mul(yl)))
}

#[inline]
fn argon2_gb(r: &mut [u64; 16], ia: usize, ib: usize, ic: usize, id: usize) {
    let (mut a, mut b, mut c, mut d) = (r[ia], r[ib], r[ic], r[id]);
    a = fblamka(a, b);
    d = (d ^ a).rotate_right(32);
    c = fblamka(c, d);
    b = (b ^ c).rotate_right(24);
    a = fblamka(a, b);
    d = (d ^ a).rotate_right(16);
    c = fblamka(c, d);
    b = (b ^ c).rotate_right(63);
    r[ia] = a;
    r[ib] = b;
    r[ic] = c;
    r[id] = d;
}

fn argon2_perm(v: &mut [u64; 16]) {
    let mut r = *v;
    argon2_gb(&mut r, 0, 4, 8, 12);
    argon2_gb(&mut r, 1, 5, 9, 13);
    argon2_gb(&mut r, 2, 6, 10, 14);
    argon2_gb(&mut r, 3, 7, 11, 15);
    argon2_gb(&mut r, 0, 5, 10, 15);
    argon2_gb(&mut r, 1, 6, 11, 12);
    argon2_gb(&mut r, 2, 7, 8, 13);
    argon2_gb(&mut r, 3, 4, 9, 14);
    *v = r;
}

fn argon2_block_g(x: &[u64; 128], y: &[u64; 128]) -> [u64; 128] {
    let mut r = [0u64; 128];
    for i in 0..128 {
        r[i] = x[i] ^ y[i];
    }
    let mut z = r;
    for row in 0..8 {
        let mut slice = [0u64; 16];
        slice.copy_from_slice(&z[row * 16..(row + 1) * 16]);
        argon2_perm(&mut slice);
        z[row * 16..(row + 1) * 16].copy_from_slice(&slice);
    }
    for col in 0..8 {
        let mut slice = [0u64; 16];
        for row in 0..8 {
            slice[2 * row] = z[row * 16 + 2 * col];
            slice[2 * row + 1] = z[row * 16 + 2 * col + 1];
        }
        argon2_perm(&mut slice);
        for row in 0..8 {
            z[row * 16 + 2 * col] = slice[2 * row];
            z[row * 16 + 2 * col + 1] = slice[2 * row + 1];
        }
    }
    for i in 0..128 {
        z[i] ^= r[i];
    }
    z
}

#[allow(clippy::too_many_arguments)]
pub fn argon2_derive(
    variant: &str,
    password: &[u8],
    nonce: &[u8],
    parallelism: u32,
    memory_kib: u32,
    passes: u32,
    version: u8,
    secret: &[u8],
    aad: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, &'static str> {
    let y: u32 = match variant {
        "Argon2d" => 0,
        "Argon2i" => 1,
        "Argon2id" => 2,
        _ => return Err("unsupported Argon2 variant"),
    };
    if parallelism == 0 || parallelism > 0x00ff_ffff {
        return Err("Argon2 parallelism out of range");
    }
    if passes == 0 {
        return Err("Argon2 passes must be >= 1");
    }
    if version != 0x10 && version != 0x13 {
        return Err("Argon2 version must be 0x10 or 0x13");
    }
    if (memory_kib as u64) < 8 * (parallelism as u64) || memory_kib > 262_144 {
        return Err("Argon2 memory out of supported range");
    }
    if out_len < 4 || out_len > MAX_DERIVE_BYTES {
        return Err("Argon2 output length out of range");
    }
    let p = parallelism as usize;
    let m_prime = 4 * p * ((memory_kib as usize) / (4 * p));
    let q = m_prime / p;
    let seg_len = q / 4;

    let mut h0_in = Vec::with_capacity(40 + password.len() + nonce.len() + secret.len() + aad.len());
    h0_in.extend_from_slice(&parallelism.to_le_bytes());
    h0_in.extend_from_slice(&(out_len as u32).to_le_bytes());
    h0_in.extend_from_slice(&memory_kib.to_le_bytes());
    h0_in.extend_from_slice(&passes.to_le_bytes());
    h0_in.extend_from_slice(&(version as u32).to_le_bytes());
    h0_in.extend_from_slice(&y.to_le_bytes());
    h0_in.extend_from_slice(&(password.len() as u32).to_le_bytes());
    h0_in.extend_from_slice(password);
    h0_in.extend_from_slice(&(nonce.len() as u32).to_le_bytes());
    h0_in.extend_from_slice(nonce);
    h0_in.extend_from_slice(&(secret.len() as u32).to_le_bytes());
    h0_in.extend_from_slice(secret);
    h0_in.extend_from_slice(&(aad.len() as u32).to_le_bytes());
    h0_in.extend_from_slice(aad);
    let h0 = blake2b(&h0_in, 64);

    let mut mem = vec![[0u64; 128]; m_prime];
    let mut seed = [0u8; 72];
    seed[..64].copy_from_slice(&h0);
    for lane in 0..p {
        for j in 0..2usize {
            seed[64..68].copy_from_slice(&(j as u32).to_le_bytes());
            seed[68..72].copy_from_slice(&(lane as u32).to_le_bytes());
            let blk_bytes = argon2_h_prime(&seed, 1024);
            for w in 0..128 {
                mem[lane * q + j][w] =
                    u64::from_le_bytes(blk_bytes[8 * w..8 * w + 8].try_into().unwrap());
            }
        }
    }

    let zero_blk = [0u64; 128];
    for pass in 0..(passes as usize) {
        for slice in 0..4usize {
            for lane in 0..p {
                let data_independent = y == 1 || (y == 2 && pass == 0 && slice < 2);
                let mut addr_blk = [0u64; 128];
                let mut input_blk = [0u64; 128];
                if data_independent {
                    input_blk[0] = pass as u64;
                    input_blk[1] = lane as u64;
                    input_blk[2] = slice as u64;
                    input_blk[3] = m_prime as u64;
                    input_blk[4] = passes as u64;
                    input_blk[5] = y as u64;
                }
                let start_idx = if pass == 0 && slice == 0 { 2 } else { 0 };
                for index in start_idx..seg_len {
                    let curr_offset = slice * seg_len + index;
                    let prev_offset = if curr_offset == 0 { q - 1 } else { curr_offset - 1 };

                    let pseudo_rand = if data_independent {
                        if index % 128 == 0 || (pass == 0 && slice == 0 && index == 2) {
                            input_blk[6] += 1;
                            let tmp = argon2_block_g(&zero_blk, &input_blk);
                            addr_blk = argon2_block_g(&zero_blk, &tmp);
                        }
                        addr_blk[index % 128]
                    } else {
                        mem[lane * q + prev_offset][0]
                    };

                    let j1 = (pseudo_rand & 0xffff_ffff) as u64;
                    let j2 = (pseudo_rand >> 32) as u64;
                    let ref_lane = if pass == 0 && slice == 0 {
                        lane
                    } else {
                        (j2 as usize) % p
                    };

                    let ref_area = if pass == 0 {
                        if slice == 0 {
                            index - 1
                        } else if ref_lane == lane {
                            slice * seg_len + index - 1
                        } else {
                            slice * seg_len - usize::from(index == 0)
                        }
                    } else if ref_lane == lane {
                        q - seg_len + index - 1
                    } else {
                        q - seg_len - usize::from(index == 0)
                    };

                    let x = (j1 * j1) >> 32;
                    let y_pos = ((ref_area as u64) * x) >> 32;
                    let rel_pos = (ref_area as u64) - 1 - y_pos;
                    let start_pos = if pass != 0 && slice != 3 {
                        (slice + 1) * seg_len
                    } else {
                        0
                    };
                    let ref_offset = (start_pos + (rel_pos as usize)) % q;

                    let new_blk = argon2_block_g(
                        &mem[lane * q + prev_offset],
                        &mem[ref_lane * q + ref_offset],
                    );
                    if pass == 0 || version == 0x10 {
                        mem[lane * q + curr_offset] = new_blk;
                    } else {
                        for w in 0..128 {
                            mem[lane * q + curr_offset][w] ^= new_blk[w];
                        }
                    }
                }
            }
        }
    }

    let mut final_blk = mem[q - 1];
    for lane in 1..p {
        for w in 0..128 {
            final_blk[w] ^= mem[lane * q + (q - 1)][w];
        }
    }
    let mut final_bytes = [0u8; 1024];
    for w in 0..128 {
        final_bytes[8 * w..8 * w + 8].copy_from_slice(&final_blk[w].to_le_bytes());
    }
    Ok(argon2_h_prime(&final_bytes, out_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aes_128_gcm_nist_test_vectors() {
        // NIST SP 800-38D Test Case 1: empty plaintext & AAD
        let key = [0u8; 16];
        let iv = [0u8; 12];
        let ct = aes_gcm_encrypt(&key, &iv, &[], &[], 128).unwrap();
        assert_eq!(hex(&ct), "58e2fccefa7e3061367f1d57a4e7455a");
        assert_eq!(aes_gcm_decrypt(&key, &iv, &[], &ct, 128).unwrap(), b"");

        // NIST SP 800-38D Test Case 4: 60-byte plaintext + 20-byte AAD
        let key = unhex("feffe9928665731c6d6a8f9467308308");
        let iv = unhex("cafebabefacedbaddecaf888");
        let pt = unhex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b39",
        );
        let aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let expected_ct = unhex(
            "42831ec2217774244b7221b784d0d49c\
             e3aa212f2c02a4e035c17e2329aca12e\
             21d514b25466931c7d8f6a5aac84aa05\
             1ba30b396a0aac973d58e091\
             5bc94fbc3221a5db94fae95ae7121a47",
        );
        let got = aes_gcm_encrypt(&key, &iv, &aad, &pt, 128).unwrap();
        assert_eq!(got, expected_ct);
        assert_eq!(aes_gcm_decrypt(&key, &iv, &aad, &got, 128).unwrap(), pt);

        // Tampered tag must fail authentication.
        let mut tampered = got.clone();
        tampered[0] ^= 1;
        assert!(aes_gcm_decrypt(&key, &iv, &aad, &tampered, 128).is_err());
    }

    #[test]
    fn aes_256_gcm_nist_test_vector() {
        // NIST SP 800-38D Test Case 16: AES-256 with AAD
        let key = unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
        let iv = unhex("cafebabefacedbaddecaf888");
        let pt = unhex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b39",
        );
        let aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let expected = unhex(
            "522dc1f099567d07f47f37a32a84427d\
             643a8cdcbfe5c0c97598a2bd2555d1aa\
             8cb08e48590dbb3da7b08b1056828838\
             c5f61e6393ba7a0abcc9f662\
             76fc6ece0f4e1768cddf8853bb2d551b",
        );
        let got = aes_gcm_encrypt(&key, &iv, &aad, &pt, 128).unwrap();
        assert_eq!(got, expected);
        assert_eq!(aes_gcm_decrypt(&key, &iv, &aad, &got, 128).unwrap(), pt);
    }

    #[test]
    fn pbkdf2_and_hkdf_rfc_vectors() {
        // RFC 6070 PBKDF2-HMAC-SHA1
        let dk = pbkdf2("SHA-1", b"password", b"salt", 2, 20).unwrap();
        assert_eq!(hex(&dk), "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957");
        // PBKDF2-HMAC-SHA256
        let dk256 = pbkdf2("SHA-256", b"password", b"salt", 1, 32).unwrap();
        assert_eq!(hex(&dk256), "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b");

        // RFC 5869 HKDF-SHA256 Test Case 1
        let ikm = unhex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let salt = unhex("000102030405060708090a0b0c");
        let info = unhex("f0f1f2f3f4f5f6f7f8f9");
        let okm = hkdf("SHA-256", &ikm, &salt, &info, 42).unwrap();
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }

    #[test]
    fn aes_inv_sbox_and_block_roundtrip() {
        for i in 0..256 {
            assert_eq!(INV_SBOX[SBOX[i] as usize], i as u8);
            assert_eq!(SBOX[INV_SBOX[i] as usize], i as u8);
        }
        // FIPS 197 Appendix C.1 (AES-128), C.2 (AES-192), C.3 (AES-256)
        let pt: [u8; 16] = unhex("00112233445566778899aabbccddeeff").try_into().unwrap();
        let cases = [
            (
                "000102030405060708090a0b0c0d0e0f",
                "69c4e0d86a7b0430d8cdb78070b4c55a",
            ),
            (
                "000102030405060708090a0b0c0d0e0f1011121314151617",
                "dda97ca4864cdfe06eaf70a0ec0d7191",
            ),
            (
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "8ea2b7ca516745bfeafc49904b496089",
            ),
        ];
        for (k_hex, ct_hex) in cases {
            let aes = AesKey::new(&unhex(k_hex)).unwrap();
            let ct = aes.encrypt_block(&pt);
            assert_eq!(hex(&ct), ct_hex);
            assert_eq!(aes.decrypt_block(&ct), pt);
        }
    }

    #[test]
    fn aes_cbc_nist_and_padding() {
        // NIST SP 800-38A F.2.1 CBC-AES128.Encrypt (first 2 blocks, plus PKCS#7 padding block)
        let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv = unhex("000102030405060708090a0b0c0d0e0f");
        let pt = unhex(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51",
        );
        let ct = aes_cbc_encrypt(&key, &iv, &pt).unwrap();
        assert_eq!(ct.len(), 48); // 32 bytes + 16-byte PKCS#7 pad block
        assert_eq!(
            hex(&ct[..32]),
            "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2"
        );
        assert_eq!(aes_cbc_decrypt(&key, &iv, &ct).unwrap(), pt);

        // Empty plaintext -> 16-byte ciphertext -> empty plaintext
        let empty_ct = aes_cbc_encrypt(&key, &iv, &[]).unwrap();
        assert_eq!(empty_ct.len(), 16);
        assert_eq!(aes_cbc_decrypt(&key, &iv, &empty_ct).unwrap(), b"");

        // Invalid ciphertext lengths & tampered padding must fail
        assert!(aes_cbc_decrypt(&key, &iv, &[]).is_err());
        assert!(aes_cbc_decrypt(&key, &iv, &[0u8; 15]).is_err());
        let mut bad = ct.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(aes_cbc_decrypt(&key, &iv, &bad).is_err());
    }

    #[test]
    fn aes_ctr_nist_and_wrap() {
        // NIST SP 800-38A F.5.1 CTR-AES128.Encrypt
        let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
        let counter = unhex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let pt = unhex(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710",
        );
        let expected_ct = unhex(
            "874d6191b620e3261bef6864990db6ce\
             9806f66b7970fdff8617187bb9fffdff\
             5ae4df3edbd5d35e5b4f09020db03eab\
             1e031dda2fbe03d1792170a0f3009cee",
        );
        let ct = aes_ctr_crypt(&key, &counter, 64, &pt).unwrap();
        assert_eq!(ct, expected_ct);
        assert_eq!(aes_ctr_crypt(&key, &counter, 64, &ct).unwrap(), pt);

        // 8-bit counter wrap: 0xfe -> 0xff -> 0x00 without carrying into byte 14
        let c8 = unhex("0000000000000000000000000000aaFE");
        let data = vec![0u8; 48];
        let out8 = aes_ctr_crypt(&key, &c8, 8, &data).unwrap();
        let aes = AesKey::new(&key).unwrap();
        assert_eq!(&out8[0..16], &aes.encrypt_block(&unhex("0000000000000000000000000000aaFE").try_into().unwrap()));
        assert_eq!(&out8[16..32], &aes.encrypt_block(&unhex("0000000000000000000000000000aaFF").try_into().unwrap()));
        assert_eq!(&out8[32..48], &aes.encrypt_block(&unhex("0000000000000000000000000000aa00").try_into().unwrap()));

        // 128-bit counter wrap: all 0xff -> all 0x00
        let c128 = [0xffu8; 16];
        let out128 = aes_ctr_crypt(&key, &c128, 128, &[0u8; 32]).unwrap();
        assert_eq!(&out128[0..16], &aes.encrypt_block(&[0xffu8; 16]));
        assert_eq!(&out128[16..32], &aes.encrypt_block(&[0x00u8; 16]));

        // Overflow (1-bit counter allows at most 2 blocks = 32 bytes) & invalid lengths
        assert!(aes_ctr_crypt(&key, &c128, 1, &[0u8; 32]).is_ok());
        assert!(aes_ctr_crypt(&key, &c128, 1, &[0u8; 33]).is_err());
        assert!(aes_ctr_crypt(&key, &c128, 0, &[0u8; 16]).is_err());
        assert!(aes_ctr_crypt(&key, &c128, 129, &[0u8; 16]).is_err());
    }

    #[test]
    fn aes_kw_rfc3394_vectors() {
        // RFC 3394 §4.1: 128-bit KEK, 128-bit Key Data
        let kek128 = unhex("000102030405060708090a0b0c0d0e0f");
        let key128 = unhex("00112233445566778899aabbccddeeff");
        let wrapped128 = aes_kw_wrap(&kek128, &key128).unwrap();
        assert_eq!(hex(&wrapped128), "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5");
        assert_eq!(aes_kw_unwrap(&kek128, &wrapped128).unwrap(), key128);

        // RFC 3394 §4.6: 256-bit KEK, 256-bit Key Data
        let kek256 = unhex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let key256 = unhex("00112233445566778899aabbccddeeff000102030405060708090a0b0c0d0e0f");
        let wrapped256 = aes_kw_wrap(&kek256, &key256).unwrap();
        assert_eq!(
            hex(&wrapped256),
            "28c9f404c4b810f4cbccb35cfb87f8263f5786e2d80ed326cbc7f0e71a99f43bfb988b9b7a02dd21"
        );
        assert_eq!(aes_kw_unwrap(&kek256, &wrapped256).unwrap(), key256);

        // Tampered ciphertext and invalid lengths must fail
        let mut tampered = wrapped128.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(aes_kw_unwrap(&kek128, &tampered).is_err());
        assert!(aes_kw_unwrap(&kek128, &wrapped128[..16]).is_err());
        assert!(aes_kw_wrap(&kek128, &[0u8; 8]).is_err());
        assert!(aes_kw_wrap(&kek128, &[0u8; 17]).is_err());
    }

    #[test]
    fn x25519_rfc7748_test_vector() {
        // RFC 7748 §6.1 Alice & Bob key exchange
        let alice_priv = unhex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let alice_pub_expected = unhex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let bob_priv = unhex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        let bob_pub_expected = unhex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared_expected = unhex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");

        let alice_pub = x25519_public_from_private(&alice_priv).unwrap();
        let bob_pub = x25519_public_from_private(&bob_priv).unwrap();
        assert_eq!(alice_pub, alice_pub_expected);
        assert_eq!(bob_pub, bob_pub_expected);

        let shared_ab = x25519_derive(&alice_priv, &bob_pub).unwrap();
        let shared_ba = x25519_derive(&bob_priv, &alice_pub).unwrap();
        assert_eq!(shared_ab, shared_expected);
        assert_eq!(shared_ba, shared_expected);

        // All-zero small-order public key must be rejected.
        assert!(x25519_derive(&alice_priv, &[0u8; 32]).is_err());
    }

    #[test]
    fn ed25519_rfc8032_test_vectors() {
        // RFC 8032 §7.1 Test 1 (empty message)
        let sk1 = unhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pk1_expected = unhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let sig1_expected = unhex(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        let pk1 = ed25519_public_from_private(&sk1).unwrap();
        assert_eq!(pk1, pk1_expected);
        let sig1 = ed25519_sign(&sk1, b"").unwrap();
        assert_eq!(sig1, sig1_expected);
        assert!(ed25519_verify(&pk1, &sig1, b""));
        assert!(!ed25519_verify(&pk1, &sig1, b"x"));

        // RFC 8032 §7.1 Test 2 (1-byte message 0x72)
        let sk2 = unhex("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb");
        let pk2_expected = unhex("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let sig2_expected = unhex(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        );
        let pk2 = ed25519_public_from_private(&sk2).unwrap();
        assert_eq!(pk2, pk2_expected);
        let sig2 = ed25519_sign(&sk2, &[0x72]).unwrap();
        assert_eq!(sig2, sig2_expected);
        assert!(ed25519_verify(&pk2, &sig2, &[0x72]));

        // Non-canonical S >= L must be rejected.
        let mut bad_s = sig1.clone();
        bad_s[63] |= 0x20;
        assert!(!ed25519_verify(&pk1, &bad_s, b""));

        // Small-order public key (identity = [1, 0, ..., 0]) must be rejected.
        let mut id_pk = [0u8; 32];
        id_pk[0] = 1;
        assert!(!ed25519_verify(&id_pk, &sig1, b""));
    }

    #[test]
    fn nist_curves_ecdsa_ecdh_and_der_roundtrip() {
        for (curve, hash) in [
            ("P-256", "SHA-256"),
            ("P-384", "SHA-384"),
            ("P-521", "SHA-512"),
        ] {
            let (alice_d, alice_pub) = ec_generate_keypair(curve).unwrap();
            let (bob_d, bob_pub) = ec_generate_keypair(curve).unwrap();

            // ECDSA sign & verify
            let msg = b"WebCryptoAPI Part 2 NIST curve test message";
            let sig = ecdsa_sign(curve, hash, &alice_d, msg).unwrap();
            assert!(ecdsa_verify(curve, hash, &alice_pub, &sig, msg).unwrap());
            let mut bad_sig = sig.clone();
            bad_sig[0] ^= 0x01;
            assert!(!ecdsa_verify(curve, hash, &alice_pub, &bad_sig, msg).unwrap());
            assert!(!ecdsa_verify(curve, hash, &bob_pub, &sig, msg).unwrap());

            // ECDH agreement
            let shared_ab = ecdh_derive(curve, &alice_d, &bob_pub).unwrap();
            let shared_ba = ecdh_derive(curve, &bob_d, &alice_pub).unwrap();
            assert_eq!(shared_ab, shared_ba);

            // SPKI & PKCS#8 DER round-trip
            let spki = encode_spki(curve, &alice_pub).unwrap();
            assert_eq!(decode_spki(curve, &spki).unwrap(), alice_pub);
            let pkcs8 = encode_pkcs8(curve, &alice_d, &alice_pub).unwrap();
            let (dec_d, dec_pub) = decode_pkcs8(curve, &pkcs8).unwrap();
            assert_eq!(dec_d, alice_d);
            assert_eq!(dec_pub, alice_pub);
        }

        // OKP SPKI & PKCS#8 DER round-trip + malformed rejection
        for alg in ["Ed25519", "X25519"] {
            let (priv_k, pub_k) = okp_generate_keypair(alg).unwrap();
            let spki = encode_spki(alg, &pub_k).unwrap();
            assert_eq!(decode_spki(alg, &spki).unwrap(), pub_k);
            assert!(decode_spki(alg, &spki[..spki.len() - 1]).is_err());

            let pkcs8 = encode_pkcs8(alg, &priv_k, &pub_k).unwrap();
            let (dec_priv, dec_pub) = decode_pkcs8(alg, &pkcs8).unwrap();
            assert_eq!(dec_priv, priv_k);
            assert_eq!(dec_pub, pub_k);
            assert!(decode_pkcs8(alg, &pkcs8[..pkcs8.len() - 1]).is_err());
        }
    }

    #[test]
    fn rsa_keygen_oaep_pss_pkcs1_and_der_roundtrip() {
        let key = rsa_generate_keypair(1024, &[0x01, 0x00, 0x01]).unwrap();
        assert_eq!(BigUint::from_be_bytes(&key.n).bit_len(), 1024);
        assert_eq!(key.e, vec![0x01, 0x00, 0x01]);
        // Validate CRT invariants
        let validated = rsa_validate_private_key(
            &key.n, &key.e, &key.d, &key.p, &key.q, &key.dp, &key.dq, &key.qi,
        )
        .unwrap();
        assert_eq!(validated, key);
        // Corrupted CRT component must be rejected
        let mut bad_qi = key.qi.clone();
        *bad_qi.last_mut().unwrap() ^= 1;
        assert!(rsa_validate_private_key(
            &key.n, &key.e, &key.d, &key.p, &key.q, &key.dp, &key.dq, &bad_qi,
        )
        .is_err());

        // RSA-OAEP encrypt/decrypt (empty label & custom label)
        let pt = b"WebCryptoAPI Part 3 RSA-OAEP test payload";
        let ct = rsa_oaep_encrypt("SHA-256", &key.n, &key.e, b"", pt).unwrap();
        assert_eq!(ct.len(), 128);
        assert_eq!(rsa_oaep_decrypt("SHA-256", &key, b"", &ct).unwrap(), pt);
        assert!(rsa_oaep_decrypt("SHA-256", &key, b"wrong-label", &ct).is_err());

        let label = b"oaep-custom-label";
        let ct2 = rsa_oaep_encrypt("SHA-1", &key.n, &key.e, label, pt).unwrap();
        assert_eq!(rsa_oaep_decrypt("SHA-1", &key, label, &ct2).unwrap(), pt);
        let mut bad_ct = ct2.clone();
        bad_ct[10] ^= 0x80;
        assert!(rsa_oaep_decrypt("SHA-1", &key, label, &bad_ct).is_err());

        // RSA-PSS sign/verify (saltLength = 0 and 32)
        let msg = b"WebCryptoAPI Part 3 RSA-PSS signature message";
        for salt_len in [0usize, 32] {
            let sig = rsa_pss_sign("SHA-256", &key, salt_len, msg).unwrap();
            assert_eq!(sig.len(), 128);
            assert!(rsa_pss_verify("SHA-256", &key.n, &key.e, salt_len, &sig, msg).unwrap());
            assert!(!rsa_pss_verify("SHA-256", &key.n, &key.e, salt_len, &sig, b"other").unwrap());
            let mut bad_sig = sig.clone();
            bad_sig[0] ^= 0x01;
            assert!(!rsa_pss_verify("SHA-256", &key.n, &key.e, salt_len, &bad_sig, msg).unwrap());
        }

        // RSASSA-PKCS1-v1_5 sign/verify across all 4 SHA hashes
        for hash in ["SHA-1", "SHA-256", "SHA-384", "SHA-512"] {
            let sig = rsa_pkcs1_sign(hash, &key, msg).unwrap();
            assert_eq!(sig.len(), 128);
            assert!(rsa_pkcs1_verify(hash, &key.n, &key.e, &sig, msg).unwrap());
            assert!(!rsa_pkcs1_verify(hash, &key.n, &key.e, &sig, b"tampered").unwrap());
        }

        // SPKI & PKCS#8 DER round-trip + malformed rejection
        let spki = rsa_encode_spki(&key.n, &key.e).unwrap();
        let (dec_n, dec_e) = rsa_decode_spki(&spki).unwrap();
        assert_eq!(dec_n, key.n);
        assert_eq!(dec_e, key.e);
        assert!(rsa_decode_spki(&spki[..spki.len() - 1]).is_err());

        let pkcs8 = rsa_encode_pkcs8(&key).unwrap();
        let dec_key = rsa_decode_pkcs8(&pkcs8).unwrap();
        assert_eq!(dec_key, key);
        assert!(rsa_decode_pkcs8(&pkcs8[..pkcs8.len() - 1]).is_err());
    }

    #[test]
    fn pbkdf2_and_hkdf_edge_cases() {
        // PBKDF2: iterations == 0 must fail even when out_len == 0
        assert!(pbkdf2("SHA-256", b"pw", b"salt", 0, 32).is_err());
        assert!(pbkdf2("SHA-256", b"pw", b"salt", 0, 0).is_err());
        // PBKDF2: out_len == 0 returns empty Vec, empty salt works
        assert_eq!(pbkdf2("SHA-256", b"pw", b"", 1, 0).unwrap(), b"");
        assert_eq!(pbkdf2("SHA-256", b"pw", b"", 1, 16).unwrap().len(), 16);

        // HKDF: empty salt & info, out_len == 0, and max length (255 * HashLen)
        assert_eq!(hkdf("SHA-256", b"ikm", b"", b"", 0).unwrap(), b"");
        assert_eq!(hkdf("SHA-256", b"ikm", b"", b"", 32).unwrap().len(), 32);
        assert_eq!(hkdf("SHA-1", b"ikm", b"", b"", 255 * 20).unwrap().len(), 255 * 20);
        assert!(hkdf("SHA-1", b"ikm", b"", b"", 255 * 20 + 1).is_err());
        assert!(hkdf("SHA-256", b"ikm", b"", b"", 255 * 32 + 1).is_err());
    }

    #[test]
    fn sha3_cshake_turboshake_kt_kmac_vectors() {
        // FIPS 202 SHA3-256/384/512 of empty input
        assert_eq!(
            hex(&sha3_digest("SHA3-256", b"").unwrap()),
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a"
        );
        assert_eq!(
            hex(&sha3_digest("SHA3-384", b"").unwrap()),
            "0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac3713831264adb47fb6bd1e058d5f004"
        );
        assert_eq!(
            hex(&sha3_digest("SHA3-512", b"").unwrap()),
            "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26"
        );

        // cSHAKE128 empty N & S equals SHAKE128
        assert_eq!(
            hex(&cshake(128, b"", b"", b"", 32).unwrap()),
            "7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef26"
        );
        assert_eq!(
            hex(&cshake(256, b"", b"", b"", 32).unwrap()),
            "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f"
        );

        // RFC 9861 TurboSHAKE128 / TurboSHAKE256
        assert_eq!(
            hex(&turboshake(128, 0x1f, b"", 32).unwrap()),
            "1e415f1c5983aff2169217277d17bb538cd945a397ddec541f1ce41af2c1b74c"
        );
        assert_eq!(
            hex(&turboshake(256, 0x1f, b"", 64).unwrap()),
            "367a329dafea871c7802ec67f905ae13c57695dc2c6663c61035f59a18f8e7db11edc0e12e91ea60eb6b32df06dd7f002fbafabb6e13ec1cc20d995547600db0"
        );

        // RFC 9861 KangarooTwelve KT128 / KT256
        assert_eq!(
            hex(&kangarootwelve(128, b"", b"", 32).unwrap()),
            "1ac2d450fc3b4205d19da7bfca1b37513c0803577ac7167f06fe2ce1f0ef39e5"
        );
        assert_eq!(
            hex(&kangarootwelve(256, b"", b"", 64).unwrap()),
            "b23d2e9cea9f4904e02bec06817fc10ce38ce8e93ef4c89e6537076af8646404e3e8b68107b8833a5d30490aa33482353fd4adc7148ecb782855003aaebde4a9"
        );

        // NIST SP 800-185 KMAC128 samples #1 & #2
        let key: Vec<u8> = (0x40..=0x5f).collect();
        let data = [0x00, 0x01, 0x02, 0x03];
        assert_eq!(
            hex(&kmac(128, &key, b"", &data, 256).unwrap()),
            "e5780b0d3ea6f7d3a429c5706aa43a00fadbd7d49628839e3187243f456ee14e"
        );
        assert_eq!(
            hex(&kmac(128, &key, b"My Tagged Application", &data, 256).unwrap()),
            "3b1fba963cd8b0b59e8c1a6d71888b7143651af8ba0a7070c0979e2811324aa5"
        );
    }

    #[test]
    fn chacha20_poly1305_rfc8439_vector() {
        let key = unhex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
        let iv = unhex("070000004041424344454647");
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let ct = chacha20_poly1305_encrypt(&key, &iv, &aad, pt, 128).unwrap();
        let expected_ct = unhex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b6116\
             1ae10b594f09e26a7e902ecbd0600691",
        );
        assert_eq!(ct, expected_ct);
        assert_eq!(chacha20_poly1305_decrypt(&key, &iv, &aad, &ct, 128).unwrap(), pt);
        let mut bad = ct.clone();
        bad[0] ^= 1;
        assert!(chacha20_poly1305_decrypt(&key, &iv, &aad, &bad, 128).is_err());
    }

    #[test]
    fn aes_ocb_rfc7253_vectors() {
        let key = unhex("000102030405060708090a0b0c0d0e0f");
        let iv1 = unhex("bbaa99887766554433221100");
        let ct1 = aes_ocb_encrypt(&key, &iv1, b"", b"", 128).unwrap();
        assert_eq!(hex(&ct1), "785407bfffc8ad9edcc5520ac9111ee6");
        assert_eq!(aes_ocb_decrypt(&key, &iv1, b"", &ct1, 128).unwrap(), b"");

        let iv2 = unhex("bbaa99887766554433221101");
        let ad2 = unhex("0001020304050607");
        let pt2 = unhex("0001020304050607");
        let ct2 = aes_ocb_encrypt(&key, &iv2, &ad2, &pt2, 128).unwrap();
        assert_eq!(hex(&ct2), "6820b3657b6f615a5725bda0d3b4eb3a257c9af1f8f03009");
        assert_eq!(aes_ocb_decrypt(&key, &iv2, &ad2, &ct2, 128).unwrap(), pt2);
        let mut bad = ct2.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(aes_ocb_decrypt(&key, &iv2, &ad2, &bad, 128).is_err());
    }

    #[test]
    fn x448_and_ed448_rfc_vectors() {
        // RFC 7748 §6.2 X448
        let alice_priv = unhex("9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b");
        let alice_pub = x448_public_from_private(&alice_priv).unwrap();
        assert_eq!(
            hex(&alice_pub),
            "9b08f7cc31b7e3e67d22d5aea121074a273bd2b83de09c63faa73d2c22c5d9bbc836647241d953d40c5b12da88120d53177f80e532c41fa0"
        );
        let bob_priv = unhex("1c306a7ac2a0e2e0990b294470cba339e6453772b075811d8fad0d1d6927c120bb5ee8972b0d3e21374c9c921b09d1b0366f10b65173992d");
        let bob_pub = x448_public_from_private(&bob_priv).unwrap();
        let ss_a = x448_derive(&alice_priv, &bob_pub).unwrap();
        let ss_b = x448_derive(&bob_priv, &alice_pub).unwrap();
        assert_eq!(ss_a, ss_b);
        assert_eq!(
            hex(&ss_a),
            "07fff4181ac6cc95ec1c16a94a0f74d12da232ce40a77552281d282bb60c0b56fd2464c335543936521c24403085d59a449a5037514a879d"
        );
        // X448 SPKI/PKCS#8 roundtrip
        let spki = encode_spki("X448", &alice_pub).unwrap();
        assert_eq!(decode_spki("X448", &spki).unwrap(), alice_pub);
        let pkcs8 = encode_pkcs8("X448", &alice_priv, &[]).unwrap();
        let (d_priv, d_pub) = decode_pkcs8("X448", &pkcs8).unwrap();
        assert_eq!(d_priv, alice_priv);
        assert_eq!(d_pub, alice_pub);

        // RFC 8032 §7.4 Ed448 Test 1 (empty message, empty context)
        let sk = unhex("6c82a562cb808d10d632be89c8513ebf6c929f34ddfa8c9f63c9960ef6e348a3528c8a3fcc2f044e39a3fc5b94492f8f032e7549a20098f95b");
        let pk = ed448_public_from_private(&sk).unwrap();
        assert_eq!(
            hex(&pk),
            "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778edf124769b46c7061bd6783df1e50f6cd1fa1abeafe8256180"
        );
        let sig = ed448_sign(&sk, b"", b"").unwrap();
        assert_eq!(
            hex(&sig),
            "533a37f6bbe457251f023c0d88f976ae2dfb504a843e34d2074fd823d41a591f2b233f034f628281f2fd7a22ddd47d7828c59bd0a21bfd3980ff0d2028d4b18a9df63e006c5d1c2d345b925d8dc00b4104852db99ac5c7cdda8530a113a0f4dbb61149f05a7363268c71d95808ff2e652600"
        );
        assert!(ed448_verify(&pk, &sig, b"", b""));
        assert!(!ed448_verify(&pk, &sig, b"x", b""));
        let spki_ed = encode_spki("Ed448", &pk).unwrap();
        assert_eq!(decode_spki("Ed448", &spki_ed).unwrap(), pk);
        let pkcs8_ed = encode_pkcs8("Ed448", &sk, &[]).unwrap();
        let (e_priv, e_pub) = decode_pkcs8("Ed448", &pkcs8_ed).unwrap();
        assert_eq!(e_priv, sk);
        assert_eq!(e_pub, pk);
    }

    #[test]
    fn argon2_rfc9106_vectors() {
        let pw = [0x01u8; 32];
        let nonce = [0x02u8; 16];
        let secret = [0x03u8; 8];
        let aad = [0x04u8; 12];
        assert_eq!(
            hex(&argon2_derive("Argon2d", &pw, &nonce, 4, 32, 3, 0x13, &secret, &aad, 32).unwrap()),
            "512b391b6f1162975371d30919734294f868e3be3984f3c1a13a4db9fabe4acb"
        );
        assert_eq!(
            hex(&argon2_derive("Argon2i", &pw, &nonce, 4, 32, 3, 0x13, &secret, &aad, 32).unwrap()),
            "c814d9d1dc7f37aa13f0d77f2494bda1c8de6b016dd388d29952a4c4672b6ce8"
        );
        assert_eq!(
            hex(&argon2_derive("Argon2id", &pw, &nonce, 4, 32, 3, 0x13, &secret, &aad, 32).unwrap()),
            "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"
        );
    }

    #[test]
    fn aes_gcm_ring_and_fallback_parity() {
        let aad = b"additional authenticated data";
        let pt: Vec<u8> = (0..4099).map(|i| (i * 37 + 13) as u8).collect();
        let iv12 = [0x11u8; 12];

        // AES-128-GCM and AES-256-GCM (96-bit IV, 128-bit tag): ring must match pure-Rust byte-for-byte.
        for key_len in [16usize, 32] {
            let key: Vec<u8> = (0..key_len).map(|i| (i * 19 + 7) as u8).collect();
            let ct_ring = aes_gcm_encrypt(&key, &iv12, aad, &pt, 128).unwrap();
            let ct_pure = aes_gcm_encrypt_fallback(&key, &iv12, aad, &pt, 16).unwrap();
            assert_eq!(ct_ring, ct_pure);
            assert_eq!(aes_gcm_decrypt(&key, &iv12, aad, &ct_ring, 128).unwrap(), pt);
            assert_eq!(aes_gcm_decrypt_fallback(&key, &iv12, aad, &ct_ring, 16).unwrap(), pt);
            // Tampered byte must fail.
            let mut bad = ct_ring.clone();
            bad[100] ^= 0x80;
            assert!(aes_gcm_decrypt(&key, &iv12, aad, &bad, 128).is_err());
        }

        // Fallback cases: AES-192-GCM, non-96-bit IVs, truncated tags.
        let key192 = [0x42u8; 24];
        let ct192 = aes_gcm_encrypt(&key192, &iv12, aad, &pt, 128).unwrap();
        assert_eq!(aes_gcm_decrypt(&key192, &iv12, aad, &ct192, 128).unwrap(), pt);

        let key256 = [0x24u8; 32];
        for iv in [&[1u8; 8][..], &[2u8; 16][..]] {
            let ct = aes_gcm_encrypt(&key256, iv, aad, &pt, 128).unwrap();
            assert_eq!(aes_gcm_decrypt(&key256, iv, aad, &ct, 128).unwrap(), pt);
        }
        for tag_bits in [32usize, 64, 96, 104, 112, 120] {
            let ct = aes_gcm_encrypt(&key256, &iv12, aad, &pt, tag_bits).unwrap();
            assert_eq!(ct.len(), pt.len() + tag_bits / 8);
            assert_eq!(aes_gcm_decrypt(&key256, &iv12, aad, &ct, tag_bits).unwrap(), pt);
        }

        // SHA digest parity with slop_net::sha::digest.
        for alg in ["SHA-1", "SHA-256", "SHA-384", "SHA-512"] {
            assert_eq!(sha_digest(alg, &pt), slop_net::sha::digest(alg, &pt));
        }
    }

    #[test]
    #[ignore]
    fn crypto_bench_slopcrypto() {
        use std::time::Instant;
        let mut plain = vec![0u8; 2 * 1024 * 1024];
        let mut s: u32 = 0x12345678;
        for b in &mut plain {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (s >> 24) as u8;
        }
        let key = [0x5au8; 32];
        let iv = [0x3cu8; 12];

        let t0 = Instant::now();
        let ct_pure = aes_gcm_encrypt_fallback(&key, &iv, &[], &plain, 16).unwrap();
        let pure_enc = t0.elapsed();

        let t0 = Instant::now();
        let pt_pure = aes_gcm_decrypt_fallback(&key, &iv, &[], &ct_pure, 16).unwrap();
        let pure_dec = t0.elapsed();
        assert_eq!(pt_pure.len(), plain.len());

        let t0 = Instant::now();
        let ct_ring = aes_gcm_encrypt(&key, &iv, &[], &plain, 128).unwrap();
        let ring_enc = t0.elapsed();
        assert_eq!(ct_ring, ct_pure);

        let t0 = Instant::now();
        let pt_ring = aes_gcm_decrypt(&key, &iv, &[], &ct_ring, 128).unwrap();
        let ring_dec = t0.elapsed();
        assert_eq!(pt_ring, plain);

        let chunk = &plain[..16384];
        let t0 = Instant::now();
        let mut xor_pure = 0u8;
        for _ in 0..160 {
            let d = slop_net::sha::digest("SHA-256", chunk).unwrap();
            xor_pure ^= d[0] ^ d[31];
        }
        let sha_pure = t0.elapsed();

        let t0 = Instant::now();
        let mut xor_ring = 0u8;
        for _ in 0..160 {
            let d = sha_digest("SHA-256", chunk).unwrap();
            xor_ring ^= d[0] ^ d[31];
        }
        let sha_ring = t0.elapsed();
        assert_eq!(xor_pure, xor_ring);

        println!(
            "2MB AES-256-GCM enc: pure={:.2}ms -> ring={:.2}ms ({:.1}x)",
            pure_enc.as_secs_f64() * 1e3,
            ring_enc.as_secs_f64() * 1e3,
            pure_enc.as_secs_f64() / ring_enc.as_secs_f64()
        );
        println!(
            "2MB AES-256-GCM dec: pure={:.2}ms -> ring={:.2}ms ({:.1}x)",
            pure_dec.as_secs_f64() * 1e3,
            ring_dec.as_secs_f64() * 1e3,
            pure_dec.as_secs_f64() / ring_dec.as_secs_f64()
        );
        println!(
            "160x 16KB SHA-256:   pure={:.2}ms -> ring={:.2}ms ({:.1}x)",
            sha_pure.as_secs_f64() * 1e3,
            sha_ring.as_secs_f64() * 1e3,
            sha_pure.as_secs_f64() / sha_ring.as_secs_f64()
        );
    }
}
