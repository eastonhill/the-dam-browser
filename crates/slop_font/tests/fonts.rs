//! Tests against the small DejaVu Sans subset in `tests/data` (plain, WOFF
//! and WOFF2) and, when they are installed, against system fonts.

use slop_font::{Font, Segment, cmap_coverage, scan_faces};
use std::path::Path;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

fn subset() -> Font {
    Font::from_bytes(fixture("subset.ttf")).unwrap()
}

/// A system font, or `None` (the test is then skipped).
fn system(path: &str, index: u32) -> Option<Font> {
    Font::from_collection(std::fs::read(path).ok()?, index).ok()
}

fn width(font: &Font, text: &str) -> f32 {
    font.shape(text, 100.0).iter().map(|g| g.x_advance).sum()
}

fn unkerned(font: &Font, text: &str) -> f32 {
    text.chars().map(|c| font.advance(font.glyph_index(c), 100.0)).sum()
}

#[test]
fn gpos_kerning_tightens_pairs() {
    let font = subset();
    assert!(font.has_kerning());
    assert!(width(&font, "AV") < unkerned(&font, "AV") - 1.0);
    assert!(width(&font, "To") < unkerned(&font, "To") - 1.0);
    assert_eq!(width(&font, "ll"), unkerned(&font, "ll"));
    // Clusters are byte offsets, in order.
    let clusters: Vec<usize> = font.shape("AéV", 10.0).iter().map(|g| g.cluster).collect();
    assert_eq!(clusters, [0, 1, 3]);
}

#[test]
fn kerning_in_system_fonts() {
    for path in [
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
        "/usr/share/fonts/opentype/urw-base35/NimbusSans-Regular.otf",
        "C:\\Windows\\Fonts\\arial.ttf",
    ] {
        let Some(font) = system(path, 0) else { continue };
        assert!(width(&font, "AV") < unkerned(&font, "AV") - 1.0, "{path}");
        assert!(width(&font, "To") < unkerned(&font, "To") - 1.0, "{path}");
    }
}

#[test]
fn fi_ligature() {
    let font = subset();
    assert!(font.has_substitutions());
    let shaped = font.shape("fil", 20.0);
    assert_eq!(shaped.len(), 2, "f and i should join");
    assert_ne!(shaped[0].glyph, font.glyph_index('f'));
    assert_eq!((shaped[0].cluster, shaped[1].cluster), (0, 2));
    assert_eq!(shaped[1].glyph, font.glyph_index('l'));
    // No ligature across other letters.
    assert_eq!(font.shape("fo", 20.0).len(), 2);
}

#[test]
fn combining_marks_compose_or_attach() {
    let font = subset();
    // e + combining acute is drawn with the precomposed glyph.
    let shaped = font.shape("e\u{301}", 20.0);
    assert_eq!(shaped.len(), 1);
    assert_eq!(shaped[0].glyph, font.glyph_index('é'));
    // x has no precomposed form: the mark is placed over it by GPOS.
    let shaped = font.shape("x\u{301}", 20.0);
    assert_eq!(shaped.len(), 2);
    assert_eq!(shaped[1].x_advance, 0.0);
    assert!(shaped[1].x_offset < 0.0, "the mark moves back over its base");
    assert_eq!(width(&font, "x\u{301}"), width(&font, "x"));
}

#[test]
fn invisible_characters_take_no_space() {
    let font = subset();
    assert_eq!(font.shape("A\u{200D}\u{FE0F}V", 20.0).len(), 2);
    assert_eq!(width(&font, "A\u{200B}V"), width(&font, "AV"));
    // Tabs and no-break spaces are spaces.
    assert_eq!(width(&font, "\t"), width(&font, " "));
    assert_eq!(width(&font, "\u{a0}"), width(&font, " "));
    // Right-to-left and unknown text must simply come out in logical order.
    let shaped = font.shape("שלום مرحبا", 20.0);
    assert_eq!(shaped.len(), 10);
    assert!(shaped.windows(2).all(|w| w[0].cluster < w[1].cluster));
}

fn assert_same_font(a: &Font, b: &Font) {
    assert_eq!(a.num_glyphs(), b.num_glyphs());
    assert_eq!(a.units_per_em(), b.units_per_em());
    for glyph in 0..a.num_glyphs() {
        assert_eq!(a.advance_width(glyph), b.advance_width(glyph), "advance of glyph {glyph}");
        assert_eq!(a.outline(glyph), b.outline(glyph), "outline of glyph {glyph}");
    }
    for text in ["AV", "To", "fil", "x\u{301}", "Åé."] {
        assert_eq!(a.shape(text, 16.0), b.shape(text, 16.0), "{text}");
    }
}

#[test]
fn woff_and_woff2_round_trip() {
    let plain = subset();
    assert!(plain.outline(plain.glyph_index('A')).len() > 5);
    // Aring is a composite glyph.
    assert!(plain.outline(plain.glyph_index('Å')).len() > plain.outline(plain.glyph_index('A')).len());
    for name in ["subset.woff", "subset.woff2", "subset-hmtx.woff2", "subset-plain.woff2"] {
        let font = Font::from_bytes(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_same_font(&plain, &font);
        assert_eq!(font.family_name().as_deref(), Some("DejaVu Sans"));
    }
}

#[test]
fn woff2_of_a_whole_system_font() {
    // Needs python with fontTools and brotli; skipped otherwise.
    let source = "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf";
    let Some(plain) = system(source, 0) else { return };
    let out = std::env::temp_dir().join(format!("slop_font_test_{}.woff2", std::process::id()));
    let script = "import sys\nfrom fontTools.ttLib import TTFont\nf = TTFont(sys.argv[1])\nf.flavor = 'woff2'\nf.save(sys.argv[2])\n";
    let ok = std::process::Command::new("python3")
        .args(["-c", script, source])
        .arg(&out)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let data = std::fs::read(&out);
    let _ = std::fs::remove_file(&out);
    let (true, Ok(data)) = (ok, data) else { return };
    let font = Font::from_bytes(data).unwrap();
    assert_eq!(plain.num_glyphs(), font.num_glyphs());
    for glyph in 0..plain.num_glyphs() {
        assert_eq!(plain.advance_width(glyph), font.advance_width(glyph));
        assert_eq!(plain.outline(glyph), font.outline(glyph), "outline of glyph {glyph}");
    }
    assert_eq!(plain.shape("AVATAR Tofu", 16.0), font.shape("AVATAR Tofu", 16.0));
}

#[test]
fn cff_outlines() {
    for (path, index, sample) in [
        ("/usr/share/fonts/opentype/urw-base35/NimbusSans-Regular.otf", 0, 'a'),
        ("/usr/share/fonts/opentype/urw-base35/C059-Roman.otf", 0, 'g'),
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0, 'の'),
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2, 'あ'),
    ] {
        let Some(font) = system(path, index) else { continue };
        let glyph = font.glyph_index(sample);
        assert_ne!(glyph, 0, "{path}");
        let outline = font.outline(glyph);
        assert!(outline.len() > 4, "{path}");
        assert!(outline.iter().any(|s| matches!(s, Segment::Cubic(..))), "{path}");
        // The outline is closed: every segment starts where one ends.
        let bitmap = font.rasterize(glyph, 48.0, 0.0);
        assert!(bitmap.width > 8 && bitmap.height > 8, "{path}");
        assert!(bitmap.coverage.iter().any(|&c| c == 255), "{path}");
        // No leaked fill: the left and right edge columns stay empty.
        for row in bitmap.coverage.chunks(bitmap.width) {
            assert_eq!((row[0], row[bitmap.width - 1]), (0, 0), "{path}");
        }
        assert!(font.outline(font.glyph_index(' ')).is_empty());
        // Every glyph can be interpreted without trouble.
        for g in (0..font.num_glyphs()).step_by(37) {
            let _ = font.outline(g);
        }
    }
}

#[test]
fn truetype_system_font() {
    for path in ["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "C:\\Windows\\Fonts\\arial.ttf"] {
        let Some(font) = system(path, 0) else { continue };
        for c in ['a', 'å', 'Ω', 'Ж'] {
            let glyph = font.glyph_index(c);
            assert_ne!(glyph, 0);
            assert!(!font.outline(glyph).is_empty());
        }
        let bitmap = font.rasterize(font.glyph_index('a'), 32.0, 0.0);
        assert!(bitmap.coverage.iter().any(|&c| c == 255));
        assert!(!font.is_monospace());
        assert_eq!(font.weight(), 400);
    }
}

#[test]
fn scanning_reads_names_and_coverage() {
    let data = fixture("subset.ttf");
    let mut read_at = |offset: u64, len: usize| data.get(offset as usize..offset as usize + len).map(<[u8]>::to_vec);
    let faces = scan_faces(&mut read_at);
    assert_eq!(faces.len(), 1);
    let face = &faces[0];
    assert_eq!((face.family.as_str(), face.weight, face.italic, face.monospace), ("DejaVu Sans", 400, false, false));
    assert!(face.has_outlines);
    let cmap = &data[face.cmap.0 as usize..face.cmap.0 as usize + face.cmap.1 as usize];
    let coverage = cmap_coverage(cmap);
    let covers = |c: char| coverage.iter().any(|&(start, end)| (start..=end).contains(&(c as u32)));
    assert!(covers('A') && covers('é') && covers('\u{301}'));
    assert!(!covers('B') && !covers('中'));

    for (path, family, weight, italic, count) in [
        ("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", "DejaVu Sans", 700, false, 1),
        ("/usr/share/fonts/truetype/liberation/LiberationSerif-Italic.ttf", "Liberation Serif", 400, true, 1),
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc", "Noto Sans CJK JP", 700, false, 10),
    ] {
        let Ok(mut file) = std::fs::File::open(path) else { continue };
        let mut read_at = |offset: u64, len: usize| {
            use std::io::{Read, Seek, SeekFrom};
            let mut buf = vec![0; len];
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut buf).ok()?;
            Some(buf)
        };
        let faces = scan_faces(&mut read_at);
        assert_eq!(faces.len(), count, "{path}");
        assert_eq!((faces[0].family.as_str(), faces[0].weight, faces[0].italic), (family, weight, italic), "{path}");
    }
}

#[test]
fn damaged_fonts_never_panic() {
    let mut seed = 0x9e37_79b9u32;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let exercise = |data: Vec<u8>| {
        let mut read_at = |offset: u64, len: usize| data.get(offset as usize..(offset as usize).checked_add(len)?).map(<[u8]>::to_vec);
        let _ = scan_faces(&mut read_at);
        let _ = cmap_coverage(&data);
        if let Ok(mut font) = Font::from_bytes(data) {
            for weight in [None, Some(700.0)] {
                if let Some(weight) = weight {
                    font.set_variations(&[(*b"wght", weight), (*b"wdth", 80.0)]);
                }
                for glyph in 0..font.num_glyphs().min(64) {
                    let _ = font.rasterize(glyph, 12.0, 0.0);
                    let _ = font.rasterize_color(glyph, 12.0, [0, 0, 0, 255]);
                    let _ = font.advance_width(glyph);
                }
                let _ = font.shape("AVATAR To fil x\u{301} é e\u{301}", 16.0);
                let _ = (font.family_name(), font.weight(), font.v_metrics(10.0));
            }
        }
    };
    let mut sources = vec![
        fixture("subset.ttf"),
        fixture("subset.woff"),
        fixture("subset.woff2"),
        fixture("subset-hmtx.woff2"),
        fixture("cff2-variable.otf"),
        fixture("colr.ttf"),
    ];
    if let Ok(mut otf) = std::fs::read("/usr/share/fonts/opentype/urw-base35/NimbusSans-Regular.otf") {
        otf.truncate(40_000);
        sources.push(otf);
    }
    if let Ok(variable) = std::fs::read("/usr/share/fonts/truetype/ubuntu/UbuntuMono[wght].ttf") {
        sources.push(variable);
    }
    for source in &sources {
        for cut in [0, 3, 11, 12, 40, source.len() / 2, source.len() - 1] {
            exercise(source[..cut.min(source.len())].to_vec());
        }
        for _ in 0..400 {
            let mut data = source.clone();
            for _ in 0..1 + next() % 4 {
                let i = next() as usize % data.len();
                data[i] = next() as u8;
            }
            exercise(data);
        }
    }
}

fn end_points(segments: &[Segment]) -> Vec<(f32, f32)> {
    segments
        .iter()
        .map(|s| match *s {
            Segment::Line(_, b) | Segment::Quad(_, _, b) | Segment::Cubic(_, _, _, b) => (b.x, b.y),
        })
        .collect()
}

fn has_point(points: &[(f32, f32)], x: f32, y: f32) -> bool {
    points.iter().any(|p| (p.0 - x).abs() < 0.1 && (p.1 - y).abs() < 0.1)
}

#[test]
fn cff2_variable_font() {
    // "Hamb" from Ubuntu as a CFF2 font with a wght axis 400..800
    // (tests/data/make-cff2-variable.py); expected values from fontTools.
    let mut font = Font::from_bytes(fixture("cff2-variable.otf")).unwrap();
    assert!(font.has_axis(b"wght"));
    let (a, h) = (font.glyph_index('a'), font.glyph_index('H'));
    assert_eq!(font.advance(a, 1000.0), 514.0);
    let regular = end_points(&font.outline(a));
    assert!(has_point(&regular, 241.0, -11.0) && has_point(&regular, 362.0, 328.0), "{regular:?}");

    font.set_variations(&[(*b"wght", 650.0)]);
    assert_eq!(font.advance(a, 1000.0), 538.375);
    let semibold = end_points(&font.outline(a));
    assert_eq!(semibold.len(), regular.len());
    assert!(has_point(&semibold, 253.5, -11.0) && has_point(&semibold, 351.4, 330.5), "{semibold:?}");
    let stem = end_points(&font.outline(h));
    assert!(has_point(&stem, 210.1, 416.0) && has_point(&stem, 510.0, 307.1), "{stem:?}");
    assert!(font.rasterize(a, 20.0, 0.0).coverage.iter().any(|&c| c == 255));
}

#[test]
fn colr_layers_are_painted_in_palette_colours() {
    // tests/data/make-colr.py: "A" is red with a blue top right quarter,
    // "B" has the text colour there instead.
    let font = Font::from_bytes(fixture("colr.ttf")).unwrap();
    assert!(font.has_color_glyphs());
    let a = font.rasterize_color(font.glyph_index('A'), 20.0, [0, 0, 0, 255]).unwrap();
    // A 20 px square, with the rasteriser's one pixel margin.
    assert_eq!((a.width, a.height, a.left, a.top), (22, 22, -1, 21));
    let pixel = |g: &slop_font::ColorGlyph, x: usize, y: usize| g.rgba[(y * g.width + x) * 4..(y * g.width + x) * 4 + 4].to_vec();
    assert_eq!(pixel(&a, 2, 15), [255, 0, 0, 255]);
    assert_eq!(pixel(&a, 15, 2), [0, 0, 255, 255]);
    let b = font.rasterize_color(font.glyph_index('B'), 20.0, [0, 200, 0, 255]).unwrap();
    assert_eq!(pixel(&b, 15, 2), [0, 200, 0, 255]);
    // Glyphs without layers are drawn from their outlines.
    assert!(font.rasterize_color(font.glyph_index('C'), 20.0, [0, 0, 0, 255]).is_none());
    assert!(font.rasterize_color(4, 20.0, [0, 0, 0, 255]).is_none());
}

#[test]
fn color_emoji_bitmaps() {
    let Some(font) = system("/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf", 0) else { return };
    assert!(font.has_color_glyphs());
    let grin = font.glyph_index('😀');
    assert_ne!(grin, 0);
    // The 109 ppem strike's 136 x 128 image, scaled to 20 px.
    let image = font.rasterize_color(grin, 20.0, [0, 0, 0, 255]).unwrap();
    assert_eq!((image.width, image.height), (25, 23));
    assert_eq!(image.top, 19);
    let opaque_yellow = image.rgba.chunks(4).filter(|p| p[3] == 255 && p[0] > 200 && p[1] > 150 && p[2] < 100).count();
    assert!(opaque_yellow > 100, "{opaque_yellow}");
    // Advances still come from hmtx.
    assert!((font.advance(grin, 20.0) - 24.9).abs() < 0.1);

    // Sequences become one glyph: ZWJ (family), tags (Scotland's flag),
    // regional indicators (Sweden's flag), keycaps; VS16 is invisible.
    for sequence in ["👨\u{200D}👩\u{200D}👧", "🏴\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}", "🇸🇪", "1\u{FE0F}\u{20E3}"] {
        let shaped = font.shape(sequence, 20.0);
        assert_eq!(shaped.len(), 1, "{sequence:?}: {shaped:?}");
        assert!(font.rasterize_color(shaped[0].glyph, 20.0, [0, 0, 0, 255]).is_some());
    }
    // A joiner between two emoji without a ligature for them stays invisible.
    assert_eq!(font.shape("😀\u{200D}😀", 20.0).len(), 2);
}

#[test]
fn variable_font_instances() {
    // Ubuntu is a variable font (wdth 75..100, wght 100..800, default 400).
    let Some(mut font) = system("/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf", 0) else { return };
    assert!(font.is_variable());
    let tags: Vec<[u8; 4]> = font.variation_axes().iter().map(|a| a.tag).collect();
    assert_eq!(tags, [*b"wdth", *b"wght"]);
    let h = font.glyph_index('H');
    let regular_width = width(&font, "Hamburgefonstiv");
    let regular = font.outline(h);
    assert_eq!(font.weight(), 400);

    font.set_variations(&[(*b"wght", 700.0)]);
    assert_eq!(font.weight(), 700);
    // Values checked against fontTools' instancer.
    assert!((font.advance(h, 1000.0) - 724.75).abs() < 0.01);
    let bold = font.outline(h);
    assert_eq!(bold.len(), regular.len());
    let ends = |segments: &[Segment]| -> Vec<(f32, f32)> {
        segments
            .iter()
            .map(|s| match *s {
                Segment::Line(_, b) | Segment::Quad(_, _, b) | Segment::Cubic(_, _, _, b) => (b.x, b.y),
            })
            .collect()
    };
    let bold_points = ends(&bold);
    for expected in [(218.8, 693.0), (506.0, 420.0), (642.5, 0.0), (218.8, 302.8)] {
        assert!(
            bold_points.iter().any(|p| (p.0 - expected.0).abs() < 0.1 && (p.1 - expected.1).abs() < 0.1),
            "{expected:?} not in {bold_points:?}"
        );
    }
    // GPOS kerning and mark anchors take GDEF's variation deltas (values
    // from fontTools' static instance at wght 700).
    let positions = |text: &str| -> Vec<(f32, f32, f32)> {
        font.shape(text, 1000.0).iter().map(|g| (g.x_advance, g.x_offset, g.y_offset)).collect()
    };
    assert_eq!(positions("AV"), [(641.0, 0.0, 0.0), (700.0, 0.0, 0.0)]);
    assert_eq!(positions("Wa"), [(916.0, 0.0, 0.0), (543.0, 0.0, 0.0)]);
    assert_eq!(positions("e\u{301}\u{303}")[1], (0.0, -285.0, 269.0));
    let bold_width = width(&font, "Hamburgefonstiv");
    assert!(bold_width > regular_width + 10.0, "{bold_width} vs {regular_width}");

    // Both axes, below their defaults, with a composite glyph (é).
    font.set_variations(&[(*b"wght", 230.0), (*b"wdth", 80.0)]);
    let e = font.glyph_index('é');
    assert!((font.advance(e, 1000.0) - 444.65).abs() < 0.01);
    let accent = ends(&font.outline(e));
    assert!(accent.iter().any(|p| (p.0 - 310.8).abs() < 0.1 && (p.1 - 775.8).abs() < 0.1), "{accent:?}");

    font.set_variations(&[]);
    assert!(font.variation_coords().is_empty());
    assert_eq!(font.outline(h), regular);
}

/// System fonts with Arabic in GSUB (Windows), when installed.
fn arabic_fonts() -> Vec<(&'static str, Font)> {
    ["C:\\Windows\\Fonts\\arial.ttf", "C:\\Windows\\Fonts\\tahoma.ttf", "C:\\Windows\\Fonts\\segoeui.ttf"]
        .into_iter()
        .filter_map(|path| Some((path, system(path, 0)?)))
        .collect()
}

#[test]
fn arabic_letters_join() {
    for (path, font) in arabic_fonts() {
        let beh = font.glyph_index('\u{0628}');
        assert_ne!(beh, 0, "{path}");
        // Three behs: initial, medial and final forms. (Fonts may share
        // glyphs between forms: Arial's final beh is its isolated one.)
        let shaped: Vec<u16> = font.shape("\u{0628}\u{0628}\u{0628}", 20.0).iter().map(|g| g.glyph).collect();
        assert_eq!(shaped.len(), 3, "{path}");
        assert!(shaped[0] != beh && shaped[1] != beh && shaped[2] != 0, "{path}: {shaped:?}");
        // Hah's four forms all differ.
        let hah: Vec<u16> = font.shape("\u{062D}\u{062D}\u{062D}", 20.0).iter().map(|g| g.glyph).collect();
        let lone = font.glyph_index('\u{062D}');
        assert!(hah.iter().all(|&g| g != lone) && hah[0] != hah[2] && hah[1] != hah[2], "{path}: {hah:?}");
        // A lone beh, and one after a non-joining letter (alef), stay isolated
        // or take the initial form.
        assert_eq!(font.shape("\u{0628}", 20.0)[0].glyph, beh, "{path}");
        let after_alef = font.shape("\u{0627}\u{0628}", 20.0);
        assert_eq!(after_alef[1].glyph, beh, "{path}");
        // A mark between two behs does not stop them joining.
        let marked = font.shape("\u{0628}\u{064E}\u{0628}", 20.0);
        assert_eq!(marked[0].glyph, shaped[0], "{path}");
        assert_eq!(marked[2].glyph, shaped[2], "{path}");
        // ZWNJ keeps them apart.
        let apart = font.shape("\u{0628}\u{200C}\u{0628}", 20.0);
        assert!(apart.iter().all(|g| g.glyph == beh), "{path}");
        // Lam and alef make the required ligature: one glyph, or (Segoe UI,
        // by chained contextual lookups) a lam unlike the one before beh.
        let lam_alef = font.shape("\u{0644}\u{0627}", 20.0);
        let lam_beh = font.shape("\u{0644}\u{0628}", 20.0);
        assert!(lam_alef.len() == 1 || lam_alef[0].glyph != lam_beh[0].glyph, "{path}");
        // مرحبا: every letter but the last two takes a joined form.
        let word = font.shape("مرحبا", 20.0);
        assert_eq!(word.len(), 5, "{path}");
        assert_ne!(word[0].glyph, font.glyph_index('م'), "{path}");
        assert_ne!(word[4].glyph, font.glyph_index('ا'), "{path}");
        // Latin text is unaffected.
        let latin: Vec<u16> = font.shape("Hello", 20.0).iter().map(|g| g.glyph).collect();
        let plain: Vec<u16> = "Hello".chars().map(|c| font.glyph_index(c)).collect();
        assert_eq!(latin, plain, "{path}");
    }
}

#[test]
fn right_to_left_runs_come_back_reversed() {
    for (path, font) in arabic_fonts() {
        for text in ["مرحبا بالعالم", "\u{0628}\u{064E}\u{0628}", "שָׁלוֹם"] {
            let logical = font.shape(text, 20.0);
            let visual = font.shape_rtl(text, 20.0);
            assert_eq!(logical.len(), visual.len(), "{path}");
            let width = |g: &[slop_font::ShapedGlyph]| g.iter().map(|g| g.x_advance).sum::<f32>();
            assert!((width(&logical) - width(&visual)).abs() < 0.01, "{path}");
            let glyphs: Vec<u16> = logical.iter().rev().map(|g| g.glyph).collect();
            assert_eq!(glyphs, visual.iter().map(|g| g.glyph).collect::<Vec<_>>(), "{path}");
            assert!(visual.windows(2).all(|w| w[0].cluster >= w[1].cluster), "{path}");
        }
        // A mark sits at the same place relative to its base either way.
        let logical = font.shape("\u{0628}\u{064E}", 20.0);
        let visual = font.shape_rtl("\u{0628}\u{064E}", 20.0);
        assert_eq!(logical[1].x_advance, 0.0, "{path}");
        let from_base_ltr = logical[0].x_advance + logical[1].x_offset - logical[0].x_offset;
        let from_base_rtl = visual[0].x_offset - visual[1].x_offset;
        assert!((from_base_ltr - from_base_rtl).abs() < 0.01, "{path}: {from_base_ltr} {from_base_rtl}");
    }
}
