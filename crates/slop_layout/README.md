# slop_layout

Box tree construction, layout and display-list generation for SlopBrowse.
It sits after styling in the pipeline: **fetch -> HTML parse (`slop_html`) ->
CSS parse (`slop_css`) -> style (`slop_style`) -> layout (`slop_layout`) ->
paint**, with JS running alongside and mutating the DOM between layouts. The
crate takes a `Document`, its `StyleMap`, a `FontLibrary` (from `slop_gfx`)
and the viewport, builds a box tree, lays it out in CSS pixels and returns a
flat, paint-ordered list of `DisplayItem`s plus hit-test regions for links and
element boxes. Inline `<svg>` is passed through as an item drawn by `slop_svg`.

## Features

**Box tree** (CSS 2.1 §9.2)
- Block containers holding either child blocks or an inline run, with anonymous block boxes; floats and absolutely positioned boxes stay where they occur and are taken out of flow during layout.
- `::before` / `::after` boxes (inline or block-level).
- List markers: disc, circle, square, disclosure open/closed, decimal, lower/upper alpha and roman, custom string markers; `<ol start>`, `<ol reversed>`, `<li value>`.
- Replaced elements: images (natural size from loaded resources, `width`/`height` attributes, `aspect-ratio`, `object-fit: cover` crop), form controls (text fields with placeholder/focus caret, textarea, checkbox/radio, buttons, colour swatches, date/time fields in en-US form with format hints, `<select>` drop-downs and list boxes for `multiple`/`size` with optgroups and selected rows) with their outlines, `<progress>`/`<meter>`/range as gauges, inline `<svg>`, grey placeholders for video/iframe/undecodable images.
- DOM nesting deeper than 200 levels is ignored to bound recursion.

**Block layout** (CSS 2.1 §8.3.1, §9.4.1, §10.3, §10.6)
- Margin collapsing (parent/child, siblings, empty blocks), auto margins, min/max sizes, `box-sizing`, `aspect-ratio`.
- Floats and `clear` (§9.5); block formatting contexts; shrink-to-fit widths.
- Positioning (§9.3, §10.3.7, §10.6.4): relative, absolute, fixed (laid out against the viewport into a separate list), `position: sticky`.
- `z-index` stacking contexts resolved into paint order (Appendix E, simplified): own background, negative layers, in-flow content, positive layers, ties in document order.
- Multi-column (`column-count`, `column-width`, `column-gap`): content laid out in one column and then balanced across columns.
- `overflow` clipping (including clipping positioned descendants), `clip-path: inset()`, `opacity`, `visibility`, `transform` (2D matrix) and `filter` (colour matrix) carried on layers.
- Backgrounds: colour, image layers, gradients, `border-radius`, `box-shadow`, `outline`; root/body background propagates to the canvas.
- `mask-image` on block containers (including inline-blocks, flex and grid items): the background colour and image layers paint only through the mask tiles' alpha (`MaskFill` on the `Backgrounds` item; mask layers positioned against the border box). Content and text are not masked; inline and replaced boxes with a mask paint no background.

**Inline layout** (CSS 2.1 §9.4.2, §10.8)
- Line boxes that flow around floats; `white-space` modes (collapse, preserve newlines, nowrap, tabs as 8 spaces).
- Break opportunities at spaces, U+200B and soft hyphens (shown as `-` when broken).
- `text-align`, `text-indent`, `letter-spacing`, `text-transform`, `vertical-align` (baseline, keywords, raise by length), text decorations, `text-shadow`.
- Inline-block / inline-flex / inline-grid boxes, backgrounds and borders on inline elements.
- `text-overflow: ellipsis` on clipping blocks, `line-clamp`.

**Tables** (CSS 2.1 §17, automatic layout "as browsers do it")
- Automatic and `table-layout: fixed` column widths, percentage and `<col>` widths, colspan/rowspan slot assignment.
- `thead`/`tfoot` reordering, row and row-group backgrounds, `border-spacing` (one or two values), baseline-aligned cells, table height stretching rows.
- `border-collapse: collapse` with conflict resolution between table, group, row and cell borders; `caption-side`.

**Flexbox** (CSS Flexbox level 1, simplified) — [src/flex.rs](src/flex.rs)
- Rows and columns in both directions, `flex-wrap` incl. `wrap-reverse`, `order`, grow/shrink with freezing at min/max limits, `flex-basis`, auto margins, `justify-content`, `align-items`/`align-self` (incl. baseline), `align-content`, gaps, definite sizes for stretched items.

**Grid** (CSS Grid level 1, simplified) — [src/grid.rs](src/grid.rs)
- Tracks with lengths, percentages, `fr`, `auto`, `min-content`/`max-content`, `minmax()`, `fit-content()`, `repeat()` incl. `auto-fill`/`auto-fit`; implicit tracks.
- Placement by line number, span, named line and named area; sparse and dense auto-placement in row or column flow.
- `justify-content`/`align-content` track distribution, item alignment including baselines, percentage gaps resolved per axis.

## Design

| File | Role |
|------|------|
| [src/lib.rs](src/lib.rs) | Public API: `layout`, `layout_with`, `Viewport`, `Resources`, `LayoutResult`, `DisplayItem`, `Transform`, `LinkArea`; the `Engine` state; layer resolution; hit testing. |
| [src/boxes.rs](src/boxes.rs) | `Builder` turns styled DOM nodes into a `BlockBox` tree (`Kind`: Block, Flex, Grid, Table, Row, Cell; `Content`: child blocks or an inline `Item` run). |
| [src/block.rs](src/block.rs) | `layout_block`: normal flow, margin collapsing, floats, absolute/fixed boxes, multicol. |
| [src/inline.rs](src/inline.rs) | Splits inline items into pieces (words, spaces, atomics), resolves their bidi levels, breaks lines, reorders each line, emits text/decoration items. |
| [src/bidi.rs](src/bidi.rs) | The Unicode Bidirectional Algorithm (UAX #9): character classes, embedding levels, line reordering (L2) and mirroring. |
| [src/table.rs](src/table.rs) | Intrinsic (min/max-content) widths for all box kinds, table column sizing, rows, collapsed borders. |
| [src/flex.rs](src/flex.rs) / [src/grid.rs](src/grid.rs) | Flex and grid formatting contexts. |
| [src/tests.rs](src/tests.rs) | End-to-end tests rendering HTML+CSS snippets. |

Data flow: `layout_with` builds the box tree, determines the canvas background,
then runs `Engine::layout_block` on the root. The engine appends
`DisplayItem`s, `LinkArea`s and element boxes to flat vectors as it goes.
Notable techniques:

- **Emit then move.** A `Mark` snapshots how many items/links/boxes have been
  emitted; when a box's final position is only known later (collapsed margins,
  table rows, flex/grid items, column balancing) its range is translated in
  place with `DisplayItem::translate` instead of being laid out again.
- **Deferred absolutes.** Absolutely positioned boxes are queued (`Pending`)
  with their static position and laid out once their containing block's size
  is known; fixed boxes are laid out last against the viewport into
  `LayoutResult::fixed`.
- **Layer markers.** Positioned boxes are bracketed by `PushLayer`/`PopLayer`
  during layout; `resolve_layers` reorders them into stacking-context paint
  order and re-applies enclosing clips, so painters never see layer markers.
- **Intrinsic size cache.** Min/max-content widths are memoised per box
  (`intrinsic_cache`), avoiding exponential work in nested shrink-to-fit,
  table, flex and grid sizing.
- **Text cache** ([src/measure.rs](src/measure.rs)). Each pass keeps face keys
  (by `font-family` list address), word widths (by face and size), character
  advances and vertical metrics in fast-hashed maps, so repeated words, line
  metrics and the second measurement by intrinsic sizing skip the font library.
- **Cheap pieces.** Words are `Cow` slices of the box tree's text, owned only
  after `text-transform` or when a soft hyphen / zero-width space was dropped;
  anonymous block styles are made only when an inline run needs wrapping.
- **Collapsed borders** are resolved without per-cell allocations, and look-alike
  cells with the same resolved borders share one style.
- Per-BFC float lists, and a sticky stack that resolves each sticky box's
  limit at its parent's bottom edge.

`LayoutResult` also offers `link_at`, `element_at` (and `_viewport`
variants that consult fixed content first) and `text()`, which reconstructs
the page text in reading order from the display list.

## Status

| Area | State |
|------|-------|
| Block flow, floats, positioning, stacking order | Solid, well tested |
| Tables (auto/fixed, spans, collapsed borders) | Solid |
| Flexbox, grid | Good coverage of level 1; both described as "simplified" in source (e.g. grid track sizing algorithm §11 is simplified) |
| Multicol, sticky, line-clamp, transforms, filters | Basic implementations |
| Text | Width measured per word via `slop_gfx`; no shaping, kerning or font fallback logic here |
| Bidi / right-to-left | UAX #9 levels (explicit embeddings, isolates, overrides, bracket pairs) and L1/L2 reordering per line; `direction` drives `text-align: start/end`, text-indent, list markers, over-constrained margins, flex rows, grid columns and table columns |

Known limitations / missing (no code paths exist for these):
- No vertical `writing-mode`. Bidi is applied per block container and line,
  but the bidi class table is a compact approximation outside Latin, Hebrew
  and Arabic, Arabic letters are not joined (shaping is missing), and
  `text-overflow: ellipsis`, `line-clamp` and selection/find-in-page
  highlighting still assume left-to-right lines. Inline padding/borders of
  an element split by reordering are drawn around its whole extent on the
  line. Absolutely positioned boxes in right-to-left containers use the
  left-to-right static position.
- Line breaking only at whitespace, U+200B and soft hyphens — no UAX #14, no `word-break`/`overflow-wrap`, no automatic hyphenation.
- No fragmentation (pagination, column breaks inside boxes).
- Blurred text shadows are approximated by a fainter copy rather than a real blur.
- `layout()` assumes an 800px-tall viewport; use `layout_with` for the real height.

## Testing

80 `#[test]` functions: 45 end-to-end tests in [src/tests.rs](src/tests.rs)
64 `#[test]` functions: 38 end-to-end tests in [src/tests.rs](src/tests.rs)
(parse HTML with `slop_html`, style it with `slop_css`/`slop_style`, lay out
and assert on display items), 15 table tests in [src/table.rs](src/table.rs),
6 grid unit tests (track sizing, placement, line resolution) in
[src/grid.rs](src/grid.rs), 5 bidi algorithm tests (classes, levels,
reordering, explicit controls) in [src/bidi.rs](src/bidi.rs), and one each in
`flex.rs` and `boxes.rs`.
[src/grid.rs](src/grid.rs), and one each in `flex.rs`, `boxes.rs`, `inline.rs`
(word slicing) and `measure.rs` (the text cache agrees with the font library).
Tests that depend on text metrics return early when no system font is
available. There is no external conformance suite (e.g. WPT) wired up for this
crate.

```sh
cargo test -p slop_layout
```

## Debugging

- `SLOP_DEBUG_LAYOUT=1` prints every block box to stderr as it is laid out.
- `SLOP_DEBUG_INTRINSIC=1` (only together with `SLOP_DEBUG_LAYOUT`) also prints
  each box's computed min-content/max-content widths.
