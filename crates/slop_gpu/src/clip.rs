//! Clip stack supporting both hardware axis-aligned scissor rectangles and
//! analytical rounded-rectangle SDF clips in the fragment shader.

/// Device-pixel axis-aligned rectangle `[x, y, width, height]` (top-left origin).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ScissorRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ScissorRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        ScissorRect { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn intersect(self, other: ScissorRect) -> ScissorRect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x.saturating_add(self.w)).min(other.x.saturating_add(other.w));
        let y1 = (self.y.saturating_add(self.h)).min(other.y.saturating_add(other.h));
        ScissorRect {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0),
            h: (y1 - y0).max(0),
        }
    }

    pub fn to_f32_array(self) -> [f32; 4] {
        [self.x as f32, self.y as f32, self.w as f32, self.h as f32]
    }
}

/// Analytical rounded-rectangle clip evaluated per pixel in the fragment
/// shader. When `radii == [0.0; 4]`, no rounded corner masking is needed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundedClip {
    /// Device-pixel bounding box `[x, y, w, h]`.
    pub rect: [f32; 4],
    /// Corner radii `[top-left, top-right, bottom-right, bottom-left]` in device pixels.
    pub radii: [f32; 4],
}

impl RoundedClip {
    pub const NONE: RoundedClip = RoundedClip {
        rect: [-1e6, -1e6, 2e6, 2e6],
        radii: [0.0; 4],
    };

    /// An analytical elliptical clip inscribed in `rect` (`clip-path: ellipse()`).
    pub const fn ellipse(rect: [f32; 4]) -> RoundedClip {
        RoundedClip { rect, radii: [-1.0, 0.0, 0.0, 0.0] }
    }

    pub fn is_rounded(&self) -> bool {
        self.radii[0] < 0.0 || self.radii.iter().any(|&r| r > 0.0)
    }
}

/// Combined clip state active for a draw call: an integer hardware scissor
/// plus an optional rounded-rectangle SDF clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipState {
    pub scissor: ScissorRect,
    pub rounded: RoundedClip,
}

/// Stack of clips managed while translating a display list.
#[derive(Clone, Debug)]
pub struct ClipStack {
    base: ClipState,
    stack: Vec<ClipState>,
}

impl ClipStack {
    pub fn new(viewport: ScissorRect) -> Self {
        ClipStack {
            base: ClipState { scissor: viewport, rounded: RoundedClip::NONE },
            stack: Vec::new(),
        }
    }

    pub fn current(&self) -> ClipState {
        self.stack.last().copied().unwrap_or(self.base)
    }

    pub fn scissor(&self) -> ScissorRect {
        self.current().scissor
    }

    pub fn push_rect(&mut self, rect: ScissorRect) {
        let cur = self.current();
        self.stack.push(ClipState {
            scissor: cur.scissor.intersect(rect),
            rounded: cur.rounded,
        });
    }

    pub fn push_rounded(&mut self, rect: [f32; 4], radii: [f32; 4]) {
        let cur = self.current();
        let sc = ScissorRect::new(
            rect[0].floor() as i32,
            rect[1].floor() as i32,
            rect[2].ceil().max(0.0) as i32,
            rect[3].ceil().max(0.0) as i32,
        );
        self.stack.push(ClipState {
            scissor: cur.scissor.intersect(sc),
            rounded: if radii[0] < 0.0 || radii.iter().any(|&r| r > 0.0) {
                RoundedClip { rect, radii }
            } else {
                cur.rounded
            },
        });
    }

    pub fn pop(&mut self) {
        self.stack.pop();
    }

    pub fn reset(&mut self, viewport: ScissorRect) {
        self.base = ClipState { scissor: viewport, rounded: RoundedClip::NONE };
        self.stack.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_stack_intersects_and_pops() {
        let mut stack = ClipStack::new(ScissorRect::new(0, 0, 800, 600));
        stack.push_rect(ScissorRect::new(100, 50, 300, 200));
        assert_eq!(stack.scissor(), ScissorRect::new(100, 50, 300, 200));
        stack.push_rect(ScissorRect::new(200, 100, 500, 500));
        assert_eq!(stack.scissor(), ScissorRect::new(200, 100, 200, 150));
        stack.pop();
        assert_eq!(stack.scissor(), ScissorRect::new(100, 50, 300, 200));
        stack.pop();
        assert_eq!(stack.scissor(), ScissorRect::new(0, 0, 800, 600));
    }

    #[test]
    fn disjoint_intersection_is_empty() {
        let a = ScissorRect::new(0, 0, 100, 100);
        let b = ScissorRect::new(200, 200, 50, 50);
        assert!(a.intersect(b).is_empty());
    }
}
