//! Socket options on a socket that a stream owns.
//!
//! The streams (`TcpStream`, a TLS stream) own their socket, but the client
//! changes its timeouts after handing it over. A `try_clone` of the socket
//! will not do for that on Windows: the clone is a second descriptor
//! (`WSADuplicateSocket`) with its own SO_RCVTIMEO, so a timeout set on it
//! never applies to reads of the original. (A clone starts with the
//! original's timeout as it was when the clone was made.) [`SocketRef`]
//! changes the options of the very socket that is read.

use std::io;
use std::mem::ManuallyDrop;
use std::net::TcpStream;
use std::time::Duration;

#[cfg(windows)]
type Raw = std::os::windows::io::RawSocket;
#[cfg(unix)]
type Raw = std::os::fd::RawFd;

/// The socket under a stream, without owning it.
///
/// Use it only while the stream that owns the socket is open: once that
/// stream is dropped, the number may name another socket. Keep the two
/// together (as `pool::Conn` does) or use it before the stream is handed on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SocketRef {
    raw: Raw,
}

impl SocketRef {
    pub fn of(tcp: &TcpStream) -> Self {
        #[cfg(windows)]
        let raw = std::os::windows::io::AsRawSocket::as_raw_socket(tcp);
        #[cfg(unix)]
        let raw = std::os::fd::AsRawFd::as_raw_fd(tcp);
        SocketRef { raw }
    }

    /// A `TcpStream` over the same socket that does not close it when it goes.
    fn view(&self) -> ManuallyDrop<TcpStream> {
        #[cfg(windows)]
        // SAFETY: the socket is open while its owner is (see the type's
        // documentation), and ManuallyDrop keeps this view from closing it.
        let view = unsafe { <TcpStream as std::os::windows::io::FromRawSocket>::from_raw_socket(self.raw) };
        #[cfg(unix)]
        // SAFETY: as above.
        let view = unsafe { <TcpStream as std::os::fd::FromRawFd>::from_raw_fd(self.raw) };
        ManuallyDrop::new(view)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.view().set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.view().set_write_timeout(timeout)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.view().set_nonblocking(nonblocking)
    }

    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.view().peek(buf)
    }

    pub fn try_clone(&self) -> io::Result<TcpStream> {
        self.view().try_clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::Instant;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (b, _) = listener.accept().unwrap();
        (a, b)
    }

    #[test]
    fn a_timeout_set_through_the_reference_applies_to_the_owner() {
        let (mut a, _b) = pair();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        SocketRef::of(&a).set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        assert_eq!(a.read_timeout().unwrap(), Some(Duration::from_millis(100)));
        let started = Instant::now();
        assert!(a.read(&mut [0u8; 1]).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        // The reference did not close the socket.
        assert!(a.peer_addr().is_ok());
    }
}
