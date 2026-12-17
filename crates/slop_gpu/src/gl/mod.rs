//! OpenGL 3.3 Core / OpenGL ES 3.0 implementation of [`GpuBackend`].
//!
//! Zero external crate dependencies: platform context and GL entry points are
//! loaded at run time (`platform.rs` + `ffi.rs`). All uniform locations are
//! resolved once at link time so per-frame submission makes zero string lookups.

pub mod ffi;
pub mod platform;
pub mod shaders;

use crate::backend::{ExternalTexture, FrameStats, GpuBackend, GpuInfo, NativeWindow, TargetId, TextureFilter, TextureFormat, TextureId};
use crate::clip::ScissorRect;
use crate::gl::ffi::*;
use crate::gl::platform::{GlContext, GlFlavor, SharedGlTexGuard};
use crate::scene::{BlendMode, DrawOp, Frame, LayerFilter, LoadOp, PassTarget};
use crate::spatial::Mat4;
use core::ffi::{CStr, c_char, c_void};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

struct GlTexture {
    handle: GLuint,
    width: u32,
    height: u32,
    format: TextureFormat,
    /// True when owned by an [`ExternalTexture`]'s `SharedGlTexGuard` (do not
    /// call `glDeleteTextures` in `destroy_texture`).
    external: bool,
}

struct TargetSnapshotSlot {
    fbo: GLuint,
    textures: [Arc<SharedGlTexGuard>; 2],
    width: u32,
    height: u32,
    next_idx: usize,
    generation: u64,
}

struct GlTarget {
    fbo: GLuint,
    tex_id: TextureId,
    width: u32,
    height: u32,
}

struct CommonProg {
    id: GLuint,
    u_proj: GLint,
    u_viewport: GLint,
    u_spatials: GLint,
}

struct GradientProg {
    base: CommonProg,
    u_stops: GLint,
}

struct GlyphProg {
    base: CommonProg,
    u_atlas: GLint,
}

struct ImageProg {
    base: CommonProg,
    u_tex: GLint,
    u_mask: GLint,
    u_has_mask: GLint,
    u_mask_rect: GLint,
}

struct YuvProg {
    base: CommonProg,
    u_y: GLint,
    u_u: GLint,
    u_v: GLint,
    u_is_nv12: GLint,
}

struct BlurProg {
    id: GLuint,
    u_tex: GLint,
    u_dir: GLint,
    u_sigma: GLint,
}

struct CompositeProg {
    id: GLuint,
    u_proj: GLint,
    u_transform: GLint,
    u_rect: GLint,
    u_viewport: GLint,
    u_clip_rect: GLint,
    u_clip_radii: GLint,
    u_shadow_mode: GLint,
    u_shadow_color: GLint,
    u_has_matrix: GLint,
    u_mat_r: GLint,
    u_mat_g: GLint,
    u_mat_b: GLint,
    u_opacity: GLint,
    u_tex: GLint,
    u_dst: GLint,
    u_mask: GLint,
    u_has_mask: GLint,
    u_blend_mode: GLint,
    u_dst_rect: GLint,
}

struct Programs {
    rect: CommonProg,
    border: CommonProg,
    shadow: CommonProg,
    gradient: GradientProg,
    glyph: GlyphProg,
    image: ImageProg,
    yuv: YuvProg,
    blur: BlurProg,
    composite: CompositeProg,
}

pub struct GlBackend {
    ctx: GlContext,
    gl: Gl,
    info: GpuInfo,
    programs: Programs,
    vao: GLuint,
    quad_vbo: GLuint,
    instance_vbo: GLuint,
    spatial_tex: GLuint,
    stops_tex: GLuint,
    /// Offscreen FBO backing `PassTarget::Surface` when running headless.
    headless_target: Option<TargetId>,
    /// Reusable ping-pong FBOs for Gaussian blur (backdrop-filter & layer blur).
    blur_targets: Option<(TargetId, TargetId, u32, u32)>,
    /// Reusable scratch FBO holding a snapshot of the destination backdrop for `mix-blend-mode`.
    blend_backdrop: Option<(TargetId, u32, u32)>,
    textures: HashMap<TextureId, GlTexture>,
    targets: HashMap<TargetId, GlTarget>,
    /// Double-buffered zero-copy VRAM snapshot textures per offscreen target.
    target_snapshots: HashMap<TargetId, TargetSnapshotSlot>,
    next_tex: u32,
    next_target: u32,
    width: u32,
    height: u32,
    check_errors: bool,
    /// Reusable per-frame upload buffers (zero heap churn across frames).
    spatial_scratch: Vec<f32>,
    stops_scratch: Vec<f32>,
    instance_scratch: Vec<f32>,
    /// Byte offset into `instance_vbo` for each op across all passes.
    op_offsets: Vec<usize>,
}

impl GlBackend {
    pub fn new(window: NativeWindow, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let ctx = GlContext::create(window, w, h)?;
        Self::from_context(ctx, w, h)
    }

    /// Create a headless GL backend sharing textures with the primary window
    /// context (when available) so its offscreen targets can be exported with
    /// zero CPU readback.
    pub fn new_shared_headless(width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let (ctx, _) = GlContext::create_shared_headless(w, h)?;
        Self::from_context(ctx, w, h)
    }

    fn from_context(ctx: GlContext, w: u32, h: u32) -> Result<Self, String> {
        ctx.make_current()?;
        let gl = unsafe { Gl::load(|name| ctx.get_proc_address(name))? };

        let (vendor, renderer, version, max_tex) = unsafe {
            let v = gl.get_string(GL_VENDOR);
            let r = gl.get_string(GL_RENDERER);
            let ver = gl.get_string(GL_VERSION);
            let mut max_t: GLint = 4096;
            (gl.GetIntegerv)(GL_MAX_TEXTURE_SIZE, &mut max_t);
            (v, r, ver, max_t.max(512) as u32)
        };
        let flavor_name = match ctx.flavor {
            GlFlavor::Desktop33 => "opengl-3.3",
            GlFlavor::Es30 => "gles-3.0",
        };
        let info = GpuInfo {
            backend: flavor_name.into(),
            vendor,
            renderer,
            version,
            max_texture_size: max_tex,
        };

        let programs = unsafe { compile_all(&gl, ctx.flavor)? };

        let (vao, quad_vbo, instance_vbo, spatial_tex, stops_tex) = unsafe {
            let mut vao = 0;
            (gl.GenVertexArrays)(1, &mut vao);
            (gl.BindVertexArray)(vao);

            let quad: [f32; 12] = [0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0];
            let mut vbos = [0u32; 2];
            (gl.GenBuffers)(2, vbos.as_mut_ptr());
            (gl.BindBuffer)(GL_ARRAY_BUFFER, vbos[0]);
            (gl.BufferData)(
                GL_ARRAY_BUFFER,
                core::mem::size_of_val(&quad) as GLsizeiptr,
                quad.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            (gl.EnableVertexAttribArray)(0);
            (gl.VertexAttribPointer)(0, 2, GL_FLOAT, GL_FALSE, 8, core::ptr::null());
            (gl.VertexAttribDivisor)(0, 0);

            let mut data_texs = [0u32; 2];
            (gl.GenTextures)(2, data_texs.as_mut_ptr());
            for &t in &data_texs {
                (gl.BindTexture)(GL_TEXTURE_2D, t);
                (gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                (gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                (gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }

            (gl.Disable)(GL_DEPTH_TEST);
            (gl.Disable)(GL_CULL_FACE);
            (gl.Enable)(GL_BLEND);
            (gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            (gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 1);
            (gl.PixelStorei)(GL_PACK_ALIGNMENT, 1);

            (vao, vbos[0], vbos[1], data_texs[0], data_texs[1])
        };

        let check_errors = cfg!(test) || std::env::var_os("SLOP_DEBUG_GPU_ERRORS").is_some_and(|v| !v.is_empty() && v != "0");

        let mut backend = GlBackend {
            ctx,
            gl,
            info,
            programs,
            vao,
            quad_vbo,
            instance_vbo,
            spatial_tex,
            stops_tex,
            headless_target: None,
            blur_targets: None,
            blend_backdrop: None,
            textures: HashMap::new(),
            targets: HashMap::new(),
            target_snapshots: HashMap::new(),
            next_tex: 1,
            next_target: 1,
            width: w,
            height: h,
            check_errors,
            spatial_scratch: Vec::new(),
            stops_scratch: Vec::new(),
            instance_scratch: Vec::new(),
            op_offsets: Vec::new(),
        };
        if backend.ctx.is_headless() {
            let t = backend.create_target(w, h)?;
            backend.headless_target = Some(t);
        }
        Ok(backend)
    }

    fn bind_surface_fbo(&self) -> GLuint {
        if let Some(tid) = self.headless_target
            && let Some(t) = self.targets.get(&tid)
        {
            return t.fbo;
        }
        0
    }

    fn ensure_blur_targets(&mut self, w: u32, h: u32) -> Result<(TargetId, TargetId), String> {
        let (w, h) = (w.max(1), h.max(1));
        if let Some((a, b, bw, bh)) = self.blur_targets {
            if bw == w && bh == h {
                return Ok((a, b));
            }
            self.destroy_target(a);
            self.destroy_target(b);
            self.blur_targets = None;
        }
        let a = self.create_target(w, h)?;
        let b = self.create_target(w, h)?;
        self.blur_targets = Some((a, b, w, h));
        Ok((a, b))
    }

    fn ensure_blend_backdrop(&mut self, w: u32, h: u32) -> Result<TargetId, String> {
        let (w, h) = (w.max(1), h.max(1));
        if let Some((t, bw, bh)) = self.blend_backdrop {
            if bw == w && bh == h {
                return Ok(t);
            }
            self.destroy_target(t);
            self.blend_backdrop = None;
        }
        let t = self.create_target(w, h)?;
        self.blend_backdrop = Some((t, w, h));
        Ok(t)
    }

    unsafe fn set_common_uniforms(&self, prog: &CommonProg, proj: &Mat4, vp_w: u32, vp_h: u32) {
        unsafe {
            if prog.u_proj >= 0 {
                (self.gl.UniformMatrix4fv)(prog.u_proj, 1, GL_FALSE, proj.0.as_ptr());
            }
            if prog.u_viewport >= 0 {
                (self.gl.Uniform2f)(prog.u_viewport, vp_w as f32, vp_h as f32);
            }
            if prog.u_spatials >= 0 {
                (self.gl.ActiveTexture)(GL_TEXTURE0);
                (self.gl.BindTexture)(GL_TEXTURE_2D, self.spatial_tex);
                (self.gl.Uniform1i)(prog.u_spatials, 0);
            }
        }
    }

    unsafe fn apply_scissor(&self, sc: ScissorRect, target_h: u32) {
        unsafe {
            (self.gl.Enable)(GL_SCISSOR_TEST);
            let gl_y = target_h as i32 - (sc.y + sc.h);
            (self.gl.Scissor)(sc.x, gl_y, sc.w.max(0), sc.h.max(0));
        }
    }

    /// Bind instanced attributes starting at location 1 from `self.instance_vbo`
    /// at `base_byte_offset` (single packed VBO uploaded once per frame).
    unsafe fn bind_instance_attribs(&self, base_byte_offset: usize, attrib_sizes: &[GLint]) {
        unsafe {
            let stride_floats: GLint = attrib_sizes.iter().sum();
            let stride_bytes = stride_floats * 4;
            (self.gl.BindVertexArray)(self.vao);
            (self.gl.BindBuffer)(GL_ARRAY_BUFFER, self.instance_vbo);
            let mut offset = base_byte_offset;
            for (i, &count) in attrib_sizes.iter().enumerate() {
                let loc = (i + 1) as GLuint;
                (self.gl.EnableVertexAttribArray)(loc);
                (self.gl.VertexAttribPointer)(loc, count, GL_FLOAT, GL_FALSE, stride_bytes, offset as *const c_void);
                (self.gl.VertexAttribDivisor)(loc, 1);
                offset += (count as usize) * 4;
            }
            for loc in (attrib_sizes.len() + 1)..=12 {
                (self.gl.DisableVertexAttribArray)(loc as GLuint);
            }
        }
    }

    /// Run a separable Gaussian blur on `src_tex` into `dst_fbo` via ping-pong `tmp_fbo`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn run_blur_pass(&self, src_tex_handle: GLuint, tmp_fbo: GLuint, tmp_tex_handle: GLuint, dst_fbo: GLuint, w: u32, h: u32, sigma: f32) {
        unsafe {
            let bp = &self.programs.blur;
            (self.gl.Disable)(GL_SCISSOR_TEST);
            (self.gl.Disable)(GL_BLEND);
            (self.gl.UseProgram)(bp.id);
            (self.gl.BindVertexArray)(self.vao);
            for loc in 1..=12 {
                (self.gl.DisableVertexAttribArray)(loc);
            }
            (self.gl.Uniform1i)(bp.u_tex, 0);
            (self.gl.Uniform1f)(bp.u_sigma, sigma);
            (self.gl.Viewport)(0, 0, w as GLsizei, h as GLsizei);

            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, tmp_fbo);
            (self.gl.ActiveTexture)(GL_TEXTURE0);
            (self.gl.BindTexture)(GL_TEXTURE_2D, src_tex_handle);
            (self.gl.Uniform2f)(bp.u_dir, 1.0 / w.max(1) as f32, 0.0);
            (self.gl.DrawArrays)(GL_TRIANGLES, 0, 6);

            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, dst_fbo);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tmp_tex_handle);
            (self.gl.Uniform2f)(bp.u_dir, 0.0, 1.0 / h.max(1) as f32);
            (self.gl.DrawArrays)(GL_TRIANGLES, 0, 6);

            (self.gl.Enable)(GL_BLEND);
            (self.gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        }
    }

    /// Blur an offscreen target `src_fbo` (`sw × sh`) with Gaussian `sigma`,
    /// automatically downsampling by 2× or 4× for large sigmas so radii up to
    /// 64 px stay smooth, accurate and fast. Returns the blurred texture handle.
    fn blur_target_with_downsample(&mut self, src_fbo: GLuint, src_tex: GLuint, sw: u32, sh: u32, sigma: f32) -> Result<GLuint, String> {
        let step = if sigma >= 10.0 && sw >= 32 && sh >= 32 {
            4
        } else if sigma >= 5.0 && sw >= 16 && sh >= 16 {
            2
        } else {
            1
        };
        let (bw, bh) = (sw.div_ceil(step).max(1), sh.div_ceil(step).max(1));
        let (ta, tb) = self.ensure_blur_targets(bw, bh)?;
        let (fa, txa) = (self.targets[&ta].fbo, self.textures[&self.targets[&ta].tex_id].handle);
        let (fb, txb) = (self.targets[&tb].fbo, self.textures[&self.targets[&tb].tex_id].handle);
        unsafe {
            if step > 1 {
                (self.gl.Disable)(GL_SCISSOR_TEST);
                (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, src_fbo);
                (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, fa);
                (self.gl.BlitFramebuffer)(
                    0, 0, sw as GLint, sh as GLint,
                    0, 0, bw as GLint, bh as GLint,
                    GL_COLOR_BUFFER_BIT,
                    GL_LINEAR as GLenum,
                );
                self.run_blur_pass(txa, fb, txb, fa, bw, bh, sigma / step as f32);
            } else {
                self.run_blur_pass(src_tex, fb, txb, fa, bw, bh, sigma);
            }
        }
        Ok(txa)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_composite_quad(
        &self,
        tex_handle: GLuint,
        proj: &Mat4,
        vp_w: u32,
        vp_h: u32,
        rect: [f32; 4],
        transform: &Mat4,
        filter: &LayerFilter,
        shadow_mode: bool,
        shadow_color: [f32; 4],
        clip_rect: [f32; 4],
        clip_radii: [f32; 4],
        blend_backdrop: Option<(GLuint, [f32; 4])>,
    ) {
        unsafe {
            let cp = &self.programs.composite;
            (self.gl.UseProgram)(cp.id);
            (self.gl.BindVertexArray)(self.vao);
            for loc in 1..=12 {
                (self.gl.DisableVertexAttribArray)(loc);
            }
            (self.gl.UniformMatrix4fv)(cp.u_proj, 1, GL_FALSE, proj.0.as_ptr());
            (self.gl.UniformMatrix4fv)(cp.u_transform, 1, GL_FALSE, transform.0.as_ptr());
            (self.gl.Uniform4f)(cp.u_rect, rect[0], rect[1], rect[2], rect[3]);
            (self.gl.Uniform2f)(cp.u_viewport, vp_w as f32, vp_h as f32);
            (self.gl.Uniform4f)(cp.u_clip_rect, clip_rect[0], clip_rect[1], clip_rect[2], clip_rect[3]);
            (self.gl.Uniform4f)(cp.u_clip_radii, clip_radii[0], clip_radii[1], clip_radii[2], clip_radii[3]);
            (self.gl.Uniform1i)(cp.u_shadow_mode, i32::from(shadow_mode));
            (self.gl.Uniform4f)(cp.u_shadow_color, shadow_color[0], shadow_color[1], shadow_color[2], shadow_color[3]);
            if let Some((mat, opacity)) = filter.color_matrix {
                (self.gl.Uniform1i)(cp.u_has_matrix, 1);
                (self.gl.Uniform4f)(cp.u_mat_r, mat[0], mat[1], mat[2], mat[3]);
                (self.gl.Uniform4f)(cp.u_mat_g, mat[4], mat[5], mat[6], mat[7]);
                (self.gl.Uniform4f)(cp.u_mat_b, mat[8], mat[9], mat[10], mat[11]);
                (self.gl.Uniform1f)(cp.u_opacity, (opacity * filter.opacity).clamp(0.0, 1.0));
            } else {
                (self.gl.Uniform1i)(cp.u_has_matrix, 0);
                (self.gl.Uniform1f)(cp.u_opacity, filter.opacity.clamp(0.0, 1.0));
            }
            (self.gl.ActiveTexture)(GL_TEXTURE0);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex_handle);
            (self.gl.Uniform1i)(cp.u_tex, 0);
            if let Some(mtid) = filter.mask_texture
                && let Some(mtex) = self.textures.get(&mtid)
            {
                (self.gl.ActiveTexture)(GL_TEXTURE0 + 2);
                (self.gl.BindTexture)(GL_TEXTURE_2D, mtex.handle);
                (self.gl.Uniform1i)(cp.u_mask, 2);
                (self.gl.Uniform1i)(cp.u_has_mask, 1);
            } else {
                (self.gl.Uniform1i)(cp.u_has_mask, 0);
                (self.gl.Uniform1i)(cp.u_mask, 0);
            }
            if let Some((dst_tex, dst_rect)) = blend_backdrop {
                (self.gl.Uniform1i)(cp.u_blend_mode, filter.blend_mode as GLint);
                (self.gl.Uniform4f)(cp.u_dst_rect, dst_rect[0], dst_rect[1], dst_rect[2], dst_rect[3]);
                (self.gl.ActiveTexture)(GL_TEXTURE0 + 1);
                (self.gl.BindTexture)(GL_TEXTURE_2D, dst_tex);
                (self.gl.Uniform1i)(cp.u_dst, 1);
            } else {
                (self.gl.Uniform1i)(cp.u_blend_mode, 0);
                (self.gl.Uniform4f)(cp.u_dst_rect, 0.0, 0.0, 1.0, 1.0);
                (self.gl.Uniform1i)(cp.u_dst, 0);
            }
            (self.gl.DrawArrays)(GL_TRIANGLES, 0, 6);
        }
    }
}

impl GpuBackend for GlBackend {
    fn info(&self) -> &GpuInfo {
        &self.info
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);
        self.width = w;
        self.height = h;
        self.ctx.make_current()?;
        self.ctx.resize(w, h);
        if self.ctx.is_headless() {
            if let Some(old) = self.headless_target.take() {
                self.destroy_target(old);
            }
            let t = self.create_target(w, h)?;
            self.headless_target = Some(t);
        }
        Ok(())
    }

    fn create_texture(
        &mut self,
        width: u32,
        height: u32,
        format: TextureFormat,
        filter: TextureFilter,
        data: Option<&[u8]>,
    ) -> Result<TextureId, String> {
        self.ctx.make_current()?;
        let (internal, fmt, ty) = gl_format(format);
        let gl_filter = match filter {
            TextureFilter::Nearest => GL_NEAREST,
            TextureFilter::Linear => GL_LINEAR,
        };
        let mut handle: GLuint = 0;
        unsafe {
            (self.gl.GenTextures)(1, &mut handle);
            (self.gl.BindTexture)(GL_TEXTURE_2D, handle);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, gl_filter);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, gl_filter);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            let ptr = data.map_or(core::ptr::null(), |d| d.as_ptr() as *const c_void);
            (self.gl.TexImage2D)(GL_TEXTURE_2D, 0, internal, width as GLsizei, height as GLsizei, 0, fmt, ty, ptr);
        }
        let id = TextureId(self.next_tex);
        self.next_tex += 1;
        self.textures.insert(id, GlTexture { handle, width, height, format, external: false });
        Ok(id)
    }

    fn update_texture(&mut self, id: TextureId, x: u32, y: u32, width: u32, height: u32, data: &[u8]) -> Result<(), String> {
        let tex = self.textures.get(&id).ok_or_else(|| format!("unknown texture {id:?}"))?;
        let (_, fmt, ty) = gl_format(tex.format);
        self.ctx.make_current()?;
        unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex.handle);
            (self.gl.TexSubImage2D)(
                GL_TEXTURE_2D,
                0,
                x as GLint,
                y as GLint,
                width as GLsizei,
                height as GLsizei,
                fmt,
                ty,
                data.as_ptr() as *const c_void,
            );
        }
        Ok(())
    }

    fn clear_texture(&mut self, id: TextureId) -> Result<(), String> {
        let tex = self.textures.get(&id).ok_or_else(|| format!("unknown texture {id:?}"))?;
        let zeros = vec![0u8; tex.width as usize * tex.height as usize * tex.format.bytes_per_pixel()];
        self.update_texture(id, 0, 0, tex.width, tex.height, &zeros)
    }

    fn destroy_texture(&mut self, id: TextureId) {
        if let Some(tex) = self.textures.remove(&id)
            && !tex.external
        {
            let _ = self.ctx.make_current();
            unsafe { (self.gl.DeleteTextures)(1, &tex.handle) };
        }
    }

    fn create_target(&mut self, width: u32, height: u32) -> Result<TargetId, String> {
        let tex_id = self.create_texture(width.max(1), height.max(1), TextureFormat::Rgba8, TextureFilter::Linear, None)?;
        let tex_handle = self.textures[&tex_id].handle;
        let mut fbo: GLuint = 0;
        let status = unsafe {
            (self.gl.GenFramebuffers)(1, &mut fbo);
            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
            (self.gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_handle, 0);
            let s = (self.gl.CheckFramebufferStatus)(GL_FRAMEBUFFER);
            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
            s
        };
        if status != GL_FRAMEBUFFER_COMPLETE {
            unsafe { (self.gl.DeleteFramebuffers)(1, &fbo) };
            self.destroy_texture(tex_id);
            return Err(format!("incomplete framebuffer (status=0x{status:x})"));
        }
        let id = TargetId(self.next_target);
        self.next_target += 1;
        self.targets.insert(id, GlTarget { fbo, tex_id, width: width.max(1), height: height.max(1) });
        Ok(id)
    }

    fn target_texture(&self, id: TargetId) -> Option<TextureId> {
        self.targets.get(&id).map(|t| t.tex_id)
    }

    fn destroy_target(&mut self, id: TargetId) {
        if let Some(snap) = self.target_snapshots.remove(&id) {
            let _ = self.ctx.make_current();
            unsafe { (self.gl.DeleteFramebuffers)(1, &snap.fbo) };
        }
        if let Some(t) = self.targets.remove(&id) {
            let _ = self.ctx.make_current();
            unsafe { (self.gl.DeleteFramebuffers)(1, &t.fbo) };
            self.destroy_texture(t.tex_id);
        }
    }

    fn submit_frame(&mut self, frame: &Frame) -> Result<FrameStats, String> {
        let started = Instant::now();
        self.ctx.make_current()?;
        // Safely delete any shared GL textures retired by producer threads.
        let retired = platform::drain_retired_gl_textures();
        if !retired.is_empty() {
            unsafe { (self.gl.DeleteTextures)(retired.len() as GLsizei, retired.as_ptr()) };
        }

        // Upload spatial matrices (`4 × N` RGBA32F texture).
        let sp_count = frame.spatials.len().max(1);
        self.spatial_scratch.clear();
        self.spatial_scratch.reserve(sp_count * 16);
        if frame.spatials.is_empty() {
            self.spatial_scratch.extend_from_slice(&Mat4::IDENTITY.0);
        } else {
            for m in &frame.spatials {
                self.spatial_scratch.extend_from_slice(&m.0);
            }
        }
        unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, self.spatial_tex);
            (self.gl.TexImage2D)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA32F as GLint,
                4,
                sp_count as GLsizei,
                0,
                GL_RGBA,
                GL_FLOAT,
                self.spatial_scratch.as_ptr() as *const c_void,
            );
        }

        // Upload gradient stops (`2 × M` RGBA32F texture) only when gradients exist.
        if !frame.gradient_stops.is_empty() {
            self.stops_scratch.clear();
            self.stops_scratch.reserve(frame.gradient_stops.len() * 8);
            for s in &frame.gradient_stops {
                self.stops_scratch.extend_from_slice(&[s.pos, 0.0, 0.0, 0.0, s.color[0], s.color[1], s.color[2], s.color[3]]);
            }
            unsafe {
                (self.gl.BindTexture)(GL_TEXTURE_2D, self.stops_tex);
                (self.gl.TexImage2D)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA32F as GLint,
                    2,
                    frame.gradient_stops.len() as GLsizei,
                    0,
                    GL_RGBA,
                    GL_FLOAT,
                    self.stops_scratch.as_ptr() as *const c_void,
                );
            }
        }

        // Pack every instanced draw op across all passes into ONE contiguous
        // buffer and upload it to `instance_vbo` in a single `glBufferData`
        // call (avoids per-draw driver buffer allocations and pipeline stalls).
        self.instance_scratch.clear();
        self.op_offsets.clear();
        for pass in &frame.passes {
            for op in &pass.ops {
                let byte_offset = self.instance_scratch.len() * 4;
                self.op_offsets.push(byte_offset);
                match op {
                    DrawOp::Rects { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.rect);
                            self.instance_scratch.extend_from_slice(&i.radii);
                            self.instance_scratch.extend_from_slice(&i.color);
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.push(i.spatial_id as f32);
                        }
                    }
                    DrawOp::Borders { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.rect);
                            self.instance_scratch.extend_from_slice(&i.radii);
                            self.instance_scratch.extend_from_slice(&i.widths);
                            for c in &i.colors {
                                self.instance_scratch.extend_from_slice(c);
                            }
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.push(i.spatial_id as f32);
                        }
                    }
                    DrawOp::Shadows { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.box_rect);
                            self.instance_scratch.extend_from_slice(&i.radii);
                            self.instance_scratch.extend_from_slice(&i.params);
                            self.instance_scratch.extend_from_slice(&i.color);
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.push(i.spatial_id as f32);
                        }
                    }
                    DrawOp::Gradients { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.rect);
                            self.instance_scratch.extend_from_slice(&i.radii);
                            self.instance_scratch.extend_from_slice(&i.geom);
                            self.instance_scratch.extend_from_slice(&i.meta);
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.extend_from_slice(&[i.alpha, i.kind as f32, i.spatial_id as f32]);
                        }
                    }
                    DrawOp::Glyphs { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.rect);
                            self.instance_scratch.extend_from_slice(&i.uv);
                            self.instance_scratch.extend_from_slice(&i.color);
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.extend_from_slice(&[i.spatial_id as f32, i.is_color as f32]);
                        }
                    }
                    DrawOp::Images { instances: list, .. } => {
                        for i in list {
                            self.instance_scratch.extend_from_slice(&i.rect);
                            self.instance_scratch.extend_from_slice(&i.uv);
                            self.instance_scratch.extend_from_slice(&i.radii);
                            self.instance_scratch.extend_from_slice(&i.clip_rect);
                            self.instance_scratch.extend_from_slice(&i.clip_radii);
                            self.instance_scratch.extend_from_slice(&i.tint_color);
                            self.instance_scratch.extend_from_slice(&[i.alpha, i.spatial_id as f32, i.tint_mode as f32]);
                        }
                    }
                    DrawOp::YuvVideo { instance: i, .. } => {
                        self.instance_scratch.extend_from_slice(&i.rect);
                        self.instance_scratch.extend_from_slice(&i.uv);
                        self.instance_scratch.extend_from_slice(&i.radii);
                        self.instance_scratch.extend_from_slice(&i.clip_rect);
                        self.instance_scratch.extend_from_slice(&i.clip_radii);
                        self.instance_scratch.extend_from_slice(&[i.alpha, i.spatial_id as f32, i.color_space as f32]);
                    }
                    DrawOp::BackdropBlur { .. } | DrawOp::CompositeTarget { .. } => {}
                }
            }
        }
        if !self.instance_scratch.is_empty() {
            unsafe {
                (self.gl.BindBuffer)(GL_ARRAY_BUFFER, self.instance_vbo);
                (self.gl.BufferData)(
                    GL_ARRAY_BUFFER,
                    (self.instance_scratch.len() * 4) as GLsizeiptr,
                    self.instance_scratch.as_ptr() as *const c_void,
                    GL_STREAM_DRAW,
                );
            }
        }

        let mut draw_calls = 0u32;
        let mut instances = 0u32;
        let mut op_idx = 0usize;

        for pass in &frame.passes {
            let (fbo, tw, th) = match pass.target {
                PassTarget::Surface => (self.bind_surface_fbo(), pass.width.max(1), pass.height.max(1)),
                PassTarget::Offscreen(tid) => {
                    let t = self.targets.get(&tid).ok_or_else(|| format!("unknown target {tid:?}"))?;
                    (t.fbo, t.width, t.height)
                }
            };
            let proj = Mat4::ortho_top_left(tw as f32, th as f32);

            unsafe {
                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
                (self.gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
                (self.gl.Disable)(GL_SCISSOR_TEST);
                if let LoadOp::Clear(c) = pass.load {
                    let p = c.premul();
                    (self.gl.ClearColor)(p[0], p[1], p[2], p[3]);
                    (self.gl.Clear)(GL_COLOR_BUFFER_BIT);
                }
                (self.gl.Enable)(GL_BLEND);
                (self.gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            }

            for op in &pass.ops {
                let base_offset = self.op_offsets[op_idx];
                op_idx += 1;
                match op {
                    DrawOp::Rects { scissor, instances: list } if !list.is_empty() => {
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(self.programs.rect.id);
                            self.set_common_uniforms(&self.programs.rect, &proj, tw, th);
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 1]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::Borders { scissor, instances: list } if !list.is_empty() => {
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(self.programs.border.id);
                            self.set_common_uniforms(&self.programs.border, &proj, tw, th);
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 4, 4, 4, 4, 1]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::Shadows { scissor, instances: list } if !list.is_empty() => {
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(self.programs.shadow.id);
                            self.set_common_uniforms(&self.programs.shadow, &proj, tw, th);
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 4, 1]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::Gradients { scissor, instances: list } if !list.is_empty() => {
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(self.programs.gradient.base.id);
                            self.set_common_uniforms(&self.programs.gradient.base, &proj, tw, th);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 1);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, self.stops_tex);
                            (self.gl.Uniform1i)(self.programs.gradient.u_stops, 1);
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 4, 3]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::Glyphs { scissor, atlas, nearest, instances: list, .. } if !list.is_empty() => {
                        let Some(tex) = self.textures.get(atlas) else { continue };
                        let tex_handle = tex.handle;
                        let filt = if *nearest { GL_NEAREST } else { GL_LINEAR };
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(self.programs.glyph.base.id);
                            self.set_common_uniforms(&self.programs.glyph.base, &proj, tw, th);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 1);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, tex_handle);
                            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filt);
                            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filt);
                            (self.gl.Uniform1i)(self.programs.glyph.u_atlas, 1);
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 2]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::Images { scissor, texture, mask_texture, nearest, instances: list } if !list.is_empty() => {
                        let Some(tex) = self.textures.get(texture) else { continue };
                        let tex_handle = tex.handle;
                        let mask_info = mask_texture.and_then(|(mt, mr)| self.textures.get(&mt).map(|t| (t.handle, mr)));
                        let filt = if *nearest { GL_NEAREST } else { GL_LINEAR };
                        let ip = &self.programs.image;
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(ip.base.id);
                            self.set_common_uniforms(&ip.base, &proj, tw, th);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 1);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, tex_handle);
                            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filt);
                            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filt);
                            (self.gl.Uniform1i)(ip.u_tex, 1);
                            if let Some((mh, mr)) = mask_info {
                                (self.gl.ActiveTexture)(GL_TEXTURE0 + 2);
                                (self.gl.BindTexture)(GL_TEXTURE_2D, mh);
                                (self.gl.Uniform1i)(ip.u_mask, 2);
                                (self.gl.Uniform1i)(ip.u_has_mask, 1);
                                (self.gl.Uniform4f)(ip.u_mask_rect, mr[0], mr[1], mr[2], mr[3]);
                            } else {
                                (self.gl.Uniform1i)(ip.u_has_mask, 0);
                            }
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 4, 3]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, list.len() as GLsizei);
                        }
                        draw_calls += 1;
                        instances += list.len() as u32;
                    }
                    DrawOp::YuvVideo { scissor, y, u, v, is_nv12, .. } => {
                        let (Some(yt), Some(ut), Some(vt)) = (self.textures.get(y), self.textures.get(u), self.textures.get(v)) else {
                            continue;
                        };
                        let (yh, uh, vh) = (yt.handle, ut.handle, vt.handle);
                        let yp = &self.programs.yuv;
                        unsafe {
                            self.apply_scissor(*scissor, th);
                            (self.gl.UseProgram)(yp.base.id);
                            self.set_common_uniforms(&yp.base, &proj, tw, th);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 1);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, yh);
                            (self.gl.Uniform1i)(yp.u_y, 1);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 2);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, uh);
                            (self.gl.Uniform1i)(yp.u_u, 2);
                            (self.gl.ActiveTexture)(GL_TEXTURE0 + 3);
                            (self.gl.BindTexture)(GL_TEXTURE_2D, vh);
                            (self.gl.Uniform1i)(yp.u_v, 3);
                            (self.gl.Uniform1i)(yp.u_is_nv12, if *is_nv12 { 1 } else { 0 });
                            self.bind_instance_attribs(base_offset, &[4, 4, 4, 4, 4, 3]);
                            (self.gl.DrawArraysInstanced)(GL_TRIANGLES, 0, 6, 1);
                        }
                        draw_calls += 1;
                        instances += 1;
                    }
                    DrawOp::BackdropBlur { scissor, rect, sigma, color_matrix, radii } => {
                        let has_blur = *sigma > 0.25;
                        if (!has_blur && color_matrix.is_none()) || scissor.is_empty() {
                            continue;
                        }
                        let x0 = (rect[0].floor() as i32).max(scissor.x).max(0);
                        let y0 = (rect[1].floor() as i32).max(scissor.y).max(0);
                        let x1 = ((rect[0] + rect[2]).ceil() as i32).min(scissor.x + scissor.w).min(tw as i32);
                        let y1 = ((rect[1] + rect[3]).ceil() as i32).min(scissor.y + scissor.h).min(th as i32);
                        if x0 >= x1 || y0 >= y1 {
                            continue;
                        }
                        // The backdrop is the box's own part of the target, its
                        // edges mirrored for the blur (Filter Effects 2, 3):
                        // nothing from outside the box is blurred in.
                        let mx0 = (rect[0].floor() as i32).max(0);
                        let my0 = (rect[1].floor() as i32).max(0);
                        let mx1 = ((rect[0] + rect[2]).ceil() as i32).min(tw as i32);
                        let my1 = ((rect[1] + rect[3]).ceil() as i32).min(th as i32);
                        let (mw, mh) = ((mx1 - mx0).max(1) as u32, (my1 - my0).max(1) as u32);
                        let step = if has_blur && *sigma >= 10.0 && mw >= 32 && mh >= 32 {
                            4
                        } else if has_blur && *sigma >= 5.0 && mw >= 16 && mh >= 16 {
                            2
                        } else {
                            1
                        };
                        let (bw, bh) = (mw.div_ceil(step).max(1), mh.div_ceil(step).max(1));
                        let (ta, tb) = self.ensure_blur_targets(bw, bh)?;
                        let (fbo_a, tex_a) = (self.targets[&ta].fbo, self.textures[&self.targets[&ta].tex_id].handle);
                        let (fbo_b, tex_b) = (self.targets[&tb].fbo, self.textures[&self.targets[&tb].tex_id].handle);
                        let has_radii = radii.iter().any(|&r| r > 0.0);
                        let has_partial_opacity = color_matrix.is_some_and(|(_, op)| op < 0.999);
                        let bd_filter = LayerFilter { color_matrix: *color_matrix, ..Default::default() };
                        unsafe {
                            (self.gl.Disable)(GL_SCISSOR_TEST);
                            (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, fbo);
                            (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, fbo_a);
                            let gl_sy0 = th as i32 - my1;
                            let gl_sy1 = th as i32 - my0;
                            (self.gl.BlitFramebuffer)(
                                mx0, gl_sy0, mx1, gl_sy1,
                                0, 0, bw as GLint, bh as GLint,
                                GL_COLOR_BUFFER_BIT,
                                if step == 1 && !has_blur { GL_NEAREST as GLenum } else { GL_LINEAR as GLenum },
                            );
                            if has_blur {
                                for t in [tex_a, tex_b] {
                                    (self.gl.BindTexture)(GL_TEXTURE_2D, t);
                                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_MIRRORED_REPEAT);
                                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_MIRRORED_REPEAT);
                                }
                                self.run_blur_pass(tex_a, fbo_b, tex_b, fbo_a, bw, bh, *sigma / step as f32);
                                for t in [tex_a, tex_b] {
                                    (self.gl.BindTexture)(GL_TEXTURE_2D, t);
                                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                                }
                            }
                            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
                            (self.gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
                            self.apply_scissor(ScissorRect::new(x0, y0, x1 - x0, y1 - y0), th);
                            if has_radii || has_partial_opacity {
                                (self.gl.Enable)(GL_BLEND);
                                (self.gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
                            } else {
                                (self.gl.Disable)(GL_BLEND);
                            }
                            self.draw_composite_quad(
                                tex_a,
                                &proj,
                                tw,
                                th,
                                [mx0 as f32, my0 as f32, mw as f32, mh as f32],
                                &Mat4::IDENTITY,
                                &bd_filter,
                                false,
                                [0.0; 4],
                                if has_radii { *rect } else { [-1e6, -1e6, 2e6, 2e6] },
                                *radii,
                                None,
                            );
                            (self.gl.Enable)(GL_BLEND);
                            (self.gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
                        }
                        draw_calls += if has_blur { 3 } else { 1 };
                        instances += 1;
                    }
                    DrawOp::CompositeTarget { scissor, source, source_size, source_origin, transform, filter, clip } => {
                        let Some(src_t) = self.targets.get(source) else { continue };
                        let src_fbo = src_t.fbo;
                        let src_tex_handle = self.textures[&src_t.tex_id].handle;
                        let (sw, sh) = (source_size.0.max(1), source_size.1.max(1));

                        if let Some((dx, dy, blur, col)) = filter.drop_shadow
                            && col.a > 0.0
                        {
                            let shadow_tex = if blur > 0.25 {
                                draw_calls += 2;
                                self.blur_target_with_downsample(src_fbo, src_tex_handle, sw, sh, blur)?
                            } else {
                                src_tex_handle
                            };
                            let shifted = transform.mul(Mat4::translation(dx, dy, 0.0));
                            unsafe {
                                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
                                (self.gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
                                self.apply_scissor(*scissor, th);
                                self.draw_composite_quad(
                                    shadow_tex,
                                    &proj,
                                    tw,
                                    th,
                                    [source_origin[0], source_origin[1], sw as f32, sh as f32],
                                    &shifted,
                                    &LayerFilter::default(),
                                    true,
                                    crate::scene::Color::rgba(col.r, col.g, col.b, (col.a * filter.opacity).clamp(0.0, 1.0)).premul(),
                                    clip.rect,
                                    clip.radii,
                                    None,
                                );
                            }
                            draw_calls += 1;
                        }

                        let draw_tex = if filter.blur_sigma > 0.25 {
                            draw_calls += 2;
                            self.blur_target_with_downsample(src_fbo, src_tex_handle, sw, sh, filter.blur_sigma)?
                        } else {
                            src_tex_handle
                        };

                        if filter.blend_mode != BlendMode::Normal {
                            let x0 = scissor.x.clamp(0, tw as i32);
                            let y0 = scissor.y.clamp(0, th as i32);
                            let x1 = scissor.x.saturating_add(scissor.w).clamp(x0, tw as i32);
                            let y1 = scissor.y.saturating_add(scissor.h).clamp(y0, th as i32);
                            if x1 > x0 && y1 > y0 {
                                let bw = (x1 - x0) as u32;
                                let bh = (y1 - y0) as u32;
                                let dst_tid = self.ensure_blend_backdrop(bw, bh)?;
                                let dst_fbo = self.targets[&dst_tid].fbo;
                                let dst_tex = self.textures[&self.targets[&dst_tid].tex_id].handle;
                                unsafe {
                                    (self.gl.Disable)(GL_SCISSOR_TEST);
                                    (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, fbo);
                                    (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, dst_fbo);
                                    let gl_sy0 = th as i32 - y1;
                                    let gl_sy1 = th as i32 - y0;
                                    (self.gl.BlitFramebuffer)(
                                        x0, gl_sy0, x1, gl_sy1,
                                        0, 0, bw as GLint, bh as GLint,
                                        GL_COLOR_BUFFER_BIT,
                                        GL_NEAREST as GLenum,
                                    );
                                    (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
                                    (self.gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
                                    self.apply_scissor(*scissor, th);
                                    (self.gl.Disable)(GL_BLEND);
                                    self.draw_composite_quad(
                                        draw_tex,
                                        &proj,
                                        tw,
                                        th,
                                        [source_origin[0], source_origin[1], sw as f32, sh as f32],
                                        transform,
                                        filter,
                                        false,
                                        [0.0; 4],
                                        clip.rect,
                                        clip.radii,
                                        Some((dst_tex, [x0 as f32, y0 as f32, bw as f32, bh as f32])),
                                    );
                                    (self.gl.Enable)(GL_BLEND);
                                    (self.gl.BlendFunc)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
                                }
                                draw_calls += 1;
                                instances += 1;
                            }
                        } else {
                            unsafe {
                                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
                                (self.gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
                                self.apply_scissor(*scissor, th);
                                self.draw_composite_quad(
                                    draw_tex,
                                    &proj,
                                    tw,
                                    th,
                                    [source_origin[0], source_origin[1], sw as f32, sh as f32],
                                    transform,
                                    filter,
                                    false,
                                    [0.0; 4],
                                    clip.rect,
                                    clip.radii,
                                    None,
                                );
                            }
                            draw_calls += 1;
                            instances += 1;
                        }
                    }
                    _ => {}
                }
            }
        }

        unsafe { (self.gl.Disable)(GL_SCISSOR_TEST) };

        if self.check_errors {
            let err = unsafe { (self.gl.GetError)() };
            if err != GL_NO_ERROR {
                return Err(format!("OpenGL error after submit_frame: 0x{err:x}"));
            }
        }

        Ok(FrameStats {
            passes: frame.passes.len() as u32,
            draw_calls,
            instances,
            texture_uploads: 0,
            upload_bytes: 0,
            submit_us: started.elapsed().as_micros() as u64,
        })
    }

    fn present(&mut self) -> Result<(), String> {
        self.ctx.make_current()?;
        self.ctx.swap_buffers()
    }

    fn readback_rgba(&mut self, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let fbo = self.bind_surface_fbo();
        self.readback_fbo(fbo, width, height)
    }

    fn readback_target(&mut self, target: TargetId, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let fbo = self.targets.get(&target).ok_or_else(|| format!("unknown target {target:?}"))?.fbo;
        self.readback_fbo(fbo, width, height)
    }

    fn register_as_share_anchor(&self) {
        self.ctx.register_as_share_anchor();
    }

    fn is_shared(&self) -> bool {
        self.ctx.is_shared()
    }

    fn import_external_texture(&mut self, ext: &ExternalTexture) -> Result<TextureId, String> {
        let id = TextureId(self.next_tex);
        self.next_tex += 1;
        self.textures.insert(
            id,
            GlTexture {
                handle: ext.handle as GLuint,
                width: ext.width,
                height: ext.height,
                format: TextureFormat::Rgba8,
                external: true,
            },
        );
        Ok(id)
    }

    fn update_external_texture(&mut self, id: TextureId, ext: &ExternalTexture) -> Result<(), String> {
        let tex = self.textures.get_mut(&id).ok_or_else(|| format!("unknown texture {id:?}"))?;
        tex.handle = ext.handle as GLuint;
        tex.width = ext.width;
        tex.height = ext.height;
        tex.external = true;
        Ok(())
    }

    fn supports_dmabuf_import(&self) -> bool {
        self.ctx.supports_dmabuf_import()
    }

    fn import_dmabuf_plane(&mut self, target: Option<TextureId>, plane: crate::backend::DmaBufPlane) -> Result<TextureId, String> {
        self.ctx.make_current()?;
        let (id, handle) = if let Some(tid) = target {
            let tex = self.textures.get(&tid).ok_or_else(|| format!("unknown texture {tid:?}"))?;
            (tid, tex.handle)
        } else {
            let mut handle: GLuint = 0;
            unsafe {
                (self.gl.GenTextures)(1, &mut handle);
                (self.gl.BindTexture)(GL_TEXTURE_2D, handle);
                (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }
            let id = TextureId(self.next_tex);
            self.next_tex += 1;
            self.textures.insert(
                id,
                GlTexture { handle, width: plane.width, height: plane.height, format: TextureFormat::Rgba8, external: false },
            );
            (id, handle)
        };
        unsafe { (self.gl.BindTexture)(GL_TEXTURE_2D, handle) };
        if let Err(e) = self.ctx.import_dmabuf_to_gl_texture(plane, handle) {
            if target.is_none() {
                self.destroy_texture(id);
            }
            return Err(e);
        }
        if let Some(tex) = self.textures.get_mut(&id) {
            tex.width = plane.width;
            tex.height = plane.height;
        }
        Ok(id)
    }

    fn snapshot_target_external(&mut self, target: TargetId, width: u32, height: u32) -> Option<ExternalTexture> {
        if !self.ctx.is_shared() {
            return None;
        }
        let src_fbo = self.targets.get(&target)?.fbo;
        let (w, h) = (width.max(1), height.max(1));
        self.ctx.make_current().ok()?;

        let need_alloc = self.target_snapshots.get(&target).is_none_or(|s| s.width != w || s.height != h);
        if need_alloc {
            if let Some(old) = self.target_snapshots.remove(&target) {
                unsafe { (self.gl.DeleteFramebuffers)(1, &old.fbo) };
            }
            let mut fbo = 0;
            let mut tids = [0u32; 2];
            unsafe {
                (self.gl.GenFramebuffers)(1, &mut fbo);
                (self.gl.GenTextures)(2, tids.as_mut_ptr());
                for &t in &tids {
                    (self.gl.BindTexture)(GL_TEXTURE_2D, t);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                    (self.gl.TexImage2D)(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as GLint,
                        w as GLsizei,
                        h as GLsizei,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        core::ptr::null(),
                    );
                }
            }
            self.target_snapshots.insert(
                target,
                TargetSnapshotSlot {
                    fbo,
                    textures: [Arc::new(SharedGlTexGuard::new(tids[0])), Arc::new(SharedGlTexGuard::new(tids[1]))],
                    width: w,
                    height: h,
                    next_idx: 0,
                    generation: 0,
                },
            );
        }

        let slot = self.target_snapshots.get_mut(&target)?;
        let idx = slot.next_idx;
        slot.next_idx ^= 1;
        slot.generation = slot.generation.wrapping_add(1);
        let guard = slot.textures[idx].clone();
        let dst_tex = guard.gl_id();
        let dst_fbo = slot.fbo;
        let generation = slot.generation;

        unsafe {
            (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, dst_fbo);
            (self.gl.FramebufferTexture2D)(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst_tex, 0);
            (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, src_fbo);
            (self.gl.Disable)(GL_SCISSOR_TEST);
            (self.gl.BlitFramebuffer)(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_COLOR_BUFFER_BIT,
                GL_NEAREST as GLenum,
            );
            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
            (self.gl.Finish)();
        }
        Some(ExternalTexture::new(dst_tex as u64, w, h, true, generation, guard))
    }
}

impl GlBackend {
    fn readback_fbo(&self, fbo: GLuint, width: u32, height: u32) -> Result<Vec<u8>, String> {
        self.ctx.make_current()?;
        let (w, h) = (width.max(1) as usize, height.max(1) as usize);
        let mut flipped = vec![0u8; w * h * 4];
        unsafe {
            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
            (self.gl.Finish)();
            (self.gl.ReadPixels)(0, 0, w as GLsizei, h as GLsizei, GL_RGBA, GL_UNSIGNED_BYTE, flipped.as_mut_ptr() as *mut c_void);
        }
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let (src_px, _) = flipped[(h - 1 - y) * w * 4..(h - y) * w * 4].as_chunks::<4>();
            let (dst_px, _) = out[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>();
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                let a = s[3];
                if a == 255 || a == 0 {
                    *d = *s;
                } else {
                    let inv = 255.0 / a as f32;
                    d[0] = (s[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    d[1] = (s[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    d[2] = (s[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
                    d[3] = a;
                }
            }
        }
        Ok(out)
    }
}

impl Drop for GlBackend {
    fn drop(&mut self) {
        let _ = self.ctx.make_current();
        if let Some(t) = self.headless_target.take() {
            self.destroy_target(t);
        }
        if let Some((a, b, _, _)) = self.blur_targets.take() {
            self.destroy_target(a);
            self.destroy_target(b);
        }
        let target_ids: Vec<TargetId> = self.targets.keys().copied().collect();
        for id in target_ids {
            self.destroy_target(id);
        }
        for (_, snap) in self.target_snapshots.drain() {
            unsafe { (self.gl.DeleteFramebuffers)(1, &snap.fbo) };
        }
        let tex_ids: Vec<TextureId> = self.textures.keys().copied().collect();
        for id in tex_ids {
            self.destroy_texture(id);
        }
        unsafe {
            (self.gl.DeleteTextures)(1, &self.spatial_tex);
            (self.gl.DeleteTextures)(1, &self.stops_tex);
            (self.gl.DeleteBuffers)(1, &self.quad_vbo);
            (self.gl.DeleteBuffers)(1, &self.instance_vbo);
            (self.gl.DeleteVertexArrays)(1, &self.vao);
            for p in [
                self.programs.rect.id,
                self.programs.border.id,
                self.programs.shadow.id,
                self.programs.gradient.base.id,
                self.programs.glyph.base.id,
                self.programs.image.base.id,
                self.programs.yuv.base.id,
                self.programs.blur.id,
                self.programs.composite.id,
            ] {
                (self.gl.DeleteProgram)(p);
            }
        }
    }
}

fn gl_format(format: TextureFormat) -> (GLint, GLenum, GLenum) {
    match format {
        TextureFormat::R8 => (GL_R8 as GLint, GL_RED, GL_UNSIGNED_BYTE),
        TextureFormat::Rg8 => (GL_RG8 as GLint, GL_RG, GL_UNSIGNED_BYTE),
        TextureFormat::Rgba8 => (GL_RGBA8 as GLint, GL_RGBA, GL_UNSIGNED_BYTE),
        TextureFormat::Rgba32f => (GL_RGBA32F as GLint, GL_RGBA, GL_FLOAT),
    }
}

unsafe fn uniform(gl: &Gl, prog: GLuint, name: &CStr) -> GLint {
    unsafe { (gl.GetUniformLocation)(prog, name.as_ptr() as *const GLchar) }
}

unsafe fn common_prog(gl: &Gl, id: GLuint) -> CommonProg {
    unsafe {
        CommonProg {
            id,
            u_proj: uniform(gl, id, c"u_proj"),
            u_viewport: uniform(gl, id, c"u_viewport"),
            u_spatials: uniform(gl, id, c"u_spatials"),
        }
    }
}

unsafe fn compile_shader(gl: &Gl, kind: GLenum, src: &str, label: &str) -> Result<GLuint, String> {
    unsafe {
        let s = (gl.CreateShader)(kind);
        let ptr = src.as_ptr() as *const GLchar;
        let len = src.len() as GLint;
        (gl.ShaderSource)(s, 1, &ptr, &len);
        (gl.CompileShader)(s);
        let mut ok: GLint = 0;
        (gl.GetShaderiv)(s, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log_len: GLint = 0;
            (gl.GetShaderiv)(s, GL_INFO_LOG_LENGTH, &mut log_len);
            let mut buf = vec![0u8; (log_len.max(1)) as usize];
            let mut written: GLsizei = 0;
            (gl.GetShaderInfoLog)(s, buf.len() as GLsizei, &mut written, buf.as_mut_ptr() as *mut c_char);
            (gl.DeleteShader)(s);
            let msg = String::from_utf8_lossy(&buf[..written.max(0) as usize]);
            return Err(format!("shader {label} compile error:\n{msg}"));
        }
        Ok(s)
    }
}

unsafe fn link_program(gl: &Gl, vs_src: &str, fs_src: &str, label: &str) -> Result<GLuint, String> {
    unsafe {
        let vs = compile_shader(gl, GL_VERTEX_SHADER, vs_src, &format!("{label}.vert"))?;
        let fs = match compile_shader(gl, GL_FRAGMENT_SHADER, fs_src, &format!("{label}.frag")) {
            Ok(f) => f,
            Err(e) => {
                (gl.DeleteShader)(vs);
                return Err(e);
            }
        };
        let prog = (gl.CreateProgram)();
        (gl.AttachShader)(prog, vs);
        (gl.AttachShader)(prog, fs);
        (gl.LinkProgram)(prog);
        (gl.DeleteShader)(vs);
        (gl.DeleteShader)(fs);
        let mut ok: GLint = 0;
        (gl.GetProgramiv)(prog, GL_LINK_STATUS, &mut ok);
        if ok == 0 {
            let mut log_len: GLint = 0;
            (gl.GetProgramiv)(prog, GL_INFO_LOG_LENGTH, &mut log_len);
            let mut buf = vec![0u8; (log_len.max(1)) as usize];
            let mut written: GLsizei = 0;
            (gl.GetProgramInfoLog)(prog, buf.len() as GLsizei, &mut written, buf.as_mut_ptr() as *mut c_char);
            (gl.DeleteProgram)(prog);
            let msg = String::from_utf8_lossy(&buf[..written.max(0) as usize]);
            return Err(format!("program {label} link error:\n{msg}"));
        }
        Ok(prog)
    }
}

unsafe fn compile_all(gl: &Gl, flavor: GlFlavor) -> Result<Programs, String> {
    let hdr = shaders::header(flavor);
    let build = |vs_body: &str, fs_body: &str, with_common_vs: bool, with_common_fs: bool, label: &str| -> Result<GLuint, String> {
        let mut vs = String::from(hdr);
        if with_common_vs {
            vs.push_str(shaders::VS_COMMON);
        }
        vs.push_str(vs_body);
        let mut fs = String::from(hdr);
        if with_common_fs {
            fs.push_str(shaders::FS_COMMON);
        }
        fs.push_str(fs_body);
        unsafe { link_program(gl, &vs, &fs, label) }
    };

    unsafe {
        let rect = common_prog(gl, build(shaders::RECT_VS, shaders::RECT_FS, true, true, "rect")?);
        let border = common_prog(gl, build(shaders::BORDER_VS, shaders::BORDER_FS, true, true, "border")?);
        let shadow = common_prog(gl, build(shaders::SHADOW_VS, shaders::SHADOW_FS, true, true, "shadow")?);
        let grad_id = build(shaders::GRADIENT_VS, shaders::GRADIENT_FS, true, true, "gradient")?;
        let gradient = GradientProg { base: common_prog(gl, grad_id), u_stops: uniform(gl, grad_id, c"u_stops") };
        let glyph_id = build(shaders::GLYPH_VS, shaders::GLYPH_FS, true, true, "glyph")?;
        let glyph = GlyphProg { base: common_prog(gl, glyph_id), u_atlas: uniform(gl, glyph_id, c"u_atlas") };
        let img_id = build(shaders::IMAGE_VS, shaders::IMAGE_FS, true, true, "image")?;
        let image = ImageProg {
            base: common_prog(gl, img_id),
            u_tex: uniform(gl, img_id, c"u_tex"),
            u_mask: uniform(gl, img_id, c"u_mask"),
            u_has_mask: uniform(gl, img_id, c"u_has_mask"),
            u_mask_rect: uniform(gl, img_id, c"u_mask_rect"),
        };
        let yuv_id = build(shaders::YUV_VS, shaders::YUV_FS, true, true, "yuv")?;
        let yuv = YuvProg {
            base: common_prog(gl, yuv_id),
            u_y: uniform(gl, yuv_id, c"u_y"),
            u_u: uniform(gl, yuv_id, c"u_u"),
            u_v: uniform(gl, yuv_id, c"u_v"),
            u_is_nv12: uniform(gl, yuv_id, c"u_is_nv12"),
        };
        let blur_id = build(shaders::BLUR_VS, shaders::BLUR_FS, false, false, "blur")?;
        let blur = BlurProg {
            id: blur_id,
            u_tex: uniform(gl, blur_id, c"u_tex"),
            u_dir: uniform(gl, blur_id, c"u_dir"),
            u_sigma: uniform(gl, blur_id, c"u_sigma"),
        };
        let comp_id = build(shaders::COMPOSITE_VS, shaders::COMPOSITE_FS, false, true, "composite")?;
        let composite = CompositeProg {
            id: comp_id,
            u_proj: uniform(gl, comp_id, c"u_proj"),
            u_transform: uniform(gl, comp_id, c"u_transform"),
            u_rect: uniform(gl, comp_id, c"u_rect"),
            u_viewport: uniform(gl, comp_id, c"u_viewport"),
            u_clip_rect: uniform(gl, comp_id, c"u_clip_rect"),
            u_clip_radii: uniform(gl, comp_id, c"u_clip_radii"),
            u_shadow_mode: uniform(gl, comp_id, c"u_shadow_mode"),
            u_shadow_color: uniform(gl, comp_id, c"u_shadow_color"),
            u_has_matrix: uniform(gl, comp_id, c"u_has_matrix"),
            u_mat_r: uniform(gl, comp_id, c"u_mat_r"),
            u_mat_g: uniform(gl, comp_id, c"u_mat_g"),
            u_mat_b: uniform(gl, comp_id, c"u_mat_b"),
            u_opacity: uniform(gl, comp_id, c"u_opacity"),
            u_tex: uniform(gl, comp_id, c"u_tex"),
            u_dst: uniform(gl, comp_id, c"u_dst"),
            u_mask: uniform(gl, comp_id, c"u_mask"),
            u_has_mask: uniform(gl, comp_id, c"u_has_mask"),
            u_blend_mode: uniform(gl, comp_id, c"u_blend_mode"),
            u_dst_rect: uniform(gl, comp_id, c"u_dst_rect"),
        };
        Ok(Programs { rect, border, shadow, gradient, glyph, image, yuv, blur, composite })
    }
}
