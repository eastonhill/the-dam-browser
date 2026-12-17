//! `slop_gpu`: API-independent 2D/compositor GPU renderer for SlopBrowse.
//!
//! Architecture:
//! 1. **Scene / RenderGraph layer** (`spatial`, `clip`, `atlas`, `cache`, `scene`):
//!    100% pure Rust, independent of any graphics API. Manages `Mat4` spatial
//!    trees, analytical rounded-rect SDF clips, shelf-packed `R8`/`RGBA8` glyph
//!    atlases, LRU-budgeted RGBA and 3-plane YUV420 textures, and instanced
//!    render-pass batching.
//! 2. **Backend layer** (`backend`, and `gl` in Milestone M2):
//!    A Vulkan/Metal-style [`GpuBackend`] trait executing explicit render
//!    passes without leaking global driver state upward. The first concrete
//!    backend uses dynamically loaded EGL/WGL + OpenGL 3.3 / GLES 3.0 with zero
//!    external crate dependencies.

pub mod atlas;
pub mod backend;
pub mod cache;
pub mod clip;
pub mod gl;
pub mod scene;
pub mod spatial;
pub mod webgl;

pub use atlas::{AtlasFormat, AtlasRegion, AtlasUpload, GlyphAtlas, GlyphKey};
pub use backend::{DmaBufPlane, ExternalTexture, FrameStats, GpuBackend, GpuInfo, NativeWindow, NullBackend, TargetId, TextureFilter, TextureFormat, TextureId};
pub use cache::{CachedTexture, TextureCache, TextureKey, YuvTextures, premultiply_rgba};
pub use clip::{ClipStack, ClipState, RoundedClip, ScissorRect};
pub use scene::{
    BlendMode, BorderInstance, Color, DrawOp, Frame, GlyphInstance, GradientInstance, GradientKind, GradientStop, ImageInstance, LayerFilter, LoadOp, PassTarget,
    RectInstance, RenderPass, ShadowInstance, YuvInstance, rect_instance,
};
pub use spatial::{Mat4, SpatialId, SpatialKind, SpatialTree};
pub use webgl::{WebGlActiveInfo, WebGlContext, WebGlContextAttrs, WebGlParam, WebGlShaderPrecision};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

static PROCESS_GPU_DISABLED: AtomicBool = AtomicBool::new(false);

struct PooledTarget {
    id: TargetId,
    width: u32,
    height: u32,
    bytes: usize,
    last_used: u64,
}

/// High-level GPU renderer owning the backend, glyph atlases (`R8` mask and
/// `RGBA8` colour emoji), LRU texture cache, and reusable offscreen FBO pool.
pub struct GpuRenderer {
    backend: Box<dyn GpuBackend>,
    mask_atlas: GlyphAtlas,
    mask_tex: TextureId,
    color_atlas: GlyphAtlas,
    color_tex: TextureId,
    textures: TextureCache,
    /// Dimensions of currently checked-out offscreen render targets.
    live_targets: HashMap<TargetId, (u32, u32)>,
    /// Idle offscreen FBO targets retained for zero-allocation reuse across frames.
    target_pool: Vec<PooledTarget>,
    target_pool_bytes: usize,
    frame_index: u64,
    size: (u32, u32),
    debug: bool,
}

const MASK_ATLAS_SIZE: u32 = 2048;
const COLOR_ATLAS_SIZE: u32 = 1024;
const MAX_POOLED_TARGETS: usize = 32;
const MAX_POOLED_TARGET_BYTES: usize = 32 * 1024 * 1024;
const TARGET_POOL_TTL_FRAMES: u64 = 60;

impl GpuRenderer {
    /// Permanently disable in-process GPU/WGL/WebGL initialisation for the
    /// current process (used by Windows lockdown-sandboxed renderer processes
    /// where `DisallowWin32kSystemCalls` and ACG make WGL ICD drivers unsafe).
    pub fn disable_in_process() {
        PROCESS_GPU_DISABLED.store(true, Ordering::Relaxed);
    }

    /// True if `SLOP_NO_GPU` is set to a non-zero value, or if GPU has been
    /// disabled for this process via [`Self::disable_in_process`].
    pub fn disabled_by_env() -> bool {
        PROCESS_GPU_DISABLED.load(Ordering::Relaxed)
            || std::env::var_os("SLOP_NO_GPU").is_some_and(|v| !v.is_empty() && v != "0")
    }

    /// Create a GPU renderer using the default native backend (OpenGL 3.3 /
    /// GLES 3.0 via dynamic EGL/WGL). Returns `Err` if disabled by
    /// `SLOP_NO_GPU` or if no compatible GPU/driver is available, so callers
    /// can fall back cleanly to CPU `Canvas` + `softbuffer`.
    pub fn new(window: NativeWindow, width: u32, height: u32) -> Result<Self, String> {
        if Self::disabled_by_env() {
            return Err("GPU disabled by SLOP_NO_GPU".into());
        }
        let backend = gl::GlBackend::new(window, width, height)?;
        Self::with_backend(Box::new(backend), width, height)
    }

    /// Create a headless offscreen GPU renderer (for `--gpu` screenshots and tests).
    pub fn new_headless(width: u32, height: u32) -> Result<Self, String> {
        Self::new(NativeWindow::Headless, width, height)
    }

    /// Create a headless offscreen GPU renderer sharing VRAM textures with the
    /// primary window context when available (used by GPU 2D `<canvas>` for
    /// zero-copy compositing).
    pub fn new_shared_headless(width: u32, height: u32) -> Result<Self, String> {
        if Self::disabled_by_env() {
            return Err("GPU disabled by SLOP_NO_GPU".into());
        }
        let backend = gl::GlBackend::new_shared_headless(width, height)?;
        Self::with_backend(Box::new(backend), width, height)
    }

    /// Register this renderer's context as the process-wide share anchor (useful
    /// in headless zero-copy tests; window contexts register automatically).
    pub fn register_as_share_anchor(&self) {
        self.backend.register_as_share_anchor();
    }

    pub fn is_shared(&self) -> bool {
        self.backend.is_shared()
    }

    /// Wrap any [`GpuBackend`] with managed glyph atlases and texture cache.
    pub fn with_backend(mut backend: Box<dyn GpuBackend>, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        backend.resize(w, h)?;
        let max_dim = backend.info().max_texture_size.max(512);
        let mask_dim = MASK_ATLAS_SIZE.min(max_dim);
        let color_dim = COLOR_ATLAS_SIZE.min(max_dim);
        let mask_tex = backend.create_texture(mask_dim, mask_dim, TextureFormat::R8, TextureFilter::Linear, None)?;
        let color_tex = backend.create_texture(color_dim, color_dim, TextureFormat::Rgba8, TextureFilter::Linear, None)?;
        let debug = std::env::var_os("SLOP_DEBUG_GPU").is_some_and(|v| !v.is_empty() && v != "0");
        if debug {
            let info = backend.info();
            eprintln!(
                "[gpu] initialised {} ({} / {} / {}, max_tex={})",
                info.backend, info.vendor, info.renderer, info.version, info.max_texture_size
            );
        }
        Ok(GpuRenderer {
            backend,
            mask_atlas: GlyphAtlas::new(AtlasFormat::R8, mask_dim, mask_dim),
            mask_tex,
            color_atlas: GlyphAtlas::new(AtlasFormat::Rgba8, color_dim, color_dim),
            color_tex,
            textures: TextureCache::default(),
            live_targets: HashMap::new(),
            target_pool: Vec::new(),
            target_pool_bytes: 0,
            frame_index: 0,
            size: (w, h),
            debug,
        })
    }

    pub fn info(&self) -> &GpuInfo {
        self.backend.info()
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);
        if self.size != (w, h) {
            self.backend.resize(w, h)?;
            self.size = (w, h);
        }
        Ok(())
    }

    pub fn mask_atlas_texture(&self) -> TextureId {
        self.mask_tex
    }

    pub fn color_atlas_texture(&self) -> TextureId {
        self.color_tex
    }

    pub fn mask_atlas_size(&self) -> (u32, u32) {
        self.mask_atlas.size()
    }

    pub fn color_atlas_size(&self) -> (u32, u32) {
        self.color_atlas.size()
    }

    /// Look up or pack an `R8` anti-aliased glyph bitmap into the mask atlas.
    /// If the atlas fills up, clears it and retries once (note: callers should
    /// check `mask_atlas_generation()` or flush between frames if needed).
    pub fn pack_mask_glyph(&mut self, key: GlyphKey, w: u32, h: u32, coverage: &[u8]) -> Option<AtlasRegion> {
        if let Some(r) = self.mask_atlas.get(&key) {
            return Some(r);
        }
        if let Some(r) = self.mask_atlas.insert(key, w, h, coverage) {
            return Some(r);
        }
        self.mask_atlas.clear();
        self.mask_atlas.insert(key, w, h, coverage)
    }

    /// Look up or pack a colour glyph (`RGBA8`, straight alpha; premultiplied
    /// before upload) into the colour emoji atlas.
    pub fn pack_color_glyph(&mut self, key: GlyphKey, w: u32, h: u32, straight_rgba: &[u8]) -> Option<AtlasRegion> {
        if let Some(r) = self.color_atlas.get(&key) {
            return Some(r);
        }
        let premul = premultiply_rgba(straight_rgba);
        if let Some(r) = self.color_atlas.insert(key, w, h, &premul) {
            return Some(r);
        }
        self.color_atlas.clear();
        self.color_atlas.insert(key, w, h, &premul)
    }

    pub fn mask_atlas_generation(&self) -> u64 {
        self.mask_atlas.generation()
    }

    pub fn color_atlas_generation(&self) -> u64 {
        self.color_atlas.generation()
    }

    pub fn get_cached_texture(&mut self, key: &TextureKey) -> Option<CachedTexture> {
        self.textures.get(key)
    }

    /// Create or update a dedicated unmanaged premultiplied RGBA8 texture in
    /// place (used for chrome overlays like the top toolbar strip).
    pub fn upsert_rgba_texture(
        &mut self,
        slot: &mut Option<(TextureId, u32, u32)>,
        width: u32,
        height: u32,
        straight_rgba: &[u8],
    ) -> Result<TextureId, String> {
        let premul = premultiply_rgba(straight_rgba);
        self.upsert_premultiplied_rgba_texture(slot, width, height, &premul)
    }

    /// Create or update a dedicated unmanaged premultiplied RGBA8 texture in
    /// place directly from already-premultiplied RGBA8 pixels (zero extra
    /// allocation or premultiply pass).
    pub fn upsert_premultiplied_rgba_texture(
        &mut self,
        slot: &mut Option<(TextureId, u32, u32)>,
        width: u32,
        height: u32,
        premul_rgba: &[u8],
    ) -> Result<TextureId, String> {
        let w = width.max(1);
        let h = height.max(1);
        if let Some((id, sw, sh)) = *slot {
            if sw == w && sh == h {
                self.backend.update_texture(id, 0, 0, w, h, premul_rgba)?;
                return Ok(id);
            }
            self.backend.destroy_texture(id);
            *slot = None;
        }
        let id = self.backend.create_texture(w, h, TextureFormat::Rgba8, TextureFilter::Nearest, Some(premul_rgba))?;
        *slot = Some((id, w, h));
        Ok(id)
    }

    pub fn destroy_texture(&mut self, id: TextureId) {
        self.backend.destroy_texture(id);
    }

    pub fn get_or_upload_rgba(
        &mut self,
        key: TextureKey,
        width: u32,
        height: u32,
        straight_rgba: &[u8],
    ) -> Result<CachedTexture, String> {
        self.textures.get_or_upload_rgba(self.backend.as_mut(), key, width, height, straight_rgba)
    }

    pub fn get_or_upload_r8(
        &mut self,
        key: TextureKey,
        width: u32,
        height: u32,
        r8: &[u8],
    ) -> Result<CachedTexture, String> {
        self.textures.get_or_upload_r8(self.backend.as_mut(), key, width, height, r8)
    }

    /// Update a cached RGBA texture in place if its dimensions match (zero
    /// texture reallocation; keeps `CachedPageScene` hot for `<canvas>` loops).
    pub fn update_rgba_in_place(
        &mut self,
        key: &TextureKey,
        width: u32,
        height: u32,
        straight_rgba: &[u8],
    ) -> Result<Option<CachedTexture>, String> {
        self.textures.update_rgba_in_place(self.backend.as_mut(), key, width, height, straight_rgba)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upload_yuv420(
        &mut self,
        node_id: u64,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
    ) -> Result<YuvTextures, String> {
        self.textures.upload_yuv420(self.backend.as_mut(), node_id, width, height, y, y_stride, u, v, uv_stride)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upload_nv12(
        &mut self,
        node_id: u64,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
    ) -> Result<YuvTextures, String> {
        self.textures.upload_nv12(self.backend.as_mut(), node_id, width, height, y, y_stride, uv, uv_stride)
    }

    pub fn get_yuv(&mut self, node_id: u64) -> Option<YuvTextures> {
        self.textures.get_yuv(node_id)
    }

    pub fn set_node_external_texture(&mut self, node_id: u64, ext: ExternalTexture) -> Result<(TextureId, bool), String> {
        self.textures.set_node_external(self.backend.as_mut(), node_id, ext)
    }

    pub fn get_node_external_texture(&self, node_id: u64) -> Option<(TextureId, bool)> {
        self.textures.get_node_external(node_id)
    }

    pub fn snapshot_target_external(&mut self, target: TargetId, width: u32, height: u32) -> Option<ExternalTexture> {
        self.backend.snapshot_target_external(target, width, height)
    }

    pub fn supports_dmabuf_import(&self) -> bool {
        self.backend.supports_dmabuf_import()
    }

    pub fn import_dmabuf_plane(&mut self, target: Option<TextureId>, plane: DmaBufPlane) -> Result<TextureId, String> {
        self.backend.import_dmabuf_plane(target, plane)
    }

    pub fn forget_node(&mut self, node_id: u64) {
        self.textures.forget_node(self.backend.as_mut(), node_id);
    }

    pub fn remove_yuv(&mut self, node_id: u64) {
        self.textures.remove_yuv(self.backend.as_mut(), node_id);
    }

    pub fn clear_textures(&mut self) {
        self.textures.clear(self.backend.as_mut());
        self.clear_target_pool();
    }

    /// Acquire an offscreen FBO target of size `width × height`, reusing an
    /// idle target of the same dimensions from the pool when available.
    pub fn create_target(&mut self, width: u32, height: u32) -> Result<TargetId, String> {
        let w = width.max(1);
        let h = height.max(1);
        if let Some(idx) = self.target_pool.iter().position(|t| t.width == w && t.height == h) {
            let entry = self.target_pool.swap_remove(idx);
            self.target_pool_bytes = self.target_pool_bytes.saturating_sub(entry.bytes);
            self.live_targets.insert(entry.id, (w, h));
            return Ok(entry.id);
        }
        let id = self.backend.create_target(w, h)?;
        self.live_targets.insert(id, (w, h));
        Ok(id)
    }

    /// Release an offscreen FBO target back to the pool for reuse on future
    /// frames (evicting oldest idle targets if the pool budget is exceeded).
    pub fn destroy_target(&mut self, id: TargetId) {
        let Some((w, h)) = self.live_targets.remove(&id) else {
            self.backend.destroy_target(id);
            return;
        };
        let bytes = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if bytes > MAX_POOLED_TARGET_BYTES / 2 {
            self.backend.destroy_target(id);
            return;
        }
        self.target_pool.push(PooledTarget { id, width: w, height: h, bytes, last_used: self.frame_index });
        self.target_pool_bytes += bytes;
        while self.target_pool.len() > MAX_POOLED_TARGETS || self.target_pool_bytes > MAX_POOLED_TARGET_BYTES {
            let Some((oldest_idx, _)) = self.target_pool.iter().enumerate().min_by_key(|(_, t)| t.last_used) else {
                break;
            };
            let evicted = self.target_pool.swap_remove(oldest_idx);
            self.target_pool_bytes = self.target_pool_bytes.saturating_sub(evicted.bytes);
            self.backend.destroy_target(evicted.id);
        }
    }

    /// Immediately destroy every idle target sitting in the FBO pool.
    pub fn clear_target_pool(&mut self) {
        for entry in self.target_pool.drain(..) {
            self.backend.destroy_target(entry.id);
        }
        self.target_pool_bytes = 0;
    }

    /// Number of idle targets currently cached in the FBO pool.
    pub fn pooled_target_count(&self) -> usize {
        self.target_pool.len()
    }

    fn trim_target_pool(&mut self) {
        let now = self.frame_index;
        let mut i = 0;
        while i < self.target_pool.len() {
            if now.saturating_sub(self.target_pool[i].last_used) > TARGET_POOL_TTL_FRAMES {
                let evicted = self.target_pool.swap_remove(i);
                self.target_pool_bytes = self.target_pool_bytes.saturating_sub(evicted.bytes);
                self.backend.destroy_target(evicted.id);
            } else {
                i += 1;
            }
        }
    }

    /// Flush any pending glyph atlas uploads to the GPU and execute `frame`.
    pub fn render(&mut self, frame: &Frame) -> Result<FrameStats, String> {
        self.frame_index = self.frame_index.wrapping_add(1);
        let mut uploads = 0u32;
        let mut upload_bytes = 0usize;
        if self.mask_atlas.take_needs_clear() {
            self.backend.clear_texture(self.mask_tex)?;
        }
        for up in self.mask_atlas.drain_uploads() {
            upload_bytes += up.data.len();
            uploads += 1;
            self.backend.update_texture(self.mask_tex, up.x, up.y, up.w, up.h, &up.data)?;
        }
        if self.color_atlas.take_needs_clear() {
            self.backend.clear_texture(self.color_tex)?;
        }
        for up in self.color_atlas.drain_uploads() {
            upload_bytes += up.data.len();
            uploads += 1;
            self.backend.update_texture(self.color_tex, up.x, up.y, up.w, up.h, &up.data)?;
        }
        let mut stats = self.backend.submit_frame(frame)?;
        stats.texture_uploads += uploads;
        stats.upload_bytes += upload_bytes;
        self.trim_target_pool();
        if self.debug {
            eprintln!(
                "[gpu] frame {}x{}: {} passes, {} draw calls, {} instances, {} atlas uploads ({} B), {:.2} ms",
                frame.width,
                frame.height,
                stats.passes,
                stats.draw_calls,
                stats.instances,
                stats.texture_uploads,
                stats.upload_bytes,
                stats.submit_us as f64 / 1000.0
            );
        }
        Ok(stats)
    }

    pub fn present(&mut self) -> Result<(), String> {
        self.backend.present()
    }

    pub fn readback_rgba(&mut self) -> Result<Vec<u8>, String> {
        self.backend.readback_rgba(self.size.0, self.size.1)
    }

    pub fn readback_target(&mut self, target: TargetId, width: u32, height: u32) -> Result<Vec<u8>, String> {
        self.backend.readback_target(target, width, height)
    }
}

impl Drop for GpuRenderer {
    fn drop(&mut self) {
        self.clear_target_pool();
        for (id, _) in self.live_targets.drain() {
            self.backend.destroy_target(id);
        }
        self.textures.clear(self.backend.as_mut());
        self.backend.destroy_texture(self.mask_tex);
        self.backend.destroy_texture(self.color_tex);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_runs_frame_on_null_backend() {
        let mut gpu = GpuRenderer::with_backend(Box::new(NullBackend::new()), 800, 600).unwrap();
        let key = GlyphKey { face_id: 1, glyph: 65, size_bits: 16.0f32.to_bits(), quarter: 0, color_key: 0 };
        let region = gpu.pack_mask_glyph(key, 8, 12, &[200u8; 8 * 12]).unwrap();
        let (aw, ah) = gpu.mask_atlas_size();
        let mut frame = Frame::new(800, 600);
        let mut pass = RenderPass::new(PassTarget::Surface, 800, 600, LoadOp::Clear(Color::WHITE));
        let sc = ScissorRect::new(0, 0, 800, 600);
        pass.push_rect(sc, rect_instance([10.0, 10.0, 100.0, 50.0], [8.0; 4], Color::from_rgb_u32(0x1a73e8, 255), RoundedClip::NONE, SpatialId(0)));
        pass.push_glyph(
            sc,
            gpu.mask_atlas_texture(),
            false,
            true,
            GlyphInstance {
                rect: [20.0, 20.0, 8.0, 12.0],
                uv: region.uv(aw, ah),
                color: Color::WHITE.premul(),
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                spatial_id: 0,
                is_color: 0,
            },
        );
        frame.passes.push(pass);
        let stats = gpu.render(&frame).unwrap();
        assert_eq!(stats.passes, 1);
        assert_eq!(stats.draw_calls, 2);
        assert_eq!(stats.instances, 2);
        assert_eq!(stats.texture_uploads, 1);
    }

    fn px(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * w + x) * 4) as usize;
        [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]]
    }

    #[test]
    fn headless_gl_renders_all_primitives() {
        let mut gpu = match GpuRenderer::new_headless(200, 200) {
            Ok(g) => g,
            Err(e) if e.contains("shader") || e.contains("program") => panic!("GPU shader error: {e}"),
            Err(e) => {
                eprintln!("skipping headless GL test: {e}");
                return;
            }
        };
        eprintln!("headless GL driver: {:?}", gpu.info());

        // 1. Rect, RoundRect, Border (4-color miter), Shadow, Gradient, Glyph, Image, YUV420.
        let mut frame = Frame::new(200, 200);
        let stops_range = frame.push_gradient_stops(&[
            GradientStop { pos: 0.0, color: Color::from_rgb_u32(0xff0000, 255).premul() },
            GradientStop { pos: 100.0, color: Color::from_rgb_u32(0x0000ff, 255).premul() },
        ]);

        // Upload a 4x4 green RGBA image and a 16x16 pure-green YUV420 video frame.
        let mut green_rgba = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            green_rgba.extend_from_slice(&[0, 255, 0, 255]);
        }
        let img_tex = gpu.get_or_upload_rgba(TextureKey::Node(1, 0), 4, 4, &green_rgba).unwrap();

        // BT.601 neutral mid-grey: Y=128, U=128, V=128 -> RGB ≈ (130, 130, 130)
        let y_plane = vec![128u8; 16 * 16];
        let uv_plane = vec![128u8; 8 * 8];
        let yuv = gpu.upload_yuv420(2, 16, 16, &y_plane, 16, &uv_plane, &uv_plane, 8).unwrap();

        // Pack an opaque 8x8 glyph mask.
        let gkey = GlyphKey { face_id: 7, glyph: 1, size_bits: 16.0f32.to_bits(), quarter: 0, color_key: 0 };
        let greg = gpu.pack_mask_glyph(gkey, 8, 8, &[255u8; 64]).unwrap();
        let (aw, ah) = gpu.mask_atlas_size();

        let sc = ScissorRect::new(0, 0, 200, 200);
        let mut pass = RenderPass::new(PassTarget::Surface, 200, 200, LoadOp::Clear(Color::WHITE));

        // Solid red rect at (10, 10, 30, 30)
        pass.push_rect(sc, rect_instance([10.0, 10.0, 30.0, 30.0], [0.0; 4], Color::from_rgb_u32(0xff0000, 255), RoundedClip::NONE, SpatialId(0)));
        // Rounded blue rect at (50, 10, 40, 40) with radius 20 (circle)
        pass.push_rect(sc, rect_instance([50.0, 10.0, 40.0, 40.0], [20.0; 4], Color::from_rgb_u32(0x0000ff, 255), RoundedClip::NONE, SpatialId(0)));
        // Shadow under (120, 20, 40, 40), offset (4, 4), sigma 4, black
        pass.push_shadow(sc, ShadowInstance {
            box_rect: [120.0, 20.0, 40.0, 40.0],
            radii: [0.0; 4],
            params: [4.0, 4.0, 4.0, 0.0],
            color: Color::from_rgb_u32(0x000000, 255).premul(),
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
            spatial_id: 0,
        });
        // 4-colour border at (10, 60, 40, 40) with 10px border widths
        pass.push_border(sc, BorderInstance {
            rect: [10.0, 60.0, 40.0, 40.0],
            radii: [0.0; 4],
            widths: [10.0, 10.0, 10.0, 10.0],
            colors: [
                Color::from_rgb_u32(0xff0000, 255).premul(),
                Color::from_rgb_u32(0x00ff00, 255).premul(),
                Color::from_rgb_u32(0x0000ff, 255).premul(),
                Color::from_rgb_u32(0xffff00, 255).premul(),
            ],
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
            spatial_id: 0,
        });
        // Linear gradient red->blue across x=[10..110], y=[120..140]
        pass.push_gradient(sc, GradientInstance {
            rect: [10.0, 120.0, 100.0, 20.0],
            radii: [0.0; 4],
            geom: [50.0, 10.0, 1.0, 0.0],
            meta: [100.0, 0.0, stops_range.0 as f32, stops_range.1 as f32],
            alpha: 1.0,
            kind: GradientKind::Linear as u32,
            spatial_id: 0,
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
        });
        // Glyph at (10, 150, 8, 8) tinted black
        pass.push_glyph(sc, gpu.mask_atlas_texture(), false, true, GlyphInstance {
            rect: [10.0, 150.0, 8.0, 8.0],
            uv: greg.uv(aw, ah),
            color: Color::BLACK.premul(),
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
            spatial_id: 0,
            is_color: 0,
        });
        // Green RGBA image at (30, 150, 20, 20)
        pass.push_image(sc, img_tex.id, None, false, ImageInstance {
            rect: [30.0, 150.0, 20.0, 20.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            radii: [0.0; 4],
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
            alpha: 1.0,
            spatial_id: 0,
            tint_color: [0.0; 4],
            tint_mode: 0,
        });
        // YUV420 neutral grey video at (60, 150, 20, 20)
        pass.ops.push(DrawOp::YuvVideo {
            scissor: sc,
            y: yuv.y,
            u: yuv.u,
            v: yuv.v,
            is_nv12: false,
            instance: YuvInstance {
                rect: [60.0, 150.0, 20.0, 20.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                color_space: 0,
            },
        });
        frame.passes.push(pass);

        gpu.render(&frame).unwrap();
        let pixels = gpu.readback_rgba().unwrap();

        // Background white at (1, 1)
        assert_eq!(px(&pixels, 200, 1, 1), [255, 255, 255, 255]);
        // Solid red rect centre (25, 25)
        assert_eq!(px(&pixels, 200, 25, 25), [255, 0, 0, 255]);
        // Rounded blue circle: centre (70, 30) is blue, corner (51, 11) is white!
        assert_eq!(px(&pixels, 200, 70, 30), [0, 0, 255, 255]);
        assert_eq!(px(&pixels, 200, 51, 11), [255, 255, 255, 255]);
        // Shadow: inside box (140, 40) stays white (outer-only); outside bottom-right (162, 62) is darkened!
        assert_eq!(px(&pixels, 200, 140, 40), [255, 255, 255, 255]);
        assert!(px(&pixels, 200, 162, 62)[0] < 220, "expected shadow at (162,62), got {:?}", px(&pixels, 200, 162, 62));
        // 4-colour border: top=red, right=green, bottom=blue, left=yellow, center=white
        assert_eq!(px(&pixels, 200, 30, 63), [255, 0, 0, 255]);
        assert_eq!(px(&pixels, 200, 46, 80), [0, 255, 0, 255]);
        assert_eq!(px(&pixels, 200, 30, 96), [0, 0, 255, 255]);
        assert_eq!(px(&pixels, 200, 13, 80), [255, 255, 0, 255]);
        assert_eq!(px(&pixels, 200, 30, 80), [255, 255, 255, 255]);
        // Gradient: left=red, mid≈purple, right=blue
        let gl = px(&pixels, 200, 11, 130);
        let gm = px(&pixels, 200, 60, 130);
        let gr = px(&pixels, 200, 108, 130);
        assert!(gl[0] > 240 && gl[2] < 15, "grad left {gl:?}");
        assert!((gm[0] as i32 - 128).abs() <= 5 && (gm[2] as i32 - 128).abs() <= 5, "grad mid {gm:?}");
        assert!(gr[2] > 240 && gr[0] < 15, "grad right {gr:?}");
        // Glyph at (14, 154) is black
        assert_eq!(px(&pixels, 200, 14, 154), [0, 0, 0, 255]);
        // Image at (40, 160) is green
        assert_eq!(px(&pixels, 200, 40, 160), [0, 255, 0, 255]);
        // YUV420 at (70, 160) is neutral grey (~130)
        let yuv_px = px(&pixels, 200, 70, 160);
        assert!((yuv_px[0] as i32 - 130).abs() <= 2 && (yuv_px[1] as i32 - 130).abs() <= 2 && (yuv_px[2] as i32 - 130).abs() <= 2, "yuv {yuv_px:?}");
    }

    #[test]
    fn headless_gl_offscreen_transform_and_backdrop_blur() {
        let Ok(mut gpu) = GpuRenderer::new_headless(120, 120) else {
            return;
        };
        let target = gpu.create_target(40, 40).unwrap();
        let sc_t = ScissorRect::new(0, 0, 40, 40);
        let sc_m = ScissorRect::new(0, 0, 120, 120);

        let mut frame = Frame::new(120, 120);
        // Pass 1: draw a red box in the top half of the offscreen target.
        let mut child = RenderPass::new(PassTarget::Offscreen(target), 40, 40, LoadOp::Clear(Color::TRANSPARENT));
        child.push_rect(sc_t, rect_instance([0.0, 0.0, 40.0, 20.0], [0.0; 4], Color::from_rgb_u32(0xff0000, 255), RoundedClip::NONE, SpatialId(0)));
        frame.passes.push(child);

        // Pass 2: clear white, draw half black/white on left for backdrop blur,
        // blur over boundary, and composite the offscreen target at (60, 40) with 50% opacity.
        let mut main = RenderPass::new(PassTarget::Surface, 120, 120, LoadOp::Clear(Color::WHITE));
        main.push_rect(sc_m, rect_instance([0.0, 0.0, 30.0, 120.0], [0.0; 4], Color::BLACK, RoundedClip::NONE, SpatialId(0)));
        main.ops.push(DrawOp::BackdropBlur { scissor: sc_m, rect: [15.0, 20.0, 30.0, 40.0], sigma: 4.0, color_matrix: None, radii: [0.0; 4] });
        main.ops.push(DrawOp::CompositeTarget {
            scissor: sc_m,
            source: target,
            source_size: (40, 40),
            source_origin: [60.0, 40.0],
            transform: Mat4::IDENTITY,
            filter: LayerFilter {
                color_matrix: Some(([1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0], 0.5)),
                opacity: 1.0,
                blur_sigma: 0.0,
                drop_shadow: None,
                blend_mode: BlendMode::Normal,
                mask_texture: None,
            },
            clip: RoundedClip::NONE,
        });
        frame.passes.push(main);

        gpu.render(&frame).unwrap();
        let pixels = gpu.readback_rgba().unwrap();
        gpu.destroy_target(target);

        // Backdrop blur boundary at (30, 40) should be grey (neither 0 nor 255).
        let bp = px(&pixels, 120, 30, 40);
        assert!(bp[0] > 40 && bp[0] < 215, "expected blurred boundary, got {bp:?}");
        // Top half of composited target (80, 50): 50% red over white -> ~(255, 128, 128).
        let ct = px(&pixels, 120, 80, 50);
        assert!(ct[0] >= 250 && (ct[1] as i32 - 128).abs() <= 4 && (ct[2] as i32 - 128).abs() <= 4, "composited top {ct:?}");
        // Bottom half of composited target (80, 70): transparent -> stays white (verifying V flip is right!).
        assert_eq!(px(&pixels, 120, 80, 70), [255, 255, 255, 255]);
    }

    #[test]
    fn headless_gl_backdrop_blur_orientation_and_large_layer_blur() {
        let Ok(mut gpu) = GpuRenderer::new_headless(120, 120) else {
            return;
        };
        let sc = ScissorRect::new(0, 0, 120, 120);
        let mut frame = Frame::new(120, 120);
        let mut pass = RenderPass::new(PassTarget::Surface, 120, 120, LoadOp::Clear(Color::WHITE));
        // Top half pure red, bottom half pure blue -> asymmetric vertically.
        pass.push_rect(sc, rect_instance([0.0, 0.0, 120.0, 60.0], [0.0; 4], Color::from_rgb_u32(0xff0000, 255), RoundedClip::NONE, SpatialId(0)));
        pass.push_rect(sc, rect_instance([0.0, 60.0, 120.0, 60.0], [0.0; 4], Color::from_rgb_u32(0x0000ff, 255), RoundedClip::NONE, SpatialId(0)));
        // Backdrop blur across the entire middle band (y = 20..100) with large sigma = 12 (exercises 4x downsample path!).
        pass.ops.push(DrawOp::BackdropBlur { scissor: sc, rect: [20.0, 20.0, 80.0, 80.0], sigma: 12.0, color_matrix: None, radii: [0.0; 4] });
        frame.passes.push(pass);
        gpu.render(&frame).unwrap();
        let pixels = gpu.readback_rgba().unwrap();

        // Top of blurred region (60, 25) must remain predominantly RED (not flipped to blue!).
        let top_p = px(&pixels, 120, 60, 25);
        assert!(top_p[0] > 200 && top_p[2] < 60, "backdrop blur top flipped or wrong: {top_p:?}");
        // Bottom of blurred region (60, 95) must remain predominantly BLUE!
        let bot_p = px(&pixels, 120, 60, 95);
        assert!(bot_p[2] > 200 && bot_p[0] < 60, "backdrop blur bottom flipped or wrong: {bot_p:?}");
        // Exact boundary (60, 60) must be blended purple!
        let mid_p = px(&pixels, 120, 60, 60);
        assert!(mid_p[0] > 70 && mid_p[2] > 70, "backdrop blur boundary not blurred: {mid_p:?}");
    }

    #[test]
    fn headless_gl_rounded_clip_and_conic_gradient() {
        let Ok(mut gpu) = GpuRenderer::new_headless(120, 120) else {
            return;
        };
        let sc = ScissorRect::new(0, 0, 120, 120);
        let mut frame = Frame::new(120, 120);
        let conic_stops = frame.push_gradient_stops(&[
            GradientStop { pos: 0.0, color: Color::from_rgb_u32(0xff0000, 255).premul() },
            GradientStop { pos: 0.5, color: Color::from_rgb_u32(0x00ff00, 255).premul() },
            GradientStop { pos: 1.0, color: Color::from_rgb_u32(0x0000ff, 255).premul() },
        ]);
        let mut pass = RenderPass::new(PassTarget::Surface, 120, 120, LoadOp::Clear(Color::WHITE));
        // Full red rect clipped to a circle (20..100, 20..100, r=40) via analytical RoundedClip!
        let rclip = RoundedClip { rect: [20.0, 20.0, 80.0, 80.0], radii: [40.0; 4] };
        pass.push_rect(sc, rect_instance([0.0, 0.0, 120.0, 120.0], [0.0; 4], Color::from_rgb_u32(0xff0000, 255), rclip, SpatialId(0)));
        // Conic gradient inside (0..40, 0..40)
        pass.push_gradient(sc, GradientInstance {
            rect: [0.0, 0.0, 40.0, 40.0],
            radii: [0.0; 4],
            geom: [20.0, 20.0, 0.0, 0.0],
            meta: [1.0, 0.0, conic_stops.0 as f32, conic_stops.1 as f32],
            alpha: 1.0,
            kind: GradientKind::Conic as u32,
            spatial_id: 0,
            clip_rect: RoundedClip::NONE.rect,
            clip_radii: RoundedClip::NONE.radii,
        });
        frame.passes.push(pass);
        gpu.render(&frame).unwrap();
        let pixels = gpu.readback_rgba().unwrap();

        // Inside circular clip (60, 60) -> red; outside circle corner (22, 98) -> white!
        assert_eq!(px(&pixels, 120, 60, 60), [255, 0, 0, 255]);
        assert_eq!(px(&pixels, 120, 22, 98), [255, 255, 255, 255]);
        // Conic gradient: top (20, 5) near 0 -> red; bottom (20, 35) near 0.5 -> green!
        let c_top = px(&pixels, 120, 21, 5);
        let c_bot = px(&pixels, 120, 20, 35);
        assert!(c_top[0] > 200 && c_top[1] < 60, "conic top {c_top:?}");
        assert!(c_bot[1] > 200 && c_bot[0] < 60, "conic bottom {c_bot:?}");
    }

    #[test]
    fn target_pool_reuses_and_expires_fbos() {
        let mut gpu = GpuRenderer::with_backend(Box::new(NullBackend::new()), 400, 300).unwrap();
        let t1 = gpu.create_target(128, 64).unwrap();
        let t2 = gpu.create_target(256, 128).unwrap();
        assert_eq!(gpu.pooled_target_count(), 0);
        gpu.destroy_target(t1);
        gpu.destroy_target(t2);
        assert_eq!(gpu.pooled_target_count(), 2);

        // Requesting the same size returns the exact pooled TargetId without allocating a new one.
        let t1_reused = gpu.create_target(128, 64).unwrap();
        assert_eq!(t1_reused, t1);
        assert_eq!(gpu.pooled_target_count(), 1);
        gpu.destroy_target(t1_reused);
        assert_eq!(gpu.pooled_target_count(), 2);

        // After > TARGET_POOL_TTL_FRAMES empty frames, stale pooled targets are reclaimed.
        let empty = Frame::new(400, 300);
        for _ in 0..=(TARGET_POOL_TTL_FRAMES + 1) {
            gpu.render(&empty).unwrap();
        }
        assert_eq!(gpu.pooled_target_count(), 0);
    }

    #[test]
    fn headless_gl_nv12_video_matches_bt601() {
        let Ok(mut gpu) = GpuRenderer::new_headless(64, 64) else {
            return;
        };
        // 16x16 NV12 frame: top half red-ish (Y=81, U=90, V=240 -> ~(255,0,0)),
        // bottom half blue-ish (Y=41, U=240, V=110 -> ~(0,0,255)).
        let (w, h) = (16u32, 16u32);
        let mut y = vec![0u8; (w * h) as usize];
        let mut uv = vec![0u8; (w * (h / 2)) as usize];
        for row in 0..h as usize {
            let val = if row < 8 { 81 } else { 41 };
            y[row * 16..(row + 1) * 16].fill(val);
        }
        for row in 0..(h / 2) as usize {
            let (u_val, v_val) = if row < 4 { (90u8, 240u8) } else { (240u8, 110u8) };
            for col in 0..(w / 2) as usize {
                let o = row * 16 + col * 2;
                uv[o] = u_val;
                uv[o + 1] = v_val;
            }
        }
        let first = gpu.upload_nv12(99, w, h, &y, 16, &uv, 16).unwrap();
        assert!(first.is_nv12);
        // Same-size re-upload reuses textures in place.
        let second = gpu.upload_nv12(99, w, h, &y, 16, &uv, 16).unwrap();
        assert_eq!((first.y, first.u), (second.y, second.u));

        let mut frame = Frame::new(64, 64);
        let mut pass = RenderPass::new(PassTarget::Surface, 64, 64, LoadOp::Clear(Color::TRANSPARENT));
        pass.ops.push(DrawOp::YuvVideo {
            scissor: ScissorRect::new(0, 0, 64, 64),
            y: second.y,
            u: second.u,
            v: second.v,
            is_nv12: true,
            instance: YuvInstance {
                rect: [0.0, 0.0, 64.0, 64.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                color_space: 0,
            },
        });
        frame.passes.push(pass);
        gpu.render(&frame).unwrap();
        let pixels = gpu.readback_rgba().unwrap();
        let top = px(&pixels, 64, 32, 12);
        let bot = px(&pixels, 64, 32, 52);
        assert!(top[0] > 230 && top[1] < 20 && top[2] < 20, "nv12 top red {top:?}");
        assert!(bot[2] > 230 && bot[0] < 20 && bot[1] < 20, "nv12 bot blue {bot:?}");
    }

    #[test]
    fn headless_gl_zero_copy_shared_webgl_and_canvas_textures() {
        let Ok(mut compositor) = GpuRenderer::new_headless(128, 64) else {
            return;
        };
        compositor.register_as_share_anchor();

        // 1. Producer A: WebGL context on a shared headless EGL context drawing
        //    green top-half / red bottom-half (in GL bottom-up Y -> bottom is green, top is red).
        let mut wgl = WebGlContext::new(64, 64, WebGlContextAttrs::default()).unwrap();
        assert!(wgl.is_shared(), "WebGlContext should attach to the registered EGL share anchor");
        wgl.clear_color(0.0, 1.0, 0.0, 1.0);
        wgl.clear(0x4000);
        wgl.enable(0x0C11); // SCISSOR_TEST
        wgl.scissor(0, 32, 64, 32); // GL top half (y=32..64)
        wgl.clear_color(1.0, 0.0, 0.0, 1.0);
        wgl.clear(0x4000);
        wgl.disable(0x0C11);
        let ext_wgl = wgl.export_external_texture().expect("zero-copy WebGL export");

        // 2. Producer B: Shared headless GpuRenderer (GPU 2D canvas engine) drawing
        //    blue rect into an offscreen TargetId and exporting zero-copy.
        let mut c2d_gpu = GpuRenderer::new_shared_headless(1, 1).unwrap();
        assert!(c2d_gpu.is_shared());
        let tid = c2d_gpu.create_target(64, 64).unwrap();
        let mut cf = Frame::new(64, 64);
        let mut cp = RenderPass::new(PassTarget::Offscreen(tid), 64, 64, LoadOp::Clear(Color::rgba(0.0, 0.0, 1.0, 1.0)));
        cp.push_rect(
            ScissorRect::new(0, 0, 64, 64),
            rect_instance([0.0, 0.0, 64.0, 32.0], [0.0; 4], Color::rgba(1.0, 1.0, 0.0, 1.0), RoundedClip::NONE, SpatialId(0)),
        );
        cf.passes.push(cp);
        c2d_gpu.render(&cf).unwrap();
        let ext_c2d = c2d_gpu.snapshot_target_external(tid, 64, 64).expect("zero-copy Canvas2D export");

        // 3. Composite BOTH external textures directly in VRAM (0 CPU bytes copied!).
        let (tex_wgl, _) = compositor.set_node_external_texture(1, ext_wgl).unwrap();
        let (tex_c2d, _) = compositor.set_node_external_texture(2, ext_c2d).unwrap();
        let mut frame = Frame::new(128, 64);
        let mut pass = RenderPass::new(PassTarget::Surface, 128, 64, LoadOp::Clear(Color::TRANSPARENT));
        let sc = ScissorRect::new(0, 0, 128, 64);
        pass.push_image(
            sc,
            tex_wgl,
            None,
            true,
            ImageInstance {
                rect: [0.0, 0.0, 64.0, 64.0],
                uv: [0.0, 1.0, 1.0, 0.0], // flip_y
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                tint_color: [0.0; 4],
                tint_mode: 0,
            },
        );
        pass.push_image(
            sc,
            tex_c2d,
            None,
            true,
            ImageInstance {
                rect: [64.0, 0.0, 64.0, 64.0],
                uv: [0.0, 1.0, 1.0, 0.0], // flip_y
                radii: [0.0; 4],
                clip_rect: RoundedClip::NONE.rect,
                clip_radii: RoundedClip::NONE.radii,
                alpha: 1.0,
                spatial_id: 0,
                tint_color: [0.0; 4],
                tint_mode: 0,
            },
        );
        frame.passes.push(pass);
        compositor.render(&frame).unwrap();
        let pixels = compositor.readback_rgba().unwrap();

        // Left half (WebGL): top red, bottom green!
        assert_eq!(px(&pixels, 128, 32, 16), [255, 0, 0, 255]);
        assert_eq!(px(&pixels, 128, 32, 48), [0, 255, 0, 255]);
        // Right half (Canvas2D): top yellow, bottom blue!
        assert_eq!(px(&pixels, 128, 96, 16), [255, 255, 0, 255]);
        assert_eq!(px(&pixels, 128, 96, 48), [0, 0, 255, 255]);

        // Second frame repoints TextureId in-place (same_layout == true -> keeps CachedPageScene warm!).
        wgl.clear_color(0.0, 0.5, 1.0, 1.0);
        wgl.clear(0x4000);
        let ext_wgl2 = wgl.export_external_texture().unwrap();
        let (tex_wgl2, same) = compositor.set_node_external_texture(1, ext_wgl2).unwrap();
        assert_eq!(tex_wgl, tex_wgl2);
        assert!(same);
        compositor.render(&frame).unwrap();
        let pixels2 = compositor.readback_rgba().unwrap();
        let p = px(&pixels2, 128, 32, 16);
        assert!(p[0] == 0 && (p[1] as i32 - 128).abs() <= 2 && p[2] == 255, "in-place updated WebGL {p:?}");
    }

    #[test]
    fn headless_gl_mix_blend_modes_and_elliptical_clip() {
        let Ok(mut r) = GpuRenderer::new_headless(160, 80) else {
            return;
        };
        let t_mul = r.create_target(40, 40).unwrap();
        let t_scr = r.create_target(40, 40).unwrap();
        let t_dif = r.create_target(40, 40).unwrap();
        let sc_t = ScissorRect::new(0, 0, 40, 40);
        let sc = ScissorRect::new(0, 0, 160, 80);

        let mut frame = Frame::new(160, 80);
        // Three offscreen layers filled with cyan (0, 255, 255) / mid-grey (128, 255, 0) / yellow (255, 255, 0).
        for (tid, col) in [
            (t_mul, Color::rgba(0.5, 1.0, 0.0, 1.0)),
            (t_scr, Color::rgba(0.5, 0.5, 0.0, 1.0)),
            (t_dif, Color::rgba(1.0, 0.5, 0.0, 1.0)),
        ] {
            let mut p = RenderPass::new(PassTarget::Offscreen(tid), 40, 40, LoadOp::Clear(Color::TRANSPARENT));
            p.push_rect(sc_t, rect_instance([0.0, 0.0, 40.0, 40.0], [0.0; 4], col, RoundedClip::NONE, SpatialId(0)));
            frame.passes.push(p);
        }

        // Main pass: backdrop = (200, 100, 50) everywhere; composite 3 blended squares + 1 elliptical clipped rect.
        let mut main = RenderPass::new(PassTarget::Surface, 160, 80, LoadOp::Clear(Color::from_rgba8(200, 100, 50, 255)));
        main.ops.push(DrawOp::CompositeTarget {
            scissor: sc,
            source: t_mul,
            source_size: (40, 40),
            source_origin: [0.0, 0.0],
            transform: Mat4::IDENTITY,
            filter: LayerFilter { blend_mode: BlendMode::Multiply, ..Default::default() },
            clip: RoundedClip::NONE,
        });
        main.ops.push(DrawOp::CompositeTarget {
            scissor: sc,
            source: t_scr,
            source_size: (40, 40),
            source_origin: [40.0, 0.0],
            transform: Mat4::IDENTITY,
            filter: LayerFilter { blend_mode: BlendMode::Screen, ..Default::default() },
            clip: RoundedClip::NONE,
        });
        main.ops.push(DrawOp::CompositeTarget {
            scissor: sc,
            source: t_dif,
            source_size: (40, 40),
            source_origin: [80.0, 0.0],
            transform: Mat4::IDENTITY,
            filter: LayerFilter { blend_mode: BlendMode::Difference, ..Default::default() },
            clip: RoundedClip::NONE,
        });
        // Elliptical clip at [120, 10, 40, 60] (rx=20, ry=30) with bright white rect.
        let eclip = RoundedClip::ellipse([120.0, 10.0, 40.0, 60.0]);
        main.push_rect(sc, rect_instance([120.0, 10.0, 40.0, 60.0], [0.0; 4], Color::WHITE, eclip, SpatialId(0)));
        frame.passes.push(main);

        r.render(&frame).unwrap();
        let pixels = r.readback_rgba().unwrap();
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 160 + x) * 4;
            [pixels[o], pixels[o + 1], pixels[o + 2], pixels[o + 3]]
        };

        // Multiply: (200/255 * 0.5 = 100, 100/255 * 1.0 = 100, 50/255 * 0.0 = 0)
        let m = px(20, 20);
        assert!((m[0] as i32 - 100).abs() <= 2 && (m[1] as i32 - 100).abs() <= 2 && m[2] <= 2, "multiply={m:?}");
        // Screen: 1 - (1 - cb)*(1 - cs) -> r = 200 + 127.5 - 100 = 228, g = 100 + 127.5 - 50 = 178, b = 50
        let s = px(60, 20);
        assert!((s[0] as i32 - 228).abs() <= 3 && (s[1] as i32 - 178).abs() <= 3 && (s[2] as i32 - 50).abs() <= 2, "screen={s:?}");
        // Difference: |cb - cs| -> r = |200 - 255| = 55, g = |100 - 128| = 28, b = |50 - 0| = 50
        let d = px(100, 20);
        assert!((d[0] as i32 - 55).abs() <= 3 && (d[1] as i32 - 28).abs() <= 3 && (d[2] as i32 - 50).abs() <= 2, "difference={d:?}");
        // Elliptical clip: center (140, 40) is white; corner (122, 12) is outside ellipse -> backdrop (200, 100, 50).
        assert_eq!(px(140, 40), [255, 255, 255, 255], "ellipse center should be white");
        let corner = px(122, 12);
        assert_eq!(corner, [200, 100, 50, 255], "ellipse corner should be clipped to backdrop");

        // Verify DMA-BUF EGLImage probe & graceful invalid-fd error handling on Linux EGL.
        let dmabuf_ok = r.supports_dmabuf_import();
        eprintln!("EGL DMA-BUF zero-copy import supported: {dmabuf_ok}");
        let bad = DmaBufPlane { fd: -1, width: 64, height: 64, offset: 0, stride: 64, drm_fourcc: 0x2020_3852, modifier: None };
        assert!(r.import_dmabuf_plane(None, bad).is_err());
    }
}
