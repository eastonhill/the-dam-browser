# slop_deflate

DEFLATE (RFC 1951), zlib (RFC 1950) and gzip (RFC 1952), written from scratch
with no dependencies. It is a support crate that sits beside the main pipeline
(fetch -> HTML parse -> CSS parse -> style -> layout -> paint, with JS
alongside) and is used in three places. `slop_net` decodes
`Content-Encoding: gzip` / `deflate` response bodies during fetch.
`slop_image` inflates PNG `IDAT` data before paint. `slop_font` unpacks
WOFF tables. The crate also has a real compressor (LZ77 with lazy matching
and dynamic Huffman blocks) for writing zlib streams such as PNGs and gzip
files. Test code elsewhere uses it to build PNG fixtures.

## Features

**Decoding (RFC 1951)**
- All three block types: stored (section 3.2.4), fixed Huffman (3.2.6) and
  dynamic Huffman (3.2.7), with canonical code construction (3.2.2).
- Length/distance symbols with extra bits (3.2.5), including matches that
  overlap their own output and the full 32 KiB window.
- Rejects reserved block type 3, `LEN`/`NLEN` mismatches, over-subscribed
  codes, a missing end-of-block code, reserved symbols and distances that
  reach before the start of the output. Incomplete codes are accepted (a
  one-symbol distance code is legal).
- Bytes after the final block are ignored.

**Containers**
- zlib (RFC 1950 section 2.2): checks CM/CINFO and the FCHECK mod-31 test,
  refuses preset dictionaries (`FDICT`) and verifies the Adler-32 trailer.
- gzip (RFC 1952 section 2.3): skips `FEXTRA`, `FNAME` and `FCOMMENT`,
  verifies the `FHCRC` header CRC, rejects reserved flags, and verifies
  CRC-32 and `ISIZE` for each member. Multi-member files are concatenated. Trailing padding is ignored.
- `zlib_decompress_lossy`: returns the prefix that could be decoded from a
  damaged or truncated stream, up to a caller-supplied limit, and skips the
  Adler-32 check. This is how half-downloaded PNGs and WOFF tables still render.

**Checksums**
- `crc32` (gzip/PNG polynomial `0xedb88320`), `crc32_update` (continue a
  CRC over more data, e.g. PNG chunk type + data) and `adler32`.

**Compression** ([src/compress.rs](src/compress.rs))
- `deflate_compress_level` / `zlib_compress_level` / `gzip_compress` take a
  level 0-9 like zlib; `deflate_compress` / `zlib_compress` use
  `DEFAULT_LEVEL` (6). Level 0 stores; 1-3 parse greedily; 4-9 use lazy
  matching (zlib's `deflate_slow`: a match is emitted only if the match at
  the next byte is not longer), with zlib's per-level `good`/`lazy`/`nice`
  lengths and chain limits (4 to 4096 candidates).
- LZ77 over the full 32 KiB window with hash chains; candidates are compared
  8 bytes at a time; length-3 matches further than 4 KiB back are dropped.
- Blocks of up to 32K symbols. Each block is written with whichever is
  smallest: dynamic Huffman (section 3.2.7), fixed Huffman (3.2.6) or stored
  (3.2.4, split at 64 KiB).
- Dynamic codes are length-limited Huffman codes (15 bits; 7 for the
  code-length code), built from symbol frequencies and rebuilt with halved
  frequencies when too deep. Code lengths are run-length coded with
  symbols 16/17/18 and `HLIT`/`HDIST`/`HCLEN` are trimmed.
- Output is within about 1.5% of zlib at the same level (slightly smaller
  than `zlib -6` on the test corpus), and every level decodes with Python's
  `zlib`/`gzip`.

**Safety**
- Output is capped at `MAX_OUTPUT` (1 GiB) to guard against decompression
  bombs (`InflateError::TooLarge`). The initial `Vec` reservation is
  bounded to 16 MiB, so a tiny hostile input cannot reserve much memory.

## Design

| File | Contents |
|------|----------|
| [src/lib.rs](src/lib.rs) | Public API: `inflate`, `zlib_decompress`, `zlib_decompress_lossy`, `gunzip`, `InflateError`, `MAX_OUTPUT`; zlib/gzip header parsing and trailer checks |
| [src/inflate.rs](src/inflate.rs) | The decoder: `Bits` bit reader, `Huffman` tables, the `inflate_into` block loop, and `stored` / `dynamic_tables` / `compressed` |
| [src/checksum.rs](src/checksum.rs) | CRC-32 and Adler-32 |
| [src/compress.rs](src/compress.rs) | `BitWriter`, the hash-chain `Matcher` (greedy and lazy parsing), Huffman code construction, the per-block dynamic/fixed/stored choice, zlib and gzip wrappers |

Data flow: each container function validates its header, then calls
`inflate::inflate_into(body, &mut out, limit)`. That function appends to
`out` and returns how many input bytes the DEFLATE stream used. The container
reads its trailer from that position. For gzip, the loop then continues with
the next member. Matches may not reach back past where `out` stood when the
member started. On error, `out` keeps everything decoded so far, which is
what the lossy variant returns.

Notable techniques:
- **Two-level table-driven Huffman decoding.** A primary table resolves
  codes of up to 10 bits (literal/length) or 8 bits (distance) in one lookup.
  Longer codes go through a second-level sub-table. Entries pack
  `symbol << 8 | flag | length` into a `u32`.
- **64-bit LSB-first bit buffer.** It is refilled to at least 56 bits, which
  is enough for a whole literal/length + extra + distance + extra sequence
  (48 bits) without another refill.
- **Literal fast path.** After a literal, a second symbol is decoded from the
  bits already in the buffer before the loop goes round again.
- **Indexed output.** Inside a compressed block the output `Vec` is grown
  (zero-filled, geometrically) at least two maximal matches past the logical
  end, and bytes are stored by index: no capacity check per literal. The
  `Vec` is cut back to the logical length on every exit, including errors.
- **Match copy specialisations.** Non-overlapping matches use
  `copy_within`, distance-1 runs use `fill`, and other overlapping patterns
  copy in chunks that double in size (the copied region is periodic).
- **Fixed tables are cached.** They are built once per stream, not per block.
- **Slicing-by-16 CRC-32.** It uses sixteen 256-entry tables computed in a
  `const`. Adler-32 sums in 5552-byte chunks so the modulo runs rarely.
- **Compressor.** A 15-bit multiplicative hash of 3 bytes indexes chain
  heads; `prev` links positions within the window. Tokens are buffered per
  block so that the code can be chosen from the block's real frequencies.

## Status

| Area | State |
|------|-------|
| Inflate (all block types), zlib, gzip incl. multi-member | Solid; verified against Python `zlib`/`gzip` output and a 4 MB stream |
| Malformed/truncated input | Solid; typed errors, never panics (fuzz tests below) |
| Lossy zlib decoding | Works; used by PNG and WOFF |
| Compressor (levels 0-9, dynamic Huffman, lazy matching) | Solid; round trips at every level, decodes with Python `zlib` |

Missing / known limitations:
- No streaming or incremental API. Input and output are whole in-memory
  buffers.
- No zlib preset dictionaries (`FDICT` is rejected).
- gzip header metadata (file name, mtime, comment) is discarded.
- The compressor has no block splitting by statistics (blocks end every 32K
  symbols), no optimal parsing (zlib-ng/zopfli style) and no
  `Z_RLE`/`Z_FILTERED` strategies; output is a little larger than zlib's on
  some inputs.
- Inflate is scalar Rust without `unsafe` or SIMD; libdeflate-style tricks
  (packed length bases in table entries, word-at-a-time match copies past
  the end) are not used.

## Testing

[tests/inflate.rs](tests/inflate.rs) (11 tests) covers: checksums (CRC-32
bitwise reference and Adler-32 against its definition around chunk
boundaries), zlib streams at levels 0/1/6/9, raw streams (fixed and
sync-flushed), multi-member gzip with header fields, a 4 MB gzip file, round
trips through the compressor, hand-made classic streams, truncated input,
the lossy prefix, corrupt input and the output cap.

[tests/compress.rs](tests/compress.rs) (6 tests): every level 0-9 round trips
through `inflate`, `zlib_decompress` and `gunzip` on empty, tiny, text,
noise, mixed and PNG-like data; sizes drop with level; the dynamic code beats
fixed Huffman and stays within 5% of `zlib -6`; incompressible data is
stored; matches at the 32 KiB window edge; FHCRC checking.

[tests/fuzz.rs](tests/fuzz.rs) (2 tests): 30,000 mutations (bit flips,
overwrites, insertions, deletions, truncation, splices, header damage) of
stored, fixed and dynamic streams through every decoder, checking the lossy
limit and determinism; plus 4,000 random streams steered at each block type
and wrapped as zlib and gzip.

The fixtures in [tests/data](tests/data) were produced by Python's
`zlib`/`gzip`. [tests/data/generate.py](tests/data/generate.py) regenerates
them. It mirrors the deterministic `corpus()` generator in the tests.

```sh
cargo test -p slop_deflate
```

[tests/speed.rs](tests/speed.rs) is an ignored throughput test (inflate per
data set and level, CRC-32, Adler-32). Run it with optimisations:

```sh
CARGO_PROFILE_DEV_OPT_LEVEL=3 cargo test -p slop_deflate --test speed -- --ignored --nocapture
```

## Debugging

- `SLOP_DEFLATE_CORPUS=<dir>` makes the `external_corpus` test decode every
  `name.gz` / `name.zz` / `name.raw` file in `<dir>` and compare the result
  against `name`. It prints the size and decode time for each file. Without
  the variable, the test is a no-op.

  ```sh
  SLOP_DEFLATE_CORPUS=/path/to/files cargo test -p slop_deflate external_corpus -- --nocapture
  ```
