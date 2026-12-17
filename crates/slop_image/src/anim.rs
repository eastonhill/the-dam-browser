//! Animations (GIF, APNG, animated WebP): frames composited onto a canvas
//! the way browsers do, each format's disposal and blending reduced to the
//! same few operations.

use crate::{Image, ImageError};

/// Composited frames hold at most this many pixels in all; frames past it
/// are dropped (the animation is cut short rather than refused).
pub const MAX_ANIMATION_PIXELS: u64 = 1 << 26;

/// One frame of an animation: the whole canvas as it is shown, and for how
/// long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub image: Image,
    /// Milliseconds. Like browsers, delays of 10 ms or less become 100 ms.
    pub delay_ms: u32,
}

/// The frames of an image, in order. A still image has one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Animation {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<Frame>,
    /// How many times the animation plays; 0 means forever.
    pub loop_count: u32,
}

impl Animation {
    pub(crate) fn still(image: Image) -> Animation {
        Animation {
            width: image.width,
            height: image.height,
            frames: vec![Frame { image, delay_ms: 0 }],
            loop_count: 1,
        }
    }

    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }
}

/// What happens to a frame's rectangle once its time is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispose {
    /// Left as it is.
    Keep,
    /// Cleared to transparent.
    Background,
    /// Put back as it was before the frame was drawn.
    Previous,
}

/// A frame as stored in a file: a rectangle of the canvas.
pub(crate) struct RawFrame {
    pub image: Image,
    pub x: u32,
    pub y: u32,
    pub delay_ms: u32,
    /// Alpha-blend onto the canvas (else replace the rectangle).
    pub blend: bool,
    pub dispose: Dispose,
}

/// Draws frames in turn onto a canvas that starts transparent.
pub(crate) struct Composer {
    canvas: Image,
    /// The previous frame's rectangle and disposal, and for
    /// [`Dispose::Previous`] the canvas from before it.
    pending: Option<(RawRect, Dispose, Option<Vec<u8>>)>,
    frames: Vec<Frame>,
    pixels: u64,
}

#[derive(Clone, Copy)]
struct RawRect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Composer {
    pub fn new(width: u32, height: u32) -> Result<Composer, ImageError> {
        Ok(Composer { canvas: Image::blank(width, height)?, pending: None, frames: Vec::new(), pixels: 0 })
    }

    /// Whether another frame still fits in [`MAX_ANIMATION_PIXELS`].
    pub fn has_room(&self) -> bool {
        self.frames.is_empty()
            || self.pixels + u64::from(self.canvas.width) * u64::from(self.canvas.height) <= MAX_ANIMATION_PIXELS
    }

    pub fn push(&mut self, frame: RawFrame) {
        let (cw, ch) = (self.canvas.width as usize, self.canvas.height as usize);
        if let Some((r, dispose, saved)) = self.pending.take() {
            match (dispose, saved) {
                (Dispose::Background, _) => {
                    for y in r.y..r.y + r.h {
                        self.canvas.rgba[(y * cw + r.x) * 4..(y * cw + r.x + r.w) * 4].fill(0);
                    }
                }
                (Dispose::Previous, Some(saved)) => self.canvas.rgba = saved,
                _ => {}
            }
        }
        // The part of the frame inside the canvas.
        let (x, y) = (frame.x as usize, frame.y as usize);
        let fw = frame.image.width as usize;
        let r = RawRect {
            x: x.min(cw),
            y: y.min(ch),
            w: fw.min(cw.saturating_sub(x)),
            h: (frame.image.height as usize).min(ch.saturating_sub(y)),
        };
        let saved = (frame.dispose == Dispose::Previous).then(|| self.canvas.rgba.clone());
        for row in 0..r.h {
            let src = &frame.image.rgba[row * fw * 4..][..r.w * 4];
            let dst = &mut self.canvas.rgba[((r.y + row) * cw + r.x) * 4..][..r.w * 4];
            if frame.blend {
                for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    over(d, *s);
                }
            } else {
                dst.copy_from_slice(src);
            }
        }
        self.pending = Some((r, frame.dispose, saved));
        self.pixels += (cw * ch) as u64;
        self.frames.push(Frame { image: self.canvas.clone(), delay_ms: frame.delay_ms });
    }

    pub fn finish(self, loop_count: u32) -> Animation {
        Animation { width: self.canvas.width, height: self.canvas.height, frames: self.frames, loop_count }
    }

    /// The canvas after the first frame alone.
    pub fn first(width: u32, height: u32, frame: RawFrame) -> Result<Image, ImageError> {
        let mut c = Composer::new(width, height)?;
        c.push(frame);
        Ok(c.canvas)
    }
}

/// Source-over compositing of straight-alpha colours (Porter-Duff OVER).
pub(crate) fn over(dst: &mut [u8; 4], src: [u8; 4]) {
    match src[3] {
        255 => *dst = src,
        0 => {}
        sa => {
            let sa = u32::from(sa);
            let da255 = u32::from(dst[3]) * (255 - sa);
            let oa255 = sa * 255 + da255;
            for i in 0..3 {
                dst[i] = ((u32::from(src[i]) * sa * 255 + u32::from(dst[i]) * da255 + oa255 / 2) / oa255) as u8;
            }
            dst[3] = ((oa255 + 127) / 255) as u8;
        }
    }
}
