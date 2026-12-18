//! Most-recently-used (MRU) tab ordering and `Ctrl+Tab` cycling state.
//!
//! When `Settings::ctrl_tab_mru` is enabled:
//! - Pressing `Ctrl+Tab` (or `Ctrl+Shift+Tab`) cycles through tabs in MRU order
//!   using a frozen snapshot taken when the cycle begins, so repeated `Tab`
//!   presses while holding `Ctrl` walk through the entire MRU stack instead of
//!   bouncing between the top two tabs.
//! - Releasing `Ctrl` (or switching tabs by any other means, or losing window
//!   focus) commits the currently active tab to the front of the MRU list.
//! - `Ctrl+PageDown` / `Ctrl+PageUp` always switch sequentially in tab-strip
//!   order and commit the newly active tab to the front of MRU.

/// Which keyboard tab-switching shortcut was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabSwitchKey {
    /// `Ctrl+Tab` / `Ctrl+Shift+Tab`: uses MRU order when `ctrl_tab_mru` is on,
    /// otherwise sequential tab-strip order.
    CtrlTab { shift: bool },
    /// `Ctrl+PageDown`: always sequential next tab.
    CtrlPageDown,
    /// `Ctrl+PageUp`: always sequential previous tab.
    CtrlPageUp,
}

/// Sequential tab index step (wraps around both ends).
pub fn step_sequential(tab_count: usize, active: usize, backwards: bool) -> Option<usize> {
    if tab_count <= 1 || active >= tab_count {
        return None;
    }
    Some(if backwards {
        (active + tab_count - 1) % tab_count
    } else {
        (active + 1) % tab_count
    })
}

/// Tracks tab activation recency and any in-progress `Ctrl+Tab` MRU cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabMru {
    /// Tab indices ordered most-recently-used first (`order[0]` is the last
    /// committed active tab). Always a permutation of `0..tab_count`.
    order: Vec<usize>,
    /// Active `Ctrl+Tab` MRU cycling session: `(frozen_snapshot, cursor_pos)`.
    cycle: Option<(Vec<usize>, usize)>,
}

impl TabMru {
    /// Create MRU state for `tab_count` tabs with `active` at the front.
    pub fn new(tab_count: usize, active: usize) -> Self {
        let mut mru = Self { order: Vec::new(), cycle: None };
        mru.reset(tab_count, active);
        mru
    }

    /// Reset MRU state (e.g. after session restore) with `active` first and
    /// remaining tabs in strip order.
    pub fn reset(&mut self, tab_count: usize, active: usize) {
        self.cycle = None;
        self.order.clear();
        if tab_count == 0 {
            return;
        }
        let active = active.min(tab_count - 1);
        self.order.push(active);
        for i in 0..tab_count {
            if i != active {
                self.order.push(i);
            }
        }
    }

    /// Current MRU order (most-recently-used first).
    #[cfg(test)]
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    /// Whether a `Ctrl+Tab` MRU cycle is currently active (Ctrl still held).
    #[cfg(test)]
    pub fn is_cycling(&self) -> bool {
        self.cycle.is_some()
    }

    /// Ensure `self.order` is a valid permutation of `0..tab_count`.
    fn ensure_permutation(&mut self, tab_count: usize) {
        let mut seen = vec![false; tab_count];
        self.order.retain(|&idx| {
            if idx < tab_count && !seen[idx] {
                seen[idx] = true;
                true
            } else {
                false
            }
        });
        for (idx, present) in seen.into_iter().enumerate() {
            if !present {
                self.order.push(idx);
            }
        }
    }

    /// Record that tab `idx` became active outside of an active MRU cycle.
    /// Ends any active MRU cycle and moves `idx` to the front of MRU order.
    pub fn activate(&mut self, idx: usize, tab_count: usize) {
        self.cycle = None;
        self.ensure_permutation(tab_count);
        if idx >= tab_count {
            return;
        }
        if let Some(pos) = self.order.iter().position(|&x| x == idx) {
            if pos != 0 {
                self.order.remove(pos);
                self.order.insert(0, idx);
            }
        } else {
            self.order.insert(0, idx);
        }
    }

    /// A new tab was inserted at strip index `at` (making total `new_tab_count`).
    /// Indices `>= at` shift up by one; the new tab starts at the tail of MRU
    /// until it is actually activated (if opened in the foreground, `activate`
    /// immediately promotes it to index 0).
    pub fn on_insert(&mut self, at: usize, new_tab_count: usize) {
        self.cycle = None;
        for idx in &mut self.order {
            if *idx >= at {
                *idx += 1;
            }
        }
        if at < new_tab_count {
            self.order.push(at);
        }
        self.ensure_permutation(new_tab_count);
    }

    /// The tab at strip index `at` was removed (leaving `new_tab_count` tabs).
    pub fn on_remove(&mut self, at: usize, new_tab_count: usize) {
        self.cycle = None;
        self.order.retain(|&idx| idx != at);
        for idx in &mut self.order {
            if *idx > at {
                *idx -= 1;
            }
        }
        self.ensure_permutation(new_tab_count);
    }

    /// The tab at `from` moved to `to` in the strip.
    pub fn on_move(&mut self, from: usize, to: usize, tab_count: usize) {
        self.cycle = None;
        if from == to || from >= tab_count || to >= tab_count {
            self.ensure_permutation(tab_count);
            return;
        }
        for idx in &mut self.order {
            *idx = crate::moved_index(*idx, from, to);
        }
        self.ensure_permutation(tab_count);
    }

    /// Tabs were arbitrarily reordered (e.g. sort by domain): `old_to_new[old]`
    /// is each tab's new strip index.
    pub fn on_remap(&mut self, old_to_new: &[usize], tab_count: usize) {
        self.cycle = None;
        self.order = self
            .order
            .iter()
            .filter_map(|&old| old_to_new.get(old).copied())
            .collect();
        self.ensure_permutation(tab_count);
    }

    /// Step through tabs in MRU order (starting a frozen cycle snapshot if one
    /// is not already in progress). Returns the target tab index to show.
    pub fn step_mru(&mut self, tab_count: usize, active: usize, backwards: bool) -> Option<usize> {
        if tab_count <= 1 || active >= tab_count {
            self.cycle = None;
            return None;
        }
        let needs_snapshot = match &self.cycle {
            Some((snap, _)) => snap.len() != tab_count,
            None => true,
        };
        if needs_snapshot {
            self.activate(active, tab_count);
            self.cycle = Some((self.order.clone(), 0));
        }
        let (snap, pos) = self.cycle.as_mut()?;
        let n = snap.len();
        *pos = if backwards { (*pos + n - 1) % n } else { (*pos + 1) % n };
        Some(snap[*pos])
    }

    /// Finish an active `Ctrl+Tab` MRU cycle (called when `Ctrl` is released or
    /// the window loses focus), promoting `active` to the front of MRU order.
    /// Returns `true` if a cycle was active and committed.
    pub fn commit_cycle(&mut self, active: usize, tab_count: usize) -> bool {
        if self.cycle.take().is_some() {
            self.activate(active, tab_count);
            true
        } else {
            false
        }
    }

    /// Discard any in-progress cycle without reordering MRU.
    pub fn cancel_cycle(&mut self) {
        self.cycle = None;
    }

    /// Resolve a tab-switching shortcut to `(target_tab_index, commit_mru_now)`.
    ///
    /// - When `commit_mru_now` is `false`, the switch is part of an active MRU
    ///   cycle and the caller should commit on `Ctrl` release.
    /// - When `commit_mru_now` is `true`, the caller should commit the target
    ///   tab to the front of MRU immediately.
    pub fn next_tab_for_key(
        &mut self,
        key: TabSwitchKey,
        ctrl_tab_mru: bool,
        tab_count: usize,
        active: usize,
    ) -> Option<(usize, bool)> {
        match key {
            TabSwitchKey::CtrlTab { shift } if ctrl_tab_mru => {
                self.step_mru(tab_count, active, shift).map(|i| (i, false))
            }
            TabSwitchKey::CtrlTab { shift } => {
                self.cancel_cycle();
                step_sequential(tab_count, active, shift).map(|i| (i, true))
            }
            TabSwitchKey::CtrlPageDown => {
                self.cancel_cycle();
                step_sequential(tab_count, active, false).map(|i| (i, true))
            }
            TabSwitchKey::CtrlPageUp => {
                self.cancel_cycle();
                step_sequential(tab_count, active, true).map(|i| (i, true))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_ctrl_tab_toggles_between_two_most_recent_tabs() {
        // 4 tabs; user visited 0 -> 2 -> 3, so MRU is [3, 2, 0, 1].
        let mut mru = TabMru::new(4, 0);
        mru.activate(2, 4);
        mru.activate(3, 4);
        assert_eq!(mru.order(), &[3, 2, 0, 1]);

        // Tap Ctrl+Tab and release Ctrl -> switches from 3 to 2, commits [2, 3, 0, 1].
        let (target, commit) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 4, 3).unwrap();
        assert_eq!((target, commit), (2, false));
        assert!(mru.is_cycling());
        assert!(mru.commit_cycle(target, 4));
        assert!(!mru.is_cycling());
        assert_eq!(mru.order(), &[2, 3, 0, 1]);

        // Tap Ctrl+Tab again and release Ctrl -> switches right back to 3!
        let (target, commit) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 4, 2).unwrap();
        assert_eq!((target, commit), (3, false));
        assert!(mru.commit_cycle(target, 4));
        assert_eq!(mru.order(), &[3, 2, 0, 1]);
    }

    #[test]
    fn holding_ctrl_walks_entire_mru_stack_and_shift_reverses() {
        // MRU: [3, 1, 0, 2]
        let mut mru = TabMru::new(4, 2);
        mru.activate(0, 4);
        mru.activate(1, 4);
        mru.activate(3, 4);
        assert_eq!(mru.order(), &[3, 1, 0, 2]);

        // Hold Ctrl and press Tab three times, then Shift+Tab once, then release Ctrl.
        let (t1, c1) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 4, 3).unwrap();
        assert_eq!((t1, c1), (1, false));
        let (t2, c2) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 4, t1).unwrap();
        assert_eq!((t2, c2), (0, false));
        let (t3, c3) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 4, t2).unwrap();
        assert_eq!((t3, c3), (2, false));
        // Reverse one step with Ctrl+Shift+Tab back to tab 0.
        let (t4, c4) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: true }, true, 4, t3).unwrap();
        assert_eq!((t4, c4), (0, false));
        // MRU order hasn't been mutated yet while Ctrl is still held.
        assert_eq!(mru.order(), &[3, 1, 0, 2]);

        // Release Ctrl while on tab 0 -> promotes 0 to front, keeping 3 next.
        assert!(mru.commit_cycle(t4, 4));
        assert_eq!(mru.order(), &[0, 3, 1, 2]);
        // Calling commit_cycle again with no active cycle is a no-op.
        assert!(!mru.commit_cycle(t4, 4));
    }

    #[test]
    fn ctrl_shift_tab_starts_at_least_recently_used_and_wraps() {
        let mut mru = TabMru::new(3, 0);
        mru.activate(2, 3);
        mru.activate(1, 3);
        assert_eq!(mru.order(), &[1, 2, 0]);

        // Pressing Ctrl+Shift+Tab first wraps backwards to least-recently-used (0).
        let (t1, _) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: true }, true, 3, 1).unwrap();
        assert_eq!(t1, 0);
        let (t2, _) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: true }, true, 3, t1).unwrap();
        assert_eq!(t2, 2);
        let (t3, _) = mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: true }, true, 3, t2).unwrap();
        assert_eq!(t3, 1);
    }

    #[test]
    fn ctrl_pgup_and_ctrl_pgdn_stay_sequential_even_when_mru_is_enabled() {
        // Tabs 0, 1, 2, 3; MRU is [3, 1, 0, 2] (active = 3).
        let mut mru = TabMru::new(4, 2);
        mru.activate(0, 4);
        mru.activate(1, 4);
        mru.activate(3, 4);
        assert_eq!(mru.order(), &[3, 1, 0, 2]);

        // Ctrl+PageDown from tab 3 wraps sequentially to tab 0 (NOT MRU tab 1) and commits.
        let (next, commit) = mru.next_tab_for_key(TabSwitchKey::CtrlPageDown, true, 4, 3).unwrap();
        assert_eq!((next, commit), (0, true));
        assert!(!mru.is_cycling());
        mru.activate(next, 4);
        assert_eq!(mru.order(), &[0, 3, 1, 2]);

        // Ctrl+PageUp from tab 0 wraps sequentially to tab 3 (NOT MRU tab 3 by coincidence — let's test from tab 1 too).
        mru.activate(1, 4);
        assert_eq!(mru.order(), &[1, 0, 3, 2]);
        // Ctrl+PageDown from 1 -> 2 (sequential, whereas MRU next would be 0).
        let (next, commit) = mru.next_tab_for_key(TabSwitchKey::CtrlPageDown, true, 4, 1).unwrap();
        assert_eq!((next, commit), (2, true));
        mru.activate(next, 4);
        // Ctrl+PageUp from 2 -> 1 (sequential, whereas MRU order is [2, 1, 0, 3]).
        let (prev, commit) = mru.next_tab_for_key(TabSwitchKey::CtrlPageUp, true, 4, 2).unwrap();
        assert_eq!((prev, commit), (1, true));
        mru.activate(prev, 4);

        // When ctrl_tab_mru is OFF, Ctrl+Tab is sequential too.
        mru.activate(3, 4);
        assert_eq!(mru.order(), &[3, 1, 2, 0]);
        assert_eq!(mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, false, 4, 3), Some((0, true)));
        assert_eq!(mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: true }, false, 4, 3), Some((2, true)));
    }

    #[test]
    fn insert_remove_move_and_remap_keep_mru_indices_consistent() {
        // Start with 3 tabs: MRU [2, 0, 1]
        let mut mru = TabMru::new(3, 1);
        mru.activate(0, 3);
        mru.activate(2, 3);
        assert_eq!(mru.order(), &[2, 0, 1]);

        // Insert a background tab at index 1 -> old indices >= 1 shift up (+1): [3, 0, 2, 1]
        mru.on_insert(1, 4);
        assert_eq!(mru.order(), &[3, 0, 2, 1]);

        // Move tab from index 3 to index 0 -> 3->0, 0->1, 2->3, 1->2 => [0, 1, 3, 2]
        mru.on_move(3, 0, 4);
        assert_eq!(mru.order(), &[0, 1, 3, 2]);

        // Remove tab at index 1 -> 1 removed, indices > 1 shift down: [0, 2, 1]
        mru.on_remove(1, 3);
        assert_eq!(mru.order(), &[0, 2, 1]);

        // Arbitrary remap (e.g. sort by domain): 0->2, 1->0, 2->1 => [2, 1, 0]
        mru.on_remap(&[2, 0, 1], 3);
        assert_eq!(mru.order(), &[2, 1, 0]);
    }

    #[test]
    fn single_tab_returns_none_and_never_cycles() {
        let mut mru = TabMru::new(1, 0);
        assert_eq!(mru.next_tab_for_key(TabSwitchKey::CtrlTab { shift: false }, true, 1, 0), None);
        assert_eq!(mru.next_tab_for_key(TabSwitchKey::CtrlPageDown, true, 1, 0), None);
        assert_eq!(mru.next_tab_for_key(TabSwitchKey::CtrlPageUp, true, 1, 0), None);
        assert!(!mru.is_cycling());
    }
}
