//! W3C Device Bound Session Credentials (DBSC) with a zero-dependency
//! Windows CNG hardware TPM 2.0 backend (`ncrypt.dll` / `MS_PLATFORM_CRYPTO_PROVIDER`).
//!
//! DBSC binds short-lived authentication cookies to a non-exportable hardware
//! ECDSA P-256 key stored inside the platform TPM. Even if a local infostealer
//! copies `cookies.tsv` and `.slop_vault.key`, the stolen session cookies cannot
//! be refreshed on another machine without the physical TPM key.
//!
//! Components:
//! - [`KeyBackend`] & [`WindowsTpmBackend`] (dynamic `LoadLibraryW("ncrypt.dll")`
//!   + `GetProcAddress`, graceful fallback when TPM 2.0 is unavailable).
//! - RFC 8941 structured-header parsers for `Sec-Session-Registration` and
//!   `Sec-Session-Challenge`.
//! - ES256 JWS proof builder (`typ: "dbsc+jwt"`, JWK export, base64url, `jti`,
//!   `aud`, `iat`).
//! - [`DbscSessionStore`] with scope matching, bound-cookie refresh checks,
//!   and `SLOPV1`-encrypted persistence via [`crate::vault`].

use slop_url::Url;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

/// Errors returned by DBSC key operations, header parsing, or JWT construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbscError {
    TpmUnavailable,
    KeyOpFailed(String),
    InvalidHeader(String),
    InvalidKeyBlob,
}

impl fmt::Display for DbscError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbscError::TpmUnavailable => f.write_str("TPM 2.0 platform crypto provider is unavailable"),
            DbscError::KeyOpFailed(msg) => write!(f, "DBSC key operation failed: {msg}"),
            DbscError::InvalidHeader(msg) => write!(f, "invalid DBSC header: {msg}"),
            DbscError::InvalidKeyBlob => f.write_str("invalid ECDSA P-256 public key blob"),
        }
    }
}

impl std::error::Error for DbscError {}

/// Uncompressed ECDSA P-256 public key coordinates (32-byte big-endian X and Y).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcP256PublicKey {
    pub x: [u8; 32],
    pub y: [u8; 32],
}

impl EcP256PublicKey {
    /// Serialize as a canonical RFC 7517 / RFC 7638 JWK JSON object.
    pub fn to_jwk_json(&self) -> String {
        format!(
            "{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}}",
            base64url_encode(&self.x),
            base64url_encode(&self.y)
        )
    }

    /// Parse a Windows CNG `BCRYPT_ECCPUBLIC_BLOB` (`dwMagic = "ECS1"`, `cbKey = 32`).
    pub fn from_cng_ecc_public_blob(blob: &[u8]) -> Result<Self, DbscError> {
        const BCRYPT_ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345; // "ECS1"
        if blob.len() < 8 + 64 {
            return Err(DbscError::InvalidKeyBlob);
        }
        let magic = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
        let cb_key = u32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]]);
        if magic != BCRYPT_ECDSA_PUBLIC_P256_MAGIC || cb_key != 32 {
            return Err(DbscError::InvalidKeyBlob);
        }
        let mut x = [0u8; 32];
        let mut y = [0u8; 32];
        x.copy_from_slice(&blob[8..40]);
        y.copy_from_slice(&blob[40..72]);
        Ok(Self { x, y })
    }
}

/// RFC 4648 §5 base64url encoding without `=` padding.
pub fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        }
    }
    out
}

/// RFC 4648 §5 base64url decoding (unpadded).
pub fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let v0 = val(chunk[0])?;
        let v1 = val(chunk[1])?;
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk.len() > 2 {
            let v2 = val(chunk[2])?;
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if chunk.len() > 3 {
                let v3 = val(chunk[3])?;
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Some(out)
}

/// Escape a UTF-8 string as a JSON string literal (including surrounding quotes).
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Generate a fresh, uncorrelatable CNG persisted key name for a DBSC session.
pub fn generate_key_name() -> String {
    let mut rand = [0u8; 16];
    if crate::vault::os_random(&mut rand).is_err() {
        let _ = crate::fill_secure_random(&mut rand);
    }
    let mut hex = String::with_capacity(32);
    for b in rand {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("slopbrowse-dbsc-{hex}")
}

// ---------------------------------------------------------------------------
// Hardware Key Backend (Windows CNG TPM 2.0 via dynamic ncrypt.dll)
// ---------------------------------------------------------------------------

/// Hardware-backed ECDSA P-256 key store for DBSC sessions.
pub trait KeyBackend: Send + Sync {
    /// Whether hardware key generation and signing is available on this host.
    fn is_available(&self) -> bool;
    /// Create a new non-exportable persisted ECDSA P-256 key named `key_name`.
    fn create_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError>;
    /// Export the public key coordinates for an existing persisted key.
    fn export_public_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError>;
    /// Sign a 32-byte SHA-256 digest, returning the 64-byte IEEE P1363 `(r || s)` signature.
    fn sign_sha256(&self, key_name: &str, digest: &[u8; 32]) -> Result<[u8; 64], DbscError>;
    /// Permanently delete the persisted key from the hardware store.
    fn delete_key(&self, key_name: &str) -> Result<(), DbscError>;
}

/// Return the default platform key backend (Windows CNG TPM 2.0 on Windows,
/// unavailable stub elsewhere).
pub fn default_backend() -> Arc<dyn KeyBackend> {
    #[cfg(windows)]
    {
        Arc::new(WindowsTpmBackend)
    }
    #[cfg(not(windows))]
    {
        Arc::new(UnavailableBackend)
    }
}

/// Probe whether hardware TPM 2.0 key binding is available on this machine.
pub fn is_tpm_available() -> bool {
    default_backend().is_available()
}

#[cfg(not(windows))]
pub struct UnavailableBackend;

#[cfg(not(windows))]
impl KeyBackend for UnavailableBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn create_key(&self, _key_name: &str) -> Result<EcP256PublicKey, DbscError> {
        Err(DbscError::TpmUnavailable)
    }
    fn export_public_key(&self, _key_name: &str) -> Result<EcP256PublicKey, DbscError> {
        Err(DbscError::TpmUnavailable)
    }
    fn sign_sha256(&self, _key_name: &str, _digest: &[u8; 32]) -> Result<[u8; 64], DbscError> {
        Err(DbscError::TpmUnavailable)
    }
    fn delete_key(&self, _key_name: &str) -> Result<(), DbscError> {
        Err(DbscError::TpmUnavailable)
    }
}

#[cfg(windows)]
pub struct WindowsTpmBackend;

#[cfg(windows)]
mod tpm_win {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    type SecurityStatus = i32;
    type NCryptProvHandle = usize;
    type NCryptKeyHandle = usize;

    type FnOpenStorageProvider = unsafe extern "system" fn(
        ph_provider: *mut NCryptProvHandle,
        psz_provider_name: *const u16,
        dw_flags: u32,
    ) -> SecurityStatus;

    type FnCreatePersistedKey = unsafe extern "system" fn(
        h_provider: NCryptProvHandle,
        ph_key: *mut NCryptKeyHandle,
        psz_alg_id: *const u16,
        psz_key_name: *const u16,
        dw_legacy_key_spec: u32,
        dw_flags: u32,
    ) -> SecurityStatus;

    type FnOpenKey = unsafe extern "system" fn(
        h_provider: NCryptProvHandle,
        ph_key: *mut NCryptKeyHandle,
        psz_key_name: *const u16,
        dw_legacy_key_spec: u32,
        dw_flags: u32,
    ) -> SecurityStatus;

    type FnFinalizeKey = unsafe extern "system" fn(h_key: NCryptKeyHandle, dw_flags: u32) -> SecurityStatus;

    type FnExportKey = unsafe extern "system" fn(
        h_key: NCryptKeyHandle,
        h_export_key: NCryptKeyHandle,
        psz_blob_type: *const u16,
        p_parameter_list: *const c_void,
        pb_output: *mut u8,
        cb_output: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> SecurityStatus;

    type FnSignHash = unsafe extern "system" fn(
        h_key: NCryptKeyHandle,
        p_padding_info: *const c_void,
        pb_hash_value: *const u8,
        cb_hash_value: u32,
        pb_signature: *mut u8,
        cb_signature: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> SecurityStatus;

    type FnDeleteKey = unsafe extern "system" fn(h_key: NCryptKeyHandle, dw_flags: u32) -> SecurityStatus;
    type FnFreeObject = unsafe extern "system" fn(h_object: usize) -> SecurityStatus;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    }

    struct NcryptApi {
        open_storage_provider: FnOpenStorageProvider,
        create_persisted_key: FnCreatePersistedKey,
        open_key: FnOpenKey,
        finalize_key: FnFinalizeKey,
        export_key: FnExportKey,
        sign_hash: FnSignHash,
        delete_key: FnDeleteKey,
        free_object: FnFreeObject,
    }

    // SAFETY: Function pointers loaded from the process-lifetime system DLL `ncrypt.dll`
    // are immutable and safe to call concurrently across threads.
    unsafe impl Send for NcryptApi {}
    unsafe impl Sync for NcryptApi {}

    static NCRYPT: OnceLock<Option<NcryptApi>> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn load_ncrypt() -> Option<&'static NcryptApi> {
        NCRYPT
            .get_or_init(|| unsafe {
                let dll = wide("ncrypt.dll");
                let module = LoadLibraryW(dll.as_ptr());
                if module.is_null() {
                    return None;
                }
                let sym = |name: &[u8]| -> Option<*const c_void> {
                    let p = GetProcAddress(module, name.as_ptr());
                    if p.is_null() { None } else { Some(p) }
                };
                Some(NcryptApi {
                    open_storage_provider: std::mem::transmute::<*const c_void, FnOpenStorageProvider>(sym(b"NCryptOpenStorageProvider\0")?),
                    create_persisted_key: std::mem::transmute::<*const c_void, FnCreatePersistedKey>(sym(b"NCryptCreatePersistedKey\0")?),
                    open_key: std::mem::transmute::<*const c_void, FnOpenKey>(sym(b"NCryptOpenKey\0")?),
                    finalize_key: std::mem::transmute::<*const c_void, FnFinalizeKey>(sym(b"NCryptFinalizeKey\0")?),
                    export_key: std::mem::transmute::<*const c_void, FnExportKey>(sym(b"NCryptExportKey\0")?),
                    sign_hash: std::mem::transmute::<*const c_void, FnSignHash>(sym(b"NCryptSignHash\0")?),
                    delete_key: std::mem::transmute::<*const c_void, FnDeleteKey>(sym(b"NCryptDeleteKey\0")?),
                    free_object: std::mem::transmute::<*const c_void, FnFreeObject>(sym(b"NCryptFreeObject\0")?),
                })
            })
            .as_ref()
    }

    struct NcryptGuard {
        api: &'static NcryptApi,
        handle: usize,
    }

    impl NcryptGuard {
        fn new(api: &'static NcryptApi, handle: usize) -> Self {
            Self { api, handle }
        }
        fn disarm(mut self) -> usize {
            let h = self.handle;
            self.handle = 0;
            h
        }
    }

    impl Drop for NcryptGuard {
        fn drop(&mut self) {
            if self.handle != 0 {
                unsafe {
                    (self.api.free_object)(self.handle);
                }
            }
        }
    }

    const MS_PLATFORM_CRYPTO_PROVIDER: &str = "Microsoft Platform Crypto Provider";
    const NCRYPT_ECDSA_P256_ALGORITHM: &str = "ECDSA_P256";
    const BCRYPT_ECCPUBLIC_BLOB: &str = "ECCPUBLICBLOB";

    fn open_tpm_provider() -> Result<(&'static NcryptApi, NcryptGuard), DbscError> {
        let api = load_ncrypt().ok_or(DbscError::TpmUnavailable)?;
        let prov_name = wide(MS_PLATFORM_CRYPTO_PROVIDER);
        let mut prov: NCryptProvHandle = 0;
        let status = unsafe { (api.open_storage_provider)(&mut prov, prov_name.as_ptr(), 0) };
        if status != 0 || prov == 0 {
            return Err(DbscError::TpmUnavailable);
        }
        Ok((api, NcryptGuard::new(api, prov)))
    }

    fn export_pub(api: &'static NcryptApi, h_key: NCryptKeyHandle) -> Result<EcP256PublicKey, DbscError> {
        let blob_type = wide(BCRYPT_ECCPUBLIC_BLOB);
        let mut needed: u32 = 0;
        let status = unsafe {
            (api.export_key)(h_key, 0, blob_type.as_ptr(), ptr::null(), ptr::null_mut(), 0, &mut needed, 0)
        };
        if status != 0 || needed < 72 || needed > 1024 {
            return Err(DbscError::KeyOpFailed(format!("NCryptExportKey size failed: {status:#010x}")));
        }
        let mut buf = vec![0u8; needed as usize];
        let mut written: u32 = 0;
        let status = unsafe {
            (api.export_key)(h_key, 0, blob_type.as_ptr(), ptr::null(), buf.as_mut_ptr(), needed, &mut written, 0)
        };
        if status != 0 {
            return Err(DbscError::KeyOpFailed(format!("NCryptExportKey failed: {status:#010x}")));
        }
        EcP256PublicKey::from_cng_ecc_public_blob(&buf[..written as usize])
    }

    impl KeyBackend for WindowsTpmBackend {
        fn is_available(&self) -> bool {
            open_tpm_provider().is_ok()
        }

        fn create_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError> {
            let (api, prov) = open_tpm_provider()?;
            let alg = wide(NCRYPT_ECDSA_P256_ALGORITHM);
            let name = wide(key_name);
            let mut h_key: NCryptKeyHandle = 0;
            // dwFlags = 0 -> private key is strictly non-exportable inside the TPM.
            let status = unsafe { (api.create_persisted_key)(prov.handle, &mut h_key, alg.as_ptr(), name.as_ptr(), 0, 0) };
            if status != 0 || h_key == 0 {
                return Err(DbscError::KeyOpFailed(format!("NCryptCreatePersistedKey failed: {status:#010x}")));
            }
            let key = NcryptGuard::new(api, h_key);
            let status = unsafe { (api.finalize_key)(key.handle, 0) };
            if status != 0 {
                return Err(DbscError::KeyOpFailed(format!("NCryptFinalizeKey failed: {status:#010x}")));
            }
            export_pub(api, key.handle)
        }

        fn export_public_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError> {
            let (api, prov) = open_tpm_provider()?;
            let name = wide(key_name);
            let mut h_key: NCryptKeyHandle = 0;
            let status = unsafe { (api.open_key)(prov.handle, &mut h_key, name.as_ptr(), 0, 0) };
            if status != 0 || h_key == 0 {
                return Err(DbscError::KeyOpFailed(format!("NCryptOpenKey failed: {status:#010x}")));
            }
            let key = NcryptGuard::new(api, h_key);
            export_pub(api, key.handle)
        }

        fn sign_sha256(&self, key_name: &str, digest: &[u8; 32]) -> Result<[u8; 64], DbscError> {
            let (api, prov) = open_tpm_provider()?;
            let name = wide(key_name);
            let mut h_key: NCryptKeyHandle = 0;
            let status = unsafe { (api.open_key)(prov.handle, &mut h_key, name.as_ptr(), 0, 0) };
            if status != 0 || h_key == 0 {
                return Err(DbscError::KeyOpFailed(format!("NCryptOpenKey failed: {status:#010x}")));
            }
            let key = NcryptGuard::new(api, h_key);
            let mut sig = [0u8; 64];
            let mut written: u32 = 0;
            // ECDSA P-256 CNG signs a 32-byte SHA-256 hash directly into 64-byte IEEE P1363 (r || s).
            let status = unsafe {
                (api.sign_hash)(
                    key.handle,
                    ptr::null(),
                    digest.as_ptr(),
                    digest.len() as u32,
                    sig.as_mut_ptr(),
                    sig.len() as u32,
                    &mut written,
                    0,
                )
            };
            if status != 0 || written != 64 {
                return Err(DbscError::KeyOpFailed(format!(
                    "NCryptSignHash failed: {status:#010x} (written={written})"
                )));
            }
            Ok(sig)
        }

        fn delete_key(&self, key_name: &str) -> Result<(), DbscError> {
            let (api, prov) = open_tpm_provider()?;
            let name = wide(key_name);
            let mut h_key: NCryptKeyHandle = 0;
            let status = unsafe { (api.open_key)(prov.handle, &mut h_key, name.as_ptr(), 0, 0) };
            if status != 0 || h_key == 0 {
                return Err(DbscError::KeyOpFailed(format!("NCryptOpenKey failed: {status:#010x}")));
            }
            let key = NcryptGuard::new(api, h_key);
            let status = unsafe { (api.delete_key)(key.handle, 0) };
            if status == 0 {
                // `NCryptDeleteKey` frees the key handle on success.
                let _ = key.disarm();
                Ok(())
            } else {
                Err(DbscError::KeyOpFailed(format!("NCryptDeleteKey failed: {status:#010x}")))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust RFC 8941 Structured Header Parsers (DBSC)
// ---------------------------------------------------------------------------

/// A parsed `Sec-Session-Registration` instruction, e.g.:
/// `(ES256 RS256); path="/RotateBoundCookies"; challenge="abc"; authorization="tok"`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRegistration {
    pub algorithms: Vec<String>,
    pub path: String,
    pub challenge: Option<String>,
    pub authorization: Option<String>,
}

impl SessionRegistration {
    pub fn supports_es256(&self) -> bool {
        self.algorithms.iter().any(|a| a == "ES256")
    }
}

/// A parsed `Sec-Session-Challenge` header, e.g.:
/// `"challenge_value"; id="session_123"`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChallenge {
    pub challenge: String,
    pub session_id: Option<String>,
}

fn skip_ows(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

/// Parse an RFC 8941 quoted string `"..."` with `\"` and `\\` unescaping.
fn parse_sf_string(input: &str) -> Option<(String, &str)> {
    let rest = input.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &rest[idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                if esc == '"' || esc == '\\' {
                    out.push(esc);
                } else {
                    return None;
                }
            }
            c if (c as u32) < 0x20 || c == '\x7f' => return None,
            c => out.push(c),
        }
    }
    None
}

/// Parse an RFC 8941 token (`ALPHA / "*"` followed by `tchar / ":" / "/"`).
fn parse_sf_token(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'*') {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~:/".contains(&b) {
            end += 1;
        } else {
            break;
        }
    }
    Some((&input[..end], &input[end..]))
}

/// Parse RFC 8941 parameters (`;key=value;flag`) following a list item.
fn parse_sf_params(mut rest: &str) -> Result<(Vec<(String, Option<String>)>, &str), DbscError> {
    let mut params = Vec::new();
    loop {
        rest = skip_ows(rest);
        let Some(after_semi) = rest.strip_prefix(';') else {
            break;
        };
        rest = skip_ows(after_semi);
        let key_end = rest
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'*'))
            .count();
        if key_end == 0 {
            return Err(DbscError::InvalidHeader("empty parameter key".into()));
        }
        let key = rest[..key_end].to_string();
        rest = &rest[key_end..];
        if let Some(after_eq) = rest.strip_prefix('=') {
            let after_eq = skip_ows(after_eq);
            if after_eq.starts_with('"') {
                let (val, next) = parse_sf_string(after_eq)
                    .ok_or_else(|| DbscError::InvalidHeader("malformed string parameter".into()))?;
                params.push((key, Some(val)));
                rest = next;
            } else if let Some((tok, next)) = parse_sf_token(after_eq) {
                params.push((key, Some(tok.to_string())));
                rest = next;
            } else {
                // Skip simple bare values (e.g. `?1`, integers) until `;` or `,`.
                let val_end = after_eq.find([';', ',']).unwrap_or(after_eq.len());
                let val = after_eq[..val_end].trim().to_string();
                params.push((key, Some(val)));
                rest = &after_eq[val_end..];
            }
        } else {
            params.push((key, None));
        }
    }
    Ok((params, rest))
}

/// Parse one or more comma-separated `Sec-Session-Registration` entries.
pub fn parse_session_registration(header: &str) -> Vec<SessionRegistration> {
    let mut results = Vec::new();
    let mut rest = header;
    loop {
        rest = skip_ows(rest);
        if rest.is_empty() {
            break;
        }
        let Some(after_open) = rest.strip_prefix('(') else {
            break;
        };
        rest = after_open;
        let mut algorithms = Vec::new();
        loop {
            rest = skip_ows(rest);
            if let Some(after_close) = rest.strip_prefix(')') {
                rest = after_close;
                break;
            }
            let Some((tok, next)) = parse_sf_token(rest) else {
                return results;
            };
            algorithms.push(tok.to_string());
            rest = next;
            // Skip any inner item parameters if present.
            if let Ok((_, after_p)) = parse_sf_params(rest) {
                rest = after_p;
            }
        }
        let Ok((params, after_params)) = parse_sf_params(rest) else {
            break;
        };
        rest = skip_ows(after_params);

        let mut path = None;
        let mut challenge = None;
        let mut authorization = None;
        for (k, v) in params {
            match (k.as_str(), v) {
                ("path", Some(p)) if !p.is_empty() && !p.bytes().any(|b| b < 0x20 || b == 0x7f) => path = Some(p),
                ("challenge", Some(c)) => challenge = Some(c),
                ("authorization", Some(a)) => authorization = Some(a),
                _ => {}
            }
        }
        if !algorithms.is_empty() {
            if let Some(path) = path {
                results.push(SessionRegistration {
                    algorithms,
                    path,
                    challenge,
                    authorization,
                });
            }
        }
        if let Some(after_comma) = rest.strip_prefix(',') {
            rest = after_comma;
        } else {
            break;
        }
    }
    results
}

/// Parse a `Sec-Session-Challenge` header value (`"challenge"; id="session-id"`).
pub fn parse_session_challenge(header: &str) -> Option<SessionChallenge> {
    let rest = skip_ows(header);
    let (challenge, after_str) = parse_sf_string(rest)?;
    if challenge.is_empty() {
        return None;
    }
    let (params, _) = parse_sf_params(after_str).ok()?;
    let mut session_id = None;
    for (k, v) in params {
        if k == "id" {
            if let Some(id) = v.filter(|s| !s.is_empty()) {
                session_id = Some(id);
            }
        }
    }
    Some(SessionChallenge { challenge, session_id })
}

// ---------------------------------------------------------------------------
// ES256 DBSC JWT Proof Builder
// ---------------------------------------------------------------------------

/// Build an ES256 `dbsc+jwt` proof signed with the provided SHA-256 signer.
///
/// - `public_key`: include `"jwk"` in the protected header during registration
///   (`Some`), or omit on subsequent session refreshes (`None`).
/// - `aud`: the target registration or refresh URL.
/// - `iat`: issued-at Unix timestamp in seconds.
/// - `challenge`: optional server challenge placed in `"jti"`.
/// - `authorization`: optional authorization value echoed from registration.
pub fn build_jwt_proof(
    aud: &str,
    iat: i64,
    challenge: Option<&str>,
    authorization: Option<&str>,
    public_key: Option<&EcP256PublicKey>,
    sign_sha256: impl FnOnce(&[u8; 32]) -> Result<[u8; 64], DbscError>,
) -> Result<String, DbscError> {
    let header_json = match public_key {
        Some(pk) => format!(
            "{{\"alg\":\"ES256\",\"jwk\":{},\"typ\":\"dbsc+jwt\"}}",
            pk.to_jwk_json()
        ),
        None => "{\"alg\":\"ES256\",\"typ\":\"dbsc+jwt\"}".to_string(),
    };

    let mut payload_json = format!("{{\"aud\":{},\"iat\":{iat}", json_string(aud));
    if let Some(jti) = challenge {
        payload_json.push_str(",\"jti\":");
        payload_json.push_str(&json_string(jti));
    }
    if let Some(auth) = authorization {
        payload_json.push_str(",\"authorization\":");
        payload_json.push_str(&json_string(auth));
    }
    payload_json.push('}');

    let signing_input = format!(
        "{}.{}",
        base64url_encode(header_json.as_bytes()),
        base64url_encode(payload_json.as_bytes())
    );
    let digest = crate::sha::sha256(signing_input.as_bytes());
    let sig = sign_sha256(&digest)?;
    Ok(format!("{signing_input}.{}", base64url_encode(&sig)))
}

// ---------------------------------------------------------------------------
// DBSC Session Scope, Store & Encrypted Persistence
// ---------------------------------------------------------------------------

/// One include/exclude rule inside a DBSC session's `scope_specification`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbscScopeRule {
    pub include: bool,
    /// Exact host (`"mail.google.com"`) or wildcard (`"*.google.com"`).
    pub host_pattern: String,
    /// Path prefix (e.g. `"/"` or `"/mail/"`).
    pub path_prefix: String,
}

impl DbscScopeRule {
    fn matches_host(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        let pat = self.host_pattern.to_ascii_lowercase();
        if let Some(suffix) = pat.strip_prefix("*.") {
            host == suffix || host.strip_suffix(suffix).is_some_and(|rest| rest.ends_with('.'))
        } else {
            host == pat
        }
    }

    fn matches_path(&self, path: &str) -> bool {
        let path = if path.is_empty() { "/" } else { path };
        if self.path_prefix.is_empty() || self.path_prefix == "/" {
            return true;
        }
        match path.strip_prefix(&self.path_prefix) {
            Some(rest) => rest.is_empty() || self.path_prefix.ends_with('/') || rest.starts_with('/'),
            None => false,
        }
    }

    fn matches(&self, host: &str, path: &str) -> bool {
        self.matches_host(host) && self.matches_path(path)
    }
}

/// Scope of requests covered by a DBSC session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbscScope {
    /// Origin that registered the session (e.g. `"https://accounts.google.com"`).
    pub origin: String,
    /// Whether the session applies across the entire schemeful site (e.g. `*.google.com`).
    pub include_site: bool,
    /// Ordered include/exclude rules evaluated before the default.
    pub rules: Vec<DbscScopeRule>,
}

impl DbscScope {
    /// Returns `true` if `url` falls within this DBSC session's scope.
    ///
    /// Security invariant: a DBSC session can NEVER match a URL outside its
    /// own schemeful site (when `include_site` is true) or outside its exact
    /// origin (when `include_site` is false), regardless of rule patterns.
    pub fn matches(&self, url: &Url) -> bool {
        let Ok(origin_url) = Url::parse(&self.origin) else {
            return false;
        };
        if !crate::mixed::potentially_trustworthy(url) || !crate::mixed::potentially_trustworthy(&origin_url) {
            return false;
        }
        let same_orig = crate::same_origin(&origin_url, url);
        let same_site = crate::cookies::schemeful_site(&origin_url).is_some()
            && crate::cookies::schemeful_site(&origin_url) == crate::cookies::schemeful_site(url);
        if self.include_site {
            if !same_site {
                return false;
            }
        } else if !same_orig {
            return false;
        }

        let host = url.host().unwrap_or("");
        let path = url.path();
        for rule in &self.rules {
            if rule.matches(host, path) {
                return rule.include;
            }
        }
        if self.include_site { same_site } else { same_orig }
    }
}

/// One short-lived cookie bound to a DBSC session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundCookieSpec {
    pub name: String,
    pub domain: String,
    pub path: String,
}

/// A registered Device Bound Session Credential entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbscSession {
    pub id: String,
    pub origin: String,
    pub refresh_url: String,
    pub key_name: String,
    pub scope: DbscScope,
    pub credentials: Vec<BoundCookieSpec>,
    pub active_challenge: Option<String>,
}

/// In-memory & vault-persisted store of active DBSC sessions.
pub struct DbscSessionStore {
    sessions: Vec<DbscSession>,
    pending_registrations: Vec<(String, SessionRegistration)>,
    backend: Arc<dyn KeyBackend>,
}

impl Default for DbscSessionStore {
    fn default() -> Self {
        Self::new(default_backend())
    }
}

impl DbscSessionStore {
    pub fn new(backend: Arc<dyn KeyBackend>) -> Self {
        Self {
            sessions: Vec::new(),
            pending_registrations: Vec::new(),
            backend,
        }
    }

    pub fn backend(&self) -> &Arc<dyn KeyBackend> {
        &self.backend
    }

    pub fn is_available(&self) -> bool {
        self.backend.is_available()
    }

    pub fn sessions(&self) -> &[DbscSession] {
        &self.sessions
    }

    pub fn pending_registrations(&self) -> &[(String, SessionRegistration)] {
        &self.pending_registrations
    }

    /// Insert or replace a DBSC session (matched by `(origin, id)`).
    pub fn upsert(&mut self, session: DbscSession) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|s| s.origin == session.origin && s.id == session.id)
        {
            *existing = session;
        } else {
            self.sessions.push(session);
        }
    }

    /// Remove a session and delete its hardware key from the TPM.
    pub fn remove_session(&mut self, origin: &str, id: &str) -> bool {
        if let Some(idx) = self.sessions.iter().position(|s| s.origin == origin && s.id == id) {
            let removed = self.sessions.remove(idx);
            let _ = self.backend.delete_key(&removed.key_name);
            true
        } else {
            false
        }
    }

    /// Clear all sessions and delete every associated TPM key.
    pub fn clear(&mut self) {
        for session in self.sessions.drain(..) {
            let _ = self.backend.delete_key(&session.key_name);
        }
        self.pending_registrations.clear();
    }

    /// Record a server-sent `Sec-Session-Registration` instruction for an `https:` origin.
    pub fn note_registration(&mut self, response_url: &Url, header_value: &str) -> usize {
        if !crate::mixed::potentially_trustworthy(response_url) {
            return 0;
        }
        let Some(origin) = origin_of(response_url) else {
            return 0;
        };
        let regs = parse_session_registration(header_value);
        let mut added = 0;
        for reg in regs {
            if reg.supports_es256() {
                if self.pending_registrations.len() >= 64 {
                    self.pending_registrations.remove(0);
                }
                self.pending_registrations.push((origin.clone(), reg));
                added += 1;
            }
        }
        added
    }

    /// Record a `Sec-Session-Challenge` for matching session(s) on `response_url`'s origin.
    pub fn note_challenge(&mut self, response_url: &Url, header_value: &str) -> bool {
        if !crate::mixed::potentially_trustworthy(response_url) {
            return false;
        }
        let Some(origin) = origin_of(response_url) else {
            return false;
        };
        let Some(chal) = parse_session_challenge(header_value) else {
            return false;
        };
        let mut updated = false;
        for session in &mut self.sessions {
            if session.origin == origin && chal.session_id.as_deref().is_none_or(|id| id == session.id) {
                session.active_challenge = Some(chal.challenge.clone());
                updated = true;
            }
        }
        updated
    }

    /// Return all DBSC sessions whose scope covers `url` and for which at least
    /// one bound cookie is missing from `cookie_header`.
    ///
    /// Never triggers on a session's own `refresh_url` to avoid infinite loops.
    pub fn sessions_needing_refresh(&self, url: &Url, cookie_header: &str) -> Vec<DbscSession> {
        let url_str = url.without_fragment().to_string();
        self.sessions
            .iter()
            .filter(|s| s.refresh_url != url_str)
            .filter(|s| s.scope.matches(url))
            .filter(|s| {
                s.credentials
                    .iter()
                    .any(|cred| !cookie_header_contains(cookie_header, &cred.name))
            })
            .cloned()
            .collect()
    }

    /// Build a fresh ES256 registration proof using a newly generated hardware key.
    pub fn create_registration_proof(
        &self,
        refresh_url: &str,
        reg: &SessionRegistration,
        now: i64,
    ) -> Result<(String, String), DbscError> {
        let key_name = generate_key_name();
        let pub_key = self.backend.create_key(&key_name)?;
        let jwt = build_jwt_proof(
            refresh_url,
            now,
            reg.challenge.as_deref(),
            reg.authorization.as_deref(),
            Some(&pub_key),
            |digest| self.backend.sign_sha256(&key_name, digest),
        )?;
        Ok((key_name, jwt))
    }

    /// Build a refresh proof JWT for an existing session using its hardware key.
    pub fn create_refresh_proof(&self, session: &DbscSession, now: i64) -> Result<String, DbscError> {
        build_jwt_proof(
            &session.refresh_url,
            now,
            session.active_challenge.as_deref(),
            None,
            None,
            |digest| self.backend.sign_sha256(&session.key_name, digest),
        )
    }

    /// Serialize sessions to TSV (private keys are NEVER stored — only TPM key names).
    pub fn to_tsv(&self) -> String {
        let mut out = String::from("# slopbrowse dbsc v1\n");
        for s in &self.sessions {
            let creds: Vec<String> = s
                .credentials
                .iter()
                .map(|c| format!("{}|{}|{}", escape_field(&c.name), escape_field(&c.domain), escape_field(&c.path)))
                .collect();
            let rules: Vec<String> = s
                .scope
                .rules
                .iter()
                .map(|r| {
                    format!(
                        "{}|{}|{}",
                        if r.include { "1" } else { "0" },
                        escape_field(&r.host_pattern),
                        escape_field(&r.path_prefix)
                    )
                })
                .collect();
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                escape_field(&s.id),
                escape_field(&s.origin),
                escape_field(&s.refresh_url),
                escape_field(&s.key_name),
                if s.scope.include_site { "1" } else { "0" },
                rules.join(","),
                creds.join(","),
            ));
        }
        out
    }

    /// Load sessions from a TSV document produced by [`Self::to_tsv`].
    pub fn load_tsv(&mut self, data: &str) {
        for line in data.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 7 {
                continue;
            }
            let id = unescape_field(parts[0]);
            let origin = unescape_field(parts[1]);
            let refresh_url = unescape_field(parts[2]);
            let key_name = unescape_field(parts[3]);
            if id.is_empty() || origin.is_empty() || refresh_url.is_empty() || key_name.is_empty() {
                continue;
            }
            let include_site = parts[4] == "1";
            let mut rules = Vec::new();
            if !parts[5].is_empty() {
                for raw_rule in parts[5].split(',') {
                    let rp: Vec<&str> = raw_rule.split('|').collect();
                    if rp.len() == 3 {
                        rules.push(DbscScopeRule {
                            include: rp[0] == "1",
                            host_pattern: unescape_field(rp[1]),
                            path_prefix: unescape_field(rp[2]),
                        });
                    }
                }
            }
            let mut credentials = Vec::new();
            if !parts[6].is_empty() {
                for raw_cred in parts[6].split(',') {
                    let cp: Vec<&str> = raw_cred.split('|').collect();
                    if cp.len() == 3 {
                        credentials.push(BoundCookieSpec {
                            name: unescape_field(cp[0]),
                            domain: unescape_field(cp[1]),
                            path: unescape_field(cp[2]),
                        });
                    }
                }
            }
            self.upsert(DbscSession {
                id,
                origin: origin.clone(),
                refresh_url,
                key_name,
                scope: DbscScope {
                    origin,
                    include_site,
                    rules,
                },
                credentials,
                active_challenge: None,
            });
        }
    }

    /// Seal and save session metadata to `path` via [`crate::vault::seal_for_file`].
    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        let plain = self.to_tsv();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let sealed = crate::vault::seal_for_file(path, &plain)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, sealed)?;
        std::fs::rename(&tmp, path)
    }

    /// Load and decrypt session metadata from `path` via [`crate::vault::open_for_file`].
    pub fn load_from_file(&mut self, path: &Path) -> std::io::Result<()> {
        let raw = std::fs::read_to_string(path)?;
        let Some(plain) = crate::vault::open_for_file(path, &raw) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "DBSC vault authentication failed",
            ));
        };
        self.load_tsv(&plain);
        Ok(())
    }
}

fn origin_of(url: &Url) -> Option<String> {
    let host = url.host()?;
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

fn cookie_header_contains(cookie_header: &str, name: &str) -> bool {
    cookie_header.split(';').any(|pair| {
        let pair = pair.trim();
        match pair.split_once('=') {
            Some((k, _)) => k.trim() == name,
            None => false,
        }
    })
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            ',' => out.push_str("%2C"),
            '|' => out.push_str("%7C"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MockKeyBackend {
        keys: Mutex<HashMap<String, EcP256PublicKey>>,
    }

    impl MockKeyBackend {
        fn new() -> Self {
            Self {
                keys: Mutex::new(HashMap::new()),
            }
        }
    }

    impl KeyBackend for MockKeyBackend {
        fn is_available(&self) -> bool {
            true
        }
        fn create_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError> {
            let mut x = [0x11u8; 32];
            let mut y = [0x22u8; 32];
            x[0] = 0xAB;
            y[31] = 0xCD;
            let pk = EcP256PublicKey { x, y };
            self.keys.lock().unwrap().insert(key_name.to_string(), pk.clone());
            Ok(pk)
        }
        fn export_public_key(&self, key_name: &str) -> Result<EcP256PublicKey, DbscError> {
            self.keys
                .lock()
                .unwrap()
                .get(key_name)
                .cloned()
                .ok_or_else(|| DbscError::KeyOpFailed("missing key".into()))
        }
        fn sign_sha256(&self, key_name: &str, digest: &[u8; 32]) -> Result<[u8; 64], DbscError> {
            if !self.keys.lock().unwrap().contains_key(key_name) {
                return Err(DbscError::KeyOpFailed("unknown key".into()));
            }
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(digest);
            sig[32..].copy_from_slice(&crate::sha::sha256(digest));
            Ok(sig)
        }
        fn delete_key(&self, key_name: &str) -> Result<(), DbscError> {
            self.keys.lock().unwrap().remove(key_name);
            Ok(())
        }
    }

    #[test]
    fn parses_sec_session_registration_and_challenge_headers() {
        let regs = parse_session_registration(
            r#"(ES256 RS256); path="/RotateBoundCookies"; challenge="chal\"123"; authorization="auth_tok""#,
        );
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].algorithms, vec!["ES256", "RS256"]);
        assert!(regs[0].supports_es256());
        assert_eq!(regs[0].path, "/RotateBoundCookies");
        assert_eq!(regs[0].challenge.as_deref(), Some("chal\"123"));
        assert_eq!(regs[0].authorization.as_deref(), Some("auth_tok"));

        // Multiple registrations separated by comma.
        let multi = parse_session_registration(
            r#"(RS256); path="/legacy", (ES256); path="/modern"; challenge="c2""#,
        );
        assert_eq!(multi.len(), 2);
        assert!(!multi[0].supports_es256());
        assert!(multi[1].supports_es256());
        assert_eq!(multi[1].path, "/modern");

        // Malformed registrations (missing path or control chars) are skipped.
        assert!(parse_session_registration("(ES256); challenge=\"no-path\"").is_empty());
        assert!(parse_session_registration("(ES256); path=\"/bad\r\n\"").is_empty());

        // Sec-Session-Challenge parsing.
        let ch = parse_session_challenge(r#""nonce-xyz-99"; id="sess_42""#).unwrap();
        assert_eq!(ch.challenge, "nonce-xyz-99");
        assert_eq!(ch.session_id.as_deref(), Some("sess_42"));

        let ch_no_id = parse_session_challenge(r#""only-nonce""#).unwrap();
        assert_eq!(ch_no_id.challenge, "only-nonce");
        assert_eq!(ch_no_id.session_id, None);
        assert!(parse_session_challenge(r#""""#).is_none());
    }

    #[test]
    fn builds_es256_dbsc_jwt_proof_with_jwk_and_claims() {
        let pk = EcP256PublicKey {
            x: [0x42; 32],
            y: [0x99; 32],
        };
        let jwt = build_jwt_proof(
            "https://accounts.google.com/RotateBoundCookies",
            1_700_000_000,
            Some("chal-\"quote\"\\slash"),
            Some("auth-1"),
            Some(&pk),
            |digest| {
                let mut sig = [0u8; 64];
                sig[..32].copy_from_slice(digest);
                sig[32..].fill(0xEE);
                Ok(sig)
            },
        )
        .unwrap();

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header = String::from_utf8(base64url_decode(parts[0]).unwrap()).unwrap();
        let payload = String::from_utf8(base64url_decode(parts[1]).unwrap()).unwrap();
        let sig = base64url_decode(parts[2]).unwrap();

        assert!(header.contains(r#""alg":"ES256""#));
        assert!(header.contains(r#""typ":"dbsc+jwt""#));
        assert!(header.contains(r#""kty":"EC""#));
        assert!(header.contains(r#""crv":"P-256""#));
        assert!(payload.contains(r#""aud":"https://accounts.google.com/RotateBoundCookies""#));
        assert!(payload.contains(r#""iat":1700000000"#));
        assert!(payload.contains(r#""jti":"chal-\"quote\"\\slash""#));
        assert!(payload.contains(r#""authorization":"auth-1""#));
        assert_eq!(sig.len(), 64);

        // Verify signature covers exact SHA-256(header.payload).
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert_eq!(&sig[..32], &crate::sha::sha256(signing_input.as_bytes()));

        // Refresh proof omits `jwk`.
        let refresh_jwt = build_jwt_proof(
            "https://accounts.google.com/RotateBoundCookies",
            1_700_000_060,
            Some("next-chal"),
            None,
            None,
            |_| Ok([0xAA; 64]),
        )
        .unwrap();
        let hdr = String::from_utf8(base64url_decode(refresh_jwt.split('.').next().unwrap()).unwrap()).unwrap();
        assert_eq!(hdr, r#"{"alg":"ES256","typ":"dbsc+jwt"}"#);
    }

    #[test]
    fn cng_ecc_public_blob_parses_valid_and_rejects_bad_magic() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0x3153_4345u32.to_le_bytes()); // "ECS1"
        blob.extend_from_slice(&32u32.to_le_bytes());
        blob.extend_from_slice(&[0x12; 32]);
        blob.extend_from_slice(&[0x34; 32]);
        let pk = EcP256PublicKey::from_cng_ecc_public_blob(&blob).unwrap();
        assert_eq!(pk.x, [0x12; 32]);
        assert_eq!(pk.y, [0x34; 32]);

        blob[0] = 0x00;
        assert_eq!(EcP256PublicKey::from_cng_ecc_public_blob(&blob), Err(DbscError::InvalidKeyBlob));
    }

    #[test]
    fn scope_matching_and_bound_cookie_refresh_detection_work() {
        let backend = Arc::new(MockKeyBackend::new());
        let mut store = DbscSessionStore::new(backend.clone());
        let reg = &parse_session_registration(
            r#"(ES256); path="/RotateBoundCookies"; challenge="c0""#,
        )[0];
        let (key_name, jwt) = store
            .create_registration_proof("https://accounts.google.com/RotateBoundCookies", reg, 1_700_000_000)
            .unwrap();
        assert_eq!(jwt.split('.').count(), 3);

        let session = DbscSession {
            id: "sess-1".into(),
            origin: "https://accounts.google.com".into(),
            refresh_url: "https://accounts.google.com/RotateBoundCookies".into(),
            key_name: key_name.clone(),
            scope: DbscScope {
                origin: "https://accounts.google.com".into(),
                include_site: true,
                rules: vec![
                    DbscScopeRule {
                        include: false,
                        host_pattern: "static.google.com".into(),
                        path_prefix: "/".into(),
                    },
                    DbscScopeRule {
                        include: true,
                        host_pattern: "*.google.com".into(),
                        path_prefix: "/".into(),
                    },
                    // Even if a malicious rule tries to escape to evil.example, site boundary blocks it.
                    DbscScopeRule {
                        include: true,
                        host_pattern: "evil.example".into(),
                        path_prefix: "/".into(),
                    },
                ],
            },
            credentials: vec![BoundCookieSpec {
                name: "__Secure-1PSIDTS".into(),
                domain: "google.com".into(),
                path: "/".into(),
            }],
            active_challenge: None,
        };
        store.upsert(session.clone());

        let mail = Url::parse("https://mail.google.com/mail/u/0/").unwrap();
        let static_host = Url::parse("https://static.google.com/logo.png").unwrap();
        let http_mail = Url::parse("http://mail.google.com/mail/u/0/").unwrap();
        let evil = Url::parse("https://evil.example/").unwrap();
        let refresh = Url::parse("https://accounts.google.com/RotateBoundCookies").unwrap();

        assert!(session.scope.matches(&mail));
        assert!(!session.scope.matches(&static_host), "exclude rule must exclude static.google.com");
        assert!(!session.scope.matches(&http_mail), "schemeful same-site blocks http downgrade");
        assert!(!session.scope.matches(&evil), "scope can never escape site boundary");

        // Missing bound cookie triggers refresh on mail.google.com, NOT on refresh_url itself.
        assert_eq!(store.sessions_needing_refresh(&mail, "SID=abc; OTHER=1").len(), 1);
        assert!(store.sessions_needing_refresh(&mail, "SID=abc; __Secure-1PSIDTS=fresh").is_empty());
        assert!(store.sessions_needing_refresh(&refresh, "").is_empty());

        // Challenge update + encrypted vault round-trip.
        assert!(store.note_challenge(&refresh, r#""chal-2"; id="sess-1""#));
        assert_eq!(store.sessions()[0].active_challenge.as_deref(), Some("chal-2"));
        let refresh_jwt = store.create_refresh_proof(&store.sessions()[0], 1_700_000_123).unwrap();
        assert_eq!(refresh_jwt.split('.').count(), 3);

        let dir = std::env::temp_dir().join(format!("slop-dbsc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("dbsc_sessions.tsv");
        store.save_to_file(&path).unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.starts_with(crate::vault::VAULT_HEADER));
        assert!(!on_disk.contains(&key_name), "DBSC metadata must be encrypted on disk");

        let mut loaded = DbscSessionStore::new(backend.clone());
        loaded.load_from_file(&path).unwrap();
        assert_eq!(loaded.sessions().len(), 1);
        assert_eq!(loaded.sessions()[0].id, "sess-1");
        assert_eq!(loaded.sessions()[0].key_name, key_name);
        assert_eq!(loaded.sessions()[0].credentials[0].name, "__Secure-1PSIDTS");

        // Clearing deletes the hardware key from the backend.
        loaded.clear();
        assert!(loaded.sessions().is_empty());
        assert!(backend.export_public_key(&key_name).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_platform_tpm_does_not_panic() {
        // Must cleanly probe MS_PLATFORM_CRYPTO_PROVIDER (or return false gracefully).
        let available = is_tpm_available();
        let backend = default_backend();
        assert_eq!(backend.is_available(), available);
    }
}
