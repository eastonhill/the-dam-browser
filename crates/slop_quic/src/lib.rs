//! `slop_quic` — QUIC v1 (RFC 9000/9001/9002), QPACK (RFC 9204), and HTTP/3 (RFC 9114)
//! implemented from scratch in Rust on top of `rustls::quic`.

pub mod conn;
pub mod frame;
pub mod h3;
pub mod packet;
pub mod qpack;
pub mod recovery;
pub mod stream;
pub mod transport_params;
pub mod varint;

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum QuicError {
    Io(io::Error),
    Tls(String),
    Crypto(String),
    Protocol(String),
    H3(String),
    UnexpectedEof,
    Timeout,
}

impl fmt::Display for QuicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QuicError::Io(e) => write!(f, "QUIC I/O error: {e}"),
            QuicError::Tls(s) => write!(f, "QUIC TLS error: {s}"),
            QuicError::Crypto(s) => write!(f, "QUIC crypto error: {s}"),
            QuicError::Protocol(s) => write!(f, "QUIC protocol error: {s}"),
            QuicError::H3(s) => write!(f, "HTTP/3 error: {s}"),
            QuicError::UnexpectedEof => write!(f, "unexpected EOF in QUIC/H3 data"),
            QuicError::Timeout => write!(f, "QUIC/HTTP/3 timeout"),
        }
    }
}

impl std::error::Error for QuicError {}

pub use conn::{QuicConn, QuicState, WakeHandle, default_client_tls_config};
pub use h3::{H3BodyReader, H3Conn, H3Response, H3ResponseHead, H3Session, H3StreamCancel};
pub use transport_params::TransportParams;

#[cfg(test)]
mod tests;
