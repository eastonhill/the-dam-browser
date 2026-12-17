# slop_svg

SVG rendering for SlopBrowse, written from scratch. It takes an `<svg>` element from a
`slop_html::Document` (inline SVG in a page, or a standalone `.svg` file parsed with the
HTML parser's foreign-content rules) and rasterizes it into an RGBA `slop_image::Image`.
In the browser pipeline (fetch -> HTML parse -> CSS parse -> style -> layout -> paint, with
JS alongside) it lives at the **paint** end: `slop_layout` asks it for an inline `<svg>`'s
natural size, and the `slopbrowse` view calls `render` (with the page's rules, gathered once per paint as `PageRules`,
`currentColor` and custom properties) and caches the bitmap. `render_with_links` also
returns the areas `<a href>` elements drew, for hit testing. It also exports the crate's
anti-aliased rasterizer as rounded-rect coverage helpers, which the view uses for
`border-radius` backgrounds, borders, box shadows and clipping, and its geometry
(`slop_svg::path`: path data, flattening, dashing, stroking, the rasterizer and
system-font text outlines) for the browser's `<canvas>` 2D context.

## Features

**Document and structure** (SVG 2)
- `<svg>` roots and nested viewports: `width`/`height`, `viewBox`, `preserveAspectRatio`
  (all alignments, `meet`/`slice`/`none`), `overflow` clipping of nested viewports.
- `<g>`, `<use>` and `<symbol>`, `display: none`, `visibility`.
- `<a>`: drawn like `<g>`; `render_with_links` reports each link's `href`, `target` and the
  pixel rectangle its contents drew (mask and pattern contents excluded).
- Conditional processing (SVG 2, 5.8): `<switch>` renders its first child whose conditions
  hold; `systemLanguage` (matched against a fixed `en-US`/`en` user language, prefix rule),
  `requiredExtensions` (always false: we implement none) and `requiredFeatures` (true, except
  `#Extensibility`, so draw.io-style `<foreignObject>` labels fall back to their `<text>`)
  also hide elements outside a `<switch>`. `<foreignObject>` children are skipped.
- Natural size from `width`/`height`/`viewBox`, defaulting to 300x150.

**Shapes and paths**
- `rect` (with `rx`/`ry`), `circle`, `ellipse`, `line`, `polyline`, `polygon`, `path`.
- Full path data grammar (SVG 2, 9.3) including elliptical arcs and `pathLength`.
- Lengths in px, %, pt, pc, in, cm, mm, em/ex (em/ex use a fixed 16px font size).

**Painting**
- Fill and stroke with `fill-rule` (nonzero/evenodd), opacities, `stroke-width`,
  `stroke-linejoin`, `stroke-linecap`, `stroke-miterlimit`, `stroke-dasharray`/`-dashoffset`.
- `paint-order`, `vector-effect: non-scaling-stroke`.
- Paint servers: `linearGradient` and `radialGradient` (`gradientUnits`, `gradientTransform`,
  `spreadMethod` pad/reflect/repeat, focal points, `href` inheritance chains), `pattern`
  (`patternUnits`, `patternContentUnits`, `patternTransform`, `href`), fallback colours in `url(#id) color`.
- Markers (`marker-start`/`-mid`/`-end`, `markerUnits`) on path, line, polyline and polygon.
- Group `opacity` via offscreen premultiplied layers.

**Clipping, masking and filters**
- `clipPath` (`clipPathUnits`, `clip-rule`), `mask` (luminance or `mask-type: alpha`,
  `maskUnits`, `maskContentUnits`) per CSS Masking 1.
- `<filter>` (Filter Effects 1): feGaussianBlur, feOffset, feFlood, feComposite (incl.
  `arithmetic`), feMerge, feBlend, feColorMatrix, feDropShadow, feComponentTransfer
  (identity/table/discrete/linear/gamma), feMorphology (erode/dilate, O(1) per pixel),
  feConvolveMatrix (`order`, `divisor`, `bias`, `target*`, `edgeMode`, `preserveAlpha`),
  feDisplacementMap, feTile, feTurbulence (the spec's reference noise, `fractalNoise`,
  `stitchTiles`), feDiffuseLighting and feSpecularLighting with feDistantLight,
  fePointLight and feSpotLight (`lighting-color`). Named `result`/`in` inputs,
  SourceGraphic/SourceAlpha, primitive subregions (`x`/`y`/`width`/`height`, defaulting to
  the union of the inputs' as specified; feTile repeats its input's subregion) and
  `color-interpolation-filters` (linearRGB by default, sRGB on request).
- CSS filter functions (in sRGB): blur, drop-shadow, opacity, brightness, contrast,
  grayscale, sepia, saturate, invert, hue-rotate. Order is filter, then clip, mask and
  opacity (Filter Effects 1, 4).

**Text** (SVG 2, chapter 11)
- `<text>`, `<tspan>`, `<textPath>`; per-character `x`/`y`/`dx`/`dy` lists, `text-anchor`,
  `dominant-baseline`/`alignment-baseline` (alphabetic, middle, top, bottom groups),
  `letter-spacing`, `white-space: normal` collapsing. Glyphs become paths, so text takes
  gradients, patterns, strokes and clipping like any shape.

**Animation** ([src/animate.rs](src/animate.rs))
- We draw one still image, so animations show the state they leave behind: CSS animations
  with `animation-fill-mode: forwards`/`both` and a finite iteration count keep their final
  keyframe (respecting `animation-direction`); SMIL `<set>` without a duration, and `<set>`,
  `<animate>`, `<animateColor>`, `<animateTransform>` with `fill="freeze"` and finite timing,
  keep their final value on presentation properties. Infinite, non-filling and event-started
  animations are ignored (the element shows as styled). `@keyframes` never break styling.

**Images, transforms and styling**
- `<image>` from `data:` URLs (base64 or percent-encoded), raster (via `slop_image`) or
  nested SVG, fitted with `preserveAspectRatio`.
- `transform` attribute and CSS transforms with `transform-origin` and `transform-box`.
- Cascade: presentation attributes < matching rules (page sheets, then the SVG's own
  `<style>` elements, sorted by specificity; `@media` for screen, `@layer`/groups walked)
  < `style` attribute < `!important`. `var()` substitution through the embedder's callback,
  `currentColor`.

## Design

| File | Role |
| --- | --- |
| [src/lib.rs](src/lib.rs) | Public API (`Svg`, `render`, `natural_size`, `Options`, `sniff`, rounded-rect coverage), the cascade (`Renderer::specified`/`compute`), the element walker, shapes, `<use>`, viewports, images, gradients, patterns, markers, clip/mask coverage, compositing. |
| [src/geom.rs](src/geom.rs) | `Point`, affine `Transform`, number/transform/path-data parsers, arc-to-Bezier conversion, curve flattening to `Polyline`s, dashing, and stroking polylines into polygons (joins, caps). |
| [src/raster.rs](src/raster.rs) | `Mask`: anti-aliased polygon rasterizer with exact area coverage (signed-area accumulation per cell, then a running row sum); nonzero and even-odd rules. |
| [src/text.rs](src/text.rs) | Font style computation, text layout along `x`/`y` lists or a `<textPath>`, glyph outlines from `slop_font` turned into path segments. |
| [src/filter.rs](src/filter.rs) | Parses `filter` values (element reference or CSS functions) into `Op`s and runs them on premultiplied f32 images, tracking each result's subregion and colour space. |
| [src/animate.rs](src/animate.rs) | `@keyframes` collection and the end values of finished CSS animations and SMIL animations, folded into the cascade above normal declarations. |

Data flow: `render` computes the root viewport transform (`fit`), builds a `Renderer`
(id map, collected style rules), then walks the tree. Each element gets its specified
values, a computed `Style` inherited from its parent, and an accumulated CTM. Geometry is
built as `Seg`s, flattened with a tolerance scaled by the CTM (`0.2 / scale`), stroked
(if needed) into polygons, transformed to device space and rasterized into a coverage
`Mask`. Paint (solid colour, gradient sample or pattern tile) is composited source-over
into the top premultiplied RGBA layer. Elements with opacity < 1, a clip path, a mask or
a filter push a fresh layer; on exit the layer is filtered, multiplied by clip/mask
coverage and opacity, and composited down. Each layer keeps a dirty rectangle (what was
drawn into it), so compositing, coverage and CSS filters only visit those pixels, and
finished layers are cleared there and reused rather than reallocated. `finish`
un-premultiplies to 8-bit RGBA.

Notable details:
- Gaussian blur is three box blurs per axis (with the spec's even-size offsets), O(n) per
  pixel regardless of radius, radius capped at 500.
- Reference cycles (clip paths, masks, patterns, gradient `href` chains, `<use>`) are
  broken with an "active" stack and depth limits (`MAX_DEPTH = 64`); a `<use>` of itself, an
  ancestor or a target already being drawn draws nothing.
- Every render has a work budget (`WORK_BUDGET`: element visits plus pixels filled and
  composited, roughly ten seconds of work), so "billion laughs" `<use>` fan-out and huge
  overdraw stop drawing instead of hanging. Nested SVG images render at most 4M pixels.
- Output is capped at 16M pixels (`MAX_PIXELS`); larger requests return a 1x1 image.
- System fonts (regular, bold, monospace) are loaded once through `slop_gfx` and cached
  in a `OnceLock`.

## Status

| Area | State |
| --- | --- |
| Shapes, paths, strokes, dashes, transforms, viewports | Solid |
| Gradients, patterns, markers, clip paths, masks | Solid for common use |
| Styling | Partial: only SVG-relevant properties are read (a fixed list); no `inherit`/`initial` beyond ignoring `inherit`; media queries evaluated against a fixed 1100x756 screen |
| Filters | Good: every primitive but feImage (passes its input through); lighting normals use clamped samples at the region edges instead of the spec's edge kernels; `kernelUnitLength` is ignored (kernels work on device pixels) |
| Text | Partial: three system fonts only (no web fonts or family matching), approximate baselines, no `textLength`, no bidi or vertical text; without an installed font text draws nothing |
| `<switch>`, conditional attributes | Solid; the user language is fixed (`en-US`) |
| Animations | End state of finished CSS/SMIL animations on presentation properties; SMIL on geometry attributes (`x`, `d`, ...) and `by`/`additive` values other than `animateTransform` sums are ignored |
| Robustness | Fuzzed: mutated fixtures never panic or hang (`tests/fuzz.rs`) |
| Speed | 1500 mixed shapes at 1024x1024 in under 100 ms optimized (was over 1 s before layer reuse) (`tests/bench.rs`); patterns are re-rendered per painted shape, gradients are sampled per pixel |

Not supported (by design or not yet): external `<image>` and `<use>` references (only
`data:` URLs and same-document `#id`s), `<foreignObject>`, feImage, vertical text, running
(time-varying) animation, and scripting/DOM interaction with the rendered image (links are
reported, but the embedder must hit-test them). `em`/`ex` lengths on geometry use a
fixed 16px font size.

## Testing

27 `#[test]` functions: 20 in [src/lib.rs](src/lib.rs) render small SVG snippets and check
pixels (shapes, `<use>`/symbols/gradients, dashes, gradient spread and focal points,
clip paths and masks, patterns, markers, text with tspans and textPath, paint order and
non-scaling strokes, CSS transforms, viewport overflow, filters and the newer primitives,
`data:` images, inline SVG in HTML with `currentColor`, `<switch>`, `<use>` cycles and
fan-out, animation end states, link regions, many layers on a large canvas); 4 in
[src/geom.rs](src/geom.rs) cover path syntax, transforms, dashing and arc flattening; 1 in
[src/raster.rs](src/raster.rs) covers coverage and fill rules. Text tests skip their
assertions when no system font is installed. [tests/fuzz.rs](tests/fuzz.rs) renders
hundreds of deterministically mutated documents (deleted and duplicated spans, nasty
numbers and attribute values, truncation) and fails on any panic or a render over 10 s;
[tests/bench.rs](tests/bench.rs) is an ignored timing benchmark. There is no external
conformance suite (such as the resvg or WPT SVG tests) wired in.

```sh
cargo test -p slop_svg
SLOP_SVG_FUZZ_ROUNDS=5000 SLOP_SVG_FUZZ_SEED=7 cargo test -p slop_svg --test fuzz   # longer fuzzing
cargo test -p slop_svg --test bench -- --ignored --nocapture                        # timings
```

## Debugging

No `SLOP_*` environment variables affect rendering (`SLOP_SVG_FUZZ_ROUNDS` and
`SLOP_SVG_FUZZ_SEED` only steer the fuzz test). To inspect output, load a
page that uses the SVG: images that `slop_image` cannot decode are checked with `sniff`
and, if they are SVG, rendered at their natural size (clamped to 4096 px) by the view;
inline `<svg>` is rendered per element and cached. The pixel tests in `src/lib.rs` show
how to render a snippet with `Svg::parse(..).render(w, h)` and probe pixels.
