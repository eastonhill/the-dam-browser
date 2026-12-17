# slop_style

The cascade: computed styles for every element.

`slop_style` takes the DOM from [`slop_html`](../slop_html) and the parsed style sheets from
[`slop_css`](../slop_css), runs the CSS cascade and inheritance, and produces a `ComputedStyle`
for every element plus its `::before` / `::after` pseudo-elements. It sits in the middle of the
SlopBrowse pipeline: fetch -> HTML parse -> CSS parse -> **style** -> layout -> paint, with the JS
engine alongside (it reads styles back through `getComputedStyle`, served by [src/cssom.rs](src/cssom.rs)).
Selector parsing and matching live in `slop_css`; this crate decides which matching declarations
win and turns them into typed values that layout and paint can use directly.

## Features

**Cascade (CSS Cascade 4/5)**
- Origins in order: user-agent sheet ([src/ua.css](src/ua.css)), presentational hints, author
  sheets, `style` attributes, author `!important`, inline `!important`, UA `!important`;
  then specificity, then source order.
- Cascade layers (`@layer`, named, nested, anonymous, statement form), section 6.4.
- `@media` (via `slop_css::media`), `@container` queries and container units (`cq*`), CSS nesting.
- Global keywords `initial`, `inherit`, `unset`; invalid values are dropped at parse time.
- Quirks-mode UA additions (HTML 15.3.2) and `noscript { display: none }` with scripting on (15.3.1).
- Shadow DOM: sheets scoped to their shadow root, `:host`, inheritance along the flat tree (slots).
- Presentational hints for legacy attributes (`bgcolor`, `width`, `align`, ...), HTML "Rendering"
  ([src/hints.rs](src/hints.rs)).

**Values**
- Custom properties and `var()` with fallbacks and cycle detection; `@property` initial values; `env()`
  (safe-area / keyboard insets resolve to `0px`).
- Lengths: absolute, font-relative, viewport (`vw`, `svh`, `dvmin`, ...), container units.
- Math (CSS Values 4): `calc()`, `min/max/clamp`, `round`, `mod/rem`, `abs`, `sign`, `hypot`,
  trig (`sin` ... `atan2`), `pow`, `sqrt`, `exp`, `log`; percentages kept symbolic until layout.
- Colour (CSS Color 4/5, [src/color.rs](src/color.rs)): hex, named, `rgb`, `hsl`, `hwb`, `lab`, `lch`,
  `oklab`, `oklch`, `color()` predefined spaces, `color-mix()` with hue interpolation, relative
  colours (`rgb(from x r g b)`), `currentColor`. Conversion through CIE XYZ, clipped to sRGB.
- Shorthand expansion ([src/props.rs](src/props.rs)): `margin`, `padding`, `border*`, `font`,
  `background`, `flex`, `grid-*`, `animation`, `outline`, logical sides, and more, into ~130 longhands
  (the `LONGHANDS` list; anything else is ignored).
- Backgrounds (CSS Backgrounds 3 / Images 3, [src/background.rs](src/background.rs)): layered
  `background-image` with `url()`, linear and radial gradients (plus `repeating-` forms), position, size, repeat.
- Masks (CSS Masking 1, simplified): `mask-image`, `mask-position`, `mask-size`, `mask-repeat`, the `mask`
  shorthand and their `-webkit-` aliases, computed into layers like backgrounds (`ComputedStyle::mask`);
  mode, composite, clip and origin are not supported (origin is always the border box).
- Grid values (CSS Grid 1, sections 7-8, [src/grid.rs](src/grid.rs)): track lists, `repeat()`
  (including auto-repeat), `minmax()`, named lines, `grid-template-areas`, line placement.

**Other computed properties**: display (with blockification), position/float/clear, box model,
flexbox and alignment, tables, lists and `list-style-type` strings, counters (`counter-reset/set/increment`,
`counter()` in `content`), `quotes`, generated content, `box-shadow`, `text-shadow`, border radii,
`object-fit/position`, `aspect-ratio`, `transform`/`rotate`/`scale`, `filter` (as a colour matrix),
`clip`/`clip-path: inset()`, `line-clamp`, `text-overflow`, outlines, multi-column counts,
`accent-color`, `appearance`, text decoration details, `direction` and `unicode-bidi`.

**Direction**: the HTML `dir` attribute (`ltr`, `rtl`, `auto` and `<bdi>`, which look at the first
strong character of the element's text) is a presentational hint for `direction`; the UA sheet gives
`bdi`, `bdo` and `[dir]` their `unicode-bidi`. `text-align: start/end` are kept as such and resolved
by layout (`TextAlign::physical`). Inline-axis logical properties (`margin-inline-*`, `padding-inline-*`,
`inset-inline-*`, `border-inline-*`, logical corner radii) survive the cascade as their own entries
(`props::LOGICAL`) and are folded into the physical side for the element's direction afterwards, the later
of a logical/physical pair winning (`props::resolve_logical`). `float`/`clear: inline-start/end` follow the
parent's direction. Block-axis logical properties map for horizontal text only (no `writing-mode`). `@font-face` rules are collected by
`font_faces()` and `@import` URLs by `imports()`; fetching is the caller's job.

**Animations and transitions** (CSS Animations 1, CSS Transitions 1, CSS Easing 1/2,
[src/animation.rs](src/animation.rs))
- `animation` and `transition` shorthands expanded into all their longhands; `-webkit-` aliases.
- Timing per the Web Animations model: duration, delay (also negative), fractional and infinite
  iteration counts, `normal`/`reverse`/`alternate`/`alternate-reverse`, fill modes, `animation-play-state`.
- Easing: named curves, `cubic-bezier()`, `steps()` with every jump position and the before flag,
  `linear()` with points; per-keyframe `animation-timing-function`.
- Keyframes: any offsets, implicit 0%/100% from the element's own value, later animations win.
- Interpolation of specified values: numbers, lengths (mixed units through `calc()`), colours
  (premultiplied sRGB), transform lists (with `none` and padding by neutral functions), `rotate`,
  `scale`, filters, shadows, `visibility`; anything else flips at 50%.
- Transitions: start on a change of a covered property, delay with backwards fill, retargeting from
  the current value, the reversing shortening factor; cancelled when the element is not rendered.

## Design

- [src/lib.rs](src/lib.rs): entry points and the cascade.
  - `style_document(doc, sheets, env) -> StyleMap` styles everything; `style_document_with` also takes
    measured container sizes for a second pass (only needed when `uses_container_units` says so);
    `style_elements` styles only given targets and their ancestors (cheap `getComputedStyle`).
  - `style_document_animated(doc, sheets, env, containers, &mut Animations)` styles at
    `Animations::now` (ms). The `Animations` timeline keeps, per element and pseudo-element, when each
    animation started, running transitions and the before-change values; elements no longer
    animated are forgotten after each pass. `Animations::is_active()` says whether to style again
    next frame. Animated elements are computed twice (without, then with the animated values, which
    are fed to `compute` as specified values) and never share styles.
  - `AuthorSheet { sheet, media, scope }` is the input; `StyleMap` derefs to
    `[Option<Rc<ComputedStyle>>]` indexed by `NodeId`, plus `before` / `after` maps of `PseudoStyle`.
  - `ComputedStyle` is a flat struct of typed values (`Display`, `Length`, `Size`, `Color`, ...);
    large or rarely set parts (backgrounds, shadows, grid tracks, custom properties) are behind `Arc`.
- Data flow: `flatten` walks UA, quirks and author rules (resolving `@media`, `@layer`,
  `@container`, `@keyframes`) into `FlatRule`s with a layer rank. A `RuleIndex` buckets them by the
  rightmost compound's id/class/tag. Elements are visited in document order; candidate rules are
  matched, sorted by `rank()` (origin, importance, layer), specificity and order, custom properties
  are resolved first, then longhands are computed against the parent style in `compute`.
- [src/values.rs](src/values.rs): value parsing (`parse_length`, `parse_color`, `calc` tree `CalcNode`,
  `Lin` = px + %), `CustomProps` (chained to the parent's, shared when unchanged), `var()` substitution.
- [src/cssom.rs](src/cssom.rs): serialises computed values back to CSS text (CSSOM section 9).

**Performance tricks**
- Rule index by id/class/tag so each element only tests plausible rules.
- `AncestorFilter`: a counting set of FNV hashes of ancestor ids/classes/tags; rules whose descendant /
  child chain needs features not present are rejected without running the matcher.
- Style sharing: siblings with the same parent style, the same matched rules and no style attribute,
  hints or pseudo-elements reuse one `Rc<ComputedStyle>`.
- Sibling positions for `:nth-child()` and friends are cached for the whole pass
  (`slop_css::selector::with_sibling_cache`); candidate rules are gathered into
  one reused buffer.
- Shorthand expansions of sheet declarations are cached per declaration; only `var()`, inline styles
  and hints are expanded per element. Universal custom-property rules are not re-resolved needlessly.
- UA / quirks sheets are parsed once (`OnceLock`); a fast non-cryptographic hasher (`FastMap`).

## Status

| Area | State |
|---|---|
| Cascade order, specificity, layers, `!important`, inheritance | Solid |
| `var()`, `calc()` and math functions, colour spaces, shorthands | Solid |
| Shadow DOM scoping, container queries, nesting | Working, covered by tests |
| Animations and transitions | Working on a timeline (`style_document_animated`); without one, animations show finished. Mismatched transform lists flip half way instead of matrix interpolation |
| Transforms | Partial: translation plus a 2x2 linear part; other functions ignored |
| `filter` | Partial: colour-matrix functions and opacity; `blur()` / `drop-shadow()` ignored |
| Font-relative units | Approximate: `ex`/`ch`/`cap`/`ic` = 0.5em, `lh` = 1.2em (no font metrics) |
| Gradients | Partial: linear and radial only (`conic-gradient` yields no image); colour hints ignored |
| `content` | Strings, counters, quotes, `attr()`; images in `content` render nothing |

Animation gaps: transform lists whose functions differ are not decomposed into matrices (they flip
at 50%); colours mix in sRGB only; transitions start only for elements that already declared
`transition-*` in their previous style (a transition added by `:hover` itself does not run on the
way in); `transition-behavior: allow-discrete`, `@starting-style`, `animation-composition`,
`animation-timeline` and animation/transition DOM events are missing; `getComputedStyle` (which
has no timeline) reports animations as finished.

Missing / known limitations: `writing-mode`, `direction` and
other properties outside `LONGHANDS`; the `round` radii of `clip-path: inset()`; no incremental
restyle or invalidation (each call restyles from scratch, except the targeted `style_elements`).

## Testing

46 `#[test]` functions, in-module (`lib.rs` 18, `animation.rs` 8, `color.rs` 4, `props.rs` 5,
`values.rs` 5, `background.rs` 3, `grid.rs` 2, `cssom.rs` 1). They cover cascade order, layers, nesting,
container queries, shadow scoping, counters, keyframes, UA sheet and hints, units and colour maths,
easing functions, interpolation, animation timing and transitions over a simulated clock.
36 `#[test]` functions, in-module (`lib.rs` 16, `color.rs` 4, `props.rs` 5, `values.rs` 5,
`background.rs` 3, `grid.rs` 2, `cssom.rs` 1). They cover cascade order, layers, nesting,
container queries, shadow scoping, counters, keyframes, UA sheet and hints, units and colour maths.
There is no external conformance suite for this crate.

```sh
cargo test -p slop_style
```

## Debugging

No `SLOP_*` variable is specific to this crate. `SLOP_BENCH=n` (read in
[`crates/slopbrowse/src/main.rs`](../slopbrowse/src/main.rs)) re-runs style + layout `n` times and prints
the average, which is the usual way to profile the cascade.
