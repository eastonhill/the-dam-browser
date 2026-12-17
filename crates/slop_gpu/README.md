# slop_gpu

API-independent 2D/compositor GPU renderer for SlopBrowse, with a zero-crate
OpenGL 3.3 Core / OpenGL ES 3.0 backend loaded dynamically at run time.

## Architecture

1. **Scene & render-graph layer (100 % pure Rust, API-independent):**
   - `spatial`: `SpatialTree` with column-major `Mat4` transforms, viewport-relative
     `f64` scroll subtraction, `fixed` and `sticky` nodes (ready for CSS 3D
     transforms and compositor-driven animations).
   - `clip`: `ClipStack` combining hardware scissor rectangles with analytical
     rounded-rectangle SDF clips evaluated in the fragment shader.
   - `atlas`: shelf-packed `GlyphAtlas` for `R8` anti-aliased glyph coverage
     (supporting `slop_font`'s 4× subpixel-x phases) and `RGBA8` colour emoji.
   - `cache`: LRU-budgeted `TextureCache` for premultiplied RGBA images, vectors,
     canvases, iframes and 3-plane YUV 4:2:0 video frames.
   - `scene`: instanced primitive batches (`Rect`, `Border`, `Shadow`, `Gradient`,
     `Glyph`, `Image`, `YuvVideo`, `BackdropBlur`, `CompositeTarget`) organised
     into explicit `RenderPass`es with linear-ready `[f32; 4]` colours.
2. **Backend layer (`backend` + `gl`):**
   - `GpuBackend`: Vulkan/Metal-style explicit render-pass trait (`submit_frame`,
     `present`, `readback_rgba`). No global driver state leaks upward, so Vulkan
     1.3 or Metal backends can plug in later without changing the scene layer.
   - `gl`: zero-crate OpenGL 3.3 Core / OpenGL ES 3.0 backend via `dlopen`
     (`libEGL.so.1` on Linux for X11, Wayland and headless surfaceless/device/pbuffer)
     and `LoadLibrary` (`opengl32.dll` / WGL on Windows).

## Environment variables

| Variable | Effect |
| --- | --- |
| `SLOP_NO_GPU=1` | Disable GPU rendering; fall back to CPU `Canvas` + `softbuffer` |
| `SLOP_DEBUG_GPU=1` | Log GPU driver info, draw calls, instances, uploads and submit time |

## Testing

```sh
cargo test -p slop_gpu -- --nocapture
```
