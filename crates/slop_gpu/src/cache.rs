//! LRU-budgeted GPU texture cache for decoded RGBA images, SVGs, canvases,
//! live iframes and 3-plane YUV420 video frames.
//!
//! Straight-alpha RGBA inputs are converted to premultiplied RGBA once on
//! upload so all GPU blending and bilinear scaling remain halo-free.

use crate::backend::{ExternalTexture, GpuBackend, TextureFilter, TextureFormat, TextureId};
use std::collections::HashMap;

/// Logical key identifying a cached GPU texture.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TextureKey {
    /// A DOM element's decoded image / `<canvas>` / `<iframe>` / `<video>`,
    /// versioned by `(node_id, content_generation)` so updated frames reuse or
    /// replace the texture cleanly.
    Node(u64, u64),
    /// A background / mask image fetched by URL.
    Url(String),
    /// A rasterised vector (SVG file or inline `<svg>`) at a specific device size.
    Vector(u64, u32, u32, u32),
    /// A `<video>` element's 3-plane YUV420 textures, keyed by node id.
    VideoYuv(u64),
}

/// Cached GPU handle for a single RGBA image.
#[derive(Clone, Copy, Debug)]
pub struct CachedTexture {
    pub id: TextureId,
    pub width: u32,
    pub height: u32,
}

/// Cached GPU handles for a 3-plane YUV 4:2:0 (`Y`, `U`, `V` in `R8`) or
/// 2-plane NV12 (`Y` in `R8`, interleaved `UV` in `Rg8`, with `v == u`) video frame.
#[derive(Clone, Copy, Debug)]
pub struct YuvTextures {
    pub y: TextureId,
    pub u: TextureId,
    pub v: TextureId,
    pub is_nv12: bool,
    pub width: u32,
    pub height: u32,
    pub chroma_width: u32,
    pub chroma_height: u32,
}

struct Entry {
    tex: CachedTexture,
    bytes: usize,
    last_used: u64,
}

struct YuvEntry {
    yuv: YuvTextures,
    bytes: usize,
    last_used: u64,
}

/// Convert straight-alpha RGBA8 pixels to premultiplied RGBA8 (matching sRGB
/// `div255` integer math).
pub fn premultiply_rgba(straight: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; straight.len()];
    let (src_px, _) = straight.as_chunks::<4>();
    let (dst_px, _) = out.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = s[3] as u32;
        if a == 255 {
            *d = *s;
        } else if a == 0 {
            *d = [0; 4];
        } else {
            let mul = |c: u8| {
                let t = c as u32 * a + 128;
                ((t + (t >> 8)) >> 8) as u8
            };
            d[0] = mul(s[0]);
            d[1] = mul(s[1]);
            d[2] = mul(s[2]);
            d[3] = s[3];
        }
    }
    out
}

/// LRU texture cache bounded by a GPU memory budget (default 128 MiB).
pub struct TextureCache {
    budget_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<TextureKey, Entry>,
    yuv_entries: HashMap<u64, YuvEntry>,
    external_nodes: HashMap<u64, (TextureId, ExternalTexture)>,
}

impl Default for TextureCache {
    fn default() -> Self {
        Self::new(128 * 1024 * 1024)
    }
}

impl TextureCache {
    pub fn new(budget_bytes: usize) -> Self {
        TextureCache {
            budget_bytes: budget_bytes.max(1024 * 1024),
            used_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            yuv_entries: HashMap::new(),
            external_nodes: HashMap::new(),
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len() + self.yuv_entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.yuv_entries.is_empty()
    }

    /// Look up a cached RGBA texture and mark it recently used.
    pub fn get(&mut self, key: &TextureKey) -> Option<CachedTexture> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.tex)
    }

    /// Update an already-cached straight-alpha RGBA8 texture in place when its
    /// dimensions match (zero texture reallocation; used for animated `<canvas>`
    /// frames so `CachedPageScene` stays warm). Returns `Ok(None)` if not cached
    /// or dimensions changed.
    pub fn update_rgba_in_place(
        &mut self,
        backend: &mut dyn GpuBackend,
        key: &TextureKey,
        width: u32,
        height: u32,
        straight_rgba: &[u8],
    ) -> Result<Option<CachedTexture>, String> {
        let Some(entry) = self.entries.get_mut(key) else {
            return Ok(None);
        };
        if entry.tex.width != width || entry.tex.height != height || width == 0 || height == 0 {
            return Ok(None);
        }
        let needed = width as usize * height as usize * 4;
        if straight_rgba.len() < needed {
            return Err(format!("rgba buffer too small: {} < {needed}", straight_rgba.len()));
        }
        let premul = premultiply_rgba(&straight_rgba[..needed]);
        backend.update_texture(entry.tex.id, 0, 0, width, height, &premul)?;
        self.tick += 1;
        entry.last_used = self.tick;
        Ok(Some(entry.tex))
    }

    /// Upload (or retrieve) a straight-alpha RGBA8 image. Premultiplies once on
    /// upload and evicts least-recently-used textures if over budget.
    pub fn get_or_upload_rgba(
        &mut self,
        backend: &mut dyn GpuBackend,
        key: TextureKey,
        width: u32,
        height: u32,
        straight_rgba: &[u8],
    ) -> Result<CachedTexture, String> {
        if let Some(existing) = self.get(&key) {
            if existing.width == width && existing.height == height {
                return Ok(existing);
            }
            self.remove(backend, &key);
        }
        let max_dim = backend.info().max_texture_size.max(2048);
        if width == 0 || height == 0 || width > max_dim || height > max_dim {
            return Err(format!("texture size {width}x{height} out of bounds (max {max_dim})"));
        }
        let needed = width as usize * height as usize * 4;
        if straight_rgba.len() < needed {
            return Err(format!("rgba buffer too small: {} < {needed}", straight_rgba.len()));
        }
        self.evict_to_fit(backend, needed);
        let premul = premultiply_rgba(&straight_rgba[..needed]);
        let id = backend.create_texture(width, height, TextureFormat::Rgba8, TextureFilter::Linear, Some(&premul))?;
        self.tick += 1;
        let tex = CachedTexture { id, width, height };
        self.used_bytes += needed;
        self.entries.insert(key, Entry { tex, bytes: needed, last_used: self.tick });
        Ok(tex)
    }

    /// Upload (or retrieve) a single-channel `R8` alpha/coverage mask texture
    /// (e.g. `clip-path: polygon(...)`).
    pub fn get_or_upload_r8(
        &mut self,
        backend: &mut dyn GpuBackend,
        key: TextureKey,
        width: u32,
        height: u32,
        r8: &[u8],
    ) -> Result<CachedTexture, String> {
        if let Some(existing) = self.get(&key) {
            if existing.width == width && existing.height == height {
                return Ok(existing);
            }
            self.remove(backend, &key);
        }
        let max_dim = backend.info().max_texture_size.max(2048);
        if width == 0 || height == 0 || width > max_dim || height > max_dim {
            return Err(format!("r8 texture size {width}x{height} out of bounds (max {max_dim})"));
        }
        let needed = width as usize * height as usize;
        if r8.len() < needed {
            return Err(format!("r8 buffer too small: {} < {needed}", r8.len()));
        }
        self.evict_to_fit(backend, needed);
        let id = backend.create_texture(width, height, TextureFormat::R8, TextureFilter::Linear, Some(&r8[..needed]))?;
        self.tick += 1;
        let tex = CachedTexture { id, width, height };
        self.used_bytes += needed;
        self.entries.insert(key, Entry { tex, bytes: needed, last_used: self.tick });
        Ok(tex)
    }

    /// Upload or update a 3-plane YUV420 video frame for `node_id`.
    /// Reuses the existing `R8` textures in place whenever the frame dimensions
    /// stay unchanged (zero texture reallocations during playback).
    #[allow(clippy::too_many_arguments)]
    pub fn upload_yuv420(
        &mut self,
        backend: &mut dyn GpuBackend,
        node_id: u64,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: usize,
        u_plane: &[u8],
        v_plane: &[u8],
        uv_stride: usize,
    ) -> Result<YuvTextures, String> {
        let cw = width.div_ceil(2).max(1);
        let ch = height.div_ceil(2).max(1);
        let y_tight = pack_plane(y_plane, y_stride, width as usize, height as usize)?;
        let u_tight = pack_plane(u_plane, uv_stride, cw as usize, ch as usize)?;
        let v_tight = pack_plane(v_plane, uv_stride, cw as usize, ch as usize)?;

        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.yuv_entries.get_mut(&node_id)
            && !entry.yuv.is_nv12
            && entry.yuv.width == width
            && entry.yuv.height == height
        {
            backend.update_texture(entry.yuv.y, 0, 0, width, height, &y_tight)?;
            backend.update_texture(entry.yuv.u, 0, 0, cw, ch, &u_tight)?;
            backend.update_texture(entry.yuv.v, 0, 0, cw, ch, &v_tight)?;
            entry.last_used = tick;
            return Ok(entry.yuv);
        }
        self.remove_yuv(backend, node_id);
        let bytes = y_tight.len() + u_tight.len() + v_tight.len();
        self.evict_to_fit(backend, bytes);
        let y_id = backend.create_texture(width, height, TextureFormat::R8, TextureFilter::Linear, Some(&y_tight))?;
        let u_id = backend.create_texture(cw, ch, TextureFormat::R8, TextureFilter::Linear, Some(&u_tight))?;
        let v_id = backend.create_texture(cw, ch, TextureFormat::R8, TextureFilter::Linear, Some(&v_tight))?;
        let yuv = YuvTextures { y: y_id, u: u_id, v: v_id, is_nv12: false, width, height, chroma_width: cw, chroma_height: ch };
        self.used_bytes += bytes;
        self.yuv_entries.insert(node_id, YuvEntry { yuv, bytes, last_used: tick });
        Ok(yuv)
    }

    /// Upload or update a 2-plane NV12 video frame (`Y` in `R8`, interleaved
    /// `UV` in `Rg8`) for `node_id`. Reuses existing GPU textures in place
    /// whenever the dimensions stay unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_nv12(
        &mut self,
        backend: &mut dyn GpuBackend,
        node_id: u64,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
    ) -> Result<YuvTextures, String> {
        let cw = width.div_ceil(2).max(1);
        let ch = height.div_ceil(2).max(1);
        let y_tight = pack_plane(y_plane, y_stride, width as usize, height as usize)?;
        let uv_tight = pack_plane(uv_plane, uv_stride, (cw as usize) * 2, ch as usize)?;

        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.yuv_entries.get_mut(&node_id)
            && entry.yuv.is_nv12
            && entry.yuv.width == width
            && entry.yuv.height == height
        {
            backend.update_texture(entry.yuv.y, 0, 0, width, height, &y_tight)?;
            backend.update_texture(entry.yuv.u, 0, 0, cw, ch, &uv_tight)?;
            entry.last_used = tick;
            return Ok(entry.yuv);
        }
        self.remove_yuv(backend, node_id);
        let bytes = y_tight.len() + uv_tight.len();
        self.evict_to_fit(backend, bytes);
        let y_id = backend.create_texture(width, height, TextureFormat::R8, TextureFilter::Linear, Some(&y_tight))?;
        let uv_id = backend.create_texture(cw, ch, TextureFormat::Rg8, TextureFilter::Linear, Some(&uv_tight))?;
        let yuv = YuvTextures { y: y_id, u: uv_id, v: uv_id, is_nv12: true, width, height, chroma_width: cw, chroma_height: ch };
        self.used_bytes += bytes;
        self.yuv_entries.insert(node_id, YuvEntry { yuv, bytes, last_used: tick });
        Ok(yuv)
    }

    pub fn get_yuv(&mut self, node_id: u64) -> Option<YuvTextures> {
        self.tick += 1;
        let tick = self.tick;
        let e = self.yuv_entries.get_mut(&node_id)?;
        e.last_used = tick;
        Some(e.yuv)
    }

    /// Remove a specific texture entry and free its GPU storage.
    pub fn remove(&mut self, backend: &mut dyn GpuBackend, key: &TextureKey) {
        if let Some(entry) = self.entries.remove(key) {
            backend.destroy_texture(entry.tex.id);
            self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
        }
    }

    /// Bind or update a zero-copy [`ExternalTexture`] for DOM node `node_id`.
    /// When `node_id` already owns an imported `TextureId`, its underlying GPU
    /// handle is repointed in place so cached scenes stay warm without rebuilding.
    /// Returns `(tex_id, same_id)`.
    pub fn set_node_external(
        &mut self,
        backend: &mut dyn GpuBackend,
        node_id: u64,
        ext: ExternalTexture,
    ) -> Result<(TextureId, bool), String> {
        if let Some((tid, cur)) = self.external_nodes.get_mut(&node_id) {
            let same_layout = cur.width == ext.width && cur.height == ext.height && cur.flip_y == ext.flip_y;
            backend.update_external_texture(*tid, &ext)?;
            let id = *tid;
            *cur = ext;
            return Ok((id, same_layout));
        }
        let tid = backend.import_external_texture(&ext)?;
        self.external_nodes.insert(node_id, (tid, ext));
        Ok((tid, false))
    }

    pub fn get_node_external(&self, node_id: u64) -> Option<(TextureId, bool)> {
        self.external_nodes.get(&node_id).map(|(tid, ext)| (*tid, ext.flip_y))
    }

    pub fn remove_node_external(&mut self, backend: &mut dyn GpuBackend, node_id: u64) {
        if let Some((tid, _)) = self.external_nodes.remove(&node_id) {
            backend.destroy_texture(tid);
        }
    }

    /// Remove all cached textures belonging to a DOM node (e.g. when its image
    /// or video frame is replaced).
    pub fn forget_node(&mut self, backend: &mut dyn GpuBackend, node_id: u64) {
        self.remove_node_external(backend, node_id);
        let drop_keys: Vec<TextureKey> = self
            .entries
            .keys()
            .filter(|k| matches!(k, TextureKey::Node(n, _) if *n == node_id))
            .cloned()
            .collect();
        for k in drop_keys {
            self.remove(backend, &k);
        }
    }

    pub fn remove_yuv(&mut self, backend: &mut dyn GpuBackend, node_id: u64) {
        if let Some(entry) = self.yuv_entries.remove(&node_id) {
            backend.destroy_texture(entry.yuv.y);
            backend.destroy_texture(entry.yuv.u);
            if !entry.yuv.is_nv12 {
                backend.destroy_texture(entry.yuv.v);
            }
            self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
        }
    }

    /// Clear all cached textures on navigation or shutdown.
    pub fn clear(&mut self, backend: &mut dyn GpuBackend) {
        for (_, entry) in self.entries.drain() {
            backend.destroy_texture(entry.tex.id);
        }
        for (_, entry) in self.yuv_entries.drain() {
            backend.destroy_texture(entry.yuv.y);
            backend.destroy_texture(entry.yuv.u);
            if !entry.yuv.is_nv12 {
                backend.destroy_texture(entry.yuv.v);
            }
        }
        for (_, (tid, _)) in self.external_nodes.drain() {
            backend.destroy_texture(tid);
        }
        self.used_bytes = 0;
    }

    fn evict_to_fit(&mut self, backend: &mut dyn GpuBackend, incoming: usize) {
        while self.used_bytes + incoming > self.budget_bytes && !self.entries.is_empty() {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                self.remove(backend, &key);
            } else {
                break;
            }
        }
    }
}

fn pack_plane(src: &[u8], stride: usize, w: usize, h: usize) -> Result<Vec<u8>, String> {
    if stride < w || src.len() < (h.saturating_sub(1)) * stride + w {
        return Err(format!("plane too small: len={}, stride={stride}, {w}x{h}", src.len()));
    }
    if stride == w {
        return Ok(src[..w * h].to_vec());
    }
    let mut out = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * stride;
        out.extend_from_slice(&src[start..start + w]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NullBackend;

    #[test]
    fn premultiply_handles_opaque_transparent_and_half() {
        let src = [200, 100, 50, 255, 200, 100, 50, 0, 200, 100, 50, 128];
        let p = premultiply_rgba(&src);
        assert_eq!(&p[0..4], &[200, 100, 50, 255]);
        assert_eq!(&p[4..8], &[0, 0, 0, 0]);
        assert!((p[8] as i32 - 100).abs() <= 1);
        assert!((p[9] as i32 - 50).abs() <= 1);
        assert!((p[10] as i32 - 25).abs() <= 1);
        assert_eq!(p[11], 128);
    }

    #[test]
    fn lru_evicts_oldest_when_over_budget() {
        let mut backend = NullBackend::new();
        let mut cache = TextureCache::new(1024 * 1024); // 1 MiB budget
        let px = vec![255u8; 256 * 256 * 4]; // 256 KiB each
        for i in 0..6u64 {
            cache.get_or_upload_rgba(&mut backend, TextureKey::Node(i, 0), 256, 256, &px).unwrap();
        }
        assert!(cache.used_bytes() <= 1024 * 1024);
        assert!(cache.get(&TextureKey::Node(0, 0)).is_none());
        assert!(cache.get(&TextureKey::Node(5, 0)).is_some());
        assert_eq!(backend.textures.len(), cache.len());
    }

    #[test]
    fn yuv_reuses_textures_in_place() {
        let mut backend = NullBackend::new();
        let mut cache = TextureCache::default();
        let y = vec![128u8; 64 * 48];
        let uv = vec![128u8; 32 * 24];
        let first = cache.upload_yuv420(&mut backend, 42, 64, 48, &y, 64, &uv, &uv, 32).unwrap();
        let second = cache.upload_yuv420(&mut backend, 42, 64, 48, &y, 64, &uv, &uv, 32).unwrap();
        assert_eq!(first.y, second.y);
        assert_eq!(first.u, second.u);
        assert_eq!(first.v, second.v);
        assert_eq!(backend.textures.len(), 3);
    }
}
