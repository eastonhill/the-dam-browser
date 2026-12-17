//! Back/Forward Cache (bfcache): keeps recently navigated pages in a bounded
//! LRU cache so Back/Forward restores the full DOM and scroll position in 0 ms
//! without re-fetching or re-parsing.

use slop_url::Url;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Default maximum cached pages per tab.
pub const MAX_ENTRIES: usize = 4;
/// Default maximum approximate decoded bytes retained in one tab's bfcache (48 MiB).
pub const MAX_BYTES: usize = 48 * 1024 * 1024;
/// Cached pages expire after this duration so stale pages refresh naturally.
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);

pub struct BfEntry<P> {
    pub url: Url,
    pub page: P,
    pub scroll_y: f32,
    pub saved_at: Instant,
    bytes: usize,
}

pub struct BfCache<P> {
    entries: VecDeque<BfEntry<P>>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    ttl: Duration,
}

impl<P> Default for BfCache<P> {
    fn default() -> Self {
        Self::with_budget(MAX_ENTRIES, MAX_BYTES, DEFAULT_TTL)
    }
}

impl<P> BfCache<P> {
    #[cfg(test)]
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self::with_budget(max_entries, MAX_BYTES, ttl)
    }

    pub fn with_budget(max_entries: usize, max_bytes: usize, ttl: Duration) -> Self {
        Self { entries: VecDeque::new(), max_entries, max_bytes, total_bytes: 0, ttl }
    }

    pub fn is_eligible(url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https" | "file")
    }

    fn prune(&mut self) {
        let ttl = self.ttl;
        self.entries.retain(|e| {
            let keep = e.saved_at.elapsed() < ttl;
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(e.bytes);
            }
            keep
        });
    }

    /// Store a page snapshot for `url`, evicting the oldest entry if full.
    #[cfg(test)]
    pub fn store(&mut self, url: Url, page: P, scroll_y: f32) {
        self.store_sized(url, page, scroll_y, 0);
    }

    /// Store a page snapshot with its approximate byte size, enforcing both
    /// `max_entries` and `max_bytes`.
    pub fn store_sized(&mut self, url: Url, page: P, scroll_y: f32, bytes: usize) {
        if !Self::is_eligible(&url) || self.max_entries == 0 || bytes > self.max_bytes {
            return;
        }
        self.prune();
        self.entries.retain(|e| {
            if e.url == url {
                self.total_bytes = self.total_bytes.saturating_sub(e.bytes);
                false
            } else {
                true
            }
        });
        while self.entries.len() >= self.max_entries || (self.total_bytes + bytes > self.max_bytes && !self.entries.is_empty()) {
            if let Some(old) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
        }
        self.total_bytes += bytes;
        self.entries.push_back(BfEntry { url, page, scroll_y, saved_at: Instant::now(), bytes });
    }

    /// Take the cached snapshot for `url` if present and still fresh.
    pub fn take(&mut self, url: &Url) -> Option<BfEntry<P>> {
        self.prune();
        let pos = self.entries.iter().rposition(|e| &e.url == url)?;
        let entry = self.entries.remove(pos)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
        Some(entry)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn stores_takes_and_evicts_lru() {
        let mut cache = BfCache::new(2, Duration::from_secs(60));
        cache.store(u("https://a.example/"), "page-a", 120.0);
        cache.store(u("https://b.example/"), "page-b", 240.0);
        cache.store(u("https://c.example/"), "page-c", 360.0);
        assert_eq!(cache.len(), 2);
        assert!(cache.take(&u("https://a.example/")).is_none(), "oldest should be evicted");
        let b = cache.take(&u("https://b.example/")).expect("b should be cached");
        assert_eq!(b.page, "page-b");
        assert_eq!(b.scroll_y, 240.0);
        assert!(cache.take(&u("https://b.example/")).is_none(), "take removes entry");
    }

    #[test]
    fn ignores_about_pages_and_expires_stale_entries() {
        let mut cache = BfCache::new(4, Duration::from_millis(1));
        cache.store(u("about:settings"), "settings", 0.0);
        assert_eq!(cache.len(), 0, "about: pages must not be cached");

        cache.store(u("https://x.example/"), "x", 10.0);
        std::thread::sleep(Duration::from_millis(5));
        assert!(cache.take(&u("https://x.example/")).is_none(), "expired entry should not be returned");
    }
}
