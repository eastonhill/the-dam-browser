# slop_url

URL parsing for SlopBrowse, written from scratch with no dependencies. It implements
the parser of the [WHATWG URL Standard](https://url.spec.whatwg.org/). Every URL the
browser handles goes through this crate before it is used anywhere else in the pipeline
(**fetch** -> HTML parse -> CSS parse -> style -> layout -> paint, with JS alongside).
That covers the address you type, `<a href>`, `<link>`, `<img src>`, form actions, script
and module specifiers, and cookie domains and paths. `slop_net` uses it to build HTTP
request lines and to decode `data:` and `file:` URLs. The `slopbrowse` shell uses it to
resolve links, forms, ES modules and `#fragment` navigation.

## Features

The parser is the spec's [basic URL parser](https://url.spec.whatwg.org/#concept-basic-url-parser)
state machine (no state override, UTF-8 only). It passes all 915 representable cases of the
WPT [`urltestdata.json`](https://github.com/web-platform-tests/wpt/blob/master/url/resources/urltestdata.json)
suite (see Testing).

**Parsing**
- Leading and trailing C0 control characters and spaces are trimmed. Tab, CR and LF are
  removed anywhere in the input.
- Every spec state: scheme, no-scheme, special relative/authority, relative and relative
  slash, special authority slashes, authority (userinfo split at the *last* `@`, a repeated
  `@` becomes `%40`), host, port, the four `file` states, path start, path, opaque path,
  query and fragment.
- Special schemes are `http`, `https`, `ws`, `wss`, `ftp` and `file`, with their default
  ports (80/443/80/443/21). A port equal to the default is dropped; ports above 65535 fail.
- Special schemes accept `\` as a path separator and any number of slashes after the
  scheme. `http:foo` against an `http` base is relative.
- URLs with an opaque path (`mailto:`, `data:`, `javascript:` ...) keep their path with C0
  percent-encoding; a space right before `?` or `#` becomes `%20`.
- Non-special URLs without a host whose path starts with `//` serialise with `/.`
  (`web+demo:/.//not-a-host/`), so the href re-parses to the same URL.

**Hosts** ([src/host.rs](src/host.rs))
- IPv4 with the legacy forms: decimal, `0x` hex and `0` octal parts, fewer than four parts
  (`0x7f.1`, `2130706433`), a trailing dot; out-of-range parts fail. A host whose last label
  is numeric must be a valid IPv4 address (`http://1.2.3.4.5/` fails).
- IPv6: the full spec parser (compression, embedded IPv4 such as `::ffff:1.2.3.4`) and the
  canonical serialiser (lower-case, first longest zero run compressed: `[0:0::1]` becomes `[::1]`).
- Opaque hosts for non-special schemes: forbidden host code points fail, the rest is
  C0 percent-encoded.
- Domains: percent-decoded, then domain-to-ASCII, then the forbidden domain code point check.

**IDNA** ([src/idna.rs](src/idna.rs)): a UTS #46 subset with Punycode (RFC 3492) both ways
- Mapping: Unicode lower-casing, fullwidth ASCII (`Ｇｏ` -> `go`, `０Ｘｃ０` -> `0xc0`), the
  mathematical alphanumeric letters and digits, the full stops `。` `．` `｡`, NBSP and the
  ideographic space (which then fail as forbidden).
- Ignored code points are removed (soft hyphen, zero-width space, word joiner, BOM,
  variation selectors).
- Disallowed code points fail: C1 controls, noncharacters, private use, U+FFF9-U+FFFD
  (so invalid percent-encoded UTF-8 in a host fails).
- `xn--` labels must decode as Punycode to a non-ASCII, already-mapped label.
- A label may not start with a combining mark; ZWJ/ZWNJ need a preceding virama.
- `Url::host_unicode()` decodes `xn--` labels for display.

**Paths, query, fragment**
- Dot segments, including `%2e`, `.%2e`, `%2e.` and `%2e%2e`, are resolved while parsing.
- The spec's percent-encode sets: C0 control, fragment, query, special-query (adds `'`),
  path (adds `?` `^` `` ` `` `{` `}`) and userinfo. Non-ASCII text is encoded as UTF-8.

**`file:` URLs**
- Windows drive letters: `file:c:\foo` -> `file:///c:/foo`, `C|` -> `C:`, a drive letter is
  never popped by `..`, and drive letters are inherited from a `file:` base.
- `localhost` becomes the empty host.

**Relative resolution**
- `Url::join` and `Url::parse_with_base` follow the spec states, so every WPT relative case
  (scheme-relative, absolute-path, query-only, fragment-only, empty input, `file:` bases,
  opaque-path bases accepting only `#fragment`) behaves as in browsers.

## Design

[src/lib.rs](src/lib.rs) holds `Url`, `ParseError`, the `Parser` state machine and the
percent-encode sets. [src/host.rs](src/host.rs) is the host parser (IPv4, IPv6, opaque
hosts). [src/idna.rs](src/idna.rs) is domain-to-ASCII and Punycode. Both are private modules.

- `Url` stores every component already serialised: `scheme`, `username`, `password`,
  `host: Option<String>`, `port: Option<u16>`, `path`, `opaque_path`, `query` and
  `fragment`. Read them through the accessors. `Display` writes the href, and
  `FromStr` wraps `Url::parse`. Because the stored strings are canonical, `PartialEq`
  compares URLs by their normalised form.
- `ParseError` has the variants `Empty`, `RelativeWithoutBase`, `MissingHost`,
  `InvalidHost` and `InvalidPort`. It implements `Display` and `std::error::Error`.
- URL API getters: `host_with_port()` (`host`), `host()` (`hostname`), `path()`
  (`pathname`), `search()`, `hash()` and `origin()` (tuple origins for
  http(s)/ws(s)/ftp, `blob:` URLs take their inner URL's origin, everything else is `"null"`).
- Helpers: `request_target()` (path plus query for the HTTP request line, with `/` when the
  path is empty), `port_or_default()`, `without_fragment()`, `has_opaque_path()` and
  `host_unicode()`.
- Free functions: `is_special(scheme)`, `default_port(scheme)` and `percent_decode(s)`.
  `percent_decode` returns raw bytes and leaves invalid escapes untouched.

Parsing flow:

```
parse_with_base(input, base)
  -> trim C0/space, strip tab/CR/LF, collect code points
  -> Parser::run: one loop over the code points, switching on State
       (a pointer that states may move back, as in the spec)
       host states -> host::parse -> IPv6 | opaque | idna::domain_to_ascii -> IPv4?
       path state  -> segment list (dot segments, drive letters)
  -> serialise the components into Url
```

The parser keeps the path as a list of segments while running and joins it once at the
end. A base URL's path is split back into segments when it is needed for resolution.

## Status

| Area | State |
|------|-------|
| Basic URL parser (all states, no state override) | Solid: all 915 representable WPT `urltestdata.json` cases pass |
| IPv4 / IPv6 hosts | Solid: spec parsers and serialisers |
| `file:` URLs incl. Windows drive letters | Solid |
| Percent-encode sets, dot segments, relative resolution | Solid |
| IDNA | Partial: the mapping, validity and Punycode rules above. No full UTS #46 mapping table (most compatibility mappings beyond the ones listed are missing), no NFC normalisation, no bidi rule (CheckBidi), CONTEXTJ only approximated |
| Validation errors | Missing: the spec's non-fatal validation errors are not reported |
| Setters / state override (`url.pathname = ...`) | Missing |
| Non-UTF-8 query encodings | Missing (queries are always UTF-8) |
| `URLSearchParams`, `blob:` URL store | Not part of this crate |

## Testing

- `tests/wpt.rs`, `wpt_urltestdata`: runs the vendored WPT
  [tests/data/urltestdata.json](tests/data/urltestdata.json) (234 KB, read with a small
  JSON reader inside the test). Each case checks failure, or href plus the protocol,
  username, password, host, hostname, port, pathname, search, hash and origin getters.
  Cases whose strings contain lone surrogates cannot be Rust strings and are skipped.
  Run with `--nocapture` to see any `FAIL` lines and the pass count.
- `tests/wpt.rs`, `mutated_inputs_never_panic_and_round_trip`: mutates every WPT input
  12 times (inserting URL-significant characters, deleting, duplicating), parses with and
  without bases, and checks no panic and that `parse(href).href == href`.
- Unit tests in `src/lib.rs` (basics, dot segments, RFC 3986 relative examples, errors,
  IPv4, IPv6, `file:`, getters and origin, IDNA, decoding), `src/host.rs` (IPv4 forms,
  IPv6 round trips) and `src/idna.rs` (RFC 3492 examples, decode round trips, the UTS #46
  subset).

```sh
cargo test -p slop_url
cargo test -p slop_url --test wpt -- --nocapture   # show the WPT pass count
```

## Debugging

This crate does not read any `SLOP_*` environment variables. To debug URL handling, print
the parsed value with `{}` (canonical form) or `{:?}` (all fields).
