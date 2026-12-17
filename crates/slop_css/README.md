# slop_css

CSS syntax, selectors and media queries for SlopBrowse. The crate turns style
sheet text (from `<style>`, `<link rel=stylesheet>`, `@import` and `style=""`
attributes) into a tree of rules, parses and matches selectors against a
[`slop_html`](../slop_html) `Document`, and evaluates media queries. It sits
between HTML parsing and styling in the pipeline:

```
fetch (slop_net) -> HTML parse (slop_html) -> CSS parse (slop_css) -> style (slop_style) -> layout (slop_layout) -> paint (slop_gfx)
                                                     ^                                  JS (slop_js) alongside
```

It knows nothing about property values: declarations are kept as raw component
values and [`slop_style`](../slop_style) does the cascade and value parsing.
It has one dependency, `slop_html`, used only by selector matching.

## Features

**Tokenizer** - CSS Syntax Level 3, section 4
- All token types: idents, functions, at-keywords, hashes (with the "id" flag),
  strings / bad strings, `url()` / bad URLs, numbers (integer flag, exponents),
  percentages, dimensions, `<!--` / `-->`, punctuation and delimiters.
- Input preprocessing (CRLF/FF to LF, NUL to U+FFFD), comments, escapes
  (hex escapes, surrogate/zero mapped to U+FFFD).
- `unicode-range` tokens (`U+0400-04FF`, `U+4??`) from the 2014 draft, for
  `@font-face`.

**Parser** - CSS Syntax Level 3, section 5
- Component values (blocks keyed by `{`/`[`/`(`, functions with lower-cased names).
- Style rules with `!important`, custom properties (`--x`, case kept, empty values allowed).
- `parse_declarations` for `style` attributes.
- At-rules: `@media`, `@supports` (evaluated at parse time, see below), `@layer`
  (block and statement forms, dotted names), `@container` (optional name
  dropped), `@keyframes` / `@-webkit-keyframes` (`from`/`to`/percentages),
  `@font-face`, `@property`, `@import` (URL plus media; `layer()` and
  `supports()` stripped), `@namespace` (default and prefixed), `@scope`
  (see below). `@starting-style`, `@charset`, `@page` and unknown at-rules
  are skipped.
- Rule order: `@import` only before other rules (bar `@charset` / `@layer`
  statements), `@namespace` only before style rules and other at-rules.
- `@scope [(start)] [to (end)] { ... }`, also nested in a style rule, is
  flattened into a group: `:scope` (and `&`) become the start selectors,
  other selectors are relative to the scoping root, bare declarations apply
  to the root with zero specificity, and elements at or below a limit are
  excluded. Without a start, the root is the root element.
- CSS Nesting: nested style rules and nested `@media`/`@supports`/`@layer`/
  `@container` are flattened into top-level rules. `&` becomes
  `:is(parent)`, and a child without `&` becomes a descendant of the parent.
- Error recovery per CSS Syntax 3: an invalid selector drops the rule (and
  its nested rules); an invalid rule inside a block stops at the block's `}`;
  bad declarations are skipped up to the next `;`; declarations holding a bad
  string, a bad URL or (unless a custom property) a `{}` block are dropped;
  custom properties may hold `{}` blocks; keyframes with an invalid selector
  list are dropped.

**Selectors** - a practical subset of Selectors Level 4
- Type, universal, `#id`, `.class`, all four combinators.
- Namespaces: `ns|E`, `ns|*`, `*|E`, `|E` and the default namespace from
  `@namespace` (HTML, SVG and MathML URLs; others match nothing); undeclared
  prefixes make the selector invalid.
- Attribute selectors `[a]`, `=`, `~=`, `|=`, `^=`, `$=`, `*=`, with `i`/`s`
  flags and the HTML list of attributes compared case-insensitively;
  `[ns|a]`, `[*|a]`, `[|a]` for the `xlink:` / `xml:` / `xmlns:` attributes
  of foreign elements; foreign attribute names (`viewBox`) match regardless
  of case.
- Logical: `:not()`, `:is()` / `:matches()` / `:-webkit-any()` and `:where()`
  (forgiving lists), `:has()` with relative selectors (`> img`, `+ p`, `~ x`;
  nesting `:has()` is rejected).
- Tree-structural: `:root`, `:empty`, `:first/last/only-child`,
  `:first/last/only-of-type`, `:nth-child/-last-child/-of-type/-last-of-type`
  with the `An+B` microsyntax, and `:nth-child(An+B of S)`.
- Linguistic: `:lang()` (with `*-CH` style wildcards), `:dir()`.
- Form and element states: `:link`/`:any-link`, `:checked` (options by
  selectedness), `:disabled`/`:enabled` (incl. disabled fieldsets and
  optgroups), `:placeholder-shown`, `:required`, `:optional`, `:read-only`,
  `:read-write` (incl. `contenteditable`), `:default`, `:indeterminate`,
  `:open`, `:defined`, and from constraint validation `:valid`/`:invalid`
  (also on forms and fieldsets) and `:in-range`/`:out-of-range`.

**Constraint validation** - HTML 4.10.20.3 ([src/validity.rs](src/validity.rs))
- `will_validate` (barred: hidden/reset/button inputs, disabled, read-only, in
  a `<datalist>`) and `validity`: `valueMissing` (radio groups, select
  placeholder options, `<select multiple>`), `typeMismatch` (email incl.
  `multiple`, url), `patternMismatch` (through a regex engine the embedder
  installs with `set_pattern_matcher`), `rangeUnderflow`/`rangeOverflow`
  and `stepMismatch` for number, range, date, month, week, time (incl.
  ranges that wrap midnight) and datetime-local, `badInput`.
- Helpers the browser and layout share: option lists and selectedness,
  display size, form owner and form controls, disabled state.
- Shadow DOM: `:host` and `:host(...)`; matching walks from a shadow root up to its host.
- `:scope`: the element given to `matches_in_scope` (for scoped
  `querySelector`), else the root element; `&` outside nesting means `:scope`.
- Pseudo-elements: `::before`, `::after`, `::marker`, ... are parsed (also the
  legacy single-colon forms) and matched through `matches_pseudo`.
- Specificity per Selectors 4, including `:is`/`:not`/`:has`/`:nth-child(of S)`
  taking their most specific argument and `:where` contributing zero.

**Media queries** - Media Queries Level 4, the parts pages use
- Query lists, `not` / `only`, media types (`all` and `screen` match),
  `and` / `or` / `not` conditions and nested parentheses, with the MQ4
  grammar enforced: `and` and `or` do not mix without parentheses, no `or`
  after a media type, `not` only in front, reserved words are not media
  types. An invalid query is `not all` without affecting the rest of the list.
- Boolean context (`(hover)`, `(grid)`): true unless the value is zero or an
  "off" keyword; unknown features make the query `not all`.
- Range syntax: `(width >= 600px)`, `(400px < width <= 800px)`, `(aspect-ratio > 4/3)`.
- Features: `width`/`height` (and `min-`/`max-`, `device-*`, `inline-`/`block-size`),
  `aspect-ratio` with ratios, `resolution` (`dppx`, `dpi`, `dpcm`, `x`),
  `-webkit-*-device-pixel-ratio`, `orientation`, `prefers-*`, `hover`,
  `pointer`, `scripting`, `forced-colors`, `color-gamut`, `dynamic-range`,
  `display-mode`, `update`, `overflow-*`, `color`, `color-index`, `monochrome`, `grid`.
- Values in absolute units, `em`/`rem` (16px), viewport units, and `calc()`,
  `min()`, `max()`, `clamp()`.

## Design

| Module | Role |
|---|---|
| [src/tokenizer.rs](src/tokenizer.rs) | `tokenize(&str) -> Vec<Token>`: a char-vector lexer with lookahead. |
| [src/parser.rs](src/parser.rs) | `parse_stylesheet` / `parse_declarations`: a recursive-descent parser over the token vector producing `Stylesheet { rules: Vec<Rule> }`. |
| [src/selector.rs](src/selector.rs) | `Selector` (compounds + combinators + specificity), `parse_selector_list`, `parse_selector`, `matches`, `matches_pseudo`. |
| [src/validity.rs](src/validity.rs) | Form control validity (`Validity`, `validity`, `will_validate`, `is_valid`/`is_invalid`, `in_range`), option selectedness, form owners. |
| [src/selector.rs](src/selector.rs) | `Selector` (compounds + combinators + specificity + ancestor hashes), `Namespaces`, `parse_selector_list[_ns]`, `parse_selector`, `matches`, `matches_pseudo`, `matches_in_scope`, `AncestorFilter` / `matches_with_filter`, `scope_selector`. |
| [src/media.rs](src/media.rs) | `MediaEnv { width, height, device_pixel_ratio }`, `evaluate` (a parsed prelude) and `evaluate_text` (a `media` attribute or `matchMedia` string). |
| [src/lib.rs](src/lib.rs) | Re-exports of the main types and functions. |

Data flow: text -> `Token`s -> `ComponentValue`s (`Token`, `Block`, `Function`)
-> `Rule`s. `Rule` is an enum: `Style(StyleRule)`, `Media`, `Group` (a
`@supports` that holds), `Layer`, `Keyframes`, `Container`, `FontFace`,
`Import`, `Property`. A `StyleRule` holds already-parsed `Selector`s and
`Declaration { name, value: Vec<ComponentValue>, important }`. Media and
container preludes stay as component values so they can be re-evaluated when
the viewport changes; `slop_style` flattens the tree, applies layers and
`@container`, and resolves `@import` (fetching is the caller's job).

Notable choices:
- **`@supports` is decided while parsing**, by the Conditional 3-5 grammar
  (mixed `and`/`or`, dangling operators and the like fail the rule;
  general-enclosed is false). Ordinary declarations are claimed supported,
  except a deny-list of properties and values the engine lacks
  (`backdrop-filter`, `mask`, `writing-mode`, `subgrid`, `masonry`, anchor
  positioning, ...), so pages take their fallback paths. `selector()` is
  answered by actually parsing one complex selector; `font-format()` and
  `font-tech()` by what `slop_font` loads (TrueType/OpenType/WOFF/WOFF2/
  collections; OpenType features only); `at-rule()` by the at-rules parsed here.
- **`@scope` and `@namespace` are resolved while parsing**, so `slop_style`
  sees ordinary style rules (`Rule::Group`) with resolved selectors.
- **Matching is right-to-left** from the subject compound. Each step reports
  whether another ancestor or sibling could still succeed (the WebKit/Servo
  scheme), so failing descendant selectors do not backtrack exponentially.
  Sibling and structural checks walk the parent's child slice without
  allocating. `Selector::subject()` exposes the rightmost compound so
  `slop_style` can bucket rules by id / class / tag.
- **Ancestor Bloom filter.** `AncestorFilter` is a counting Bloom filter of
  ancestor tags, ids and classes (`push`/`pop` during a tree walk, or
  `for_element`); `matches_with_filter` rejects selectors whose
  descendant/child compounds need something no ancestor has. Each `Selector`
  precomputes those hashes.
- **`:has()` descendant search is capped at 2000 nodes** per element so huge
  pages stay fast.
- **Sibling positions are cached** inside `with_sibling_cache(doc, f)` (used by
  `slop_style` for a restyle and by `querySelectorAll`): each parent's element
  children are indexed once, so `:nth-child()`, `*-of-type` and `+`/`~` are
  O(1) per test instead of a scan of all siblings (quadratic in long tables).
  Outside it a single allocation-free scan is used. Attribute selectors
  compare values in place unless they are case-insensitive.
- **Dynamic states never match** (`:hover`, `:focus`, `:visited`, `:target`,
  `:user-invalid`, ...): they parse as `PseudoClass::Never` so rules using them are
  kept but inert. Media features describe a static light-mode screen with a
  fine pointer and reduced motion.
- Selector text parsing (`parse_selector`, used by `querySelector` in
  `slopbrowse`) reuses the stylesheet parser by wrapping the text in `{}`.

## Status

| Area | State |
|---|---|
| Tokenizer, rule/declaration parsing, error recovery | Solid |
| Selectors: combinators, attributes, structural, logical, `:has`, specificity | Solid |
| Namespaces (`@namespace`, `ns\|E`, `[ns\|a]`) | Works for the HTML/SVG/MathML/XLink/XML namespaces |
| `@scope`, `:scope` | Works; prelude-less `@scope` uses the root element (the owner `<style>` is unknown here) |
| CSS Nesting (flattened) | Works; `&` is rewritten to `:is()`, which gives `:is()` specificity |
| Media queries | Good coverage of real-world queries and the MQ4 grammar; unknown features make the query false |
| `@supports` | Grammar is exact; declaration support is a deny-list, not a real property/value check |
| Matching performance | Linear-ish descendant matching; Bloom filter available but `slop_style` does not use it yet |
| Pseudo-elements | Parsed; only `before`/`after`-style matching via `matches_pseudo` |

Missing / known limitations:
- `slop_style` does not yet call `matches_with_filter` / maintain an
  `AncestorFilter` during its tree walk, and `slopbrowse`'s `querySelector`
  does not yet use `matches_in_scope`, so `:scope` there is the root element.
- `@scope` without a prelude cannot see its owner `<style>` element; general
  three-valued (`unknown`) logic for media `<general-enclosed>` is not
  implemented (it is simply invalid).
- No `:hover`/`:focus`/`:visited`/`:target` or other interaction states (always false).
- Validity: `tooLong`/`tooShort` are never set (the DOM cannot tell typed values from
  script-set ones); `setCustomValidity` is not seen by `:invalid`; patterns always
  match unless the embedder installed a matcher.
- `:dir()` reads only `dir` attributes; `dir=auto` counts as ltr.
- `em`/`rem`/`ex`/`ch` in media queries use fixed initial font sizes.
- `@page`, `@counter-style`, `@font-feature-values`, `@starting-style` are skipped.
- The `@container` name is dropped; the nearest query container answers.
- No CSSOM serialization; source positions are not kept.

## Testing

16 unit tests (`#[test]`) live next to the code: 3 in the tokenizer, 3 in the
parser, 7 in selectors (parsed against real `slop_html` documents), 2 in
media queries and 1 for constraint validation. There is no external conformance suite (such as WPT) for this
parser, 8 in selectors (parsed against real `slop_html` documents) and 2 in
media queries. There is no external conformance suite (such as WPT) for this
23 unit tests (`#[test]`) live next to the code: 3 in the tokenizer, 7 in the
parser (rules, `@supports`, `@scope`, error recovery, ...), 10 in selectors
(parsed against real `slop_html` documents, including namespaces, the
ancestor filter and a deep-tree performance check) and 3 in media queries. There is no external conformance suite (such as WPT) for this
crate; it is also exercised indirectly by the `slop_style` and `slopbrowse`
tests and by rendering real pages.

```sh
cargo test -p slop_css
```

## Debugging

No `SLOP_*` environment variables are read by this crate. Related ones in
other crates: `SLOP_TIMING=1` (in `slopbrowse`) prints how long styling and
layout took, and `SLOP_DEBUG_LAYOUT=1` prints the box tree after styling.
