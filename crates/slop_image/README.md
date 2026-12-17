# slop_image

Raster image decoding for SlopBrowse, written from scratch. `slop_image` takes
the bytes of an image resource (fetched for `<img>`, CSS `background-image`,
SVG `<image>` and so on), sniffs the format from its first bytes and decodes it
to 8-bit straight-alpha RGBA. It sits beside the main pipeline (fetch -> HTML
parse -> CSS parse -> style -> layout -> paint, with JS alongside): the browser
crate decodes images after fetching them, layout uses their intrinsic size, and
paint draws them, scaled with `Image::resize`. Its only dependency is
[`slop_deflate`](../slop_deflate) (zlib for PNG). Users: `slopbrowse`
(`view.rs`, `gradient.rs`) and `slop_svg`.

```rust
let image = slop_image::decode(&bytes)?;          // Image { width, height, rgba }
let thumb = image.resize(image.width / 2, image.height / 2);
let sharp = image.resize_with(320, 200, slop_image::ResizeFilter::Lanczos3);
```

## Features

**Format detection** — `sniff()` recognises PNG, JPEG, GIF87a/89a, RIFF/WebP,
BMP (by header size 12/40/52/56/64/108/124), ICO/CUR (no magic number, so
reserved fields and counts are checked), TIFF and BigTIFF, JPEG XL (bare
codestream or container) and ISOBMFF `ftyp` brands for AVIF (`avif`,
`avis`) and HEIF/HEIC.

**TIFF** ([src/tiff.rs](src/tiff.rs); TIFF 6.0, BigTIFF, Adobe technical
notes) — strips and tiles, chunky and planar; none, PackBits, LZW,
Deflate, JPEG (new style with `JPEGTables`, old style with its interchange
pointer), CCITT RLE / G3 / G4; predictors 2 and 3; 1–32-bit integers and
16/24/32/64-bit floats; WhiteIsZero, BlackIsZero, RGB, palette, CMYK, YCbCr,
CIELab/ICCLab; alpha (associated or not); orientation; ICC. First page only.

**AVIF / HEIC** ([src/heif.rs](src/heif.rs), [src/av1](src/av1),
[src/hevc](src/hevc), [src/yuv.rs](src/yuv.rs)) — the HEIF container
(ISO/IEC 23008-12): `iloc` v0–2, `idat`, grids decoded on up to 8 threads,
`iden`, `iovl`, alpha auxiliary items and `prem`, `irot`/`imir`/`clap`,
`colr` nclx and ICC. AV1 intra decoding from the AV1 specification (every
intra tool, all transforms, loop filter, CDEF, loop restoration,
super-resolution, film grain; 8–12 bits, 4:0:0–4:4:4), bit-exact with dav1d
on 25 vectors. HEVC intra decoding from H.265 (slices, WPP, tiles, scaling
lists, range extensions, deblocking, SAO; 8–16 bits, 4:0:0–4:4:4),
bit-exact with FFmpeg on 28 x265 streams. YUV to RGB with every H.273
matrix, limited/full range, linear chroma upsampling; PQ and HLG tone-mapped.

**JPEG XL** ([src/jxl](src/jxl); ISO/IEC 18181-1/-2) — codestream and
container; Modular (MA trees, all predictors, RCT, palette, squeeze) and
VarDCT (all 27 transforms, custom quant tables, chroma from luma, Gaborish,
EPF, patches), recompressed JPEGs (YCbCr, 4:2:0/4:2:2), animation, 16-bit
and float samples. Lossless matches libjxl exactly, lossy within 1.

**PNG** (ISO/IEC 15948, PNG 3rd edition)
- All colour types and bit depths (1/2/4/8/16), palettes, `tRNS` transparency.
- 16-bit samples are rounded to 8 bits (as libpng's `png_set_scale_16`), and
  colour-converted from the full 16-bit value.
- Colour spaces: `cICP` (Display P3; sRGB/BT.709 as is), `iCCP`, `sRGB`,
  `cHRM` + `gAMA`, in the PNG 3rd edition's order of precedence.
- All five scanline filters including Paeth (section 9.2); Adam7 interlacing.
- Animated PNG: the default image.
- CRCs are deliberately not checked (zlib has its own check).

**JPEG** (ITU-T T.81, JFIF / Exif / Adobe wrappers)
- Baseline, extended sequential and progressive DCT, Huffman or arithmetic
  coded, 8-bit; lossless (SOF3) at 2 to 16 bits.
- Greyscale, YCbCr, RGB, CMYK and YCCK (Adobe APP14 transform, inverted CMYK).
- Any chroma subsampling; restart intervals with resynchronisation after
  damage, following libjpeg's `jpeg_resync_to_restart`: a missing RSTn
  costs only its intervals (no shift of the rest), stale or duplicated
  markers are skipped, fill bytes allowed, and an interval whose data runs
  into its marker early loses only itself.
- ICC profiles from APP2 `ICC_PROFILE` segments (several pieces joined).
- Exif orientation applied.

**GIF** (GIF89a) — first frame, graphic control extension transparency,
interlaced rows (appendix E), variable-code-size LZW (appendix F).

**BMP / ICO / CUR** — BITMAPCOREHEADER, BITMAPINFOHEADER and V2–V5 headers,
bit-field colour masks, palettes, RLE4/RLE8. Icons pick the largest (then
deepest) entry, which may be an embedded PNG or a headerless DIB with its
1-bit AND mask.

**WebP** (RFC 9649 container)
- Lossy VP8 key frames (RFC 6386): boolean decoder, segmentation, token
  partitions, intra prediction, WHT/DCT, simple and normal loop filters.
- Lossless VP8L: prefix codes, colour cache, meta prefix codes, predictor /
  colour / subtract-green / colour-indexing transforms.
- `ALPH` alpha plane (raw or VP8L-compressed, with left/above/gradient filter).
- Extended (`VP8X`) files; first frame of an animation on a transparent canvas.
- `ICCP` colour profiles.
- A VP8 frame whose data runs out stops at that macroblock row (the rest
  transparent) instead of decoding the remainder from zeros.

**Colour management** ([src/colour.rs](src/colour.rs),
[src/colour/lut.rs](src/colour/lut.rs)) — everything is shown on an sRGB
display, so other colour spaces are converted: ICC v2/v4 matrix/TRC
profiles (RGB or grey; `curv` gamma or table, all five `para` function
types) through the D50 PCS; LUT-based profiles (`lut8`, `lut16`,
`lutAtoB`; XYZ or Lab PCS; RGB, grey and CMYK, `A2B0` then `A2B1`) sampled
once into a 3D/4D table, within 1 level of littleCMS exactly and 2–4 levels
in the 8-bit fast path; PNG `cHRM` chromaticities (Bradford-
adapted) and the Display P3 code point. Profiles that are sRGB in all but
name are detected and cost nothing. 8-bit input uses per-channel lookup
tables (exact when the matrix is the identity), 16-bit input interpolated
4096-entry tables; linear light is encoded through a shared 16384-entry
table.

**Resampling** ([src/resize.rs](src/resize.rs)) — separable and alpha-weighted
(transparent pixels do not bleed colour). `resize` averages areas when
shrinking and interpolates bilinearly when enlarging; `resize_with` takes a
`ResizeFilter`: `Box` (area average), `Bilinear` (a tent widened when
shrinking), `Lanczos3` (windowed sinc, stretched by the scale factor, edge
taps renormalised, ringing clamped) or `Auto`.

**Safety limits** — `MAX_DIMENSION` = 16384 per side, `MAX_PIXELS` = 100 M
pixels (decompression bombs give `ImageError::BadDimensions`).

## Design

| File | Role |
| --- | --- |
| [src/lib.rs](src/lib.rs) | `Image`, `Format`, `ImageError`, `sniff`, `decode`, size checks, byte readers |
| [src/png.rs](src/png.rs) | Chunk walk, `IHDR` validation (table 11.1), unfiltering, row expansion (8- and 16-bit), Adam7, colour chunks |
| [src/colour.rs](src/colour.rs) | ICC parsing (header, tag table, `XYZ `/`curv`/`para`), chromaticity matrices, `Transform` to sRGB |
| [src/jpeg.rs](src/jpeg.rs) | Marker parser, Huffman/bit reader, sequential + progressive scans, IDCT, upsampling, colour conversion, Exif |
| [src/gif.rs](src/gif.rs) | Screen/image descriptors, extensions, LZW |
| [src/bmp.rs](src/bmp.rs) | DIB decoder shared by BMP and ICO/CUR, RLE |
| [src/webp.rs](src/webp.rs) | RIFF chunk iterator, `VP8X`/`ANMF`/`ALPH` handling |
| [src/webp/vp8.rs](src/webp/vp8.rs) | Lossy VP8 key-frame decoder |
| [src/webp/vp8l.rs](src/webp/vp8l.rs) | Lossless VP8L decoder (also used for compressed alpha) |
| [src/resize.rs](src/resize.rs) | `Image::resize`, `Image::resize_with`, `ResizeFilter` |

Data flow: `decode` -> `sniff` -> per-format `decode` -> `Image::blank` /
`check_size` validates dimensions before any allocation -> RGBA buffer.

Notable details:
- **Bit-exact with reference decoders.** The JPEG IDCT is libjpeg's accurate
  integer "islow" (Loeffler-Ligtenberg-Moschytz) and 2x chroma uses libjpeg's
  "fancy" triangle upsampling, so output matches libjpeg-turbo. VP8 follows
  libwebp for edge pixels, rounding and its 9:3:3:1 fancy chroma upsampler.
- **Fast Huffman decoding.** JPEG uses a 9-bit first-level lookup table in
  front of the canonical annex F decode; VP8L uses 8-bit root tables. The
  JPEG bit reader takes up to seven bytes at once when no `FF` is near.
- **Table-driven JPEG colour.** YCbCr to RGB uses libjpeg's per-sample
  tables (same fixed point, same output); the 2x fancy upsampler works on
  output pairs.
- **SIMD-in-a-register.** The VP8 upsampler packs U and V as `u | v << 16` to
  blend both chroma channels at once.
- **Graceful degradation.** PNG inflates with `zlib_decompress_lossy`, so a
  truncated download keeps its decoded top rows (the rest transparent). The
  JPEG bit reader feeds zeros past a marker and stops at end of data, leaving
  the undecoded remainder mid-grey; damage inside a restart interval costs only
  that interval. GIF LZW returns the pixels decoded before the damage.
- **No panics on hostile input.** Bounds-checked reads (`u16le`, `u32be`...),
  wrapping arithmetic in the IDCT, and a cap on VP8L table sizes.

## Status

| Area | State |
| --- | --- |
| PNG, GIF (still), BMP, ICO/CUR | Solid; checked pixel-exact against fixtures |
| JPEG baseline / progressive | Solid; matches libjpeg-turbo within 1 step |
| WebP lossy + lossless + alpha | Solid; matches libwebp |
| Robustness | Truncation, random corruption, structure-aware mutation fuzzing, splices and size bombs covered by tests |
| Animation (GIF, APNG, WebP) | `decode_animation` composites every frame; `decode` gives the first / default frame |
| Colour management | Matrix/TRC and LUT-based ICC (RGB, grey, CMYK; v2 and v4), PNG `cICP`/`cHRM`/`gAMA`; `D2Bx` float tags, Lab or n-colour source profiles and absolute colorimetric missing; PNG `cICP` other than sRGB/P3 ignored |
| 16-bit PNG | Rounded to 8 bits, colour-converted at full precision; output is still 8-bit RGBA |
| Resampling | Box / bilinear / Lanczos-3, gamma-space (not linear light), like browsers |
| Performance | JPEG: a 2400x1600 4:2:0 photo decodes in about 36 ms baseline / 60 ms progressive at opt-level 3 (libjpeg-turbo is several times faster: no SIMD IDCT, no fast AC table) |
| JPEG arithmetic coding, lossless (SOF3) | Supported |
| JPEG hierarchical, 12-bit DCT, CMYK ICC profiles | Supported; arithmetic-coded lossless (SOF11/SOF15) missing |
| TIFF | Supported (first page); see above for what is missing |
| AVIF, HEIC | Still images and grids; sequences show their first frame (no inter frames) |
| JPEG XL | Supported; splines, noise, progressive passes implemented but untested (no encoder at hand makes them) |
| VP8 interframes, other VP8 profiles, future VP8L versions | Missing (`Unsupported`) |
| SVG | Not handled here (SVG lives in `slop_svg`) |
| Output formats | Decode only; no encoders, no streaming/progressive display |

## Testing

69 `#[test]` functions: 23 unit tests in `src/` and integration suites in
`tests/`:

- `src/colour.rs` (13): matrices from chromaticities, sRGB-equivalent
  profiles skipped (parametric and 1024-entry table curves), Display P3 and
  Adobe RGB conversions against double-precision references, grey profiles,
  16-bit precision, damaged profiles, and end-to-end PNG (`iCCP`, `cICP`,
  `cHRM`, precedence, 16-bit), JPEG (two-piece APP2) and WebP (`ICCP`).
- `src/resize.rs` (8): weights sum to one, flat stays flat, checkerboards
  average out, Lanczos sharper than the tent, clamped ringing, no alpha
  bleeding, box enlarging, `Auto` == `resize`.
- `src/jpeg.rs` (2): YCbCr tables against the formula; the bit reader's
  fast and slow paths around stuffed bytes and markers.
- [tests/fixtures.rs](tests/fixtures.rs) (8): decodes every file in
  `tests/data` (59 PNG, 34 JPEG, 28 WebP, 12 BMP, 6 GIF, 3 ICO) and compares
  with the `.rgba` expectation beside it. Fixtures and expectations are made by
  [tests/data/generate.py](tests/data/generate.py) (Pillow; PNG/GIF/some BMP
  hand-built so expected pixels are exact).
- [tests/robust.rs](tests/robust.rs) (10): truncation at ~300 points per fixture (every byte of the first 64), random
  byte corruption, noise after magic numbers, oversized/zero-sized images,
  unsupported variants, partial decode of truncated PNG/JPEG/WebP, JPEG restart
  resync, and resize behaviour.
- [tests/fuzz.rs](tests/fuzz.rs) (3): structure-aware mutations of every
  fixture (run deletion/duplication/swaps, spliced JPEG markers, PNG/RIFF
  chunk types and GIF blocks, bent length fields, truncation), splices of
  same-format fixtures, with a time limit per decode; and the VP8 size-lie
  case it found.
- [tests/jpeg_restart.rs](tests/jpeg_restart.rs) (7): lost intervals,
  stale and duplicated markers, fill bytes, intervals cut short, far-off
  marker numbers, progressive scans.
- Also: [tests/animation.rs](tests/animation.rs), [tests/exif.rs](tests/exif.rs),
  [tests/gif_edges.rs](tests/gif_edges.rs), [tests/png_gamma.rs](tests/png_gamma.rs),
  [tests/jpeg_arithmetic.rs](tests/jpeg_arithmetic.rs), [tests/jpeg_lossless.rs](tests/jpeg_lossless.rs).

```sh
cargo test -p slop_image
```

## Debugging

These environment variables are read by the tests only:

| Variable | Effect |
| --- | --- |
| `SLOP_IMAGE_CORPUS` | Directory of extra images with `.rgba` expectations for `external_corpus` |
| `SLOP_IMAGE_TOLERANCE` | Max per-channel difference allowed for JPEGs in that corpus (default 1) |
| `SLOP_FUZZ_ROUNDS` | Rounds per fixture in `corrupted_files_do_not_panic` (default 500) and `structural_mutations_do_not_panic` (default 150); failures print the seed |
