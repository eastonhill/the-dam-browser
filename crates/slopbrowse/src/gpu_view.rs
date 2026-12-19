//! GPU page painter and window presenter for SlopBrowse, built on `slop_gpu`.
//!
//! Translates `slop_layout::DisplayItem` lists into batched, instanced GPU
//! render passes (SDF rects/borders/shadows, shader gradients, glyph atlas,
//! hardware-scaled images & YUV420 video, offscreen FBO transforms/filters,
//! Gaussian backdrop blur).
//!
//! For pages without offscreen transforms, the translated page scene is cached
//! in [`CachedPageScene`] using `slop_gpu::SpatialTree`: scrolling only
//! re-resolves spatial matrices and scissor offsets on the CPU (zero display-
//! list traversal, zero glyph shaping, zero gradient fixup).

use crate::view::{self, PageImages, Picture, TOOLBAR_HEIGHT, ToolbarState};
use slop_gfx::{Canvas, FontLibrary, PlacedGlyphKind};
use slop_gpu::{
    BlendMode, BorderInstance, Color, DrawOp, Frame, FrameStats, GlyphInstance, GlyphKey, GpuRenderer, GradientInstance, GradientKind, GradientStop,
    ImageInstance, LayerFilter, LoadOp, Mat4, NativeWindow, PassTarget, RenderPass, RoundedClip, ScissorRect, ShadowInstance,
    SpatialId, SpatialKind, SpatialTree, TargetId, TextureId, TextureKey, YuvInstance, rect_instance,
};
use slop_html::NodeId;
use slop_layout::{DisplayItem, LayoutResult, MaskFill, Transform};
use slop_style::{Color as CssColor, ColorStop, Gradient, GradientAngle, Length, RadialSize};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Extract a [`NativeWindow`] from a `winit` window without adding any crates.
pub fn native_window_from_winit(window: &winit::window::Window) -> Option<NativeWindow> {
    use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    let dpy = window.display_handle().ok()?.as_raw();
    let win = window.window_handle().ok()?.as_raw();
    match (dpy, win) {
        (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w)) => Some(NativeWindow::X11 {
            display: d.display.map_or(core::ptr::null_mut(), |p| p.as_ptr()),
            window: w.window as u64,
        }),
        (RawDisplayHandle::Xcb(_), RawWindowHandle::Xcb(w)) => Some(NativeWindow::X11 {
            display: core::ptr::null_mut(),
            window: w.window.get() as u64,
        }),
        (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => Some(NativeWindow::Wayland {
            display: d.display.as_ptr(),
            surface: w.surface.as_ptr(),
        }),
        (_, RawWindowHandle::Win32(w)) => Some(NativeWindow::Win32 {
            hwnd: w.hwnd.get() as *mut core::ffi::c_void,
        }),
        _ => None,
    }
}

/// Key identifying a cached page scene (everything except `scroll_y`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SceneKey {
    items_ptr: usize,
    item_count: usize,
    height_bits: u32,
    page_scale_bits: u32,
    left_px: i32,
    top_px: i32,
    images_gen: u64,
    mask_atlas_gen: u64,
    color_atlas_gen: u64,
}

/// Maximum display-item count eligible for [`CachedPageScene`].
const MAX_CACHED_SCENE_ITEMS: usize = 32_000;
/// Maximum VRAM retained for persistent cached offscreen layers inside a
/// [`CachedPageScene`] (24 MiB); layers beyond this budget render on demand
/// into pooled FBOs and release immediately after `render()`.
const MAX_CACHED_LAYER_BYTES: usize = 24 * 1024 * 1024;

/// What a [`CachedOp`] emits into a render pass.
enum CachedOpKind {
    Draw(DrawOp),
    /// Composite `CachedPageScene::offscreen_layers[idx]` onto the current pass.
    CompositeLayer(usize),
}

/// Baked clip state for a [`CachedOp`]: axis-aligned scissor rect plus an
/// optional analytical rounded-rect SDF clip (for `overflow: hidden` + `border-radius`).
#[derive(Clone, Copy, PartialEq)]
struct BakedClip {
    scissor: (SpatialId, [f32; 4]),
    rounded: Option<(SpatialId, [f32; 4], [f32; 4])>,
}

/// A batched [`DrawOp`] (or offscreen layer composite) together with the spatial
/// node, local Y bounds and local clip rect needed to cull and recompute its
/// viewport scissor and analytical rounded clip cheaply on scroll.
struct CachedOp {
    kind: CachedOpKind,
    /// Spatial node governing this batch's vertical bounds (for off-screen culling).
    bounds_spatial: SpatialId,
    /// Local Y range `(min_y, max_y)` in `bounds_spatial`'s coordinates.
    y_bounds: (f32, f32),
    /// Optional baked scissor + analytical rounded clip in spatial-local coords.
    local_clip: Option<BakedClip>,
    /// For `BackdropBlur`, the local rect in `clip_spatial`'s coordinates.
    backdrop_local: Option<(SpatialId, [f32; 4])>,
}

/// Pre-baked offscreen layer (`filter`, `blur`, `drop-shadow`, clipped/nested
/// `PushTransform`, or animated opacity/transform layer) inside a
/// [`CachedPageScene`]. Rendered lazily into a persistent FBO the first time
/// it enters the viewport, then composited in 1 pass across all subsequent
/// scroll frames (0 child passes!).
struct CachedOffscreenLayer {
    parent_spatial: SpatialId,
    tw: u32,
    th: u32,
    local_origin: [f32; 2],
    transform_origin: [f32; 2],
    matrix: [f32; 4],
    matrix3d: Option<[f32; 16]>,
    parent_persp: Option<(f32, [f32; 2])>,
    scale: f32,
    translate: [f32; 2],
    pre_filters: Vec<LayerFilter>,
    filter: LayerFilter,
    ops: Vec<CachedOp>,
    /// True if this layer (or a nested layer) draws live YUV video that updates
    /// in place without invalidating `CachedPageScene`.
    has_live_content: bool,
    /// Lazily rendered offscreen FBO retained across scroll frames.
    cached_target: Option<TargetId>,
}

/// A compositor-driven animated target inside [`CachedPageScene`].
enum AnimatedTarget {
    /// Pure 2D CSS transform (`rotate`, `scale`, `translate`, `skew`) backed
    /// directly by a `SpatialTree` node (0 FBOs, 1 pass).
    Spatial {
        spatial_id: SpatialId,
        origin_px: [f32; 2],
        bounds_css: [f32; 4],
        op_range: std::ops::Range<usize>,
        scale: f32,
    },
    /// Offscreen layer (group `opacity`, `filter`, or clipped `transform`)
    /// whose rendered FBO texture is reused across frames while its composite
    /// matrix / opacity updates in place (1 pass, 0 child FBO re-renders).
    OffscreenLayer {
        layer_idx: usize,
        op_idx: usize,
        bounds_css: [f32; 4],
        shadow_extra_px: f32,
        scale: f32,
    },
}

/// One inner `overflow: auto/scroll` spatial node inside [`CachedPageScene`].
struct ScrollNodeTarget {
    spatial_id: SpatialId,
    baked: slop_layout::ScrollOffset,
    multiplier: slop_layout::ScrollOffset,
    scale: f32,
}

/// Baked page scene that can be scrolled and compositor-animated with zero
/// display-list walking, layout or text shaping.
struct CachedPageScene {
    key: SceneKey,
    background: Color,
    spatials: SpatialTree,
    gradient_stops: Vec<GradientStop>,
    ops: Vec<CachedOp>,
    offscreen_layers: Vec<CachedOffscreenLayer>,
    cached_layer_bytes: usize,
    animated_nodes: HashMap<NodeId, Vec<AnimatedTarget>>,
    scroll_nodes: HashMap<NodeId, Vec<ScrollNodeTarget>>,
}

/// Native GPU loading indicators composited directly over the cached top
/// toolbar strip (zero CPU toolbar repaints/uploads while pages load).
#[derive(Clone, Debug, Default)]
pub struct LoadingChrome {
    /// Tab spinner bounding boxes `[x, y, w, h]` in device pixels.
    pub spinners: Vec<[f32; 4]>,
    /// Spinner rotation angle in radians (smooth 60 fps).
    pub angle_rad: f32,
    /// Optional page load progress `0.0..=1.0`.
    pub progress: Option<f32>,
    /// Theme accent colour (`0xRRGGBB`).
    pub accent_rgb: u32,
}

/// GPU window/headless presenter state owned by [`crate::App`].
/// What the browser draws over a page of the page's editing (page CSS
/// pixels): the caret, when it shows, and, for an out-of-process page, the
/// selection's boxes.
#[derive(Clone, Debug, Default)]
pub struct EditOverlay {
    pub caret: Option<([f32; 4], (u32, u8))>,
    pub selection: Vec<(f32, f32, f32, f32)>,
}

pub struct GpuState {
    pub renderer: GpuRenderer,
    /// Tracks `(rgba_ptr, width, height, version)` per DOM node so replaced
    /// video/canvas frames automatically re-upload under a fresh version key.
    node_versions: HashMap<NodeId, (usize, u32, u32, u64)>,
    next_version: u64,
    /// Incremented whenever page images/textures change so `CachedPageScene` invalidates.
    images_gen: u64,
    /// Baked page scene for zero-rebuild scrolling.
    cached_scene: Option<CachedPageScene>,
    /// Persistent texture for the opaque top browser toolbar (`width × top`).
    toolbar_tex: Option<(TextureId, u32, u32)>,
    /// Hash of the toolbar state currently stored in `toolbar_tex`.
    toolbar_hash: u64,
    /// Persistent texture for the optional vertical tab sidebar (`sidebar_w × (height - top)`).
    sidebar_tex: Option<(TextureId, u32, u32)>,
    /// Hash of the vertical sidebar state currently stored in `sidebar_tex`.
    sidebar_hash: u64,
    /// Sidebar texture (already uploaded) to composite at `(0, top_px)` on the next frame.
    pub active_sidebar: Option<(TextureId, u32, u32)>,
    /// Persistent texture for optional floating overlays (menus, console, etc.).
    overlay_tex: Option<(TextureId, u32, u32)>,
    /// Persistent texture for an out-of-process renderer's shared-memory framebuffer.
    remote_tex: Option<(TextureId, u32, u32)>,
    /// Cache key `(renderer_pid, surface_generation, w, h)` for `remote_tex`.
    remote_tex_key: (u32, u64, u32, u32),
    /// Reusable RGBA8 scratch buffer for converting `RemoteSurface` pixels without per-frame allocations.
    remote_rgba_scratch: Vec<u8>,
    /// The picture generation last uploaded for each remote video.
    remote_video_gen: HashMap<u64, u64>,
    /// Per-OOPIF cached RGBA textures uploaded directly from child OOPIF shared memory.
    remote_oopif_tex: HashMap<u64, ((u32, u64, u32, u32), Option<(TextureId, u32, u32)>)>,
    /// Optional native GPU loading spinners & progress bar drawn over toolbar/sidebar.
    loading_chrome: LoadingChrome,
    /// The page's caret and (out of process) selection, set before each frame.
    pub edit_overlay: EditOverlay,
    /// Pixels reserved on the left by a docked vertical tab sidebar.
    pub viewport_left_px: i32,
    /// Pixels reserved on the right/bottom by docked DevTools `(right_px, bottom_px)`.
    pub viewport_insets: (f32, f32),
    /// Last frame's submission stats.
    pub last_stats: FrameStats,
}

impl Drop for GpuState {
    fn drop(&mut self) {
        self.drop_cached_scene();
        if let Some((id, _, _)) = self.toolbar_tex.take() {
            self.renderer.destroy_texture(id);
        }
        if let Some((id, _, _)) = self.sidebar_tex.take() {
            self.renderer.destroy_texture(id);
        }
        if let Some((id, _, _)) = self.overlay_tex.take() {
            self.renderer.destroy_texture(id);
        }
        if let Some((id, _, _)) = self.remote_tex.take() {
            self.renderer.destroy_texture(id);
        }
        for (_, (_, tex)) in self.remote_oopif_tex.drain() {
            if let Some((id, _, _)) = tex {
                self.renderer.destroy_texture(id);
            }
        }
    }
}

impl GpuState {
    pub fn new_window(window: &winit::window::Window, width: u32, height: u32) -> Result<Self, String> {
        let native = native_window_from_winit(window).ok_or_else(|| "unsupported native window handle".to_string())?;
        let renderer = GpuRenderer::new(native, width, height)?;
        Ok(Self::from_renderer(renderer))
    }

    pub fn new_headless(width: u32, height: u32) -> Result<Self, String> {
        let renderer = GpuRenderer::new_headless(width, height)?;
        Ok(Self::from_renderer(renderer))
    }

    fn from_renderer(renderer: GpuRenderer) -> Self {
        GpuState {
            renderer,
            node_versions: HashMap::new(),
            next_version: 1,
            images_gen: 1,
            cached_scene: None,
            toolbar_tex: None,
            toolbar_hash: 0,
            sidebar_tex: None,
            sidebar_hash: 0,
            active_sidebar: None,
            overlay_tex: None,
            remote_tex: None,
            remote_tex_key: (0, 0, 0, 0),
            remote_rgba_scratch: Vec::new(),
            remote_video_gen: HashMap::new(),
            remote_oopif_tex: HashMap::new(),
            loading_chrome: LoadingChrome::default(),
            edit_overlay: EditOverlay::default(),
            viewport_left_px: 0,
            viewport_insets: (0.0, 0.0),
            last_stats: FrameStats::default(),
        }
    }

    /// Set the native GPU loading indicators (tab spinners + progress bar) to
    /// composite over the cached top toolbar texture on the next frame.
    pub fn set_loading_chrome(&mut self, loading: LoadingChrome) {
        self.loading_chrome = loading;
    }

    fn drop_cached_scene(&mut self) {
        if let Some(mut scene) = self.cached_scene.take() {
            for layer in &mut scene.offscreen_layers {
                if let Some(tid) = layer.cached_target.take() {
                    self.renderer.destroy_target(tid);
                }
            }
        }
    }

    /// Shift an inner `overflow: auto/scroll` container directly inside the warm
    /// [`CachedPageScene`] without re-running layout or rebuilding display items.
    /// Returns `true` if updated on GPU, `false` if the caller should fall back
    /// to `relayout_keeping_styles`.
    pub fn update_element_scroll(&mut self, node: NodeId, new_offset: slop_layout::ScrollOffset) -> bool {
        let Some(scene) = &mut self.cached_scene else { return false };
        let Some(targets) = scene.scroll_nodes.get(&node) else {
            return false;
        };
        if targets.is_empty() {
            return false;
        }
        for t in targets {
            let dx = (new_offset.x - t.baked.x) as f64 * t.multiplier.x as f64 * t.scale as f64;
            let dy = (new_offset.y - t.baked.y) as f64 * t.multiplier.y as f64 * t.scale as f64;
            scene.spatials.set_kind(t.spatial_id, SpatialKind::Offset { dx, dy });
        }
        true
    }

    pub fn has_cached_scene(&self) -> bool {
        self.cached_scene.is_some()
    }

    /// Update compositor-driven `transform` and `opacity` nodes directly inside
    /// the warm [`CachedPageScene`] without restyling, relayout or rebuilding
    /// display items. Returns `false` if any animated node is missing from the
    /// cached scene (caller falls back to normal relayout).
    pub fn apply_compositor_animations(&mut self, updates: &[(NodeId, slop_style::CompositorValues)]) -> bool {
        let Some(scene) = &mut self.cached_scene else { return false };
        if updates.is_empty() {
            return true;
        }
        // Verify every animated node is tracked in the cached scene before mutating.
        for (node, val) in updates {
            let Some(targets) = scene.animated_nodes.get(node) else {
                return false;
            };
            if val.opacity.is_some() && targets.iter().any(|t| matches!(t, AnimatedTarget::Spatial { .. })) {
                return false;
            }
        }
        for (node, val) in updates {
            let mat2 = val.matrix.unwrap_or([1.0, 0.0, 0.0, 1.0]);
            for target in &scene.animated_nodes[node] {
                match target {
                    AnimatedTarget::Spatial { spatial_id, origin_px, bounds_css, op_range, scale } => {
                        let [tx, ty] = val
                            .translate
                            .as_ref()
                            .map_or([0.0, 0.0], |(lx, ly)| [lx.resolve(bounds_css[2]) * *scale, ly.resolve(bounds_css[3]) * *scale]);
                        let mat = Mat4::translation(tx, ty, 0.0).mul(Mat4::from_2d_around(mat2, *origin_px));
                        scene.spatials.set_kind(*spatial_id, SpatialKind::Transform(mat));
                        let [bx, by, bw, bh] = bounds_css.map(|v| v * *scale);
                        let pts = [
                            mat.transform_point(bx, by),
                            mat.transform_point(bx + bw, by),
                            mat.transform_point(bx, by + bh),
                            mat.transform_point(bx + bw, by + bh),
                        ];
                        let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min) - 4.0;
                        let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max) + 4.0;
                        for cop in &mut scene.ops[op_range.clone()] {
                            cop.y_bounds = (min_y, max_y);
                        }
                    }
                    AnimatedTarget::OffscreenLayer { layer_idx, op_idx, bounds_css, shadow_extra_px, scale } => {
                        let [tx, ty] = val
                            .translate
                            .as_ref()
                            .map_or([0.0, 0.0], |(lx, ly)| [lx.resolve(bounds_css[2]) * *scale, ly.resolve(bounds_css[3]) * *scale]);
                        let layer = &mut scene.offscreen_layers[*layer_idx];
                        layer.matrix = mat2;
                        layer.translate = [tx, ty];
                        if let Some(o) = val.opacity {
                            layer.filter.opacity = o.clamp(0.0, 1.0);
                        }
                        let local_mat = Mat4::translation(tx, ty, 0.0)
                            .mul(Mat4::from_2d_around(mat2, layer.transform_origin));
                        let [lx, ly] = layer.local_origin;
                        let (tw, th) = (layer.tw as f32, layer.th as f32);
                        let pts = [
                            local_mat.transform_point(lx, ly),
                            local_mat.transform_point(lx + tw, ly),
                            local_mat.transform_point(lx, ly + th),
                            local_mat.transform_point(lx + tw, ly + th),
                        ];
                        let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min) - *shadow_extra_px;
                        let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max) + *shadow_extra_px;
                        scene.ops[*op_idx].y_bounds = (min_y, max_y);
                    }
                }
            }
        }
        true
    }

    pub fn clear_page_cache(&mut self) {
        self.drop_cached_scene();
        self.renderer.clear_textures();
        self.node_versions.clear();
        self.images_gen = self.images_gen.wrapping_add(1);
    }

    pub fn invalidate_scene(&mut self) {
        self.drop_cached_scene();
    }

    /// Update an existing node's RGBA texture in place (zero texture allocation
    /// and zero [`CachedPageScene`] rebuild on same-size `<canvas>` animation
    /// frames). Returns `Ok(true)` if updated in place, `Ok(false)` if the
    /// caller should fall back to `forget_node`.
    pub fn update_node_rgba(&mut self, node: NodeId, width: u32, height: u32, straight_rgba: &[u8]) -> Result<bool, String> {
        let Some(&( _, w, h, ver)) = self.node_versions.get(&node) else {
            return Ok(false);
        };
        if w != width || h != height || width == 0 || height == 0 {
            return Ok(false);
        }
        let key = TextureKey::Node(node as u64, ver);
        let Some(updated) = self.renderer.update_rgba_in_place(&key, width, height, straight_rgba)? else {
            return Ok(false);
        };
        if let Some(slot) = self.node_versions.get_mut(&node) {
            slot.0 = straight_rgba.as_ptr() as usize;
        }
        // If this texture is baked inside any cached offscreen layer (e.g. a
        // `<canvas>` with CSS `filter`), drop only that layer's cached FBO so
        // it re-renders from its pre-baked ops on the next frame.
        if let Some(scene) = &mut self.cached_scene {
            let tid = updated.id;
            for layer in &mut scene.offscreen_layers {
                let uses_tex = layer.ops.iter().any(|cop| matches!(&cop.kind, CachedOpKind::Draw(DrawOp::Images { texture, .. }) if *texture == tid));
                if uses_tex && let Some(fbo) = layer.cached_target.take() {
                    let bytes = (layer.tw as usize).saturating_mul(layer.th as usize).saturating_mul(4);
                    scene.cached_layer_bytes = scene.cached_layer_bytes.saturating_sub(bytes);
                    self.renderer.destroy_target(fbo);
                }
            }
        }
        Ok(true)
    }

    /// Bind or repoint a zero-copy [`slop_gpu::ExternalTexture`] for `node`
    /// (from a shared-context WebGL or GPU 2D `<canvas>`). When the dimensions
    /// and orientation match, the existing `TextureId` is repointed in place so
    /// [`CachedPageScene`] stays 100% warm with zero CPU copies and zero rebuilds.
    pub fn set_node_external_texture(&mut self, node: NodeId, ext: slop_gpu::ExternalTexture) -> Result<bool, String> {
        let (tid, same_layout) = self.renderer.set_node_external_texture(node as u64, ext)?;
        if same_layout {
            if let Some(scene) = &mut self.cached_scene {
                for layer in &mut scene.offscreen_layers {
                    let uses_tex = layer.ops.iter().any(|cop| matches!(&cop.kind, CachedOpKind::Draw(DrawOp::Images { texture, .. }) if *texture == tid));
                    if uses_tex && let Some(fbo) = layer.cached_target.take() {
                        let bytes = (layer.tw as usize).saturating_mul(layer.th as usize).saturating_mul(4);
                        scene.cached_layer_bytes = scene.cached_layer_bytes.saturating_sub(bytes);
                        self.renderer.destroy_target(fbo);
                    }
                }
            }
            Ok(true)
        } else {
            self.drop_cached_scene();
            self.images_gen = self.images_gen.wrapping_add(1);
            Ok(false)
        }
    }

    pub fn forget_node(&mut self, node: NodeId) {
        self.node_versions.remove(&node);
        self.renderer.forget_node(node as u64);
        self.renderer.remove_yuv(node as u64);
        self.drop_cached_scene();
        self.images_gen = self.images_gen.wrapping_add(1);
    }

    /// Upload a raw YUV 4:2:0 video frame directly to 3 GPU `R8` textures
    /// (bypassing CPU YUV→RGB conversion and CPU resizing). When the node
    /// already owns YUV textures of the same size, they are updated in place
    /// so [`CachedPageScene`] stays warm across video frames.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_video_yuv420(
        &mut self,
        node: NodeId,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
    ) -> Result<(), String> {
        let prev = self.renderer.get_yuv(node as u64);
        let next = self.renderer.upload_yuv420(node as u64, width, height, y, y_stride, u, v, uv_stride)?;
        let same_ids = prev.is_some_and(|p| !p.is_nv12 && p.y == next.y && p.u == next.u && p.v == next.v);
        if !same_ids {
            self.drop_cached_scene();
            self.images_gen = self.images_gen.wrapping_add(1);
        }
        Ok(())
    }

    /// Upload a 2-plane NV12 video frame (`Y` in `R8`, interleaved `UV` in `Rg8`)
    /// directly to GPU textures (zero CPU conversion or chroma de-interleaving).
    /// Reuses textures in place on same-size frames to keep [`CachedPageScene`] warm.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_video_nv12(
        &mut self,
        node: NodeId,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
    ) -> Result<(), String> {
        let prev = self.renderer.get_yuv(node as u64);
        let next = self.renderer.upload_nv12(node as u64, width, height, y, y_stride, uv, uv_stride)?;
        let same_ids = prev.is_some_and(|p| p.is_nv12 && p.y == next.y && p.u == next.u);
        if !same_ids {
            self.drop_cached_scene();
            self.images_gen = self.images_gen.wrapping_add(1);
        }
        Ok(())
    }

    /// Return the cached toolbar texture if `hash` matches the last uploaded
    /// toolbar state (avoiding both CPU toolbar painting and GPU upload during
    /// scrolling and video playback).
    pub fn cached_toolbar(&self, hash: u64, expected_w: u32, expected_h: u32) -> Option<(TextureId, u32, u32)> {
        if self.toolbar_hash == hash
            && let Some((id, w, h)) = self.toolbar_tex
            && w == expected_w
            && h == expected_h
        {
            return Some((id, w, h));
        }
        None
    }

    /// Upload an opaque top toolbar strip (`0..top_h`) from a `slop_gfx::Canvas`,
    /// updating the persistent GPU texture in place.
    pub fn upload_toolbar(&mut self, canvas: &Canvas, top_h: u32, hash: u64) -> Result<Option<(TextureId, u32, u32)>, String> {
        let w = canvas.width as u32;
        let h = top_h.min(canvas.height as u32);
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let mut rgba = vec![255u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            let src = &canvas.pixels[y * canvas.width..y * canvas.width + w as usize];
            let dst = &mut rgba[y * w as usize * 4..(y + 1) * w as usize * 4];
            for (&p, px) in src.iter().zip(dst.chunks_exact_mut(4)) {
                px[0] = ((p >> 16) & 0xff) as u8;
                px[1] = ((p >> 8) & 0xff) as u8;
                px[2] = (p & 0xff) as u8;
                px[3] = 255;
            }
        }
        let id = self.renderer.upsert_rgba_texture(&mut self.toolbar_tex, w, h, &rgba)?;
        self.toolbar_hash = hash;
        Ok(Some((id, w, h)))
    }

    /// Return the cached vertical sidebar texture if `hash` and dimensions match.
    pub fn cached_sidebar(&self, hash: u64, expected_w: u32, expected_h: u32) -> Option<(TextureId, u32, u32)> {
        if self.sidebar_hash == hash
            && let Some((id, w, h)) = self.sidebar_tex
            && w == expected_w
            && h == expected_h
        {
            return Some((id, w, h));
        }
        None
    }

    /// Upload a vertical sidebar straight-alpha RGBA texture (`w × h`), updating
    /// the persistent GPU texture in place.
    pub fn upload_sidebar_rgba(&mut self, w: u32, h: u32, straight_rgba: &[u8], hash: u64) -> Result<Option<(TextureId, u32, u32)>, String> {
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let id = self.renderer.upsert_rgba_texture(&mut self.sidebar_tex, w, h, straight_rgba)?;
        self.sidebar_hash = hash;
        Ok(Some((id, w, h)))
    }

    /// Upload a full-window straight-alpha RGBA overlay (used only when floating
    /// chrome like console, timings, menus, suggestions or bug dialog is open).
    pub fn upload_overlay(&mut self, w: u32, h: u32, straight_rgba: &[u8]) -> Result<Option<(TextureId, u32, u32)>, String> {
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let id = self.renderer.upsert_rgba_texture(&mut self.overlay_tex, w, h, straight_rgba)?;
        Ok(Some((id, w, h)))
    }

    /// Return the already-uploaded remote viewport texture when `(pid, generation, w, h)` matches.
    pub fn cached_remote_page(&self, pid: u32, generation: u64, w: u32, h: u32) -> Option<(TextureId, u32, u32)> {
        if generation != 0 && self.remote_tex_key == (pid, generation, w, h) {
            return self.remote_tex;
        }
        None
    }

    /// Upload an out-of-process renderer's RGBA viewport texture, caching by `(pid, generation, w, h)`
    /// and reusing an internal scratch buffer to avoid multi-megabyte per-frame allocations.
    pub fn upload_remote_page_from<F>(&mut self, pid: u32, generation: u64, w: u32, h: u32, fill: F) -> Result<Option<(TextureId, u32, u32)>, String>
    where
        F: FnOnce(&mut Vec<u8>) -> bool,
    {
        if w == 0 || h == 0 {
            return Ok(None);
        }
        if let Some(hit) = self.cached_remote_page(pid, generation, w, h) {
            return Ok(Some(hit));
        }
        if !fill(&mut self.remote_rgba_scratch) {
            return Ok(None);
        }
        let id = self.renderer.upsert_premultiplied_rgba_texture(&mut self.remote_tex, w, h, &self.remote_rgba_scratch)?;
        self.remote_tex_key = (pid, generation, w, h);
        Ok(Some((id, w, h)))
    }

    /// Upload an out-of-process renderer's RGBA viewport texture.
    #[allow(dead_code)]
    pub fn upload_remote_page(&mut self, w: u32, h: u32, rgba: &[u8]) -> Result<Option<(TextureId, u32, u32)>, String> {
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let id = self.renderer.upsert_rgba_texture(&mut self.remote_tex, w, h, rgba)?;
        self.remote_tex_key = (0, 0, w, h);
        Ok(Some((id, w, h)))
    }

    /// Upload the pictures of an out-of-process renderer's videos that
    /// changed since the last call, and forget videos no longer drawn.
    /// Returns what to pass to [`Self::render_remote_browser_frame`].
    pub fn sync_remote_videos(&mut self, videos: &[crate::multiprocess::RemoteVideo<'_>]) -> Vec<RemoteVideoDraw> {
        let mut draws = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for v in videos {
            // Node ids of the renderer's document: kept apart from any of
            // this process's own pages by the high bit.
            let key = v.node | (1 << 63);
            seen.insert(key);
            if self.remote_video_gen.get(&key) != Some(&v.generation) {
                let Some(planes) = v.copy_planes() else { continue };
                let r = if v.nv12 {
                    self.renderer.upload_nv12(key, v.width, v.height, &planes[0], v.y_stride, &planes[1], v.uv_stride).map(|_| ())
                } else {
                    self.renderer.upload_yuv420(key, v.width, v.height, &planes[0], v.y_stride, &planes[1], &planes[2], v.uv_stride).map(|_| ())
                };
                if r.is_err() {
                    continue;
                }
                self.remote_video_gen.insert(key, v.generation);
            }
            if let Some(yuv) = self.renderer.get_yuv(key) {
                draws.push(RemoteVideoDraw { yuv, rect: v.rect, uv: v.uv });
            }
        }
        let gone: Vec<u64> = self.remote_video_gen.keys().copied().filter(|k| !seen.contains(k)).collect();
        for k in gone {
            self.remote_video_gen.remove(&k);
            self.renderer.remove_yuv(k);
        }
        draws
    }

    /// Upload the latest RGBA framebuffers of browser-composited child OOPIFs
    /// (read directly from each child's `RemoteSurface`, never exposed to the
    /// parent renderer) and forget textures for closed OOPIFs.
    pub fn sync_remote_oopifs(&mut self, oopifs: &[crate::multiprocess::OopifComposite]) -> Vec<RemoteOopifDraw> {
        let mut draws = Vec::with_capacity(oopifs.len());
        let mut seen = std::collections::HashSet::new();
        for o in oopifs {
            seen.insert(o.frame_id);
            let Ok(surf) = o.surface.lock() else { continue };
            let (generation, w, h) = (surf.generation, surf.width, surf.height);
            if w == 0 || h == 0 {
                continue;
            }
            let key = (o.pid, generation, w, h);
            let entry = self.remote_oopif_tex.entry(o.frame_id).or_insert(((0, 0, 0, 0), None));
            if entry.0 != key || entry.1.is_none() {
                if surf.write_rgba_into(&mut self.remote_rgba_scratch)
                    && self.renderer.upsert_rgba_texture(&mut entry.1, w, h, &self.remote_rgba_scratch).is_ok()
                {
                    entry.0 = key;
                }
            }
            if let Some((tex, _, _)) = entry.1 {
                draws.push(RemoteOopifDraw {
                    tex,
                    rect: o.rect.map(|v| v as f32),
                    clip: o.clip,
                });
            }
        }
        let gone: Vec<u64> = self.remote_oopif_tex.keys().copied().filter(|k| !seen.contains(k)).collect();
        for k in gone {
            if let Some((_, Some((id, _, _)))) = self.remote_oopif_tex.remove(&k) {
                self.renderer.destroy_texture(id);
            }
        }
        draws
    }

    /// Composite an out-of-process renderer's shared-memory viewport texture
    /// below the browser toolbar along with scrollbar, toolbar and overlays.
    #[allow(clippy::too_many_arguments)]
    pub fn render_remote_browser_frame(
        &mut self,
        width: u32,
        height: u32,
        remote_page: Option<(TextureId, u32, u32)>,
        fit: Option<ViewportFit>,
        bg_rgb: [u8; 3],
        scroll_y: f32,
        scale: f32,
        page_scale: f32,
        top_px: i32,
        scrollbar: Option<(f32, f32, bool)>,
        toolbar: Option<(TextureId, u32, u32)>,
        overlay: Option<(TextureId, u32, u32)>,
        videos: &[RemoteVideoDraw],
        oopifs: &[RemoteOopifDraw],
        present: bool,
    ) -> Result<FrameStats, String> {
        self.renderer.resize(width, height)?;
        let (w, h) = (width.max(1), height.max(1));
        let left_px = self.viewport_left_px.clamp(0, (w as i32).saturating_sub(1));
        let (ir, ib) = self.viewport_insets;
        let page_w = (w as i32 - left_px - ir.round().max(0.0) as i32).max(1);
        let page_h = (h as i32 - ib.round().max(0.0) as i32).max(top_px.max(0) + 1);
        let content_scissor = ScissorRect::new(left_px, top_px.max(0), page_w, (page_h - top_px.max(0)).max(0));
        let bg_rgb = if fit.is_some() { [0; 3] } else { bg_rgb };
        let bg = Color::from_rgba8(bg_rgb[0], bg_rgb[1], bg_rgb[2], 255);
        let mut main_pass = RenderPass::new(PassTarget::Surface, w, h, LoadOp::Clear(bg));
        let has_page = remote_page.is_some();
        let viewport = fit.map_or(content_scissor, |f| {
            let [x, y, w, h] = f.dst;
            ScissorRect::new(left_px + x.round() as i32, top_px + y.round() as i32, w.round() as i32, h.round() as i32)
        });
        // Videos first: the page goes over them, transparent in the holes
        // the renderer left for them.
        for v in videos.iter().filter(|_| has_page) {
            let [x, y, vw, vh] = fit.map_or(v.rect, |f| f.map(v.rect));
            main_pass.ops.push(DrawOp::YuvVideo {
                scissor: viewport,
                y: v.yuv.y,
                u: v.yuv.u,
                v: v.yuv.v,
                is_nv12: v.yuv.is_nv12,
                instance: YuvInstance {
                    rect: [x + left_px as f32, y + top_px as f32, vw, vh],
                    uv: v.uv,
                    radii: [0.0; 4],
                    clip_rect: RoundedClip::NONE.rect,
                    clip_radii: RoundedClip::NONE.radii,
                    alpha: 1.0,
                    spatial_id: 0,
                    color_space: 0,
                },
            });
        }
        if let Some((tex, rw, rh)) = remote_page {
            // Transform the final page and video together so captions, the
            // owner's controls and any occluding pixels stay above the frame.
            let page = [0.0, 0.0, rw as f32, rh as f32];
            let [x, y, pw, ph] = fit.map_or(page, |f| f.map(page));
            main_pass.push_image(
                viewport,
                tex,
                None,
                true,
                ImageInstance {
                    rect: [x + left_px as f32, y + top_px as f32, pw, ph],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    radii: [0.0; 4],
                    clip_rect: RoundedClip::NONE.rect,
                    clip_radii: RoundedClip::NONE.radii,
                    alpha: 1.0,
                    spatial_id: 0,
                    tint_color: [0.0; 4],
                    tint_mode: 0,
                },
            );
        }
        // Browser-composited child OOPIF surfaces drawn directly on top of the
        // parent page texture (clipped to both content_scissor and layer.clip).
        for o in oopifs {
            let cx0 = (o.clip[0] + left_px).max(left_px);
            let cy0 = (o.clip[1] + top_px).max(top_px.max(0));
            let cx1 = (o.clip[0] + o.clip[2] + left_px).min(left_px + page_w);
            let cy1 = (o.clip[1] + o.clip[3] + top_px).min(h as i32);
            if cx1 <= cx0 || cy1 <= cy0 {
                continue;
            }
            let oopif_scissor = ScissorRect::new(cx0, cy0, cx1 - cx0, cy1 - cy0);
            main_pass.push_image(
                oopif_scissor,
                o.tex,
                None,
                true,
                ImageInstance {
                    rect: [o.rect[0] + left_px as f32, o.rect[1] + top_px as f32, o.rect[2], o.rect[3]],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    radii: [0.0; 4],
                    clip_rect: RoundedClip::NONE.rect,
                    clip_radii: RoundedClip::NONE.radii,
                    alpha: 1.0,
                    spatial_id: 0,
                    tint_color: [0.0; 4],
                    tint_mode: 0,
                },
            );
        }
        append_chrome(
            &mut main_pass,
            w,
            h,
            content_scissor,
            left_px,
            top_px,
            scroll_y,
            scale,
            page_scale,
            None,
            &self.edit_overlay.selection,
            self.edit_overlay.caret,
            scrollbar.filter(|_| fit.is_none()),
            toolbar,
            self.active_sidebar,
            &self.loading_chrome,
            overlay,
        );
        let mut frame = Frame::new(w, h);
        frame.passes.push(main_pass);
        let stats = self.renderer.render(&frame)?;
        if present {
            self.renderer.present()?;
        }
        self.last_stats = stats;
        Ok(stats)
    }

    /// Render a full browser frame (page display list + find highlights + text
    /// selection + scrollbar + toolbar strip + optional floating overlays) and
    /// present it to the window (or leave it in the headless FBO for readback).
    #[allow(clippy::too_many_arguments)]
    pub fn render_browser_frame(
        &mut self,
        width: u32,
        height: u32,
        fonts: &mut FontLibrary,
        layout: Option<&LayoutResult>,
        images: Option<&PageImages<'_>>,
        scroll_y: f32,
        scale: f32,
        page_scale: f32,
        top_px: i32,
        highlights: Option<(&[(f32, f32, f32, f32)], usize)>,
        selection: &[(f32, f32, f32, f32)],
        scrollbar: Option<(f32, f32, bool)>,
        toolbar: Option<(TextureId, u32, u32)>,
        overlay: Option<(TextureId, u32, u32)>,
        present: bool,
    ) -> Result<FrameStats, String> {
        self.renderer.resize(width, height)?;
        let (w, h) = (width.max(1), height.max(1));
        let left_px = self.viewport_left_px.clamp(0, (w as i32).saturating_sub(1));
        let (ir, ib) = self.viewport_insets;
        let page_w = (w as i32 - left_px - ir.round().max(0.0) as i32).max(1);
        let page_h = (h as i32 - ib.round().max(0.0) as i32).max(top_px.max(0) + 1);
        let content_scissor = ScissorRect::new(left_px, top_px.max(0), page_w, (page_h - top_px.max(0)).max(0));

        // Fast compositor scroll path: bake the full page (including pure 2D
        // transforms as `SpatialKind::Transform` nodes and offscreen filter/
        // blur/shadow/clipped transforms as lazy persistent `CachedOffscreenLayer`s)
        // so scrolling never re-walks the display list or reshapes glyphs.
        let can_cache = layout.is_some_and(|l| l.items.len() <= MAX_CACHED_SCENE_ITEMS && !has_dynamic_in_offscreen_transform(&l.items));
        let mut use_cached = can_cache && layout.is_some() && images.is_some();
        if use_cached {
            let (layout, images) = (layout.unwrap(), images.unwrap());
            let key = SceneKey {
                items_ptr: layout.items.as_ptr() as usize,
                item_count: layout.items.len(),
                height_bits: layout.height.to_bits(),
                page_scale_bits: page_scale.to_bits(),
                left_px,
                top_px,
                images_gen: self.images_gen,
                mask_atlas_gen: self.renderer.mask_atlas_generation(),
                color_atlas_gen: self.renderer.color_atlas_generation(),
            };
            let need_build = self.cached_scene.as_ref().is_none_or(|c| c.key != key);
            if need_build {
                self.drop_cached_scene();
                let mut attempt = 0;
                let mut built = None;
                while attempt < 2 {
                    let mg0 = self.renderer.mask_atlas_generation();
                    let cg0 = self.renderer.color_atlas_generation();
                    let mut b = build_cached_scene(
                        &mut self.renderer,
                        &mut self.node_versions,
                        &mut self.next_version,
                        fonts,
                        layout,
                        images,
                        page_scale,
                        left_px,
                        top_px,
                        key,
                    );
                    if self.renderer.mask_atlas_generation() != mg0 || self.renderer.color_atlas_generation() != cg0 {
                        attempt += 1;
                        continue;
                    }
                    b.key.mask_atlas_gen = self.renderer.mask_atlas_generation();
                    b.key.color_atlas_gen = self.renderer.color_atlas_generation();
                    built = Some(b);
                    break;
                }
                if let Some(baked) = built {
                    self.cached_scene = Some(baked);
                } else {
                    // Page overflowed the glyph atlas twice: fall back to viewport-culled dynamic path.
                    use_cached = false;
                }
            }
        }
        let (mut frame, temp_targets) = if use_cached {
            let mut cached = self.cached_scene.take().unwrap();
            let resolved = cached.spatials.resolve(scroll_y as f64);
            let mut offscreen_passes: Vec<RenderPass> = Vec::new();
            let mut temp_targets: Vec<TargetId> = Vec::new();
            let mut main_pass = RenderPass::new(PassTarget::Surface, w, h, LoadOp::Clear(cached.background));
            main_pass.ops.reserve(64);
            let vp_top = content_scissor.y as f32;
            let vp_bot = (content_scissor.y + content_scissor.h) as f32;
            let mut render_err: Option<String> = None;
            for cop in &cached.ops {
                // Fast vertical off-screen cull before cloning or touching FBOs.
                let bm = resolved[cop.bounds_spatial.0 as usize];
                let wy0 = bm.transform_point(0.0, cop.y_bounds.0)[1];
                let wy1 = bm.transform_point(0.0, cop.y_bounds.1)[1];
                if wy1 < vp_top || wy0 > vp_bot {
                    continue;
                }
                let sc = resolve_cached_scissor(cop.local_clip, &resolved, content_scissor);
                if sc.is_empty() {
                    continue;
                }
                let rc = resolve_cached_rounded_clip(cop.local_clip, &resolved);
                match &cop.kind {
                    CachedOpKind::Draw(src_op) => {
                        let mut op = src_op.clone();
                        set_op_scissor(&mut op, sc);
                        if rc.radii != [0.0; 4] {
                            set_op_rounded_clip(&mut op, rc);
                        }
                        if let (DrawOp::BackdropBlur { rect, .. }, Some((sp, r))) = (&mut op, cop.backdrop_local) {
                            let m = resolved[sp.0 as usize];
                            let p0 = m.transform_point(r[0], r[1]);
                            *rect = [p0[0].round(), p0[1].round(), r[2], r[3]];
                        }
                        main_pass.ops.push(op);
                    }
                    CachedOpKind::CompositeLayer(layer_idx) => {
                        let layer = &cached.offscreen_layers[*layer_idx];
                        let [ma, mb, mc, md] = layer.matrix;
                        if layer.filter.opacity <= 0.001 || (ma * md - mb * mc).abs() < 1e-6 {
                            continue;
                        }
                        match ensure_cached_layer(
                            *layer_idx,
                            &mut cached.offscreen_layers,
                            &mut cached.cached_layer_bytes,
                            &resolved,
                            &mut self.renderer,
                            &mut offscreen_passes,
                            &mut temp_targets,
                        ) {
                            Ok(tid) => {
                                let layer = &cached.offscreen_layers[*layer_idx];
                                main_pass.ops.push(make_composite_op(layer, tid, sc, rc, &resolved));
                            }
                            Err(e) => {
                                render_err = Some(e);
                                break;
                            }
                        }
                    }
                }
            }
            let stops = cached.gradient_stops.clone();
            self.cached_scene = Some(cached);
            if let Some(e) = render_err {
                for t in temp_targets {
                    self.renderer.destroy_target(t);
                }
                return Err(e);
            }
            offscreen_passes.push(main_pass);
            (
                Frame {
                    width: w,
                    height: h,
                    spatials: resolved,
                    gradient_stops: stops,
                    passes: offscreen_passes,
                },
                temp_targets,
            )
        } else {
            // Dynamic path (for huge >32k-item pages, atlas overflow, or fixed/sticky inside offscreen filter).
            self.drop_cached_scene();
            let (frame, temp_targets) = {
                let mut attempt = 0;
                loop {
                    let mg0 = self.renderer.mask_atlas_generation();
                    let cg0 = self.renderer.color_atlas_generation();
                    let mut builder = FrameBuilder::new(&mut self.renderer, &mut self.node_versions, &mut self.next_version, w, h);
                    let bg = layout.map_or(Color::WHITE, |l| Color::from_rgb_u32(slop_layout::rgb(l.background), 255));
                    let mut main_pass = RenderPass::new(PassTarget::Surface, w, h, LoadOp::Clear(bg));
                    if let (Some(layout), Some(images)) = (layout, images) {
                        builder.paint_page(&mut main_pass, fonts, layout, images, scroll_y, page_scale, content_scissor);
                    }
                    let (frame, temps) = builder.finish(main_pass, scroll_y as f64);
                    // If packing glyphs cleared an atlas mid-frame, rebuild once
                    // so earlier glyphs in the same frame stay valid.
                    if attempt == 0 && (self.renderer.mask_atlas_generation() != mg0 || self.renderer.color_atlas_generation() != cg0) {
                        for t in temps {
                            self.renderer.destroy_target(t);
                        }
                        attempt += 1;
                        continue;
                    }
                    break (frame, temps);
                }
            };
            (frame, temp_targets)
        };

        // Append native GPU highlights, selection, scrollbar, toolbar, sidebar & overlays to the final surface pass.
        if let Some(main_pass) = frame.passes.last_mut() {
            append_chrome(
                main_pass,
                w,
                h,
                content_scissor,
                left_px,
                top_px,
                scroll_y,
                scale,
                page_scale,
                highlights,
                selection,
                self.edit_overlay.caret,
                scrollbar,
                toolbar,
                self.active_sidebar,
                &self.loading_chrome,
                overlay,
            );
        }

        let stats = self.renderer.render(&frame)?;
        for t in temp_targets {
            self.renderer.destroy_target(t);
        }
        if present {
            self.renderer.present()?;
        }
        self.last_stats = stats;
        Ok(stats)
    }

    /// Read back the current GPU surface into a `slop_gfx::Canvas` (used for
    /// bug reports and `--gpu` screenshots).
    pub fn readback_to_canvas(&mut self, canvas: &mut Canvas) -> Result<(), String> {
        let (w, h) = self.renderer.size();
        let rgba = self.renderer.readback_rgba()?;
        canvas.resize(w as usize, h as usize);
        for (dst, px) in canvas.pixels.iter_mut().zip(rgba.chunks_exact(4)) {
            *dst = slop_gfx::rgb(px[0], px[1], px[2]);
        }
        Ok(())
    }
}

/// Hash the toolbar's visual inputs so scroll and video frames skip toolbar
/// repainting and texture uploads completely.
#[allow(dead_code)]
pub fn toolbar_hash(t: &ToolbarState<'_>, width: u32, scale: f32) -> u64 {
    let mut h = DefaultHasher::new();
    width.hash(&mut h);
    scale.to_bits().hash(&mut h);
    t.tabs.hash(&mut h);
    t.active.hash(&mut h);
    t.can_back.hash(&mut h);
    t.can_forward.hash(&mut h);
    t.address.hash(&mut h);
    if let Some(e) = t.edit {
        1u8.hash(&mut h);
        e.text().hash(&mut h);
        e.caret().hash(&mut h);
        e.selection().hash(&mut h);
    } else {
        0u8.hash(&mut h);
    }
    t.bookmarked.hash(&mut h);
    t.loading.hash(&mut h);
    t.zoom.to_bits().hash(&mut h);
    t.find.hash(&mut h);
    t.progress.map(f32::to_bits).hash(&mut h);
    t.info.hash(&mut h);
    t.info_alert.hash(&mut h);
    t.menu_open.hash(&mut h);
    h.finish()
}

/// True if a `PushTransform(t)` + its `inner` items can be baked directly as a
/// zero-FBO `SpatialKind::Transform` node (no CSS filter/blur/drop-shadow, no
/// group opacity layer, and no inner clips, backdrop blur, fixed elements, or
/// nested offscreen transforms).
fn map_blend_mode(m: slop_style::BlendMode) -> BlendMode {
    match m {
        slop_style::BlendMode::Normal => BlendMode::Normal,
        slop_style::BlendMode::Multiply => BlendMode::Multiply,
        slop_style::BlendMode::Screen => BlendMode::Screen,
        slop_style::BlendMode::Overlay => BlendMode::Overlay,
        slop_style::BlendMode::Darken => BlendMode::Darken,
        slop_style::BlendMode::Lighten => BlendMode::Lighten,
        slop_style::BlendMode::Difference => BlendMode::Difference,
        slop_style::BlendMode::Exclusion => BlendMode::Exclusion,
        slop_style::BlendMode::HardLight => BlendMode::HardLight,
        slop_style::BlendMode::ColorDodge => BlendMode::ColorDodge,
        slop_style::BlendMode::ColorBurn => BlendMode::ColorBurn,
        slop_style::BlendMode::SoftLight => BlendMode::SoftLight,
        // Non-separable modes and plus-lighter are supported on the CPU path;
        // fall back cleanly here since `slop_gpu::BlendMode` covers separable modes.
        slop_style::BlendMode::Hue
        | slop_style::BlendMode::Saturation
        | slop_style::BlendMode::Color
        | slop_style::BlendMode::Luminosity
        | slop_style::BlendMode::PlusLighter => BlendMode::Normal,
    }
}

fn scale_clip_radii(radii: [f32; 4], scale: f32) -> [f32; 4] {
    if radii[0] < 0.0 {
        // Negative sentinel encodes an analytical ellipse inscribed in the clip rect.
        [-1.0, 0.0, 0.0, 0.0]
    } else {
        radii.map(|v| (v * scale).max(0.0))
    }
}

fn superellipse_cov_to_rgba(cov: &[u8], color: u32) -> Vec<u8> {
    let r = ((color >> 16) & 0xff) as u8;
    let g = ((color >> 8) & 0xff) as u8;
    let b = (color & 0xff) as u8;
    let mut out = Vec::with_capacity(cov.len() * 4);
    for &a in cov {
        out.extend_from_slice(&[r, g, b, a]);
    }
    out
}

fn rasterize_polygon_mask(
    gpu: &mut GpuRenderer,
    tw: u32,
    th: u32,
    pad: f32,
    scale: f32,
    even_odd: bool,
    points: &[[f32; 2]],
) -> Option<TextureId> {
    if tw == 0 || th == 0 || points.len() < 3 {
        return None;
    }
    let mut h = DefaultHasher::new();
    0x504f_4c59u64.hash(&mut h);
    even_odd.hash(&mut h);
    tw.hash(&mut h);
    th.hash(&mut h);
    pad.to_bits().hash(&mut h);
    scale.to_bits().hash(&mut h);
    for &[px, py] in points {
        px.to_bits().hash(&mut h);
        py.to_bits().hash(&mut h);
    }
    let digest = h.finish();
    let key = TextureKey::Vector(digest, tw, th, 0x504f_4c59);
    let mut mask = slop_svg::path::Mask::new(tw as usize, th as usize);
    let pts: Vec<slop_svg::path::Point> = points
        .iter()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .map(|&[px, py]| slop_svg::path::pt((px + pad) * scale, (py + pad) * scale))
        .collect();
    if pts.len() >= 3 {
        mask.polygon(&pts);
    }
    let rule = if even_odd { slop_svg::path::FillRule::EvenOdd } else { slop_svg::path::FillRule::NonZero };
    let cov = mask.finish(rule);
    let r8: Vec<u8> = cov.data.iter().map(|&c| (c.clamp(0.0, 1.0) * 255.0).round() as u8).collect();
    gpu.get_or_upload_r8(key, tw, th, &r8).ok().map(|t| t.id)
}

/// Effective CSS bounds of a masked layer: when any mask layer uses
/// `mask-clip: no-clip`, expand `t.bounds` to cover the mask tiles' extent
/// (which includes overflowing children, shadows, and outlines).
fn mask_layer_bounds(t: &Transform) -> [f32; 4] {
    let Some(m) = &t.mask else { return t.bounds };
    if !m.0.layers.iter().any(|l| l.clip == slop_style::background::BOX_NO_CLIP) {
        return t.bounds;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (t.bounds[0], t.bounds[1], t.bounds[0] + t.bounds[2], t.bounds[1] + t.bounds[3]);
    for item in &m.0.items {
        if let DisplayItem::Picture { x, y, w, h, .. } | DisplayItem::Gradient { x, y, w, h, .. } = item {
            if *w > 0.0 && *h > 0.0 {
                x0 = x0.min(*x);
                y0 = y0.min(*y);
                x1 = x1.max(*x + *w);
                y1 = y1.max(*y + *h);
            }
        }
    }
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// The coverage texture of an offscreen layer `tw` by `th` whose origin is
/// `layer_origin` in CSS px: its `clip-path: polygon()` times its `mask-image`
/// layers (CSS Masking 1, 7), as in `view::paint_transformed`.
fn layer_mask_texture(gpu: &mut GpuRenderer, images: &PageImages<'_>, t: &Transform, layer_origin: [f32; 2], tw: u32, th: u32, pad: f32, scale: f32) -> Option<TextureId> {
    let Some(m) = &t.mask else {
        return t.clip_polygon.as_deref().and_then(|(eo, pts)| rasterize_polygon_mask(gpu, tw, th, pad, scale, *eo, pts));
    };
    if tw == 0 || th == 0 {
        return None;
    }
    let (ox, oy) = (layer_origin[0], layer_origin[1]);
    let mut h = DefaultHasher::new();
    0x4d41_534bu64.hash(&mut h);
    format!("{:?}{:?}{:?}", m.0.items, m.0.groups, t.clip_polygon).hash(&mut h);
    (tw, th, ox.to_bits(), oy.to_bits(), pad.to_bits(), scale.to_bits()).hash(&mut h);
    let key = TextureKey::Vector(h.finish(), tw, th, 0x4d41_534b);
    if let Some(tex) = gpu.get_cached_texture(&key) {
        return Some(tex.id);
    }
    let (w, hh) = (tw as usize, th as usize);
    let to_layer = move |x: f32, y: f32| ((x - ox) * scale, (y - oy) * scale);
    let mut cov = crate::mask_coverage::coverage(&m.0, (0, 0, w, hh), to_layer, |item, draw| {
        let (x, y, iw, ih) = match item {
            DisplayItem::Picture { x, y, w, h, .. } | DisplayItem::Gradient { x, y, w, h, .. } => (*x, *y, *w, *h),
            _ => return,
        };
        let (x0, y0) = to_layer(x, y);
        let (x1, y1) = to_layer(x + iw, y + ih);
        let (tx, ty) = (x0.round() as i32, y0.round() as i32);
        let (dw, dh) = ((x1.round() as i32 - tx).max(0) as u32, (y1.round() as i32 - ty).max(0) as u32);
        if dw == 0 || dh == 0 || dw > 4096 || dh > 4096 {
            return;
        }
        let img: slop_image::Image = match item {
            DisplayItem::Picture { url, .. } => {
                if let Some(svg_img) = crate::mask_coverage::render_inline_svg_mask(url, dw, dh, images) {
                    svg_img
                } else {
                    let Some(pic) = images.urls.and_then(|u| u.get(&**url)) else { return };
                    match &pic.vector {
                        Some(svg) => svg.render(dw, dh),
                        None => if pic.image.width == dw && pic.image.height == dh { (*pic.image).clone() } else { pic.image.resize(dw, dh) },
                    }
                }
            }
            DisplayItem::Gradient { gradient, .. } => crate::gradient::render(gradient, dw, dh, scale),
            _ => return,
        };
        draw(crate::mask_coverage::Tile { x: tx, y: ty, rgba: &img.rgba, w: img.width as usize, h: img.height as usize });
    });
    if let Some((eo, pts)) = t.clip_polygon.as_deref() {
        let (dx, dy) = (t.bounds[0] - ox, t.bounds[1] - oy);
        let mut poly = slop_svg::path::Mask::new(w, hh);
        let pts: Vec<slop_svg::path::Point> = pts
            .iter()
            .filter(|p| p[0].is_finite() && p[1].is_finite())
            .map(|&[px, py]| slop_svg::path::pt((px + dx) * scale, (py + dy) * scale))
            .collect();
        if pts.len() >= 3 {
            poly.polygon(&pts);
        }
        let pc = poly.finish(if *eo { slop_svg::path::FillRule::EvenOdd } else { slop_svg::path::FillRule::NonZero });
        for (c, p) in cov.iter_mut().zip(&pc.data) {
            *c = (*c as f32 * p.clamp(0.0, 1.0)).round() as u8;
        }
    }
    gpu.get_or_upload_r8(key, tw, th, &cov).ok().map(|t| t.id)
}

/// CSS Transforms 2 §6.1: grouping properties force `transform-style: preserve-3d`
/// to flatten to `flat`.
#[inline]
fn is_grouping_flattened_gpu(t: &Transform) -> bool {
    t.opacity.is_some_and(|o| o < 1.0)
        || t.filter.as_deref().is_some_and(|f| !f.is_empty())
        || t.blur > 0.0
        || t.shadow.is_some()
        || t.blend_mode != slop_style::BlendMode::Normal
        || t.clip_polygon.is_some()
        || t.mask.is_some()
}

fn is_pure_2d_transform(t: &Transform, inner: &[DisplayItem]) -> bool {
    if (t.preserve_3d && !is_grouping_flattened_gpu(t))
        || t.filter.is_some()
        || t.blur > 0.0
        || t.shadow.is_some()
        || t.opacity.is_some()
        || t.blend_mode != slop_style::BlendMode::Normal
        || t.clip_polygon.is_some()
        || t.mask.is_some()
    {
        return false;
    }
    let flat_3d_parent = !t.preserve_3d && (t.matrix3d.is_some() || t.parent_persp.is_some());
    for item in inner {
        match item {
            DisplayItem::PushTransform(inner_t) => {
                if inner_t.filter.is_some()
                    || inner_t.blur > 0.0
                    || inner_t.shadow.is_some()
                    || inner_t.opacity.is_some()
                    || inner_t.blend_mode != slop_style::BlendMode::Normal
                    || inner_t.clip_polygon.is_some()
                    || inner_t.mask.is_some()
                    || (flat_3d_parent && (inner_t.matrix3d.is_some() || inner_t.parent_persp.is_some() || inner_t.preserve_3d))
                {
                    return false;
                }
            }
            DisplayItem::PushClip { .. } | DisplayItem::Backdrop { .. } | DisplayItem::PushFixed => return false,
            _ => {}
        }
    }
    true
}

struct GpuPlane3d<'a> {
    items: Vec<DisplayItem>,
    bounds: [f32; 4],
    m_doc: [f32; 16],
    template: &'a Transform,
    order: usize,
}

fn collect_gpu_3d_planes<'a>(items: &'a [DisplayItem], parent_m_doc: [f32; 16], own_t: &'a Transform, planes: &mut Vec<GpuPlane3d<'a>>) {
    let mut own_items = Vec::new();
    let mut clip_depth = 0usize;
    let mut i = 0;
    while i < items.len() {
        match &items[i] {
            DisplayItem::PushClip { .. } => {
                clip_depth += 1;
                own_items.push(items[i].clone());
                i += 1;
            }
            DisplayItem::PopClip => {
                clip_depth = clip_depth.saturating_sub(1);
                own_items.push(items[i].clone());
                i += 1;
            }
            DisplayItem::PushTransform(child_t) if clip_depth == 0 => {
                if !own_items.is_empty() {
                    let order = planes.len();
                    planes.push(GpuPlane3d { items: std::mem::take(&mut own_items), bounds: own_t.bounds, m_doc: parent_m_doc, template: own_t, order });
                }
                let start = i + 1;
                let mut depth = 1;
                let mut end = start;
                while end < items.len() {
                    match items[end] {
                        DisplayItem::PushTransform(_) => depth += 1,
                        DisplayItem::PopTransform => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let child_inner = &items[start..end.min(items.len())];
                let child_m_doc = slop_style::mul4(parent_m_doc, slop_layout::transform_doc_matrix(child_t));
                if child_t.preserve_3d && !is_grouping_flattened_gpu(child_t) {
                    collect_gpu_3d_planes(child_inner, child_m_doc, child_t, planes);
                } else if !child_inner.is_empty() {
                    let order = planes.len();
                    planes.push(GpuPlane3d { items: child_inner.to_vec(), bounds: child_t.bounds, m_doc: child_m_doc, template: child_t, order });
                }
                i = end + 1;
            }
            _ => {
                own_items.push(items[i].clone());
                i += 1;
            }
        }
    }
    if !own_items.is_empty() {
        let order = planes.len();
        planes.push(GpuPlane3d { items: own_items, bounds: own_t.bounds, m_doc: parent_m_doc, template: own_t, order });
    }
}

fn gpu_plane_depth(p: &GpuPlane3d<'_>) -> f32 {
    let [bx, by, bw, bh] = p.bounds;
    let cx = bx + bw * 0.5;
    let cy = by + bh * 0.5;
    let m = &p.m_doc;
    let z = m[2] * cx + m[6] * cy + m[14];
    let w = m[3] * cx + m[7] * cy + m[15];
    if w.abs() > 1e-6 { z / w } else { z }
}

/// True if any offscreen `PushTransform` in `items` contains scroll-dependent
/// `PushFixed` or `PushSticky` inside its offscreen FBO (rare; falls back to
/// the dynamic path).
fn has_dynamic_in_offscreen_transform(items: &[DisplayItem]) -> bool {
    let mut i = 0;
    while i < items.len() {
        if let DisplayItem::PushTransform(t) = &items[i] {
            let mut depth = 1;
            let mut j = i + 1;
            while j < items.len() && depth > 0 {
                match items[j] {
                    DisplayItem::PushTransform(_) => depth += 1,
                    DisplayItem::PopTransform => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            let inner = &items[i + 1..j.saturating_sub(1).min(items.len())];
            if !is_pure_2d_transform(t, inner)
                && inner.iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. }))
            {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn resolve_cached_scissor(local_clip: Option<BakedClip>, resolved: &[Mat4], base: ScissorRect) -> ScissorRect {
    match local_clip {
        Some(BakedClip { scissor: (sp, r), .. }) => {
            let m = resolved[sp.0 as usize];
            let p0 = m.transform_point(r[0], r[1]);
            let p1 = m.transform_point(r[0] + r[2], r[1] + r[3]);
            let box_sc = ScissorRect::new(
                p0[0].round() as i32,
                p0[1].round().clamp(-1e6, 1e6) as i32,
                (p1[0].round() - p0[0].round()).max(0.0) as i32,
                (p1[1].round() - p0[1].round()).clamp(0.0, 1e6) as i32,
            );
            base.intersect(box_sc)
        }
        None => base,
    }
}

fn resolve_cached_rounded_clip(local_clip: Option<BakedClip>, resolved: &[Mat4]) -> RoundedClip {
    match local_clip.and_then(|c| c.rounded) {
        Some((sp, r, radii)) => {
            let m = resolved[sp.0 as usize];
            let p0 = m.transform_point(r[0], r[1]);
            let p1 = m.transform_point(r[0] + r[2], r[1] + r[3]);
            RoundedClip {
                rect: [p0[0], p0[1], (p1[0] - p0[0]).max(0.0), (p1[1] - p0[1]).max(0.0)],
                radii,
            }
        }
        None => RoundedClip::NONE,
    }
}

fn set_op_rounded_clip(op: &mut DrawOp, rc: RoundedClip) {
    match op {
        DrawOp::Rects { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::Borders { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::Shadows { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::Gradients { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::Glyphs { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::Images { instances, .. } => {
            for i in instances {
                i.clip_rect = rc.rect;
                i.clip_radii = rc.radii;
            }
        }
        DrawOp::YuvVideo { instance, .. } => {
            instance.clip_rect = rc.rect;
            instance.clip_radii = rc.radii;
        }
        DrawOp::CompositeTarget { clip, .. } => *clip = rc,
        DrawOp::BackdropBlur { .. } => {}
    }
}

fn persp_mat4(d: f32, origin: [f32; 2], scale: f32) -> Mat4 {
    let p = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, -1.0 / d.max(1.0),
        0.0, 0.0, 0.0, 1.0,
    ];
    Mat4::from_3d_around(p, origin, scale)
}

fn is_back_facing(m: &[f32; 16]) -> bool {
    let h = [
        m[0], m[1], m[3],
        m[4], m[5], m[7],
        m[12], m[13], m[15],
    ];
    let det_h = h[0] * (h[4] * h[8] - h[7] * h[5])
        - h[3] * (h[1] * h[8] - h[7] * h[2])
        + h[6] * (h[1] * h[5] - h[4] * h[2]);
    if det_h.abs() < 1e-9 || !det_h.is_finite() {
        return true;
    }
    let minor = |c0: usize, c1: usize, c2: usize, r0: usize, r1: usize, r2: usize| -> f32 {
        let a = m[c0 * 4 + r0];
        let b = m[c1 * 4 + r0];
        let c = m[c2 * 4 + r0];
        let d = m[c0 * 4 + r1];
        let e = m[c1 * 4 + r1];
        let f = m[c2 * 4 + r1];
        let g = m[c0 * 4 + r2];
        let hh = m[c1 * 4 + r2];
        let i = m[c2 * 4 + r2];
        a * (e * i - f * hh) - b * (d * i - f * g) + c * (d * hh - e * g)
    };
    let det_m = m[0] * minor(1, 2, 3, 1, 2, 3)
        - m[4] * minor(0, 2, 3, 1, 2, 3)
        + m[8] * minor(0, 1, 3, 1, 2, 3)
        - m[12] * minor(0, 1, 2, 1, 2, 3);
    if det_m.abs() > 1e-9 {
        det_h / det_m <= 0.0
    } else {
        (m[0] * m[5] - m[1] * m[4]) <= 0.0
    }
}

fn make_composite_op(layer: &CachedOffscreenLayer, tid: TargetId, scissor: ScissorRect, clip: RoundedClip, resolved: &[Mat4]) -> DrawOp {
    let base_mat = match layer.matrix3d {
        Some(m3d) => Mat4::from_3d_around(m3d, layer.transform_origin, layer.scale),
        None => Mat4::translation(layer.translate[0], layer.translate[1], 0.0)
            .mul(Mat4::from_2d_around(layer.matrix, layer.transform_origin)),
    };
    let local_mat = match layer.parent_persp {
        Some((d, po)) => persp_mat4(d, po, layer.scale).mul(base_mat),
        None => base_mat,
    };
    let world_mat = resolved[layer.parent_spatial.0 as usize].mul(local_mat);
    DrawOp::CompositeTarget {
        scissor,
        source: tid,
        source_size: (layer.tw, layer.th),
        source_origin: layer.local_origin,
        transform: world_mat,
        filter: layer.filter,
        clip,
    }
}

/// Split an ordered [`slop_style::FilterOp`] chain into sequential GPU
/// `LayerFilter` stages `(color_matrix, blur_sigma, drop_shadow)`. Consecutive
/// color-only operations are combined into a single matrix stage, while `Blur`
/// and `DropShadow` each get their own stage to preserve exact execution order.
fn collapse_filter_stages(
    ops: &[slop_style::FilterOp],
    scale: f32,
) -> Vec<(Option<([f32; 12], f32)>, f32, Option<(f32, f32, f32, Color)>)> {
    let mut stages: Vec<(Option<([f32; 12], f32)>, f32, Option<(f32, f32, f32, Color)>)> = Vec::new();
    let mut cur_mat: Option<([f32; 12], f32)> = None;
    let flush_mat = |cur: &mut Option<([f32; 12], f32)>, out: &mut Vec<(Option<([f32; 12], f32)>, f32, Option<(f32, f32, f32, Color)>)>| {
        if let Some((m, a)) = cur.take() {
            if m != slop_style::FilterOp::IDENTITY_MATRIX || (a - 1.0).abs() > 1e-5 {
                out.push((Some((m, a)), 0.0, None));
            }
        }
    };
    for op in ops {
        if let Some((m, a)) = op.color_matrix() {
            cur_mat = Some(match cur_mat {
                Some((pm, pa)) => (slop_style::FilterOp::combine_matrices(pm, m), (pa * a).clamp(0.0, 1.0)),
                None => (m, a),
            });
        } else {
            flush_mat(&mut cur_mat, &mut stages);
            match *op {
                slop_style::FilterOp::Blur(b) => {
                    let s = b.clamp(0.0, 64.0) * scale;
                    if s > 0.01 {
                        stages.push((None, s, None));
                    }
                }
                slop_style::FilterOp::DropShadow { x, y, blur, color } => {
                    if color.a > 0 {
                        let sb = blur.clamp(0.0, 64.0) * 0.5 * scale;
                        stages.push((None, 0.0, Some((x * scale, y * scale, sb, Color::from_rgba8(color.r, color.g, color.b, color.a)))));
                    }
                }
                _ => {}
            }
        }
    }
    flush_mat(&mut cur_mat, &mut stages);
    stages
}

/// Split an ordered `backdrop-filter` chain into sequential GPU `BackdropBlur`
/// stages `(sigma, color_matrix)` preserving exact execution order.
fn collapse_backdrop_stages(ops: &[slop_style::FilterOp], scale: f32) -> Vec<(f32, Option<([f32; 12], f32)>)> {
    let mut stages: Vec<(f32, Option<([f32; 12], f32)>)> = Vec::new();
    let mut cur_mat: Option<([f32; 12], f32)> = None;
    let flush_mat = |cur: &mut Option<([f32; 12], f32)>, out: &mut Vec<(f32, Option<([f32; 12], f32)>)>| {
        if let Some((m, a)) = cur.take() {
            if m != slop_style::FilterOp::IDENTITY_MATRIX || (a - 1.0).abs() > 1e-5 {
                out.push((0.0, Some((m, a))));
            }
        }
    };
    for op in ops {
        if let Some((m, a)) = op.color_matrix() {
            cur_mat = Some(match cur_mat {
                Some((pm, pa)) => (slop_style::FilterOp::combine_matrices(pm, m), (pa * a).clamp(0.0, 1.0)),
                None => (m, a),
            });
        } else if let slop_style::FilterOp::Blur(b) = *op {
            flush_mat(&mut cur_mat, &mut stages);
            let s = b.clamp(0.0, 64.0) * scale;
            if s > 0.01 {
                stages.push((s, None));
            }
        }
    }
    flush_mat(&mut cur_mat, &mut stages);
    stages
}

fn ensure_cached_layer(
    layer_idx: usize,
    layers: &mut [CachedOffscreenLayer],
    cached_layer_bytes: &mut usize,
    resolved: &[Mat4],
    renderer: &mut GpuRenderer,
    offscreen_passes: &mut Vec<RenderPass>,
    temp_targets: &mut Vec<TargetId>,
) -> Result<TargetId, String> {
    if !layers[layer_idx].has_live_content
        && let Some(tid) = layers[layer_idx].cached_target
    {
        return Ok(tid);
    }
    // Ensure any nested offscreen layers referenced inside this layer's ops first.
    let nested_indices: Vec<usize> = layers[layer_idx]
        .ops
        .iter()
        .filter_map(|cop| match cop.kind {
            CachedOpKind::CompositeLayer(idx) => Some(idx),
            CachedOpKind::Draw(_) => None,
        })
        .collect();
    let mut nested_tids: Vec<(usize, TargetId)> = Vec::with_capacity(nested_indices.len());
    for nidx in nested_indices {
        let ntid = ensure_cached_layer(nidx, layers, cached_layer_bytes, resolved, renderer, offscreen_passes, temp_targets)?;
        nested_tids.push((nidx, ntid));
    }

    let (tw, th) = (layers[layer_idx].tw, layers[layer_idx].th);
    let tid = renderer.create_target(tw, th)?;
    let whole = ScissorRect::new(0, 0, tw as i32, th as i32);
    let mut child_pass = RenderPass::new(PassTarget::Offscreen(tid), tw, th, LoadOp::Clear(Color::TRANSPARENT));
    child_pass.ops.reserve(layers[layer_idx].ops.len());
    let mut nested_cursor = 0;
    for cop in &layers[layer_idx].ops {
        let sc = resolve_cached_scissor(cop.local_clip, resolved, whole);
        if sc.is_empty() {
            if matches!(cop.kind, CachedOpKind::CompositeLayer(_)) {
                nested_cursor += 1;
            }
            continue;
        }
        let rc = resolve_cached_rounded_clip(cop.local_clip, resolved);
        match &cop.kind {
            CachedOpKind::Draw(src_op) => {
                let mut op = src_op.clone();
                set_op_scissor(&mut op, sc);
                if rc.radii != [0.0; 4] {
                    set_op_rounded_clip(&mut op, rc);
                }
                if let (DrawOp::BackdropBlur { rect, .. }, Some((sp, r))) = (&mut op, cop.backdrop_local) {
                    let m = resolved[sp.0 as usize];
                    let p0 = m.transform_point(r[0], r[1]);
                    *rect = [p0[0].round(), p0[1].round(), r[2], r[3]];
                }
                child_pass.ops.push(op);
            }
            CachedOpKind::CompositeLayer(nidx) => {
                let (_, ntid) = nested_tids[nested_cursor];
                nested_cursor += 1;
                let nlayer = &layers[*nidx];
                child_pass.ops.push(make_composite_op(nlayer, ntid, sc, rc, resolved));
            }
        }
    }
    offscreen_passes.push(child_pass);

    let mut cur_tid = tid;
    let pre_filters = layers[layer_idx].pre_filters.clone();
    for pf in pre_filters {
        let next_tid = renderer.create_target(tw, th)?;
        let mut stage_pass = RenderPass::new(PassTarget::Offscreen(next_tid), tw, th, LoadOp::Clear(Color::TRANSPARENT));
        stage_pass.ops.push(DrawOp::CompositeTarget {
            scissor: whole,
            source: cur_tid,
            source_size: (tw, th),
            source_origin: [0.0, 0.0],
            transform: Mat4::IDENTITY,
            filter: pf,
            clip: RoundedClip::NONE,
        });
        offscreen_passes.push(stage_pass);
        temp_targets.push(cur_tid);
        cur_tid = next_tid;
    }

    let layer_bytes = (tw as usize).saturating_mul(th as usize).saturating_mul(4);
    if !layers[layer_idx].has_live_content && *cached_layer_bytes + layer_bytes <= MAX_CACHED_LAYER_BYTES {
        layers[layer_idx].cached_target = Some(cur_tid);
        *cached_layer_bytes += layer_bytes;
    } else {
        temp_targets.push(cur_tid);
    }
    Ok(cur_tid)
}

fn set_op_scissor(op: &mut DrawOp, sc: ScissorRect) {
    match op {
        DrawOp::Rects { scissor, .. }
        | DrawOp::Borders { scissor, .. }
        | DrawOp::Shadows { scissor, .. }
        | DrawOp::Gradients { scissor, .. }
        | DrawOp::Glyphs { scissor, .. }
        | DrawOp::Images { scissor, .. }
        | DrawOp::YuvVideo { scissor, .. }
        | DrawOp::BackdropBlur { scissor, .. }
        | DrawOp::CompositeTarget { scissor, .. } => *scissor = sc,
    }
}

#[allow(clippy::too_many_arguments)]
fn append_chrome(
    main_pass: &mut RenderPass,
    w: u32,
    h: u32,
    content_scissor: ScissorRect,
    left_px: i32,
    top_px: i32,
    scroll_y: f32,
    scale: f32,
    page_scale: f32,
    highlights: Option<(&[(f32, f32, f32, f32)], usize)>,
    selection: &[(f32, f32, f32, f32)],
    caret: Option<([f32; 4], (u32, u8))>,
    scrollbar: Option<(f32, f32, bool)>,
    toolbar: Option<(TextureId, u32, u32)>,
    sidebar: Option<(TextureId, u32, u32)>,
    loading_chrome: &LoadingChrome,
    overlay: Option<(TextureId, u32, u32)>,
) {
    let left_f = left_px as f32;
    if let Some((matches, current)) = highlights {
        let top_f = top_px as f32;
        for (i, &(x, y, rw, rh)) in matches.iter().enumerate() {
            let y0 = top_f + (y - scroll_y) * page_scale;
            if y0 + rh * page_scale < top_f || y0 > h as f32 {
                continue;
            }
            let col = if i == current { Color::from_rgb_u32(0xff9632, 180) } else { Color::from_rgb_u32(0xffea00, 140) };
            main_pass.push_rect(
                content_scissor,
                rect_instance([left_f + x * page_scale, y0, rw * page_scale, rh * page_scale], [0.0; 4], col, RoundedClip::NONE, SpatialId(0)),
            );
        }
    }

    if !selection.is_empty() {
        let top_f = top_px as f32;
        let sel_col = Color::from_rgb_u32(0x1a73e8, 90);
        for &(x, y, rw, rh) in selection {
            let y0 = top_f + (y - scroll_y) * page_scale;
            if y0 + rh * page_scale < top_f || y0 > h as f32 {
                continue;
            }
            main_pass.push_rect(
                content_scissor,
                rect_instance([left_f + x * page_scale, y0, rw * page_scale, rh * page_scale], [0.0; 4], sel_col, RoundedClip::NONE, SpatialId(0)),
            );
        }
    }

    // The editing host's caret: at least a device pixel wide, on whole pixels.
    if let Some(([x, y, cw, ch], (rgb, alpha))) = caret {
        let top_f = top_px as f32;
        let y0 = (top_f + (y - scroll_y) * page_scale).round();
        let hh = (ch * page_scale).round();
        if y0 + hh >= top_f && y0 <= h as f32 {
            main_pass.push_rect(
                content_scissor,
                rect_instance([(left_f + x * page_scale).round(), y0, (cw * page_scale).round().max(1.0), hh], [0.0; 4], Color::from_rgb_u32(rgb, alpha), RoundedClip::NONE, SpatialId(0)),
            );
        }
    }

    let page_w = (content_scissor.x + content_scissor.w).max(1) as f32;
    let page_bottom = (content_scissor.y + content_scissor.h).max(top_px.max(0) + 1) as f32;
    if let Some((content_h, scroll_scaled, active)) = scrollbar
        && let Some(bar) = view::Scrollbar::new_from(page_bottom, content_h, scroll_scaled, scale, top_px as f32 / scale.max(0.01))
    {
        let full_sc = ScissorRect::new(0, 0, w as i32, h as i32);
        let bar_w = (12.0 * scale).round();
        let track_x = page_w - bar_w;
        if active {
            main_pass.push_rect(
                full_sc,
                rect_instance([track_x, bar.track_top, bar_w, bar.track_len], [0.0; 4], Color::from_rgb_u32(0x000000, 14), RoundedClip::NONE, SpatialId(0)),
            );
        }
        let margin = (2.0 * scale).max(1.0);
        let thumb_w = (bar_w - 2.0 * margin).max(3.0);
        let r = thumb_w * 0.5;
        let thumb_col = Color::from_rgb_u32(0x000000, if active { 140 } else { 85 });
        main_pass.push_rect(
            full_sc,
            rect_instance([track_x + margin, bar.thumb_y, thumb_w, bar.thumb_h], [r; 4], thumb_col, RoundedClip::NONE, SpatialId(0)),
        );
    }

    let full_sc = ScissorRect::new(0, 0, w as i32, h as i32);
    if let Some((tex, tw, th)) = toolbar {
        main_pass.push_image(
            full_sc,
            tex,
            None,
            true,
            ImageInstance {
                rect: [0.0, 0.0, tw as f32, th as f32],
                uv: [0.0, 0.0, 1.0, 1.0],
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                tint_color: [0.0; 4],
                tint_mode: 0,
            },
        );
        // Native GPU loading progress bar along the bottom edge of the toolbar.
        if let Some(done) = loading_chrome.progress {
            let bar_h = (2.5 * scale).round().max(2.0);
            let bar_w = (w as f32 * done.clamp(0.03, 1.0)).round().max(2.0);
            let bar_y = (th as f32 - bar_h).max(0.0);
            main_pass.push_rect(
                full_sc,
                rect_instance(
                    [0.0, bar_y, bar_w, bar_h],
                    [0.0; 4],
                    Color::from_rgb_u32(loading_chrome.accent_rgb, 255),
                    RoundedClip::NONE,
                    SpatialId(0),
                ),
            );
        }
    }

    if let Some((tex, sw, sh)) = sidebar {
        main_pass.push_image(
            full_sc,
            tex,
            None,
            true,
            ImageInstance {
                rect: [0.0, top_px.max(0) as f32, sw as f32, sh as f32],
                uv: [0.0, 0.0, 1.0, 1.0],
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                tint_color: [0.0; 4],
                tint_mode: 0,
            },
        );
    }

    if toolbar.is_some() || sidebar.is_some() {
        // Native GPU 60-fps rotating dot-ring spinner inside each loading tab
        // (horizontal strip or vertical sidebar).
        for &[sx, sy, sw, sh] in &loading_chrome.spinners {
            let cx = sx + sw * 0.5;
            let cy = sy + sh * 0.5;
            let ring_r = 5.2 * scale;
            let dot_r = (1.5 * scale).max(1.2);
            const DOTS: usize = 8;
            for i in 0..DOTS {
                let frac = i as f32 / DOTS as f32;
                let a = loading_chrome.angle_rad + frac * std::f32::consts::TAU;
                let dx = cx + a.cos() * ring_r - dot_r;
                let dy = cy + a.sin() * ring_r - dot_r;
                let alpha = (40.0 + 215.0 * frac).round() as u8;
                main_pass.push_rect(
                    full_sc,
                    rect_instance(
                        [dx, dy, dot_r * 2.0, dot_r * 2.0],
                        [dot_r; 4],
                        Color::from_rgb_u32(loading_chrome.accent_rgb, alpha),
                        RoundedClip::NONE,
                        SpatialId(0),
                    ),
                );
            }
        }
    }

    if let Some((tex, ow, oh)) = overlay {
        main_pass.push_image(
            full_sc,
            tex,
            None,
            true,
            ImageInstance {
                rect: [0.0, 0.0, ow as f32, oh as f32],
                uv: [0.0, 0.0, 1.0, 1.0],
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                tint_color: [0.0; 4],
                tint_mode: 0,
            },
        );
    }
}

/// Extract a straight-alpha RGBA8 overlay by painting `draw` onto two scratch
/// canvases (black and white) and taking the difference for alpha. Only called
/// when a floating overlay (menu, console, bug dialog, etc.) is open.
pub fn rasterize_chrome_overlay(width: usize, height: usize, mut draw: impl FnMut(&mut Canvas)) -> Vec<u8> {
    let mut white = Canvas::new(width, height);
    let mut black = Canvas::new(width, height);
    white.clear(0xffffff);
    black.clear(0x000000);
    draw(&mut white);
    draw(&mut black);
    let mut rgba = vec![0u8; width * height * 4];
    for ((&wp, &bp), dst) in white.pixels.iter().zip(&black.pixels).zip(rgba.chunks_exact_mut(4)) {
        if wp == 0xffffff && bp == 0 {
            continue;
        }
        let (wr, wg, wb) = (((wp >> 16) & 0xff) as i32, ((wp >> 8) & 0xff) as i32, (wp & 0xff) as i32);
        let (br, bg, bb) = (((bp >> 16) & 0xff) as i32, ((bp >> 8) & 0xff) as i32, (bp & 0xff) as i32);
        let a = (255 - (wr - br)).max(255 - (wg - bg)).max(255 - (wb - bb)).clamp(0, 255) as u32;
        if a == 0 {
            continue;
        }
        if a == 255 {
            dst[0] = br as u8;
            dst[1] = bg as u8;
            dst[2] = bb as u8;
            dst[3] = 255;
        } else {
            dst[0] = ((br as u32 * 255 + a / 2) / a).min(255) as u8;
            dst[1] = ((bg as u32 * 255 + a / 2) / a).min(255) as u8;
            dst[2] = ((bb as u32 * 255 + a / 2) / a).min(255) as u8;
            dst[3] = a as u8;
        }
    }
    rgba
}

/// Compute Peak Signal-to-Noise Ratio (dB) between two `Canvas` buffers from
/// `start_row` downward (e.g. below the toolbar). Returns `f64::INFINITY` for
/// bit-identical frames.
pub fn psnr_canvas_from_row(a: &Canvas, b: &Canvas, start_row: usize) -> f64 {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    if w == 0 || start_row >= h {
        return f64::INFINITY;
    }
    let mut sse = 0.0f64;
    let mut count = 0usize;
    for y in start_row..h {
        let ra = &a.pixels[y * a.width..y * a.width + w];
        let rb = &b.pixels[y * b.width..y * b.width + w];
        for (&pa, &pb) in ra.iter().zip(rb) {
            for shift in [16, 8, 0] {
                let d = ((pa >> shift) & 0xff) as f64 - ((pb >> shift) & 0xff) as f64;
                sse += d * d;
            }
        }
        count += w;
    }
    let mse = sse / (count as f64 * 3.0);
    if mse <= 1e-12 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// Convenience helper for headless GPU rendering of a page into a `Canvas`
/// (used by `SLOP_GPU_SCREENSHOT=1` and tests).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn render_page_headless_gpu(
    width: u32,
    height: u32,
    fonts: &mut FontLibrary,
    layout: &LayoutResult,
    images: &PageImages<'_>,
    scroll_y: f32,
    scale: f32,
    top_px: i32,
) -> Result<(Canvas, FrameStats), String> {
    let mut gpu = GpuState::new_headless(width, height)?;
    let stats = gpu.render_browser_frame(
        width,
        height,
        fonts,
        Some(layout),
        Some(images),
        scroll_y,
        scale,
        scale,
        top_px,
        None,
        &[],
        None,
        None,
        None,
        false,
    )?;
    let mut canvas = Canvas::new(width as usize, height as usize);
    gpu.readback_to_canvas(&mut canvas)?;
    Ok((canvas, stats))
}

// ============================================================================
// Baked CachedPageScene builder (zero-rebuild scroll via SpatialTree)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn build_cached_scene(
    gpu: &mut GpuRenderer,
    node_versions: &mut HashMap<NodeId, (usize, u32, u32, u64)>,
    next_version: &mut u64,
    fonts: &mut FontLibrary,
    layout: &LayoutResult,
    images: &PageImages<'_>,
    scale: f32,
    left_px: i32,
    top_px: i32,
    key: SceneKey,
) -> CachedPageScene {
    let mut builder = FrameBuilder::new(gpu, node_versions, next_version, 1, 1);
    let root_sp = if left_px != 0 {
        builder.spatials.push(SpatialId(0), SpatialKind::Offset { dx: left_px as f64, dy: 0.0 })
    } else {
        SpatialId(0)
    };
    let page_spatial = builder.spatials.push(root_sp, SpatialKind::PageScroll { top_px: top_px as f64, scale: scale as f64 });
    let fixed_spatial = builder.spatials.push(root_sp, SpatialKind::Offset { dx: 0.0, dy: top_px as f64 });
    let mut ops: Vec<CachedOp> = Vec::new();
    let mut clip_stack: Vec<BakedClip> = Vec::new();
    builder.bake_items(&mut ops, fonts, &layout.items, images, scale, page_spatial, fixed_spatial, &mut clip_stack, true, None, false);
    CachedPageScene {
        key,
        background: Color::from_rgb_u32(slop_layout::rgb(layout.background), 255),
        spatials: builder.spatials,
        gradient_stops: builder.gradient_stops,
        ops,
        offscreen_layers: builder.offscreen_layers,
        cached_layer_bytes: 0,
        animated_nodes: builder.animated_nodes,
        scroll_nodes: builder.scroll_nodes,
    }
}

fn intersect_f32_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Maximum vertical span (device pixels) of one cached batch before starting
/// a new band so off-screen content culls cleanly on tall pages.
const MAX_BATCH_SPAN_Y: f32 = 512.0;

fn can_merge_band(last: &CachedOp, sp: SpatialId, y0: f32, y1: f32, clip: Option<BakedClip>) -> bool {
    last.bounds_spatial == sp
        && last.local_clip == clip
        && (last.y_bounds.1.max(y1) - last.y_bounds.0.min(y0)) <= MAX_BATCH_SPAN_Y
}

fn push_cached_rect(ops: &mut Vec<CachedOp>, clip: Option<BakedClip>, inst: slop_gpu::RectInstance) {
    let sp = SpatialId(inst.spatial_id);
    let (y0, y1) = (inst.rect[1], inst.rect[1] + inst.rect[3]);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Rects { instances, .. }) = &mut last.kind
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Rects { scissor: ScissorRect::default(), instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

fn push_cached_border(ops: &mut Vec<CachedOp>, clip: Option<BakedClip>, inst: BorderInstance) {
    let sp = SpatialId(inst.spatial_id);
    let (y0, y1) = (inst.rect[1] - 1.0, inst.rect[1] + inst.rect[3] + 1.0);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Borders { instances, .. }) = &mut last.kind
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Borders { scissor: ScissorRect::default(), instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

fn push_cached_shadow(ops: &mut Vec<CachedOp>, clip: Option<BakedClip>, inst: ShadowInstance) {
    let sp = SpatialId(inst.spatial_id);
    let pad = inst.params[2] * 3.0 + inst.params[3].abs() + inst.params[1].abs() + 2.0;
    let (y0, y1) = (inst.box_rect[1] - pad, inst.box_rect[1] + inst.box_rect[3] + pad);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Shadows { instances, .. }) = &mut last.kind
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Shadows { scissor: ScissorRect::default(), instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

fn push_cached_gradient(ops: &mut Vec<CachedOp>, clip: Option<BakedClip>, inst: GradientInstance) {
    let sp = SpatialId(inst.spatial_id);
    let (y0, y1) = (inst.rect[1], inst.rect[1] + inst.rect[3]);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Gradients { instances, .. }) = &mut last.kind
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Gradients { scissor: ScissorRect::default(), instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

fn push_cached_glyph(ops: &mut Vec<CachedOp>, clip: Option<BakedClip>, atlas: TextureId, is_color: bool, nearest: bool, inst: GlyphInstance) {
    let sp = SpatialId(inst.spatial_id);
    let (y0, y1) = (inst.rect[1], inst.rect[1] + inst.rect[3]);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Glyphs { atlas: a, is_color: ic, nearest: nr, instances, .. }) = &mut last.kind
        && *a == atlas
        && *ic == is_color
        && *nr == nearest
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Glyphs { scissor: ScissorRect::default(), atlas, is_color, nearest, instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

fn push_cached_image(
    ops: &mut Vec<CachedOp>,
    clip: Option<BakedClip>,
    texture: TextureId,
    mask_texture: Option<(TextureId, [f32; 4])>,
    inst: ImageInstance,
) {
    let sp = SpatialId(inst.spatial_id);
    let (y0, y1) = (inst.rect[1], inst.rect[1] + inst.rect[3]);
    if let Some(last) = ops.last_mut()
        && can_merge_band(last, sp, y0, y1, clip)
        && let CachedOpKind::Draw(DrawOp::Images { texture: t, mask_texture: m, nearest: false, instances, .. }) = &mut last.kind
        && *t == texture
        && *m == mask_texture
    {
        last.y_bounds = (last.y_bounds.0.min(y0), last.y_bounds.1.max(y1));
        instances.push(inst);
        return;
    }
    ops.push(CachedOp {
        kind: CachedOpKind::Draw(DrawOp::Images { scissor: ScissorRect::default(), texture, mask_texture, nearest: false, instances: vec![inst] }),
        bounds_spatial: sp,
        y_bounds: (y0, y1),
        local_clip: clip,
        backdrop_local: None,
    });
}

// ============================================================================
// DisplayItem -> slop_gpu::Frame translation (both baked & dynamic paths)
// ============================================================================

struct FrameBuilder<'a> {
    gpu: &'a mut GpuRenderer,
    node_versions: &'a mut HashMap<NodeId, (usize, u32, u32, u64)>,
    next_version: &'a mut u64,
    spatials: SpatialTree,
    gradient_stops: Vec<GradientStop>,
    child_passes: Vec<RenderPass>,
    temp_targets: Vec<TargetId>,
    offscreen_layers: Vec<CachedOffscreenLayer>,
    animated_nodes: HashMap<NodeId, Vec<AnimatedTarget>>,
    scroll_nodes: HashMap<NodeId, Vec<ScrollNodeTarget>>,
    width: u32,
    height: u32,
}

impl<'a> FrameBuilder<'a> {
    fn new(
        gpu: &'a mut GpuRenderer,
        node_versions: &'a mut HashMap<NodeId, (usize, u32, u32, u64)>,
        next_version: &'a mut u64,
        width: u32,
        height: u32,
    ) -> Self {
        FrameBuilder {
            gpu,
            node_versions,
            next_version,
            spatials: SpatialTree::new(),
            gradient_stops: Vec::new(),
            child_passes: Vec::new(),
            temp_targets: Vec::new(),
            offscreen_layers: Vec::new(),
            animated_nodes: HashMap::new(),
            scroll_nodes: HashMap::new(),
            width,
            height,
        }
    }

    fn finish(self, main_pass: RenderPass, scroll_y: f64) -> (Frame, Vec<TargetId>) {
        let mut passes = self.child_passes;
        passes.push(main_pass);
        let frame = Frame {
            width: self.width,
            height: self.height,
            spatials: self.spatials.resolve(scroll_y),
            gradient_stops: self.gradient_stops,
            passes,
        };
        (frame, self.temp_targets)
    }

    /// Bake `items` into `CachedOp`s using `SpatialTree` so `scroll_y` can
    /// change without revisiting display items or shaping glyphs again.
    #[allow(clippy::too_many_arguments)]
    fn bake_items(
        &mut self,
        ops: &mut Vec<CachedOp>,
        fonts: &mut FontLibrary,
        items: &[DisplayItem],
        images: &PageImages<'_>,
        scale: f32,
        mut spatial: SpatialId,
        fixed_spatial: SpatialId,
        clips: &mut Vec<BakedClip>,
        nearest_text: bool,
        bounds_override: Option<(SpatialId, (f32, f32))>,
        in_offscreen: bool,
    ) {
        let start_ops = ops.len();
        let mut spatial_stack: Vec<SpatialId> = Vec::new();
        let mut next = 0;
        while next < items.len() {
            let item = &items[next];
            next += 1;
            let clip = clips.last().copied();
            match item {
                DisplayItem::PushTransform(t) => {
                    let mut depth = 1;
                    let mut end = next;
                    while end < items.len() {
                        match items[end] {
                            DisplayItem::PushTransform(_) => depth += 1,
                            DisplayItem::PopTransform => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        end += 1;
                    }
                    let inner = &items[next..end.min(items.len())];
                    next = end + 1;
                    let [a, b, c, d] = t.matrix;
                    if t.matrix3d.is_none() && (a * d - b * c).abs() < 1e-6 && t.node.is_none() {
                        continue; // static scale(0): flattened to nothing
                    }
                    let eff_p3d = t.preserve_3d && !is_grouping_flattened_gpu(t);
                    if t.backface_hidden && !eff_p3d && t.node.is_none() && is_back_facing(&slop_layout::transform_doc_matrix(t)) {
                        continue;
                    }
                    if eff_p3d {
                        let root_m_doc = slop_layout::transform_doc_matrix(t);
                        let mut planes = Vec::new();
                        collect_gpu_3d_planes(inner, root_m_doc, t, &mut planes);
                        planes.sort_by(|a, b| {
                            let za = gpu_plane_depth(a);
                            let zb = gpu_plane_depth(b);
                            if (za - zb).abs() > 1e-3 {
                                za.partial_cmp(&zb).unwrap_or(std::cmp::Ordering::Equal)
                            } else {
                                a.order.cmp(&b.order)
                            }
                        });
                        for plane in &planes {
                            if plane.template.backface_hidden && is_back_facing(&plane.m_doc) {
                                continue;
                            }
                            let flat_t = Transform {
                                bounds: plane.bounds,
                                origin: [0.0, 0.0],
                                matrix: [1.0, 0.0, 0.0, 1.0],
                                matrix3d: Some(plane.m_doc),
                                translate: [0.0, 0.0],
                                preserve_3d: false,
                                parent_persp: None,
                                ..plane.template.clone()
                            };
                            let mut wrapped = Vec::with_capacity(plane.items.len() + 2);
                            wrapped.push(DisplayItem::PushTransform(Box::new(flat_t)));
                            wrapped.extend(plane.items.iter().cloned());
                            wrapped.push(DisplayItem::PopTransform);
                            self.bake_items(ops, fonts, &wrapped, images, scale, spatial, fixed_spatial, clips, false, bounds_override, in_offscreen);
                        }
                        continue;
                    }
                    let tx_px = t.translate[0] * scale;
                    let ty_px = t.translate[1] * scale;
                    if is_pure_2d_transform(t, inner) {
                        let origin = [t.origin[0] * scale, t.origin[1] * scale];
                        let base_mat = match t.matrix3d {
                            Some(m3d) => Mat4::from_3d_around(m3d, origin, scale),
                            None => Mat4::translation(tx_px, ty_px, 0.0).mul(Mat4::from_2d_around(t.matrix, origin)),
                        };
                        let mat = match t.parent_persp {
                            Some((d, [pox, poy])) => persp_mat4(d, [pox * scale, poy * scale], scale).mul(base_mat),
                            None => base_mat,
                        };
                        let child_sp = self.spatials.push(spatial, SpatialKind::Transform(mat));
                        // Compute conservative Y bounds in the outermost non-rotated parent spatial.
                        let [bx, by, bw, bh] = t.bounds.map(|v| v * scale);
                        let pts = [
                            mat.transform_point(bx, by),
                            mat.transform_point(bx + bw, by),
                            mat.transform_point(bx, by + bh),
                            mat.transform_point(bx + bw, by + bh),
                        ];
                        let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min) - 4.0;
                        let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max) + 4.0;
                        let ov = bounds_override.unwrap_or((spatial, (min_y, max_y)));
                        let op_start = ops.len();
                        self.bake_items(ops, fonts, inner, images, scale, child_sp, fixed_spatial, clips, false, Some(ov), in_offscreen);
                        let op_end = ops.len();
                        if !in_offscreen
                            && bounds_override.is_none()
                            && let Some(node) = t.node
                        {
                            self.animated_nodes.entry(node).or_default().push(AnimatedTarget::Spatial {
                                spatial_id: child_sp,
                                origin_px: origin,
                                bounds_css: t.bounds,
                                op_range: op_start..op_end,
                                scale,
                            });
                        }
                    } else {
                        // Offscreen FBO layer (`filter`, `blur`, `drop-shadow`, animated `opacity`, or clipped/nested transform).
                        let [bx0, by0, bw, bh] = mask_layer_bounds(t);
                        let filter_pad = t.filter.as_deref().map_or(0.0, |ops| view::filter_pad_css(ops, bw, bh));
                        let pad = 2.0 + filter_pad;
                        let snap_x = ((bx0 * scale).round() - bx0 * scale) / scale;
                        let snap_y = ((by0 * scale).round() - by0 * scale) / scale;
                        let (bx, by) = (bx0 + snap_x, by0 + snap_y);
                        let tw = ((bw + 2.0 * pad) * scale).ceil().max(0.0) as u32;
                        let th = ((bh + 2.0 * pad) * scale).ceil().max(0.0) as u32;
                        let max_dim = self.gpu.info().max_texture_size.min(4096);
                        if tw == 0 || th == 0 || tw > max_dim || th > max_dim {
                            self.bake_items(ops, fonts, inner, images, scale, spatial, fixed_spatial, clips, false, bounds_override, in_offscreen);
                            continue;
                        }
                        let shifted: Vec<DisplayItem> = inner
                            .iter()
                            .map(|it| {
                                let mut c = it.clone();
                                c.translate(snap_x - (bx - pad), snap_y - (by - pad));
                                c
                            })
                            .collect();
                        let mut child_ops: Vec<CachedOp> = Vec::new();
                        let mut child_clips: Vec<BakedClip> = Vec::new();
                        self.bake_items(&mut child_ops, fonts, &shifted, images, scale, SpatialId(0), SpatialId(0), &mut child_clips, false, None, true);
                        let has_live_content = child_ops.iter().any(|cop| match &cop.kind {
                            CachedOpKind::Draw(DrawOp::YuvVideo { .. }) => true,
                            CachedOpKind::CompositeLayer(idx) => self.offscreen_layers[*idx].has_live_content,
                            _ => false,
                        });
                        let local_origin = [(bx - pad) * scale, (by - pad) * scale];
                        let transform_origin = [(t.origin[0] + snap_x) * scale, (t.origin[1] + snap_y) * scale];
                        let parent_persp = t.parent_persp.map(|(d, [pox, poy])| (d, [(pox + snap_x) * scale, (poy + snap_y) * scale]));
                        let base_mat = match t.matrix3d {
                            Some(m3d) => Mat4::from_3d_around(m3d, transform_origin, scale),
                            None => Mat4::translation(tx_px, ty_px, 0.0).mul(Mat4::from_2d_around(t.matrix, transform_origin)),
                        };
                        let local_mat = match parent_persp {
                            Some((d, po)) => persp_mat4(d, po, scale).mul(base_mat),
                            None => base_mat,
                        };
                        let pts = [
                            local_mat.transform_point(local_origin[0], local_origin[1]),
                            local_mat.transform_point(local_origin[0] + tw as f32, local_origin[1]),
                            local_mat.transform_point(local_origin[0], local_origin[1] + th as f32),
                            local_mat.transform_point(local_origin[0] + tw as f32, local_origin[1] + th as f32),
                        ];
                        let extra_y = filter_pad * scale + 4.0;
                        let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min) - extra_y;
                        let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max) + extra_y;
                        let mask_texture = layer_mask_texture(self.gpu, images, t, [bx0 - pad, by0 - pad], tw, th, pad, scale);
                        let mut stages = t.filter.as_deref().map_or_else(Vec::new, |ops| collapse_filter_stages(ops, scale));
                        let (last_cm, last_blur, last_shadow) = stages.pop().unwrap_or((None, 0.0, None));
                        let pre_filters: Vec<LayerFilter> = stages
                            .into_iter()
                            .map(|(cm, b, sh)| LayerFilter {
                                color_matrix: cm,
                                opacity: 1.0,
                                blur_sigma: b,
                                drop_shadow: sh,
                                blend_mode: BlendMode::Normal,
                                mask_texture: None,
                            })
                            .collect();
                        let filter = LayerFilter {
                            color_matrix: last_cm,
                            opacity: t.opacity.unwrap_or(1.0).clamp(0.0, 1.0),
                            blur_sigma: last_blur,
                            drop_shadow: last_shadow,
                            blend_mode: map_blend_mode(t.blend_mode),
                            mask_texture,
                        };
                        let layer_idx = self.offscreen_layers.len();
                        self.offscreen_layers.push(CachedOffscreenLayer {
                            parent_spatial: spatial,
                            tw,
                            th,
                            local_origin,
                            transform_origin,
                            matrix: t.matrix,
                            matrix3d: t.matrix3d,
                            parent_persp,
                            scale,
                            translate: [tx_px, ty_px],
                            pre_filters,
                            filter,
                            ops: child_ops,
                            has_live_content,
                            cached_target: None,
                        });
                        let op_idx = ops.len();
                        ops.push(CachedOp {
                            kind: CachedOpKind::CompositeLayer(layer_idx),
                            bounds_spatial: spatial,
                            y_bounds: (min_y, max_y),
                            local_clip: clip,
                            backdrop_local: None,
                        });
                        if !in_offscreen
                            && let Some(node) = t.node
                        {
                            self.animated_nodes.entry(node).or_default().push(AnimatedTarget::OffscreenLayer {
                                layer_idx,
                                op_idx,
                                bounds_css: t.bounds,
                                shadow_extra_px: extra_y,
                                scale,
                            });
                        }
                    }
                }
                DisplayItem::Rect { x, y, w, h, color, alpha, .. } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let x1 = ((*x + *w) * scale).round().max(x0 + 1.0);
                    let y1 = ((*y + *h) * scale).round().max(y0 + 1.0);
                    push_cached_rect(ops, clip, rect_instance([x0, y0, x1 - x0, y1 - y0], [0.0; 4], Color::from_rgb_u32(*color, *alpha), RoundedClip::NONE, spatial));
                }
                DisplayItem::RoundRect { x, y, w, h, radii, corner_shape, color, alpha, .. } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    let sr = radii.map(|v| (v * scale).max(0.0));
                    if !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let (tw, th) = (dw as u32, dh as u32);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), *color), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 4);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else {
                            let cov = crate::mask_coverage::superellipse_rect_coverage(tw as usize, th as usize, sr, *corner_shape);
                            let rgba = superellipse_cov_to_rgba(&cov, *color);
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        };
                        if let Some(tex) = tex {
                            push_cached_image(
                                ops,
                                clip,
                                tex,
                                None,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: *alpha as f32 / 255.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    push_cached_rect(ops, clip, rect_instance([x0, y0, dw, dh], sr, Color::from_rgb_u32(*color, *alpha), RoundedClip::NONE, spatial));
                }
                DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, radii, corner_shape, color, alpha, inset } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    if !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let sr = radii.map(|v| (v * scale).max(0.0));
                        let (sdx, sdy, sb, ssp) = (*dx * scale, *dy * scale, *blur * scale, *spread * scale);
                        if *inset {
                            let (tw, th) = (dw as u32, dh as u32);
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), sdx.to_bits(), sdy.to_bits(), sb.to_bits(), ssp.to_bits(), *color), &mut hasher);
                            let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 6);
                            let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                                Some(t.id)
                            } else {
                                let cov = crate::view::superellipse_inset_shadow_coverage(tw as usize, th as usize, sr, *corner_shape, sdx, sdy, sb, ssp);
                                let rgba = superellipse_cov_to_rgba(&cov, *color);
                                self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                            };
                            if let Some(tex) = tex {
                                push_cached_image(
                                    ops,
                                    clip,
                                    tex,
                                    None,
                                    ImageInstance {
                                        rect: [x0, y0, dw, dh],
                                        uv: [0.0, 0.0, 1.0, 1.0],
                                        radii: [0.0; 4],
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        alpha: *alpha as f32 / 255.0,
                                        spatial_id: spatial.0,
                                        tint_color: [0.0; 4],
                                        tint_mode: 0,
                                    },
                                );
                            }
                        } else {
                            let (ox, oy, sw, sh, cov) = crate::view::superellipse_outer_shadow_coverage(dw as usize, dh as usize, sr, *corner_shape, sdx, sdy, sb, ssp);
                            if sw > 0 && sh > 0 && sw <= 4096 && sh <= 4096 {
                                let (tw, th) = (sw as u32, sh as u32);
                                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                                std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), sdx.to_bits(), sdy.to_bits(), sb.to_bits(), ssp.to_bits(), *color), &mut hasher);
                                let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 7);
                                let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                                    Some(t.id)
                                } else {
                                    let rgba = superellipse_cov_to_rgba(&cov, *color);
                                    self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                                };
                                if let Some(tex) = tex {
                                    push_cached_image(
                                        ops,
                                        clip,
                                        tex,
                                        None,
                                        ImageInstance {
                                            rect: [x0 + ox as f32, y0 + oy as f32, sw as f32, sh as f32],
                                            uv: [0.0, 0.0, 1.0, 1.0],
                                            radii: [0.0; 4],
                                            clip_rect: RoundedClip::NONE.rect,
                                            clip_radii: RoundedClip::NONE.radii,
                                            alpha: *alpha as f32 / 255.0,
                                            spatial_id: spatial.0,
                                            tint_color: [0.0; 4],
                                            tint_mode: 0,
                                        },
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if *inset {
                        if dw > 4096.0 || dh > 4096.0 {
                            continue;
                        }
                        let (tw, th) = (dw as u32, dh as u32);
                        let px = |v: f32| (v * scale).round() as i32;
                        let (ir, idx, idy, ib, isp) = (radii.map(px), px(*dx), px(*dy), px(*blur), px(*spread));
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(ir, idx, idy, ib, isp, *color), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 3);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else if let Some(rgba) = crate::view::rasterize_inset_shadow_rgba(tw as i32, th as i32, ir, idx, idy, ib, isp, *color) {
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        } else {
                            None
                        };
                        if let Some(tex) = tex {
                            push_cached_image(
                                ops,
                                clip,
                                tex,
                                None,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: *alpha as f32 / 255.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    push_cached_shadow(
                        ops,
                        clip,
                        ShadowInstance {
                            box_rect: [x0, y0, dw, dh],
                            radii: radii.map(|v| (v * scale).max(0.0)),
                            params: [*dx * scale, *dy * scale, (*blur * scale * 0.5).max(0.0), *spread * scale],
                            color: Color::from_rgb_u32(*color, *alpha).premul(),
                            clip_rect: RoundedClip::NONE.rect,
                            clip_radii: RoundedClip::NONE.radii,
                            spatial_id: spatial.0,
                        },
                    );
                }
                DisplayItem::Border { x, y, w, h, widths, colors, radii, corner_shape, .. } => {
                    if colors.iter().all(|c| c.1 == 0) {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    let bw = widths.map(|v| if v > 0.0 { (v * scale).round().max(1.0) } else { 0.0 });
                    if bw == [0.0; 4] {
                        continue;
                    }
                    let r = radii.map(|v| (v * scale).max(0.0));
                    if r != [0.0; 4] && !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let (tw, th) = (dw as u32, dh as u32);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(r.map(f32::to_bits), bw.map(f32::to_bits), *colors, corner_shape.map(f32::to_bits)), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 5);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else {
                            let rgba = crate::mask_coverage::superellipse_border_rgba(tw as usize, th as usize, r, bw, *colors, *corner_shape);
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        };
                        if let Some(tex) = tex {
                            push_cached_image(
                                ops,
                                clip,
                                tex,
                                None,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: 1.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    let cols = if r != [0.0; 4] {
                        let c = colors.iter().copied().find(|c| c.1 > 0).unwrap_or(colors[0]);
                        [Color::from_rgb_u32(c.0, c.1).premul(); 4]
                    } else {
                        colors.map(|(rgb, a)| Color::from_rgb_u32(rgb, a).premul())
                    };
                    push_cached_border(
                        ops,
                        clip,
                        BorderInstance {
                            rect: [x0, y0, dw, dh],
                            radii: r,
                            widths: bw,
                            colors: cols,
                            clip_rect: RoundedClip::NONE.rect,
                            clip_radii: RoundedClip::NONE.radii,
                            spatial_id: spatial.0,
                        },
                    );
                }
                DisplayItem::GapRule { x, y, w, h, vertical, style, color, alpha } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 {
                        continue;
                    }
                    for (rx, ry, rw, rh, rc, ra, is_dot) in crate::view::gap_rule_primitives(*x, *y, *w, *h, *vertical, *style, *color, *alpha) {
                        let x0 = (rx * scale).round();
                        let y0 = (ry * scale).round();
                        let dw = ((rx + rw) * scale).round() - x0;
                        let dh = ((ry + rh) * scale).round() - y0;
                        if dw <= 0.0 || dh <= 0.0 {
                            continue;
                        }
                        let radii = if is_dot { [dw.min(dh) * 0.5; 4] } else { [0.0; 4] };
                        push_cached_rect(ops, clip, rect_instance([x0, y0, dw, dh], radii, Color::from_rgb_u32(rc, ra), RoundedClip::NONE, spatial));
                    }
                }
                DisplayItem::BorderImage(bi) => {
                    if bi.alpha == 0 {
                        continue;
                    }
                    let [ax, ay, aw, ah] = bi.area();
                    let x0 = (ax * scale).round();
                    let y0 = (ay * scale).round();
                    let dw = ((ax + aw) * scale).round() - x0;
                    let dh = ((ay + ah) * scale).round() - y0;
                    if dw < 1.0 || dh < 1.0 || dw > 4096.0 || dh > 4096.0 {
                        continue;
                    }
                    let (tw, th) = (dw as u32, dh as u32);
                    let key = TextureKey::Vector(&**bi as *const _ as usize as u64, tw, th, 2);
                    let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                        Some(t.id)
                    } else if let Some(img) = crate::view::render_border_image(bi, images, scale, tw, th, None) {
                        self.gpu.get_or_upload_rgba(key, img.width, img.height, &img.rgba).ok().map(|t| t.id)
                    } else {
                        None
                    };
                    if let Some(tex) = tex {
                        push_cached_image(
                            ops,
                            clip,
                            tex,
                            None,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: bi.alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Backdrop { x, y, w, h, blur, filter, radii } => {
                    if *blur <= 0.0 && filter.is_none() {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw > 0.0 && dh > 0.0 {
                        let scaled_radii = radii.map(|r| (r * scale).max(0.0));
                        let stages = match filter.as_deref() {
                            Some(ops) if !ops.is_empty() => collapse_backdrop_stages(ops, scale),
                            _ if *blur > 0.01 => vec![(blur.clamp(0.0, 64.0) * scale, None)],
                            _ => Vec::new(),
                        };
                        for (sigma, color_matrix) in stages {
                            ops.push(CachedOp {
                                kind: CachedOpKind::Draw(DrawOp::BackdropBlur {
                                    scissor: ScissorRect::default(),
                                    rect: [x0, y0, dw, dh],
                                    sigma,
                                    color_matrix,
                                    radii: scaled_radii,
                                }),
                                bounds_spatial: spatial,
                                y_bounds: (y0, y0 + dh),
                                local_clip: clip,
                                backdrop_local: Some((spatial, [x0, y0, dw, dh])),
                            });
                        }
                    }
                }
                DisplayItem::Text { x, baseline, text, font, size, color, alpha } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let px = *size * scale;
                    let col = Color::from_rgb_u32(*color, *alpha).premul();
                    let mask_tex = self.gpu.mask_atlas_texture();
                    let color_tex = self.gpu.color_atlas_texture();
                    let (mw, mh) = self.gpu.mask_atlas_size();
                    let (cw, ch) = self.gpu.color_atlas_size();
                    fonts.get(*font).for_each_display_glyph(text, *x * scale, *baseline * scale, px, *color, f32::INFINITY, |g| match g.kind {
                        PlacedGlyphKind::Mask(bm) => {
                            let key = GlyphKey { face_id: g.face_id, glyph: g.glyph, size_bits: g.size_bits, quarter: g.quarter, color_key: 0 };
                            if let Some(reg) = self.gpu.pack_mask_glyph(key, bm.width as u32, bm.height as u32, &bm.coverage) {
                                push_cached_glyph(
                                    ops,
                                    clip,
                                    mask_tex,
                                    false,
                                    nearest_text,
                                    GlyphInstance {
                                        rect: [g.x as f32, g.y as f32, bm.width as f32, bm.height as f32],
                                        uv: reg.uv(mw, mh),
                                        color: col,
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        spatial_id: spatial.0,
                                        is_color: 0,
                                    },
                                );
                            }
                        }
                        PlacedGlyphKind::Color(img) => {
                            let key = GlyphKey { face_id: g.face_id, glyph: g.glyph, size_bits: g.size_bits, quarter: 0, color_key: *color };
                            if let Some(reg) = self.gpu.pack_color_glyph(key, img.width as u32, img.height as u32, &img.rgba) {
                                push_cached_glyph(
                                    ops,
                                    clip,
                                    color_tex,
                                    true,
                                    nearest_text,
                                    GlyphInstance {
                                        rect: [g.x as f32, g.y as f32, img.width as f32, img.height as f32],
                                        uv: reg.uv(cw, ch),
                                        color: [1.0, 1.0, 1.0, *alpha as f32 / 255.0],
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        spatial_id: spatial.0,
                                        is_color: 1,
                                    },
                                );
                            }
                        }
                    });
                }
                DisplayItem::Gradient { x, y, w, h, gradient, alpha } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(inst) = self.make_gradient_instance([x0, y0, dw, dh], [0.0; 4], gradient, scale, *alpha as f32 / 255.0, spatial) {
                        push_cached_gradient(ops, clip, inst);
                    }
                }
                DisplayItem::Image { x, y, w, h, node, alpha, radii, full } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    let fx = (full[0] * scale).round();
                    let fy = (full[1] * scale).round();
                    let fw = ((full[0] + full[2]) * scale).round() - fx;
                    let fh = ((full[1] + full[3]) * scale).round() - fy;
                    let uv = if fw > 0.0 && fh > 0.0 {
                        [(x0 - fx) / fw, (y0 - fy) / fh, (x0 + dw - fx) / fw, (y0 + dh - fy) / fh]
                    } else {
                        [0.0, 0.0, 1.0, 1.0]
                    };
                    let r = radii.map(|v| (v * scale).max(0.0));
                    if let Some(yuv) = self.resolve_node_yuv(*node, images) {
                        ops.push(CachedOp {
                            kind: CachedOpKind::Draw(DrawOp::YuvVideo {
                                scissor: ScissorRect::default(),
                                y: yuv.y,
                                u: yuv.u,
                                v: yuv.v,
                                is_nv12: yuv.is_nv12,
                                instance: YuvInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv,
                                    radii: r,
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: *alpha as f32 / 255.0,
                                    spatial_id: spatial.0,
                                    color_space: 0,
                                },
                            }),
                            bounds_spatial: spatial,
                            y_bounds: (y0, y0 + dh),
                            local_clip: clip,
                            backdrop_local: None,
                        });
                        continue;
                    }
                    if let Some((tex, flip_y)) = self.resolve_node_external(*node, images) {
                        let euv = if flip_y { [uv[0], 1.0 - uv[1], uv[2], 1.0 - uv[3]] } else { uv };
                        push_cached_image(
                            ops,
                            clip,
                            tex,
                            None,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: euv,
                                radii: r,
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                        continue;
                    }
                    if let Some(pic) = images.nodes.and_then(|m| m.get(node))
                        && let Some(tex) = self.upload_node_picture(*node, pic, fw.clamp(1.0, 4096.0) as u32, fh.clamp(1.0, 4096.0) as u32)
                    {
                        push_cached_image(
                            ops,
                            clip,
                            tex,
                            None,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv,
                                radii: r,
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Picture { x, y, w, h, url, alpha } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(pic) = images.urls.and_then(|m| m.get(&**url))
                        && let Some(tex) = self.upload_url_picture(url, pic, dw.clamp(1.0, 4096.0) as u32, dh.clamp(1.0, 4096.0) as u32)
                    {
                        push_cached_image(
                            ops,
                            clip,
                            tex,
                            None,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Svg { x, y, w, h, node, color, alpha } => {
                    if *alpha == 0 {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = (*y * scale).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = ((*y + *h) * scale).round() - y0;
                    if dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(tex) = self.upload_inline_svg(images, *node, *color, dw.clamp(1.0, 4096.0) as u32, dh.clamp(1.0, 4096.0) as u32, scale) {
                        push_cached_image(
                            ops,
                            clip,
                            tex,
                            None,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Backgrounds { paint, items: bg_items, mask, .. } => match mask {
                    None => self.bake_items(ops, fonts, bg_items, images, scale, spatial, fixed_spatial, clips, nearest_text, bounds_override, in_offscreen),
                    Some(m) => {
                        let rect = [(paint[0] * scale).round(), (paint[1] * scale).round(), (paint[2] * scale).round().max(0.0), (paint[3] * scale).round().max(0.0)];
                        let box_clip = Some(match clip {
                            Some(BakedClip { scissor: (sp, prev), rounded }) if sp == spatial => BakedClip {
                                scissor: (spatial, intersect_f32_rect(prev, rect)),
                                rounded,
                            },
                            Some(BakedClip { rounded, .. }) => BakedClip { scissor: (spatial, rect), rounded },
                            None => BakedClip { scissor: (spatial, rect), rounded: None },
                        });
                        let mut mask_tiles = m.items.iter().filter(|i| matches!(i, DisplayItem::Picture { .. } | DisplayItem::Gradient { .. }));
                        let mask_resolved = match mask_tiles.next() {
                            Some(first_mask) if mask_tiles.next().is_none() && m.is_simple() => self.resolve_tile_texture(first_mask, images, 0.0, scale, 0.0),
                            Some(_) => self.build_multi_tile_mask(m, rect, images, 0.0, scale, 0.0),
                            None => None,
                        };
                        if let Some((mx, my, mw, mh, mask_tex)) = mask_resolved {
                            if m.alpha > 0 {
                                push_cached_image(
                                    ops,
                                    box_clip,
                                    mask_tex,
                                    None,
                                    ImageInstance {
                                        rect: [mx, my, mw, mh],
                                        uv: [0.0, 0.0, 1.0, 1.0],
                                        radii: [0.0; 4],
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        alpha: 1.0,
                                        spatial_id: spatial.0,
                                        tint_color: Color::from_rgb_u32(m.color, m.alpha).premul(),
                                        tint_mode: 1,
                                    },
                                );
                            }
                            for bg_item in bg_items {
                                if let Some((tx, ty, tw, th, bg_tex)) = self.resolve_tile_texture(bg_item, images, 0.0, scale, 0.0) {
                                    push_cached_image(
                                        ops,
                                        box_clip,
                                        bg_tex,
                                        Some((mask_tex, [mx, my, mw, mh])),
                                        ImageInstance {
                                            rect: [tx, ty, tw, th],
                                            uv: [0.0, 0.0, 1.0, 1.0],
                                            radii: [0.0; 4],
                                            clip_rect: RoundedClip::NONE.rect,
                                            clip_radii: RoundedClip::NONE.radii,
                                            alpha: 1.0,
                                            spatial_id: spatial.0,
                                            tint_color: [0.0; 4],
                                            tint_mode: 0,
                                        },
                                    );
                                }
                            }
                        }
                    }
                },
                DisplayItem::PushClip { x, y, w, h, radii, .. } => {
                    let r = [(*x * scale).round(), (*y * scale).round(), ((*x + *w) * scale).round() - (*x * scale).round(), ((*y + *h) * scale).round() - (*y * scale).round()];
                    let scissor = match clip {
                        Some(BakedClip { scissor: (sp, prev), .. }) if sp == spatial => (spatial, intersect_f32_rect(prev, r)),
                        _ => (spatial, r),
                    };
                    let scaled_radii = scale_clip_radii(*radii, scale);
                    let rounded = if scaled_radii[0] < 0.0 || scaled_radii.iter().any(|&v| v > 0.0) {
                        Some((spatial, r, scaled_radii))
                    } else {
                        clip.and_then(|c| c.rounded)
                    };
                    clips.push(BakedClip { scissor, rounded });
                }
                DisplayItem::PopClip => {
                    clips.pop();
                }
                DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl } => {
                    spatial_stack.push(spatial);
                    let kind = if let Some(t) = *top {
                        SpatialKind::Sticky {
                            y: box_rect[1] as f64,
                            height: box_rect[3] as f64,
                            top: t as f64,
                            limit: (cb_rect[1] + cb_rect[3]) as f64,
                            scale: scale as f64,
                        }
                    } else if (bottom.is_some() || left.is_some() || right.is_some()) && self.height > 1 {
                        let (dx, dy) = slop_layout::sticky_offset(
                            *box_rect,
                            *cb_rect,
                            *top,
                            *bottom,
                            *left,
                            *right,
                            *rtl,
                            0.0,
                            0.0,
                            self.width as f32 / scale,
                            self.height as f32 / scale,
                        );
                        SpatialKind::Offset { dx: (dx * scale) as f64, dy: (dy * scale) as f64 }
                    } else {
                        SpatialKind::Identity
                    };
                    spatial = self.spatials.push(spatial, kind);
                }
                DisplayItem::PopSticky => {
                    if let Some(prev) = spatial_stack.pop() {
                        spatial = prev;
                    }
                }
                DisplayItem::PushScroll { node, baked, multiplier, .. } => {
                    spatial_stack.push(spatial);
                    let child_sp = self.spatials.push(spatial, SpatialKind::Offset { dx: 0.0, dy: 0.0 });
                    if !in_offscreen {
                        self.scroll_nodes.entry(*node).or_default().push(ScrollNodeTarget {
                            spatial_id: child_sp,
                            baked: *baked,
                            multiplier: *multiplier,
                            scale,
                        });
                    }
                    spatial = child_sp;
                }
                DisplayItem::PopScroll => {
                    if let Some(prev) = spatial_stack.pop() {
                        spatial = prev;
                    }
                }
                DisplayItem::PushFixed => {
                    let mut depth = 1;
                    let mut end = next;
                    while end < items.len() {
                        match items[end] {
                            DisplayItem::PushFixed => depth += 1,
                            DisplayItem::PopFixed => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        end += 1;
                    }
                    let inner = &items[next..end.min(items.len())];
                    next = end + 1;
                    let mut fixed_clips = Vec::new();
                    self.bake_items(ops, fonts, inner, images, scale, fixed_spatial, fixed_spatial, &mut fixed_clips, nearest_text, None, in_offscreen);
                }
                DisplayItem::PopFixed
                | DisplayItem::FixedSlot(_)
                | DisplayItem::PopTransform
                | DisplayItem::PushLayer { .. }
                | DisplayItem::LayerContent
                | DisplayItem::PopLayer => {}
            }
        }
        if let Some((bsp, by)) = bounds_override {
            for cop in &mut ops[start_ops..] {
                cop.bounds_spatial = bsp;
                cop.y_bounds = by;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_page(
        &mut self,
        pass: &mut RenderPass,
        fonts: &mut FontLibrary,
        page: &LayoutResult,
        images: &PageImages<'_>,
        scroll_y: f32,
        scale: f32,
        content: ScissorRect,
    ) {
        let mut clips = vec![content];
        let root_sp = if content.x != 0 {
            self.spatials.push(SpatialId(0), SpatialKind::Offset { dx: content.x as f64, dy: 0.0 })
        } else {
            SpatialId(0)
        };
        self.paint_list(pass, fonts, &page.items, images, scroll_y, scale, content, &mut clips, root_sp, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_list(
        &mut self,
        pass: &mut RenderPass,
        fonts: &mut FontLibrary,
        items: &[DisplayItem],
        images: &PageImages<'_>,
        scroll_y: f32,
        scale: f32,
        content: ScissorRect,
        clips: &mut Vec<ScissorRect>,
        spatial: SpatialId,
        in_transform: bool,
    ) {
        let top = content.y as f32;
        let cull_top = content.y as f32;
        let bottom = (content.y + content.h) as f32;
        let mut cur_scroll = scroll_y;
        let mut sticky_stack: Vec<f32> = Vec::new();
        let mut rounded_clips: Vec<RoundedClip> = vec![RoundedClip::NONE];

        let mut next = 0;
        while next < items.len() {
            let item = &items[next];
            next += 1;
            let scissor = clips.last().copied().unwrap_or(content);
            let active_rclip = rounded_clips.last().copied().unwrap_or(RoundedClip::NONE);
            let ops_before = pass.ops.len();
            let to_y = |y: f32, sc: f32| top + (y - sc) * scale;

            match item {
                DisplayItem::PushTransform(t) => {
                    let mut depth = 1;
                    let mut end = next;
                    while end < items.len() {
                        match items[end] {
                            DisplayItem::PushTransform(_) => depth += 1,
                            DisplayItem::PopTransform => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        end += 1;
                    }
                    let inner = &items[next..end.min(items.len())];
                    next = end + 1;
                    if !scissor.is_empty() {
                        self.paint_transformed(pass, fonts, inner, t, images, cur_scroll, scale, top, scissor);
                    }
                }
                DisplayItem::PopTransform => {}
                DisplayItem::Rect { x, y, w, h, color, alpha, .. } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 || scissor.is_empty() {
                        continue;
                    }
                    let y0_f = to_y(*y, cur_scroll);
                    let y1_f = to_y(*y + *h, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = y0_f.round();
                    let x1 = ((*x + *w) * scale).round().max(x0 + 1.0);
                    let y1 = y1_f.round().max(y0 + 1.0);
                    pass.push_rect(scissor, rect_instance([x0, y0, x1 - x0, y1 - y0], [0.0; 4], Color::from_rgb_u32(*color, *alpha), RoundedClip::NONE, spatial));
                }
                DisplayItem::RoundRect { x, y, w, h, radii, corner_shape, color, alpha, .. } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 || scissor.is_empty() {
                        continue;
                    }
                    let y0_f = to_y(*y, cur_scroll);
                    let y1_f = to_y(*y + *h, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = y0_f.round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = y1_f.round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    let sr = radii.map(|v| (v * scale).max(0.0));
                    if !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let (tw, th) = (dw as u32, dh as u32);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), *color), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 4);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else {
                            let cov = crate::mask_coverage::superellipse_rect_coverage(tw as usize, th as usize, sr, *corner_shape);
                            let rgba = superellipse_cov_to_rgba(&cov, *color);
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        };
                        if let Some(tex) = tex {
                            pass.push_image(
                                scissor,
                                tex,
                                None,
                                false,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: *alpha as f32 / 255.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    pass.push_rect(scissor, rect_instance([x0, y0, dw, dh], sr, Color::from_rgb_u32(*color, *alpha), RoundedClip::NONE, spatial));
                }
                DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, radii, corner_shape, color, alpha, inset } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let reach = if *inset { 0.0 } else { *blur + spread.abs() + dx.abs().max(dy.abs()) };
                    if to_y(*y + *h + reach, cur_scroll) < cull_top || to_y(*y - reach, cur_scroll) > bottom {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = to_y(*y + *h, cur_scroll).round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    if !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let sr = radii.map(|v| (v * scale).max(0.0));
                        let (sdx, sdy, sb, ssp) = (*dx * scale, *dy * scale, *blur * scale, *spread * scale);
                        if *inset {
                            let (tw, th) = (dw as u32, dh as u32);
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), sdx.to_bits(), sdy.to_bits(), sb.to_bits(), ssp.to_bits(), *color), &mut hasher);
                            let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 6);
                            let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                                Some(t.id)
                            } else {
                                let cov = crate::view::superellipse_inset_shadow_coverage(tw as usize, th as usize, sr, *corner_shape, sdx, sdy, sb, ssp);
                                let rgba = superellipse_cov_to_rgba(&cov, *color);
                                self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                            };
                            if let Some(tex) = tex {
                                pass.push_image(
                                    scissor,
                                    tex,
                                    None,
                                    false,
                                    ImageInstance {
                                        rect: [x0, y0, dw, dh],
                                        uv: [0.0, 0.0, 1.0, 1.0],
                                        radii: [0.0; 4],
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        alpha: *alpha as f32 / 255.0,
                                        spatial_id: spatial.0,
                                        tint_color: [0.0; 4],
                                        tint_mode: 0,
                                    },
                                );
                            }
                        } else {
                            let (ox, oy, sw, sh, cov) = crate::view::superellipse_outer_shadow_coverage(dw as usize, dh as usize, sr, *corner_shape, sdx, sdy, sb, ssp);
                            if sw > 0 && sh > 0 && sw <= 4096 && sh <= 4096 {
                                let (tw, th) = (sw as u32, sh as u32);
                                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                                std::hash::Hash::hash(&(sr.map(f32::to_bits), corner_shape.map(f32::to_bits), sdx.to_bits(), sdy.to_bits(), sb.to_bits(), ssp.to_bits(), *color), &mut hasher);
                                let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 7);
                                let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                                    Some(t.id)
                                } else {
                                    let rgba = superellipse_cov_to_rgba(&cov, *color);
                                    self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                                };
                                if let Some(tex) = tex {
                                    pass.push_image(
                                        scissor,
                                        tex,
                                        None,
                                        false,
                                        ImageInstance {
                                            rect: [x0 + ox as f32, y0 + oy as f32, sw as f32, sh as f32],
                                            uv: [0.0, 0.0, 1.0, 1.0],
                                            radii: [0.0; 4],
                                            clip_rect: RoundedClip::NONE.rect,
                                            clip_radii: RoundedClip::NONE.radii,
                                            alpha: *alpha as f32 / 255.0,
                                            spatial_id: spatial.0,
                                            tint_color: [0.0; 4],
                                            tint_mode: 0,
                                        },
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    if *inset {
                        if dw > 4096.0 || dh > 4096.0 {
                            continue;
                        }
                        let (tw, th) = (dw as u32, dh as u32);
                        let px = |v: f32| (v * scale).round() as i32;
                        let (ir, idx, idy, ib, isp) = (radii.map(px), px(*dx), px(*dy), px(*blur), px(*spread));
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(ir, idx, idy, ib, isp, *color), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 3);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else if let Some(rgba) = crate::view::rasterize_inset_shadow_rgba(tw as i32, th as i32, ir, idx, idy, ib, isp, *color) {
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        } else {
                            None
                        };
                        if let Some(tex) = tex {
                            pass.push_image(
                                scissor,
                                tex,
                                None,
                                false,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: *alpha as f32 / 255.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    pass.push_shadow(
                        scissor,
                        ShadowInstance {
                            box_rect: [x0, y0, dw, dh],
                            radii: radii.map(|v| (v * scale).max(0.0)),
                            params: [*dx * scale, *dy * scale, (*blur * scale * 0.5).max(0.0), *spread * scale],
                            color: Color::from_rgb_u32(*color, *alpha).premul(),
                            clip_rect: RoundedClip::NONE.rect,
                            clip_radii: RoundedClip::NONE.radii,
                            spatial_id: spatial.0,
                        },
                    );
                }
                DisplayItem::Border { x, y, w, h, widths, colors, radii, corner_shape, .. } => {
                    if colors.iter().all(|c| c.1 == 0) {
                        continue;
                    }
                    if scissor.is_empty() {
                        continue;
                    }
                    let y0_f = to_y(*y, cur_scroll);
                    let y1_f = to_y(*y + *h, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = y0_f.round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = y1_f.round() - y0;
                    if dw <= 0.0 || dh <= 0.0 {
                        continue;
                    }
                    let bw = widths.map(|v| if v > 0.0 { (v * scale).round().max(1.0) } else { 0.0 });
                    if bw == [0.0; 4] {
                        continue;
                    }
                    let r = radii.map(|v| (v * scale).max(0.0));
                    if r != [0.0; 4] && !crate::mask_coverage::is_default_round(*corner_shape) && dw <= 4096.0 && dh <= 4096.0 {
                        let (tw, th) = (dw as u32, dh as u32);
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        std::hash::Hash::hash(&(r.map(f32::to_bits), bw.map(f32::to_bits), *colors, corner_shape.map(f32::to_bits)), &mut hasher);
                        let key = TextureKey::Vector(std::hash::Hasher::finish(&hasher), tw, th, 5);
                        let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                            Some(t.id)
                        } else {
                            let rgba = crate::mask_coverage::superellipse_border_rgba(tw as usize, th as usize, r, bw, *colors, *corner_shape);
                            self.gpu.get_or_upload_rgba(key, tw, th, &rgba).ok().map(|t| t.id)
                        };
                        if let Some(tex) = tex {
                            pass.push_image(
                                scissor,
                                tex,
                                None,
                                false,
                                ImageInstance {
                                    rect: [x0, y0, dw, dh],
                                    uv: [0.0, 0.0, 1.0, 1.0],
                                    radii: [0.0; 4],
                                    clip_rect: RoundedClip::NONE.rect,
                                    clip_radii: RoundedClip::NONE.radii,
                                    alpha: 1.0,
                                    spatial_id: spatial.0,
                                    tint_color: [0.0; 4],
                                    tint_mode: 0,
                                },
                            );
                        }
                        continue;
                    }
                    let cols = if r != [0.0; 4] {
                        let c = colors.iter().copied().find(|c| c.1 > 0).unwrap_or(colors[0]);
                        [Color::from_rgb_u32(c.0, c.1).premul(); 4]
                    } else {
                        colors.map(|(rgb, a)| Color::from_rgb_u32(rgb, a).premul())
                    };
                    pass.push_border(
                        scissor,
                        BorderInstance {
                            rect: [x0, y0, dw, dh],
                            radii: r,
                            widths: bw,
                            colors: cols,
                            clip_rect: RoundedClip::NONE.rect,
                            clip_radii: RoundedClip::NONE.radii,
                            spatial_id: spatial.0,
                        },
                    );
                }
                DisplayItem::GapRule { x, y, w, h, vertical, style, color, alpha } => {
                    if *alpha == 0 || *w <= 0.0 || *h <= 0.0 || scissor.is_empty() {
                        continue;
                    }
                    let y0_f = to_y(*y, cur_scroll);
                    let y1_f = to_y(*y + *h, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    for (rx, ry, rw, rh, rc, ra, is_dot) in crate::view::gap_rule_primitives(*x, *y, *w, *h, *vertical, *style, *color, *alpha) {
                        let x0 = (rx * scale).round();
                        let y0 = to_y(ry, cur_scroll).round();
                        let dw = ((rx + rw) * scale).round() - x0;
                        let dh = to_y(ry + rh, cur_scroll).round() - y0;
                        if dw <= 0.0 || dh <= 0.0 {
                            continue;
                        }
                        let radii = if is_dot { [dw.min(dh) * 0.5; 4] } else { [0.0; 4] };
                        pass.push_rect(scissor, rect_instance([x0, y0, dw, dh], radii, Color::from_rgb_u32(rc, ra), RoundedClip::NONE, spatial));
                    }
                }
                DisplayItem::BorderImage(bi) => {
                    if bi.alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let [ax, ay, aw, ah] = bi.area();
                    let y0_f = to_y(ay, cur_scroll);
                    let y1_f = to_y(ay + ah, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    let x0 = (ax * scale).round();
                    let y0 = y0_f.round();
                    let dw = ((ax + aw) * scale).round() - x0;
                    let dh = y1_f.round() - y0;
                    if dw < 1.0 || dh < 1.0 || dw > 4096.0 || dh > 4096.0 {
                        continue;
                    }
                    let (tw, th) = (dw as u32, dh as u32);
                    let key = TextureKey::Vector(&**bi as *const _ as usize as u64, tw, th, 2);
                    let tex = if let Some(t) = self.gpu.get_cached_texture(&key) {
                        Some(t.id)
                    } else if let Some(img) = crate::view::render_border_image(bi, images, scale, tw, th, None) {
                        self.gpu.get_or_upload_rgba(key, img.width, img.height, &img.rgba).ok().map(|t| t.id)
                    } else {
                        None
                    };
                    if let Some(tex) = tex {
                        pass.push_image(
                            scissor,
                            tex,
                            None,
                            false,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: bi.alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Backdrop { x, y, w, h, blur, filter, radii } => {
                    if (*blur <= 0.0 && filter.is_none()) || scissor.is_empty() {
                        continue;
                    }
                    let y0_f = to_y(*y, cur_scroll);
                    let y1_f = to_y(*y + *h, cur_scroll);
                    if y1_f < cull_top || y0_f > bottom {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = y0_f.round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = y1_f.round() - y0;
                    if dw > 0.0 && dh > 0.0 {
                        let scaled_radii = radii.map(|r| (r * scale).max(0.0));
                        let stages = match filter.as_deref() {
                            Some(ops) if !ops.is_empty() => collapse_backdrop_stages(ops, scale),
                            _ if *blur > 0.01 => vec![(blur.clamp(0.0, 64.0) * scale, None)],
                            _ => Vec::new(),
                        };
                        for (sigma, color_matrix) in stages {
                            pass.ops.push(DrawOp::BackdropBlur {
                                scissor,
                                rect: [x0, y0, dw, dh],
                                sigma,
                                color_matrix,
                                radii: scaled_radii,
                            });
                        }
                    }
                }
                DisplayItem::Text { x, baseline, text, font, size, color, alpha } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let b = to_y(*baseline, cur_scroll);
                    let px = *size * scale;
                    if b + px * 0.3 < cull_top || b - px * 1.2 > bottom {
                        continue;
                    }
                    let col = Color::from_rgb_u32(*color, *alpha).premul();
                    let mask_tex = self.gpu.mask_atlas_texture();
                    let color_tex = self.gpu.color_atlas_texture();
                    let (mw, mh) = self.gpu.mask_atlas_size();
                    let (cw, ch) = self.gpu.color_atlas_size();
                    let nearest = !in_transform;

                    fonts.get(*font).for_each_display_glyph(text, *x * scale, b, px, *color, f32::INFINITY, |g| match g.kind {
                        PlacedGlyphKind::Mask(bm) => {
                            let key = GlyphKey { face_id: g.face_id, glyph: g.glyph, size_bits: g.size_bits, quarter: g.quarter, color_key: 0 };
                            if let Some(reg) = self.gpu.pack_mask_glyph(key, bm.width as u32, bm.height as u32, &bm.coverage) {
                                pass.push_glyph(
                                    scissor,
                                    mask_tex,
                                    false,
                                    nearest,
                                    GlyphInstance {
                                        rect: [g.x as f32, g.y as f32, bm.width as f32, bm.height as f32],
                                        uv: reg.uv(mw, mh),
                                        color: col,
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        spatial_id: spatial.0,
                                        is_color: 0,
                                    },
                                );
                            }
                        }
                        PlacedGlyphKind::Color(img) => {
                            let key = GlyphKey { face_id: g.face_id, glyph: g.glyph, size_bits: g.size_bits, quarter: 0, color_key: *color };
                            if let Some(reg) = self.gpu.pack_color_glyph(key, img.width as u32, img.height as u32, &img.rgba) {
                                pass.push_glyph(
                                    scissor,
                                    color_tex,
                                    true,
                                    nearest,
                                    GlyphInstance {
                                        rect: [g.x as f32, g.y as f32, img.width as f32, img.height as f32],
                                        uv: reg.uv(cw, ch),
                                        color: [1.0, 1.0, 1.0, *alpha as f32 / 255.0],
                                        clip_rect: RoundedClip::NONE.rect,
                                        clip_radii: RoundedClip::NONE.radii,
                                        spatial_id: spatial.0,
                                        is_color: 1,
                                    },
                                );
                            }
                        }
                    });
                }
                DisplayItem::Gradient { x, y, w, h, gradient, alpha } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = to_y(*y + *h, cur_scroll).round() - y0;
                    if y0 + dh < cull_top || y0 > bottom || dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(inst) = self.make_gradient_instance([x0, y0, dw, dh], [0.0; 4], gradient, scale, *alpha as f32 / 255.0, spatial) {
                        pass.push_gradient(scissor, inst);
                    }
                }
                DisplayItem::Image { x, y, w, h, node, alpha, radii, full } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = to_y(*y + *h, cur_scroll).round() - y0;
                    if y0 + dh < cull_top || y0 > bottom || dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    let fx = (full[0] * scale).round();
                    let fy = to_y(full[1], cur_scroll).round();
                    let fw = ((full[0] + full[2]) * scale).round() - fx;
                    let fh = to_y(full[1] + full[3], cur_scroll).round() - fy;
                    let uv = if fw > 0.0 && fh > 0.0 {
                        [(x0 - fx) / fw, (y0 - fy) / fh, (x0 + dw - fx) / fw, (y0 + dh - fy) / fh]
                    } else {
                        [0.0, 0.0, 1.0, 1.0]
                    };
                    let r = radii.map(|v| (v * scale).max(0.0));
                    if let Some(yuv) = self.resolve_node_yuv(*node, images) {
                        pass.ops.push(DrawOp::YuvVideo {
                            scissor,
                            y: yuv.y,
                            u: yuv.u,
                            v: yuv.v,
                            is_nv12: yuv.is_nv12,
                            instance: YuvInstance {
                                rect: [x0, y0, dw, dh],
                                uv,
                                radii: r,
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                color_space: 0,
                            },
                        });
                        continue;
                    }
                    if let Some((tex, flip_y)) = self.resolve_node_external(*node, images) {
                        let euv = if flip_y { [uv[0], 1.0 - uv[1], uv[2], 1.0 - uv[3]] } else { uv };
                        pass.push_image(
                            scissor,
                            tex,
                            None,
                            false,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: euv,
                                radii: r,
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                        continue;
                    }
                    if let Some(pic) = images.nodes.and_then(|m| m.get(node))
                        && let Some(tex) = self.upload_node_picture(*node, pic, fw.clamp(1.0, 4096.0) as u32, fh.clamp(1.0, 4096.0) as u32)
                    {
                        pass.push_image(
                            scissor,
                            tex,
                            None,
                            false,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv,
                                radii: r,
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Picture { x, y, w, h, url, alpha } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = to_y(*y + *h, cur_scroll).round() - y0;
                    if y0 + dh < cull_top || y0 > bottom || dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(pic) = images.urls.and_then(|m| m.get(&**url))
                        && let Some(tex) = self.upload_url_picture(url, pic, dw.clamp(1.0, 4096.0) as u32, dh.clamp(1.0, 4096.0) as u32)
                    {
                        pass.push_image(
                            scissor,
                            tex,
                            None,
                            false,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Svg { x, y, w, h, node, color, alpha } => {
                    if *alpha == 0 || scissor.is_empty() {
                        continue;
                    }
                    let x0 = (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let dw = ((*x + *w) * scale).round() - x0;
                    let dh = to_y(*y + *h, cur_scroll).round() - y0;
                    if y0 + dh < cull_top || y0 > bottom || dw < 1.0 || dh < 1.0 {
                        continue;
                    }
                    if let Some(tex) = self.upload_inline_svg(images, *node, *color, dw.clamp(1.0, 4096.0) as u32, dh.clamp(1.0, 4096.0) as u32, scale) {
                        pass.push_image(
                            scissor,
                            tex,
                            None,
                            false,
                            ImageInstance {
                                rect: [x0, y0, dw, dh],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                radii: [0.0; 4],
                                clip_rect: RoundedClip::NONE.rect,
                                clip_radii: RoundedClip::NONE.radii,
                                alpha: *alpha as f32 / 255.0,
                                spatial_id: spatial.0,
                                tint_color: [0.0; 4],
                                tint_mode: 0,
                            },
                        );
                    }
                }
                DisplayItem::Backgrounds { paint, items: bg_items, mask, .. } => {
                    if scissor.is_empty() || to_y(paint[1] + paint[3], cur_scroll) < cull_top || to_y(paint[1], cur_scroll) > bottom {
                        continue;
                    }
                    match mask {
                        None => self.paint_list(pass, fonts, bg_items, images, cur_scroll, scale, content, clips, spatial, in_transform),
                        Some(m) => self.paint_masked(pass, bg_items, m, *paint, images, cur_scroll, scale, top, scissor, spatial),
                    }
                }
                DisplayItem::PushClip { x, y, w, h, radii, .. } => {
                    let ox = if in_transform { 0.0 } else { content.x as f32 };
                    let x0 = ox + (*x * scale).round();
                    let y0 = to_y(*y, cur_scroll).round();
                    let x1 = ox + ((*x + *w) * scale).round();
                    let y1 = to_y(*y + *h, cur_scroll).round();
                    let sc = ScissorRect::new(x0.clamp(-1e6, 1e6) as i32, y0.clamp(-1e6, 1e6) as i32, (x1 - x0).clamp(0.0, 2e6) as i32, (y1 - y0).clamp(0.0, 2e6) as i32);
                    clips.push(scissor.intersect(sc));
                    let sr = scale_clip_radii(*radii, scale);
                    let rc = if sr[0] < 0.0 || sr.iter().any(|&v| v > 0.0) {
                        RoundedClip { rect: [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)], radii: sr }
                    } else {
                        active_rclip
                    };
                    rounded_clips.push(rc);
                }
                DisplayItem::PopClip => {
                    if clips.len() > 1 {
                        clips.pop();
                    }
                    if rounded_clips.len() > 1 {
                        rounded_clips.pop();
                    }
                }
                DisplayItem::PushSticky { box_rect, cb_rect, top: st_top, bottom: st_bottom, left, right, rtl } => {
                    let acc_dy = scroll_y - cur_scroll;
                    let mut br = *box_rect;
                    let mut cr = *cb_rect;
                    br[1] += acc_dy;
                    cr[1] += acc_dy;
                    let vp_w = content.w as f32 / scale;
                    let vp_h = content.h as f32 / scale;
                    let (_, dy) = slop_layout::sticky_offset(br, cr, *st_top, *st_bottom, *left, *right, *rtl, 0.0, scroll_y, vp_w, vp_h);
                    sticky_stack.push(dy);
                    cur_scroll -= dy;
                }
                DisplayItem::PopSticky => {
                    if let Some(dy) = sticky_stack.pop() {
                        cur_scroll += dy;
                    }
                }
                DisplayItem::PushFixed => {
                    let mut depth = 1;
                    let mut end = next;
                    while end < items.len() {
                        match items[end] {
                            DisplayItem::PushFixed => depth += 1,
                            DisplayItem::PopFixed => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        end += 1;
                    }
                    let inner = &items[next..end.min(items.len())];
                    next = end + 1;
                    let mut fixed_clips = vec![content];
                    self.paint_list(pass, fonts, inner, images, 0.0, scale, content, &mut fixed_clips, SpatialId(0), in_transform);
                }
                DisplayItem::PopFixed | DisplayItem::FixedSlot(_) | DisplayItem::PushScroll { .. } | DisplayItem::PopScroll | DisplayItem::PushLayer { .. } | DisplayItem::LayerContent | DisplayItem::PopLayer => {}
            }
            if active_rclip.radii != [0.0; 4] {
                for op in &mut pass.ops[ops_before..] {
                    set_op_rounded_clip(op, active_rclip);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_transformed(
        &mut self,
        parent: &mut RenderPass,
        fonts: &mut FontLibrary,
        items: &[DisplayItem],
        t: &Transform,
        images: &PageImages<'_>,
        scroll_y: f32,
        scale: f32,
        top: f32,
        clip: ScissorRect,
    ) {
        let group_opacity = t.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
        if group_opacity <= 0.001 {
            return;
        }
        let [m_a, m_b, m_c, m_d] = t.matrix;
        let det = m_a * m_d - m_b * m_c;
        if t.matrix3d.is_none() && det.abs() < 1e-6 {
            return;
        }
        let eff_p3d = t.preserve_3d && !is_grouping_flattened_gpu(t);
        if t.backface_hidden && !eff_p3d && is_back_facing(&slop_layout::transform_doc_matrix(t)) {
            return;
        }
        if eff_p3d {
            let root_m_doc = slop_layout::transform_doc_matrix(t);
            let mut planes = Vec::new();
            collect_gpu_3d_planes(items, root_m_doc, t, &mut planes);
            planes.sort_by(|a, b| {
                let za = gpu_plane_depth(a);
                let zb = gpu_plane_depth(b);
                if (za - zb).abs() > 1e-3 {
                    za.partial_cmp(&zb).unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    a.order.cmp(&b.order)
                }
            });
            for plane in &planes {
                if plane.template.backface_hidden && is_back_facing(&plane.m_doc) {
                    continue;
                }
                let flat_t = Transform {
                    bounds: plane.bounds,
                    origin: [0.0, 0.0],
                    matrix: [1.0, 0.0, 0.0, 1.0],
                    matrix3d: Some(plane.m_doc),
                    translate: [0.0, 0.0],
                    preserve_3d: false,
                    parent_persp: None,
                    ..plane.template.clone()
                };
                self.paint_transformed(parent, fonts, &plane.items, &flat_t, images, scroll_y, scale, top, clip);
            }
            return;
        }
        let [bx0, by0, bw, bh] = mask_layer_bounds(t);
        let pad = 2.0 + t.filter.as_deref().map_or(0.0, |ops| view::filter_pad_css(ops, bw, bh));
        let device_y = top + (by0 - scroll_y) * scale;
        let snap_x = ((bx0 * scale).round() - bx0 * scale) / scale;
        let snap_y = (device_y.round() - device_y) / scale;
        let (bx, by) = (bx0 + snap_x, by0 + snap_y);

        let tw = ((bw + 2.0 * pad) * scale).ceil().max(0.0) as u32;
        let th = ((bh + 2.0 * pad) * scale).ceil().max(0.0) as u32;
        let max_dim = self.gpu.info().max_texture_size.min(4096);
        if tw == 0 || th == 0 || tw > max_dim || th > max_dim {
            let mut clips = vec![clip];
            self.paint_list(parent, fonts, items, images, scroll_y, scale, clip, &mut clips, SpatialId(0), true);
            return;
        }

        let ox = (t.origin[0] + snap_x) * scale;
        let oy = top + (t.origin[1] + snap_y - scroll_y) * scale;
        let sx0 = (bx - pad) * scale;
        let sy0 = top + (by - pad - scroll_y) * scale;
        let (tx_dev, ty_dev) = (t.translate[0] * scale, t.translate[1] * scale);
        let base_mat4 = match t.matrix3d {
            Some(m3d) => Mat4::from_3d_around(m3d, [ox, oy], scale),
            None => Mat4::translation(tx_dev, ty_dev, 0.0).mul(Mat4::from_2d_around(t.matrix, [ox, oy])),
        };
        let mat4 = match t.parent_persp {
            Some((d, [pox, poy])) => persp_mat4(d, [(pox + snap_x) * scale, top + (poy + snap_y - scroll_y) * scale], scale).mul(base_mat4),
            None => base_mat4,
        };
        let corners = [
            mat4.transform_point(sx0, sy0),
            mat4.transform_point(sx0 + tw as f32, sy0),
            mat4.transform_point(sx0, sy0 + th as f32),
            mat4.transform_point(sx0 + tw as f32, sy0 + th as f32),
        ];
        let min_x = corners.iter().map(|c| c[0]).fold(f32::INFINITY, f32::min);
        let max_x = corners.iter().map(|c| c[0]).fold(f32::NEG_INFINITY, f32::max);
        let min_y = corners.iter().map(|c| c[1]).fold(f32::INFINITY, f32::min);
        let max_y = corners.iter().map(|c| c[1]).fold(f32::NEG_INFINITY, f32::max);
        if max_x < clip.x as f32 || min_x > (clip.x + clip.w) as f32 || max_y < clip.y as f32 || min_y > (clip.y + clip.h) as f32 {
            return;
        }

        let Ok(target) = self.gpu.create_target(tw, th) else { return };
        self.temp_targets.push(target);

        let shifted: Vec<DisplayItem> = items
            .iter()
            .map(|i| {
                let mut c = i.clone();
                c.translate(snap_x - (bx - pad), snap_y);
                c
            })
            .collect();

        let whole = ScissorRect::new(0, 0, tw as i32, th as i32);
        let mut child_pass = RenderPass::new(PassTarget::Offscreen(target), tw, th, LoadOp::Clear(Color::TRANSPARENT));
        let mut child_clips = vec![whole];
        self.paint_list(&mut child_pass, fonts, &shifted, images, by - pad, scale, whole, &mut child_clips, SpatialId(0), true);
        self.child_passes.push(child_pass);

        let mask_texture = layer_mask_texture(self.gpu, images, t, [bx0 - pad, by0 - pad], tw, th, pad, scale);
        let mut stages = t.filter.as_deref().map_or_else(Vec::new, |ops| collapse_filter_stages(ops, scale));
        let (last_cm, last_blur, last_shadow) = stages.pop().unwrap_or((None, 0.0, None));
        let mut cur_target = target;
        for (cm, b, sh) in stages {
            let Ok(next_target) = self.gpu.create_target(tw, th) else { break };
            self.temp_targets.push(next_target);
            let mut stage_pass = RenderPass::new(PassTarget::Offscreen(next_target), tw, th, LoadOp::Clear(Color::TRANSPARENT));
            stage_pass.ops.push(DrawOp::CompositeTarget {
                scissor: whole,
                source: cur_target,
                source_size: (tw, th),
                source_origin: [0.0, 0.0],
                transform: Mat4::IDENTITY,
                filter: LayerFilter {
                    color_matrix: cm,
                    opacity: 1.0,
                    blur_sigma: b,
                    drop_shadow: sh,
                    blend_mode: BlendMode::Normal,
                    mask_texture: None,
                },
                clip: RoundedClip::NONE,
            });
            self.child_passes.push(stage_pass);
            cur_target = next_target;
        }
        let filter = LayerFilter {
            color_matrix: last_cm,
            opacity: group_opacity,
            blur_sigma: last_blur,
            drop_shadow: last_shadow,
            blend_mode: map_blend_mode(t.blend_mode),
            mask_texture,
        };
        parent.ops.push(DrawOp::CompositeTarget {
            scissor: clip,
            source: cur_target,
            source_size: (tw, th),
            source_origin: [sx0, sy0],
            transform: mat4,
            filter,
            clip: RoundedClip::NONE,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_masked(
        &mut self,
        pass: &mut RenderPass,
        bg_items: &[DisplayItem],
        m: &MaskFill,
        paint: [f32; 4],
        images: &PageImages<'_>,
        scroll_y: f32,
        scale: f32,
        top: f32,
        scissor: ScissorRect,
        spatial: SpatialId,
    ) {
        let px0 = (paint[0] * scale).round();
        let py0 = (top + (paint[1] - scroll_y) * scale).round();
        let px1 = ((paint[0] + paint[2]) * scale).round();
        let py1 = (top + (paint[1] + paint[3] - scroll_y) * scale).round();
        let box_sc = scissor.intersect(ScissorRect::new(px0 as i32, py0 as i32, (px1 - px0).max(0.0) as i32, (py1 - py0).max(0.0) as i32));
        if box_sc.is_empty() {
            return;
        }
        let mut mask_tiles = m.items.iter().filter(|i| matches!(i, DisplayItem::Picture { .. } | DisplayItem::Gradient { .. }));
        let Some(first_mask) = mask_tiles.next() else { return };
        let mask_resolved = if mask_tiles.next().is_none() && m.is_simple() {
            self.resolve_tile_texture(first_mask, images, scroll_y, scale, top)
        } else {
            self.build_multi_tile_mask(m, [px0, py0, (px1 - px0).max(0.0), (py1 - py0).max(0.0)], images, scroll_y, scale, top)
        };
        if let Some((mx, my, mw, mh, mask_tex)) = mask_resolved {
            if m.alpha > 0 {
                pass.push_image(
                    box_sc,
                    mask_tex,
                    None,
                    false,
                    ImageInstance {
                        rect: [mx, my, mw, mh],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        radii: [0.0; 4],
                        clip_rect: RoundedClip::NONE.rect,
                        clip_radii: RoundedClip::NONE.radii,
                        alpha: 1.0,
                        spatial_id: spatial.0,
                        tint_color: Color::from_rgb_u32(m.color, m.alpha).premul(),
                        tint_mode: 1,
                    },
                );
            }
            for item in bg_items {
                if let Some((tx, ty, tw, th, bg_tex)) = self.resolve_tile_texture(item, images, scroll_y, scale, top) {
                    pass.push_image(
                        box_sc,
                        bg_tex,
                        Some((mask_tex, [mx, my, mw, mh])),
                        false,
                        ImageInstance {
                            rect: [tx, ty, tw, th],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            radii: [0.0; 4],
                            clip_rect: RoundedClip::NONE.rect,
                            clip_radii: RoundedClip::NONE.radii,
                            alpha: 1.0,
                            spatial_id: spatial.0,
                            tint_color: [0.0; 4],
                            tint_mode: 0,
                        },
                    );
                }
            }
        }
    }

    /// Combine multiple `mask-image` tiles into one cached RGBA mask texture
    /// (matching `view::paint_masked`'s additive alpha composition).
    fn build_multi_tile_mask(
        &mut self,
        m: &MaskFill,
        box_rect: [f32; 4],
        images: &PageImages<'_>,
        scroll_y: f32,
        scale: f32,
        top: f32,
    ) -> Option<(f32, f32, f32, f32, TextureId)> {
        let (x0, y0) = (box_rect[0].round() as i32, box_rect[1].round() as i32);
        let (w, h) = (box_rect[2].round().max(0.0) as usize, box_rect[3].round().max(0.0) as usize);
        if w == 0 || h == 0 || w * h > 4_000_000 {
            return None;
        }
        let key = TextureKey::Vector(m as *const MaskFill as usize as u64, w as u32, h as u32, 0x4d53);
        if let Some(t) = self.gpu.get_cached_texture(&key) {
            return Some((x0 as f32, y0 as f32, w as f32, h as f32, t.id));
        }
        let to_device = |x: f32, y: f32| (x * scale, top + (y - scroll_y) * scale);
        let coverage = crate::mask_coverage::coverage(m, (x0, y0, w, h), to_device, |item, draw| {
            let (x, y, iw_f, ih_f) = match item {
                DisplayItem::Picture { x, y, w, h, .. } | DisplayItem::Gradient { x, y, w, h, .. } => (*x, *y, *w, *h),
                _ => return,
            };
            let tx = (x * scale).round() as i32;
            let ty = (top + (y - scroll_y) * scale).round() as i32;
            let tw = (((x + iw_f) * scale).round() as i32 - tx).max(0) as u32;
            let th = ((top + (y + ih_f - scroll_y) * scale).round() as i32 - ty).max(0) as u32;
            if tw == 0 || th == 0 || tw > 4096 || th > 4096 {
                return;
            }
            let tile_img: slop_image::Image = match item {
                DisplayItem::Picture { url, .. } => {
                    if let Some(svg_img) = crate::mask_coverage::render_inline_svg_mask(url, tw, th, images) {
                        svg_img
                    } else {
                        let Some(pic) = images.urls.and_then(|u| u.get(&**url)) else { return };
                        match &pic.vector {
                            Some(svg) => svg.render(tw, th),
                            None => if pic.image.width == tw && pic.image.height == th { (*pic.image).clone() } else { pic.image.resize(tw, th) },
                        }
                    }
                }
                DisplayItem::Gradient { gradient, .. } => crate::gradient::render(gradient, tw, th, scale),
                _ => return,
            };
            draw(crate::mask_coverage::Tile { x: tx, y: ty, rgba: &tile_img.rgba, w: tile_img.width as usize, h: tile_img.height as usize });
        });
        let mut rgba = vec![0u8; w * h * 4];
        for (px, c) in rgba.chunks_exact_mut(4).zip(coverage) {
            px[3] = c;
        }
        let tex = self.gpu.get_or_upload_rgba(key, w as u32, h as u32, &rgba).ok()?;
        Some((x0 as f32, y0 as f32, w as f32, h as f32, tex.id))
    }

    fn resolve_tile_texture(&mut self, item: &DisplayItem, images: &PageImages<'_>, scroll_y: f32, scale: f32, top: f32) -> Option<(f32, f32, f32, f32, TextureId)> {
        let (x, y, w, h) = match item {
            DisplayItem::Picture { x, y, w, h, .. } | DisplayItem::Gradient { x, y, w, h, .. } => (*x, *y, *w, *h),
            _ => return None,
        };
        let x0 = (x * scale).round();
        let y0 = (top + (y - scroll_y) * scale).round();
        let dw = ((x + w) * scale).round() - x0;
        let dh = (top + (y + h - scroll_y) * scale).round() - y0;
        if dw < 1.0 || dh < 1.0 {
            return None;
        }
        let (tw, th) = (dw.clamp(1.0, 4096.0) as u32, dh.clamp(1.0, 4096.0) as u32);
        let tex = match item {
            DisplayItem::Picture { url, .. } => {
                let pic = images.urls.and_then(|m| m.get(&**url))?;
                self.upload_url_picture(url, pic, tw, th)?
            }
            DisplayItem::Gradient { gradient, .. } => {
                let key = TextureKey::Vector(std::sync::Arc::as_ptr(gradient) as usize as u64, tw, th, 1);
                if let Some(t) = self.gpu.get_cached_texture(&key) {
                    t.id
                } else {
                    let img = crate::gradient::render(gradient, tw, th, scale);
                    self.gpu.get_or_upload_rgba(key, img.width, img.height, &img.rgba).ok()?.id
                }
            }
            _ => return None,
        };
        Some((x0, y0, dw, dh, tex))
    }

    fn make_gradient_instance(
        &mut self,
        rect: [f32; 4],
        radii: [f32; 4],
        g: &Gradient,
        scale: f32,
        alpha: f32,
        spatial: SpatialId,
    ) -> Option<GradientInstance> {
        let (cw, ch) = (rect[2] / scale, rect[3] / scale);
        let (kind, geom, length, stops_raw, repeating) = match g {
            Gradient::Linear { angle, stops, repeating, interp } => {
                if interp.is_some() {
                    return None;
                }
                let a = match angle {
                    GradientAngle::Deg(d) => d.to_radians(),
                    GradientAngle::Corner(dx, dy) => (dx * ch).atan2(-dy * cw),
                };
                let (dx, dy) = (a.sin(), -a.cos());
                let length = (cw * dx).abs() + (ch * dy).abs();
                let geom = [rect[2] * 0.5, rect[3] * 0.5, dx / scale, dy / scale];
                (GradientKind::Linear, geom, length, stops.as_slice(), *repeating)
            }
            Gradient::Radial { circle, size, center, stops, repeating, interp } => {
                if interp.is_some() {
                    return None;
                }
                let (cx, cy) = (center[0].resolve(cw), center[1].resolve(ch));
                let sides = |far: bool| {
                    let pick = |a: f32, b: f32| if far { a.max(b) } else { a.min(b) };
                    (pick(cx.abs(), (cw - cx).abs()), pick(cy.abs(), (ch - cy).abs()))
                };
                let (mut rx, mut ry) = match size {
                    RadialSize::ClosestSide | RadialSize::FarthestSide => {
                        let far = matches!(size, RadialSize::FarthestSide);
                        let (sx, sy) = sides(far);
                        if *circle {
                            let r = if far { sx.max(sy) } else { sx.min(sy) };
                            (r, r)
                        } else {
                            (sx, sy)
                        }
                    }
                    RadialSize::ClosestCorner | RadialSize::FarthestCorner => {
                        let far = matches!(size, RadialSize::FarthestCorner);
                        let (sx, sy) = sides(far);
                        if *circle {
                            let r = sx.hypot(sy);
                            (r, r)
                        } else {
                            (sx * std::f32::consts::SQRT_2, sy * std::f32::consts::SQRT_2)
                        }
                    }
                    RadialSize::Explicit(a, b) => {
                        let r = |l: &Length, basis: f32| l.resolve(basis).max(0.0);
                        if *circle { (r(a, cw), r(a, cw)) } else { (r(a, cw), r(b, ch)) }
                    }
                };
                rx = rx.max(0.01);
                ry = ry.max(0.01);
                let geom = [cx * scale, cy * scale, rx * scale, ry * scale];
                (GradientKind::Radial, geom, rx * scale, stops.as_slice(), *repeating)
            }
            Gradient::Conic { .. } => return None,
        };
        if stops_raw.is_empty()
            || stops_raw.iter().any(|s| {
                s.hint.is_some()
                    || s.rich.as_ref().is_some_and(|r| {
                        r.space != slop_style::color::Space::Srgb
                            || r.c.iter().any(|v| v.is_nan() || *v < 0.0 || *v > 1.0)
                            || r.alpha.is_nan()
                    })
            })
        {
            return None;
        }
        let css_len = match g {
            Gradient::Linear { .. } => length.max(0.01),
            Gradient::Radial { .. } => (length / scale).max(0.01),
            Gradient::Conic { .. } => unreachable!(),
        };
        let fixed = fix_gradient_stops(stops_raw, css_len);
        if repeating && fixed.last().map_or(0.0, |s| s.0) - fixed.first().map_or(0.0, |s| s.0) <= 0.01 {
            return None;
        }
        let start = self.gradient_stops.len() as u32;
        for (pos_css, c) in &fixed {
            let pos = match g {
                Gradient::Linear { .. } => *pos_css,
                Gradient::Radial { .. } => *pos_css * scale,
                Gradient::Conic { .. } => unreachable!(),
            };
            self.gradient_stops.push(GradientStop { pos, color: Color::from_rgba8(c.r, c.g, c.b, c.a).premul() });
        }
        Some(GradientInstance {
            rect,
            radii,
            geom,
            meta: [length, if repeating { 1.0 } else { 0.0 }, start as f32, fixed.len() as f32],
            alpha,
            kind: kind as u32,
            spatial_id: spatial.0,
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
        })
    }

    fn resolve_node_external(&mut self, node: NodeId, images: &PageImages<'_>) -> Option<(TextureId, bool)> {
        if let Some(ext) = self.gpu.get_node_external_texture(node as u64) {
            return Some(ext);
        }
        let pic = images.nodes.and_then(|m| m.get(&node))?;
        let ext = pic.external.as_ref()?.clone();
        let flip = ext.flip_y;
        self.gpu.set_node_external_texture(node as u64, ext).ok().map(|(tid, _)| (tid, flip))
    }

    fn resolve_node_yuv(&mut self, node: NodeId, images: &PageImages<'_>) -> Option<slop_gpu::YuvTextures> {
        if let Some(yuv) = self.gpu.get_yuv(node as u64) {
            return Some(yuv);
        }
        let pic = images.nodes.and_then(|m| m.get(&node))?;
        if let Some(nv12) = pic.nv12.as_ref() {
            return self.gpu.upload_nv12(node as u64, nv12.width, nv12.height, &nv12.y, nv12.y_stride, &nv12.uv, nv12.uv_stride).ok();
        }
        let yuv = pic.yuv.as_ref()?;
        self.gpu.upload_yuv420(node as u64, yuv.width, yuv.height, &yuv.y, yuv.y_stride, &yuv.u, &yuv.v, yuv.uv_stride).ok()
    }

    fn upload_node_picture(&mut self, node: NodeId, pic: &Picture, draw_w: u32, draw_h: u32) -> Option<TextureId> {
        if let Some(svg) = &pic.vector {
            let key = TextureKey::Vector(node as u64, draw_w, draw_h, 0x5647);
            if let Some(t) = self.gpu.get_cached_texture(&key) {
                return Some(t.id);
            }
            let rendered = svg.render(draw_w, draw_h);
            return self.gpu.get_or_upload_rgba(key, rendered.width, rendered.height, &rendered.rgba).ok().map(|t| t.id);
        }
        let img = &pic.image;
        let ptr = img.rgba.as_ptr() as usize;
        let ver = match self.node_versions.get(&node) {
            Some(&(p, w, h, v)) if p == ptr && w == img.width && h == img.height => v,
            _ => {
                self.gpu.forget_node(node as u64);
                let v = *self.next_version;
                *self.next_version += 1;
                self.node_versions.insert(node, (ptr, img.width, img.height, v));
                v
            }
        };
        self.gpu.get_or_upload_rgba(TextureKey::Node(node as u64, ver), img.width, img.height, &img.rgba).ok().map(|t| t.id)
    }

    fn upload_url_picture(&mut self, url: &str, pic: &Picture, draw_w: u32, draw_h: u32) -> Option<TextureId> {
        if let Some(svg) = &pic.vector {
            let mut h = DefaultHasher::new();
            url.hash(&mut h);
            let key = TextureKey::Vector(h.finish(), draw_w, draw_h, 0x5552);
            if let Some(t) = self.gpu.get_cached_texture(&key) {
                return Some(t.id);
            }
            let rendered = svg.render(draw_w, draw_h);
            return self.gpu.get_or_upload_rgba(key, rendered.width, rendered.height, &rendered.rgba).ok().map(|t| t.id);
        }
        let img = &pic.image;
        self.gpu.get_or_upload_rgba(TextureKey::Url(url.to_string()), img.width, img.height, &img.rgba).ok().map(|t| t.id)
    }

    fn upload_inline_svg(&mut self, images: &PageImages<'_>, node: NodeId, color: u32, w: u32, h: u32, scale: f32) -> Option<TextureId> {
        let dom = images.dom?;
        if node >= dom.nodes.len() {
            return None;
        }
        let key = TextureKey::Vector(view::inline_svg_key(images, dom, node), w, h, color);
        if let Some(t) = self.gpu.get_cached_texture(&key) {
            return Some(t.id);
        }
        let styles = images.styles;
        let lookup = move |n: NodeId, name: &str| styles?.get(n)?.as_ref()?.custom_property(name).map(<[_]>::to_vec);
        let nodes = images.nodes;
        let external = move |document: &str| {
            nodes?.iter().find_map(|(&n, p)| (crate::external_use(dom, n) == Some(document)).then_some(p.vector.as_deref()).flatten())
        };
        let options = slop_svg::Options {
            color: CssColor::rgb((color >> 16) as u8, (color >> 8) as u8, color as u8),
            page: Some(images.svg_rules.get_or_init(|| slop_svg::PageRules::new(&images.sheets))),
            vars: Some(&lookup),
            external: Some(&external),
            scale,
        };
        let rendered = slop_svg::render(dom, node, w, h, &options);
        self.gpu.get_or_upload_rgba(key, rendered.width, rendered.height, &rendered.rgba).ok().map(|t| t.id)
    }
}

/// CSS Images 3 §3.5.3 colour-stop position fixup (matches `gradient.rs`).
fn fix_gradient_stops(stops: &[ColorStop], length: f32) -> Vec<(f32, CssColor)> {
    let n = stops.len();
    let mut pos: Vec<Option<f32>> = stops.iter().map(|s| s.position.as_ref().map(|p| p.resolve(length))).collect();
    if pos[0].is_none() {
        pos[0] = Some(0.0);
    }
    if pos[n - 1].is_none() {
        pos[n - 1] = Some(length);
    }
    let mut max = f32::NEG_INFINITY;
    for p in pos.iter_mut().flatten() {
        max = max.max(*p);
        *p = max;
    }
    let mut i = 0;
    while i < n {
        if pos[i].is_some() {
            i += 1;
            continue;
        }
        let start = i - 1;
        let mut end = i;
        while pos[end].is_none() {
            end += 1;
        }
        let (a, b) = (pos[start].unwrap(), pos[end].unwrap());
        for (k, p) in pos.iter_mut().enumerate().take(end).skip(i) {
            *p = Some(a + (b - a) * (k - start) as f32 / (end - start) as f32);
        }
        i = end;
    }
    pos.into_iter().zip(stops).map(|(p, s)| (p.unwrap_or(0.0), s.color)).collect()
}

/// Helper for `main.rs` toolbar height in device pixels.
#[allow(dead_code)]
pub fn toolbar_height_px(scale: f32) -> i32 {
    (TOOLBAR_HEIGHT * scale) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_html(html: &str, w: u32, h: u32) -> (slop_html::Document, slop_style::StyleMap, LayoutResult, FontLibrary) {
        let dom = slop_html::parse(html);
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let mut fonts = FontLibrary::new();
        let env = slop_css::MediaEnv { width: w as f32, height: h as f32, device_pixel_ratio: 1.0 };
        let styles = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), None);
        let layout = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: w as f32, height: h as f32 }, &Default::default());
        (dom, styles, layout, fonts)
    }

    #[test]
    fn cpu_vs_gpu_psnr_on_styled_page() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 24px; background: #f4f6f9; font-family: sans-serif; }
          .card { background: #ffffff; border: 2px solid #d0d7de; border-radius: 12px;
                  padding: 16px; box-shadow: 0 4px 12px rgba(0,0,0,0.18); margin-bottom: 16px; }
          .grad { height: 48px; border-radius: 8px;
                  background: linear-gradient(90deg, #1a73e8, #34a853 60%, #fbbc05); }
          h1 { margin: 0 0 8px 0; color: #202124; font-size: 22px; }
          p { margin: 0; color: #5f6368; font-size: 14px; }
        </style></head>
        <body>
          <div class="card">
            <h1>SlopBrowse GPU Renderer</h1>
            <p>Comparing CPU software canvas against OpenGL ES 3.0 SDF + glyph atlas output.</p>
          </div>
          <div class="grad"></div>
        </body></html>"#;

        let (w, h) = (640u32, 320u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let mut cpu = Canvas::new(w as usize, h as usize);
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut view::ScaledImages::default(), 0.0, 1.0, 0);

        let Ok((gpu, stats)) = render_page_headless_gpu(w, h, &mut fonts, &layout, &images, 0.0, 1.0, 0) else {
            eprintln!("skipping CPU-vs-GPU PSNR test: no headless GPU driver");
            return;
        };
        let psnr = psnr_canvas_from_row(&cpu, &gpu, 0);
        eprintln!("CPU vs GPU PSNR on styled page: {psnr:.2} dB (stats={stats:?})");
        assert!(psnr > 35.0, "CPU vs GPU PSNR too low: {psnr:.2} dB");
    }

    #[test]
    fn cached_scene_scroll_sticky_fixed_matches_cpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #fff; font-family: sans-serif; }
          .fixed { position: fixed; top: 8px; right: 8px; width: 90px; height: 28px;
                   background: #1a73e8; color: #fff; border-radius: 6px; padding: 4px; }
          .section { height: 260px; padding: 12px; background: #eef2f7; margin-bottom: 12px; }
          .sticky { position: sticky; top: 0; height: 32px; background: #34a853; color: #fff; padding: 6px; }
          .tri { width: 0; height: 0; border-top: 20px solid #ea4335; border-right: 20px solid #fbbc05;
                 border-bottom: 20px solid #34a853; border-left: 20px solid #4285f4; margin: 12px; }
          .radial { width: 120px; height: 60px; background: radial-gradient(circle, #ff0, #00f); }
          .clip { width: 140px; height: 40px; overflow: hidden; background: #ddd; }
          .tall { width: 140px; height: 120px; background: #c5221f; }
        </style></head>
        <body>
          <div class="fixed">Fixed</div>
          <div class="section"><div class="sticky">Sticky Header</div><div class="tri"></div><div class="radial"></div></div>
          <div class="section"><div class="clip"><div class="tall"></div></div></div>
        </body></html>"#;

        let (w, h) = (400u32, 240u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        // Scroll across 3 offsets on the SAME GpuState to exercise CachedPageScene zero-rebuild scrolling!
        for scroll_y in [0.0f32, 80.0, 210.0] {
            view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, scroll_y, 1.0, 0);
            let stats = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), scroll_y, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
            gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
            let psnr = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
            eprintln!("scroll={scroll_y:.0}: PSNR={psnr:.2} dB, stats={stats:?}");
            assert!(psnr > 34.0, "scroll={scroll_y}: PSNR too low ({psnr:.2} dB)");
            if scroll_y > 0.0 {
                // Warm scroll frame should upload ZERO new glyphs!
                assert_eq!(stats.texture_uploads, 0, "warm scroll should reuse cached scene & glyph atlas");
            }
        }
    }

    #[test]
    fn gpu_direct_yuv420_video_renders_through_display_item() {
        let html = r#"<!doctype html><html><head><style>body{margin:0;background:#000;} img{display:block;width:64px;height:48px;border-radius:8px;}</style></head><body><img src="v"></body></html>"#;
        let dom = slop_html::parse(html);
        let img_node = dom.nodes.iter().enumerate().find_map(|(i, n)| matches!(&n.data, slop_html::NodeData::Element(e) if e.name == "img").then_some(i)).unwrap();
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let mut fonts = FontLibrary::new();
        let env = slop_css::MediaEnv { width: 100.0, height: 100.0, device_pixel_ratio: 1.0 };
        let styles = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), None);
        let mut res = slop_layout::Resources::default();
        res.images.insert(img_node, (64.0, 48.0));
        let layout = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: 100.0, height: 100.0 }, &res);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(100, 100) else {
            return;
        };
        let y = vec![200u8; 64 * 48];
        let uv = vec![128u8; 32 * 24];
        gpu.upload_video_yuv420(img_node, 64, 48, &y, 64, &uv, &uv, 32).unwrap();
        gpu.render_browser_frame(100, 100, &mut fonts, Some(&layout), Some(&images), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        let mut out = Canvas::new(100, 100);
        gpu.readback_to_canvas(&mut out).unwrap();
        // Centre of video (32, 24) should be bright neutral grey (~214); corner (0, 0) clipped black by border-radius!
        let center = out.pixels[24 * 100 + 32];
        let corner = out.pixels[0];
        let r = (center >> 16) & 0xff;
        assert!((r as i32 - 214).abs() <= 4, "expected Y=200 grey (~214), got 0x{center:06x}");
        assert_eq!(corner, 0x000000, "expected rounded corner clipped to black, got 0x{corner:06x}");

        // Second frame of same dimensions updates the 3 R8 textures in-place WITHOUT invalidating CachedPageScene!
        let gen_before = gpu.images_gen;
        let y2 = vec![100u8; 64 * 48];
        let u2 = vec![90u8; 32 * 24];
        let v2 = vec![200u8; 32 * 24];
        let yuv_frame = std::sync::Arc::new(crate::media::Yuv420Frame {
            width: 64,
            height: 48,
            y: y2.clone(),
            u: u2.clone(),
            v: v2.clone(),
            y_stride: 64,
            uv_stride: 32,
        });
        gpu.upload_video_yuv420(img_node, 64, 48, &y2, 64, &u2, &v2, 32).unwrap();
        assert_eq!(gpu.images_gen, gen_before, "same-size YUV frame update must keep CachedPageScene hot");
        assert!(gpu.cached_scene.is_some());

        let mut node_pics = HashMap::new();
        node_pics.insert(img_node, Picture::from_yuv(yuv_frame));
        let images2 = PageImages { dom: Some(&dom), styles: Some(&styles), nodes: Some(&node_pics), ..Default::default() };

        let mut cpu = Canvas::new(100, 100);
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images2, &mut view::ScaledImages::default(), 0.0, 1.0, 0);
        gpu.render_browser_frame(100, 100, &mut fonts, Some(&layout), Some(&images2), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        gpu.readback_to_canvas(&mut out).unwrap();
        let psnr = psnr_canvas_from_row(&cpu, &out, 0);
        eprintln!("direct YUV420 GPU vs CPU PSNR: {psnr:.2} dB");
        assert!(psnr > 40.0, "direct YUV420 GPU vs CPU PSNR too low: {psnr:.2} dB");
    }

    #[test]
    fn gpu_nv12_video_matches_cpu_and_updates_in_place() {
        let html = r#"<!doctype html><html><head><style>
            body { margin: 0; background: #000; }
            img { display: block; width: 64px; height: 48px; border-radius: 10px; }
        </style></head><body><img src="x"></body></html>"#;
        let dom = slop_html::parse(html);
        let img_node = dom.nodes.iter().enumerate().find_map(|(i, n)| matches!(&n.data, slop_html::NodeData::Element(e) if e.name == "img").then_some(i)).unwrap();
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let mut fonts = FontLibrary::new();
        let env = slop_css::MediaEnv { width: 100.0, height: 100.0, device_pixel_ratio: 1.0 };
        let styles = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), None);
        let mut res = slop_layout::Resources::default();
        res.images.insert(img_node, (64.0, 48.0));
        let layout = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: 100.0, height: 100.0 }, &res);

        let Ok(mut gpu) = GpuState::new_headless(100, 100) else {
            return;
        };
        let y1 = vec![180u8; 64 * 48];
        let uv1 = vec![128u8; 64 * 24];
        gpu.upload_video_nv12(img_node, 64, 48, &y1, 64, &uv1, 64).unwrap();
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };
        gpu.render_browser_frame(100, 100, &mut fonts, Some(&layout), Some(&images), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();

        let gen_before = gpu.images_gen;
        let mut y2 = vec![0u8; 64 * 48];
        let mut uv2 = vec![0u8; 64 * 24];
        for row in 0..48 {
            for col in 0..64 {
                y2[row * 64 + col] = (40 + (col * 3)) as u8;
            }
        }
        for row in 0..24 {
            for col in 0..32 {
                let o = row * 64 + col * 2;
                uv2[o] = (80 + col * 3) as u8;
                uv2[o + 1] = (190 - row * 4) as u8;
            }
        }
        let nv12_frame = std::sync::Arc::new(crate::media::Nv12Frame {
            width: 64,
            height: 48,
            y: y2.clone(),
            uv: uv2.clone(),
            y_stride: 64,
            uv_stride: 64,
        });
        gpu.upload_video_nv12(img_node, 64, 48, &y2, 64, &uv2, 64).unwrap();
        assert_eq!(gpu.images_gen, gen_before, "same-size NV12 update must keep CachedPageScene hot");
        assert!(gpu.cached_scene.is_some());

        let mut node_pics = HashMap::new();
        node_pics.insert(img_node, Picture::from_nv12(nv12_frame));
        let images2 = PageImages { dom: Some(&dom), styles: Some(&styles), nodes: Some(&node_pics), ..Default::default() };
        let mut cpu = Canvas::new(100, 100);
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images2, &mut view::ScaledImages::default(), 0.0, 1.0, 0);
        let mut out = Canvas::new(100, 100);
        gpu.render_browser_frame(100, 100, &mut fonts, Some(&layout), Some(&images2), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        gpu.readback_to_canvas(&mut out).unwrap();
        let psnr = psnr_canvas_from_row(&cpu, &out, 0);
        eprintln!("direct NV12 GPU vs CPU PSNR: {psnr:.2} dB");
        assert!(psnr > 40.0, "direct NV12 GPU vs CPU PSNR too low: {psnr:.2} dB");
    }

    #[test]
    fn cpu_vs_gpu_transforms_filters_backdrop_mask_svg_hidpi() {
        let html = r##"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 16px; background: #f8fafc; font-family: sans-serif; }
          .row { display: flex; gap: 16px; margin-bottom: 16px; }
          .rot { width: 90px; height: 60px; background: #1a73e8; color: #fff; border-radius: 10px;
                 padding: 8px; transform: rotate(12deg) scale(1.05); filter: drop-shadow(4px 4px 4px rgba(0,0,0,0.45)); }
          .filt { width: 90px; height: 60px; background: linear-gradient(135deg, #ea4335, #fbbc05);
                  filter: grayscale(0.75) blur(2px); border-radius: 8px; }
          .bd-wrap { position: relative; width: 140px; height: 70px; overflow: hidden; border-radius: 8px; }
          .bd-top { height: 35px; background: #d93025; }
          .bd-bot { height: 35px; background: #188038; }
          .bd-glass { position: absolute; left: 20px; top: 15px; width: 100px; height: 40px;
                      background: rgba(255,255,255,0.35); backdrop-filter: blur(6px); }
          .rep { width: 220px; height: 32px; border-radius: 6px;
                 background: repeating-linear-gradient(45deg, #4285f4 0px, #4285f4 10px, #e8f0fe 10px, #e8f0fe 20px); }
          .masked { width: 140px; height: 40px; background: #9334e6;
                    mask-image: linear-gradient(90deg, rgba(0,0,0,1), rgba(0,0,0,0)); }
        </style></head>
        <body>
          <div class="row">
            <div class="rot">Rotated</div>
            <div class="filt"></div>
            <div class="bd-wrap"><div class="bd-top"></div><div class="bd-bot"></div><div class="bd-glass"></div></div>
          </div>
          <div class="row">
            <div class="rep"></div>
            <div class="masked"></div>
            <svg width="48" height="48" viewBox="0 0 48 48"><circle cx="24" cy="24" r="20" fill="#34a853"/><rect x="14" y="14" width="20" height="20" fill="#fff"/></svg>
          </div>
        </body></html>"##;

        // Test at BOTH scale=1.0 and HiDPI scale=2.0!
        for scale in [1.0f32, 2.0f32] {
            let (css_w, css_h) = (480u32, 200u32);
            let (dev_w, dev_h) = ((css_w as f32 * scale) as u32, (css_h as f32 * scale) as u32);
            let (dom, styles, layout, mut fonts) = layout_html(html, css_w, css_h);
            let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

            let mut cpu = Canvas::new(dev_w as usize, dev_h as usize);
            view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut view::ScaledImages::default(), 0.0, scale, 0);

            let Ok((gpu, stats)) = render_page_headless_gpu(dev_w, dev_h, &mut fonts, &layout, &images, 0.0, scale, 0) else {
                return;
            };
            let psnr = psnr_canvas_from_row(&cpu, &gpu, 0);
            eprintln!("transforms/filters/backdrop/mask/svg scale={scale}: PSNR={psnr:.2} dB, stats={stats:?}");
            assert!(psnr > 26.0, "scale={scale}: PSNR too low ({psnr:.2} dB)");
        }
    }

    #[test]
    fn mask_image_stays_aligned_when_scrolled_in_cached_scene() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #fff; }
          .spacer { height: 150px; background: #eee; }
          .masked { width: 200px; height: 60px; background: #1a73e8;
                    mask-image: linear-gradient(90deg, rgba(0,0,0,1), rgba(0,0,0,0)); }
        </style></head>
        <body><div class="spacer"></div><div class="masked"></div></body></html>"#;

        let (w, h) = (240u32, 120u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };
        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        for scroll_y in [0.0f32, 120.0] {
            view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, scroll_y, 1.0, 0);
            gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), scroll_y, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
            gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
            let psnr = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
            eprintln!("scrolled mask-image scroll={scroll_y}: PSNR={psnr:.2} dB");
            assert!(psnr > 40.0, "scrolled mask-image misaligned at scroll={scroll_y}: PSNR={psnr:.2} dB");
        }
    }

    #[test]
    fn dark_mode_text_and_cards_match_cpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 16px; background: #0d1117; color: #e6edf3; font-family: sans-serif; }
          .panel { background: #161b22; border: 1px solid #30363d; border-radius: 8px; padding: 12px;
                   box-shadow: 0 4px 16px rgba(0,0,0,0.5); }
          h2 { margin: 0 0 6px 0; font-size: 18px; color: #58a6ff; }
          p { margin: 0 0 6px 0; font-size: 13px; color: #c9d1d9; }
          code { font-family: monospace; background: #21262d; color: #f0883e; padding: 2px 5px; border-radius: 4px; }
        </style></head>
        <body>
          <div class="panel">
            <h2>Dark Mode Rendering</h2>
            <p>Crisp light-on-dark glyphs with <code>premultiplied</code> alpha and åäö ÅÄÖ.</p>
          </div>
        </body></html>"#;

        let (w, h) = (520u32, 160u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let mut cpu = Canvas::new(w as usize, h as usize);
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut view::ScaledImages::default(), 0.0, 1.0, 0);

        let Ok((gpu, stats)) = render_page_headless_gpu(w, h, &mut fonts, &layout, &images, 0.0, 1.0, 0) else {
            return;
        };
        let psnr = psnr_canvas_from_row(&cpu, &gpu, 0);
        eprintln!("dark mode PSNR: {psnr:.2} dB, stats={stats:?}");
        assert!(psnr > 45.0, "dark mode PSNR too low: {psnr:.2} dB");
    }

    #[test]
    fn cached_scene_pure_transforms_scroll_matches_cpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 20px; background: #fff; font-family: sans-serif; }
          .spacer { height: 120px; }
          .badge { width: 100px; height: 48px; background: #1a73e8; color: #fff;
                   border-radius: 10px; padding: 10px; transform: rotate(15deg) scale(1.1); }
          .card { width: 120px; height: 50px; margin-top: 40px; background: #34a853;
                  border: 3px solid #137333; border-radius: 8px; transform: rotate(-8deg); }
        </style></head>
        <body>
          <div class="spacer"></div>
          <div class="badge">Hello</div>
          <div class="card"></div>
        </body></html>"#;

        let (w, h) = (320u32, 220u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        assert!(!has_dynamic_in_offscreen_transform(&layout.items), "pure 2D transforms should stay in CachedPageScene!");
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        for scroll_y in [0.0f32, 90.0] {
            view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, scroll_y, 1.0, 0);
            let stats = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), scroll_y, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
            gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
            let psnr = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
            eprintln!("cached pure-transform scroll={scroll_y}: PSNR={psnr:.2} dB, stats={stats:?}");
            assert!(psnr > 29.0, "pure-transform scroll={scroll_y} PSNR too low: {psnr:.2} dB");
            assert_eq!(stats.passes, 1, "pure 2D transforms should require only 1 pass (no offscreen FBO)");
            if scroll_y > 0.0 {
                assert_eq!(stats.texture_uploads, 0, "warm scroll should reuse cached transform scene");
            }
        }
    }

    #[test]
    fn cached_scene_offscreen_filter_layers_reuse_fbo_across_scroll() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 16px; background: #f8f9fa; font-family: sans-serif; }
          .card { width: 140px; height: 56px; margin-bottom: 18px; border-radius: 10px;
                  padding: 10px; background: #1a73e8; color: #fff; font-weight: bold; }
          .c1 { filter: grayscale(0.8); }
          .c2 { filter: blur(2px) drop-shadow(3px 4px 4px rgba(0,0,0,0.4)); }
          .c3 { overflow: hidden; transform: rotate(-4deg); background: #34a853; }
          .spacer { height: 260px; }
          .c4 { filter: sepia(0.9); background: #d93025; }
        </style></head>
        <body>
          <div class="card c1">Filtered 1</div>
          <div class="card c2">Blurred 2</div>
          <div class="card c3">Clipped 3</div>
          <div class="spacer"></div>
          <div class="card c4">Below fold</div>
        </body></html>"#;

        let (w, h) = (320u32, 260u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        // Frame 1 at y=0: renders visible offscreen layers (c1..c3) lazily, skips off-screen c4.
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, 0.0, 1.0, 0);
        let s1 = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
        let psnr1 = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
        eprintln!("cached offscreen layers frame1 (y=0): PSNR={psnr1:.2} dB, stats={s1:?}");
        assert!(gpu.cached_scene.is_some(), "offscreen filter page should stay in CachedPageScene!");
        assert!(s1.passes >= 4, "first frame should render visible offscreen layers + surface, got {}", s1.passes);
        assert!(psnr1 > 30.0, "offscreen layers y=0 PSNR too low: {psnr1:.2} dB");

        // Frame 2 scrolled slightly (y=24): c1..c3 are ALREADY cached -> 1 pass total, 0 child passes!
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, 24.0, 1.0, 0);
        let s2 = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), 24.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
        let psnr2 = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
        eprintln!("cached offscreen layers frame2 (y=24): PSNR={psnr2:.2} dB, stats={s2:?}");
        assert_eq!(s2.passes, 1, "warm scroll of cached offscreen layers must run in 1 pass (0 child FBO re-renders)!");
        assert_eq!(s2.texture_uploads, 0);
        assert!(psnr2 > 30.0, "offscreen layers y=24 PSNR too low: {psnr2:.2} dB");

        // Frame 3 scrolled down to reveal c4 (y=300): lazily renders c4 once, then frame 4 (y=320) is back to 1 pass!
        view::paint_viewport(&mut cpu, &mut fonts, &layout, &images, &mut scaled, 300.0, 1.0, 0);
        let s3 = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), 300.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
        let psnr3 = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
        eprintln!("cached offscreen layers frame3 (y=300): PSNR={psnr3:.2} dB, stats={s3:?}");
        assert_eq!(s3.passes, 2, "only newly revealed below-fold layer c4 should render (1 child + 1 main)");
        assert!(psnr3 > 30.0, "offscreen layers y=300 PSNR too low: {psnr3:.2} dB");

        let s4 = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), 320.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert_eq!(s4.passes, 1, "frame4 after c4 cached must be 1 pass again");

        // Clearing page cache must release all cached targets cleanly back through the FBO pool.
        gpu.clear_page_cache();
        assert_eq!(gpu.renderer.pooled_target_count(), 0);
    }

    #[test]
    fn compositor_only_transform_and_opacity_animations_zero_relayout_matches_cpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          @keyframes spin-slide {
            from { transform: translate(0px, 0px) rotate(0deg); }
            to { transform: translate(60px, 20px) rotate(90deg); }
          }
          @keyframes fade {
            from { opacity: 0.2; }
            to { opacity: 1.0; }
          }
          body { margin: 0; padding: 20px; background: #ffffff; font-family: sans-serif; }
          #mover { width: 64px; height: 40px; background: #1a73e8; border-radius: 8px;
                   animation: spin-slide 1000ms linear; }
          #fader { width: 80px; height: 40px; margin-top: 30px; background: #d93025;
                   border-radius: 6px; animation: fade 1000ms linear; }
        </style></head>
        <body>
          <div id="mover"></div>
          <div id="fader"></div>
        </body></html>"#;

        let (w, h) = (260u32, 200u32);
        let dom = slop_html::parse(html);
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let env = slop_css::MediaEnv { width: w as f32, height: h as f32, device_pixel_ratio: 1.0 };
        let mut fonts = FontLibrary::new();

        // Initial style + layout at t = 0 ms with a live timeline.
        let mut anim = slop_style::Animations::new();
        anim.now = 0.0;
        let styles0 = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), Some(&mut anim));
        assert!(anim.can_compositor_step(), "transform+opacity page should be compositor-steppable!");
        let layout0 = slop_layout::layout_with(&dom, &styles0, &mut fonts, slop_layout::Viewport { width: w as f32, height: h as f32 }, &slop_layout::Resources::default());
        let images0 = PageImages { dom: Some(&dom), styles: Some(&styles0), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        // Frame 0: builds CachedPageScene once (and caches #fader offscreen FBO once).
        let s0 = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout0), Some(&images0), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert!(gpu.has_cached_scene());
        assert_eq!(s0.passes, 2, "frame 0 renders #fader offscreen layer + surface (#mover is zero-FBO Spatial)");

        // Animate through t = 250, 500, 750 ms WITHOUT re-running style or layout!
        // Compare against a fresh full-restyle + full-relayout CPU reference at each timestamp.
        let mut cpu_anim = slop_style::Animations::new();
        cpu_anim.now = 0.0;
        let _ = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), Some(&mut cpu_anim));

        for t in [250.0f64, 500.0, 750.0] {
            let updates = anim.sample_compositor(t).expect("mid-animation should sample compositor-only");
            assert_eq!(updates.len(), 2);
            assert!(gpu.apply_compositor_animations(&updates), "apply_compositor_animations should succeed on CachedPageScene");

            let stats = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout0), Some(&images0), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
            gpu.readback_to_canvas(&mut gpu_canvas).unwrap();
            assert_eq!(stats.passes, 1, "zero-relayout animation frame at t={t}ms must be 1 pass (0 child FBO re-renders)!");
            assert_eq!(stats.texture_uploads, 0);

            // Reference CPU full restyle + relayout at timestamp t.
            cpu_anim.now = t;
            let styles_t = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), Some(&mut cpu_anim));
            let layout_t = slop_layout::layout_with(&dom, &styles_t, &mut fonts, slop_layout::Viewport { width: w as f32, height: h as f32 }, &slop_layout::Resources::default());
            let images_t = PageImages { dom: Some(&dom), styles: Some(&styles_t), ..Default::default() };
            view::paint_viewport(&mut cpu, &mut fonts, &layout_t, &images_t, &mut scaled, 0.0, 1.0, 0);

            let psnr = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
            eprintln!("zero-relayout compositor animation t={t}ms: PSNR={psnr:.2} dB, stats={stats:?}");
            assert!(psnr > 34.0, "compositor animation t={t}ms PSNR too low: {psnr:.2} dB");
        }

        // At t = 1000 ms (animation end), sample_compositor must return None so caller does 1 relayout & fires animationend!
        assert!(anim.sample_compositor(1000.0).is_none(), "finished animation must fall back to relayout for animationend");
    }

    #[test]
    fn in_place_canvas_rgba_update_keeps_cached_scene_warm() {
        let html = r#"<!doctype html><html><head><style>body{margin:0;background:#000;} img{display:block;width:64px;height:48px;}</style></head><body><img src="c"></body></html>"#;
        let dom = slop_html::parse(html);
        let node = dom.nodes.iter().enumerate().find_map(|(i, n)| matches!(&n.data, slop_html::NodeData::Element(e) if e.name == "img").then_some(i)).unwrap();
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let mut fonts = FontLibrary::new();
        let env = slop_css::MediaEnv { width: 80.0, height: 80.0, device_pixel_ratio: 1.0 };
        let styles = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), None);
        let mut res = slop_layout::Resources::default();
        res.images.insert(node, (64.0, 48.0));
        let layout = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: 80.0, height: 80.0 }, &res);

        let Ok(mut gpu) = GpuState::new_headless(80, 80) else {
            return;
        };
        let mut red = vec![0u8; 64 * 48 * 4];
        for px in red.chunks_exact_mut(4) {
            px.copy_from_slice(&[240, 20, 20, 255]);
        }
        let mut node_pics = HashMap::new();
        node_pics.insert(node, Picture::from_image(slop_image::Image { width: 64, height: 48, rgba: red }));
        let images1 = PageImages { dom: Some(&dom), styles: Some(&styles), nodes: Some(&node_pics), ..Default::default() };

        gpu.render_browser_frame(80, 80, &mut fonts, Some(&layout), Some(&images1), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert!(gpu.has_cached_scene());
        let gen_before = gpu.images_gen;

        // Frame 2: same-size green frame updates GPU texture in-place WITHOUT invalidating CachedPageScene!
        let mut green = vec![0u8; 64 * 48 * 4];
        for px in green.chunks_exact_mut(4) {
            px.copy_from_slice(&[20, 230, 40, 255]);
        }
        assert!(gpu.update_node_rgba(node, 64, 48, &green).unwrap(), "same-size RGBA update must succeed in place");
        assert_eq!(gpu.images_gen, gen_before, "in-place canvas update must keep CachedPageScene hot");
        assert!(gpu.has_cached_scene());

        let stats = gpu.render_browser_frame(80, 80, &mut fonts, Some(&layout), Some(&images1), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert_eq!(stats.passes, 1);
        assert_eq!(stats.texture_uploads, 0);
        let mut out = Canvas::new(80, 80);
        gpu.readback_to_canvas(&mut out).unwrap();
        let center = out.pixels[24 * 80 + 32];
        let (r, g, b) = ((center >> 16) & 0xff, (center >> 8) & 0xff, center & 0xff);
        assert!(g > 210 && r < 40 && b < 60, "expected updated green canvas pixel, got ({r},{g},{b})");
    }

    #[test]
    fn rounded_overflow_hidden_clips_children_and_scrolls() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #ffffff; }
          .spacer { height: 60px; }
          .card { width: 100px; height: 100px; margin-left: 20px; border-radius: 30px; overflow: hidden; background: #ffffff; }
          .child { width: 100px; height: 100px; background: #e53935; }
        </style></head>
        <body>
          <div class="spacer"></div>
          <div class="card"><div class="child"></div></div>
          <div class="spacer"></div>
        </body></html>"#;

        let (w, h) = (140u32, 180u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut out = Canvas::new(w as usize, h as usize);

        for (scroll_y, card_top) in [(0.0f32, 60usize), (40.0f32, 20usize)] {
            let stats = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout), Some(&images), scroll_y, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
            assert_eq!(stats.passes, 1, "analytical rounded overflow clip needs only 1 pass (no stencil)");
            gpu.readback_to_canvas(&mut out).unwrap();
            // Corner pixel (22, card_top + 2) is outside the r=30 rounded corner -> clipped to white!
            let corner = out.pixels[(card_top + 2) * w as usize + 22];
            assert_eq!(corner, 0xffffff, "scroll={scroll_y}: corner must be clipped to white, got 0x{corner:06x}");
            // Center pixel (70, card_top + 50) is inside -> red child!
            let center = out.pixels[(card_top + 50) * w as usize + 70];
            let r = (center >> 16) & 0xff;
            assert!(r > 210, "scroll={scroll_y}: center must show red child, got 0x{center:06x}");
        }
    }

    #[test]
    fn gpu_inner_scroll_container_zero_relayout_matches_cpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; padding: 12px; background: #fff; font-family: sans-serif; }
          #box { width: 180px; height: 100px; overflow: auto; border: 2px solid #333; background: #f5f5f5; }
          .row { height: 40px; padding: 8px; }
          .r1 { background: #e53935; color: #fff; }
          .r2 { background: #1e88e5; color: #fff; }
          .r3 { background: #43a047; color: #fff; }
          .r4 { background: #fb8c00; color: #fff; }
        </style></head>
        <body>
          <div id="box">
            <div class="row r1">Row 1</div>
            <div class="row r2">Row 2</div>
            <div class="row r3">Row 3</div>
            <div class="row r4">Row 4</div>
          </div>
        </body></html>"#;

        let (w, h) = (240u32, 160u32);
        let dom = slop_html::parse(html);
        let box_node = dom.nodes.iter().enumerate().find_map(|(i, n)| match &n.data {
            slop_html::NodeData::Element(e) if e.attr("id") == Some("box") => Some(i),
            _ => None,
        }).unwrap();
        let css = html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let sheets = vec![slop_style::AuthorSheet::new(slop_css::parse_stylesheet(css), None, None)];
        let env = slop_css::MediaEnv { width: w as f32, height: h as f32, device_pixel_ratio: 1.0 };
        let styles = slop_style::Styler::new(&dom, &sheets, &env).style(&dom, &HashMap::new(), None);
        let mut fonts = FontLibrary::new();

        // Initial layout at element_scroll = 0.
        let layout0 = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: w as f32, height: h as f32 }, &slop_layout::Resources::default());
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok(mut gpu) = GpuState::new_headless(w, h) else {
            return;
        };
        let mut gpu_canvas = Canvas::new(w as usize, h as usize);
        let mut cpu = Canvas::new(w as usize, h as usize);
        let mut scaled = view::ScaledImages::default();

        gpu.render_browser_frame(w, h, &mut fonts, Some(&layout0), Some(&images), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert!(gpu.has_cached_scene());

        // Scroll inner container to y=60 WITHOUT re-running layout on GPU!
        assert!(gpu.update_element_scroll(box_node, slop_layout::ScrollOffset::new(0.0, 60.0)), "inner scroller should update directly in CachedPageScene");
        let stats = gpu.render_browser_frame(w, h, &mut fonts, Some(&layout0), Some(&images), 0.0, 1.0, 1.0, 0, None, &[], None, None, None, false).unwrap();
        assert_eq!(stats.passes, 1);
        assert_eq!(stats.texture_uploads, 0);
        gpu.readback_to_canvas(&mut gpu_canvas).unwrap();

        // Reference CPU full relayout with scroll[box_node] = 60.0.
        let mut res60 = slop_layout::Resources::default();
        res60.scroll.insert(box_node, slop_layout::ScrollOffset::new(0.0, 60.0));
        let layout60 = slop_layout::layout_with(&dom, &styles, &mut fonts, slop_layout::Viewport { width: w as f32, height: h as f32 }, &res60);
        view::paint_viewport(&mut cpu, &mut fonts, &layout60, &images, &mut scaled, 0.0, 1.0, 0);

        let psnr = psnr_canvas_from_row(&cpu, &gpu_canvas, 0);
        eprintln!("zero-relayout GPU inner scroll (y=60): PSNR={psnr:.2} dB, stats={stats:?}");
        assert!(psnr > 38.0, "GPU inner scroll PSNR too low: {psnr:.2} dB");
    }

    #[test]
    fn css_3d_perspective_rotate_y_renders_trapezoid() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #ffffff; }
          .card {
            width: 100px; height: 100px; margin: 40px 0 0 50px;
            background: #1a73e8;
            transform: perspective(260px) rotateY(45deg);
          }
        </style></head>
        <body><div class="card"></div></body></html>"#;

        let (w, h) = (200u32, 180u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok((canvas, stats)) = render_page_headless_gpu(w, h, &mut fonts, &layout, &images, 0.0, 1.0, 0) else {
            return;
        };
        assert_eq!(stats.passes, 1, "pure CSS 3D transform renders in 1 GPU pass");

        // Measure vertical span of blue pixels on the left side vs right side of the rotated card.
        // With positive rotateY(45deg) and perspective(260px), x<0 moves toward +z (closer -> taller)
        // and x>0 moves toward -z (farther -> shorter).
        let col_blue_height = |x: usize| -> usize {
            (0..h as usize)
                .filter(|&y| {
                    let p = canvas.pixels[y * w as usize + x];
                    let (r, b) = ((p >> 16) & 0xff, p & 0xff);
                    b > 180 && r < 100
                })
                .count()
        };
        let left_h = col_blue_height(72);
        let right_h = col_blue_height(128);
        eprintln!("CSS 3D perspective rotateY(45deg): left_h={left_h}px, right_h={right_h}px");
        assert!(left_h > 95, "nearer left edge should expand past 100px height (got {left_h})");
        assert!(right_h > 60 && right_h < left_h - 10, "farther right edge should foreshorten (left={left_h}, right={right_h})");
    }

    #[test]
    fn css_mix_blend_mode_and_clip_path_shapes_render_on_gpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #c86432; position: relative; }
          .mul {
            position: absolute; left: 0; top: 0; width: 50px; height: 50px;
            background: #80ff00; mix-blend-mode: multiply;
          }
          .diff {
            position: absolute; left: 50px; top: 0; width: 50px; height: 50px;
            background: #ff8000; mix-blend-mode: difference;
          }
          .circ {
            position: absolute; left: 100px; top: 0; width: 60px; height: 60px;
            background: #ffffff; clip-path: circle(25px at 30px 30px);
          }
          .ell {
            position: absolute; left: 160px; top: 0; width: 60px; height: 40px;
            background: #00ff88; clip-path: ellipse(28px 14px at 50% 50%);
          }
          .ins {
            position: absolute; left: 0; top: 60px; width: 80px; height: 50px;
            background: #3399ff; clip-path: inset(5px 10px round 15px);
          }
        </style></head>
        <body>
          <div class="mul"></div>
          <div class="diff"></div>
          <div class="circ"></div>
          <div class="ell"></div>
          <div class="ins"></div>
        </body></html>"#;

        let (w, h) = (240u32, 120u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok((canvas, _stats)) = render_page_headless_gpu(w, h, &mut fonts, &layout, &images, 0.0, 1.0, 0) else {
            return;
        };
        let px = |x: usize, y: usize| -> (u8, u8, u8) {
            let p = canvas.pixels[y * w as usize + x];
            (((p >> 16) & 0xff) as u8, ((p >> 8) & 0xff) as u8, (p & 0xff) as u8)
        };
        let bg = (0xc8u8, 0x64u8, 0x32u8);

        // mix-blend-mode: multiply of #80ff00 over #c86432 -> ~(100, 100, 0)
        let m = px(25, 25);
        assert!((m.0 as i32 - 100).abs() <= 3 && (m.1 as i32 - 100).abs() <= 3 && m.2 <= 2, "CSS multiply={m:?}");

        // mix-blend-mode: difference of #ff8000 over #c86432 -> ~(55, 28, 50)
        let d = px(75, 25);
        assert!((d.0 as i32 - 55).abs() <= 3 && (d.1 as i32 - 28).abs() <= 3 && (d.2 as i32 - 50).abs() <= 2, "CSS difference={d:?}");

        // clip-path: circle(25px at 30px 30px) in [100..160, 0..60]: center is white, corner is bg
        assert_eq!(px(130, 30), (255, 255, 255), "circle center should be white");
        assert_eq!(px(103, 3), bg, "circle corner should be clipped to backdrop");

        // clip-path: ellipse(28px 14px at 50% 50%) in [160..220, 0..40]: center is green, top/corner is bg
        assert_eq!(px(190, 20), (0, 255, 136), "ellipse center should be green");
        assert_eq!(px(190, 2), bg, "ellipse outside vertical radius should be clipped");

        // clip-path: inset(5px 10px round 15px) in [0..80, 60..110]: center is blue, inset edge + rounded corner are bg
        assert_eq!(px(40, 85), (0x33, 0x99, 0xff), "inset center should be blue");
        assert_eq!(px(5, 85), bg, "inset left margin should be clipped");
        assert_eq!(px(12, 67), bg, "inset rounded corner should be clipped");
    }

    #[test]
    fn css_backdrop_filter_chain_and_polygon_clip_path_render_on_gpu() {
        let html = r#"<!doctype html>
        <html><head><style>
          body { margin: 0; background: #2040a0; position: relative; }
          .glass {
            position: absolute; left: 10px; top: 10px; width: 60px; height: 60px;
            border-radius: 16px;
            backdrop-filter: invert(100%);
          }
          .tri {
            position: absolute; left: 90px; top: 10px; width: 60px; height: 60px;
            background: #ffdd00;
            clip-path: polygon(50% 0%, 100% 100%, 0% 100%);
          }
        </style></head>
        <body>
          <div class="glass"></div>
          <div class="tri"></div>
        </body></html>"#;

        let (w, h) = (180u32, 90u32);
        let (dom, styles, layout, mut fonts) = layout_html(html, w, h);
        let images = PageImages { dom: Some(&dom), styles: Some(&styles), ..Default::default() };

        let Ok((canvas, _stats)) = render_page_headless_gpu(w, h, &mut fonts, &layout, &images, 0.0, 1.0, 0) else {
            return;
        };
        let px = |x: usize, y: usize| -> (u8, u8, u8) {
            let p = canvas.pixels[y * w as usize + x];
            (((p >> 16) & 0xff) as u8, ((p >> 8) & 0xff) as u8, (p & 0xff) as u8)
        };
        let bg = (0x20u8, 0x40u8, 0xa0u8);

        // backdrop-filter: invert(100%) on #2040a0 -> #dfbf5f = (223, 191, 95) inside rounded box, untouched bg in rounded corner!
        let mid = px(40, 40);
        assert!((mid.0 as i32 - 223).abs() <= 3 && (mid.1 as i32 - 191).abs() <= 3 && (mid.2 as i32 - 95).abs() <= 3, "backdrop invert={mid:?}");
        assert_eq!(px(11, 11), bg, "backdrop-filter should respect border-radius corner");

        // clip-path: polygon(50% 0%, 100% 100%, 0% 100%) in [90..150, 10..70]:
        // Bottom center (120, 60) is yellow; top-left corner (95, 15) is clipped to bg!
        assert_eq!(px(120, 60), (0xff, 0xdd, 0x00), "polygon interior should be yellow");
        assert_eq!(px(95, 15), bg, "polygon exterior corner should be clipped to backdrop");
    }
}

/// Projection of a visible part of a remote surface into the content
/// viewport during an asynchronous fullscreen resize. All units are
/// device pixels relative to the content origin.
#[derive(Clone, Copy, Debug)]
pub struct ViewportFit {
    src: [f32; 4],
    dst: [f32; 4],
    scale: f32,
}

impl ViewportFit {
    pub fn new(src: [f32; 4], width: u32, height: u32) -> Option<Self> {
        let [_, _, sw, sh] = src;
        if sw <= 0.0 || sh <= 0.0 || width == 0 || height == 0 || !src.into_iter().all(f32::is_finite) {
            return None;
        }
        let (w, h) = (width as f32, height as f32);
        let scale = (w / sw).min(h / sh);
        let dst = [(w - sw * scale) * 0.5, (h - sh * scale) * 0.5, sw * scale, sh * scale];
        Some(Self { src, dst, scale })
    }

    fn map(self, [x, y, w, h]: [f32; 4]) -> [f32; 4] {
        [self.dst[0] + (x - self.src[0]) * self.scale, self.dst[1] + (y - self.src[1]) * self.scale, w * self.scale, h * self.scale]
    }

    pub fn unproject(self, x: f32, y: f32) -> (f32, f32) {
        let [x0, y0, w, h] = self.dst;
        if x < x0 || y < y0 || x >= x0 + w || y >= y0 + h {
            return (-1.0, -1.0);
        }
        (self.src[0] + (x - x0) / self.scale, self.src[1] + (y - y0) / self.scale)
    }
}

/// A remote video to draw: its textures, where (device pixels of the
/// renderer's frame) and which part of the picture.
pub struct RemoteVideoDraw {
    pub yuv: slop_gpu::YuvTextures,
    pub rect: [f32; 4],
    pub uv: [f32; 4],
}

/// One browser-composited child OOPIF quad prepared by [`GpuState::sync_remote_oopifs`].
pub struct RemoteOopifDraw {
    pub tex: TextureId,
    pub rect: [f32; 4],
    pub clip: [i32; 4],
}
