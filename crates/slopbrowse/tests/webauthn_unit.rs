//! Comprehensive unit and security tests for `webauthn.rs` and `webauthn_win.rs`.
//!
//! Loaded via `#[path = "../src/webauthn.rs"]` so this module can be compiled
//! and tested in complete isolation without touching `main.rs`.

#[path = "../src/webauthn.rs"]
mod webauthn;

use slop_url::Url;
use webauthn::{
    base64url_decode, base64url_encode, build_client_data_json, clamp_timeout_ms,
    is_public_suffix, is_secure_context, prepare_get_assertion, prepare_make_credential,
    validate_rp_id, AttestationPref, CancellationId, CoseAlgorithm, CredentialDescriptor,
    GetAssertionRequest, MakeCredentialRequest, ResidentKey, UserVerification, WebAuthnError,
    WebAuthnErrorKind, CLIENT_DATA_TYPE_CREATE, CLIENT_DATA_TYPE_GET, COSE_ALG_EDDSA,
    COSE_ALG_ES256, COSE_ALG_ES384, COSE_ALG_ES512, COSE_ALG_PS256, COSE_ALG_RS256,
};

fn url(s: &str) -> Url {
    Url::parse(s).expect("valid test URL")
}

// ===========================================================================
// 1. validate_rp_id: positive cases
// ===========================================================================

#[test]
fn rp_id_allows_exact_host_and_defaults_when_omitted() {
    let origin = url("https://accounts.google.com/v3/signin");
    assert_eq!(validate_rp_id(&origin, None).unwrap(), "accounts.google.com");
    assert_eq!(
        validate_rp_id(&origin, Some("accounts.google.com")).unwrap(),
        "accounts.google.com"
    );
    // Case-insensitive domain canonicalisation.
    assert_eq!(
        validate_rp_id(&url("https://ACCOUNTS.Google.COM/"), Some("Accounts.GOOGLE.com")).unwrap(),
        "accounts.google.com"
    );
}

#[test]
fn rp_id_allows_registrable_domain_suffix() {
    assert_eq!(
        validate_rp_id(&url("https://mail.google.com/mail/u/0/"), Some("google.com")).unwrap(),
        "google.com"
    );
    assert_eq!(
        validate_rp_id(&url("https://a.b.c.mail.google.com:8443/"), Some("google.com")).unwrap(),
        "google.com"
    );
    assert_eq!(
        validate_rp_id(&url("https://login.example.co.uk/"), Some("example.co.uk")).unwrap(),
        "example.co.uk"
    );
    assert_eq!(
        validate_rp_id(&url("https://myuser.github.io/app"), Some("myuser.github.io")).unwrap(),
        "myuser.github.io"
    );
    assert_eq!(
        validate_rp_id(&url("https://sub.myuser.github.io/"), Some("myuser.github.io")).unwrap(),
        "myuser.github.io"
    );
}

#[test]
fn rp_id_allows_loopback_secure_contexts() {
    assert_eq!(validate_rp_id(&url("http://localhost/"), None).unwrap(), "localhost");
    assert_eq!(
        validate_rp_id(&url("http://localhost:3000/login"), Some("localhost")).unwrap(),
        "localhost"
    );
    assert_eq!(
        validate_rp_id(&url("https://localhost:8443/"), Some("localhost")).unwrap(),
        "localhost"
    );
    assert_eq!(
        validate_rp_id(&url("http://app.localhost:8080/"), None).unwrap(),
        "app.localhost"
    );
    assert_eq!(
        validate_rp_id(&url("http://app.localhost:8080/"), Some("localhost")).unwrap(),
        "localhost"
    );
    // Exact IP-literal loopback origins are allowed when rpId matches exactly (or is omitted).
    assert_eq!(validate_rp_id(&url("http://127.0.0.1:8080/"), None).unwrap(), "127.0.0.1");
    assert_eq!(
        validate_rp_id(&url("http://127.0.0.1:8080/"), Some("127.0.0.1")).unwrap(),
        "127.0.0.1"
    );
    assert_eq!(validate_rp_id(&url("http://[::1]:8080/"), None).unwrap(), "[::1]");
    assert_eq!(
        validate_rp_id(&url("http://[::1]:8080/"), Some("[::1]")).unwrap(),
        "[::1]"
    );
}

// ===========================================================================
// 2. validate_rp_id: negative / compromised-renderer security tests
// ===========================================================================

#[test]
fn rp_id_rejects_cross_site_and_substring_spoofing() {
    let cases = [
        ("https://evil.com/", "google.com"),
        ("https://evilgoogle.com/", "google.com"),
        ("https://google.com.evil.com/", "google.com"),
        ("https://accounts.google.com/", "mail.google.com"),
        ("https://google.com/", "accounts.google.com"),
        ("https://attacker.example/", "accounts.google.com"),
        ("https://my-google.com/", "google.com"),
    ];
    for (origin_str, rp_id) in cases {
        let err = validate_rp_id(&url(origin_str), Some(rp_id))
            .expect_err(&format!("expected rejection for origin={origin_str} rpId={rp_id}"));
        assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
    }
}

#[test]
fn rp_id_rejects_public_suffixes() {
    let cases = [
        ("https://example.com/", "com"),
        ("https://example.org/", "org"),
        ("https://mail.google.com/", "com"),
        ("https://example.co.uk/", "co.uk"),
        ("https://www.bbc.co.uk/", "uk"),
        ("https://attacker.github.io/", "github.io"),
        ("https://victim.googleusercontent.com/", "googleusercontent.com"),
        ("https://my-app.appspot.com/", "appspot.com"),
        ("https://site.pages.dev/", "pages.dev"),
        ("https://app.firebaseapp.com/", "firebaseapp.com"),
        ("https://app.web.app/", "web.app"),
        ("https://bucket.s3.amazonaws.com/", "s3.amazonaws.com"),
        ("https://bucket.amazonaws.com/", "amazonaws.com"),
        ("https://blog.blogspot.com/", "blogspot.com"),
        ("https://func.cloudfunctions.net/", "cloudfunctions.net"),
        ("https://svc.run.app/", "run.app"),
        // Even if hosted directly at a public suffix without explicit rpId:
        ("https://github.io/", "github.io"),
        ("https://googleusercontent.com/", "googleusercontent.com"),
    ];
    for (origin_str, rp_id) in cases {
        let err = validate_rp_id(&url(origin_str), Some(rp_id))
            .expect_err(&format!("public suffix {rp_id} must be rejected for {origin_str}"));
        assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
    }
    assert!(is_public_suffix("com"));
    assert!(is_public_suffix("co.uk"));
    assert!(is_public_suffix("github.io"));
    assert!(is_public_suffix("googleusercontent.com"));
    assert!(is_public_suffix("appspot.com"));
    assert!(!is_public_suffix("google.com"));
    assert!(!is_public_suffix("mail.google.com"));
    assert!(!is_public_suffix("localhost"));
}

#[test]
fn rp_id_rejects_insecure_origins() {
    let insecure = [
        "http://example.com/",
        "http://accounts.google.com/",
        "http://192.168.1.1/",
        "http://localhost.evil.com/",
        "file:///C:/Users/test/index.html",
        "about:blank",
        "data:text/html,<h1>hi</h1>",
        "ftp://example.com/",
    ];
    for origin_str in insecure {
        let parsed = url(origin_str);
        assert!(!is_secure_context(&parsed), "{origin_str} must not be a secure context");
        let err = validate_rp_id(&parsed, None)
            .expect_err(&format!("insecure origin {origin_str} must be rejected"));
        assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
    }
    // Embedded userinfo credentials in origin must also be rejected.
    let cred_origin = url("https://user:pass@accounts.google.com/");
    let err = validate_rp_id(&cred_origin, Some("google.com")).unwrap_err();
    assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
}

#[test]
fn rp_id_rejects_ip_suffix_and_obfuscated_ip_attacks() {
    // No suffix matching on IPv4/IPv6 literals!
    assert_eq!(
        validate_rp_id(&url("http://127.0.0.1:8080/"), Some("0.0.1")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
    assert_eq!(
        validate_rp_id(&url("https://192.168.1.10/"), Some("1.10")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
    assert_eq!(
        validate_rp_id(&url("http://[::1]:8080/"), Some("127.0.0.1")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
    // Domain origin cannot claim an IP literal rpId (including decimal/hex IPv4).
    assert_eq!(
        validate_rp_id(&url("https://127.0.0.1.evil.com/"), Some("127.0.0.1")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
    assert_eq!(
        validate_rp_id(&url("https://evil.com/"), Some("2130706433")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
    assert_eq!(
        validate_rp_id(&url("https://evil.com/"), Some("0x7f000001")).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );
}

#[test]
fn rp_id_rejects_malformed_and_smuggled_strings() {
    let origin = url("https://accounts.google.com/");
    let long_label = format!("{}.com", "a".repeat(64));
    let long_domain = format!("{}.com", "a.".repeat(130));
    let bad_inputs = [
        "",
        "google.com:443",
        "https://google.com",
        "google.com/path",
        "google.com?query=1",
        "google.com#frag",
        "user@google.com",
        "google.com\0",
        "google.com\r\n",
        "google.com\n",
        " google.com",
        "google.com ",
        ".google.com",
        "google.com.",
        "accounts..google.com",
        "-google.com",
        "google-.com",
        "google.com\\evil",
        "google%2ecom",
        long_label.as_str(),
        long_domain.as_str(),
    ];
    for bad in bad_inputs {
        let err = validate_rp_id(&origin, Some(bad))
            .expect_err(&format!("malformed rpId {bad:?} must be rejected"));
        assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
    }
}

// ===========================================================================
// 3. RFC 4648 base64url & browser-owned clientDataJSON builder
// ===========================================================================

#[test]
fn base64url_matches_rfc4648_no_padding_and_url_safe_alphabet() {
    // RFC 4648 §10 test vectors (without `=` padding).
    assert_eq!(base64url_encode(b""), "");
    assert_eq!(base64url_encode(b"f"), "Zg");
    assert_eq!(base64url_encode(b"fo"), "Zm8");
    assert_eq!(base64url_encode(b"foo"), "Zm9v");
    assert_eq!(base64url_encode(b"foob"), "Zm9vYg");
    assert_eq!(base64url_encode(b"fooba"), "Zm9vYmE");
    assert_eq!(base64url_encode(b"foobar"), "Zm9vYmFy");

    // Must use `-` and `_`, never `+`, `/`, or `=`.
    let encoded = base64url_encode(&[0xFB, 0xFF, 0xFE, 0x3E, 0x3F]);
    assert_eq!(encoded, "-__-Pj8");
    assert!(!encoded.contains('+'));
    assert!(!encoded.contains('/'));
    assert!(!encoded.contains('='));

    // Round-trip across all lengths 0..=64.
    for len in 0..=64 {
        let raw: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
        let b64 = base64url_encode(&raw);
        assert!(!b64.contains('='));
        assert_eq!(base64url_decode(&b64).unwrap(), raw);
    }

    // Invalid characters rejected by decoder.
    assert!(base64url_decode("abc+def").is_err());
    assert!(base64url_decode("abc/def").is_err());
    assert!(base64url_decode("a").is_err());
}

#[test]
fn client_data_json_format_and_escaping() {
    let challenge = [0x01, 0x02, 0x03, 0xFB, 0xFF, 0xFE];
    let create_bytes = build_client_data_json(
        CLIENT_DATA_TYPE_CREATE,
        &challenge,
        "https://accounts.google.com",
        false,
    );
    let create_str = String::from_utf8(create_bytes).unwrap();
    assert_eq!(
        create_str,
        r#"{"type":"webauthn.create","challenge":"AQID-__-","origin":"https://accounts.google.com","crossOrigin":false}"#
    );

    let get_bytes = build_client_data_json(
        CLIENT_DATA_TYPE_GET,
        b"foobar",
        "https://mail.google.com",
        true,
    );
    let get_str = String::from_utf8(get_bytes).unwrap();
    assert_eq!(
        get_str,
        r#"{"type":"webauthn.get","challenge":"Zm9vYmFy","origin":"https://mail.google.com","crossOrigin":true}"#
    );

    // JSON-escaping of quotes, backslashes, and control characters prevents JSON injection.
    let hostile = "https://evil.test/\"a\\b\n\r\t\u{0008}\u{000C}\u{0000}\u{001F}";
    let escaped_bytes = build_client_data_json(CLIENT_DATA_TYPE_GET, b"x", hostile, false);
    let escaped_str = String::from_utf8(escaped_bytes).unwrap();
    assert_eq!(
        escaped_str,
        r#"{"type":"webauthn.get","challenge":"eA","origin":"https://evil.test/\"a\\b\n\r\t\b\f\u0000\u001f","crossOrigin":false}"#
    );
}

// ===========================================================================
// 4. End-to-end request validation & COSE / timeout helpers
// ===========================================================================

#[test]
fn prepare_requests_canonicalise_origin_and_enforce_bounds() {
    let make_req = MakeCredentialRequest {
        origin: "https://accounts.google.com:443/v3/signin?foo=bar#hash".to_string(),
        rp_id: Some("google.com".to_string()),
        rp_name: "Google".to_string(),
        user_id: vec![1, 2, 3, 4],
        user_name: "alice@gmail.com".to_string(),
        user_display_name: "Alice".to_string(),
        challenge: vec![0xAA; 32],
        pub_key_cred_params: vec![COSE_ALG_ES256, COSE_ALG_RS256],
        exclude_credentials: vec![CredentialDescriptor {
            id: vec![9, 8, 7],
            transports: vec!["internal".to_string(), "hybrid".to_string()],
        }],
        timeout_ms: 30_000,
        user_verification: UserVerification::Preferred,
        resident_key: ResidentKey::Preferred,
        attestation: AttestationPref::None,
        cross_origin: false,
    };

    let (origin, rp_id, client_data) = prepare_make_credential(&make_req).unwrap();
    // Path, query, fragment, and default port 443 are stripped from clientDataJSON.origin!
    assert_eq!(origin, "https://accounts.google.com");
    assert_eq!(rp_id, "google.com");
    let json = String::from_utf8(client_data).unwrap();
    assert!(json.contains(r#""type":"webauthn.create""#));
    assert!(json.contains(r#""origin":"https://accounts.google.com""#));
    assert!(!json.contains("signin"));
    assert!(!json.contains("foo=bar"));

    // Compromised renderer trying to pass oversized user_id (>64 bytes) is rejected.
    let mut bad_uid = make_req.clone();
    bad_uid.user_id = vec![0x42; 65];
    assert_eq!(
        prepare_make_credential(&bad_uid).unwrap_err().kind,
        WebAuthnErrorKind::TypeError
    );

    // Compromised renderer trying to pass NUL byte in rp_name is rejected.
    let mut bad_nul = make_req.clone();
    bad_nul.rp_name = "Google\0Evil".to_string();
    assert_eq!(
        prepare_make_credential(&bad_nul).unwrap_err().kind,
        WebAuthnErrorKind::TypeError
    );

    // Compromised renderer trying to pass empty challenge is rejected.
    let mut bad_chal = make_req.clone();
    bad_chal.challenge.clear();
    assert_eq!(
        prepare_make_credential(&bad_chal).unwrap_err().kind,
        WebAuthnErrorKind::TypeError
    );

    // Compromised renderer calling top-level `get_assertion` with cross-site rpId
    // fails validation immediately with SecurityError (never invokes OS dialog!).
    let evil_get = GetAssertionRequest {
        origin: "https://evil.example".to_string(),
        rp_id: Some("google.com".to_string()),
        challenge: vec![0xBB; 32],
        allow_credentials: vec![],
        timeout_ms: 0,
        user_verification: UserVerification::Required,
        cross_origin: false,
    };
    let err = webauthn::get_assertion(0, &evil_get).unwrap_err();
    assert_eq!(err.kind, WebAuthnErrorKind::SecurityError);
    assert_eq!(err.dom_name(), "SecurityError");

    // Valid `prepare_get_assertion` strips path/query and builds `webauthn.get` clientDataJSON.
    let good_get = GetAssertionRequest {
        origin: "https://mail.google.com/mail/u/0/#inbox".to_string(),
        rp_id: Some("google.com".to_string()),
        challenge: vec![0xCC; 32],
        allow_credentials: vec![CredentialDescriptor {
            id: vec![1, 2, 3, 4],
            transports: vec!["usb".to_string(), "hybrid".to_string()],
        }],
        timeout_ms: 45_000,
        user_verification: UserVerification::Discouraged,
        cross_origin: false,
    };
    let (get_origin, get_rp_id, get_cdj) = prepare_get_assertion(&good_get).unwrap();
    assert_eq!(get_origin, "https://mail.google.com");
    assert_eq!(get_rp_id, "google.com");
    let get_json = String::from_utf8(get_cdj).unwrap();
    assert!(get_json.contains(r#""type":"webauthn.get""#));
    assert!(get_json.contains(r#""origin":"https://mail.google.com""#));
    assert!(!get_json.contains("inbox"));

    // Compromised renderer calling `make_credential` / `make_credential_cancellable` with
    // cross-site rpId or insecure origin fails BEFORE ever touching OS webauthn.dll.
    let mut evil_make = make_req.clone();
    evil_make.origin = "http://accounts.google.com".to_string();
    evil_make.resident_key = ResidentKey::Required;
    evil_make.attestation = AttestationPref::Enterprise;
    assert_eq!(
        webauthn::make_credential(0, &evil_make).unwrap_err().kind,
        WebAuthnErrorKind::SecurityError
    );

    let mut evil_make2 = make_req.clone();
    evil_make2.origin = "https://phishing.test".to_string();
    evil_make2.rp_id = Some("google.com".to_string());
    evil_make2.attestation = AttestationPref::Direct;
    let fake_cancel = CancellationId([0x11; 16]);
    assert_eq!(
        webauthn::make_credential_cancellable(0, &evil_make2, Some(&fake_cancel))
            .unwrap_err()
            .kind,
        WebAuthnErrorKind::SecurityError
    );

    // Oversized credential list / empty credential ID / oversized pubKeyCredParams rejected.
    let mut bad_cred = make_req.clone();
    bad_cred.attestation = AttestationPref::Indirect;
    bad_cred.exclude_credentials = vec![CredentialDescriptor { id: vec![], transports: vec![] }];
    assert_eq!(
        prepare_make_credential(&bad_cred).unwrap_err().kind,
        WebAuthnErrorKind::TypeError
    );
    let mut too_many_params = make_req.clone();
    too_many_params.pub_key_cred_params = vec![COSE_ALG_ES256; 65];
    assert_eq!(
        prepare_make_credential(&too_many_params).unwrap_err().kind,
        WebAuthnErrorKind::TypeError
    );

    // Error constructors & Display formatting.
    assert_eq!(WebAuthnError::not_allowed("denied").dom_name(), "NotAllowedError");
    assert_eq!(WebAuthnError::invalid_state("exists").dom_name(), "InvalidStateError");
    assert_eq!(WebAuthnError::constraint("full").dom_name(), "ConstraintError");
    assert_eq!(WebAuthnError::abort("aborted").dom_name(), "AbortError");
    assert!(WebAuthnError::security("bad").to_string().contains("SecurityError"));

    // COSE algorithm round-trip and timeout clamping.
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_ES256), CoseAlgorithm::Es256);
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_EDDSA), CoseAlgorithm::EdDsa);
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_ES384), CoseAlgorithm::Es384);
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_ES512), CoseAlgorithm::Es512);
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_PS256), CoseAlgorithm::Ps256);
    assert_eq!(CoseAlgorithm::from_i32(COSE_ALG_RS256), CoseAlgorithm::Rs256);
    assert_eq!(CoseAlgorithm::Es256.to_i32(), -7);
    assert_eq!(clamp_timeout_ms(0), webauthn::DEFAULT_TIMEOUT_MS);
    assert_eq!(clamp_timeout_ms(9_999_999), webauthn::MAX_TIMEOUT_MS);
    assert_eq!(clamp_timeout_ms(15_000), 15_000);
}

#[test]
fn rp_id_handles_idna_punycode_canonicalisation() {
    let idn_origin = url("https://sub.xn--mnchen-3ya.de/");
    assert_eq!(
        validate_rp_id(&idn_origin, Some("münchen.de")).unwrap(),
        "xn--mnchen-3ya.de"
    );
    assert_eq!(
        validate_rp_id(&idn_origin, Some("xn--mnchen-3ya.de")).unwrap(),
        "xn--mnchen-3ya.de"
    );
}

// ===========================================================================
// 5. Windows `webauthn_win` ABI, HRESULT mapping, version capping & live probe
// ===========================================================================

#[cfg(windows)]
#[test]
fn win_abi_struct_layouts_and_version_capping() {
    use std::mem::{align_of, size_of};
    use webauthn::win::*;

    // GUID is strictly 16 bytes, 4-byte aligned.
    assert_eq!(size_of::<GUID>(), 16);
    assert_eq!(align_of::<GUID>(), 4);

    // On x64 (8-byte pointers), verify exact ABI sizes and critical field offsets
    // against Windows SDK 10.0.26100.0 `webauthn.h`:
    if size_of::<usize>() == 8 {
        use std::mem::offset_of;
        assert_eq!(size_of::<WEBAUTHN_RP_ENTITY_INFORMATION>(), 32);
        assert_eq!(size_of::<WEBAUTHN_USER_ENTITY_INFORMATION>(), 40);
        assert_eq!(size_of::<WEBAUTHN_CLIENT_DATA>(), 24);
        assert_eq!(size_of::<WEBAUTHN_COSE_CREDENTIAL_PARAMETER>(), 24);
        assert_eq!(size_of::<WEBAUTHN_COSE_CREDENTIAL_PARAMETERS>(), 16);
        assert_eq!(size_of::<WEBAUTHN_CREDENTIAL>(), 24);
        assert_eq!(size_of::<WEBAUTHN_CREDENTIALS>(), 16);
        assert_eq!(size_of::<WEBAUTHN_CREDENTIAL_EX>(), 32);
        assert_eq!(size_of::<WEBAUTHN_CREDENTIAL_LIST>(), 16);
        assert_eq!(size_of::<WEBAUTHN_EXTENSION>(), 24);
        assert_eq!(size_of::<WEBAUTHN_EXTENSIONS>(), 16);

        // Verify key version-boundary field offsets in options & output structs.
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, dwVersion), 0);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, CredentialList), 8);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, Extensions), 24);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, dwFlags), 56);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, pCancellationId), 64);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, pExcludeCredentialList), 72);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, dwEnterpriseAttestation), 80);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, bPreferResidentKey), 88);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_MAKE_CREDENTIAL_OPTIONS, bBrowserInPrivateMode), 92);

        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, dwVersion), 0);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, CredentialList), 8);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, Extensions), 24);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, dwFlags), 48);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, pwszU2fAppId), 56);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, pCancellationId), 72);
        assert_eq!(offset_of!(WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, pAllowCredentialList), 80);

        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, dwVersion), 0);
        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, pbAttestationObject), 72);
        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, cbCredentialId), 80);
        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, pbCredentialId), 88);
        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, Extensions), 96);
        assert_eq!(offset_of!(WEBAUTHN_CREDENTIAL_ATTESTATION, dwUsedTransport), 112);

        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, dwVersion), 0);
        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, pbAuthenticatorData), 8);
        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, pbSignature), 24);
        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, Credential), 32);
        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, cbUserId), 56);
        assert_eq!(offset_of!(WEBAUTHN_ASSERTION, pbUserId), 64);
    }

    // Option dwVersion capping never exceeds what the host OS API version supports.
    assert_eq!(make_credential_options_version(0), 0);
    assert_eq!(make_credential_options_version(1), 3);
    assert_eq!(make_credential_options_version(2), 3);
    assert_eq!(make_credential_options_version(3), 4);
    assert_eq!(make_credential_options_version(4), 5);
    assert_eq!(make_credential_options_version(9), 5);

    assert_eq!(get_assertion_options_version(0), 0);
    assert_eq!(get_assertion_options_version(1), 4);
    assert_eq!(get_assertion_options_version(2), 4);
    assert_eq!(get_assertion_options_version(3), 5);
    assert_eq!(get_assertion_options_version(4), 6);
    assert_eq!(get_assertion_options_version(9), 6);

    // Transport encoding gates newer flags by OS API version.
    let all = vec![
        "usb".to_string(),
        "nfc".to_string(),
        "ble".to_string(),
        "internal".to_string(),
        "hybrid".to_string(),
        "smart-card".to_string(),
    ];
    let mask_v1 = encode_transports(&all, WEBAUTHN_API_VERSION_1);
    assert_eq!(mask_v1 & WEBAUTHN_CTAP_TRANSPORT_HYBRID, 0);
    assert_eq!(mask_v1 & WEBAUTHN_CTAP_TRANSPORT_SMART_CARD, 0);
    assert_eq!(decode_transports(mask_v1), vec!["usb", "nfc", "ble", "internal"]);

    let mask_v6 = encode_transports(&all, WEBAUTHN_API_VERSION_6);
    assert_ne!(mask_v6 & WEBAUTHN_CTAP_TRANSPORT_HYBRID, 0);
    assert_eq!(mask_v6 & WEBAUTHN_CTAP_TRANSPORT_SMART_CARD, 0);
    assert_eq!(decode_transports(mask_v6), vec!["usb", "nfc", "ble", "internal", "hybrid"]);

    let mask_v8 = encode_transports(&all, WEBAUTHN_API_VERSION_8);
    assert_eq!(
        decode_transports(mask_v8),
        vec!["usb", "nfc", "ble", "internal", "hybrid", "smart-card"]
    );

    // GUID <-> CancellationId round-trip.
    let g = GUID {
        Data1: 0x1122_3344,
        Data2: 0x5566,
        Data3: 0x7788,
        Data4: [0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01],
    };
    let cid = g.to_cancellation_id();
    assert_eq!(GUID::from_cancellation_id(&cid), g);
}

#[cfg(windows)]
#[test]
fn win_hresult_translation_maps_to_standard_dom_exceptions() {
    use webauthn::win::*;

    assert_eq!(hresult_to_error(NTE_USER_CANCELLED).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_EXISTS).dom_name(), "InvalidStateError");
    assert_eq!(hresult_to_error(NTE_NOT_FOUND).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_DEVICE_NOT_READY).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_DEVICE_NOT_FOUND).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_PERM).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_NOT_SUPPORTED).dom_name(), "NotSupportedError");
    assert_eq!(hresult_to_error(HRESULT_ERROR_NOT_SUPPORTED).dom_name(), "NotSupportedError");
    assert_eq!(hresult_to_error(NTE_INVALID_PARAMETER).dom_name(), "NotSupportedError");
    assert_eq!(hresult_to_error(HRESULT_ERROR_CANCELLED).dom_name(), "AbortError");
    assert_eq!(hresult_to_error(HRESULT_ERROR_TIMEOUT).dom_name(), "NotAllowedError");
    assert_eq!(hresult_to_error(NTE_TOKEN_KEYSET_STORAGE_FULL).dom_name(), "ConstraintError");
    assert_eq!(hresult_to_error(E_FAIL).dom_name(), "UnknownError");
    assert_eq!(hresult_to_error(NTE_USER_CANCELLED).os_code, Some(NTE_USER_CANCELLED));
}

#[cfg(windows)]
#[test]
fn win_real_webauthn_dll_probe() {
    // Live probe against Windows System32\webauthn.dll:
    let ver = webauthn::api_version();
    assert!(ver >= 1, "expected Windows webauthn.dll API version >= 1, got {ver}");

    // Must complete cleanly without crashing (returns true or false depending on Windows Hello setup).
    let _uvpaa = webauthn::is_uvpaa();

    // Allocate a real cancellation GUID via WebAuthNGetCancellationId and verify it is non-zero.
    let cancel_id = webauthn::new_cancellation_id().expect("WebAuthNGetCancellationId should succeed");
    assert_ne!(cancel_id.0, [0u8; 16], "cancellation GUID should not be all zeros");

    // Cancelling a fresh unused GUID should return cleanly without crashing.
    let _ = webauthn::cancel_operation(&cancel_id);
}
