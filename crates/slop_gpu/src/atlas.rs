//! Shelf-packed 2D texture atlas for anti-aliased glyphs (`R8`) and colour
//! emoji (`RGBA8`), supporting 4× subpixel horizontal phases from `slop_font`.

use std::collections::HashMap;

/// Pixel format of a texture atlas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtlasFormat {
    /// Single-channel 8-bit coverage mask (standard text glyphs).
    R8,
    /// Premultiplied 8-bit RGBA (colour emoji: COLR, CBDT, sbix).
    Rgba8,
}

impl AtlasFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            AtlasFormat::R8 => 1,
            AtlasFormat::Rgba8 => 4,
        }
    }
}

/// Allocated rectangle inside an atlas texture (pixel coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasRegion {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl AtlasRegion {
    /// Normalised `[u0, v0, u1, v1]` texture coordinates for an atlas of size `(aw, ah)`.
    pub fn uv(self, atlas_w: u32, atlas_h: u32) -> [f32; 4] {
        let iw = 1.0 / atlas_w.max(1) as f32;
        let ih = 1.0 / atlas_h.max(1) as f32;
        [
            self.x as f32 * iw,
            self.y as f32 * ih,
            (self.x + self.w) as f32 * iw,
            (self.y + self.h) as f32 * ih,
        ]
    }
}

#[derive(Clone, Copy, Debug)]
struct Shelf {
    y: u32,
    height: u32,
    cursor_x: u32,
}

/// Pending rectangular upload to push to the GPU atlas texture.
#[derive(Clone, Debug)]
pub struct AtlasUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// Cache key for a rasterised glyph in [`GlyphAtlas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    /// Stable face identifier (e.g. `Arc::as_ptr` of `slop_gfx`'s `Face`).
    pub face_id: usize,
    pub glyph: u16,
    pub size_bits: u32,
    /// Quarter-pixel horizontal phase `0..=3` (0 for colour glyphs).
    pub quarter: u8,
    /// Foreground colour key for palette colour glyphs (`0` for mask glyphs).
    pub color_key: u32,
}

/// Shelf-packed GPU glyph atlas for one pixel format (`R8` or `RGBA8`).
///
/// Each glyph is allocated with a 1-pixel transparent border on the right and
/// bottom so bilinear filtering never bleeds from a neighbouring glyph.
pub struct GlyphAtlas {
    format: AtlasFormat,
    width: u32,
    height: u32,
    shelves: Vec<Shelf>,
    next_y: u32,
    entries: HashMap<GlyphKey, AtlasRegion>,
    pending: Vec<AtlasUpload>,
    /// Incremented whenever the atlas is cleared so callers know existing
    /// cached references are invalidated and the GPU texture must be cleared.
    generation: u64,
    needs_clear: bool,
}

/// 1-pixel gutter between glyphs to avoid texel bleeding under linear sampling.
const PAD: u32 = 1;

impl GlyphAtlas {
    pub fn new(format: AtlasFormat, width: u32, height: u32) -> Self {
        GlyphAtlas {
            format,
            width: width.max(64),
            height: height.max(64),
            shelves: Vec::new(),
            next_y: PAD,
            entries: HashMap::new(),
            pending: Vec::new(),
            generation: 1,
            needs_clear: true,
        }
    }

    pub fn format(&self) -> AtlasFormat {
        self.format
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up an already-packed glyph.
    pub fn get(&self, key: &GlyphKey) -> Option<AtlasRegion> {
        self.entries.get(key).copied()
    }

    /// Clear all packed glyphs and schedule a full GPU texture clear.
    pub fn clear(&mut self) {
        self.shelves.clear();
        self.next_y = PAD;
        self.entries.clear();
        self.pending.clear();
        self.generation += 1;
        self.needs_clear = true;
    }

    /// Try to pack a rectangle of `w × h` pixels into the shelves.
    fn alloc_rect(&mut self, w: u32, h: u32) -> Option<AtlasRegion> {
        let pw = w + PAD;
        let ph = h + PAD;
        if pw + PAD > self.width || ph + PAD > self.height {
            return None;
        }
        // Best-height-fit shelf (within 2× of requested height so tall shelves
        // don't waste space on tiny punctuation).
        let mut best: Option<(usize, u32)> = None;
        for (i, shelf) in self.shelves.iter().enumerate() {
            if shelf.height >= ph && shelf.height <= ph * 2 + 4 && shelf.cursor_x + pw <= self.width {
                let waste = shelf.height - ph;
                if best.is_none_or(|(_, bw)| waste < bw) {
                    best = Some((i, waste));
                }
            }
        }
        if let Some((idx, _)) = best {
            let shelf = &mut self.shelves[idx];
            let region = AtlasRegion { x: shelf.cursor_x, y: shelf.y, w, h };
            shelf.cursor_x += pw;
            return Some(region);
        }
        // Start a new shelf.
        if self.next_y + ph <= self.height {
            let y = self.next_y;
            self.next_y += ph;
            self.shelves.push(Shelf { y, height: ph, cursor_x: PAD + pw });
            return Some(AtlasRegion { x: PAD, y, w, h });
        }
        None
    }

    /// Insert a glyph's pixels (`w * h * bpp` bytes) into the atlas.
    ///
    /// If the atlas is full, returns `None` so the caller can either flush the
    /// current batch and `clear()`, or fall back for oversized glyphs.
    pub fn insert(&mut self, key: GlyphKey, w: u32, h: u32, pixels: &[u8]) -> Option<AtlasRegion> {
        if let Some(&existing) = self.entries.get(&key) {
            return Some(existing);
        }
        let bpp = self.format.bytes_per_pixel();
        if w == 0 || h == 0 || pixels.len() < w as usize * h as usize * bpp {
            return None;
        }
        let region = self.alloc_rect(w, h)?;
        // Upload with a 1-pixel zero border on right and bottom to wipe stale
        // texels if the atlas was reused.
        let uw = (w + PAD).min(self.width - region.x);
        let uh = (h + PAD).min(self.height - region.y);
        let mut padded = vec![0u8; uw as usize * uh as usize * bpp];
        for row in 0..h as usize {
            let src = &pixels[row * w as usize * bpp..(row + 1) * w as usize * bpp];
            let dst = &mut padded[row * uw as usize * bpp..row * uw as usize * bpp + w as usize * bpp];
            dst.copy_from_slice(src);
        }
        self.pending.push(AtlasUpload { x: region.x, y: region.y, w: uw, h: uh, data: padded });
        self.entries.insert(key, region);
        Some(region)
    }

    /// Take whether a full clear is required before applying pending uploads.
    pub fn take_needs_clear(&mut self) -> bool {
        std::mem::replace(&mut self.needs_clear, false)
    }

    /// Drain pending rectangular uploads to push to the GPU texture.
    pub fn drain_uploads(&mut self) -> Vec<AtlasUpload> {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(glyph: u16) -> GlyphKey {
        GlyphKey { face_id: 1, glyph, size_bits: 16.0f32.to_bits(), quarter: 0, color_key: 0 }
    }

    #[test]
    fn packs_glyphs_without_overlap() {
        let mut atlas = GlyphAtlas::new(AtlasFormat::R8, 128, 128);
        let mut rects = Vec::new();
        for g in 0..40u16 {
            let w = 10 + (g % 7) as u32;
            let h = 12 + (g % 5) as u32;
            let data = vec![200u8; (w * h) as usize];
            let r = atlas.insert(key(g), w, h, &data).expect("should fit");
            // Verify no overlap with any previous rect.
            for &prev in &rects {
                let prev: AtlasRegion = prev;
                let sep = r.x + r.w <= prev.x || prev.x + prev.w <= r.x || r.y + r.h <= prev.y || prev.y + prev.h <= r.y;
                assert!(sep, "overlap between {r:?} and {prev:?}");
            }
            rects.push(r);
        }
        assert_eq!(atlas.len(), 40);
        assert_eq!(atlas.drain_uploads().len(), 40);
    }

    #[test]
    fn full_atlas_returns_none_and_clear_resets() {
        let mut atlas = GlyphAtlas::new(AtlasFormat::R8, 64, 64);
        let data = vec![255u8; 30 * 30];
        let mut count = 0;
        for g in 0..20u16 {
            if atlas.insert(key(g), 30, 30, &data).is_some() {
                count += 1;
            }
        }
        assert_eq!(count, 4); // 2x2 of 31x31 fits in 64x64
        assert!(atlas.insert(key(99), 30, 30, &data).is_none());
        let gen0 = atlas.generation();
        atlas.clear();
        assert!(atlas.generation() > gen0);
        assert!(atlas.take_needs_clear());
        assert!(atlas.insert(key(99), 30, 30, &data).is_some());
    }
}
