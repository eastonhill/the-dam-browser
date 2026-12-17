//! Low-level framed OS transport for IPC.
//!
//! - **Unix/Linux**: `AF_UNIX` `SOCK_STREAM` socketpair with `MSG_NOSIGNAL`
//!   (so a crashed peer never triggers `SIGPIPE`) and `SCM_RIGHTS` ancillary
//!   data for passing shared-memory (`memfd`) and future font file descriptors.
//! - **Windows**: Named pipe (`\\.\pipe\slopbrowse-ipc-*`).

use crate::codec::MAX_FRAME_BYTES;
use std::io;

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Size of the fixed binary frame header in bytes:
/// `[payload_len: u32][kind_flags: u8][tag: u16][req_id: u64]`.
pub const HEADER_LEN: usize = 15;

/// Bit set in `kind_flags` when an OS file descriptor is attached via `SCM_RIGHTS`.
pub const FLAG_HAS_FD: u8 = 0x80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Push = 1,
    RpcRequest = 2,
    RpcResponse = 3,
}

impl FrameKind {
    pub fn from_byte(b: u8) -> io::Result<Self> {
        match b & 0x7f {
            1 => Ok(FrameKind::Push),
            2 => Ok(FrameKind::RpcRequest),
            3 => Ok(FrameKind::RpcResponse),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown IPC frame kind {other}"),
            )),
        }
    }
}

pub struct RawFrame {
    pub kind: FrameKind,
    pub tag: u16,
    pub req_id: u64,
    pub payload: Vec<u8>,
    #[cfg(unix)]
    pub fd: Option<OwnedFd>,
}

impl std::fmt::Debug for RawFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("RawFrame");
        s.field("kind", &self.kind)
            .field("tag", &self.tag)
            .field("req_id", &self.req_id)
            .field("payload_len", &self.payload.len());
        #[cfg(unix)]
        s.field("has_fd", &self.fd.is_some());
        s.finish()
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::{c_int, c_void};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    const SOL_SOCKET: c_int = 1;
    const SCM_RIGHTS: c_int = 1;
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;

    #[cfg(target_os = "linux")]
    const MSG_NOSIGNAL: c_int = 0x4000;
    #[cfg(not(target_os = "linux"))]
    const MSG_NOSIGNAL: c_int = 0;

    #[cfg(target_os = "linux")]
    const MSG_CMSG_CLOEXEC: c_int = 0x4000_0000;
    #[cfg(not(target_os = "linux"))]
    const MSG_CMSG_CLOEXEC: c_int = 0;

    #[repr(C)]
    struct IoVec {
        iov_base: *mut c_void,
        iov_len: usize,
    }

    #[repr(C)]
    struct MsgHdr {
        msg_name: *mut c_void,
        msg_namelen: u32,
        msg_iov: *mut IoVec,
        msg_iovlen: usize,
        msg_control: *mut c_void,
        msg_controllen: usize,
        msg_flags: c_int,
    }

    #[repr(C)]
    struct CMsgHdr {
        cmsg_len: usize,
        cmsg_level: c_int,
        cmsg_type: c_int,
    }

    unsafe extern "C" {
        fn send(sockfd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
        fn recv(sockfd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
        fn sendmsg(sockfd: c_int, msg: *const MsgHdr, flags: c_int) -> isize;
        fn recvmsg(sockfd: c_int, msg: *mut MsgHdr, flags: c_int) -> isize;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    const fn cmsg_align(len: usize) -> usize {
        let align = std::mem::size_of::<usize>();
        (len + align - 1) & !(align - 1)
    }

    const CMSG_HDR_LEN: usize = cmsg_align(std::mem::size_of::<CMsgHdr>());
    const CMSG_SPACE_FD: usize = CMSG_HDR_LEN + cmsg_align(std::mem::size_of::<c_int>());
    const CMSG_LEN_FD: usize = CMSG_HDR_LEN + std::mem::size_of::<c_int>();

    #[repr(C, align(8))]
    struct CMsgBuf([u8; 64]);

    pub struct Transport {
        stream: UnixStream,
    }

    impl Transport {
        pub fn pair() -> io::Result<(Self, Self)> {
            let (a, b) = UnixStream::pair()?;
            Ok((Self { stream: a }, Self { stream: b }))
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self { stream: self.stream.try_clone()? })
        }

        /// Adopt an inherited file descriptor inside a child process.
        ///
        /// # Safety
        /// `raw_fd` must be a valid, open `AF_UNIX` socket descriptor owned by
        /// this process that is not managed by any other `OwnedFd`.
        pub unsafe fn from_inherited_fd(raw_fd: RawFd) -> io::Result<Self> {
            if unsafe { fcntl(raw_fd, F_SETFD, FD_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let stream = unsafe { UnixStream::from_raw_fd(raw_fd) };
            Ok(Self { stream })
        }

        /// Spawn `cmd` with a newly created `AF_UNIX` socketpair, passing the
        /// child's fd number as `<fd_flag> <fd>`.
        pub fn spawn_child(cmd: &mut Command, fd_flag: &str) -> io::Result<(Child, Self)> {
            let (parent, child) = UnixStream::pair()?;
            let child_fd = child.as_raw_fd();
            cmd.arg(fd_flag).arg(child_fd.to_string());
            // SAFETY: `fcntl(child_fd, F_SETFD, 0)` is async-signal-safe and
            // only clears FD_CLOEXEC on the child's socket fd before exec.
            unsafe {
                cmd.pre_exec(move || {
                    if fcntl(child_fd, F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let proc = cmd.spawn()?;
            // Close the child's end in the parent so peer exit yields EOF immediately.
            drop(child);
            Ok((proc, Self { stream: parent }))
        }

        pub fn write_frame(&self, kind: FrameKind, tag: u16, req_id: u64, payload: &[u8], fd: Option<RawFd>) -> io::Result<()> {
            if payload.len() > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("IPC payload {} exceeds max {}", payload.len(), MAX_FRAME_BYTES),
                ));
            }
            let mut hdr = [0u8; HEADER_LEN];
            hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            hdr[4] = (kind as u8) | if fd.is_some() { FLAG_HAS_FD } else { 0 };
            hdr[5..7].copy_from_slice(&tag.to_le_bytes());
            hdr[7..15].copy_from_slice(&req_id.to_le_bytes());

            let sock = self.stream.as_raw_fd();
            if let Some(attach_fd) = fd {
                let n = send_with_fd(sock, &hdr, attach_fd)?;
                if n < hdr.len() {
                    send_all(sock, &hdr[n..])?;
                }
            } else {
                send_all(sock, &hdr)?;
            }
            if !payload.is_empty() {
                send_all(sock, payload)?;
            }
            Ok(())
        }

        pub fn read_frame(&self) -> io::Result<RawFrame> {
            let sock = self.stream.as_raw_fd();
            let mut hdr = [0u8; HEADER_LEN];
            let (got, mut attached_fd) = recv_with_fd(sock, &mut hdr)?;
            if got == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC peer disconnected"));
            }
            if got < HEADER_LEN {
                recv_exact(sock, &mut hdr[got..])?;
            }
            let payload_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
            let kind_flags = hdr[4];
            let kind = FrameKind::from_byte(kind_flags)?;
            let expect_fd = (kind_flags & FLAG_HAS_FD) != 0;
            let tag = u16::from_le_bytes(hdr[5..7].try_into().unwrap());
            let req_id = u64::from_le_bytes(hdr[7..15].try_into().unwrap());

            if payload_len > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC frame length {payload_len} exceeds limit {MAX_FRAME_BYTES}"),
                ));
            }
            if !expect_fd {
                attached_fd = None;
            }
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                recv_exact(sock, &mut payload)?;
            }
            Ok(RawFrame { kind, tag, req_id, payload, fd: attached_fd })
        }

        pub fn shutdown(&self) {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send_all(sock: RawFd, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = unsafe { send(sock, buf.as_ptr().cast(), buf.len(), MSG_NOSIGNAL) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "IPC short write"));
            }
            buf = &buf[n as usize..];
        }
        Ok(())
    }

    fn recv_exact(sock: RawFd, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = unsafe { recv(sock, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC peer disconnected"));
            }
            let rest = std::mem::take(&mut buf);
            buf = &mut rest[n as usize..];
        }
        Ok(())
    }

    fn send_with_fd(sock: RawFd, data: &[u8], attach_fd: RawFd) -> io::Result<usize> {
        let mut iov = IoVec { iov_base: data.as_ptr() as *mut c_void, iov_len: data.len() };
        let mut cbuf = CMsgBuf([0u8; 64]);
        let hdr = CMsgHdr { cmsg_len: CMSG_LEN_FD, cmsg_level: SOL_SOCKET, cmsg_type: SCM_RIGHTS };
        unsafe {
            std::ptr::write(cbuf.0.as_mut_ptr().cast::<CMsgHdr>(), hdr);
            std::ptr::write_unaligned(cbuf.0.as_mut_ptr().add(CMSG_HDR_LEN).cast::<c_int>(), attach_fd);
        }
        let msg = MsgHdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: cbuf.0.as_mut_ptr().cast(),
            msg_controllen: CMSG_SPACE_FD,
            msg_flags: 0,
        };
        loop {
            let n = unsafe { sendmsg(sock, &msg, MSG_NOSIGNAL) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }

    fn recv_with_fd(sock: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
        let mut iov = IoVec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        let mut cbuf = CMsgBuf([0u8; 64]);
        let mut msg = MsgHdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: cbuf.0.as_mut_ptr().cast(),
            msg_controllen: cbuf.0.len(),
            msg_flags: 0,
        };
        let n = loop {
            let r = unsafe { recvmsg(sock, &mut msg, MSG_CMSG_CLOEXEC) };
            if r < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break r as usize;
        };
        let mut received_fd: Option<OwnedFd> = None;
        let clen = msg.msg_controllen.min(cbuf.0.len());
        let mut off = 0usize;
        while off + std::mem::size_of::<CMsgHdr>() <= clen {
            let chdr = unsafe { std::ptr::read_unaligned(cbuf.0.as_ptr().add(off).cast::<CMsgHdr>()) };
            if chdr.cmsg_len < CMSG_HDR_LEN || off + chdr.cmsg_len > clen {
                break;
            }
            if chdr.cmsg_level == SOL_SOCKET && chdr.cmsg_type == SCM_RIGHTS {
                let data_bytes = chdr.cmsg_len - CMSG_HDR_LEN;
                let count = data_bytes / std::mem::size_of::<c_int>();
                for i in 0..count {
                    let fd_val = unsafe {
                        std::ptr::read_unaligned(
                            cbuf.0.as_ptr().add(off + CMSG_HDR_LEN + i * std::mem::size_of::<c_int>()).cast::<c_int>(),
                        )
                    };
                    if fd_val >= 0 {
                        if received_fd.is_none() {
                            #[cfg(not(target_os = "linux"))]
                            unsafe {
                                let _ = fcntl(fd_val, F_SETFD, FD_CLOEXEC);
                            }
                            received_fd = Some(unsafe { OwnedFd::from_raw_fd(fd_val) });
                        } else {
                            // Close any unexpected extra descriptors to prevent leaks.
                            unsafe {
                                close(fd_val);
                            }
                        }
                    }
                }
            }
            let step = cmsg_align(chdr.cmsg_len);
            if step == 0 {
                break;
            }
            off += step;
        }
        Ok((n, received_fd))
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicU64, Ordering};

    const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
    const PIPE_ACCESS_OUTBOUND: u32 = 0x0000_0002;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: *mut std::ffi::c_void = -1isize as *mut std::ffi::c_void;
    const ERROR_PIPE_CONNECTED: i32 = 535;

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buf: u32,
            in_buf: u32,
            default_timeout: u32,
            sec_attrs: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn ConnectNamedPipe(handle: *mut std::ffi::c_void, overlapped: *mut std::ffi::c_void) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn CreatePipe(
            read: *mut *mut std::ffi::c_void,
            write: *mut *mut std::ffi::c_void,
            attrs: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    /// One pipe per direction. Synchronous I/O on a single pipe handle is
    /// serialized by Windows, so a reader thread blocked in `ReadFile` would
    /// stall every `WriteFile` on the same pipe and deadlock both processes.
    pub struct Transport {
        rx: File,
        tx: File,
    }

    /// The pipe the child writes and the parent reads.
    fn up_name(base: &str) -> String {
        format!("{base}-up")
    }

    /// The pipe the parent writes and the child reads.
    fn down_name(base: &str) -> String {
        format!("{base}-down")
    }

    fn create_pipe(name: &str, access: u32) -> io::Result<*mut std::ffi::c_void> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateNamedPipeW(wide.as_ptr(), access, PIPE_TYPE_BYTE | PIPE_WAIT, 1, 65536, 65536, 0, std::ptr::null_mut())
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(handle)
    }

    /// An anonymous pipe, `(read, write)`, neither end inheritable.
    fn anonymous_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read = std::ptr::null_mut();
        let mut write = std::ptr::null_mut();
        if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null_mut(), 65536) } == 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { Ok((OwnedHandle::from_raw_handle(read.cast()), OwnedHandle::from_raw_handle(write.cast()))) }
    }

    /// Wait for the child to open `handle`; on failure the handle is closed.
    fn accept(handle: *mut std::ffi::c_void) -> io::Result<File> {
        let ok = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED) {
                unsafe { CloseHandle(handle) };
                return Err(err);
            }
        }
        Ok(unsafe { File::from_raw_handle(handle.cast()) })
    }

    /// Read half of a Windows [`Transport`], owning only the inbound pipe so
    /// closing the write half on the sender side immediately signals EOF.
    pub struct TransportReader(File);

    /// Write half of a Windows [`Transport`], owning the sole outbound pipe handle.
    pub struct TransportWriter(Option<File>);

    impl TransportReader {
        pub fn read_frame(&self) -> io::Result<RawFrame> {
            read_frame_from(&self.0)
        }
    }

    impl TransportWriter {
        pub fn write_frame(&self, kind: FrameKind, tag: u16, req_id: u64, payload: &[u8]) -> io::Result<()> {
            let Some(f) = &self.0 else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "IPC transport shut down"));
            };
            write_frame_to(f, kind, tag, req_id, payload)
        }

        pub fn shutdown(&mut self) {
            self.0 = None;
        }
    }

    fn write_frame_to(mut f: &File, kind: FrameKind, tag: u16, req_id: u64, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "IPC payload too large"));
        }
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[4] = kind as u8;
        hdr[5..7].copy_from_slice(&tag.to_le_bytes());
        hdr[7..15].copy_from_slice(&req_id.to_le_bytes());
        f.write_all(&hdr)?;
        if !payload.is_empty() {
            f.write_all(payload)?;
        }
        Ok(())
    }

    fn read_frame_from(mut f: &File) -> io::Result<RawFrame> {
        let mut hdr = [0u8; HEADER_LEN];
        f.read_exact(&mut hdr)?;
        let payload_len = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let kind = FrameKind::from_byte(hdr[4])?;
        let tag = u16::from_le_bytes(hdr[5..7].try_into().unwrap());
        let req_id = u64::from_le_bytes(hdr[7..15].try_into().unwrap());
        if payload_len > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC frame too large"));
        }
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            f.read_exact(&mut payload)?;
        }
        Ok(RawFrame { kind, tag, req_id, payload })
    }

    impl Transport {
        pub fn split(self) -> (TransportReader, TransportWriter) {
            (TransportReader(self.rx), TransportWriter(Some(self.tx)))
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self { rx: self.rx.try_clone()?, tx: self.tx.try_clone()? })
        }

        /// Create a connected in-process pair of transports backed by two
        /// anonymous pipes (used by broker and IPC unit tests on Windows).
        pub fn pair() -> io::Result<(Self, Self)> {
            let (up_read, up_write) = anonymous_pipe()?;
            let (down_read, down_write) = anonymous_pipe()?;
            Ok((
                Self { rx: File::from(up_read), tx: File::from(down_write) },
                Self { rx: File::from(down_read), tx: File::from(up_write) },
            ))
        }

        /// Parent side of two anonymous pipes for a child that is started
        /// with an explicit handle list (a sandboxed child cannot open a
        /// named pipe itself). Returns the parent's transport and the
        /// child's two ends, `[child writes, child reads]`, which are not
        /// inheritable: the spawner passes them on, then they are closed.
        pub fn anonymous_for_child() -> io::Result<(Self, [OwnedHandle; 2])> {
            let (up_read, up_write) = anonymous_pipe()?;
            let (down_read, down_write) = anonymous_pipe()?;
            let parent = Self { rx: File::from(up_read), tx: File::from(down_write) };
            Ok((parent, [up_write, down_read]))
        }

        /// Child side of [`Self::anonymous_for_child`]: the handle values
        /// given on the command line.
        ///
        /// # Safety
        /// `tx` and `rx` must be pipe handles this process inherited and owns.
        pub unsafe fn from_inherited_handles(tx: usize, rx: usize) -> Self {
            unsafe { Self { rx: File::from_raw_handle(rx as RawHandle), tx: File::from_raw_handle(tx as RawHandle) } }
        }

        /// Child side: open the two pipes in the order the parent accepts them.
        pub fn connect_named_pipe(name: &str) -> io::Result<Self> {
            let tx = OpenOptions::new().write(true).open(up_name(name))?;
            let rx = OpenOptions::new().read(true).open(down_name(name))?;
            Ok(Self { rx, tx })
        }

        pub fn spawn_child(cmd: &mut Command, pipe_flag: &str) -> io::Result<(Child, Self)> {
            let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!(r"\\.\pipe\slopbrowse-ipc-{}-{seq}", std::process::id());
            let up = create_pipe(&up_name(&name), PIPE_ACCESS_INBOUND)?;
            let down = match create_pipe(&down_name(&name), PIPE_ACCESS_OUTBOUND) {
                Ok(h) => h,
                Err(e) => {
                    unsafe { CloseHandle(up) };
                    return Err(e);
                }
            };
            cmd.arg(pipe_flag).arg(&name);
            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    unsafe {
                        CloseHandle(up);
                        CloseHandle(down);
                    }
                    return Err(e);
                }
            };
            let rx = match accept(up) {
                Ok(f) => f,
                Err(e) => {
                    unsafe { CloseHandle(down) };
                    return Err(e);
                }
            };
            let tx = accept(down)?;
            Ok((child, Self { rx, tx }))
        }

        pub fn write_frame(&self, kind: FrameKind, tag: u16, req_id: u64, payload: &[u8]) -> io::Result<()> {
            write_frame_to(&self.tx, kind, tag, req_id, payload)
        }

        pub fn read_frame(&self) -> io::Result<RawFrame> {
            read_frame_from(&self.rx)
        }

        pub fn shutdown(&self) {}
    }
}

pub use imp::Transport;
#[cfg(windows)]
pub use imp::{TransportReader, TransportWriter};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::shm::ShmRegion;

    #[test]
    fn mixed_frames_and_scm_rights_shm_transfer() {
        let (a, b) = Transport::pair().unwrap();

        let mut shm = ShmRegion::create(8192).unwrap();
        shm.as_mut_slice()[..8].copy_from_slice(b"SLOPSHM!");

        a.write_frame(FrameKind::Push, 1, 0, b"before", None).unwrap();
        a.write_frame(FrameKind::Push, 2, 0, b"with-shm", Some(shm.raw_fd())).unwrap();
        a.write_frame(FrameKind::Push, 3, 0, b"after", None).unwrap();

        let f1 = b.read_frame().unwrap();
        assert_eq!(f1.tag, 1);
        assert_eq!(f1.payload, b"before");
        assert!(f1.fd.is_none());

        let f2 = b.read_frame().unwrap();
        assert_eq!(f2.tag, 2);
        assert_eq!(f2.payload, b"with-shm");
        let peer_fd = f2.fd.expect("expected attached memfd");
        let peer_shm = ShmRegion::from_fd(peer_fd, 8192).unwrap();
        assert_eq!(&peer_shm.as_slice()[..8], b"SLOPSHM!");

        // Mutations in `shm` are immediately visible in `peer_shm`.
        shm.as_mut_slice()[8..12].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(&peer_shm.as_slice()[8..12], &[1, 2, 3, 4]);

        let f3 = b.read_frame().unwrap();
        assert_eq!(f3.tag, 3);
        assert_eq!(f3.payload, b"after");
        assert!(f3.fd.is_none());
    }
}
