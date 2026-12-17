//! Authenticated encryption at rest (RFC 8439 ChaCha20-Poly1305) for persistent
//! browser profile secrets such as `cookies.tsv` (Steg 4 M4.2).
//!
//! Format on disk:
//! - ASCII header line: `SLOPV1\n`
//! - Hex-encoded 12-byte random nonce + `\n`
//! - Hex-encoded ciphertext + 16-byte Poly1305 authentication tag + `\n`
//!
//! Master key management:
//! - On Windows, the 32-byte random key is wrapped with Windows DPAPI
//!   (`CryptProtectData` / `CryptUnprotectData`, bound to the current OS user)
//!   before being written to `<dir>/.slop_vault.key`.
//! - On Unix/Linux, the 32-byte random key is generated from the OS CSPRNG
//!   (`/dev/urandom`) and stored with strict `0600` owner-only permissions in
//!   `<dir>/.slop_vault.key` (or derived from `SLOP_VAULT_KEY` if explicitly
//!   provided by an external OS keyring wrapper).
//!
//! Plaintext legacy files without the `SLOPV1\n` header are still readable for
//! seamless migration and are transparently re-encrypted on the next save.

use std::io;
use std::path::{Path, PathBuf};

pub const VAULT_HEADER: &str = "SLOPV1\n";
const AAD: &[u8] = b"slopbrowse-cookie-vault-v1";

/// Overwrite `buf` with zeroes using volatile writes and a `SeqCst` compiler
/// fence so the optimizer cannot elide scrubbing sensitive key or plaintext
/// buffers from RAM.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned mutable reference to a `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[inline]
fn zeroize(buf: &mut [u8]) {
    zeroize_bytes(buf);
}

/// Derive a 32-byte master key from a `SLOP_VAULT_KEY` secret via SHA-256.
#[cfg_attr(windows, allow(dead_code))]
fn derive_env_vault_key(secret: &str) -> [u8; 32] {
    crate::sha::sha256(secret.as_bytes())
}

// ---------------------------------------------------------------------------
// RFC 8439 ChaCha20
// ---------------------------------------------------------------------------

#[inline]
fn rotl32(v: u32, n: u32) -> u32 {
    v.rotate_left(n)
}

#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = rotl32(s[d], 16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = rotl32(s[b], 12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = rotl32(s[d], 8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = rotl32(s[b], 7);
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865;
    state[1] = 0x3320_646e;
    state[2] = 0x7962_2d32;
    state[3] = 0x6b20_6574;
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32::from_le_bytes(nonce[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let mut work = state;
    for _ in 0..10 {
        quarter_round(&mut work, 0, 4, 8, 12);
        quarter_round(&mut work, 1, 5, 9, 13);
        quarter_round(&mut work, 2, 6, 10, 14);
        quarter_round(&mut work, 3, 7, 11, 15);
        quarter_round(&mut work, 0, 5, 10, 15);
        quarter_round(&mut work, 1, 6, 11, 12);
        quarter_round(&mut work, 2, 7, 8, 13);
        quarter_round(&mut work, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = work[i].wrapping_add(state[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    let mut ctr = counter;
    for chunk in data.chunks_mut(64) {
        let mut block = chacha20_block(key, ctr, nonce);
        ctr = ctr.wrapping_add(1);
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= *k;
        }
        zeroize(&mut block);
    }
}

// ---------------------------------------------------------------------------
// RFC 8439 Poly1305 (radix 2^26, constant-time)
// ---------------------------------------------------------------------------

fn poly1305_mac(otk: &[u8; 32], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut r_bytes = [0u8; 16];
    r_bytes.copy_from_slice(&otk[0..16]);
    r_bytes[3] &= 15;
    r_bytes[7] &= 15;
    r_bytes[11] &= 15;
    r_bytes[15] &= 15;
    r_bytes[4] &= 252;
    r_bytes[8] &= 252;
    r_bytes[12] &= 252;

    let t0 = u32::from_le_bytes(r_bytes[0..4].try_into().unwrap()) as u64;
    let t1 = u32::from_le_bytes(r_bytes[4..8].try_into().unwrap()) as u64;
    let t2 = u32::from_le_bytes(r_bytes[8..12].try_into().unwrap()) as u64;
    let t3 = u32::from_le_bytes(r_bytes[12..16].try_into().unwrap()) as u64;

    let r0 = t0 & 0x03ff_ffff;
    let r1 = ((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff;
    let r2 = ((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff;
    let r3 = ((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff;
    let r4 = t3 >> 8;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let mut h0: u64 = 0;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;
    let mut h3: u64 = 0;
    let mut h4: u64 = 0;

    let mut process_block = |block: &[u8], hibit: u64| {
        let mut buf = [0u8; 16];
        buf[..block.len()].copy_from_slice(block);
        if block.len() < 16 {
            buf[block.len()] = 1;
        }
        let b0 = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as u64;
        let b1 = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as u64;
        let b2 = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as u64;
        let b3 = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as u64;

        h0 += b0 & 0x03ff_ffff;
        h1 += ((b0 >> 26) | (b1 << 6)) & 0x03ff_ffff;
        h2 += ((b1 >> 20) | (b2 << 12)) & 0x03ff_ffff;
        h3 += ((b2 >> 14) | (b3 << 18)) & 0x03ff_ffff;
        h4 += (b3 >> 8) | hibit;

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        h0 = d0 & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        h1 = d1 & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        h2 = d2 & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        h3 = d3 & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        h4 = d4 & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    };

    let mut feed_padded = |bytes: &[u8]| {
        let mut chunks = bytes.chunks_exact(16);
        for chunk in chunks.by_ref() {
            process_block(chunk, 1 << 24);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut padded = [0u8; 16];
            padded[..rem.len()].copy_from_slice(rem);
            process_block(&padded, 1 << 24);
        }
    };

    feed_padded(aad);
    feed_padded(ciphertext);
    let mut lengths = [0u8; 16];
    lengths[0..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lengths[8..16].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    process_block(&lengths, 1 << 24);

    // Final carry propagation + conditional subtraction of p = 2^130 - 5.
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
    let nmask = !mask;
    h0 = (h0 & nmask) | (g0 & mask);
    h1 = (h1 & nmask) | (g1 & mask);
    h2 = (h2 & nmask) | (g2 & mask);
    h3 = (h3 & nmask) | (g3 & mask);
    h4 = (h4 & nmask) | (g4 & mask);

    let f0 = (h0 | (h1 << 26)) & 0xffff_ffff;
    let f1 = ((h1 >> 6) | (h2 << 20)) & 0xffff_ffff;
    let f2 = ((h2 >> 12) | (h3 << 14)) & 0xffff_ffff;
    let f3 = ((h3 >> 18) | (h4 << 8)) & 0xffff_ffff;

    let p0 = u32::from_le_bytes(otk[16..20].try_into().unwrap()) as u64;
    let p1 = u32::from_le_bytes(otk[20..24].try_into().unwrap()) as u64;
    let p2 = u32::from_le_bytes(otk[24..28].try_into().unwrap()) as u64;
    let p3 = u32::from_le_bytes(otk[28..32].try_into().unwrap()) as u64;

    let a0 = f0 + p0;
    let a1 = f1 + p1 + (a0 >> 32);
    let a2 = f2 + p2 + (a1 >> 32);
    let a3 = f3 + p3 + (a2 >> 32);

    let mut tag = [0u8; 16];
    tag[0..4].copy_from_slice(&(a0 as u32).to_le_bytes());
    tag[4..8].copy_from_slice(&(a1 as u32).to_le_bytes());
    tag[8..12].copy_from_slice(&(a2 as u32).to_le_bytes());
    tag[12..16].copy_from_slice(&(a3 as u32).to_le_bytes());
    zeroize(&mut r_bytes);
    tag
}

/// Seal `plaintext` with ChaCha20-Poly1305 (RFC 8439), returning `(ciphertext, tag)`.
pub fn aead_seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let mut poly_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&poly_block[0..32]);
    zeroize(&mut poly_block);
    let mut ct = plaintext.to_vec();
    chacha20_xor(key, 1, nonce, &mut ct);
    let tag = poly1305_mac(&otk, aad, &ct);
    zeroize(&mut otk);
    (ct, tag)
}

/// Open a ChaCha20-Poly1305 sealed message using constant-time tag comparison.
pub fn aead_open(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8], tag: &[u8; 16]) -> Option<Vec<u8>> {
    let mut poly_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&poly_block[0..32]);
    zeroize(&mut poly_block);
    let mut expected = poly1305_mac(&otk, aad, ciphertext);
    zeroize(&mut otk);
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(tag.iter()) {
        diff |= a ^ b;
    }
    zeroize(&mut expected);
    if diff != 0 {
        return None;
    }
    let mut pt = ciphertext.to_vec();
    chacha20_xor(key, 1, nonce, &mut pt);
    Some(pt)
}

// ---------------------------------------------------------------------------
// OS CSPRNG + profile master key management
// ---------------------------------------------------------------------------

/// Fill `buf` from the operating system's cryptographic random source.
pub fn os_random(buf: &mut [u8]) -> io::Result<()> {
    fill_os_random(buf)
}

fn fill_os_random(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")?;
        f.read_exact(buf)
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(h_algorithm: *mut core::ffi::c_void, pb_buffer: *mut u8, cb_buffer: u32, dw_flags: u32) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        // SAFETY: `buf` is a valid mutable byte slice of length `buf.len()`.
        let status = unsafe { BCryptGenRandom(core::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status >= 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!("BCryptGenRandom failed: {status:#x}")))
        }
    }
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> io::Result<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut core::ffi::c_void,
            p_prompt_struct: *mut core::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    let mut input = plain.to_vec();
    let in_blob = DataBlob { cb_data: input.len() as u32, pb_data: input.as_mut_ptr() };
    let mut out_blob = DataBlob { cb_data: 0, pb_data: core::ptr::null_mut() };
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    // SAFETY: Valid input/output DATA_BLOB pointers; output buffer freed with `LocalFree`.
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    zeroize(&mut input);
    if ok == 0 || out_blob.pb_data.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CryptProtectData` populated `pb_data` with `cb_data` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize).to_vec() };
    unsafe { LocalFree(out_blob.pb_data.cast()) };
    Ok(bytes)
}

#[cfg(windows)]
fn dpapi_unprotect(blob: &[u8]) -> io::Result<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut core::ffi::c_void,
            p_prompt_struct: *mut core::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    let mut input = blob.to_vec();
    let in_blob = DataBlob { cb_data: input.len() as u32, pb_data: input.as_mut_ptr() };
    let mut out_blob = DataBlob { cb_data: 0, pb_data: core::ptr::null_mut() };
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    // SAFETY: Valid input/output DATA_BLOB pointers; output buffer freed with `LocalFree`.
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            core::ptr::null_mut(),
            core::ptr::null(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CryptUnprotectData` populated `pb_data` with `cb_data` bytes.
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts_mut(out_blob.pb_data, out_blob.cb_data as usize);
        let copy = slice.to_vec();
        zeroize(slice);
        copy
    };
    unsafe { LocalFree(out_blob.pb_data.cast()) };
    Ok(bytes)
}

fn key_path_for(cookie_path: &Path) -> PathBuf {
    let dir = cookie_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(".slop_vault.key")
}

/// The profile's master key, kept in `.slop_vault.key` beside `anchor`
/// (made on first use): for stores that seal their own records with
/// [`aead_seal`], such as IndexedDB's files.
pub fn master_key(anchor: &Path) -> io::Result<[u8; 32]> {
    load_or_create_key(anchor)
}

fn load_or_create_key(cookie_path: &Path) -> io::Result<[u8; 32]> {
    #[cfg(not(windows))]
    if let Ok(mut env_secret) = std::env::var("SLOP_VAULT_KEY") {
        if !env_secret.is_empty() {
            let key = derive_env_vault_key(&env_secret);
            // SAFETY: scrubbing temporary UTF-8 string bytes before drop (zeroes are valid UTF-8).
            zeroize(unsafe { env_secret.as_bytes_mut() });
            return Ok(key);
        }
    }
    let kp = key_path_for(cookie_path);
    if let Ok(mut raw) = std::fs::read(&kp) {
        #[cfg(windows)]
        let mut plain = dpapi_unprotect(&raw)?;
        #[cfg(not(windows))]
        let mut plain = std::mem::take(&mut raw);
        zeroize(&mut raw);
        if plain.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&plain);
            zeroize(&mut plain);
            return Ok(key);
        }
        zeroize(&mut plain);
    }
    let mut key = [0u8; 32];
    fill_os_random(&mut key)?;
    if let Some(dir) = kp.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    #[cfg(windows)]
    let stored = dpapi_protect(&key)?;
    #[cfg(not(windows))]
    let mut stored = key.to_vec();

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let res = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&kp)
            .and_then(|mut f| f.write_all(&stored));
        zeroize(&mut stored);
        res?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&kp, &stored)?;
    }
    Ok(key)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = match pair[0] {
            b'0'..=b'9' => pair[0] - b'0',
            b'a'..=b'f' => pair[0] - b'a' + 10,
            b'A'..=b'F' => pair[0] - b'A' + 10,
            _ => return None,
        };
        let lo = match pair[1] {
            b'0'..=b'9' => pair[1] - b'0',
            b'a'..=b'f' => pair[1] - b'a' + 10,
            b'A'..=b'F' => pair[1] - b'A' + 10,
            _ => return None,
        };
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Encrypt a serialized cookie TSV payload into the authenticated `SLOPV1`
/// vault representation using the profile master key adjacent to `cookie_path`.
pub fn seal_for_file(cookie_path: &Path, plaintext: &str) -> io::Result<String> {
    let mut key = load_or_create_key(cookie_path)?;
    let mut nonce = [0u8; 12];
    let rand_res = fill_os_random(&mut nonce);
    if let Err(e) = rand_res {
        zeroize(&mut key);
        return Err(e);
    }
    let (mut ct, tag) = aead_seal(&key, &nonce, AAD, plaintext.as_bytes());
    zeroize(&mut key);
    ct.extend_from_slice(&tag);
    Ok(format!("{VAULT_HEADER}{}\n{}\n", hex_encode(&nonce), hex_encode(&ct)))
}

/// Decrypt an authenticated `SLOPV1` vault file, or transparently pass through
/// legacy plaintext cookie files for migration. Returns `None` if an encrypted
/// vault file fails Poly1305 authentication (tampered or wrong key).
pub fn open_for_file(cookie_path: &Path, raw: &str) -> Option<String> {
    let Some(rest) = raw.strip_prefix(VAULT_HEADER) else {
        // Legacy plaintext TSV file (will be re-saved encrypted on next persist).
        return Some(raw.to_string());
    };
    let mut lines = rest.lines();
    let nonce_bytes = hex_decode(lines.next()?)?;
    let payload = hex_decode(lines.next()?)?;
    if lines.next().is_some() || nonce_bytes.len() != 12 || payload.len() < 16 {
        return None;
    }
    let mut key = load_or_create_key(cookie_path).ok()?;
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&nonce_bytes);
    let (ct, tag_slice) = payload.split_at(payload.len() - 16);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(tag_slice);
    let pt = aead_open(&key, &nonce, AAD, ct, &tag);
    zeroize(&mut key);
    let pt = pt?;
    match String::from_utf8(pt) {
        Ok(s) => Some(s),
        Err(e) => {
            let mut bad = e.into_bytes();
            zeroize(&mut bad);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact RFC 8439 §2.8.2 AEAD_CHACHA20_POLY1305 test vector.
    #[test]
    fn rfc8439_aead_test_vector_matches_bit_for_bit() {
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f,
            0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47];
        let aad = [0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7];
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let expected_ct: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef, 0x7e, 0xc2,
            0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7, 0x36, 0xee, 0x62, 0xd6,
            0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa, 0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b,
            0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29, 0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36,
            0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77, 0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58,
            0xfa, 0xb3, 0x24, 0xe4, 0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc,
            0x3f, 0xf4, 0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a, 0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60, 0x06, 0x91,
        ];

        let (ct, tag) = aead_seal(&key, &nonce, &aad, pt);
        assert_eq!(ct.as_slice(), expected_ct.as_slice());
        assert_eq!(tag, expected_tag);

        let opened = aead_open(&key, &nonce, &aad, &ct, &tag).expect("decrypt valid");
        assert_eq!(opened.as_slice(), pt);

        // Tampering any single bit must fail authentication.
        let mut tampered = ct.clone();
        tampered[10] ^= 0x01;
        assert!(aead_open(&key, &nonce, &aad, &tampered, &tag).is_none());
    }

    #[test]
    fn cookie_vault_round_trips_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("slop-vault-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cookies.tsv");

        let plain = "bank.se\t1\t/\t1\t1\tstrict\t9999999999\tsid\tSUPER_SECRET_TOKEN\n";
        let sealed = seal_for_file(&path, plain).expect("seal");
        assert!(sealed.starts_with(VAULT_HEADER));
        assert!(!sealed.contains("SUPER_SECRET_TOKEN"), "plaintext secret must not appear on disk");

        let opened = open_for_file(&path, &sealed).expect("open valid");
        assert_eq!(opened, plain);

        // Flip a hex character in the ciphertext line -> must reject.
        let mut lines: Vec<String> = sealed.lines().map(String::from).collect();
        let last = lines.last_mut().unwrap();
        let flipped = if last.starts_with('0') { "1" } else { "0" };
        last.replace_range(0..1, flipped);
        let corrupted = format!("{}\n", lines.join("\n"));
        assert!(open_for_file(&path, &corrupted).is_none(), "tampered vault must be rejected");

        // Legacy plaintext migration still opens cleanly.
        assert_eq!(open_for_file(&path, plain).as_deref(), Some(plain));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zeroize_bytes_scrubs_buffer_and_env_key_derives_sha256() {
        let mut secret = [0xAAu8; 64];
        zeroize_bytes(&mut secret);
        assert!(secret.iter().all(|&b| b == 0), "buffer must be completely zeroed");

        let k1 = derive_env_vault_key("correct-horse-battery-staple");
        let k2 = derive_env_vault_key("correct-horse-battery-staple");
        let k3 = derive_env_vault_key("different-secret");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_eq!(k1, crate::sha::sha256(b"correct-horse-battery-staple"));
    }
}
