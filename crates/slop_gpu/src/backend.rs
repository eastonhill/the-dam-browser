//! Abstract GPU backend trait designed in Vulkan/Metal style: explicit render
//! passes, explicit texture and render-target lifecycles, and zero global API
//! state leaking upward.

use crate::scene::Frame;
use std::any::Any;
use std::sync::Arc;

/// Opaque reference to an externally-produced GPU texture (e.g. from a
/// shared-context WebGL or GPU 2D `<canvas>` FBO) that [`GpuBackend`] can
/// sample directly in VRAM with zero CPU copy.
#[derive(Clone)]
pub struct ExternalTexture {
    pub handle: u64,
    pub width: u32,
    pub height: u32,
    /// True if row 0 is at the bottom (GL FBO orientation), so sampling flips V.
    pub flip_y: bool,
    pub generation: u64,
    _keepalive: Arc<dyn Any + Send + Sync>,
}

impl ExternalTexture {
    pub fn new(handle: u64, width: u32, height: u32, flip_y: bool, generation: u64, keepalive: Arc<dyn Any + Send + Sync>) -> Self {
        Self { handle, width, height, flip_y, generation, _keepalive: keepalive }
    }
}

impl core::fmt::Debug for ExternalTexture {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExternalTexture")
            .field("handle", &self.handle)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("flip_y", &self.flip_y)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Opaque handle to a GPU texture owned by a [`GpuBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureId(pub u32);

/// Opaque handle to an offscreen render target (FBO / attachment image).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetId(pub u32);

/// GPU texture pixel format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureFormat {
    /// Single-channel 8-bit unsigned normalised (glyph coverage, Y/U/V planes).
    R8,
    /// Two-channel 8-bit unsigned normalised (interleaved NV12 UV chroma plane).
    Rg8,
    /// Four-channel 8-bit unsigned normalised premultiplied RGBA.
    Rgba8,
    /// Four-channel 32-bit float (gradient stop tables, future HDR).
    Rgba32f,
}

impl TextureFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            TextureFormat::R8 => 1,
            TextureFormat::Rg8 => 2,
            TextureFormat::Rgba8 => 4,
            TextureFormat::Rgba32f => 16,
        }
    }
}

/// Texture sampling filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureFilter {
    Nearest,
    Linear,
}

/// Native window handle passed from the windowing layer (`winit`) without
/// pulling `raw-window-handle` into `slop_gpu`.
#[derive(Clone, Copy, Debug)]
pub enum NativeWindow {
    /// Headless offscreen context (tests, `--gpu` screenshots).
    Headless,
    /// X11 window (`Display*`, XID).
    X11 { display: *mut core::ffi::c_void, window: u64 },
    /// Wayland surface (`wl_display*`, `wl_surface*`).
    Wayland { display: *mut core::ffi::c_void, surface: *mut core::ffi::c_void },
    /// Win32 window (`HWND`).
    Win32 { hwnd: *mut core::ffi::c_void },
}

/// Information reported by an initialised GPU backend (logged with `SLOP_DEBUG_GPU=1`).
#[derive(Clone, Debug, Default)]
pub struct GpuInfo {
    pub backend: String,
    pub vendor: String,
    pub renderer: String,
    pub version: String,
    pub max_texture_size: u32,
}

/// Timing and draw-call counters for one submitted frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameStats {
    pub passes: u32,
    pub draw_calls: u32,
    pub instances: u32,
    pub texture_uploads: u32,
    pub upload_bytes: usize,
    pub submit_us: u64,
}

/// Linux DMA-BUF single-plane descriptor for zero-copy `EGLImage` texture
/// import (`EGL_EXT_image_dma_buf_import` + `GL_OES_EGL_image`), e.g. VA-API /
/// V4L2 / DRM_PRIME hardware video planes.
#[derive(Clone, Copy, Debug)]
pub struct DmaBufPlane {
    pub fd: i32,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    /// DRM fourcc (e.g. `0x2020_3852` = `R8  `, `0x3838_5247` = `GR88`, `0x3432_4241` = `AB24`).
    pub drm_fourcc: u32,
    /// Optional DRM format modifier (`None` = implicit/linear).
    pub modifier: Option<u64>,
}

/// Explicit, stateless-from-above GPU backend interface.
///
/// Implementations (OpenGL 3.3 / GLES 3.0 today; Vulkan 1.3 or Metal in the
/// future) execute an entire [`Frame`] in [`GpuBackend::submit_frame`], then
/// either [`GpuBackend::present`] to the window swapchain or
/// [`GpuBackend::readback_rgba`] for offscreen screenshots and tests.
pub trait GpuBackend {
    fn info(&self) -> &GpuInfo;

    /// Resize the primary output surface (window swapchain or headless FBO).
    fn resize(&mut self, width: u32, height: u32) -> Result<(), String>;

    /// Allocate a 2D texture (optionally initialised with `data`, tightly packed).
    fn create_texture(
        &mut self,
        width: u32,
        height: u32,
        format: TextureFormat,
        filter: TextureFilter,
        data: Option<&[u8]>,
    ) -> Result<TextureId, String>;

    /// Upload a sub-rectangle of tightly-packed texels to an existing texture.
    fn update_texture(
        &mut self,
        id: TextureId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<(), String>;

    /// Clear an entire texture to zeroes (e.g. when resetting a glyph atlas).
    fn clear_texture(&mut self, id: TextureId) -> Result<(), String>;

    /// Destroy a texture and free its GPU memory.
    fn destroy_texture(&mut self, id: TextureId);

    /// Allocate an offscreen premultiplied-RGBA8 render target (usable as a
    /// colour attachment and as a sampled texture via [`target_texture`]).
    fn create_target(&mut self, width: u32, height: u32) -> Result<TargetId, String>;

    /// The sampled [`TextureId`] backing an offscreen render target.
    fn target_texture(&self, id: TargetId) -> Option<TextureId>;

    /// Destroy an offscreen render target.
    fn destroy_target(&mut self, id: TargetId);

    /// Execute all render passes in `frame`.
    fn submit_frame(&mut self, frame: &Frame) -> Result<FrameStats, String>;

    /// Present the primary output surface to the window (no-op for headless).
    fn present(&mut self) -> Result<(), String>;

    /// Read back the primary output surface as top-down straight-alpha RGBA8
    /// (`width * height * 4` bytes), for offscreen screenshots and PSNR tests.
    fn readback_rgba(&mut self, width: u32, height: u32) -> Result<Vec<u8>, String>;

    /// Read back a specific offscreen [`TargetId`] as top-down straight-alpha
    /// RGBA8 (`width * height * 4` bytes), e.g. for GPU-accelerated 2D `<canvas>`.
    fn readback_target(&mut self, target: TargetId, width: u32, height: u32) -> Result<Vec<u8>, String>;

    /// Register this backend's context as the process-wide share anchor so
    /// producer contexts (WebGL, GPU Canvas2D) can share VRAM textures with it.
    fn register_as_share_anchor(&self) {}

    /// True if this backend shares a GPU texture namespace with the primary
    /// compositor context (enabling zero-copy [`Self::snapshot_target_external`]).
    fn is_shared(&self) -> bool {
        false
    }

    /// Import an externally-owned GPU texture handle into this backend so draw
    /// ops can sample it directly with zero CPU readback.
    fn import_external_texture(&mut self, _ext: &ExternalTexture) -> Result<TextureId, String> {
        Err("external textures not supported on this backend".into())
    }

    /// Repoint an imported external [`TextureId`] to a new native handle in
    /// place (e.g. after a double-buffer swap), keeping cached scenes warm.
    fn update_external_texture(&mut self, _id: TextureId, _ext: &ExternalTexture) -> Result<(), String> {
        Err("external textures not supported on this backend".into())
    }

    /// Publish an immutable VRAM-only snapshot of an offscreen [`TargetId`] as
    /// a zero-copy [`ExternalTexture`] when running on a shared GPU context.
    fn snapshot_target_external(&mut self, _target: TargetId, _width: u32, _height: u32) -> Option<ExternalTexture> {
        None
    }

    /// True if this backend supports zero-copy Linux DMA-BUF `EGLImage` plane import.
    fn supports_dmabuf_import(&self) -> bool {
        false
    }

    /// Bind a Linux DMA-BUF plane onto an existing or newly allocated 2D
    /// texture via `EGLImage` (zero CPU copies).
    fn import_dmabuf_plane(&mut self, _target: Option<TextureId>, _plane: DmaBufPlane) -> Result<TextureId, String> {
        Err("DMA-BUF EGLImage import not supported on this backend".into())
    }
}

/// No-op GPU backend for pure-Rust unit tests (tracks allocations and counts
/// submitted frames without touching any driver).
#[derive(Default)]
pub struct NullBackend {
    info: GpuInfo,
    next_tex: u32,
    next_target: u32,
    pub textures: std::collections::HashMap<TextureId, (u32, u32, TextureFormat)>,
    pub targets: std::collections::HashMap<TargetId, (u32, u32, TextureId)>,
    pub submitted_frames: u64,
    pub last_stats: FrameStats,
    pub size: (u32, u32),
}

impl NullBackend {
    pub fn new() -> Self {
        NullBackend {
            info: GpuInfo {
                backend: "null".into(),
                vendor: "SlopBrowse".into(),
                renderer: "NullBackend".into(),
                version: "0.0".into(),
                max_texture_size: 4096,
            },
            next_tex: 1,
            next_target: 1,
            ..Default::default()
        }
    }
}

impl GpuBackend for NullBackend {
    fn info(&self) -> &GpuInfo {
        &self.info
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.size = (width, height);
        Ok(())
    }

    fn create_texture(
        &mut self,
        width: u32,
        height: u32,
        format: TextureFormat,
        _filter: TextureFilter,
        _data: Option<&[u8]>,
    ) -> Result<TextureId, String> {
        let id = TextureId(self.next_tex);
        self.next_tex += 1;
        self.textures.insert(id, (width, height, format));
        Ok(id)
    }

    fn update_texture(&mut self, id: TextureId, _x: u32, _y: u32, _w: u32, _h: u32, _data: &[u8]) -> Result<(), String> {
        if !self.textures.contains_key(&id) {
            return Err(format!("unknown texture {id:?}"));
        }
        Ok(())
    }

    fn clear_texture(&mut self, id: TextureId) -> Result<(), String> {
        if !self.textures.contains_key(&id) {
            return Err(format!("unknown texture {id:?}"));
        }
        Ok(())
    }

    fn destroy_texture(&mut self, id: TextureId) {
        self.textures.remove(&id);
    }

    fn create_target(&mut self, width: u32, height: u32) -> Result<TargetId, String> {
        let tex = self.create_texture(width, height, TextureFormat::Rgba8, TextureFilter::Linear, None)?;
        let id = TargetId(self.next_target);
        self.next_target += 1;
        self.targets.insert(id, (width, height, tex));
        Ok(id)
    }

    fn target_texture(&self, id: TargetId) -> Option<TextureId> {
        self.targets.get(&id).map(|&(_, _, t)| t)
    }

    fn destroy_target(&mut self, id: TargetId) {
        if let Some((_, _, tex)) = self.targets.remove(&id) {
            self.textures.remove(&tex);
        }
    }

    fn submit_frame(&mut self, frame: &Frame) -> Result<FrameStats, String> {
        self.submitted_frames += 1;
        let mut draw_calls = 0u32;
        let mut instances = 0u32;
        for pass in &frame.passes {
            for op in &pass.ops {
                draw_calls += 1;
                instances += op.instance_count();
            }
        }
        let stats = FrameStats {
            passes: frame.passes.len() as u32,
            draw_calls,
            instances,
            ..Default::default()
        };
        self.last_stats = stats;
        Ok(stats)
    }

    fn present(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn readback_rgba(&mut self, width: u32, height: u32) -> Result<Vec<u8>, String> {
        Ok(vec![0u8; width as usize * height as usize * 4])
    }

    fn readback_target(&mut self, target: TargetId, width: u32, height: u32) -> Result<Vec<u8>, String> {
        if !self.targets.contains_key(&target) {
            return Err(format!("unknown target {target:?}"));
        }
        Ok(vec![0u8; width as usize * height as usize * 4])
    }

    fn import_external_texture(&mut self, ext: &ExternalTexture) -> Result<TextureId, String> {
        let id = TextureId(self.next_tex);
        self.next_tex += 1;
        self.textures.insert(id, (ext.width, ext.height, TextureFormat::Rgba8));
        Ok(id)
    }

    fn update_external_texture(&mut self, id: TextureId, ext: &ExternalTexture) -> Result<(), String> {
        let slot = self.textures.get_mut(&id).ok_or_else(|| format!("unknown texture {id:?}"))?;
        *slot = (ext.width, ext.height, TextureFormat::Rgba8);
        Ok(())
    }
}
