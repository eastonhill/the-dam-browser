//! Smart Tab Hibernation policy: decides which background tabs can be safely
//! unloaded to save RAM while preserving title, favicon, scroll position, and
//! form drafts.

use std::time::{Duration, Instant};

/// Default inactivity threshold before a background tab is eligible for
/// automatic hibernation (15 minutes).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Lightweight snapshot of a tab's hibernation eligibility.
#[derive(Clone, Debug)]
pub struct TabStatus {
    pub is_active: bool,
    pub is_pinned: bool,
    pub is_audible: bool,
    pub is_hibernated: bool,
    pub has_loaded_content: bool,
    pub is_http: bool,
    pub last_active: Option<Instant>,
}

/// Whether a tab can be hibernated right now.
/// When `manual` is true, pinned tabs and recently active background tabs are
/// also allowed (still never hibernating the active tab or an audible tab).
pub fn is_eligible(tab: &TabStatus, now: Instant, idle_timeout: Duration, manual: bool) -> bool {
    if tab.is_active || tab.is_hibernated || tab.is_audible || !tab.has_loaded_content || !tab.is_http {
        return false;
    }
    if manual {
        return true;
    }
    if tab.is_pinned {
        return false;
    }
    tab.last_active.is_some_and(|t| now.saturating_duration_since(t) >= idle_timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(now: Instant) -> TabStatus {
        TabStatus {
            is_active: false,
            is_pinned: false,
            is_audible: false,
            is_hibernated: false,
            has_loaded_content: true,
            is_http: true,
            last_active: Some(now - Duration::from_secs(20 * 60)),
        }
    }

    #[test]
    fn protects_active_audible_pinned_and_recent_tabs() {
        let now = Instant::now();
        let tab = base(now);
        assert!(is_eligible(&tab, now, DEFAULT_IDLE_TIMEOUT, false));

        let mut active = base(now);
        active.is_active = true;
        assert!(!is_eligible(&active, now, DEFAULT_IDLE_TIMEOUT, true));

        let mut audible = base(now);
        audible.is_audible = true;
        assert!(!is_eligible(&audible, now, DEFAULT_IDLE_TIMEOUT, true));

        let mut pinned = base(now);
        pinned.is_pinned = true;
        assert!(!is_eligible(&pinned, now, DEFAULT_IDLE_TIMEOUT, false));
        assert!(is_eligible(&pinned, now, DEFAULT_IDLE_TIMEOUT, true));

        let mut recent = base(now);
        recent.last_active = Some(now - Duration::from_secs(60));
        assert!(!is_eligible(&recent, now, DEFAULT_IDLE_TIMEOUT, false));
        assert!(is_eligible(&recent, now, DEFAULT_IDLE_TIMEOUT, true));
    }
}
