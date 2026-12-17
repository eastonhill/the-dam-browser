//! `AudioParam`: the automation timeline and the computation of a
//! parameter's value for each render quantum (Web Audio API 1.1, "The
//! AudioParam Interface" and "Computation of Value").

use super::QUANTUM;

/// One automation event (the spec's event list entries).
#[derive(Clone, Debug)]
pub enum EventKind {
    SetValue(f64),
    LinearRamp(f64),
    ExpRamp(f64),
    /// target, time constant
    SetTarget(f64, f64),
    /// values, duration
    Curve(std::sync::Arc<[f32]>, f64),
}

#[derive(Clone, Debug)]
pub struct Event {
    pub time: f64,
    pub kind: EventKind,
    /// For a ramp: where it starts (T0, V0) when that was fixed at
    /// insertion (a ramp after a SetTarget that had already started).
    /// For a SetTarget: its V0 at T0 once computed.
    pub start: Option<(f64, f64)>,
    /// For a curve shortened by cancelAndHoldAtTime: where it now ends
    /// (sampling still uses the original duration).
    pub hold_end: Option<f64>,
}

/// Why an automation call was refused.
#[derive(Debug, PartialEq)]
pub enum ParamError {
    /// NotSupportedError: overlaps a value curve.
    Overlap,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub default: f32,
    pub min: f32,
    pub max: f32,
    pub a_rate: bool,
    /// [[current value]]
    pub current: f32,
    /// The intrinsic value before the first remaining event.
    held: f64,
    pub events: Vec<Event>,
    /// Audio connections into the parameter: (node, output).
    pub inputs: Vec<(usize, usize)>,
    /// computedValue for each frame of the quantum (all equal for k-rate).
    pub buf: Vec<f32>,
    /// The quantum's values are all the same (k-rate or constant).
    pub constant: bool,
}

impl Param {
    pub fn new(default: f32, min: f32, max: f32, a_rate: bool) -> Param {
        Param { default, min, max, a_rate, current: default, held: default as f64, events: Vec::new(), inputs: Vec::new(), buf: vec![default; QUANTUM], constant: true }
    }

    fn curve_conflict(&self, t: f64) -> bool {
        self.events.iter().any(|e| match &e.kind {
            EventKind::Curve(_, d) => {
                let end = e.hold_end.unwrap_or(e.time + d);
                t >= e.time && t < end
            }
            _ => false,
        })
    }

    fn insert(&mut self, e: Event) {
        let i = self.events.partition_point(|x| x.time <= e.time);
        self.events.insert(i, e);
        for e in &mut self.events[i + 1..] {
            if matches!(e.kind, EventKind::SetTarget(..)) {
                e.start = None;
            }
        }
    }

    /// The value the timeline has at `now` (the [[current value]] the
    /// spec means for "the current value of the attribute").
    pub fn value_now(&mut self, now: f64) -> f64 {
        let n = self.events.len();
        self.value_upto(now, n)
    }

    pub fn set_value_at(&mut self, v: f64, t: f64, now: f64) -> Result<(), ParamError> {
        let t = t.max(now);
        if self.curve_conflict(t) {
            return Err(ParamError::Overlap);
        }
        self.insert(Event { time: t, kind: EventKind::SetValue(v), start: None, hold_end: None });
        Ok(())
    }

    pub fn ramp(&mut self, v: f64, t: f64, now: f64, exponential: bool) -> Result<(), ParamError> {
        let t = t.max(now);
        if self.curve_conflict(t) {
            return Err(ParamError::Overlap);
        }
        let before = self.events.partition_point(|x| x.time <= t);
        let mut start = None;
        if before == 0 {
            // No preceding event: as if setValueAtTime(current value, currentTime).
            let cur = self.value_now(now);
            self.insert(Event { time: now, kind: EventKind::SetValue(cur), start: None, hold_end: None });
        } else if let EventKind::SetTarget(..) = self.events[before - 1].kind {
            let st = self.events[before - 1].time;
            if st < now {
                // Already started: start from where it is now.
                start = Some((now, self.value_upto(now, before)));
            }
        }
        let kind = if exponential { EventKind::ExpRamp(v) } else { EventKind::LinearRamp(v) };
        self.insert(Event { time: t, kind, start, hold_end: None });
        Ok(())
    }

    pub fn set_target(&mut self, target: f64, t: f64, tau: f64, now: f64) -> Result<(), ParamError> {
        let t = t.max(now);
        if self.curve_conflict(t) {
            return Err(ParamError::Overlap);
        }
        self.insert(Event { time: t, kind: EventKind::SetTarget(target, tau), start: None, hold_end: None });
        Ok(())
    }

    pub fn set_curve(&mut self, values: Vec<f32>, t: f64, d: f64, now: f64) -> Result<(), ParamError> {
        let t = t.max(now);
        if self.curve_conflict(t) {
            return Err(ParamError::Overlap);
        }
        let end = t + d;
        if self.events.iter().any(|e| {
            if e.time > t && e.time < end {
                return true;
            }
            if let EventKind::Curve(_, ed) = e.kind {
                let e_end = e.hold_end.unwrap_or(e.time + ed);
                if t < e_end && e.time < end {
                    return true;
                }
            }
            false
        }) {
            return Err(ParamError::Overlap);
        }
        self.insert(Event { time: t, kind: EventKind::Curve(values.into(), d), start: None, hold_end: None });
        Ok(())
    }

    pub fn cancel(&mut self, t: f64, now: f64) {
        let t = t.max(now);
        self.events.retain(|e| {
            if e.time >= t {
                return false;
            }
            if let EventKind::Curve(_, d) = e.kind {
                let end = e.hold_end.unwrap_or(e.time + d);
                if t < end {
                    return false;
                }
            }
            true
        });
    }

    pub fn cancel_and_hold(&mut self, tc: f64, now: f64) {
        let tc = tc.max(now);
        // Events strictly before `tc` survive; events at or after `tc` are cancelled
        // unless the first event at/after `tc` is a ramp whose start is <= `tc`.
        let e1 = self.events.iter().rposition(|e| e.time < tc);
        let e2 = self.events.iter().position(|e| e.time >= tc);
        // If cancelTime falls strictly inside an active value curve, shorten the curve
        // and discard all later events (even if a ramp follows the curve).
        if let Some(i1) = e1 {
            if let EventKind::Curve(_, d) = self.events[i1].kind {
                let end = self.events[i1].hold_end.unwrap_or(self.events[i1].time + d);
                if tc <= end {
                    self.events.truncate(i1 + 1);
                    self.events[i1].hold_end = Some(tc);
                    return;
                }
            }
        }
        if let Some(i2) = e2 {
            if matches!(self.events[i2].kind, EventKind::LinearRamp(_) | EventKind::ExpRamp(_)) {
                let start = self.ramp_start(i2);
                if start.0 <= tc {
                    let held_value = (self.value_upto(tc, i2 + 1) as f32) as f64;
                    // Fix the ramp's start where it is now, then shorten it.
                    let ev = &mut self.events[i2];
                    ev.start = Some(start);
                    ev.time = tc;
                    ev.kind = match ev.kind {
                        EventKind::LinearRamp(_) => EventKind::LinearRamp(held_value),
                        _ => EventKind::ExpRamp(held_value),
                    };
                    self.events.truncate(i2 + 1);
                    return;
                }
            }
        }
        if let Some(i1) = e1 {
            if matches!(self.events[i1].kind, EventKind::SetTarget(..)) {
                let held_value = (self.value_upto(tc, i1 + 1) as f32) as f64;
                self.events.truncate(i1 + 1);
                self.events.push(Event { time: tc, kind: EventKind::SetValue(held_value), start: None, hold_end: None });
                return;
            }
        }
        self.events.retain(|e| e.time < tc);
    }

    /// Where the event at `i` ends: (time, value), as the start of a ramp
    /// that follows it.
    fn end_state(&mut self, i: usize) -> (f64, f64) {
        let e = &self.events[i];
        match &e.kind {
            EventKind::SetValue(v) | EventKind::LinearRamp(v) | EventKind::ExpRamp(v) => (e.time, *v),
            EventKind::SetTarget(..) => {
                // A ramp after a SetTarget that has not started replaces it.
                let t = e.time;
                (t, self.value_upto(t, i))
            }
            EventKind::Curve(c, d) => match e.hold_end {
                Some(h) => (h, curve_value(c, e.time, *d, h)),
                None => (e.time + d, *c.last().unwrap_or(&0.0) as f64),
            },
        }
    }

    fn ramp_start(&mut self, i: usize) -> (f64, f64) {
        if let Some(s) = self.events[i].start {
            return s;
        }
        if i == 0 {
            return (f64::NEG_INFINITY, self.held);
        }
        self.end_state(i - 1)
    }

    /// The intrinsic value at `t` considering only the first `n` events.
    fn value_upto(&mut self, t: f64, n: usize) -> f64 {
        let k = self.events[..n].partition_point(|e| e.time <= t);
        if k < n {
            let (t1, v1, exp) = match self.events[k].kind {
                EventKind::LinearRamp(v) => (self.events[k].time, v, false),
                EventKind::ExpRamp(v) => (self.events[k].time, v, true),
                _ => (0.0, 0.0, false),
            };
            if matches!(self.events[k].kind, EventKind::LinearRamp(_) | EventKind::ExpRamp(_)) {
                let (t0, v0) = self.ramp_start(k);
                if t < t0 {
                    // Before a ramp's fixed start: whatever came before it.
                    if k == 0 {
                        return self.held;
                    }
                    return self.value_upto(t, k);
                }
                if t1 <= t0 {
                    return v1;
                }
                let x = (t - t0) / (t1 - t0);
                return if exp {
                    if v0 == 0.0 || (v0 < 0.0) != (v1 < 0.0) {
                        v0
                    } else {
                        v0 * (v1 / v0).powf(x)
                    }
                } else {
                    v0 + (v1 - v0) * x
                };
            }
        }
        if k == 0 {
            return self.held;
        }
        let i = k - 1;
        match self.events[i].kind.clone() {
            EventKind::SetValue(v) | EventKind::LinearRamp(v) | EventKind::ExpRamp(v) => v,
            EventKind::SetTarget(target, tau) => {
                let t0 = self.events[i].time;
                let v0 = match self.events[i].start {
                    Some((_, v)) => v,
                    None => {
                        let v = self.value_upto(t0, i);
                        self.events[i].start = Some((t0, v));
                        v
                    }
                };
                if tau <= 0.0 {
                    target
                } else {
                    target + (v0 - target) * (-(t - t0) / tau).exp()
                }
            }
            EventKind::Curve(c, d) => {
                let t0 = self.events[i].time;
                let end = self.events[i].hold_end.unwrap_or(t0 + d);
                curve_value(&c, t0, d, t.min(end))
            }
        }
    }

    /// Drop events that no longer affect anything from `t` on.
    fn prune(&mut self, t: f64) {
        while self.events.len() >= 2 && self.events[1].time <= t {
            // Fix what the second event needs from the first.
            match self.events[1].kind {
                EventKind::LinearRamp(_) | EventKind::ExpRamp(_) => {
                    let s = self.ramp_start(1);
                    self.events[1].start = Some(s);
                }
                EventKind::SetTarget(..) => {
                    let t1 = self.events[1].time;
                    let v = self.value_upto(t1, 1);
                    self.events[1].start = Some((t1, v));
                }
                _ => {}
            }
            self.events.remove(0);
        }
    }

    /// Compute the quantum starting at `frame`. `input` is the mono sum of
    /// the audio connected to the parameter, if any.
    pub fn compute(&mut self, frame: u64, sr: f64, input: Option<&[f32]>) {
        let t0 = frame as f64 / sr;
        self.prune(t0);
        let n = self.events.len();
        let first = self.value_upto(t0, n);
        let first_f32 = first as f32;
        self.current = if first_f32.is_nan() { self.default } else { first_f32.clamp(self.min, self.max) };
        // Constant over the quantum when nothing is scheduled in or after it.
        let still = self.events.last().is_none_or(|e| {
            e.time <= t0
                && match &e.kind {
                    EventKind::SetTarget(..) => false,
                    EventKind::Curve(_, d) => e.hold_end.unwrap_or(e.time + d) <= t0,
                    _ => true,
                }
        });
        if !self.a_rate || still {
            let v = first as f32;
            self.buf.iter_mut().for_each(|x| *x = v);
            self.constant = true;
            if still {
                self.held = first;
            }
        } else {
            self.constant = false;
            for i in 0..QUANTUM {
                let t = (frame + i as u64) as f64 / sr;
                self.buf[i] = self.value_upto(t, n) as f32;
            }
        }
        if let Some(inp) = input {
            self.constant = !self.a_rate;
            if self.a_rate {
                for (b, x) in self.buf.iter_mut().zip(inp) {
                    *b += *x;
                }
            } else {
                let x = inp[0];
                self.buf.iter_mut().for_each(|b| *b += x);
            }
        }
        let (min, max, def) = (self.min, self.max, self.default);
        for b in &mut self.buf {
            if b.is_nan() {
                *b = def;
            }
            *b = b.clamp(min, max);
        }
        if input.is_none() && self.a_rate && !self.constant {
            let v0 = self.buf[0];
            if self.buf.iter().all(|&x| x == v0) {
                self.constant = true;
            }
        }
    }
}

/// A value curve at time `t` (spec: k = floor((N-1)/TD (t-T0)), linear
/// interpolation between V[k] and V[k+1]; the last value after the end).
pub fn curve_value(c: &[f32], t0: f64, d: f64, t: f64) -> f64 {
    let n = c.len();
    if n == 0 {
        return 0.0;
    }
    if t >= t0 + d {
        return c[n - 1] as f64;
    }
    if t < t0 {
        return c[0] as f64;
    }
    let pos = (n - 1) as f64 / d * (t - t0);
    let k = pos.floor() as usize;
    if k + 1 >= n {
        return c[n - 1] as f64;
    }
    let f = pos - k as f64;
    c[k] as f64 + (c[k + 1] as f64 - c[k] as f64) * f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramps_and_targets() {
        let mut p = Param::new(0.0, -10.0, 10.0, true);
        p.set_value_at(0.0, 0.0, 0.0).unwrap();
        p.ramp(1.0, 1.0, 0.0, false).unwrap();
        assert!((p.value_now(0.5) - 0.5).abs() < 1e-9);
        assert!((p.value_now(2.0) - 1.0).abs() < 1e-9);
        p.set_target(0.0, 2.0, 0.5, 0.0).unwrap();
        let v = p.value_now(2.5);
        assert!((v - (-1.0f64).exp()).abs() < 1e-9, "{v}");
        p.ramp(2.0, 4.0, 0.0, true).unwrap();
        // The ramp replaces the target that had not started.
        assert!((p.value_now(3.0) - 2f64.sqrt()).abs() < 1e-9);
        assert!(p.set_curve(vec![0.0, 1.0], 3.5, 1.0, 0.0).is_err());
        p.cancel(3.0, 0.0);
        assert_eq!(p.events.len(), 3);
    }

    #[test]
    fn curve_and_hold() {
        let mut p = Param::new(1.0, -10.0, 10.0, true);
        p.set_curve(vec![0.0, 2.0, 4.0], 1.0, 2.0, 0.0).unwrap();
        assert_eq!(p.value_now(0.5), 1.0);
        assert!((p.value_now(1.5) - 1.0).abs() < 1e-9);
        assert_eq!(p.value_now(5.0), 4.0);
        p.cancel_and_hold(2.0, 0.0);
        assert!((p.value_now(5.0) - 2.0).abs() < 1e-9);
        assert!(p.set_value_at(1.0, 1.5, 0.0).is_err());
        // After hold_end (2.0), new events must be allowed even within the original duration [1.0, 3.0).
        assert!(p.set_value_at(3.0, 2.5, 0.0).is_ok());
    }

    #[test]
    fn curve_conflict_boundaries_and_hold_before_ramp() {
        let mut p = Param::new(0.0, -10.0, 10.0, true);
        p.set_curve(vec![0.0, 4.0], 1.0, 2.0, 0.0).unwrap();
        // Overlapping curves in every configuration must fail.
        assert_eq!(p.set_curve(vec![0.0, 1.0], 1.0, 2.0, 0.0), Err(ParamError::Overlap));
        assert_eq!(p.set_curve(vec![0.0, 1.0], 0.5, 1.0, 0.0), Err(ParamError::Overlap));
        assert_eq!(p.set_curve(vec![0.0, 1.0], 2.5, 1.0, 0.0), Err(ParamError::Overlap));
        assert_eq!(p.set_curve(vec![0.0, 1.0], 0.5, 3.0, 0.0), Err(ParamError::Overlap));
        // Event at exact end of curve is allowed.
        p.ramp(8.0, 5.0, 0.0, false).unwrap();
        // Cancel and hold mid-curve (at 2.0) must shorten curve to 2.0 and drop the following ramp.
        p.cancel_and_hold(2.0, 0.0);
        assert!((p.value_now(2.0) - 2.0).abs() < 1e-9);
        assert!((p.value_now(4.0) - 2.0).abs() < 1e-9);
        assert!(p.set_value_at(5.0, 2.0, 0.0).is_ok());
    }

    #[test]
    fn cancel_and_hold_set_target_and_nominal_clamping() {
        let mut p = Param::new(1.0, 0.0, 2.0, true);
        p.set_target(0.0, 0.0, 1.0, 0.0).unwrap();
        p.cancel_and_hold(1.0, 0.0);
        let expected = ((-1.0f64).exp() as f32) as f64;
        assert!((p.value_now(1.0) - expected).abs() < 1e-9);
        assert!((p.value_now(5.0) - expected).abs() < 1e-9);

        // Nominal range clamping on compute() for both current and buf (a-rate and k-rate).
        let mut k = Param::new(0.5, 0.0, 1.0, false);
        k.set_value_at(5.0, 0.0, 0.0).unwrap();
        k.compute(0, 48000.0, None);
        assert_eq!(k.current, 1.0);
        assert!(k.buf.iter().all(|&x| x == 1.0));
        k.set_value_at(-3.0, 0.0, 0.0).unwrap();
        k.compute(0, 48000.0, None);
        assert_eq!(k.current, 0.0);
        assert!(k.buf.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn cancel_and_hold_at_curve_start_and_constant_quantum_detection() {
        let mut p = Param::new(0.0, -10.0, 10.0, true);
        p.set_value_at(0.5, 0.0, 0.0).unwrap();
        p.set_curve(vec![-1.0, 1.0], 0.25, 0.1, 0.0).unwrap();
        // Cancelling at exact curve start removes the curve and keeps 0.5.
        p.cancel_and_hold(0.25, 0.0);
        assert_eq!(p.value_now(0.25), 0.5);
        assert_eq!(p.value_now(0.30), 0.5);

        // Future event in a later quantum keeps current quantum constant.
        let mut q = Param::new(0.0, -10.0, 10.0, true);
        let sr = 16384.0;
        let qdur = QUANTUM as f64 / sr;
        q.set_value_at(1.0, qdur, qdur).unwrap();
        q.set_value_at(0.0, 2.0 * qdur, qdur).unwrap();
        q.ramp(1.0, 3.5 * qdur, qdur, false).unwrap();
        q.compute(QUANTUM as u64, sr, None);
        assert!(q.constant, "quantum 1 should be detected as constant");
        assert!(q.buf.iter().all(|&x| x == 1.0));
        q.compute(2 * QUANTUM as u64, sr, None);
        assert!(!q.constant, "quantum 2 ramp should not be constant");
    }
}
