//! `__webgl`: native bindings bridging JS `WebGLRenderingContext` (`prelude.js`)
//! to hardware-accelerated [`slop_gpu::WebGlContext`] instances keyed by `<canvas>`
//! `NodeId`.

use super::{State, canvas_js, node, text};
use slop_gpu::{WebGlContext, WebGlContextAttrs, WebGlParam};
use slop_html::NodeId;
use slop_image::Image;
use slop_js::{Runtime, Value};
use std::rc::Rc;

fn num(rt: &mut Runtime, args: &[Value], i: usize) -> f64 {
    args.get(i).map_or(0.0, |v| {
        let n = rt.to_number(v);
        if n.is_finite() { n } else { 0.0 }
    })
}

fn u32_arg(rt: &mut Runtime, args: &[Value], i: usize) -> u32 {
    num(rt, args, i) as i64 as u32
}

fn i32_arg(rt: &mut Runtime, args: &[Value], i: usize) -> i32 {
    num(rt, args, i) as i32
}

fn f32_arg(rt: &mut Runtime, args: &[Value], i: usize) -> f32 {
    num(rt, args, i) as f32
}

fn bool_arg(rt: &mut Runtime, args: &[Value], i: usize) -> bool {
    args.get(i).is_some_and(|v| rt.to_bool(v))
}

fn with_gl<T>(st: &State, id: NodeId, default: T, f: impl FnOnce(&mut WebGlContext) -> T) -> T {
    let mut map = st.webgls.borrow_mut();
    match map.get_mut(&id) {
        Some(gl) => f(gl),
        None => default,
    }
}

/// Read an array-like of `f32` (either a `Float32Array`/`ArrayBuffer` view or a JS Array).
fn read_f32_list(rt: &mut Runtime, v: &Value) -> Vec<f32> {
    if let Some(bytes) = rt.buffer_source_bytes(v) {
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        return out;
    }
    if let Ok(items) = rt.array_to_vec(v) {
        return items.iter().map(|x| rt.to_number(x) as f32).collect();
    }
    Vec::new()
}

/// Read an array-like of `i32` (either an `Int32Array` view or a JS Array).
fn read_i32_list(rt: &mut Runtime, v: &Value) -> Vec<i32> {
    if let Some(bytes) = rt.buffer_source_bytes(v) {
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        return out;
    }
    if let Ok(items) = rt.array_to_vec(v) {
        return items.iter().map(|x| rt.to_number(x) as i32).collect();
    }
    Vec::new()
}

/// Read an array-like of `u32` (either a `Uint32Array` view or a JS Array).
fn read_u32_list(rt: &mut Runtime, v: &Value) -> Vec<u32> {
    if let Some(bytes) = rt.buffer_source_bytes(v) {
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        return out;
    }
    if let Ok(items) = rt.array_to_vec(v) {
        return items.iter().map(|x| rt.to_number(x) as i64 as u32).collect();
    }
    Vec::new()
}

/// Read pixel bytes from a `BufferSource` (TypedArray / DataView / ArrayBuffer)
/// or fallback JS array of bytes.
fn read_bytes(rt: &mut Runtime, v: &Value) -> Option<Vec<u8>> {
    if v.is_nullish() {
        return None;
    }
    if let Some(bytes) = rt.buffer_source_bytes(v) {
        return Some(bytes);
    }
    if let Ok(items) = rt.array_to_vec(v) {
        return Some(items.iter().map(|x| rt.to_number(x).clamp(0.0, 255.0) as u8).collect());
    }
    None
}

/// Snapshot a WebGL canvas as an [`Image`] (top-down RGBA8).
pub(super) fn snapshot_webgl(st: &State, id: NodeId) -> Option<Image> {
    let mut map = st.webgls.borrow_mut();
    let gl = map.get_mut(&id)?;
    let (width, height) = (gl.width(), gl.height());
    let rgba = gl.read_rgba_top_down();
    Some(Image { width, height, rgba })
}

pub(super) fn install_webgl(rt: &mut Runtime, o: &Value, state: &Rc<State>) {
    macro_rules! native {
        ($name:literal, $arity:literal, |$rt:ident, $st:ident, $args:ident| $body:expr) => {{
            let $st = state.clone();
            rt.define_method(o, $name, $arity, move |$rt, _this, $args| $body);
        }};
    }

    // create(id, alpha, depth, stencil, antialias, premultipliedAlpha, preserveDrawingBuffer, isWebgl2) -> bool
    native!("create", 8, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        if st.webgls.borrow().contains_key(&id) {
            return Ok(Value::Bool(true));
        }
        let (w, h) = canvas_js::canvas_size(&st.dom.borrow(), id);
        let attrs = WebGlContextAttrs {
            alpha: args.get(1).is_none_or(|v| rt.to_bool(v)),
            depth: args.get(2).is_none_or(|v| rt.to_bool(v)),
            stencil: bool_arg(rt, args, 3),
            antialias: args.get(4).is_none_or(|v| rt.to_bool(v)),
            premultiplied_alpha: args.get(5).is_none_or(|v| rt.to_bool(v)),
            preserve_drawing_buffer: bool_arg(rt, args, 6),
        };
        let is_webgl2 = bool_arg(rt, args, 7);
        match WebGlContext::new_with_version(w, h, attrs, is_webgl2) {
            Ok(ctx) => {
                st.webgls.borrow_mut().insert(id, ctx);
                Ok(Value::Bool(true))
            }
            Err(e) => {
                // Why getContext('webgl') gave null: the log tells, once.
                thread_local!(static TOLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
                if !TOLD.with(|t| t.replace(true)) {
                    eprintln!("[webgl] no context: {e}");
                }
                Ok(Value::Bool(false))
            }
        }
    });

    native!("resize", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (w, h) = canvas_js::canvas_size(&st.dom.borrow(), id);
        with_gl(&st, id, (), |gl| gl.resize(w, h));
        Ok(Value::Undefined)
    });

    native!("getError", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_error()) as f64))
    });

    native!("getParameter", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let pname = u32_arg(rt, args, 1);
        let p = with_gl(&st, id, WebGlParam::Null, |gl| gl.get_parameter(pname));
        Ok(match p {
            WebGlParam::Null => Value::Null,
            WebGlParam::Bool(b) => Value::Bool(b),
            WebGlParam::Int(i) => Value::Number(i as f64),
            WebGlParam::Float(f) => Value::Number(f as f64),
            WebGlParam::String(s) => Value::str(&s),
            WebGlParam::IntVec(v) => rt.new_array(v.into_iter().map(|x| Value::Number(x as f64)).collect()),
            WebGlParam::FloatVec(v) => rt.new_array(v.into_iter().map(|x| Value::Number(x as f64)).collect()),
            WebGlParam::BoolVec(v) => rt.new_array(v.into_iter().map(Value::Bool).collect()),
            WebGlParam::Handle { kind, id } => {
                if id == 0 {
                    Value::Null
                } else {
                    let obj = rt.new_object();
                    let _ = rt.set(&obj, "_kind", Value::str(kind));
                    let _ = rt.set(&obj, "_id", Value::Number(id as f64));
                    obj
                }
            }
        })
    });

    // ---- State ----
    native!("viewport", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y, w, h) = (i32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.viewport(x, y, w, h));
        Ok(Value::Undefined)
    });
    native!("scissor", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y, w, h) = (i32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.scissor(x, y, w, h));
        Ok(Value::Undefined)
    });
    native!("clearColor", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (r, g, b, a) = (f32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.clear_color(r, g, b, a));
        Ok(Value::Undefined)
    });
    native!("clearDepth", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let d = f32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.clear_depth(d));
        Ok(Value::Undefined)
    });
    native!("clearStencil", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = i32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.clear_stencil(s));
        Ok(Value::Undefined)
    });
    native!("clear", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let mask = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.clear(mask));
        Ok(Value::Undefined)
    });
    native!("enable", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let cap = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.enable(cap));
        Ok(Value::Undefined)
    });
    native!("disable", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let cap = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.disable(cap));
        Ok(Value::Undefined)
    });
    native!("isEnabled", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let cap = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_enabled(cap))))
    });
    native!("colorMask", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (r, g, b, a) = (bool_arg(rt, args, 1), bool_arg(rt, args, 2), bool_arg(rt, args, 3), bool_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.color_mask(r, g, b, a));
        Ok(Value::Undefined)
    });
    native!("depthMask", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let f = bool_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.depth_mask(f));
        Ok(Value::Undefined)
    });
    native!("depthFunc", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let f = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.depth_func(f));
        Ok(Value::Undefined)
    });
    native!("depthRange", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (n, f) = (f32_arg(rt, args, 1), f32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.depth_range(n, f));
        Ok(Value::Undefined)
    });
    native!("cullFace", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let m = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.cull_face(m));
        Ok(Value::Undefined)
    });
    native!("frontFace", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let m = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.front_face(m));
        Ok(Value::Undefined)
    });
    native!("lineWidth", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let w = f32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.line_width(w));
        Ok(Value::Undefined)
    });
    native!("polygonOffset", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (f, u) = (f32_arg(rt, args, 1), f32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.polygon_offset(f, u));
        Ok(Value::Undefined)
    });
    native!("sampleCoverage", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (v, inv) = (f32_arg(rt, args, 1), bool_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.sample_coverage(v, inv));
        Ok(Value::Undefined)
    });
    native!("blendFunc", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (s, d) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.blend_func(s, d));
        Ok(Value::Undefined)
    });
    native!("blendFuncSeparate", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (sr, dr, sa, da) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3), u32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.blend_func_separate(sr, dr, sa, da));
        Ok(Value::Undefined)
    });
    native!("blendEquation", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let m = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.blend_equation(m));
        Ok(Value::Undefined)
    });
    native!("blendEquationSeparate", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (mr, ma) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.blend_equation_separate(mr, ma));
        Ok(Value::Undefined)
    });
    native!("blendColor", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (r, g, b, a) = (f32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.blend_color(r, g, b, a));
        Ok(Value::Undefined)
    });
    native!("stencilFunc", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (f, r, m) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), u32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.stencil_func(f, r, m));
        Ok(Value::Undefined)
    });
    native!("stencilFuncSeparate", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (face, f, r, m) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), i32_arg(rt, args, 3), u32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.stencil_func_separate(face, f, r, m));
        Ok(Value::Undefined)
    });
    native!("stencilMask", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let m = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.stencil_mask(m));
        Ok(Value::Undefined)
    });
    native!("stencilMaskSeparate", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (face, m) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.stencil_mask_separate(face, m));
        Ok(Value::Undefined)
    });
    native!("stencilOp", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (a, b, c) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.stencil_op(a, b, c));
        Ok(Value::Undefined)
    });
    native!("stencilOpSeparate", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (face, a, b, c) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3), u32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.stencil_op_separate(face, a, b, c));
        Ok(Value::Undefined)
    });
    native!("hint", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, m) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.hint(t, m));
        Ok(Value::Undefined)
    });
    native!("flush", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        with_gl(&st, id, (), |gl| gl.flush());
        Ok(Value::Undefined)
    });
    native!("finish", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        with_gl(&st, id, (), |gl| gl.finish());
        Ok(Value::Undefined)
    });
    native!("pixelStorei", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, v) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.pixel_storei(p, v));
        Ok(Value::Undefined)
    });

    // ---- Shaders & Programs ----
    native!("createShader", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let k = u32_arg(rt, args, 1);
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_shader(k)) as f64))
    });
    native!("deleteShader", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_shader(s));
        Ok(Value::Undefined)
    });
    native!("isShader", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_shader(s))))
    });
    native!("shaderSource", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        let src = text(rt, args, 2);
        with_gl(&st, id, (), |gl| gl.shader_source(s, &src));
        Ok(Value::Undefined)
    });
    native!("getShaderSource", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        Ok(with_gl(&st, id, None, |gl| gl.get_shader_source(s)).map_or(Value::Null, |s| Value::str(&s)))
    });
    native!("compileShader", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.compile_shader(s));
        Ok(Value::Undefined)
    });
    native!("getShaderParameter", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (s, p) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let Some(v) = with_gl(&st, id, None, |gl| gl.get_shader_parameter(s, p)) else {
            return Ok(Value::Null);
        };
        // COMPILE_STATUS (0x8B81) and DELETE_STATUS (0x8B80) are booleans in WebGL.
        Ok(if p == 0x8B81 || p == 0x8B80 { Value::Bool(v != 0) } else { Value::Number(v as f64) })
    });
    native!("getShaderInfoLog", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        Ok(Value::str(&with_gl(&st, id, String::new(), |gl| gl.get_shader_info_log(s))))
    });
    native!("getShaderPrecisionFormat", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (st_ty, pt_ty) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let pf = with_gl(&st, id, slop_gpu::WebGlShaderPrecision { range_min: 127, range_max: 127, precision: 23 }, |gl| {
            gl.get_shader_precision_format(st_ty, pt_ty)
        });
        Ok(rt.new_array(vec![
            Value::Number(pf.range_min as f64),
            Value::Number(pf.range_max as f64),
            Value::Number(pf.precision as f64),
        ]))
    });

    native!("createProgram", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_program()) as f64))
    });
    native!("deleteProgram", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_program(p));
        Ok(Value::Undefined)
    });
    native!("isProgram", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_program(p))))
    });
    native!("attachShader", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, s) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.attach_shader(p, s));
        Ok(Value::Undefined)
    });
    native!("detachShader", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, s) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.detach_shader(p, s));
        Ok(Value::Undefined)
    });
    native!("linkProgram", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.link_program(p));
        Ok(Value::Undefined)
    });
    native!("validateProgram", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.validate_program(p));
        Ok(Value::Undefined)
    });
    native!("useProgram", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.use_program(p));
        Ok(Value::Undefined)
    });
    native!("getProgramParameter", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, pname) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let Some(v) = with_gl(&st, id, None, |gl| gl.get_program_parameter(p, pname)) else {
            return Ok(Value::Null);
        };
        // DELETE_STATUS (0x8B80), LINK_STATUS (0x8B82), VALIDATE_STATUS (0x8B83) are booleans.
        Ok(if matches!(pname, 0x8B80 | 0x8B82 | 0x8B83) { Value::Bool(v != 0) } else { Value::Number(v as f64) })
    });
    native!("getProgramInfoLog", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        Ok(Value::str(&with_gl(&st, id, String::new(), |gl| gl.get_program_info_log(p))))
    });
    native!("getActiveAttrib", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, idx) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let Some(info) = with_gl(&st, id, None, |gl| gl.get_active_attrib(p, idx)) else {
            return Ok(Value::Null);
        };
        Ok(rt.new_array(vec![Value::str(&info.name), Value::Number(info.size as f64), Value::Number(info.kind as f64)]))
    });
    native!("getActiveUniform", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, idx) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let Some(info) = with_gl(&st, id, None, |gl| gl.get_active_uniform(p, idx)) else {
            return Ok(Value::Null);
        };
        Ok(rt.new_array(vec![Value::str(&info.name), Value::Number(info.size as f64), Value::Number(info.kind as f64)]))
    });
    native!("getAttribLocation", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        let name = text(rt, args, 2);
        Ok(Value::Number(with_gl(&st, id, -1, |gl| gl.get_attrib_location(p, &name)) as f64))
    });
    native!("bindAttribLocation", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, idx) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        let name = text(rt, args, 3);
        with_gl(&st, id, (), |gl| gl.bind_attrib_location(p, idx, &name));
        Ok(Value::Undefined)
    });
    native!("getUniformLocation", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        let name = text(rt, args, 2);
        Ok(with_gl(&st, id, None, |gl| gl.get_uniform_location(p, &name)).map_or(Value::Null, |u| Value::Number(u as f64)))
    });

    // ---- Uniforms ----
    native!("uniform1f", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.uniform_1f(l, x));
        Ok(Value::Undefined)
    });
    native!("uniform2f", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.uniform_2f(l, x, y));
        Ok(Value::Undefined)
    });
    native!("uniform3f", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.uniform_3f(l, x, y, z));
        Ok(Value::Undefined)
    });
    native!("uniform4f", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z, w) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4), f32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.uniform_4f(l, x, y, z, w));
        Ok(Value::Undefined)
    });
    native!("uniform1i", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.uniform_1i(l, x));
        Ok(Value::Undefined)
    });
    native!("uniform2i", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.uniform_2i(l, x, y));
        Ok(Value::Undefined)
    });
    native!("uniform3i", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.uniform_3i(l, x, y, z));
        Ok(Value::Undefined)
    });
    native!("uniform4i", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z, w) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4), i32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.uniform_4i(l, x, y, z, w));
        Ok(Value::Undefined)
    });
    native!("uniformfv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, comps) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2) as usize);
        if let Some(v) = args.get(3) {
            let data = read_f32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.uniform_fv(l, comps, &data));
        }
        Ok(Value::Undefined)
    });
    native!("uniformiv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, comps) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2) as usize);
        if let Some(v) = args.get(3) {
            let data = read_i32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.uniform_iv(l, comps, &data));
        }
        Ok(Value::Undefined)
    });
    native!("uniformMatrixfv", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, dim, transpose) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2) as usize, bool_arg(rt, args, 3));
        if let Some(v) = args.get(4) {
            let data = read_f32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.uniform_matrix_fv(l, dim, transpose, &data));
        }
        Ok(Value::Undefined)
    });

    // ---- Buffers & Attribs ----
    native!("createBuffer", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_buffer()) as f64))
    });
    native!("deleteBuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let b = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_buffer(b));
        Ok(Value::Undefined)
    });
    native!("isBuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let b = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_buffer(b))))
    });
    native!("bindBuffer", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, b) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.bind_buffer(t, b));
        Ok(Value::Undefined)
    });
    native!("bufferData", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, usage) = (u32_arg(rt, args, 1), u32_arg(rt, args, 3));
        if let Some(src) = args.get(2) {
            if let Some(n) = src.as_number() {
                with_gl(&st, id, (), |gl| gl.buffer_data_size(target, n as isize, usage));
            } else if let Some(bytes) = rt.buffer_source_bytes(src) {
                with_gl(&st, id, (), |gl| gl.buffer_data_bytes(target, &bytes, usage));
            }
        }
        Ok(Value::Undefined)
    });
    native!("bufferSubData", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, offset) = (u32_arg(rt, args, 1), num(rt, args, 2) as isize);
        if let Some(bytes) = args.get(3).and_then(|v| rt.buffer_source_bytes(v)) {
            with_gl(&st, id, (), |gl| gl.buffer_sub_data(target, offset, &bytes));
        }
        Ok(Value::Undefined)
    });
    native!("getBufferParameter", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, p) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_buffer_parameter(t, p)) as f64))
    });
    native!("enableVertexAttribArray", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let idx = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.enable_vertex_attrib_array(idx));
        Ok(Value::Undefined)
    });
    native!("disableVertexAttribArray", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let idx = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.disable_vertex_attrib_array(idx));
        Ok(Value::Undefined)
    });
    native!("vertexAttribPointer", 7, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let idx = u32_arg(rt, args, 1);
        let size = i32_arg(rt, args, 2);
        let kind = u32_arg(rt, args, 3);
        let norm = bool_arg(rt, args, 4);
        let stride = i32_arg(rt, args, 5);
        let offset = num(rt, args, 6).max(0.0) as usize;
        with_gl(&st, id, (), |gl| gl.vertex_attrib_pointer(idx, size, kind, norm, stride, offset));
        Ok(Value::Undefined)
    });
    native!("vertexAttrib1f", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, x) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.vertex_attrib_1f(idx, x));
        Ok(Value::Undefined)
    });
    native!("vertexAttrib2f", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, x, y) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.vertex_attrib_2f(idx, x, y));
        Ok(Value::Undefined)
    });
    native!("vertexAttrib3f", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, x, y, z) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.vertex_attrib_3f(idx, x, y, z));
        Ok(Value::Undefined)
    });
    native!("vertexAttrib4f", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, x, y, z, w) = (u32_arg(rt, args, 1), f32_arg(rt, args, 2), f32_arg(rt, args, 3), f32_arg(rt, args, 4), f32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.vertex_attrib_4f(idx, x, y, z, w));
        Ok(Value::Undefined)
    });

    // ---- Drawing & ReadPixels ----
    native!("drawArrays", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (m, first, count) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.draw_arrays(m, first, count));
        Ok(Value::Undefined)
    });
    native!("drawElements", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (m, count, kind, offset) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), u32_arg(rt, args, 3), num(rt, args, 4).max(0.0) as usize);
        with_gl(&st, id, (), |gl| gl.draw_elements(m, count, kind, offset));
        Ok(Value::Undefined)
    });
    native!("readPixels", 7, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y, w, h, fmt, kind) = (
            i32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            i32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            u32_arg(rt, args, 5),
            u32_arg(rt, args, 6),
        );
        let bytes = with_gl(&st, id, Vec::new(), |gl| gl.read_pixels(x, y, w, h, fmt, kind));
        rt.new_uint8_array(bytes)
    });

    // ---- Textures ----
    native!("createTexture", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_texture()) as f64))
    });
    native!("deleteTexture", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let t = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_texture(t));
        Ok(Value::Undefined)
    });
    native!("isTexture", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let t = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_texture(t))))
    });
    native!("activeTexture", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let u = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.active_texture(u));
        Ok(Value::Undefined)
    });
    native!("bindTexture", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, t) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.bind_texture(target, t));
        Ok(Value::Undefined)
    });
    native!("texParameteri", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, pname, param) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), i32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.tex_parameteri(target, pname, param));
        Ok(Value::Undefined)
    });
    native!("texParameterf", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, pname, param) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), f32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.tex_parameterf(target, pname, param));
        Ok(Value::Undefined)
    });
    native!("getTexParameter", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, pname) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_tex_parameter(target, pname)) as f64))
    });
    native!("generateMipmap", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.generate_mipmap(target));
        Ok(Value::Undefined)
    });
    // texImage2D(id, target, level, ifmt, w, h, border, fmt, kind, pixelsOrNull)
    native!("texImage2D", 10, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        let level = i32_arg(rt, args, 2);
        let ifmt = u32_arg(rt, args, 3);
        let w = i32_arg(rt, args, 4);
        let h = i32_arg(rt, args, 5);
        let border = i32_arg(rt, args, 6);
        let fmt = u32_arg(rt, args, 7);
        let kind = u32_arg(rt, args, 8);
        let pixels = args.get(9).and_then(|v| read_bytes(rt, v));
        with_gl(&st, id, (), |gl| gl.tex_image_2d(target, level, ifmt, w, h, border, fmt, kind, pixels.as_deref()));
        Ok(Value::Undefined)
    });
    // texImage2DSource(id, target, level, ifmt, fmt, kind, source)
    native!("texImage2DSource", 7, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        let level = i32_arg(rt, args, 2);
        let ifmt = u32_arg(rt, args, 3);
        let fmt = u32_arg(rt, args, 4);
        let kind = u32_arg(rt, args, 5);
        if let Some(img) = args.get(6).and_then(|s| st.canvas_source(rt, s)) {
            with_gl(&st, id, (), |gl| {
                gl.tex_image_2d(target, level, ifmt, img.width as i32, img.height as i32, 0, fmt, kind, Some(&img.rgba));
            });
        }
        Ok(Value::Undefined)
    });
    // texSubImage2D(id, target, level, xoff, yoff, w, h, fmt, kind, pixels)
    native!("texSubImage2D", 10, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        let level = i32_arg(rt, args, 2);
        let xoff = i32_arg(rt, args, 3);
        let yoff = i32_arg(rt, args, 4);
        let w = i32_arg(rt, args, 5);
        let h = i32_arg(rt, args, 6);
        let fmt = u32_arg(rt, args, 7);
        let kind = u32_arg(rt, args, 8);
        if let Some(pixels) = args.get(9).and_then(|v| read_bytes(rt, v)) {
            with_gl(&st, id, (), |gl| gl.tex_sub_image_2d(target, level, xoff, yoff, w, h, fmt, kind, &pixels));
        }
        Ok(Value::Undefined)
    });
    // texSubImage2DSource(id, target, level, xoff, yoff, fmt, kind, source)
    native!("texSubImage2DSource", 8, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        let level = i32_arg(rt, args, 2);
        let xoff = i32_arg(rt, args, 3);
        let yoff = i32_arg(rt, args, 4);
        let fmt = u32_arg(rt, args, 5);
        let kind = u32_arg(rt, args, 6);
        if let Some(img) = args.get(7).and_then(|s| st.canvas_source(rt, s)) {
            with_gl(&st, id, (), |gl| {
                gl.tex_sub_image_2d(target, level, xoff, yoff, img.width as i32, img.height as i32, fmt, kind, &img.rgba);
            });
        }
        Ok(Value::Undefined)
    });
    native!("copyTexImage2D", 9, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, level, ifmt, x, y, w, h, border) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
            i32_arg(rt, args, 7),
            i32_arg(rt, args, 8),
        );
        with_gl(&st, id, (), |gl| gl.copy_tex_image_2d(target, level, ifmt, x, y, w, h, border));
        Ok(Value::Undefined)
    });
    native!("copyTexSubImage2D", 9, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, level, xo, yo, x, y, w, h) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            i32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
            i32_arg(rt, args, 7),
            i32_arg(rt, args, 8),
        );
        with_gl(&st, id, (), |gl| gl.copy_tex_sub_image_2d(target, level, xo, yo, x, y, w, h));
        Ok(Value::Undefined)
    });

    // ---- Framebuffers & Renderbuffers ----
    native!("createFramebuffer", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_framebuffer()) as f64))
    });
    native!("deleteFramebuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let f = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_framebuffer(f));
        Ok(Value::Undefined)
    });
    native!("isFramebuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let f = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_framebuffer(f))))
    });
    native!("bindFramebuffer", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, f) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.bind_framebuffer(target, f));
        Ok(Value::Undefined)
    });
    native!("framebufferTexture2D", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, att, tt, tex, lvl) = (
            u32_arg(rt, args, 1),
            u32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            u32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
        );
        with_gl(&st, id, (), |gl| gl.framebuffer_texture_2d(target, att, tt, tex, lvl));
        Ok(Value::Undefined)
    });
    native!("framebufferRenderbuffer", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, att, rbt, rb) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3), u32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.framebuffer_renderbuffer(target, att, rbt, rb));
        Ok(Value::Undefined)
    });
    native!("checkFramebufferStatus", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let target = u32_arg(rt, args, 1);
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.check_framebuffer_status(target)) as f64))
    });
    native!("getFramebufferAttachmentParameter", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, a, p) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_framebuffer_attachment_parameter(t, a, p)) as f64))
    });

    native!("createRenderbuffer", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_renderbuffer()) as f64))
    });
    native!("deleteRenderbuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let r = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_renderbuffer(r));
        Ok(Value::Undefined)
    });
    native!("isRenderbuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let r = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_renderbuffer(r))))
    });
    native!("bindRenderbuffer", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, r) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.bind_renderbuffer(target, r));
        Ok(Value::Undefined)
    });
    native!("renderbufferStorage", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (target, ifmt, w, h) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.renderbuffer_storage(target, ifmt, w, h));
        Ok(Value::Undefined)
    });
    native!("getRenderbufferParameter", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, p) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_renderbuffer_parameter(t, p)) as f64))
    });

    // ---- WebGL 1 Extensions & WebGL 2.0 ----
    native!("createVertexArray", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_vertex_array()) as f64))
    });
    native!("deleteVertexArray", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let v = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_vertex_array(v));
        Ok(Value::Undefined)
    });
    native!("isVertexArray", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let v = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_vertex_array(v))))
    });
    native!("bindVertexArray", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let v = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.bind_vertex_array(v));
        Ok(Value::Undefined)
    });
    native!("vertexAttribDivisor", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, div) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.vertex_attrib_divisor(idx, div));
        Ok(Value::Undefined)
    });
    native!("vertexAttribIPointer", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (idx, size, kind, stride, offset) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            num(rt, args, 5).max(0.0) as usize,
        );
        with_gl(&st, id, (), |gl| gl.vertex_attrib_ipointer(idx, size, kind, stride, offset));
        Ok(Value::Undefined)
    });
    native!("drawArraysInstanced", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (m, first, count, ic) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), i32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.draw_arrays_instanced(m, first, count, ic));
        Ok(Value::Undefined)
    });
    native!("drawElementsInstanced", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (m, count, kind, offset, ic) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            num(rt, args, 4).max(0.0) as usize,
            i32_arg(rt, args, 5),
        );
        with_gl(&st, id, (), |gl| gl.draw_elements_instanced(m, count, kind, offset, ic));
        Ok(Value::Undefined)
    });
    native!("uniform1ui", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.uniform_1ui(l, x));
        Ok(Value::Undefined)
    });
    native!("uniform2ui", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.uniform_2ui(l, x, y));
        Ok(Value::Undefined)
    });
    native!("uniform3ui", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3), u32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.uniform_3ui(l, x, y, z));
        Ok(Value::Undefined)
    });
    native!("uniform4ui", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, x, y, z, w) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3), u32_arg(rt, args, 4), u32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.uniform_4ui(l, x, y, z, w));
        Ok(Value::Undefined)
    });
    native!("uniformuiv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, comps) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2) as usize);
        if let Some(v) = args.get(3) {
            let data = read_u32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.uniform_uiv(l, comps, &data));
        }
        Ok(Value::Undefined)
    });
    native!("uniformMatrixRectfv", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (l, cols, rows, t) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2) as usize, u32_arg(rt, args, 3) as usize, bool_arg(rt, args, 4));
        if let Some(v) = args.get(5) {
            let data = read_f32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.uniform_matrix_rect_fv(l, cols, rows, t, &data));
        }
        Ok(Value::Undefined)
    });
    native!("getUniformBlockIndex", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let p = u32_arg(rt, args, 1);
        let name = text(rt, args, 2);
        Ok(Value::Number(with_gl(&st, id, 0xFFFF_FFFF, |gl| gl.get_uniform_block_index(p, &name)) as f64))
    });
    native!("uniformBlockBinding", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, bi, b) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.uniform_block_binding(p, bi, b));
        Ok(Value::Undefined)
    });
    native!("bindBufferBase", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, idx, b) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.bind_buffer_base(t, idx, b));
        Ok(Value::Undefined)
    });
    native!("bindBufferRange", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, idx, b, off, sz) = (
            u32_arg(rt, args, 1),
            u32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            num(rt, args, 4) as isize,
            num(rt, args, 5) as isize,
        );
        with_gl(&st, id, (), |gl| gl.bind_buffer_range(t, idx, b, off, sz));
        Ok(Value::Undefined)
    });
    native!("copyBufferSubData", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (rt_t, wt_t, ro, wo, sz) = (
            u32_arg(rt, args, 1),
            u32_arg(rt, args, 2),
            num(rt, args, 3) as isize,
            num(rt, args, 4) as isize,
            num(rt, args, 5) as isize,
        );
        with_gl(&st, id, (), |gl| gl.copy_buffer_sub_data(rt_t, wt_t, ro, wo, sz));
        Ok(Value::Undefined)
    });
    native!("getActiveUniformBlockParameter", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, bi, pn) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), u32_arg(rt, args, 3));
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.get_active_uniform_block_parameter(p, bi, pn)) as f64))
    });
    native!("getActiveUniformBlockName", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (p, bi) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        Ok(Value::str(&with_gl(&st, id, String::new(), |gl| gl.get_active_uniform_block_name(p, bi))))
    });
    native!("texImage3D", 11, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, lvl, ifmt, w, h, d, b, fmt, k) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
            i32_arg(rt, args, 7),
            u32_arg(rt, args, 8),
            u32_arg(rt, args, 9),
        );
        let pixels = args.get(10).and_then(|v| read_bytes(rt, v));
        with_gl(&st, id, (), |gl| gl.tex_image_3d(t, lvl, ifmt, w, h, d, b, fmt, k, pixels.as_deref()));
        Ok(Value::Undefined)
    });
    native!("texSubImage3D", 12, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, lvl, xo, yo, zo, w, h, d, fmt, k) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            i32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
            i32_arg(rt, args, 7),
            i32_arg(rt, args, 8),
            u32_arg(rt, args, 9),
            u32_arg(rt, args, 10),
        );
        if let Some(pixels) = args.get(11).and_then(|v| read_bytes(rt, v)) {
            with_gl(&st, id, (), |gl| gl.tex_sub_image_3d(t, lvl, xo, yo, zo, w, h, d, fmt, k, &pixels));
        }
        Ok(Value::Undefined)
    });
    native!("texStorage2D", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, lvls, ifmt, w, h) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), u32_arg(rt, args, 3), i32_arg(rt, args, 4), i32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.tex_storage_2d(t, lvls, ifmt, w, h));
        Ok(Value::Undefined)
    });
    native!("texStorage3D", 7, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, lvls, ifmt, w, h, d) = (
            u32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            u32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
        );
        with_gl(&st, id, (), |gl| gl.tex_storage_3d(t, lvls, ifmt, w, h, d));
        Ok(Value::Undefined)
    });
    native!("drawBuffers", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        if let Some(v) = args.get(1) {
            let bufs = read_u32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.draw_buffers(&bufs));
        }
        Ok(Value::Undefined)
    });
    native!("readBuffer", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let src = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.read_buffer(src));
        Ok(Value::Undefined)
    });
    native!("blitFramebuffer", 11, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, mask, filt) = (
            i32_arg(rt, args, 1),
            i32_arg(rt, args, 2),
            i32_arg(rt, args, 3),
            i32_arg(rt, args, 4),
            i32_arg(rt, args, 5),
            i32_arg(rt, args, 6),
            i32_arg(rt, args, 7),
            i32_arg(rt, args, 8),
            u32_arg(rt, args, 9),
            u32_arg(rt, args, 10),
        );
        with_gl(&st, id, (), |gl| gl.blit_framebuffer(sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, mask, filt));
        Ok(Value::Undefined)
    });
    native!("renderbufferStorageMultisample", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (t, s, ifmt, w, h) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), u32_arg(rt, args, 3), i32_arg(rt, args, 4), i32_arg(rt, args, 5));
        with_gl(&st, id, (), |gl| gl.renderbuffer_storage_multisample(t, s, ifmt, w, h));
        Ok(Value::Undefined)
    });
    native!("clearBufferfv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (b, db) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2));
        if let Some(v) = args.get(3) {
            let vals = read_f32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.clear_bufferfv(b, db, &vals));
        }
        Ok(Value::Undefined)
    });
    native!("clearBufferiv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (b, db) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2));
        if let Some(v) = args.get(3) {
            let vals = read_i32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.clear_bufferiv(b, db, &vals));
        }
        Ok(Value::Undefined)
    });
    native!("clearBufferuiv", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (b, db) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2));
        if let Some(v) = args.get(3) {
            let vals = read_u32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.clear_bufferuiv(b, db, &vals));
        }
        Ok(Value::Undefined)
    });
    native!("clearBufferfi", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (b, db, d, s) = (u32_arg(rt, args, 1), i32_arg(rt, args, 2), f32_arg(rt, args, 3), i32_arg(rt, args, 4));
        with_gl(&st, id, (), |gl| gl.clear_bufferfi(b, db, d, s));
        Ok(Value::Undefined)
    });
    native!("invalidateFramebuffer", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let t = u32_arg(rt, args, 1);
        if let Some(v) = args.get(2) {
            let atts = read_u32_list(rt, v);
            with_gl(&st, id, (), |gl| gl.invalidate_framebuffer(t, &atts));
        }
        Ok(Value::Undefined)
    });
    native!("createSampler", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Number(with_gl(&st, id, 0, |gl| gl.create_sampler()) as f64))
    });
    native!("deleteSampler", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        with_gl(&st, id, (), |gl| gl.delete_sampler(s));
        Ok(Value::Undefined)
    });
    native!("isSampler", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let s = u32_arg(rt, args, 1);
        Ok(Value::Bool(with_gl(&st, id, false, |gl| gl.is_sampler(s))))
    });
    native!("bindSampler", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (u, s) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2));
        with_gl(&st, id, (), |gl| gl.bind_sampler(u, s));
        Ok(Value::Undefined)
    });
    native!("samplerParameteri", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (s, p, v) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), i32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.sampler_parameteri(s, p, v));
        Ok(Value::Undefined)
    });
    native!("samplerParameterf", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (s, p, v) = (u32_arg(rt, args, 1), u32_arg(rt, args, 2), f32_arg(rt, args, 3));
        with_gl(&st, id, (), |gl| gl.sampler_parameterf(s, p, v));
        Ok(Value::Undefined)
    });
}
