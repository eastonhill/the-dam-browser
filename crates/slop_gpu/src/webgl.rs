//! Hardware-accelerated WebGL 1.0 context backed by OpenGL ES 3.0+ / OpenGL 3.3 Core.
//!
//! Zero external crate dependencies: reuses [`crate::gl::platform::GlContext`]
//! (`libEGL.so.1` on Linux, `opengl32.dll` on Windows) and dynamically resolves
//! the WebGL 1.0 subset of GL functions via `get_proc_address`.
//!
//! Each `WebGlContext` owns a headless GL context, an offscreen RGBA8 +
//! DEPTH24_STENCIL8 default framebuffer (bound whenever JS calls
//! `gl.bindFramebuffer(FRAMEBUFFER, null)`), a default VAO (required by
//! OpenGL 3.3 Core), and integer-handle resource tables for safe JS bridging.

#![allow(non_camel_case_types, non_snake_case, clippy::too_many_arguments)]

use crate::backend::ExternalTexture;
use crate::gl::ffi::{
    GL_CLAMP_TO_EDGE, GL_COLOR_ATTACHMENT0, GL_COLOR_BUFFER_BIT, GL_DEPTH_TEST, GL_DRAW_FRAMEBUFFER, GL_FALSE, GL_FRAMEBUFFER,
    GL_FRAMEBUFFER_COMPLETE, GL_INFO_LOG_LENGTH, GL_LINEAR, GL_NEAREST, GL_NO_ERROR, GL_PACK_ALIGNMENT, GL_READ_FRAMEBUFFER, GL_RENDERER,
    GL_RGBA, GL_RGBA8, GL_SCISSOR_TEST, GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_TEXTURE_MIN_FILTER, GL_TEXTURE_WRAP_S, GL_TEXTURE_WRAP_T,
    GL_TRUE, GL_UNPACK_ALIGNMENT, GL_UNSIGNED_BYTE, GL_VENDOR, GL_VERSION, GL_VERTEX_SHADER, GLbitfield, GLboolean, GLchar, GLenum, GLfloat,
    GLint, GLintptr, GLsizei, GLsizeiptr, GLuint,
};
use crate::gl::platform::{GlContext, GlFlavor, SharedGlTexGuard};
use core::ffi::{c_char, c_double, c_void};
use std::collections::HashMap;
use std::sync::Arc;

// Additional GL / WebGL 1.0 constants
const GL_DEPTH_BUFFER_BIT: GLbitfield = 0x0000_0100;
const GL_STENCIL_BUFFER_BIT: GLbitfield = 0x0000_0400;
const GL_RENDERBUFFER: GLenum = 0x8D41;
const GL_DEPTH24_STENCIL8: GLenum = 0x88F0;
const GL_DEPTH_STENCIL_ATTACHMENT: GLenum = 0x821A;
const GL_DEPTH_STENCIL: GLenum = 0x84F9;
const GL_DEPTH_COMPONENT16: GLenum = 0x81A5;
const GL_STENCIL_INDEX8: GLenum = 0x8D48;
const GL_SHADING_LANGUAGE_VERSION: GLenum = 0x8B8C;
const GL_UNPACK_FLIP_Y_WEBGL: GLenum = 0x9240;
const GL_UNPACK_PREMULTIPLY_ALPHA_WEBGL: GLenum = 0x9241;
const GL_UNPACK_COLORSPACE_CONVERSION_WEBGL: GLenum = 0x9243;
const GL_LUMINANCE: GLenum = 0x1909;
const GL_ALPHA: GLenum = 0x1906;
const GL_LUMINANCE_ALPHA: GLenum = 0x190A;
const GL_RGB: GLenum = 0x1907;

// Parameter query enums
const GL_VIEWPORT: GLenum = 0x0BA2;
const GL_SCISSOR_BOX: GLenum = 0x0C10;
const GL_COLOR_CLEAR_VALUE: GLenum = 0x0C22;
const GL_BLEND_COLOR: GLenum = 0x8005;
const GL_DEPTH_RANGE: GLenum = 0x0B70;
const GL_ALIASED_LINE_WIDTH_RANGE: GLenum = 0x846E;
const GL_ALIASED_POINT_SIZE_RANGE: GLenum = 0x846D;
const GL_MAX_VIEWPORT_DIMS: GLenum = 0x0D3A;
const GL_COLOR_WRITEMASK: GLenum = 0x0C23;
const GL_DEPTH_WRITEMASK: GLenum = 0x0B72;
const GL_DEPTH_CLEAR_VALUE: GLenum = 0x0B73;
const GL_LINE_WIDTH: GLenum = 0x0B21;
const GL_POLYGON_OFFSET_FACTOR: GLenum = 0x8038;
const GL_POLYGON_OFFSET_UNITS: GLenum = 0x2A00;
const GL_SAMPLE_COVERAGE_VALUE: GLenum = 0x80AA;
const GL_SAMPLE_COVERAGE_INVERT: GLenum = 0x80AB;
const GL_BLEND: GLenum = 0x0BE2;
const GL_CULL_FACE: GLenum = 0x0B44;
const GL_DITHER: GLenum = 0x0BD0;
const GL_POLYGON_OFFSET_FILL: GLenum = 0x8037;
const GL_SAMPLE_ALPHA_TO_COVERAGE: GLenum = 0x809E;
const GL_SAMPLE_COVERAGE: GLenum = 0x80A0;
const GL_STENCIL_TEST: GLenum = 0x0B90;
const GL_MAX_VERTEX_UNIFORM_VECTORS: GLenum = 0x8DFB;
const GL_MAX_FRAGMENT_UNIFORM_VECTORS: GLenum = 0x8DFD;
const GL_MAX_VARYING_VECTORS: GLenum = 0x8DFC;
const GL_MAX_VERTEX_UNIFORM_COMPONENTS: GLenum = 0x8B4A;
const GL_MAX_FRAGMENT_UNIFORM_COMPONENTS: GLenum = 0x8B49;
const GL_MAX_VARYING_FLOATS: GLenum = 0x8B4B;
const GL_CURRENT_PROGRAM: GLenum = 0x8B8D;
const GL_ARRAY_BUFFER_BINDING: GLenum = 0x8894;
const GL_ELEMENT_ARRAY_BUFFER_BINDING: GLenum = 0x8895;
const GL_FRAMEBUFFER_BINDING: GLenum = 0x8CA6;
const GL_RENDERBUFFER_BINDING: GLenum = 0x8CA7;
const GL_TEXTURE_BINDING_2D: GLenum = 0x8069;
const GL_TEXTURE_BINDING_CUBE_MAP: GLenum = 0x8514;
const GL_INVALID_ENUM: GLenum = 0x0500;
const GL_INVALID_VALUE: GLenum = 0x0501;
const GL_INVALID_OPERATION: GLenum = 0x0502;
const GL_VERTEX_ARRAY_BINDING: GLenum = 0x85B5;
const GL_UNMASKED_VENDOR_WEBGL: GLenum = 0x9245;
const GL_UNMASKED_RENDERER_WEBGL: GLenum = 0x9246;
const GL_INVALID_INDEX: GLuint = 0xFFFF_FFFF;

/// Descriptor returned by `getActiveAttrib` / `getActiveUniform`.
#[derive(Clone, Debug)]
pub struct WebGlActiveInfo {
    pub name: String,
    pub size: i32,
    pub kind: u32,
}

/// Precision format returned by `getShaderPrecisionFormat`.
#[derive(Clone, Copy, Debug)]
pub struct WebGlShaderPrecision {
    pub range_min: i32,
    pub range_max: i32,
    pub precision: i32,
}

/// Typed value returned by `getParameter`.
#[derive(Clone, Debug)]
pub enum WebGlParam {
    Null,
    Bool(bool),
    Int(i32),
    Float(f32),
    String(String),
    IntVec(Vec<i32>),
    FloatVec(Vec<f32>),
    BoolVec(Vec<bool>),
    /// Handle ID referencing a resource table (program/buffer/texture/fbo/rbo), 0 = null.
    Handle { kind: &'static str, id: u32 },
}

/// Options accepted by `canvas.getContext('webgl', attrs)`.
#[derive(Clone, Copy, Debug)]
pub struct WebGlContextAttrs {
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
    pub antialias: bool,
    pub premultiplied_alpha: bool,
    pub preserve_drawing_buffer: bool,
}

impl Default for WebGlContextAttrs {
    fn default() -> Self {
        Self {
            alpha: true,
            depth: true,
            stencil: false,
            antialias: true,
            premultiplied_alpha: true,
            preserve_drawing_buffer: false,
        }
    }
}

#[allow(clippy::missing_transmute_annotations)]
struct WebGlFns {
    GetError: unsafe extern "system" fn() -> GLenum,
    GetString: unsafe extern "system" fn(GLenum) -> *const u8,
    GetIntegerv: unsafe extern "system" fn(GLenum, *mut GLint),
    GetFloatv: unsafe extern "system" fn(GLenum, *mut GLfloat),
    GetBooleanv: unsafe extern "system" fn(GLenum, *mut GLboolean),
    IsEnabled: unsafe extern "system" fn(GLenum) -> GLboolean,
    Enable: unsafe extern "system" fn(GLenum),
    Disable: unsafe extern "system" fn(GLenum),
    Hint: unsafe extern "system" fn(GLenum, GLenum),
    Flush: unsafe extern "system" fn(),
    Finish: unsafe extern "system" fn(),

    // Clear & Viewport
    Viewport: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    Scissor: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    ClearColor: unsafe extern "system" fn(GLfloat, GLfloat, GLfloat, GLfloat),
    ClearDepthf: Option<unsafe extern "system" fn(GLfloat)>,
    ClearDepth: Option<unsafe extern "system" fn(c_double)>,
    ClearStencil: unsafe extern "system" fn(GLint),
    Clear: unsafe extern "system" fn(GLbitfield),
    ColorMask: unsafe extern "system" fn(GLboolean, GLboolean, GLboolean, GLboolean),
    DepthMask: unsafe extern "system" fn(GLboolean),
    DepthFunc: unsafe extern "system" fn(GLenum),
    DepthRangef: Option<unsafe extern "system" fn(GLfloat, GLfloat)>,
    DepthRange: Option<unsafe extern "system" fn(c_double, c_double)>,
    CullFace: unsafe extern "system" fn(GLenum),
    FrontFace: unsafe extern "system" fn(GLenum),
    LineWidth: unsafe extern "system" fn(GLfloat),
    PolygonOffset: unsafe extern "system" fn(GLfloat, GLfloat),
    SampleCoverage: unsafe extern "system" fn(GLfloat, GLboolean),

    // Blending
    BlendFunc: unsafe extern "system" fn(GLenum, GLenum),
    BlendFuncSeparate: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLenum),
    BlendEquation: unsafe extern "system" fn(GLenum),
    BlendEquationSeparate: unsafe extern "system" fn(GLenum, GLenum),
    BlendColor: unsafe extern "system" fn(GLfloat, GLfloat, GLfloat, GLfloat),

    // Stencil
    StencilFunc: unsafe extern "system" fn(GLenum, GLint, GLuint),
    StencilFuncSeparate: unsafe extern "system" fn(GLenum, GLenum, GLint, GLuint),
    StencilMask: unsafe extern "system" fn(GLuint),
    StencilMaskSeparate: unsafe extern "system" fn(GLenum, GLuint),
    StencilOp: unsafe extern "system" fn(GLenum, GLenum, GLenum),
    StencilOpSeparate: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLenum),

    // Pixels & Textures
    PixelStorei: unsafe extern "system" fn(GLenum, GLint),
    ReadPixels: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    GenTextures: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteTextures: unsafe extern "system" fn(GLsizei, *const GLuint),
    ActiveTexture: unsafe extern "system" fn(GLenum),
    BindTexture: unsafe extern "system" fn(GLenum, GLuint),
    TexImage2D: unsafe extern "system" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    TexSubImage2D: unsafe extern "system" fn(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *const c_void),
    CopyTexImage2D: unsafe extern "system" fn(GLenum, GLint, GLenum, GLint, GLint, GLsizei, GLsizei, GLint),
    CopyTexSubImage2D: unsafe extern "system" fn(GLenum, GLint, GLint, GLint, GLint, GLint, GLsizei, GLsizei),
    TexParameteri: unsafe extern "system" fn(GLenum, GLenum, GLint),
    TexParameterf: unsafe extern "system" fn(GLenum, GLenum, GLfloat),
    GetTexParameteriv: unsafe extern "system" fn(GLenum, GLenum, *mut GLint),
    GenerateMipmap: unsafe extern "system" fn(GLenum),

    // Buffers & Vertex Attributes
    GenVertexArrays: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteVertexArrays: unsafe extern "system" fn(GLsizei, *const GLuint),
    BindVertexArray: unsafe extern "system" fn(GLuint),
    GenBuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteBuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    BindBuffer: unsafe extern "system" fn(GLenum, GLuint),
    BufferData: unsafe extern "system" fn(GLenum, GLsizeiptr, *const c_void, GLenum),
    BufferSubData: unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, *const c_void),
    GetBufferParameteriv: unsafe extern "system" fn(GLenum, GLenum, *mut GLint),
    EnableVertexAttribArray: unsafe extern "system" fn(GLuint),
    DisableVertexAttribArray: unsafe extern "system" fn(GLuint),
    VertexAttribPointer: unsafe extern "system" fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void),
    VertexAttrib1f: unsafe extern "system" fn(GLuint, GLfloat),
    VertexAttrib2f: unsafe extern "system" fn(GLuint, GLfloat, GLfloat),
    VertexAttrib3f: unsafe extern "system" fn(GLuint, GLfloat, GLfloat, GLfloat),
    VertexAttrib4f: unsafe extern "system" fn(GLuint, GLfloat, GLfloat, GLfloat, GLfloat),
    DrawArrays: unsafe extern "system" fn(GLenum, GLint, GLsizei),
    DrawElements: unsafe extern "system" fn(GLenum, GLsizei, GLenum, *const c_void),

    // Shaders & Programs
    CreateShader: unsafe extern "system" fn(GLenum) -> GLuint,
    DeleteShader: unsafe extern "system" fn(GLuint),
    ShaderSource: unsafe extern "system" fn(GLuint, GLsizei, *const *const GLchar, *const GLint),
    CompileShader: unsafe extern "system" fn(GLuint),
    GetShaderiv: unsafe extern "system" fn(GLuint, GLenum, *mut GLint),
    GetShaderInfoLog: unsafe extern "system" fn(GLuint, GLsizei, *mut GLsizei, *mut GLchar),
    GetShaderPrecisionFormat: Option<unsafe extern "system" fn(GLenum, GLenum, *mut GLint, *mut GLint)>,
    CreateProgram: unsafe extern "system" fn() -> GLuint,
    DeleteProgram: unsafe extern "system" fn(GLuint),
    AttachShader: unsafe extern "system" fn(GLuint, GLuint),
    DetachShader: unsafe extern "system" fn(GLuint, GLuint),
    LinkProgram: unsafe extern "system" fn(GLuint),
    ValidateProgram: unsafe extern "system" fn(GLuint),
    UseProgram: unsafe extern "system" fn(GLuint),
    GetProgramiv: unsafe extern "system" fn(GLuint, GLenum, *mut GLint),
    GetProgramInfoLog: unsafe extern "system" fn(GLuint, GLsizei, *mut GLsizei, *mut GLchar),
    GetActiveAttrib: unsafe extern "system" fn(GLuint, GLuint, GLsizei, *mut GLsizei, *mut GLint, *mut GLenum, *mut GLchar),
    GetActiveUniform: unsafe extern "system" fn(GLuint, GLuint, GLsizei, *mut GLsizei, *mut GLint, *mut GLenum, *mut GLchar),
    GetAttribLocation: unsafe extern "system" fn(GLuint, *const GLchar) -> GLint,
    BindAttribLocation: unsafe extern "system" fn(GLuint, GLuint, *const GLchar),
    GetUniformLocation: unsafe extern "system" fn(GLuint, *const GLchar) -> GLint,

    // Uniforms
    Uniform1f: unsafe extern "system" fn(GLint, GLfloat),
    Uniform2f: unsafe extern "system" fn(GLint, GLfloat, GLfloat),
    Uniform3f: unsafe extern "system" fn(GLint, GLfloat, GLfloat, GLfloat),
    Uniform4f: unsafe extern "system" fn(GLint, GLfloat, GLfloat, GLfloat, GLfloat),
    Uniform1i: unsafe extern "system" fn(GLint, GLint),
    Uniform2i: unsafe extern "system" fn(GLint, GLint, GLint),
    Uniform3i: unsafe extern "system" fn(GLint, GLint, GLint, GLint),
    Uniform4i: unsafe extern "system" fn(GLint, GLint, GLint, GLint, GLint),
    Uniform1fv: unsafe extern "system" fn(GLint, GLsizei, *const GLfloat),
    Uniform2fv: unsafe extern "system" fn(GLint, GLsizei, *const GLfloat),
    Uniform3fv: unsafe extern "system" fn(GLint, GLsizei, *const GLfloat),
    Uniform4fv: unsafe extern "system" fn(GLint, GLsizei, *const GLfloat),
    Uniform1iv: unsafe extern "system" fn(GLint, GLsizei, *const GLint),
    Uniform2iv: unsafe extern "system" fn(GLint, GLsizei, *const GLint),
    Uniform3iv: unsafe extern "system" fn(GLint, GLsizei, *const GLint),
    Uniform4iv: unsafe extern "system" fn(GLint, GLsizei, *const GLint),
    UniformMatrix2fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix3fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix4fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),

    // Framebuffers & Renderbuffers
    GenFramebuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteFramebuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    BindFramebuffer: unsafe extern "system" fn(GLenum, GLuint),
    FramebufferTexture2D: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    FramebufferRenderbuffer: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLuint),
    CheckFramebufferStatus: unsafe extern "system" fn(GLenum) -> GLenum,
    BlitFramebuffer: unsafe extern "system" fn(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum),
    GetFramebufferAttachmentParameteriv: unsafe extern "system" fn(GLenum, GLenum, GLenum, *mut GLint),
    GenRenderbuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteRenderbuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    BindRenderbuffer: unsafe extern "system" fn(GLenum, GLuint),
    RenderbufferStorage: unsafe extern "system" fn(GLenum, GLenum, GLsizei, GLsizei),
    GetRenderbufferParameteriv: unsafe extern "system" fn(GLenum, GLenum, *mut GLint),

    // WebGL 1 Extensions & WebGL 2.0 (GLES 3.0 / GL 3.3 Core)
    DrawArraysInstanced: unsafe extern "system" fn(GLenum, GLint, GLsizei, GLsizei),
    DrawElementsInstanced: unsafe extern "system" fn(GLenum, GLsizei, GLenum, *const c_void, GLsizei),
    VertexAttribDivisor: unsafe extern "system" fn(GLuint, GLuint),
    VertexAttribIPointer: unsafe extern "system" fn(GLuint, GLint, GLenum, GLsizei, *const c_void),
    Uniform1ui: unsafe extern "system" fn(GLint, GLuint),
    Uniform2ui: unsafe extern "system" fn(GLint, GLuint, GLuint),
    Uniform3ui: unsafe extern "system" fn(GLint, GLuint, GLuint, GLuint),
    Uniform4ui: unsafe extern "system" fn(GLint, GLuint, GLuint, GLuint, GLuint),
    Uniform1uiv: unsafe extern "system" fn(GLint, GLsizei, *const GLuint),
    Uniform2uiv: unsafe extern "system" fn(GLint, GLsizei, *const GLuint),
    Uniform3uiv: unsafe extern "system" fn(GLint, GLsizei, *const GLuint),
    Uniform4uiv: unsafe extern "system" fn(GLint, GLsizei, *const GLuint),
    UniformMatrix2x3fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix3x2fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix2x4fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix4x2fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix3x4fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    UniformMatrix4x3fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),
    GetUniformBlockIndex: unsafe extern "system" fn(GLuint, *const GLchar) -> GLuint,
    UniformBlockBinding: unsafe extern "system" fn(GLuint, GLuint, GLuint),
    BindBufferBase: unsafe extern "system" fn(GLenum, GLuint, GLuint),
    BindBufferRange: unsafe extern "system" fn(GLenum, GLuint, GLuint, GLintptr, GLsizeiptr),
    CopyBufferSubData: unsafe extern "system" fn(GLenum, GLenum, GLintptr, GLintptr, GLsizeiptr),
    GetActiveUniformBlockiv: unsafe extern "system" fn(GLuint, GLuint, GLenum, *mut GLint),
    GetActiveUniformBlockName: unsafe extern "system" fn(GLuint, GLuint, GLsizei, *mut GLsizei, *mut GLchar),
    TexImage3D: unsafe extern "system" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    TexSubImage3D: unsafe extern "system" fn(GLenum, GLint, GLint, GLint, GLint, GLsizei, GLsizei, GLsizei, GLenum, GLenum, *const c_void),
    TexStorage2D: Option<unsafe extern "system" fn(GLenum, GLsizei, GLenum, GLsizei, GLsizei)>,
    TexStorage3D: Option<unsafe extern "system" fn(GLenum, GLsizei, GLenum, GLsizei, GLsizei, GLsizei)>,
    DrawBuffers: unsafe extern "system" fn(GLsizei, *const GLenum),
    ReadBuffer: unsafe extern "system" fn(GLenum),
    RenderbufferStorageMultisample: unsafe extern "system" fn(GLenum, GLsizei, GLenum, GLsizei, GLsizei),
    ClearBufferfv: unsafe extern "system" fn(GLenum, GLint, *const GLfloat),
    ClearBufferiv: unsafe extern "system" fn(GLenum, GLint, *const GLint),
    ClearBufferuiv: unsafe extern "system" fn(GLenum, GLint, *const GLuint),
    ClearBufferfi: unsafe extern "system" fn(GLenum, GLint, GLfloat, GLint),
    InvalidateFramebuffer: Option<unsafe extern "system" fn(GLenum, GLsizei, *const GLenum)>,
    GenSamplers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    DeleteSamplers: unsafe extern "system" fn(GLsizei, *const GLuint),
    BindSampler: unsafe extern "system" fn(GLuint, GLuint),
    SamplerParameteri: unsafe extern "system" fn(GLuint, GLenum, GLint),
    SamplerParameterf: unsafe extern "system" fn(GLuint, GLenum, GLfloat),
}

impl WebGlFns {
    #[allow(clippy::missing_transmute_annotations)]
    unsafe fn load<F>(mut loader: F) -> Result<Self, String>
    where
        F: FnMut(&[u8]) -> *const c_void,
    {
        macro_rules! sym {
            ($name:literal) => {{
                let ptr = loader(concat!($name, "\0").as_bytes());
                if ptr.is_null() {
                    return Err(format!("WebGL: missing OpenGL symbol {}", $name));
                }
                unsafe { core::mem::transmute(ptr) }
            }};
        }
        macro_rules! opt_sym {
            ($name:literal) => {{
                let ptr = loader(concat!($name, "\0").as_bytes());
                if ptr.is_null() { None } else { Some(unsafe { core::mem::transmute(ptr) }) }
            }};
        }

        Ok(Self {
            GetError: sym!("glGetError"),
            GetString: sym!("glGetString"),
            GetIntegerv: sym!("glGetIntegerv"),
            GetFloatv: sym!("glGetFloatv"),
            GetBooleanv: sym!("glGetBooleanv"),
            IsEnabled: sym!("glIsEnabled"),
            Enable: sym!("glEnable"),
            Disable: sym!("glDisable"),
            Hint: sym!("glHint"),
            Flush: sym!("glFlush"),
            Finish: sym!("glFinish"),

            Viewport: sym!("glViewport"),
            Scissor: sym!("glScissor"),
            ClearColor: sym!("glClearColor"),
            ClearDepthf: opt_sym!("glClearDepthf"),
            ClearDepth: opt_sym!("glClearDepth"),
            ClearStencil: sym!("glClearStencil"),
            Clear: sym!("glClear"),
            ColorMask: sym!("glColorMask"),
            DepthMask: sym!("glDepthMask"),
            DepthFunc: sym!("glDepthFunc"),
            DepthRangef: opt_sym!("glDepthRangef"),
            DepthRange: opt_sym!("glDepthRange"),
            CullFace: sym!("glCullFace"),
            FrontFace: sym!("glFrontFace"),
            LineWidth: sym!("glLineWidth"),
            PolygonOffset: sym!("glPolygonOffset"),
            SampleCoverage: sym!("glSampleCoverage"),

            BlendFunc: sym!("glBlendFunc"),
            BlendFuncSeparate: sym!("glBlendFuncSeparate"),
            BlendEquation: sym!("glBlendEquation"),
            BlendEquationSeparate: sym!("glBlendEquationSeparate"),
            BlendColor: sym!("glBlendColor"),

            StencilFunc: sym!("glStencilFunc"),
            StencilFuncSeparate: sym!("glStencilFuncSeparate"),
            StencilMask: sym!("glStencilMask"),
            StencilMaskSeparate: sym!("glStencilMaskSeparate"),
            StencilOp: sym!("glStencilOp"),
            StencilOpSeparate: sym!("glStencilOpSeparate"),

            PixelStorei: sym!("glPixelStorei"),
            ReadPixels: sym!("glReadPixels"),
            GenTextures: sym!("glGenTextures"),
            DeleteTextures: sym!("glDeleteTextures"),
            ActiveTexture: sym!("glActiveTexture"),
            BindTexture: sym!("glBindTexture"),
            TexImage2D: sym!("glTexImage2D"),
            TexSubImage2D: sym!("glTexSubImage2D"),
            CopyTexImage2D: sym!("glCopyTexImage2D"),
            CopyTexSubImage2D: sym!("glCopyTexSubImage2D"),
            TexParameteri: sym!("glTexParameteri"),
            TexParameterf: sym!("glTexParameterf"),
            GetTexParameteriv: sym!("glGetTexParameteriv"),
            GenerateMipmap: sym!("glGenerateMipmap"),

            GenVertexArrays: sym!("glGenVertexArrays"),
            DeleteVertexArrays: sym!("glDeleteVertexArrays"),
            BindVertexArray: sym!("glBindVertexArray"),
            GenBuffers: sym!("glGenBuffers"),
            DeleteBuffers: sym!("glDeleteBuffers"),
            BindBuffer: sym!("glBindBuffer"),
            BufferData: sym!("glBufferData"),
            BufferSubData: sym!("glBufferSubData"),
            GetBufferParameteriv: sym!("glGetBufferParameteriv"),
            EnableVertexAttribArray: sym!("glEnableVertexAttribArray"),
            DisableVertexAttribArray: sym!("glDisableVertexAttribArray"),
            VertexAttribPointer: sym!("glVertexAttribPointer"),
            VertexAttrib1f: sym!("glVertexAttrib1f"),
            VertexAttrib2f: sym!("glVertexAttrib2f"),
            VertexAttrib3f: sym!("glVertexAttrib3f"),
            VertexAttrib4f: sym!("glVertexAttrib4f"),
            DrawArrays: sym!("glDrawArrays"),
            DrawElements: sym!("glDrawElements"),

            CreateShader: sym!("glCreateShader"),
            DeleteShader: sym!("glDeleteShader"),
            ShaderSource: sym!("glShaderSource"),
            CompileShader: sym!("glCompileShader"),
            GetShaderiv: sym!("glGetShaderiv"),
            GetShaderInfoLog: sym!("glGetShaderInfoLog"),
            GetShaderPrecisionFormat: opt_sym!("glGetShaderPrecisionFormat"),
            CreateProgram: sym!("glCreateProgram"),
            DeleteProgram: sym!("glDeleteProgram"),
            AttachShader: sym!("glAttachShader"),
            DetachShader: sym!("glDetachShader"),
            LinkProgram: sym!("glLinkProgram"),
            ValidateProgram: sym!("glValidateProgram"),
            UseProgram: sym!("glUseProgram"),
            GetProgramiv: sym!("glGetProgramiv"),
            GetProgramInfoLog: sym!("glGetProgramInfoLog"),
            GetActiveAttrib: sym!("glGetActiveAttrib"),
            GetActiveUniform: sym!("glGetActiveUniform"),
            GetAttribLocation: sym!("glGetAttribLocation"),
            BindAttribLocation: sym!("glBindAttribLocation"),
            GetUniformLocation: sym!("glGetUniformLocation"),

            Uniform1f: sym!("glUniform1f"),
            Uniform2f: sym!("glUniform2f"),
            Uniform3f: sym!("glUniform3f"),
            Uniform4f: sym!("glUniform4f"),
            Uniform1i: sym!("glUniform1i"),
            Uniform2i: sym!("glUniform2i"),
            Uniform3i: sym!("glUniform3i"),
            Uniform4i: sym!("glUniform4i"),
            Uniform1fv: sym!("glUniform1fv"),
            Uniform2fv: sym!("glUniform2fv"),
            Uniform3fv: sym!("glUniform3fv"),
            Uniform4fv: sym!("glUniform4fv"),
            Uniform1iv: sym!("glUniform1iv"),
            Uniform2iv: sym!("glUniform2iv"),
            Uniform3iv: sym!("glUniform3iv"),
            Uniform4iv: sym!("glUniform4iv"),
            UniformMatrix2fv: sym!("glUniformMatrix2fv"),
            UniformMatrix3fv: sym!("glUniformMatrix3fv"),
            UniformMatrix4fv: sym!("glUniformMatrix4fv"),

            GenFramebuffers: sym!("glGenFramebuffers"),
            DeleteFramebuffers: sym!("glDeleteFramebuffers"),
            BindFramebuffer: sym!("glBindFramebuffer"),
            FramebufferTexture2D: sym!("glFramebufferTexture2D"),
            FramebufferRenderbuffer: sym!("glFramebufferRenderbuffer"),
            CheckFramebufferStatus: sym!("glCheckFramebufferStatus"),
            BlitFramebuffer: sym!("glBlitFramebuffer"),
            GetFramebufferAttachmentParameteriv: sym!("glGetFramebufferAttachmentParameteriv"),
            GenRenderbuffers: sym!("glGenRenderbuffers"),
            DeleteRenderbuffers: sym!("glDeleteRenderbuffers"),
            BindRenderbuffer: sym!("glBindRenderbuffer"),
            RenderbufferStorage: sym!("glRenderbufferStorage"),
            GetRenderbufferParameteriv: sym!("glGetRenderbufferParameteriv"),

            DrawArraysInstanced: sym!("glDrawArraysInstanced"),
            DrawElementsInstanced: sym!("glDrawElementsInstanced"),
            VertexAttribDivisor: sym!("glVertexAttribDivisor"),
            VertexAttribIPointer: sym!("glVertexAttribIPointer"),
            Uniform1ui: sym!("glUniform1ui"),
            Uniform2ui: sym!("glUniform2ui"),
            Uniform3ui: sym!("glUniform3ui"),
            Uniform4ui: sym!("glUniform4ui"),
            Uniform1uiv: sym!("glUniform1uiv"),
            Uniform2uiv: sym!("glUniform2uiv"),
            Uniform3uiv: sym!("glUniform3uiv"),
            Uniform4uiv: sym!("glUniform4uiv"),
            UniformMatrix2x3fv: sym!("glUniformMatrix2x3fv"),
            UniformMatrix3x2fv: sym!("glUniformMatrix3x2fv"),
            UniformMatrix2x4fv: sym!("glUniformMatrix2x4fv"),
            UniformMatrix4x2fv: sym!("glUniformMatrix4x2fv"),
            UniformMatrix3x4fv: sym!("glUniformMatrix3x4fv"),
            UniformMatrix4x3fv: sym!("glUniformMatrix4x3fv"),
            GetUniformBlockIndex: sym!("glGetUniformBlockIndex"),
            UniformBlockBinding: sym!("glUniformBlockBinding"),
            BindBufferBase: sym!("glBindBufferBase"),
            BindBufferRange: sym!("glBindBufferRange"),
            CopyBufferSubData: sym!("glCopyBufferSubData"),
            GetActiveUniformBlockiv: sym!("glGetActiveUniformBlockiv"),
            GetActiveUniformBlockName: sym!("glGetActiveUniformBlockName"),
            TexImage3D: sym!("glTexImage3D"),
            TexSubImage3D: sym!("glTexSubImage3D"),
            TexStorage2D: opt_sym!("glTexStorage2D"),
            TexStorage3D: opt_sym!("glTexStorage3D"),
            DrawBuffers: sym!("glDrawBuffers"),
            ReadBuffer: sym!("glReadBuffer"),
            RenderbufferStorageMultisample: sym!("glRenderbufferStorageMultisample"),
            ClearBufferfv: sym!("glClearBufferfv"),
            ClearBufferiv: sym!("glClearBufferiv"),
            ClearBufferuiv: sym!("glClearBufferuiv"),
            ClearBufferfi: sym!("glClearBufferfi"),
            InvalidateFramebuffer: opt_sym!("glInvalidateFramebuffer"),
            GenSamplers: sym!("glGenSamplers"),
            DeleteSamplers: sym!("glDeleteSamplers"),
            BindSampler: sym!("glBindSampler"),
            SamplerParameteri: sym!("glSamplerParameteri"),
            SamplerParameterf: sym!("glSamplerParameterf"),
        })
    }

    unsafe fn get_string(&self, name: GLenum) -> String {
        let p = unsafe { (self.GetString)(name) };
        if p.is_null() {
            return String::new();
        }
        unsafe { core::ffi::CStr::from_ptr(p as *const c_char) }.to_string_lossy().into_owned()
    }
}

/// Hardware-accelerated WebGL 1.0 / 2.0 rendering context with an offscreen FBO.
pub struct WebGlContext {
    ctx: GlContext,
    gl: WebGlFns,
    width: u32,
    height: u32,
    attrs: WebGlContextAttrs,
    is_webgl2: bool,

    default_fbo: GLuint,
    /// When `msaa_samples > 0`, `default_fbo` uses multisampled renderbuffers
    /// (`msaa_color_rb` + `depth_stencil_rb`) and resolves into `resolve_fbo`
    /// (`color_tex`) on `read_rgba_top_down`, `read_pixels`, `copy_tex_*`.
    resolve_fbo: GLuint,
    msaa_color_rb: GLuint,
    msaa_samples: i32,
    color_tex: GLuint,
    depth_stencil_rb: GLuint,
    default_vao: GLuint,
    /// Zero-copy shared export slot (double-buffered VRAM textures when
    /// running in the primary window's EGL/WGL share group).
    export_fbo: GLuint,
    export_textures: Option<([Arc<SharedGlTexGuard>; 2], u32, u32)>,
    export_next: usize,
    export_gen: u64,

    next_id: u32,
    shaders: HashMap<u32, (GLuint, GLenum, String)>,
    programs: HashMap<u32, GLuint>,
    buffers: HashMap<u32, GLuint>,
    textures: HashMap<u32, GLuint>,
    framebuffers: HashMap<u32, GLuint>,
    renderbuffers: HashMap<u32, GLuint>,
    vaos: HashMap<u32, GLuint>,
    samplers: HashMap<u32, GLuint>,
    uniform_locs: HashMap<u32, (u32, GLint)>,

    bound_fbo: u32,
    bound_read_fbo: u32,
    bound_program: u32,
    bound_vao: u32,
    flip_y: bool,
    premultiply_alpha: bool,
    colorspace_conversion: i32,
    pack_alignment: i32,
    unpack_alignment: i32,
    synth_error: GLenum,
    dirty: bool,
}

impl WebGlContext {
    /// Create a new hardware-accelerated WebGL 1.0 context sized `(width, height)`.
    /// Respects `SLOP_NO_GPU` so software-only runs disable WebGL cleanly.
    pub fn new(width: u32, height: u32, attrs: WebGlContextAttrs) -> Result<Self, String> {
        Self::new_with_version(width, height, attrs, false)
    }

    /// Create a WebGL 1.0 (`is_webgl2 = false`) or WebGL 2.0 (`is_webgl2 = true`) context.
    pub fn new_with_version(width: u32, height: u32, attrs: WebGlContextAttrs, is_webgl2: bool) -> Result<Self, String> {
        if crate::GpuRenderer::disabled_by_env() {
            return Err("WebGL disabled by SLOP_NO_GPU".into());
        }
        let w = width.max(1);
        let h = height.max(1);
        let (ctx, _shared) = GlContext::create_shared_headless(w, h)?;
        ctx.make_current()?;
        let gl = unsafe { WebGlFns::load(|name| ctx.get_proc_address(name))? };

        let mut default_vao = 0;
        let mut default_fbo = 0;
        let mut resolve_fbo = 0;
        let mut msaa_color_rb = 0;
        let mut color_tex = 0;
        let mut depth_stencil_rb = 0;
        unsafe {
            (gl.GenVertexArrays)(1, &mut default_vao);
            (gl.BindVertexArray)(default_vao);
            (gl.GenFramebuffers)(1, &mut default_fbo);
            (gl.GenFramebuffers)(1, &mut resolve_fbo);
            (gl.GenRenderbuffers)(1, &mut msaa_color_rb);
            (gl.GenTextures)(1, &mut color_tex);
            (gl.GenRenderbuffers)(1, &mut depth_stencil_rb);
        }

        let mut me = Self {
            ctx,
            gl,
            width: w,
            height: h,
            attrs,
            is_webgl2,
            default_fbo,
            resolve_fbo,
            msaa_color_rb,
            msaa_samples: 0,
            color_tex,
            depth_stencil_rb,
            default_vao,
            export_fbo: 0,
            export_textures: None,
            export_next: 0,
            export_gen: 0,
            next_id: 1,
            shaders: HashMap::new(),
            programs: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            framebuffers: HashMap::new(),
            renderbuffers: HashMap::new(),
            vaos: HashMap::new(),
            samplers: HashMap::new(),
            uniform_locs: HashMap::new(),
            bound_fbo: 0,
            bound_read_fbo: 0,
            bound_program: 0,
            bound_vao: 0,
            flip_y: false,
            premultiply_alpha: false,
            colorspace_conversion: 0x9244, // BROWSER_DEFAULT_WEBGL
            pack_alignment: 4,
            unpack_alignment: 4,
            synth_error: GL_NO_ERROR,
            dirty: false,
        };
        me.allocate_default_fbo(w, h)?;
        // WebGL 1.0 2.2: the viewport and scissor box start at the drawing
        // buffer's size. GL starts them at the size of the surface the
        // context was first made current with (a 1x1 hidden window on
        // Windows), so they are set here.
        unsafe {
            (me.gl.Viewport)(0, 0, w as GLsizei, h as GLsizei);
            (me.gl.Scissor)(0, 0, w as GLsizei, h as GLsizei);
        }
        Ok(me)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    #[inline]
    fn bind_ctx(&self) -> bool {
        self.ctx.make_current().is_ok()
    }

    fn record_error(&mut self, err: GLenum) {
        if self.synth_error == GL_NO_ERROR && err != GL_NO_ERROR {
            self.synth_error = err;
        }
    }

    fn allocate_default_fbo(&mut self, w: u32, h: u32) -> Result<(), String> {
        self.ctx.make_current()?;
        unsafe {
            let mut prev_tex = 0;
            let mut prev_rb = 0;
            (self.gl.GetIntegerv)(GL_TEXTURE_BINDING_2D, &mut prev_tex);
            (self.gl.GetIntegerv)(GL_RENDERBUFFER_BINDING, &mut prev_rb);

            // Always back `color_tex` (single-sampled RGBA8) for single-sample
            // rendering or MSAA resolve target.
            (self.gl.BindTexture)(GL_TEXTURE_2D, self.color_tex);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (self.gl.TexImage2D)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8 as GLint,
                w as GLsizei,
                h as GLsizei,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                core::ptr::null(),
            );

            // Try 4x MSAA on `default_fbo` when `attrs.antialias` is requested.
            let mut active_samples = 0i32;
            if self.attrs.antialias {
                let mut max_samples = 0i32;
                (self.gl.GetIntegerv)(0x8D57, &mut max_samples); // GL_MAX_SAMPLES
                let req = max_samples.clamp(0, 4);
                if req >= 2 {
                    (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, self.default_fbo);
                    (self.gl.BindRenderbuffer)(GL_RENDERBUFFER, self.msaa_color_rb);
                    (self.gl.RenderbufferStorageMultisample)(GL_RENDERBUFFER, req, GL_RGBA8, w as GLsizei, h as GLsizei);
                    (self.gl.FramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, self.msaa_color_rb);
                    if self.attrs.depth || self.attrs.stencil {
                        (self.gl.BindRenderbuffer)(GL_RENDERBUFFER, self.depth_stencil_rb);
                        (self.gl.RenderbufferStorageMultisample)(GL_RENDERBUFFER, req, GL_DEPTH24_STENCIL8, w as GLsizei, h as GLsizei);
                        (self.gl.FramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT, GL_RENDERBUFFER, self.depth_stencil_rb);
                    }
                    if (self.gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE {
                        (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, self.resolve_fbo);
                        (self.gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.color_tex, 0);
                        if (self.gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE {
                            active_samples = req;
                        }
                    }
                    // Clear any driver error from unsupported sample counts before fallback.
                    while (self.gl.GetError)() != GL_NO_ERROR {}
                }
            }
            self.msaa_samples = active_samples;

            (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, self.default_fbo);
            if active_samples == 0 {
                (self.gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.color_tex, 0);
                if self.attrs.depth || self.attrs.stencil {
                    (self.gl.BindRenderbuffer)(GL_RENDERBUFFER, self.depth_stencil_rb);
                    (self.gl.RenderbufferStorage)(GL_RENDERBUFFER, GL_DEPTH24_STENCIL8, w as GLsizei, h as GLsizei);
                    (self.gl.FramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT, GL_RENDERBUFFER, self.depth_stencil_rb);
                }
                let status = (self.gl.CheckFramebufferStatus)(GL_FRAMEBUFFER);
                if status != GL_FRAMEBUFFER_COMPLETE {
                    return Err(format!("WebGL default FBO incomplete: 0x{status:x}"));
                }
            }

            // Clear the newly allocated drawing buffer to transparent black / depth 1 / stencil 0.
            let mut prev_scissor = 0;
            (self.gl.GetBooleanv)(GL_SCISSOR_TEST, &mut prev_scissor);
            if prev_scissor != 0 {
                (self.gl.Disable)(GL_SCISSOR_TEST);
            }
            let mut prev_cc = [0.0f32; 4];
            (self.gl.GetFloatv)(GL_COLOR_CLEAR_VALUE, prev_cc.as_mut_ptr());
            let mut prev_cm = [1u8; 4];
            (self.gl.GetBooleanv)(GL_COLOR_WRITEMASK, prev_cm.as_mut_ptr());
            let mut prev_dm = 1u8;
            (self.gl.GetBooleanv)(GL_DEPTH_WRITEMASK, &mut prev_dm);

            (self.gl.ColorMask)(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
            (self.gl.DepthMask)(GL_TRUE);
            (self.gl.ClearColor)(0.0, 0.0, 0.0, if self.attrs.alpha { 0.0 } else { 1.0 });
            (self.gl.Clear)(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT);

            (self.gl.ClearColor)(prev_cc[0], prev_cc[1], prev_cc[2], prev_cc[3]);
            (self.gl.ColorMask)(prev_cm[0], prev_cm[1], prev_cm[2], prev_cm[3]);
            (self.gl.DepthMask)(prev_dm);
            if prev_scissor != 0 {
                (self.gl.Enable)(GL_SCISSOR_TEST);
            }
            (self.gl.Viewport)(0, 0, w as GLsizei, h as GLsizei);

            (self.gl.BindTexture)(GL_TEXTURE_2D, prev_tex as GLuint);
            (self.gl.BindRenderbuffer)(GL_RENDERBUFFER, prev_rb as GLuint);
            if self.bound_fbo != 0
                && let Some(&fbo) = self.framebuffers.get(&self.bound_fbo)
            {
                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, fbo);
            }
        }
        self.width = w;
        self.height = h;
        Ok(())
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn attrs(&self) -> WebGlContextAttrs {
        self.attrs
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn is_shared(&self) -> bool {
        self.ctx.is_shared()
    }

    /// Export the current default WebGL drawing buffer as a zero-copy
    /// [`ExternalTexture`] in VRAM when this context shares a texture namespace
    /// with the compositor (zero `glReadPixels`, zero CPU memory copies).
    /// Returns `None` when not shared or when non-premultiplied / opaque-forced
    /// alpha requires CPU adjustment.
    pub fn export_external_texture(&mut self) -> Option<ExternalTexture> {
        if !self.ctx.is_shared() || !self.attrs.premultiplied_alpha || !self.attrs.alpha {
            return None;
        }
        if !self.bind_ctx() {
            return None;
        }
        let (w, h) = (self.width, self.height);
        unsafe {
            let mut prev_tex = 0;
            let mut prev_scissor = 0u8;
            (self.gl.GetIntegerv)(GL_TEXTURE_BINDING_2D, &mut prev_tex);
            (self.gl.GetBooleanv)(GL_SCISSOR_TEST, &mut prev_scissor);

            if self.export_fbo == 0 {
                (self.gl.GenFramebuffers)(1, &mut self.export_fbo);
            }
            let need_alloc = self.export_textures.as_ref().is_none_or(|&(_, ew, eh)| ew != w || eh != h);
            if need_alloc {
                let mut tids = [0u32; 2];
                (self.gl.GenTextures)(2, tids.as_mut_ptr());
                for &t in &tids {
                    (self.gl.BindTexture)(GL_TEXTURE_2D, t);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                    (self.gl.TexImage2D)(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as GLint,
                        w as GLsizei,
                        h as GLsizei,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        core::ptr::null(),
                    );
                }
                self.export_textures = Some(([Arc::new(SharedGlTexGuard::new(tids[0])), Arc::new(SharedGlTexGuard::new(tids[1]))], w, h));
            }
            let idx = self.export_next;
            self.export_next ^= 1;
            self.export_gen = self.export_gen.wrapping_add(1);
            let guard = self.export_textures.as_ref()?.0[idx].clone();
            let dst_tex = guard.gl_id();

            (self.gl.Disable)(GL_SCISSOR_TEST);
            (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.export_fbo);
            (self.gl.FramebufferTexture2D)(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst_tex, 0);
            (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.default_fbo);
            (self.gl.BlitFramebuffer)(
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                0,
                0,
                w as GLsizei,
                h as GLsizei,
                GL_COLOR_BUFFER_BIT,
                GL_NEAREST as GLenum,
            );
            (self.gl.Finish)();

            // Restore WebGL user state cleanly.
            self.restore_user_fbos();
            (self.gl.BindTexture)(GL_TEXTURE_2D, prev_tex as GLuint);
            if prev_scissor != 0 {
                (self.gl.Enable)(GL_SCISSOR_TEST);
            }
            Some(ExternalTexture::new(dst_tex as u64, w, h, true, self.export_gen, guard))
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.allocate_default_fbo(w, h).is_ok() {
            self.dirty = true;
        }
    }

    /// Resolve multisampled `default_fbo` into single-sampled `resolve_fbo`
    /// so `glReadPixels` and `glCopyTex*Image2D` can read from the default
    /// drawing buffer without triggering `GL_INVALID_OPERATION`.
    unsafe fn resolve_default_fbo(&self) {
        if self.msaa_samples <= 0 {
            return;
        }
        unsafe {
            let mut prev_scissor = 0u8;
            (self.gl.GetBooleanv)(GL_SCISSOR_TEST, &mut prev_scissor);
            if prev_scissor != 0 {
                (self.gl.Disable)(GL_SCISSOR_TEST);
            }
            (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.default_fbo);
            (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.resolve_fbo);
            (self.gl.BlitFramebuffer)(
                0,
                0,
                self.width as GLsizei,
                self.height as GLsizei,
                0,
                0,
                self.width as GLsizei,
                self.height as GLsizei,
                GL_COLOR_BUFFER_BIT,
                GL_NEAREST as GLenum,
            );
            if prev_scissor != 0 {
                (self.gl.Enable)(GL_SCISSOR_TEST);
            }
        }
    }

    unsafe fn restore_user_fbos(&self) {
        unsafe {
            let draw_fbo = if self.bound_fbo == 0 {
                self.default_fbo
            } else {
                self.framebuffers.get(&self.bound_fbo).copied().unwrap_or(self.default_fbo)
            };
            let read_fbo = if self.bound_read_fbo == 0 {
                self.default_fbo
            } else {
                self.framebuffers.get(&self.bound_read_fbo).copied().unwrap_or(self.default_fbo)
            };
            if draw_fbo == read_fbo {
                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, draw_fbo);
            } else {
                (self.gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, draw_fbo);
                (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, read_fbo);
            }
        }
    }

    /// Read back the default WebGL drawing buffer as top-down RGBA8 bytes
    /// (for compositing into the browser `<canvas>`, `drawImage`, and `toDataURL`).
    /// Does not clear the dirty flag; callers delivering frames to the compositor
    /// should check/clear [`Self::take_dirty`].
    pub fn read_rgba_top_down(&self) -> Vec<u8> {
        let len = (self.width as usize) * (self.height as usize) * 4;
        let mut buf = vec![0u8; len];
        if !self.bind_ctx() || len == 0 {
            return buf;
        }
        unsafe {
            let read_src = if self.msaa_samples > 0 {
                self.resolve_default_fbo();
                self.resolve_fbo
            } else {
                self.default_fbo
            };
            (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, read_src);
            if self.pack_alignment != 1 {
                (self.gl.PixelStorei)(GL_PACK_ALIGNMENT, 1);
            }
            (self.gl.Finish)();
            (self.gl.ReadPixels)(
                0,
                0,
                self.width as GLsizei,
                self.height as GLsizei,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                buf.as_mut_ptr() as *mut c_void,
            );
            if self.pack_alignment != 1 {
                (self.gl.PixelStorei)(GL_PACK_ALIGNMENT, self.pack_alignment);
            }
            self.restore_user_fbos();
        }
        // Flip GL bottom-up origin to HTML top-down origin.
        let stride = (self.width as usize) * 4;
        let rows = self.height as usize;
        for y in 0..(rows / 2) {
            let (top, bot) = buf.split_at_mut((rows - 1 - y) * stride);
            top[y * stride..(y + 1) * stride].swap_with_slice(&mut bot[..stride]);
        }
        // If alpha:false, force opaque alpha channel.
        if !self.attrs.alpha {
            for px in buf.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        buf
    }

    // ---- Error & queries ----------------------------------------------------

    pub fn get_error(&mut self) -> u32 {
        if self.synth_error != GL_NO_ERROR {
            let e = self.synth_error;
            self.synth_error = GL_NO_ERROR;
            return e;
        }
        if !self.bind_ctx() {
            return GL_NO_ERROR;
        }
        unsafe { (self.gl.GetError)() }
    }

    pub fn get_parameter(&mut self, pname: u32) -> WebGlParam {
        if !self.bind_ctx() {
            return WebGlParam::Null;
        }
        unsafe {
            match pname {
                GL_VENDOR | GL_UNMASKED_VENDOR_WEBGL => WebGlParam::String(self.gl.get_string(GL_VENDOR)),
                GL_RENDERER | GL_UNMASKED_RENDERER_WEBGL => WebGlParam::String(self.gl.get_string(GL_RENDERER)),
                GL_VERSION => {
                    let prefix = if self.is_webgl2 { "WebGL 2.0" } else { "WebGL 1.0" };
                    WebGlParam::String(format!("{prefix} ({})", self.gl.get_string(GL_VERSION)))
                }
                GL_SHADING_LANGUAGE_VERSION => {
                    let prefix = if self.is_webgl2 { "WebGL GLSL ES 3.00" } else { "WebGL GLSL ES 1.0" };
                    WebGlParam::String(format!("{prefix} ({})", self.gl.get_string(GL_SHADING_LANGUAGE_VERSION)))
                }
                GL_VERTEX_ARRAY_BINDING => WebGlParam::Handle { kind: "vao", id: self.bound_vao },
                GL_UNPACK_FLIP_Y_WEBGL => WebGlParam::Bool(self.flip_y),
                GL_UNPACK_PREMULTIPLY_ALPHA_WEBGL => WebGlParam::Bool(self.premultiply_alpha),
                GL_UNPACK_COLORSPACE_CONVERSION_WEBGL => WebGlParam::Int(self.colorspace_conversion),
                GL_CURRENT_PROGRAM => WebGlParam::Handle { kind: "program", id: self.bound_program },
                GL_FRAMEBUFFER_BINDING => WebGlParam::Handle { kind: "framebuffer", id: self.bound_fbo },
                GL_ARRAY_BUFFER_BINDING | GL_ELEMENT_ARRAY_BUFFER_BINDING => {
                    let mut raw = 0;
                    (self.gl.GetIntegerv)(pname, &mut raw);
                    let id = self.buffers.iter().find(|&(_, &g)| g == raw as GLuint).map_or(0, |(&k, _)| k);
                    WebGlParam::Handle { kind: "buffer", id }
                }
                GL_RENDERBUFFER_BINDING => {
                    let mut raw = 0;
                    (self.gl.GetIntegerv)(pname, &mut raw);
                    let id = self.renderbuffers.iter().find(|&(_, &g)| g == raw as GLuint).map_or(0, |(&k, _)| k);
                    WebGlParam::Handle { kind: "renderbuffer", id }
                }
                GL_TEXTURE_BINDING_2D | GL_TEXTURE_BINDING_CUBE_MAP => {
                    let mut raw = 0;
                    (self.gl.GetIntegerv)(pname, &mut raw);
                    let id = self.textures.iter().find(|&(_, &g)| g == raw as GLuint).map_or(0, |(&k, _)| k);
                    WebGlParam::Handle { kind: "texture", id }
                }
                GL_VIEWPORT | GL_SCISSOR_BOX => {
                    let mut v = [0i32; 4];
                    (self.gl.GetIntegerv)(pname, v.as_mut_ptr());
                    WebGlParam::IntVec(v.to_vec())
                }
                GL_MAX_VIEWPORT_DIMS => {
                    let mut v = [0i32; 2];
                    (self.gl.GetIntegerv)(pname, v.as_mut_ptr());
                    WebGlParam::IntVec(v.to_vec())
                }
                GL_COLOR_CLEAR_VALUE | GL_BLEND_COLOR => {
                    let mut v = [0.0f32; 4];
                    (self.gl.GetFloatv)(pname, v.as_mut_ptr());
                    WebGlParam::FloatVec(v.to_vec())
                }
                GL_DEPTH_RANGE | GL_ALIASED_LINE_WIDTH_RANGE | GL_ALIASED_POINT_SIZE_RANGE => {
                    let mut v = [0.0f32; 2];
                    (self.gl.GetFloatv)(pname, v.as_mut_ptr());
                    WebGlParam::FloatVec(v.to_vec())
                }
                GL_COLOR_WRITEMASK => {
                    let mut v = [0u8; 4];
                    (self.gl.GetBooleanv)(pname, v.as_mut_ptr());
                    WebGlParam::BoolVec(v.iter().map(|&b| b != 0).collect())
                }
                GL_BLEND
                | GL_CULL_FACE
                | GL_DEPTH_TEST
                | GL_DEPTH_WRITEMASK
                | GL_DITHER
                | GL_POLYGON_OFFSET_FILL
                | GL_SAMPLE_ALPHA_TO_COVERAGE
                | GL_SAMPLE_COVERAGE
                | GL_SAMPLE_COVERAGE_INVERT
                | GL_SCISSOR_TEST
                | GL_STENCIL_TEST => {
                    let mut b = 0u8;
                    (self.gl.GetBooleanv)(pname, &mut b);
                    WebGlParam::Bool(b != 0)
                }
                GL_DEPTH_CLEAR_VALUE | GL_LINE_WIDTH | GL_POLYGON_OFFSET_FACTOR | GL_POLYGON_OFFSET_UNITS | GL_SAMPLE_COVERAGE_VALUE => {
                    let mut f = 0.0f32;
                    (self.gl.GetFloatv)(pname, &mut f);
                    WebGlParam::Float(f)
                }
                // Desktop GL 3.3 Core exposes *_COMPONENTS rather than *_VECTORS.
                GL_MAX_VERTEX_UNIFORM_VECTORS if self.ctx.flavor == GlFlavor::Desktop33 => {
                    let mut v = 0;
                    (self.gl.GetIntegerv)(GL_MAX_VERTEX_UNIFORM_COMPONENTS, &mut v);
                    WebGlParam::Int((v / 4).max(128))
                }
                GL_MAX_FRAGMENT_UNIFORM_VECTORS if self.ctx.flavor == GlFlavor::Desktop33 => {
                    let mut v = 0;
                    (self.gl.GetIntegerv)(GL_MAX_FRAGMENT_UNIFORM_COMPONENTS, &mut v);
                    WebGlParam::Int((v / 4).max(16))
                }
                GL_MAX_VARYING_VECTORS if self.ctx.flavor == GlFlavor::Desktop33 => {
                    let mut v = 0;
                    (self.gl.GetIntegerv)(GL_MAX_VARYING_FLOATS, &mut v);
                    WebGlParam::Int((v / 4).max(8))
                }
                _ => {
                    let mut v = 0;
                    (self.gl.GetIntegerv)(pname, &mut v);
                    WebGlParam::Int(v)
                }
            }
        }
    }

    // ---- State --------------------------------------------------------------

    pub fn viewport(&self, x: i32, y: i32, w: i32, h: i32) {
        if self.bind_ctx() {
            unsafe { (self.gl.Viewport)(x, y, w.max(0), h.max(0)) };
        }
    }

    pub fn scissor(&self, x: i32, y: i32, w: i32, h: i32) {
        if self.bind_ctx() {
            unsafe { (self.gl.Scissor)(x, y, w.max(0), h.max(0)) };
        }
    }

    pub fn clear_color(&self, r: f32, g: f32, b: f32, a: f32) {
        if self.bind_ctx() {
            unsafe { (self.gl.ClearColor)(r, g, b, a) };
        }
    }

    pub fn clear_depth(&self, depth: f32) {
        if !self.bind_ctx() {
            return;
        }
        unsafe {
            if let Some(f) = self.gl.ClearDepthf {
                f(depth);
            } else if let Some(f) = self.gl.ClearDepth {
                f(depth as c_double);
            }
        }
    }

    pub fn clear_stencil(&self, s: i32) {
        if self.bind_ctx() {
            unsafe { (self.gl.ClearStencil)(s) };
        }
    }

    pub fn clear(&mut self, mask: u32) {
        if !self.bind_ctx() {
            return;
        }
        unsafe { (self.gl.Clear)(mask) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn enable(&self, cap: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.Enable)(cap) };
        }
    }

    pub fn disable(&self, cap: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.Disable)(cap) };
        }
    }

    pub fn is_enabled(&self, cap: u32) -> bool {
        self.bind_ctx() && unsafe { (self.gl.IsEnabled)(cap) != 0 }
    }

    pub fn color_mask(&self, r: bool, g: bool, b: bool, a: bool) {
        if self.bind_ctx() {
            unsafe { (self.gl.ColorMask)(r as GLboolean, g as GLboolean, b as GLboolean, a as GLboolean) };
        }
    }

    pub fn depth_mask(&self, flag: bool) {
        if self.bind_ctx() {
            unsafe { (self.gl.DepthMask)(flag as GLboolean) };
        }
    }

    pub fn depth_func(&self, func: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.DepthFunc)(func) };
        }
    }

    pub fn depth_range(&self, znear: f32, zfar: f32) {
        if !self.bind_ctx() {
            return;
        }
        unsafe {
            if let Some(f) = self.gl.DepthRangef {
                f(znear, zfar);
            } else if let Some(f) = self.gl.DepthRange {
                f(znear as c_double, zfar as c_double);
            }
        }
    }

    pub fn cull_face(&self, mode: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.CullFace)(mode) };
        }
    }

    pub fn front_face(&self, mode: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.FrontFace)(mode) };
        }
    }

    pub fn line_width(&self, w: f32) {
        if self.bind_ctx() {
            unsafe { (self.gl.LineWidth)(w) };
        }
    }

    pub fn polygon_offset(&self, factor: f32, units: f32) {
        if self.bind_ctx() {
            unsafe { (self.gl.PolygonOffset)(factor, units) };
        }
    }

    pub fn sample_coverage(&self, value: f32, invert: bool) {
        if self.bind_ctx() {
            unsafe { (self.gl.SampleCoverage)(value, invert as GLboolean) };
        }
    }

    pub fn blend_func(&self, sfactor: u32, dfactor: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.BlendFunc)(sfactor, dfactor) };
        }
    }

    pub fn blend_func_separate(&self, src_rgb: u32, dst_rgb: u32, src_a: u32, dst_a: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.BlendFuncSeparate)(src_rgb, dst_rgb, src_a, dst_a) };
        }
    }

    pub fn blend_equation(&self, mode: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.BlendEquation)(mode) };
        }
    }

    pub fn blend_equation_separate(&self, mode_rgb: u32, mode_a: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.BlendEquationSeparate)(mode_rgb, mode_a) };
        }
    }

    pub fn blend_color(&self, r: f32, g: f32, b: f32, a: f32) {
        if self.bind_ctx() {
            unsafe { (self.gl.BlendColor)(r, g, b, a) };
        }
    }

    pub fn stencil_func(&self, func: u32, r: i32, mask: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilFunc)(func, r, mask) };
        }
    }

    pub fn stencil_func_separate(&self, face: u32, func: u32, r: i32, mask: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilFuncSeparate)(face, func, r, mask) };
        }
    }

    pub fn stencil_mask(&self, mask: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilMask)(mask) };
        }
    }

    pub fn stencil_mask_separate(&self, face: u32, mask: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilMaskSeparate)(face, mask) };
        }
    }

    pub fn stencil_op(&self, fail: u32, zfail: u32, zpass: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilOp)(fail, zfail, zpass) };
        }
    }

    pub fn stencil_op_separate(&self, face: u32, fail: u32, zfail: u32, zpass: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.StencilOpSeparate)(face, fail, zfail, zpass) };
        }
    }

    pub fn hint(&self, target: u32, mode: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.Hint)(target, mode) };
        }
    }

    pub fn flush(&self) {
        if self.bind_ctx() {
            unsafe { (self.gl.Flush)() };
        }
    }

    pub fn finish(&self) {
        if self.bind_ctx() {
            unsafe { (self.gl.Finish)() };
        }
    }

    pub fn pixel_storei(&mut self, pname: u32, param: i32) {
        match pname {
            GL_UNPACK_FLIP_Y_WEBGL => self.flip_y = param != 0,
            GL_UNPACK_PREMULTIPLY_ALPHA_WEBGL => self.premultiply_alpha = param != 0,
            GL_UNPACK_COLORSPACE_CONVERSION_WEBGL => self.colorspace_conversion = param,
            GL_PACK_ALIGNMENT => {
                if matches!(param, 1 | 2 | 4 | 8) {
                    self.pack_alignment = param;
                    if self.bind_ctx() {
                        unsafe { (self.gl.PixelStorei)(pname, param) };
                    }
                } else {
                    self.record_error(GL_INVALID_VALUE);
                }
            }
            GL_UNPACK_ALIGNMENT => {
                if matches!(param, 1 | 2 | 4 | 8) {
                    self.unpack_alignment = param;
                    if self.bind_ctx() {
                        unsafe { (self.gl.PixelStorei)(pname, param) };
                    }
                } else {
                    self.record_error(GL_INVALID_VALUE);
                }
            }
            _ => self.record_error(GL_INVALID_ENUM),
        }
    }

    // ---- Shaders & Programs -------------------------------------------------

    pub fn create_shader(&mut self, kind: u32) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let raw = unsafe { (self.gl.CreateShader)(kind) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.shaders.insert(id, (raw, kind, String::new()));
        id
    }

    pub fn delete_shader(&mut self, id: u32) {
        if let Some((raw, _, _)) = self.shaders.remove(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.DeleteShader)(raw) };
        }
    }

    pub fn is_shader(&self, id: u32) -> bool {
        self.shaders.contains_key(&id)
    }

    pub fn shader_source(&mut self, id: u32, source: &str) {
        let Some(&(raw, kind, _)) = self.shaders.get(&id) else {
            self.record_error(GL_INVALID_VALUE);
            return;
        };
        if let Some(entry) = self.shaders.get_mut(&id) {
            entry.2 = source.to_string();
        }
        if !self.bind_ctx() {
            return;
        }
        let is_es300 = source.trim_start().starts_with("#version 300 es");
        let glsl = match self.ctx.flavor {
            GlFlavor::Es30 => source.to_string(),
            GlFlavor::Desktop33 => {
                if is_es300 {
                    translate_glsl_es300_to_330(source)
                } else {
                    translate_glsl_es100_to_330(source, kind == GL_VERTEX_SHADER)
                }
            }
        };
        let ptr = glsl.as_ptr() as *const GLchar;
        let len = glsl.len() as GLint;
        unsafe { (self.gl.ShaderSource)(raw, 1, &ptr, &len) };
    }

    pub fn get_shader_source(&self, id: u32) -> Option<String> {
        self.shaders.get(&id).map(|(_, _, src)| src.clone())
    }

    pub fn compile_shader(&self, id: u32) {
        if let Some(&(raw, _, _)) = self.shaders.get(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.CompileShader)(raw) };
        }
    }

    pub fn get_shader_parameter(&self, id: u32, pname: u32) -> Option<i32> {
        let &(raw, _, _) = self.shaders.get(&id)?;
        if !self.bind_ctx() {
            return None;
        }
        let mut v = 0;
        unsafe { (self.gl.GetShaderiv)(raw, pname, &mut v) };
        Some(v)
    }

    pub fn get_shader_info_log(&self, id: u32) -> String {
        let Some(&(raw, _, _)) = self.shaders.get(&id) else { return String::new() };
        if !self.bind_ctx() {
            return String::new();
        }
        let mut len = 0;
        unsafe { (self.gl.GetShaderiv)(raw, GL_INFO_LOG_LENGTH, &mut len) };
        if len <= 1 {
            return String::new();
        }
        let mut buf = vec![0u8; len as usize];
        let mut out = 0;
        unsafe { (self.gl.GetShaderInfoLog)(raw, len, &mut out, buf.as_mut_ptr() as *mut GLchar) };
        buf.truncate(out.max(0) as usize);
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn get_shader_precision_format(&self, shader_type: u32, precision_type: u32) -> WebGlShaderPrecision {
        if self.bind_ctx()
            && let Some(f) = self.gl.GetShaderPrecisionFormat
        {
            let mut range = [0i32; 2];
            let mut precision = 0i32;
            unsafe { f(shader_type, precision_type, range.as_mut_ptr(), &mut precision) };
            return WebGlShaderPrecision { range_min: range[0], range_max: range[1], precision };
        }
        // IEEE 754 float / 32-bit int fallback for Desktop GL 3.3 Core.
        match precision_type {
            0x8DF0..=0x8DF2 => WebGlShaderPrecision { range_min: 127, range_max: 127, precision: 23 },
            _ => WebGlShaderPrecision { range_min: 31, range_max: 30, precision: 0 },
        }
    }

    pub fn create_program(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let raw = unsafe { (self.gl.CreateProgram)() };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.programs.insert(id, raw);
        id
    }

    pub fn delete_program(&mut self, id: u32) {
        if let Some(raw) = self.programs.remove(&id) {
            if self.bound_program == id {
                self.bound_program = 0;
            }
            self.uniform_locs.retain(|_, (p, _)| *p != id);
            if self.bind_ctx() {
                unsafe { (self.gl.DeleteProgram)(raw) };
            }
        }
    }

    pub fn is_program(&self, id: u32) -> bool {
        self.programs.contains_key(&id)
    }

    pub fn attach_shader(&self, prog_id: u32, shader_id: u32) {
        if let (Some(&prog), Some(&(sh, _, _))) = (self.programs.get(&prog_id), self.shaders.get(&shader_id))
            && self.bind_ctx()
        {
            unsafe { (self.gl.AttachShader)(prog, sh) };
        }
    }

    pub fn detach_shader(&self, prog_id: u32, shader_id: u32) {
        if let (Some(&prog), Some(&(sh, _, _))) = (self.programs.get(&prog_id), self.shaders.get(&shader_id))
            && self.bind_ctx()
        {
            unsafe { (self.gl.DetachShader)(prog, sh) };
        }
    }

    pub fn link_program(&self, prog_id: u32) {
        if let Some(&prog) = self.programs.get(&prog_id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.LinkProgram)(prog) };
        }
    }

    pub fn validate_program(&self, prog_id: u32) {
        if let Some(&prog) = self.programs.get(&prog_id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.ValidateProgram)(prog) };
        }
    }

    pub fn use_program(&mut self, prog_id: u32) {
        let raw = if prog_id == 0 {
            0
        } else if let Some(&p) = self.programs.get(&prog_id) {
            p
        } else {
            self.record_error(GL_INVALID_VALUE);
            return;
        };
        if self.bind_ctx() {
            unsafe { (self.gl.UseProgram)(raw) };
            self.bound_program = prog_id;
        }
    }

    pub fn get_program_parameter(&self, prog_id: u32, pname: u32) -> Option<i32> {
        let &prog = self.programs.get(&prog_id)?;
        if !self.bind_ctx() {
            return None;
        }
        let mut v = 0;
        unsafe { (self.gl.GetProgramiv)(prog, pname, &mut v) };
        Some(v)
    }

    pub fn get_program_info_log(&self, prog_id: u32) -> String {
        let Some(&prog) = self.programs.get(&prog_id) else { return String::new() };
        if !self.bind_ctx() {
            return String::new();
        }
        let mut len = 0;
        unsafe { (self.gl.GetProgramiv)(prog, GL_INFO_LOG_LENGTH, &mut len) };
        if len <= 1 {
            return String::new();
        }
        let mut buf = vec![0u8; len as usize];
        let mut out = 0;
        unsafe { (self.gl.GetProgramInfoLog)(prog, len, &mut out, buf.as_mut_ptr() as *mut GLchar) };
        buf.truncate(out.max(0) as usize);
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn get_active_attrib(&self, prog_id: u32, index: u32) -> Option<WebGlActiveInfo> {
        let &prog = self.programs.get(&prog_id)?;
        if !self.bind_ctx() {
            return None;
        }
        let mut name_buf = [0u8; 256];
        let mut length = 0;
        let mut size = 0;
        let mut kind = 0;
        unsafe {
            (self.gl.GetActiveAttrib)(
                prog,
                index,
                name_buf.len() as GLsizei,
                &mut length,
                &mut size,
                &mut kind,
                name_buf.as_mut_ptr() as *mut GLchar,
            );
        }
        if length <= 0 {
            return None;
        }
        Some(WebGlActiveInfo {
            name: String::from_utf8_lossy(&name_buf[..length as usize]).into_owned(),
            size,
            kind,
        })
    }

    pub fn get_active_uniform(&self, prog_id: u32, index: u32) -> Option<WebGlActiveInfo> {
        let &prog = self.programs.get(&prog_id)?;
        if !self.bind_ctx() {
            return None;
        }
        let mut name_buf = [0u8; 256];
        let mut length = 0;
        let mut size = 0;
        let mut kind = 0;
        unsafe {
            (self.gl.GetActiveUniform)(
                prog,
                index,
                name_buf.len() as GLsizei,
                &mut length,
                &mut size,
                &mut kind,
                name_buf.as_mut_ptr() as *mut GLchar,
            );
        }
        if length <= 0 {
            return None;
        }
        Some(WebGlActiveInfo {
            name: String::from_utf8_lossy(&name_buf[..length as usize]).into_owned(),
            size,
            kind,
        })
    }

    pub fn get_attrib_location(&self, prog_id: u32, name: &str) -> i32 {
        let Some(&prog) = self.programs.get(&prog_id) else { return -1 };
        if !self.bind_ctx() {
            return -1;
        }
        let Ok(cstr) = std::ffi::CString::new(name) else { return -1 };
        unsafe { (self.gl.GetAttribLocation)(prog, cstr.as_ptr()) }
    }

    pub fn bind_attrib_location(&self, prog_id: u32, index: u32, name: &str) {
        let Some(&prog) = self.programs.get(&prog_id) else { return };
        let Ok(cstr) = std::ffi::CString::new(name) else { return };
        if self.bind_ctx() {
            unsafe { (self.gl.BindAttribLocation)(prog, index, cstr.as_ptr()) };
        }
    }

    pub fn get_uniform_location(&mut self, prog_id: u32, name: &str) -> Option<u32> {
        let &prog = self.programs.get(&prog_id)?;
        if !self.bind_ctx() {
            return None;
        }
        let cstr = std::ffi::CString::new(name).ok()?;
        let loc = unsafe { (self.gl.GetUniformLocation)(prog, cstr.as_ptr()) };
        if loc < 0 {
            return None;
        }
        let id = self.alloc_id();
        self.uniform_locs.insert(id, (prog_id, loc));
        Some(id)
    }

    fn resolve_uniform(&mut self, loc_id: u32) -> Option<GLint> {
        if loc_id == 0 {
            return None;
        }
        let &(prog_id, loc) = self.uniform_locs.get(&loc_id)?;
        if prog_id != self.bound_program {
            self.record_error(GL_INVALID_OPERATION);
            return None;
        }
        Some(loc)
    }

    // ---- Uniform setters ----------------------------------------------------

    pub fn uniform_1f(&mut self, loc_id: u32, x: f32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform1f)(loc, x) }; }
    }
    pub fn uniform_2f(&mut self, loc_id: u32, x: f32, y: f32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform2f)(loc, x, y) }; }
    }
    pub fn uniform_3f(&mut self, loc_id: u32, x: f32, y: f32, z: f32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform3f)(loc, x, y, z) }; }
    }
    pub fn uniform_4f(&mut self, loc_id: u32, x: f32, y: f32, z: f32, w: f32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform4f)(loc, x, y, z, w) }; }
    }
    pub fn uniform_1i(&mut self, loc_id: u32, x: i32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform1i)(loc, x) }; }
    }
    pub fn uniform_2i(&mut self, loc_id: u32, x: i32, y: i32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform2i)(loc, x, y) }; }
    }
    pub fn uniform_3i(&mut self, loc_id: u32, x: i32, y: i32, z: i32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform3i)(loc, x, y, z) }; }
    }
    pub fn uniform_4i(&mut self, loc_id: u32, x: i32, y: i32, z: i32, w: i32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform4i)(loc, x, y, z, w) }; }
    }

    pub fn uniform_fv(&mut self, loc_id: u32, comps: usize, data: &[f32]) {
        if data.is_empty() || !data.len().is_multiple_of(comps) {
            return;
        }
        let Some(loc) = self.resolve_uniform(loc_id) else { return };
        if !self.bind_ctx() {
            return;
        }
        let count = (data.len() / comps) as GLsizei;
        unsafe {
            match comps {
                1 => (self.gl.Uniform1fv)(loc, count, data.as_ptr()),
                2 => (self.gl.Uniform2fv)(loc, count, data.as_ptr()),
                3 => (self.gl.Uniform3fv)(loc, count, data.as_ptr()),
                4 => (self.gl.Uniform4fv)(loc, count, data.as_ptr()),
                _ => {}
            }
        }
    }

    pub fn uniform_iv(&mut self, loc_id: u32, comps: usize, data: &[i32]) {
        if data.is_empty() || !data.len().is_multiple_of(comps) {
            return;
        }
        let Some(loc) = self.resolve_uniform(loc_id) else { return };
        if !self.bind_ctx() {
            return;
        }
        let count = (data.len() / comps) as GLsizei;
        unsafe {
            match comps {
                1 => (self.gl.Uniform1iv)(loc, count, data.as_ptr()),
                2 => (self.gl.Uniform2iv)(loc, count, data.as_ptr()),
                3 => (self.gl.Uniform3iv)(loc, count, data.as_ptr()),
                4 => (self.gl.Uniform4iv)(loc, count, data.as_ptr()),
                _ => {}
            }
        }
    }

    pub fn uniform_matrix_fv(&mut self, loc_id: u32, dim: usize, transpose: bool, data: &[f32]) {
        let stride = dim * dim;
        if data.is_empty() || !data.len().is_multiple_of(stride) {
            return;
        }
        let Some(loc) = self.resolve_uniform(loc_id) else { return };
        if !self.bind_ctx() {
            return;
        }
        let count = (data.len() / stride) as GLsizei;
        let t = if transpose { GL_TRUE } else { GL_FALSE };
        unsafe {
            match dim {
                2 => (self.gl.UniformMatrix2fv)(loc, count, t, data.as_ptr()),
                3 => (self.gl.UniformMatrix3fv)(loc, count, t, data.as_ptr()),
                4 => (self.gl.UniformMatrix4fv)(loc, count, t, data.as_ptr()),
                _ => {}
            }
        }
    }

    // ---- Buffers & Vertex Attributes ----------------------------------------

    pub fn create_buffer(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenBuffers)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.buffers.insert(id, raw);
        id
    }

    pub fn delete_buffer(&mut self, id: u32) {
        if let Some(raw) = self.buffers.remove(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.DeleteBuffers)(1, &raw) };
        }
    }

    pub fn is_buffer(&self, id: u32) -> bool {
        self.buffers.contains_key(&id)
    }

    pub fn bind_buffer(&self, target: u32, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 { 0 } else { self.buffers.get(&id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindBuffer)(target, raw) };
    }

    pub fn buffer_data_size(&self, target: u32, size: isize, usage: u32) {
        if self.bind_ctx() && size >= 0 {
            unsafe { (self.gl.BufferData)(target, size, core::ptr::null(), usage) };
        }
    }

    pub fn buffer_data_bytes(&self, target: u32, data: &[u8], usage: u32) {
        if self.bind_ctx() {
            let ptr = if data.is_empty() { core::ptr::null() } else { data.as_ptr() as *const c_void };
            unsafe { (self.gl.BufferData)(target, data.len() as GLsizeiptr, ptr, usage) };
        }
    }

    pub fn buffer_sub_data(&self, target: u32, offset: isize, data: &[u8]) {
        if self.bind_ctx() && offset >= 0 && !data.is_empty() {
            unsafe { (self.gl.BufferSubData)(target, offset, data.len() as GLsizeiptr, data.as_ptr() as *const c_void) };
        }
    }

    pub fn get_buffer_parameter(&self, target: u32, pname: u32) -> i32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut v = 0;
        unsafe { (self.gl.GetBufferParameteriv)(target, pname, &mut v) };
        v
    }

    pub fn enable_vertex_attrib_array(&self, index: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.EnableVertexAttribArray)(index) };
        }
    }

    pub fn disable_vertex_attrib_array(&self, index: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.DisableVertexAttribArray)(index) };
        }
    }

    pub fn vertex_attrib_pointer(&self, index: u32, size: i32, kind: u32, normalized: bool, stride: i32, offset: usize) {
        if self.bind_ctx() {
            unsafe {
                (self.gl.VertexAttribPointer)(
                    index,
                    size,
                    kind,
                    normalized as GLboolean,
                    stride,
                    offset as *const c_void,
                );
            }
        }
    }

    pub fn vertex_attrib_1f(&self, index: u32, x: f32) {
        if self.bind_ctx() { unsafe { (self.gl.VertexAttrib1f)(index, x) }; }
    }
    pub fn vertex_attrib_2f(&self, index: u32, x: f32, y: f32) {
        if self.bind_ctx() { unsafe { (self.gl.VertexAttrib2f)(index, x, y) }; }
    }
    pub fn vertex_attrib_3f(&self, index: u32, x: f32, y: f32, z: f32) {
        if self.bind_ctx() { unsafe { (self.gl.VertexAttrib3f)(index, x, y, z) }; }
    }
    pub fn vertex_attrib_4f(&self, index: u32, x: f32, y: f32, z: f32, w: f32) {
        if self.bind_ctx() { unsafe { (self.gl.VertexAttrib4f)(index, x, y, z, w) }; }
    }

    // ---- Drawing ------------------------------------------------------------

    pub fn draw_arrays(&mut self, mode: u32, first: i32, count: i32) {
        if !self.bind_ctx() || count <= 0 {
            return;
        }
        unsafe { (self.gl.DrawArrays)(mode, first, count) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn draw_elements(&mut self, mode: u32, count: i32, kind: u32, offset: usize) {
        if !self.bind_ctx() || count <= 0 {
            return;
        }
        unsafe { (self.gl.DrawElements)(mode, count, kind, offset as *const c_void) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    /// WebGL `gl.readPixels`: reads pixels from the currently bound FBO in GL
    /// bottom-up order.
    pub fn read_pixels(&self, x: i32, y: i32, width: i32, height: i32, format: u32, kind: u32) -> Vec<u8> {
        if width <= 0 || height <= 0 || !self.bind_ctx() {
            return Vec::new();
        }
        let bpp = match (format, kind) {
            (GL_RGBA, GL_UNSIGNED_BYTE) => 4usize,
            (GL_RGB, GL_UNSIGNED_BYTE) => 3usize,
            (GL_ALPHA, GL_UNSIGNED_BYTE) => 1usize,
            _ => 4usize,
        };
        let row_bytes = (width as usize) * bpp;
        let align = self.pack_alignment.max(1) as usize;
        let stride = row_bytes.div_ceil(align) * align;
        let mut out = vec![0u8; stride * (height as usize)];
        unsafe {
            let need_resolve = self.msaa_samples > 0 && self.bound_read_fbo == 0;
            if need_resolve {
                self.resolve_default_fbo();
                (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.resolve_fbo);
            }
            (self.gl.Finish)();
            (self.gl.ReadPixels)(x, y, width, height, format, kind, out.as_mut_ptr() as *mut c_void);
            if need_resolve {
                self.restore_user_fbos();
            }
        }
        out
    }

    // ---- Textures -----------------------------------------------------------

    pub fn create_texture(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenTextures)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.textures.insert(id, raw);
        id
    }

    pub fn delete_texture(&mut self, id: u32) {
        if let Some(raw) = self.textures.remove(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.DeleteTextures)(1, &raw) };
        }
    }

    pub fn is_texture(&self, id: u32) -> bool {
        self.textures.contains_key(&id)
    }

    pub fn active_texture(&self, unit: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.ActiveTexture)(unit) };
        }
    }

    pub fn bind_texture(&self, target: u32, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 { 0 } else { self.textures.get(&id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindTexture)(target, raw) };
    }

    pub fn tex_parameteri(&self, target: u32, pname: u32, param: i32) {
        if self.bind_ctx() {
            unsafe { (self.gl.TexParameteri)(target, pname, param) };
        }
    }

    pub fn tex_parameterf(&self, target: u32, pname: u32, param: f32) {
        if self.bind_ctx() {
            unsafe { (self.gl.TexParameterf)(target, pname, param) };
        }
    }

    pub fn get_tex_parameter(&self, target: u32, pname: u32) -> i32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut v = 0;
        unsafe { (self.gl.GetTexParameteriv)(target, pname, &mut v) };
        v
    }

    pub fn generate_mipmap(&self, target: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.GenerateMipmap)(target) };
        }
    }

    pub fn tex_image_2d(
        &self,
        target: u32,
        level: i32,
        internalformat: u32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        kind: u32,
        pixels: Option<&[u8]>,
    ) {
        if !self.bind_ctx() || width < 0 || height < 0 {
            return;
        }
        let (gl_ifmt, gl_fmt, owned) = self.prepare_upload_pixels(internalformat, format, kind, width as usize, height as usize, pixels);
        let ptr = match (&owned, pixels) {
            (Some(v), _) => v.as_ptr() as *const c_void,
            (None, Some(s)) if !s.is_empty() => s.as_ptr() as *const c_void,
            _ => core::ptr::null(),
        };
        unsafe {
            if owned.is_some() && self.unpack_alignment != 1 {
                (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 1);
            }
            (self.gl.TexImage2D)(target, level, gl_ifmt as GLint, width, height, border, gl_fmt, kind, ptr);
            if owned.is_some() && self.unpack_alignment != 1 {
                (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, self.unpack_alignment);
            }
        }
    }

    pub fn tex_sub_image_2d(
        &self,
        target: u32,
        level: i32,
        xoffset: i32,
        yoffset: i32,
        width: i32,
        height: i32,
        format: u32,
        kind: u32,
        pixels: &[u8],
    ) {
        if !self.bind_ctx() || width <= 0 || height <= 0 || pixels.is_empty() {
            return;
        }
        let (_, gl_fmt, owned) = self.prepare_upload_pixels(format, format, kind, width as usize, height as usize, Some(pixels));
        let ptr = owned.as_ref().map_or(pixels.as_ptr(), Vec::as_ptr) as *const c_void;
        unsafe {
            if owned.is_some() && self.unpack_alignment != 1 {
                (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 1);
            }
            (self.gl.TexSubImage2D)(target, level, xoffset, yoffset, width, height, gl_fmt, kind, ptr);
            if owned.is_some() && self.unpack_alignment != 1 {
                (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, self.unpack_alignment);
            }
        }
    }

    pub fn copy_tex_image_2d(&self, target: u32, level: i32, internalformat: u32, x: i32, y: i32, w: i32, h: i32, border: i32) {
        if self.bind_ctx() {
            unsafe {
                let need_resolve = self.msaa_samples > 0 && self.bound_read_fbo == 0;
                if need_resolve {
                    self.resolve_default_fbo();
                    (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.resolve_fbo);
                }
                (self.gl.CopyTexImage2D)(target, level, internalformat, x, y, w, h, border);
                if need_resolve {
                    self.restore_user_fbos();
                }
            }
        }
    }

    pub fn copy_tex_sub_image_2d(&self, target: u32, level: i32, xoff: i32, yoff: i32, x: i32, y: i32, w: i32, h: i32) {
        if self.bind_ctx() {
            unsafe {
                let need_resolve = self.msaa_samples > 0 && self.bound_read_fbo == 0;
                if need_resolve {
                    self.resolve_default_fbo();
                    (self.gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.resolve_fbo);
                }
                (self.gl.CopyTexSubImage2D)(target, level, xoff, yoff, x, y, w, h);
                if need_resolve {
                    self.restore_user_fbos();
                }
            }
        }
    }

    fn prepare_upload_pixels(
        &self,
        internalformat: u32,
        format: u32,
        kind: u32,
        w: usize,
        h: usize,
        pixels: Option<&[u8]>,
    ) -> (u32, u32, Option<Vec<u8>>) {
        // On Desktop GL 3.3 Core, legacy LUMINANCE / ALPHA / LUMINANCE_ALPHA are removed;
        // promote them to RGBA8 when uploading u8 pixels.
        let need_promote = self.ctx.flavor == GlFlavor::Desktop33
            && matches!(format, GL_LUMINANCE | GL_ALPHA | GL_LUMINANCE_ALPHA)
            && kind == GL_UNSIGNED_BYTE;

        let Some(src) = pixels else {
            return if need_promote { (GL_RGBA8, GL_RGBA, None) } else { (internalformat, format, None) };
        };

        if !need_promote && !self.flip_y && !self.premultiply_alpha {
            return (internalformat, format, None);
        }

        if kind != GL_UNSIGNED_BYTE {
            return (internalformat, format, None);
        }

        let bpp = match format {
            GL_RGBA => 4,
            GL_RGB => 3,
            GL_LUMINANCE_ALPHA => 2,
            GL_LUMINANCE | GL_ALPHA => 1,
            _ => return (internalformat, format, None),
        };
        let row_bytes = w * bpp;
        let align = self.unpack_alignment.max(1) as usize;
        let src_stride = row_bytes.div_ceil(align) * align;
        if src.len() < src_stride.saturating_mul(h.saturating_sub(1)) + row_bytes {
            return (internalformat, format, None);
        }

        let out_bpp = if need_promote { 4 } else { bpp };
        let mut out = vec![0u8; w * h * out_bpp];
        for y in 0..h {
            let sy = if self.flip_y { h - 1 - y } else { y };
            let src_row = &src[sy * src_stride..sy * src_stride + row_bytes];
            let dst_row = &mut out[y * w * out_bpp..(y + 1) * w * out_bpp];
            if need_promote {
                for x in 0..w {
                    let (r, g, b, a) = match format {
                        GL_LUMINANCE => {
                            let l = src_row[x];
                            (l, l, l, 255)
                        }
                        GL_ALPHA => (0, 0, 0, src_row[x]),
                        GL_LUMINANCE_ALPHA => {
                            let l = src_row[x * 2];
                            (l, l, l, src_row[x * 2 + 1])
                        }
                        _ => (0, 0, 0, 255),
                    };
                    let (r, g, b) = if self.premultiply_alpha && a < 255 {
                        (
                            ((u16::from(r) * u16::from(a) + 127) / 255) as u8,
                            ((u16::from(g) * u16::from(a) + 127) / 255) as u8,
                            ((u16::from(b) * u16::from(a) + 127) / 255) as u8,
                        )
                    } else {
                        (r, g, b)
                    };
                    dst_row[x * 4..x * 4 + 4].copy_from_slice(&[r, g, b, a]);
                }
            } else {
                dst_row.copy_from_slice(src_row);
                if self.premultiply_alpha && format == GL_RGBA {
                    for px in dst_row.as_chunks_mut::<4>().0 {
                        let a = u16::from(px[3]);
                        if a < 255 {
                            px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                            px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                            px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
                        }
                    }
                }
            }
        }
        if need_promote {
            (GL_RGBA8, GL_RGBA, Some(out))
        } else {
            (internalformat, format, Some(out))
        }
    }

    // ---- Framebuffers & Renderbuffers ---------------------------------------

    pub fn create_framebuffer(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenFramebuffers)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.framebuffers.insert(id, raw);
        id
    }

    pub fn delete_framebuffer(&mut self, id: u32) {
        if let Some(raw) = self.framebuffers.remove(&id) {
            if self.bound_fbo == id {
                self.bound_fbo = 0;
                if self.bind_ctx() {
                    unsafe { (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, self.default_fbo) };
                }
            }
            if self.bind_ctx() {
                unsafe { (self.gl.DeleteFramebuffers)(1, &raw) };
            }
        }
    }

    pub fn is_framebuffer(&self, id: u32) -> bool {
        self.framebuffers.contains_key(&id)
    }

    pub fn bind_framebuffer(&mut self, target: u32, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 {
            if target == GL_READ_FRAMEBUFFER {
                self.bound_read_fbo = 0;
            } else if target == GL_DRAW_FRAMEBUFFER {
                self.bound_fbo = 0;
            } else {
                self.bound_fbo = 0;
                self.bound_read_fbo = 0;
            }
            self.default_fbo
        } else if let Some(&fbo) = self.framebuffers.get(&id) {
            if target == GL_READ_FRAMEBUFFER {
                self.bound_read_fbo = id;
            } else if target == GL_DRAW_FRAMEBUFFER {
                self.bound_fbo = id;
            } else {
                self.bound_fbo = id;
                self.bound_read_fbo = id;
            }
            fbo
        } else {
            self.record_error(GL_INVALID_OPERATION);
            return;
        };
        unsafe { (self.gl.BindFramebuffer)(target, raw) };
    }

    pub fn framebuffer_texture_2d(&self, target: u32, attachment: u32, textarget: u32, tex_id: u32, level: i32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if tex_id == 0 { 0 } else { self.textures.get(&tex_id).copied().unwrap_or(0) };
        unsafe { (self.gl.FramebufferTexture2D)(target, attachment, textarget, raw, level) };
    }

    pub fn framebuffer_renderbuffer(&self, target: u32, attachment: u32, rb_target: u32, rb_id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if rb_id == 0 { 0 } else { self.renderbuffers.get(&rb_id).copied().unwrap_or(0) };
        let att = if attachment == GL_DEPTH_STENCIL_ATTACHMENT { GL_DEPTH_STENCIL_ATTACHMENT } else { attachment };
        unsafe { (self.gl.FramebufferRenderbuffer)(target, att, rb_target, raw) };
    }

    pub fn check_framebuffer_status(&self, target: u32) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        unsafe { (self.gl.CheckFramebufferStatus)(target) }
    }

    pub fn get_framebuffer_attachment_parameter(&self, target: u32, attachment: u32, pname: u32) -> i32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut v = 0;
        unsafe { (self.gl.GetFramebufferAttachmentParameteriv)(target, attachment, pname, &mut v) };
        v
    }

    pub fn create_renderbuffer(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenRenderbuffers)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.renderbuffers.insert(id, raw);
        id
    }

    pub fn delete_renderbuffer(&mut self, id: u32) {
        if let Some(raw) = self.renderbuffers.remove(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.DeleteRenderbuffers)(1, &raw) };
        }
    }

    pub fn is_renderbuffer(&self, id: u32) -> bool {
        self.renderbuffers.contains_key(&id)
    }

    pub fn bind_renderbuffer(&self, target: u32, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 { 0 } else { self.renderbuffers.get(&id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindRenderbuffer)(target, raw) };
    }

    pub fn renderbuffer_storage(&self, target: u32, internalformat: u32, width: i32, height: i32) {
        if !self.bind_ctx() {
            return;
        }
        // WebGL 1 passes GL_DEPTH_STENCIL (0x84F9) which maps to GL_DEPTH24_STENCIL8 in GLES 3 / GL 3.3.
        let fmt = match internalformat {
            GL_DEPTH_STENCIL => GL_DEPTH24_STENCIL8,
            GL_DEPTH_COMPONENT16 | GL_STENCIL_INDEX8 | GL_DEPTH24_STENCIL8 => internalformat,
            other => other,
        };
        unsafe { (self.gl.RenderbufferStorage)(target, fmt, width.max(0), height.max(0)) };
    }

    pub fn get_renderbuffer_parameter(&self, target: u32, pname: u32) -> i32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut v = 0;
        unsafe { (self.gl.GetRenderbufferParameteriv)(target, pname, &mut v) };
        v
    }

    // ---- WebGL 1 Extensions & WebGL 2.0 (VAOs, Instancing, UBOs, 3D Tex, MRT, Samplers) ----

    pub fn create_vertex_array(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenVertexArrays)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.vaos.insert(id, raw);
        id
    }

    pub fn delete_vertex_array(&mut self, id: u32) {
        if let Some(raw) = self.vaos.remove(&id) {
            if self.bound_vao == id {
                self.bound_vao = 0;
                if self.bind_ctx() {
                    unsafe { (self.gl.BindVertexArray)(self.default_vao) };
                }
            }
            if self.bind_ctx() {
                unsafe { (self.gl.DeleteVertexArrays)(1, &raw) };
            }
        }
    }

    pub fn is_vertex_array(&self, id: u32) -> bool {
        self.vaos.contains_key(&id)
    }

    pub fn bind_vertex_array(&mut self, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 {
            self.bound_vao = 0;
            self.default_vao
        } else if let Some(&vao) = self.vaos.get(&id) {
            self.bound_vao = id;
            vao
        } else {
            self.record_error(GL_INVALID_OPERATION);
            return;
        };
        unsafe { (self.gl.BindVertexArray)(raw) };
    }

    pub fn vertex_attrib_divisor(&self, index: u32, divisor: u32) {
        if self.bind_ctx() {
            unsafe { (self.gl.VertexAttribDivisor)(index, divisor) };
        }
    }

    pub fn vertex_attrib_ipointer(&self, index: u32, size: i32, kind: u32, stride: i32, offset: usize) {
        if self.bind_ctx() {
            unsafe { (self.gl.VertexAttribIPointer)(index, size, kind, stride, offset as *const c_void) };
        }
    }

    pub fn draw_arrays_instanced(&mut self, mode: u32, first: i32, count: i32, instance_count: i32) {
        if !self.bind_ctx() || count <= 0 || instance_count <= 0 {
            return;
        }
        unsafe { (self.gl.DrawArraysInstanced)(mode, first, count, instance_count) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn draw_elements_instanced(&mut self, mode: u32, count: i32, kind: u32, offset: usize, instance_count: i32) {
        if !self.bind_ctx() || count <= 0 || instance_count <= 0 {
            return;
        }
        unsafe { (self.gl.DrawElementsInstanced)(mode, count, kind, offset as *const c_void, instance_count) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn uniform_1ui(&mut self, loc_id: u32, x: u32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform1ui)(loc, x) }; }
    }
    pub fn uniform_2ui(&mut self, loc_id: u32, x: u32, y: u32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform2ui)(loc, x, y) }; }
    }
    pub fn uniform_3ui(&mut self, loc_id: u32, x: u32, y: u32, z: u32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform3ui)(loc, x, y, z) }; }
    }
    pub fn uniform_4ui(&mut self, loc_id: u32, x: u32, y: u32, z: u32, w: u32) {
        if let Some(loc) = self.resolve_uniform(loc_id) && self.bind_ctx() { unsafe { (self.gl.Uniform4ui)(loc, x, y, z, w) }; }
    }

    pub fn uniform_uiv(&mut self, loc_id: u32, comps: usize, data: &[u32]) {
        if data.is_empty() || !data.len().is_multiple_of(comps) {
            return;
        }
        let Some(loc) = self.resolve_uniform(loc_id) else { return };
        if !self.bind_ctx() {
            return;
        }
        let count = (data.len() / comps) as GLsizei;
        unsafe {
            match comps {
                1 => (self.gl.Uniform1uiv)(loc, count, data.as_ptr()),
                2 => (self.gl.Uniform2uiv)(loc, count, data.as_ptr()),
                3 => (self.gl.Uniform3uiv)(loc, count, data.as_ptr()),
                4 => (self.gl.Uniform4uiv)(loc, count, data.as_ptr()),
                _ => {}
            }
        }
    }

    pub fn uniform_matrix_rect_fv(&mut self, loc_id: u32, cols: usize, rows: usize, transpose: bool, data: &[f32]) {
        let stride = cols * rows;
        if stride == 0 || data.is_empty() || !data.len().is_multiple_of(stride) {
            return;
        }
        let Some(loc) = self.resolve_uniform(loc_id) else { return };
        if !self.bind_ctx() {
            return;
        }
        let count = (data.len() / stride) as GLsizei;
        let t = if transpose { GL_TRUE } else { GL_FALSE };
        unsafe {
            match (cols, rows) {
                (2, 3) => (self.gl.UniformMatrix2x3fv)(loc, count, t, data.as_ptr()),
                (3, 2) => (self.gl.UniformMatrix3x2fv)(loc, count, t, data.as_ptr()),
                (2, 4) => (self.gl.UniformMatrix2x4fv)(loc, count, t, data.as_ptr()),
                (4, 2) => (self.gl.UniformMatrix4x2fv)(loc, count, t, data.as_ptr()),
                (3, 4) => (self.gl.UniformMatrix3x4fv)(loc, count, t, data.as_ptr()),
                (4, 3) => (self.gl.UniformMatrix4x3fv)(loc, count, t, data.as_ptr()),
                _ => {}
            }
        }
    }

    pub fn get_uniform_block_index(&self, prog_id: u32, name: &str) -> u32 {
        let Some(&prog) = self.programs.get(&prog_id) else { return GL_INVALID_INDEX };
        if !self.bind_ctx() {
            return GL_INVALID_INDEX;
        }
        let Ok(cstr) = std::ffi::CString::new(name) else { return GL_INVALID_INDEX };
        unsafe { (self.gl.GetUniformBlockIndex)(prog, cstr.as_ptr()) }
    }

    pub fn uniform_block_binding(&self, prog_id: u32, block_idx: u32, binding: u32) {
        if let Some(&prog) = self.programs.get(&prog_id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.UniformBlockBinding)(prog, block_idx, binding) };
        }
    }

    pub fn bind_buffer_base(&self, target: u32, index: u32, buf_id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if buf_id == 0 { 0 } else { self.buffers.get(&buf_id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindBufferBase)(target, index, raw) };
    }

    pub fn bind_buffer_range(&self, target: u32, index: u32, buf_id: u32, offset: isize, size: isize) {
        if !self.bind_ctx() || offset < 0 || size < 0 {
            return;
        }
        let raw = if buf_id == 0 { 0 } else { self.buffers.get(&buf_id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindBufferRange)(target, index, raw, offset, size) };
    }

    pub fn copy_buffer_sub_data(&self, read_target: u32, write_target: u32, read_off: isize, write_off: isize, size: isize) {
        if self.bind_ctx() && read_off >= 0 && write_off >= 0 && size > 0 {
            unsafe { (self.gl.CopyBufferSubData)(read_target, write_target, read_off, write_off, size) };
        }
    }

    pub fn get_active_uniform_block_parameter(&self, prog_id: u32, block_idx: u32, pname: u32) -> i32 {
        let Some(&prog) = self.programs.get(&prog_id) else { return 0 };
        if !self.bind_ctx() {
            return 0;
        }
        let mut v = 0;
        unsafe { (self.gl.GetActiveUniformBlockiv)(prog, block_idx, pname, &mut v) };
        v
    }

    pub fn get_active_uniform_block_name(&self, prog_id: u32, block_idx: u32) -> String {
        let Some(&prog) = self.programs.get(&prog_id) else { return String::new() };
        if !self.bind_ctx() {
            return String::new();
        }
        let mut buf = [0u8; 256];
        let mut len = 0;
        unsafe { (self.gl.GetActiveUniformBlockName)(prog, block_idx, buf.len() as GLsizei, &mut len, buf.as_mut_ptr() as *mut GLchar) };
        String::from_utf8_lossy(&buf[..len.max(0) as usize]).into_owned()
    }

    pub fn tex_image_3d(
        &self,
        target: u32,
        level: i32,
        internalformat: u32,
        w: i32,
        h: i32,
        depth: i32,
        border: i32,
        format: u32,
        kind: u32,
        pixels: Option<&[u8]>,
    ) {
        if !self.bind_ctx() || w < 0 || h < 0 || depth < 0 {
            return;
        }
        let ptr = pixels.filter(|p| !p.is_empty()).map_or(core::ptr::null(), |p| p.as_ptr() as *const c_void);
        unsafe { (self.gl.TexImage3D)(target, level, internalformat as GLint, w, h, depth, border, format, kind, ptr) };
    }

    pub fn tex_sub_image_3d(
        &self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        w: i32,
        h: i32,
        depth: i32,
        format: u32,
        kind: u32,
        pixels: &[u8],
    ) {
        if !self.bind_ctx() || w <= 0 || h <= 0 || depth <= 0 || pixels.is_empty() {
            return;
        }
        unsafe {
            (self.gl.TexSubImage3D)(target, level, xoff, yoff, zoff, w, h, depth, format, kind, pixels.as_ptr() as *const c_void);
        }
    }

    pub fn tex_storage_2d(&self, target: u32, levels: i32, internalformat: u32, w: i32, h: i32) {
        if !self.bind_ctx() || levels <= 0 || w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            if let Some(f) = self.gl.TexStorage2D {
                f(target, levels, internalformat, w, h);
            } else {
                let (mut lw, mut lh) = (w, h);
                for lvl in 0..levels {
                    (self.gl.TexImage2D)(target, lvl, internalformat as GLint, lw, lh, 0, GL_RGBA, GL_UNSIGNED_BYTE, core::ptr::null());
                    lw = (lw / 2).max(1);
                    lh = (lh / 2).max(1);
                }
            }
        }
    }

    pub fn tex_storage_3d(&self, target: u32, levels: i32, internalformat: u32, w: i32, h: i32, depth: i32) {
        if !self.bind_ctx() || levels <= 0 || w <= 0 || h <= 0 || depth <= 0 {
            return;
        }
        unsafe {
            if let Some(f) = self.gl.TexStorage3D {
                f(target, levels, internalformat, w, h, depth);
            } else {
                (self.gl.TexImage3D)(target, 0, internalformat as GLint, w, h, depth, 0, GL_RGBA, GL_UNSIGNED_BYTE, core::ptr::null());
            }
        }
    }

    pub fn draw_buffers(&self, bufs: &[u32]) {
        if self.bind_ctx() && !bufs.is_empty() {
            // When drawing to the default offscreen FBO (which uses COLOR_ATTACHMENT0, not GL_BACK),
            // map GL_BACK (0x0405) to GL_COLOR_ATTACHMENT0.
            let mapped: Vec<GLenum> = if self.bound_fbo == 0 {
                bufs.iter().map(|&b| if b == 0x0405 { GL_COLOR_ATTACHMENT0 } else { b }).collect()
            } else {
                bufs.to_vec()
            };
            unsafe { (self.gl.DrawBuffers)(mapped.len() as GLsizei, mapped.as_ptr()) };
        }
    }

    pub fn read_buffer(&self, src: u32) {
        if self.bind_ctx() {
            let mapped = if self.bound_read_fbo == 0 && src == 0x0405 { GL_COLOR_ATTACHMENT0 } else { src };
            unsafe { (self.gl.ReadBuffer)(mapped) };
        }
    }

    pub fn blit_framebuffer(&mut self, sx0: i32, sy0: i32, sx1: i32, sy1: i32, dx0: i32, dy0: i32, dx1: i32, dy1: i32, mask: u32, filter: u32) {
        if !self.bind_ctx() {
            return;
        }
        unsafe { (self.gl.BlitFramebuffer)(sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, mask, filter) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn renderbuffer_storage_multisample(&self, target: u32, samples: i32, internalformat: u32, w: i32, h: i32) {
        if !self.bind_ctx() {
            return;
        }
        let fmt = if internalformat == GL_DEPTH_STENCIL { GL_DEPTH24_STENCIL8 } else { internalformat };
        unsafe { (self.gl.RenderbufferStorageMultisample)(target, samples.max(0), fmt, w.max(0), h.max(0)) };
    }

    pub fn clear_bufferfv(&mut self, buffer: u32, drawbuffer: i32, values: &[f32]) {
        if !self.bind_ctx() || values.is_empty() {
            return;
        }
        unsafe { (self.gl.ClearBufferfv)(buffer, drawbuffer, values.as_ptr()) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn clear_bufferiv(&mut self, buffer: u32, drawbuffer: i32, values: &[i32]) {
        if !self.bind_ctx() || values.is_empty() {
            return;
        }
        unsafe { (self.gl.ClearBufferiv)(buffer, drawbuffer, values.as_ptr()) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn clear_bufferuiv(&mut self, buffer: u32, drawbuffer: i32, values: &[u32]) {
        if !self.bind_ctx() || values.is_empty() {
            return;
        }
        unsafe { (self.gl.ClearBufferuiv)(buffer, drawbuffer, values.as_ptr()) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn clear_bufferfi(&mut self, buffer: u32, drawbuffer: i32, depth: f32, stencil: i32) {
        if !self.bind_ctx() {
            return;
        }
        unsafe { (self.gl.ClearBufferfi)(buffer, drawbuffer, depth, stencil) };
        if self.bound_fbo == 0 {
            self.dirty = true;
        }
    }

    pub fn invalidate_framebuffer(&self, target: u32, attachments: &[u32]) {
        if self.bind_ctx()
            && !attachments.is_empty()
            && let Some(f) = self.gl.InvalidateFramebuffer
        {
            unsafe { f(target, attachments.len() as GLsizei, attachments.as_ptr()) };
        }
    }

    pub fn create_sampler(&mut self) -> u32 {
        if !self.bind_ctx() {
            return 0;
        }
        let mut raw = 0;
        unsafe { (self.gl.GenSamplers)(1, &mut raw) };
        if raw == 0 {
            return 0;
        }
        let id = self.alloc_id();
        self.samplers.insert(id, raw);
        id
    }

    pub fn delete_sampler(&mut self, id: u32) {
        if let Some(raw) = self.samplers.remove(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.DeleteSamplers)(1, &raw) };
        }
    }

    pub fn is_sampler(&self, id: u32) -> bool {
        self.samplers.contains_key(&id)
    }

    pub fn bind_sampler(&self, unit: u32, id: u32) {
        if !self.bind_ctx() {
            return;
        }
        let raw = if id == 0 { 0 } else { self.samplers.get(&id).copied().unwrap_or(0) };
        unsafe { (self.gl.BindSampler)(unit, raw) };
    }

    pub fn sampler_parameteri(&self, id: u32, pname: u32, param: i32) {
        if let Some(&raw) = self.samplers.get(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.SamplerParameteri)(raw, pname, param) };
        }
    }

    pub fn sampler_parameterf(&self, id: u32, pname: u32, param: f32) {
        if let Some(&raw) = self.samplers.get(&id)
            && self.bind_ctx()
        {
            unsafe { (self.gl.SamplerParameterf)(raw, pname, param) };
        }
    }
}

impl Drop for WebGlContext {
    fn drop(&mut self) {
        if self.bind_ctx() {
            unsafe {
                for &raw in self.programs.values() {
                    (self.gl.DeleteProgram)(raw);
                }
                for &(raw, _, _) in self.shaders.values() {
                    (self.gl.DeleteShader)(raw);
                }
                for &raw in self.buffers.values() {
                    (self.gl.DeleteBuffers)(1, &raw);
                }
                for &raw in self.textures.values() {
                    (self.gl.DeleteTextures)(1, &raw);
                }
                for &raw in self.framebuffers.values() {
                    (self.gl.DeleteFramebuffers)(1, &raw);
                }
                for &raw in self.renderbuffers.values() {
                    (self.gl.DeleteRenderbuffers)(1, &raw);
                }
                for &raw in self.vaos.values() {
                    (self.gl.DeleteVertexArrays)(1, &raw);
                }
                for &raw in self.samplers.values() {
                    (self.gl.DeleteSamplers)(1, &raw);
                }
                if self.export_fbo != 0 {
                    (self.gl.DeleteFramebuffers)(1, &self.export_fbo);
                }
                (self.gl.DeleteRenderbuffers)(1, &self.depth_stencil_rb);
                (self.gl.DeleteRenderbuffers)(1, &self.msaa_color_rb);
                (self.gl.DeleteTextures)(1, &self.color_tex);
                (self.gl.DeleteFramebuffers)(1, &self.resolve_fbo);
                (self.gl.DeleteFramebuffers)(1, &self.default_fbo);
                (self.gl.DeleteVertexArrays)(1, &self.default_vao);
            }
        }
    }
}

/// Translate GLSL ES 3.00 (`#version 300 es`) -> Desktop OpenGL 3.30 Core
/// (`#version 330 core`) when running on Desktop GL 3.3 Core (Windows WGL).
pub(crate) fn translate_glsl_es300_to_330(src: &str) -> String {
    let mut out = String::with_capacity(src.len() + 32);
    out.push_str("#version 330 core\n");
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#version") {
            continue;
        }
        let mut s = strip_precision_statements(line);
        for qual in ["highp", "mediump", "lowp"] {
            s = replace_word(&s, qual, "");
        }
        out.push_str(&s);
        out.push('\n');
    }
    out
}

/// Lightweight GLSL ES 1.00 -> Desktop OpenGL 3.30 Core translator.
///
/// Used only when running on Desktop OpenGL 3.3 Core (e.g., Windows WGL);
/// OpenGL ES 3.0+ drivers (Linux EGL) accept GLSL ES 1.00 directly.
pub(crate) fn translate_glsl_es100_to_330(src: &str, is_vertex: bool) -> String {
    let mut out = String::with_capacity(src.len() + 96);
    out.push_str("#version 330 core\n");
    if !is_vertex && src.contains("gl_FragColor") {
        out.push_str("out vec4 _slop_gl_FragColor;\n");
    }
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#version") {
            continue;
        }
        let mut s = strip_precision_statements(line);
        for qual in ["highp", "mediump", "lowp"] {
            s = replace_word(&s, qual, "");
        }
        if is_vertex {
            s = replace_word(&s, "attribute", "in");
            s = replace_word(&s, "varying", "out");
        } else {
            s = replace_word(&s, "varying", "in");
            s = replace_word(&s, "gl_FragColor", "_slop_gl_FragColor");
        }
        s = replace_word(&s, "texture2D", "texture");
        s = replace_word(&s, "textureCube", "texture");
        out.push_str(&s);
        out.push('\n');
    }
    out
}

/// Removes `precision <qualifier> <type>;` statements from a line, wherever
/// they are: a shader may be written on one line
/// (`precision mediump float; void main() { … }`), so dropping the line
/// would drop the shader.
fn strip_precision_statements(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = find_word(rest, "precision") {
        match rest[i..].find(';') {
            Some(end) => {
                out.push_str(&rest[..i]);
                rest = &rest[i + end + 1..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

fn find_word(haystack: &str, word: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(off) = haystack[from..].find(word) {
        let i = from + off;
        let end = i + word.len();
        if (i == 0 || !ident(bytes[i - 1])) && (end >= bytes.len() || !ident(bytes[end])) {
            return Some(i);
        }
        from = end;
    }
    None
}

fn replace_word(haystack: &str, word: &str, replacement: &str) -> String {
    let bytes = haystack.as_bytes();
    let wlen = word.len();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while i < bytes.len() {
        if haystack[i..].starts_with(word) {
            let before_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after_i = i + wlen;
            let after_ok = after_i >= bytes.len() || !(bytes[after_i].is_ascii_alphanumeric() || bytes[after_i] == b'_');
            if before_ok && after_ok {
                out.push_str(replacement);
                i = after_i;
                continue;
            }
        }
        let ch = haystack[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl::ffi::{GL_ARRAY_BUFFER, GL_COMPILE_STATUS, GL_FLOAT, GL_FRAGMENT_SHADER, GL_LINK_STATUS, GL_STATIC_DRAW, GL_TRIANGLES};

    const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
    const GL_UNSIGNED_SHORT: u32 = 0x1403;
    const GL_TEXTURE0: u32 = 0x84C0;
    const GL_NEAREST: i32 = 0x2600;

    fn bytes_of_f32(slice: &[f32]) -> &[u8] {
        unsafe { core::slice::from_raw_parts(slice.as_ptr() as *const u8, core::mem::size_of_val(slice)) }
    }

    fn bytes_of_u16(slice: &[u16]) -> &[u8] {
        unsafe { core::slice::from_raw_parts(slice.as_ptr() as *const u8, core::mem::size_of_val(slice)) }
    }

    fn compile_program(gl: &mut WebGlContext, vs: &str, fs: &str) -> u32 {
        let v = gl.create_shader(GL_VERTEX_SHADER);
        gl.shader_source(v, vs);
        gl.compile_shader(v);
        assert_eq!(gl.get_shader_parameter(v, GL_COMPILE_STATUS), Some(1), "VS log: {}", gl.get_shader_info_log(v));
        let f = gl.create_shader(GL_FRAGMENT_SHADER);
        gl.shader_source(f, fs);
        gl.compile_shader(f);
        assert_eq!(gl.get_shader_parameter(f, GL_COMPILE_STATUS), Some(1), "FS log: {}", gl.get_shader_info_log(f));
        let p = gl.create_program();
        gl.attach_shader(p, v);
        gl.attach_shader(p, f);
        gl.link_program(p);
        assert_eq!(gl.get_program_parameter(p, GL_LINK_STATUS), Some(1), "Program log: {}", gl.get_program_info_log(p));
        gl.delete_shader(v);
        gl.delete_shader(f);
        p
    }

    #[test]
    fn glsl_es100_translator_rewrites_correctly() {
        let vs = "attribute vec3 aPos;\nvarying vec2 vUv;\nvoid main() { vUv = aPos.xy; gl_Position = vec4(aPos, 1.0); }";
        let out_vs = translate_glsl_es100_to_330(vs, true);
        assert!(out_vs.starts_with("#version 330 core\n"));
        assert!(out_vs.contains("in vec3 aPos;"));
        assert!(out_vs.contains("out vec2 vUv;"));

        let fs = "precision mediump float;\nvarying vec2 vUv;\nuniform sampler2D uTex;\nvoid main() { gl_FragColor = texture2D(uTex, vUv); }";
        let out_fs = translate_glsl_es100_to_330(fs, false);
        assert!(out_fs.contains("out vec4 _slop_gl_FragColor;"));
        assert!(!out_fs.contains("precision "));
        assert!(out_fs.contains("in vec2 vUv;"));
        assert!(out_fs.contains("_slop_gl_FragColor = texture(uTex, vUv);"));
    }

    #[test]
    fn glsl_translators_keep_one_line_shaders() {
        let fs = "precision mediump float; uniform vec4 uCol; void main() { gl_FragColor = uCol; }";
        let out = translate_glsl_es100_to_330(fs, false);
        assert!(out.contains("uniform vec4 uCol; void main() { _slop_gl_FragColor = uCol; }"), "{out}");
        assert!(!out.contains("precision"), "{out}");
        let es3 = "#version 300 es
precision highp float; out vec4 o; void main() { highp float x = 1.0; o = vec4(x); }";
        let out = translate_glsl_es300_to_330(es3);
        assert!(out.contains("out vec4 o; void main() {  float x = 1.0; o = vec4(x); }"), "{out}");
    }

    #[test]
    fn webgl_draws_colored_triangle_on_gpu() {
        let Ok(mut gl) = WebGlContext::new(64, 64, WebGlContextAttrs::default()) else {
            return; // no GPU in CI
        };
        let prog = compile_program(
            &mut gl,
            "attribute vec2 aPos;
             void main() { gl_Position = vec4(aPos, 0.0, 1.0); }",
            "precision mediump float;
             uniform vec4 uColor;
             void main() { gl_FragColor = uColor; }",
        );
        gl.use_program(prog);
        let buf = gl.create_buffer();
        gl.bind_buffer(GL_ARRAY_BUFFER, buf);
        let verts: [f32; 6] = [-0.8, -0.8, 0.8, -0.8, 0.0, 0.8];
        gl.buffer_data_bytes(GL_ARRAY_BUFFER, bytes_of_f32(&verts), GL_STATIC_DRAW);
        let loc = gl.get_attrib_location(prog, "aPos") as u32;
        gl.enable_vertex_attrib_array(loc);
        gl.vertex_attrib_pointer(loc, 2, GL_FLOAT, false, 0, 0);
        let u_col = gl.get_uniform_location(prog, "uColor").unwrap();
        gl.uniform_4f(u_col, 0.0, 1.0, 0.25, 1.0);

        gl.clear_color(0.1, 0.1, 0.2, 1.0);
        gl.clear(GL_COLOR_BUFFER_BIT);
        gl.draw_arrays(GL_TRIANGLES, 0, 3);
        assert_eq!(gl.get_error(), GL_NO_ERROR);
        assert!(gl.is_dirty());
        let px = gl.read_rgba_top_down();
        assert!(gl.take_dirty());
        assert!(!gl.is_dirty());
        // Center pixel (32, 32) is inside the triangle -> green (0, 255, 64, 255).
        let c = &px[(32 * 64 + 32) * 4..][..4];
        assert_eq!(c[0], 0);
        assert_eq!(c[1], 255);
        assert!((c[2] as i32 - 64).abs() <= 2);
        assert_eq!(c[3], 255);
        // Top-left corner (2, 2) is background -> dark blue-gray (26, 26, 51, 255).
        let bg = &px[(2 * 64 + 2) * 4..][..4];
        assert!((bg[0] as i32 - 26).abs() <= 2);
        assert!((bg[2] as i32 - 51).abs() <= 2);
    }

    #[test]
    fn webgl_depth_test_indexed_textured_quad_and_fbo() {
        let Ok(mut gl) = WebGlContext::new(64, 64, WebGlContextAttrs::default()) else {
            return;
        };
        let prog = compile_program(
            &mut gl,
            "attribute vec3 aPos;
             attribute vec2 aUv;
             varying vec2 vUv;
             uniform mat4 uMvp;
             void main() { vUv = aUv; gl_Position = uMvp * vec4(aPos, 1.0); }",
            "precision mediump float;
             varying vec2 vUv;
             uniform sampler2D uTex;
             void main() { gl_FragColor = texture2D(uTex, vUv); }",
        );
        gl.use_program(prog);

        // 2x2 RGBA texture: left red, right blue.
        let tex = gl.create_texture();
        gl.active_texture(GL_TEXTURE0);
        gl.bind_texture(GL_TEXTURE_2D, tex);
        gl.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        gl.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        let texels: [u8; 16] = [
            255, 0, 0, 255, 0, 0, 255, 255,
            255, 0, 0, 255, 0, 0, 255, 255,
        ];
        gl.tex_image_2d(GL_TEXTURE_2D, 0, GL_RGBA, 2, 2, 0, GL_RGBA, GL_UNSIGNED_BYTE, Some(&texels));

        // Near quad at z = -0.2 (drawn first) and far quad at z = 0.5 (drawn second, should be occluded by depth test).
        #[rustfmt::skip]
        let verts: [f32; 40] = [
            // Near quad (4 verts: x, y, z, u, v)
            -0.8, -0.8, -0.2, 0.0, 0.0,
             0.8, -0.8, -0.2, 1.0, 0.0,
             0.8,  0.8, -0.2, 1.0, 1.0,
            -0.8,  0.8, -0.2, 0.0, 1.0,
            // Far quad (4 verts, flipped UVs so occlusion is unmistakable)
            -0.8, -0.8,  0.5, 1.0, 0.0,
             0.8, -0.8,  0.5, 0.0, 0.0,
             0.8,  0.8,  0.5, 0.0, 1.0,
            -0.8,  0.8,  0.5, 1.0, 1.0,
        ];
        let indices: [u16; 12] = [0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];

        let vbo = gl.create_buffer();
        gl.bind_buffer(GL_ARRAY_BUFFER, vbo);
        gl.buffer_data_bytes(GL_ARRAY_BUFFER, bytes_of_f32(&verts), GL_STATIC_DRAW);
        let ebo = gl.create_buffer();
        gl.bind_buffer(GL_ELEMENT_ARRAY_BUFFER, ebo);
        gl.buffer_data_bytes(GL_ELEMENT_ARRAY_BUFFER, bytes_of_u16(&indices), GL_STATIC_DRAW);

        let a_pos = gl.get_attrib_location(prog, "aPos") as u32;
        let a_uv = gl.get_attrib_location(prog, "aUv") as u32;
        gl.enable_vertex_attrib_array(a_pos);
        gl.enable_vertex_attrib_array(a_uv);
        gl.vertex_attrib_pointer(a_pos, 3, GL_FLOAT, false, 20, 0);
        gl.vertex_attrib_pointer(a_uv, 2, GL_FLOAT, false, 20, 12);

        let u_mvp = gl.get_uniform_location(prog, "uMvp").unwrap();
        let ident = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0f32];
        gl.uniform_matrix_fv(u_mvp, 4, false, &ident);
        let u_tex = gl.get_uniform_location(prog, "uTex").unwrap();
        gl.uniform_1i(u_tex, 0);

        gl.enable(GL_DEPTH_TEST);
        gl.clear_color(0.0, 0.0, 0.0, 1.0);
        gl.clear_depth(1.0);
        gl.clear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
        gl.draw_elements(GL_TRIANGLES, 12, GL_UNSIGNED_SHORT, 0);
        assert_eq!(gl.get_error(), GL_NO_ERROR);

        let px = gl.read_rgba_top_down();
        // Left side (16, 32) must be red (near quad won depth test).
        let left = &px[(32 * 64 + 16) * 4..][..4];
        assert_eq!(left, &[255, 0, 0, 255]);
        // Right side (48, 32) must be blue.
        let right = &px[(32 * 64 + 48) * 4..][..4];
        assert_eq!(right, &[0, 0, 255, 255]);

        // Verify offscreen FBO + readPixels.
        let fbo = gl.create_framebuffer();
        let fbo_tex = gl.create_texture();
        gl.bind_texture(GL_TEXTURE_2D, fbo_tex);
        gl.tex_image_2d(GL_TEXTURE_2D, 0, GL_RGBA, 16, 16, 0, GL_RGBA, GL_UNSIGNED_BYTE, None);
        gl.bind_framebuffer(GL_FRAMEBUFFER, fbo);
        gl.framebuffer_texture_2d(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, fbo_tex, 0);
        assert_eq!(gl.check_framebuffer_status(GL_FRAMEBUFFER), GL_FRAMEBUFFER_COMPLETE);
        gl.clear_color(0.0, 1.0, 0.0, 1.0);
        gl.clear(GL_COLOR_BUFFER_BIT);
        let rp = gl.read_pixels(4, 4, 2, 2, GL_RGBA, GL_UNSIGNED_BYTE);
        assert_eq!(&rp[..4], &[0, 255, 0, 255]);
        gl.bind_framebuffer(GL_FRAMEBUFFER, 0);
    }

    #[test]
    fn webgl2_glsl300_vao_instancing_and_ubo_on_gpu() {
        let Ok(mut gl) = WebGlContext::new_with_version(64, 64, WebGlContextAttrs::default(), true) else {
            return;
        };
        const GL_UNIFORM_BUFFER: u32 = 0x8A11;
        let prog = compile_program(
            &mut gl,
            "#version 300 es
             layout(location = 0) in vec2 aPos;
             layout(location = 1) in vec2 aOffset;
             void main() { gl_Position = vec4(aPos + aOffset, 0.0, 1.0); }",
            "#version 300 es
             precision mediump float;
             layout(std140) uniform TintBlock { vec4 uColor; };
             out vec4 oCol;
             void main() { oCol = uColor; }",
        );
        gl.use_program(prog);

        // User VAO + per-vertex quad + per-instance offset (2 instances: left and right)
        let vao = gl.create_vertex_array();
        gl.bind_vertex_array(vao);
        let quad: [f32; 12] = [-0.25, -0.5, 0.25, -0.5, 0.25, 0.5, -0.25, -0.5, 0.25, 0.5, -0.25, 0.5];
        let vbo = gl.create_buffer();
        gl.bind_buffer(GL_ARRAY_BUFFER, vbo);
        gl.buffer_data_bytes(GL_ARRAY_BUFFER, bytes_of_f32(&quad), GL_STATIC_DRAW);
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer(0, 2, GL_FLOAT, false, 0, 0);

        let offsets: [f32; 4] = [-0.5, 0.0, 0.5, 0.0];
        let inst_vbo = gl.create_buffer();
        gl.bind_buffer(GL_ARRAY_BUFFER, inst_vbo);
        gl.buffer_data_bytes(GL_ARRAY_BUFFER, bytes_of_f32(&offsets), GL_STATIC_DRAW);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer(1, 2, GL_FLOAT, false, 0, 0);
        gl.vertex_attrib_divisor(1, 1);

        // Uniform Buffer Object binding
        let block_idx = gl.get_uniform_block_index(prog, "TintBlock");
        assert_ne!(block_idx, GL_INVALID_INDEX);
        gl.uniform_block_binding(prog, block_idx, 0);
        let ubo = gl.create_buffer();
        gl.bind_buffer(GL_UNIFORM_BUFFER, ubo);
        let color_data: [f32; 4] = [0.0, 1.0, 1.0, 1.0];
        gl.buffer_data_bytes(GL_UNIFORM_BUFFER, bytes_of_f32(&color_data), GL_STATIC_DRAW);
        gl.bind_buffer_base(GL_UNIFORM_BUFFER, 0, ubo);

        gl.clear_bufferfv(0x1800 /* GL_COLOR */, 0, &[0.0, 0.0, 0.0, 1.0]);
        gl.draw_arrays_instanced(GL_TRIANGLES, 0, 6, 2);
        assert_eq!(gl.get_error(), GL_NO_ERROR);

        let px = gl.read_rgba_top_down();
        // Left instance (x=16, y=32) -> cyan; center gap (x=32, y=32) -> black; right instance (x=48, y=32) -> cyan!
        assert_eq!(&px[(32 * 64 + 16) * 4..][..4], &[0, 255, 255, 255]);
        assert_eq!(&px[(32 * 64 + 32) * 4..][..4], &[0, 0, 0, 255]);
        assert_eq!(&px[(32 * 64 + 48) * 4..][..4], &[0, 255, 255, 255]);
    }

    #[test]
    fn webgl_msaa_antialias_smooths_diagonal_edges() {
        let render_diag = |antialias: bool| -> Option<(Vec<u8>, i32)> {
            let attrs = WebGlContextAttrs { antialias, ..Default::default() };
            let mut gl = WebGlContext::new(64, 64, attrs).ok()?;
            let samples = match gl.get_parameter(0x80A9 /* GL_SAMPLES */) {
                WebGlParam::Int(n) => n,
                _ => 0,
            };
            let vs = gl.create_shader(GL_VERTEX_SHADER);
            gl.shader_source(vs, "attribute vec2 p; void main(){ gl_Position = vec4(p, 0.0, 1.0); }");
            gl.compile_shader(vs);
            let fs = gl.create_shader(GL_FRAGMENT_SHADER);
            gl.shader_source(fs, "precision mediump float; void main(){ gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0); }");
            gl.compile_shader(fs);
            let prog = gl.create_program();
            gl.attach_shader(prog, vs);
            gl.attach_shader(prog, fs);
            gl.link_program(prog);
            gl.use_program(prog);

            let vbo = gl.create_buffer();
            gl.bind_buffer(GL_ARRAY_BUFFER, vbo);
            // Slanted triangle crossing many pixel centers diagonally.
            let verts: [f32; 6] = [-0.9, -0.8, 0.85, -0.3, -0.2, 0.9];
            gl.buffer_data_bytes(GL_ARRAY_BUFFER, bytes_of_f32(&verts), GL_STATIC_DRAW);
            let loc = gl.get_attrib_location(prog, "p") as u32;
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer(loc, 2, GL_FLOAT, false, 0, 0);

            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(GL_COLOR_BUFFER_BIT);
            gl.draw_arrays(GL_TRIANGLES, 0, 3);
            assert_eq!(gl.get_error(), GL_NO_ERROR);
            // Also verify gl.readPixels works seamlessly with MSAA default FBO!
            let rp = gl.read_pixels(0, 0, 64, 64, GL_RGBA, GL_UNSIGNED_BYTE);
            assert_eq!(gl.get_error(), GL_NO_ERROR);
            assert_eq!(rp.len(), 64 * 64 * 4);
            Some((gl.read_rgba_top_down(), samples))
        };

        let Some((aa_px, aa_samples)) = render_diag(true) else {
            return;
        };
        let (no_px, no_samples) = render_diag(false).unwrap();
        let count_intermediate = |px: &[u8]| px.as_chunks::<4>().0.iter().filter(|c| c[0] > 0 && c[0] < 255).count();
        let aa_mid = count_intermediate(&aa_px);
        let no_mid = count_intermediate(&no_px);
        eprintln!("WebGL MSAA: aa_samples={aa_samples} (intermediate_edge_px={aa_mid}), no_aa_samples={no_samples} (intermediate_edge_px={no_mid})");
        assert_eq!(no_samples, 0);
        assert_eq!(no_mid, 0, "non-antialiased WebGL should have hard binary edges");
        assert!(aa_samples >= 2, "antialiased WebGL should enable MSAA (got {aa_samples}x)");
        assert!(aa_mid >= 20, "4x MSAA should produce smooth intermediate edge pixels (got {aa_mid})");
    }
}
