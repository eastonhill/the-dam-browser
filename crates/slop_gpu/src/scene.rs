//! API-independent scene, instanced primitive batches and render-pass graph.
//!
//! All colours are stored as `[f32; 4]` (straight or premultiplied as noted)
//! so the data model is ready for linear blending and wide-gamut (`display-p3`)
//! outputs without breaking the scene interface.

use crate::backend::{TargetId, TextureId};
use crate::clip::{RoundedClip, ScissorRect};
use crate::spatial::{Mat4, SpatialId};

/// Linear-ready 4-component float colour (`0.0..=1.0`, extended range permitted).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
#[repr(C)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const TRANSPARENT: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
    pub const WHITE: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
    pub const BLACK: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 };

    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Color { r, g, b, a }
    }

    pub fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Color {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        }
    }

    /// Build from SlopBrowse's packed `0x00RRGGBB` and `0..=255` alpha.
    pub fn from_rgb_u32(rgb: u32, alpha: u8) -> Self {
        Self::from_rgba8(((rgb >> 16) & 0xff) as u8, ((rgb >> 8) & 0xff) as u8, (rgb & 0xff) as u8, alpha)
    }

    /// Convert to premultiplied `[r*a, g*a, b*a, a]`.
    pub fn premul(self) -> [f32; 4] {
        [self.r * self.a, self.g * self.a, self.b * self.a, self.a]
    }
}

/// Instanced filled rectangle / rounded rectangle (evaluated via analytical SDF).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct RectInstance {
    /// Device-space rectangle `[x, y, w, h]` in the node's spatial frame.
    pub rect: [f32; 4],
    /// Corner radii `[tl, tr, br, bl]`.
    pub radii: [f32; 4],
    /// Premultiplied RGBA colour.
    pub color: [f32; 4],
    /// Rounded SDF clip rect `[x, y, w, h]` in target device coordinates.
    pub clip_rect: [f32; 4],
    /// Rounded SDF clip radii `[tl, tr, br, bl]`.
    pub clip_radii: [f32; 4],
    pub spatial_id: u32,
}

/// Instanced CSS border (supports uniform/rounded borders AND 4-colour
/// trapezoidal miter joins such as CSS triangles).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct BorderInstance {
    pub rect: [f32; 4],
    pub radii: [f32; 4],
    /// Border widths `[top, right, bottom, left]`.
    pub widths: [f32; 4],
    /// Premultiplied RGBA per side `[top, right, bottom, left]`.
    pub colors: [[f32; 4]; 4],
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
    pub spatial_id: u32,
}

/// Instanced outer `box-shadow` evaluated analytically via Evan Wallace's
/// Gaussian `erf` approximation (masked outside the box's rounded border).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ShadowInstance {
    /// The casting element's border box `[x, y, w, h]`.
    pub box_rect: [f32; 4],
    /// Element border radii `[tl, tr, br, bl]`.
    pub radii: [f32; 4],
    /// `[dx, dy, blur_sigma, spread]` in device pixels.
    pub params: [f32; 4],
    /// Premultiplied shadow RGBA colour.
    pub color: [f32; 4],
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
    pub spatial_id: u32,
}

/// Gradient geometry kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum GradientKind {
    Linear = 0,
    Radial = 1,
    Conic = 2,
}

/// Premultiplied colour stop along a gradient line (`pos` in normalised `0..=1`
/// or CSS units matching `line_length`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct GradientStop {
    pub pos: f32,
    pub color: [f32; 4],
}

/// Instanced CSS linear or radial gradient.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct GradientInstance {
    pub rect: [f32; 4],
    pub radii: [f32; 4],
    /// Linear: `[start_x, start_y, dir_x, dir_y]` in local rect space.
    /// Radial: `[center_x, center_y, rx, ry]` in local rect space.
    pub geom: [f32; 4],
    /// `[line_length, repeating (0 or 1), stop_start_index, stop_count]`.
    pub meta: [f32; 4],
    /// Overall opacity multiplier (`0.0..=1.0`).
    pub alpha: f32,
    pub kind: u32,
    pub spatial_id: u32,
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
}

/// Instanced glyph quad referencing either the `R8` mask atlas (`is_color = 0`)
/// or the `RGBA8` colour-emoji atlas (`is_color = 1`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct GlyphInstance {
    /// Snapped device-pixel quad `[x, y, w, h]`.
    pub rect: [f32; 4],
    /// Normalised `[u0, v0, u1, v1]` in the glyph atlas.
    pub uv: [f32; 4],
    /// Premultiplied RGBA colour (for `is_color == 1`, only `color[3]` = alpha is used).
    pub color: [f32; 4],
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
    pub spatial_id: u32,
    pub is_color: u32,
}

/// Instanced textured image quad (RGBA image, SVG, `<canvas>`, live `<iframe>`,
/// or future WebGL / external texture), with optional rounded-corner SDF clip
/// and optional `mask-image` alpha texture.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ImageInstance {
    pub rect: [f32; 4],
    pub uv: [f32; 4],
    pub radii: [f32; 4],
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
    pub alpha: f32,
    pub spatial_id: u32,
    /// Optional tint when drawing a single-channel/alpha mask colour fill.
    /// If `tint_mode == 1`, the texture's alpha channel is tinted with `tint_color`.
    pub tint_color: [f32; 4],
    pub tint_mode: u32,
}

/// 3-plane YUV 4:2:0 video quad (BT.601 or BT.709 matrix in fragment shader).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct YuvInstance {
    pub rect: [f32; 4],
    pub uv: [f32; 4],
    pub radii: [f32; 4],
    pub clip_rect: [f32; 4],
    pub clip_radii: [f32; 4],
    pub alpha: f32,
    pub spatial_id: u32,
    /// `0` = BT.601 (limited range, matching `media::yuv420_to_image`), `1` = BT.709.
    pub color_space: u32,
}

/// Separable CSS `mix-blend-mode` compositing functions (W3C Compositing &
/// Blending Level 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendMode {
    #[default]
    Normal = 0,
    Multiply = 1,
    Screen = 2,
    Overlay = 3,
    Darken = 4,
    Lighten = 5,
    Difference = 6,
    Exclusion = 7,
    HardLight = 8,
    ColorDodge = 9,
    ColorBurn = 10,
    SoftLight = 11,
}

/// Optional CSS `filter` and `mix-blend-mode` parameters applied when
/// compositing an offscreen target.
#[derive(Clone, Copy, Debug)]
pub struct LayerFilter {
    /// 3×4 colour matrix (`row0..row2`: `[r, g, b, offset]`) + filter opacity.
    pub color_matrix: Option<([f32; 12], f32)>,
    /// Group opacity multiplier (`0.0..=1.0`, default `1.0`).
    pub opacity: f32,
    /// Gaussian blur standard deviation in device pixels (`0.0` = none).
    pub blur_sigma: f32,
    /// `filter: drop-shadow(dx, dy, blur, color)` in device pixels.
    pub drop_shadow: Option<(f32, f32, f32, Color)>,
    /// `mix-blend-mode` applied against the destination backdrop.
    pub blend_mode: BlendMode,
    /// Optional `R8` coverage mask texture matching the offscreen target's size
    /// (e.g. for `clip-path: polygon(...)`).
    pub mask_texture: Option<TextureId>,
}

impl Default for LayerFilter {
    fn default() -> Self {
        LayerFilter {
            color_matrix: None,
            opacity: 1.0,
            blur_sigma: 0.0,
            drop_shadow: None,
            blend_mode: BlendMode::Normal,
            mask_texture: None,
        }
    }
}

/// A single batched draw operation inside a [`RenderPass`].
#[derive(Clone, Debug)]
pub enum DrawOp {
    Rects {
        scissor: ScissorRect,
        instances: Vec<RectInstance>,
    },
    Borders {
        scissor: ScissorRect,
        instances: Vec<BorderInstance>,
    },
    Shadows {
        scissor: ScissorRect,
        instances: Vec<ShadowInstance>,
    },
    Gradients {
        scissor: ScissorRect,
        instances: Vec<GradientInstance>,
    },
    Glyphs {
        scissor: ScissorRect,
        atlas: TextureId,
        is_color: bool,
        nearest: bool,
        instances: Vec<GlyphInstance>,
    },
    Images {
        scissor: ScissorRect,
        texture: TextureId,
        mask_texture: Option<(TextureId, [f32; 4])>,
        nearest: bool,
        instances: Vec<ImageInstance>,
    },
    YuvVideo {
        scissor: ScissorRect,
        y: TextureId,
        u: TextureId,
        v: TextureId,
        is_nv12: bool,
        instance: YuvInstance,
    },
    /// Blur and/or colour-filter the pixels already drawn in the current target
    /// inside `rect` (`backdrop-filter: blur(sigma) saturate(...) brightness(...)`).
    BackdropBlur {
        scissor: ScissorRect,
        rect: [f32; 4],
        sigma: f32,
        color_matrix: Option<([f32; 12], f32)>,
        radii: [f32; 4],
    },
    /// Composite a previously rendered offscreen [`TargetId`] onto the current
    /// target through an optional transform, blur, drop-shadow and colour matrix.
    CompositeTarget {
        scissor: ScissorRect,
        source: TargetId,
        /// Source target size in device pixels.
        source_size: (u32, u32),
        /// Placement rectangle `[x, y, w, h]` of the offscreen target before `transform`.
        source_origin: [f32; 2],
        /// 4×4 transform applied about `source_origin` (in target device space).
        transform: Mat4,
        filter: LayerFilter,
        clip: RoundedClip,
    },
}

impl DrawOp {
    pub fn instance_count(&self) -> u32 {
        match self {
            DrawOp::Rects { instances, .. } => instances.len() as u32,
            DrawOp::Borders { instances, .. } => instances.len() as u32,
            DrawOp::Shadows { instances, .. } => instances.len() as u32,
            DrawOp::Gradients { instances, .. } => instances.len() as u32,
            DrawOp::Glyphs { instances, .. } => instances.len() as u32,
            DrawOp::Images { instances, .. } => instances.len() as u32,
            DrawOp::YuvVideo { .. } | DrawOp::BackdropBlur { .. } | DrawOp::CompositeTarget { .. } => 1,
        }
    }
}

/// Which surface a [`RenderPass`] renders into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassTarget {
    /// The primary window swapchain or headless output FBO.
    Surface,
    /// An offscreen premultiplied RGBA8 target.
    Offscreen(TargetId),
}

/// Initial action on the target colour attachment when a render pass starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoadOp {
    Clear(Color),
    Load,
}

/// One explicit render pass executed by [`GpuBackend::submit_frame`].
#[derive(Clone, Debug)]
pub struct RenderPass {
    pub target: PassTarget,
    pub width: u32,
    pub height: u32,
    pub load: LoadOp,
    pub ops: Vec<DrawOp>,
}

impl RenderPass {
    pub fn new(target: PassTarget, width: u32, height: u32, load: LoadOp) -> Self {
        RenderPass { target, width, height, load, ops: Vec::new() }
    }

    /// Push a rect instance, automatically coalescing into the previous batch
    /// when the scissor rect matches.
    pub fn push_rect(&mut self, scissor: ScissorRect, inst: RectInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Rects { scissor: s, instances }) = self.ops.last_mut()
            && *s == scissor
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Rects { scissor, instances: vec![inst] });
    }

    pub fn push_border(&mut self, scissor: ScissorRect, inst: BorderInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Borders { scissor: s, instances }) = self.ops.last_mut()
            && *s == scissor
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Borders { scissor, instances: vec![inst] });
    }

    pub fn push_shadow(&mut self, scissor: ScissorRect, inst: ShadowInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Shadows { scissor: s, instances }) = self.ops.last_mut()
            && *s == scissor
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Shadows { scissor, instances: vec![inst] });
    }

    pub fn push_gradient(&mut self, scissor: ScissorRect, inst: GradientInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Gradients { scissor: s, instances }) = self.ops.last_mut()
            && *s == scissor
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Gradients { scissor, instances: vec![inst] });
    }

    pub fn push_glyph(&mut self, scissor: ScissorRect, atlas: TextureId, is_color: bool, nearest: bool, inst: GlyphInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Glyphs { scissor: s, atlas: a, is_color: ic, nearest: nr, instances }) = self.ops.last_mut()
            && *s == scissor
            && *a == atlas
            && *ic == is_color
            && *nr == nearest
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Glyphs { scissor, atlas, is_color, nearest, instances: vec![inst] });
    }

    pub fn push_image(&mut self, scissor: ScissorRect, texture: TextureId, mask_texture: Option<(TextureId, [f32; 4])>, nearest: bool, inst: ImageInstance) {
        if scissor.is_empty() {
            return;
        }
        if let Some(DrawOp::Images { scissor: s, texture: t, mask_texture: m, nearest: nr, instances }) = self.ops.last_mut()
            && *s == scissor
            && *t == texture
            && *m == mask_texture
            && *nr == nearest
        {
            instances.push(inst);
            return;
        }
        self.ops.push(DrawOp::Images { scissor, texture, mask_texture, nearest, instances: vec![inst] });
    }
}

/// A complete frame ready to be submitted to a [`GpuBackend`].
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Resolved world matrices indexed by [`SpatialId`].
    pub spatials: Vec<Mat4>,
    /// Flat gradient stop table indexed by `GradientInstance::meta[2..4]`.
    pub gradient_stops: Vec<GradientStop>,
    /// Render passes executed in order (offscreen child passes precede the
    /// parent pass that composites them).
    pub passes: Vec<RenderPass>,
}

impl Frame {
    pub fn new(width: u32, height: u32) -> Self {
        Frame {
            width,
            height,
            spatials: vec![Mat4::IDENTITY],
            gradient_stops: Vec::new(),
            passes: Vec::new(),
        }
    }

    /// Append gradient stops to the frame table and return `(start_index, count)`.
    pub fn push_gradient_stops(&mut self, stops: &[GradientStop]) -> (u32, u32) {
        let start = self.gradient_stops.len() as u32;
        self.gradient_stops.extend_from_slice(stops);
        (start, stops.len() as u32)
    }
}

/// Convenience helper for building a single pass's instanced primitives with
/// an explicit [`SpatialId`] and [`RoundedClip`].
pub fn rect_instance(rect: [f32; 4], radii: [f32; 4], color: Color, clip: RoundedClip, spatial: SpatialId) -> RectInstance {
    RectInstance {
        rect,
        radii,
        color: color.premul(),
        clip_rect: clip.rect,
        clip_radii: clip.radii,
        spatial_id: spatial.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_pass_coalesces_adjacent_matching_batches() {
        let sc = ScissorRect::new(0, 0, 800, 600);
        let mut pass = RenderPass::new(PassTarget::Surface, 800, 600, LoadOp::Clear(Color::WHITE));
        let r = rect_instance([0.0, 0.0, 10.0, 10.0], [0.0; 4], Color::BLACK, RoundedClip::NONE, SpatialId(0));
        pass.push_rect(sc, r);
        pass.push_rect(sc, r);
        pass.push_rect(sc, r);
        assert_eq!(pass.ops.len(), 1);
        assert_eq!(pass.ops[0].instance_count(), 3);

        // Changing scissor starts a new batch.
        pass.push_rect(ScissorRect::new(10, 10, 100, 100), r);
        assert_eq!(pass.ops.len(), 2);
    }
}
