#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = slop_svg::sniff(data);
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = slop_svg::parse_fragment(s);
    }
    let Some(svg) = slop_svg::Svg::from_bytes(data) else {
        return;
    };
    let _ = svg.natural_size();
    let _ = svg.intrinsic_size();
    let _ = svg.render(64, 64);
    let _ = svg.render_at(32, 32, 0.5);
});
