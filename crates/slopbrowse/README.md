# slopbrowse

The browser itself: the binary that ties every other SlopBrowse crate together.
It fetches a page (`slop_net`), decodes and parses it (`slop_html`), collects and
fetches its style sheets, images and web fonts (`slop_css`, `slop_image`,
`slop_svg`), runs its scripts against the DOM (`slop_js`), styles it
(`slop_style`), lays it out (`slop_layout`) and paints the display list plus the
browser chrome into a pixel buffer (`slop_gfx`). It is the only crate with
platform dependencies, and only as glue: `winit` for the window and input,
`softbuffer` to present pixels, `arboard` for the clipboard. Everything visible,
including tabs, toolbar and console, is drawn by SlopBrowse's own painter.

```sh
slopbrowse [url]                                         # open a window
slopbrowse --dump <url>                                  # print the laid-out text
slopbrowse --source <url>                                # print the HTML as fetched
slopbrowse --dom <url>                                   # print the DOM after scripts ran
slopbrowse --screenshot <url> <out.png> [w] [h] [scroll-y]   # render off-screen to PNG
slopbrowse --watch <url> [seconds]                       # run a page without a window and report how its media play
# add --no-js to any of these to skip scripts
```

## Features

**Loading**
- Page decoding: charset from `Content-Type`, then a `<meta charset>` sniff in the first 1024 bytes; UTF-8 and Windows-1252 only.
- `text/*`, JSON and JavaScript shown as `<pre>`; a bare image shown on its own page; other types get a message page.
- `<base href>`; `<style>` and `<link rel=stylesheet>` in document order (also inside shadow trees, scoped to them), `@import` up to depth 4 with media queries, `url()`s made absolute per sheet.
- Images: `<picture>`/`<source>`, `srcset` (HTML 4.8.4.3, simplified: picks the smallest candidate covering ~800 w), `src`, lazy-loader `data-src`; CSS background and mask images; SVG images kept as vectors and re-rendered at drawn size.
- `@font-face` web fonts (up to 16); unparsable fonts fall back to the next family.
- Resource fetches run on 8 threads; caps on sheets (128), images (300, 32 MiB each), backgrounds and masks (200), scripts (80, 8 MiB each).
- Reload (F5) bypasses the HTTP cache; forms submit with GET or POST (urlencoded, multipart or text/plain).

**Scripts** ([src/script.rs](src/script.rs), [src/prelude.js](src/prelude.js), [src/intl.js](src/intl.js))
- Classic and module scripts, `<noscript>` parsed as text when scripting is on.
- Scripts that scripts insert (`createElement('script')`): inline ones run at once, `src` ones are fetched and run in a task of their own, then `load`/`error`.
- Off-screen renders let a loaded page keep running its timers, as the window would, until its DOM has been unchanged for 2 s (at most 30 s).
- Module graphs: import maps (`imports` only), specifier resolution, and a breadth-first parallel prefetch of static imports and `import("literal")` in inline scripts ([src/modules.rs](src/modules.rs)).
- Web platform written in JavaScript on two native objects, `__dom` (node arena by id) and `__host` (timers, URLs, cookies, network, viewport): Node/Element/Document, events with capture/bubble, shadow roots, `DOMParser`, `XMLSerializer`, `CSSStyleSheet`, computed styles, geometry (lays the page out on demand, within a budget of 2 s plus a quarter of the time the page is open), `fetch`/`XMLHttpRequest`/`Headers`/`Request`/`Response` (binary and stream bodies too), streams, `TextEncoder`/`Decoder`, `URL`, `FormData`, `Blob`, `AbortController`, `localStorage`/`sessionStorage`, `IntersectionObserver`, `ResizeObserver`, `requestAnimationFrame`, timers, `location`/navigation.
- A small `Intl` (ECMA-402): numbers and dates in en-US, en-GB, sv, nb, da, de, fr and es, in local time or UTC; plural, relative time, list, collation.
- `<canvas>` 2D context (HTML 4.12.5.1) drawing into a native bitmap ([src/canvas.rs](src/canvas.rs), bindings in [src/canvas_js.rs](src/canvas_js.rs) as a third native object, `__canvas`): `fillRect`/`strokeRect`/`clearRect`; paths (`moveTo`, `lineTo`, quadratic and cubic curves, `arc`, `arcTo`, `ellipse`, `rect`, `roundRect`, `closePath`) and `Path2D` (incl. SVG path data); `fill` (nonzero/evenodd), `stroke` with width, caps, joins, miter limit and dashes; colours, linear/radial/conic gradients and patterns; `save`/`restore`, transforms, `clip`, `globalAlpha`, compositing operators (Porter-Duff, `lighter`, `multiply`/`screen`/`darken`/`lighten`); shadows; `fillText`/`strokeText`/`measureText` in the system fonts with `textAlign`/`textBaseline`/`maxWidth`; `drawImage` from canvases, images and bitmaps; `getImageData`/`putImageData`/`createImageData`; `isPointInPath`/`isPointInStroke`; `toDataURL`/`toBlob` (PNG); `createImageBitmap`. Paths are flattened and stroked with `slop_svg::path` and rasterized with its anti-aliased rasterizer. Drawn bitmaps go to the window as the images of their `<canvas>` nodes, and layout shows them as replaced elements.
- `<video>` and `<audio>` with sound ([src/media.rs](src/media.rs)): the file (WebM, or MP4 with `vp08`/`vp09`) is fetched whole and demuxed with `slop_media`, the first VP8 or VP9 track is decoded on a background thread into a queue of 4 RGBA frames, and the first Opus or Vorbis track (Opus only in MP4; Opus mapping families 0 and 1 and Vorbis, up to 8 channels, reordered from Vorbis to WAVE order) on another thread into the audio output ([src/audio.rs](src/audio.rs): WASAPI on Windows, a real-time null sink elsewhere or without a device), keeping 0.75 s queued. Opus pre-skip (`CodecDelay`), `DiscardPadding` and the 80 ms seek pre-roll are honoured. `playbackRate` from 0.25 to 4 plays with sound: the decoded samples go through a WSOLA time stretcher ([src/timestretch.rs](src/timestretch.rs)) that keeps the pitch (or, with `preservesPitch = false`, a resampler that shifts it), bypassed at exactly 1; a rate change re-anchors the sound at the current position like a seek, so the new rate is heard at once and `currentTime` does not jump. The audio output's position as heard, mapped back through the stretcher, is the media clock and video frames follow it (so they play at the rate too); without sound (no decodable track, no output, `playbackRate` outside 0.25..4, which is muted as in Chrome and Firefox, or after a short audio track has played out) the wall clock runs at the rate from the last position. `play`/`pause`/seeks/`loop`/`ended` drive the output (seeks flush it and restart decoding a little before the target), `volume`/`muted` (and the `muted` attribute) set its gain. `SLOP_DEBUG_AUDIO=1` logs the output opened and the sound pushed on stderr. The current frame goes to the window as the `<video>` node's picture, like a canvas bitmap, replacing the poster and honouring `object-fit`. `HTMLMediaElement` in the prelude: `play()` (promise), `pause()`, `load()`, `currentTime` (seek: from the key frame before, decoding forward), `duration`, `paused`, `ended`, `seeking`, `loop`, `muted`/`defaultMuted`, `volume`, `playbackRate`, `preservesPitch`, `autoplay`, `readyState`, `networkState`, `buffered`, `seekable`, `error`, `currentSrc`, `videoWidth`/`videoHeight`, `canPlayType()` (only what we decode), `new Audio()`, and the events from `loadstart` to `ended`, `timeupdate` 4 times a second. With `controls`, a play/pause sign and a time bar are drawn over the frame and a click toggles playback. Pages with media elements get a script thread even without scripts; with scripts off (`--no-js`) only the poster shows.
- Media Source Extensions ([src/mse.rs](src/mse.rs), W3C MSE): `MediaSource` (`readyState`, `duration`, `addSourceBuffer`/`removeSourceBuffer`, `endOfStream(error)`, `setLiveSeekableRange`, `isTypeSupported` advertising only what we decode: `video/webm` VP8/VP9/Opus/Vorbis, `audio/webm` Opus/Vorbis, `video/mp4` `vp08`/`vp09`/Opus, `audio/mp4` Opus; `sourceopen`/`sourceended`/`sourceclose`), `ManagedMediaSource` as a subclass that is always streaming, `SourceBuffer` (`appendBuffer`, `abort`, `remove`, `changeType`, `buffered`, `mode` segments/sequence, `timestampOffset`, `appendWindowStart`/`End`, `updating`, and `updatestart`/`update`/`updateend`/`error`/`abort` each from a task of its own) and `SourceBufferList` (`sourceBuffers`, `activeSourceBuffers`, add/remove events). An element takes a MediaSource through a blob URL from `URL.createObjectURL(mediaSource)` or through `srcObject`. Appended bytes go through the incremental WebM and MP4 demuxers of `slop_media` (init segments, then Clusters or `moof`+`mdat`), and each coded frame through the coded frame processing (MSE 3.5.8: `timestampOffset`, sequence mode, discontinuities, append window, random access points, overlapping frames and their dependants) into a per-track store sorted by time, which the decoding threads read with cursors, waiting when it runs dry. Metadata comes once every SourceBuffer has its init segment; decoding starts (also after a seek) once the position is buffered; readyState follows the buffered ranges around the position (`waiting` when playback runs out of data, `canplay`/`playing` when more comes); `remove()` and replaced frames under the decoders restart them at the position; `duration` follows the MediaSource's, and `endOfStream()` lets playback reach `ended` (with an error: a `MediaError`). `buffered`/`seekable` follow MSE 2.4.4.
- `<img>` elements a script waits on (`load`/`error` listeners, `decode()`) are fetched and decoded on the script thread so they can be drawn; `naturalWidth`/`naturalHeight`/`complete` report them.
- Limits: 3 s per task, 8 s per page load, 256 MiB heap, 5 s fetch timeout; runaway scripts are stopped.
- Limits: 10 s per task, 8 s per page load (timers wait until it has loaded), 256 MiB heap, 5 s fetch timeout; runaway scripts are stopped.
- Recovery heuristics: if all module scripts fail, the page is re-parsed with scripting off and only classic scripts run; if scripts shrink the visible text below a fifth, the server's HTML is shown instead.

**Forms** ([src/forms.rs](src/forms.rs), HTML 4.10.21)
- Text fields, checkboxes, radios, `<select>` (incl. `multiple` and `<optgroup>`), labels, `form=` attribute, submitter `formaction`/`formmethod`/`formenctype`/`formnovalidate`.
- Entry list (4.10.21.4): every selected option of a multiple select, options in disabled optgroups and controls in disabled fieldsets left out, empty file inputs, `_charset_`, `dirname`, image-button coordinates.
- Encodings (4.10.21.8): `application/x-www-form-urlencoded`, `multipart/form-data` (RFC 7578, HTML's name escaping) and `text/plain`, line breaks normalized to CRLF; GET keeps the action's fragment.
- Interactive validation before submitting (unless `novalidate`/`formnovalidate`), using `slop_css::validity`; `pattern` is matched with `slop_js`'s regex engine (`v` flag, whole value).
- Implicit submission (Enter in a field) clicks the default button, or submits when at most one field blocks it (4.10.21.2).
- Scripted pages submit through the page (`__submit` in [src/prelude.js](src/prelude.js)): validation with `invalid` events, a `SubmitEvent` with its submitter, a `formdata` event, then a navigation that carries the POST body.
- In scripts: `validity`/`willValidate`/`validationMessage`/`setCustomValidity`/`checkValidity`/`reportValidity`, `requestSubmit`/`submit`, `new FormData(form, submitter)` from the real entry list, `form.elements` with named access, `labels`/`label.control`, `select.value`/`selectedIndex`/`selectedOptions`/`options`/`add`/`remove`, `option.selected`/`index`/`text`, `textarea.value`, `input.type`/`valueAsNumber`/`valueAsDate`; fetch/XHR send `FormData` as multipart.
- Clicks made by scripts (`click()`, dispatched click events) run activation behaviour: checkboxes and radios toggle before listeners and revert when cancelled, then fire `input`/`change`; labels forward to their control; submit/reset buttons, `<summary>` and links act.

**Window**
- Tabs (Ctrl+T/W/Tab/1-9, Ctrl+Shift+T, drag to move, restored at start), back/forward (Alt+arrows, scroll positions kept), address bar (Ctrl+L/Alt+D/F6) with a caret, selection, suggestions from history and bookmarks and inline completion, new tab page, history (Ctrl+H), bookmarks (Ctrl+D), downloads (Ctrl+J, a bar at the bottom, save link/image from the context menu), settings (`about:settings`), a ⋮ browser menu, context menu, certificate warning page, find in page (Ctrl+F) with highlights, zoom (Ctrl +/-/0), text selection and copy, link hover status bar, fragment scrolling, keyboard scrolling, a JS console (F12) that evaluates input in the page. A bug report button (Ctrl+Shift+B) saves a description with everything about the shown page - screenshots, source, DOM, layout, console, network log - in the profile's `bug-reports/` ([src/bugreport.rs](src/bugreport.rs); see the main README).
- CSS gradients rendered to pixels (CSS Images 3, including 3.5.3 color-stop fixup, repeating gradients) in [src/gradient.rs](src/gradient.rs).

## Design

- [src/main.rs](src/main.rs): CLI modes, `load()` (fetch, decode, parse, run scripts, collect `Resources`), `Page` (DOM + sheets + images + backgrounds + fonts), `Page::render()` (style + layout), and the `App`/`Tab` winit event handler.
- CSS animations: a page shown in the window gets a `slop_style::Animations` timeline (`Page::timeline`, clock started by `show`); `Page::render` styles at its current time. While `Animations::is_active()`, `about_to_wait` sets `ControlFlow::WaitUntil` 33 ms ahead and `new_events` drops the cached layout so the next redraw restyles, lays out and paints. Off-screen modes have no timeline.
- `Page::render` does container queries in two passes: if any element is a container and a sheet uses `cq*` units, it styles, lays out, measures container content boxes, then styles and lays out again.
- Scripted pages live on their own thread (`serve`): the window sends `PageEvent`s (click, input, submit, resize, geometry, scroll, console eval), and the script thread sends back `UserEvent`s with a fresh DOM snapshot when it is dirty (throttled to every 30 ms), new images, console lines and navigations. Each event carries a navigation id so stale results are dropped.
- [src/view.rs](src/view.rs): `paint_page` walks the display list; `Picture` (raster or SVG), `PageImages`, and `ScaledImages`, a cache of scaled images, rounded clips and box-shadow masks (blurred coverage, capped and cleared when large). Also toolbar, tab strip, scrollbar, selection, find highlights, console and status bar.
- [src/encoding.rs](src/encoding.rs): bytes to text.
- [src/alloc.rs](src/alloc.rs): the global allocator on Windows. Blocks up to 512 bytes come from per-thread free lists in 16-byte size classes, backed by a shared pool of 256 KB chunks; the Windows heap was about 40% of JS parse and compile time.
- `parallel()` runs fetch jobs on a scoped thread pool and keeps results in input order.

## Status

| Area | State |
|------|-------|
| Load, style, layout, paint pipeline; CLI modes | Solid |
| Tabs, history, find, zoom, selection, console | Working |
| Scripts (DOM, events, fetch, modules) | Broad but partial: enough for many framework sites |
| Forms | GET/POST with all three encodings and validation; no file picker (file inputs submit empty), `dialog` and non-HTTP actions ignored, `reset()` cannot restore defaults (the DOM keeps only current values), list boxes cycle options on click instead of picking the clicked row |
| Encodings | UTF-8 and Windows-1252 only |
| Import maps | `imports` only, no `scopes` |
| Canvas 2D | Working; no web fonts in `fillText` (system regular/bold/monospace only), blend modes beyond multiply/screen/darken/lighten draw as `source-over`, no `filter`, `letterSpacing`, pattern transforms or `OffscreenCanvas`; no WebGL |
| `MutationObserver`, `PerformanceObserver`, `customElements` | Stubs that never fire / define nothing |
| IndexedDB | In memory: shared by an origin's documents while the browser runs, gone when it exits |
| Shared and service workers, WebAssembly, WebGL, Web Audio output, WebRTC | Missing (constructors throw `NotSupportedError` where they exist) |
| `fetch` binary bodies (`arrayBuffer`, `blob`) | Rejected |
| `Intl` | Eight locales for numbers and dates (others format as the default); plurals are English; time zones come from the system's tz database; `DisplayNames` gives the code back |
| `<video>`/`<audio>` | Sound is muted at `playbackRate` below 0.25 or above 4 (as in Chrome and Firefox) and for negative rates; a rate change drops the queued sound and refills it (a few milliseconds of silence); `defaultPlaybackRate` is not applied on load; Opus with mapping family 255 (no defined channel order) or the ambisonics families is silent; no autoplay policy (autoplay with sound is allowed); VP8 and VP9 profile 0 only; files are fetched whole (no range requests); MSE: one parse per append (no partial segments visible to script), durations left out by WebM taken from the next frame, Opus codec delay not taken off MSE times, a `changeType()` to another codec not followed by the decoders, no `bufferedchange`/`MediaSourceHandle`/workers; controls cannot seek by clicking the bar; no fullscreen, `played` is always empty |
| Other text encodings (Shift_JIS, GBK, ...) | Missing: decoded as lossy UTF-8 |

## Testing

Unit tests inside the modules: `script.rs` (DOM queries and mutation, events
and timers, shadow roots, module loading, computed styles, geometry, `Intl`,
canvas drawing and image loading through the JS API, runaway scripts...),
`canvas.rs` (pixel checks of rects, paths, strokes, transforms, clips,
gradients, images, shadows, text, image data and PNG), `canvas_js.rs`,
`main.rs` (picture sources and `srcset`; canvas bitmaps laid out and painted
end to end; a playing `<video>` served over HTTP painted end to end; the
animation timeline), `media.rs` (`canPlayType`, the clock, seek points,
malformed files, controls; sound through a manually pumped null output:
decoding and back-pressure, pre-skip and padding, the clock following the
sound, pause, seek flushes, `ended`, volume/muted, rates, video following
the sound) and media elements through the JS API in `script.rs` (with the
ffmpeg-made clips in `testdata/`: a 1.5 KB VP8 clip, 1 s of Opus, and the
VP8 clip with an Opus track; and a WebM built in the test), `mse.rs` (types, the coded frame processing on the WebM clip split into its init segment and Clusters and on `clip-vp9-opus-frag.mp4`, a fragmented MP4 with VP9 and 2 s of Opus: track buffers, overlaps, `timestampOffset`, sequence mode, append window, `remove`, durations, errors) and MSE through the JS API in `script.rs` (event order, playback across segments to `ended`, waiting for data, seek, `remove`, `endOfStream`, append errors, detaching), `forms.rs` (clicks, encodings, validation, implicit submission; also form controls and validation in `script.rs`), `modules.rs`, `gradient.rs` and `encoding.rs`. The parsing conformance suites live in
the lower crates; end-to-end checks are done with `--screenshot` and `--dump`.

```sh
cargo test -p slopbrowse
```

## Debugging

| Variable | Effect |
|----------|--------|
| `SLOP_NO_JS` | Same as `--no-js`: do not run scripts |
| `SLOP_DEBUG_JS` | Script errors, console output and module fetches on stderr |
| `SLOP_TIMING` | Style and layout times per render (and paint time for `--screenshot`), and the stages of each load |
| `SLOP_DEBUG_NET` | One line per HTTP exchange: when it started, how long it waited for a connection slot, DNS, TCP, TLS, first byte, the rest, and whether the connection was new or reused |
| `SLOP_WINDOW_LOAD` | With `--screenshot` and `--watch`: load as the window does (pictures, backgrounds and iframes left for later, timers cut short), so that "loaded in" is when the window would show the page |
| `SLOP_BENCH=n` | With `--screenshot`: style + lay out `n` more times and print the average |
| `SLOP_DEBUG_ITEMS` | With `--screenshot`: print every display item |
| `SLOP_DEBUG_FONTS` | Web font load results |
| `SLOP_DEBUG_IMAGES` | Image fetch/decode details |
| `SLOP_DEBUG_SCRIPTS` | Each script's size and run time, inserted ones too |
| `SLOP_DEBUG_FETCH` | Each `fetch`/XHR a script makes, with its status (and the start of an error response) |
| `SLOP_PROFILE_JS` | After loading, the script functions with the most self and total time (a sampling profiler) |
| `SLOP_WAIT_MS` | `--screenshot`, `--dom`, `--dump`: how long a loaded page may keep building itself before the render (default 30000; it stops once the DOM is unchanged for 2 s) |
| `SLOP_DEBUG_TURNS` | Timer turns over 1 s: timers run, media ticks, getComputedStyle misses and layouts (with their time); media event dispatches over 200 ms |
| `SLOP_DEBUG_LOOP` | Slow turns of a window's script loop (with `SLOP_PROFILE_JS`, the profile every 20 s) |
| `SLOP_DEBUG_VIDEO`, `SLOP_DEBUG_AUDIO` | Each video frame shown (and by which thread) and frame repaints; the audio output and sound pushed |
| `SLOP_WATCH_FRAME_CLICK` | With `--watch`: `seconds,x,y` clicks at that point of the page's first live iframe after that long; the pictures its frames send are counted every second |
| `SLOP_NO_SYSTEM_CODECS` | Do not use the system's H.264/AAC decoders: `avc1` and `mp4a` are answered "no", as on a machine without them |
| `SLOP_NO_AUDIO` | Play media without a sound device (a real-time null sink keeps the clock) |
| `SLOP_WATCH_EVAL` | With `--watch` and in the window: a script expression whose value is printed every 5 s (e.g. a player's state) |

`--watch` loads a page and keeps it running as the window would (timers,
background fetches, layout on its own thread feeding geometry back), with
no sound, and prints once a second per media element: media time, buffered
end, readyState, paused, frames delivered, frames whose pixels changed (a
hash), mean brightness, and the longest script turn. Turns over 1 s are
listed (with `SLOP_PROFILE_JS`, the profile of those over 4 s). It ends
with a verdict: seconds playing, with a frozen picture, black, or with the
media clock stopped.

`--screenshot` also prints load time, node/sheet/image/font counts, style +
layout time and display item count to stderr.
