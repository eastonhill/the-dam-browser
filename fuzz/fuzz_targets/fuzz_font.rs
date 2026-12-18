#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = slop_font::scan_faces(&mut |off, len| {
        let off = usize::try_from(off).ok()?;
        let end = off.checked_add(len)?;
        Some(data.get(off..end)?.to_vec())
    });
    let _ = slop_font::cmap_coverage(data);

    let Ok(mut font) = slop_font::Font::from_bytes(data.to_vec()) else {
        return;
    };

    let _ = font.family_name();
    let _ = font.weight();
    let _ = font.is_italic();
    let _ = font.is_monospace();
    let _ = font.units_per_em();
    let _ = font.v_metrics(16.0);
    let _ = font.text_box_metrics(16.0);
    let _ = font.canvas_baselines(16.0);
    let _ = font.underline_position(16.0);
    let _ = font.strikeout_position(16.0);

    let axes = font.variation_axes();
    if !axes.is_empty() {
        let settings: Vec<([u8; 4], f32)> = axes
            .iter()
            .take(4)
            .map(|a| (a.tag, (a.min + a.max) * 0.5))
            .collect();
        font.set_variations(&settings);
    }

    let _ = font.shape("AVfi fl 0123 é", 16.0);
    let _ = font.shape_rtl("مرحبا 123", 16.0);

    let count = font.num_glyphs().min(6);
    for g in 0..count {
        let _ = font.advance(g, 16.0);
        let _ = font.outline(g);
        let _ = font.rasterize(g, 16.0, 0.25);
        let _ = font.rasterize_color(g, 16.0, [0, 0, 0, 255]);
    }
    let ga = font.glyph_index('A');
    if ga >= count {
        let _ = font.outline(ga);
        let _ = font.rasterize(ga, 24.0, 0.0);
        let _ = font.rasterize_color(ga, 24.0, [0, 0, 0, 255]);
    }
});
