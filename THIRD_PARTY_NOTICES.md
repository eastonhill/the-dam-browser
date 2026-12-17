# Third-Party Notices

**The Dam Browser (TDB)** and the **SlopBrowse** engine are licensed under the [MIT License](LICENSE).

This repository incorporates or links against the following third-party data, test suites, and open-source Rust crates, each under its respective license.

---

## Embedded Data & Test Suites

### Mozilla Public Suffix List (`crates/slop_net/src/psl.rs`)
- **Source:** [Public Suffix List](https://publicsuffix.org/) (Mozilla Foundation)
- **License:** Mozilla Public License 2.0 ([MPL-2.0](https://mozilla.org/MPL/2.0/))
- **Note:** Only the Public Suffix List data in `crates/slop_net/src/psl.rs` is subject to the MPL-2.0; all other original source files remain under the MIT License.

### Unicode Character Database & CLDR Data
- **Location:** `crates/slopbrowse/src/intl_data/*.json`, `crates/slop_font/src/compose.rs`, `crates/slop_url/`
- **Source:** [Unicode Consortium](https://www.unicode.org/) (Unicode Standard & CLDR)
- **License:** [Unicode-3.0](https://www.unicode.org/license.txt) (`Copyright © 1991-2026 Unicode, Inc.`)

### Brotli Static Dictionary (`crates/slop_brotli/src/dictionary.bin`)
- **Source:** IETF [RFC 7932 Appendix A](https://www.rfc-editor.org/rfc/rfc7932) / [google/brotli](https://github.com/google/brotli)
- **License:** MIT License / public IETF specification table

### `html5lib-tests` (`crates/slop_html/tests/html5lib/`)
- **Source:** [html5lib/html5lib-tests](https://github.com/html5lib/html5lib-tests)
- **License:** MIT License (see `crates/slop_html/tests/html5lib/LICENSE`)

---

## Direct Rust Dependencies

All direct and transitive Cargo dependencies listed in `Cargo.lock` use permissive open-source licenses (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `BSL-1.0`, `Unlicense`, `Unicode-3.0`, `CDLA-Permissive-2.0`).

| Crate | Purpose | License |
| --- | --- | --- |
| [`rustls`](https://github.com/rustls/rustls) | TLS 1.2 / 1.3 | `Apache-2.0 OR ISC OR MIT` |
| [`ring`](https://github.com/briansmith/ring) | Cryptography (via `rustls` / QUIC) | `Apache-2.0 AND ISC` |
| [`webpki-roots`](https://github.com/rustls/webpki-roots) | Mozilla root CA bundle | `CDLA-Permissive-2.0` |
| [`winit`](https://github.com/rust-windowing/winit) | Native windowing & input | `Apache-2.0` |
| [`softbuffer`](https://github.com/rust-windowing/softbuffer) | Software framebuffer presentation | `MIT OR Apache-2.0` |
| [`arboard`](https://github.com/1Password/arboard) | System clipboard | `MIT OR Apache-2.0` |

## Dynamically Loaded System Libraries (Not Bundled)

At runtime, the browser optionally loads system libraries already installed on the user's machine (such as OpenGL/EGL/WGL, PulseAudio/PipeWire or WASAPI, and FFmpeg `libavcodec` / Windows Media Foundation for H.264 & AAC). None of these libraries are bundled in this repository or in release archives.
