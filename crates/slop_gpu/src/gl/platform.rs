//! Dynamic platform GL context creation:
//! - Linux: EGL (`libEGL.so.1`, plus `libwayland-egl.so.1` on Wayland),
//!   supporting X11 windows, Wayland surfaces and headless offscreen contexts.
//! - Windows: WGL (`opengl32.dll` + `gdi32.dll` / `user32.dll`), creating an
//!   OpenGL 3.3 Core context.
//! - Other platforms: returns `Err` so the caller falls back cleanly to CPU.

use crate::backend::NativeWindow;
use core::ffi::c_void;
use std::sync::{Mutex, OnceLock};

static RETIRED_GL_TEXTURES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();

fn retired_gl_textures() -> &'static Mutex<Vec<u32>> {
    RETIRED_GL_TEXTURES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Guard owning a GL texture name allocated on a shared EGL/WGL context.
/// Dropping the last `Arc<SharedGlTexGuard>` schedules the texture name for
/// safe deletion on the shared context (never calling `glDeleteTextures` from
/// an unrelated thread or without a current GL context).
pub struct SharedGlTexGuard {
    gl_id: u32,
}

impl SharedGlTexGuard {
    pub fn new(gl_id: u32) -> Self {
        Self { gl_id }
    }

    pub fn gl_id(&self) -> u32 {
        self.gl_id
    }
}

impl Drop for SharedGlTexGuard {
    fn drop(&mut self) {
        if self.gl_id != 0
            && let Ok(mut q) = retired_gl_textures().lock()
        {
            q.push(self.gl_id);
        }
    }
}

/// Drain any retired shared GL texture names so an active context in the share
/// group can call `glDeleteTextures` on them.
pub fn drain_retired_gl_textures() -> Vec<u32> {
    match retired_gl_textures().lock() {
        Ok(mut q) if !q.is_empty() => core::mem::take(&mut *q),
        _ => Vec::new(),
    }
}

/// Whether the created GL context uses OpenGL ES 3.0 (`#version 300 es`) or
/// Desktop OpenGL 3.3 Core (`#version 330 core`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlFlavor {
    Desktop33,
    Es30,
}

pub struct GlContext {
    pub flavor: GlFlavor,
    inner: PlatformContext,
}

impl GlContext {
    pub fn create(window: NativeWindow, width: u32, height: u32) -> Result<Self, String> {
        let (flavor, inner) = PlatformContext::create(window, width, height)?;
        Ok(GlContext { flavor, inner })
    }

    /// Create a headless GL context that shares its texture namespace with the
    /// active primary share anchor (if registered), enabling zero-copy GPU
    /// compositing across threads. Falls back to a standalone headless context
    /// when no share anchor is active. Returns `(ctx, is_shared)`.
    pub fn create_shared_headless(width: u32, height: u32) -> Result<(Self, bool), String> {
        let (flavor, inner, shared) = PlatformContext::create_shared_headless(width, height)?;
        Ok((GlContext { flavor, inner }, shared))
    }

    /// Register this context as the process-wide share anchor so WebGL and GPU
    /// 2D `<canvas>` contexts created afterwards can share textures directly
    /// with it in VRAM (called automatically for window contexts, and manually
    /// by headless zero-copy tests).
    pub fn register_as_share_anchor(&self) {
        self.inner.register_as_share_anchor(self.flavor);
    }

    pub fn is_shared(&self) -> bool {
        self.inner.is_shared()
    }

    pub fn get_proc_address(&self, name_nul: &[u8]) -> *const c_void {
        self.inner.get_proc_address(name_nul)
    }

    pub fn make_current(&self) -> Result<(), String> {
        self.inner.make_current()
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.inner.resize(width, height);
    }

    pub fn swap_buffers(&self) -> Result<(), String> {
        self.inner.swap_buffers()
    }

    pub fn is_headless(&self) -> bool {
        self.inner.is_headless()
    }

    pub fn supports_dmabuf_import(&self) -> bool {
        self.inner.supports_dmabuf_import()
    }

    pub fn import_dmabuf_to_gl_texture(&self, plane: crate::backend::DmaBufPlane, target_tex: u32) -> Result<(), String> {
        self.inner.import_dmabuf_to_gl_texture(plane, target_tex)
    }
}

// ============================================================================
// Linux: EGL via dlopen("libEGL.so.1")
// ============================================================================
#[cfg(target_os = "linux")]
use linux_egl::PlatformContext;

#[cfg(target_os = "linux")]
#[allow(clippy::missing_transmute_annotations)]
mod linux_egl {
    use super::{GlFlavor, NativeWindow};
    use core::ffi::{c_char, c_int, c_void};
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type EGLDisplay = *mut c_void;
    type EGLConfig = *mut c_void;
    type EGLContext = *mut c_void;
    type EGLSurface = *mut c_void;
    type EGLint = i32;
    type EGLenum = u32;
    type EGLBoolean = u32;

    const EGL_FALSE: EGLBoolean = 0;
    const EGL_TRUE: EGLBoolean = 1;
    const EGL_NO_DISPLAY: EGLDisplay = core::ptr::null_mut();
    const EGL_NO_CONTEXT: EGLContext = core::ptr::null_mut();
    const EGL_NO_SURFACE: EGLSurface = core::ptr::null_mut();
    const EGL_DEFAULT_DISPLAY: *mut c_void = core::ptr::null_mut();

    const EGL_NONE: EGLint = 0x3038;
    const EGL_RED_SIZE: EGLint = 0x3024;
    const EGL_GREEN_SIZE: EGLint = 0x3023;
    const EGL_BLUE_SIZE: EGLint = 0x3022;
    const EGL_ALPHA_SIZE: EGLint = 0x3021;
    const EGL_SURFACE_TYPE: EGLint = 0x3033;
    const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
    const EGL_PBUFFER_BIT: EGLint = 0x0001;
    const EGL_WINDOW_BIT: EGLint = 0x0004;
    const EGL_WIDTH: EGLint = 0x3057;
    const EGL_HEIGHT: EGLint = 0x3056;

    const EGL_OPENGL_ES_API: EGLenum = 0x30A0;
    const EGL_OPENGL_API: EGLenum = 0x30A2;
    const EGL_OPENGL_ES3_BIT: EGLint = 0x0040;
    const EGL_OPENGL_BIT: EGLint = 0x0008;

    const EGL_CONTEXT_MAJOR_VERSION: EGLint = 0x3098;
    const EGL_CONTEXT_MINOR_VERSION: EGLint = 0x30FB;
    const EGL_CONTEXT_OPENGL_PROFILE_MASK: EGLint = 0x30FD;
    const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: EGLint = 0x0001;

    const EGL_PLATFORM_X11_KHR: EGLenum = 0x31D5;
    const EGL_PLATFORM_WAYLAND_KHR: EGLenum = 0x31D8;
    const EGL_PLATFORM_SURFACELESS_MESA: EGLenum = 0x31DD;
    const EGL_PLATFORM_DEVICE_EXT: EGLenum = 0x313F;
    const EGL_EXTENSIONS: EGLint = 0x3055;
    const EGL_LINUX_DMA_BUF_EXT: EGLenum = 0x3270;
    const EGL_LINUX_DRM_FOURCC_EXT: EGLint = 0x3271;
    const EGL_DMA_BUF_PLANE0_FD_EXT: EGLint = 0x3272;
    const EGL_DMA_BUF_PLANE0_OFFSET_EXT: EGLint = 0x3273;
    const EGL_DMA_BUF_PLANE0_PITCH_EXT: EGLint = 0x3274;
    const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: EGLint = 0x3443;
    const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: EGLint = 0x3444;
    type EGLImageKHR = *mut c_void;
    const EGL_NO_IMAGE_KHR: EGLImageKHR = core::ptr::null_mut();

    const RTLD_NOW: c_int = 2;
    const RTLD_LOCAL: c_int = 0;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    struct EglFns {
        _lib: usize,
        gl_lib: usize,
        get_display: unsafe extern "C" fn(*mut c_void) -> EGLDisplay,
        get_platform_display: Option<unsafe extern "C" fn(EGLenum, *mut c_void, *const isize) -> EGLDisplay>,
        get_platform_display_ext: Option<unsafe extern "C" fn(EGLenum, *mut c_void, *const EGLint) -> EGLDisplay>,
        query_devices_ext: Option<unsafe extern "C" fn(EGLint, *mut *mut c_void, *mut EGLint) -> EGLBoolean>,
        initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
        choose_config: unsafe extern "C" fn(EGLDisplay, *const EGLint, *mut EGLConfig, EGLint, *mut EGLint) -> EGLBoolean,
        bind_api: unsafe extern "C" fn(EGLenum) -> EGLBoolean,
        create_context: unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLContext, *const EGLint) -> EGLContext,
        destroy_context: unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean,
        create_window_surface: unsafe extern "C" fn(EGLDisplay, EGLConfig, usize, *const EGLint) -> EGLSurface,
        create_pbuffer_surface: unsafe extern "C" fn(EGLDisplay, EGLConfig, *const EGLint) -> EGLSurface,
        destroy_surface: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
        make_current: unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLSurface, EGLContext) -> EGLBoolean,
        swap_buffers: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
        swap_interval: unsafe extern "C" fn(EGLDisplay, EGLint) -> EGLBoolean,
        get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
        get_error: unsafe extern "C" fn() -> EGLint,
        query_string: Option<unsafe extern "C" fn(EGLDisplay, EGLint) -> *const c_char>,
        create_image_khr: Option<unsafe extern "C" fn(EGLDisplay, EGLContext, EGLenum, *mut c_void, *const EGLint) -> EGLImageKHR>,
        destroy_image_khr: Option<unsafe extern "C" fn(EGLDisplay, EGLImageKHR) -> EGLBoolean>,
        image_target_texture_2d: Option<unsafe extern "C" fn(EGLenum, EGLImageKHR)>,
    }

    // Loaded once for the process lifetime: `libEGL`/`libGLESv2` must never be
    // `dlclose`d while driver threads or other contexts may still reference them.
    static EGL: OnceLock<Result<EglFns, String>> = OnceLock::new();
    // Serialises `eglInitialize`/`eglCreateContext`/`eglDestroyContext` across
    // threads (EGL displays are process-wide handles).
    static DISPLAY_LOCK: OnceLock<Mutex<HashMap<usize, bool>>> = OnceLock::new();

    #[derive(Clone, Copy)]
    struct ShareAnchor {
        display: usize,
        config: usize,
        context: usize,
        flavor: GlFlavor,
        id: u64,
    }

    static SHARE_ANCHOR: OnceLock<Mutex<Option<ShareAnchor>>> = OnceLock::new();
    static NEXT_ANCHOR_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    fn share_anchor() -> &'static Mutex<Option<ShareAnchor>> {
        SHARE_ANCHOR.get_or_init(|| Mutex::new(None))
    }

    fn egl_fns() -> Result<&'static EglFns, String> {
        EGL.get_or_init(|| unsafe { EglFns::load() }).as_ref().map_err(Clone::clone)
    }

    fn display_lock() -> &'static Mutex<HashMap<usize, bool>> {
        DISPLAY_LOCK.get_or_init(|| Mutex::new(HashMap::new()))
    }

    struct WaylandEgl {
        lib: *mut c_void,
        window: *mut c_void,
        resize: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int),
        destroy: unsafe extern "C" fn(*mut c_void),
    }

    pub struct PlatformContext {
        egl: &'static EglFns,
        display: EGLDisplay,
        config: EGLConfig,
        surface: EGLSurface,
        context: EGLContext,
        headless: bool,
        shared: bool,
        anchor_id: std::sync::atomic::AtomicU64,
        wayland: Option<WaylandEgl>,
    }

    impl EglFns {
        unsafe fn load() -> Result<Self, String> {
            let lib = unsafe { dlopen(c"libEGL.so.1".as_ptr(), RTLD_NOW | RTLD_LOCAL) };
            let lib = if lib.is_null() { unsafe { dlopen(c"libEGL.so".as_ptr(), RTLD_NOW | RTLD_LOCAL) } } else { lib };
            if lib.is_null() {
                return Err("could not load libEGL.so.1".into());
            }
            let gl_lib = unsafe {
                let p = dlopen(c"libGLESv2.so.2".as_ptr(), RTLD_NOW | RTLD_LOCAL);
                if !p.is_null() { p } else { dlopen(c"libGL.so.1".as_ptr(), RTLD_NOW | RTLD_LOCAL) }
            };

            macro_rules! egl_sym {
                ($name:literal) => {{
                    let p = unsafe { dlsym(lib, concat!($name, "\0").as_ptr() as *const c_char) };
                    if p.is_null() {
                        return Err(format!("missing EGL symbol {}", $name));
                    }
                    unsafe { core::mem::transmute(p) }
                }};
            }

            let get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void = egl_sym!("eglGetProcAddress");
            let get_platform_display = {
                let p = unsafe { dlsym(lib, c"eglGetPlatformDisplay".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let get_platform_display_ext = {
                let p = unsafe { get_proc_address(c"eglGetPlatformDisplayEXT".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let query_devices_ext = {
                let p = unsafe { get_proc_address(c"eglQueryDevicesEXT".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let query_string = {
                let p = unsafe { dlsym(lib, c"eglQueryString".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let create_image_khr = {
                let p = unsafe { get_proc_address(c"eglCreateImageKHR".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let destroy_image_khr = {
                let p = unsafe { get_proc_address(c"eglDestroyImageKHR".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };
            let image_target_texture_2d = {
                let p = unsafe { get_proc_address(c"glEGLImageTargetTexture2DOES".as_ptr()) };
                if p.is_null() { None } else { Some(unsafe { core::mem::transmute(p) }) }
            };

            Ok(EglFns {
                _lib: lib as usize,
                gl_lib: gl_lib as usize,
                get_display: egl_sym!("eglGetDisplay"),
                get_platform_display,
                get_platform_display_ext,
                query_devices_ext,
                initialize: egl_sym!("eglInitialize"),
                choose_config: egl_sym!("eglChooseConfig"),
                bind_api: egl_sym!("eglBindAPI"),
                create_context: egl_sym!("eglCreateContext"),
                destroy_context: egl_sym!("eglDestroyContext"),
                create_window_surface: egl_sym!("eglCreateWindowSurface"),
                create_pbuffer_surface: egl_sym!("eglCreatePbufferSurface"),
                destroy_surface: egl_sym!("eglDestroySurface"),
                make_current: egl_sym!("eglMakeCurrent"),
                swap_buffers: egl_sym!("eglSwapBuffers"),
                swap_interval: egl_sym!("eglSwapInterval"),
                get_proc_address,
                get_error: egl_sym!("eglGetError"),
                query_string,
                create_image_khr,
                destroy_image_khr,
                image_target_texture_2d,
            })
        }

        unsafe fn open_platform_display(&self, platform: EGLenum, native: *mut c_void) -> EGLDisplay {
            if let Some(f) = self.get_platform_display {
                let d = unsafe { f(platform, native, core::ptr::null()) };
                if d != EGL_NO_DISPLAY {
                    return d;
                }
            }
            if let Some(f) = self.get_platform_display_ext {
                let d = unsafe { f(platform, native, core::ptr::null()) };
                if d != EGL_NO_DISPLAY {
                    return d;
                }
            }
            EGL_NO_DISPLAY
        }

        unsafe fn ensure_initialized(&self, display: EGLDisplay, inited: &mut HashMap<usize, bool>) -> bool {
            if display == EGL_NO_DISPLAY {
                return false;
            }
            let key = display as usize;
            if inited.get(&key).copied().unwrap_or(false) {
                return true;
            }
            let (mut maj, mut min) = (0, 0);
            if unsafe { (self.initialize)(display, &mut maj, &mut min) } == EGL_TRUE {
                inited.insert(key, true);
                true
            } else {
                false
            }
        }
    }

    impl PlatformContext {
        pub fn create(window: NativeWindow, width: u32, height: u32) -> Result<(GlFlavor, Self), String> {
            let egl = egl_fns()?;
            let mut inited = display_lock().lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let mut wayland: Option<WaylandEgl> = None;

                let (display, headless, native_window): (EGLDisplay, bool, usize) = match window {
                    NativeWindow::Headless => {
                        let mut d = egl.open_platform_display(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY);
                        if !egl.ensure_initialized(d, &mut inited) {
                            d = EGL_NO_DISPLAY;
                        }
                        if d == EGL_NO_DISPLAY
                            && let Some(query_devices) = egl.query_devices_ext
                        {
                            let mut devices = [core::ptr::null_mut(); 8];
                            let mut count: EGLint = 0;
                            if query_devices(devices.len() as EGLint, devices.as_mut_ptr(), &mut count) == EGL_TRUE {
                                for &dev in &devices[..(count.max(0) as usize).min(devices.len())] {
                                    let cand = egl.open_platform_display(EGL_PLATFORM_DEVICE_EXT, dev);
                                    if egl.ensure_initialized(cand, &mut inited) {
                                        d = cand;
                                        break;
                                    }
                                }
                            }
                        }
                        if d == EGL_NO_DISPLAY {
                            let cand = (egl.get_display)(EGL_DEFAULT_DISPLAY);
                            if egl.ensure_initialized(cand, &mut inited) {
                                d = cand;
                            }
                        }
                        if d == EGL_NO_DISPLAY {
                            return Err("EGL: failed to initialise headless display".into());
                        }
                        (d, true, 0)
                    }
                    NativeWindow::X11 { display: x_dpy, window: x_win } => {
                        let mut d = egl.open_platform_display(EGL_PLATFORM_X11_KHR, x_dpy);
                        if d == EGL_NO_DISPLAY {
                            d = (egl.get_display)(x_dpy);
                        }
                        if !egl.ensure_initialized(d, &mut inited) {
                            return Err(format!("EGL: failed to initialise X11 display (err=0x{:x})", (egl.get_error)()));
                        }
                        (d, false, x_win as usize)
                    }
                    NativeWindow::Wayland { display: wl_dpy, surface: wl_surf } => {
                        let wlib = dlopen(c"libwayland-egl.so.1".as_ptr(), RTLD_NOW | RTLD_LOCAL);
                        if wlib.is_null() {
                            return Err("could not load libwayland-egl.so.1".into());
                        }
                        let create_fn: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void =
                            core::mem::transmute(dlsym(wlib, c"wl_egl_window_create".as_ptr()));
                        let resize_fn: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int) =
                            core::mem::transmute(dlsym(wlib, c"wl_egl_window_resize".as_ptr()));
                        let destroy_fn: unsafe extern "C" fn(*mut c_void) =
                            core::mem::transmute(dlsym(wlib, c"wl_egl_window_destroy".as_ptr()));
                        let wl_win = create_fn(wl_surf, width.max(1) as c_int, height.max(1) as c_int);
                        if wl_win.is_null() {
                            dlclose(wlib);
                            return Err("wl_egl_window_create failed".into());
                        }
                        let d = egl.open_platform_display(EGL_PLATFORM_WAYLAND_KHR, wl_dpy);
                        if !egl.ensure_initialized(d, &mut inited) {
                            destroy_fn(wl_win);
                            dlclose(wlib);
                            return Err("EGL: failed to initialise Wayland display".into());
                        }
                        wayland = Some(WaylandEgl { lib: wlib, window: wl_win, resize: resize_fn, destroy: destroy_fn });
                        (d, false, wl_win as usize)
                    }
                    NativeWindow::Win32 { .. } => return Err("Win32 handle not supported on Linux".into()),
                };

                let surface_bit = if headless { EGL_PBUFFER_BIT } else { EGL_WINDOW_BIT };
                let attempts: [(GlFlavor, EGLenum, EGLint, [EGLint; 7]); 2] = [
                    (
                        GlFlavor::Es30,
                        EGL_OPENGL_ES_API,
                        EGL_OPENGL_ES3_BIT,
                        [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_CONTEXT_MINOR_VERSION, 0, EGL_NONE, 0, 0],
                    ),
                    (
                        GlFlavor::Desktop33,
                        EGL_OPENGL_API,
                        EGL_OPENGL_BIT,
                        [
                            EGL_CONTEXT_MAJOR_VERSION,
                            3,
                            EGL_CONTEXT_MINOR_VERSION,
                            3,
                            EGL_CONTEXT_OPENGL_PROFILE_MASK,
                            EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                            EGL_NONE,
                        ],
                    ),
                ];

                let mut chosen: Option<(GlFlavor, EGLConfig, EGLContext)> = None;
                for (flavor, api, renderable, ctx_attrs) in attempts {
                    if (egl.bind_api)(api) == EGL_FALSE {
                        continue;
                    }
                    let cfg_attrs = [
                        EGL_SURFACE_TYPE,
                        surface_bit,
                        EGL_RED_SIZE,
                        8,
                        EGL_GREEN_SIZE,
                        8,
                        EGL_BLUE_SIZE,
                        8,
                        EGL_ALPHA_SIZE,
                        8,
                        EGL_RENDERABLE_TYPE,
                        renderable,
                        EGL_NONE,
                    ];
                    let mut config: EGLConfig = core::ptr::null_mut();
                    let mut num: EGLint = 0;
                    if (egl.choose_config)(display, cfg_attrs.as_ptr(), &mut config, 1, &mut num) == EGL_FALSE || num == 0 {
                        if headless {
                            let cfg_any = [
                                EGL_RED_SIZE,
                                8,
                                EGL_GREEN_SIZE,
                                8,
                                EGL_BLUE_SIZE,
                                8,
                                EGL_ALPHA_SIZE,
                                8,
                                EGL_RENDERABLE_TYPE,
                                renderable,
                                EGL_NONE,
                            ];
                            if (egl.choose_config)(display, cfg_any.as_ptr(), &mut config, 1, &mut num) == EGL_FALSE || num == 0 {
                                continue;
                            }
                        } else {
                            continue;
                        }
                    }
                    let ctx = (egl.create_context)(display, config, EGL_NO_CONTEXT, ctx_attrs.as_ptr());
                    if ctx != EGL_NO_CONTEXT {
                        chosen = Some((flavor, config, ctx));
                        break;
                    }
                }

                let Some((flavor, config, context)) = chosen else {
                    return Err(format!("EGL: could not create GLES 3.0 or GL 3.3 context (err=0x{:x})", (egl.get_error)()));
                };

                let surface = if headless {
                    if (egl.make_current)(display, EGL_NO_SURFACE, EGL_NO_SURFACE, context) == EGL_TRUE {
                        EGL_NO_SURFACE
                    } else {
                        let pb_attrs = [EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE];
                        let pb = (egl.create_pbuffer_surface)(display, config, pb_attrs.as_ptr());
                        if pb == EGL_NO_SURFACE || (egl.make_current)(display, pb, pb, context) == EGL_FALSE {
                            (egl.destroy_context)(display, context);
                            return Err("EGL: failed to bind headless context".into());
                        }
                        pb
                    }
                } else {
                    let s = (egl.create_window_surface)(display, config, native_window, core::ptr::null());
                    if s == EGL_NO_SURFACE || (egl.make_current)(display, s, s, context) == EGL_FALSE {
                        if s != EGL_NO_SURFACE {
                            (egl.destroy_surface)(display, s);
                        }
                        (egl.destroy_context)(display, context);
                        return Err(format!("EGL: failed to create window surface (err=0x{:x})", (egl.get_error)()));
                    }
                    let _ = (egl.swap_interval)(display, 1);
                    s
                };

                let pc = PlatformContext {
                    egl,
                    display,
                    config,
                    surface,
                    context,
                    headless,
                    shared: false,
                    anchor_id: std::sync::atomic::AtomicU64::new(0),
                    wayland,
                };
                if !headless {
                    pc.register_as_share_anchor(flavor);
                }
                Ok((flavor, pc))
            }
        }

        pub fn register_as_share_anchor(&self, flavor: GlFlavor) {
            let id = NEXT_ANCHOR_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.anchor_id.store(id, std::sync::atomic::Ordering::Relaxed);
            if let Ok(mut guard) = share_anchor().lock() {
                *guard = Some(ShareAnchor {
                    display: self.display as usize,
                    config: self.config as usize,
                    context: self.context as usize,
                    flavor,
                    id,
                });
            }
        }

        pub fn create_shared_headless(width: u32, height: u32) -> Result<(GlFlavor, Self, bool), String> {
            let anchor = share_anchor().lock().ok().and_then(|g| *g);
            if let Some(a) = anchor {
                let egl = egl_fns()?;
                let _lock = display_lock().lock().unwrap_or_else(|e| e.into_inner());
                // Re-verify anchor is still live while holding DISPLAY_LOCK (Drop also takes DISPLAY_LOCK).
                let still_live = share_anchor().lock().ok().and_then(|g| *g).is_some_and(|cur| cur.id == a.id);
                if still_live {
                    unsafe {
                        let (api, ctx_attrs): (EGLenum, [EGLint; 7]) = match a.flavor {
                            GlFlavor::Es30 => (
                                EGL_OPENGL_ES_API,
                                [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_CONTEXT_MINOR_VERSION, 0, EGL_NONE, 0, 0],
                            ),
                            GlFlavor::Desktop33 => (
                                EGL_OPENGL_API,
                                [
                                    EGL_CONTEXT_MAJOR_VERSION,
                                    3,
                                    EGL_CONTEXT_MINOR_VERSION,
                                    3,
                                    EGL_CONTEXT_OPENGL_PROFILE_MASK,
                                    EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                                    EGL_NONE,
                                ],
                            ),
                        };
                        if (egl.bind_api)(api) == EGL_TRUE {
                            let dpy = a.display as EGLDisplay;
                            let cfg = a.config as EGLConfig;
                            let share = a.context as EGLContext;
                            let ctx = (egl.create_context)(dpy, cfg, share, ctx_attrs.as_ptr());
                            if ctx != EGL_NO_CONTEXT {
                                let surface = if (egl.make_current)(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx) == EGL_TRUE {
                                    Some(EGL_NO_SURFACE)
                                } else {
                                    let pb_attrs = [EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE];
                                    let pb = (egl.create_pbuffer_surface)(dpy, cfg, pb_attrs.as_ptr());
                                    if pb != EGL_NO_SURFACE && (egl.make_current)(dpy, pb, pb, ctx) == EGL_TRUE {
                                        Some(pb)
                                    } else {
                                        if pb != EGL_NO_SURFACE {
                                            let _ = (egl.destroy_surface)(dpy, pb);
                                        }
                                        None
                                    }
                                };
                                if let Some(surface) = surface {
                                    return Ok((
                                        a.flavor,
                                        PlatformContext {
                                            egl,
                                            display: dpy,
                                            config: cfg,
                                            surface,
                                            context: ctx,
                                            headless: true,
                                            shared: true,
                                            anchor_id: std::sync::atomic::AtomicU64::new(0),
                                            wayland: None,
                                        },
                                        true,
                                    ));
                                }
                                let _ = (egl.destroy_context)(dpy, ctx);
                            }
                        }
                    }
                }
            }
            let (flavor, pc) = Self::create(NativeWindow::Headless, width, height)?;
            Ok((flavor, pc, false))
        }

        pub fn is_shared(&self) -> bool {
            self.shared
        }

        pub fn get_proc_address(&self, name_nul: &[u8]) -> *const c_void {
            unsafe {
                let p = (self.egl.get_proc_address)(name_nul.as_ptr() as *const c_char);
                if !p.is_null() {
                    return p;
                }
                if self.egl.gl_lib != 0 {
                    return dlsym(self.egl.gl_lib as *mut c_void, name_nul.as_ptr() as *const c_char) as *const c_void;
                }
                core::ptr::null()
            }
        }

        pub fn make_current(&self) -> Result<(), String> {
            unsafe {
                if (self.egl.make_current)(self.display, self.surface, self.surface, self.context) == EGL_TRUE {
                    Ok(())
                } else {
                    Err(format!("eglMakeCurrent failed (0x{:x})", (self.egl.get_error)()))
                }
            }
        }

        pub fn resize(&mut self, width: u32, height: u32) {
            if let Some(wl) = &self.wayland {
                unsafe { (wl.resize)(wl.window, width.max(1) as c_int, height.max(1) as c_int, 0, 0) };
            }
        }

        pub fn swap_buffers(&self) -> Result<(), String> {
            if self.headless || self.surface == EGL_NO_SURFACE {
                return Ok(());
            }
            unsafe {
                if (self.egl.swap_buffers)(self.display, self.surface) == EGL_TRUE {
                    Ok(())
                } else {
                    Err(format!("eglSwapBuffers failed (0x{:x})", (self.egl.get_error)()))
                }
            }
        }

        pub fn is_headless(&self) -> bool {
            self.headless
        }

        pub fn supports_dmabuf_import(&self) -> bool {
            if self.egl.create_image_khr.is_none()
                || self.egl.destroy_image_khr.is_none()
                || self.egl.image_target_texture_2d.is_none()
            {
                return false;
            }
            let Some(query) = self.egl.query_string else { return false };
            let ptr = unsafe { query(self.display, EGL_EXTENSIONS) };
            if ptr.is_null() {
                return false;
            }
            let exts = unsafe { core::ffi::CStr::from_ptr(ptr) }.to_string_lossy();
            exts.split_ascii_whitespace().any(|e| e == "EGL_EXT_image_dma_buf_import")
        }

        pub fn import_dmabuf_to_gl_texture(&self, plane: crate::backend::DmaBufPlane, target_tex: u32) -> Result<(), String> {
            let (Some(create_img), Some(destroy_img), Some(bind_img)) = (
                self.egl.create_image_khr,
                self.egl.destroy_image_khr,
                self.egl.image_target_texture_2d,
            ) else {
                return Err("EGL DMA-BUF image import entry points unavailable".into());
            };
            if plane.fd < 0 || plane.width == 0 || plane.height == 0 || target_tex == 0 {
                return Err("invalid DMA-BUF plane parameters".into());
            }
            let mut attrs = Vec::with_capacity(18);
            attrs.extend_from_slice(&[
                EGL_WIDTH,
                plane.width as EGLint,
                EGL_HEIGHT,
                plane.height as EGLint,
                EGL_LINUX_DRM_FOURCC_EXT,
                plane.drm_fourcc as EGLint,
                EGL_DMA_BUF_PLANE0_FD_EXT,
                plane.fd as EGLint,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT,
                plane.offset as EGLint,
                EGL_DMA_BUF_PLANE0_PITCH_EXT,
                plane.stride as EGLint,
            ]);
            if let Some(m) = plane.modifier {
                attrs.extend_from_slice(&[
                    EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                    (m & 0xffff_ffff) as EGLint,
                    EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                    (m >> 32) as EGLint,
                ]);
            }
            attrs.push(EGL_NONE);
            unsafe {
                let image = create_img(self.display, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, core::ptr::null_mut(), attrs.as_ptr());
                if image == EGL_NO_IMAGE_KHR {
                    return Err(format!("eglCreateImageKHR(DMA_BUF) failed (0x{:x})", (self.egl.get_error)()));
                }
                // Bind the EGLImage onto the currently bound GL_TEXTURE_2D (caller binds `target_tex`).
                bind_img(0x0DE1 /* GL_TEXTURE_2D */, image);
                let _ = destroy_img(self.display, image);
            }
            Ok(())
        }
    }

    impl Drop for PlatformContext {
        fn drop(&mut self) {
            let _guard = display_lock().lock().unwrap_or_else(|e| e.into_inner());
            let my_anchor = self.anchor_id.load(std::sync::atomic::Ordering::Relaxed);
            if my_anchor != 0
                && let Ok(mut guard) = share_anchor().lock()
                && guard.is_some_and(|a| a.id == my_anchor)
            {
                *guard = None;
            }
            unsafe {
                let _ = (self.egl.make_current)(self.display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
                if self.surface != EGL_NO_SURFACE {
                    let _ = (self.egl.destroy_surface)(self.display, self.surface);
                }
                let _ = (self.egl.destroy_context)(self.display, self.context);
                if let Some(wl) = self.wayland.take() {
                    (wl.destroy)(wl.window);
                    dlclose(wl.lib);
                }
                // Note: `self.display` is process-wide in EGL and intentionally
                // kept initialised for other contexts/threads in the process.
            }
        }
    }
}

// ============================================================================
// Windows: WGL via opengl32.dll (zero external crates)
// ============================================================================
#[cfg(target_os = "windows")]
use windows_wgl::PlatformContext;

#[cfg(target_os = "windows")]
#[allow(clippy::missing_transmute_annotations)]
mod windows_wgl {
    use super::{GlFlavor, NativeWindow};
    use core::ffi::{c_char, c_int, c_void};

    type HANDLE = *mut c_void;
    type HDC = HANDLE;
    type HGLRC = HANDLE;
    type HWND = HANDLE;
    type HMODULE = HANDLE;
    type BOOL = c_int;
    type BYTE = u8;
    type WORD = u16;
    type DWORD = u32;

    const PFD_DRAW_TO_WINDOW: DWORD = 0x0000_0004;
    const PFD_SUPPORT_OPENGL: DWORD = 0x0000_0020;
    const PFD_DOUBLEBUFFER: DWORD = 0x0000_0001;
    const PFD_TYPE_RGBA: BYTE = 0;
    const PFD_MAIN_PLANE: BYTE = 0;

    const WGL_CONTEXT_MAJOR_VERSION_ARB: c_int = 0x2091;
    const WGL_CONTEXT_MINOR_VERSION_ARB: c_int = 0x2092;
    const WGL_CONTEXT_PROFILE_MASK_ARB: c_int = 0x9126;
    const WGL_CONTEXT_CORE_PROFILE_BIT_ARB: c_int = 0x0001;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct PIXELFORMATDESCRIPTOR {
        nSize: WORD,
        nVersion: WORD,
        dwFlags: DWORD,
        iPixelType: BYTE,
        cColorBits: BYTE,
        cRedBits: BYTE,
        cRedShift: BYTE,
        cGreenBits: BYTE,
        cGreenShift: BYTE,
        cBlueBits: BYTE,
        cBlueShift: BYTE,
        cAlphaBits: BYTE,
        cAlphaShift: BYTE,
        cAccumBits: BYTE,
        cAccumRedBits: BYTE,
        cAccumGreenBits: BYTE,
        cAccumBlueBits: BYTE,
        cAccumAlphaBits: BYTE,
        cDepthBits: BYTE,
        cStencilBits: BYTE,
        cAuxBuffers: BYTE,
        iLayerType: BYTE,
        bReserved: BYTE,
        dwLayerMask: DWORD,
        dwVisibleMask: DWORD,
        dwDamageMask: DWORD,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const c_char) -> HMODULE;
        fn GetProcAddress(module: HMODULE, name: *const c_char) -> *const c_void;
        fn FreeLibrary(module: HMODULE) -> BOOL;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDC(hwnd: HWND) -> HDC;
        fn ReleaseDC(hwnd: HWND, hdc: HDC) -> c_int;
        fn RegisterClassW(class: *const WNDCLASSW) -> u16;
        fn CreateWindowExW(
            ex_style: DWORD, class: *const u16, name: *const u16, style: DWORD, x: c_int, y: c_int, w: c_int, h: c_int,
            parent: HWND, menu: HANDLE, instance: HMODULE, param: *mut c_void,
        ) -> HWND;
        fn DestroyWindow(hwnd: HWND) -> BOOL;
        fn DefWindowProcW(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> HMODULE;
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct WNDCLASSW {
        style: u32,
        lpfnWndProc: Option<unsafe extern "system" fn(HWND, u32, usize, isize) -> isize>,
        cbClsExtra: c_int,
        cbWndExtra: c_int,
        hInstance: HMODULE,
        hIcon: HANDLE,
        hCursor: HANDLE,
        hbrBackground: HANDLE,
        lpszMenuName: *const u16,
        lpszClassName: *const u16,
    }

    const CS_OWNDC: u32 = 0x0020;
    const WS_POPUP: DWORD = 0x8000_0000;

    unsafe extern "system" fn headless_wnd_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// A hidden 1x1 window that is never shown, there only because WGL makes
    /// contexts for a window's device context. A headless context draws into
    /// framebuffer objects, never to this window.
    fn hidden_window() -> Result<HWND, String> {
        static CLASS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let name: Vec<u16> = "SlopHeadlessGL ".encode_utf16().collect();
        unsafe {
            let instance = GetModuleHandleW(core::ptr::null());
            let registered = *CLASS.get_or_init(|| {
                let class = WNDCLASSW {
                    style: CS_OWNDC,
                    lpfnWndProc: Some(headless_wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: instance,
                    hIcon: core::ptr::null_mut(),
                    hCursor: core::ptr::null_mut(),
                    hbrBackground: core::ptr::null_mut(),
                    lpszMenuName: core::ptr::null(),
                    lpszClassName: name.as_ptr(),
                };
                RegisterClassW(&class) != 0
            });
            if !registered {
                return Err("could not register the headless GL window class".into());
            }
            let hwnd = CreateWindowExW(
                0, name.as_ptr(), name.as_ptr(), WS_POPUP, 0, 0, 1, 1,
                core::ptr::null_mut(), core::ptr::null_mut(), instance, core::ptr::null_mut(),
            );
            if hwnd.is_null() { Err("could not create the headless GL window".into()) } else { Ok(hwnd) }
        }
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn ChoosePixelFormat(hdc: HDC, ppfd: *const PIXELFORMATDESCRIPTOR) -> c_int;
        fn SetPixelFormat(hdc: HDC, format: c_int, ppfd: *const PIXELFORMATDESCRIPTOR) -> BOOL;
        fn SwapBuffers(hdc: HDC) -> BOOL;
    }

    pub struct PlatformContext {
        opengl32: HMODULE,
        hwnd: HWND,
        hdc: HDC,
        hglrc: HGLRC,
        wgl_make_current: unsafe extern "system" fn(HDC, HGLRC) -> BOOL,
        wgl_delete_context: unsafe extern "system" fn(HGLRC) -> BOOL,
        wgl_get_proc_address: unsafe extern "system" fn(*const c_char) -> *const c_void,
        /// The window is `hidden_window`'s, made for this context alone.
        owns_window: bool,
    }

    impl PlatformContext {
        pub fn create(window: NativeWindow, _width: u32, _height: u32) -> Result<(GlFlavor, Self), String> {
            let hwnd = match window {
                NativeWindow::Win32 { hwnd } => hwnd,
                _ => return Err("WGL requires a Win32 HWND".into()),
            };
            unsafe {
                let opengl32 = LoadLibraryA(c"opengl32.dll".as_ptr());
                if opengl32.is_null() {
                    return Err("could not load opengl32.dll".into());
                }
                let wgl_create: unsafe extern "system" fn(HDC) -> HGLRC =
                    core::mem::transmute(GetProcAddress(opengl32, c"wglCreateContext".as_ptr()));
                let wgl_make_current: unsafe extern "system" fn(HDC, HGLRC) -> BOOL =
                    core::mem::transmute(GetProcAddress(opengl32, c"wglMakeCurrent".as_ptr()));
                let wgl_delete_context: unsafe extern "system" fn(HGLRC) -> BOOL =
                    core::mem::transmute(GetProcAddress(opengl32, c"wglDeleteContext".as_ptr()));
                let wgl_get_proc_address: unsafe extern "system" fn(*const c_char) -> *const c_void =
                    core::mem::transmute(GetProcAddress(opengl32, c"wglGetProcAddress".as_ptr()));

                let hdc = GetDC(hwnd);
                if hdc.is_null() {
                    FreeLibrary(opengl32);
                    return Err("GetDC failed".into());
                }
                let pfd = PIXELFORMATDESCRIPTOR {
                    nSize: core::mem::size_of::<PIXELFORMATDESCRIPTOR>() as WORD,
                    nVersion: 1,
                    dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                    iPixelType: PFD_TYPE_RGBA,
                    cColorBits: 32,
                    cAlphaBits: 8,
                    iLayerType: PFD_MAIN_PLANE,
                    cRedBits: 0, cRedShift: 0, cGreenBits: 0, cGreenShift: 0,
                    cBlueBits: 0, cBlueShift: 0, cAlphaShift: 0,
                    cAccumBits: 0, cAccumRedBits: 0, cAccumGreenBits: 0, cAccumBlueBits: 0, cAccumAlphaBits: 0,
                    cDepthBits: 0, cStencilBits: 0, cAuxBuffers: 0, bReserved: 0,
                    dwLayerMask: 0, dwVisibleMask: 0, dwDamageMask: 0,
                };
                let fmt = ChoosePixelFormat(hdc, &pfd);
                if fmt == 0 || SetPixelFormat(hdc, fmt, &pfd) == 0 {
                    ReleaseDC(hwnd, hdc);
                    FreeLibrary(opengl32);
                    return Err("WGL SetPixelFormat failed".into());
                }
                let legacy = wgl_create(hdc);
                if legacy.is_null() || wgl_make_current(hdc, legacy) == 0 {
                    if !legacy.is_null() {
                        wgl_delete_context(legacy);
                    }
                    ReleaseDC(hwnd, hdc);
                    FreeLibrary(opengl32);
                    return Err("WGL legacy context failed".into());
                }

                // Upgrade to OpenGL 3.3 Core if wglCreateContextAttribsARB is available.
                let mut hglrc = legacy;
                let create_attribs_ptr = wgl_get_proc_address(c"wglCreateContextAttribsARB".as_ptr());
                if !create_attribs_ptr.is_null() {
                    let create_attribs: unsafe extern "system" fn(HDC, HGLRC, *const c_int) -> HGLRC =
                        core::mem::transmute(create_attribs_ptr);
                    let attrs = [
                        WGL_CONTEXT_MAJOR_VERSION_ARB, 3,
                        WGL_CONTEXT_MINOR_VERSION_ARB, 3,
                        WGL_CONTEXT_PROFILE_MASK_ARB, WGL_CONTEXT_CORE_PROFILE_BIT_ARB,
                        0,
                    ];
                    let core_ctx = create_attribs(hdc, core::ptr::null_mut(), attrs.as_ptr());
                    if !core_ctx.is_null() && wgl_make_current(hdc, core_ctx) != 0 {
                        wgl_delete_context(legacy);
                        hglrc = core_ctx;
                    }
                }

                // Enable vsync if wglSwapIntervalEXT is available.
                let swap_int_ptr = wgl_get_proc_address(c"wglSwapIntervalEXT".as_ptr());
                if !swap_int_ptr.is_null() {
                    let swap_int: unsafe extern "system" fn(c_int) -> BOOL = core::mem::transmute(swap_int_ptr);
                    let _ = swap_int(1);
                }

                Ok((
                    GlFlavor::Desktop33,
                    PlatformContext {
                        opengl32,
                        hwnd,
                        hdc,
                        hglrc,
                        wgl_make_current,
                        wgl_delete_context,
                        wgl_get_proc_address,
                        owns_window: false,
                    },
                ))
            }
        }

        pub fn get_proc_address(&self, name_nul: &[u8]) -> *const c_void {
            unsafe {
                let p = (self.wgl_get_proc_address)(name_nul.as_ptr() as *const c_char);
                let addr = p as usize;
                if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
                    return p;
                }
                GetProcAddress(self.opengl32, name_nul.as_ptr() as *const c_char)
            }
        }

        pub fn make_current(&self) -> Result<(), String> {
            unsafe {
                if (self.wgl_make_current)(self.hdc, self.hglrc) != 0 {
                    Ok(())
                } else {
                    Err("wglMakeCurrent failed".into())
                }
            }
        }

        pub fn resize(&mut self, _width: u32, _height: u32) {}

        pub fn swap_buffers(&self) -> Result<(), String> {
            unsafe {
                if SwapBuffers(self.hdc) != 0 { Ok(()) } else { Err("SwapBuffers failed".into()) }
            }
        }

        pub fn create_shared_headless(width: u32, height: u32) -> Result<(GlFlavor, Self, bool), String> {
            let hwnd = hidden_window()?;
            match Self::create(NativeWindow::Win32 { hwnd }, width, height) {
                Ok((flavor, mut pc)) => {
                    pc.owns_window = true;
                    Ok((flavor, pc, false))
                }
                Err(e) => {
                    unsafe { DestroyWindow(hwnd) };
                    Err(e)
                }
            }
        }
        pub fn register_as_share_anchor(&self, _flavor: GlFlavor) {}
        pub fn is_shared(&self) -> bool {
            false
        }
        pub fn is_headless(&self) -> bool {
            false
        }
        pub fn supports_dmabuf_import(&self) -> bool {
            false
        }
        pub fn import_dmabuf_to_gl_texture(&self, _plane: crate::backend::DmaBufPlane, _target_tex: u32) -> Result<(), String> {
            Err("DMA-BUF import is Linux EGL only".into())
        }
    }

    impl Drop for PlatformContext {
        fn drop(&mut self) {
            unsafe {
                let _ = (self.wgl_make_current)(core::ptr::null_mut(), core::ptr::null_mut());
                let _ = (self.wgl_delete_context)(self.hglrc);
                ReleaseDC(self.hwnd, self.hdc);
                if self.owns_window {
                    DestroyWindow(self.hwnd);
                }
                FreeLibrary(self.opengl32);
            }
        }
    }
}

// ============================================================================
// Other platforms (macOS, etc.): cleanly unsupported -> CPU fallback
// ============================================================================
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
use stub::PlatformContext;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod stub {
    use super::{GlFlavor, NativeWindow};
    use core::ffi::c_void;

    pub struct PlatformContext;

    impl PlatformContext {
        pub fn create(_window: NativeWindow, _w: u32, _h: u32) -> Result<(GlFlavor, Self), String> {
            Err("no native OpenGL backend on this platform yet".into())
        }
        pub fn get_proc_address(&self, _name: &[u8]) -> *const c_void { core::ptr::null() }
        pub fn make_current(&self) -> Result<(), String> { Ok(()) }
        pub fn resize(&mut self, _w: u32, _h: u32) {}
        pub fn swap_buffers(&self) -> Result<(), String> { Ok(()) }
        pub fn create_shared_headless(_w: u32, _h: u32) -> Result<(GlFlavor, Self, bool), String> {
            Err("no native OpenGL backend on this platform yet".into())
        }
        pub fn register_as_share_anchor(&self, _flavor: GlFlavor) {}
        pub fn is_shared(&self) -> bool { false }
        pub fn is_headless(&self) -> bool { true }
        pub fn supports_dmabuf_import(&self) -> bool { false }
        pub fn import_dmabuf_to_gl_texture(&self, _plane: crate::backend::DmaBufPlane, _target_tex: u32) -> Result<(), String> {
            Err("DMA-BUF import is Linux EGL only".into())
        }
    }
}
