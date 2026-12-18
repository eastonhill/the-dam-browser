<p align="center">
  <img src="icon.svg" alt="The Dam Browser (TDB) logo" width="112" height="112">
</p>

<h1 align="center">The Dam Browser (TDB)</h1>

<p align="center">
  <strong>Unapologetic AI slop. From scratch in Rust.</strong><br>
  An independent web browser built on the <strong>SlopBrowse</strong> engine — zero Chromium, WebKit, Gecko, Servo, or Ladybird.
</p>

<p align="center">
  <a href="https://github.com/eastonhill/the-dam-browser/releases"><strong>Download Latest Release</strong></a>
  &nbsp;·&nbsp;
  <a href="#build-from-source">Build from source</a>
  &nbsp;·&nbsp;
  <a href="#where-we-shine-vs-where-we-suck">Where we shine / suck</a>
  &nbsp;·&nbsp;
  <a href="#conformance--benchmarks">Benchmarks</a>
  &nbsp;·&nbsp;
  <a href="#inside-the-slopbrowse-engine">Architecture</a>
</p>

---

> [!WARNING]
> **Fair warning — experimental & unaudited.**
> Tabs and cross-site iframes run in OS-sandboxed per-site renderer processes by default (`Landlock`/`seccomp-bpf` on Linux, lockdown-level restricted low-integrity token + Job Object on Windows, plus an isolated `--media-process`), **but** TDB's custom Rust/JS/JIT/Wasm engines have **not** undergone a third-party security audit. Keep it for exploration, testing, and tinkering — **not** online banking, sensitive logins, or daily-driver passwords yet. See [SECURITY.md](SECURITY.md).

> [!NOTE]
> **100% open about being AI slop.**
> No pretending this is artisanal hand-carved C++: virtually all **~610,000 lines** across **22 Rust crates** were written by AI coding agents steered by a human, verified against official conformance suites (`test262`, `web-platform-tests`, `html5lib`), external open-source benchmarks, and real websites rather than line-by-line human code review.

---

## Why The Dam Browser?

An open web needs independent browser engines, not just more skins on top of Blink and V8. Like fellow independent efforts such as Ladybird and Servo, **The Dam Browser (TDB)** runs on its own from-scratch stack rather than wrapping Chromium, WebKit, or Gecko:

- **The Dam Browser (TDB)** is the browser you download and run — beaver branding, themes, UI, and a built-in content dam (ad & tracker blocker).
- **SlopBrowse** is the independent Rust browser engine underneath (`22` crates in `crates/` covering HTTP/1.1–HTTP/3 + QUIC, HTML5, CSS, layout, JS + two-tier JIT, WebAssembly, GPU compositing, media codecs, and OS sandboxing) — think Chrome vs. Chromium.
- **Says what it is:** TDB identifies honestly and never spoofs Chrome's User-Agent to sneak past bot checks.

<p align="center">
  <img src="assets/architecture-layers.svg" alt="What The Dam Browser contains. The browser (TDB) holds the window and UI, the content dam for ad and tracker blocking, and your profile, around the SlopBrowse engine. The engine holds the network stack, web pages (HTML, CSS, layout), JavaScript and WebAssembly, drawing (GPU, fonts, SVG), images, video and audio, and the process and sandbox layer, each with its crates." width="720">
</p>

## Download & Build from Source

Pre-built binaries for **Linux (x86_64)** and **Windows (x86_64)** are published under [**Releases**](https://github.com/eastonhill/the-dam-browser/releases) in both standard and **portable** (`-portable`) archives.

### Portable mode

Place a `portable.txt` file next to the `slopbrowse` binary (already included in the `-portable` release archives) to store the entire browser profile (settings, bookmarks, history, cookies, cache, logs) in `./profile/` beside the binary instead of your OS user data folder (`%LOCALAPPDATA%\SlopBrowse` on Windows, `~/.local/share/slopbrowse` on Linux). Setting `SLOP_PROFILE` still overrides both.

### Package managers (Linux & Windows)

Ready-to-use manifests for **Arch Linux (AUR)**, **Flatpak / Flathub**, **Windows Winget**, and **Scoop** live in [`packaging/`](packaging/README.md) and are also stamped with release SHA-256 checksums on every GitHub Release (`*-packaging-manifests.tar.gz`).

### Build from source

Requires a current stable Rust toolchain (edition 2024):

```sh
git clone https://github.com/eastonhill/the-dam-browser.git
cd the-dam-browser
cargo build --release
./target/release/slopbrowse https://example.com
```

Run tests:

```sh
cargo test -p slopbrowse
```

On Linux, X11/Wayland, OpenGL/EGL, PulseAudio/PipeWire, and FFmpeg (`libavcodec` for H.264/AAC) are loaded dynamically at runtime if present — no extra system `-dev` packages are required to build.

---

## Where we shine vs. Where we suck

| Where we shine | Where we suck |
| --- | --- |
| **100.000% core `test262`** (`42,115 / 42,115`, **0 failures**) & **99.7% `intl402`**, **100% `html5lib-tests`**, **100% Wasm GC & JSPI**, **100% `IdnaTestV2`** (Unicode 17/18). | **No third-party security audit**, no HSTS preload list, no signed auto-updates, no continuous fuzzing yet. |
| **Own two-tier x86-64 JS JIT** (Baseline + Optimizing): `slop_js` bench down to **0.25 s** (14.3× faster than start), beats Node v24 V8 geomean on `compare.js` (`0.70×` / `1.43×` faster), and beats Chrome on **DBMonster** (**60.9 vs. 50.1 fps**) and several **WebKit Layout** float/deep-nesting benchmarks (up to 9.4× faster). | **Heavy real-world JS/framework benchmarks still trail Chrome hard:** on Linux, **Speedometer 3** is **~1.0** vs. Chrome's **19.6** (~20× gap), **StyleBench 0.4** is ~9× slower, and **Octane 2.0** (11-subtest subset) is **1,710** vs. Chrome's **64,854** (polymorphic OOP/hot loops). |
| **Full modern network stack from scratch:** HTTP/1.1, HTTP/2, **and QUIC v1 / QPACK / HTTP/3 with 0-RTT** (`slop_quic`, zero extra Cargo deps beyond `rustls`), plus native ad & tracker blocking (`EasyList`, `EasyPrivacy`, element hiding). | **Bot walls & web compat gaps:** Google Search and Cloudflare-gated sites treat TDB as a bot; the whole WPT checkout scores **72.1%** (64,391 tests, Dec 18; `css/` 76.7%, `html/` 68.9%) and Interop 2023–2026 sits at **67–85%** — plenty of edge cases remain. |
| **Small, fast & multi-process sandboxed:** ~17 MB compressed release archive (~29× smaller than Chrome's install dir), **16.8× faster** minimal cold start on Linux (`16 ms` vs. `264 ms`; 8.0× on Windows), per-site OS-sandboxed renderers, OOPIFs, isolated `--media-process`, and ChaCha20-Poly1305 encrypted cookie storage. | **Missing platform features:** no WebGL 2 / WebGPU, no WebRTC / WebTransport, no full background Service Workers, no browser extensions, no DRM, and no macOS build yet. |
| **Real modern web, 3,170-app stress suite & media:** 37/37 checked real-world site tasks passing, **3,168 / 3,170** stress/compat apps passing head-to-head against Chrome (0 crashes), YouTube plays with synced audio (own VP9 + Opus via MSE), Web Audio 1.1 (**97.8%** WPT subtests), and AVIF/HEIC/JPEG XL image decoding. | **Not a daily driver yet** — YouTube watch pages still take patience, some GPU/WGL drivers have rough edges, and it remains a fast-moving engineering experiment. |

---

## Conformance & Benchmarks

Measured against official suites and external open-source benchmarks (full run of every suite on **Dec 18, 2026** unless dated otherwise):

### Standards & Conformance

| Suite | Area | Result |
| --- | --- | --- |
| **Unit tests** | `cargo test --workspace` (all 22 crates) | **2,308 passed, 0 failed** |
| **test262** | Core (`language` + `built-ins` + `annexB`) | **42,115 / 42,115 (100.000%, 0 failures)** |
| **test262** | `intl402` | **1,078 / 1,081 (99.7%)** · `99.97%` match vs. Node v24 ICU 78.3 |
| **html5lib-tests** | Tokenizer & tree construction | **100%** |
| **WPT** | `encoding/` · `url` (`IdnaTestV2`) | **99.7%** (1,332 tests) · **100.0%** (2,676/2,676) |
| **WPT** | `css/css-typed-om` · `IndexedDB` | **98.9%** · **98.8%** (630 tests) |
| **WPT** | `css/css-ui` · `css/css-flexbox` · `css/css-images` | **95.0%** · **95.1%** · **86.5%** |
| **WPT** | `dom/nodes` · `dom/events` · `html/dom+semantics` | **96.3%** · **94.7%** · **96.6%** subtests |
| **WPT** | `wasm/` (`gc`, `jsapi/jspi`, `core`) | **100.0%** GC & JSPI · **95.1%** `wasm/core` |
| **WPT** | `webaudio` (HTTPS) | **83.3%** files · **97.8%** subtests (5,654/5,783; `audioworklet` 96.0%) |
| **WPT** | Whole checkout (64,391 tests) | **72.1%** (44,158 pass; 1,907,094 / 2,021,717 subtests; 18 crashes) |
| **WPT** | `css/` (35,379 tests) · `html/` (10,350 tests) | **76.7%** · **68.9%** |
| **Interop** | 2023 / 2024 / 2025 / 2026 | **79.7% / 84.8% / 67.2% / 71.2%** |
| **Real-world corpus** | 38 sites (Dec 14) + 3,170-app stress suite vs. Chrome | **37 / 37** checked site tasks (100%) · **3,168 / 3,170** stress apps (Chrome 3,155), 0 crashes |

### Performance vs. Chrome & Node (V8)

| Benchmark | TDB (SlopBrowse) | Reference | Notes |
| --- | --- | --- | --- |
| **Minimal HTML cold start** (`--dump`) | **15.7 ms** (Linux) · 82.3 ms (Windows) | 264.3 ms (Chrome 157, Linux) · 661.7 ms (Chrome 158, Windows) | **16.8× faster** on Linux · 8.0× on Windows |
| **JS microbenchmarks** (`compare.js`) | **262 ms** (0.25 s `slop_js` bench) | 318 ms (Node v24 V8) | **1.43× faster geomean** (beats V8 on 7/12) |
| **DBMonster** (`vanilla-optimized`, 100 rows) | **60.9 fps** | 50.1 fps (Chrome) | **1.22× faster** |
| **WebKit Layout Perf** (`floats_20_100` / `deep-nesting`) | **9.5 ms / 63.1 ms** | 89.4 ms / 66 s timeout (Chrome) | **9.4× faster** on floats; trails Chrome on flexbox micro-loops |
| **Speedometer 3 / 3.1** (all 20/20 workloads) | **0.996** (Linux) · **1.663** (Win GPU) | 19.56 (Chrome, Linux) | 0 crashes; ~20× gap on Linux — active optimization target |
| **WebKit StyleBench 0.4** | **~6 runs/min** (after 3.1× gain) | 53.8 runs/min (Chrome) | 0 errors; ~9× gap |
| **Octane 2.0** (11-subtest subset) | **1,710** | 64,854 (Chrome) | Honest look at remaining JIT gaps (`DeltaBlue`/`RayTrace`/`Richards`) |

---

## Inside the SlopBrowse Engine

Everything is home-made across **22 Rust crates** (`crates/`):

- **Networking & Blocking:** URL Standard (Unicode 17/18 UTS #46 IDNA, `URLPattern`), HTTP/1.1, HTTP/2 (ALPN, dynamic HPACK), **QUIC v1 + QPACK + HTTP/3 with 0-RTT** (`slop_quic`), own DEFLATE/gzip & Brotli decoders, WebSocket, SSE, cookies (PSL, schemeful `SameSite`, CHIPS), HTTP cache, and Adblock Plus filter engine (`EasyList`, `EasyPrivacy`, regional lists, element hiding).
- **HTML, CSS & Layout:** WHATWG HTML5 & XML parser + arena DOM, CSS Syntax 3 (`:has()`, `@layer`, `@container` incl. `style()`/`scroll-state()`, `@scope`, `@starting-style`, Anchor Positioning, View Transitions 1 & 2, CSS Gaps), Cascade (`oklch`/`lab`/`display-p3`, `color-mix()`, `contrast-color()`, `calc()`, Typed OM), Block/Inline/Floats/Flexbox/Grid/Subgrid/Tables/Multi-column/Fragmentation/Vertical writing modes/Bidi.
- **JavaScript & WebAssembly:** ES2025/ES2026 engine with bytecode VM, two-tier x86-64 Baseline + Optimizing JIT, GC, ES modules, `Worker`/`SharedWorker`, `SharedArrayBuffer`/`Atomics`, WebCrypto (incl. Argon2, X448, Ed448), and WebAssembly (1.0, SIMD, exceptions, tail calls, memory64, threads, GC, JSPI).
- **Graphics, Fonts & Media:** API-independent 2D GPU compositor (OpenGL 3.3 / GLES 3.0) + software fallback, WebGL 1, TrueType/CFF/WOFF2/Variable Fonts/COLR v1 emoji, full SVG renderer (incl. `<foreignObject>`), image decoders (PNG/APNG, JPEG, GIF, WebP, TIFF, AVIF, HEIC, JPEG XL), Web Audio 1.1 (`AudioWorklet`), and own WebM/MP4/Ogg demuxers + VP8, VP9, Opus, and Vorbis decoders wired to MSE.
- **Multi-process & Sandboxing:** Per-site renderer processes, IPC + shared memory (`slop_ipc`, `slop_shmem`), OOPIFs, OS sandbox (`slop_sandbox`: `Landlock`/`seccomp-bpf` on Linux; restricted lockdown token + Job Object on Windows), isolated `--media-process`, and ChaCha20-Poly1305 encrypted storage.

<p align="center">
  <img src="assets/architecture-processes.svg" alt="The processes of The Dam Browser. A privileged browser process holds the window, the network stack, the content dam, the profile, the GPU compositor and a broker. Through the broker it talks over IPC and shared memory with one sandboxed renderer per site, where scripts, DOM, style, layout and paint run, and with a sandboxed media process that decodes H.264 and AAC." width="720">
</p>

### What is *not* written from scratch

Only minimal cryptography and OS/hardware glue:
- **TLS:** [`rustls`](https://github.com/rustls/rustls) + `webpki-roots` (behind a swappable `TlsConnector` trait, also used by `slop_quic`)
- **Windowing & Clipboard:** `winit`, `softbuffer` (software fallback), `arboard`
- **Runtime OS libraries (loaded dynamically if present):** OpenGL/EGL/WGL, PulseAudio/PipeWire or WASAPI for audio, and FFmpeg / Media Foundation for patent-encumbered H.264 & AAC video/audio decoding (VP8, VP9, Opus, and Vorbis are decoded by our own code).

## License

Licensed under the [MIT License](LICENSE). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party data and dependency licenses.

---

<p align="center">
  <em>The Dam Browser (TDB) — gnawing through the modern web, one Rust crate at a time.</em>
</p>
