//! Native Windows WebAuthn (`webauthn.dll`) dynamic FFI loader and wrappers.
//!
//! Zero external crate dependencies. All `#[repr(C)]` struct definitions and
//! constants match Microsoft's Windows SDK `webauthn.h` (10.0.26100.0).
//!
//! Safety guarantees:
//! * `webauthn.dll` is loaded dynamically from `%SystemRoot%\System32` via
//!   `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` (mitigating DLL search
//!   order hijacking) and cached in a `OnceLock`. Older Windows builds without
//!   `webauthn.dll` degrade cleanly to `NotSupportedError` / `false`.
//! * Input option struct `dwVersion` fields are capped to what the host OS
//!   `WebAuthNGetApiVersionNumber()` supports.
//! * Output struct pointers returned by `WebAuthNAuthenticatorMakeCredential`
//!   and `WebAuthNAuthenticatorGetAssertion` are immediately wrapped in RAII
//!   drop guards calling `WebAuthNFreeCredentialAttestation` /
//!   `WebAuthNFreeAssertion`, preventing leaks on early returns or panics.
//! * Version-gated fields of output structs are read via raw-pointer
//!   `addr_of!` only after verifying `dwVersion`, avoiding out-of-bounds
//!   reads on older Windows `webauthn.dll` allocations.

#![cfg(windows)]
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use super::{
    clamp_timeout_ms, AttestationPref, CancellationId, GetAssertionRequest, GetAssertionResponse,
    MakeCredentialRequest, MakeCredentialResponse, ResidentKey, UserVerification, WebAuthnError,
    WebAuthnErrorKind, COSE_ALG_ES256, COSE_ALG_RS256,
};
use std::ffi::{c_char, c_void};
use std::ptr::{addr_of, null, null_mut};
use std::sync::OnceLock;

pub type HRESULT = i32;
pub type BOOL = i32;
pub type DWORD = u32;
pub type LONG = i32;
pub type HWND = isize;
pub type PCWSTR = *const u16;
pub type LPCWSTR = *const u16;
pub type PBYTE = *mut u8;
pub type PVOID = *mut c_void;

// Win32 `LoadLibraryExW` flag: load strictly from `%SystemRoot%\System32`.
const LOAD_LIBRARY_SEARCH_SYSTEM32: DWORD = 0x0000_0800;

// ---------------------------------------------------------------------------
// API & struct version constants (webauthn.h, Windows SDK 10.0.26100.0)
// ---------------------------------------------------------------------------

pub const WEBAUTHN_API_VERSION_1: DWORD = 1;
pub const WEBAUTHN_API_VERSION_2: DWORD = 2;
pub const WEBAUTHN_API_VERSION_3: DWORD = 3;
pub const WEBAUTHN_API_VERSION_4: DWORD = 4;
pub const WEBAUTHN_API_VERSION_5: DWORD = 5;
pub const WEBAUTHN_API_VERSION_6: DWORD = 6;
pub const WEBAUTHN_API_VERSION_7: DWORD = 7;
pub const WEBAUTHN_API_VERSION_8: DWORD = 8;
pub const WEBAUTHN_API_VERSION_9: DWORD = 9;

pub const WEBAUTHN_RP_ENTITY_INFORMATION_CURRENT_VERSION: DWORD = 1;
pub const WEBAUTHN_USER_ENTITY_INFORMATION_CURRENT_VERSION: DWORD = 1;
pub const WEBAUTHN_CLIENT_DATA_CURRENT_VERSION: DWORD = 1;
pub const WEBAUTHN_COSE_CREDENTIAL_PARAMETER_CURRENT_VERSION: DWORD = 1;
pub const WEBAUTHN_CREDENTIAL_CURRENT_VERSION: DWORD = 1;
pub const WEBAUTHN_CREDENTIAL_EX_CURRENT_VERSION: DWORD = 1;

pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_3: DWORD = 3;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4: DWORD = 4;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_5: DWORD = 5;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_6: DWORD = 6;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_7: DWORD = 7;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_8: DWORD = 8;
pub const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_9: DWORD = 9;

pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_4: DWORD = 4;
pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_5: DWORD = 5;
pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_6: DWORD = 6;
pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_7: DWORD = 7;
pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_8: DWORD = 8;
pub const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_9: DWORD = 9;

pub const WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_3: DWORD = 3;
pub const WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_8: DWORD = 8;

// Transports
pub const WEBAUTHN_CTAP_TRANSPORT_USB: DWORD = 0x0000_0001;
pub const WEBAUTHN_CTAP_TRANSPORT_NFC: DWORD = 0x0000_0002;
pub const WEBAUTHN_CTAP_TRANSPORT_BLE: DWORD = 0x0000_0004;
pub const WEBAUTHN_CTAP_TRANSPORT_TEST: DWORD = 0x0000_0008;
pub const WEBAUTHN_CTAP_TRANSPORT_INTERNAL: DWORD = 0x0000_0010;
pub const WEBAUTHN_CTAP_TRANSPORT_HYBRID: DWORD = 0x0000_0020;
pub const WEBAUTHN_CTAP_TRANSPORT_SMART_CARD: DWORD = 0x0000_0040;

// Authenticator attachment
pub const WEBAUTHN_AUTHENTICATOR_ATTACHMENT_ANY: DWORD = 0;
pub const WEBAUTHN_AUTHENTICATOR_ATTACHMENT_PLATFORM: DWORD = 1;
pub const WEBAUTHN_AUTHENTICATOR_ATTACHMENT_CROSS_PLATFORM: DWORD = 2;
pub const WEBAUTHN_AUTHENTICATOR_ATTACHMENT_CROSS_PLATFORM_U2F_V2: DWORD = 3;

// User verification requirement
pub const WEBAUTHN_USER_VERIFICATION_REQUIREMENT_ANY: DWORD = 0;
pub const WEBAUTHN_USER_VERIFICATION_REQUIREMENT_REQUIRED: DWORD = 1;
pub const WEBAUTHN_USER_VERIFICATION_REQUIREMENT_PREFERRED: DWORD = 2;
pub const WEBAUTHN_USER_VERIFICATION_REQUIREMENT_DISCOURAGED: DWORD = 3;

// Attestation conveyance preference
pub const WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_ANY: DWORD = 0;
pub const WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_NONE: DWORD = 1;
pub const WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_INDIRECT: DWORD = 2;
pub const WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_DIRECT: DWORD = 3;

// Enterprise attestation
pub const WEBAUTHN_ENTERPRISE_ATTESTATION_NONE: DWORD = 0;
pub const WEBAUTHN_ENTERPRISE_ATTESTATION_VENDOR_FACILITATED: DWORD = 1;
pub const WEBAUTHN_ENTERPRISE_ATTESTATION_PLATFORM_MANAGED: DWORD = 2;

// ---------------------------------------------------------------------------
// Win32 / NTE HRESULT constants (winerror.h)
// ---------------------------------------------------------------------------

pub const S_OK: HRESULT = 0x0000_0000_u32 as i32;
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
pub const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

/// `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)` (50)
pub const HRESULT_ERROR_NOT_SUPPORTED: HRESULT = 0x8007_0032_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)` (1223)
pub const HRESULT_ERROR_CANCELLED: HRESULT = 0x8007_04C7_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_TIMEOUT)` (1460)
pub const HRESULT_ERROR_TIMEOUT: HRESULT = 0x8007_05B4_u32 as i32;

pub const NTE_EXISTS: HRESULT = 0x8009_000F_u32 as i32;
pub const NTE_PERM: HRESULT = 0x8009_0010_u32 as i32;
pub const NTE_NOT_FOUND: HRESULT = 0x8009_0011_u32 as i32;
pub const NTE_TOKEN_KEYSET_STORAGE_FULL: HRESULT = 0x8009_0023_u32 as i32;
pub const NTE_INVALID_PARAMETER: HRESULT = 0x8009_0027_u32 as i32;
pub const NTE_NOT_SUPPORTED: HRESULT = 0x8009_0029_u32 as i32;
pub const NTE_DEVICE_NOT_READY: HRESULT = 0x8009_0030_u32 as i32;
pub const NTE_DEVICE_NOT_FOUND: HRESULT = 0x8009_0035_u32 as i32;
pub const NTE_USER_CANCELLED: HRESULT = 0x8009_0036_u32 as i32;

// ---------------------------------------------------------------------------
// Exact `#[repr(C)]` Win32 structures matching Microsoft `webauthn.h`
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GUID {
    pub Data1: u32,
    pub Data2: u16,
    pub Data3: u16,
    pub Data4: [u8; 8],
}

impl GUID {
    pub fn to_cancellation_id(self) -> CancellationId {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&self.Data1.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.Data2.to_le_bytes());
        bytes[6..8].copy_from_slice(&self.Data3.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.Data4);
        CancellationId(bytes)
    }

    pub fn from_cancellation_id(id: &CancellationId) -> Self {
        let b = &id.0;
        let mut data4 = [0u8; 8];
        data4.copy_from_slice(&b[8..16]);
        Self {
            Data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Data2: u16::from_le_bytes([b[4], b[5]]),
            Data3: u16::from_le_bytes([b[6], b[7]]),
            Data4: data4,
        }
    }
}

#[repr(C)]
pub struct WEBAUTHN_RP_ENTITY_INFORMATION {
    pub dwVersion: DWORD,
    pub pwszId: PCWSTR,
    pub pwszName: PCWSTR,
    pub pwszIcon: PCWSTR,
}

#[repr(C)]
pub struct WEBAUTHN_USER_ENTITY_INFORMATION {
    pub dwVersion: DWORD,
    pub cbId: DWORD,
    pub pbId: PBYTE,
    pub pwszName: PCWSTR,
    pub pwszIcon: PCWSTR,
    pub pwszDisplayName: PCWSTR,
}

#[repr(C)]
pub struct WEBAUTHN_CLIENT_DATA {
    pub dwVersion: DWORD,
    pub cbClientDataJSON: DWORD,
    pub pbClientDataJSON: PBYTE,
    pub pwszHashAlgId: LPCWSTR,
}

#[repr(C)]
pub struct WEBAUTHN_COSE_CREDENTIAL_PARAMETER {
    pub dwVersion: DWORD,
    pub pwszCredentialType: LPCWSTR,
    pub lAlg: LONG,
}

#[repr(C)]
pub struct WEBAUTHN_COSE_CREDENTIAL_PARAMETERS {
    pub cCredentialParameters: DWORD,
    pub pCredentialParameters: *mut WEBAUTHN_COSE_CREDENTIAL_PARAMETER,
}

#[repr(C)]
pub struct WEBAUTHN_CREDENTIAL {
    pub dwVersion: DWORD,
    pub cbId: DWORD,
    pub pbId: PBYTE,
    pub pwszCredentialType: PCWSTR,
}

#[repr(C)]
pub struct WEBAUTHN_CREDENTIALS {
    pub cCredentials: DWORD,
    pub pCredentials: *mut WEBAUTHN_CREDENTIAL,
}

#[repr(C)]
pub struct WEBAUTHN_CREDENTIAL_EX {
    pub dwVersion: DWORD,
    pub cbId: DWORD,
    pub pbId: PBYTE,
    pub pwszCredentialType: LPCWSTR,
    pub dwTransports: DWORD,
}

#[repr(C)]
pub struct WEBAUTHN_CREDENTIAL_LIST {
    pub cCredentials: DWORD,
    pub ppCredentials: *mut *mut WEBAUTHN_CREDENTIAL_EX,
}

#[repr(C)]
pub struct WEBAUTHN_EXTENSION {
    pub pwszExtensionIdentifier: LPCWSTR,
    pub cbExtension: DWORD,
    pub pvExtension: PVOID,
}

#[repr(C)]
pub struct WEBAUTHN_EXTENSIONS {
    pub cExtensions: DWORD,
    pub pExtensions: *mut WEBAUTHN_EXTENSION,
}

#[repr(C)]
pub struct WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS {
    // Version 1
    pub dwVersion: DWORD,
    pub dwTimeoutMilliseconds: DWORD,
    pub CredentialList: WEBAUTHN_CREDENTIALS,
    pub Extensions: WEBAUTHN_EXTENSIONS,
    pub dwAuthenticatorAttachment: DWORD,
    pub bRequireResidentKey: BOOL,
    pub dwUserVerificationRequirement: DWORD,
    pub dwAttestationConveyancePreference: DWORD,
    pub dwFlags: DWORD,
    // Version 2
    pub pCancellationId: *mut GUID,
    // Version 3
    pub pExcludeCredentialList: *mut WEBAUTHN_CREDENTIAL_LIST,
    // Version 4
    pub dwEnterpriseAttestation: DWORD,
    pub dwLargeBlobSupport: DWORD,
    pub bPreferResidentKey: BOOL,
    // Version 5
    pub bBrowserInPrivateMode: BOOL,
    // Version 6
    pub bEnablePrf: BOOL,
    // Version 7
    pub pLinkedDevice: *const c_void,
    pub cbJsonExt: DWORD,
    pub pbJsonExt: PBYTE,
    // Version 8
    pub pPRFGlobalEval: PVOID,
    pub cCredentialHints: DWORD,
    pub ppwszCredentialHints: *mut LPCWSTR,
    pub bThirdPartyPayment: BOOL,
    // Version 9
    pub pwszRemoteWebOrigin: PCWSTR,
    pub cbPublicKeyCredentialCreationOptionsJSON: DWORD,
    pub pbPublicKeyCredentialCreationOptionsJSON: PBYTE,
    pub cbAuthenticatorId: DWORD,
    pub pbAuthenticatorId: PBYTE,
}

#[repr(C)]
pub struct WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS {
    // Version 1
    pub dwVersion: DWORD,
    pub dwTimeoutMilliseconds: DWORD,
    pub CredentialList: WEBAUTHN_CREDENTIALS,
    pub Extensions: WEBAUTHN_EXTENSIONS,
    pub dwAuthenticatorAttachment: DWORD,
    pub dwUserVerificationRequirement: DWORD,
    pub dwFlags: DWORD,
    // Version 2
    pub pwszU2fAppId: PCWSTR,
    pub pbU2fAppId: *mut BOOL,
    // Version 3
    pub pCancellationId: *mut GUID,
    // Version 4
    pub pAllowCredentialList: *mut WEBAUTHN_CREDENTIAL_LIST,
    // Version 5
    pub dwCredLargeBlobOperation: DWORD,
    pub cbCredLargeBlob: DWORD,
    pub pbCredLargeBlob: PBYTE,
    // Version 6
    pub pHmacSecretSaltValues: PVOID,
    pub bBrowserInPrivateMode: BOOL,
    // Version 7
    pub pLinkedDevice: *const c_void,
    pub bAutoFill: BOOL,
    pub cbJsonExt: DWORD,
    pub pbJsonExt: PBYTE,
    // Version 8
    pub cCredentialHints: DWORD,
    pub ppwszCredentialHints: *mut LPCWSTR,
    // Version 9
    pub pwszRemoteWebOrigin: PCWSTR,
    pub cbPublicKeyCredentialRequestOptionsJSON: DWORD,
    pub pbPublicKeyCredentialRequestOptionsJSON: PBYTE,
    pub cbAuthenticatorId: DWORD,
    pub pbAuthenticatorId: PBYTE,
}

#[repr(C)]
pub struct WEBAUTHN_CREDENTIAL_ATTESTATION {
    // Version 1
    pub dwVersion: DWORD,
    pub pwszFormatType: PCWSTR,
    pub cbAuthenticatorData: DWORD,
    pub pbAuthenticatorData: PBYTE,
    pub cbAttestation: DWORD,
    pub pbAttestation: PBYTE,
    pub dwAttestationDecodeType: DWORD,
    pub pvAttestationDecode: PVOID,
    pub cbAttestationObject: DWORD,
    pub pbAttestationObject: PBYTE,
    pub cbCredentialId: DWORD,
    pub pbCredentialId: PBYTE,
    // Version 2
    pub Extensions: WEBAUTHN_EXTENSIONS,
    // Version 3
    pub dwUsedTransport: DWORD,
    // Version 4
    pub bEpAtt: BOOL,
    pub bLargeBlobSupported: BOOL,
    pub bResidentKey: BOOL,
    // Version 5
    pub bPrfEnabled: BOOL,
    // Version 6
    pub cbUnsignedExtensionOutputs: DWORD,
    pub pbUnsignedExtensionOutputs: PBYTE,
    // Version 7
    pub pHmacSecret: PVOID,
    pub bThirdPartyPayment: BOOL,
    // Version 8
    pub dwTransports: DWORD,
    pub cbClientDataJSON: DWORD,
    pub pbClientDataJSON: PBYTE,
    pub cbRegistrationResponseJSON: DWORD,
    pub pbRegistrationResponseJSON: PBYTE,
}

#[repr(C)]
pub struct WEBAUTHN_ASSERTION {
    // Version 1
    pub dwVersion: DWORD,
    pub cbAuthenticatorData: DWORD,
    pub pbAuthenticatorData: PBYTE,
    pub cbSignature: DWORD,
    pub pbSignature: PBYTE,
    pub Credential: WEBAUTHN_CREDENTIAL,
    pub cbUserId: DWORD,
    pub pbUserId: PBYTE,
    // Version 2
    pub Extensions: WEBAUTHN_EXTENSIONS,
    pub cbCredLargeBlob: DWORD,
    pub pbCredLargeBlob: PBYTE,
    pub dwCredLargeBlobStatus: DWORD,
    // Version 3
    pub pHmacSecret: PVOID,
    // Version 4
    pub dwUsedTransport: DWORD,
    // Version 5
    pub cbUnsignedExtensionOutputs: DWORD,
    pub pbUnsignedExtensionOutputs: PBYTE,
    // Version 6
    pub cbClientDataJSON: DWORD,
    pub pbClientDataJSON: PBYTE,
    pub cbAuthenticationResponseJSON: DWORD,
    pub pbAuthenticationResponseJSON: PBYTE,
}

// ---------------------------------------------------------------------------
// Kernel32 / User32 FFI for dynamic loading and fallback foreground HWND
// ---------------------------------------------------------------------------

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(lpLibFileName: PCWSTR, hFile: *mut c_void, dwFlags: DWORD) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *mut c_void;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetForegroundWindow() -> HWND;
}

// ---------------------------------------------------------------------------
// Dynamic function pointer table for `webauthn.dll`
// ---------------------------------------------------------------------------

type WebAuthNGetApiVersionNumberFn = unsafe extern "system" fn() -> DWORD;
type WebAuthNIsUserVerifyingPlatformAuthenticatorAvailableFn =
    unsafe extern "system" fn(*mut BOOL) -> HRESULT;
type WebAuthNAuthenticatorMakeCredentialFn = unsafe extern "system" fn(
    HWND,
    *const WEBAUTHN_RP_ENTITY_INFORMATION,
    *const WEBAUTHN_USER_ENTITY_INFORMATION,
    *const WEBAUTHN_COSE_CREDENTIAL_PARAMETERS,
    *const WEBAUTHN_CLIENT_DATA,
    *const WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS,
    *mut *mut WEBAUTHN_CREDENTIAL_ATTESTATION,
) -> HRESULT;
type WebAuthNAuthenticatorGetAssertionFn = unsafe extern "system" fn(
    HWND,
    LPCWSTR,
    *const WEBAUTHN_CLIENT_DATA,
    *const WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS,
    *mut *mut WEBAUTHN_ASSERTION,
) -> HRESULT;
type WebAuthNFreeCredentialAttestationFn =
    unsafe extern "system" fn(*mut WEBAUTHN_CREDENTIAL_ATTESTATION);
type WebAuthNFreeAssertionFn = unsafe extern "system" fn(*mut WEBAUTHN_ASSERTION);
type WebAuthNGetCancellationIdFn = unsafe extern "system" fn(*mut GUID) -> HRESULT;
type WebAuthNCancelCurrentOperationFn = unsafe extern "system" fn(*const GUID) -> HRESULT;

struct WebAuthnApi {
    api_version: DWORD,
    get_api_version_number: WebAuthNGetApiVersionNumberFn,
    is_uvpaa: WebAuthNIsUserVerifyingPlatformAuthenticatorAvailableFn,
    make_credential: WebAuthNAuthenticatorMakeCredentialFn,
    get_assertion: WebAuthNAuthenticatorGetAssertionFn,
    free_credential_attestation: WebAuthNFreeCredentialAttestationFn,
    free_assertion: WebAuthNFreeAssertionFn,
    get_cancellation_id: WebAuthNGetCancellationIdFn,
    cancel_current_operation: WebAuthNCancelCurrentOperationFn,
}

static WEBAUTHN_API: OnceLock<Option<WebAuthnApi>> = OnceLock::new();

unsafe fn load_sym<T>(module: *mut c_void, name: &[u8]) -> Option<T> {
    debug_assert_eq!(*name.last().unwrap_or(&1), 0, "symbol name must be NUL-terminated");
    let proc = unsafe { GetProcAddress(module, name.as_ptr() as *const c_char) };
    if proc.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&proc) })
}

fn api() -> Option<&'static WebAuthnApi> {
    WEBAUTHN_API
        .get_or_init(|| {
            let dll_name = to_wide_null("webauthn.dll");
            let module = unsafe { LoadLibraryExW(dll_name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
            if module.is_null() {
                return None;
            }
            unsafe {
                let get_api_version_number: WebAuthNGetApiVersionNumberFn =
                    load_sym(module, b"WebAuthNGetApiVersionNumber\0")?;
                let is_uvpaa: WebAuthNIsUserVerifyingPlatformAuthenticatorAvailableFn =
                    load_sym(module, b"WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable\0")?;
                let make_credential: WebAuthNAuthenticatorMakeCredentialFn =
                    load_sym(module, b"WebAuthNAuthenticatorMakeCredential\0")?;
                let get_assertion: WebAuthNAuthenticatorGetAssertionFn =
                    load_sym(module, b"WebAuthNAuthenticatorGetAssertion\0")?;
                let free_credential_attestation: WebAuthNFreeCredentialAttestationFn =
                    load_sym(module, b"WebAuthNFreeCredentialAttestation\0")?;
                let free_assertion: WebAuthNFreeAssertionFn =
                    load_sym(module, b"WebAuthNFreeAssertion\0")?;
                let get_cancellation_id: WebAuthNGetCancellationIdFn =
                    load_sym(module, b"WebAuthNGetCancellationId\0")?;
                let cancel_current_operation: WebAuthNCancelCurrentOperationFn =
                    load_sym(module, b"WebAuthNCancelCurrentOperation\0")?;
                let api_version = (get_api_version_number)();
                Some(WebAuthnApi {
                    api_version,
                    get_api_version_number,
                    is_uvpaa,
                    make_credential,
                    get_assertion,
                    free_credential_attestation,
                    free_assertion,
                    get_cancellation_id,
                    cancel_current_operation,
                })
            }
        })
        .as_ref()
}

// ---------------------------------------------------------------------------
// RAII drop guards guaranteeing zero memory leaks on output pointers
// ---------------------------------------------------------------------------

struct AttestationGuard {
    ptr: *mut WEBAUTHN_CREDENTIAL_ATTESTATION,
    free_fn: WebAuthNFreeCredentialAttestationFn,
}

impl Drop for AttestationGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.free_fn)(self.ptr);
            }
            self.ptr = null_mut();
        }
    }
}

struct AssertionGuard {
    ptr: *mut WEBAUTHN_ASSERTION,
    free_fn: WebAuthNFreeAssertionFn,
}

impl Drop for AssertionGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.free_fn)(self.ptr);
            }
            self.ptr = null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Version capping, transport bitmasks, and HRESULT translation (pure/testable)
// ---------------------------------------------------------------------------

/// Cap `WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS.dwVersion` to the
/// highest version supported by the host `webauthn.dll` (and populated by us).
///
/// Mapping from Windows SDK `webauthn.h`:
/// - API v1..=2 -> options v3
/// - API v3     -> options v4
/// - API v4+    -> options v5 (we populate fields up through v5)
pub fn make_credential_options_version(api_version: DWORD) -> DWORD {
    match api_version {
        0 => 0,
        1 | 2 => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_3,
        3 => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4,
        _ => WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_5,
    }
}

/// Cap `WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS.dwVersion` to the
/// highest version supported by the host `webauthn.dll` (and populated by us).
///
/// Mapping from Windows SDK `webauthn.h`:
/// - API v1..=2 -> options v4
/// - API v3     -> options v5
/// - API v4+    -> options v6 (we populate fields up through v6)
pub fn get_assertion_options_version(api_version: DWORD) -> DWORD {
    match api_version {
        0 => 0,
        1 | 2 => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_4,
        3 => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_5,
        _ => WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS_VERSION_6,
    }
}

/// Encode W3C WebAuthn transport names into a Windows `WEBAUTHN_CTAP_TRANSPORT_*`
/// bitmask, gated by `api_version` so older DLLs never receive unsupported flags.
pub fn encode_transports(transports: &[String], api_version: DWORD) -> DWORD {
    let mut mask: DWORD = 0;
    for t in transports {
        match t.as_str() {
            "usb" => mask |= WEBAUTHN_CTAP_TRANSPORT_USB,
            "nfc" => mask |= WEBAUTHN_CTAP_TRANSPORT_NFC,
            "ble" => mask |= WEBAUTHN_CTAP_TRANSPORT_BLE,
            "internal" => mask |= WEBAUTHN_CTAP_TRANSPORT_INTERNAL,
            "hybrid" | "cable" if api_version >= WEBAUTHN_API_VERSION_6 => {
                mask |= WEBAUTHN_CTAP_TRANSPORT_HYBRID;
            }
            "smart-card" if api_version >= WEBAUTHN_API_VERSION_8 => {
                mask |= WEBAUTHN_CTAP_TRANSPORT_SMART_CARD;
            }
            _ => {}
        }
    }
    mask
}

/// Decode a Windows `WEBAUTHN_CTAP_TRANSPORT_*` bitmask into W3C WebAuthn
/// transport strings in canonical order.
pub fn decode_transports(mask: DWORD) -> Vec<String> {
    let mut out = Vec::new();
    if mask & WEBAUTHN_CTAP_TRANSPORT_USB != 0 {
        out.push("usb".to_string());
    }
    if mask & WEBAUTHN_CTAP_TRANSPORT_NFC != 0 {
        out.push("nfc".to_string());
    }
    if mask & WEBAUTHN_CTAP_TRANSPORT_BLE != 0 {
        out.push("ble".to_string());
    }
    if mask & WEBAUTHN_CTAP_TRANSPORT_INTERNAL != 0 {
        out.push("internal".to_string());
    }
    if mask & WEBAUTHN_CTAP_TRANSPORT_HYBRID != 0 {
        out.push("hybrid".to_string());
    }
    if mask & WEBAUTHN_CTAP_TRANSPORT_SMART_CARD != 0 {
        out.push("smart-card".to_string());
    }
    out
}

/// Translate a failing Windows `HRESULT` from `webauthn.dll` into the
/// corresponding standard W3C WebAuthn `DOMException`.
pub fn hresult_to_error(hr: HRESULT) -> WebAuthnError {
    match hr {
        NTE_EXISTS => WebAuthnError::with_os_code(
            WebAuthnErrorKind::InvalidStateError,
            "credential already exists on authenticator",
            hr,
        ),
        NTE_USER_CANCELLED => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "operation was cancelled by the user",
            hr,
        ),
        HRESULT_ERROR_CANCELLED => WebAuthnError::with_os_code(
            WebAuthnErrorKind::AbortError,
            "WebAuthn operation was aborted",
            hr,
        ),
        HRESULT_ERROR_TIMEOUT => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "WebAuthn operation timed out",
            hr,
        ),
        NTE_NOT_FOUND => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "no matching credential found",
            hr,
        ),
        NTE_DEVICE_NOT_FOUND => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "no WebAuthn authenticator device found",
            hr,
        ),
        NTE_DEVICE_NOT_READY => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "authenticator device is not ready",
            hr,
        ),
        NTE_PERM => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotAllowedError,
            "authenticator operation not permitted",
            hr,
        ),
        NTE_NOT_SUPPORTED | HRESULT_ERROR_NOT_SUPPORTED => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotSupportedError,
            "requested WebAuthn operation or algorithm is not supported",
            hr,
        ),
        NTE_INVALID_PARAMETER | E_INVALIDARG => WebAuthnError::with_os_code(
            WebAuthnErrorKind::NotSupportedError,
            "invalid or unsupported WebAuthn parameter",
            hr,
        ),
        NTE_TOKEN_KEYSET_STORAGE_FULL => WebAuthnError::with_os_code(
            WebAuthnErrorKind::ConstraintError,
            "authenticator credential storage is full",
            hr,
        ),
        _ => WebAuthnError::with_os_code(
            WebAuthnErrorKind::UnknownError,
            "Windows WebAuthn platform error",
            hr,
        ),
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn map_user_verification(uv: UserVerification) -> DWORD {
    match uv {
        UserVerification::Required => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_REQUIRED,
        UserVerification::Preferred => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_PREFERRED,
        UserVerification::Discouraged => WEBAUTHN_USER_VERIFICATION_REQUIREMENT_DISCOURAGED,
    }
}

fn map_attestation(att: AttestationPref, options_version: DWORD) -> (DWORD, DWORD) {
    match att {
        AttestationPref::None => (
            WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_NONE,
            WEBAUTHN_ENTERPRISE_ATTESTATION_NONE,
        ),
        AttestationPref::Indirect => (
            WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_INDIRECT,
            WEBAUTHN_ENTERPRISE_ATTESTATION_NONE,
        ),
        AttestationPref::Direct => (
            WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_DIRECT,
            WEBAUTHN_ENTERPRISE_ATTESTATION_NONE,
        ),
        AttestationPref::Enterprise => {
            let ent = if options_version >= WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4 {
                WEBAUTHN_ENTERPRISE_ATTESTATION_VENDOR_FACILITATED
            } else {
                WEBAUTHN_ENTERPRISE_ATTESTATION_NONE
            };
            (WEBAUTHN_ATTESTATION_CONVEYANCE_PREFERENCE_DIRECT, ent)
        }
    }
}

fn resolve_hwnd(hwnd: HWND) -> HWND {
    if hwnd != 0 {
        hwnd
    } else {
        unsafe { GetForegroundWindow() }
    }
}

unsafe fn copy_bytes(ptr: PBYTE, len: DWORD) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize).to_vec() }
    }
}

// ---------------------------------------------------------------------------
// Public Windows backend entrypoints
// ---------------------------------------------------------------------------

/// Query `WebAuthNGetApiVersionNumber()`, or `0` if `webauthn.dll` is absent.
pub fn api_version() -> u32 {
    api().map(|a| a.api_version).unwrap_or(0)
}

/// Query `WebAuthNIsUserVerifyingPlatformAuthenticatorAvailable()`.
pub fn is_uvpaa() -> bool {
    let Some(a) = api() else {
        return false;
    };
    let mut available: BOOL = 0;
    let hr = unsafe { (a.is_uvpaa)(&mut available) };
    hr == S_OK && available != 0
}

/// Allocate a Windows cancellation GUID via `WebAuthNGetCancellationId()`.
pub fn get_cancellation_id() -> Result<CancellationId, WebAuthnError> {
    let a = api().ok_or_else(|| WebAuthnError::not_supported("webauthn.dll is not available"))?;
    let mut guid = GUID::default();
    let hr = unsafe { (a.get_cancellation_id)(&mut guid) };
    if hr != S_OK {
        return Err(hresult_to_error(hr));
    }
    Ok(guid.to_cancellation_id())
}

/// Cancel an in-flight WebAuthn operation via `WebAuthNCancelCurrentOperation()`.
pub fn cancel_current_operation(id: &CancellationId) -> Result<(), WebAuthnError> {
    let a = api().ok_or_else(|| WebAuthnError::not_supported("webauthn.dll is not available"))?;
    let guid = GUID::from_cancellation_id(id);
    let hr = unsafe { (a.cancel_current_operation)(&guid) };
    if hr != S_OK {
        return Err(hresult_to_error(hr));
    }
    Ok(())
}

/// Execute `WebAuthNAuthenticatorMakeCredential` with browser-verified
/// `effective_rp_id` and browser-constructed `client_data_json`.
pub fn make_credential(
    hwnd: HWND,
    effective_rp_id: &str,
    mut client_data_json: Vec<u8>,
    req: &MakeCredentialRequest,
    cancel_id: Option<&CancellationId>,
) -> Result<MakeCredentialResponse, WebAuthnError> {
    let a = api().ok_or_else(|| WebAuthnError::not_supported("webauthn.dll is not available"))?;
    let options_version = make_credential_options_version(a.api_version);
    if options_version == 0 {
        return Err(WebAuthnError::not_supported("unsupported webauthn.dll API version"));
    }

    let rp_id_w = to_wide_null(effective_rp_id);
    let rp_name_w = to_wide_null(if req.rp_name.is_empty() { effective_rp_id } else { &req.rp_name });
    let user_name_w = to_wide_null(&req.user_name);
    let user_display_w = to_wide_null(if req.user_display_name.is_empty() {
        &req.user_name
    } else {
        &req.user_display_name
    });
    let cred_type_w = to_wide_null("public-key");
    let sha256_w = to_wide_null("SHA-256");

    let mut user_id = req.user_id.clone();

    let rp_info = WEBAUTHN_RP_ENTITY_INFORMATION {
        dwVersion: WEBAUTHN_RP_ENTITY_INFORMATION_CURRENT_VERSION,
        pwszId: rp_id_w.as_ptr(),
        pwszName: rp_name_w.as_ptr(),
        pwszIcon: null(),
    };

    let user_info = WEBAUTHN_USER_ENTITY_INFORMATION {
        dwVersion: WEBAUTHN_USER_ENTITY_INFORMATION_CURRENT_VERSION,
        cbId: user_id.len() as DWORD,
        pbId: user_id.as_mut_ptr(),
        pwszName: user_name_w.as_ptr(),
        pwszIcon: null(),
        pwszDisplayName: user_display_w.as_ptr(),
    };

    // Per WebAuthn Level 3, default to [ES256, RS256] if pubKeyCredParams is empty.
    let algs: &[i32] = if req.pub_key_cred_params.is_empty() {
        &[COSE_ALG_ES256, COSE_ALG_RS256]
    } else {
        &req.pub_key_cred_params
    };
    let mut cose_params_vec: Vec<WEBAUTHN_COSE_CREDENTIAL_PARAMETER> = algs
        .iter()
        .map(|&alg| WEBAUTHN_COSE_CREDENTIAL_PARAMETER {
            dwVersion: WEBAUTHN_COSE_CREDENTIAL_PARAMETER_CURRENT_VERSION,
            pwszCredentialType: cred_type_w.as_ptr(),
            lAlg: alg,
        })
        .collect();
    let cose_params = WEBAUTHN_COSE_CREDENTIAL_PARAMETERS {
        cCredentialParameters: cose_params_vec.len() as DWORD,
        pCredentialParameters: cose_params_vec.as_mut_ptr(),
    };

    let client_data = WEBAUTHN_CLIENT_DATA {
        dwVersion: WEBAUTHN_CLIENT_DATA_CURRENT_VERSION,
        cbClientDataJSON: client_data_json.len() as DWORD,
        pbClientDataJSON: client_data_json.as_mut_ptr(),
        pwszHashAlgId: sha256_w.as_ptr(),
    };

    // Build `pExcludeCredentialList` (owning buffers live across the FFI call).
    let mut exclude_ids: Vec<Vec<u8>> = req.exclude_credentials.iter().map(|c| c.id.clone()).collect();
    let mut exclude_ex: Vec<WEBAUTHN_CREDENTIAL_EX> = req
        .exclude_credentials
        .iter()
        .zip(exclude_ids.iter_mut())
        .map(|(desc, id_buf)| WEBAUTHN_CREDENTIAL_EX {
            dwVersion: WEBAUTHN_CREDENTIAL_EX_CURRENT_VERSION,
            cbId: id_buf.len() as DWORD,
            pbId: id_buf.as_mut_ptr(),
            pwszCredentialType: cred_type_w.as_ptr(),
            dwTransports: encode_transports(&desc.transports, a.api_version),
        })
        .collect();
    let mut exclude_ptrs: Vec<*mut WEBAUTHN_CREDENTIAL_EX> =
        exclude_ex.iter_mut().map(|c| c as *mut WEBAUTHN_CREDENTIAL_EX).collect();
    let mut exclude_list = WEBAUTHN_CREDENTIAL_LIST {
        cCredentials: exclude_ptrs.len() as DWORD,
        ppCredentials: if exclude_ptrs.is_empty() { null_mut() } else { exclude_ptrs.as_mut_ptr() },
    };

    let mut cancel_guid = cancel_id.map(GUID::from_cancellation_id);
    let p_cancel_guid = cancel_guid.as_mut().map(|g| g as *mut GUID).unwrap_or(null_mut());

    let (b_require_rk, b_prefer_rk) = match req.resident_key {
        ResidentKey::Required => (1, 0),
        ResidentKey::Preferred => {
            if options_version >= WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS_VERSION_4 {
                (0, 1)
            } else {
                (0, 0)
            }
        }
        ResidentKey::Discouraged => (0, 0),
    };
    let (att_pref, ent_att) = map_attestation(req.attestation, options_version);

    let options = WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS {
        dwVersion: options_version,
        dwTimeoutMilliseconds: clamp_timeout_ms(req.timeout_ms),
        CredentialList: WEBAUTHN_CREDENTIALS { cCredentials: 0, pCredentials: null_mut() },
        Extensions: WEBAUTHN_EXTENSIONS { cExtensions: 0, pExtensions: null_mut() },
        dwAuthenticatorAttachment: WEBAUTHN_AUTHENTICATOR_ATTACHMENT_ANY,
        bRequireResidentKey: b_require_rk,
        dwUserVerificationRequirement: map_user_verification(req.user_verification),
        dwAttestationConveyancePreference: att_pref,
        dwFlags: 0,
        pCancellationId: p_cancel_guid,
        pExcludeCredentialList: if exclude_list.cCredentials > 0 {
            &mut exclude_list as *mut WEBAUTHN_CREDENTIAL_LIST
        } else {
            null_mut()
        },
        dwEnterpriseAttestation: ent_att,
        dwLargeBlobSupport: 0,
        bPreferResidentKey: b_prefer_rk,
        bBrowserInPrivateMode: 0,
        bEnablePrf: 0,
        pLinkedDevice: null(),
        cbJsonExt: 0,
        pbJsonExt: null_mut(),
        pPRFGlobalEval: null_mut(),
        cCredentialHints: 0,
        ppwszCredentialHints: null_mut(),
        bThirdPartyPayment: 0,
        pwszRemoteWebOrigin: null(),
        cbPublicKeyCredentialCreationOptionsJSON: 0,
        pbPublicKeyCredentialCreationOptionsJSON: null_mut(),
        cbAuthenticatorId: 0,
        pbAuthenticatorId: null_mut(),
    };

    let mut raw_attestation: *mut WEBAUTHN_CREDENTIAL_ATTESTATION = null_mut();
    let hr = unsafe {
        (a.make_credential)(
            resolve_hwnd(hwnd),
            &rp_info,
            &user_info,
            &cose_params,
            &client_data,
            &options,
            &mut raw_attestation,
        )
    };

    // Wrap immediately in RAII guard so `WebAuthNFreeCredentialAttestation` always runs.
    let guard = AttestationGuard { ptr: raw_attestation, free_fn: a.free_credential_attestation };

    if hr != S_OK {
        return Err(hresult_to_error(hr));
    }
    if guard.ptr.is_null() {
        return Err(WebAuthnError::unknown("WebAuthNAuthenticatorMakeCredential returned null attestation"));
    }

    // Read only fields guaranteed by `dwVersion` via raw pointers.
    let (credential_id, attestation_object, transports) = unsafe {
        let p = guard.ptr;
        let ver = addr_of!((*p).dwVersion).read();
        let cred_id = copy_bytes(addr_of!((*p).pbCredentialId).read(), addr_of!((*p).cbCredentialId).read());
        let att_obj = copy_bytes(
            addr_of!((*p).pbAttestationObject).read(),
            addr_of!((*p).cbAttestationObject).read(),
        );
        let transport_mask = if ver >= WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_8 {
            let all = addr_of!((*p).dwTransports).read();
            if all != 0 {
                all
            } else {
                addr_of!((*p).dwUsedTransport).read()
            }
        } else if ver >= WEBAUTHN_CREDENTIAL_ATTESTATION_VERSION_3 {
            addr_of!((*p).dwUsedTransport).read()
        } else {
            0
        };
        (cred_id, att_obj, decode_transports(transport_mask))
    };

    drop(guard);

    Ok(MakeCredentialResponse {
        credential_id,
        client_data_json,
        attestation_object,
        transports,
    })
}

/// Execute `WebAuthNAuthenticatorGetAssertion` with browser-verified
/// `effective_rp_id` and browser-constructed `client_data_json`.
pub fn get_assertion(
    hwnd: HWND,
    effective_rp_id: &str,
    mut client_data_json: Vec<u8>,
    req: &GetAssertionRequest,
    cancel_id: Option<&CancellationId>,
) -> Result<GetAssertionResponse, WebAuthnError> {
    let a = api().ok_or_else(|| WebAuthnError::not_supported("webauthn.dll is not available"))?;
    let options_version = get_assertion_options_version(a.api_version);
    if options_version == 0 {
        return Err(WebAuthnError::not_supported("unsupported webauthn.dll API version"));
    }

    let rp_id_w = to_wide_null(effective_rp_id);
    let cred_type_w = to_wide_null("public-key");
    let sha256_w = to_wide_null("SHA-256");

    let client_data = WEBAUTHN_CLIENT_DATA {
        dwVersion: WEBAUTHN_CLIENT_DATA_CURRENT_VERSION,
        cbClientDataJSON: client_data_json.len() as DWORD,
        pbClientDataJSON: client_data_json.as_mut_ptr(),
        pwszHashAlgId: sha256_w.as_ptr(),
    };

    // Build `pAllowCredentialList` (owning buffers live across the FFI call).
    let mut allow_ids: Vec<Vec<u8>> = req.allow_credentials.iter().map(|c| c.id.clone()).collect();
    let mut allow_ex: Vec<WEBAUTHN_CREDENTIAL_EX> = req
        .allow_credentials
        .iter()
        .zip(allow_ids.iter_mut())
        .map(|(desc, id_buf)| WEBAUTHN_CREDENTIAL_EX {
            dwVersion: WEBAUTHN_CREDENTIAL_EX_CURRENT_VERSION,
            cbId: id_buf.len() as DWORD,
            pbId: id_buf.as_mut_ptr(),
            pwszCredentialType: cred_type_w.as_ptr(),
            dwTransports: encode_transports(&desc.transports, a.api_version),
        })
        .collect();
    let mut allow_ptrs: Vec<*mut WEBAUTHN_CREDENTIAL_EX> =
        allow_ex.iter_mut().map(|c| c as *mut WEBAUTHN_CREDENTIAL_EX).collect();
    let mut allow_list = WEBAUTHN_CREDENTIAL_LIST {
        cCredentials: allow_ptrs.len() as DWORD,
        ppCredentials: if allow_ptrs.is_empty() { null_mut() } else { allow_ptrs.as_mut_ptr() },
    };

    let mut cancel_guid = cancel_id.map(GUID::from_cancellation_id);
    let p_cancel_guid = cancel_guid.as_mut().map(|g| g as *mut GUID).unwrap_or(null_mut());

    let options = WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS {
        dwVersion: options_version,
        dwTimeoutMilliseconds: clamp_timeout_ms(req.timeout_ms),
        CredentialList: WEBAUTHN_CREDENTIALS { cCredentials: 0, pCredentials: null_mut() },
        Extensions: WEBAUTHN_EXTENSIONS { cExtensions: 0, pExtensions: null_mut() },
        dwAuthenticatorAttachment: WEBAUTHN_AUTHENTICATOR_ATTACHMENT_ANY,
        dwUserVerificationRequirement: map_user_verification(req.user_verification),
        dwFlags: 0,
        pwszU2fAppId: null(),
        pbU2fAppId: null_mut(),
        pCancellationId: p_cancel_guid,
        pAllowCredentialList: if allow_list.cCredentials > 0 {
            &mut allow_list as *mut WEBAUTHN_CREDENTIAL_LIST
        } else {
            null_mut()
        },
        dwCredLargeBlobOperation: 0,
        cbCredLargeBlob: 0,
        pbCredLargeBlob: null_mut(),
        pHmacSecretSaltValues: null_mut(),
        bBrowserInPrivateMode: 0,
        pLinkedDevice: null(),
        bAutoFill: 0,
        cbJsonExt: 0,
        pbJsonExt: null_mut(),
        cCredentialHints: 0,
        ppwszCredentialHints: null_mut(),
        pwszRemoteWebOrigin: null(),
        cbPublicKeyCredentialRequestOptionsJSON: 0,
        pbPublicKeyCredentialRequestOptionsJSON: null_mut(),
        cbAuthenticatorId: 0,
        pbAuthenticatorId: null_mut(),
    };

    let mut raw_assertion: *mut WEBAUTHN_ASSERTION = null_mut();
    let hr = unsafe {
        (a.get_assertion)(
            resolve_hwnd(hwnd),
            rp_id_w.as_ptr(),
            &client_data,
            &options,
            &mut raw_assertion,
        )
    };

    // Wrap immediately in RAII guard so `WebAuthNFreeAssertion` always runs.
    let guard = AssertionGuard { ptr: raw_assertion, free_fn: a.free_assertion };

    if hr != S_OK {
        return Err(hresult_to_error(hr));
    }
    if guard.ptr.is_null() {
        return Err(WebAuthnError::unknown("WebAuthNAuthenticatorGetAssertion returned null assertion"));
    }

    // All required fields are present in `WEBAUTHN_ASSERTION` version 1.
    let (credential_id, authenticator_data, signature, user_handle) = unsafe {
        let p = guard.ptr;
        let auth_data = copy_bytes(
            addr_of!((*p).pbAuthenticatorData).read(),
            addr_of!((*p).cbAuthenticatorData).read(),
        );
        let sig = copy_bytes(addr_of!((*p).pbSignature).read(), addr_of!((*p).cbSignature).read());
        let cred_ptr = addr_of!((*p).Credential);
        let cred_id = copy_bytes(
            addr_of!((*cred_ptr).pbId).read(),
            addr_of!((*cred_ptr).cbId).read(),
        );
        let uid_bytes = copy_bytes(addr_of!((*p).pbUserId).read(), addr_of!((*p).cbUserId).read());
        let user_handle = if uid_bytes.is_empty() { None } else { Some(uid_bytes) };
        (cred_id, auth_data, sig, user_handle)
    };

    drop(guard);

    Ok(GetAssertionResponse {
        credential_id,
        client_data_json,
        authenticator_data,
        signature,
        user_handle,
    })
}
