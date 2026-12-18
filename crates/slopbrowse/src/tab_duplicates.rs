//! Duplicate-tab detection and deduplication priority.
//!
//! Shared single source of truth for:
//! - the visual duplicate-tab indicator in the tab strip (`chrome.rs`),
//! - hover tooltips & close-preview highlighting (`chrome.rs`),
//! - the tab context menu, tab switcher, and command palette (`menu.rs`, `main.rs`),
//! - `CloseDuplicateTabs` (`main.rs`), and
//! - debug-server `/state` reporting (`bugreport.rs`).

use crate::containers::ContainerId;
use std::collections::{HashMap, HashSet};

/// Minimal view of a tab needed to classify duplicates.
#[derive(Clone, Copy, Debug)]
pub struct TabSlot<'a> {
    pub url: Option<&'a str>,
    pub pinned: bool,
    pub container: ContainerId,
}

/// Per-tab duplicate classification produced by [`analyze`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DuplicateKind {
    /// Unique tab (or a blank/new-tab page excluded from duplicate tracking).
    #[default]
    None,
    /// Part of a duplicate group (`copies >= 2` in the same container) that
    /// `CloseDuplicateTabs` will **keep** (pinned, active, or the first
    /// unpinned copy when neither pinned nor active holds this URL).
    Kept { group: u16, copies: u16 },
    /// Part of a duplicate group (`copies >= 2` in the same container) that
    /// `CloseDuplicateTabs` will **close**.
    Closable { group: u16, copies: u16 },
}

impl DuplicateKind {
    /// Whether this tab belongs to a duplicate group (kept or closable).
    pub const fn is_duplicate(self) -> bool {
        !matches!(self, DuplicateKind::None)
    }

    /// Whether `CloseDuplicateTabs` would close this tab.
    pub const fn is_closable(self) -> bool {
        matches!(self, DuplicateKind::Closable { .. })
    }

    /// Total number of open copies in this tab's duplicate group (`0` if unique).
    pub const fn copies(self) -> u16 {
        match self {
            DuplicateKind::None => 0,
            DuplicateKind::Kept { copies, .. } | DuplicateKind::Closable { copies, .. } => copies,
        }
    }

    /// 1-based duplicate group identifier shared by all tabs with the same
    /// `(container, url)` key, or `None` for unique tabs.
    pub const fn group(self) -> Option<u16> {
        match self {
            DuplicateKind::None => None,
            DuplicateKind::Kept { group, .. } | DuplicateKind::Closable { group, .. } => Some(group),
        }
    }
}

/// Result of analyzing all open tabs in a window for duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DuplicateAnalysis {
    /// Per-tab classification, parallel to the input slice.
    pub per_tab: Vec<DuplicateKind>,
    /// Ascending indices of tabs that `CloseDuplicateTabs` will close.
    pub closable_indices: Vec<usize>,
    /// Number of distinct duplicate groups.
    pub group_count: usize,
}

impl DuplicateAnalysis {
    pub fn kind(&self, idx: usize) -> DuplicateKind {
        self.per_tab.get(idx).copied().unwrap_or(DuplicateKind::None)
    }

    pub fn closable_count(&self) -> usize {
        self.closable_indices.len()
    }

    #[allow(dead_code)]
    pub fn has_closable(&self) -> bool {
        !self.closable_indices.is_empty()
    }
}

/// Blank/new-tab URLs are intentionally excluded so pressing `Ctrl+T` while on
/// a new tab does not flag empty tabs as duplicates.
pub fn is_dedup_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.eq_ignore_ascii_case(crate::pages::NEW_TAB) && !trimmed.eq_ignore_ascii_case("about:blank")
}

/// Classify all tabs into unique, kept-duplicate, or closable-duplicate.
///
/// Priority matches `CloseDuplicateTabs`:
/// 1. Pinned tabs and the active tab are always kept.
/// 2. If a duplicate group has no pinned or active copy, its leftmost copy is kept.
/// 3. All other copies in the group are marked [`DuplicateKind::Closable`].
pub fn analyze(tabs: &[TabSlot<'_>], active: usize) -> DuplicateAnalysis {
    let mut counts: HashMap<(ContainerId, &str), u16> = HashMap::new();
    for slot in tabs {
        if let Some(u) = slot.url.filter(|u| is_dedup_url(u)) {
            let entry = counts.entry((slot.container, u)).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    // Assign deterministic 1-based group IDs in left-to-right tab order.
    let mut group_ids: HashMap<(ContainerId, &str), (u16, u16)> = HashMap::new();
    let mut next_group: u16 = 1;
    for slot in tabs {
        if let Some(u) = slot.url.filter(|u| is_dedup_url(u)) {
            let key = (slot.container, u);
            if let Some(&copies) = counts.get(&key) {
                if copies >= 2 && !group_ids.contains_key(&key) {
                    group_ids.insert(key, (next_group, copies));
                    next_group = next_group.saturating_add(1);
                }
            }
        }
    }

    if group_ids.is_empty() {
        return DuplicateAnalysis {
            per_tab: vec![DuplicateKind::None; tabs.len()],
            closable_indices: Vec::new(),
            group_count: 0,
        };
    }

    let mut per_tab = vec![DuplicateKind::None; tabs.len()];
    let mut kept_seen: HashSet<(ContainerId, &str)> = HashSet::new();

    // Pass 1: pinned tabs and the active tab are always kept.
    for (idx, slot) in tabs.iter().enumerate() {
        if slot.pinned || idx == active {
            if let Some(u) = slot.url.filter(|u| is_dedup_url(u)) {
                let key = (slot.container, u);
                if let Some(&(group, copies)) = group_ids.get(&key) {
                    per_tab[idx] = DuplicateKind::Kept { group, copies };
                    kept_seen.insert(key);
                }
            }
        }
    }

    // Pass 2: remaining unpinned inactive copies — keep the first if no keeper
    // exists yet, otherwise mark closable.
    let mut closable_indices = Vec::new();
    for (idx, slot) in tabs.iter().enumerate() {
        if slot.pinned || idx == active {
            continue;
        }
        if let Some(u) = slot.url.filter(|u| is_dedup_url(u)) {
            let key = (slot.container, u);
            if let Some(&(group, copies)) = group_ids.get(&key) {
                if kept_seen.insert(key) {
                    per_tab[idx] = DuplicateKind::Kept { group, copies };
                } else {
                    per_tab[idx] = DuplicateKind::Closable { group, copies };
                    closable_indices.push(idx);
                }
            }
        }
    }

    DuplicateAnalysis {
        per_tab,
        closable_indices,
        group_count: group_ids.len(),
    }
}

/// Swedish menu/palette label for closing `count` duplicate tabs.
pub fn close_command_label(count: usize) -> String {
    match count {
        0 => "Stäng dubblettflikar".into(),
        1 => "Stäng 1 dubblettflik".into(),
        n => format!("Stäng {n} dubblettflikar"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(url: &str) -> TabSlot<'_> {
        TabSlot { url: Some(url), pinned: false, container: ContainerId::Default }
    }

    fn pinned(url: &str) -> TabSlot<'_> {
        TabSlot { url: Some(url), pinned: true, container: ContainerId::Default }
    }

    fn in_container(url: &str, container: ContainerId) -> TabSlot<'_> {
        TabSlot { url: Some(url), pinned: false, container }
    }

    #[test]
    fn unique_and_blank_tabs_are_not_duplicates() {
        let tabs = [
            tab("about:newtab"),
            tab("about:newtab"),
            tab("about:blank"),
            tab("about:blank"),
            TabSlot { url: None, pinned: false, container: ContainerId::Default },
            TabSlot { url: None, pinned: false, container: ContainerId::Default },
            tab("https://example.com/a"),
            tab("https://example.com/b"),
        ];
        let a = analyze(&tabs, 0);
        assert_eq!(a.group_count, 0);
        assert!(!a.has_closable());
        assert!(a.per_tab.iter().all(|&k| k == DuplicateKind::None));
    }

    #[test]
    fn active_tab_is_kept_and_other_copies_are_closable() {
        let tabs = [
            tab("https://rust-lang.org/"),
            tab("https://example.com/"),
            tab("https://rust-lang.org/"),
            tab("https://rust-lang.org/"),
        ];
        let a = analyze(&tabs, 2);
        assert_eq!(a.group_count, 1);
        assert_eq!(a.closable_indices, vec![0, 3]);
        assert_eq!(a.kind(0), DuplicateKind::Closable { group: 1, copies: 3 });
        assert_eq!(a.kind(1), DuplicateKind::None);
        assert_eq!(a.kind(2), DuplicateKind::Kept { group: 1, copies: 3 });
        assert_eq!(a.kind(3), DuplicateKind::Closable { group: 1, copies: 3 });
    }

    #[test]
    fn inactive_duplicate_group_keeps_leftmost_copy() {
        let tabs = [
            tab("https://active.example/"),
            tab("https://dup.example/"),
            tab("https://dup.example/"),
            tab("https://dup.example/"),
        ];
        let a = analyze(&tabs, 0);
        assert_eq!(a.closable_indices, vec![2, 3]);
        assert_eq!(a.kind(1), DuplicateKind::Kept { group: 1, copies: 3 });
        assert_eq!(a.kind(2), DuplicateKind::Closable { group: 1, copies: 3 });
        assert_eq!(a.kind(3), DuplicateKind::Closable { group: 1, copies: 3 });
    }

    #[test]
    fn pinned_tab_takes_priority_and_two_pinned_duplicates_have_nothing_closable() {
        let tabs = [
            pinned("https://pin.example/"),
            tab("https://pin.example/"),
            tab("https://other.example/"),
        ];
        let a = analyze(&tabs, 2);
        assert_eq!(a.closable_indices, vec![1]);
        assert_eq!(a.kind(0), DuplicateKind::Kept { group: 1, copies: 2 });
        assert_eq!(a.kind(1), DuplicateKind::Closable { group: 1, copies: 2 });

        // Both pinned: still flagged visually as Kept duplicates, but 0 closable.
        let both_pinned = [pinned("https://pin.example/"), pinned("https://pin.example/")];
        let b = analyze(&both_pinned, 0);
        assert_eq!(b.group_count, 1);
        assert!(!b.has_closable());
        assert_eq!(b.kind(0), DuplicateKind::Kept { group: 1, copies: 2 });
        assert_eq!(b.kind(1), DuplicateKind::Kept { group: 1, copies: 2 });
    }

    #[test]
    fn separate_containers_are_not_duplicates_and_groups_get_distinct_ids() {
        let tabs = [
            in_container("https://mail.example/", ContainerId::Default),
            in_container("https://mail.example/", ContainerId::Work),
            in_container("https://mail.example/", ContainerId::Work),
            tab("https://docs.example/"),
            tab("https://docs.example/"),
        ];
        let a = analyze(&tabs, 0);
        assert_eq!(a.group_count, 2);
        assert_eq!(a.kind(0), DuplicateKind::None);
        assert_eq!(a.kind(1), DuplicateKind::Kept { group: 1, copies: 2 });
        assert_eq!(a.kind(2), DuplicateKind::Closable { group: 1, copies: 2 });
        assert_eq!(a.kind(3), DuplicateKind::Kept { group: 2, copies: 2 });
        assert_eq!(a.kind(4), DuplicateKind::Closable { group: 2, copies: 2 });
        assert_eq!(a.closable_indices, vec![2, 4]);
    }

    #[test]
    fn close_command_labels_handle_zero_singular_and_plural() {
        assert_eq!(close_command_label(0), "Stäng dubblettflikar");
        assert_eq!(close_command_label(1), "Stäng 1 dubblettflik");
        assert_eq!(close_command_label(4), "Stäng 4 dubblettflikar");
    }
}
