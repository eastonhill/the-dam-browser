//! The keep-alive connection pool for HTTP/1.1: idle connections per
//! (scheme, host, port) and a cap on how many connections one host may have
//! at a time. (HTTP/2 connections are shared, not lent out; see `H2Origins`
//! in lib.rs. A request leases a slot here only while it opens one.)

use crate::tls::Stream;
use std::collections::HashMap;
use std::io::{self, BufReader};
use crate::socket::SocketRef;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// (scheme, host, port)
pub(crate) type Key = (String, String, u16);

/// One connection to a server, plain or encrypted.
pub(crate) struct Conn {
    pub reader: BufReader<Box<dyn Stream>>,
    /// The socket under `reader`, for timeouts and for checking whether the
    /// server hung up while the connection sat idle. (Not a `try_clone`: on
    /// Windows a timeout set on a clone does not apply to `reader`.)
    socket: SocketRef,
    idle_since: Instant,
}

impl Conn {
    /// `socket` is the socket under `stream`.
    pub fn new(stream: Box<dyn Stream>, socket: SocketRef) -> Self {
        Conn { reader: BufReader::new(stream), socket, idle_since: Instant::now() }
    }

    pub fn from_reader(reader: BufReader<Box<dyn Stream>>, socket: SocketRef) -> Self {
        Conn { reader, socket, idle_since: Instant::now() }
    }

    pub fn socket(&self) -> &SocketRef {
        &self.socket
    }

    pub fn into_parts(self) -> (BufReader<Box<dyn Stream>>, SocketRef) {
        (self.reader, self.socket)
    }

    pub fn set_timeout(&self, timeout: Duration) {
        let timeout = (!timeout.is_zero()).then_some(timeout);
        let _ = self.socket.set_read_timeout(timeout);
        let _ = self.socket.set_write_timeout(timeout);
    }

    pub fn clear_read_timeout(&self) {
        let _ = self.socket.set_read_timeout(None);
    }

    /// An idle connection should be silent. If the socket is readable, the
    /// server has closed it (EOF, a TLS close_notify) or sent something we
    /// never asked for; either way it must not be reused.
    fn is_alive(&self) -> bool {
        if !self.reader.buffer().is_empty() {
            return false;
        }
        let tcp = &self.socket;
        if tcp.set_nonblocking(true).is_err() {
            return false;
        }
        let peek = tcp.peek(&mut [0u8; 1]);
        let usable = match peek {
            Err(e) => e.kind() == io::ErrorKind::WouldBlock,
            Ok(_) => false,
        };
        tcp.set_nonblocking(false).is_ok() && usable
    }
}

#[derive(Default)]
struct Host {
    idle: Vec<Conn>,
    /// Connections currently lent out (or being opened).
    active: usize,
    /// Requests waiting for a slot, by priority (0 is the most urgent).
    waiting: [usize; 3],
}

#[derive(Default)]
pub(crate) struct Pool {
    hosts: Mutex<HashMap<Key, Host>>,
    freed: Condvar,
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Host>> {
        self.hosts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve a connection slot for `key`, waiting while the host already
    /// has `max_per_host` connections in use. The wait is bounded by
    /// `patience`; after that the cap is exceeded rather than failing.
    /// While requests of a more urgent `priority` (0 is the most urgent, 2
    /// the least) are waiting for the same host, they go first.
    ///
    /// The lease comes with an idle connection if a live one was available.
    pub fn acquire(&self, key: &Key, max_per_host: usize, idle_timeout: Duration, patience: Duration, priority: usize) -> Lease<'_> {
        let priority = priority.min(2);
        let deadline = Instant::now() + patience;
        let mut hosts = self.lock();
        loop {
            prune(&mut hosts, idle_timeout);
            let host = hosts.entry(key.clone()).or_default();
            let outranked = host.waiting[..priority].iter().any(|&n| n > 0);
            let now = Instant::now();
            let mut conn = None;
            if !outranked || now >= deadline {
                // Most recently used first: it is the least likely to have gone stale.
                while let Some(candidate) = host.idle.pop() {
                    if candidate.is_alive() {
                        conn = Some(candidate);
                        break;
                    }
                }
                if conn.is_some() || host.active < max_per_host.max(1) || now >= deadline {
                    host.active += 1;
                    drop(hosts);
                    // Someone of lower priority may be next in line now.
                    self.freed.notify_all();
                    return Lease { pool: self, key: key.clone(), conn };
                }
            }
            // Being counted in `waiting` also keeps the host's entry alive.
            host.waiting[priority] += 1;
            hosts = match self.freed.wait_timeout(hosts, deadline - now) {
                Ok((guard, _)) => guard,
                Err(e) => e.into_inner().0,
            };
            if let Some(host) = hosts.get_mut(key) {
                host.waiting[priority] = host.waiting[priority].saturating_sub(1);
            }
        }
    }

    /// Like [`acquire`](Self::acquire), but returns an `'static` [`OwnedLease`]
    /// that can be stored inside a [`StreamingResponse`] and returned to the
    /// pool when the response body finishes reading cleanly.
    pub fn acquire_owned(self: &Arc<Self>, key: &Key, max_per_host: usize, idle_timeout: Duration, patience: Duration, priority: usize) -> OwnedLease {
        let mut lease = self.acquire(key, max_per_host, idle_timeout, patience, priority);
        let conn = lease.take_idle();
        // Transfer the active slot ownership to `OwnedLease` without decrementing.
        std::mem::forget(lease);
        OwnedLease {
            pool: Arc::clone(self),
            key: key.clone(),
            conn,
            max_per_host,
        }
    }

    /// Close every idle connection.
    pub fn clear(&self) {
        let mut hosts = self.lock();
        for host in hosts.values_mut() {
            host.idle.clear();
        }
        hosts.retain(|_, host| host.active > 0 || host.waiting.iter().any(|&n| n > 0));
    }

    #[cfg(test)]
    pub fn idle_count(&self) -> usize {
        self.lock().values().map(|h| h.idle.len()).sum()
    }
}

/// Forget idle connections that have waited too long, and hosts with nothing left.
fn prune(hosts: &mut HashMap<Key, Host>, idle_timeout: Duration) {
    hosts.retain(|_, host| {
        host.idle.retain(|c| c.idle_since.elapsed() < idle_timeout);
        host.active > 0 || !host.idle.is_empty() || host.waiting.iter().any(|&n| n > 0)
    });
}

/// A reserved connection slot. Dropping it frees the slot; a connection that
/// is still good goes back to the pool through [`Lease::release`].
pub(crate) struct Lease<'a> {
    pool: &'a Pool,
    key: Key,
    conn: Option<Conn>,
}

impl Lease<'_> {
    /// The idle connection that came with the lease, if any.
    pub fn take_idle(&mut self) -> Option<Conn> {
        self.conn.take()
    }

    /// Hand a reusable connection back for the next request.
    pub fn release(self, mut conn: Conn, max_per_host: usize) {
        if !conn.reader.buffer().is_empty() {
            return; // unread bytes: out of sync, let it close
        }
        conn.idle_since = Instant::now();
        let mut hosts = self.pool.lock();
        if let Some(host) = hosts.get_mut(&self.key) {
            if host.idle.len() < max_per_host.max(1) {
                host.idle.push(conn);
            }
        }
        // Dropping `self` now frees the slot and wakes a waiter.
        drop(hosts);
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut hosts = self.pool.lock();
        if let Some(host) = hosts.get_mut(&self.key) {
            host.active = host.active.saturating_sub(1);
        }
        drop(hosts);
        self.pool.freed.notify_all();
    }
}

/// An owned version of [`Lease`] for streaming responses that outlive `&Client`.
pub(crate) struct OwnedLease {
    pool: Arc<Pool>,
    key: Key,
    conn: Option<Conn>,
    max_per_host: usize,
}

impl OwnedLease {
    pub fn take_idle(&mut self) -> Option<Conn> {
        self.conn.take()
    }

    pub fn release(self, mut conn: Conn) {
        if !conn.reader.buffer().is_empty() {
            return;
        }
        conn.idle_since = Instant::now();
        let mut hosts = self.pool.lock();
        if let Some(host) = hosts.get_mut(&self.key) {
            if host.idle.len() < self.max_per_host.max(1) {
                host.idle.push(conn);
            }
        }
        drop(hosts);
    }
}

impl Drop for OwnedLease {
    fn drop(&mut self) {
        let mut hosts = self.pool.lock();
        if let Some(host) = hosts.get_mut(&self.key) {
            host.active = host.active.saturating_sub(1);
        }
        drop(hosts);
        self.pool.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(pool: &Pool, key: &Key) -> [usize; 3] {
        pool.lock().get(key).map(|h| h.waiting).unwrap_or_default()
    }

    fn wait_for(cond: impl Fn() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(5), "condition never became true");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn urgent_requests_get_the_next_slot() {
        let pool = Pool::default();
        let key: Key = ("http".into(), "example.test".into(), 80);
        let (idle, patience) = (Duration::from_secs(30), Duration::from_secs(10));
        let order = Mutex::new(Vec::new());
        let first = pool.acquire(&key, 1, idle, patience, 1);
        std::thread::scope(|s| {
            let take = |priority: usize, name: &'static str| {
                let lease = pool.acquire(&key, 1, idle, patience, priority);
                order.lock().unwrap().push(name);
                std::thread::sleep(Duration::from_millis(20));
                drop(lease);
            };
            // The low-priority request starts waiting first...
            s.spawn(move || take(2, "low"));
            wait_for(|| waiting(&pool, &key)[2] == 1);
            s.spawn(move || take(1, "normal"));
            s.spawn(move || take(0, "high"));
            wait_for(|| waiting(&pool, &key) == [1, 1, 1]);
            // ...but the urgent ones are served before it.
            drop(first);
        });
        assert_eq!(*order.lock().unwrap(), ["high", "normal", "low"]);
        assert_eq!(waiting(&pool, &key), [0, 0, 0]);
    }
}
