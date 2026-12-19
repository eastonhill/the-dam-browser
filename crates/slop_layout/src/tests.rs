use super::*;
use slop_css::MediaEnv;

thread_local! {
    /// Element scroll offsets for the next `render` of this test.
    static SCROLL: std::cell::RefCell<HashMap<NodeId, ScrollOffset>> = Default::default();
}

fn render(html: &str, width: f32) -> (Document, LayoutResult) {
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width, height: 600.0, device_pixel_ratio: 1.0 });
    let mut fonts = FontLibrary::new();
    let images: HashMap<NodeId, (f32, f32)> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| (e.is_html("img") || e.is_html("video")) && e.attr("data-natural").is_some()))
        .map(|n| {
            let (w, h) = doc.element(n).unwrap().attr("data-natural").unwrap().split_once('x').unwrap();
            (n, (w.parse().unwrap(), h.parse().unwrap()))
        })
        .collect();
    let backgrounds = [("a.png".to_string(), IntrinsicSize::fixed(10.0, 20.0)), ("wide.png".to_string(), IntrinsicSize::fixed(400.0, 100.0))].into_iter().collect();
    let result = layout_with(&doc, &styles, &mut fonts, Viewport { width, height: 600.0 }, &Resources { images, backgrounds, focus: None, scroll: SCROLL.with(|s| s.borrow().clone()) });
    (doc, result)
}

fn texts(r: &LayoutResult) -> Vec<(String, f32, f32)> {
    r.items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::Text { text, x, baseline, .. } => Some((text.clone(), *x, *baseline)),
            _ => None,
        })
        .collect()
}

fn text(r: &LayoutResult, s: &str) -> (f32, f32) {
    let t = texts(r);
    let found = t.iter().find(|x| x.0 == s).unwrap_or_else(|| panic!("{s:?} not in {t:?}"));
    (found.1, found.2)
}

/// Rectangles of a given colour: (x, y, w, h).
fn rects(r: &LayoutResult, color: u32) -> Vec<(f32, f32, f32, f32)> {
    r.items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::Rect { x, y, w, h, color: c, .. } if *c == color => Some((*x, *y, *w, *h)),
            _ => None,
        })
        .collect()
}

const RED: u32 = 0xff0000;
const BLUE: u32 = 0x0000ff;
const GREEN: u32 = 0x008000;

fn has_fonts() -> bool {
    slop_gfx::load_system_font(slop_gfx::FontKind::Regular).is_some()
}

#[test]
fn margins_collapse_and_centering() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:8px} h1{margin:20px 0;font-size:20px;line-height:20px} p{margin:10px 0;line-height:20px;font-size:16px}
         .c{width:200px;margin:0 auto;background:#eee}</style>
         <h1>Title</h1><p>One</p><p>Two</p><div class=c>Mid</div>",
        800.0,
    );
    let title = text(&r, "Title");
    let (one, two) = (text(&r, "One"), text(&r, "Two"));
    // body margin (8) collapses with h1 margin (20): the h1 line box starts at y=20.
    assert!((title.1 - (20.0 + 15.0)).abs() < 6.0, "title baseline {}", title.1);
    // p margins collapse with each other: 20px line + 10px gap between baselines.
    assert!((two.1 - one.1 - 30.0).abs() < 0.5);
    // The centred box: (800 - 16 - 200) / 2 + 8 = 300.
    assert_eq!(rects(&r, 0xeeeeee)[0].0, 300.0);
}

#[test]
fn wrapping_alignment_and_links() {
    if !has_fonts() {
        return;
    }
    let (doc, r) = render(
        "<div style='width:120px;text-align:right'>aaa bbb ccc ddd eee fff ggg</div>\
         <p><a href='/x'>link text</a></p>",
        400.0,
    );
    let t = texts(&r);
    let lines: std::collections::BTreeSet<i32> = t.iter().filter(|x| !x.0.contains("link")).map(|x| x.2 as i32).collect();
    assert!(lines.len() >= 2, "should wrap: {t:?}");
    for (text, x, _) in t.iter().filter(|x| !x.0.contains("link")) {
        assert!(*x >= 8.0 && *x < 128.0, "{text} at {x}");
    }
    let link = text(&r, "link text");
    let node = r.link_at(link.0 + 2.0, link.1 - 4.0).expect("link should be hit");
    assert_eq!(doc.element(node).unwrap().attr("href"), Some("/x"));
}

#[test]
fn flexbox_rows() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} nav{display:flex;gap:10px;align-items:center} .push{margin-left:auto}
         .grow{display:flex} .grow div{flex:1}</style>
         <nav><a href=a>One</a><span>Two</span><b class=push>Login</b></nav>
         <div class=grow><div>L</div><div>R</div></div>",
        600.0,
    );
    let (one, two, login) = (text(&r, "One"), text(&r, "Two"), text(&r, "Login"));
    assert!((one.1 - two.1).abs() < 0.5 && (two.1 - login.1).abs() < 0.5, "same row");
    assert!(two.0 > one.0 + 20.0);
    assert!(login.0 > 500.0, "auto margin pushes Login right: {}", login.0);
    // flex: 1 splits the row in half.
    assert!((text(&r, "R").0 - 300.0).abs() < 1.0);
    assert!(text(&r, "L").0 < 1.0);
}

#[test]
fn flexbox_details() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .o{display:flex} .o b{order:-1}
         .rev{display:flex;flex-direction:row-reverse}
         .base{display:flex;align-items:baseline} .big{font-size:40px}
         .wr{display:flex;flex-wrap:wrap-reverse;width:100px} .wr div{width:60px;height:10px}
         .col{display:flex;flex-direction:column;height:100px} .col .g{flex:1;background:red} .col .f{height:20px;background:blue}
         .mid{display:flex;height:80px;align-items:center} .mid div{height:20px;width:20px;background:green}</style>
         <div class=o><span>second</span><b>first</b></div>
         <div class=rev><span>ra</span><span>rb</span></div>
         <div class=base><span class=big>Big</span><span>small</span></div>
         <div class=wr><div style='background:red'></div><div style='background:blue'></div></div>
         <div class=col><div class=g></div><div class=f></div></div>
         <div class=mid><div></div></div>",
        400.0,
    );
    assert!(text(&r, "first").0 < text(&r, "second").0, "order");
    assert!(text(&r, "ra").0 > text(&r, "rb").0, "row-reverse");
    assert!(text(&r, "ra").0 > 300.0, "row-reverse starts at the right edge");
    assert!((text(&r, "Big").1 - text(&r, "small").1).abs() < 0.5, "shared baseline");
    let (red, blue) = (rects(&r, RED), rects(&r, BLUE));
    // wrap-reverse: the second line sits above the first.
    assert!(blue[0].1 < red[0].1, "wrap-reverse: blue {blue:?} red {red:?}");
    // The growing column item takes the 80px the fixed one leaves.
    assert!((red[1].3 - 80.0).abs() < 0.5, "column grow: {red:?}");
    assert!((blue[1].1 - red[1].1 - 80.0).abs() < 0.5);
    // align-items: center in a definite-height row.
    let green = rects(&r, GREEN)[0];
    let mid_top = blue[1].1 + 20.0;
    assert!((green.1 - (mid_top + 30.0)).abs() < 0.5, "centred: {green:?} in row at {mid_top}");
}

#[test]
fn floats_shorten_lines_and_clear() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px;line-height:20px} .l{float:left;width:100px;height:50px;background:red}
         .r{float:right;width:50px;height:30px;background:blue} .c{clear:both} .root{overflow:hidden;background:green}</style>
         <div class=l></div><div class=r></div>
         <p style='margin:0'>one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen</p>
         <div class=c>cleared</div>
         <div class=root><div class=l></div></div><div>after</div>",
        300.0,
    );
    assert_eq!(rects(&r, RED)[0], (0.0, 0.0, 100.0, 50.0));
    assert_eq!(rects(&r, BLUE)[0], (250.0, 0.0, 50.0, 30.0));
    let t = texts(&r);
    // Lines beside the floats start right of the left float and end before the right one.
    let first_line: Vec<_> = t.iter().filter(|x| x.2 < 20.0).collect();
    assert!(first_line.iter().all(|x| x.1 >= 100.0 && x.1 < 250.0), "{first_line:?}");
    // Lines below the left float use the full width again.
    assert!(t.iter().any(|x| x.2 > 50.0 && x.1 < 1.0 && x.0 != "cleared" && x.0 != "after"), "{t:?}");
    let cleared = text(&r, "cleared");
    assert!(cleared.1 > 50.0 && cleared.0 < 1.0);
    // A block formatting context root contains its float.
    let green = rects(&r, GREEN)[0];
    assert_eq!(green.3, 50.0);
    assert!(text(&r, "after").1 > green.1 + 50.0);
}

#[test]
fn float_shrinks_to_fit_and_inline_float() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .f{float:right;background:red} img{float:left}</style>
         <div class=f>tiny</div><p style='margin:0'>text <img width=40 height=40 data-natural=80x80> flows around</p>",
        400.0,
    );
    let red = rects(&r, RED)[0];
    assert!(red.2 < 100.0 && (red.0 + red.2 - 400.0).abs() < 0.5, "shrink-to-fit at the right edge: {red:?}");
    let image = r.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, w, h, .. } => Some((*x, *w, *h)),
        _ => None,
    });
    assert_eq!(image, Some((0.0, 40.0, 40.0)));
    assert!(text(&r, "text flows around").0 >= 40.0, "the line starts right of the float");
}

#[test]
fn positioning() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .box{position:relative;width:200px;height:100px;margin:50px;background:green}
         .tr{position:absolute;top:10px;right:10px;width:20px;height:20px;background:red}
         .fill{position:absolute;inset:auto 0 0 0;height:5px;background:blue}
         .rel{display:inline-block;position:relative;left:30px;top:5px}
         .fix{position:fixed;top:0;left:0;right:0;height:40px;background:#123456}
         .under{position:absolute;z-index:-1;top:0;left:0;width:10px;height:10px;background:#abcdef}</style>
         <div class=box><div class=tr></div><div class=fill></div><span class=rel>moved</span><span>still</span></div>
         <div class=fix>bar</div><div class=under></div><p>tail</p>",
        400.0,
    );
    assert_eq!(rects(&r, GREEN)[0], (50.0, 50.0, 200.0, 100.0));
    assert_eq!(rects(&r, RED)[0], (220.0, 60.0, 20.0, 20.0));
    assert_eq!(rects(&r, BLUE)[0], (50.0, 145.0, 200.0, 5.0));
    // Relative positioning moves the text but not what follows it.
    let (moved, still) = (text(&r, "moved"), text(&r, "still"));
    assert!((moved.0 - 80.0).abs() < 0.5, "moved at {}", moved.0);
    assert!((moved.1 - still.1 - 5.0).abs() < 0.5);
    // Fixed content is in viewport coordinates, between PushFixed and PopFixed.
    let bar = r.items.iter().position(|i| matches!(i, DisplayItem::Rect { x, y, w, h, color: 0x123456, .. } if (*x, *y, *w, *h) == (0.0, 0.0, 400.0, 40.0))).unwrap();
    assert!(r.items[..bar].iter().rev().find(|i| matches!(i, DisplayItem::PushFixed | DisplayItem::PopFixed)).is_some_and(|i| matches!(i, DisplayItem::PushFixed)));
    assert!(r.items[bar..].iter().any(|i| matches!(i, DisplayItem::PopFixed)));
    // Positioned layers paint after in-flow content; negative z-index before it.
    let index = |c: u32| r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == c)).unwrap();
    let tail = r.items.iter().position(|i| matches!(i, DisplayItem::Text { text, .. } if text == "tail")).unwrap();
    assert!(index(RED) > tail, "absolute boxes paint on top");
    assert!(index(0xabcdef) < index(GREEN), "negative z-index paints underneath");
    assert!(!r.items.iter().any(|i| matches!(i, DisplayItem::PushLayer { .. } | DisplayItem::PopLayer)));
}

#[test]
fn grid_tracks_and_placement() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:100px 1fr 2fr;gap:10px;width:430px}
         .g div{height:20px} .a{background:red} .b{background:blue;grid-column:2 / span 2} .c{background:green;grid-column:3;grid-row:1}
         .areas{display:grid;grid-template-areas:'head head' 'side main';grid-template-columns:50px 150px;width:200px}
         .areas .h{grid-area:head;background:#111111;height:10px} .areas .m{grid-area:main;background:#222222;height:30px}
         .areas .s{grid-area:side;background:#333333}
         .fill{display:grid;grid-template-columns:repeat(auto-fill,minmax(90px,1fr));width:300px} .fill div{background:#444444;height:5px}</style>
         <div class=g><div class=a></div><div class=c></div><div class=b></div></div>
         <div class=areas><div class=m></div><div class=s></div><div class=h></div></div>
         <div class=fill><div></div><div></div><div></div><div></div></div>",
        600.0,
    );
    assert_eq!(rects(&r, RED)[0], (0.0, 0.0, 100.0, 20.0));
    // 1fr and 2fr share 430 - 100 - 20 = 310.
    let green = rects(&r, GREEN)[0];
    assert!((green.0 - (110.0 + 310.0 / 3.0 + 10.0)).abs() < 0.5 && green.1 == 0.0, "{green:?}");
    // The spanning item cannot fit in row 1 beside the others, so it goes to row 2.
    let blue = rects(&r, BLUE)[0];
    assert!((blue.0 - 110.0).abs() < 0.5 && (blue.1 - 30.0).abs() < 0.5 && (blue.2 - 320.0).abs() < 0.5, "{blue:?}");
    let top = 50.0;
    assert_eq!(rects(&r, 0x111111)[0], (0.0, top, 200.0, 10.0));
    assert_eq!(rects(&r, 0x222222)[0], (50.0, top + 10.0, 150.0, 30.0));
    // The side item stretches to the row's height.
    assert_eq!(rects(&r, 0x333333)[0], (0.0, top + 10.0, 50.0, 30.0));
    // auto-fill: three 100px columns fit in 300px, so the fourth item wraps.
    let cells = rects(&r, 0x444444);
    assert_eq!(cells.len(), 4);
    assert!((cells[2].0 - 200.0).abs() < 0.5 && (cells[2].2 - 100.0).abs() < 0.5, "{cells:?}");
    assert!(cells[3].0 == 0.0 && cells[3].1 > cells[0].1);
}

#[test]
fn pseudo_elements_and_inline_blocks() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .q::before{content:'[ '} .q::after{content:' ]';display:block}
         .ib{display:inline-block;width:50px;height:30px;background:red;vertical-align:top}
         .pad{display:inline-block;padding:10px;background:blue}</style>
         <p class=q style='margin:0'>mid</p>
         <div>a <span class=ib></span><span class=ib></span> <span class=pad>in</span></div>",
        400.0,
    );
    let t = texts(&r);
    assert!(t.iter().any(|x| x.0.starts_with('[')), "{t:?}");
    let close = t.iter().find(|x| x.0.contains(']')).unwrap();
    assert!(text(&r, "mid").0 > text(&r, "[").0);
    assert!(close.2 > text(&r, "mid").1 + 5.0, "display:block ::after is on its own line: {t:?}");
    let red = rects(&r, RED);
    assert_eq!(red.len(), 2);
    assert_eq!((red[0].2, red[0].3), (50.0, 30.0));
    assert!((red[1].0 - red[0].0 - 50.0).abs() < 0.5 && red[0].1 == red[1].1, "side by side: {red:?}");
    let blue = rects(&r, BLUE)[0];
    let inner = text(&r, "in");
    assert!((inner.0 - blue.0 - 10.0).abs() < 0.5, "padding inside the inline-block");
    assert!(blue.2 < 80.0, "shrink-to-fit: {blue:?}");
}

#[test]
fn images_keep_their_aspect_ratio() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .w img{max-width:100%;height:auto} .w{width:100px}</style>
         <div class=w><img width=400 height=200 data-natural=400x200></div><img data-natural=30x20><img width=60 data-natural=30x20>",
        400.0,
    );
    let sizes: Vec<(f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Image { w, h, .. } => Some((*w, *h)),
        _ => None,
    }).collect();
    assert_eq!(sizes, vec![(100.0, 50.0), (30.0, 20.0), (60.0, 40.0)]);
}

#[test]
fn overflow_clips_positioned_descendants() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .c{overflow:hidden;width:100px;height:50px} .p{position:relative}
         .rel{position:relative;width:300px;height:10px;background:red} .abs{position:absolute;left:0;top:0;width:300px;height:10px;background:blue}
         .out{position:relative} .free{position:absolute;left:0;top:60px;width:300px;height:10px;background:green}</style>
         <div class=c><div class=rel></div></div>
         <div class='c p'><div class=abs></div></div>
         <div class=out><div class=c><div class=free></div></div></div>",
        400.0,
    );
    // Is the item of this colour between a PushClip and its PopClip?
    let clipped = |c: u32| {
        let mut depth = 0;
        for i in &r.items {
            match i {
                DisplayItem::PushClip { .. } => depth += 1,
                DisplayItem::PopClip => depth -= 1,
                DisplayItem::Rect { color, .. } if *color == c => return depth > 0,
                _ => {}
            }
        }
        panic!("no rect")
    };
    assert!(clipped(RED), "a relatively positioned child");
    assert!(clipped(BLUE), "an absolute child of the positioned clipping box");
    assert!(!clipped(0x008000), "an absolute child whose containing block is outside");
}

#[test]
fn stretched_grid_items_are_definite() {
    if !has_fonts() {
        return;
    }
    // Cards fill their row: the tall one sets it, the short one's child is 100% of it.
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:1fr 1fr} .card{height:100%;background:red}
         .tall{height:80px}</style><div class=g><div><div class=card>a</div></div><div><div class=tall></div></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].3, 80.0);
}

#[test]
fn clip_path_inset_cuts_shadows() {
    if !has_fonts() {
        return;
    }
    // The full-bleed trick: a huge spread shadow, cut to the box's own rows.
    let (_, r) = render(
        "<style>body{margin:0} .f{margin:30px 50px;height:20px;background:red;box-shadow:0 0 0 1000px red;clip-path:inset(0 -1000px)}</style><div class=f></div>",
        400.0,
    );
    let clip = r.items.iter().find_map(|i| match i {
        DisplayItem::PushClip { x, y, w, h, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    assert_eq!(clip, Some((-950.0, 30.0, 2300.0, 20.0)));
}

/// clip-path's reference box (CSS Masking 1, 8.1): a shape resolves
/// against the content, padding or margin box, and a box alone clips to it.
#[test]
fn clip_path_reference_boxes() {
    if !has_fonts() {
        return;
    }
    let clip = |css: &str| {
        let (_, r) = render(&format!("<style>body{{margin:0}} div{{margin:5px;border:10px solid;padding:20px;width:100px;height:50px;clip-path:{css}}}</style><div></div>"), 400.0);
        r.items.iter().find_map(|i| match i {
            DisplayItem::PushClip { x, y, w, h, positioned: true, .. } => Some((*x, *y, *w, *h)),
            _ => None,
        })
    };
    assert_eq!(clip("inset(0) content-box"), Some((35.0, 35.0, 100.0, 50.0)));
    assert_eq!(clip("padding-box"), Some((15.0, 15.0, 140.0, 90.0)));
    assert_eq!(clip("margin-box inset(0)"), Some((0.0, 0.0, 170.0, 120.0)));
    assert_eq!(clip("border-box circle(10px at 0 0)"), Some((-5.0, -5.0, 20.0, 20.0)));
    // polygon(): carried on the layer, in border-box coordinates.
    let (_, r) = render("<style>body{margin:0} div{border:10px solid;width:100px;height:50px;clip-path:polygon(0 0,100% 0,0 100%) content-box}</style><div></div>", 400.0);
    let poly = r.items.iter().find_map(|i| match i {
        DisplayItem::PushTransform(t) => t.clip_polygon.clone(),
        _ => None,
    });
    assert_eq!(poly.map(|p| p.1.clone()), Some(vec![[10.0, 10.0], [110.0, 10.0], [10.0, 60.0]]));
}

#[test]
fn transforms_wrap_their_box() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .r{width:40px;height:20px;background:red;transform:rotate(90deg) scale(2)} .b{height:10px;background:blue}</style>
         <div class=r></div><div class=b></div>",
        400.0,
    );
    let push = r.items.iter().position(|i| matches!(i, DisplayItem::PushTransform(_))).expect("a transform");
    let red = r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == RED)).unwrap();
    let pop = r.items.iter().position(|i| matches!(i, DisplayItem::PopTransform)).unwrap();
    assert!(push < red && red < pop);
    let DisplayItem::PushTransform(t) = &r.items[push] else { unreachable!() };
    assert_eq!(t.origin, [20.0, 10.0]);
    let m: Vec<f32> = t.matrix.iter().map(|v| (v * 1000.0).round() / 1000.0).collect();
    assert_eq!(m, vec![0.0, 2.0, -2.0, 0.0]);
    // Layout is unaffected: the next box follows the untransformed one.
    assert_eq!(rects(&r, BLUE)[0].1, 20.0);
}

#[test]
fn columns_spread_content() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .c{column-count:2;column-gap:20px;width:420px} .c div{height:30px;background:red} .after{height:5px;background:blue}</style>
         <div class=c><div></div><div></div><div></div><div></div></div><div class=after></div>",
        800.0,
    );
    let mut at: Vec<(f32, f32)> = rects(&r, RED).iter().map(|r| (r.0, r.1)).collect();
    at.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(at, vec![(0.0, 0.0), (0.0, 30.0), (220.0, 0.0), (220.0, 30.0)]);
    assert_eq!(rects(&r, BLUE)[0].1, 60.0, "the box is as tall as a column");
}

#[test]
fn text_shadows_go_under_the_text() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render("<style>body{margin:0} p{text-shadow:2px 3px red;color:blue}</style><p>x</p>", 400.0);
    let texts: Vec<(f32, u32)> = r.items.iter().filter_map(|i| match i { DisplayItem::Text { x, color, .. } => Some((*x, *color)), _ => None }).collect();
    assert_eq!(texts, vec![(2.0, RED), (0.0, BLUE)]);
}

#[test]
fn line_clamp_counts_atomic_inlines_as_part_of_the_parent_line() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font:16px/24px sans-serif}
         .title{display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:2;overflow:hidden}
         .badge{display:inline-block} .icon{display:inline-flex} .after{height:5px;background:red}</style>
         <div class=title>Channel<span class=badge><span class=icon>icon</span></span><br>Second<br><span class=badge>Third</span></div>
         <div class=after></div>",
        500.0,
    );
    let content = texts(&r).into_iter().map(|t| t.0).collect::<String>();
    assert!(content.contains("Channel") && content.contains("icon") && content.contains("Second"), "{content:?}");
    assert!(!content.contains("Third") && content.ends_with('…'), "{content:?}");
    assert_eq!(rects(&r, RED)[0].1, 48.0);
}

#[test]
fn line_clamp_still_counts_lines_of_in_flow_blocks() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;line-height:24px}
         .title{display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:2;overflow:hidden}
         .after{height:5px;background:red}</style>
         <div class=title><div>First</div><div>Second</div><div>Third</div></div><div class=after></div>",
        500.0,
    );
    assert_eq!(rects(&r, RED)[0].1, 48.0);
}

#[test]
fn line_clamp_cuts_to_n_lines() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px;line-height:20px} p{margin:0;width:120px;display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:2;overflow:hidden}
         .after{height:5px;background:red}</style><p>one two three four five six seven eight nine ten eleven twelve</p><div class=after></div>",
        400.0,
    );
    let texts: Vec<&str> = r.items.iter().filter_map(|i| match i { DisplayItem::Text { text, .. } => Some(text.as_str()), _ => None }).collect();
    assert!(texts.last().unwrap().ends_with('…'), "{texts:?}");
    assert_eq!(rects(&r, RED)[0].1, 40.0, "two lines tall");
}

#[test]
fn flex_columns_wrap_in_a_fixed_height() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .g{display:flex;flex-flow:column wrap;height:40px;column-gap:10px} .g div{height:20px;width:30px;background:red} .g .w{width:50px}</style>
         <div class=g><div></div><div class=w></div><div></div><div></div><div></div></div>",
        400.0,
    );
    let mut at: Vec<(f32, f32)> = rects(&r, RED).iter().map(|r| (r.0, r.1)).collect();
    at.sort_by(|a, b| a.partial_cmp(b).unwrap());
    // Two per column, the lines as wide as their widest item. The 270px
    // left over in the 400px container go to the three lines equally:
    // `align-content: normal` stretches flex lines (CSS Flexbox 9.4 step
    // 15, CSS Align 3 5.4).
    assert_eq!(at, vec![(0.0, 0.0), (0.0, 20.0), (150.0, 0.0), (150.0, 20.0), (280.0, 0.0)]);
}

#[test]
fn replaced_percentage_heights() {
    if !has_fonts() {
        return;
    }
    // An absolutely positioned image fills its positioned parent, and a
    // block-level image gets no line strut.
    let (_, r) = render(
        "<style>body{margin:0;font-size:32px} .p{position:relative;width:50px;height:18px} .p img{position:absolute;top:0;left:0;width:100%;height:100%}
         .b{display:block}</style><div class=p><img data-natural=300x150></div><img class=b data-natural=10x10>",
        400.0,
    );
    let mut boxes: Vec<(f32, f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Image { y, w, h, .. } => Some((*y, *w, *h)),
        _ => None,
    }).collect();
    boxes.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(boxes, vec![(0.0, 50.0, 18.0), (18.0, 10.0, 10.0)]);
}

#[test]
fn overflow_clips_and_caption_side() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .clip{overflow:hidden;height:20px;width:50px} caption{caption-side:bottom}</style>
         <div class=clip>tall<br>content<br>here</div>
         <table><caption>below</caption><tr><td>cell</td></tr></table>",
        400.0,
    );
    let clip = r.items.iter().find_map(|i| match i {
        DisplayItem::PushClip { x, y, w, h, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    assert_eq!(clip, Some((0.0, 0.0, 50.0, 20.0)));
    assert_eq!(r.items.iter().filter(|i| matches!(i, DisplayItem::PopClip)).count(), 1);
    assert!(text(&r, "below").1 > text(&r, "cell").1, "caption goes below the rows");
}

#[test]
fn figure_as_table_with_caption() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>figure{display:table;margin:0} figcaption{display:table-caption;caption-side:bottom}</style>\
         <figure><img width=200 height=100><figcaption>A caption that is long enough to wrap if it must</figcaption></figure>",
        800.0,
    );
    let t = texts(&r);
    assert!(!t.is_empty());
    let lines: std::collections::BTreeSet<i32> = t.iter().map(|x| x.2 as i32).collect();
    assert!(lines.len() <= 3, "caption should not wrap per character: {t:?}");
}

#[test]
fn tables_and_lists() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<table width=300 cellspacing=0 cellpadding=0><tr><td>a</td><td>b</td></tr><tr><td colspan=2>wide</td></tr></table>\
         <ol start=3><li>x</li><li>y</li></ol><ul><li>z</li></ul>",
        800.0,
    );
    let t = texts(&r);
    let (a, b) = (text(&r, "a"), text(&r, "b"));
    assert!((a.1 - b.1).abs() < 0.1, "cells share a row");
    assert!(b.0 > a.0 + 50.0, "second column is to the right");
    assert!(t.iter().any(|x| x.0 == "3."));
    assert!(t.iter().any(|x| x.0 == "4."));
    assert!(t.iter().any(|x| x.0 == "•"));
    assert!(r.text().contains("wide"));
}

/// Background tiles, flattened: (url or "gradient", x, y, w, h).
fn tiles(r: &LayoutResult) -> Vec<(String, f32, f32, f32, f32)> {
    let mut out = Vec::new();
    for i in &r.items {
        if let DisplayItem::Backgrounds { items, .. } = i {
            for t in items {
                match t {
                    DisplayItem::Picture { x, y, w, h, url, .. } => out.push((url.to_string(), *x, *y, *w, *h)),
                    DisplayItem::Gradient { x, y, w, h, .. } => out.push(("gradient".into(), *x, *y, *w, *h)),
                    _ => {}
                }
            }
        }
    }
    out
}

#[test]
fn background_images_and_gradients() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .r{height:50px;width:35px;background:url(a.png) repeat-x 5px 0}
         .c{height:100px;width:200px;background:url(wide.png) no-repeat center / contain}
         .g{height:40px;width:100px;background-image:linear-gradient(red, blue)}
         .grow{display:flex;height:80px} .grow div{width:10px;background:url(a.png) no-repeat bottom}
         .missing{height:10px;background:url(not-loaded.png)}</style>
         <div class=r></div><div class=c></div><div class=g></div><div class=grow><div></div></div><div class=missing></div>",
        400.0,
    );
    let t = tiles(&r);
    // repeat-x from x=5 covers 0..35: tiles at -5, 5, 15, 25.
    let row: Vec<f32> = t.iter().filter(|t| t.0 == "a.png" && t.2 == 0.0).map(|t| t.1).collect();
    assert_eq!(row, vec![-5.0, 5.0, 15.0, 25.0]);
    // contain: 400x100 into 200x100 is 200x50, centred vertically.
    assert!(t.contains(&("wide.png".into(), 0.0, 75.0, 200.0, 50.0)), "{t:?}");
    assert!(t.contains(&("gradient".into(), 0.0, 150.0, 100.0, 40.0)), "{t:?}");
    // A stretched flex item's background is positioned in its final height.
    assert!(t.contains(&("a.png".into(), 0.0, 190.0 + 80.0 - 20.0, 10.0, 20.0)), "{t:?}");
    assert!(!t.iter().any(|t| t.0 == "not-loaded.png"));
}

#[test]
fn masked_boxes_paint_their_colour_through_the_mask() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} i{display:block;width:40px;height:30px;background-color:#ff0000}
         .m{mask:url(a.png) no-repeat center / 20px} .s{display:inline;-webkit-mask-image:url(a.png)}</style>
         <i class=m></i><p><span class=s>x</span></p>",
        200.0,
    );
    // No plain red rectangle: the colour only shows through the mask.
    assert!(!r.items.iter().any(|i| matches!(i, DisplayItem::Rect { color: 0xff0000, .. } | DisplayItem::RoundRect { color: 0xff0000, .. })));
    let mask = r
        .items
        .iter()
        .find_map(|i| match i {
            DisplayItem::Backgrounds { paint, mask: Some(m), .. } => Some((*paint, m)),
            _ => None,
        })
        .expect("a masked background");
    assert_eq!(mask.0, [0.0, 0.0, 40.0, 30.0]);
    assert_eq!((mask.1.color, mask.1.alpha), (0xff0000, 255));
    // a.png is 10x20; 20px wide keeps the ratio: 20x40, centred in the border box.
    let tiles: Vec<_> = mask.1.items.iter().filter_map(|t| if let DisplayItem::Picture { x, y, w, h, .. } = t { Some((*x, *y, *w, *h)) } else { None }).collect();
    assert_eq!(tiles, vec![(10.0, -5.0, 20.0, 40.0)]);
}

#[test]
fn gradient_background_clips_to_border_radius() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .btn{display:inline-block;width:120px;height:40px;border-radius:12px;background:linear-gradient(180deg,#ff9a1f,#ea4b03)}</style><a class=btn>Go</a>",
        300.0,
    );
    let bg_radii = r
        .items
        .iter()
        .find_map(|i| match i {
            DisplayItem::Backgrounds { items, .. } => items.iter().find_map(|sub| match sub {
                DisplayItem::PushClip { radii, .. } => Some(*radii),
                _ => None,
            }),
            _ => None,
        })
        .expect("gradient background PushClip");
    assert_eq!(bg_radii, [12.0; 4]);
}

#[test]
fn stacking_contexts_contain_negative_layers() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .page{background:#ffffff} .hero{position:relative;z-index:0;height:50px}
         .pic{position:absolute;z-index:-1;inset:0;background:#ff0000} .over{position:relative;z-index:2;background:#0000ff;height:10px}</style>
         <div class=page><div class=hero><div class=pic></div>text</div></div><div class=over></div>",
        200.0,
    );
    let index = |c: u32| r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == c)).unwrap();
    // The red picture sits below the hero's text but above the page's white background.
    assert!(index(0xffffff) < index(RED), "page background first");
    let text = r.items.iter().position(|i| matches!(i, DisplayItem::Text { text, .. } if text == "text")).unwrap();
    assert!(index(RED) < text, "negative layer below the context's content");
    assert!(index(BLUE) > text, "z-index 2 above");
    assert!(!r.items.iter().any(|i| matches!(i, DisplayItem::LayerContent | DisplayItem::PushLayer { .. })));
}

#[test]
fn positioned_boxes_paint_in_document_order() {
    if !has_fonts() {
        return;
    }
    // An absolute overlay comes first in the tree, so a later relatively
    // positioned box (z-index: auto) paints over it.
    let (_, r) = render(
        "<style>body{margin:0} .s{position:relative;height:60px} .o{position:absolute;inset:0;background:#ff0000}
         .g{position:relative}</style><div class=s><div class=o></div><div class=g>text</div></div>",
        200.0,
    );
    let red = r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == RED)).unwrap();
    let text = r.items.iter().position(|i| matches!(i, DisplayItem::Text { text, .. } if text == "text")).unwrap();
    assert!(red < text, "overlay below the later positioned content");
}

#[test]
fn aspect_ratio_sets_automatic_heights() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} .a{width:320px;aspect-ratio:16/9;background:red} .b{width:100px;aspect-ratio:1;background:blue;padding:10px;box-sizing:border-box}
         .c{width:100px;aspect-ratio:4;background:green}</style>
         <div class=a></div><div class=b></div><div class=c>so much text that it cannot fit in a box this short</div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].3, 180.0);
    assert_eq!(rects(&r, BLUE)[0].3, 100.0);
    assert!(rects(&r, GREEN)[0].3 > 25.0, "content makes a visible box taller");
}

#[test]
fn abspos_aspect_ratio_derives_width_from_percentage_height() {
    if !has_fonts() {
        return;
    }
    // YouTube inline hover preview: `position: absolute; width: auto;
    // height: calc(100% + 2px); aspect-ratio: 16 / 9;` inside a definite-height
    // wrapper must derive its width from the resolved height × aspect-ratio.
    let (_, r) = render(
        "<style>body{margin:0}
         .wrap{position:relative;width:316px;height:178px}
         .inner{position:absolute;top:-1px;left:-1.78px;height:calc(100% + 2px);aspect-ratio:16/9;background:red}</style>
         <div class=wrap><div class=inner></div></div>",
        400.0,
    );
    let rect = rects(&r, RED)[0];
    assert!((rect.3 - 180.0).abs() < 0.5, "height should be 180px, got {}", rect.3);
    assert!((rect.2 - 320.0).abs() < 0.5, "width should be 180 * 16/9 = 320px, got {}", rect.2);
}

#[test]
fn translate_raise_spacing_and_ellipsis() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .box{position:relative;width:200px;height:100px}
         .c{position:absolute;left:50%;top:50%;width:40px;height:20px;transform:translate(-50%,-50%);background:red}
         .cut{width:80px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
         .wide{letter-spacing:10px}</style>
         <div class=box><div class=c></div></div>
         <p>x<sup>2</sup> y</p><div class=cut>a very long line of text</div><span class=wide>ab</span>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0], (80.0, 40.0, 40.0, 20.0), "centred by the translation");
    let (x, base) = text(&r, "x");
    let (_, sup) = text(&r, "2");
    assert!(sup < base - 3.0 && x < 1.0, "superscript is raised: {sup} vs {base}");
    let t = texts(&r);
    // The marker is a text of its own, after what is left of the line.
    assert!(t.iter().any(|t| t.0 == "…"), "ellipsis: {t:?}");
    let shown: usize = t.iter().filter(|t| ["a", "very", "long", "line", "of", "text"].iter().any(|w| t.0.starts_with(w))).map(|t| t.0.chars().count()).sum();
    assert!(shown < 14, "the line is cut: {t:?}");
    let (ax, _) = text(&r, "a");
    let (bx, _) = text(&r, "b");
    assert!(bx - ax > 15.0, "letters spread out: {ax} {bx}");
}

#[test]
fn collapsed_table_borders_overlap() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0} table{border-collapse:collapse} td{border:1px solid #123456;width:50px;height:20px;padding:0}</style>
         <table><tr><td></td><td></td></tr><tr><td></td><td></td></tr></table>",
        400.0,
    );
    let borders: Vec<(f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Border { x, y, .. } => Some((*x, *y)),
        _ => None,
    }).collect();
    assert_eq!(borders.len(), 4);
    // Neighbours share one pixel instead of drawing two.
    assert_eq!(borders[1].0 - borders[0].0, 51.0, "{borders:?}");
    assert_eq!(borders[2].1 - borders[0].1, 21.0, "{borders:?}");
}

#[test]
fn inline_boxes_get_backgrounds_and_borders() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} code{background:#ff0000;padding:2px 6px;border:1px solid #0000ff;border-radius:4px}
         .w{width:120px}</style>
         <p>a <code>x</code> b</p><div class=w>aa <code>bbbb cccc dddd</code></div>",
        400.0,
    );
    let (ax, _) = text(&r, "a");
    let (bx, _) = text(&r, " b");
    let (xx, _) = text(&r, "x");
    // The box spans padding and border around "x" and pushes "b" over.
    let boxes: Vec<(f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::RoundRect { x, w, color: 0xff0000, .. } => Some((*x, *w)),
        _ => None,
    }).collect();
    assert!(!boxes.is_empty(), "{:?}", r.items);
    let (bx0, bw0) = boxes[0];
    assert!((xx - bx0 - 7.0).abs() < 0.5, "padding and border before the text: box {bx0} text {xx}");
    assert!(bx >= bx0 + bw0 - 0.01 && ax < bx0);
    // The wrapped element gets a box on each line it covers.
    assert!(boxes.len() >= 3, "{boxes:?}");
}

#[test]
fn grid_content_distribution() {
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:100px 100px;width:400px}
         .g div{height:10px} .c{justify-content:center} .b{justify-content:space-between}
         .v{height:100px;grid-template-rows:20px 20px;align-content:end}</style>
         <div class='g c'><div style='background:red'></div><div style='background:blue'></div></div>
         <div class='g b'><div style='background:green'></div><div style='background:#111111'></div></div>
         <div class='g v'><div style='background:#222222'></div><div></div><div style='background:#333333'></div></div>",
        600.0,
    );
    assert_eq!(rects(&r, RED)[0].0, 100.0, "centred tracks");
    assert_eq!(rects(&r, BLUE)[0].0, 200.0);
    assert_eq!(rects(&r, GREEN)[0].0, 0.0, "space-between");
    assert_eq!(rects(&r, 0x111111)[0].0, 300.0);
    // align-content: end puts both 20px rows at the bottom of the 100px grid.
    let top = 20.0;
    assert_eq!(rects(&r, 0x222222)[0].1, top + 60.0);
    assert_eq!(rects(&r, 0x333333)[0].1, top + 80.0);
}

#[test]
fn stretched_flex_items_are_definite() {
    // Equal-height cards: the short card's inner box is 100% of the stretched item.
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex} .f > div{flex:1} .card{height:100%;background:red}
         .tall{height:80px}</style><div class=f><div><div class=card></div></div><div><div class=tall></div></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0], (0.0, 0.0, 200.0, 80.0));
}

#[test]
fn flex_columns_use_basis_and_shrink() {
    let (_, r) = render(
        "<style>body{margin:0} .app{display:flex;flex-direction:column;height:300px}
         .head{height:50px;background:red} .main{flex:1;min-height:0;overflow:auto;background:blue} .big{height:1000px}
         .foot{height:30px;background:green}
         .split{display:flex;flex-direction:column;height:300px} .one{flex:1;background:#111111} .two{flex:2;background:#222222}
         .page{display:flex;flex-direction:column;min-height:200px} .grow{flex:1;background:#333333} .end{height:20px;background:#444444}</style>
         <div class=app><div class=head></div><div class=main><div class=big></div></div><div class=foot></div></div>
         <div class=split><div class=one><div style='height:120px'></div></div><div class=two></div></div>
         <div class=page><div class=grow></div><div class=end></div></div>",
        400.0,
    );
    // The main pane shrinks to what the header and footer leave.
    assert_eq!(rects(&r, BLUE)[0].3, 220.0);
    assert_eq!(rects(&r, GREEN)[0].1, 270.0);
    // flex: 1 / flex: 2 with zero bases split 300px 1:2, even with content
    // in the first (its 120px minimum is not passed).
    assert_eq!(rects(&r, 0x111111)[0].3, 120.0);
    assert_eq!(rects(&r, 0x222222)[0].3, 180.0);
    // In a min-height column the growing item fills to the minimum.
    assert_eq!(rects(&r, 0x333333)[0], (0.0, 600.0, 400.0, 180.0));
    assert_eq!(rects(&r, 0x444444)[0].1, 780.0);
}

#[test]
fn flex_align_content_with_one_line() {
    let (_, r) = render(
        "<style>body{margin:0} .w{display:flex;flex-wrap:wrap;height:100px;align-content:center} .w div{width:50px;height:20px;background:red}
         .rv{display:flex;flex-wrap:wrap-reverse;height:100px;align-content:flex-start} .rv div{width:50px;height:20px;background:blue}</style>
         <div class=w><div></div></div><div class=rv><div></div></div>",
        400.0,
    );
    // A wrapping container with one line still centres that line.
    assert_eq!(rects(&r, RED)[0].1, 40.0);
    // wrap-reverse packs lines from the bottom.
    assert_eq!(rects(&r, BLUE)[0].1, 180.0);
}

#[test]
fn aspect_ratio_in_flex_and_grid() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex} .thumb{height:90px;aspect-ratio:16/9;background:red} .f .t{width:50px;height:100px}
         .g{display:grid;grid-template-columns:100px 100px} .sq{aspect-ratio:1;background:blue} .tall{height:300px}
         .blk{height:40px;aspect-ratio:2;background:green}</style>
         <div class=f><div class=thumb></div><div class=t></div></div>
         <div class=g><div class=sq></div><div class=tall></div></div>
         <div class=blk></div>",
        400.0,
    );
    // A flex item with a fixed height takes its width from the ratio.
    assert_eq!(rects(&r, RED)[0], (0.0, 0.0, 160.0, 90.0));
    // A grid item with a ratio fills its column and keeps its shape.
    assert_eq!(rects(&r, BLUE)[0], (0.0, 100.0, 100.0, 100.0));
    // So does a block with a fixed height.
    assert_eq!(rects(&r, GREEN)[0], (0.0, 400.0, 80.0, 40.0));
}

#[test]
fn scrolling_grid_items_do_not_blow_out_fr_columns() {
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:1fr 1fr;width:400px}
         .scroll{overflow:auto;background:red;height:10px} .wide{width:900px;height:5px} .b{background:blue;height:10px}</style>
         <div class=g><div class=scroll><div class=wide></div></div><div class=b></div></div>",
        600.0,
    );
    assert_eq!(rects(&r, RED)[0].2, 200.0);
    assert_eq!(rects(&r, BLUE)[0].0, 200.0);
}

#[test]
fn grid_named_lines() {
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:[col] 50px [col] 50px [col] 50px [col] 50px;grid-template-areas:'a a main main'}
         .g div{height:10px} .x{grid-column:col 2 / span col 2;background:red} .y{grid-row:2;grid-column:main-start / main-end;background:blue}</style>
         <div class=g><div class=x></div><div class=y></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0], (50.0, 0.0, 100.0, 10.0));
    // An area's edges are the implicit lines main-start and main-end.
    assert_eq!(rects(&r, BLUE)[0], (100.0, 10.0, 100.0, 10.0));
}

#[test]
fn percentage_gaps_resolve_per_axis() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex;flex-wrap:wrap;width:200px;height:200px;gap:10% 5%;align-content:start}
         .f div{width:100px;height:20px} .a{background:red} .b{background:blue}
         .auto{display:flex;flex-wrap:wrap;width:200px;row-gap:50%} .auto div{width:150px;height:10px}</style>
         <div class=f><div></div><div class=a></div><div class=b></div></div>
         <div class=auto><div style='background:green'></div><div style='background:#111111'></div></div>",
        400.0,
    );
    // The column gap is 5% of the width (100 + 10 + 100 does not fit in
    // 200, so each item gets a line); the row gap 10% of the height.
    assert_eq!(rects(&r, RED)[0], (0.0, 40.0, 100.0, 20.0));
    assert_eq!(rects(&r, BLUE)[0].1, 80.0);
    // With an automatic height a percentage row gap is zero.
    assert_eq!(rects(&r, 0x111111)[0].1, 200.0 + 10.0);
}

#[test]
fn grid_baseline_alignment() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .g{display:grid;grid-template-columns:1fr 1fr 1fr;align-items:baseline}
         .big{font-size:40px} .pad{padding-top:30px}</style>
         <div class=g><div class=big>Big</div><div>small</div><div class=pad>padded</div></div>",
        600.0,
    );
    let (big, small, padded) = (text(&r, "Big").1, text(&r, "small").1, text(&r, "padded").1);
    assert!((big - small).abs() < 0.5 && (small - padded).abs() < 0.5, "shared baseline: {big} {small} {padded}");
}

#[test]
fn overflow_overlay_scroller_shrinks_in_a_column() {
    // A dialog: a fixed-height column with a scrolling body (`overflow-y:
    // overlay`, an old alias of `auto`) and a footer that must stay inside.
    let (_, r) = render(
        "<style>body{margin:0} .m{display:flex;flex-direction:column;height:200px;overflow:hidden}
         .b{flex:1;height:100%;overflow-y:auto;overflow-y:overlay} .b div{height:500px}
         .f{height:40px;background:red}</style>
         <div class=m><div class=b><div></div></div><div class=f></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].1, 160.0);
}

/// The right edge of a text item, measured with the font layout used.
fn right_edge(r: &LayoutResult, s: &str) -> f32 {
    let item = r.items.iter().find(|i| matches!(i, DisplayItem::Text { text, .. } if text == s)).unwrap_or_else(|| panic!("{s:?} not in {:?}", texts(r)));
    let DisplayItem::Text { x, size, text, .. } = item else { unreachable!() };
    let mut fonts = FontLibrary::new();
    let key = fonts.key(&["serif".to_string()], false, false);
    x + fonts.get(key).measure(text, *size)
}

#[test]
fn bidi_reorders_mixed_text() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-family:serif} div{width:300px}</style>
         <div id=a>abc שלום def</div>
         <div id=b dir=rtl>שלום abc עולם</div>
         <div id=c dir=rtl>hello!</div>
         <div id=d>(מחיר: 1,200.50$)</div>",
        400.0,
    );
    let t = texts(&r);
    // Hebrew inside left-to-right text is drawn reversed, in place.
    assert!(t.iter().any(|x| x.0 == "abc םולש def"), "{t:?}");
    // A right-to-left paragraph runs from the right; Latin keeps its order.
    let b = text(&r, "םלוע abc םולש");
    assert!(b.0 > 50.0, "right-aligned by default: {b:?}");
    assert!((right_edge(&r, "םלוע abc םולש") - 300.0).abs() < 1.0);
    // Neutral punctuation at the end goes to the start (right) side: shown first on the left.
    assert!(t.iter().any(|x| x.0 == "!hello"), "{t:?}");
    // Numbers stay left-to-right and brackets are mirrored.
    assert!(t.iter().any(|x| x.0 == "(1,200.50$ :ריחמ)"), "{t:?}");
    // Extracted text (find in page, copy) reads in logical order again.
    let all = r.text();
    assert!(all.contains("abc שלום def") && all.contains("שלום abc עולם"), "{all}");
}

#[test]
fn bidi_isolates_alignment_and_decorations() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-family:serif} p{margin:0;width:300px} .hl{background:#0000ff}</style>
         <p>user <bdi>אבג</bdi>: 3 posts</p>
         <p dir=rtl style='text-align:end'>end</p>
         <p dir=rtl style='text-align:left'>left</p>
         <p dir=rtl>אב <span class=hl>גד</span> הו</p>
         <ul dir=rtl style='width:200px;margin:0'><li>item</li></ul>",
        400.0,
    );
    // An isolate keeps the following ": 3 posts" out of its direction.
    let (user, name, rest) = (text(&r, "user"), text(&r, "גבא"), text(&r, ": 3 posts"));
    assert!(user.0 < name.0 && name.0 < rest.0, "{user:?} {name:?} {rest:?}");
    // text-align: end is left in right-to-left text; left stays left.
    assert!(text(&r, "end").0 < 1.0);
    assert!(text(&r, "left").0 < 1.0);
    // The highlighted span's background follows its reordered text, which
    // sits between the other two words.
    let hl = text(&r, "דג");
    let (first, last) = (text(&r, " בא"), text(&r, "וה"));
    assert!(last.0 < hl.0 && hl.0 < first.0, "{last:?} {hl:?} {first:?}");
    let bg = rects(&r, BLUE);
    assert_eq!(bg.len(), 1);
    assert!((bg[0].0 - hl.0).abs() < 0.5, "{bg:?} vs {hl:?}");
    // Lists indent on the right in right-to-left text.
    assert!((right_edge(&r, "item") - 200.0).abs() < 1.0);
}

#[test]
fn rtl_blocks_and_list_markers() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-family:serif} .box{width:100px;height:10px;background:#0000ff}
         .ltr{width:50px;height:10px;background:#ff0000}</style>
         <div dir=rtl style='width:400px'><div class=box></div><div dir=ltr class=ltr></div>
         <ol style='margin:0;padding:0 40px 0 0'><li>one</li></ol></div>",
        600.0,
    );
    // An over-constrained block sits at the start (right) of a right-to-left
    // container, whatever its own direction.
    assert_eq!(rects(&r, BLUE)[0].0, 300.0);
    assert_eq!(rects(&r, RED)[0].0, 350.0);
    // The marker sits outside the right edge and reads ".1".
    let marker = text(&r, ".1");
    assert!(marker.0 > 360.0, "{marker:?}");
    assert!(right_edge(&r, "one") <= 360.5);
}

#[test]
fn rtl_flex_and_grid() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex;width:300px} .g{display:grid;grid-template-columns:100px 100px;width:300px}
         .a{width:50px;height:10px;background:#0000ff} .b{width:50px;height:10px;background:#ff0000}
         .c{width:50px;height:10px;background:#008000}</style>
         <div dir=rtl>
           <div class=f><div class=a></div><div class=b></div></div>
           <div class=f style='flex-direction:row-reverse'><div class=c></div></div>
           <div class=g><div class=a></div><div class=b></div></div>
           <div class=f><div class=c style='margin-inline-start:auto'></div></div>
         </div>",
        400.0,
    );
    let (blue, red, green) = (rects(&r, BLUE), rects(&r, RED), rects(&r, GREEN));
    // The 300px containers sit at the right of the 400px body (x = 100).
    // A right-to-left row starts at the right.
    assert_eq!((blue[0].0, red[0].0), (350.0, 300.0));
    // Reversed, it starts at the left again.
    assert_eq!(green[0].0, 100.0);
    // Grid columns run from the right; items sit at their column's start (right) edge.
    assert_eq!((blue[1].0, red[1].0), (350.0, 250.0));
    // An auto start margin pushes the item to the end (left).
    assert_eq!(green[1].0, 100.0);
}

#[test]
fn rtl_table_columns() {
    let (_, r) = render(
        "<style>body{margin:0} table{border-spacing:0} td{padding:0;height:10px}</style>
         <table dir=rtl><tr><td style='width:50px;background:#0000ff'></td><td style='width:30px;background:#ff0000'></td></tr></table>",
        400.0,
    );
    // The first column is the rightmost one.
    assert_eq!(rects(&r, BLUE)[0].0, 30.0);
    assert_eq!(rects(&r, RED)[0].0, 0.0);
}

#[test]
fn lines_break_before_decorated_and_isolated_inlines() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<style>body{margin:0;font-family:serif}</style>
         <p style='width:80px'>aaaa bbbb <b style='background:#ff0000'>cccc</b> eeee <bdi>dddd</bdi></p>",
        600.0,
    );
    let (b, c, d) = (text(&r, "aaaa bbbb"), text(&r, "cccc"), text(&r, "dddd"));
    assert!(c.1 > b.1 && c.0 == 0.0, "the space before <b> is a break opportunity: {:?}", texts(&r));
    assert!(d.1 > c.1 && d.0 == 0.0, "and so is the one before <bdi>: {:?}", texts(&r));
    // The background starts with the element on the second line.
    let bg = rects(&r, RED);
    assert_eq!(bg.len(), 1, "{bg:?}");
    assert_eq!(bg[0].0, 0.0);
}

#[test]
fn form_controls_render_their_values() {
    if !has_fonts() {
        return;
    }
    let (_, r) = render(
        "<input type=color value='#00ff00'><input type=date value=2026-12-05><input type=time><input type=time value=13:05>
         <select multiple size=4><option selected>One<optgroup label=Group><option>Two</option><option selected>Three</optgroup></select>
         <select><option>First<option selected>Second<option selected>Last</select>",
        800.0,
    );
    let swatch = r.items.iter().any(|i| matches!(i, DisplayItem::RoundRect { color: 0x00ff00, .. }));
    assert!(swatch, "the colour input shows its colour");
    for t in ["12/05/2026", "--:-- --", "01:05 PM", "One", "Group", "    Three", "Last", "▾"] {
        text(&r, t);
    }
    // Two highlighted rows: One and Three.
    let highlighted = r.items.iter().filter(|i| matches!(i, DisplayItem::RoundRect { color: 0xcecece, .. })).count();
    assert_eq!(highlighted, 2);
    assert!(texts(&r).iter().all(|t| t.0 != "Second"), "a single select shows its last selected option");
}

#[test]
fn lines_break_before_a_run_glued_across_elements() {
    if !has_fonts() {
        return;
    }
    // Wikipedia infoboxes: "USD", its footnote and "(40:e)" are joined by
    // a no-break space and no space at all; when they do not fit together,
    // the line breaks at the space before "USD" rather than overflowing.
    let (_, r) = render(
        "<style>body { margin: 0; font: 16px sans-serif } div { width: 150px }</style>
         <div>712 miljarder <a href=#>USD</a><sup>[10]</sup>&nbsp;(<a href=#>40:e</a>)</div>",
        800.0,
    );
    let (_, first) = text(&r, "712 miljarder");
    let (x, usd) = text(&r, "USD");
    assert!(usd > first && x == 0.0, "USD starts the second line: {:?}", texts(&r));
    let last = texts(&r).into_iter().filter(|t| t.0.ends_with(')')).map(|t| t.1 + 10.0).fold(0.0, f32::max);
    assert!(last <= 150.0, "nothing overflows the box: {:?}", texts(&r));
    // The space before a `white-space: nowrap` run is still a place to break.
    let (_, r) = render(
        "<style>body { margin: 0; font: 16px sans-serif } div { width: 150px }</style>
         <div><a href=#>Kebnekaise</a>, <span style='white-space: nowrap'>2096,8<sup>[13]</sup>&nbsp;<a href=#>m ö.h.</a></span></div>",
        800.0,
    );
    let (_, first) = text(&r, "Kebnekaise");
    let (x, height) = text(&r, "2096,8");
    assert!(height > first && x == 0.0, "the nowrap run starts the second line: {:?}", texts(&r));
}

#[test]
fn form_controls_stretch_in_flex_rows() {
    // GitHub's file finder: an input in an inline-flex wrapper with a
    // minimum height fills its height, so its text is centred in it.
    let (doc, r) = render(
        "<style>body { margin: 0 } input { border: 1px solid; padding: 0 4px }</style>
         <div style='display: flex; min-height: 40px; width: 300px'><span style='width: 20px; flex-shrink: 0'></span><input id=a style='width: 200px'></div>
         <div style='display: flex; height: 30px; align-items: center'><input id=b></div>",
        800.0,
    );
    let id = |name: &str| doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(name))).unwrap();
    let b = |name: &str| {
        let n = id(name);
        let a = r.boxes.iter().find(|a| a.node == n).unwrap();
        (a.x, a.y, a.w, a.h)
    };
    assert_eq!(b("a"), (20.0, 0.0, 210.0, 40.0), "stretched to the line");
    // Not stretched when the item is centred instead.
    assert!(b("b").3 < 30.0);
}

#[test]
fn a_block_level_selects_background_image_is_placed_in_its_own_box() {
    // hemnet.se draws its own chevron: `appearance: none` and a background
    // image at `right 12px center`. The wrapper block of a block-level
    // replaced element used to paint it, at the right of the whole line.
    let (_, r) = render(
        "<style>body { margin: 0 } select { display: block; width: 220px; height: 40px; border: 1px solid #000; appearance: none;
           background: url(x.png) no-repeat right 12px center }</style><select><option>a</select>",
        800.0,
    );
    let areas: Vec<[f32; 4]> = r.items.iter().filter_map(|i| if let DisplayItem::Backgrounds { area, .. } = i { Some(*area) } else { None }).collect();
    assert_eq!(areas, vec![[1.0, 1.0, 218.0, 38.0]], "one layer, in the select's padding box");
}

#[test]
fn select_is_wide_enough_for_its_options_and_arrow() {
    if !has_fonts() {
        return;
    }
    // rust-lang.org's language picker: the arrow used to hang outside the box.
    let (_, r) = render(
        "<style>body { margin: 0; font: 16px sans-serif } select { border: 1px solid #000; padding: 0 } span { background: #ff0000 }</style>
         <select><option selected>English (en-US)<option>Português (pt-BR)</select><span>x</span>",
        800.0,
    );
    let (arrow_x, _) = text(&r, "▾");
    let after = rects(&r, RED);
    assert!(!after.is_empty());
    assert!(arrow_x > text(&r, "English (en-US)").0 + 100.0, "the arrow follows the label");
    assert!(arrow_x + 8.0 <= after[0].0, "the arrow is inside the select: {arrow_x} vs {:?}", after[0]);
}

#[test]
fn links_inside_sup_are_raised_with_it() {
    if !has_fonts() {
        return;
    }
    // Wikipedia's references: <sup><a>[1]</a></sup>.
    let (_, r) = render("<p style='font-size:16px'>A<sup>[1]</sup> B<sup><a href=#x>[2]</a></sup> C<sub><b>[3]</b></sub></p>", 400.0);
    let base = text(&r, "A").1;
    assert!(text(&r, "[1]").1 < base - 3.0);
    assert_eq!(text(&r, "[2]").1, text(&r, "[1]").1, "the link sits where the sup's own text does");
    assert!(text(&r, "[3]").1 > base, "sub lowers its children too");
}

#[test]
fn inline_elements_paint_background_images() {
    if !has_fonts() {
        return;
    }
    // Wikipedia's external-link icon: a background image at the right end
    // of an inline link, in its right padding.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} a{background:url(a.png) no-repeat center right / 10px 20px;padding-right:13px}</style>
         <p>see <a href=#x>example.org</a> here</p>",
        400.0,
    );
    let t = tiles(&r);
    let tile = t.iter().find(|t| t.0 == "a.png").unwrap_or_else(|| panic!("no tile: {t:?}"));
    let (lx, _) = text(&r, "example.org");
    let (hx, _) = text(&r, " here");
    // The icon ends where the link's box ends, just before the next word.
    assert!(tile.1 > lx && (tile.1 + tile.3 - hx).abs() < 1.0, "{tile:?} link at {lx}, next word at {hx}");
    assert_eq!((tile.3, tile.4), (10.0, 20.0));
}

#[test]
fn sticky_sidebar_in_a_stretched_grid_column() {
    if !has_fonts() {
        return;
    }
    // Wikipedia's table of contents: sticky inside a grid column that is
    // stretched to the page's height, with positioned entries inside.
    let (doc, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:200px 1fr} .st{position:sticky;top:24px}
         li{position:relative} .content{height:5000px}</style>
         <div class=g><div><div class=st><ul><li><a id=t href=#h>History</a></li></ul></div></div><div class=content></div></div>",
        800.0,
    );
    let area = r.sticky.first().expect("a sticky area");
    assert!(area.cb_rect[1] + area.cb_rect[3] >= 5000.0 - 1.0, "the stretched column lets it stick all the way: {area:?}");
    assert_eq!(area.offset(2000.0), 2000.0 + 24.0 - area.box_rect[1]);
    // The positioned entry is painted inside the sticky bracket, so it moves too.
    let text_at = r.items.iter().position(|i| matches!(i, DisplayItem::Text { text, .. } if text == "History")).unwrap();
    let depth: i32 = r.items[..text_at].iter().map(|i| match i {
        DisplayItem::PushSticky { .. } => 1,
        DisplayItem::PopSticky => -1,
        _ => 0,
    }).sum();
    assert_eq!(depth, 1, "the entry's text is inside a sticky bracket");
    // Clicking where it shows when scrolled hits the link.
    let link = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("t"))).unwrap();
    let (x, y) = text(&r, "History");
    let viewport_y = y - area.box_rect[1] + 24.0 - 4.0;
    assert_eq!(r.link_at_viewport(x + 5.0, viewport_y, 2000.0), Some(link));
    assert_eq!(r.element_at_viewport(x + 5.0, viewport_y, 2000.0), Some(link));
}

#[test]
fn column_flex_aligns_items_with_a_width() {
    let (_, r) = render(
        "<style>body{margin:0} .c{display:flex;flex-direction:column;width:400px}
         .c div{height:10px} .a{align-items:center} .e{align-items:flex-end} .s{align-items:stretch}</style>
         <div class='c a'><div style='width:100px;background:#ff0000'></div></div>
         <div class='c e'><div style='inline-size:100px;background:#00ff00'></div></div>
         <div class='c s'><div style='width:100px;background:#0000ff'></div></div>",
        800.0,
    );
    assert_eq!(rects(&r, 0xff0000)[0], (150.0, 0.0, 100.0, 10.0), "centered");
    assert_eq!(rects(&r, 0x00ff00)[0], (300.0, 10.0, 100.0, 10.0), "end");
    assert_eq!(rects(&r, 0x0000ff)[0], (0.0, 20.0, 100.0, 10.0), "stretch keeps the width at the start");
}

#[test]
fn placeholder_pseudo_element_styles_the_hint() {
    let (_, r) = render(
        "<style>.h::placeholder{opacity:0} .r::-webkit-input-placeholder{color:#ff0000}</style>
         <input class=h placeholder=hidden><input class=r placeholder=red><textarea class=h placeholder=gone></textarea><input placeholder=plain>",
        800.0,
    );
    let t = texts(&r);
    assert!(!t.iter().any(|x| x.0 == "hidden" || x.0 == "gone"), "opacity 0 hides the placeholder: {t:?}");
    let red = r.items.iter().find_map(|i| match i {
        DisplayItem::Text { text, color, .. } if text == "red" => Some(*color),
        _ => None,
    });
    assert_eq!(red, Some(0xff0000));
    text(&r, "plain");
}

#[test]
fn input_control_clips_placeholder_to_inner_box() {
    // Visually-hidden 1×1 input (e.g. yr.no header search) must clip its
    // placeholder text inside a 1×1 PushClip rather than bleeding over neighbors.
    let (_, r) = render(
        "<style>input{width:1px;height:1px;padding:0;border:0}</style><input placeholder='Search by location'>",
        800.0,
    );
    let mut depth = 0usize;
    let mut clip_rect = None;
    let mut clipped_text = false;
    for item in &r.items {
        match item {
            DisplayItem::PushClip { w, h, .. } => {
                depth += 1;
                clip_rect = Some((*w, *h));
            }
            DisplayItem::PopClip => depth = depth.saturating_sub(1),
            DisplayItem::Text { text, .. } if text == "Search by location" => {
                clipped_text = depth > 0 && clip_rect == Some((1.0, 1.0));
            }
            _ => {}
        }
    }
    assert!(clipped_text, "placeholder inside 1×1 input must be wrapped in a 1×1 PushClip: {:?}", r.items);
    assert_eq!(depth, 0, "PushClip/PopClip must be balanced");
}

#[test]
fn relative_svg_flex_item_paints_after_its_relative_ancestors() {
    // Excalidraw toolbar: a `position: relative` <svg> flex item (wrapped in an
    // anonymous BlockBox) must sort in document order AFTER its positioned
    // ancestors' backgrounds, not before them.
    let (_, r) = render(
        "<style>
            .island { position: relative; background: #ffffff; display: flex; }
            .btn { position: relative; display: inline-flex; }
            .icon { display: flex; background: #e0dfff; width: 36px; height: 36px; }
            svg { position: relative; width: 16px; height: 16px; }
        </style>
        <div class=island><button class=btn><div class=icon><svg viewBox='0 0 16 16'></svg></div></button></div>",
        800.0,
    );
    let bg_idx = r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color: 0xe0dfff, .. } | DisplayItem::RoundRect { color: 0xe0dfff, .. })).expect("icon bg");
    let svg_idx = r.items.iter().position(|i| matches!(i, DisplayItem::Svg { .. })).expect("svg item");
    assert!(svg_idx > bg_idx, "relative <svg> flex item (idx {svg_idx}) must paint after its parent background (idx {bg_idx}): {:?}", r.items);
}

#[test]
fn abspos_grandchild_of_stretched_flex_item_gets_stretched_height() {
    // OpenStreetMap / Leaflet: `#map` (stretched positioned flex item) ->
    // static `.ctrl-container` -> abspos `.top-right { height: 100%; display: flex; flex-direction: column; flex-wrap: wrap-reverse }`.
    let (_, r) = render(
        "<style>
            body { margin: 0; }
            #wrap { display: flex; height: 400px; }
            #map { position: relative; flex-grow: 1; }
            .top-right { position: absolute; top: 0; right: 0; height: 100%; display: flex; flex-direction: column; flex-wrap: wrap-reverse; }
            .btn { width: 40px; height: 40px; background: #ff0000; }
        </style>
        <div id=wrap><div id=map><div class=ctrl-container><div class=top-right><div class=btn></div><div class=btn></div></div></div></div></div>",
        800.0,
    );
    let btns = rects(&r, 0xff0000);
    assert_eq!(btns.len(), 2, "two control buttons: {btns:?}");
    assert_eq!(btns[0].0, btns[1].0, "buttons must stack in one column (same x): {btns:?}");
    assert!(btns[1].1 >= btns[0].1 + 39.0, "second button must sit below first: {btns:?}");
}

#[test]
fn column_flex_shrink_to_fit_ignores_float_on_items() {
    // OpenStreetMap / Leaflet: `.leaflet-control { float: right }` inside
    // `.leaflet-top.leaflet-right { position: absolute; right: 0; display: flex; flex-direction: column }`.
    // `float` has no effect on flex items, so shrink-to-fit width must be max(40px) = 40px, not sum(40px * 3) = 120px.
    let (_, r) = render(
        "<style>
            body { margin: 0; }
            #map { position: relative; width: 800px; height: 400px; }
            .tr { position: absolute; top: 0; right: 0; height: 100%; display: flex; flex-direction: column; flex-wrap: wrap-reverse; }
            .ctrl { float: right; width: 40px; height: 40px; background: #00aa00; }
        </style>
        <div id=map><div class=tr><div class=ctrl></div><div class=ctrl></div><div class=ctrl></div></div></div>",
        800.0,
    );
    let ctrls = rects(&r, 0x00aa00);
    assert_eq!(ctrls.len(), 3, "three controls: {ctrls:?}");
    assert!((ctrls[0].0 - 760.0).abs() < 1.0, "controls must sit flush at right edge x=760, got: {ctrls:?}");
}

#[test]
fn grid_item_with_percent_width_and_overflow_hidden_has_zero_auto_min_size() {
    // Lichess `.lobby__blog.carousel { width: 100%; overflow-x: hidden; }`
    // holding a 2000px flex track must not blow out a `1fr` column or `minmax(auto, 1400px)` outer grid.
    let (_, r) = render(
        "<style>
            body { margin: 0; }
            #wrap { display: grid; grid-template-columns: 10px 1fr minmax(auto, 1400px) 1fr 10px; grid-template-areas: '. .main. .'; }
            main { grid-area: main; display: grid; grid-template-columns: 34% 1fr; }
            .carousel { width: 100%; overflow-x: hidden; background: #112233; }
            .track { display: flex; width: fit-content; }
            .card { width: 500px; height: 40px; flex-shrink: 0; }
        </style>
        <div id=wrap><main><div>side</div><div class=carousel><div class=track><div class=card></div><div class=card></div><div class=card></div><div class=card></div></div></div></main></div>",
        1000.0,
    );
    let car = rects(&r, 0x112233);
    assert_eq!(car.len(), 1);
    assert!(car[0].2 < 700.0, "carousel must fit inside 1000px viewport instead of blowing out to 2000px: {car:?}");
}

#[test]
fn ratio_only_svg_img_fits_containing_block_width() {
    // Archive.org: `<img src="...svg">` whose SVG has `viewBox="0 0 300 300"`
    // and no explicit width/height (encoded as negative `(-300.0, -300.0)` in
    // Resources::images) must size to its containing block width (32×32), not 300×300.
    let (_, r) = render(
        "<style>body{margin:0} .slot{width:32px}</style><div class=slot><img src=x.svg data-natural=-300x-300></div>",
        800.0,
    );
    let img = r.items.iter().find_map(|i| match i {
        DisplayItem::Image { w, h, .. } => Some((*w, *h)),
        _ => None,
    });
    assert_eq!(img, Some((32.0, 32.0)), "ratio-only SVG <img> must size to 32×32: {img:?}");
}

#[test]
fn flex_items_keep_their_childrens_margins() {
    // A flex item is a formatting context root: its first child's negative
    // margin moves the child, it does not escape through the item.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .f{display:flex;padding-top:30px} .c{margin-top:-20px;padding-top:20px}</style>
         <div class=f><div><div class=c>inside</div></div><div>beside</div></div>",
        800.0,
    );
    assert_eq!(text(&r, "inside").1, text(&r, "beside").1);
}

#[test]
fn negative_bottom_margin_ends_the_content_early() {
    let (_, r) = render(
        "<style>body{margin:0} .r{display:flow-root;background:#ff0000} .c{margin-block:-20px;padding-block:20px;height:28px}</style>
         <div class=r><div class=c></div></div>",
        800.0,
    );
    assert_eq!(rects(&r, 0xff0000)[0].3, 28.0);
}

#[test]
fn stretched_flex_container_aligns_in_its_stretched_height() {
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .bar{display:flex;align-items:center;min-height:68px}
         .logo{align-self:stretch;display:flex;align-items:center}</style>
         <div class=bar><div class=logo><span>L</span></div><div style='height:20px'>R</div></div>",
        800.0,
    );
    let (l, rr) = (text(&r, "L").1, text(&r, "R").1);
    assert!((l - rr).abs() < 1.0, "L {l} and R {rr} share the centre line");
}

#[test]
fn size_containers_have_no_intrinsic_content_width() {
    // An auto-sized flex item that is an inline-size container does not
    // grow to its long content: it takes the free space and no more.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .row{display:flex;width:300px}
         .c{flex:1 0 auto;container-type:inline-size;background:#ff0000;white-space:nowrap;height:10px}</style>
         <div class=row><div class=c>a very long line of text that is much wider than the row</div></div>",
        800.0,
    );
    assert_eq!(rects(&r, 0xff0000)[0].2, 300.0);
}

#[test]
fn button_content_is_centred() {
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} button{display:block;border:0;padding:0;width:200px;min-height:40px}</style>
         <button><span>Okej</span></button>",
        800.0,
    );
    let (x, baseline) = text(&r, "Okej");
    assert!(x > 60.0, "centred horizontally: {x}");
    assert!(baseline > 22.0 && baseline < 30.0, "centred vertically: {baseline}");
}

#[test]
fn positioned_image_width_follows_a_percentage_height() {
    // apple.com's hero: `height: 100%; width: auto; left: 50%;
    // transform: translate(-50%)` centres the image only when its box is as
    // wide as the image drawn at that height.
    let (doc, r) = render(
        "<style>body{margin:0} .c{position:relative;height:150px}
         img{position:absolute;top:0;left:50%;height:100%;width:auto;transform:translate(-50%)}</style>
         <div class=c><img data-natural=400x100></div>",
        800.0,
    );
    let img = doc.find_element("img").unwrap();
    let b = r.boxes.iter().find(|b| b.node == img).expect("the image's box");
    assert_eq!((b.x, b.w, b.h), (100.0, 600.0, 150.0), "centred: 600 wide, moved back by half of that");
}

#[test]
fn stretched_button_centres_its_content() {
    // smhi.se's search box: the magnifier button is stretched to the
    // row's height by its flex (or grid) container, not given one.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .f{display:flex;height:60px} .g{display:grid;height:60px}
         button{border:0;padding:0}</style>
         <div class=f><button><span>Flex</span></button></div><div class=g><button><span>Grid</span></button></div>",
        800.0,
    );
    let flex = text(&r, "Flex").1;
    assert!(flex > 30.0 && flex < 40.0, "centred in the flex line: {flex}");
    let grid = text(&r, "Grid").1 - 60.0;
    assert!(grid > 30.0 && grid < 40.0, "centred in the grid row: {grid}");
}

#[test]
fn webkit_box_orient_sets_the_direction() {
    // Tailwind's line-clamp: the 2009 box, vertical, so the paragraphs stack.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px} .c{display:-webkit-box;-webkit-box-orient:vertical;overflow:hidden}
         .r{display:-webkit-box}</style>
         <div class=c><p>one</p><p>two</p></div><div class=r><span>left</span><span>right</span></div>",
        800.0,
    );
    assert!(text(&r, "two").1 > text(&r, "one").1, "vertical: stacked");
    assert!((text(&r, "right").1 - text(&r, "left").1).abs() < 1.0, "horizontal by default: a row");
}

#[test]
fn fixed_boxes_inside_fixed_boxes_are_laid_out() {
    // A modal with a fixed close button: the inner box is met while the
    // fixed pass runs and must still be laid out.
    let (_, r) = render(
        "<style>body{margin:0} .a{position:fixed;top:0;left:0;width:100px;height:100px;background:red}
         .b{position:fixed;top:200px;left:10px;width:50px;height:30px;background:blue}
         .c{position:fixed;top:300px;left:0;width:5px;height:5px;background:green}</style>
         <div class=a><div class=b><div class=c></div></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED), vec![(0.0, 0.0, 100.0, 100.0)]);
    assert_eq!(rects(&r, BLUE), vec![(10.0, 200.0, 50.0, 30.0)]);
    assert_eq!(rects(&r, GREEN), vec![(0.0, 300.0, 5.0, 5.0)]);
}

#[test]
fn hidden_content_is_not_hit() {
    if !has_fonts() {
        return;
    }
    // A hidden positioned menu over a visible link: the click goes to what shows.
    let (doc, r) = render(
        "<style>body{margin:0;font-size:16px} .menu{position:absolute;top:0;left:0;width:300px;visibility:hidden}</style>
         <a href=/v>visible</a><div class=menu><a href=/h>hidden hidden hidden</a><br><img id=i data-natural=40x40></div>",
        400.0,
    );
    let (x, y) = text(&r, "visible");
    let node = r.link_at(x + 2.0, y - 4.0).expect("the visible link is hit");
    assert_eq!(doc.element(node).unwrap().attr("href"), Some("/v"));
    let img = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("i"))).unwrap();
    assert!(!r.boxes.iter().any(|b| b.node == img && b.hit), "a hidden image has no hit box");
}

#[test]
fn clipped_content_is_not_hit() {
    if !has_fonts() {
        return;
    }
    let (doc, r) = render(
        "<style>body{margin:0;font-size:16px} .c{height:20px;overflow:hidden} .t{margin:0;height:20px}</style>
         <div class=c><p class=t>top</p><a id=k href=/k style=display:block>clipped</a></div>
         <div class=c><a href=/e style=position:absolute;top:200px;left:0>escapes</a></div>",
        400.0,
    );
    // Laid out below the 20px clip: painted away, so not clickable.
    let (x, y) = text(&r, "clipped");
    assert!(y > 20.0);
    assert!(r.link_at(x + 2.0, y - 4.0).is_none(), "a clipped link is not hit");
    let k = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("k"))).unwrap();
    assert_ne!(r.element_at(x + 2.0, y - 4.0), Some(k), "nor is its box");
    // An absolutely positioned link escapes a clip that is not positioned.
    let (x, y) = text(&r, "escapes");
    let node = r.link_at(x + 2.0, y - 4.0).expect("the escaping link is hit");
    assert_eq!(doc.element(node).unwrap().attr("href"), Some("/e"));
}

/// A column flex container with an auto height stops at its max-height:
/// the item that clips its overflow shrinks, the others keep their place
/// (a dialog capped to the window, with a scrolling body).
#[test]
fn flex_columns_shrink_to_a_max_height() {
    let (_, r) = render(
        "<style>body{margin:0} .dialog{display:flex;flex-direction:column;max-height:300px}
         .head{height:50px;background:red} .main{overflow:auto;background:blue} .big{height:1000px}
         .foot{height:30px;background:green} .after{height:10px;background:#111111}
         .small{display:flex;flex-direction:column;max-height:300px} .little{height:40px;background:#222222}</style>
         <div class=dialog><div class=head></div><div class=main><div class=big></div></div><div class=foot></div></div>
         <div class=after></div>
         <div class=small><div class=little></div></div><div class=after></div>",
        400.0,
    );
    // The empty head and foot may shrink too: their automatic minimum is
    // the smaller of their height and their content's, 0 (CSS Flexbox
    // 4.5). The 780px too many come off in proportion to the bases
    // (50, 1000, 30), and the main part keeps 1000 - 780 * 1000 / 1080.
    let blue = rects(&r, BLUE)[0].3;
    assert!((blue - 277.78).abs() < 0.05, "{blue}");
    assert!((rects(&r, GREEN)[0].1 - (300.0 - 30.0 * 300.0 / 1080.0)).abs() < 0.05);
    assert_eq!(rects(&r, 0x111111)[0].1, 300.0);
    // Content shorter than the max-height keeps its own height.
    assert_eq!(rects(&r, 0x222222)[0].3, 40.0);
    assert_eq!(rects(&r, 0x111111)[1].1, 350.0);
}

/// `width: fit-content` (and `max-content`) make a box as wide as its
/// content: in flow, where auto margins then centre it, and positioned
/// between two offsets, where `height: fit-content` keeps it from being
/// stretched as well.
#[test]
fn content_sized_widths_shrink_to_fit() {
    let html = "<style>body{margin:0} div{height:20px} .w{width:100px;display:inline-block;height:20px}
         .flow{width:fit-content;margin:0 auto;background:#111111} .max{width:max-content;background:#222222} .plain{background:#333333}
         .pos{position:fixed;top:0;right:0;bottom:0;left:0;width:fit-content;height:fit-content;margin:auto;background:#444444}</style>
         <div class=flow><span class=w></span></div><div class=max><span class=w></span><span class=w></span></div><div class=plain></div>
         <div class=pos><span class=w></span></div>";
    let (_, r) = render(html, 400.0);
    let flow = rects(&r, 0x111111)[0];
    assert_eq!((flow.0, flow.2), (150.0, 100.0));
    assert_eq!(rects(&r, 0x222222)[0].2, 200.0);
    assert_eq!(rects(&r, 0x333333)[0].2, 400.0);
    let fixed: Vec<_> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, w, h, color: 0x444444, .. } => Some((*x, *w, *h)),
        _ => None,
    }).collect();
    assert_eq!(fixed.len(), 1);
    assert_eq!((fixed[0].0, fixed[0].1), (150.0, 100.0));
    assert!(fixed[0].2 < 100.0, "{}", fixed[0].2);
}

/// `overflow: auto` content taller than its box can be scrolled: the layout
/// says how far, and shows the content from the offset it is given.
#[test]
fn overflow_auto_scrolls_its_content() {
    let html = "<style>body{margin:0} .pane{height:100px;overflow:auto} .a{height:150px;background:red} .b{height:50px;background:blue}
         .clip{height:100px;overflow:hidden} .c{height:300px;background:green}</style>
         <div class=pane id=p><div class=a></div><div class=b></div></div><div class=clip><div class=c></div></div>";
    let (doc, r) = render(html, 400.0);
    let pane = doc.find_element("div").unwrap();
    // 200px of content in 100px; `overflow: hidden` does not scroll.
    assert_eq!(r.scrollers, HashMap::from([(pane, ScrollOffset::new(0.0, 100.0))]));
    assert_eq!(rects(&r, BLUE)[0].1, 150.0);
    SCROLL.with(|s| s.borrow_mut().insert(pane, ScrollOffset::new(0.0, 80.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!(rects(&r, BLUE)[0].1, 70.0);
    assert_eq!(r.hit_layout().baked_scroll[&pane], ScrollOffset::new(0.0, 80.0));
    // Past the end stops at the end.
    SCROLL.with(|s| s.borrow_mut().insert(pane, ScrollOffset::new(0.0, 500.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!(rects(&r, BLUE)[0].1, 50.0);
    assert_eq!(r.hit_layout().baked_scroll[&pane], ScrollOffset::new(0.0, 100.0));
    SCROLL.with(|s| s.borrow_mut().clear());
}

/// `overflow-x: auto` content wider than its box scrolls sideways: the
/// layout says how far, shows the content from the offset it is given, and
/// the other axis (computed `auto` from `visible`) has nothing to scroll.
#[test]
fn overflow_x_auto_scrolls_sideways() {
    let html = "<style>body{margin:0} .row{width:200px;overflow-x:auto;display:flex} .row div{flex:none;width:150px;height:40px}
         .a{background:red} .b{background:blue} .clip{width:100px;overflow:hidden} .wide{width:500px;height:5px;background:green}</style>
         <div class=row id=r><div class=a></div><div class=b></div></div><div class=clip><div class=wide></div></div>";
    let (doc, r) = render(html, 400.0);
    let row = doc.find_element("div").unwrap();
    // 300px of content in 200px; `overflow: hidden` does not scroll, and
    // its clipped content does not widen the page.
    assert_eq!(r.scrollers, HashMap::from([(row, ScrollOffset::new(100.0, 0.0))]));
    assert_eq!(r.overflow_x.get(&row), Some(&100.0));
    assert_eq!(r.width, 400.0);
    assert_eq!(rects(&r, BLUE)[0].0, 150.0);
    SCROLL.with(|s| s.borrow_mut().insert(row, ScrollOffset::new(60.0, 0.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!(rects(&r, BLUE)[0].0, 90.0);
    // The box itself stays where it is.
    assert_eq!(r.boxes.iter().find(|b| b.node == row).map(|b| b.x), Some(0.0));
    SCROLL.with(|s| s.borrow_mut().insert(row, ScrollOffset::new(900.0, 0.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!(rects(&r, BLUE)[0].0, 50.0);
    SCROLL.with(|s| s.borrow_mut().clear());
    // Past the content edge, a child's margin box gets the right padding
    // after it (csswg-drafts#8660); a child that only reaches into the
    // padding with negative margins does not overflow.
    let (doc, r) = render("<style>body{margin:0} .c{width:300px;padding:10px;border:2px solid;overflow-x:auto} .k{width:100%;border:2px solid;height:20px}</style><div class=c><div class=k></div></div>", 400.0);
    assert_eq!(r.overflow_x.get(&doc.find_element("div").unwrap()), Some(&4.0));
    let (doc, r) = render("<style>body{margin:0} .c{width:20px;padding:10px 20px;overflow:hidden} .k{margin:-5px -7px;height:20px;background:green}</style><div class=c><div class=k></div></div>", 400.0);
    assert_eq!(r.overflow_x.get(&doc.find_element("div").unwrap()), None);
    // A strip of links that does not wrap reaches as far as its links.
    let (doc, r) = render("<style>body{margin:0} nav{width:100px;overflow-x:auto;white-space:nowrap}</style><nav><a href=#a>first link</a> <a href=#b>second link</a> <a href=#c>third link</a></nav>", 400.0);
    let nav = doc.find_element("nav").unwrap();
    assert!(r.scrollers.get(&nav).is_some_and(|m| m.x > 50.0 && m.y == 0.0), "{:?}", r.scrollers);
}

/// The page is as wide as what reaches furthest right, unless the root
/// clips sideways; transformed content does not count.
#[test]
fn page_width_follows_wide_content() {
    let (_, r) = render("<style>body{margin:0} .w{width:900px;height:10px;background:red}</style><div class=w></div>", 400.0);
    assert_eq!(r.width, 900.0);
    let (_, r) = render("<style>html{overflow-x:hidden} body{margin:0} .w{width:900px;height:10px;background:red}</style><div class=w></div>", 400.0);
    assert_eq!(r.width, 400.0);
    let (_, r) = render("<style>body{margin:0} .w{width:900px;height:10px;background:red;transform:translateX(-600px)}</style><div class=w></div>", 400.0);
    assert_eq!(r.width, 400.0);
    // Scrolled sideways (the document's entry): the page moves left, as
    // far as it reaches; fixed content stays.
    let html = "<style>body{margin:0} .w{width:900px;height:10px;background:red} .f{position:fixed;left:0;top:0;width:10px;height:10px;background:blue}</style><div class=w></div><div class=f></div>";
    SCROLL.with(|s| s.borrow_mut().insert(Document::ROOT, ScrollOffset::new(300.0, 0.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!((r.scroll_x, rects(&r, RED)[0].0, rects(&r, BLUE)[0].0), (300.0, -300.0, 0.0));
    SCROLL.with(|s| s.borrow_mut().insert(Document::ROOT, ScrollOffset::new(3000.0, 0.0)));
    let (_, r) = render(html, 400.0);
    assert_eq!(r.scroll_x, 500.0);
    SCROLL.with(|s| s.borrow_mut().clear());
}

/// A positioned scroller is the containing block of its absolutely
/// positioned children: they scroll with its content, sit inside its scroll
/// bracket (for the GPU's inner scroll), and what they place below the edge
/// can be scrolled to (CSS Overflow 3 §2.2). A scroller that is not
/// positioned leaves the boxes placed against an outer box alone.
#[test]
fn absolutely_positioned_children_scroll_with_a_positioned_scroller() {
    let html = "<style>body{margin:0} .pane{position:relative;height:100px;overflow:auto} .a{height:50px;background:red}
         .b{position:absolute;top:150px;left:0;width:10px;height:50px;background:blue}
         .e{position:absolute;top:0;left:450px;width:10px;height:10px;background:#00ffff}
         .plain{height:100px;overflow:auto} .c{height:150px} .d{position:absolute;top:300px;left:0;width:10px;height:10px;background:green}</style>
         <div class=pane><div class=a></div><div class=b></div><div class=e></div>
           <div style='position:absolute;top:-1000px;left:0;width:10px;height:900px'></div>
           <div style='position:absolute;top:0;left:0;width:900px;height:10px;transform:translate(-900px,0)'></div></div>
         <div class=plain><div class=c></div><div class=d></div></div>";
    let (doc, r) = render(html, 400.0);
    let divs: Vec<NodeId> = doc.descendants(Document::ROOT).filter(|&n| doc.element(n).is_some_and(|e| e.is_html("div"))).collect();
    let (pane, plain) = (divs[0], divs[6]);
    // The in-flow content is 50px; the absolutely positioned boxes end at
    // 200px down and 460px across (the pane is 400px wide). One wholly
    // above the pane, where it cannot scroll to, and a transformed one add
    // nothing.
    assert_eq!(r.scrollers, HashMap::from([(pane, ScrollOffset::new(60.0, 100.0)), (plain, ScrollOffset::new(0.0, 50.0))]));
    assert_eq!(rects(&r, BLUE)[0].1, 150.0);
    assert_eq!(rects(&r, GREEN)[0].1, 300.0);
    SCROLL.with(|s| s.borrow_mut().extend([(pane, ScrollOffset::new(30.0, 80.0)), (plain, ScrollOffset::new(0.0, 40.0))]));
    let (_, r) = render(html, 400.0);
    assert_eq!(rects(&r, BLUE)[0].1, 70.0);
    // Placed against the page, not the scroller: it stays.
    assert_eq!(rects(&r, GREEN)[0].1, 300.0);
    // In the paint list, the blue box is inside the pane's scroll bracket.
    let mut open: Vec<Option<NodeId>> = Vec::new();
    let mut inside = None;
    for item in &r.items {
        match item {
            DisplayItem::PushScroll { node, .. } => open.push(Some(*node)),
            DisplayItem::PopScroll => {
                open.pop();
            }
            DisplayItem::Rect { color: BLUE, .. } => inside = Some(open.contains(&Some(pane))),
            _ => {}
        }
    }
    assert_eq!(inside, Some(true), "the absolutely positioned box is in the pane's scroll bracket");
    SCROLL.with(|s| s.borrow_mut().clear());
}

/// `pointer-events: none` takes an element (and, inherited, what is in it)
/// out of hit testing: a click goes to what is under it. A descendant that
/// sets it back to `auto` is hit again.
#[test]
fn pointer_events_none_is_not_hit() {
    let (doc, r) = render(
        "<style>body{margin:0} .under{height:100px;background:red} .over{position:absolute;top:0;left:0;width:200px;height:100px;pointer-events:none}
         .back{pointer-events:auto;width:50px;height:50px;background:blue}</style>
         <div class=under id=u></div><div class=over id=o><div class=back id=b></div><p id=p>text</p></div>",
        400.0,
    );
    let id = |name: &str| doc.descendants(Document::ROOT).find(|&n| doc.attribute(n, "id") == Some(name)).unwrap();
    assert_eq!(r.element_at(150.0, 20.0), Some(id("u")));
    assert_eq!(r.element_at(20.0, 20.0), Some(id("b")));
    assert_eq!(r.element_at(10.0, 60.0), Some(id("u")));
    // Its box is still there, for its geometry (getBoundingClientRect,
    // IntersectionObserver): only the pointer passes through.
    assert!(r.boxes.iter().any(|b| b.node == id("o") && !b.hit && b.w == 200.0 && b.h == 100.0));
}

/// Where positioned boxes overlap, the one painted last is hit: the higher
/// `z-index`, or with equal ones the later in the document, however deep
/// the positioned boxes inside the other go.
#[test]
fn hit_testing_follows_the_stacking_order() {
    let html = |z_first: &str, z_second: &str| {
        format!(
            "<style>body{{margin:0}} div{{position:absolute;top:0;left:0;width:100px;height:100px}}</style>
             <div id=a style='{z_first}'><div><div><div id=deep></div></div></div></div>
             <div id=b style='{z_second}'><button id=play style='width:40px;height:40px'>x</button></div>"
        )
    };
    let at = |z_first: &str, z_second: &str, x: f32, y: f32| {
        let (doc, r) = render(&html(z_first, z_second), 400.0);
        r.element_at(x, y).and_then(|n| doc.attribute(n, "id").map(str::to_string)).unwrap_or_default()
    };
    // Equal: the later box and what is in it, though the earlier nests deeper.
    assert_eq!(at("", "", 10.0, 10.0), "play");
    assert_eq!(at("", "", 80.0, 80.0), "b");
    // The earlier box above by z-index: its innermost content.
    assert_eq!(at("z-index:2", "z-index:1", 10.0, 10.0), "deep");
    // Below the page's own content.
    assert_eq!(at("z-index:-1", "z-index:-2", 10.0, 10.0), "deep");
    // A positioned box without a z-index is not a stacking context: a
    // z-index inside it competes with the boxes outside (a dialog in a
    // wrapper over a full-page overlay that comes first, both at the top).
    let (doc, r) = render(
        "<style>body{margin:0} div{position:absolute;top:0;left:0;width:100px;height:100px}</style>
         <div id=overlay style='z-index:9'></div><div id=wrapper><div id=dialog style='z-index:9'><button id=ok style='position:relative'>ok</button></div></div>",
        400.0,
    );
    let hit = |x: f32, y: f32| r.element_at(x, y).and_then(|n| doc.attribute(n, "id").map(str::to_string)).unwrap_or_default();
    assert_eq!(hit(5.0, 5.0), "ok");
    assert_eq!(hit(80.0, 80.0), "dialog");
    // And painted in that order: the overlay, then the dialog over it.
    let (_, r) = render(
        "<style>body{margin:0} div{position:absolute;top:0;left:0;width:100px;height:100px}</style>
         <div style='z-index:9;background:red'></div><div><div style='z-index:9;background:blue'></div></div><div style='z-index:3;background:green'></div>",
        400.0,
    );
    let painted: Vec<u32> = r.items.iter().filter_map(|i| if let DisplayItem::Rect { color, .. } = i { Some(*color) } else { None }).collect();
    assert_eq!(painted, vec![GREEN, RED, BLUE]);
}

/// A higher `z-index` popup menu / overlay box must win over an underlying
/// `<a href>` link rather than letting clicks punch through to the link.
#[test]
fn higher_z_index_popup_beats_underlying_link() {
    let (doc, r) = render(
        "<style>body{margin:0} a{display:block;width:200px;height:100px} \
         .menu{position:absolute;top:0;left:0;width:120px;height:80px;z-index:71}</style>\
         <a id=under href='https://example.com'>link</a>\
         <div id=popup class=menu><button id=item style='width:100px;height:40px'>720p</button></div>",
        400.0,
    );
    let id = |name: &str| doc.descendants(Document::ROOT).find(|&n| doc.attribute(n, "id") == Some(name)).unwrap();
    assert_eq!(r.element_at(20.0, 20.0), Some(id("item")));
    assert_eq!(r.element_at_viewport(20.0, 20.0, 0.0), Some(id("item")));
    assert_eq!(r.element_at_viewport(180.0, 20.0, 0.0), Some(id("under")));
}

#[test]
fn fixed_boxes_are_stacked_in_their_ancestors_context() {
    // A lightbox: a fixed backdrop at z-index 1000, and beside it a
    // z-index 1001 box whose fixed child (no z-index of its own) holds the
    // picture. The picture is painted after the backdrop, and is what a
    // click there hits.
    let (doc, r) = render(
        "<style>body{margin:0} .back{position:fixed;top:0;left:0;right:0;bottom:0;background:blue;z-index:1000}
         .box{position:absolute;top:0;left:0;right:0;z-index:1001}
         .pic{position:fixed;top:10px;left:10px;width:50px;height:30px;background:red}</style>
         <div class=box><div class=pic id=pic></div></div><div class=back></div>",
        400.0,
    );
    let at = |color| r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color: c, .. } if *c == color)).unwrap();
    assert!(at(RED) > at(BLUE), "{:?}", r.items);
    let pic = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("pic")));
    assert_eq!(r.element_at_viewport(20.0, 20.0, 0.0), pic);
}

#[test]
fn page_content_stacked_higher_is_over_fixed_content() {
    // A lightbox whose caption scrolls with the page: an absolutely
    // positioned box at z-index 5 inside the z-index 2 box, over the
    // fixed backdrop at z-index 1. Fixed content does not make the page taller.
    let (doc, r) = render(
        "<style>body{margin:0} .back{position:fixed;top:0;left:0;right:0;bottom:0;background:blue;z-index:1}
         .box{position:absolute;top:0;left:0;right:0;z-index:2}
         .cap{position:absolute;top:100px;left:0;width:50px;height:30px;background:red;z-index:5}
         .low{position:absolute;top:200px;left:0;width:50px;height:30px;background:green}</style>
         <div class=back id=back></div><div class=box><div class=cap id=cap></div></div><div class=low></div>",
        400.0,
    );
    let at = |color| r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color: c, .. } if *c == color)).unwrap();
    assert!(at(GREEN) < at(BLUE) && at(BLUE) < at(RED), "{:?}", r.items);
    let id = |id: &str| doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id)));
    assert_eq!(r.element_at_viewport(20.0, 110.0, 0.0), id("cap"));
    assert_eq!(r.element_at_viewport(20.0, 210.0, 0.0), id("back"));
    assert!(r.height < 300.0, "{}", r.height);
}

#[test]
fn a_backdrop_blur_fades_with_the_box() {
    // An overlay waiting to be shown (`opacity: 0`) must not blur the page
    // behind it: its blurred backdrop is as transparent as the box is.
    let blurs = |style: &str| -> Vec<f32> {
        let (_, layout) = render(&format!("<body><p>text</p><div style='position:fixed;inset:0;backdrop-filter:blur(4px);{style}'></div>"), 400.0);
        layout.items.iter().filter_map(|i| if let DisplayItem::Backdrop { blur, .. } = i { Some(*blur) } else { None }).collect()
    };
    assert_eq!(blurs(""), [4.0]);
    assert_eq!(blurs("opacity:0"), [0.0f32; 0]);
    assert_eq!(blurs("opacity:0.5"), [2.0]);
    assert_eq!(blurs("visibility:hidden"), [0.0f32; 0]);
}

#[test]
fn ordered_filter_and_svg_url_filter_resolution() {
    let html = r#"
        <svg style="width:0;height:0;position:absolute">
            <defs>
                <filter id="blur3"><feGaussianBlur stdDeviation="3"/></filter>
            </defs>
        </svg>
        <div id="ordered" style="width:40px;height:40px;filter:blur(2px) contrast(1.5) drop-shadow(1px 2px red) hue-rotate(45deg)"></div>
        <div id="svgf" style="width:40px;height:40px;filter:url(#blur3)"></div>
        <div id="missing" style="width:40px;height:40px;filter:url(#does-not-exist)"></div>
    "#;
    let (_, layout) = render(html, 400.0);
    let filters: Vec<&[slop_style::FilterOp]> = layout
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushTransform(t) | DisplayItem::PushLayer { transform: Some(t), .. } => t.filter.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(filters.len(), 2, "ordered + resolved svg filter should emit; missing url() is ignored");
    assert_eq!(filters[0].len(), 4);
    assert_eq!(filters[0][0], slop_style::FilterOp::Blur(2.0));
    assert_eq!(filters[0][1], slop_style::FilterOp::Contrast(1.5));
    assert!(matches!(filters[0][2], slop_style::FilterOp::DropShadow { x: 1.0, y: 2.0, blur: 0.0, .. }));
    assert_eq!(filters[0][3], slop_style::FilterOp::HueRotate(45.0));
    assert_eq!(filters[1].len(), 1);
    match &filters[1][0] {
        slop_style::FilterOp::SvgFilter { id, xml } => {
            assert_eq!(id.as_ref(), "blur3");
            assert!(xml.contains("feGaussianBlur") && xml.contains("stdDeviation=\"3\""), "unexpected svg filter xml: {xml}");
        }
        other => panic!("expected SvgFilter, got {other:?}"),
    }
}

#[test]
fn visibility_hidden_keeps_box_geometry_without_hit_testing() {
    let (doc, r) = render(
        "<style>body{margin:0} .wrap{position:relative;width:200px} .hid{visibility:hidden;display:inline-block;width:60px;height:20px;margin-left:30px}</style>
         <div id=w class=wrap>hi<span id=h class=hid>x</span></div>",
        400.0,
    );
    let find = |id: &str| doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let h = find("h");
    let b = r.boxes.iter().find(|b| b.node == h).expect("visibility:hidden box should still have layout geometry");
    assert!(!b.hit, "visibility:hidden box must not be hit-testable");
    assert!(b.w >= 59.0 && b.x >= 30.0, "unexpected box: {b:?}");
    // Hit testing must pass through the hidden element to its visible parent.
    assert_eq!(r.element_at(b.x + 10.0, b.y + 10.0), Some(find("w")));
}

#[test]
fn relative_percentage_offsets_on_inline_replaced_images() {
    // Sprite cropping (e.g. a 4x4 grid of tiles sharing one image): an inline
    // <img> with `position: relative; top: -100%; left: -200%` resolves
    // percentages against its containing block's width and definite height.
    let (doc, r) = render(
        "<style>body{margin:0} .tile{width:100px;height:80px;overflow:hidden;position:relative}\
         .tile img{position:relative;width:400%;height:400%}</style>\
         <div class=tile><img id=t src=x data-natural='400x320' style='top:-100%;left:-200%'></div>",
        400.0,
    );
    let img_node = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("t"))).unwrap();
    let item = r.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, y, w, h, node, .. } if *node == img_node => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("expected Image display item");
    assert_eq!(item, (-200.0, -80.0, 400.0, 320.0));
    // Hit testing is clipped to the 100x80 wrapper, not the unclipped 400x320 image.
    assert_eq!(r.element_at(50.0, 40.0), Some(img_node));
    assert_ne!(r.element_at(150.0, 40.0), Some(img_node));
}

#[test]
fn aspect_ratio_gives_definite_height_for_percent_children_and_column_flex_wrap() {
    // A non-clipping block with `aspect-ratio` (e.g. an activity feed card) has
    // a definite ratio-derived height for percentage-height descendants and
    // column flex wrapping (CSS Sizing 4 §5.1).
    let (doc, r) = render(
        "<style>body{margin:0} .card{width:600px;aspect-ratio:4}\
         .inner{height:100%} .flex{height:100%;display:flex;flex-direction:column;flex-wrap:wrap}\
         .a{width:150px;height:100%;background:red} .b{width:150px;height:75px;background:blue}</style>\
         <div id=c class=card><div class=inner><div class=flex>\
         <div class=a></div><div class=b></div><div class=b></div><div class=b></div><div class=b></div>\
         </div></div></div>",
        800.0,
    );
    let card = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("c"))).unwrap();
    let card_box = r.boxes.iter().find(|b| b.node == card).unwrap().border_box();
    assert!((card_box[3] - 150.0).abs() < 0.5, "card should stay at 600/4 = 150px, got {card_box:?}");
    let red = rects(&r, RED);
    let blue = rects(&r, BLUE);
    assert_eq!(red.len(), 1);
    assert_eq!(blue.len(), 4);
    assert!((red[0].0 - 0.0).abs() < 0.5 && (red[0].3 - 150.0).abs() < 0.5, "red col 1: {:?}", red[0]);
    // First two blue items stack in column 2, next two wrap into column 3.
    // The three 150px lines share the 150px left over (`align-content:
    // normal` stretches lines, CSS Flexbox 9.4), so they start at 0, 200
    // and 400.
    assert!((blue[0].0 - 200.0).abs() < 0.5 && (blue[0].1 - 0.0).abs() < 0.5, "blue[0]: {:?}", blue[0]);
    assert!((blue[1].0 - 200.0).abs() < 0.5 && (blue[1].1 - 75.0).abs() < 0.5, "blue[1]: {:?}", blue[1]);
    assert!((blue[2].0 - 400.0).abs() < 0.5 && (blue[2].1 - 0.0).abs() < 0.5, "blue[2]: {:?}", blue[2]);
    assert!((blue[3].0 - 400.0).abs() < 0.5 && (blue[3].1 - 75.0).abs() < 0.5, "blue[3]: {:?}", blue[3]);
}

#[test]
fn border_box_is_unclipped_while_hit_area_is_clipped() {
    let (doc, r) = render(
        "<style>body{margin:0} .clip{overflow:hidden;height:100px;width:400px}\
         .rel{position:relative;height:100px} .abs{position:absolute;top:80px;left:0;width:300px;height:200px}</style>\
         <div class=clip><div class=rel><div id=a class=abs></div></div></div>",
        500.0,
    );
    let node = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("a"))).unwrap();
    let b = r.boxes.iter().find(|b| b.node == node).unwrap();
    // Hit area is clipped at y=100 (height 20), while DOM border_box remains unclipped (height 200).
    assert!((b.h - 20.0).abs() < 0.5, "hit area should be clipped: {b:?}");
    let bb = b.border_box();
    assert!((bb[1] - 80.0).abs() < 0.5 && (bb[2] - 300.0).abs() < 0.5 && (bb[3] - 200.0).abs() < 0.5, "border_box must be unclipped: {bb:?}");
}

#[test]
fn empty_video_without_poster_is_transparent_not_gray_placeholder() {
    let (_, r) = render(
        "<style>body{margin:0;background:#111} video{width:320px;height:180px;display:block}</style><video></video>",
        400.0,
    );
    let placeholder_gray = rects(&r, 0xf0f0f0);
    assert!(placeholder_gray.is_empty(), "empty <video> must not paint a light-gray placeholder box: {placeholder_gray:?}");
}

#[test]
fn bfc_in_margin_column_does_not_clear_non_intruding_sidebar_float() {
    // A flex container with negative horizontal margins inside a `margin-left`
    // column beside a tall floated sidebar must stay at y=0, not be pushed
    // below the sidebar float (no float intrudes into its containing block).
    let (doc, r) = render(
        "<style>body{margin:0} .side{float:left;width:200px;height:2000px;background:#ff0000}\
         .main{margin-left:200px} .grid{display:flex;margin:0 -2px;width:calc(100% + 4px);height:100px;background:#0000ff}</style>\
         <div class=side></div><div class=main><div id=g class=grid></div></div>",
        1000.0,
    );
    let g = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("g"))).unwrap();
    let b = r.boxes.iter().find(|b| b.node == g).unwrap();
    assert!(b.y < 1.0, "flex grid was pushed below non-intruding sidebar float: {b:?}");
}

#[test]
fn video_keeps_aspect_ratio_inside_resized_container() {
    // HTML UA stylesheet sets `video { object-fit: contain; }`: a 16:9 video
    // filling a fixed-height wide container (e.g. after widening the window)
    // must pillarbox cleanly instead of stretching horizontally.
    let html = "<style>body{margin:0} .wrap{position:relative;width:100%;height:500px;background:#000}\
                .wrap video{position:absolute;top:0;left:0;width:100%;height:100%;background:#000}</style>\
                <div class=wrap><video data-natural=1280x720></video></div>";
    // Wide window (1600x500): 16:9 video must be 888.89x500 centered horizontally.
    let (_, wide) = render(html, 1600.0);
    let img_wide = wide.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, y, w, h, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("video image item");
    let expected_w = 500.0 * (1280.0 / 720.0);
    assert!((img_wide.2 - expected_w).abs() < 1.0, "wide video width should preserve 16:9: {img_wide:?}");
    assert!((img_wide.3 - 500.0).abs() < 1.0, "wide video height should fill container: {img_wide:?}");
    assert!((img_wide.0 - (1600.0 - expected_w) / 2.0).abs() < 1.0, "wide video should be horizontally centered: {img_wide:?}");

    // Narrow window (640x500): 16:9 video must be 640x360 centered vertically.
    let (_, narrow) = render(html, 640.0);
    let img_narrow = narrow.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, y, w, h, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("video image item");
    assert!((img_narrow.2 - 640.0).abs() < 1.0, "narrow video width should fill container: {img_narrow:?}");
    assert!((img_narrow.3 - 360.0).abs() < 1.0, "narrow video height should preserve 16:9: {img_narrow:?}");
    assert!((img_narrow.1 - 70.0).abs() < 1.0, "narrow video should be vertically centered: {img_narrow:?}");
}

#[test]
fn scroll_anchoring_tracks_content_shift_above_viewport() {
    let before = "<style>body{margin:0} .banner{height:100px} .item{height:200px}</style>\
                  <div class=banner></div><div class=item id=a>A</div><div class=item id=b>B</div><div class=item id=c>C</div>";
    let after = "<style>body{margin:0} .banner{height:250px} .item{height:200px}</style>\
                 <div class=banner></div><div class=item id=a>A</div><div class=item id=b>B</div><div class=item id=c>C</div>";
    let (_, l1) = render(before, 800.0);
    // At top of page, no scroll anchor should be picked.
    assert!(l1.pick_scroll_anchor(0.0, 400.0).is_none());
    // Scrolled to y=250: .item#b starts at y=300 (first box starting inside viewport [250, 650]).
    let anchor = l1.pick_scroll_anchor(250.0, 400.0).expect("anchor box");
    assert!((anchor.1 - 300.0).abs() < 1.0, "expected anchor at y=300, got {:?}", anchor);

    // Same DOM structure with taller banner (+150px) -> anchor shifts by +150px.
    let (_, l2) = render(after, 800.0);
    let delta = l2.scroll_anchor_delta(anchor).expect("delta");
    assert!((delta - 150.0).abs() < 1.0, "expected +150px shift, got {delta}");
}

/// `justify-content: end` follows the writing mode, `flex-end` the main
/// axis (which `row-reverse` turns round); an overflowing line is centred
/// by `center`, kept at the start by `safe center` and `space-around`
/// (CSS Align 3, 4.3, 4.4 and 5.1).
#[test]
fn flex_justify_content_keywords_and_overflow() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex;width:100px;height:10px} .f div{flex:none;width:20px;height:10px}
         .a{background:red} .b{background:blue} .c{background:green} .d{background:#111111} .e{background:#222222}</style>
         <div class=f style='flex-direction:row-reverse;justify-content:end'><div class=a></div></div>
         <div class=f style='flex-direction:row-reverse;justify-content:flex-end'><div class=b></div></div>
         <div class=f style='justify-content:center'><div class=c style='width:140px'></div></div>
         <div class=f style='justify-content:safe center'><div class=d style='width:140px'></div></div>
         <div class=f style='justify-content:space-around'><div class=e style='width:70px'></div><div class=e style='width:70px'></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].0, 80.0, "end: the inline end, on the right");
    assert_eq!(rects(&r, BLUE)[0].0, 0.0, "flex-end of row-reverse: the left");
    assert_eq!(rects(&r, GREEN)[0].0, -20.0, "center overflows both ways");
    assert_eq!(rects(&r, 0x111111)[0].0, 0.0, "safe center stays at the start");
    assert_eq!(rects(&r, 0x222222)[0].0, 0.0, "space-around falls back to safe center");
}

/// `flex-basis: content` sizes from the content, not from `width`
/// (CSS Flexbox 7.2.3).
#[test]
fn flex_basis_content_ignores_width() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex} .i{flex:0 0 content;width:10px;min-width:0;background:red} .k{width:50px;height:10px}</style>
         <div class=f><div class=i><div class=k></div></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].2, 50.0);
}

/// An absolutely positioned child held by `top: 0; bottom: 0` inside a
/// positioned flex item takes the item's stretched height (CSS Flexbox
/// 9.8, CSS Position 3, 4.1). YouTube's fullscreen player is built this
/// way and was 0 px high.
#[test]
fn abspos_child_of_stretched_flex_item_fills_it() {
    let (_, r) = render(
        "<style>body{margin:0} .f{display:flex;height:300px} .i{flex:1;position:relative}
         .a{position:absolute;top:0;bottom:0;left:0;right:0;background:red}
         .p{position:absolute;top:0;left:0;width:10px;height:50%;background:blue}</style>
         <div class=f><div class=i><div class=a></div></div></div>
         <div class=f><div class=i><div class=p></div></div></div>",
        400.0,
    );
    assert_eq!(rects(&r, RED)[0].3, 300.0, "top and bottom");
    assert_eq!(rects(&r, BLUE)[0].3, 150.0, "a percentage height");
}

#[test]
fn zwsp_between_inline_elements_is_a_break() {
    let (_, r) = render("<style>div{width:20px;font-size:20px}</style><div><span>X</span>&#x200B;<span>Y</span></div><div>A&#x200B;<span>B</span></div>", 800.0);
    let (_, xb) = text(&r, "X");
    let (_, yb) = text(&r, "Y");
    assert!(yb > xb, "{:?}", texts(&r));
    let (_, ab) = text(&r, "A");
    let (_, bb) = text(&r, "B");
    assert!(bb > ab, "{:?}", texts(&r));
}

/// Inline `<a href>` links inside `<sup>` or wrapping `pointer-events: none`
/// spans (like Wikipedia footnotes) and padded inline links must be hit-testable
/// at the centre of their own border box.
#[test]
fn inline_raised_and_pointer_events_none_child_links_are_hit() {
    if !has_fonts() {
        return;
    }
    let (doc, r) = render(
        "<style>body{margin:0;font-size:16px;line-height:1.6} \
         sup{vertical-align:super;font-size:12px;line-height:1} \
         .inner{pointer-events:none} \
         .padded{padding:6px 12px}</style>\
         <p id=p>Text<sup id=s><a id=fn href='#cite-1'><span class=inner>[1]</span></a></sup> and <a id=pad class=padded href='/ok'>ok</a> <span id=sp>plain</span></p>",
        600.0,
    );
    let id = |name: &str| doc.descendants(Document::ROOT).find(|&n| doc.attribute(n, "id") == Some(name)).unwrap();
    let fn_id = id("fn");
    let pad_id = id("pad");
    let sp_id = id("sp");
    let fn_box = r.boxes.iter().find(|b| b.node == fn_id).expect("fn fragment box");
    let (cx, cy) = (fn_box.x + fn_box.w / 2.0, fn_box.y + fn_box.h / 2.0);
    assert_eq!(r.link_at(cx, cy), Some(fn_id), "footnote link_at at ({cx},{cy})");
    assert_eq!(r.element_at(cx, cy), Some(fn_id), "footnote element_at at ({cx},{cy})");
    let pad_box = r.boxes.iter().find(|b| b.node == pad_id).expect("padded fragment box");
    // Left padding of the inline link (before its text) should hit the link too.
    assert_eq!(r.link_at(pad_box.x + 3.0, pad_box.y + pad_box.h / 2.0), Some(pad_id));
    assert_eq!(r.element_at(pad_box.x + 3.0, pad_box.y + pad_box.h / 2.0), Some(pad_id));
    // A plain inline <span> is hit by element_at.
    let sp_box = r.boxes.iter().find(|b| b.node == sp_id).expect("span fragment box");
    assert_eq!(r.element_at(sp_box.x + sp_box.w / 2.0, sp_box.y + sp_box.h / 2.0), Some(sp_id));
}

#[test]
fn abspos_after_pseudo_uses_inline_static_position() {
    if !has_fonts() {
        return;
    }
    // MDN `a.external::after`: default `display: inline` blockified by `position: absolute`
    // must keep `inline_static = true` so its static position stays after the link text
    // on the same line rather than dropping onto the start of the next line.
    let (_, r) = render(
        "<style>body{margin:0;font-size:16px;line-height:24px} p{width:220px;margin:0} \
         a{position:relative;padding-right:18px} \
         a::after{content:'';position:absolute;width:12px;height:12px;margin-left:2px;background:#ff0000}</style> \
         <p>Prefix text <a href='/x'>spec</a>. Next line words that definitely wrap here.</p>",
        400.0,
    );
    let (link_x, link_base) = text(&r, "spec");
    let icon = rects(&r, RED);
    assert_eq!(icon.len(), 1, "expected ::after icon rect: {icon:?}");
    assert!(icon[0].0 > link_x, "::after icon should sit after 'spec' ({link_x}), got {:?}", icon[0]);
    assert!(icon[0].1 < link_base, "::after icon should stay on the first line (y < {link_base}), got {:?}", icon[0]);
}

#[test]
fn negative_inset_clip_path_does_not_expand_page_width() {
    // IKEA's full-bleed background pattern: `box-shadow: 0 0 0 100vw ...; clip-path: inset(0 -100vw)`
    // must not expand `LayoutResult::width` (`documentElement.scrollWidth`) past the viewport.
    let (_, r) = render(
        "<style>body{margin:0} .sec{margin:0 40px;height:100px;background:#eeeeee;box-shadow:0 0 0 400px #eeeeee;clip-path:inset(0 -400px)}</style> \
         <div class=sec></div>",
        400.0,
    );
    assert_eq!(r.width, 400.0, "negative-inset clip-path must not create horizontal overflow: {}", r.width);
}

#[test]
fn scroll_container_flex_item_does_not_inflate_ancestor_flex_min_width() {
    // Archive.org `basic-carousel`: a flex item containing a row flex container with an
    // `overflow-x: scroll` child must not propagate the scrollable child's wide items
    // as its min-content width into the outer flex container.
    let (_, r) = render(
        "<style>body{margin:0} .outer{display:flex;width:400px;justify-content:center} \
         .host{background:#ff0000} .row{display:flex} \
         .scroller{display:flex;overflow-x:scroll} \
         .card{flex:0 0 200px;height:40px;background:#0000ff}</style> \
         <div class=outer><div class=host><div class=row><div class=scroller> \
         <div class=card></div><div class=card></div><div class=card></div><div class=card></div> \
         </div></div></div></div>",
        400.0,
    );
    let host = rects(&r, RED);
    assert_eq!(host.len(), 1);
    assert!(host[0].2 <= 400.5, "host width should fit outer 400px container, got {:?}", host[0]);
    assert!(r.width <= 400.5, "page should not overflow horizontally, got {}", r.width);
}

#[test]
fn single_line_select_aligns_on_text_baseline() {
    if !has_fonts() {
        return;
    }
    // rust-lang.org's language picker: `<div style="display:inline-block; font:18px/28.8px sans-serif">`
    // wrapping a `24px` `<select>` must not inflate to `32+px` from treating the select's
    // bottom edge as its baseline.
    let (_, r) = render(
        "<style>body{margin:0} .wrap{display:inline-block;font:18px/28.8px sans-serif;background:#ff0000} \
         select{box-sizing:border-box;height:24px;font:15px sans-serif;padding:2px 6px;border:1px solid #000;appearance:none}</style> \
         <div class=wrap><select><option selected>English (en-US)</select></div>",
        400.0,
    );
    let wrap = rects(&r, RED);
    assert_eq!(wrap.len(), 1);
    assert!(wrap[0].3 <= 29.5, "wrapper should stay at strut line-height (~28.8px), got {:?}", wrap[0]);
}

#[test]
fn sticky_header_pins_inside_overflow_scroll_container() {
    // SlopSheet pattern: a `position: sticky; top: 0` header inside a wrapper
    // inside an `overflow: auto` scroll container at y=100 must pin to the
    // scrollport's top (100px) in paint items and layout boxes, stop at its
    // containing block's bottom, and not stick to the root viewport.
    let html = "<style>body{margin:0} .top{height:100px} \
        .vp{overflow:auto;height:200px} \
        .spacer{height:1000px} \
        .hdr{position:sticky;top:0;height:30px;background:green} \
        .after{height:600px;background:blue}</style>\
        <div class=top></div><div id=vp class=vp><div class=spacer><div id=hdr class=hdr></div></div><div class=after></div></div>";
    let (doc, r0) = render(html, 400.0);
    let find = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let vp = find(&doc, "vp");
    let hdr = find(&doc, "hdr");
    assert_eq!(rects(&r0, GREEN)[0].1, 100.0);
    assert_eq!(r0.boxes.iter().find(|b| b.node == hdr).map(|b| b.y), Some(100.0));
    assert!(r0.sticky.is_empty(), "inner-scroller sticky must not register as root-viewport sticky");

    // Scroll 600px down (still inside .spacer [0..1000]): header stays pinned at 100px.
    SCROLL.with(|s| s.borrow_mut().insert(vp, ScrollOffset::new(0.0, 600.0)));
    let (doc1, r1) = render(html, 400.0);
    let hdr1 = find(&doc1, "hdr");
    assert_eq!(rects(&r1, GREEN)[0].1, 100.0, "painted sticky header must stay pinned at scrollport top");
    assert_eq!(r1.boxes.iter().find(|b| b.node == hdr1).map(|b| b.y), Some(100.0), "box rect must stay pinned");

    // Scroll 990px down: .spacer bottom is at 100 + 1000 - 990 = 110, so 30px header stops at 80px.
    SCROLL.with(|s| s.borrow_mut().insert(vp, ScrollOffset::new(0.0, 990.0)));
    let (doc2, r2) = render(html, 400.0);
    let hdr2 = find(&doc2, "hdr");
    assert_eq!(rects(&r2, GREEN)[0].1, 80.0, "sticky header must stop at containing block bottom");
    assert_eq!(r2.boxes.iter().find(|b| b.node == hdr2).map(|b| b.y), Some(80.0));
    SCROLL.with(|s| s.borrow_mut().clear());
}

#[test]
fn try_update_paint_only_patches_opacity_and_background_in_place() {
    let html = "<style>
        .card { position: relative; width: 200px; height: 100px; }
        .ov { position: absolute; inset: 0; background: rgb(200, 100, 50); border-radius: 12px; opacity: 0; transition: opacity 0.3s; }
        .card.hov .ov { opacity: 1; }
    </style><div id=card class=card><div id=ov class=ov></div></div>";
    let mut doc = slop_html::parse(html);
    let sheet = slop_css::parse_stylesheet(
        ".card { position: relative; width: 200px; height: 100px; }
         .ov { position: absolute; inset: 0; background: rgb(200, 100, 50); border-radius: 12px; opacity: 0; transition: opacity 0.3s; }
         .card.hov .ov { opacity: 1; }",
    );
    let env = slop_css::MediaEnv { width: 400.0, height: 300.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = slop_gfx::FontLibrary::new();
    let mut r = crate::layout(&doc, &styles, &mut fonts, 400.0);
    let find = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let card = find(&doc, "card");
    let ov = find(&doc, "ov");

    // Initially emitted as alpha=0 placeholder because of `transition: opacity 0.3s`.
    let alpha_of = |res: &LayoutResult| {
        res.items.iter().find_map(|i| match i {
            DisplayItem::RoundRect { node: Some(n), alpha, .. } if *n == ov => Some(*alpha),
            _ => None,
        })
    };
    assert_eq!(alpha_of(&r), Some(0));

    // Toggle `.hov` class: restyle_subtrees_checked reports paint-only (Some(false))
    // and try_update_paint_only patches alpha 0 -> 255 in place without relayout.
    let mut old_sub = HashMap::new();
    for n in std::iter::once(card).chain(doc.composed_descendants(card)) {
        old_sub.insert(n, styles.get(n).and_then(|s| s.clone()));
    }
    doc.set_attribute(card, "class", "card hov");
    let layout_needed = prep.restyle_subtrees_checked_with_containers(&doc, &mut styles, &[card], &HashMap::new());
    assert_eq!(layout_needed, Some(false));
    assert!(r.try_update_paint_only(&doc, &[card], &old_sub, &styles, false));
    assert_eq!(alpha_of(&r), Some(255));
}

#[test]
fn try_update_paint_only_patches_leaf_2d_transform_and_opacity_in_place() {
    let html = "<style>
        .card { position: relative; width: 200px; height: 100px; }
        .ov { position: absolute; inset: 0; background: rgb(200, 100, 50); border-radius: 12px; opacity: 0; transform: scale(0.9); transition: opacity 0.3s, transform 0.3s; }
        .card.hov .ov { opacity: 1; transform: scale(1); }
    </style><div id=card class=card><div id=ov class=ov></div></div>";
    let mut doc = slop_html::parse(html);
    let card = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("card")).unwrap();
    let ov = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("ov")).unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let mut r = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let layer_matrix = |lay: &LayoutResult| {
        lay.items.iter().find_map(|it| match it {
            DisplayItem::PushLayer { transform: Some(tr), .. } | DisplayItem::PushTransform(tr)
                if tr.owner == Some(ov) =>
            {
                Some(tr.matrix)
            }
            _ => None,
        })
    };
    let alpha_of = |lay: &LayoutResult| {
        lay.items.iter().find_map(|it| match it {
            DisplayItem::Rect { node: Some(n), alpha, .. } | DisplayItem::RoundRect { node: Some(n), alpha, .. } if *n == ov => Some(*alpha),
            _ => None,
        })
    };
    assert_eq!(alpha_of(&r), Some(0));
    let m0 = layer_matrix(&r).expect("transform layer present");
    assert!((m0[0] - 0.9).abs() < 1e-4 && (m0[3] - 0.9).abs() < 1e-4);

    let mut old_sub = HashMap::new();
    for n in std::iter::once(card).chain(doc.composed_descendants(card)) {
        old_sub.insert(n, styles.get(n).and_then(|s| s.clone()));
    }
    doc.set_attribute(card, "class", "card hov");
    let layout_needed = prep.restyle_subtrees_checked_with_containers(&doc, &mut styles, &[card], &HashMap::new());
    assert_eq!(layout_needed, Some(true));
    assert!(r.try_update_paint_only(&doc, &[card], &old_sub, &styles, true));
    assert_eq!(alpha_of(&r), Some(255));
    let m1 = layer_matrix(&r).expect("transform layer preserved");
    assert!((m1[0] - 1.0).abs() < 1e-4 && (m1[3] - 1.0).abs() < 1e-4);
}

#[test]
fn animated_parent_updates_nested_boxes_links_and_old_hit_snapshots_independently() {
    let html = "<style>
        body { margin: 0 }
        div { width: 200px; height: 100px; transform-origin: 0 0; transform: scale(0) }
        div.show { transform: scale(2) }
        section { width: 80px; height: 40px; margin-left: 10px; transform-origin: 0 0; transform: scale(0.75) }
        a { display: block; width: 40px; height: 25px; background: green }
    </style><div><section><a href='/'>inner</a></section></div>";
    let mut doc = slop_html::parse(html);
    let parent = doc.find_element("div").unwrap();
    let link = doc.find_element("a").unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let viewport = Viewport { width: 800.0, height: 600.0 };
    let mut layout = layout_with(&doc, &styles, &mut fonts, viewport, &Resources::default());
    let original = layout.hit_layout();
    for class in ["show", "", "show"] {
        let old = std::iter::once(parent).chain(doc.composed_descendants(parent))
            .map(|n| (n, styles.get(n).cloned().flatten())).collect();
        doc.set_attribute(parent, "class", class);
        let changed = prep.restyle_subtrees_checked(&doc, &mut styles, &[parent]).unwrap();
        let before = layout.boxes.iter().find(|a| a.node == link).unwrap().transformed_border_box();
        let damage = layout.try_update_paint_with_damage(&doc, &[parent], &old, &styles, changed).unwrap();
        assert!(damage.any_item_changed);
        assert!(damage.mutated_nodes.is_empty());
        let moved = damage.transformed.unwrap();
        let fresh = layout_with(&doc, &styles, &mut fonts, viewport, &Resources::default());
        let rect = |layout: &LayoutResult| layout.boxes.iter().find(|a| a.node == link).unwrap().transformed_border_box();
        assert_eq!(rect(&layout), rect(&fresh));
        assert!(moved.iter().any(|r| r.node == link && !r.fixed && r.before == before && r.after == rect(&fresh)));
        let hit = |snapshot: &HitLayout| snapshot.element_at_viewport(52.0, 15.0, 0.0);
        assert_eq!(hit(&layout.hit_layout()), hit(&fresh.hit_layout()));
        assert_eq!(hit(&layout.hit_layout()) == Some(link), class == "show");
        assert_ne!(hit(&original), Some(link));
    }
}

#[test]
fn try_update_paint_only_patches_border_color_and_opacity_in_place() {
    let html = "<style>
        .card { position: relative; width: 200px; height: 100px; }
        .stroke { position: absolute; inset: 0; border: 1px solid rgb(200, 100, 50); border-radius: 12px; opacity: 0; transition: opacity 0.2s, border-color 0.2s; }
        .card.hov .stroke { opacity: 1; border-color: rgb(50, 150, 250); }
    </style><div id=card class=card><div id=stroke class=stroke></div></div>";
    let mut doc = slop_html::parse(html);
    let card = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("card")).unwrap();
    let stroke = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("stroke")).unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let mut r = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let border_of = |lay: &LayoutResult| {
        lay.items.iter().find_map(|it| match it {
            DisplayItem::Border { node: Some(n), colors, .. } if *n == stroke => Some(colors[0]),
            _ => None,
        })
    };
    assert_eq!(border_of(&r), Some((0xc86432, 0)));

    let mut old_sub = HashMap::new();
    for n in std::iter::once(card).chain(doc.composed_descendants(card)) {
        old_sub.insert(n, styles.get(n).and_then(|s| s.clone()));
    }
    doc.set_attribute(card, "class", "card hov");
    let layout_needed = prep.restyle_subtrees_checked_with_containers(&doc, &mut styles, &[card], &HashMap::new());
    assert_eq!(layout_needed, Some(false));
    assert_eq!(r.try_update_paint_only_explained(&doc, &[card], &old_sub, &styles, false), Ok(()));
    assert_eq!(border_of(&r), Some((0x3296fa, 255)));
}

#[test]
fn try_update_paint_with_damage_reports_noop_and_mutated_nodes() {
    let html = "<style>
        div { width: 100px; height: 50px; background: rgb(10, 20, 30); }
        div.alt { background: rgb(40, 50, 60); }
    </style><div id=box></div>";
    let mut doc = slop_html::parse(html);
    let box_node = doc.find_element("div").unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let mut layout = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    // No-op call: style unchanged.
    let old: HashMap<_, _> = std::iter::once(box_node).map(|n| (n, styles.get(n).cloned().flatten())).collect();
    let noop = layout.try_update_paint_with_damage(&doc, &[box_node], &old, &styles, false).unwrap();
    assert!(!noop.any_item_changed);
    assert!(noop.mutated_nodes.is_empty());
    assert!(noop.transformed.is_none());

    // Background color change: reports the mutated node, no transform damage.
    doc.set_attribute(box_node, "class", "alt");
    let layout_changed = prep.restyle_subtrees_checked(&doc, &mut styles, &[box_node]).unwrap();
    let dmg = layout.try_update_paint_with_damage(&doc, &[box_node], &old, &styles, layout_changed).unwrap();
    assert!(dmg.any_item_changed);
    assert_eq!(dmg.mutated_nodes, vec![box_node]);
    assert!(dmg.transformed.is_none());
}

#[test]
fn try_update_paint_with_damage_accepts_shallow_cursor_change_with_children() {
    let html = "<style>
        #player { width: 300px; height: 150px; cursor: auto; }
        #player.autohide { cursor: none; }
        .btn { width: 40px; height: 20px; cursor: pointer; }
    </style><div id=player><div id=wrap><span id=lbl>hi</span></div><div id=btn class=btn></div></div>";
    let mut doc = slop_html::parse(html);
    let player = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("player")).unwrap();
    let lbl = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("lbl")).unwrap();
    let btn = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("btn")).unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let mut layout = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let old: HashMap<_, _> = std::iter::once(player).map(|n| (n, styles.get(n).cloned().flatten())).collect();
    doc.set_attribute(player, "class", "autohide");
    let root_shallow = player | slop_style::SHALLOW_ROOT;
    let layout_changed = prep.restyle_subtrees_checked(&doc, &mut styles, &[root_shallow]).unwrap();
    assert!(!layout_changed);
    assert_eq!(styles[lbl].as_ref().unwrap().cursor, "none");
    assert_eq!(styles[btn].as_ref().unwrap().cursor, "pointer");
    let dmg = layout.try_update_paint_with_damage(&doc, &[root_shallow], &old, &styles, layout_changed).unwrap();
    assert!(!dmg.any_item_changed);
    assert!(dmg.mutated_nodes.is_empty());
}

#[test]
fn try_update_paint_only_patches_will_change_2d_translate_in_place() {
    let html = "<style>
        body { margin: 0; }
        .stage { position: relative; width: 200px; height: 200px; }
        .wc { position: absolute; left: 10px; top: 10px; width: 40px; height: 40px; background: rgb(0, 128, 255); will-change: transform; }
        .plain { position: absolute; left: 80px; top: 10px; width: 40px; height: 40px; background: rgb(255, 64, 0); }
    </style><div class=stage><div id=wc class=wc></div><div id=plain class=plain></div></div>";
    let mut doc = slop_html::parse(html);
    let wc = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("wc")).unwrap();
    let plain = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("plain")).unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut styles = prep.style(&doc, &HashMap::new(), None);
    let mut fonts = FontLibrary::new();
    let mut layout = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let rect_of = |lay: &LayoutResult, node: NodeId| {
        lay.boxes.iter().find(|b| b.node == node).unwrap().transformed_border_box()
    };

    // Frame 1: `none` -> `translate3d(0, 15px, 0)` patches in place with exact hit-testing & geometry.
    for tf in ["transform: translate3d(0, 15px, 0)", "transform: translate(12px, 24px)", "transform: none"] {
        let old: HashMap<_, _> = std::iter::once(wc).map(|n| (n, styles.get(n).cloned().flatten())).collect();
        let before = rect_of(&layout, wc);
        doc.set_attribute(wc, "style", tf);
        let layout_changed = prep.restyle_subtrees_checked(&doc, &mut styles, &[wc]).unwrap();
        let dmg = layout.try_update_paint_with_damage(&doc, &[wc], &old, &styles, layout_changed).unwrap();
        assert!(dmg.any_item_changed, "expected transform mutation for `{tf}`");
        let moved = dmg.transformed.as_deref().expect("expected transformed damage");
        let fresh = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
        assert_eq!(rect_of(&layout, wc), rect_of(&fresh, wc));
        assert!(moved.iter().any(|r| r.node == wc && r.before == before && r.after == rect_of(&fresh, wc)));
        let [rx, ry, rw, rh] = rect_of(&fresh, wc);
        assert_eq!(layout.hit_layout().element_at_viewport(rx + rw * 0.5, ry + rh * 0.5, 0.0), Some(wc));
    }

    // Without `will-change: transform`, translation is baked into coordinates and must fall back.
    let old_plain: HashMap<_, _> = std::iter::once(plain).map(|n| (n, styles.get(n).cloned().flatten())).collect();
    doc.set_attribute(plain, "style", "transform: translate3d(0, 10px, 0)");
    let changed = prep.restyle_subtrees_checked(&doc, &mut styles, &[plain]).unwrap();
    assert!(layout.try_update_paint_with_damage(&doc, &[plain], &old_plain, &styles, changed).is_err());
}

#[test]
fn apply_compositor_animations_updates_opacity_on_3d_layer_and_2d_transform_in_place() {
    let html = "<style>\
        @keyframes pulse { 0% { opacity: 0.2; } 100% { opacity: 1.0; } }\
        @keyframes slide { 0% { transform: translateX(0px); } 100% { transform: translateX(100px); } }\
        #card3d { width: 120px; height: 80px; background: #224466; transform: rotate3d(1, 1, 0, 12deg) translateZ(8px); animation: pulse 1000ms linear infinite; }\
        #slider { width: 60px; height: 40px; background: #662244; animation: slide 1000ms linear infinite; }\
        </style><div id=card3d><span>child</span></div><div id=slider><span>s</span></div>";
    let doc = slop_html::parse(html);
    let card3d = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("card3d")).unwrap();
    let slider = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).and_then(|e| e.attr("id")) == Some("slider")).unwrap();
    let sheet = slop_css::parse_stylesheet(html.split("<style>").nth(1).unwrap().split("</style>").next().unwrap());
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let prep = slop_style::PreparedSheets::new(std::rc::Rc::new(vec![slop_style::AuthorSheet::new(sheet, None, None)]), &env, false, true);
    let mut anim = slop_style::Animations::new();
    anim.now = 0.0;
    let mut styles = prep.style(&doc, &HashMap::new(), Some(&mut anim));
    let mut fonts = FontLibrary::new();
    let mut layout = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let rect_of = |lay: &LayoutResult, node: NodeId| {
        lay.boxes.iter().find(|b| b.node == node).unwrap().transformed_border_box()
    };

    assert!(anim.can_compositor_step(), "expected compositor-only animations");
    let updates = anim.sample_compositor(500.0).expect("mid-flight should sample");
    let dmg = layout.apply_compositor_animations(&updates).expect("compositor patch should succeed even on 3D card with opacity-only anim");
    assert!(dmg.any_item_changed);
    assert!(dmg.mutated_nodes.contains(&card3d));
    assert!(dmg.transformed.is_some());

    // Verify patched Transform values match a full relayout at t=500ms.
    let mut fresh_anim = slop_style::Animations::new();
    fresh_anim.now = 0.0;
    let _ = prep.style(&doc, &HashMap::new(), Some(&mut fresh_anim));
    fresh_anim.now = 500.0;
    let fresh_styles = prep.style(&doc, &HashMap::new(), Some(&mut fresh_anim));
    let fresh_layout = layout_with(&doc, &fresh_styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    fn find_tr(l: &LayoutResult, node: NodeId) -> Option<&Transform> {
        l.items.iter().find_map(|i| match i {
            DisplayItem::PushLayer { transform: Some(tr), .. } | DisplayItem::PushTransform(tr) if tr.node == Some(node) => Some(tr.as_ref()),
            _ => None,
        })
    }
    let got_3d = find_tr(&layout, card3d).unwrap();
    let exp_3d = find_tr(&fresh_layout, card3d).unwrap();
    assert!((got_3d.opacity.unwrap() - exp_3d.opacity.unwrap()).abs() < 1e-3);
    assert_eq!(got_3d.matrix3d, exp_3d.matrix3d, "3D matrix must stay untouched by opacity-only animation");

    let got_sl = find_tr(&layout, slider).unwrap();
    let exp_sl = find_tr(&fresh_layout, slider).unwrap();
    assert!((got_sl.translate[0] - exp_sl.translate[0]).abs() < 1e-2);
    assert_eq!(rect_of(&layout, slider), rect_of(&fresh_layout, slider));

    // Also verify SHALLOW_ROOT subtree restyle at t=500ms matches full restyle.
    let mut anim_sub = slop_style::Animations::new();
    anim_sub.now = 0.0;
    let _ = prep.style(&doc, &HashMap::new(), Some(&mut anim_sub));
    anim_sub.now = 500.0;
    let roots = [card3d | slop_style::SHALLOW_ROOT, slider | slop_style::SHALLOW_ROOT];
    assert!(prep.restyle_subtrees_timed(&doc, &mut styles, &roots, &HashMap::new(), Some(&mut anim_sub)).is_some());
    assert!((styles[card3d].as_ref().unwrap().layer_opacity.unwrap() - fresh_styles[card3d].as_ref().unwrap().layer_opacity.unwrap()).abs() < 1e-3);
}

#[test]
fn multicol_rules_span_fill_break_and_rtl() {
    // 1. column-rule (solid) centered in gap between occupied columns.
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:220px;column-count:2;column-gap:20px;column-rule:4px solid rgb(0,128,0)} .it{height:30px;background:rgb(10,20,30)}</style>\
         <div class=mc><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let rule = r.items.iter().find_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, color: 0x008000, alpha: 255, .. }
        | DisplayItem::Rect { x, y, w, h, color: 0x008000, alpha: 255, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    assert_eq!(rule, Some((108.0, 0.0, 4.0, 30.0)));

    // 2. column-span: all splits into balanced column segments with a full-width spanner.
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:220px;column-count:2;column-gap:20px} .it{height:20px;background:rgb(1,2,3)} .sp{column-span:all;height:15px;background:rgb(255,0,0)}</style>\
         <div class=mc><div class=it></div><div class=it></div><div class=sp></div><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let spanner = r.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0xff0000, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    assert_eq!(spanner, Some((0.0, 20.0, 220.0, 15.0)));
    let items: Vec<(f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x010203, .. } => Some((*x, *y)),
        _ => None,
    }).collect();
    assert_eq!(items, vec![(0.0, 0.0), (120.0, 0.0), (0.0, 35.0), (120.0, 35.0)]);

    // 3. column-fill: auto with definite height creates overflow columns (k >= n).
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:220px;height:40px;column-count:2;column-gap:20px;column-fill:auto} .it{height:40px;background:rgb(1,2,3)}</style>\
         <div class=mc><div class=it></div><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let xs: Vec<f32> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, color: 0x010203, .. } => Some(*x),
        _ => None,
    }).collect();
    assert_eq!(xs, vec![0.0, 120.0, 240.0]);

    // 4. Forced break-before: column advances to the next column without an empty leading column.
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:220px;height:60px;column-count:2;column-gap:20px;column-fill:auto} .it{height:20px;break-before:column;background:rgb(1,2,3)}</style>\
         <div class=mc><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let pos: Vec<(f32, f32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x010203, .. } => Some((*x, *y)),
        _ => None,
    }).collect();
    assert_eq!(pos, vec![(0.0, 0.0), (120.0, 0.0)]);

    // 5. RTL columns: column 0 is rightmost, column 1 is to its left.
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:220px;column-count:2;column-gap:20px;direction:rtl} .a{height:20px;background:rgb(255,0,0)} .b{height:20px;background:rgb(0,0,255)}</style>\
         <div class=mc><div class=a></div><div class=b></div></div>",
        400.0,
    );
    let red_x = r.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, color: 0xff0000, .. } => Some(*x),
        _ => None,
    });
    let blue_x = r.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, color: 0x0000ff, .. } => Some(*x),
        _ => None,
    });
    assert_eq!(red_x, Some(120.0));
    assert_eq!(blue_x, Some(0.0));
}

#[test]
fn sticky_2d_bottom_left_right_nested_and_table_flex() {
    let find = |d: &Document, id: &str| {
        d.descendants(Document::ROOT)
            .find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id)))
            .unwrap()
    };

    // 1. `bottom` sticky inside an overflow:auto scroll container.
    let html_bottom = "<style>body{margin:0} .sc{overflow:auto;height:200px} .c{height:500px} .f{height:400px} .st{position:sticky;bottom:20px;height:50px;background:green}</style>\
        <div id=sc class=sc><div class=c><div class=f></div><div id=st class=st></div></div></div>";
    let (doc0, r0) = render(html_bottom, 400.0);
    let sc0 = find(&doc0, "sc");
    // At scrollTop=0: scrollport bottom=200, inset=20 -> target bottom=180 -> top=130.
    assert_eq!(rects(&r0, GREEN)[0].1, 130.0);
    SCROLL.with(|s| s.borrow_mut().insert(sc0, ScrollOffset::new(0.0, 300.0)));
    let (_, r1) = render(html_bottom, 400.0);
    // At scrollTop=300: in-flow y = 400 - 300 = 100 (bottom=150 <= 180) -> stays at 100.
    assert_eq!(rects(&r1, GREEN)[0].1, 100.0);
    SCROLL.with(|s| s.borrow_mut().clear());

    // 2. Horizontal `left` + `right` sticky inside a flex row.
    let html_lr = "<style>body{margin:0} .sc{overflow:auto;width:200px;height:100px} .row{display:flex;width:600px} .pad{width:200px;height:40px;flex:none} .st{position:sticky;left:30px;right:20px;width:80px;height:40px;flex:none;background:green}</style>\
        <div id=sc class=sc><div class=row><div class=pad></div><div class=st></div><div class=pad></div></div></div>";
    let (doc_lr, r_lr0) = render(html_lr, 400.0);
    let sc_lr = find(&doc_lr, "sc");
    // At scrollLeft=0: in-flow x=200, scrollport right=200, right:20 -> target right=180 -> x=100.
    assert_eq!(rects(&r_lr0, GREEN)[0].0, 100.0);
    SCROLL.with(|s| s.borrow_mut().insert(sc_lr, ScrollOffset::new(200.0, 0.0)));
    let (_, r_lr1) = render(html_lr, 400.0);
    // At scrollLeft=200: in-flow x=0 < left:30 -> sticks right to x=30.
    assert_eq!(rects(&r_lr1, GREEN)[0].0, 30.0);
    SCROLL.with(|s| s.borrow_mut().clear());

    // 3. Percentage inset resolves against scrollport height (25% of 200px = 50px).
    let html_pct = "<style>body{margin:0} .sc{overflow:auto;height:200px} .w{height:1000px} .st{position:sticky;top:25%;height:40px;background:green}</style>\
        <div id=sc class=sc><div class=w><div class=st></div></div></div>";
    let (doc_p, _) = render(html_pct, 400.0);
    let sc_p = find(&doc_p, "sc");
    SCROLL.with(|s| s.borrow_mut().insert(sc_p, ScrollOffset::new(0.0, 300.0)));
    let (_, r_p) = render(html_pct, 400.0);
    assert_eq!(rects(&r_p, GREEN)[0].1, 50.0);
    SCROLL.with(|s| s.borrow_mut().clear());

    // 4. Nested sticky: outer sticks at top:0, inner sticks at top:20 inside outer.
    let html_nest = "<style>body{margin:0} .sc{overflow:auto;height:200px} .w{height:600px} .out{position:sticky;top:0;height:120px} .in{position:sticky;top:20px;height:40px;background:green}</style>\
        <div id=sc class=sc><div class=w><div class=out><div class=in></div></div></div><div style='height:400px'></div></div>";
    let (doc_n, _) = render(html_nest, 400.0);
    let sc_n = find(&doc_n, "sc");
    SCROLL.with(|s| s.borrow_mut().insert(sc_n, ScrollOffset::new(0.0, 100.0)));
    let (_, r_n1) = render(html_nest, 400.0);
    assert_eq!(rects(&r_n1, GREEN)[0].1, 20.0);
    SCROLL.with(|s| s.borrow_mut().insert(sc_n, ScrollOffset::new(0.0, 550.0)));
    let (_, r_n2) = render(html_nest, 400.0);
    // Wrap bottom is 600 - 550 = 50; outer clamps to -70, inner (h=40) clamps to 50 - 40 = 10.
    assert_eq!(rects(&r_n2, GREEN)[0].1, 10.0);
    SCROLL.with(|s| s.borrow_mut().clear());

    // 5. Table `thead` sticky constrained to the table's box.
    let html_tbl = "<style>body{margin:0} table{border-collapse:collapse} td,th{padding:0} .sc{overflow:auto;height:150px} thead{position:sticky;top:10px;background:green}</style>\
        <div id=sc class=sc><table><thead><tr><th style='width:50px;height:40px'></th></tr></thead><tbody><tr><td style='width:50px;height:200px'></td></tr></tbody></table><div style='height:300px'></div></div>";
    let (doc_t, _) = render(html_tbl, 400.0);
    let sc_t = find(&doc_t, "sc");
    SCROLL.with(|s| s.borrow_mut().insert(sc_t, ScrollOffset::new(0.0, 100.0)));
    let (_, r_t1) = render(html_tbl, 400.0);
    assert_eq!(rects(&r_t1, GREEN)[0].1, 10.0);
    SCROLL.with(|s| s.borrow_mut().insert(sc_t, ScrollOffset::new(0.0, 220.0)));
    let (_, r_t2) = render(html_tbl, 400.0);
    // Table height=240; at scrollTop=220 table bottom is 20, so 40px thead stops at -20.
    assert_eq!(rects(&r_t2, GREEN)[0].1, -20.0);
    SCROLL.with(|s| s.borrow_mut().clear());
}

#[test]
fn grid_baselines_min_size_and_abspos() {
    // 1a. Spanning item participates in its last spanned row's last-baseline group.
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template:50px 50px 50px/50px 50px;align-items:last baseline}</style>\
         <div class=g>\
           <div style='grid-area:3/1;height:40px;margin-bottom:10px;background:red'></div>\
           <div style='grid-area:1/2/4/2;height:40px;background:green'></div>\
         </div>",
        300.0,
    );
    assert_eq!(rects(&r, RED)[0].1, 100.0);
    assert_eq!(rects(&r, GREEN)[0].1, 100.0);

    // 1b. Last-baseline shims feed into intrinsic row track sizing (max_ascent + max_descent).
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:50px 50px;align-items:last baseline;background:blue}</style>\
         <div class=g>\
           <div style='height:40px;margin-bottom:20px;background:red'></div>\
           <div style='height:40px;margin-top:20px;background:green'></div>\
         </div>",
        300.0,
    );
    assert_eq!(rects(&r, BLUE)[0].3, 80.0);
    assert_eq!(rects(&r, RED)[0].1, 20.0);
    assert_eq!(rects(&r, GREEN)[0].1, 20.0);

    // 2a. Explicit `min-width: 0` vs `min-width: auto`.
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:auto auto;width:0}</style>\
         <div class=g>\
           <div style='min-width:0;height:20px;background:red'><div style='width:100px;height:10px'></div></div>\
           <div style='height:20px;background:green'><div style='width:100px;height:10px'></div></div>\
         </div>",
        300.0,
    );
    assert_eq!(rects(&r, RED).first().map(|r| r.2).unwrap_or(0.0), 0.0);
    assert_eq!(rects(&r, GREEN)[0].2, 100.0);

    // 2b. Single-axis scroll containers only zero automatic minimum size in the scrollable axis.
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-columns:auto auto;width:0}</style>\
         <div class=g>\
           <div style='overflow-x:hidden;overflow-y:clip;height:20px;background:red'><div style='width:100px;height:10px'></div></div>\
           <div style='overflow-x:clip;overflow-y:hidden;height:20px;background:green'><div style='width:100px;height:10px'></div></div>\
         </div>",
        300.0,
    );
    assert_eq!(rects(&r, RED).first().map(|r| r.2).unwrap_or(0.0), 0.0);
    assert_eq!(rects(&r, GREEN)[0].2, 100.0);

    // 3a. Grid abspos definite area `1 / -1` with gap + static position alignment.
    let (_, r) = render(
        "<style>body{margin:0} .g{position:relative;display:grid;grid-template-columns:50px 50px;grid-template-rows:60px;column-gap:20px;width:120px}</style>\
         <div class=g>\
           <div style='position:absolute;grid-column:1/-1;grid-row:1/2;width:20px;height:20px;justify-self:end;align-self:center;background:green'></div>\
         </div>",
        300.0,
    );
    let g = rects(&r, GREEN)[0];
    assert_eq!((g.0, g.1), (100.0, 20.0));

    // 3b. RTL abspos static position: `align-self: right` falls back to `start` in block axis.
    let (_, r) = render(
        "<style>body{margin:0} .g{position:relative;display:grid;direction:rtl;grid-template:40px/40px;width:40px;height:40px}</style>\
         <div class=g>\
           <div style='position:absolute;grid-area:1/1/2/2;width:10px;height:10px;align-self:right;background:green'></div>\
         </div>",
        300.0,
    );
    let g = rects(&r, GREEN)[0];
    assert_eq!((g.0, g.1), (30.0, 0.0));
}

#[test]
fn tables_level3_collapse_empty_cells_and_distribution() {
    // 1. `visibility: collapse` on a row keeps its column width contribution, collapses its height
    //    to 0 (skipping its border-spacing), and suppresses painting.
    let (_, r) = render(
        "<style>body{margin:0} table{border-spacing:10px} td{padding:0}</style>\
         <table style='background:blue'>\
           <tr style='visibility:collapse'><td style='background:red'><div style='width:120px;height:50px'></div></td></tr>\
           <tr><td style='background:green'><div style='width:40px;height:30px'></div></td></tr>\
         </table>",
        400.0,
    );
    assert!(rects(&r, RED).is_empty(), "collapsed row cell should not paint");
    let g = rects(&r, GREEN)[0];
    assert_eq!((g.0, g.1, g.2, g.3), (10.0, 10.0, 120.0, 30.0), "collapsed row keeps column width 120px and skips its vertical spacing");
    let tbl = rects(&r, BLUE)[0];
    assert_eq!((tbl.2, tbl.3), (140.0, 50.0), "table width=120+20, height=30+20");

    // 2. `empty-cells: hide` hides background and border of empty cells in separated-border tables
    //    while keeping non-empty cells visible.
    let (_, r) = render(
        "<style>body{margin:0} table{border-spacing:0;empty-cells:hide} td{padding:0;width:40px;height:20px;border:2px solid #ff0000}</style>\
         <table><tr>\
           <td style='background:red'></td>\
           <td style='background:green'><div style='width:10px;height:10px'></div></td>\
         </tr></table>",
        400.0,
    );
    assert!(rects(&r, RED).is_empty(), "empty cell with empty-cells:hide must not paint background");
    assert_eq!(rects(&r, GREEN).len(), 1, "non-empty cell must paint background");
    let border_count = r.items.iter().filter(|i| matches!(i, DisplayItem::Border { .. })).count();
    assert_eq!(border_count, 1, "only non-empty cell paints border");

    // 3. `border-collapse` conflict resolution (CSS 2.1 §17.6.2.1):
    //    `hidden` suppresses all borders, and on width tie `solid` beats `dashed`.
    let (_, r) = render(
        "<style>body{margin:0} table{border-collapse:collapse} td{padding:0;width:20px;height:20px}</style>\
         <table>\
           <tr><td style='border-bottom:4px dashed #ff0000'></td></tr>\
           <tr><td style='border-top:4px solid #008000;border-bottom:4px hidden #ff0000'></td></tr>\
           <tr><td style='border-top:6px solid #0000ff'></td></tr>\
         </table>",
        400.0,
    );
    let bs: Vec<([f32; 4], [(u32, u8); 4])> = r
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::Border { widths, colors, .. } => Some((*widths, *colors)),
            _ => None,
        })
        .collect();
    assert_eq!(bs.len(), 2, "row 3 has only hidden top border (0 width), so rows 1 & 2 emit borders: {bs:?}");
    assert_eq!(bs[0].0[2], 4.0);
    assert_eq!(bs[0].1[2].0, GREEN, "solid beats dashed on equal width");
    assert_eq!(bs[1].0[0], 4.0);
    assert_eq!(bs[1].1[0].0, GREEN, "shared edge matches winning solid green");
    assert_eq!(bs[1].0[2], 0.0, "hidden suppresses wider 6px solid border");

    // 4. `rowspan` height distribution across auto-height spanned rows distributes proportionally.
    let (_, r) = render(
        "<style>body{margin:0} table{border-spacing:0} td{padding:0}</style>\
         <table>\
           <tr><td rowspan=2 style='width:20px;background:blue'><div style='height:100px'></div></td><td style='width:20px;background:red'><div style='height:10px'></div></td></tr>\
           <tr><td style='width:20px;background:green'><div style='height:30px'></div></td></tr>\
         </table>",
        400.0,
    );
    assert_eq!(rects(&r, BLUE)[0].3, 100.0);
    assert_eq!(rects(&r, RED)[0].3, 25.0, "auto row 1 gets 10 + 60*(10/40) = 25");
    assert_eq!(rects(&r, GREEN)[0].3, 75.0, "auto row 2 gets 30 + 60*(30/40) = 75");
}

#[test]
fn css_transforms_box_and_individual_composition() {
    // 1. `transform-box: content-box` / `fill-box` vs `border-box` / `view-box`
    //    shifts `transform-origin` and percentage `translate(...)`.
    let (_, r) = render(
        "<style>
            body { margin: 0; }
            .b { width: 100px; height: 60px; padding: 10px 20px; border: 5px solid #000;
                 transform: rotate(90deg); transform-origin: 0% 0%; }
            #bb { transform-box: border-box; }
            #cb { transform-box: content-box; }
            #fb { transform-box: fill-box; }
        </style>
        <div id=bb class=b></div><div id=cb class=b></div><div id=fb class=b></div>",
        400.0,
    );
    let origins: Vec<[f32; 2]> = r
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushLayer { transform: Some(t), .. } | DisplayItem::PushTransform(t) => Some(t.origin),
            _ => None,
        })
        .collect();
    assert_eq!(origins.len(), 3, "expected 3 transformed layers: {origins:?}");
    // Border box width = 100 + 40 + 10 = 150, height = 60 + 20 + 10 = 90.
    // Content box inset from border box top-left = (border-left 5 + padding-left 20 = 25, border-top 5 + padding-top 10 = 15).
    assert!((origins[0][0] - 0.0).abs() < 0.01 && (origins[0][1] - 0.0).abs() < 0.01, "border-box origin: {:?}", origins[0]);
    assert!((origins[1][0] - 25.0).abs() < 0.01 && (origins[1][1] - 105.0).abs() < 0.01, "content-box origin: {:?}", origins[1]);
    assert!((origins[2][0] - 25.0).abs() < 0.01 && (origins[2][1] - 195.0).abs() < 0.01, "fill-box origin (alias for content-box): {:?}", origins[2]);

    // Percentage `translate(50%, 50%)` resolves against border box (75, 45) vs content box (50, 30).
    let (_, r) = render(
        "<style>
            body { margin: 0; }
            .t { width: 100px; height: 60px; padding: 10px 20px; border: 5px solid #000;
                 transform: translate(50%, 50%); }
        </style>
        <div class=t style='background:#ff0000; transform-box:border-box'></div>
        <div class=t style='background:#008000; transform-box:content-box'></div>",
        400.0,
    );
    let red = rects(&r, 0xff0000)[0];
    let green = rects(&r, 0x008000)[0];
    assert!((red.0 - 75.0).abs() < 0.01 && (red.1 - 45.0).abs() < 0.01, "border-box translate(50%, 50%): {red:?}");
    assert!((green.0 - 50.0).abs() < 0.01 && (green.1 - 120.0).abs() < 0.01, "content-box translate(50%, 50%): {green:?}");

    // 2. Individual transform composition order: translate -> rotate -> scale -> transform (CSS Transforms 2 §3.3),
    //    plus CSSOM computed serialization and `transform-style: preserve-3d` grouping-property flattening.
    let html = "<style>
        #comp { translate: 10px 0px; rotate: 90deg; scale: 2 1; transform: translateX(20px); }
        #flat { transform-style: preserve-3d; opacity: 0.5; transform-box: content-box; backface-visibility: hidden; perspective: calc(-10px); }
    </style><div id=comp></div><div id=flat></div>";
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width: 400.0, height: 600.0, device_pixel_ratio: 1.0 });
    let style_of = |id: &str| {
        let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
        styles[n].as_deref().unwrap()
    };
    let comp = style_of("comp");
    let m = comp.resolve_transform_4x4(100.0, 100.0).expect("combined transform matrix");
    // T(10,0) * R(90deg) * S(2,1) * T(20,0): (0,0) -> (20,0) -> (40,0) -> (0,40) -> (10,40).
    assert!((m[12] - 10.0).abs() < 1e-4 && (m[13] - 40.0).abs() < 1e-4, "expected translation (10, 40), got ({}, {})", m[12], m[13]);
    assert!(m[0].abs() < 1e-4 && (m[1] - 2.0).abs() < 1e-4 && (m[4] + 1.0).abs() < 1e-4 && m[5].abs() < 1e-4, "unexpected 2x2: [{}, {}, {}, {}]", m[0], m[1], m[4], m[5]);

    let flat = style_of("flat");
    assert!(!flat.preserve_3d, "opacity < 1 must flatten used transform-style to flat");
    assert_eq!(slop_style::cssom::css_value(flat, "transform-style").as_deref(), Some("preserve-3d"));
    assert_eq!(slop_style::cssom::css_value(flat, "transform-box").as_deref(), Some("content-box"));
    assert_eq!(slop_style::cssom::css_value(flat, "backface-visibility").as_deref(), Some("hidden"));
    assert_eq!(slop_style::cssom::css_value(flat, "perspective").as_deref(), Some("0px"));

    // 3. Non-replaced inline elements are non-transformable (CSS Transforms 1 §2).
    let (_, r) = render(
        "<style>body{margin:0} span{transform:rotate(45deg);background:#ff0000}</style><span>hi</span>",
        400.0,
    );
    let tf_count = r
        .items
        .iter()
        .filter(|i| matches!(i, DisplayItem::PushLayer { transform: Some(_), .. } | DisplayItem::PushTransform(_)))
        .count();
    assert_eq!(tf_count, 0, "non-replaced inline span must not create a transform layer");
}

#[test]
fn writing_modes_orientation_combine_and_propagation() {
    // 1. `text-orientation` 3-way CSSOM (`mixed | upright | sideways`) & inheritance,
    //    plus `text-combine-upright` (`none | all`).
    let html = "<style>
        #m { text-orientation: mixed; }
        #u { text-orientation: upright; text-combine-upright: all; }
        #s { text-orientation: sideways-right; }
    </style><div id=m></div><div id=u><span id=inh></span></div><div id=s></div>";
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width: 400.0, height: 600.0, device_pixel_ratio: 1.0 });
    let style_of = |id: &str| {
        let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
        styles[n].as_deref().unwrap()
    };
    assert_eq!(slop_style::cssom::css_value(style_of("m"), "text-orientation").as_deref(), Some("mixed"));
    assert_eq!(slop_style::cssom::css_value(style_of("m"), "text-combine-upright").as_deref(), Some("none"));
    assert_eq!(slop_style::cssom::css_value(style_of("u"), "text-orientation").as_deref(), Some("upright"));
    assert_eq!(slop_style::cssom::css_value(style_of("u"), "text-combine-upright").as_deref(), Some("all"));
    assert_eq!(slop_style::cssom::css_value(style_of("inh"), "text-orientation").as_deref(), Some("upright"));
    assert_eq!(slop_style::cssom::css_value(style_of("inh"), "text-combine-upright").as_deref(), Some("all"));
    assert_eq!(slop_style::cssom::css_value(style_of("s"), "text-orientation").as_deref(), Some("sideways"));

    // 2. Vertical layout distinguishes `upright` vs `sideways` vs `mixed` (UTR #50).
    let count_inner_tf = |html: &str| {
        let (_, r) = render(html, 400.0);
        r.items.iter().filter(|i| matches!(i, DisplayItem::PushTransform(_))).count()
    };
    let upright_tf = count_inner_tf("<style>body{margin:0} div{writing-mode:vertical-rl;text-orientation:upright;font-size:20px}</style><div>AB</div>");
    let sideways_tf = count_inner_tf("<style>body{margin:0} div{writing-mode:vertical-rl;text-orientation:sideways;font-size:20px}</style><div>AB</div>");
    let mixed_ascii_tf = count_inner_tf("<style>body{margin:0} div{writing-mode:vertical-rl;text-orientation:mixed;font-size:20px}</style><div>AB</div>");
    let mixed_cjk_tf = count_inner_tf("<style>body{margin:0} div{writing-mode:vertical-rl;text-orientation:mixed;font-size:20px}</style><div>A\u{6F22}</div>");
    assert_eq!(upright_tf, 3, "text-orientation: upright counter-rotates both Latin glyphs (+1 outer vertical-rl)");
    assert_eq!(sideways_tf, 1, "text-orientation: sideways leaves glyphs rotated (+1 outer vertical-rl)");
    assert_eq!(mixed_ascii_tf, 1, "text-orientation: mixed leaves ASCII rotated (+1 outer vertical-rl)");
    assert_eq!(mixed_cjk_tf, 2, "text-orientation: mixed counter-rotates CJK ideograph but not ASCII (+1 outer vertical-rl)");

    // 3. `text-combine-upright: all` combines text into a single 1em atomic horizontal run with scaleX compression.
    let (_, r) = render(
        "<style>body{margin:0} .v{writing-mode:vertical-rl;font-size:20px;line-height:1} .c{text-combine-upright:all}</style>\
         <div class=v><span class=c>2026</span></div>",
        400.0,
    );
    let combine_tfs: Vec<[f32; 4]> = r
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::PushTransform(t) => Some(t.matrix),
            _ => None,
        })
        .collect();
    assert_eq!(combine_tfs.len(), 2, "text-combine-upright: all emits one combined transform (+1 outer vertical-rl): {combine_tfs:?}");
    // In vertical-rl, counter-matrix is [0, -scale_x, 1, 0]; 4 digits are wider than 1em so 0 < scale_x < 1.
    let scale_x = -combine_tfs[1][1];
    assert!(scale_x > 0.0 && scale_x < 1.0, "expected horizontal compression scale_x in (0, 1), got {scale_x}");

    // 4. `wm-propagation-body`: `body` writing-mode propagates to viewport unless `html` or `body` has `contain`.
    let (_, r_prop) = render(
        "<style>body{margin:0;writing-mode:vertical-rl} .b{width:50px;height:50px;background:red}</style><div class=b></div>",
        400.0,
    );
    let (_, r_contained) = render(
        "<style>html{contain:paint} body{margin:0;writing-mode:vertical-rl} .b{width:50px;height:50px;background:red}</style><div class=b></div>",
        400.0,
    );
    let prop_box = r_prop.boxes.iter().find(|b| (b.w - 50.0).abs() < 0.5 && (b.h - 50.0).abs() < 0.5).expect("propagated box");
    let cont_box = r_contained.boxes.iter().find(|b| (b.w - 50.0).abs() < 0.5 && (b.h - 50.0).abs() < 0.5).expect("contained box");
    assert!((prop_box.x - 350.0).abs() < 1.0, "propagated vertical-rl root starts at right edge (x=350), got {:?}", prop_box);
    assert!(cont_box.x.abs() < 1.0, "contained html prevents body writing-mode propagation (x=0), got {:?}", cont_box);
}

#[test]
fn css_masking_no_clip_svg_mask_and_clip_path() {
    // 1. `mask-clip: no-clip`, `mask-origin` geometry boxes, and `mask-mode` CSSOM serialization.
    let html = "<style>
        #nc { mask-image: linear-gradient(black, black); mask-clip: no-clip; mask-origin: fill-box; mask-mode: luminance; }
        #ms { mask-mode: match-source; mask-clip: view-box; mask-origin: stroke-box; }
        #al { mask-mode: alpha; mask-border: luminance; }
    </style><div id=nc></div><div id=ms></div><div id=al></div>";
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width: 400.0, height: 600.0, device_pixel_ratio: 1.0 });
    let style_of = |id: &str| {
        let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
        styles[n].as_deref().unwrap()
    };
    assert_eq!(style_of("nc").mask[0].clip, slop_style::background::BOX_NO_CLIP);
    assert_eq!(style_of("nc").mask[0].origin, slop_style::background::BOX_FILL);
    assert_eq!(slop_style::cssom::css_value(style_of("nc"), "mask-clip").as_deref(), Some("no-clip"));
    assert_eq!(slop_style::cssom::css_value(style_of("nc"), "mask-origin").as_deref(), Some("fill-box"));
    assert_eq!(slop_style::cssom::css_value(style_of("nc"), "mask-mode").as_deref(), Some("luminance"));
    assert_eq!(slop_style::cssom::css_value(style_of("ms"), "mask-mode").as_deref(), Some("match-source"));
    assert_eq!(slop_style::cssom::css_value(style_of("ms"), "mask-clip").as_deref(), Some("view-box"));
    assert_eq!(slop_style::cssom::css_value(style_of("ms"), "mask-origin").as_deref(), Some("stroke-box"));
    assert_eq!(slop_style::cssom::css_value(style_of("al"), "mask-mode").as_deref(), Some("alpha"));
    assert_eq!(slop_style::cssom::css_value(style_of("al"), "mask-border-mode").as_deref(), Some("luminance"));

    // 2. `mask-clip: no-clip` emits no `PushClip` and tiles over an overflowing child.
    let (_, r_nc) = render(
        "<style>body{margin:0} .m{width:40px;height:40px;mask-image:linear-gradient(black,black);mask-size:40px 40px;mask-clip:no-clip;position:relative}\
         .ov{position:absolute;left:0;top:0;width:100px;height:40px;background:purple}</style>\
         <div class=m><div class=ov></div></div>",
        400.0,
    );
    let mask_fill = r_nc
        .items
        .iter()
        .find_map(|i| match i {
            DisplayItem::PushTransform(t) => t.mask.as_ref().map(|m| m.0.clone()),
            _ => None,
        })
        .expect("layer mask");
    assert!(!mask_fill.items.iter().any(|i| matches!(i, DisplayItem::PushClip { .. })), "no-clip must not emit PushClip");
    let grad_tiles = mask_fill.items.iter().filter(|i| matches!(i, DisplayItem::Gradient { .. })).count();
    assert!(grad_tiles >= 3, "no-clip should tile across 100px overflowing child (>=3 40px tiles), got {grad_tiles}");

    // 3. Inline SVG `<mask>` `mask-image: url(#id)` with `match-source` respects `mask-type`.
    let (_, r_svg) = render(
        "<style>body{margin:0} .a{width:100px;height:100px;background:blue;mask-image:url(#ml);mask-mode:match-source}\
         .b{width:100px;height:100px;background:blue;mask-image:url(#ma);mask-mode:match-source}\
         #ma{mask-type:alpha}</style>\
         <div class=a></div><div class=b></div>\
         <svg width=0 height=0><mask id=ml><rect width=100 height=100 fill=white/></mask>\
         <mask id=ma><rect width=100 height=100 fill=blue/></mask></svg>",
        400.0,
    );
    let svg_mask_modes: Vec<u8> = r_svg
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::Backgrounds { mask: Some(m), .. } => m.groups.first().map(|g| g.mode),
            _ => None,
        })
        .collect();
    assert_eq!(svg_mask_modes, vec![2, 1], "SVG <mask> match-source defaults to luminance (2) and respects mask-type: alpha (1)");

    // 4. `clip-path: url(#id)` with `<polygon>`, `<rect rx>`, `<use>`, `transform`, and `clip-rule: evenodd`.
    let (_, r_cp) = render(
        "<style>body{margin:0} .c{width:100px;height:100px;background:green;clip-path:url(#cp)}</style>\
         <div class=c></div>\
         <svg width=0 height=0>\
           <defs><polygon id=tri points=\"0,0 20,0 10,20\"/></defs>\
           <clipPath id=cp>\
             <rect x=10 y=10 width=60 height=40 rx=8 clip-rule=\"evenodd\"/>\
             <use href=\"#tri\" x=5 y=5 transform=\"translate(10,0)\"/>\
           </clipPath>\
         </svg>",
        400.0,
    );
    let (even_odd, pts) = r_cp
        .items
        .iter()
        .find_map(|i| match i {
            DisplayItem::PushTransform(t) => t.clip_polygon.as_deref().cloned(),
            _ => None,
        })
        .expect("resolved SVG clip-path polygon");
    assert!(even_odd, "clip-rule=evenodd should be preserved");
    // Rounded rect (4 corners * 13 pts = 52) + triangle via <use> (3 pts) joined together.
    assert!(pts.len() >= 55, "expected rounded rect + transformed <use> polygon vertices, got {}", pts.len());
}

#[test]
fn calc_size_layout_resolution() {
    let (doc, r) = render(
        "<style>body{margin:0} #c{width:500px} #a{width:calc-size(auto, size * 0.6 + 23px);height:20px} #b{height:calc-size(auto, size * 2 + 10px)} #inner{height:40px}</style>\
         <div id=c><div id=a></div><div id=b><div id=inner></div></div></div>",
        600.0,
    );
    let find_id = |id: &str| doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let a = find_id("a");
    let b = find_id("b");
    let ra = r.boxes.iter().find(|bx| bx.node == a).expect("box for #a");
    let rb = r.boxes.iter().find(|bx| bx.node == b).expect("box for #b");
    assert!((ra.w - 323.0).abs() < 0.5, "expected #a width 323px, got {}", ra.w);
    assert!((rb.h - 90.0).abs() < 0.5, "expected #b height 90px (2*40+10), got {}", rb.h);
}

#[test]
fn inset_box_shadow_paints_above_background_and_below_border() {
    let (_, r) = render(
        "<style>body{margin:0} #b{width:100px;height:60px;border:5px solid #000;border-radius:12px;\
         background:#ff0000;box-shadow:4px 4px 0 #00ff00, inset 2px 3px 6px 1px #0000ff}</style>\
         <div id=b></div>",
        400.0,
    );
    let outer_idx = r.items.iter().position(|i| matches!(i, DisplayItem::Shadow { inset: false, color: 0x00ff00, .. })).expect("outer shadow");
    let bg_idx = r.items.iter().position(|i| matches!(i, DisplayItem::RoundRect { color: 0xff0000, .. })).expect("background");
    let inset_idx = r.items.iter().position(|i| matches!(i, DisplayItem::Shadow { inset: true, color: 0x0000ff, .. })).expect("inset shadow");
    let border_idx = r.items.iter().position(|i| matches!(i, DisplayItem::Border { .. })).expect("border");
    assert!(outer_idx < bg_idx, "outer shadow paints below background");
    assert!(bg_idx < inset_idx, "inset shadow paints above background");
    assert!(inset_idx < border_idx, "inset shadow paints below border");
    let DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, radii, inset, .. } = r.items[inset_idx] else { unreachable!() };
    assert!(inset);
    // Padding box is inset by 5px border on all sides; inner radii = 12 - 5 = 7.
    assert_eq!((x, y, w, h), (5.0, 5.0, 100.0, 60.0));
    assert_eq!((dx, dy, blur, spread), (2.0, 3.0, 6.0, 1.0));
    assert_eq!(radii, [7.0; 4]);
}

#[test]
fn background_attachment_local_scrolls_inside_scroll_container() {
    let html = "<style>body{margin:0} #s{width:100px;height:100px;overflow:auto;\
                background:linear-gradient(red, blue) 0 0 / 50px 50px no-repeat local}\
                #c{height:300px}</style><div id=s><div id=c></div></div>";
    let (doc, _) = render(html, 400.0);
    let pane = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("s"))).unwrap();
    SCROLL.with(|s| s.borrow_mut().insert(pane, ScrollOffset::new(0.0, 40.0)));
    let (_, r) = render(html, 400.0);
    SCROLL.with(|s| s.borrow_mut().clear());

    let push_scroll = r.items.iter().position(|i| matches!(i, DisplayItem::PushScroll { node, .. } if *node == pane)).expect("PushScroll");
    let pop_scroll = r.items[push_scroll..].iter().position(|i| matches!(i, DisplayItem::PopScroll)).map(|d| push_scroll + d).expect("PopScroll");
    let local_bg = r.items[push_scroll + 1..pop_scroll].iter().find_map(|i| match i {
        DisplayItem::Backgrounds { area, items, .. } => Some((*area, items.as_slice())),
        _ => None,
    }).expect("local Backgrounds inside PushScroll");
    assert!((local_bg.0[1] - (-40.0)).abs() < 0.5, "local background area y shifted by -scroll_y: {:?}", local_bg.0);
    let tile_y = local_bg.1.iter().find_map(|i| match i {
        DisplayItem::Gradient { y, .. } => Some(*y),
        _ => None,
    }).expect("gradient tile");
    assert!((tile_y - (-40.0)).abs() < 0.5, "local gradient tile y shifted by -scroll_y: {tile_y}");
}

#[test]
fn anchor_try_tactic_order_and_scope() {
    let box_of = |doc: &Document, r: &LayoutResult, id: &str| -> [f32; 4] {
        let node = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).expect(id);
        let b = r.boxes.iter().find(|b| b.node == node).expect(id);
        [b.x, b.y, b.w, b.h]
    };

    // 1. try-tactic flipping position-area (flip-block) and sizing + inset:initial (flip-start).
    let (doc, r) = render(
        "<style>
            body { margin: 0; }
            #cb { position: relative; width: 400px; height: 400px; }
            #a { position: absolute; left: 150px; top: 50px; width: 100px; height: 50px; anchor-name: --a; }
            #t1 { position: absolute; position-anchor: --a; position-area: top; width: 60px; height: 80px; position-try-fallbacks: flip-block; }
            @position-try --pf { inset: initial; left: 10px; top: 20px; min-width: 1px; min-height: 2px; }
            #t2 { position: absolute; left: 500px; width: 30px; height: 40px; position-try-fallbacks: --pf flip-start; }
        </style>
        <div id=cb><div id=a></div><div id=t1></div><div id=t2></div></div>",
        600.0,
    );
    let b1 = box_of(&doc, &r, "t1");
    assert!((b1[1] - 100.0).abs() < 0.5 && (b1[3] - 80.0).abs() < 0.5, "flip-block position-area: {b1:?}");
    let b2 = box_of(&doc, &r, "t2");
    assert!((b2[0] - 20.0).abs() < 0.5 && (b2[1] - 10.0).abs() < 0.5 && (b2[2] - 40.0).abs() < 0.5 && (b2[3] - 30.0).abs() < 0.5, "flip-start sizing: {b2:?}");

    // 2. position-try-order: most-width with inset: unset chooses the wider IMCB (--left).
    let (doc, r) = render(
        "<style>
            body { margin: 0; }
            #cb { position: relative; width: 400px; height: 400px; }
            #a { position: absolute; left: 200px; top: 100px; width: 100px; height: 100px; anchor-name: --a; }
            @position-try --right { inset: unset; left: anchor(right); }
            @position-try --left { inset: unset; right: anchor(left); }
            #t { position: absolute; position-anchor: --a; left: 450px; width: 40px; height: 40px; position-try: most-width --right, --left; }
        </style>
        <div id=cb><div id=a></div><div id=t></div></div>",
        600.0,
    );
    let bt = box_of(&doc, &r, "t");
    assert!((bt[0] - 160.0).abs() < 0.5, "most-width picked --left: {bt:?}");

    // 3. anchor-scope with comma-separated names hides the scoped anchor from siblings.
    let (doc, r) = render(
        "<style>
            body { margin: 0; }
            #cb { position: relative; width: 200px; height: 200px; }
            .a1 { anchor-name: --a; height: 20px; }
            .sc { anchor-scope: --a, --b; }
            .a2 { anchor-name: --a, --b; height: 30px; }
            #t { position: absolute; position-anchor: --a; top: anchor(bottom); width: 10px; height: 10px; }
        </style>
        <div id=cb><div class=a1></div><div class=sc><div class=a2></div></div><div id=t></div></div>",
        400.0,
    );
    let bs = box_of(&doc, &r, "t");
    assert!((bs[1] - 20.0).abs() < 0.5, "anchor-scope skipped scoped --a: {bs:?}");
}

#[test]
fn css_fonts_feature_and_variation_collection() {
    let doc = slop_html::parse(
        r#"<div id="t" style="font-kerning: none; font-variant-ligatures: no-common-ligatures discretionary-ligatures; font-variant-caps: small-caps; font-variant-numeric: tabular-nums slashed-zero; font-variant-east-asian: ruby; font-variant-position: super; font-feature-settings: 'ss01' 1, 'liga' 1; font-weight: 650; font-stretch: 125%; font-style: oblique 12deg; font-optical-sizing: auto; font-size: 24px; font-variation-settings: 'wght' 700, 'CASL' 0.5;">hello</div>"#,
    );
    let env = slop_css::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let styles = slop_style::Styler::new(&doc, &[], &env).style(&doc, &std::collections::HashMap::new(), None);
    let el = doc
        .descendants(slop_html::Document::ROOT)
        .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("t")))
        .unwrap();
    let st = styles.get(el).and_then(|o| o.as_deref()).unwrap();

    let features = crate::measure::collect_font_features(st);
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"kern", value: 0 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"dlig", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"smcp", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"tnum", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"zero", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"ruby", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"sups", value: 1 }));
    assert!(features.contains(&slop_font::FeatureSetting { tag: *b"ss01", value: 1 }));
    // font-feature-settings comes last and overrides font-variant-ligatures.
    assert_eq!(features.last(), Some(&slop_font::FeatureSetting { tag: *b"ss01", value: 1 }));

    let vars = crate::measure::collect_font_variations(st);
    assert!(vars.contains(&(*b"wght", 650.0)));
    assert!(vars.contains(&(*b"wdth", 125.0)));
    assert!(vars.contains(&(*b"slnt", -12.0)));
    assert!(vars.contains(&(*b"opsz", 24.0)));
    assert!(vars.contains(&(*b"wght", 700.0)));
    assert!(vars.contains(&(*b"CASL", 0.5)));

    // @font-feature-values + font-variant-alternates + font-variant-emoji.
    let sheet = slop_css::parse_stylesheet(
        r#"@font-feature-values fwf { @styleset { fancy: 2 5; } @swash { swirl: 1; } }"#,
    );
    let doc2 = slop_html::parse(
        r#"<div id="e" style="font-family: fwf; font-variant-alternates: styleset(fancy) swash(swirl); font-variant-emoji: text;">&#x1F600;</div>"#,
    );
    let styles2 = slop_style::Styler::new(&doc2, &[slop_style::AuthorSheet::new(sheet, None, None)], &env)
        .style(&doc2, &std::collections::HashMap::new(), None);
    let el2 = doc2
        .descendants(slop_html::Document::ROOT)
        .find(|&n| doc2.element(n).is_some_and(|e| e.attr("id") == Some("e")))
        .unwrap();
    let st2 = styles2.get(el2).and_then(|o| o.as_deref()).unwrap();
    let feats2 = crate::measure::collect_font_features(st2);
    assert!(feats2.contains(&slop_font::FeatureSetting { tag: *b"ss02", value: 1 }));
    assert!(feats2.contains(&slop_font::FeatureSetting { tag: *b"ss05", value: 1 }));
    assert!(feats2.contains(&slop_font::FeatureSetting { tag: *b"swsh", value: 1 }));
    assert!(feats2.contains(&slop_font::FeatureSetting { tag: *b"cswh", value: 1 }));
    assert_eq!(crate::measure::apply_font_variant_emoji("\u{1F600}", "text").as_ref(), "\u{1F600}\u{FE0E}");
    assert_eq!(crate::measure::apply_font_variant_emoji("\u{2139}", "emoji").as_ref(), "\u{2139}\u{FE0F}");
    assert_eq!(crate::measure::apply_font_variant_emoji("\u{1F600}", "unicode").as_ref(), "\u{1F600}\u{FE0F}");
    assert_eq!(crate::measure::apply_font_variant_emoji("\u{2139}", "unicode").as_ref(), "\u{2139}\u{FE0E}");
}

#[test]
fn css_break_orphans_widows_margins_monolithic_clone_and_containers() {
    // 1. Widows constraint: 4 lines of 20px in a 70px column with widows: 2
    //    splits 2+2 (instead of 3+1) so the second column has 2 lines.
    let (_, r) = render(
        "<style>body{margin:0} .mc{width:200px;height:70px;column-count:2;column-gap:0;column-fill:auto;font-size:16px;line-height:20px;orphans:2;widows:2}</style>\
         <div class=mc><div>a<br>b<br>c<br>d</div></div>",
        400.0,
    );
    let col0_texts = r.items.iter().filter(|i| matches!(i, DisplayItem::Text { x, .. } if *x < 50.0)).count();
    let col1_texts = r.items.iter().filter(|i| matches!(i, DisplayItem::Text { x, .. } if *x >= 90.0)).count();
    assert_eq!((col0_texts, col1_texts), (2, 2));

    // 2. Margin truncation at unforced break vs preservation at forced break (CSS Break 3 §5.2).
    let (_, r_unforced) = render(
        "<style>body{margin:0} .mc{width:200px;height:50px;column-count:2;column-gap:0;column-fill:auto} .a{height:40px;background:rgb(1,2,3)} .b{margin-top:20px;height:30px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=a></div><div class=b></div></div>",
        400.0,
    );
    let b_unforced = r_unforced.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x008000, .. } => Some((*x, *y)),
        _ => None,
    });
    assert_eq!(b_unforced, Some((100.0, 0.0)));

    let (_, r_forced) = render(
        "<style>body{margin:0} .mc{width:200px;height:80px;column-count:2;column-gap:0;column-fill:auto} .a{height:20px;background:rgb(1,2,3)} .b{break-before:column;margin-top:15px;height:20px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=a></div><div class=b></div></div>",
        400.0,
    );
    let b_forced = r_forced.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x008000, .. } => Some((*x, *y)),
        _ => None,
    });
    assert_eq!(b_forced, Some((100.0, 15.0)));

    // 3. Monolithic box (overflow: hidden) pushed intact to next column when space permits.
    let (_, r_mono) = render(
        "<style>body{margin:0} .mc{width:200px;height:100px;column-count:2;column-gap:0;column-fill:auto} .a{height:60px;background:rgb(1,2,3)} .m{overflow:hidden;height:60px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=a></div><div class=m></div></div>",
        400.0,
    );
    let m_rects: Vec<(f32, f32, f32)> = r_mono.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, h, color: 0x008000, .. } => Some((*x, *y, *h)),
        _ => None,
    }).collect();
    assert_eq!(m_rects, vec![(100.0, 0.0, 60.0)]);

    // 4. box-decoration-break: clone vs slice on a fragmented bordered container.
    let (_, r_clone) = render(
        "<style>body{margin:0} .mc{width:100px;height:100px;column-count:2;column-gap:0;column-fill:auto} .c{padding:5px 0;border-top:10px solid rgb(0,128,0);border-bottom:10px solid rgb(0,128,0);box-decoration-break:clone;background:rgb(0,128,0)} .in{height:140px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=c><div class=in></div></div></div>",
        400.0,
    );
    let clone_borders: Vec<(f32, f32, f32, [f32; 4])> = r_clone.items.iter().filter_map(|i| match i {
        DisplayItem::Border { x, y, h, widths, .. } => Some((*x, *y, *h, *widths)),
        _ => None,
    }).collect();
    assert_eq!(clone_borders.len(), 2);
    assert_eq!(clone_borders[0], (0.0, 0.0, 100.0, [10.0, 0.0, 10.0, 0.0]));
    assert_eq!(clone_borders[1], (50.0, 0.0, 100.0, [10.0, 0.0, 10.0, 0.0]));

    let (_, r_slice) = render(
        "<style>body{margin:0} .mc{width:100px;height:100px;column-count:2;column-gap:0;column-fill:auto} .c{border-top:10px solid rgb(0,128,0);border-bottom:10px solid rgb(0,128,0);height:180px}</style>\
         <div class=mc><div class=c></div></div>",
        400.0,
    );
    let slice_borders: Vec<(f32, f32, [f32; 4])> = r_slice.items.iter().filter_map(|i| match i {
        DisplayItem::Border { x, y, widths, .. } => Some((*x, *y, *widths)),
        _ => None,
    }).collect();
    assert_eq!(slice_borders.len(), 2);
    assert_eq!(slice_borders[0], (0.0, 0.0, [10.0, 0.0, 0.0, 0.0]));
    assert_eq!(slice_borders[1], (50.0, 0.0, [0.0, 0.0, 10.0, 0.0]));

    // 5. Grid container fragmentation: 200px grid sliced across two 100px columns.
    let (_, r_grid) = render(
        "<style>body{margin:0} .mc{width:100px;height:100px;column-count:2;column-gap:0;column-fill:auto} .g{display:grid;height:200px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=g></div></div>",
        400.0,
    );
    let grid_rects: Vec<(f32, f32, f32, f32)> = r_grid.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0x008000, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).collect();
    assert_eq!(grid_rects, vec![(0.0, 0.0, 50.0, 100.0), (50.0, 0.0, 50.0, 100.0)]);

    // 6. Table break-avoidance (break-inside: avoid + break-before: avoid on td) and repeated thead.
    let (_, r_tbl) = render(
        "<style>body{margin:0} table{border-spacing:0} td{padding:0;break-inside:avoid}</style>\
         <div style='width:100px;height:100px;column-count:2;column-gap:0;column-fill:auto'>\
           <table>\
             <tr><td style='width:50px;height:50px;background:rgb(1,2,3)'></td></tr>\
             <tr><td style='width:50px;height:50px;background:rgb(0,128,0)'></td></tr>\
             <tr><td style='width:50px;height:50px;background:rgb(0,128,0);break-before:avoid'></td></tr>\
           </table>\
         </div>",
        400.0,
    );
    let green_tds: Vec<(f32, f32)> = r_tbl.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x008000, .. } => Some((*x, *y)),
        _ => None,
    }).collect();
    assert_eq!(green_tds, vec![(50.0, 0.0), (50.0, 50.0)]);

    let (_, r_thead) = render(
        "<style>body{margin:0} table{border-spacing:0} td{padding:0;break-inside:avoid}</style>\
         <div style='width:100px;height:100px;column-count:2;column-gap:0;column-fill:auto'>\
           <table>\
             <thead><tr><td style='width:50px;height:20px;background:rgb(0,0,255)'></td></tr></thead>\
             <tbody>\
               <tr><td style='width:50px;height:40px;background:rgb(0,128,0)'></td></tr>\
               <tr><td style='width:50px;height:40px;background:rgb(0,128,0)'></td></tr>\
               <tr><td style='width:50px;height:40px;background:rgb(0,128,0)'></td></tr>\
             </tbody>\
           </table>\
         </div>",
        400.0,
    );
    let hdr_rects: Vec<(f32, f32)> = r_thead.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x0000ff, .. } => Some((*x, *y)),
        _ => None,
    }).collect();
    assert_eq!(hdr_rects, vec![(0.0, 0.0), (50.0, 0.0)]);
}

#[test]
fn scroll_state_container_layout_containment_and_states() {
    // 1. `container-type: scroll-state` does NOT apply size containment or establish a BFC.
    let (doc, r) = render(
        "<style>body{margin:0} #c{margin-top:50px;container-type:scroll-state;width:fit-content} #ch{margin-top:50px;width:100px;height:100px}</style>\
         <div id=c><div id=ch></div></div>",
        400.0,
    );
    let find_box = |d: &Document, res: &LayoutResult, id: &str| {
        let n = d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
        let b = res.boxes.iter().find(|b| b.node == n).expect("box");
        (b.x, b.y, b.w, b.h)
    };
    let cb = find_box(&doc, &r, "c");
    let chb = find_box(&doc, &r, "ch");
    assert!((cb.2 - 100.0).abs() < 1.0 && (cb.3 - 100.0).abs() < 1.0, "scroll-state keeps intrinsic size: {cb:?}");
    assert!((chb.1 - 50.0).abs() < 1.0, "scroll-state allows margin collapse: {chb:?}");

    // 2. Scrollable detection (`overflow: auto` vs `overflow: hidden` vs `overflow: visible`).
    let (doc2, _) = render(
        "<style>body{margin:0} .s{container-type:scroll-state;width:100px;height:100px} .tall{height:300px}\
         #auto{overflow-y:auto} #hid{overflow-y:hidden} #vis{overflow-y:visible}</style>\
         <div id=auto class=s><div class=tall></div></div>\
         <div id=hid class=s><div class=tall></div></div>\
         <div id=vis class=s><div class=tall></div></div>",
        400.0,
    );
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let st_auto = slop_style::container::scroll_state_for(node_of(&doc2, "auto"));
    let st_hid = slop_style::container::scroll_state_for(node_of(&doc2, "hid"));
    let st_vis = slop_style::container::scroll_state_for(node_of(&doc2, "vis"));
    assert_eq!(st_auto.scrollable, slop_style::container::EDGE_BOTTOM);
    assert_eq!(st_hid.scrollable, 0);
    assert_eq!(st_vis.scrollable, 0);

    // 3. Sticky `stuck: bottom` on initial render when pushed past viewport bottom.
    let (doc3, _) = render(
        "<style>body{margin:0} #f{height:2000px} #st{container-type:scroll-state;position:sticky;bottom:0;height:40px}</style>\
         <div id=f></div><div id=st></div>",
        400.0,
    );
    let st_stuck = slop_style::container::scroll_state_for(node_of(&doc3, "st"));
    assert_eq!(st_stuck.stuck, slop_style::container::EDGE_BOTTOM);
    slop_style::container::clear_scroll_states();
}

#[test]
fn css_gaps_grid_flex_multicol_decorations() {
    // 1. Grid: column + row rules, rule-overlap order, spanning-item break, overlap-join inset.
    let (_, r) = render(
        "<style>body{margin:0} .g{display:grid;grid-template:repeat(3,100px)/repeat(3,100px);gap:20px;\
         rule:6px solid;column-rule-color:rgb(128,0,0);row-rule-color:rgb(0,0,128);\
         rule-visibility-items:between;rule-inset:overlap-join}</style>\
         <div class=g>\
           <div style='grid-area:1/1/4/2'></div>\
           <div style='grid-area:1/2/2/4'></div>\
           <div></div><div></div><div></div><div></div>\
         </div>",
        400.0,
    );
    let gaps: Vec<(bool, f32, f32, f32, f32, u32)> = r.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, vertical, color, .. } => Some((*vertical, *x, *y, *w, *h, *color)),
        _ => None,
    }).collect();
    // Default rule-overlap is row-over-column: vertical col rules come before horizontal row rules.
    assert_eq!(gaps.len(), 4);
    assert!(gaps[0].0 && gaps[1].0 && !gaps[2].0 && !gaps[3].0);
    // Col gap 0 runs full height 0..340 at x=107..113.
    assert_eq!(gaps[0], (true, 107.0, 0.0, 6.0, 340.0, 0x800000));
    // Col gap 1 starts at junction with row gap 0 (110) extended by overlap-join (-3 -> 107) to 340.
    assert_eq!(gaps[1], (true, 227.0, 107.0, 6.0, 233.0, 0x800000));
    // Row gaps 0 & 1 start at junction with col gap 0 (110 - 3 = 107) to 340.
    assert_eq!(gaps[2], (false, 107.0, 107.0, 233.0, 6.0, 0x000080));
    assert_eq!(gaps[3], (false, 107.0, 227.0, 233.0, 6.0, 0x000080));

    // 2. Grid: rule-overlap: column-over-row reverses paint order.
    let (_, r2) = render(
        "<style>body{margin:0} .g{display:grid;grid-template:50px 50px/50px 50px;gap:10px;\
         column-rule:4px solid rgb(255,0,0);row-rule:4px solid rgb(0,255,0);rule-overlap:column-over-row}</style>\
         <div class=g><div></div><div></div><div></div><div></div></div>",
        200.0,
    );
    let order: Vec<bool> = r2.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { vertical, .. } => Some(*vertical),
        _ => None,
    }).collect();
    assert_eq!(order, vec![false, true]);

    // 3. Flex row-wrap: emits both cross-axis row rule and main-axis column rules.
    let (_, rf) = render(
        "<style>body{margin:0} .f{display:flex;flex-wrap:wrap;width:110px;gap:10px;\
         column-rule:4px solid rgb(255,0,0);row-rule:4px solid rgb(0,0,255)}\
         .it{width:50px;height:40px}</style>\
         <div class=f><div class=it></div><div class=it></div><div class=it></div><div class=it></div></div>",
        200.0,
    );
    let fgaps: Vec<(bool, f32, f32, f32, f32)> = rf.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, vertical, .. } => Some((*vertical, *x, *y, *w, *h)),
        _ => None,
    }).collect();
    // 2 vertical col rules (one per line) + 1 horizontal row rule (between lines).
    assert_eq!(fgaps.len(), 3);
    assert!(fgaps[0].0 && fgaps[1].0 && !fgaps[2].0);
    assert_eq!(fgaps[2], (false, 0.0, 43.0, 110.0, 4.0));

    // 4. Multicol: multi-value column-rule-color and cap inset.
    let (_, rm) = render(
        "<style>body{margin:0} .mc{width:340px;column-count:3;column-gap:20px;\
         column-rule-width:4px;column-rule-style:solid;column-rule-color:rgb(255,0,0), rgb(0,0,255);\
         column-rule-inset-cap:5px} .it{height:30px;background:gray}</style>\
         <div class=mc><div class=it></div><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let mgaps: Vec<(f32, f32, f32, f32, u32)> = rm.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, color, .. } => Some((*x, *y, *w, *h, *color)),
        _ => None,
    }).collect();
    assert_eq!(mgaps.len(), 2);
    assert_eq!(mgaps[0], (108.0, 5.0, 4.0, 20.0, 0xff0000));
    assert_eq!(mgaps[1], (228.0, 5.0, 4.0, 20.0, 0x0000ff));

    // 5. Grid: junction insets anchor at track edges (0px = track edge, -5px extends into gap) + RTL.
    let (_, rg) = render(
        "<style>body{margin:0} .g{display:grid;width:220px;grid-template:repeat(2,100px)/repeat(2,100px);gap:20px;\
         column-rule:4px solid rgb(255,0,0);row-rule:4px solid rgb(0,0,255);\
         column-rule-break:intersection;column-rule-inset-junction-end:-5px;\
         row-rule-break:intersection;row-rule-inset-start:10px;direction:rtl}</style>\
         <div class=g><div></div><div></div><div></div><div></div></div>",
        300.0,
    );
    let gg: Vec<(bool, f32, f32, f32, f32)> = rg.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, vertical, .. } => Some((*vertical, *x, *y, *w, *h)),
        _ => None,
    }).collect();
    assert_eq!(gg.len(), 4);
    // Col segment 0: y=0..105 (100 - (-5)), col segment 1: y=120..220 (height 100).
    assert_eq!(gg[0], (true, 108.0, 0.0, 4.0, 105.0));
    assert_eq!(gg[1], (true, 108.0, 120.0, 4.0, 100.0));
    // Row segments in RTL: logical start = right, inset 10px from right edge of each track.
    assert_eq!(gg[2], (false, 120.0, 108.0, 90.0, 4.0));
    assert_eq!(gg[3], (false, 0.0, 108.0, 90.0, 4.0));

    // 6. Flex: row-reverse assigns multi-value colors in placement order (right-to-left) + intersection break.
    let (_, rfr) = render(
        "<style>body{margin:0} .f{display:flex;flex-direction:row-reverse;width:170px;gap:10px;\
         column-rule-width:4px;column-rule-style:solid;column-rule-color:rgb(255,0,0),rgb(0,0,255)}\
         .f>div{width:50px;height:50px}</style>\
         <div class=f><div></div><div></div><div></div></div>",
        200.0,
    );
    let frg: Vec<(f32, u32)> = rfr.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, color, .. } => Some((*x, *color)),
        _ => None,
    }).collect();
    assert_eq!(frg, vec![(53.0, 0x0000ff), (113.0, 0xff0000)]);

    // 7. Grid-lanes (column lanes): grid-axis column rules + per-lane stacking row rules + spanner break.
    let (_, rgl) = render(
        "<style>body{margin:0} .l{display:grid-lanes;grid-template-columns:repeat(2,80px);gap:20px;width:180px;\
         column-rule:4px solid rgb(0,0,255);row-rule:4px solid rgb(255,215,0)}\
         .a{height:60px}.s{grid-column:1/-1;height:40px}</style>\
         <div class=l><div class=a></div><div class=a></div><div class=s></div></div>",
        200.0,
    );
    let glg: Vec<(bool, f32, f32, f32, f32)> = rgl.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, vertical, .. } => Some((*vertical, *x, *y, *w, *h)),
        _ => None,
    }).collect();
    // 1 vertical col rule stopped before spanner (y=0..60) + 2 horizontal row rules (lane 0: 0..80, lane 1: 100..180).
    assert_eq!(glg.len(), 3);
    assert_eq!(glg[0], (true, 88.0, 0.0, 4.0, 60.0));
    assert_eq!(glg[1], (false, 0.0, 68.0, 80.0, 4.0));
    assert_eq!(glg[2], (false, 100.0, 68.0, 80.0, 4.0));

    // 8. Multicol with column-wrap: wrap emits both broken column rules and row rule between wrapped rows.
    let (_, rmw) = render(
        "<style>body{margin:0} .mc{width:200px;height:130px;column-count:3;column-width:60px;column-height:60px;\
         column-gap:10px;row-gap:10px;column-wrap:wrap;column-fill:auto;\
         column-rule:4px solid rgb(0,0,255);row-rule:4px solid rgb(255,215,0)}\
         p{margin:0;height:60px}</style>\
         <div class=mc><p></p><p></p><p></p><p></p><p></p><p></p></div>",
        240.0,
    );
    let mwg: Vec<(bool, f32, f32, f32, f32)> = rmw.items.iter().filter_map(|i| match i {
        DisplayItem::GapRule { x, y, w, h, vertical, .. } => Some((*vertical, *x, *y, *w, *h)),
        _ => None,
    }).collect();
    // 4 vertical column segments (2 gaps * 2 rows, each 60px tall) + 1 horizontal row rule (width 200px at y=63).
    assert_eq!(mwg.len(), 5);
    assert_eq!(mwg[0], (true, 63.0, 0.0, 4.0, 60.0));
    assert_eq!(mwg[1], (true, 63.0, 70.0, 4.0, 60.0));
    assert_eq!(mwg[2], (true, 133.0, 0.0, 4.0, 60.0));
    assert_eq!(mwg[3], (true, 133.0, 70.0, 4.0, 60.0));
    assert_eq!(mwg[4], (false, 0.0, 63.0, 200.0, 4.0));
}

#[test]
fn motion_path_and_will_change_layout() {
    // 1. SVG path() translation + 90deg rotation (matches WPT offset-path-string-001).
    let (_, r1) = render(
        "<style>body{margin:0} #t{position:absolute;left:300px;top:0;width:300px;height:200px;\
         background:lime;transform-origin:0 0;offset-path:path('m 0 0 v 200');offset-distance:120px}</style>\
         <div id=t></div>",
        800.0,
    );
    let tr = r1.items.iter().find_map(|i| match i {
        DisplayItem::PushTransform(t) | DisplayItem::PushLayer { transform: Some(t), .. } => Some(t),
        _ => None,
    }).expect("motion path layer");
    assert!((tr.origin[0] - 300.0).abs() < 0.5 && (tr.origin[1] - 120.0).abs() < 0.5, "origin={:?}", tr.origin);
    assert!(tr.matrix[0].abs() < 1e-3 && (tr.matrix[1] - 1.0).abs() < 1e-3, "matrix={:?}", tr.matrix);

    // 2. ray(180deg closest-corner contain) with offset-position: auto & offset-rotate: 0deg
    //    (matches WPT offset-path-ray-contain-001: translates (-5, 40) from (30, 40) -> (25, 80)).
    let (_, r2) = render(
        "<style>body{margin:0} #c{width:300px;height:300px}\
         #t{position:relative;left:30px;top:40px;width:10px;height:10px;background:rgb(0,255,0);\
         offset-path:ray(180deg closest-corner contain);offset-rotate:0deg;offset-distance:100%;offset-position:auto}</style>\
         <div id=c><div id=t></div></div>",
        400.0,
    );
    let rect2 = r2.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0x00ff00, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("green rect");
    assert!((rect2.0 - 25.0).abs() < 0.5 && (rect2.1 - 80.0).abs() < 0.5, "rect={rect2:?}");

    // 3. inset() basic-shape motion path (matches WPT offset-path-shape-inset-001).
    let (_, r3) = render(
        "<style>body{margin:0} #o{position:relative;left:100px;top:100px;width:600px;height:400px}\
         #b{position:relative;top:100px;width:100px;height:100px;background:green;\
         offset-path:inset(10px 10px 10px 10px);offset-distance:60%}</style>\
         <div id=o><div id=b></div></div>",
        800.0,
    );
    let tr3 = r3.items.iter().find_map(|i| match i {
        DisplayItem::PushTransform(t) | DisplayItem::PushLayer { transform: Some(t), .. } => Some(t),
        _ => None,
    }).expect("inset motion layer");
    // Anchor (50,50) lands at (100+398, 100+390) = (498, 490) with 180deg rotation.
    assert!((tr3.origin[0] - 498.0).abs() < 1.0 && (tr3.origin[1] - 490.0).abs() < 1.0, "origin={:?}", tr3.origin);
    assert!((tr3.matrix[0] + 1.0).abs() < 1e-2 && tr3.matrix[1].abs() < 1e-2, "matrix={:?}", tr3.matrix);

    // 4. circle() motion path at 25% -> 6 o'clock (matches WPT offset-path-shape-circle-001).
    let (_, r4) = render(
        "<style>body{margin:0} #o{position:relative;left:100px;top:100px;width:600px;height:400px}\
         #b{position:relative;width:100px;height:100px;background:green;\
         offset-path:circle(closest-side at center);offset-distance:25%}</style>\
         <div id=o><div id=b></div></div>",
        800.0,
    );
    let tr4 = r4.items.iter().find_map(|i| match i {
        DisplayItem::PushTransform(t) | DisplayItem::PushLayer { transform: Some(t), .. } => Some(t),
        _ => None,
    }).expect("circle motion layer");
    // Center=(400,300), r=200, 25% clockwise from 3 o'clock = (400, 500), tangent 180deg.
    assert!((tr4.origin[0] - 400.0).abs() < 1.0 && (tr4.origin[1] - 500.0).abs() < 1.0, "origin={:?}", tr4.origin);
    assert!((tr4.matrix[0] + 1.0).abs() < 1e-2 && tr4.matrix[1].abs() < 1e-2, "matrix={:?}", tr4.matrix);

    // 5. will-change: position creates abspos CB but NOT fixedpos CB, and creates stacking context.
    let (_, r5) = render(
        "<style>body{margin:0} #wc{will-change:position;margin:100px 0 0 100px;width:100px;height:100px}\
         #abs{position:absolute;top:0;left:50px;width:50px;height:50px;background:rgb(0,128,0)}\
         #fix{position:fixed;top:10px;left:10px;width:50px;height:50px;background:rgb(0,0,255)}</style>\
         <div id=wc><div id=abs></div><div id=fix></div></div>",
        400.0,
    );
    let abs_rect = r5.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x008000, .. } => Some((*x, *y)),
        _ => None,
    }).expect("abs rect");
    assert_eq!(abs_rect, (150.0, 100.0), "will-change: position must contain abspos");
    let fix_rect = r5.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x0000ff, .. } => Some((*x, *y)),
        _ => None,
    }).expect("fixed rect stays viewport-fixed");
    assert_eq!(fix_rect, (10.0, 10.0));
}

#[test]
fn ruby_margin_trim_and_css_rhythm_layout() {
    if !has_fonts() {
        return;
    }

    // 1. CSS Box 4 margin-trim: block trims both block-start and block-end child margins.
    let (doc1, r1) = render(
        "<style>body{margin:0} #c{margin-trim:block;width:100px;background:rgb(0,128,0)}\
         #a{margin-top:50px;margin-bottom:50px;width:100px;height:50px}</style>\
         <div id=c><div id=a></div></div>",
        400.0,
    );
    let c_id = doc1.descendants(slop_html::Document::ROOT).find(|&n| doc1.element(n).is_some_and(|e| e.attr("id") == Some("c"))).unwrap();
    let c_box = r1.boxes.iter().find(|b| b.node == c_id).expect("container box");
    assert!((c_box.y - 0.0).abs() < 0.5 && (c_box.h - 50.0).abs() < 0.5, "c_box={c_box:?}");

    // 2. CSS Box 4 margin-trim: trailing self-collapsing children at block-end.
    let (doc2, r2) = render(
        "<style>body{margin:0} #c{margin-trim:block;width:100px}\
         #i1{height:50px;margin-bottom:40px}\
         #i2{height:0;margin-top:50px;margin-bottom:40px}</style>\
         <div id=c><div id=i1></div><div id=i2></div></div>",
        400.0,
    );
    let c2_id = doc2.descendants(slop_html::Document::ROOT).find(|&n| doc2.element(n).is_some_and(|e| e.attr("id") == Some("c"))).unwrap();
    let i2_id = doc2.descendants(slop_html::Document::ROOT).find(|&n| doc2.element(n).is_some_and(|e| e.attr("id") == Some("i2"))).unwrap();
    let c2_box = r2.boxes.iter().find(|b| b.node == c2_id).expect("c2 box");
    let i2_box = r2.boxes.iter().find(|b| b.node == i2_id).expect("i2 box");
    assert!((c2_box.h - 50.0).abs() < 0.5, "c2_box={c2_box:?}");
    assert!((i2_box.y - 50.0).abs() < 0.5, "i2_box={i2_box:?}");

    // 3. CSS Rhythm 1: block-step-size rounds definite and zero outer sizes up to step unit.
    let (doc3, r3) = render(
        "<style>body{margin:0} #c1,#c2{display:flow-root;width:100px}\
         #b1{block-step-size:100px;height:33px}\
         #b2{block-step-size:100px}</style>\
         <div id=c1><div id=b1></div></div><div id=c2><div id=b2></div></div>",
        400.0,
    );
    let c1_id = doc3.descendants(slop_html::Document::ROOT).find(|&n| doc3.element(n).is_some_and(|e| e.attr("id") == Some("c1"))).unwrap();
    let c2_id = doc3.descendants(slop_html::Document::ROOT).find(|&n| doc3.element(n).is_some_and(|e| e.attr("id") == Some("c2"))).unwrap();
    let c1_box = r3.boxes.iter().find(|b| b.node == c1_id).expect("c1 box");
    let c2_box = r3.boxes.iter().find(|b| b.node == c2_id).expect("c2 box");
    assert!((c1_box.h - 100.0).abs() < 0.5, "c1_box={c1_box:?}");
    assert!((c2_box.h - 100.0).abs() < 0.5, "c2_box={c2_box:?}");

    // 4. CSS Rhythm 1: line-height-step snaps line box height up to multiple of step.
    let (doc4, r4) = render(
        "<style>body{margin:0} #p{font-size:16px;line-height:20px;line-height-step:50px}</style>\
         <div id=p>hello</div>",
        400.0,
    );
    let p_id = doc4.descendants(slop_html::Document::ROOT).find(|&n| doc4.element(n).is_some_and(|e| e.attr("id") == Some("p"))).unwrap();
    let p_box = r4.boxes.iter().find(|b| b.node == p_id).expect("p box");
    assert!((p_box.h - 50.0).abs() < 0.5, "p_box={p_box:?}");

    // 5. CSS Ruby 1: basic inline ruby layout and autohide of matching annotation.
    let (_, r5) = render(
        "<style>body{margin:0;font-size:20px}</style>\
         <ruby><rb>A</rb><rb>B</rb><rt>x</rt><rt>B</rt></ruby>",
        400.0,
    );
    let texts: Vec<&str> = r5.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert!(texts.contains(&"A") && texts.contains(&"B") && texts.contains(&"x"), "texts={texts:?}");
    // Second <rt>B</rt> matches base <rb>B</rb> and must be autohidden (only one "B" painted).
    assert_eq!(texts.iter().filter(|&&t| t == "B").count(), 1, "autohide failed: texts={texts:?}");
}

#[test]
fn contain_size_flex_grid_and_intrinsic_size() {
    // 1. Grid with `contain: size` keeps explicit tracks and gaps, ignoring item size.
    let (doc1, r1) = render(
        "<style>body{margin:0} \
         #g{display:inline-grid; contain:size; grid-template-columns:40px 60px; grid-template-rows:20px 30px; gap:10px 5px;} \
         #g>div{width:300px; height:300px;}</style>\
         <div id=g><div></div></div>",
        500.0,
    );
    let g_id = doc1.descendants(slop_html::Document::ROOT).find(|&n| doc1.element(n).is_some_and(|e| e.attr("id") == Some("g"))).unwrap();
    let g_box = r1.boxes.iter().find(|b| b.node == g_id).expect("g box");
    assert!((g_box.w - 105.0).abs() < 0.5, "grid contain:size width expected 105, got {:?}", g_box);
    assert!((g_box.h - 60.0).abs() < 0.5, "grid contain:size height expected 60, got {:?}", g_box);

    // 2. Flex with `contain: size` and `max-height: max-content` must not grow to child height.
    let (doc2, r2) = render(
        "<style>body{margin:0} \
         #f{display:flex; contain:size; contain-intrinsic-size:50px 25px; max-height:max-content;} \
         #f>div{width:200px; height:200px;}</style>\
         <div id=f><div></div></div>",
        500.0,
    );
    let f_id = doc2.descendants(slop_html::Document::ROOT).find(|&n| doc2.element(n).is_some_and(|e| e.attr("id") == Some("f"))).unwrap();
    let f_box = r2.boxes.iter().find(|b| b.node == f_id).expect("f box");
    assert!((f_box.h - 25.0).abs() < 0.5, "flex contain:size height expected 25, got {:?}", f_box);

    // 3. `container-type: inline-size` with `contain-intrinsic-width` uses the intrinsic width.
    let (doc3, r3) = render(
        "<style>body{margin:0} \
         #c{display:inline-block; container-type:inline-size; contain-intrinsic-width:80px;} \
         #c>div{width:300px; height:10px;}</style>\
         <div id=c><div></div></div>",
        500.0,
    );
    let c_id = doc3.descendants(slop_html::Document::ROOT).find(|&n| doc3.element(n).is_some_and(|e| e.attr("id") == Some("c"))).unwrap();
    let c_box = r3.boxes.iter().find(|b| b.node == c_id).expect("c box");
    assert!((c_box.w - 80.0).abs() < 0.5, "container-type:inline-size width expected 80, got {:?}", c_box);
}

#[test]
fn css_text_break_spaces_hyphens_indent_justify_align_last() {
    // 1. `overflow-wrap: anywhere` and `word-break: break-word` shrink `min-content` to 1 char,
    //    while `overflow-wrap: break-word` keeps the full word width.
    let (doc1, r1) = render(
        "<style>body{margin:0;font:20px/1 monospace} \
         #a{width:min-content;overflow-wrap:anywhere} \
         #b{width:min-content;word-break:break-word} \
         #c{width:min-content;overflow-wrap:break-word}</style>\
         <div id=a>XXXX</div><div id=b>XXXX</div><div id=c>XXXX</div>",
        400.0,
    );
    let box_of = |doc: &slop_html::Document, r: &crate::LayoutResult, id: &str| {
        let nid = doc.descendants(slop_html::Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
        r.boxes.iter().find(|b| b.node == nid).unwrap().clone()
    };
    let ba = box_of(&doc1, &r1, "a");
    let bb = box_of(&doc1, &r1, "b");
    let bc = box_of(&doc1, &r1, "c");
    assert!(ba.w < bc.w * 0.5, "overflow-wrap:anywhere min-content ({}) should be much smaller than break-word ({})", ba.w, bc.w);
    assert!((ba.w - bb.w).abs() < 0.5, "word-break:break-word ({}) should match overflow-wrap:anywhere ({})", bb.w, ba.w);

    // 2. `hyphens: none` suppresses soft hyphen breaking; `hyphens: manual` with
    //    `hyphenate-character: ""` breaks without inserting a visible "-".
    let (_, r2) = render(
        "<style>body{margin:0;font:16px/1 monospace} \
         #n{width:6ch;hyphens:none} \
         #m{width:6ch;hyphens:manual;hyphenate-character:\"\"}</style>\
         <div id=n>abcd&shy;efgh</div><div id=m>abcd&shy;efgh</div>",
        400.0,
    );
    let texts2: Vec<&str> = r2.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert!(texts2.contains(&"abcdefgh"), "hyphens:none should keep word unbroken: {texts2:?}");
    assert!(texts2.contains(&"abcd") && texts2.contains(&"efgh"), "hyphens:manual should break at &shy;: {texts2:?}");
    assert!(!texts2.contains(&"-"), "hyphenate-character:\"\" must not emit '-': {texts2:?}");

    // 3. `text-indent: hanging` indents subsequent lines (not the first), and
    //    `text-indent: each-line` indents lines after `<br>`.
    let (_, r3) = render(
        "<style>body{margin:0;font:10px/1 monospace} \
         #h{width:120px;text-indent:40px hanging} \
         #e{width:120px;text-indent:40px each-line}</style>\
         <div id=h>aaaa<br>bbbb</div><div id=e>cccc<br>dddd</div>",
        400.0,
    );
    let x_of = |r: &crate::LayoutResult, needle: &str| {
        r.items.iter().find_map(|i| match i {
            DisplayItem::Text { text, x, .. } if text == needle => Some(*x),
            _ => None,
        }).unwrap()
    };
    assert!(x_of(&r3, "aaaa") < 1.0, "hanging first line must not be indented");
    assert!((x_of(&r3, "bbbb") - 40.0).abs() < 1.0, "hanging second line must be indented by 40px");
    assert!((x_of(&r3, "cccc") - 40.0).abs() < 1.0, "each-line first line must be indented by 40px");
    assert!((x_of(&r3, "dddd") - 40.0).abs() < 1.0, "each-line line after <br> must be indented by 40px");

    // 4. `text-align-last: right` aligns the last line right, and `text-justify: inter-character`
    //    with `text-align-last: justify` stretches single-word characters across the line.
    let (_, r4) = render(
        "<style>body{margin:0;font:16px/1 monospace} \
         #al{width:200px;text-align:left;text-align-last:right} \
         #jc{width:200px;text-align-last:justify;text-justify:inter-character}</style>\
         <div id=al>hi</div><div id=jc>AB</div>",
        400.0,
    );
    assert!(x_of(&r4, "hi") > 100.0, "text-align-last:right should align 'hi' to the right: x={}", x_of(&r4, "hi"));
    assert!(x_of(&r4, "A") < 1.0 && x_of(&r4, "B") > 150.0, "text-justify:inter-character should push 'B' to right edge");
}

#[test]
fn overflow_4_and_5_layout_features() {
    // 1. `text-overflow: <string>` with segment-break normalization and `<input>` truncation.
    let (_, r1) = render(
        "<style>body{margin:0;font:16px/1 monospace} \
         .s{width:100px;white-space:nowrap;overflow:hidden;text-overflow:\"Hi\\0A\\0AHi\"} \
         input{width:80px;text-overflow:\"[...]\"}</style>\
         <div class=s>abcdefghijklmnopqrstuvwxyz</div>\
         <input value=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\">",
        400.0,
    );
    let texts: Vec<&str> = r1.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert!(texts.iter().any(|&t| t == "Hi Hi"), "normalized text-overflow string marker expected, got {texts:?}");
    assert!(texts.iter().any(|t| t.ends_with("[...]")), "input text-overflow marker expected, got {texts:?}");

    // 2. Single-axis `overflow-x: clip` does not clip Y or apply border-radius corner clipping.
    let (_, r2) = render(
        "<style>body{margin:0} #c{width:100px;height:100px;overflow-x:clip;border-radius:50%}</style>\
         <div id=c><div style='width:200px;height:100px;background:green'></div></div>",
        400.0,
    );
    let clip = r2.items.iter().find_map(|i| match i {
        DisplayItem::PushClip { x, y, w, h, radii, .. } => Some((*x, *y, *w, *h, *radii)),
        _ => None,
    }).expect("PushClip for overflow-x: clip");
    assert!((clip.2 - 100.0).abs() < 0.5, "clip width should be 100px, got {}", clip.2);
    assert!(clip.3 > 10000.0, "single-axis overflow-x: clip should leave Y unbounded, got h={}", clip.3);
    assert_eq!(clip.4, [0.0; 4], "single-axis clip must not apply border-radius clipping");

    // 3. `scroll-marker-group: before` places the group box before the scroll container,
    //    and `::scroll-marker` boxes are laid out inside it.
    let (_, r3) = render(
        "<style>body{margin:0} \
         #sc{width:200px;height:100px;overflow:auto;scroll-marker-group:before} \
         #sc::scroll-marker-group{display:flex;height:20px;background:rgb(0,128,0)} \
         #sc div{width:200px;height:100px} \
         #sc div::scroll-marker{content:\"\";width:10px;height:10px;background:rgb(0,0,255)}</style>\
         <div id=sc><div></div><div></div></div>",
        400.0,
    );
    let green_y = r3.items.iter().find_map(|i| match i {
        DisplayItem::Rect { y, color, .. } if *color == 0x008000 => Some(*y),
        _ => None,
    }).expect("green ::scroll-marker-group rect");
    let blue_count = r3.items.iter().filter(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == 0x0000ff)).count();
    assert!(green_y < 1.0, "::scroll-marker-group (before) should be placed at y=0, got {green_y}");
    assert_eq!(blue_count, 2, "expected 2 ::scroll-marker boxes inside ::scroll-marker-group");
}

#[test]
fn multicol_nested_spanners_abspos_tables_and_wrapping() {
    // 1. Nested `column-span: all` inside a normal non-BFC block spans the multicol,
    //    while one inside a BFC (`overflow: hidden`) remains regular column content.
    let (_, r1) = render(
        "<style>body{margin:0} .mc{width:200px;column-count:2;column-gap:0} \
         .it{height:20px;background:rgb(1,2,3)} .sp{column-span:all;height:15px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=it></div><div class=it></div><div><div class=sp></div></div><div class=it></div></div>",
        400.0,
    );
    let sp = r1.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0x008000, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    });
    assert_eq!(sp, Some((0.0, 20.0, 200.0, 15.0)));

    let (_, r2) = render(
        "<style>body{margin:0} .mc{width:200px;column-count:2;column-gap:0} \
         .bfc{overflow:hidden} .sp{column-span:all;height:20px;background:rgb(0,128,0)}</style>\
         <div class=mc><div class=bfc><div class=sp></div></div></div>",
        400.0,
    );
    let non_sp_w = r2.items.iter().find_map(|i| match i {
        DisplayItem::Rect { w, color: 0x008000, .. } => Some(*w),
        _ => None,
    });
    assert_eq!(non_sp_w, Some(100.0), "column-span: all inside BFC must stay 1 column wide");

    // 2. Abspos static position inside a column segment after a spanner tracks its column.
    let (_, r3) = render(
        "<style>body{margin:0} .mc{position:relative;width:400px;columns:2;column-gap:0} \
         .abs{position:absolute;width:100px;height:100px;background:rgb(0,128,0)}</style>\
         <div class=mc>\
           <div style='height:70px'></div>\
           <div style='column-span:all;height:10px'></div>\
           <div style='height:35px'></div>\
           <div style='height:15px'></div>\
           <div class=abs></div>\
           <div style='height:20px'></div>\
         </div>",
        400.0,
    );
    let abs_pos = r3.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, color: 0x008000, .. } => Some((*x, *y)),
        _ => None,
    });
    assert_eq!(abs_pos, Some((200.0, 60.0)));

    // 3. `display: table-cell` as a multicol container distributes columns across its width.
    let (_, r4) = render(
        "<style>body{margin:0} .cell{display:table-cell;width:200px;column-count:2;column-gap:0} \
         .it{height:30px;background:rgb(0,0,255)}</style>\
         <div class=cell><div class=it></div><div class=it></div></div>",
        400.0,
    );
    let cell_xs: Vec<f32> = r4.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, color: 0x0000ff, .. } => Some(*x),
        _ => None,
    }).collect();
    assert_eq!(cell_xs, vec![0.0, 100.0]);

    // 4. Multicol Level 2 `column-height` + `column-wrap: wrap` wraps overflow columns into rows.
    let (_, r5) = render(
        "<style>body{margin:0} .mc{width:100px;columns:2;column-gap:0;column-fill:auto;column-height:50px;column-wrap:wrap}</style>\
         <div class=mc><div style='height:200px;background:rgb(0,128,0)'></div></div>",
        400.0,
    );
    let rects: Vec<(f32, f32, f32, f32)> = r5.items.iter().filter_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0x008000, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).collect();
    assert_eq!(rects, vec![(0.0, 0.0, 50.0, 50.0), (50.0, 0.0, 50.0, 50.0), (0.0, 50.0, 50.0, 50.0), (50.0, 50.0, 50.0, 50.0)]);
}

#[test]
fn sizing_stretch_abspos_grid_table_float_and_aspect_ratio() {
    // 1. Abspos `height: stretch` with auto insets stretches from static position (CB content-box origin)
    //    to the far edge of the CB padding-box, minus own vertical margins.
    let (_, r1) = render(
        "<style>body{margin:0} .cb{position:relative;width:40px;height:50px;padding:5px 3px} \
         .t{position:absolute;width:20px;height:stretch;margin:2px 0 3px 0;background:rgb(0,128,0)}</style>\
         <div class=cb><div class=t></div></div>",
        400.0,
    );
    let abs_h = r1.items.iter().find_map(|i| match i {
        DisplayItem::Rect { h, color: 0x008000, .. } => Some(*h),
        _ => None,
    });
    assert_eq!(abs_h, Some(50.0));

    // 2. Grid item with `height: stretch` fills its definite grid row minus margins.
    let (_, r2) = render(
        "<style>body{margin:0} .g{display:grid;grid-template-rows:35px;width:50px} \
         .t{height:stretch;margin:2px 0 3px 0;background:rgb(0,128,0)}</style>\
         <div class=g><div class=t></div></div>",
        400.0,
    );
    let grid_h = r2.items.iter().find_map(|i| match i {
        DisplayItem::Rect { h, color: 0x008000, .. } => Some(*h),
        _ => None,
    });
    assert_eq!(grid_h, Some(30.0));

    // 3. Table percentage `min-width` beside/below a float resolves against the full containing block width.
    let (_, r3) = render(
        "<style>body{margin:0} .c{width:100px} .f{float:right;width:50px;height:10px} \
         .t{display:table;width:10px;min-width:100%;height:40px;background:rgb(0,0,255)}</style>\
         <div class=c><div class=f></div><div class=t></div></div>",
        400.0,
    );
    let tbl_w = r3.items.iter().find_map(|i| match i {
        DisplayItem::Rect { w, color: 0x0000ff, .. } => Some(*w),
        _ => None,
    });
    assert_eq!(tbl_w, Some(100.0));

    // 4. `aspect-ratio` automatic minimum size respects single-axis scroll containers (`overflow-y: clip` vs `hidden`).
    let (_, r4) = render(
        "<style>body{margin:0} .t{aspect-ratio:1/1;width:100px;overflow-x:hidden;overflow-y:clip;background:rgb(0,128,0)} \
         .c{width:200px;height:200px}</style>\
         <div class=t><div class=c></div></div>",
        400.0,
    );
    let ar_h = r4.items.iter().find_map(|i| match i {
        DisplayItem::Rect { h, color: 0x008000, .. } => Some(*h),
        _ => None,
    });
    assert_eq!(ar_h, Some(200.0));
}

#[test]
fn anchor_position_area_scrollable_cb_orthogonal_wm_and_fallbacks() {
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    // 1. `position-area` modifies the containing block before percentage sizes
    //    and `anchor()` insets resolve.
    let (doc1, r1) = render(
        "<style>body{margin:0} #cb{position:relative;width:200px;height:200px} \
         #a{anchor-name:--a;position:absolute;left:75px;top:75px;width:50px;height:50px} \
         #t{position:absolute;position-anchor:--a;position-area:bottom right;top:anchor(bottom);left:anchor(right);width:50%;height:50%;background:rgb(0,128,0)}</style>\
         <div id=cb><div id=a></div><div id=t></div></div>",
        400.0,
    );
    let t1 = node_of(&doc1, "t");
    let b1 = r1.boxes.iter().find(|b| b.node == t1).unwrap().border_box();
    // Bottom-right region is [125..200] x [125..200] (75x75); 50% of 75 = 37.5.
    assert!((b1[0] - 125.0).abs() < 0.5 && (b1[1] - 125.0).abs() < 0.5, "pos: {b1:?}");
    assert!((b1[2] - 37.5).abs() < 0.5 && (b1[3] - 37.5).abs() < 0.5, "size: {b1:?}");
    let cs1 = r1.anchored.get(&t1).unwrap();
    assert_eq!(slop_style::cssom::css_value(cs1, "top").as_deref(), Some("0px"));
    assert_eq!(slop_style::cssom::css_value(cs1, "left").as_deref(), Some("0px"));

    // 2. Scrollable containing block expands an anchor-positioned box with a
    //    valid default anchor to the scroller's overflow area.
    let (doc2, r2) = render(
        "<style>body{margin:0} .s{overflow:hidden;position:relative;width:80px;height:80px;padding:10px} \
         .f{min-width:180px;min-height:180px} .a{anchor-name:--a} \
         #t{position:absolute;position-anchor:--a;inset:0;place-self:stretch}</style>\
         <div class=s><div class=f><div class=a></div></div><div id=t></div></div>",
        400.0,
    );
    let t2 = node_of(&doc2, "t");
    let b2 = r2.boxes.iter().find(|b| b.node == t2).unwrap().border_box();
    assert!((b2[2] - 200.0).abs() < 0.5 && (b2[3] - 200.0).abs() < 0.5, "scrollable CB size: {b2:?}");

    // 3. Orthogonal writing-mode abspos box is not double-rotated in `transformed_border_box()`.
    let (doc3, r3) = render(
        "<style>body{margin:0} #cb{position:relative;width:600px;height:400px} \
         #a1{anchor-name:--a1;position:absolute;left:100px;top:100px;width:100px;height:100px} \
         #a2{anchor-name:--a2;position:absolute;left:500px;top:300px;width:100px;height:100px} \
         #t{position:absolute;writing-mode:vertical-lr;left:anchor(--a1 right);top:anchor(--a1 bottom);right:anchor(--a2 left);bottom:anchor(--a2 top)}</style>\
         <div id=cb><div id=a1></div><div id=a2></div><div id=t></div></div>",
        800.0,
    );
    let t3 = node_of(&doc3, "t");
    let tb3 = r3.boxes.iter().find(|b| b.node == t3).unwrap().transformed_border_box();
    assert!((tb3[0] - 200.0).abs() < 0.5 && (tb3[1] - 200.0).abs() < 0.5 && (tb3[2] - 300.0).abs() < 0.5 && (tb3[3] - 100.0).abs() < 0.5, "orthogonal abspos: {tb3:?}");

    // 4. `position-try-fallbacks: flip-block` triggers fallback and records AppliedFallback.
    let (doc4, r4) = render(
        "<style>body{margin:0} #a{anchor-name:--a;width:100px;height:100px} \
         #t{position:absolute;position-anchor:--a;position-area:top;position-try-fallbacks:flip-block;width:100px;height:100px}</style>\
         <div id=a></div><div id=t></div>",
        400.0,
    );
    let t4 = node_of(&doc4, "t");
    let b4 = r4.boxes.iter().find(|b| b.node == t4).unwrap().border_box();
    assert!((b4[1] - 100.0).abs() < 0.5, "flipped below anchor: {b4:?}");
    assert_eq!(
        slop_style::anchor::applied_fallback(t4),
        slop_style::anchor::AppliedFallback::Rule {
            name: None,
            tactics: vec![slop_style::anchor::Tactic::Block],
        }
    );
    slop_style::anchor::clear_applied_fallbacks();
}

#[test]
fn writing_modes_orthogonal_percent_and_max_height_sizing() {
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    // 1. Percentage inline-size with content-box border on orthogonal horizontal-tb
    //    block inside auto-sized vertical-rl parent resolves against ICB width + border.
    let (doc1, r1) = render(
        "<style>html{writing-mode:vertical-rl} body{margin:0} #cb{width:auto} \
         #o{writing-mode:horizontal-tb;width:50%;border:20px solid blue;height:30px}</style>\
         <div id=cb><div id=o></div></div>",
        800.0,
    );
    let o1 = node_of(&doc1, "o");
    let b1 = r1.boxes.iter().find(|b| b.node == o1).unwrap().border_box();
    // 50% of 800px ICB = 400px content + 40px border = 440px border-box width.
    assert!((b1[2] - 440.0).abs() < 1.0, "ortho pct width: {b1:?}");

    // 2. Direct parent max-height clamped by min-height constrains orthogonal child.
    let (doc2, r2) = render(
        "<style>body{margin:0} #p{max-height:40px;min-height:80px} \
         #o{writing-mode:vertical-rl} #o span{display:inline-block;height:60px;width:20px}</style>\
         <div id=p><div id=o><span></span><span></span></div></div>",
        400.0,
    );
    let o2 = node_of(&doc2, "o");
    let b2 = r2.boxes.iter().find(|b| b.node == o2).unwrap().border_box();
    // Each 60px-tall inline-block wraps into 2 lines (20px + 20px = 40px wide)
    // and orthogonal shrink-to-fit inline-size = min(max-content=120, max(min-content=60, avail=80)) = 80px.
    assert!((b2[2] - 40.0).abs() < 1.0 && (b2[3] - 80.0).abs() < 1.0, "ortho max/min-height: {b2:?}");
}

#[test]
fn writing_modes_vertical_table_border_spacing_and_conflict() {
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    // 1. First value of border-spacing is inline (vertical in vertical-rl), second is block (horizontal).
    let (doc1, r1) = render(
        "<style>body{margin:0} table{writing-mode:vertical-rl;border-spacing:10px 0px} \
         td{padding:0;width:20px;height:30px}</style>\
         <table><tr><td id=c1></td><td id=c2></td></tr></table>",
        400.0,
    );
    let c1 = r1.boxes.iter().find(|b| b.node == node_of(&doc1, "c1")).unwrap().border_box();
    let c2 = r1.boxes.iter().find(|b| b.node == node_of(&doc1, "c2")).unwrap().border_box();
    assert!((c2[1] - (c1[1] + c1[3]) - 10.0).abs() < 0.5, "vertical-rl inline border-spacing: c1={c1:?} c2={c2:?}");

    // 2. Orthogonal table cell (vertical-rl inside horizontal table) sizes orthogonally.
    let (doc2, r2) = render(
        "<style>body{margin:0} table{border-spacing:0} td{padding:0} \
         #t2{writing-mode:vertical-rl} #t2 div{width:20px;height:80px}</style>\
         <table><tr><td id=t2><div></div></td></tr></table>",
        400.0,
    );
    let t2 = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "t2")).unwrap().border_box();
    assert!((t2[2] - 20.0).abs() < 1.0 && (t2[3] - 80.0).abs() < 1.0, "ortho td: {t2:?}");
}

#[test]
fn writing_modes_abspos_orthogonal_static_position() {
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    // Abspos with auto insets inside a vertical-rl parent inside a horizontal-tb
    // relative CB must align its right edge (not left edge) with the right edge of .parent.
    let (doc, r) = render(
        "<style>body{margin:0} #cb{position:relative;width:100px;height:100px;border:4px solid gray} \
         #p{writing-mode:vertical-rl;width:60px;height:50px} \
         #a{position:absolute;width:20px;height:15px}</style>\
         <div id=cb><div id=p><div id=a></div></div></div>",
        400.0,
    );
    let p = r.boxes.iter().find(|b| b.node == node_of(&doc, "p")).unwrap().border_box();
    let a = r.boxes.iter().find(|b| b.node == node_of(&doc, "a")).unwrap().border_box();
    assert!(((a[0] + a[2]) - (p[0] + p[2])).abs() < 1.0, "abspos right edge matches vertical-rl parent right edge: p={p:?} a={a:?}");
    assert!((a[1] - p[1]).abs() < 1.0, "abspos top edge matches parent top edge: p={p:?} a={a:?}");
}

#[test]
fn writing_modes_vertical_ch_and_central_baseline() {
    let node_of = |d: &Document, id: &str| d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    // 1. Vertical upright `ch` unit resolves to 1em (font-size).
    let (doc1, r1) = render(
        "<style>body{margin:0} #u{writing-mode:vertical-rl;text-orientation:upright;font-size:20px;width:5ch;height:40px}</style>\
         <div id=u></div>",
        400.0,
    );
    let u = r1.boxes.iter().find(|b| b.node == node_of(&doc1, "u")).unwrap().border_box();
    assert!((u[2] - 100.0).abs() < 1.0, "upright 5ch == 100px: {u:?}");

    // 2. Empty inline-block in vertical-rl aligns to central baseline without inflating line thickness.
    let (doc2, r2) = render(
        "<style>body{margin:0} #d{writing-mode:vertical-rl;font-size:50px;line-height:50px;height:100px} \
         #s{display:inline-block;border-right:50px solid green;height:100px}</style>\
         <div id=d><span id=s></span></div>",
        400.0,
    );
    let d = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "d")).unwrap().border_box();
    assert!((d[2] - 50.0).abs() < 1.0, "central-aligned inline-block keeps 50px line thickness: {d:?}");
}

#[test]
fn shape_outside_image_rgba_threshold_and_margin() {
    // 4x4 RGBA image: left 2 columns have alpha=128 (~0.502), right 2 columns have alpha=0.
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..2 {
            let idx = (y * 4 + x) * 4;
            rgba[idx + 3] = 128;
        }
    }
    // threshold 0.4: alpha 128/255 > 0.4 -> left half [0, 20) excluded.
    let s1 = crate::float_shape_from_rgba(&rgba, 4, 4, 0.0, 0.0, 40.0, 40.0, 0.4, 0.0);
    let (x0, x1) = s1.x_range(5.0, 15.0).expect("band should exist");
    assert!((x0 - 0.0).abs() < 0.01 && (x1 - 20.0).abs() < 0.01, "got ({x0}, {x1})");

    // Strict inequality: threshold 0.502 >= 128/255 (~0.50196) -> empty shape.
    let s2 = crate::float_shape_from_rgba(&rgba, 4, 4, 0.0, 0.0, 40.0, 40.0, 0.502, 0.0);
    assert!(s2.x_range(0.0, 40.0).is_none(), "alpha <= threshold must exclude nothing");

    // With shape-margin: 10px, [0, 20) expands horizontally to [-10, 30).
    let s3 = crate::float_shape_from_rgba(&rgba, 4, 4, 0.0, 0.0, 40.0, 40.0, 0.4, 10.0);
    let (mx0, mx1) = s3.x_range(15.0, 25.0).expect("dilated band should exist");
    assert!((mx0 - (-10.0)).abs() < 0.5 && (mx1 - 30.0).abs() < 0.5, "got ({mx0}, {mx1})");
}

#[test]
fn shape_outside_linear_gradient_threshold() {
    // Left-to-right gradient: opaque black at 0% -> transparent at 100%.
    let grad = slop_style::Gradient::Linear {
        angle: slop_style::GradientAngle::Deg(90.0),
        stops: vec![
            slop_style::ColorStop { color: slop_style::Color { r: 0, g: 0, b: 0, a: 255 }, rich: None, position: Some(slop_style::Length::percent(0.0)), hint: None },
            slop_style::ColorStop { color: slop_style::Color { r: 0, g: 0, b: 0, a: 0 }, rich: None, position: Some(slop_style::Length::percent(100.0)), hint: None },
        ],
        repeating: false,
        interp: None,
    };
    let s = crate::float_shape_from_gradient(&grad, 0.0, 0.0, 100.0, 40.0, 0.5, 0.0);
    let (x0, x1) = s.x_range(10.0, 20.0).expect("linear gradient band should exist");
    assert!(x0 <= 1.0 && (x1 - 50.0).abs() <= 1.5, "alpha > 0.5 should cover left half: ({x0}, {x1})");
}

#[test]
fn clip_path_hit_testing_shapes() {
    let (doc, r) = render(
        "<style>body{margin:0}\
         #poly{width:100px;height:100px;clip-path:polygon(50% 0, 100% 50%, 50% 100%, 0 50%)}\
         #circ{width:100px;height:100px;clip-path:circle(50% at 50% 50%)}\
         #ell{width:100px;height:100px;clip-path:ellipse(50% 25% at 50% 50%)}\
         #ins{width:100px;height:100px;clip-path:inset(10px round 30px)}</style>\
         <div id=poly></div><div id=circ></div><div id=ell></div><div id=ins></div>",
        400.0,
    );
    let find_id = |id: &str| doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
    let poly = find_id("poly");
    let circ = find_id("circ");
    let ell = find_id("ell");
    let ins = find_id("ins");

    // Diamond polygon [0..100, 0..100]: center (50,50) hits, corner (15,15) misses.
    assert_eq!(r.element_at(50.0, 50.0), Some(poly));
    assert_ne!(r.element_at(15.0, 15.0), Some(poly));

    // Circle [0..100, 100..200]: center (50,150) hits, corner (5,105) misses.
    assert_eq!(r.element_at(50.0, 150.0), Some(circ));
    assert_ne!(r.element_at(5.0, 105.0), Some(circ));

    // Ellipse rx=50 ry=25 [0..100, 200..300]: center (50,250) hits, (50,210) misses.
    assert_eq!(r.element_at(50.0, 250.0), Some(ell));
    assert_ne!(r.element_at(50.0, 210.0), Some(ell));

    // Rounded inset [10..90, 310..390] round 30px: center (50,350) hits, rounded corner (12,312) misses.
    assert_eq!(r.element_at(50.0, 350.0), Some(ins));
    assert_ne!(r.element_at(12.0, 312.0), Some(ins));
}

fn node_of(d: &Document, id: &str) -> slop_html::NodeId {
    d.descendants(Document::ROOT).find(|&n| d.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap()
}

#[test]
fn table_col_track_merging_and_definite_min_max_sizes() {
    // Empty columns from colspan=10 merge out in auto layout so border-spacing
    // is only counted for the 2 originating columns: 2*10 (border) + 3*20 (spacing) + 2*50 = 180.
    let (doc, r) = render(
        "<style>body{margin:0} table{border:10px solid gray;border-spacing:20px} td{width:50px;height:20px;padding:0}</style>\
         <table id=t1><tr><td id=c1 colspan=10></td><td></td></tr></table>",
        600.0,
    );
    let t1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "t1")).unwrap().border_box();
    let c1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c1")).unwrap().border_box();
    assert!((t1[2] - 180.0).abs() < 0.5, "merged auto table width: {t1:?}");
    assert!((c1[2] - 50.0).abs() < 0.5, "merged colspan cell width: {c1:?}");

    // `<col>` with max-width:40px clamps width:100px to 40px, and min-width:100px keeps empty cols.
    let (doc2, r2) = render(
        "<style>body{margin:0} table{border-spacing:10px} td{padding:0;height:10px}</style>\
         <table id=t2><colgroup><col style='max-width:40px;width:100px'><col style='max-width:40px;width:100px'><col style='max-width:40px;width:100px'></colgroup><tr><td></td><td></td></tr></table>\
         <table id=t3><colgroup><col style='max-width:0;width:100px'><col style='max-width:0;width:100px'><col style='max-width:0;width:100px'></colgroup><tr><td><div style='width:20px'></div></td><td><div style='width:20px'></div></td></tr></table>",
        600.0,
    );
    let t2 = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "t2")).unwrap().border_box();
    let t3 = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "t3")).unwrap().border_box();
    // t2: 3 active cols * 40 + 4 * 10 = 160
    assert!((t2[2] - 160.0).abs() < 0.5, "clamped col width table: {t2:?}");
    // t3: col 2 clamped to 0 -> merged; 2 active cols * 20 + 3 * 10 = 70
    assert!((t3[2] - 70.0).abs() < 0.5, "zero-max-width empty col dropped: {t3:?}");
}

#[test]
fn table_col_colgroup_and_empty_tbody_geometry_boxes() {
    let (doc, r) = render(
        "<style>body{margin:0} table{width:120px;height:120px;border-spacing:10px} td{padding:0}</style>\
         <table id=t><colgroup id=cg><col id=c></colgroup><tbody id=eb></tbody><tbody id=b><tr><td id=d></td></tr></tbody></table>",
        400.0,
    );
    let cg = r.boxes.iter().find(|b| b.node == node_of(&doc, "cg")).unwrap().border_box();
    let c = r.boxes.iter().find(|b| b.node == node_of(&doc, "c")).unwrap().border_box();
    let eb = r.boxes.iter().find(|b| b.node == node_of(&doc, "eb")).unwrap().border_box();
    let b = r.boxes.iter().find(|b| b.node == node_of(&doc, "b")).unwrap().border_box();
    assert!((cg[2] - 100.0).abs() < 0.5 && (cg[3] - 100.0).abs() < 0.5, "colgroup box: {cg:?}");
    assert!((c[2] - 100.0).abs() < 0.5 && (c[3] - 100.0).abs() < 0.5, "col box: {c:?}");
    assert!((eb[0] - 10.0).abs() < 0.5 && (eb[1] - 10.0).abs() < 0.5 && eb[2] == 0.0 && eb[3] == 0.0, "empty tbody box: {eb:?}");
    assert!((b[2] - 100.0).abs() < 0.5 && (b[3] - 100.0).abs() < 0.5, "non-empty tbody box: {b:?}");
}

#[test]
fn table_collapsed_border_background_inset_and_rtl() {
    // Collapsed cell background-color with default border-box clip is inset by
    // half the collapsed border so it does not bleed into neighboring cells.
    let (_doc, r) = render(
        "<style>body{margin:0} table{border-collapse:collapse} td{padding:0;width:40px;height:20px}\
         .a{border:0 solid transparent;background:#00ff00} .b{border:20px solid transparent}</style>\
         <table><tr><td class=a></td></tr><tr><td class=b></td></tr></table>",
        400.0,
    );
    let green = r.items.iter().find_map(|i| match i {
        DisplayItem::Rect { x, y, w, h, color: 0x00ff00, .. } => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("green cell background");
    // Row 0 height is 20px + 10px (half of 20px shared bottom border) = 30px;
    // the background must stay within the 30px grid height, NOT 40px (30 + 10).
    assert!((green.3 - 30.0).abs() < 0.5, "collapsed cell bg height inset to grid area: {green:?}");

    // RTL fixed-layout collapsed borders: shared borders sit on the correct physical edges.
    let (doc_rtl, r_rtl) = render(
        "<style>body{margin:0} table{border-collapse:collapse;table-layout:fixed;width:100px;direction:rtl}\
         td{padding:50px 0} #s{border-left:24px solid red} #m{width:50%;border-left:25px solid green;border-right:25px solid green}\
         #e{border-right:25px solid red}</style>\
         <table><tr><td id=s></td><td id=m></td><td id=e></td></tr></table>",
        400.0,
    );
    let m_box = r_rtl.boxes.iter().find(|b| b.node == node_of(&doc_rtl, "m")).unwrap().border_box();
    // Middle cell is 50px wide between grid lines 25..75, plus 12.5px left & 12.5px right half-borders = 75px at x=12.5.
    assert!((m_box[0] - 12.5).abs() < 0.5 && (m_box[2] - 75.0).abs() < 0.5, "RTL middle cell border box: {m_box:?}");
}

#[test]
fn table_abspos_available_width_cap_and_display_contents() {
    // Abspos table shrink-to-fit available width cannot exceed containing block width.
    let (doc, r) = render(
        "<style>body{margin:0} .cb{position:relative;width:100px;height:100px;margin-left:100px}\
         table{position:absolute;left:-100px;border-spacing:0} td{padding:0} .box{display:inline-block;width:40px;height:10px}</style>\
         <div class=cb><table id=t><tr><td><span class=box></span> <span class=box></span> <span class=box></span></td></tr></table></div>",
        400.0,
    );
    let t = r.boxes.iter().find(|b| b.node == node_of(&doc, "t")).unwrap().border_box();
    assert!(t[2] <= 100.5, "abspos table width capped at CB width 100px: {t:?}");

    // `display: contents` inside a table flattens its children into the table fixup.
    let (doc2, r2) = render(
        "<style>body{margin:0} .t{display:table;border-spacing:0} .c{display:contents} .cell{display:table-cell;width:40px;height:20px}</style>\
         <div id=t2 class=t><div class=c><div id=c1 class=cell></div><div id=c2 class=cell></div></div></div>",
        400.0,
    );
    let c1 = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "c1")).unwrap().border_box();
    let c2 = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "c2")).unwrap().border_box();
    assert!((c1[0] - 0.0).abs() < 0.5 && (c2[0] - 40.0).abs() < 0.5 && (c1[1] - c2[1]).abs() < 0.5, "display:contents cells in same row: c1={c1:?} c2={c2:?}");
}

#[test]
fn table_min_max_height_and_empty_cell_baseline() {
    // `max-height: 0` cannot shrink a table below its intrinsic height, and `min-height` stretches rows.
    let (doc, r) = render(
        "<style>body{margin:0} table{border-spacing:0;box-sizing:content-box;padding:5px;border:3px solid black} td{padding:0}</style>\
         <table id=t_max style='max-height:0'><tr><td><div style='width:20px;height:30px'></div></td></tr></table>\
         <table id=t_min style='min-height:50px'><tr><td id=td_min></td></tr></table>\
         <table id=t_maxw style='max-width:10px'><tr><td><div style='width:60px;height:10px'></div></td></tr></table>",
        400.0,
    );
    let t_max = r.boxes.iter().find(|b| b.node == node_of(&doc, "t_max")).unwrap().border_box();
    let t_min = r.boxes.iter().find(|b| b.node == node_of(&doc, "t_min")).unwrap().border_box();
    let td_min = r.boxes.iter().find(|b| b.node == node_of(&doc, "td_min")).unwrap().border_box();
    let t_maxw = r.boxes.iter().find(|b| b.node == node_of(&doc, "t_maxw")).unwrap().border_box();
    // 30 content + 10 padding + 6 border = 46
    assert!((t_max[3] - 46.0).abs() < 0.5, "max-height:0 does not shrink table: {t_max:?}");
    // 50 min-height + 10 padding + 6 border = 66, td stretched to 50
    assert!((t_min[3] - 66.0).abs() < 0.5 && (td_min[3] - 50.0).abs() < 0.5, "min-height stretches table/row: {t_min:?}, td={td_min:?}");
    // 60 content + 10 padding + 6 border = 76
    assert!((t_maxw[2] - 76.0).abs() < 0.5, "max-width does not shrink table below min-content: {t_maxw:?}");
}

#[test]
fn background_attachment_local_clips_to_padding_box_and_uses_scroll_area() {
    // CSS Backgrounds 3 §3.5: background-attachment: local on a scroll container
    // paints inside the scroll clip (padding box) and sizes to the scrollable area.
    let (_doc, r) = render(
        "<style>body{margin:0}\
         #outer{width:200px;height:200px;padding:40px;border:10px dashed black;overflow:hidden;background:green local border-box}\
         #outer div{height:500px}</style>\
         <div id=outer><div></div></div>",
        400.0,
    );
    let clip_idx = r.items.iter().position(|it| matches!(it, DisplayItem::PushClip { .. })).expect("scroll container PushClip");
    let green_idx = r
        .items
        .iter()
        .position(|it| matches!(it, DisplayItem::Rect { color: 0x008000, .. }))
        .expect("local green background rect");
    assert!(green_idx > clip_idx, "local background-color must be emitted inside scroll PushClip");
    if let DisplayItem::Rect { x, y, w, h, .. } = r.items[green_idx] {
        // Padding box starts at (10, 10) inside 10px border; scrollable height >= 500 + 80 = 580.
        assert!((x - 10.0).abs() < 0.5 && (y - 10.0).abs() < 0.5, "local bg origin: ({x}, {y})");
        assert!((w - 280.0).abs() < 0.5 && h >= 500.0, "local bg size: ({w}, {h})");
    }
}

#[test]
fn grid_indefinite_height_percentage_and_fractional_flex_rows() {
    let (doc, r) = render(
        "<style>body{margin:0}\
         #g_pct{display:grid;grid-template-rows:60%;width:100px}\
         #p_item{height:auto}\
         #g_fr{display:grid;grid-template-rows:repeat(2, minmax(0, 0.4fr));width:100px}\
         #fr_item{grid-row:2;height:100px}\
         #g_mm{display:grid;grid-template-rows:minmax(10px,1fr) minmax(10px,4fr);row-gap:20px;min-height:70px;max-height:60px;width:50px}</style>\
         <div id=g_pct><div id=p_item><div style='height:40px'></div></div></div>\
         <div id=g_fr><div id=fr_item></div></div>\
         <div id=g_mm><div id=mm1></div><div id=mm2></div></div>",
        400.0,
    );
    let g_pct = r.boxes.iter().find(|b| b.node == node_of(&doc, "g_pct")).unwrap().border_box();
    let p_item = r.boxes.iter().find(|b| b.node == node_of(&doc, "p_item")).unwrap().border_box();
    assert!((g_pct[3] - 40.0).abs() < 0.5, "indefinite pct row container height: {g_pct:?}");
    assert!((p_item[3] - 24.0).abs() < 0.5, "60% of 40px row height: {p_item:?}");

    let g_fr = r.boxes.iter().find(|b| b.node == node_of(&doc, "g_fr")).unwrap().border_box();
    let fr_item = r.boxes.iter().find(|b| b.node == node_of(&doc, "fr_item")).unwrap().border_box();
    assert!((g_fr[3] - 80.0).abs() < 0.5, "indefinite 0.4fr*2 container height: {g_fr:?}");
    assert!((fr_item[1] - g_fr[1] - 32.0).abs() < 0.5, "row 2 offset after pass-2 0.4fr sizing: g_fr={g_fr:?} item={fr_item:?}");

    let g_mm = r.boxes.iter().find(|b| b.node == node_of(&doc, "g_mm")).unwrap().border_box();
    let mm1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "mm1")).unwrap().border_box();
    let mm2 = r.boxes.iter().find(|b| b.node == node_of(&doc, "mm2")).unwrap().border_box();
    assert!((g_mm[3] - 70.0).abs() < 0.5, "min-height beats max-height: {g_mm:?}");
    assert!((mm1[3] - 10.0).abs() < 0.5 && (mm2[3] - 40.0).abs() < 0.5, "1fr/4fr rows in 50px: mm1={mm1:?} mm2={mm2:?}");
}

#[test]
fn grid_abspos_gaps_content_alignment_and_unknown_named_lines() {
    let (doc, r) = render(
        "<style>body{margin:0}\
         .g{display:grid;position:relative}\
         #g_gap{grid-template-columns:100px 100px;grid-template-rows:50px 50px;gap:25px 50px;width:400px;height:200px;padding:15px}\
         #a_gap{position:absolute;grid-column:1/3;grid-row:1/3;width:100%;height:100%}\
         #g_sb{grid-template-columns:100px 100px;grid-template-rows:50px;justify-content:space-between;width:400px;height:100px}\
         #a_sb{position:absolute;grid-column:1/2;grid-row:1/2;width:100%;height:100%}\
         #g_unk{grid-template-columns:100px 200px;grid-template-rows:50px 150px;width:500px;height:300px;padding:15px}\
         #a_unk{position:absolute;grid-column:foo/3;grid-row:bar/3;left:0;right:0;top:0;bottom:0}</style>\
         <div id=g_gap class=g><div id=a_gap></div></div>\
         <div id=g_sb class=g><div id=a_sb></div></div>\
         <div id=g_unk class=g><div id=a_unk></div></div>",
        600.0,
    );
    let a_gap = r.boxes.iter().find(|b| b.node == node_of(&doc, "a_gap")).unwrap().border_box();
    assert!((a_gap[2] - 250.0).abs() < 0.5 && (a_gap[3] - 125.0).abs() < 0.5, "abspos across gap excludes trailing gap: {a_gap:?}");

    let a_sb = r.boxes.iter().find(|b| b.node == node_of(&doc, "a_sb")).unwrap().border_box();
    assert!((a_sb[2] - 100.0).abs() < 0.5, "abspos in space-between track excludes spacing: {a_sb:?}");

    let g_unk = r.boxes.iter().find(|b| b.node == node_of(&doc, "g_unk")).unwrap().border_box();
    let a_unk = r.boxes.iter().find(|b| b.node == node_of(&doc, "a_unk")).unwrap().border_box();
    assert!((a_unk[0] - g_unk[0] - 315.0).abs() < 0.5 && (a_unk[2] - 215.0).abs() < 0.5, "unknown named start swaps past end to padding edge: g={g_unk:?} a={a_unk:?}");
}

#[test]
fn grid_subgrid_baseline_alignment_with_mbp() {
    let (doc, r) = render(
        "<style>body{margin:0;font:16px/1 monospace}\
         #g{display:inline-grid;grid-template-columns:auto auto;border:1px solid black}\
         #sub{display:grid;grid-template-rows:subgrid;margin-top:15px;border-top:9px solid blue;padding-top:6px}\
         .fb{align-self:baseline}</style>\
         <div id=g><div id=s1 class=fb>X</div><div id=sub><div id=s2 class=fb>X</div></div></div>",
        400.0,
    );
    let s1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "s1")).unwrap().border_box();
    let s2 = r.boxes.iter().find(|b| b.node == node_of(&doc, "s2")).unwrap().border_box();
    assert!((s1[1] - s2[1]).abs() < 0.5 && s1[1] >= 30.0, "sibling aligns baseline with subgrid item including MBP: s1={s1:?} s2={s2:?}");
}

#[test]
fn grid_lanes_auto_fit_intrinsic_repeat_and_stretch() {
    let (doc, r) = render(
        "<style>body{margin:0}\
         #gl_fit{display:grid-lanes;grid-template-columns:repeat(auto-fit, auto);width:600px;fit-tolerance:0}\
         #gl_fit>div{width:100px;height:40px}\
         #gl_intr{display:grid-lanes;grid-template-columns:repeat(auto-fill, auto);width:300px;fit-tolerance:0}\
         #gl_intr>div{width:100px;height:40px}\
         #gl_str{display:grid-lanes;grid-template-columns:repeat(2, 80px);height:300px;gap:10px;align-items:stretch}\
         #gl_str>div{display:block}</style>\
         <div id=gl_fit><div id=f1></div><div id=f2></div><div id=f3></div></div>\
         <div id=gl_intr><div id=i1></div><div id=i2></div><div id=i3></div><div id=i4 style='grid-column:span 2;width:200px'></div></div>\
         <div id=gl_str><div style='height:80px'></div><div style='height:80px'></div><div id=last style='grid-column:span 2'></div></div>",
        700.0,
    );
    // 3 items in 600px auto-fit: 3 open tracks stretch to 200px each (f2 starts at x=200, f3 at x=400).
    let f2 = r.boxes.iter().find(|b| b.node == node_of(&doc, "f2")).unwrap().border_box();
    let f3 = r.boxes.iter().find(|b| b.node == node_of(&doc, "f3")).unwrap().border_box();
    assert!((f2[0] - 200.0).abs() < 0.5 && (f3[0] - 400.0).abs() < 0.5, "auto-fit collapses unused lanes: f2={f2:?} f3={f3:?}");

    // Span-2 200px item contributes 100px/track so 300px fits 3 columns (i3 starts at x=200).
    let i3 = r.boxes.iter().find(|b| b.node == node_of(&doc, "i3")).unwrap().border_box();
    assert!((i3[0] - 200.0).abs() < 0.5, "intrinsic auto-repeat divides spanning item: i3={i3:?}");

    // Last item in 300px grid-lanes stretches from y=90 to y=300 (height=210).
    let last = r.boxes.iter().find(|b| b.node == node_of(&doc, "last")).unwrap().border_box();
    assert!((last[3] - 210.0).abs() < 0.5, "align-items:stretch fills definite grid-lanes height: {last:?}");
}

#[test]
fn sticky_single_axis_clip_and_scrollable_overflow() {
    // 1. Single-axis scrollers: outer handles Y (overflow-x: clip), inner handles X (overflow-y: clip).
    let html_sa = "<style>body{margin:0}\
        #outer{overflow-y:scroll;overflow-x:clip;width:100px;height:100px}\
        #inner{overflow-x:scroll;overflow-y:clip;width:100px;height:200px}\
        #st{position:sticky;top:10px;left:20px;width:10px;height:10px;background:green}\
        .sp{width:400px;height:400px}</style>\
        <div id=outer><div id=inner><div id=st></div><div class=sp></div></div></div>";
    let (doc0, _) = render(html_sa, 400.0);
    let outer = node_of(&doc0, "outer");
    let inner = node_of(&doc0, "inner");
    SCROLL.with(|s| {
        s.borrow_mut().insert(outer, ScrollOffset::new(0.0, 60.0));
        s.borrow_mut().insert(inner, ScrollOffset::new(50.0, 0.0));
    });
    let (_, r_sa) = render(html_sa, 400.0);
    SCROLL.with(|s| s.borrow_mut().clear());
    let g = rects(&r_sa, GREEN)[0];
    assert!((g.0 - 20.0).abs() < 0.5 && (g.1 - 10.0).abs() < 0.5, "single-axis sticky resolves X on inner and Y on outer: {g:?}");

    // 2. Direct sticky child of a scroll container whose overflow is extended by an abspos child.
    let html_ov = "<style>body{margin:0}\
        #sc{position:relative;overflow:auto;width:200px;height:100px}\
        #st{position:sticky;top:0;width:50px;height:40px;background:green}\
        #abs{position:absolute;top:400px;width:10px;height:10px}</style>\
        <div id=sc><div id=st></div><div id=abs></div></div>";
    let (doc_ov, _) = render(html_ov, 400.0);
    let sc = node_of(&doc_ov, "sc");
    SCROLL.with(|s| s.borrow_mut().insert(sc, ScrollOffset::new(0.0, 250.0)));
    let (_, r_ov) = render(html_ov, 400.0);
    SCROLL.with(|s| s.borrow_mut().clear());
    let g_ov = rects(&r_ov, GREEN)[0];
    assert!((g_ov.1 - 0.0).abs() < 0.5, "sticky child stays pinned across abspos-extended scroll overflow: {g_ov:?}");
}

#[test]
fn abspos_negative_imcb_ltr_and_rtl() {
    let (doc, r) = render(
        "<style>body{margin:0}\
         .c{position:relative;width:20px;height:20px}\
         .rtl{direction:rtl}\
         .a{position:absolute;inset:18px;margin:auto;width:18px;height:18px}\
         .b{position:absolute;inset:18px;margin:auto;border:6px solid green}</style>\
         <div id=c1 class=c><div id=a1 class=a></div></div>\
         <div id=c2 class='c rtl'><div id=a2 class=a></div></div>\
         <div id=c3 class=c><div id=b1 class=b></div></div>\
         <div id=c4 class='c rtl'><div id=b2 class=b></div></div>",
        200.0,
    );
    let rel = |cid: &str, aid: &str| {
        let c = r.boxes.iter().find(|b| b.node == node_of(&doc, cid)).unwrap().border_box();
        let a = r.boxes.iter().find(|b| b.node == node_of(&doc, aid)).unwrap().border_box();
        (a[0] - c[0], a[1] - c[1], a[2], a[3])
    };
    let r1 = rel("c1", "a1");
    assert!((r1.0 - 18.0).abs() < 0.5 && (r1.1 - 9.0).abs() < 0.5, "LTR negative IMCB auto margins: {r1:?}");
    let r2 = rel("c2", "a2");
    assert!((r2.0 - -16.0).abs() < 0.5 && (r2.1 - 9.0).abs() < 0.5, "RTL negative IMCB auto margins: {r2:?}");
    let r3 = rel("c3", "b1");
    assert!((r3.0 - 18.0).abs() < 0.5 && (r3.1 - 12.0).abs() < 0.5, "LTR negative IMCB stretched border box: {r3:?}");
    let r4 = rel("c4", "b2");
    assert!((r4.0 - -10.0).abs() < 0.5 && (r4.1 - 12.0).abs() < 0.5, "RTL negative IMCB stretched border box: {r4:?}");
}

#[test]
fn abspos_inline_cb_rtl_and_empty_span() {
    // 1. Static position inside bordered inline CB matches non-positioned inline in RTL.
    let (doc, r) = render(
        "<style>body{margin:0;font:20px/1 monospace}\
         .c{position:relative;width:300px;direction:rtl}\
         .abs{position:absolute;width:5px;height:5px}</style>\
         <div id=c1 class=c>XX <span style='border-inline-start:30px solid;padding-inline-start:7px'>XX<i id=a1 class=abs></i>YY</span> ZZ</div>\
         <div id=c2 class=c>XX <span style='position:relative;border-inline-start:30px solid;padding-inline-start:7px'>XX<i id=a2 class=abs></i>YY</span> ZZ</div>",
        400.0,
    );
    let c1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c1")).unwrap().border_box();
    let a1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "a1")).unwrap().border_box();
    let c2 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c2")).unwrap().border_box();
    let a2 = r.boxes.iter().find(|b| b.node == node_of(&doc, "a2")).unwrap().border_box();
    assert!(((a1[0] - c1[0]) - (a2[0] - c2[0])).abs() < 0.5 && ((a1[1] - c1[1]) - (a2[1] - c2[1])).abs() < 0.5, "RTL inline CB static pos matches: a1={a1:?} a2={a2:?}");

    // 2. Empty positioned inline span establishes a 0x0 CB at its own position, not ICB (0, 0).
    let (doc2, r2) = render(
        "<style>body{margin:0} #top{height:40px} .cb{position:relative} #abs{position:absolute;top:0;left:0;width:50px;height:50px;background:green}</style>\
         <div id=top></div><div><span><span class=cb><div id=abs></div></span></span></div>",
        400.0,
    );
    let abs = r2.boxes.iter().find(|b| b.node == node_of(&doc2, "abs")).unwrap().border_box();
    assert!((abs[1] - 40.0).abs() < 0.5, "empty inline CB places top:0 at span y=40, not ICB y=0: {abs:?}");
}

#[test]
fn css_ui_outline_inset_negative_clamp_inline_and_field_sizing() {
    // 1. outline-offset: inset places outline flush inside the border box.
    let (_, r1) = render("<style>body{margin:0} #a{width:80px;height:80px;outline:10px solid green;outline-offset:inset}</style><div id=a></div>", 400.0);
    let inset_border = r1.items.iter().find_map(|i| match i {
        DisplayItem::Border { x, y, w, h, widths, .. } if *widths == [10.0; 4] => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("inset outline border");
    assert_eq!(inset_border, (0.0, 0.0, 80.0, 80.0));

    // 2. Large negative outline-offset clamps outer size to 2 * outline-width centered on the box.
    let (_, r2) = render("<style>body{margin:0} #b{width:100px;height:100px;outline:50px solid green;outline-offset:-150px}</style><div id=b></div>", 400.0);
    let neg_border = r2.items.iter().find_map(|i| match i {
        DisplayItem::Border { x, y, w, h, widths, .. } if *widths == [50.0; 4] => Some((*x, *y, *w, *h)),
        _ => None,
    }).expect("negative-offset outline border");
    assert_eq!(neg_border, (0.0, 0.0, 100.0, 100.0));

    // 3. Inline <span> emits outline DisplayItem::Border.
    let (_, r3) = render("<style>body{margin:0} span{outline:5px solid blue}</style><div><span>hello</span></div>", 400.0);
    assert!(r3.items.iter().any(|i| matches!(i, DisplayItem::Border { widths, .. } if *widths == [5.0; 4])));

    // 4. field-sizing: content shrinks input to its value width.
    let (d4, r4) = render("<style>body{margin:0} input{font:16px sans-serif;border:0;padding:0}</style><input id=i value='hi'>", 400.0);
    let (d5, r5) = render("<style>body{margin:0} input{font:16px sans-serif;border:0;padding:0;field-sizing:content}</style><input id=i value='hi'>", 400.0);
    let w_fixed = r4.boxes.iter().find(|b| b.node == node_of(&d4, "i")).unwrap().border_box()[2];
    let w_content = r5.boxes.iter().find(|b| b.node == node_of(&d5, "i")).unwrap().border_box()[2];
    assert!(w_content < w_fixed, "field-sizing:content ({w_content}) < fixed ({w_fixed})");
}

#[test]
fn sprint59_logical_display_contents_layout() {
    // 1. float: inline-start resolves against containing block direction, not element's own direction.
    let (d1, r1) = render(
        "<style>body{margin:0} #cb{width:300px;direction:rtl} #fl{width:100px;height:20px;direction:ltr;float:inline-start}</style><div id=cb><div id=fl></div></div>",
        400.0,
    );
    let fl_box = r1.boxes.iter().find(|b| b.node == node_of(&d1, "fl")).unwrap().border_box();
    assert!((fl_box[0] - 200.0).abs() < 1.0, "inline-start float in rtl CB should sit on right (x=200), got {fl_box:?}");

    // 2. table-cell ignores min-block-size / max-block-size.
    let (d2, r2) = render(
        "<style>body{margin:0} .t{display:table} .c{display:table-cell;inline-size:100px;min-block-size:50px;max-block-size:100px} #c1{block-size:40px} #c3{block-size:120px}</style><div class=t><div id=c1 class=c></div></div><div class=t><div id=c3 class=c></div></div>",
        400.0,
    );
    let h1 = r2.boxes.iter().find(|b| b.node == node_of(&d2, "c1")).unwrap().border_box()[3];
    let h3 = r2.boxes.iter().find(|b| b.node == node_of(&d2, "c3")).unwrap().border_box()[3];
    assert!((h1 - 40.0).abs() < 1.0, "table-cell block-size:40px should ignore min-block-size:50px, got {h1}");
    assert!((h3 - 120.0).abs() < 1.0, "table-cell block-size:120px should ignore max-block-size:100px, got {h3}");

    // 3. display: contents emits ::before and ::after generated content.
    let (_, r3) = render(
        "<style>body{margin:0} .c{display:contents} .p::before{content:'P'} .s::after{content:'S'}</style><div class='c p'>A</div><div class='c s'>S</div>",
        400.0,
    );
    let text: String = r3.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert!(text.contains("PASS") || (text.contains('P') && text.contains('A') && text.contains('S')), "display:contents ::before/::after missing: {text:?}");

    // 4. display: contents inside flex merges contiguous text into a single anonymous flex item.
    let (_, r4) = render(
        "<style>body{margin:0} .f{display:flex;gap:50px} .c{display:contents}</style><div class=f>A<div class=c>B</div><div class=c>C</div></div>",
        400.0,
    );
    let xs: Vec<f32> = r4.items.iter().filter_map(|i| match i {
        DisplayItem::Text { x, .. } => Some(*x),
        _ => None,
    }).collect();
    assert!(!xs.is_empty() && *xs.last().unwrap() < 45.0, "contiguous text across display:contents in flex should not get 50px gap: {xs:?}");
}

#[test]
fn stretched_flex_overflow_auto_registers_scroller() {
    let (doc, r) = render(
        "<style>body{margin:0}#sp{display:flex;height:200px}#l{width:150px;overflow-y:auto}#r{flex:1;overflow-y:auto}.row{height:50px}</style>\
         <div id=sp><div id=l><div class=row></div><div class=row></div><div class=row></div><div class=row></div><div class=row></div><div class=row></div></div>\
         <div id=r><div class=row></div><div class=row></div><div class=row></div><div class=row></div><div class=row></div><div class=row></div></div></div>",
        400.0,
    );
    let l = node_of(&doc, "l");
    let right = node_of(&doc, "r");
    let l_box = r.boxes.iter().find(|b| b.node == l).unwrap().border_box();
    let r_box = r.boxes.iter().find(|b| b.node == right).unwrap().border_box();
    assert!((l_box[3] - 200.0).abs() < 0.5, "stretched #l height should be 200, got {l_box:?}");
    assert!((r_box[3] - 200.0).abs() < 0.5, "stretched #r height should be 200, got {r_box:?}");
    assert_eq!(r.scrollers.get(&l), Some(&ScrollOffset::new(0.0, 100.0)), "stretched #l must register vertical scroller (300 - 200 = 100)");
    assert_eq!(r.scrollers.get(&right), Some(&ScrollOffset::new(0.0, 100.0)), "stretched #r must register vertical scroller (300 - 200 = 100)");
}

#[test]
fn multiline_ascii_fast_path_and_flex_column_skip_pass1() {
    // Multi-line ASCII paragraph with hyphens breaks identically via the fast path
    // and the general path (forced by an empty sibling span).
    let text = "Post #42: Testing smooth 60fps scrolling performance on large DOM feeds with multi-line text content and overflow-y:auto.";
    let (_, fast) = render(&format!("<style>body{{margin:0}}p{{width:210px;font-size:13px;line-height:1.45}}</style><p>{text}</p>"), 400.0);
    let (_, general) = render(&format!("<style>body{{margin:0}}p{{width:210px;font-size:13px;line-height:1.45}}</style><p>{text}<span></span></p>"), 400.0);
    let fast_lines: Vec<(&str, i32, i32)> = fast.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, x, baseline, .. } => Some((text.as_str(), x.round() as i32, baseline.round() as i32)),
        _ => None,
    }).collect();
    let gen_lines: Vec<(&str, i32, i32)> = general.items.iter().filter_map(|i| match i {
        DisplayItem::Text { text, x, baseline, .. } => Some((text.as_str(), x.round() as i32, baseline.round() as i32)),
        _ => None,
    }).collect();
    assert!(fast_lines.len() >= 3, "expected wrapped multi-line paragraph, got {fast_lines:?}");
    assert_eq!(fast_lines, gen_lines, "multi-line ASCII fast path must match general path");

    // Definite-height column flex with flex:1; min-height:0 skips pass-1 layout
    // of the big child while preserving exact final geometry and scroller extents.
    let (doc, r) = render(
        "<style>html,body{height:400px;margin:0;display:flex;flex-direction:column}header{height:50px}\
         #shell{flex:1;min-height:0;display:flex}#side{width:100px}#main{flex:1;overflow-y:auto}\
         .row{height:80px}</style>\
         <header>H</header><div id=shell><aside id=side>S</aside><main id=main>\
         <div class=row>1</div><div class=row>2</div><div class=row>3</div><div class=row>4</div><div class=row>5</div><div class=row>6</div>\
         </main></div>",
        600.0,
    );
    let shell_b = r.boxes.iter().find(|b| b.node == node_of(&doc, "shell")).unwrap().border_box();
    let main_n = node_of(&doc, "main");
    let main_b = r.boxes.iter().find(|b| b.node == main_n).unwrap().border_box();
    assert!((shell_b[3] - 350.0).abs() < 0.5, "shell height should be 350, got {shell_b:?}");
    assert!((main_b[2] - 500.0).abs() < 0.5 && (main_b[3] - 350.0).abs() < 0.5, "main box should be 500x350, got {main_b:?}");
    assert_eq!(r.scrollers.get(&main_n), Some(&ScrollOffset::new(0.0, 130.0)), "main scroller max_y should be 480-350=130");
}

#[test]
fn display_item_stays_compact_and_post_phase_fast_paths_preserve_geometry() {
    assert!(
        std::mem::size_of::<DisplayItem>() <= 144,
        "DisplayItem grew to {} bytes (keep rare large variants like Transform boxed)",
        std::mem::size_of::<DisplayItem>()
    );
    // Tail fixed overlay + sticky header + clipped overflow + border-collapse table:
    // exercises place_fixed tail splice, sparse right_extent, clip_areas, resolve_layers,
    // and flat collapse_borders / build_cells fast paths.
    let (doc, r) = render(
        "<style>\
         body{margin:0}\
         table{width:300px;border-collapse:collapse}\
         th{position:sticky;top:0;z-index:5;background:#222;border:1px solid #444}\
         td{border:1px solid #333;padding:4px}\
         .clip{width:120px;overflow:hidden}\
         .wide{width:500px;height:20px}\
         .toast{position:fixed;bottom:4px;right:4px;width:80px;height:20px;z-index:20}\
         </style>\
         <table><thead><tr><th>A</th><th>B</th></tr></thead>\
         <tbody><tr><td id=c0>x</td><td id=c1>y</td></tr>\
         <tr><td id=c2>z</td><td id=c3>w</td></tr></tbody></table>\
         <div class=clip><div class=wide></div></div>\
         <div id=toast class=toast>ok</div>",
        400.0,
    );
    assert!(r.width <= 400.5, "clipped .wide must not inflate right_extent: width={}", r.width);
    assert!(r.items.iter().any(|i| matches!(i, DisplayItem::PushFixed)), "fixed toast must be placed");
    assert!(!r.items.iter().any(|i| matches!(i, DisplayItem::FixedSlot(_) | DisplayItem::PushLayer { .. } | DisplayItem::PopLayer)));
    let c0 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c0")).unwrap().border_box();
    let c3 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c3")).unwrap().border_box();
    assert!(c3[0] > c0[0] && c3[1] > c0[1], "table grid slots must remain ordered: c0={c0:?} c3={c3:?}");
}

#[test]
fn latin_text_fast_paths_and_grid_fast_paths_preserve_geometry() {
    // 1. Simple LTR Latin text (åäö, smart quotes, middle dot, hyphen before non-ASCII letter)
    //    must wrap identically to the general path and match on multi-line blocks.
    let (doc, r) = render(
        "<style>\
         body{margin:0;font-size:14px}\
         .grid{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:10px;width:410px}\
         .card{display:flex;flex-direction:column;overflow:hidden;border:1px solid #333;border-radius:8px;padding:8px}\
         .split{display:grid;grid-template-columns:1fr 1fr;height:200px;width:400px;gap:10px}\
         .pane{display:flex;flex-direction:column;overflow:hidden}\
         .hdr{height:24px}\
         .scroll{flex:1;overflow:auto}\
         .tall{height:600px}\
         </style>\
         <div class=grid>\
           <div id=c0 class=card><h2>Rubrik: Långt nyhetsflöde med lazy-öar · #1</h2><p>Ingress med textmängd och “citat”.</p><div style='height:40px'>extra</div></div>\
           <div id=c1 class=card><h2>Kort rubrik med åäö</h2><p>Väntar på hydrering.</p></div>\
         </div>\
         <div class=split>\
           <div id=p0 class=pane><div class=hdr>H</div><div id=s0 class=scroll><div class=tall></div></div></div>\
           <div id=p1 class=pane><div class=hdr>H</div><div id=s1 class=scroll><div class=tall></div></div></div>\
         </div>",
        500.0,
    );
    let c0 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c0")).unwrap().border_box();
    let c1 = r.boxes.iter().find(|b| b.node == node_of(&doc, "c1")).unwrap().border_box();
    assert!((c0[2] - 200.0).abs() < 0.5 && (c1[2] - 200.0).abs() < 0.5, "minmax(0,1fr) cols should be 200px: c0={c0:?} c1={c1:?}");
    assert!((c0[3] - c1[3]).abs() < 0.5, "stretched flex-column sibling card must match row height via set_height: c0={c0:?} c1={c1:?}");
    let p0 = r.boxes.iter().find(|b| b.node == node_of(&doc, "p0")).unwrap().border_box();
    let s0_n = node_of(&doc, "s0");
    let s0 = r.boxes.iter().find(|b| b.node == s0_n).unwrap().border_box();
    assert!((p0[2] - 195.0).abs() < 0.5 && (p0[3] - 200.0).abs() < 0.5, "pre-sized 1fr split pane should be 195x200: p0={p0:?}");
    assert!((s0[3] - 176.0).abs() < 0.5, "flex:1 overflow:auto child should fill 200-24=176px: s0={s0:?}");
    assert_eq!(r.scrollers.get(&s0_n), Some(&ScrollOffset::new(0.0, 424.0)), "scroller max_y should be 600-176=424");
}

#[test]
fn common_punctuation_fast_path_matches_general_line_breaking() {
    // Compare fast-path inline layout (`text-transform: none`) against the
    // general UAX #14 path (`text-transform: lowercase` on already-lowercase
    // text) across en/em dashes, ellipses, NBSP, smart quotes, and symbols.
    let samples = [
        "section 1 · item 1 — checking sticky scroll smoothness",
        "alpha—beta gamma–delta epsilon—. zeta–10 wait… €99™ −42",
        "no\u{00a0}break\u{00a0}space and ‘single’ “double” ‹angle› • bullet",
        "\u{00a0}",
    ];
    for (idx, sample) in samples.iter().enumerate() {
        for &w in &[90.0f32, 160.0, 400.0] {
            let html = format!(
                "<style>body{{margin:0;font-size:13px}} #fast,#slow{{width:{w}px}} #slow{{text-transform:lowercase}}</style>\
                 <div id=fast>{sample}</div><div id=slow>{sample}</div>"
            );
            let (doc, r) = render(&html, 500.0);
            let bf = r.boxes.iter().find(|b| b.node == node_of(&doc, "fast")).unwrap().border_box();
            let bs = r.boxes.iter().find(|b| b.node == node_of(&doc, "slow")).unwrap().border_box();
            assert!(
                (bf[3] - bs[3]).abs() < 0.01,
                "sample {idx} w={w}: fast height {} != slow height {} ({sample:?})",
                bf[3],
                bs[3]
            );
        }
    }
}

#[test]
fn leaf_text_patch_matches_full_layout_for_fixed_left_and_right_anchored_flex() {
    let html = r#"<style>
      body { margin: 0; font-size: 13px; }
      nav { display: flex; justify-content: space-between; align-items: center; padding: 8px 12px; width: 760px; }
      .left { display: flex; align-items: center; gap: 10px; }
      .pill { background: #c00; color: #fff; padding: 2px 6px; }
      .chip { background: #123; border: 1px solid #345; border-radius: 4px; padding: 2px 8px; color: #eef; }
      .fixed { width: 140px; text-align: right; color: #222; }
    </style>
    <nav>
      <div class="left"><span class="pill">LIVE</span><strong id="ticker">Step 1/100</strong></div>
      <span class="chip" id="prog">y=0 px</span>
    </nav>
    <div class="fixed" id="fix">10</div>"#;
    let mut doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let mut fonts = slop_gfx::FontLibrary::new();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 });
    let mut patched = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    patched.styles = Some(styles);

    let ticker = node_of(&doc, "ticker");
    let prog = node_of(&doc, "prog");
    let fix = node_of(&doc, "fix");

    doc.set_text_content(ticker, "Step 42/100 · y=14800 px");
    doc.set_text_content(prog, "y=14800 px · islands=12");
    doc.set_text_content(fix, "9999");

    let dmg = patched
        .try_patch_leaf_texts(&doc, &mut fonts, &[ticker, prog, fix])
        .expect("leaf text patch should succeed");
    assert!(dmg.any_item_changed && dmg.geometry_changed && !dmg.regions.is_empty());

    let reference = layout_with(&doc, patched.styles.as_ref().unwrap(), &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    // Text items must match full layout coordinates and strings closely.
    let p_texts = texts(&patched);
    let r_texts = texts(&reference);
    assert_eq!(p_texts.len(), r_texts.len());
    for ((pt, px, py), (rt, rx, ry)) in p_texts.iter().zip(r_texts.iter()) {
        assert_eq!(pt, rt);
        assert!((px - rx).abs() < 0.75, "text {pt:?} x mismatch: patched={px} ref={rx}");
        assert!((py - ry).abs() < 0.01, "text {pt:?} baseline mismatch: patched={py} ref={ry}");
    }
    // Right-anchored chip border box must match full layout.
    let pb = patched.boxes.iter().find(|b| b.node == prog).unwrap().border_box();
    let rb = reference.boxes.iter().find(|b| b.node == prog).unwrap().border_box();
    assert!((pb[0] - rb[0]).abs() < 0.75 && (pb[2] - rb[2]).abs() < 0.75, "prog box mismatch: patched={pb:?} ref={rb:?}");

    // Overflowing text that would collide with sibling must cleanly return Err without mutating.
    let snapshot_texts = texts(&patched);
    doc.set_text_content(prog, &"X".repeat(200));
    assert!(patched.try_patch_leaf_texts(&doc, &mut fonts, &[prog]).is_err());
    assert_eq!(texts(&patched), snapshot_texts);
}

#[test]
fn fixed_img_placeholder_patch_matches_full_layout_object_fit_cover() {
    let html = r#"<style>
      body { margin: 0; }
      .box { width: 320px; height: 180px; }
      .box img { width: 100%; height: 100%; object-fit: cover; display: block; border-radius: 6px; }
    </style>
    <div class="box"><img id="pic" width="640" height="180"></div>"#;
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let mut fonts = slop_gfx::FontLibrary::new();
    let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 });
    let pic = node_of(&doc, "pic");

    // First lay out with NO decoded image (placeholder).
    let mut patched = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    patched.styles = Some(styles);
    assert!(patched.try_patch_loaded_image(&doc, pic, (800.0, 600.0)).is_some());

    // Compare against a full layout with the decoded 800x600 image present.
    let mut images = HashMap::new();
    images.insert(pic, (800.0, 600.0));
    let reference = layout_with(
        &doc,
        patched.styles.as_ref().unwrap(),
        &mut fonts,
        Viewport { width: 800.0, height: 600.0 },
        &Resources { images, ..Resources::default() },
    );

    let p_img = patched.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, y, w, h, radii, full, node, .. } if *node == pic => Some((*x, *y, *w, *h, *radii, *full)),
        _ => None,
    }).expect("patched image item");
    let r_img = reference.items.iter().find_map(|i| match i {
        DisplayItem::Image { x, y, w, h, radii, full, node, .. } if *node == pic => Some((*x, *y, *w, *h, *radii, *full)),
        _ => None,
    }).expect("reference image item");
    assert_eq!(p_img, r_img, "patched object-fit: cover DisplayItem::Image must match full layout");
    // Synthetic light-gray placeholder rect must be cleared to alpha 0.
    assert!(
        patched.items.iter().all(|i| !matches!(i, DisplayItem::Rect { node: Some(n), color: 0xf0f0f0, alpha, .. } | DisplayItem::RoundRect { node: Some(n), color: 0xf0f0f0, alpha, .. } if *n == pic && *alpha > 0)),
        "placeholder fill must be cleared after image loads"
    );
}

#[test]
fn try_update_paint_only_patches_css_gradient_and_leaf_text_color_in_place() {
    let html = r#"<style>
      body { margin: 0; }
      .gauge { width: 54px; height: 54px; border-radius: 50%; background: conic-gradient(rgb(40, 120, 240) 30%, #1c273b 0); }
      .gauge.hot { background: conic-gradient(rgb(240, 80, 40) 75%, #1c273b 0); }
      .gauge.sized { background: conic-gradient(rgb(240, 80, 40) 75%, #1c273b 0); background-size: 20px 20px; }
      .up { color: rgb(46, 204, 113); font-size: 12px; }
      .dn { color: rgb(255, 92, 108); font-size: 12px; }
    </style>
    <div id="g" class="gauge"></div>
    <span id="v" class="up">123.45</span>"#;
    let mut doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let mut fonts = slop_gfx::FontLibrary::new();
    let old_styles = slop_style::style_document(&doc, &sheets, &env);
    let mut patched = layout_with(&doc, &old_styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let g = node_of(&doc, "g");
    let v = node_of(&doc, "v");
    let mut old_sub = HashMap::new();
    old_sub.insert(g, old_styles.get(g).and_then(|s| s.clone()));
    old_sub.insert(v, old_styles.get(v).and_then(|s| s.clone()));

    doc.set_attribute(g, "class", "gauge hot");
    doc.set_attribute(v, "class", "dn");
    let new_styles = slop_style::style_document(&doc, &sheets, &env);
    let roots = [g | slop_style::SHALLOW_ROOT, v | slop_style::SHALLOW_ROOT];
    let dmg = patched
        .try_update_paint_with_damage(&doc, &roots, &old_sub, &new_styles, false)
        .expect("gradient + leaf text color update must patch in place");
    assert!(dmg.any_item_changed);
    assert!(dmg.mutated_nodes.contains(&g));
    assert!(dmg.mutated_nodes.contains(&v));

    // Verify gradient and text color match a fresh full layout.
    let reference = layout_with(&doc, &new_styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    let bg_grad = |lr: &LayoutResult| {
        lr.items.iter().find_map(|it| match it {
            DisplayItem::Backgrounds { node, items, .. } if *node == g as u32 => items.iter().find_map(|sub| match sub {
                DisplayItem::Gradient { gradient, .. } => Some(gradient.clone()),
                _ => None,
            }),
            _ => None,
        })
    };
    assert_eq!(bg_grad(&patched), bg_grad(&reference));
    let txt_col = |lr: &LayoutResult| {
        lr.items.iter().find_map(|it| match it {
            DisplayItem::Text { text, color, .. } if text == "123.45" => Some(*color),
            _ => None,
        })
    };
    assert_eq!(txt_col(&patched), txt_col(&reference));

    // Structural background-size change must fall back cleanly with Err.
    let mut old_sub2 = HashMap::new();
    old_sub2.insert(g, new_styles.get(g).and_then(|s| s.clone()));
    doc.set_attribute(g, "class", "gauge sized");
    let sized_styles = slop_style::style_document(&doc, &sheets, &env);
    assert!(patched.try_update_paint_with_damage(&doc, &[g | slop_style::SHALLOW_ROOT], &old_sub2, &sized_styles, false).is_err());
}

#[test]
fn try_update_hit_transforms_patches_2d_translate_without_items() {
    let html = r#"<style>
      body { margin: 0; }
      #box { width: 80px; height: 40px; will-change: transform; transform: translate3d(0, 10px, 0); }
    </style>
    <div id="box"></div>"#;
    let mut doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let mut fonts = slop_gfx::FontLibrary::new();
    let old_styles = slop_style::style_document(&doc, &sheets, &env);
    let mut hit_only = layout_with(&doc, &old_styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    // Script thread strips display items from hit_layout.
    hit_only.items.clear();

    let id = node_of(&doc, "box");
    let mut old_sub = HashMap::new();
    old_sub.insert(id, old_styles.get(id).and_then(|s| s.clone()));
    doc.set_attribute(id, "style", "transform: translate3d(0, 35px, 0)");
    let new_styles = slop_style::style_document(&doc, &sheets, &env);

    let updated = hit_only
        .try_update_hit_transforms(&doc, &[id | slop_style::SHALLOW_ROOT], &old_sub, &new_styles)
        .expect("2D translate on will-change: transform must patch hit_layout in place");
    assert!(updated);

    let reference = layout_with(&doc, &new_styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    let pb = hit_only.boxes.iter().find(|b| b.node == id).unwrap().transformed_border_box();
    let rb = reference.boxes.iter().find(|b| b.node == id).unwrap().transformed_border_box();
    assert!((pb[0] - rb[0]).abs() < 0.01 && (pb[1] - rb[1]).abs() < 0.01 && (pb[2] - rb[2]).abs() < 0.01 && (pb[3] - rb[3]).abs() < 0.01, "patched={pb:?} ref={rb:?}");
}

#[test]
fn flex_row_stretch_skip_and_relayout_cases_are_exact() {
    let html = r#"<style>
      body { margin: 0; }
      .row { display: flex; flex-direction: row; width: 400px; }
      .def-row { display: flex; flex-direction: row; width: 400px; height: 120px; }
      .col-plain { display: flex; flex-direction: column; width: 100px; }
      .col-grow { display: flex; flex-direction: column; width: 100px; }
      .col-end { display: flex; flex-direction: column; justify-content: flex-end; width: 100px; }
      .col-abs { display: flex; flex-direction: column; position: relative; width: 100px; }
      .abs-bot { position: absolute; bottom: 4px; left: 0; right: 0; height: 16px; }
      .tall { height: 200px; width: 100px; }
      .short { height: 30px; }
      .grow { flex-grow: 1; }
      .pct { height: 50%; }
    </style>
    <div class="row">
      <div id="plain_col" class="col-plain"><div id="plain_child" class="short"></div></div>
      <div id="abs_col" class="col-abs"><div class="short"></div><div id="abs_bot" class="abs-bot"></div></div>
      <div id="tall1" class="tall"></div>
    </div>
    <div class="row">
      <div id="prefix_tall" class="tall"></div>
      <div id="grow_col" class="col-grow"><div id="grow_child" class="short grow"></div></div>
      <div id="end_col" class="col-end"><div id="end_child" class="short"></div></div>
    </div>
    <div class="def-row">
      <div id="def_col" class="col-plain"><div id="def_pct" class="pct"></div></div>
    </div>"#;
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let mut fonts = slop_gfx::FontLibrary::new();
    let styles = slop_style::style_document(&doc, &sheets, &env);
    let res = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let box_of = |id: &str| {
        let n = node_of(&doc, id);
        res.boxes.iter().find(|b| b.node == n).unwrap_or_else(|| panic!("missing box {id}"))
    };

    // Plain column-flex item stretched via set_height: height=200, child stays at top (y=0, h=30).
    assert!((box_of("plain_col").h - 200.0).abs() < 0.5);
    assert!((box_of("plain_child").y - 0.0).abs() < 0.5);
    assert!((box_of("plain_child").h - 30.0).abs() < 0.5);
    // Abspos bottom-anchored child inside stretched flex item must relocate to bottom (200 - 4 - 16 = 180).
    assert!((box_of("abs_bot").y - 180.0).abs() < 0.5);

    // Prefix-skipped row: prefix_tall keeps y=200/h=200, grow_child stretches to 200, end_child aligns to bottom (y=370).
    assert!((box_of("prefix_tall").y - 200.0).abs() < 0.5);
    assert!((box_of("prefix_tall").h - 200.0).abs() < 0.5);
    assert!((box_of("grow_child").h - 200.0).abs() < 0.5);
    assert!((box_of("end_child").y - 370.0).abs() < 0.5);

    // Definite-height single-line row pre-forces stretched height in pass 0: 50% of 120 = 60.
    assert!((box_of("def_col").h - 120.0).abs() < 0.5);
    assert!((box_of("def_pct").h - 60.0).abs() < 0.5);
}

#[test]
fn stretched_flex_percent_height_propagation_matches_standards_and_quirks() {
    let std_html = r#"<!DOCTYPE html>
    <style>
      body { margin: 0; }
      .row { display: flex; flex-direction: row; width: 600px; }
      .col { width: 150px; }
      .wrap { display: block; }
      .pct { height: 50%; }
      .nested-row { display: flex; flex-direction: row; width: 150px; }
      .nested-col { width: 150px; }
      .tall { width: 150px; height: 200px; }
    </style>
    <div class="row">
      <div id="std_col" class="col"><div class="wrap"><div id="std_deep_pct" class="pct">x</div></div></div>
      <div id="direct_col" class="col"><div id="direct_pct" class="pct">x</div></div>
      <div class="nested-row"><div class="nested-col"><div id="nested_pct" class="pct">x</div></div></div>
      <div class="tall"></div>
    </div>"#;
    let doc = slop_html::parse(std_html);
    assert!(!doc.quirks_mode);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let mut fonts = slop_gfx::FontLibrary::new();
    let styles = slop_style::style_document(&doc, &sheets, &env);
    let res = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    let h_of = |id: &str| {
        let n = node_of(&doc, id);
        res.boxes.iter().find(|b| b.node == n).unwrap_or_else(|| panic!("missing {id}")).h
    };
    // Standards mode: intermediate height:auto block does not forward definite height.
    assert!((h_of("std_col") - 200.0).abs() < 0.5);
    assert!(h_of("std_deep_pct") < 40.0, "deep % inside auto block must stay auto, got {}", h_of("std_deep_pct"));
    // Direct % child and nested stretched flex row both resolve 50% of 200px = 100px.
    assert!((h_of("direct_pct") - 100.0).abs() < 0.5, "direct_pct={}", h_of("direct_pct"));
    assert!((h_of("nested_pct") - 100.0).abs() < 0.5, "nested_pct={}", h_of("nested_pct"));

    // Quirks mode (no DOCTYPE): height:auto block chain forwards percentage height.
    let quirks_html = r#"<style>
      body { margin: 0; }
      .row { display: flex; flex-direction: row; width: 400px; }
      .col { width: 150px; }
      .wrap { display: block; }
      .pct { height: 50%; }
      .tall { width: 150px; height: 200px; }
    </style>
    <div class="row">
      <div class="col"><div class="wrap"><div id="quirks_pct" class="pct">x</div></div></div>
      <div class="tall"></div>
    </div>"#;
    let qdoc = slop_html::parse(quirks_html);
    assert!(qdoc.quirks_mode);
    let qsheets: Vec<slop_style::AuthorSheet> = qdoc
        .descendants(Document::ROOT)
        .filter(|&n| qdoc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&qdoc.text_content(n)), None, None))
        .collect();
    let qstyles = slop_style::style_document(&qdoc, &qsheets, &env);
    let qres = layout_with(&qdoc, &qstyles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());
    let qn = node_of(&qdoc, "quirks_pct");
    let qh = qres.boxes.iter().find(|b| b.node == qn).unwrap().h;
    assert!((qh - 100.0).abs() < 0.5, "quirks_pct={qh}");
}

#[test]
fn inline_fast_path_handles_plaintext_nowrap_and_ellipsis_fit_vs_overflow() {
    let html = r#"<!DOCTYPE html>
    <style>
      body { margin: 0; font-size: 14px; }
      .fit { width: 300px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; unicode-bidi: plaintext; }
      .cut { width: 40px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; unicode-bidi: plaintext; }
      .rtl { width: 200px; unicode-bidi: plaintext; }
    </style>
    <div id="fit" class="fit">  Short Title  </div>
    <div id="cut" class="cut">Very Long Overflowing Title</div>
    <div id="rtl" class="rtl">שלום עולם</div>"#;
    let doc = slop_html::parse(html);
    let sheets: Vec<slop_style::AuthorSheet> = doc
        .descendants(Document::ROOT)
        .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
        .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
        .collect();
    let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
    let mut fonts = slop_gfx::FontLibrary::new();
    let styles = slop_style::style_document(&doc, &sheets, &env);
    let res = layout_with(&doc, &styles, &mut fonts, Viewport { width: 800.0, height: 600.0 }, &Resources::default());

    let texts: Vec<&str> = res
        .items
        .iter()
        .filter_map(|it| match it {
            DisplayItem::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| *t == "Short Title"), "fitting ellipsis/nowrap should emit trimmed text: {texts:?}");
    assert!(texts.iter().any(|t| t.contains('…')), "overflowing ellipsis must still truncate with ellipsis: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("שלום") || t.contains("םולש")), "RTL plaintext must still render Hebrew: {texts:?}");
}
