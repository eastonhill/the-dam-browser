//! A rough rendering benchmark: `cargo test -p slop_svg --test bench -- --ignored --nocapture`.

use slop_svg::Svg;
use std::fmt::Write;
use std::time::Instant;

fn scene(only: Option<u32>) -> String {
    let mut s = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">
          <defs>
            <symbol id="icon" viewBox="0 0 24 24"><path d="M12 2l3 7h7l-5.5 4 2 7-6.5-4.5L5.5 20l2-7L2 9h7z"/></symbol>
            <linearGradient id="g"><stop offset="0" stop-color="#f80"/><stop offset="1" stop-color="#08f"/></linearGradient>
          </defs>"##,
    );
    let mut seed = 12345u32;
    let mut rand = |n: u32| {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        (seed >> 8) % n
    };
    for i in 0..1500 {
        let (x, y, r) = (rand(1024), rand(1024), 3 + rand(40));
        let kind = only.unwrap_or(i % 4);
        match kind {
            0 => write!(s, r##"<circle cx="{x}" cy="{y}" r="{r}" fill="url(#g)" stroke="black" stroke-width="2"/>"##),
            1 => write!(s, r##"<path d="M{x} {y} q{r} -{r} {} 0 t{r} {r}" fill="none" stroke="#{:03x}" stroke-width="3" stroke-linecap="round"/>"##, 2 * r, rand(4096)),
            6 => write!(s, r##"<circle cx="{x}" cy="{y}" r="{r}" fill="red" stroke="black" stroke-width="2"/>"##),
            7 => write!(s, r##"<circle cx="{x}" cy="{y}" r="{r}" fill="url(#g)"/>"##),
            4 => write!(s, r##"<g/>"##),
            5 => write!(s, r##"<rect x="{x}" y="{y}" width="{r}" height="{r}"/>"##),
            2 => write!(s, r##"<rect x="{x}" y="{y}" width="{r}" height="{}" rx="4" fill="#{:03x}" opacity="0.6"/>"##, r / 2 + 1, rand(4096)),
            _ => write!(s, r##"<use href="#icon" x="{x}" y="{y}" width="{r}" height="{r}" fill="#{:03x}"/>"##, rand(4096)),
        }
        .unwrap();
    }
    s.push_str("</svg>");
    s
}

#[test]
#[ignore]
fn render_scene() {
    for (label, only) in [("mixed", None), ("gradient circles", Some(0)), ("stroked curves", Some(1)), ("translucent rects", Some(2)), ("symbols", Some(3)), ("empty groups", Some(4)), ("plain rects", Some(5)), ("stroked circles", Some(6)), ("gradient-filled circles", Some(7))] {
        let svg = Svg::parse(&scene(only)).unwrap();
        let mut best = std::time::Duration::MAX;
        let mut img = svg.render(1, 1);
        for _ in 0..3 {
            let start = Instant::now();
            img = svg.render(1024, 1024);
            best = best.min(start.elapsed());
        }
        eprintln!("1500 {label} at 1024x1024: {best:?}");
        assert!(only == Some(4) || img.rgba.chunks(4).any(|p| p[3] > 0));
    }
}
