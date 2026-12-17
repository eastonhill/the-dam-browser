//! `WebSocket` for scripts: each socket is a thread that owns the
//! connection (`slop_net::WebSocket`), sends what the page hands it and
//! passes on what arrives. The page's script host looks for what has
//! arrived when it runs its timers (`ScriptHost::deliver_sockets`).

use slop_net::{Client, WebSocketMessage};
use slop_url::Url;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

/// Most sockets a page may have open.
pub const MAX_SOCKETS: usize = 32;

/// To a socket's thread from its page.
pub enum ToSocket {
    Text(String),
    Binary(Vec<u8>),
    Close(Option<u16>, String),
}

/// From a socket's thread to its page.
pub enum FromSocket {
    /// The connection is open, with this subprotocol (or none).
    Open(String),
    Text(String),
    Binary(Vec<u8>),
    /// The connection is over: the close code and reason, and whether the
    /// closing handshake was completed.
    Closed { code: u16, reason: String, clean: bool },
}

/// The page's end of a socket. Dropping it closes the connection.
pub struct Handle {
    pub to: Sender<ToSocket>,
    pub from: Receiver<FromSocket>,
    /// Events on their way to the page.
    pub outbox: Arc<AtomicUsize>,
    /// Negotiated `Sec-WebSocket-Extensions` header from the handshake.
    pub extensions: Arc<Mutex<String>>,
    /// Payload bytes handed to the network socket since the page last drained them.
    pub sent_bytes: Arc<AtomicUsize>,
    /// Number of incoming data frames the page is ready to receive (`usize::MAX` for classic WebSocket).
    pub read_budget: Arc<AtomicUsize>,
}

/// Connect to `url` for a document of `origin`, on a thread of the socket's own.
pub fn spawn(client: Arc<Client>, url: Url, protocols: Vec<String>, origin: String) -> Option<Handle> {
    spawn_with_backpressure(client, url, protocols, origin, false)
}

/// Connect to `url` with optional receive backpressure (`WebSocketStream`).
pub fn spawn_with_backpressure(client: Arc<Client>, url: Url, protocols: Vec<String>, origin: String, backpressure: bool) -> Option<Handle> {
    let (to, inbox) = mpsc::channel();
    let (out, from) = mpsc::channel();
    let outbox = Arc::new(AtomicUsize::new(0));
    let extensions = Arc::new(Mutex::new(String::new()));
    let sent_bytes = Arc::new(AtomicUsize::new(0));
    let read_budget = Arc::new(AtomicUsize::new(if backpressure { 0 } else { usize::MAX }));
    let pending = outbox.clone();
    let extensions_tx = extensions.clone();
    let sent_bytes_tx = sent_bytes.clone();
    let read_budget_tx = read_budget.clone();
    std::thread::Builder::new()
        .name("websocket".into())
        .spawn(move || {
            let tell = |event: FromSocket| {
                pending.fetch_add(1, Ordering::SeqCst);
                if out.send(event).is_err() {
                    pending.fetch_sub(1, Ordering::SeqCst);
                } else {
                    crate::multiprocess::notify_script_wake();
                }
            };
            let mut socket = match client.websocket(&url, &protocols, &origin) {
                Ok(socket) => socket,
                // 1006: closed without a closing handshake (RFC 6455 7.4.1).
                Err(_) => return tell(FromSocket::Closed { code: 1006, reason: String::new(), clean: false }),
            };
            // If the page already called close() or dropped the handle while CONNECTING,
            // fail the connection without firing `open` (WHATWG WebSockets).
            let mut closed_while_connecting = false;
            loop {
                match inbox.try_recv() {
                    Ok(ToSocket::Close(_, _)) | Err(TryRecvError::Disconnected) => {
                        closed_while_connecting = true;
                    }
                    Ok(ToSocket::Text(_)) | Ok(ToSocket::Binary(_)) => {}
                    Err(TryRecvError::Empty) => break,
                }
            }
            if closed_while_connecting {
                return tell(FromSocket::Closed { code: 1006, reason: String::new(), clean: false });
            }
            if !socket.extensions.is_empty() {
                *extensions_tx.lock().unwrap_or_else(|e| e.into_inner()) = socket.extensions.clone();
            }
            tell(FromSocket::Open(socket.protocol.clone()));
            let mut closing = false;
            loop {
                // What the page wants sent; its handle gone means the page is.
                loop {
                    let (sent, byte_len) = match inbox.try_recv() {
                        Ok(ToSocket::Text(text)) => {
                            if closing {
                                continue;
                            }
                            let len = text.len();
                            (socket.send_text(&text), len)
                        }
                        Ok(ToSocket::Binary(bytes)) => {
                            if closing {
                                continue;
                            }
                            let len = bytes.len();
                            (socket.send_binary(&bytes), len)
                        }
                        Ok(ToSocket::Close(code, reason)) => {
                            closing = true;
                            (socket.close(code, &reason), 0)
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            let _ = socket.close(Some(1001), "");
                            return;
                        }
                    };
                    if sent.is_err() {
                        // Peer may have already sent a Close frame before closing the socket.
                        if let Ok(Some(WebSocketMessage::Close(code, reason))) = socket.poll() {
                            return tell(FromSocket::Closed { code: code.unwrap_or(1005), reason, clean: false });
                        }
                        return tell(FromSocket::Closed { code: 1006, reason: String::new(), clean: false });
                    }
                    if byte_len > 0 {
                        sent_bytes_tx.fetch_add(byte_len, Ordering::SeqCst);
                        crate::multiprocess::notify_script_wake();
                    }
                }
                // Apply receive backpressure for WebSocketStream when no reads are demanded.
                if backpressure && !closing && read_budget_tx.load(Ordering::SeqCst) == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                // What has arrived (this waits a moment when nothing has).
                match socket.poll() {
                    Ok(Some(WebSocketMessage::Text(text))) => {
                        if backpressure {
                            let _ = read_budget_tx.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
                        }
                        tell(FromSocket::Text(text));
                    }
                    Ok(Some(WebSocketMessage::Binary(bytes))) => {
                        if backpressure {
                            let _ = read_budget_tx.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
                        }
                        tell(FromSocket::Binary(bytes));
                    }
                    Ok(Some(WebSocketMessage::Close(code, reason))) => {
                        return tell(FromSocket::Closed { code: code.unwrap_or(1005), reason, clean: true });
                    }
                    Ok(None) => {}
                    // Without a received Close frame, the closing handshake did not complete cleanly (RFC 6455 §7.1.4).
                    Err(_) => return tell(FromSocket::Closed { code: 1006, reason: String::new(), clean: false }),
                }
            }
        })
        .ok()?;
    Some(Handle { to, from, outbox, extensions, sent_bytes, read_budget })
}
