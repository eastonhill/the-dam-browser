# slop_font

A from-scratch TrueType/OpenType parser, simple text shaper and anti-aliased
glyph rasterizer. It sits at the bottom of the text path of SlopBrowse's
pipeline (fetch -> HTML parse -> CSS parse -> style -> layout -> paint, with JS
alongside): `slop_gfx` uses it to index installed system fonts and to load
`@font-face` web fonts, layout measures text through `Font::shape`, and paint
draws the coverage masks it produces. `slop_svg` also uses its outlines for SVG
text. Its only dependencies are the sibling crates `slop_deflate` (WOFF 1.0) and
`slop_brotli` (WOFF2).

## Features

**Containers and loading**
- Plain sfnt (`0x00010000`, `true`, `OTTO`) and collections (`.ttc`, via `Font::from_collection`).
- WOFF 1.0 (zlib-compressed tables) and WOFF2 (Brotli) including the
  `glyf`/`loca` and `hmtx` table transforms; both are unpacked into a plain sfnt.
- Variable fonts load and draw at their default instance (no `gvar`/`fvar` interpretation).

**Tables read**
- `head`, `hhea`, `maxp`, `hmtx` (advances; line metrics fall back to `OS/2`
  typographic metrics when `hhea` has zeros), `name`, `OS/2`, `post`.
- `cmap` formats 4, 6, 12 and 13 (best Unicode subtable wins: 12 > 13 > 4 > 6),
  plus the Windows symbol encoding (3,0) for fonts with no Unicode subtable.
- TrueType `glyf`/`loca` outlines: implied on-curve points, composite glyphs with
  scale, x/y scale and 2x2 transforms and `SCALED_COMPONENT_OFFSET`.
- CFF (`CFF ` table) with Type 2 charstrings: global/local subrs, CID-keyed fonts
  (FDArray/FDSelect), flex operators; hints are parsed and ignored.

**Shaping** (`Font::shape`, logical order)
- Composition of base letter + combining mark into the precomposed character
  when the font has it (Latin, Greek, Cyrillic table from the UCD).
- Default-ignorable characters are dropped; unusual space characters fall back to the U+0020 glyph.
- `GSUB` features `ccmp`, `liga`, `rlig`, `clig`: single (formats 1 and 2),
  multiple and ligature substitutions, Extension lookups resolved.
- `GPOS` features `kern`, `mark`, `mkmk`: pair adjustment (formats 1 and 2),
  mark-to-base and mark-to-mark attachment, honouring `IGNORE_MARKS` with `GDEF` glyph classes.
- Legacy `kern` table (version 0, format 0) when `GPOS` has no kerning.
- Script selection: default language of `latn`, `cyrl`, `grek` and `DFLT`.

**Rasterization**
- Exact-area anti-aliasing for non-zero fill (signed-area accumulation, as in
  font-rs / stb_truetype v2); quadratic and cubic curves are adaptively flattened.
- Sub-pixel horizontal positioning through the `x_shift` argument.

**System font indexing**
- `scan_faces` reads family/subfamily, weight, stretch, italic, monospace and
  outline availability through a positioned reader, touching only the table
  directory and the `name`, `OS/2`, `head` and `post` tables.
- `cmap_coverage` turns a `cmap` table into code point ranges for fallback selection.

## Design

| File | Role |
|------|------|
| [src/lib.rs](src/lib.rs) | `Font` (owns the sfnt bytes, table offsets found once at load), `cmap` lookup, `glyf` simple/composite outlines via an affine `Transform`, metrics, `Point`/`Segment`/`VMetrics`/`FontError`. |
| [src/woff.rs](src/woff.rs) | `decode`: WOFF/WOFF2 to sfnt; rebuilds `glyf`/`loca` (triplet-encoded points) and `hmtx` (from glyph x-mins). |
| [src/cff.rs](src/cff.rs) | CFF INDEX/DICT parsing and a Type 2 charstring interpreter producing `Segment::Cubic`. |
| [src/shape.rs](src/shape.rs) | `Layout` (GSUB/GPOS lookups collected at load time), coverage/class-def lookup, substitution and positioning passes, `ShapedGlyph`. |
| [src/compose.rs](src/compose.rs) | Canonical composition pairs generated from the Unicode character database. |
| [src/raster.rs](src/raster.rs) | `rasterize` and the area `Accumulator`; returns an 8-bit `GlyphBitmap`. |
| [src/names.rs](src/names.rs) | `FaceInfo`, `scan_faces`, `cmap_coverage`, style/name parsing. |

Data flow: bytes -> `woff::decode` (if wrapped) -> `Font::from_collection` locates
tables, picks a cmap and builds `shape::Layout` -> `Font::shape(text, px)` gives
`ShapedGlyph { glyph, cluster, x_advance, x_offset, y_offset }` -> `Font::outline`
gives `Segment`s in font units (y up) -> `Font::rasterize(glyph, px, x_shift)` gives
a coverage mask drawn at `(pen_x + left, baseline_y - top)`.

Notes:
- Parsing is zero-copy over the font's `Vec<u8>`: everything is read through
  bounds-checked `rd_u16`/`rd_i16`/`rd_u32` returning `Option`, so damaged input
  yields blank glyphs or a `FontError` rather than a panic.
- Hostile-input limits: composite nesting depth 8 and 100,000 segments per
  outline, 16 Mpx per bitmap, 4096 lookups, 65,536 glyphs per shaped run, size
  caps on decompressed web fonts.
- Mark attachments are resolved after all advances are final, so kerning between
  bases does not displace their marks.
- `scan_faces` never loads whole files, so indexing hundreds of system fonts stays cheap.

## Status

| Area | State |
|------|-------|
| TrueType / CFF outlines, cmap, metrics | Solid |
| WOFF 1.0 / WOFF2 | Solid; WOFF2 collections are rejected (`Unsupported`) |
| Latin/Greek/Cyrillic shaping (ligatures, kerning, marks) | Solid for common fonts |
| Composite glyphs | Partial: point-matching placement (args as point numbers) is ignored |
| GSUB | Partial: no contextual / chaining contextual substitutions, no alternate (type 3) or reverse lookups |
| GPOS | Partial: only pair, mark-to-base and mark-to-mark; no single, cursive, mark-to-ligature or contextual positioning |
| Variable fonts | Default instance only |
| Missing | Hinting, CFF2 (rejected), colour and bitmap glyphs (`COLR`, `CBDT`, `sbix`, `SVG `, `EBDT` load but draw blank), cmap format 14 (variation sequences), bidi and complex-script shaping (Arabic joining, Indic), vertical metrics/layout, `OS/2`/feature-driven script/language selection beyond the defaults |

## Testing

17 `#[test]` functions: 11 integration tests in [tests/fonts.rs](tests/fonts.rs)
and 6 unit tests (`lib.rs`, `shape.rs`, `raster.rs`, `compose.rs`). They use a
small subset font in [tests/data](tests/data) as `.ttf`, `.woff` and `.woff2`
(including a transformed-`hmtx` WOFF2) and cover GPOS kerning, the `fi`
ligature, combining-mark composition/attachment, invisible characters, WOFF/WOFF2
round trips against the plain font, CFF outlines, the legacy `kern` table,
coverage/class-def lookups, and raster coverage. Tests needing system fonts
(e.g. under `/usr/share/fonts`) skip themselves when the font is absent. A
fuzz-style test truncates and randomly mutates every fixture and asserts that
loading, scanning, shaping and rasterizing never panic.

```sh
cargo test -p slop_font
```

## Debugging

- `SLOP_DEBUG_FONTS=1` (read in `crates/slopbrowse/src/main.rs`) prints, for each
  downloaded `@font-face` font, whether it loaded or the `FontError` that made
  `slop_font` reject it.
