//! Workspaces (Spaces) & Container Tabs: isolated browsing contexts
//! (`Standard`, `Privat`, `Jobb`, `Shopping`), each with its own `slop_net::Client`
//! and separate cookie jar file so logins and cookies never leak across contexts.

use crate::{adblock, bugreport, profile};
use slop_net::Client;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ContainerId {
    #[default]
    Default,
    Personal,
    Work,
    Shopping,
}

impl ContainerId {
    #[allow(dead_code)]
    pub const ALL: [ContainerId; 4] = [
        ContainerId::Default,
        ContainerId::Personal,
        ContainerId::Work,
        ContainerId::Shopping,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ContainerId::Default => "Standard",
            ContainerId::Personal => "Privat",
            ContainerId::Work => "Jobb",
            ContainerId::Shopping => "Shopping",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            ContainerId::Default => "",
            ContainerId::Personal => "[Privat] ",
            ContainerId::Work => "[Jobb] ",
            ContainerId::Shopping => "[Shop] ",
        }
    }

    #[allow(dead_code)]
    pub fn color(self) -> u32 {
        match self {
            ContainerId::Default => 0x5B9CF6,
            ContainerId::Personal => 0xA855F7,
            ContainerId::Work => 0x22C55E,
            ContainerId::Shopping => 0xF59E0B,
        }
    }

    pub fn cookie_filename(self) -> &'static str {
        match self {
            ContainerId::Default => "cookies.tsv",
            ContainerId::Personal => "cookies-personal.tsv",
            ContainerId::Work => "cookies-work.tsv",
            ContainerId::Shopping => "cookies-shopping.tsv",
        }
    }

    /// Key prefix for partitioning `localStorage` and `IndexedDB` by container.
    /// `ContainerId::Default` uses no prefix for backwards compatibility with
    /// existing profiles; non-default containers get an isolated namespace.
    pub fn storage_key_prefix(self) -> Option<&'static str> {
        match self {
            ContainerId::Default => None,
            ContainerId::Personal => Some("container:personal|"),
            ContainerId::Work => Some("container:work|"),
            ContainerId::Shopping => Some("container:shopping|"),
        }
    }

    /// Scope an origin string for `localStorage` / `IndexedDB` isolation.
    pub fn scope_origin(self, origin: &str) -> String {
        match self.storage_key_prefix() {
            Some(prefix) => format!("{prefix}{origin}"),
            None => origin.to_string(),
        }
    }

    pub fn next(self) -> ContainerId {
        match self {
            ContainerId::Default => ContainerId::Personal,
            ContainerId::Personal => ContainerId::Work,
            ContainerId::Work => ContainerId::Shopping,
            ContainerId::Shopping => ContainerId::Default,
        }
    }

    fn index(self) -> usize {
        match self {
            ContainerId::Default => 0,
            ContainerId::Personal => 1,
            ContainerId::Work => 2,
            ContainerId::Shopping => 3,
        }
    }
}

/// Holds one isolated `slop_net::Client` (and cookie jar) per container.
pub struct ContainerPool {
    clients: [Arc<Client>; 4],
}

impl ContainerPool {
    pub fn new(default_client: Arc<Client>, send_gpc: bool) -> Self {
        let make = |id: ContainerId| -> Arc<Client> {
            let mut c = Client::new()
                .with_gate(adblock::gate())
                .with_interceptor(crate::devtools_net::net_interceptor())
                .with_observer(bugreport::observer());
            if let Some(dir) = profile::directory() {
                // Each container keeps its own HSTS, Alt-Svc hosts, and HTTP disk cache:
                // shared ones would let a site recognise the browser across containers.
                let cache_dir = dir.join(
                    id.cookie_filename()
                        .replacen("cookies", "http-cache", 1)
                        .trim_end_matches(".tsv"),
                );
                c = c
                    .with_cookie_file(dir.join(id.cookie_filename()))
                    .with_hsts_file(dir.join(id.cookie_filename().replacen("cookies", "hsts", 1)))
                    .with_alt_svc_file(dir.join(id.cookie_filename().replacen("cookies", "altsvc", 1)))
                    .with_disk_cache(cache_dir, slop_net::DEFAULT_DISK_CACHE_SIZE);
            }
            c.set_send_gpc(send_gpc);
            Arc::new(c)
        };
        Self {
            clients: [
                default_client,
                make(ContainerId::Personal),
                make(ContainerId::Work),
                make(ContainerId::Shopping),
            ],
        }
    }

    pub fn client(&self, id: ContainerId) -> Arc<Client> {
        Arc::clone(&self.clients[id.index()])
    }

    pub fn set_send_gpc(&self, enabled: bool) {
        for c in &self.clients {
            c.set_send_gpc(enabled);
        }
    }

    pub fn clear_all_cookies(&self) {
        for c in &self.clients {
            c.clear_cookies();
            c.clear_hsts();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_have_distinct_cookie_files_and_colors() {
        let files: std::collections::HashSet<&str> = ContainerId::ALL.iter().map(|c| c.cookie_filename()).collect();
        let colors: std::collections::HashSet<u32> = ContainerId::ALL.iter().map(|c| c.color()).collect();
        assert_eq!(files.len(), 4);
        assert_eq!(colors.len(), 4);
        assert_eq!(ContainerId::Default.badge(), "");
        assert_eq!(ContainerId::Work.badge(), "[Jobb] ");
    }

    #[test]
    fn cycle_wraps_through_all_containers() {
        let mut c = ContainerId::Default;
        let mut visited = Vec::new();
        for _ in 0..4 {
            visited.push(c);
            c = c.next();
        }
        assert_eq!(visited, ContainerId::ALL);
        assert_eq!(c, ContainerId::Default);
    }

    #[test]
    fn containers_scope_storage_origins_distinctly() {
        let origin = "https://mail.google.com";
        let scoped: std::collections::HashSet<String> = ContainerId::ALL.iter().map(|c| c.scope_origin(origin)).collect();
        assert_eq!(scoped.len(), 4);
        assert_eq!(ContainerId::Default.scope_origin(origin), origin);
        assert_eq!(ContainerId::Work.scope_origin(origin), "container:work|https://mail.google.com");
        assert_eq!(ContainerId::Personal.scope_origin(origin), "container:personal|https://mail.google.com");
        assert_eq!(ContainerId::Shopping.scope_origin(origin), "container:shopping|https://mail.google.com");
    }
}
