//! GPU-accelerated 2D `<canvas>` fast path backed by a shared per-thread
//! headless [`slop_gpu::GpuRenderer`] and per-canvas offscreen FBOs (`TargetId`).
//!
//! Hot-path 2D canvas operations (`clearRect`, `fillRect` with solid colours /
//! gradients, `strokeRect`, and `drawImage`) are batched on the GPU and rendered
//! in a single instanced render pass into the canvas's offscreen FBO. When CPU
//! pixel access (`getImageData`, `toDataURL`, `take_canvases`) or an unsupported
//! complex path/blend/clip op occurs, the FBO is flushed and read back
//! seamlessly into `Canvas2D::image`.
//!
//! Respects `SLOP_NO_GPU=1` so software-only runs keep pure CPU rasterization.

use slop_gfx::{FontKind, PlacedGlyphKind, TextRenderer, load_system_font};
use slop_gpu::{
    Color, Frame, GlyphInstance, GlyphKey, GpuRenderer, GradientInstance, GradientKind, GradientStop, ImageInstance, LoadOp, Mat4, PassTarget,
    RenderPass, RoundedClip, ScissorRect, ShadowInstance, SpatialId, TargetId, TextureKey, rect_instance,
};
use slop_image::Image;
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// Lazily initialised headless GPU renderer shared by all 2D canvases on
    /// this thread (e.g. one per script thread). `None` = not probed yet;
    /// `Some(None)` = disabled (`SLOP_NO_GPU`) or unavailable; `Some(Some(_))` = active.
    static ENGINE: RefCell<Option<Option<GpuRenderer>>> = const { RefCell::new(None) };
    static CANVAS_FONTS: RefCell<Option<[Option<TextRenderer>; 3]>> = const { RefCell::new(None) };
    static NEXT_SEED_ID: RefCell<u64> = const { RefCell::new(1) };
}

fn with_canvas_font<R>(bold: bool, mono: bool, f: impl FnOnce(&mut TextRenderer) -> R) -> Option<R> {
    CANVAS_FONTS
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            let fonts = slot.get_or_insert_with(|| {
                [
                    load_system_font(FontKind::Regular).map(TextRenderer::new),
                    load_system_font(FontKind::Bold).map(TextRenderer::new),
                    load_system_font(FontKind::Monospace).map(TextRenderer::new),
                ]
            });
            let pick = if mono { 2 } else if bold { 1 } else { 0 };
            let tr = if fonts[pick].is_some() { fonts[pick].as_mut() } else { fonts[0].as_mut() };
            tr.map(f)
        })
        .ok()
        .flatten()
}

/// True if at least one system font is available for GPU 2D `<canvas>` `fillText`.
pub fn has_canvas_font() -> bool {
    with_canvas_font(false, false, |_| ()).is_some()
}

fn with_engine<R>(f: impl FnOnce(&mut GpuRenderer) -> R) -> Option<R> {
    ENGINE
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(GpuRenderer::new_shared_headless(1, 1).ok());
            }
            slot.as_mut().and_then(|opt| opt.as_mut().map(f))
        })
        .ok()
        .flatten()
}

/// Disable the thread-local headless GPU renderer on the current thread so
/// 2D `<canvas>` / `OffscreenCanvas` stays on CPU rasterization without
/// creating per-thread EGL/GL contexts (e.g. on worker threads, where 2D
/// canvases cannot zero-copy export to the window compositor and always
/// read back CPU pixels for `transferToImageBitmap` / `postMessage`).
pub fn disable_on_current_thread() {
    let _ = ENGINE.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(None);
        }
    });
}

/// Explicitly drop the thread-local headless GPU renderer on the current
/// thread before thread exit, avoiding EGL/GL driver calls during late TLS
/// destruction or concurrent process `atexit` teardown.
pub fn shutdown_thread() {
    let _ = ENGINE.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(None);
        }
    });
}

/// True if a headless GPU renderer can be used for 2D `<canvas>` acceleration.
pub fn gpu_available() -> bool {
    if GpuRenderer::disabled_by_env() {
        return false;
    }
    with_engine(|_| ()).is_some()
}

/// Owned offscreen GPU FBO handle for one 2D `<canvas>`.
pub struct GpuCanvasSurface {
    target: TargetId,
    width: u32,
    height: u32,
}

impl GpuCanvasSurface {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 || GpuRenderer::disabled_by_env() {
            return None;
        }
        let target = with_engine(|gpu| gpu.create_target(width, height).ok()).flatten()?;
        Some(Self { target, width, height })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

impl Drop for GpuCanvasSurface {
    fn drop(&mut self) {
        let tid = self.target;
        let _ = ENGINE.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && let Some(Some(gpu)) = slot.as_mut()
            {
                gpu.destroy_target(tid);
            }
        });
    }
}

/// Batched GPU-eligible 2D canvas draw operation.
pub enum GpuCanvasOp {
    Rect {
        rect: [f32; 4],
        radii: [f32; 4],
        color: [f32; 4],
        transform: [f32; 6],
        clip: RoundedClip,
    },
    Shadow {
        rect: [f32; 4],
        radii: [f32; 4],
        offset: [f32; 2],
        blur_sigma: f32,
        color: [f32; 4],
        transform: [f32; 6],
        clip: RoundedClip,
    },
    Gradient {
        rect: [f32; 4],
        radii: [f32; 4],
        kind: GradientKind,
        geom: [f32; 4],
        line_len: f32,
        /// Premultiplied stops `(pos_px, [r*a, g*a, b*a, a])`.
        stops: Vec<(f32, [f32; 4])>,
        alpha: f32,
        transform: [f32; 6],
        clip: RoundedClip,
    },
    Image {
        rect: [f32; 4],
        uv: [f32; 4],
        image: Rc<Image>,
        alpha: f32,
        nearest: bool,
        transform: [f32; 6],
        clip: RoundedClip,
    },
    Text {
        text: String,
        /// Baseline pen origin in local coordinates (before `transform`).
        x: f32,
        y: f32,
        size: f32,
        bold: bool,
        mono: bool,
        /// Straight RGBA color (alpha already multiplied by `globalAlpha`).
        color: [f32; 4],
        /// Full local->device transform (including any `maxWidth` horizontal squeeze).
        transform: [f32; 6],
        clip: RoundedClip,
    },
}

fn mat4_from_2d(t: [f32; 6]) -> Mat4 {
    let [a, b, c, d, e, f] = t;
    Mat4([
        a, b, 0.0, 0.0,
        c, d, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        e, f, 0.0, 1.0,
    ])
}

fn is_identity(t: [f32; 6]) -> bool {
    t == [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
}

/// Fast content fingerprint for caching an `Rc<Image>` texture across repeated
/// `drawImage` calls without risking stale pointer-reuse hits.
fn image_fingerprint(img: &Image) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (img.rgba.len() as u64);
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let n = img.rgba.len();
    if n <= 48 {
        mix(&mut h, &img.rgba);
    } else {
        mix(&mut h, &img.rgba[..16]);
        let mid = n / 2;
        mix(&mut h, &img.rgba[mid - 8..mid + 8]);
        mix(&mut h, &img.rgba[n - 16..]);
    }
    h
}

/// Flush queued `ops` onto `surface`'s offscreen FBO.
///
/// - If `clear_first` is true, starts the pass with `LoadOp::Clear(TRANSPARENT)`.
/// - Else if `seed_cpu_rgba` is `Some(rgba)`, clears the FBO and blits `rgba`
///   before executing `ops` (used when CPU previously drew into `Canvas2D::image`).
/// - Else uses `LoadOp::Load` to draw incrementally on top of existing GPU pixels.
pub fn flush_ops(
    surface: &GpuCanvasSurface,
    clear_first: bool,
    seed_cpu_rgba: Option<&[u8]>,
    ops: &[GpuCanvasOp],
) -> Result<(), String> {
    let (w, h) = (surface.width, surface.height);
    if w == 0 || h == 0 {
        return Ok(());
    }
    with_engine(|gpu| {
        let mut frame = Frame::new(w, h);
        let load = if clear_first || seed_cpu_rgba.is_some() {
            LoadOp::Clear(Color::TRANSPARENT)
        } else {
            LoadOp::Load
        };
        let mut pass = RenderPass::new(PassTarget::Offscreen(surface.target), w, h, load);
        let full_scissor = ScissorRect::new(0, 0, w as i32, h as i32);

        let mut seed_node_id = None;
        if !clear_first
            && let Some(rgba) = seed_cpu_rgba
            && rgba.len() >= (w as usize) * (h as usize) * 4
        {
            let sid = NEXT_SEED_ID.with(|c| {
                let mut n = c.borrow_mut();
                let id = *n;
                *n = n.wrapping_add(1).max(1);
                id | (1u64 << 62)
            });
            let tex = gpu.get_or_upload_rgba(TextureKey::Node(sid, 0), w, h, rgba)?;
            pass.push_image(
                full_scissor,
                tex.id,
                None,
                true,
                ImageInstance {
                    rect: [0.0, 0.0, w as f32, h as f32],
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
            seed_node_id = Some(sid);
        }

        let mut last_t = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut last_spatial: u32 = 0;

        for op in ops {
            let transform = match op {
                GpuCanvasOp::Rect { transform, .. }
                | GpuCanvasOp::Shadow { transform, .. }
                | GpuCanvasOp::Gradient { transform, .. }
                | GpuCanvasOp::Image { transform, .. }
                | GpuCanvasOp::Text { transform, .. } => *transform,
            };
            let spatial_id = if is_identity(transform) {
                0
            } else if transform == last_t && last_spatial != 0 {
                last_spatial
            } else {
                let id = frame.spatials.len() as u32;
                frame.spatials.push(mat4_from_2d(transform));
                last_t = transform;
                last_spatial = id;
                id
            };

            match op {
                GpuCanvasOp::Rect { rect, radii, color, clip, .. } => {
                    let col = Color::rgba(color[0], color[1], color[2], color[3]);
                    pass.push_rect(full_scissor, rect_instance(*rect, *radii, col, *clip, SpatialId(spatial_id)));
                }
                GpuCanvasOp::Shadow { rect, radii, offset, blur_sigma, color, clip, .. } => {
                    let col = Color::rgba(color[0], color[1], color[2], color[3]).premul();
                    pass.push_shadow(
                        full_scissor,
                        ShadowInstance {
                            box_rect: *rect,
                            radii: *radii,
                            params: [offset[0], offset[1], *blur_sigma, 0.0],
                            color: col,
                            clip_rect: clip.rect,
                            clip_radii: clip.radii,
                            spatial_id,
                        },
                    );
                }
                GpuCanvasOp::Gradient { rect, radii, kind, geom, line_len, stops, alpha, clip, .. } => {
                    let start = frame.gradient_stops.len() as u32;
                    for &(pos, col) in stops {
                        frame.gradient_stops.push(GradientStop { pos, color: col });
                    }
                    pass.push_gradient(
                        full_scissor,
                        GradientInstance {
                            rect: *rect,
                            radii: *radii,
                            geom: *geom,
                            meta: [*line_len, 0.0, start as f32, stops.len() as f32],
                            clip_rect: clip.rect,
                            clip_radii: clip.radii,
                            alpha: *alpha,
                            kind: *kind as u32,
                            spatial_id,
                        },
                    );
                }
                GpuCanvasOp::Image { rect, uv, image, alpha, nearest, clip, .. } => {
                    let ptr_id = Rc::as_ptr(image) as usize as u64;
                    let fp = image_fingerprint(image);
                    let key = TextureKey::Vector(ptr_id, image.width, image.height, (fp ^ (fp >> 32)) as u32);
                    let tex = gpu.get_or_upload_rgba(key, image.width, image.height, &image.rgba)?;
                    pass.push_image(
                        full_scissor,
                        tex.id,
                        None,
                        *nearest,
                        ImageInstance {
                            rect: *rect,
                            uv: *uv,
                            radii: [0.0; 4],
                            clip_rect: clip.rect,
                            clip_radii: clip.radii,
                            alpha: *alpha,
                            spatial_id,
                            tint_color: [0.0; 4],
                            tint_mode: 0,
                        },
                    );
                }
                GpuCanvasOp::Text { text, x, y, size, bold, mono, color, clip, .. } => {
                    let alpha = color[3].clamp(0.0, 1.0);
                    let premul = [color[0] * alpha, color[1] * alpha, color[2] * alpha, alpha];
                    let r8 = (color[0].clamp(0.0, 1.0) * 255.0).round() as u32;
                    let g8 = (color[1].clamp(0.0, 1.0) * 255.0).round() as u32;
                    let b8 = (color[2].clamp(0.0, 1.0) * 255.0).round() as u32;
                    let rgb_u32 = (r8 << 16) | (g8 << 8) | b8;
                    let mask_tex = gpu.mask_atlas_texture();
                    let color_tex = gpu.color_atlas_texture();
                    let (mw, mh) = gpu.mask_atlas_size();
                    let (cw, ch) = gpu.color_atlas_size();
                    let nearest = spatial_id == 0;
                    let _ = with_canvas_font(*bold, *mono, |tr| {
                        tr.for_each_glyph(text, *x, *y, *size, rgb_u32, f32::INFINITY, |g| match g.kind {
                            PlacedGlyphKind::Mask(bm) => {
                                let key = GlyphKey {
                                    face_id: g.face_id,
                                    glyph: g.glyph,
                                    size_bits: g.size_bits,
                                    quarter: g.quarter,
                                    color_key: 0,
                                };
                                if let Some(reg) = gpu.pack_mask_glyph(key, bm.width as u32, bm.height as u32, &bm.coverage) {
                                    pass.push_glyph(
                                        full_scissor,
                                        mask_tex,
                                        false,
                                        nearest,
                                        GlyphInstance {
                                            rect: [g.x as f32, g.y as f32, bm.width as f32, bm.height as f32],
                                            uv: reg.uv(mw, mh),
                                            color: premul,
                                            clip_rect: clip.rect,
                                            clip_radii: clip.radii,
                                            spatial_id,
                                            is_color: 0,
                                        },
                                    );
                                }
                            }
                            PlacedGlyphKind::Color(img) => {
                                let key = GlyphKey {
                                    face_id: g.face_id,
                                    glyph: g.glyph,
                                    size_bits: g.size_bits,
                                    quarter: 0,
                                    color_key: rgb_u32,
                                };
                                if let Some(reg) = gpu.pack_color_glyph(key, img.width as u32, img.height as u32, &img.rgba) {
                                    pass.push_glyph(
                                        full_scissor,
                                        color_tex,
                                        true,
                                        nearest,
                                        GlyphInstance {
                                            rect: [g.x as f32, g.y as f32, img.width as f32, img.height as f32],
                                            uv: reg.uv(cw, ch),
                                            color: [1.0, 1.0, 1.0, alpha],
                                            clip_rect: clip.rect,
                                            clip_radii: clip.radii,
                                            spatial_id,
                                            is_color: 1,
                                        },
                                    );
                                }
                            }
                        });
                    });
                }
            }
        }

        frame.passes.push(pass);
        let res = gpu.render(&frame);
        if let Some(sid) = seed_node_id {
            gpu.forget_node(sid);
        }
        res.map(|_| ())
    })
    .unwrap_or_else(|| Err("GPU canvas engine unavailable".into()))
}

/// Read back the canvas's offscreen FBO as top-down straight-alpha RGBA8 bytes.
pub fn readback_surface(surface: &GpuCanvasSurface) -> Result<Vec<u8>, String> {
    with_engine(|gpu| gpu.readback_target(surface.target, surface.width, surface.height))
        .unwrap_or_else(|| Err("GPU canvas engine unavailable".into()))
}

/// Export an immutable VRAM-only zero-copy [`slop_gpu::ExternalTexture`]
/// snapshot of `surface` when running in the primary window's GL share group.
pub fn export_external(surface: &GpuCanvasSurface) -> Option<slop_gpu::ExternalTexture> {
    with_engine(|gpu| gpu.snapshot_target_external(surface.target, surface.width, surface.height)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::{Brush, Canvas2D, Composite, LineStyle, Paint};
    use slop_svg::path::{FillRule, Transform, pt};

    fn psnr_rgba(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let mut mse = 0.0f64;
        for (&x, &y) in a.iter().zip(b.iter()) {
            let d = f64::from(x) - f64::from(y);
            mse += d * d;
        }
        mse /= a.len().max(1) as f64;
        if mse == 0.0 {
            return 100.0;
        }
        10.0 * ((255.0 * 255.0) / mse).log10()
    }

    fn draw_axis_aligned_and_interleaved(c: &mut Canvas2D) {
        // 1. Background clear + solid fillRect
        c.clear_rect(0.0, 0.0, 160.0, 120.0);
        c.fill_rect(0.0, 0.0, 160.0, 120.0, &Brush::color([0.1, 0.12, 0.18, 1.0]));

        // 2. Linear gradient fillRect
        let grad = Brush {
            paint: Paint::Linear {
                from: pt(10.0, 10.0),
                to: pt(150.0, 10.0),
                stops: vec![(0.0, [1.0, 0.2, 0.2, 1.0]), (0.5, [0.2, 0.9, 0.3, 1.0]), (1.0, [0.2, 0.3, 1.0, 1.0])],
            },
            alpha: 1.0,
            op: Composite::SourceOver,
        };
        c.fill_rect(10.0, 10.0, 140.0, 24.0, &grad);

        // 3. Translated + scaled translucent fillRect + strokeRect
        c.save();
        c.apply_transform(Transform::translate(20.0, 50.0));
        c.apply_transform(Transform::scale(2.0, 2.0));
        c.fill_rect(
            0.0,
            0.0,
            25.0,
            20.0,
            &Brush { paint: Paint::Color([1.0, 0.8, 0.1, 1.0]), alpha: 0.75, op: Composite::SourceOver },
        );
        c.stroke_rect(
            0.0,
            0.0,
            25.0,
            20.0,
            &Brush::color([1.0, 1.0, 1.0, 1.0]),
            &LineStyle { width: 2.0, ..LineStyle::default() },
        );
        c.restore();

        // 4. drawImage (sprite with alpha)
        let mut sprite_rgba = vec![0u8; 16 * 16 * 4];
        for y in 0..16 {
            for x in 0..16 {
                let o = (y * 16 + x) * 4;
                sprite_rgba[o] = (x * 16) as u8;
                sprite_rgba[o + 1] = (y * 16) as u8;
                sprite_rgba[o + 2] = 220;
                sprite_rgba[o + 3] = 255;
            }
        }
        let sprite = Rc::new(Image { width: 16, height: 16, rgba: sprite_rgba });
        c.draw_image(sprite, [0.0, 0.0, 16.0, 16.0], [95.0, 48.0, 48.0, 48.0], 0.9, Composite::SourceOver, true);

        // 5. Interleaved CPU complex curved path (arc) -> GPU rect on top!
        c.begin_path();
        c.arc(120.0, 72.0, 12.0, 0.0, std::f64::consts::TAU, false);
        c.fill(&Brush::color([0.0, 1.0, 0.6, 0.8]), FillRule::NonZero);

        // 6. Final GPU fillRect on top of CPU arc to verify CPU->GPU seeding
        c.fill_rect(112.0, 68.0, 16.0, 8.0, &Brush::color([1.0, 0.0, 0.5, 0.9]));
    }

    #[test]
    fn gpu_canvas2d_matches_cpu_reference() {
        if !gpu_available() {
            return;
        }
        let mut gpu_canvas = Canvas2D::new(160, 120);
        let mut cpu_canvas = Canvas2D::new_cpu_only(160, 120);

        draw_axis_aligned_and_interleaved(&mut gpu_canvas);
        draw_axis_aligned_and_interleaved(&mut cpu_canvas);

        let gpu_px = gpu_canvas.get_image_data(0, 0, 160, 120);
        let cpu_px = cpu_canvas.get_image_data(0, 0, 160, 120);
        let psnr = psnr_rgba(&gpu_px, &cpu_px);
        eprintln!("GPU Canvas2D vs CPU Canvas2D (axis-aligned + gradient + drawImage + CPU arc interleave) PSNR: {psnr:.2} dB");
        assert!(psnr > 45.0, "GPU Canvas2D PSNR too low: {psnr:.2} dB");

        // Also test rotated transform on GPU vs CPU (analytical SDF edge AA).
        let mut g_rot = Canvas2D::new(128, 128);
        let mut c_rot = Canvas2D::new_cpu_only(128, 128);
        for c in [&mut g_rot, &mut c_rot] {
            c.fill_rect(0.0, 0.0, 128.0, 128.0, &Brush::color([0.1, 0.1, 0.15, 1.0]));
            c.apply_transform(Transform::translate(64.0, 64.0));
            let (s, cs) = 0.35f32.sin_cos();
            c.apply_transform(Transform([cs, s, -s, cs, 0.0, 0.0]));
            c.fill_rect(-30.0, -20.0, 60.0, 40.0, &Brush::color([0.2, 0.7, 1.0, 1.0]));
        }
        let rot_psnr = psnr_rgba(&g_rot.get_image_data(0, 0, 128, 128), &c_rot.get_image_data(0, 0, 128, 128));
        eprintln!("GPU Canvas2D vs CPU Canvas2D (rotated rect with analytical AA) PSNR: {rot_psnr:.2} dB");
        assert!(rot_psnr > 45.0, "GPU Canvas2D rotated PSNR too low: {rot_psnr:.2} dB");

        // Test GPU fillText (regular, bold, mono, centered, maxWidth squeeze) vs CPU reference.
        if has_canvas_font() {
            use crate::canvas::{Baseline, Font, TextLayout};
            let mut g_txt = Canvas2D::new(220, 100);
            let mut c_txt = Canvas2D::new_cpu_only(220, 100);
            for c in [&mut g_txt, &mut c_txt] {
                c.fill_rect(0.0, 0.0, 220.0, 100.0, &Brush::color([0.08, 0.1, 0.14, 1.0]));
                c.text(
                    "GPU Canvas 2D",
                    12.0,
                    30.0,
                    None,
                    &Font { size: 18.0, bold: true, mono: false },
                    TextLayout { align: 0.0, baseline: Baseline::Alphabetic },
                    &Brush::color([1.0, 0.95, 0.85, 1.0]),
                    None,
                );
                c.text(
                    "FPS: 60.0",
                    110.0,
                    64.0,
                    None,
                    &Font { size: 14.0, bold: false, mono: true },
                    TextLayout { align: 0.5, baseline: Baseline::Middle },
                    &Brush::color([0.3, 1.0, 0.6, 0.9]),
                    None,
                );
                c.text(
                    "Squeezed label text",
                    12.0,
                    88.0,
                    Some(80.0),
                    &Font { size: 14.0, bold: false, mono: false },
                    TextLayout { align: 0.0, baseline: Baseline::Alphabetic },
                    &Brush::color([0.7, 0.85, 1.0, 1.0]),
                    None,
                );
            }
            let txt_psnr = psnr_rgba(&g_txt.get_image_data(0, 0, 220, 100), &c_txt.get_image_data(0, 0, 220, 100));
            eprintln!("GPU Canvas2D fillText vs CPU fillText PSNR: {txt_psnr:.2} dB");
            assert!(txt_psnr > 28.0, "GPU Canvas2D fillText PSNR too low: {txt_psnr:.2} dB");
        }

        // Test GPU roundRect, filled arc (circle), analytical shadowBlur, and rounded clip() vs CPU reference.
        use crate::canvas::Shadow;
        let mut g_sh = Canvas2D::new(160, 120);
        let mut c_sh = Canvas2D::new_cpu_only(160, 120);
        for c in [&mut g_sh, &mut c_sh] {
            c.fill_rect(0.0, 0.0, 160.0, 120.0, &Brush::color([0.1, 0.12, 0.18, 1.0]));

            // Shadowed rounded rect (opaque fill -> GPU ShadowInstance + SDF RoundRect).
            c.shadow = Shadow::new([0.0, 0.0, 0.0, 0.7], 8.0, (4.0, 6.0));
            c.begin_path();
            c.round_rect(16.0, 16.0, 56.0, 40.0, [10.0; 4]);
            c.fill(&Brush::color([0.2, 0.75, 0.95, 1.0]), FillRule::NonZero);
            c.shadow = None;

            // Filled circle via arc(0..TAU) -> GPU SDF RoundRect with radii = [r; 4].
            c.begin_path();
            c.arc(118.0, 38.0, 22.0, 0.0, std::f64::consts::TAU, false);
            c.fill(&Brush::color([1.0, 0.4, 0.3, 1.0]), FillRule::NonZero);

            // Analytical GPU rounded clip() around a gradient fillRect.
            c.save();
            c.begin_path();
            c.round_rect(20.0, 70.0, 120.0, 36.0, [14.0; 4]);
            c.clip(FillRule::NonZero);
            c.fill_rect(0.0, 60.0, 160.0, 56.0, &Brush::color([0.3, 0.9, 0.45, 1.0]));
            c.restore();
        }
        let sh_psnr = psnr_rgba(&g_sh.get_image_data(0, 0, 160, 120), &c_sh.get_image_data(0, 0, 160, 120));
        eprintln!("GPU Canvas2D (roundRect + arc circle + shadowBlur + rounded clip) vs CPU PSNR: {sh_psnr:.2} dB");
        assert!(sh_psnr > 42.0, "GPU Canvas2D roundRect/arc/shadow/clip PSNR too low: {sh_psnr:.2} dB");
    }
}
