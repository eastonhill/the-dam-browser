# slop_html

The HTML parser and DOM of SlopBrowse, written from scratch after the
[WHATWG HTML Standard, section 13.2](https://html.spec.whatwg.org/multipage/parsing.html),
with no dependencies. It is the second stage of the pipeline:
**fetch** (`slop_net`) -> **HTML parse** (`slop_html`) -> CSS parse (`slop_css`)
-> style (`slop_style`) -> layout (`slop_layout`) -> paint (`slop_gfx`). The
[`Document`](src/dom.rs) it produces is the tree every later stage walks, and
it is also the DOM that the JavaScript engine (`slop_js`, wired up in
`slopbrowse/src/script.rs`) reads and mutates, which is why it carries mutation
helpers and an `innerHTML` serializer. `slop_css`, `slop_style`, `slop_layout`,
`slop_svg` and `slopbrowse` all depend on it.

```rust
let doc = slop_html::parse("<!doctype html><title>Hi</title><p>Hello");
assert_eq!(doc.title().as_deref(), Some("Hi"));
let p = doc.find_element("p").unwrap();
assert_eq!(doc.outer_html(p), "<p>Hello</p>");
```

## Features

**Tokenizer** (spec 13.2.5)
- Every tokenizer state under its spec name, including RCDATA / RAWTEXT /
  script data (escaped and double-escaped) / PLAINTEXT / CDATA section states.
- Input preprocessing (13.2.3.5): CR and CRLF normalised to LF.
- Character references: all 2,231 named references from
  [`entities.json`](https://html.spec.whatwg.org/entities.json) (13.5) with
  longest-match and legacy no-semicolon names, plus numeric references with the
  13.2.5.84 fix-ups (C1 remapping, surrogates, out-of-range -> U+FFFD).
- `<?target data?>` processing instructions, per the current spec text.
- Runs of characters come out as one `Token::Text`.

**Tree construction** (spec 13.2.6)
- All 21 insertion modes, the stack of open elements and the scope variants,
  the list of active formatting elements with Noah's Ark clause and
  reconstruction, and the adoption agency algorithm.
- Tables with foster parenting, `<template>` (contents kept in a separate
  `DocumentFragment`, as the template contents owner), framesets.
- Foreign content: SVG and MathML namespaces, SVG tag/attribute case fix-ups,
  foreign attributes (`xlink:`, `xml:`, `xmlns`), HTML integration points and
  breakout tags, CDATA only allowed in foreign content.
- Current `<select>` handling: no select insertion modes; content parsed "in
  body" with `select` as a scope boundary.
- Quirks and limited-quirks detection from the doctype (public/system id
  tables), with the `iframe srcdoc` exception.
- `<noscript>` parsed according to the scripting flag (`ParseOptions::scripting`).
- The HTML fragment parsing algorithm (13.4), with a context element that may
  be HTML, SVG or MathML, a quirks state and a form ancestor.

**DOM** ([src/dom.rs](src/dom.rs))
- Node kinds: document, doctype, element, text, comment, processing
  instruction, document fragment.
- Mutation: `create_element(_ns)`, `create_text`, `create_comment`,
  `create_fragment`, `append_child`, `insert_before`, `replace_child`,
  `remove_child`, `set/remove_attribute`, `set_text_content`,
  `remove_children`, `normalize`, `clone_node` (clonable shadow roots
  included), `adopt_children` (copy between documents).
- Navigation in O(1): `first_child`, `last_child`, `next_sibling`,
  `previous_sibling`, `next/previous_element_sibling`, `index_in_parent`,
  plus `element_children` and `ancestors`. Each node caches its slot in the
  parent's child list (see Design), so these and removal need no search.
- Serialization after 13.3: `inner_html`, `outer_html` (escaping with the
  2025 rule that `<`/`>` are escaped in attributes too, void elements and
  their script-added children, raw-text parents in the HTML namespace only,
  `noscript` by the scripting flag, foreign attribute prefixes);
  `get_html` with the `serializableShadowRoots` / `shadowRoots` options,
  writing shadow roots as `<template shadowrootmode ...>`;
  `set_inner_html` parses a fragment in place.
- Shadow DOM: `attach_shadow` / `attach_shadow_with(ShadowRootInit)`;
  declarative `<template shadowrootmode>` (attached after parsing) with
  mode, `shadowrootdelegatesfocus`, `shadowrootclonable` and
  `shadowrootserializable` recorded (`shadow_root_init`);
  `composed_descendants` that enters shadow trees.
- Text: `text_content` per DOM (data of character-data nodes, descendant
  text of elements), `child_text_content` (what `<script>`, `<style>` and
  `<title>` use), `title` with ASCII-only whitespace collapsing,
  `strip_and_collapse_ascii_whitespace`.
- Queries: `descendants`, `find_element`, and `dump()` in the html5lib tree
  format.

**Encodings** ([src/encoding.rs](src/encoding.rs), spec 13.2.3 and the
WHATWG Encoding Standard), all pure functions over bytes
- `Encoding` (all 40 encodings) with `for_label` over the full label table
  (228 labels) and `name()` (`document.characterSet`).
- `bom_sniff`; `prescan` ("prescan a byte stream to determine its
  encoding": `<meta charset>`, `http-equiv=content-type` pragma, comments
  and other tags skipped, UTF-16 and XML declarations); `charset_from_content`.
- `sniff(bytes, transport_charset)`: BOM, then transport charset (certain),
  then the prescan of the first 1024 bytes, then UTF-8 if the bytes are
  valid non-ASCII UTF-8, else windows-1252 (tentative).
- Decoders for UTF-8, UTF-16LE/BE, windows-1252, x-user-defined and
  replacement (`decode`, `decode_html`).
- `parse_bytes(bytes, transport_charset, options)`: sniff, decode, parse,
  and the "change the encoding" step: a tentative encoding contradicted by
  the document's first `<meta>` (e.g. one past the 1024-byte prescan) is
  re-decoded and reparsed. The result is in `Document::encoding`.

## Design

| Module | Role |
| --- | --- |
| [src/lib.rs](src/lib.rs) | Entry points `parse`, `parse_with`, `parse_bytes`, `parse_fragment`, `parse_fragment_with`; `ParseOptions`, `FragmentContext`. |
| [src/encoding.rs](src/encoding.rs) | Encoding labels, BOM sniffing, the `<meta>` prescan, the sniffing algorithm, table-free decoders. |
| [src/tokenizer.rs](src/tokenizer.rs) | `Tokenizer` state machine; `next_token()` yields `Token`s (`Doctype`, `StartTag`/`EndTag`, `Text`, `Comment`, PI, EOF). |
| [src/tree_builder.rs](src/tree_builder.rs) | `TreeBuilder`: insertion modes, open-element stack, formatting list, adoption agency, foster parenting, foreign content, fragments. |
| [src/dom.rs](src/dom.rs) | `Document` arena, `Node`/`NodeData`/`ElementData`, mutation, serialization, shadow roots, iterators, test dump. |
| [src/entities.rs](src/entities.rs) | Named reference lookup and numeric fix-ups. |
| [src/entities_table.rs](src/entities_table.rs) | Generated, sorted table of the named references (do not edit). |

Data flow: `parse(html)` -> `TreeBuilder::parse` drives a `Tokenizer`, pulling
one token at a time and feeding it to the current insertion mode. The tree
builder steers the tokenizer back (`set_state` for RCDATA/RAWTEXT/script/
PLAINTEXT, `set_last_start_tag`, `set_allow_cdata` in foreign content). Nodes
are inserted straight into the `Document` arena; after parsing,
`attach_declarative_shadow_roots` moves `<template shadowrootmode>` contents
onto their hosts.

Notable choices:
- **Arena DOM.** Nodes live in `Document::nodes: Vec<Node>`, addressed by
  `NodeId = usize`; `Document::ROOT` is 0. Nodes are never freed: removal only
  detaches, so ids held by scripts stay valid. Template contents and shadow
  roots hang off `Node::template_contents` / `Node::shadow_root`, not off
  `children`, so they are not styled or rendered as normal children.
- **Child lists with cached slots.** `Node::children` stays a `Vec<NodeId>`
  (other crates read it as a slice), and each node also caches its slot:
  its position is `slot - parent.child_base` (wrapping). Removing or
  inserting at the front only moves `child_base`; in the middle only the
  shorter side is renumbered, like a deque. Lookups verify the slot
  (`children[pos] == id`) and fall back to a search, so a hand-edited
  `children` can only be slower, never wrong. What is left is the `Vec`
  memmove: emptying a 200k-child list from the front is ~2 s instead of ~64 s.
- **Entity lookup without a trie.** The table is sorted by bytes, so
  `longest_match` narrows a contiguous `[lo, hi)` range with two
  `partition_point` binary searches per input character.
- **Bounded nesting.** `MAX_DEPTH = 512` (the Blink/WebKit limit): deeper
  elements become siblings, keeping scope walks and every later recursive
  stage over the tree bounded.
- **No error reporting.** Parse errors are not reported; the parser always
  recovers as the spec prescribes.

## Status

**Solid**
- Tokenizer and tree construction: the html5lib tokenizer and tree
  construction suites must pass apart from the documented skips below.
- Fragment parsing / `innerHTML` get and set, serialization.
- Robustness: a random tag-soup test asserts the parser never panics, and a
  5,000-deep `<div>` nesting test checks the depth cap.
- Performance (ignored test `tests/perf.rs`, dev profile at opt-level 1): a
  generated 5 MB page (348k nodes) parses in ~0.2 s (~30 MB/s; the
  tokenizer alone ~70 ms), serializes in ~20 ms and round-trips exactly.
  Tag-soup inputs (50k unclosed or misnested formatting elements, unclosed
  `<a>`, deep nesting, text in tables, stray end tags, 50k attributes on
  one tag, entity runs) all stay linear; the last quadratic case found, the
  duplicate-attribute check, now switches to a set past 16 attributes.
- Encoding sniffing and labels per spec; decoding of UTF-8, UTF-16,
  windows-1252 and x-user-defined.

**Partial**
- Declarative shadow DOM is a post-parse pass over the finished tree, not part
  of tree construction (the `tree_builder` docs list declarative shadow roots
  as not implemented there). Mode and flags are recorded; the
  `shadowrootcustomelementregistry` attribute and slot assignment are not.
- Decoding: the legacy single-byte encodings other than windows-1252 and the
  CJK encodings (Shift_JIS, EUC-JP, ISO-2022-JP, GBK, gb18030, Big5, EUC-KR)
  need index tables this crate does not carry; `parse_bytes` decodes them
  as UTF-8. Sniffing does recognise them.
- The "change the encoding" step reparses the whole document after parsing
  rather than mid-parse, and only for the first `<meta>` in tree order.
- The parser input is a Rust `&str`, so lone UTF-16 surrogates cannot be
  represented.
- The tokenizer converts the whole input to a `Vec<char>` up front (4 bytes
  per character: 20 MB for a 5 MB page); there is no incremental /
  streaming parsing.
- Child lists are still vectors: sibling navigation and removal are O(1)
  lookups, but inserting or removing in the middle of a long list moves the
  tail (memmove), so a script emptying a huge list one node at a time is
  quadratic in bytes moved (fast in practice, see Design).
- `composed_descendants(id)` does not include `id`'s own shadow root (only
  those of its descendants); `slopbrowse` relies on that.

**Missing / known limitations** (also listed in the `tree_builder` docs)
- Running scripts during parsing, and with it `document.write` and
  script-driven tree mutation mid-parse.
- `<template for>` patching and the parser-integrated sanitizer.
- Parse error reporting.
- The optional XML infoset coercion step.

## Testing

- 43 unit tests (`#[test]`) and 1 doc test: 9 in the tokenizer (including
  duplicate attributes on long lists), 14 in the tree builder (implied
  elements, quirks detection, adoption agency, foster parenting, raw text,
  foreign content, templates, `noscript`, fragments, depth cap, random tag
  soup, ...), 10 in the DOM (mutation, serialization and its edge cases,
  `getHTML` with shadow roots and clonable roots, `innerHTML` setter,
  sibling navigation, `replace_child`, slot bookkeeping under random
  edits and after tricky parses, `textContent` variants and `normalize`),
  3 for entities (table sorted/complete, longest match, numeric fix-ups),
  5 for encodings (label table, BOM and transport, meta prescan, content
  attribute and XML declarations, decoders), 2 for `parse_bytes`.
- [tests/perf.rs](tests/perf.rs): 3 `#[ignore]` timing tests (5 MB
  generated page, tag-soup stress cases, 200k-sibling list). Run with
  `cargo test -p slop_html --test perf -- --ignored --nocapture`.
- 2 suite runners in [tests/](tests/) over the vendored
  [html5lib-tests](https://github.com/html5lib/html5lib-tests) data in
  `tests/html5lib/`:
  - [tests/html5lib_tokenizer.rs](tests/html5lib_tokenizer.rs): 14 `.test`
    files (JSON, read with a small built-in JSON parser). Skipped:
    `xmlViolation.test` (XML infoset coercion) and tests with lone surrogates.
  - [tests/html5lib_tree_construction.rs](tests/html5lib_tree_construction.rs):
    the `.dat` files (now maintained in web-platform-tests), document and
    fragment cases, `#script-on`/`#script-off` variants. Skipped: the four
    `scripted_*.dat` files, which need a script engine.
  Each runner prints per-file pass/fail/skip counts and fails if any
  non-skipped test fails.

```sh
cargo test -p slop_html
cargo test -p slop_html --test html5lib_tree_construction -- --nocapture
```

## Debugging

- `HTML5LIB_VERBOSE=1` (test runners only): print every failing html5lib case
  in full, with input, expected and actual output.
- `Document::dump()` / `dump_children(id)` print a tree in the html5lib
  format, handy for comparing against expected output.
- No `SLOP_*` environment variables apply to this crate; the browser-level
  ones (`SLOP_TIMING`, `SLOP_NO_JS`, ...) live in `slopbrowse`.
