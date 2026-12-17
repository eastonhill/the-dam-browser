# slop_gfx

A software canvas and text drawing for SlopBrowse. `slop_gfx` owns the pixel
buffer that the whole page is painted into, draws rectangles, coverage masks
and RGBA images onto it, and renders shaped, anti-aliased text. It also maps
CSS `font-family` lists to installed system fonts and downloaded `@font-face`
web fonts, and picks fallback fonts for characters the chosen font lacks. In
the pipeline (fetch -> HTML parse -> CSS parse -> style -> layout -> paint, with
JS alongside) it sits at the very bottom: [`slop_layout`](../slop_layout)
measures text through it during layout, and the paint step in
[`slopbrowse`](../slopbrowse) and [`slop_svg`](../slop_svg) draw through it.
Font parsing, shaping and rasterisation themselves live in
[`slop_font`](../slop_font); this crate is the only dependency it has.

## Features

**Canvas** ([src/lib.rs](src/lib.rs))
- `Canvas` of `0x00RRGGBB` pixels (`Color = u32`, built with `rgb(r, g, b)`), resizable, with `clear`.
- `fill_rect`, 1-pixel `stroke_rect`, and `blend_rect` at a 0–255 alpha (used for CSS `opacity`).
- `blend_coverage`: blend a colour through an `f32` coverage buffer (0..=1 per pixel) at an overall alpha, used for anti-aliased shapes rasterised elsewhere (e.g. SVG paths).
- `draw_rgba`: composite straight-alpha 8-bit RGBA images, unscaled, at an overall alpha.
- `draw_mask` / `draw_mask_alpha`: blend a colour through a `slop_font::GlyphBitmap`.
- A clip rectangle (`set_clip` / `clip`) that every drawing call respects, used for `overflow` clipping.
- `to_png`: a self-contained PNG encoder (8-bit RGB, stored deflate blocks, own CRC-32 and Adler-32), used for screenshots and screenshot tests.

**Text** ([src/lib.rs](src/lib.rs))
- `TextRenderer`: shapes text with `slop_font` (kerning, ligatures, combining-mark positioning), measures it, and draws it at a baseline.
- `measure` and `draw` work from the same shaped run, so measured width equals drawn advance exactly.
- `advance` for a single character, `draw_clipped` (stops before the first glyph past `max_x`, returns the width drawn), `draw_alpha` for opacity.
- Quarter-pixel horizontal glyph positioning: glyphs are rasterised at 4 sub-pixel x offsets.
- Per-character font fallback inside a run: the text is split into stretches drawn by one face each; whitespace, control and default-ignorable characters never force a switch, and combining marks (U+0300–036F, U+1AB0–1AFF, U+1DC0–1DFF, U+20D0–20FF) stay with their base when its font has them.

**Font families** ([src/fonts.rs](src/fonts.rs))
- `FontLibrary`: resolves a CSS `font-family` list (case-insensitive, quotes stripped) to a `FamilyId`, and a `FontKey { family, bold, italic }` to a cached `TextRenderer`.
- Resolution order per name: registered web fonts, then installed families by real name (or legacy family name), then a table of well-known substitutes (Arial -> Liberation Sans / Arimo, Times New Roman -> Liberation Serif / Tinos, Calibri -> Carlito, Cambria -> Caladea, ...).
- CSS generic families: `serif`, `sans-serif`, `monospace`, `cursive`, `fantasy`, `system-ui`, `ui-serif`, `ui-sans-serif`, `ui-monospace`, `ui-rounded`, `math`, `emoji`, plus `-apple-system` and `BlinkMacSystemFont`; if none of a generic's preferred fonts is installed, any font with outlines is used. An unresolvable list falls back to the default `serif`.
- Style matching within a family: outlines first, then italic match, then normal stretch, then weight nearest 400/700 (a lighter face counts as twice as far as a heavier one).
- Web fonts: `add_web_font` registers TrueType, OpenType, WOFF or WOFF2 data per family/style. Web fonts shadow installed families of the same name, the nearest registered style is used, and characters they lack still fall back to system fonts.
- System font discovery on Windows, macOS and Linux (`%WINDIR%\Fonts`, `%LOCALAPPDATA%`, `/System/Library/Fonts`, `/Library/Fonts`, `/usr/share/fonts`, `/usr/local/share/fonts`, `~/.fonts`, `~/.local/share/fonts`, ...), recursing through symlinks for `.ttf`, `.otf`, `.ttc` and `.otc`. `FontLibrary::with_font_dirs` replaces the directory list.
- `load_system_font(FontKind)`: a last-resort hard-coded list of Regular/Bold/Monospace fonts per platform.

## Design

- [src/lib.rs](src/lib.rs): `Canvas`, the PNG encoder, `Face`, `TextRenderer`, `FontKind`, `load_system_font`.
- [src/fonts.rs](src/fonts.rs): `SystemFonts` (the installed-font index), `Fallback`, `FontLibrary`, `FontKey`, `FamilyId`, and the alias/fallback tables.

Data flow: layout calls `FontLibrary::key(names, bold, italic)` once per style,
then `FontLibrary::get(key)` to get a `&mut TextRenderer` for measuring; paint
calls the same renderer's `draw*` methods with the `Canvas`.

- **Lazy, cheap font index.** `SystemFonts` is built on the first font request. For each font file only the table directory and the `name`, `OS/2`, `head` and `post` tables are read (`slop_font::scan_faces` with a seek-and-read callback). A face's `cmap` coverage ranges are read only when fallback first asks about it, and the font itself is loaded only when used. Every `FontLibrary::new()` in the process shares one index (and the faces loaded through it), so a new page, frame or script host does not scan again. A test asserts the scan finishes in under 10 s.
- **Shared faces.** A `Face` (a `Font` plus its glyph-bitmap cache behind a `Mutex`) is held in an `Arc` and shared by every renderer that draws with it, as its own font or as a fallback. `SystemFonts` is shared the same way (`Arc<Mutex<_>>`) between the library and every renderer's `Fallback`.
- **Fallback order.** The `FALLBACK_FIRST` list of wide-coverage fonts (DejaVu, Liberation, Noto, CJK, symbol, Arabic/Hebrew/Indic/Thai fonts, ...) comes first, then every other installed family ranked Noto Sans, other Noto, the rest, and outline-less (colour-bitmap emoji) fonts last. Monospaced fonts try `FALLBACK_MONOSPACE` first. Results are cached per (char, bold, italic, monospace); a candidate is checked against its `cmap` ranges by binary search before it is loaded.
- **Caches.** Each renderer caches glyph ids per char, the fallback face per char, and shaped `Run`s keyed by font size bits and text. Each `Face` caches rasterised glyphs keyed by (glyph, size bits, quarter-pixel offset). Both caches are cleared wholesale when full (50,000 runs, 20,000 glyphs) rather than evicted LRU.
- **Invalidation.** `family_for` memoises whole `font-family` lists; registering a web font clears that memo and drops renderers of that family so a closer style can be picked up. `FamilyId`s are never reused, so keys held by layout stay valid.
- **Blending** is integer, straight alpha, in sRGB space, with fast paths for fully opaque and fully transparent pixels.

## Status

| Area | State |
| --- | --- |
| Rect fill/stroke/blend, clipping, masks, RGBA images | Solid |
| Text shaping, measuring = drawing, per-character fallback | Solid |
| Family resolution, aliases, generics, web fonts | Solid |
| PNG output | Works; uncompressed (stored blocks), so files are large |
| Font style matching | Partial: only bold (700) vs regular (400) and italic; no numeric `font-weight`, `font-stretch` or `font-style: oblique` angles |

Known limitations:
- No alpha channel in the canvas (`0x00RRGGBB`), and blending is in gamma (sRGB) space, not linear light.
- No transforms, scaling or paths here: `draw_rgba` is unscaled, and shapes come in as precomputed coverage (`slop_svg` rasterises its own).
- `stroke_rect` is 1 pixel wide only.
- Glyph x positions use quarter-pixel steps; y offsets and baselines are rounded to whole pixels.
- No synthetic bold or italic when a family lacks that face.
- Colour emoji fonts without outlines cannot be drawn; they are tried last for fallback.
- No bidi reordering or script itemisation here; text is shaped in the order given.
- Combining-mark detection uses four fixed Unicode blocks.
- Caches are flushed wholesale when full.
- `FontLibrary::get` panics if no usable font exists on the system at all.

## Testing

7 `#[test]` functions, all in [src/fonts.rs](src/fonts.rs): family resolution by
real name and alias, generic families and styles (weight 400/700, italic,
monospace widths), measuring equals drawing with kerning, ligatures and mixed
scripts, fallback for CJK/Greek/Cyrillic/Arabic/Hebrew/Thai/Devanagari/symbols
(plus emoji and unassigned code points not crashing), web-font priority and
shadowing using the WOFF/WOFF2/TTF subset fixtures in
`../slop_font/tests/data`, web fonts with no system font index, and index
scan speed. Tests depend on the machine's installed fonts and return early
(pass) when no fonts or fixtures are found. The canvas itself is exercised
indirectly through the layout, SVG and browser screenshot tests.

```sh
cargo test -p slop_gfx
cargo test -p slop_gfx -- --nocapture   # prints fallback coverage and scan time
```

## Debugging

No `SLOP_*` variable is read inside this crate. `SLOP_DEBUG_FONTS` (read in
[`slopbrowse`](../slopbrowse/src/main.rs)) logs each `@font-face` font passed to
`FontLibrary::add_web_font`: whether it loaded, its style, or the parse error and
byte size. `Canvas::to_png` is the usual way to dump a frame for inspection.
