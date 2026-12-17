//! Full-duplex multiplexed IPC channel supporting concurrent synchronous RPCs
//! and asynchronous push messages over a single OS [`Transport`].

use crate::codec::CodecError;
#[cfg(windows)]
use crate::transport::TransportWriter;
use crate::transport::{FrameKind, RawFrame, Transport};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

#[cfg(unix)]
use std::os::fd::{OwnedFd, RawFd};

#[derive(Debug)]
pub enum IpcError {
    Disconnected,
    Io(io::Error),
    Codec(CodecError),
    Protocol(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpcError::Disconnected => f.write_str("IPC peer disconnected"),
            IpcError::Io(e) => write!(f, "IPC I/O error: {e}"),
            IpcError::Codec(e) => write!(f, "IPC codec error: {e}"),
            IpcError::Protocol(m) => write!(f, "IPC protocol error: {m}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<io::Error> for IpcError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted => IpcError::Disconnected,
            _ => IpcError::Io(e),
        }
    }
}

impl From<CodecError> for IpcError {
    fn from(e: CodecError) -> Self {
        IpcError::Codec(e)
    }
}

/// A message delivered from the remote peer (either a one-way push or an RPC
/// request awaiting a [`IpcSender::reply`]).
pub enum Incoming {
    Push {
        tag: u16,
        payload: Vec<u8>,
        #[cfg(unix)]
        fd: Option<OwnedFd>,
    },
    RpcRequest {
        req_id: u64,
        tag: u16,
        payload: Vec<u8>,
    },
}

struct Shared {
    #[cfg(unix)]
    write_tx: Mutex<Transport>,
    #[cfg(windows)]
    write_tx: Mutex<TransportWriter>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Vec<u8>, IpcError>>>>,
    next_req_id: AtomicU64,
    closed: AtomicBool,
}

impl Shared {
    fn fail_all_pending(&self) {
        self.closed.store(true, Ordering::Release);
        let waiters: Vec<_> = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in waiters {
            let _ = tx.send(Err(IpcError::Disconnected));
        }
    }
}

/// Cloneable, thread-safe sending & RPC handle for an [`IpcChannel`].
#[derive(Clone)]
pub struct IpcSender {
    shared: Arc<Shared>,
}

impl IpcSender {
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    pub fn push(&self, tag: u16, payload: &[u8]) -> Result<(), IpcError> {
        let tx = self.shared.write_tx.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        {
            tx.write_frame(FrameKind::Push, tag, 0, payload, None)?;
        }
        #[cfg(windows)]
        {
            tx.write_frame(FrameKind::Push, tag, 0, payload)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn push_with_fd(&self, tag: u16, payload: &[u8], fd: RawFd) -> Result<(), IpcError> {
        let tx = self.shared.write_tx.lock().unwrap_or_else(|e| e.into_inner());
        tx.write_frame(FrameKind::Push, tag, 0, payload, Some(fd))?;
        Ok(())
    }

    /// Send an RPC request and block until the remote peer replies or disconnects.
    pub fn call(&self, tag: u16, payload: &[u8]) -> Result<Vec<u8>, IpcError> {
        if self.is_closed() {
            return Err(IpcError::Disconnected);
        }
        let req_id = self.shared.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = mpsc::channel();
        {
            let mut map = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_closed() {
                return Err(IpcError::Disconnected);
            }
            map.insert(req_id, resp_tx);
        }
        let send_res = {
            let tx = self.shared.write_tx.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(unix)]
            {
                tx.write_frame(FrameKind::RpcRequest, tag, req_id, payload, None)
            }
            #[cfg(windows)]
            {
                tx.write_frame(FrameKind::RpcRequest, tag, req_id, payload)
            }
        };
        if let Err(e) = send_res {
            let mut map = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&req_id);
            return Err(e.into());
        }
        resp_rx.recv().map_err(|_| IpcError::Disconnected)?
    }

    /// Reply to a received [`Incoming::RpcRequest`].
    pub fn reply(&self, req_id: u64, tag: u16, payload: &[u8]) -> Result<(), IpcError> {
        let tx = self.shared.write_tx.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        {
            tx.write_frame(FrameKind::RpcResponse, tag, req_id, payload, None)?;
        }
        #[cfg(windows)]
        {
            tx.write_frame(FrameKind::RpcResponse, tag, req_id, payload)?;
        }
        Ok(())
    }

    /// Force-close the underlying transport to unblock any reader thread.
    pub fn shutdown(&self) {
        self.shared.fail_all_pending();
        if let Ok(mut tx) = self.shared.write_tx.lock() {
            tx.shutdown();
        }
    }
}

/// Start a multiplexed IPC channel on `transport`, spawning a dedicated reader
/// thread that demultiplexes `RpcResponse` frames from `Push`/`RpcRequest`.
pub fn start_channel(transport: Transport, thread_name: &str) -> io::Result<(IpcSender, mpsc::Receiver<Incoming>)> {
    #[cfg(unix)]
    let (reader, writer) = (transport.try_clone()?, transport);
    #[cfg(windows)]
    let (reader, writer) = transport.split();
    let shared = Arc::new(Shared {
        write_tx: Mutex::new(writer),
        pending: Mutex::new(HashMap::new()),
        next_req_id: AtomicU64::new(1),
        closed: AtomicBool::new(false),
    });
    let (in_tx, in_rx) = mpsc::channel();
    let shared_reader = Arc::clone(&shared);
    std::thread::Builder::new().name(thread_name.to_string()).spawn(move || {
        loop {
            match reader.read_frame() {
                Ok(RawFrame { kind: FrameKind::RpcResponse, req_id, payload, .. }) => {
                    let waiter = {
                        let mut map = shared_reader.pending.lock().unwrap_or_else(|e| e.into_inner());
                        map.remove(&req_id)
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(Ok(payload));
                    }
                }
                Ok(RawFrame { kind: FrameKind::RpcRequest, req_id, tag, payload, .. }) => {
                    if in_tx.send(Incoming::RpcRequest { req_id, tag, payload }).is_err() {
                        break;
                    }
                }
                Ok(RawFrame {
                    kind: FrameKind::Push,
                    tag,
                    payload,
                    #[cfg(unix)]
                    fd,
                    ..
                }) => {
                    let msg = Incoming::Push {
                        tag,
                        payload,
                        #[cfg(unix)]
                        fd,
                    };
                    if in_tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        shared_reader.fail_all_pending();
    })?;
    Ok((IpcSender { shared }, in_rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_rpcs_and_pushes_do_not_deadlock() {
        let (t_a, t_b) = Transport::pair().unwrap();
        let (tx_a, _rx_a) = start_channel(t_a, "ipc-test-a").unwrap();
        let (tx_b, rx_b) = start_channel(t_b, "ipc-test-b").unwrap();

        let server = std::thread::spawn(move || {
            let mut pushes = Vec::new();
            while let Ok(msg) = rx_b.recv() {
                match msg {
                    Incoming::RpcRequest { req_id, tag, payload } => {
                        let mut reply = payload;
                        reply.reverse();
                        tx_b.reply(req_id, tag, &reply).unwrap();
                    }
                    Incoming::Push { tag, payload, .. } => {
                        pushes.push((tag, payload));
                        if tag == 99 {
                            break;
                        }
                    }
                }
            }
            pushes
        });

        let mut handles = Vec::new();
        for i in 0u8..16 {
            let tx = tx_a.clone();
            handles.push(std::thread::spawn(move || {
                let req = vec![i, i.wrapping_add(1), i.wrapping_add(2)];
                let resp = tx.call(10, &req).unwrap();
                let mut expected = req;
                expected.reverse();
                assert_eq!(resp, expected);
            }));
        }
        tx_a.push(1, b"hello").unwrap();
        for h in handles {
            h.join().unwrap();
        }
        tx_a.push(99, b"done").unwrap();
        let pushes = server.join().unwrap();
        assert_eq!(pushes.len(), 2);
    }

    #[test]
    fn pending_rpc_unblocks_when_peer_disconnects() {
        let (t_a, t_b) = Transport::pair().unwrap();
        let (tx_a, _rx_a) = start_channel(t_a, "ipc-disc-a").unwrap();
        let (tx_b, rx_b) = start_channel(t_b, "ipc-disc-b").unwrap();

        let killer = std::thread::spawn(move || {
            let _ = rx_b.recv();
            // Drop channel without replying to simulate a crashed peer.
            tx_b.shutdown();
            drop(rx_b);
        });

        let res = tx_a.call(1, b"ping");
        assert!(matches!(res, Err(IpcError::Disconnected)));
        killer.join().unwrap();
    }
}
