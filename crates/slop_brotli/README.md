# slop_brotli

A from-scratch Brotli decompressor ([RFC 7932](https://www.rfc-editor.org/rfc/rfc7932)) with
no dependencies. It sits at the very front of the SlopBrowse pipeline
(**fetch** -> HTML parse -> CSS parse -> style -> layout -> paint, with JS alongside):
[`slop_net`](../slop_net) uses it to decode HTTP bodies sent with `Content-Encoding: br`,
and [`slop_font`](../slop_font) uses it to unpack WOFF2 font data before glyphs are
parsed. The decoder is built to handle hostile input: it never panics on malformed
streams and never produces more than a caller-chosen number of bytes.

```rust
let html = slop_brotli::decompress(&body)?;                  // up to DEFAULT_LIMIT (256 MiB)
let font = slop_brotli::decompress_limited(&data, expected)?; // fails with TooLarge past `expected`
```

## Features

**Stream format (RFC 7932 sections 9.1-9.3)**
- Stream header with window sizes `WBITS` 10-24 (section 9.1).
- Meta-block headers: `ISLAST`/`ISLASTEMPTY`, `MNIBBLES` length with minimal-length checks.
- Metadata meta-blocks (skipped, with reserved-bit and minimal-length checks).
- Uncompressed meta-blocks (byte-aligned copy, zero-padding checked).
- Compressed meta-blocks with all three block categories (literals, insert-and-copy commands, distances).

**Prefix codes (sections 3.4, 3.5)**
- Simple prefix codes (1-4 symbols, including the `tree-select` bit for 4 symbols).
- Complex prefix codes: code-length code with the fixed variable-length encoding,
  repeat codes 16/17 with the RFC's repeat-accumulation rules, completeness checks.

**Block switching and context modeling (sections 6, 7)**
- Block type / block count codes (`NBLTYPES`, 26-symbol block count alphabet), type codes 0/1/n.
- Context maps with RLE of zeros and inverse move-to-front transform (section 7.3).
- All four literal context modes: LSB6, MSB6, UTF8 and Signed (section 7.1 lookup tables).
- Distance contexts derived from the copy length.

**Commands and distances (sections 4, 5)**
- 704-symbol insert-and-copy alphabet decoded via the 11-cell command table.
- Distance ring buffer of the last four distances, short codes 0-15, direct codes
  (`NDIRECT`) and `NPOSTFIX` postfix bits; implicit-distance (code < 128) commands.
- Overlapping back-references (run-length style copies).

**Static dictionary (section 8, Appendices A and B)**
- The 122,784-byte dictionary embedded with `include_bytes!` (CRC-32 `0x5136cb04`).
- All 121 word transforms, including the UTF-8 aware "uppercase first" / "uppercase all".

## Design

| File | Contents |
|------|----------|
| [src/lib.rs](src/lib.rs) | Public API (`decompress`, `decompress_limited`, `DEFAULT_LIMIT`, `BrotliError`), stream/meta-block loop, `Blocks`, context maps, command and distance decoding, context lookup tables |
| [src/huffman.rs](src/huffman.rs) | `Bits` (LSB-first bit reader) and `Huffman` (canonical prefix code reading and decoding) |
| [src/transforms.rs](src/transforms.rs) | The 121-entry `TRANSFORMS` table and `apply()` for dictionary words |
| [src/dictionary.bin](src/dictionary.bin) | Raw RFC 7932 Appendix A dictionary |

Data flow: `decompress_limited` reads the window bits, then loops over meta-blocks.
Each compressed meta-block reads three `Blocks` descriptors, the context modes, the
literal and distance context maps and then one `Huffman` per tree. The command loop
decodes an insert-and-copy symbol, emits literals (each chosen by literal block type +
context from the previous two output bytes), then resolves a distance either to a
back-reference into the output or, when it exceeds the allowed window, to a static
dictionary word + transform.

Notable details:
- **Bit reader**: a 64-bit accumulator refilled to at least 56 bits with one unaligned
  8-byte load (byte by byte only near the end of the input), so a 15-bit `peek` is always
  one mask; reading past the end yields `Truncated`.
- **Two-level prefix decoding**: a 256-entry (8-bit) primary table plus sub-tables for
  longer codes, entries packed as `value << 8 | flag | length` in a `u32` (the same layout
  as `slop_deflate`). Single-symbol codes take zero bits.
- **Literal runs**: the literals of a command are decoded in runs that stay inside one
  literal block, with the context mode as a const generic and the context-map row, `p1`
  and `p2` held in locals.
- **Copies**: non-overlapping copies use `Vec::extend_from_within`; overlapping ones copy
  in doubling chunks (long runs of one byte decode at many GB/s).
- **Reservation**: output is reserved per meta-block, capped at 4 MiB per reservation
  so a hostile header cannot make a tiny input allocate much.
- **Lookup tables** `LUT0`/`LUT1` are built at compile time in `const` blocks.
- **Safety limits**: each meta-block length is checked against the remaining output
  budget before decoding, every insert/copy/dictionary write is checked against the
  meta-block end, and all table indices are range-checked, so bad input becomes
  `BrotliError::Invalid(&'static str)` rather than a panic.
- The output is a single `Vec<u8>` holding the whole result; the window size only bounds
  back-reference distances (no separate ring buffer).

## Status

| Area | State |
|------|-------|
| Full RFC 7932 decoding (all meta-block kinds, context modes, dictionary, transforms) | Solid; verified against reference-encoder output at qualities 0-11 and windows 10-24 |
| Robustness against truncated/corrupt input | Solid; mutation fuzz tests, no panics |
| Output size limiting | Solid (`decompress_limited`) |
| Large-window Brotli (`WBITS` > 24, the non-RFC extension) | Missing; rejected with `Invalid("large window streams are not supported")` |
| Streaming / incremental decoding | Missing; the whole input must be in memory and output is returned at once |
| Compression | Missing; decoder only |
| Shared dictionaries / custom dictionaries | Missing |

Metadata blocks are skipped rather than exposed. There are no `TODO` markers in the source.
Speed is roughly 130-200 MB/s on literal-heavy text with a scalar (no SIMD, no `unsafe`)
decoder (measured on a busy machine), and several GB/s on highly repetitive data.

## Testing

- [src/lib.rs](src/lib.rs) unit tests (3): `tables_match_the_rfc` (CRC-32 of the dictionary,
  context LUTs and the transform table against the RFC), `empty_streams`, and
  `garbage_never_panics` (3,000 random xorshift inputs).
- [tests/fixtures.rs](tests/fixtures.rs) (1): `reference_encoder_fixtures` decodes all 29
  streams listed in [tests/data/manifest.txt](tests/data/manifest.txt) (produced by the
  Python `brotli` reference encoder: GPL text and HTML at q0/1/2/5/9/11, UTF-8, random,
  signed and font modes, mixed content, 139 KB inputs at windows 10/16/24, empty, one-byte,
  zeros, small blocks) and checks length + CRC-32. For each one it also decodes truncated
  and bit-flipped copies (must not panic) and checks that a limit one byte too small yields
  `TooLarge`.
- [tests/fuzz.rs](tests/fuzz.rs) (2): 8,000 mutations of the fixtures (bit flips,
  overwrites, insertions, deletions, truncation, splices between streams, damage to the
  headers) checking that `decompress_limited` never panics, respects its limit and is
  deterministic; plus 5,000 random streams cycling through every first byte.
- [tests/speed.rs](tests/speed.rs): an ignored throughput test over the larger fixtures;
  `SLOP_BROTLI_BENCH=a.br:b.br` adds more streams.

There is no html5lib-style external test suite for this crate.

```sh
cargo test -p slop_brotli
CARGO_PROFILE_DEV_OPT_LEVEL=3 cargo test -p slop_brotli --test speed -- --ignored --nocapture
```

## Debugging

No `SLOP_*` environment variables affect the decoder (only the ignored speed test reads
`SLOP_BROTLI_BENCH`). Errors carry a short static reason
string (`BrotliError::Invalid("...")`), which callers such as `slop_net` and `slop_font`
surface in their own error messages.
