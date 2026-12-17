//! CSS Ruby Layout 1: anonymous ruby box generation (§2.2), base-annotation
//! pairing (§2.3), autohide (§2.2), and inline ruby formatting (§3, §4).

use crate::block::Place;
use crate::boxes::{BlockBox, Content, Item, Kind};
use crate::{Engine, margin};
use slop_style::{Color, ComputedStyle, Display, Length, RubyAlign, RubyPosition, Size};
use std::rc::Rc;

/// One paired ruby base with its associated annotations (one per `<rtc>` level).
#[derive(Debug)]
pub struct RubyPair {
    /// The ruby base box (`<rb>` or anonymous base).
    pub base: BlockBox,
    /// Annotations paired with this base, one per annotation level (`<rtc>`).
    pub annotations: Vec<RubyAnnotation>,
    /// Effective `ruby-align` for the base.
    pub ruby_align: RubyAlign,
    /// Whether the ruby container is RTL.
    pub rtl: bool,
}

/// One ruby annotation paired with a base.
#[derive(Debug)]
pub struct RubyAnnotation {
    /// The annotation box (`<rt>` or anonymous annotation).
    pub box_: BlockBox,
    /// Effective `ruby-position` from the annotation's `<rtc>` or ruby container.
    pub position: RubyPosition,
    /// Effective `ruby-align` for this annotation.
    pub align: RubyAlign,
    /// Whether this annotation is autohidden (identical text to its base, §2.2).
    pub autohidden: bool,
}

/// Raw children collected from a ruby container before anonymous box fixup (§2.2).
#[derive(Debug)]
pub enum RawRubyChild {
    Base(BlockBox),
    Text(BlockBox),
    BaseContainer(Vec<BlockBox>),
    TextContainer {
        style: Rc<ComputedStyle>,
        annotations: Vec<BlockBox>,
        spanning: bool,
    },
}

/// Whether `d` is one of the four internal ruby display types.
#[inline]
pub fn is_ruby_internal(d: Display) -> bool {
    matches!(
        d,
        Display::RubyBase | Display::RubyText | Display::RubyBaseContainer | Display::RubyTextContainer
    )
}

/// Whether `d` is a ruby container (`display: ruby` or `display: block ruby`).
#[inline]
pub fn is_ruby_container(d: Display) -> bool {
    matches!(d, Display::Ruby | Display::BlockRuby)
}

/// Extract collapsed plain text from a `BlockBox` for CSS Ruby §2.2 autohide.
pub fn plain_text(b: &BlockBox) -> String {
    let mut raw = String::new();
    collect_plain_text(b, &mut raw);
    let mut out = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn collect_plain_text(b: &BlockBox, out: &mut String) {
    match &b.content {
        Content::Blocks(children) => {
            for c in children {
                collect_plain_text(c, out);
            }
        }
        Content::Inline(items) => {
            for item in items {
                match item {
                    Item::Text { text, .. } => out.push_str(text),
                    Item::Box(bx) => collect_plain_text(bx, out),
                    _ => {}
                }
            }
        }
    }
}

/// Create an empty anonymous ruby base box inheriting from `ruby_style`.
fn empty_base(ruby_style: &Rc<ComputedStyle>) -> BlockBox {
    let mut s = ruby_style.anonymous_block();
    s.display = Display::Block;
    BlockBox {
        node: None,
        style: Rc::new(s),
        kind: Kind::Block,
        content: Content::Inline(Vec::new()),
        marker: None,
    }
}

/// Build the synthetic inline-block style for a `RubyPair` wrapper.
fn pair_wrapper_style(ruby_style: &Rc<ComputedStyle>) -> Rc<ComputedStyle> {
    let mut s = ruby_style.anonymous_block();
    s.display = Display::InlineBlock;
    s.width = Size::Auto;
    s.height = Size::Auto;
    s.width_fit = true;
    s.margin = [
        Size::Len(Length::ZERO),
        Size::Len(Length::ZERO),
        Size::Len(Length::ZERO),
        Size::Len(Length::ZERO),
    ];
    s.padding = [Length::ZERO, Length::ZERO, Length::ZERO, Length::ZERO];
    s.border_width = [0.0; 4];
    s.background_color = Color::TRANSPARENT;
    Rc::new(s)
}

/// CSS Ruby §2.2 anonymous box generation & §2.3 base-annotation pairing.
/// Turns a list of raw ruby children into a flat list of `Kind::RubyPair`
/// inline-block boxes so each base-annotation column can participate in line
/// breaking (`break-within-bases`) and baseline alignment.
pub fn build_ruby_pairs(raw: Vec<RawRubyChild>, ruby_style: &Rc<ComputedStyle>) -> Vec<BlockBox> {
    // Step 1: Group consecutive bare `Base` into anonymous `BaseContainer`,
    // and consecutive bare `Text` into anonymous `TextContainer`.
    enum Container {
        Base(Vec<BlockBox>),
        Text {
            style: Rc<ComputedStyle>,
            annotations: Vec<BlockBox>,
            spanning: bool,
        },
    }

    let mut containers: Vec<Container> = Vec::new();
    for item in raw {
        match item {
            RawRubyChild::Base(b) => {
                if let Some(Container::Base(vec)) = containers.last_mut() {
                    vec.push(b);
                } else {
                    containers.push(Container::Base(vec![b]));
                }
            }
            RawRubyChild::Text(t) => {
                if let Some(Container::Text { annotations, spanning: false, .. }) = containers.last_mut() {
                    annotations.push(t);
                } else {
                    containers.push(Container::Text {
                        style: ruby_style.clone(),
                        annotations: vec![t],
                        spanning: false,
                    });
                }
            }
            RawRubyChild::BaseContainer(bases) => {
                containers.push(Container::Base(bases));
            }
            RawRubyChild::TextContainer { style, annotations, spanning } => {
                containers.push(Container::Text { style, annotations, spanning });
            }
        }
    }

    // Step 2: Group into segments of (bases, Vec<text_containers>).
    struct Segment {
        bases: Vec<BlockBox>,
        rtcs: Vec<(Rc<ComputedStyle>, Vec<BlockBox>, bool)>,
    }

    let mut segments: Vec<Segment> = Vec::new();
    for c in containers {
        match c {
            Container::Base(bases) => {
                segments.push(Segment { bases, rtcs: Vec::new() });
            }
            Container::Text { style, annotations, spanning } => {
                if segments.is_empty() {
                    segments.push(Segment { bases: Vec::new(), rtcs: Vec::new() });
                }
                if let Some(seg) = segments.last_mut() {
                    seg.rtcs.push((style, annotations, spanning));
                }
            }
        }
    }

    // Step 3: Pair bases and annotations within each segment and apply autohide.
    let mut out: Vec<BlockBox> = Vec::new();
    let wrapper_style = pair_wrapper_style(ruby_style);
    let rtl = ruby_style.direction.is_rtl();

    for mut seg in segments {
        let max_non_span = seg
            .rtcs
            .iter()
            .filter(|(_, _, span)| !span)
            .map(|(_, anns, _)| anns.len())
            .max()
            .unwrap_or(0);
        let n_pairs = seg.bases.len().max(max_non_span).max(1);
        let mut base_iter = seg.bases.drain(..);
        let mut rtc_iters: Vec<(Rc<ComputedStyle>, std::vec::IntoIter<BlockBox>, bool)> = seg
            .rtcs
            .into_iter()
            .map(|(st, anns, span)| (st, anns.into_iter(), span))
            .collect();

        for i in 0..n_pairs {
            let base = base_iter.next().unwrap_or_else(|| empty_base(ruby_style));
            let base_txt = plain_text(&base);
            let base_align = base.style.ruby_align;
            let mut annotations: Vec<RubyAnnotation> = Vec::new();
            for (rtc_style, iter, spanning) in &mut rtc_iters {
                if *spanning {
                    if i == 0 {
                        if let Some(ann) = iter.next() {
                            let rt_txt = plain_text(&ann);
                            let autohidden = !base_txt.is_empty() && rt_txt == base_txt;
                            let align = ann.style.ruby_align;
                            annotations.push(RubyAnnotation {
                                box_: ann,
                                position: rtc_style.ruby_position,
                                align,
                                autohidden,
                            });
                        }
                    }
                } else if let Some(ann) = iter.next() {
                    let rt_txt = plain_text(&ann);
                    let autohidden = !base_txt.is_empty() && rt_txt == base_txt;
                    let align = ann.style.ruby_align;
                    annotations.push(RubyAnnotation {
                        box_: ann,
                        position: rtc_style.ruby_position,
                        align,
                        autohidden,
                    });
                }
            }
            out.push(BlockBox {
                node: None,
                style: wrapper_style.clone(),
                kind: Kind::RubyPair(Box::new(RubyPair {
                    base,
                    annotations,
                    ruby_align: base_align,
                    rtl,
                })),
                content: Content::Blocks(Vec::new()),
                marker: None,
            });
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Over,
    Under,
    InterCharacter,
}

fn annotation_side(pos: RubyPosition, level: usize) -> Side {
    match pos {
        RubyPosition::Over => Side::Over,
        RubyPosition::Under => Side::Under,
        RubyPosition::Alternate => if level % 2 == 0 { Side::Over } else { Side::Under },
        RubyPosition::AlternateUnder => if level % 2 == 0 { Side::Under } else { Side::Over },
        RubyPosition::InterCharacter => Side::InterCharacter,
    }
}

fn align_offset(align: RubyAlign, avail: f32, item_w: f32, rtl: bool) -> f32 {
    let extra = (avail - item_w).max(0.0);
    match align {
        RubyAlign::Start => if rtl { extra } else { 0.0 },
        RubyAlign::Center | RubyAlign::SpaceAround => extra * 0.5,
        RubyAlign::SpaceBetween => if rtl { extra } else { 0.0 },
    }
}

impl<'a, 'b> Engine<'a, 'b> {
    /// Intrinsic (min-content, max-content) width of a single paired ruby column.
    pub(crate) fn ruby_pair_intrinsic(&mut self, pair: &'b RubyPair) -> (f32, f32) {
        let base_w = self.intrinsic(&pair.base).1;
        let mut max_over_under: f32 = 0.0;
        let mut ic_w: f32 = 0.0;
        for (lvl, ann) in pair.annotations.iter().enumerate() {
            if ann.autohidden {
                continue;
            }
            let rt_w = self.intrinsic(&ann.box_).1;
            match annotation_side(ann.position, lvl) {
                Side::Over | Side::Under => max_over_under = max_over_under.max(rt_w),
                Side::InterCharacter => ic_w += rt_w,
            }
        }
        let w = base_w.max(max_over_under) + ic_w;
        (w, w)
    }

    /// Lay out a single paired ruby base + its annotations.
    /// Returns `(content_h, first_baseline, last_baseline)`.
    pub(crate) fn layout_ruby_pair(
        &mut self,
        pair: &'b RubyPair,
        cx: f32,
        cy: f32,
        cw: f32,
    ) -> (f32, Option<f32>, Option<f32>) {
        let base_w = self.intrinsic(&pair.base).1;
        let mut over_indices: Vec<(usize, f32)> = Vec::new();
        let mut under_indices: Vec<(usize, f32)> = Vec::new();
        let mut ic_indices: Vec<(usize, f32)> = Vec::new();
        let mut max_over_under: f32 = 0.0;

        for (lvl, ann) in pair.annotations.iter().enumerate() {
            if ann.autohidden {
                continue;
            }
            let rt_w = self.intrinsic(&ann.box_).1;
            match annotation_side(ann.position, lvl) {
                Side::Over => {
                    max_over_under = max_over_under.max(rt_w);
                    over_indices.push((lvl, rt_w));
                }
                Side::Under => {
                    max_over_under = max_over_under.max(rt_w);
                    under_indices.push((lvl, rt_w));
                }
                Side::InterCharacter => {
                    ic_indices.push((lvl, rt_w));
                }
            }
        }

        let main_w = base_w.max(max_over_under).max(cw.min(base_w.max(max_over_under)));
        let mut y = cy;

        // 1. Lay out `over` annotations above the base (outermost to innermost).
        for &(lvl, rt_w) in over_indices.iter().rev() {
            let ann = &pair.annotations[lvl];
            let mt = margin(&ann.box_.style.margin[0], main_w);
            let mb = margin(&ann.box_.style.margin[2], main_w);
            let ml = margin(&ann.box_.style.margin[3], main_w);
            let mr = margin(&ann.box_.style.margin[1], main_w);
            let inner_w = (rt_w - ml - mr).max(0.0);
            let dx = align_offset(ann.align, main_w, rt_w, pair.rtl);
            let r = self.layout_block(
                &ann.box_,
                Place {
                    x: cx + dx,
                    y: y + mt,
                    cw: main_w.max(rt_w),
                    forced_width: Some(inner_w),
                    bfc: true,
                    rtl: pair.rtl,
                    ..Place::default()
                },
            );
            y += mt + r.height + mb;
        }

        // 2. Lay out the ruby base.
        let base_y = y;
        let b_mt = margin(&pair.base.style.margin[0], main_w);
        let b_mb = margin(&pair.base.style.margin[2], main_w);
        let b_ml = margin(&pair.base.style.margin[3], main_w);
        let b_mr = margin(&pair.base.style.margin[1], main_w);
        let base_inner_w = (base_w - b_ml - b_mr).max(0.0);
        let base_dx = align_offset(pair.ruby_align, main_w, base_w, pair.rtl);
        let base_res = self.layout_block(
            &pair.base,
            Place {
                x: cx + base_dx,
                y: base_y + b_mt,
                cw: main_w.max(base_w),
                forced_width: Some(base_inner_w),
                bfc: true,
                rtl: pair.rtl,
                ..Place::default()
            },
        );
        let base_h = b_mt + base_res.height + b_mb;
        let base_baseline = base_res
            .last_baseline
            .or(base_res.first_baseline)
            .unwrap_or(base_y + b_mt + base_res.height);
        y += base_h;

        // 3. Lay out `under` annotations below the base.
        for &(lvl, rt_w) in &under_indices {
            let ann = &pair.annotations[lvl];
            let mt = margin(&ann.box_.style.margin[0], main_w);
            let mb = margin(&ann.box_.style.margin[2], main_w);
            let ml = margin(&ann.box_.style.margin[3], main_w);
            let mr = margin(&ann.box_.style.margin[1], main_w);
            let inner_w = (rt_w - ml - mr).max(0.0);
            let dx = align_offset(ann.align, main_w, rt_w, pair.rtl);
            let r = self.layout_block(
                &ann.box_,
                Place {
                    x: cx + dx,
                    y: y + mt,
                    cw: main_w.max(rt_w),
                    forced_width: Some(inner_w),
                    bfc: true,
                    rtl: pair.rtl,
                    ..Place::default()
                },
            );
            y += mt + r.height + mb;
        }

        // 4. Lay out `inter-character` annotations to the right of the base.
        let mut ic_x = cx + main_w;
        for &(lvl, rt_w) in &ic_indices {
            let ann = &pair.annotations[lvl];
            let ml = margin(&ann.box_.style.margin[3], rt_w);
            let mr = margin(&ann.box_.style.margin[1], rt_w);
            let inner_w = (rt_w - ml - mr).max(0.0);
            let mark = self.mark();
            let r = self.layout_block(
                &ann.box_,
                Place {
                    x: ic_x,
                    y: base_y,
                    cw: rt_w,
                    forced_width: Some(inner_w),
                    bfc: true,
                    rtl: pair.rtl,
                    ..Place::default()
                },
            );
            let dy = (base_h - r.height) * 0.5;
            if dy.abs() > 1e-4 {
                let end_m = self.mark();
                self.translate(mark, end_m, 0.0, dy);
            }
            ic_x += rt_w;
        }

        ((y - cy).max(0.0), Some(base_baseline), Some(base_baseline))
    }
}
