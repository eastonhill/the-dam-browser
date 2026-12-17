//! Spatial transform tree (`Mat4`) with scroll, sticky, fixed and CSS
//! transform nodes.
//!
//! Coordinates stay viewport-relative on the GPU: `scroll_y` is subtracted in
//! `f64` on the CPU before building the `f32` matrices, avoiding precision
//! jitter on very tall pages.

/// Column-major 4×4 matrix (`m[col * 4 + row]`), ready for GPU upload.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct Mat4(pub [f32; 16]);

impl Mat4 {
    pub const IDENTITY: Mat4 = Mat4([
        1.0, 0.0, 0.0, 0.0, // col 0
        0.0, 1.0, 0.0, 0.0, // col 1
        0.0, 0.0, 1.0, 0.0, // col 2
        0.0, 0.0, 0.0, 1.0, // col 3
    ]);

    pub const fn translation(tx: f32, ty: f32, tz: f32) -> Self {
        Mat4([
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            tx, ty, tz, 1.0,
        ])
    }

    pub const fn scale(sx: f32, sy: f32, sz: f32) -> Self {
        Mat4([
            sx, 0.0, 0.0, 0.0,
            0.0, sy, 0.0, 0.0,
            0.0, 0.0, sz, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ])
    }

    /// 2D affine matrix `[a, b, c, d]` mapping `(x, y)` relative to `origin`
    /// to `(a*x + c*y, b*x + d*y)`.
    pub fn from_2d_around(matrix: [f32; 4], origin: [f32; 2]) -> Self {
        let [a, b, c, d] = matrix;
        let [ox, oy] = origin;
        let tx = ox - (a * ox + c * oy);
        let ty = oy - (b * ox + d * oy);
        Mat4([
            a, b, 0.0, 0.0,
            c, d, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            tx, ty, 0.0, 1.0,
        ])
    }

    /// 3D CSS transform (column-major 4×4 in CSS px) applied about `origin`
    /// (in device px), scaled by `scale` for HiDPI.
    pub fn from_3d_around(mut m: [f32; 16], origin: [f32; 2], scale: f32) -> Self {
        let s = scale.max(1e-4);
        m[12] *= s;
        m[13] *= s;
        m[14] *= s;
        m[3] /= s;
        m[7] /= s;
        m[11] /= s;
        let [ox, oy] = origin;
        Mat4::translation(ox, oy, 0.0)
            .mul(Mat4(m))
            .mul(Mat4::translation(-ox, -oy, 0.0))
    }

    /// Top-left-origin orthographic projection from `[0..w] × [0..h]` to
    /// clip space `[-1..1] × [1..-1]` (OpenGL/Vulkan NDC with Y down), with a
    /// generous Z range `[-10000..10000]` px so CSS 3D transforms never clip.
    pub fn ortho_top_left(width: f32, height: f32) -> Self {
        let sx = if width > 0.0 { 2.0 / width } else { 0.0 };
        let sy = if height > 0.0 { -2.0 / height } else { 0.0 };
        Mat4([
            sx, 0.0, 0.0, 0.0,
            0.0, sy, 0.0, 0.0,
            0.0, 0.0, -1.0 / 10000.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ])
    }

    /// Matrix multiplication `self * rhs`.
    #[allow(clippy::should_implement_trait)]
    pub fn mul(self, rhs: Mat4) -> Mat4 {
        let a = &self.0;
        let b = &rhs.0;
        let mut out = [0.0f32; 16];
        for col in 0..4 {
            for row in 0..4 {
                out[col * 4 + row] = a[row] * b[col * 4]
                    + a[4 + row] * b[col * 4 + 1]
                    + a[8 + row] * b[col * 4 + 2]
                    + a[12 + row] * b[col * 4 + 3];
            }
        }
        Mat4(out)
    }

    /// Transform a 2D point `(x, y, 0, 1)` and return `(x', y')` after
    /// perspective divide.
    pub fn transform_point(self, x: f32, y: f32) -> [f32; 2] {
        let m = &self.0;
        let rx = m[0] * x + m[4] * y + m[12];
        let ry = m[1] * x + m[5] * y + m[13];
        let rw = m[3] * x + m[7] * y + m[15];
        if rw.abs() > 1e-6 && (rw - 1.0).abs() > 1e-6 {
            [rx / rw, ry / rw]
        } else {
            [rx, ry]
        }
    }

    /// True if this matrix is a pure 2D translation (no rotation, skew, scale or perspective).
    pub fn is_pure_translation(&self) -> bool {
        let m = &self.0;
        (m[0] - 1.0).abs() < 1e-5
            && m[1].abs() < 1e-5
            && m[2].abs() < 1e-5
            && m[3].abs() < 1e-5
            && m[4].abs() < 1e-5
            && (m[5] - 1.0).abs() < 1e-5
            && m[6].abs() < 1e-5
            && m[7].abs() < 1e-5
            && m[14].abs() < 1e-5
            && (m[15] - 1.0).abs() < 1e-5
    }
}

/// Index into a [`SpatialTree`]. `SpatialId(0)` is always the root (identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct SpatialId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpatialKind {
    /// Fixed relative to its parent (no scroll offset).
    Identity,
    /// Fixed offset in device pixels.
    Offset { dx: f64, dy: f64 },
    /// Vertical page scroll root: translates by `(0, top_px - scroll_y * scale)`.
    PageScroll { top_px: f64, scale: f64 },
    /// `position: sticky` box inside a scrolled page (coordinates in CSS px).
    Sticky { y: f64, height: f64, top: f64, limit: f64, scale: f64 },
    /// Arbitrary 4×4 transform (covers CSS 2D and 3D transforms).
    Transform(Mat4),
}

#[derive(Clone, Copy, Debug)]
struct SpatialNode {
    parent: Option<SpatialId>,
    kind: SpatialKind,
}

/// Tree of spatial coordinate frames. Resolving produces a flat `Vec<Mat4>`
/// indexed by [`SpatialId`], so changing `scroll_y` or an animated transform
/// only updates the resolved matrix table without rebuilding primitives.
#[derive(Clone, Debug)]
pub struct SpatialTree {
    nodes: Vec<SpatialNode>,
}

impl Default for SpatialTree {
    fn default() -> Self {
        Self::new()
    }
}

impl SpatialTree {
    pub fn new() -> Self {
        SpatialTree {
            nodes: vec![SpatialNode { parent: None, kind: SpatialKind::Identity }],
        }
    }

    pub fn clear(&mut self) {
        self.nodes.truncate(1);
    }

    pub fn root(&self) -> SpatialId {
        SpatialId(0)
    }

    pub fn push(&mut self, parent: SpatialId, kind: SpatialKind) -> SpatialId {
        let id = SpatialId(self.nodes.len() as u32);
        self.nodes.push(SpatialNode { parent: Some(parent), kind });
        id
    }

    /// Update an existing node's kind in place (for compositor-driven
    /// animations or scroll updates without rebuilding the scene).
    pub fn set_kind(&mut self, id: SpatialId, kind: SpatialKind) {
        if let Some(n) = self.nodes.get_mut(id.0 as usize) {
            n.kind = kind;
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Resolve every spatial node to its world (viewport-relative device-pixel)
    /// matrix for the given `scroll_y` (in CSS pixels).
    pub fn resolve(&self, scroll_y: f64) -> Vec<Mat4> {
        let mut out: Vec<Mat4> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let local = match node.kind {
                SpatialKind::Identity => Mat4::IDENTITY,
                SpatialKind::Offset { dx, dy } => Mat4::translation(dx as f32, dy as f32, 0.0),
                SpatialKind::PageScroll { top_px, scale } => {
                    let ty = top_px - scroll_y * scale;
                    Mat4::translation(0.0, ty as f32, 0.0)
                }
                SpatialKind::Sticky { y, height, top, limit, scale } => {
                    let room = (limit - (y + height)).max(0.0);
                    let dy = (scroll_y + top - y).clamp(0.0, room);
                    Mat4::translation(0.0, (dy * scale) as f32, 0.0)
                }
                SpatialKind::Transform(m) => m,
            };
            let world = match node.parent {
                Some(p) => out[p.0 as usize].mul(local),
                None => local,
            };
            out.push(world);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mat4_ortho_and_translation() {
        let proj = Mat4::ortho_top_left(800.0, 600.0);
        let tl = proj.transform_point(0.0, 0.0);
        let br = proj.transform_point(800.0, 600.0);
        let mid = proj.transform_point(400.0, 300.0);
        assert!((tl[0] + 1.0).abs() < 1e-5 && (tl[1] - 1.0).abs() < 1e-5, "{tl:?}");
        assert!((br[0] - 1.0).abs() < 1e-5 && (br[1] + 1.0).abs() < 1e-5, "{br:?}");
        assert!(mid[0].abs() < 1e-5 && mid[1].abs() < 1e-5, "{mid:?}");
    }

    #[test]
    fn spatial_scroll_and_sticky() {
        let mut tree = SpatialTree::new();
        let scroll = tree.push(tree.root(), SpatialKind::PageScroll { top_px: 74.0, scale: 2.0 });
        let sticky = tree.push(scroll, SpatialKind::Sticky { y: 100.0, height: 40.0, top: 10.0, limit: 300.0, scale: 2.0 });
        // At scroll_y = 0, sticky hasn't stuck yet: y_world = 74 + 0 = 74.
        let m0 = tree.resolve(0.0);
        assert!((m0[scroll.0 as usize].transform_point(0.0, 200.0)[1] - 274.0).abs() < 1e-3);
        assert!((m0[sticky.0 as usize].transform_point(0.0, 200.0)[1] - 274.0).abs() < 1e-3);
        // At scroll_y = 150, sticky moves down by (150 + 10 - 100) = 60 CSS px = 120 device px.
        // Net offset for a point at device y = 200 (CSS 100): 74 - 300 + 120 + 200 = 94 (74 + 10*2).
        let m1 = tree.resolve(150.0);
        assert!((m1[sticky.0 as usize].transform_point(0.0, 200.0)[1] - 94.0).abs() < 1e-3);
        // At scroll_y = 500, sticky clamps at limit - (y + h) = 160 CSS px = 320 device px.
        let m2 = tree.resolve(500.0);
        assert!((m2[sticky.0 as usize].transform_point(0.0, 200.0)[1] - (74.0 - 1000.0 + 320.0 + 200.0)).abs() < 1e-3);
    }

    #[test]
    fn from_2d_around_rotates_about_origin() {
        // 90 deg rotation around (100, 100): [0, 1, -1, 0].
        let m = Mat4::from_2d_around([0.0, 1.0, -1.0, 0.0], [100.0, 100.0]);
        let p0 = m.transform_point(100.0, 100.0);
        let p1 = m.transform_point(110.0, 100.0);
        assert!((p0[0] - 100.0).abs() < 1e-4 && (p0[1] - 100.0).abs() < 1e-4);
        assert!((p1[0] - 100.0).abs() < 1e-4 && (p1[1] - 110.0).abs() < 1e-4);
    }
}
