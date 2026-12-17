//! Minimal dynamically-loaded OpenGL 3.3 Core / OpenGL ES 3.0 function table.
//!
//! Zero external crate dependencies: symbols are resolved through
//! `eglGetProcAddress` (Linux) or `wglGetProcAddress` / `opengl32.dll` (Windows).

#![allow(non_camel_case_types, non_snake_case, dead_code, clippy::missing_transmute_annotations, clippy::missing_safety_doc)]

use core::ffi::{c_char, c_float, c_int, c_uchar, c_uint, c_void};

pub type GLenum = c_uint;
pub type GLboolean = c_uchar;
pub type GLbitfield = c_uint;
pub type GLint = c_int;
pub type GLuint = c_uint;
pub type GLsizei = c_int;
pub type GLfloat = c_float;
pub type GLsizeiptr = isize;
pub type GLintptr = isize;
pub type GLchar = c_char;

// Constants (identical between OpenGL 3.3 Core and OpenGL ES 3.0).
pub const GL_FALSE: GLboolean = 0;
pub const GL_TRUE: GLboolean = 1;
pub const GL_NO_ERROR: GLenum = 0;

pub const GL_COLOR_BUFFER_BIT: GLbitfield = 0x0000_4000;
pub const GL_TRIANGLES: GLenum = 0x0004;

pub const GL_ZERO: GLenum = 0;
pub const GL_ONE: GLenum = 1;
pub const GL_ONE_MINUS_SRC_ALPHA: GLenum = 0x0303;

pub const GL_BLEND: GLenum = 0x0BE2;
pub const GL_SCISSOR_TEST: GLenum = 0x0C11;
pub const GL_DEPTH_TEST: GLenum = 0x0B71;
pub const GL_CULL_FACE: GLenum = 0x0B44;
pub const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
pub const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
pub const GL_MAX_TEXTURE_SIZE: GLenum = 0x0D33;

pub const GL_UNSIGNED_BYTE: GLenum = 0x1401;
pub const GL_FLOAT: GLenum = 0x1406;

pub const GL_VENDOR: GLenum = 0x1F00;
pub const GL_RENDERER: GLenum = 0x1F01;
pub const GL_VERSION: GLenum = 0x1F02;

pub const GL_TEXTURE_2D: GLenum = 0x0DE1;
pub const GL_TEXTURE0: GLenum = 0x84C0;
pub const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
pub const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
pub const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
pub const GL_NEAREST: GLint = 0x2600;
pub const GL_LINEAR: GLint = 0x2601;
pub const GL_CLAMP_TO_EDGE: GLint = 0x812F;
pub const GL_MIRRORED_REPEAT: GLint = 0x8370;

pub const GL_RED: GLenum = 0x1903;
pub const GL_RG: GLenum = 0x8227;
pub const GL_RGBA: GLenum = 0x1908;
pub const GL_R8: GLenum = 0x8229;
pub const GL_RG8: GLenum = 0x822B;
pub const GL_RGBA8: GLenum = 0x8058;
pub const GL_RGBA32F: GLenum = 0x8814;

pub const GL_ARRAY_BUFFER: GLenum = 0x8892;
pub const GL_STREAM_DRAW: GLenum = 0x88E0;
pub const GL_STATIC_DRAW: GLenum = 0x88E4;

pub const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
pub const GL_VERTEX_SHADER: GLenum = 0x8B31;
pub const GL_COMPILE_STATUS: GLenum = 0x8B81;
pub const GL_LINK_STATUS: GLenum = 0x8B82;
pub const GL_INFO_LOG_LENGTH: GLenum = 0x8B84;

pub const GL_FRAMEBUFFER: GLenum = 0x8D40;
pub const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
pub const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
pub const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
pub const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;

pub struct Gl {
    pub GetError: unsafe extern "system" fn() -> GLenum,
    pub GetString: unsafe extern "system" fn(GLenum) -> *const u8,
    pub GetIntegerv: unsafe extern "system" fn(GLenum, *mut GLint),
    pub Enable: unsafe extern "system" fn(GLenum),
    pub Disable: unsafe extern "system" fn(GLenum),
    pub BlendFunc: unsafe extern "system" fn(GLenum, GLenum),
    pub Viewport: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    pub Scissor: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    pub ClearColor: unsafe extern "system" fn(GLfloat, GLfloat, GLfloat, GLfloat),
    pub Clear: unsafe extern "system" fn(GLbitfield),
    pub PixelStorei: unsafe extern "system" fn(GLenum, GLint),
    pub ReadPixels: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    pub Finish: unsafe extern "system" fn(),

    // Textures
    pub GenTextures: unsafe extern "system" fn(GLsizei, *mut GLuint),
    pub DeleteTextures: unsafe extern "system" fn(GLsizei, *const GLuint),
    pub ActiveTexture: unsafe extern "system" fn(GLenum),
    pub BindTexture: unsafe extern "system" fn(GLenum, GLuint),
    pub TexParameteri: unsafe extern "system" fn(GLenum, GLenum, GLint),
    pub TexImage2D: unsafe extern "system" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    pub TexSubImage2D: unsafe extern "system" fn(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *const c_void),

    // Buffers & VAOs
    pub GenBuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    pub DeleteBuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    pub BindBuffer: unsafe extern "system" fn(GLenum, GLuint),
    pub BufferData: unsafe extern "system" fn(GLenum, GLsizeiptr, *const c_void, GLenum),
    pub GenVertexArrays: unsafe extern "system" fn(GLsizei, *mut GLuint),
    pub DeleteVertexArrays: unsafe extern "system" fn(GLsizei, *const GLuint),
    pub BindVertexArray: unsafe extern "system" fn(GLuint),
    pub EnableVertexAttribArray: unsafe extern "system" fn(GLuint),
    pub DisableVertexAttribArray: unsafe extern "system" fn(GLuint),
    pub VertexAttribPointer: unsafe extern "system" fn(GLuint, GLint, GLenum, GLboolean, GLsizei, *const c_void),
    pub VertexAttribDivisor: unsafe extern "system" fn(GLuint, GLuint),
    pub DrawArrays: unsafe extern "system" fn(GLenum, GLint, GLsizei),
    pub DrawArraysInstanced: unsafe extern "system" fn(GLenum, GLint, GLsizei, GLsizei),

    // Shaders & Programs
    pub CreateShader: unsafe extern "system" fn(GLenum) -> GLuint,
    pub DeleteShader: unsafe extern "system" fn(GLuint),
    pub ShaderSource: unsafe extern "system" fn(GLuint, GLsizei, *const *const GLchar, *const GLint),
    pub CompileShader: unsafe extern "system" fn(GLuint),
    pub GetShaderiv: unsafe extern "system" fn(GLuint, GLenum, *mut GLint),
    pub GetShaderInfoLog: unsafe extern "system" fn(GLuint, GLsizei, *mut GLsizei, *mut GLchar),
    pub CreateProgram: unsafe extern "system" fn() -> GLuint,
    pub DeleteProgram: unsafe extern "system" fn(GLuint),
    pub AttachShader: unsafe extern "system" fn(GLuint, GLuint),
    pub LinkProgram: unsafe extern "system" fn(GLuint),
    pub GetProgramiv: unsafe extern "system" fn(GLuint, GLenum, *mut GLint),
    pub GetProgramInfoLog: unsafe extern "system" fn(GLuint, GLsizei, *mut GLsizei, *mut GLchar),
    pub UseProgram: unsafe extern "system" fn(GLuint),
    pub GetUniformLocation: unsafe extern "system" fn(GLuint, *const GLchar) -> GLint,
    pub Uniform1i: unsafe extern "system" fn(GLint, GLint),
    pub Uniform1f: unsafe extern "system" fn(GLint, GLfloat),
    pub Uniform2f: unsafe extern "system" fn(GLint, GLfloat, GLfloat),
    pub Uniform4f: unsafe extern "system" fn(GLint, GLfloat, GLfloat, GLfloat, GLfloat),
    pub Uniform4fv: unsafe extern "system" fn(GLint, GLsizei, *const GLfloat),
    pub UniformMatrix4fv: unsafe extern "system" fn(GLint, GLsizei, GLboolean, *const GLfloat),

    // Framebuffers
    pub GenFramebuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    pub DeleteFramebuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    pub BindFramebuffer: unsafe extern "system" fn(GLenum, GLuint),
    pub FramebufferTexture2D: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    pub CheckFramebufferStatus: unsafe extern "system" fn(GLenum) -> GLenum,
    pub BlitFramebuffer: unsafe extern "system" fn(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum),
}

impl Gl {
    /// Load every GL function through `loader` (called with a NUL-terminated C name).
    pub unsafe fn load<F>(mut loader: F) -> Result<Self, String>
    where
        F: FnMut(&[u8]) -> *const c_void,
    {
        macro_rules! sym {
            ($name:literal) => {{
                let ptr = loader(concat!($name, "\0").as_bytes());
                if ptr.is_null() {
                    return Err(format!("missing OpenGL symbol {}", $name));
                }
                unsafe { core::mem::transmute(ptr) }
            }};
        }

        Ok(Gl {
            GetError: sym!("glGetError"),
            GetString: sym!("glGetString"),
            GetIntegerv: sym!("glGetIntegerv"),
            Enable: sym!("glEnable"),
            Disable: sym!("glDisable"),
            BlendFunc: sym!("glBlendFunc"),
            Viewport: sym!("glViewport"),
            Scissor: sym!("glScissor"),
            ClearColor: sym!("glClearColor"),
            Clear: sym!("glClear"),
            PixelStorei: sym!("glPixelStorei"),
            ReadPixels: sym!("glReadPixels"),
            Finish: sym!("glFinish"),

            GenTextures: sym!("glGenTextures"),
            DeleteTextures: sym!("glDeleteTextures"),
            ActiveTexture: sym!("glActiveTexture"),
            BindTexture: sym!("glBindTexture"),
            TexParameteri: sym!("glTexParameteri"),
            TexImage2D: sym!("glTexImage2D"),
            TexSubImage2D: sym!("glTexSubImage2D"),

            GenBuffers: sym!("glGenBuffers"),
            DeleteBuffers: sym!("glDeleteBuffers"),
            BindBuffer: sym!("glBindBuffer"),
            BufferData: sym!("glBufferData"),
            GenVertexArrays: sym!("glGenVertexArrays"),
            DeleteVertexArrays: sym!("glDeleteVertexArrays"),
            BindVertexArray: sym!("glBindVertexArray"),
            EnableVertexAttribArray: sym!("glEnableVertexAttribArray"),
            DisableVertexAttribArray: sym!("glDisableVertexAttribArray"),
            VertexAttribPointer: sym!("glVertexAttribPointer"),
            VertexAttribDivisor: sym!("glVertexAttribDivisor"),
            DrawArrays: sym!("glDrawArrays"),
            DrawArraysInstanced: sym!("glDrawArraysInstanced"),

            CreateShader: sym!("glCreateShader"),
            DeleteShader: sym!("glDeleteShader"),
            ShaderSource: sym!("glShaderSource"),
            CompileShader: sym!("glCompileShader"),
            GetShaderiv: sym!("glGetShaderiv"),
            GetShaderInfoLog: sym!("glGetShaderInfoLog"),
            CreateProgram: sym!("glCreateProgram"),
            DeleteProgram: sym!("glDeleteProgram"),
            AttachShader: sym!("glAttachShader"),
            LinkProgram: sym!("glLinkProgram"),
            GetProgramiv: sym!("glGetProgramiv"),
            GetProgramInfoLog: sym!("glGetProgramInfoLog"),
            UseProgram: sym!("glUseProgram"),
            GetUniformLocation: sym!("glGetUniformLocation"),
            Uniform1i: sym!("glUniform1i"),
            Uniform1f: sym!("glUniform1f"),
            Uniform2f: sym!("glUniform2f"),
            Uniform4f: sym!("glUniform4f"),
            Uniform4fv: sym!("glUniform4fv"),
            UniformMatrix4fv: sym!("glUniformMatrix4fv"),

            GenFramebuffers: sym!("glGenFramebuffers"),
            DeleteFramebuffers: sym!("glDeleteFramebuffers"),
            BindFramebuffer: sym!("glBindFramebuffer"),
            FramebufferTexture2D: sym!("glFramebufferTexture2D"),
            CheckFramebufferStatus: sym!("glCheckFramebufferStatus"),
            BlitFramebuffer: sym!("glBlitFramebuffer"),
        })
    }

    pub unsafe fn get_string(&self, name: GLenum) -> String {
        let p = unsafe { (self.GetString)(name) };
        if p.is_null() {
            return String::new();
        }
        unsafe { core::ffi::CStr::from_ptr(p as *const c_char) }.to_string_lossy().into_owned()
    }
}
