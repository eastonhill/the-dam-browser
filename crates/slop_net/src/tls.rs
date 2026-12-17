//! The TLS seam. Everything above this file speaks plain bytes over a
//! [`Stream`]; anything that can turn a `TcpStream` into an encrypted
//! `Stream` can be plugged in.

use crate::NetError;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

/// A bidirectional byte stream (plain TCP or TLS).
pub trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send + ?Sized> Stream for T {}

/// What a connection with ALPN turned into.
pub enum Negotiated {
    /// No protocol was picked, or `http/1.1` was: one stream for HTTP/1.1.
    Http1(Box<dyn Stream>),
    /// The server picked `h2`. An HTTP/2 connection carries many requests at
    /// once, so it is read on one thread while others write: the two halves
    /// must work at the same time from different threads (a reader blocked
    /// waiting for bytes must not hold up the writer).
    H2 { reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send> },
}

/// Wraps an established TCP connection in TLS.
///
/// Implement this to swap in your own TLS stack. It must verify the server
/// certificate against `server_name`.
pub trait TlsConnector: Send + Sync {
    fn connect(&self, server_name: &str, tcp: TcpStream) -> Result<Box<dyn Stream>, NetError>;

    /// Like [`connect`](Self::connect), offering the application protocols
    /// in `alpn` (e.g. `"h2"`, `"http/1.1"`) and returning what the server
    /// picked. A backend without ALPN keeps this default, and the client
    /// then speaks HTTP/1.1.
    fn connect_alpn(&self, server_name: &str, tcp: TcpStream, alpn: &[&str]) -> Result<Negotiated, NetError> {
        let _ = alpn;
        Ok(Negotiated::Http1(self.connect(server_name, tcp)?))
    }
}

#[cfg(feature = "rustls")]
pub use rustls_backend::{add_extra_root_cert_pem, RustlsConnector, ServerTlsStream, TlsAcceptor};

#[cfg(not(feature = "rustls"))]
pub fn add_extra_root_cert_pem(_pem: &str) -> Result<usize, NetError> {
    Err(NetError::NoTlsBackend)
}

#[cfg(not(feature = "rustls"))]
pub struct TlsAcceptor;

#[cfg(not(feature = "rustls"))]
impl TlsAcceptor {
    pub fn from_pem_files(_cert_path: &Path, _key_path: &Path) -> Result<Self, NetError> {
        Err(NetError::NoTlsBackend)
    }
    pub fn from_pem(_cert_pem: &str, _key_pem: &str) -> Result<Self, NetError> {
        Err(NetError::NoTlsBackend)
    }
    pub fn accept(&self, _tcp: TcpStream) -> Result<ServerTlsStream, NetError> {
        Err(NetError::NoTlsBackend)
    }
}

#[cfg(not(feature = "rustls"))]
pub struct ServerTlsStream(TcpStream);

#[cfg(not(feature = "rustls"))]
impl ServerTlsStream {
    pub fn get_ref(&self) -> &TcpStream {
        &self.0
    }
    pub fn send_close_notify(&mut self) {}
}

#[cfg(not(feature = "rustls"))]
impl Read for ServerTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(not(feature = "rustls"))]
impl Write for ServerTlsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(feature = "rustls")]
mod rustls_backend {
    use super::*;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer, ServerName, UnixTime,
    };
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};
    use std::io;
    use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

    /// Extra PEM-decoded DER root CA certificates registered at runtime (e.g. by the WPT runner).
    static EXTRA_ROOT_CERTS: LazyLock<Mutex<Vec<Vec<u8>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

    fn decode_pem_base64(input: &str) -> Option<Vec<u8>> {
        fn val(b: u8) -> Option<u8> {
            match b {
                b'A'..=b'Z' => Some(b - b'A'),
                b'a'..=b'z' => Some(b - b'a' + 26),
                b'0'..=b'9' => Some(b - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if bytes.is_empty() || bytes.len() % 4 != 0 {
            return None;
        }
        let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
        for chunk in bytes.chunks_exact(4) {
            let a = val(chunk[0])?;
            let b = val(chunk[1])?;
            out.push((a << 2) | (b >> 4));
            if chunk[2] != b'=' {
                let c = val(chunk[2])?;
                out.push((b << 4) | (c >> 2));
                if chunk[3] != b'=' {
                    let d = val(chunk[3])?;
                    out.push((c << 6) | d);
                }
            }
        }
        Some(out)
    }

    /// Extract all `(label, der_bytes)` PEM blocks from `pem`, ignoring any
    /// human-readable preamble text outside `-----BEGIN ...-----` / `-----END ...-----`.
    fn parse_pem_blocks(pem: &str) -> Vec<(String, Vec<u8>)> {
        let mut blocks = Vec::new();
        let mut current_label: Option<String> = None;
        let mut body = String::new();
        for raw_line in pem.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("-----BEGIN ") {
                if let Some(label) = rest.strip_suffix("-----") {
                    current_label = Some(label.trim().to_string());
                    body.clear();
                    continue;
                }
            }
            if let Some(ref label) = current_label {
                let end_marker = format!("-----END {label}-----");
                if line == end_marker {
                    if let Some(der) = decode_pem_base64(&body) {
                        blocks.push((label.clone(), der));
                    }
                    current_label = None;
                    body.clear();
                } else {
                    body.push_str(line);
                }
            }
        }
        blocks
    }

    fn parse_pem_certs(pem: &str) -> Vec<CertificateDer<'static>> {
        parse_pem_blocks(pem)
            .into_iter()
            .filter(|(label, _)| label == "CERTIFICATE")
            .map(|(_, der)| CertificateDer::from(der))
            .collect()
    }

    fn parse_pem_private_key(pem: &str) -> Result<PrivateKeyDer<'static>, NetError> {
        for (label, der) in parse_pem_blocks(pem) {
            match label.as_str() {
                "PRIVATE KEY" => return Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der))),
                "RSA PRIVATE KEY" => return Ok(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der))),
                "EC PRIVATE KEY" => return Ok(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der))),
                _ => {}
            }
        }
        Err(NetError::Tls("no supported private key found in PEM".into()))
    }

    /// Register extra root CA certificates (PEM) for all subsequently created
    /// [`RustlsConnector`] instances (e.g. WPT's test CA).
    pub fn add_extra_root_cert_pem(pem: &str) -> Result<usize, NetError> {
        let certs = parse_pem_certs(pem);
        if certs.is_empty() {
            return Err(NetError::Tls("no CERTIFICATE blocks found in PEM".into()));
        }
        let count = certs.len();
        let mut guard = EXTRA_ROOT_CERTS.lock().unwrap_or_else(|e| e.into_inner());
        for c in certs {
            guard.push(c.as_ref().to_vec());
        }
        Ok(count)
    }

    fn collect_extra_root_ders() -> Vec<Vec<u8>> {
        let mut ders = EXTRA_ROOT_CERTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(path) = std::env::var_os("SLOP_WPT_CA_CERT") {
            if let Ok(pem) = std::fs::read_to_string(path) {
                for c in parse_pem_certs(&pem) {
                    ders.push(c.as_ref().to_vec());
                }
            }
        }
        ders
    }

    fn is_loopback_server_name(name: &ServerName<'_>) -> bool {
        let raw = name.to_str();
        let trimmed = raw.trim_end_matches('.');
        let lower = trimmed.to_ascii_lowercase();
        lower == "localhost"
            || lower.ends_with(".localhost")
            || trimmed.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
            || trimmed.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Server certificate verifier used ONLY when extra test CA roots (such as
    /// `SLOP_WPT_CA_CERT`) have been explicitly configured. Verifies against
    /// the primary verifier first, then against the extra CA store (including
    /// mapping local WPT loopback names to `web-platform.test`).
    #[derive(Debug)]
    struct ExtraCaVerifier {
        primary: Arc<dyn ServerCertVerifier>,
        extra: Arc<dyn ServerCertVerifier>,
    }

    impl ServerCertVerifier for ExtraCaVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            intermediates: &[CertificateDer<'_>],
            server_name: &ServerName<'_>,
            ocsp_response: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            match self.primary.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
                Ok(ok) => Ok(ok),
                Err(primary_err) => {
                    if let Ok(ok) = self.extra.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
                        return Ok(ok);
                    }
                    if is_loopback_server_name(server_name) {
                        if let Ok(wpt_name) = ServerName::try_from("web-platform.test".to_string()) {
                            if let Ok(ok) = self.extra.verify_server_cert(end_entity, intermediates, &wpt_name, ocsp_response, now) {
                                return Ok(ok);
                            }
                        }
                    }
                    Err(primary_err)
                }
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.primary.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.primary.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.primary.supported_verify_schemes()
        }
    }

    /// Server-side TLS acceptor backed by `rustls`, used by the local WPT server
    /// for `wss://` and `https://` listeners.
    pub struct TlsAcceptor {
        config: Arc<rustls::ServerConfig>,
    }

    impl TlsAcceptor {
        pub fn from_pem_files(cert_path: &Path, key_path: &Path) -> Result<Self, NetError> {
            let cert_pem = std::fs::read_to_string(cert_path)?;
            let key_pem = std::fs::read_to_string(key_path)?;
            Self::from_pem(&cert_pem, &key_pem)
        }

        pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, NetError> {
            let certs = parse_pem_certs(cert_pem);
            if certs.is_empty() {
                return Err(NetError::Tls("no certificates found in PEM".into()));
            }
            let key = parse_pem_private_key(key_pem)?;
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| NetError::Tls(e.to_string()))?
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .map_err(|e| NetError::Tls(e.to_string()))?;
            Ok(TlsAcceptor { config: Arc::new(config) })
        }

        pub fn accept(&self, mut tcp: TcpStream) -> Result<ServerTlsStream, NetError> {
            let mut conn = rustls::ServerConnection::new(self.config.clone())
                .map_err(|e| NetError::Tls(e.to_string()))?;
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp).map_err(|e| match e.kind() {
                    io::ErrorKind::InvalidData => NetError::Tls(e.to_string()),
                    _ => NetError::Io(e),
                })?;
            }
            Ok(ServerTlsStream { inner: rustls::StreamOwned::new(conn, tcp) })
        }
    }

    /// An accepted server-side TLS stream wrapping a `TcpStream`.
    pub struct ServerTlsStream {
        inner: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    }

    impl ServerTlsStream {
        pub fn get_ref(&self) -> &TcpStream {
            &self.inner.sock
        }

        pub fn send_close_notify(&mut self) {
            self.inner.conn.send_close_notify();
            let _ = self.inner.flush();
        }
    }

    impl Read for ServerTlsStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for ServerTlsStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    /// The default backend: rustls with OS certificate chain & revocation
    /// validation on Windows (`CertGetCertificateChain` + `CERT_CHAIN_POLICY_SSL`),
    /// falling back to Mozilla's `webpki-roots` elsewhere.
    pub struct RustlsConnector {
        config: Arc<rustls::ClientConfig>,
    }

    impl Default for RustlsConnector {
        fn default() -> Self {
            Self::new()
        }
    }

    impl RustlsConnector {
        pub fn new() -> Self {
            let extra_ders = collect_extra_root_ders();
            Self::build_with_extra_ders(&extra_ders)
        }

        /// Build a connector that additionally trusts the root CA certificate(s)
        /// in `pem` (without modifying process-global state).
        pub fn with_extra_root_pem(pem: &str) -> Result<Self, NetError> {
            let certs = parse_pem_certs(pem);
            if certs.is_empty() {
                return Err(NetError::Tls("no CERTIFICATE blocks found in PEM".into()));
            }
            let ders: Vec<Vec<u8>> = certs.into_iter().map(|c| c.as_ref().to_vec()).collect();
            Ok(Self::build_with_extra_ders(&ders))
        }

        fn build_with_extra_ders(extra_ders: &[Vec<u8>]) -> Self {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            // `ring` lacks post-quantum key exchange (aws-lc-rs has it), but it
            // builds without CMake/NASM on Windows. Good enough for a toy browser.
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());

            if !extra_ders.is_empty() {
                let mut extra_roots = rustls::RootCertStore::empty();
                let mut added = 0usize;
                for der in extra_ders {
                    if extra_roots.add(CertificateDer::from(der.clone())).is_ok() {
                        added += 1;
                    }
                }
                if added > 0 {
                    if let Ok(extra_verifier) =
                        rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(extra_roots), provider.clone())
                            .build()
                    {
                        let webpki_primary: Arc<dyn ServerCertVerifier> =
                            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                                .build()
                                .expect("webpki verifier builds with default roots");
                        #[cfg(windows)]
                        let primary: Arc<dyn ServerCertVerifier> = Arc::new(
                            windows_verifier::WindowsCertVerifier::new(provider.clone(), webpki_primary),
                        );
                        #[cfg(not(windows))]
                        let primary = webpki_primary;
                        let verifier = Arc::new(ExtraCaVerifier {
                            primary,
                            extra: extra_verifier,
                        });
                        let config = rustls::ClientConfig::builder_with_provider(provider)
                            .with_safe_default_protocol_versions()
                            .expect("the ring provider supports the default TLS versions")
                            .dangerous()
                            .with_custom_certificate_verifier(verifier)
                            .with_no_client_auth();
                        return RustlsConnector { config: Arc::new(config) };
                    }
                }
            }

            #[cfg(windows)]
            let config = {
                let fallback = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                    .build()
                    .expect("webpki verifier builds with default roots");
                let verifier = Arc::new(windows_verifier::WindowsCertVerifier::new(provider.clone(), fallback));
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("the ring provider supports the default TLS versions")
                    .dangerous()
                    .with_custom_certificate_verifier(verifier)
                    .with_no_client_auth()
            };
            #[cfg(not(windows))]
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("the ring provider supports the default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            RustlsConnector { config: Arc::new(config) }
        }
    }

    impl TlsConnector for RustlsConnector {
        fn connect(&self, server_name: &str, tcp: TcpStream) -> Result<Box<dyn Stream>, NetError> {
            let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let conn = rustls::ClientConnection::new(self.config.clone(), name)
                .map_err(|e| NetError::Tls(e.to_string()))?;
            Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
        }

        fn connect_alpn(&self, server_name: &str, mut tcp: TcpStream, alpn: &[&str]) -> Result<Negotiated, NetError> {
            let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let mut config = (*self.config).clone();
            config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
            let mut conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| NetError::Tls(e.to_string()))?;
            // The negotiated protocol is known once the handshake is done.
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp).map_err(|e| match e.kind() {
                    io::ErrorKind::InvalidData => NetError::Tls(e.to_string()),
                    _ => NetError::Io(e),
                })?;
            }
            if conn.alpn_protocol() != Some(b"h2") {
                return Ok(Negotiated::Http1(Box::new(rustls::StreamOwned::new(conn, tcp))));
            }
            let shared = Arc::new(Mutex::new(conn));
            // The reader keeps the original socket, so that the caller can
            // change its read timeout (on Windows a clone has its own).
            let writer = SplitWriter { tls: shared.clone(), tcp: tcp.try_clone()? };
            let reader = SplitReader { tls: shared, tcp, raw: Vec::new(), used: 0, eof: false };
            Ok(Negotiated::H2 { reader: Box::new(reader), writer: Box::new(writer) })
        }
    }

    // The two halves of a TLS connection. The rustls state sits behind a
    // mutex that is held only while bytes are encrypted or decrypted, never
    // during socket I/O, so a read blocked on the socket does not stop a write.
    // Each half has its own handle to the socket.

    fn lock(tls: &Mutex<rustls::ClientConnection>) -> MutexGuard<'_, rustls::ClientConnection> {
        tls.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct SplitReader {
        tls: Arc<Mutex<rustls::ClientConnection>>,
        tcp: TcpStream,
        /// Bytes from the socket that rustls has not taken yet (from `used` on).
        raw: Vec<u8>,
        used: usize,
        /// The socket reached its end (told to rustls once `raw` is used up).
        eof: bool,
    }

    impl Read for SplitReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            loop {
                {
                    let mut tls = lock(&self.tls);
                    while self.used < self.raw.len() {
                        let mut rest = &self.raw[self.used..];
                        match tls.read_tls(&mut rest) {
                            Ok(0) => break, // close_notify seen
                            Ok(n) => self.used += n,
                            Err(_) => break, // plaintext buffer full: hand some out first
                        }
                        tls.process_new_packets().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    }
                    if self.eof && self.used == self.raw.len() {
                        let _ = tls.read_tls(&mut &[][..]);
                        tls.process_new_packets().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    }
                    match tls.reader().read(buf) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e),
                    }
                    if self.eof {
                        return Ok(0);
                    }
                    if self.used < self.raw.len() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "TLS made no progress"));
                    }
                }
                // Nothing to decrypt: wait for the socket, without the lock.
                self.raw.resize(32 * 1024, 0);
                self.used = 0;
                match self.tcp.read(&mut self.raw) {
                    Ok(n) => {
                        self.raw.truncate(n);
                        self.eof = n == 0;
                    }
                    Err(e) => {
                        self.raw.clear();
                        if e.kind() != io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    struct SplitWriter {
        tls: Arc<Mutex<rustls::ClientConnection>>,
        tcp: TcpStream,
    }

    impl SplitWriter {
        /// Encrypt `data` (and anything rustls queued itself, such as a
        /// KeyUpdate reply) under the lock; the socket write happens after.
        fn seal(&self, data: &[u8]) -> io::Result<(usize, Vec<u8>)> {
            let mut tls = lock(&self.tls);
            let n = if data.is_empty() { 0 } else { tls.writer().write(data)? };
            let mut out = Vec::new();
            while tls.wants_write() {
                tls.write_tls(&mut out)?;
            }
            Ok((n, out))
        }
    }

    impl Write for SplitWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let (n, out) = self.seal(data)?;
            self.tcp.write_all(&out)?;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            let (_, out) = self.seal(&[])?;
            self.tcp.write_all(&out)?;
            self.tcp.flush()
        }
    }

    #[cfg(windows)]
    mod windows_verifier {
        use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
        use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};
        use std::ffi::c_void;
        use std::ptr;
        use std::sync::Arc;

        const X509_ASN_ENCODING: u32 = 0x0000_0001;
        const PKCS_7_ASN_ENCODING: u32 = 0x0001_0000;
        const ENCODING: u32 = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
        const CERT_STORE_PROV_MEMORY: *const c_void = 2 as *const c_void;
        const CERT_STORE_ADD_ALWAYS: u32 = 4;
        const CERT_OCSP_RESPONSE_PROP_ID: u32 = 70;
        const USAGE_MATCH_TYPE_AND: u32 = 0;
        const CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT: u32 = 0x4000_0000;
        // Soft-fail: a chain whose revocation status cannot be learned (the
        // OCSP/CRL server is offline, 0x80092013) passes; one found revoked
        // does not (checked through `CERT_TRUST_IS_REVOKED` above the policy).
        const CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS: u32 = 0x0000_0F00;
        const CERT_CHAIN_POLICY_SSL: *const c_void = 4 as *const c_void;
        const AUTHTYPE_SERVER: u32 = 2;
        const CERT_TRUST_IS_REVOKED: u32 = 0x0000_0004;

        const CERT_E_EXPIRED: u32 = 0x800B_0101;
        const CERT_E_UNTRUSTEDROOT: u32 = 0x800B_0109;
        const CERT_E_REVOKED: u32 = 0x800B_010C;
        const CERT_E_CN_NO_MATCH: u32 = 0x800B_010F;
        const CRYPT_E_REVOKED: u32 = 0x8009_2010;

        #[repr(C)]
        struct CryptDataBlob {
            cb_data: u32,
            pb_data: *const u8,
        }

        #[repr(C)]
        struct CtlUsage {
            c_usage_identifier: u32,
            rgpsz_usage_identifier: *const *const u8,
        }

        #[repr(C)]
        struct CertUsageMatch {
            dw_type: u32,
            usage: CtlUsage,
        }

        #[repr(C)]
        struct CertChainPara {
            cb_size: u32,
            requested_usage: CertUsageMatch,
            requested_issuance_policy: CertUsageMatch,
            dw_url_retrieval_timeout: u32,
            f_check_revocation_freshness_time: i32,
            dw_revocation_freshness_time: u32,
            pft_cache_resync: *const c_void,
            p_strong_sign_para: *const c_void,
            dw_strong_sign_flags: u32,
        }

        #[repr(C)]
        struct CertTrustStatus {
            dw_error_status: u32,
            dw_info_status: u32,
        }

        #[repr(C)]
        struct CertChainContextHead {
            cb_size: u32,
            trust_status: CertTrustStatus,
        }

        #[repr(C)]
        struct SslExtraCertChainPolicyPara {
            cb_size: u32,
            dw_auth_type: u32,
            fdw_checks: u32,
            pwsz_server_name: *const u16,
        }

        #[repr(C)]
        struct CertChainPolicyPara {
            cb_size: u32,
            dw_flags: u32,
            pv_extra_policy_para: *mut c_void,
        }

        #[repr(C)]
        struct CertChainPolicyStatus {
            cb_size: u32,
            dw_error: u32,
            l_chain_index: i32,
            l_element_index: i32,
            pv_extra_policy_status: *mut c_void,
        }

        #[link(name = "crypt32")]
        unsafe extern "system" {
            fn CertCreateCertificateContext(
                dw_cert_encoding_type: u32,
                pb_cert_encoded: *const u8,
                cb_cert_encoded: u32,
            ) -> *const c_void;
            fn CertFreeCertificateContext(p_cert_context: *const c_void) -> i32;
            fn CertSetCertificateContextProperty(
                p_cert_context: *const c_void,
                dw_prop_id: u32,
                dw_flags: u32,
                pv_data: *const c_void,
            ) -> i32;
            #[cfg(test)]
            fn CertGetCertificateContextProperty(
                p_cert_context: *const c_void,
                dw_prop_id: u32,
                pv_data: *mut c_void,
                pcb_data: *mut u32,
            ) -> i32;
            fn CertOpenStore(
                lpsz_store_provider: *const c_void,
                dw_msg_and_cert_encoding_type: u32,
                h_crypt_prov: usize,
                dw_flags: u32,
                pv_para: *const c_void,
            ) -> *mut c_void;
            fn CertCloseStore(h_cert_store: *mut c_void, dw_flags: u32) -> i32;
            fn CertAddEncodedCertificateToStore(
                h_cert_store: *mut c_void,
                dw_cert_encoding_type: u32,
                pb_cert_encoded: *const u8,
                cb_cert_encoded: u32,
                dw_add_disposition: u32,
                pp_cert_context: *mut *const c_void,
            ) -> i32;
            fn CertGetCertificateChain(
                h_chain_engine: *mut c_void,
                p_cert_context: *const c_void,
                p_time: *const c_void,
                h_additional_store: *mut c_void,
                p_chain_para: *const CertChainPara,
                dw_flags: u32,
                pv_reserved: *mut c_void,
                pp_chain_context: *mut *const CertChainContextHead,
            ) -> i32;
            fn CertFreeCertificateChain(p_chain_context: *const CertChainContextHead);
            fn CertVerifyCertificateChainPolicy(
                psz_policy_oid: *const c_void,
                p_chain_context: *const CertChainContextHead,
                p_policy_para: *const CertChainPolicyPara,
                p_policy_status: *mut CertChainPolicyStatus,
            ) -> i32;
        }

        #[derive(Debug)]
        pub struct WindowsCertVerifier {
            provider: Arc<CryptoProvider>,
            fallback: Arc<dyn ServerCertVerifier>,
        }

        impl WindowsCertVerifier {
            pub fn new(provider: Arc<CryptoProvider>, fallback: Arc<dyn ServerCertVerifier>) -> Self {
                Self { provider, fallback }
            }
        }

        impl ServerCertVerifier for WindowsCertVerifier {
            fn verify_server_cert(
                &self,
                end_entity: &CertificateDer<'_>,
                intermediates: &[CertificateDer<'_>],
                server_name: &ServerName<'_>,
                ocsp_response: &[u8],
                now: UnixTime,
            ) -> Result<ServerCertVerified, Error> {
                let end_len = u32::try_from(end_entity.len()).map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
                let cert_ctx = unsafe { CertCreateCertificateContext(ENCODING, end_entity.as_ptr(), end_len) };
                if cert_ctx.is_null() {
                    return Err(Error::InvalidCertificate(CertificateError::BadEncoding));
                }

                // Attach any TLS-stapled OCSP response to the end-entity cert context
                // BEFORE `CertGetCertificateChain` so Windows evaluates the stapled
                // revocation proof offline without relying solely on soft-fail network OCSP.
                if !ocsp_response.is_empty() {
                    if let Ok(ocsp_len) = u32::try_from(ocsp_response.len()) {
                        let ocsp_blob = CryptDataBlob {
                            cb_data: ocsp_len,
                            pb_data: ocsp_response.as_ptr(),
                        };
                        unsafe {
                            CertSetCertificateContextProperty(
                                cert_ctx,
                                CERT_OCSP_RESPONSE_PROP_ID,
                                0,
                                (&ocsp_blob as *const CryptDataBlob).cast(),
                            );
                        }
                    }
                }

                // Memory store holding intermediate certificates presented by the server.
                let mem_store = unsafe { CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, 0, ptr::null()) };
                if mem_store.is_null() {
                    unsafe { CertFreeCertificateContext(cert_ctx) };
                    return self.fallback.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
                }
                for inter in intermediates {
                    if let Ok(len) = u32::try_from(inter.len()) {
                        unsafe {
                            CertAddEncodedCertificateToStore(mem_store, ENCODING, inter.as_ptr(), len, CERT_STORE_ADD_ALWAYS, ptr::null_mut());
                        }
                    }
                }

                // Request Server Authentication EKU (`1.3.6.1.5.5.7.3.1`) and OS revocation check.
                let server_auth_oid: &[u8] = b"1.3.6.1.5.5.7.3.1\0";
                let mut oids = [server_auth_oid.as_ptr()];
                let chain_para = CertChainPara {
                    cb_size: std::mem::size_of::<CertChainPara>() as u32,
                    requested_usage: CertUsageMatch {
                        dw_type: USAGE_MATCH_TYPE_AND,
                        usage: CtlUsage { c_usage_identifier: 1, rgpsz_usage_identifier: oids.as_mut_ptr() },
                    },
                    requested_issuance_policy: CertUsageMatch {
                        dw_type: USAGE_MATCH_TYPE_AND,
                        usage: CtlUsage { c_usage_identifier: 0, rgpsz_usage_identifier: ptr::null() },
                    },
                    dw_url_retrieval_timeout: 5_000,
                    f_check_revocation_freshness_time: 0,
                    dw_revocation_freshness_time: 0,
                    pft_cache_resync: ptr::null(),
                    p_strong_sign_para: ptr::null(),
                    dw_strong_sign_flags: 0,
                };

                let mut chain_ctx: *const CertChainContextHead = ptr::null();
                let got_chain = unsafe {
                    CertGetCertificateChain(
                        ptr::null_mut(),
                        cert_ctx,
                        ptr::null(),
                        mem_store,
                        &chain_para,
                        CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
                        ptr::null_mut(),
                        &mut chain_ctx,
                    )
                };

                if got_chain == 0 || chain_ctx.is_null() {
                    unsafe {
                        CertCloseStore(mem_store, 0);
                        CertFreeCertificateContext(cert_ctx);
                    }
                    return self.fallback.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
                }

                let trust_err = unsafe { (*chain_ctx).trust_status.dw_error_status };
                let result = if (trust_err & CERT_TRUST_IS_REVOKED) != 0 {
                    Err(Error::InvalidCertificate(CertificateError::Revoked))
                } else {
                    let server_wide: Vec<u16> = server_name.to_str().encode_utf16().chain(std::iter::once(0)).collect();
                    let mut ssl_para = SslExtraCertChainPolicyPara {
                        cb_size: std::mem::size_of::<SslExtraCertChainPolicyPara>() as u32,
                        dw_auth_type: AUTHTYPE_SERVER,
                        fdw_checks: 0,
                        pwsz_server_name: server_wide.as_ptr(),
                    };
                    let policy_para = CertChainPolicyPara {
                        cb_size: std::mem::size_of::<CertChainPolicyPara>() as u32,
                        dw_flags: CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS,
                        pv_extra_policy_para: (&mut ssl_para as *mut SslExtraCertChainPolicyPara).cast(),
                    };
                    let mut policy_status = CertChainPolicyStatus {
                        cb_size: std::mem::size_of::<CertChainPolicyStatus>() as u32,
                        dw_error: 0,
                        l_chain_index: 0,
                        l_element_index: 0,
                        pv_extra_policy_status: ptr::null_mut(),
                    };
                    let verified = unsafe { CertVerifyCertificateChainPolicy(CERT_CHAIN_POLICY_SSL, chain_ctx, &policy_para, &mut policy_status) };
                    if verified == 0 {
                        Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
                    } else if policy_status.dw_error == 0 {
                        Ok(ServerCertVerified::assertion())
                    } else {
                        Err(match policy_status.dw_error {
                            CERT_E_EXPIRED => Error::InvalidCertificate(CertificateError::Expired),
                            CERT_E_CN_NO_MATCH => Error::InvalidCertificate(CertificateError::NotValidForName),
                            CERT_E_REVOKED | CRYPT_E_REVOKED => Error::InvalidCertificate(CertificateError::Revoked),
                            CERT_E_UNTRUSTEDROOT => Error::InvalidCertificate(CertificateError::UnknownIssuer),
                            _ => Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(std::io::Error::other(format!(
                                "Windows certificate policy error {:#010X}",
                                policy_status.dw_error
                            )))))),
                        })
                    }
                };

                unsafe {
                    CertFreeCertificateChain(chain_ctx);
                    CertCloseStore(mem_store, 0);
                    CertFreeCertificateContext(cert_ctx);
                }
                result
            }

            fn verify_tls12_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
            }

            fn verify_tls13_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
            }

            fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
                self.provider.signature_verification_algorithms.supported_schemes()
            }
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn windows_verifier_rejects_malformed_and_untrusted_certs() {
                let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let fallback = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().unwrap();
                let v = WindowsCertVerifier::new(provider, fallback);
                assert!(!v.supported_verify_schemes().is_empty());

                let host = ServerName::try_from("example.com".to_string()).unwrap();
                let bad = CertificateDer::from(vec![0x30, 0x03, 0x01, 0x02, 0x03]);
                let err = v.verify_server_cert(&bad, &[], &host, &[], UnixTime::now()).unwrap_err();
                assert!(matches!(err, Error::InvalidCertificate(CertificateError::BadEncoding)), "got: {err:?}");
            }

            #[test]
            fn windows_ocsp_staple_property_attaches_to_cert_context() {
                // Take any real DER root certificate from webpki-roots? No, webpki-roots stores
                // TrustAnchor SPKIs. Instead, open the Windows ROOT store and grab one cert context
                // (or use an embedded minimal valid DER X.509 v1 certificate) to verify
                // `CertSetCertificateContextProperty(..., CERT_OCSP_RESPONSE_PROP_ID, ...)`.
                // Minimal valid self-signed DER X.509 certificate (CN=test.invalid, RSA/dummy sig).
                const TEST_CERT_DER: &[u8] = &[
                    0x30, 0x81, 0x9c, 0x30, 0x7a, 0x02, 0x01, 0x01, 0x30, 0x0d, 0x06, 0x09, 0x2a,
                    0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b, 0x05, 0x00, 0x30, 0x17, 0x31,
                    0x15, 0x30, 0x13, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0c, 0x74, 0x65, 0x73,
                    0x74, 0x2e, 0x69, 0x6e, 0x76, 0x61, 0x6c, 0x69, 0x64, 0x30, 0x1e, 0x17, 0x0d,
                    0x32, 0x34, 0x30, 0x31, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x5a,
                    0x17, 0x0d, 0x33, 0x34, 0x30, 0x31, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30, 0x30,
                    0x30, 0x5a, 0x30, 0x17, 0x31, 0x15, 0x30, 0x13, 0x06, 0x03, 0x55, 0x04, 0x03,
                    0x0c, 0x0c, 0x74, 0x65, 0x73, 0x74, 0x2e, 0x69, 0x6e, 0x76, 0x61, 0x6c, 0x69,
                    0x64, 0x30, 0x14, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d,
                    0x01, 0x01, 0x01, 0x05, 0x00, 0x03, 0x03, 0x00, 0x01, 0x02, 0x30, 0x0d, 0x06,
                    0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b, 0x05, 0x00, 0x03,
                    0x0f, 0x00, 0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
                    0x08, 0x09, 0x0a,
                ];
                let cert_ctx = unsafe {
                    CertCreateCertificateContext(ENCODING, TEST_CERT_DER.as_ptr(), TEST_CERT_DER.len() as u32)
                };
                assert!(!cert_ctx.is_null(), "Windows should parse minimal X.509 DER cert");
                let fake_ocsp: &[u8] = &[0x30, 0x03, 0x0a, 0x01, 0x00];
                let blob = CryptDataBlob {
                    cb_data: fake_ocsp.len() as u32,
                    pb_data: fake_ocsp.as_ptr(),
                };
                let ok = unsafe {
                    CertSetCertificateContextProperty(
                        cert_ctx,
                        CERT_OCSP_RESPONSE_PROP_ID,
                        0,
                        (&blob as *const CryptDataBlob).cast(),
                    )
                };
                assert_ne!(ok, 0, "CertSetCertificateContextProperty(CERT_OCSP_RESPONSE_PROP_ID) failed");

                // Read back the property to confirm Windows stored our exact stapled OCSP bytes.
                let mut len: u32 = 0;
                let ok_size = unsafe {
                    CertGetCertificateContextProperty(cert_ctx, CERT_OCSP_RESPONSE_PROP_ID, ptr::null_mut(), &mut len)
                };
                assert_ne!(ok_size, 0);
                let mut out = vec![0u8; len as usize];
                let ok_get = unsafe {
                    CertGetCertificateContextProperty(cert_ctx, CERT_OCSP_RESPONSE_PROP_ID, out.as_mut_ptr().cast(), &mut len)
                };
                assert_ne!(ok_get, 0);
                assert_eq!(&out[..len as usize], fake_ocsp);
                unsafe { CertFreeCertificateContext(cert_ctx) };

                // Also verify full verifier rejects this untrusted cert cleanly even with stapled bytes.
                let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let fallback = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().unwrap();
                let v = WindowsCertVerifier::new(provider, fallback);
                let host = ServerName::try_from("test.invalid".to_string()).unwrap();
                let cert = CertificateDer::from(TEST_CERT_DER.to_vec());
                assert!(v.verify_server_cert(&cert, &[], &host, fake_ocsp, UnixTime::now()).is_err());
            }
        }
    }
}
