//! Compositor-paced smooth scroll interpolation (60/120 Hz) tuned to feel
//! both silky-smooth AND razor-snappy:
//! * Zero-latency initial kick (~25% of delta applied on the input frame itself)
//! * Tight 32 ms exponential decay (settles cleanly in ~100 ms, never floaty)
//! * Instant direction-reversal reset (never fights old momentum)
//! * Automatic bypass for precision touchpads (`PixelDelta`) and `prefers-reduced-motion`

use std::time::{Duration, Instant};

/// Frame pacing interval while a smooth scroll animation is active (~120 Hz).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// Tight exponential decay time constant (32 ms): snappy, crisp, zero mushiness.
const TAU_SECS: f32 = 0.032;

/// Fraction of a new wheel/key delta applied immediately on the input frame
/// for zero-latency responsiveness before the smooth tail glides to rest.
const INITIAL_KICK: f32 = 0.25;

/// One frame step produced by [`SmoothScroll::tick_step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollStep {
    /// Relative scroll delta (wheel / keyboard scroll; may target inner scrollers).
    Delta(f32),
    /// Absolute vertical scroll offset for the main document (e.g. click active tab to top).
    DocumentY(f32),
}

/// Result of clicking the already-active tab to toggle scroll-to-top / restore.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActiveTabScrollOutcome {
    /// Started gliding (or jumped) the main document to top; apply this immediate Y offset.
    ScrolledToTop(f32),
    /// Started gliding (or jumped) back to the previously saved offset; apply this immediate Y offset.
    Restored(f32),
    /// Nothing to scroll (already at top with no saved position, or document cannot scroll).
    NoOp,
}

/// Tracks pointer press/drag/release state on the tab strip so only a clean
/// click-and-release on the already-active tab triggers scroll-to-top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabBarClick {
    dragging: bool,
    active_tab_click: bool,
}

impl TabBarClick {
    /// Record a left-button press on `pressed_tab` while `active_before` was active.
    pub fn on_tab_press(&mut self, pressed_tab: usize, active_before: usize) {
        self.dragging = true;
        self.active_tab_click = pressed_tab == active_before;
    }

    /// The pressed tab was dragged into a new slot; releasing must not toggle scroll.
    pub fn on_tab_reordered(&mut self) {
        self.active_tab_click = false;
    }

    /// Clear press/drag state (e.g. tab switch or window focus loss).
    pub fn cancel(&mut self) {
        self.dragging = false;
        self.active_tab_click = false;
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Finish the gesture on left-button release. Returns `true` iff the press
    /// began on the active tab, was not reordered, and was released over the
    /// same active tab (`released_tab == Some(active_tab)`).
    pub fn on_release(&mut self, released_tab: Option<usize>, active_tab: usize) -> bool {
        let clicked = std::mem::take(&mut self.active_tab_click);
        let was_dragging = std::mem::take(&mut self.dragging);
        was_dragging && clicked && released_tab == Some(active_tab)
    }
}

#[derive(Clone, Debug)]
pub struct SmoothScroll {
    /// Remaining signed pixel delta to glide through.
    remaining: f32,
    /// When set, `SmoothScroll` glides the main document to an absolute Y offset
    /// rather than dispatching cursor-targeted relative deltas.
    doc_pos: Option<f32>,
    last_tick: Instant,
    pub enabled: bool,
    pub reduced_motion: bool,
}

impl Default for SmoothScroll {
    fn default() -> Self {
        Self {
            remaining: 0.0,
            doc_pos: None,
            last_tick: Instant::now(),
            enabled: true,
            reduced_motion: false,
        }
    }
}

impl SmoothScroll {
    pub fn new(enabled: bool) -> Self {
        Self { enabled, ..Self::default() }
    }

    /// Scroll at once when the system asks for less motion.
    pub fn with_reduced_motion(mut self, reduced: bool) -> Self {
        self.reduced_motion = reduced;
        self
    }

    pub fn cancel(&mut self) {
        self.remaining = 0.0;
        self.doc_pos = None;
    }

    pub fn is_active(&self) -> bool {
        self.remaining.abs() >= 0.5
    }

    /// Current interpolated document Y while an absolute document glide is active.
    pub fn document_pos(&self) -> Option<f32> {
        self.doc_pos
    }

    /// True while smoothly gliding the main document upward (e.g. click-active-tab scroll to top).
    pub fn is_scrolling_document_up(&self) -> bool {
        self.doc_pos.is_some() && self.remaining < -0.5
    }

    /// Classic Opera active-tab click toggle: smoothly glides the main document
    /// to top (`0.0`) while saving the current position in `prev_scroll_y`, or
    /// smoothly restores `prev_scroll_y` on a second click (including mid-glide).
    pub fn toggle_active_tab_scroll(
        &mut self,
        scroll_y: f32,
        max_scroll: f32,
        prev_scroll_y: &mut Option<f32>,
        now: Instant,
    ) -> ActiveTabScrollOutcome {
        let current = self.document_pos().unwrap_or(scroll_y).max(0.0);
        let scrolling_up = self.is_scrolling_document_up();
        if current > 1.0 && !(scrolling_up && prev_scroll_y.is_some()) {
            if let Some(y) = self.scroll_document_to(current, 0.0, max_scroll, now) {
                *prev_scroll_y = Some(current);
                ActiveTabScrollOutcome::ScrolledToTop(y)
            } else {
                ActiveTabScrollOutcome::NoOp
            }
        } else if let Some(prev) = prev_scroll_y.take() {
            if let Some(y) = self.scroll_document_to(current, prev, max_scroll, now) {
                ActiveTabScrollOutcome::Restored(y)
            } else {
                ActiveTabScrollOutcome::NoOp
            }
        } else {
            ActiveTabScrollOutcome::NoOp
        }
    }

    /// Queue a relative scroll `delta`. Returns the immediate pixel step to
    /// apply on this very frame (100% when disabled/reduced-motion, or a
    /// snappy 25% kick when smooth scrolling is active).
    pub fn push_delta(&mut self, delta: f32, now: Instant) -> f32 {
        self.doc_pos = None;
        if !delta.is_finite() || delta.abs() < 0.01 {
            return 0.0;
        }
        if !self.enabled || self.reduced_motion || delta.abs() < 2.0 {
            self.remaining = 0.0;
            return delta;
        }
        // Reversing direction? Drop old momentum immediately so it feels razor-sharp.
        if self.remaining != 0.0 && self.remaining.signum() != delta.signum() {
            self.remaining = 0.0;
        }
        let kick = delta * INITIAL_KICK;
        self.remaining += delta - kick;
        self.last_tick = now;
        kick
    }

    /// Queue scrolling to an absolute offset `dest` from `current`.
    pub fn scroll_to(&mut self, current: f32, dest: f32, max_scroll: f32, now: Instant) -> f32 {
        let clamped = dest.clamp(0.0, max_scroll.max(0.0));
        self.cancel();
        self.push_delta(clamped - current, now)
    }

    /// Smoothly glide the main document from `current` to absolute offset `dest`
    /// (clamped to `0.0..=max_scroll`). Returns the immediate absolute Y offset
    /// to apply on this frame, or `None` if already at `dest`.
    pub fn scroll_document_to(&mut self, current: f32, dest: f32, max_scroll: f32, now: Instant) -> Option<f32> {
        let target = dest.clamp(0.0, max_scroll.max(0.0));
        let delta = target - current;
        self.cancel();
        if !delta.is_finite() || delta.abs() < 0.01 {
            return None;
        }
        if !self.enabled || self.reduced_motion || delta.abs() < 2.0 {
            return Some(target);
        }
        let kick = delta * INITIAL_KICK;
        let pos = (current + kick).clamp(0.0, max_scroll.max(0.0));
        self.remaining = target - pos;
        self.doc_pos = Some(pos);
        self.last_tick = now;
        Some(pos)
    }

    /// Advance the smooth scroll animation to `now`, distinguishing relative
    /// pointer scrolls from absolute main-document glides.
    pub fn tick_step(&mut self, now: Instant) -> Option<ScrollStep> {
        let dy = self.tick(now)?;
        if let Some(pos) = &mut self.doc_pos {
            *pos = (*pos + dy).max(0.0);
            let out = *pos;
            if !self.is_active() {
                self.doc_pos = None;
            }
            Some(ScrollStep::DocumentY(out))
        } else {
            Some(ScrollStep::Delta(dy))
        }
    }

    /// Advance the smooth scroll animation to `now`. Returns the incremental
    /// pixel `dy` to apply on this frame, or `None` if no step is due.
    pub fn tick(&mut self, now: Instant) -> Option<f32> {
        if !self.is_active() {
            self.remaining = 0.0;
            return None;
        }
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32().clamp(0.001, 0.08);
        let alpha = 1.0 - (-dt / TAU_SECS).exp();
        let step = self.remaining * alpha;
        let next_rem = self.remaining - step;
        // An early redraw can split the tail into many steps too small
        // for the renderer's 0.5 px scroll threshold. Leave the time and
        // distance intact until the next applicable step.
        if step.abs() <= 0.5 && next_rem.abs() > 0.5 {
            return None;
        }
        self.last_tick = now;
        if next_rem.abs() <= 0.5 {
            let final_step = self.remaining;
            self.remaining = 0.0;
            Some(final_step)
        } else {
            self.remaining = next_rem;
            Some(step)
        }
    }

    pub fn next_frame_due(&self, now: Instant) -> Option<Instant> {
        self.is_active().then(|| now + FRAME_INTERVAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_kick_and_snappy_convergence() {
        let mut sc = SmoothScroll::default();
        let t0 = Instant::now();
        let kick = sc.push_delta(120.0, t0);
        // Zero-latency immediate response: 25% applied right away.
        assert!((kick - 30.0).abs() < 0.01);
        assert!(sc.is_active());

        let mut total = kick;
        let mut t = t0;
        let mut frames = 0;
        while sc.is_active() && frames < 40 {
            t += FRAME_INTERVAL;
            if let Some(dy) = sc.tick(t) {
                assert!(dy > 0.0);
                total += dy;
            }
            frames += 1;
        }
        assert!(!sc.is_active());
        assert!((total - 120.0).abs() < 0.01);
        // Snappy: finishes well within 250 ms.
        assert!(frames <= 30);
    }

    #[test]
    fn frequent_redraws_preserve_the_entire_scroll_distance() {
        for delta in [96.0, -96.0] {
            let mut sc = SmoothScroll::default();
            let start = Instant::now();
            let mut total = sc.push_delta(delta, start);
            for ms in 1..=240 {
                if let Some(step) = sc.tick(start + Duration::from_millis(ms)) {
                    assert!(step.abs() > 0.5);
                    total += step;
                }
            }
            assert!(!sc.is_active());
            assert!((total - delta).abs() < 0.01);
        }
    }

    #[test]
    fn direction_reversal_drops_old_momentum_instantly() {
        let mut sc = SmoothScroll::default();
        let t0 = Instant::now();
        let _ = sc.push_delta(200.0, t0);
        assert!(sc.remaining > 100.0);

        // Immediately scroll up: old downward momentum is dropped, no sluggish fight.
        let kick_up = sc.push_delta(-100.0, t0 + FRAME_INTERVAL);
        assert!(kick_up < 0.0);
        assert!(sc.remaining < 0.0);
    }

    #[test]
    fn respects_disabled_and_reduced_motion() {
        let mut sc = SmoothScroll { reduced_motion: true, ..Default::default() };
        let t0 = Instant::now();
        assert_eq!(sc.push_delta(150.0, t0), 150.0);
        assert!(!sc.is_active());
    }

    #[test]
    fn scroll_document_to_glides_cleanly_to_exact_top_and_back() {
        let mut sc = SmoothScroll::default();
        let t0 = Instant::now();
        let first = sc.scroll_document_to(800.0, 0.0, 2000.0, t0).expect("initial kick");
        assert!((first - 600.0).abs() < 0.01, "expected 25% kick toward 0, got {first}");
        assert!(sc.is_active());
        assert!(sc.is_scrolling_document_up());

        let mut pos = first;
        let mut t = t0;
        for _ in 0..40 {
            if !sc.is_active() {
                break;
            }
            t += FRAME_INTERVAL;
            if let Some(step) = sc.tick_step(t) {
                let ScrollStep::DocumentY(y) = step else {
                    panic!("expected DocumentY step, got {step:?}");
                };
                assert!(y <= pos);
                pos = y;
            }
        }
        assert!(!sc.is_active());
        assert!(!sc.is_scrolling_document_up());
        assert!((pos - 0.0).abs() < 0.001, "must settle at exact top 0.0, got {pos}");

        // Second click restores smoothly back to previous scroll position (clamped to max_scroll).
        let back_first = sc.scroll_document_to(0.0, 800.0, 600.0, t).expect("restore kick");
        assert!((back_first - 150.0).abs() < 0.01);
        assert!(!sc.is_scrolling_document_up());
        let mut back_pos = back_first;
        for _ in 0..40 {
            if !sc.is_active() {
                break;
            }
            t += FRAME_INTERVAL;
            if let Some(ScrollStep::DocumentY(y)) = sc.tick_step(t) {
                back_pos = y;
            }
        }
        assert!(!sc.is_active());
        assert!((back_pos - 600.0).abs() < 0.001, "must settle at clamped max_scroll 600.0, got {back_pos}");
    }

    #[test]
    fn scroll_document_to_jumps_immediately_when_smooth_disabled_or_reduced_motion() {
        let t0 = Instant::now();
        let mut disabled = SmoothScroll::new(false);
        assert_eq!(disabled.scroll_document_to(500.0, 0.0, 1000.0, t0), Some(0.0));
        assert!(!disabled.is_active());

        let mut reduced = SmoothScroll::new(true).with_reduced_motion(true);
        assert_eq!(reduced.scroll_document_to(500.0, 0.0, 1000.0, t0), Some(0.0));
        assert!(!reduced.is_active());
        assert_eq!(reduced.scroll_document_to(0.0, 0.0, 1000.0, t0), None);
    }

    #[test]
    fn tab_bar_click_triggers_only_on_clean_active_tab_release() {
        let mut tc = TabBarClick::default();
        // Release without prior press is a no-op.
        assert!(!tc.on_release(Some(0), 0));
        assert!(!tc.is_dragging());

        // Clean press + release on already-active tab triggers scroll toggle.
        tc.on_tab_press(1, 1);
        assert!(tc.is_dragging());
        assert!(tc.on_release(Some(1), 1));
        assert!(!tc.is_dragging());

        // Pressing an inactive tab (switching active from 0 -> 1) must NOT scroll the new tab.
        tc.on_tab_press(1, 0);
        assert!(tc.is_dragging());
        assert!(!tc.on_release(Some(1), 1));
        assert!(!tc.is_dragging());

        // Drag-reordering the active tab cancels the active-tab scroll trigger.
        tc.on_tab_press(1, 1);
        tc.on_tab_reordered();
        assert!(tc.is_dragging());
        assert!(!tc.on_release(Some(2), 2));
        assert!(!tc.is_dragging());

        // Releasing outside the tab (e.g. over close button or page) cancels the trigger.
        tc.on_tab_press(1, 1);
        assert!(!tc.on_release(None, 1));
        assert!(!tc.is_dragging());

        // Releasing over a different tab cancels the trigger.
        tc.on_tab_press(1, 1);
        assert!(!tc.on_release(Some(0), 1));

        // External cancellation (tab switch / window focus loss) clears press state.
        tc.on_tab_press(1, 1);
        tc.cancel();
        assert!(!tc.is_dragging());
        assert!(!tc.on_release(Some(1), 1));
    }

    #[test]
    fn toggle_active_tab_scroll_to_top_and_restore_full_lifecycle() {
        let mut sc = SmoothScroll::default();
        let mut prev = None;
        let mut t = Instant::now();

        // Already at top with no saved offset -> no-op.
        assert_eq!(sc.toggle_active_tab_scroll(0.0, 2000.0, &mut prev, t), ActiveTabScrollOutcome::NoOp);
        assert_eq!(prev, None);
        assert!(!sc.is_active());

        // Scrolled down -> glides to exact top 0.0 and saves previous position.
        let ActiveTabScrollOutcome::ScrolledToTop(mut y) = sc.toggle_active_tab_scroll(900.0, 2000.0, &mut prev, t) else {
            panic!("expected ScrolledToTop");
        };
        assert_eq!(prev, Some(900.0));
        assert!((y - 675.0).abs() < 0.01);
        for _ in 0..40 {
            if !sc.is_active() {
                break;
            }
            t += FRAME_INTERVAL;
            if let Some(ScrollStep::DocumentY(next)) = sc.tick_step(t) {
                y = next;
            }
        }
        assert!(!sc.is_active());
        assert!((y - 0.0).abs() < 0.001);

        // Second click at top -> glides smoothly back to saved position and clears prev.
        let ActiveTabScrollOutcome::Restored(mut ry) = sc.toggle_active_tab_scroll(y, 2000.0, &mut prev, t) else {
            panic!("expected Restored");
        };
        assert_eq!(prev, None);
        assert!((ry - 225.0).abs() < 0.01);
        for _ in 0..40 {
            if !sc.is_active() {
                break;
            }
            t += FRAME_INTERVAL;
            if let Some(ScrollStep::DocumentY(next)) = sc.tick_step(t) {
                ry = next;
            }
        }
        assert!(!sc.is_active());
        assert!((ry - 900.0).abs() < 0.001);
    }

    #[test]
    fn toggle_active_tab_scroll_reverses_mid_glide_using_live_position() {
        let mut sc = SmoothScroll::default();
        let mut prev = None;
        let mut t = Instant::now();

        let ActiveTabScrollOutcome::ScrolledToTop(_) = sc.toggle_active_tab_scroll(1000.0, 2000.0, &mut prev, t) else {
            panic!("expected ScrolledToTop");
        };
        assert_eq!(prev, Some(1000.0));
        // Advance 3 frames mid-glide.
        let mut mid = sc.document_pos().unwrap();
        for _ in 0..3 {
            t += FRAME_INTERVAL;
            if let Some(ScrollStep::DocumentY(next)) = sc.tick_step(t) {
                mid = next;
            }
        }
        assert!(sc.is_scrolling_document_up());
        assert!(mid > 100.0 && mid < 750.0);

        // Second click mid-glide (even with a stale remote scroll_y = 950.0)
        // must reverse smoothly from live `mid` back to saved 1000.0.
        let ActiveTabScrollOutcome::Restored(mut y) = sc.toggle_active_tab_scroll(950.0, 2000.0, &mut prev, t) else {
            panic!("expected Restored on mid-glide second click");
        };
        assert_eq!(prev, None);
        assert!(y > mid && y < 1000.0, "expected kick upward from mid={mid} toward 1000, got {y}");
        for _ in 0..40 {
            if !sc.is_active() {
                break;
            }
            t += FRAME_INTERVAL;
            if let Some(ScrollStep::DocumentY(next)) = sc.tick_step(t) {
                y = next;
            }
        }
        assert!(!sc.is_active());
        assert!((y - 1000.0).abs() < 0.001);
    }

    #[test]
    fn toggle_active_tab_scroll_noop_when_shrunk_page_cannot_restore_and_cancel_stops_glide() {
        let mut sc = SmoothScroll::new(false);
        let mut prev = None;
        let t = Instant::now();
        assert_eq!(sc.toggle_active_tab_scroll(500.0, 1000.0, &mut prev, t), ActiveTabScrollOutcome::ScrolledToTop(0.0));
        assert_eq!(prev, Some(500.0));

        // Page shrunk so max_scroll == 0.0: second click clears stale prev and returns NoOp.
        assert_eq!(sc.toggle_active_tab_scroll(0.0, 0.0, &mut prev, t), ActiveTabScrollOutcome::NoOp);
        assert_eq!(prev, None);

        // Cancelling a glide (e.g. tab switch or manual scroll) stops all pending DocumentY ticks.
        let mut smooth = SmoothScroll::default();
        assert!(matches!(smooth.toggle_active_tab_scroll(600.0, 1200.0, &mut prev, t), ActiveTabScrollOutcome::ScrolledToTop(_)));
        assert!(smooth.is_active());
        smooth.cancel();
        assert!(!smooth.is_active());
        assert_eq!(smooth.document_pos(), None);
        assert_eq!(smooth.tick_step(t + FRAME_INTERVAL), None);
    }
}

// On X11, winit 0.30 maps discrete buttons 4..7 to identical window
// wheel events for press AND release. Only raw input distinguishes them.
// Axis motion (including emulated buttons) is handled separately by winit.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct X11WheelButtons {
    raw: Option<(winit::event::DeviceId, u32, winit::event::ElementState)>,
    delivered: Option<(winit::event::DeviceId, u32)>,
}

#[cfg(target_os = "linux")]
impl X11WheelButtons {
    pub fn button(&mut self, device: winit::event::DeviceId, button: u32, state: winit::event::ElementState) {
        self.raw = (4..=7).contains(&button).then_some((device, button, state));
    }

    pub fn duplicate(&mut self, device: winit::event::DeviceId, delta: winit::event::MouseScrollDelta) -> bool {
        use winit::event::{ElementState, MouseScrollDelta::LineDelta};
        let Some((source, button, state)) = self.raw.take() else { return false };
        let matching = matches!((button, delta),
            (4, LineDelta(0.0, 1.0)) | (5, LineDelta(0.0, -1.0)) |
            (6, LineDelta(1.0, 0.0)) | (7, LineDelta(-1.0, 0.0)));
        if source != device || !matching {
            self.delivered = None;
            return false;
        }
        let key = (device, button);
        if state == ElementState::Pressed {
            self.delivered = Some(key);
            return false;
        }
        self.delivered.take() == Some(key)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn x11_filters_only_the_matched_discrete_wheel_release() {
    use winit::event::{DeviceId, ElementState::{Pressed, Released}, MouseScrollDelta::{LineDelta, PixelDelta}};
    let mut buttons = X11WheelButtons::default();
    let id = DeviceId::dummy();
    for (button, step) in [(4, LineDelta(0., 1.)), (5, LineDelta(0., -1.)), (6, LineDelta(1., 0.)), (7, LineDelta(-1., 0.))] {
        buttons.button(id, button, Released);
        assert!(!buttons.duplicate(id, step));
        for _ in 0..5 {
            buttons.button(id, button, Pressed);
            assert!(!buttons.duplicate(id, step));
            buttons.button(id, button, Released);
            assert!(buttons.duplicate(id, step));
            assert!(!buttons.duplicate(id, step));
        }
    }
    buttons.button(id, 4, Pressed);
    assert!(!buttons.duplicate(id, LineDelta(0., 1.)));
    buttons.button(id, 4, Released);
    assert!(!buttons.duplicate(id, PixelDelta(winit::dpi::PhysicalPosition::new(0., 1.))));
    assert!(!buttons.duplicate(id, LineDelta(0., 1.)));
}
