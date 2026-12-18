//! Typed IPC protocol messages between the privileged browser process and
//! unprivileged renderer child processes.

use crate::codec::{CodecError, Decode, Decoder, Encode, Encoder, MAX_COLLECTION_LEN, decode_vec, encode_vec};

/// Frame tags for top-level message routing.
pub mod tags {
    pub const BROWSER_TO_RENDERER: u16 = 1;
    pub const RENDERER_TO_BROWSER: u16 = 2;
    pub const BROKER_RPC: u16 = 3;
    pub const MEDIA_RPC: u16 = 4;
}

/// Cursor shapes reported by the renderer for the current pointer position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorShape {
    Default = 0,
    Pointer = 1,
    Text = 2,
}

impl CursorShape {
    pub fn from_u8(v: u8) -> Result<Self, CodecError> {
        match v {
            0 => Ok(Self::Default),
            1 => Ok(Self::Pointer),
            2 => Ok(Self::Text),
            other => Err(CodecError::InvalidDiscriminant(other)),
        }
    }
}

/// Commands pushed from the browser process to a renderer child process.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserToRenderer {
    Init {
        width_px: u32,
        height_px: u32,
        scale: f32,
        zoom: f32,
        text_only_zoom: bool,
        scripts_enabled: bool,
        session_id: u64,
    },
    Navigate {
        navigation_id: u64,
        url: String,
        reload: bool,
        hard: bool,
        post: Option<(String, Vec<u8>)>,
        initiator: Option<String>,
    },
    Resize {
        width_px: u32,
        height_px: u32,
        scale: f32,
        zoom: f32,
        text_only_zoom: bool,
    },
    ScrollTo {
        scroll_y: f32,
    },
    /// A wheel or key scroll by (`dx`, `dy`) CSS px with the pointer at
    /// (`x_css`, `y_css`): the element under it that can take it, else the page.
    ScrollBy {
        dx: f32,
        dy: f32,
        x_css: f32,
        y_css: f32,
        /// Full input delta once per wheel event, independent of the
        /// (possibly interpolated) movement for this frame.
        wheel: Option<(f32, f32)>,
    },
    MouseMove {
        x_css: f32,
        y_css: f32,
        buttons: u16,
    },
    MouseDown {
        x_css: f32,
        y_css: f32,
        button: u8,
        buttons: u16,
        modifiers: u8,
    },
    MouseUp {
        x_css: f32,
        y_css: f32,
        button: u8,
        buttons: u16,
        modifiers: u8,
    },
    Click {
        x_css: f32,
        y_css: f32,
        button: u8,
        modifiers: u8,
    },
    Key {
        down: bool,
        key: String,
        code: String,
        key_code: u32,
        repeat: bool,
        text: Option<String>,
        modifiers: u8,
    },
    Eval {
        code: String,
    },
    Traverse {
        delta: i32,
    },
    SetMuted {
        muted: bool,
    },
    /// Ask the renderer process to run its in-process OS sandbox self-test.
    RunSandboxSelfTest,
    /// Composited RGBA frame from an out-of-process cross-site iframe (OOPIF).
    OopifPicture {
        frame_id: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// `postMessage` routed from an OOPIF child to this parent renderer with
    /// browser-verified sender origin.
    OopifMessage {
        frame_id: u64,
        json: String,
        buffers: Vec<Vec<u8>>,
        origin: String,
    },
    /// Top-level navigation requested by an OOPIF child (`target="_top"`).
    OopifNavigateTop {
        frame_id: u64,
        url: String,
    },
    /// Incoming `postMessage` delivered to an OOPIF renderer from its parent
    /// with browser-verified sender origin.
    DeliverPostMessage {
        json: String,
        buffers: Vec<Vec<u8>>,
        origin: String,
    },
    /// Browser exited fullscreen (e.g. Esc / F11).
    FullscreenExited,
    Shutdown,
    /// Whether the browser draws videos itself on the GPU from
    /// [`RendererToBrowser::VideoFrame`]s, in the holes that
    /// [`RendererToBrowser::VideoLayers`] names (see `docs/video-overlay.md`).
    VideoOverlay {
        enabled: bool,
    },
    /// Ask the renderer for a debug snapshot (`dom`, `text`, `tree`, `layout`,
    /// `items`, `styles`, `memory`, `bugbundle`, `pdf`), answered with
    /// [`RendererToBrowser::DebugInspectResult`].
    DebugInspect {
        id: u64,
        kind: String,
    },
    /// Highlight and scroll to the `index`-th find-in-page match for `query`
    /// (empty query clears highlights).
    Find {
        query: String,
        index: u32,
    },
    /// User-selected file(s) from the browser-side native file chooser for
    /// `<input type="file">`: `(name, content_type, data)`.
    FilesPicked {
        navigation_id: u64,
        node: u64,
        files: Vec<(String, String, Vec<u8>)>,
    },
    /// Fill saved login credentials into the current document's login form.
    AutofillCredentials {
        navigation_id: u64,
        username: String,
        password: String,
        overwrite: bool,
    },
    /// Execute an accessibility action requested by a screen reader / UIA client.
    A11yAction {
        navigation_id: u64,
        dom_node: u64,
        action: u8,
        value: String,
    },
    /// Cross-tab BroadcastChannel message relayed by the browser broker after
    /// verifying identical `committed_origin` and `ContainerId`.
    BroadcastDeliver {
        channel: String,
        origin: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    /// Cross-tab `window.postMessage` relayed by the browser broker between an
    /// opener and its opened popup (same `ContainerId`, browser-verified `origin`).
    WindowMessage {
        source_window_id: u64,
        origin: String,
        target_origin: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    /// Notify a tab that its opened popup or opener window was closed.
    WindowClosed {
        window_id: u64,
    },
    /// Assign a browser-verified opener handle ID in a newly opened popup tab.
    SetWindowOpener {
        opener_window_id: u64,
    },
}

pub const A11Y_FLAG_DISABLED: u16 = 1 << 0;
pub const A11Y_FLAG_PASSWORD: u16 = 1 << 1;
pub const A11Y_FLAG_FOCUSABLE: u16 = 1 << 2;
pub const A11Y_FLAG_CHECKABLE: u16 = 1 << 3;
pub const A11Y_FLAG_CHECKED: u16 = 1 << 4;
pub const A11Y_FLAG_SELECTED: u16 = 1 << 5;

pub const A11Y_ACTION_INVOKE: u8 = 0;
pub const A11Y_ACTION_FOCUS: u8 = 1;
pub const A11Y_ACTION_SET_VALUE: u8 = 2;
pub const A11Y_ACTION_TOGGLE: u8 = 3;

/// One semantic DOM node in an accessibility snapshot sent from renderer -> browser.
/// Coordinates are in physical renderer framebuffer pixels (offset by viewport_origin in browser).
#[derive(Debug, Clone, PartialEq)]
pub struct A11ySnapshotNode {
    pub dom_node: u64,
    pub parent_dom_node: Option<u64>,
    pub role: u8,
    pub heading_level: u8,
    pub flags: u16,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub name: String,
    pub value: String,
    pub description: String,
}

impl Encode for A11ySnapshotNode {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_u64(self.dom_node);
        self.parent_dom_node.encode(enc);
        enc.put_u8(self.role);
        enc.put_u8(self.heading_level);
        enc.put_u16(self.flags);
        enc.put_f32(self.x);
        enc.put_f32(self.y);
        enc.put_f32(self.w);
        enc.put_f32(self.h);
        enc.put_str(&self.name);
        enc.put_str(&self.value);
        enc.put_str(&self.description);
    }
}

impl Decode for A11ySnapshotNode {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            dom_node: dec.get_u64()?,
            parent_dom_node: Decode::decode(dec)?,
            role: dec.get_u8()?,
            heading_level: dec.get_u8()?,
            flags: dec.get_u16()?,
            x: dec.get_f32()?,
            y: dec.get_f32()?,
            w: dec.get_f32()?,
            h: dec.get_f32()?,
            name: dec.get_str()?,
            value: dec.get_str()?,
            description: dec.get_str()?,
        })
    }
}

/// One video the browser draws over the renderer's frame: `rect` is where it
/// shows (device pixels in the frame, clipped), `full` where the whole
/// picture would lie, so the visible part of the picture is
/// `(rect - full) / full`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoLayer {
    pub node: u64,
    pub rect: [i32; 4],
    pub full: [f32; 4],
}

/// One out-of-process iframe the browser composites directly over the parent
/// renderer's framebuffer (without ever exposing child pixels to the parent).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OopifLayer {
    pub frame_id: u64,
    /// Destination rectangle in viewport device pixels `[x, y, w, h]`.
    pub rect: [i32; 4],
    /// Visible clip rectangle in viewport device pixels `[x, y, w, h]`.
    pub clip: [i32; 4],
    /// Destination rectangle in viewport CSS pixels `[x, y, w, h]` for direct browser hit-testing.
    pub css_rect: [f32; 4],
}

impl Encode for BrowserToRenderer {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Init { width_px, height_px, scale, zoom, text_only_zoom, scripts_enabled, session_id } => {
                enc.put_u8(0);
                enc.put_u32(*width_px);
                enc.put_u32(*height_px);
                enc.put_f32(*scale);
                enc.put_f32(*zoom);
                enc.put_bool(*text_only_zoom);
                enc.put_bool(*scripts_enabled);
                enc.put_u64(*session_id);
            }
            Self::Navigate { navigation_id, url, reload, hard, post, initiator } => {
                enc.put_u8(1);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                enc.put_bool(*reload);
                enc.put_bool(*hard);
                post.encode(enc);
                initiator.encode(enc);
            }
            Self::Resize { width_px, height_px, scale, zoom, text_only_zoom } => {
                enc.put_u8(2);
                enc.put_u32(*width_px);
                enc.put_u32(*height_px);
                enc.put_f32(*scale);
                enc.put_f32(*zoom);
                enc.put_bool(*text_only_zoom);
            }
            Self::ScrollTo { scroll_y } => {
                enc.put_u8(3);
                enc.put_f32(*scroll_y);
            }
            Self::ScrollBy { dx, dy, x_css, y_css, wheel } => {
                enc.put_u8(4);
                enc.put_f32(*dx);
                enc.put_f32(*dy);
                enc.put_f32(*x_css);
                enc.put_f32(*y_css);
                enc.put_bool(wheel.is_some());
                if let Some((x, y)) = wheel {
                    enc.put_f32(*x);
                    enc.put_f32(*y);
                }
            }
            Self::MouseMove { x_css, y_css, buttons } => {
                enc.put_u8(5);
                enc.put_f32(*x_css);
                enc.put_f32(*y_css);
                enc.put_u16(*buttons);
            }
            Self::MouseDown { x_css, y_css, button, buttons, modifiers } => {
                enc.put_u8(6);
                enc.put_f32(*x_css);
                enc.put_f32(*y_css);
                enc.put_u8(*button);
                enc.put_u16(*buttons);
                enc.put_u8(*modifiers);
            }
            Self::MouseUp { x_css, y_css, button, buttons, modifiers } => {
                enc.put_u8(7);
                enc.put_f32(*x_css);
                enc.put_f32(*y_css);
                enc.put_u8(*button);
                enc.put_u16(*buttons);
                enc.put_u8(*modifiers);
            }
            Self::Click { x_css, y_css, button, modifiers } => {
                enc.put_u8(8);
                enc.put_f32(*x_css);
                enc.put_f32(*y_css);
                enc.put_u8(*button);
                enc.put_u8(*modifiers);
            }
            Self::Key { down, key, code, key_code, repeat, text, modifiers } => {
                enc.put_u8(9);
                enc.put_bool(*down);
                enc.put_str(key);
                enc.put_str(code);
                enc.put_u32(*key_code);
                enc.put_bool(*repeat);
                text.encode(enc);
                enc.put_u8(*modifiers);
            }
            Self::Eval { code } => {
                enc.put_u8(10);
                enc.put_str(code);
            }
            Self::Traverse { delta } => {
                enc.put_u8(11);
                enc.put_i32(*delta);
            }
            Self::SetMuted { muted } => {
                enc.put_u8(12);
                enc.put_bool(*muted);
            }
            Self::Shutdown => {
                enc.put_u8(13);
            }
            Self::RunSandboxSelfTest => {
                enc.put_u8(14);
            }
            Self::OopifPicture { frame_id, width, height, rgba } => {
                enc.put_u8(15);
                enc.put_u64(*frame_id);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_bytes(rgba);
            }
            Self::OopifMessage { frame_id, json, buffers, origin } => {
                enc.put_u8(16);
                enc.put_u64(*frame_id);
                enc.put_str(json);
                encode_vec(enc, buffers);
                enc.put_str(origin);
            }
            Self::OopifNavigateTop { frame_id, url } => {
                enc.put_u8(17);
                enc.put_u64(*frame_id);
                enc.put_str(url);
            }
            Self::DeliverPostMessage { json, buffers, origin } => {
                enc.put_u8(18);
                enc.put_str(json);
                encode_vec(enc, buffers);
                enc.put_str(origin);
            }
            Self::FullscreenExited => {
                enc.put_u8(19);
            }
            Self::VideoOverlay { enabled } => {
                enc.put_u8(20);
                enc.put_bool(*enabled);
            }
            Self::DebugInspect { id, kind } => {
                enc.put_u8(21);
                enc.put_u64(*id);
                enc.put_str(kind);
            }
            Self::Find { query, index } => {
                enc.put_u8(22);
                enc.put_str(query);
                enc.put_u32(*index);
            }
            Self::FilesPicked { navigation_id, node, files } => {
                enc.put_u8(23);
                enc.put_u64(*navigation_id);
                enc.put_u64(*node);
                enc.put_u32(files.len() as u32);
                for (name, mime, data) in files {
                    enc.put_str(name);
                    enc.put_str(mime);
                    enc.put_bytes(data);
                }
            }
            Self::AutofillCredentials { navigation_id, username, password, overwrite } => {
                enc.put_u8(24);
                enc.put_u64(*navigation_id);
                enc.put_str(username);
                enc.put_str(password);
                enc.put_bool(*overwrite);
            }
            Self::A11yAction { navigation_id, dom_node, action, value } => {
                enc.put_u8(25);
                enc.put_u64(*navigation_id);
                enc.put_u64(*dom_node);
                enc.put_u8(*action);
                enc.put_str(value);
            }
            Self::BroadcastDeliver { channel, origin, json, buffers } => {
                enc.put_u8(26);
                enc.put_str(channel);
                enc.put_str(origin);
                enc.put_str(json);
                encode_vec(enc, buffers);
            }
            Self::WindowMessage { source_window_id, origin, target_origin, json, buffers } => {
                enc.put_u8(27);
                enc.put_u64(*source_window_id);
                enc.put_str(origin);
                enc.put_str(target_origin);
                enc.put_str(json);
                encode_vec(enc, buffers);
            }
            Self::WindowClosed { window_id } => {
                enc.put_u8(28);
                enc.put_u64(*window_id);
            }
            Self::SetWindowOpener { opener_window_id } => {
                enc.put_u8(29);
                enc.put_u64(*opener_window_id);
            }
        }
    }
}

impl Decode for BrowserToRenderer {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Init {
                width_px: dec.get_u32()?,
                height_px: dec.get_u32()?,
                scale: dec.get_f32()?,
                zoom: dec.get_f32()?,
                text_only_zoom: dec.get_bool()?,
                scripts_enabled: dec.get_bool()?,
                session_id: dec.get_u64()?,
            }),
            1 => Ok(Self::Navigate {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                reload: dec.get_bool()?,
                hard: dec.get_bool()?,
                post: Decode::decode(dec)?,
                initiator: Decode::decode(dec)?,
            }),
            2 => Ok(Self::Resize {
                width_px: dec.get_u32()?,
                height_px: dec.get_u32()?,
                scale: dec.get_f32()?,
                zoom: dec.get_f32()?,
                text_only_zoom: dec.get_bool()?,
            }),
            3 => Ok(Self::ScrollTo { scroll_y: dec.get_f32()? }),
            4 => Ok(Self::ScrollBy {
                dx: dec.get_f32()?,
                dy: dec.get_f32()?,
                x_css: dec.get_f32()?,
                y_css: dec.get_f32()?,
                wheel: if dec.get_bool()? { Some((dec.get_f32()?, dec.get_f32()?)) } else { None },
            }),
            5 => Ok(Self::MouseMove { x_css: dec.get_f32()?, y_css: dec.get_f32()?, buttons: dec.get_u16()? }),
            6 => Ok(Self::MouseDown {
                x_css: dec.get_f32()?,
                y_css: dec.get_f32()?,
                button: dec.get_u8()?,
                buttons: dec.get_u16()?,
                modifiers: dec.get_u8()?,
            }),
            7 => Ok(Self::MouseUp {
                x_css: dec.get_f32()?,
                y_css: dec.get_f32()?,
                button: dec.get_u8()?,
                buttons: dec.get_u16()?,
                modifiers: dec.get_u8()?,
            }),
            8 => Ok(Self::Click {
                x_css: dec.get_f32()?,
                y_css: dec.get_f32()?,
                button: dec.get_u8()?,
                modifiers: dec.get_u8()?,
            }),
            9 => Ok(Self::Key {
                down: dec.get_bool()?,
                key: dec.get_str()?,
                code: dec.get_str()?,
                key_code: dec.get_u32()?,
                repeat: dec.get_bool()?,
                text: Decode::decode(dec)?,
                modifiers: dec.get_u8()?,
            }),
            10 => Ok(Self::Eval { code: dec.get_str()? }),
            11 => Ok(Self::Traverse { delta: dec.get_i32()? }),
            12 => Ok(Self::SetMuted { muted: dec.get_bool()? }),
            13 => Ok(Self::Shutdown),
            14 => Ok(Self::RunSandboxSelfTest),
            15 => Ok(Self::OopifPicture {
                frame_id: dec.get_u64()?,
                width: dec.get_u32()?,
                height: dec.get_u32()?,
                rgba: dec.get_bytes()?,
            }),
            16 => Ok(Self::OopifMessage {
                frame_id: dec.get_u64()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
                origin: dec.get_str()?,
            }),
            17 => Ok(Self::OopifNavigateTop { frame_id: dec.get_u64()?, url: dec.get_str()? }),
            18 => Ok(Self::DeliverPostMessage {
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
                origin: dec.get_str()?,
            }),
            19 => Ok(Self::FullscreenExited),
            20 => Ok(Self::VideoOverlay { enabled: dec.get_bool()? }),
            21 => Ok(Self::DebugInspect { id: dec.get_u64()?, kind: dec.get_str()? }),
            22 => Ok(Self::Find { query: dec.get_str()?, index: dec.get_u32()? }),
            23 => {
                let navigation_id = dec.get_u64()?;
                let node = dec.get_u64()?;
                let n = dec.get_u32()?;
                if n > 1024 {
                    return Err(CodecError::InvalidDiscriminant(23));
                }
                let mut files = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    files.push((dec.get_str()?, dec.get_str()?, dec.get_bytes()?));
                }
                Ok(Self::FilesPicked { navigation_id, node, files })
            }
            24 => Ok(Self::AutofillCredentials {
                navigation_id: dec.get_u64()?,
                username: dec.get_str()?,
                password: dec.get_str()?,
                overwrite: dec.get_bool()?,
            }),
            25 => Ok(Self::A11yAction {
                navigation_id: dec.get_u64()?,
                dom_node: dec.get_u64()?,
                action: dec.get_u8()?,
                value: dec.get_str()?,
            }),
            26 => Ok(Self::BroadcastDeliver {
                channel: dec.get_str()?,
                origin: dec.get_str()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
            }),
            27 => Ok(Self::WindowMessage {
                source_window_id: dec.get_u64()?,
                origin: dec.get_str()?,
                target_origin: dec.get_str()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
            }),
            28 => Ok(Self::WindowClosed { window_id: dec.get_u64()? }),
            29 => Ok(Self::SetWindowOpener { opener_window_id: dec.get_u64()? }),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// Events pushed from a renderer child process to the browser process.
#[derive(Debug, Clone, PartialEq)]
pub enum RendererToBrowser {
    /// Sent immediately after OS sandbox lockdown so the browser knows the
    /// renderer's PID and which kernel isolation layers are active.
    Ready { pid: u32, sandbox: String },
    Progress {
        navigation_id: u64,
        stage: String,
        done: f32,
    },
    /// A painted RGBA framebuffer is ready in shared memory (`shm_id`).
    /// When `shm_attached` is true (Unix: `SCM_RIGHTS` fd; Windows: `shm_name`),
    /// the browser maps/replaces the shared buffer for `shm_id`.
    FrameReady {
        navigation_id: u64,
        shm_id: u64,
        shm_name: Option<String>,
        width: u32,
        height: u32,
        scroll_y: f32,
        doc_height: f32,
        dom_version: u64,
        background_rgb: [u8; 3],
    },
    TitleChanged {
        navigation_id: u64,
        title: String,
    },
    UrlChanged {
        navigation_id: u64,
        url: String,
        push_history: bool,
    },
    LoadFinished {
        navigation_id: u64,
        ok: bool,
        error: Option<String>,
        live: bool,
        title: Option<String>,
        final_url: String,
        /// The page's scripts emptied it, so it is shown as the server sent
        /// it, without them (and so not live).
        scripts_emptied: bool,
    },
    Console {
        navigation_id: u64,
        lines: Vec<String>,
    },
    CursorChanged {
        cursor: CursorShape,
    },
    HoverLink {
        url: Option<String>,
    },
    NavigateRequest {
        navigation_id: u64,
        url: String,
        post: Option<(String, Vec<u8>)>,
    },
    OpenTabRequest {
        navigation_id: u64,
        url: String,
        activate: bool,
    },
    AudioState {
        navigation_id: u64,
        audible: bool,
    },
    DownloadData {
        navigation_id: u64,
        url: String,
        name: String,
        body: Vec<u8>,
    },
    SandboxSelfTestResult {
        ok: bool,
        detail: String,
    },
    Fullscreen {
        navigation_id: u64,
        enter: bool,
        /// Single video in the requested subtree, if unambiguous. Used to
        /// keep its already-visible pixels framed across a window resize.
        video: Option<u64>,
    },
    /// The videos the browser draws over the next `FrameReady` (sent just
    /// before it); none outside this list.
    VideoLayers {
        navigation_id: u64,
        layers: Vec<VideoLayer>,
    },
    /// A decoded video picture in shared memory (`shm_id`, mapped from
    /// `shm_name` the first time on Windows, or the attached fd on Unix):
    /// planar 4:2:0 (`nv12` false: Y, U, V) or NV12 (Y, interleaved UV),
    /// with the Y plane first, then the chroma planes, each `height` or
    /// `(height + 1) / 2` rows of their stride.
    VideoFrame {
        navigation_id: u64,
        node: u64,
        shm_id: u64,
        shm_name: Option<String>,
        nv12: bool,
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
    },
    /// Reply to [`BrowserToRenderer::DebugInspect`].
    DebugInspectResult {
        id: u64,
        content_type: String,
        body: Vec<u8>,
    },
    /// Updated find-in-page match count and active match index (0-based).
    FindResult {
        navigation_id: u64,
        total: u32,
        current: u32,
    },
    /// Request the browser process to open the native OS file picker for an
    /// `<input type="file">` node.
    OpenFilePicker {
        navigation_id: u64,
        node: u64,
        multiple: bool,
    },
    /// Login form credentials captured on submission for the browser password manager.
    CredentialsSubmitted {
        navigation_id: u64,
        origin: String,
        username: String,
        password: String,
    },
    /// Page contains a visible login form (`<input type="password">`) eligible for autofill.
    LoginFormDetected {
        navigation_id: u64,
        origin: String,
    },
    /// Updated accessibility tree snapshot for the active document.
    A11yTreeUpdated {
        navigation_id: u64,
        title: String,
        focus_node: Option<u64>,
        nodes: Vec<A11ySnapshotNode>,
    },
    /// What the browser draws of the page's editing, in page CSS pixels:
    /// the caret (`[x, y, w, h]`, or empty), its colour (0xAARRGGBB), the
    /// selection's boxes (four numbers each), and whether an editing host
    /// has the focus.
    EditState {
        navigation_id: u64,
        caret: Vec<f32>,
        color: u32,
        rects: Vec<f32>,
        editing: bool,
    },
    /// Out-of-process iframe geometry for browser-side compositing and direct
    /// pointer/wheel/keyboard input routing (sent before `FrameReady`).
    OopifLayers {
        navigation_id: u64,
        layers: Vec<OopifLayer>,
    },
    /// Cleaned visible body text of a loaded `http(s)` page for the browser's
    /// local full-text search index (capped in the renderer before IPC).
    PageIndexText {
        navigation_id: u64,
        url: String,
        title: String,
        text: String,
    },
}

impl Encode for RendererToBrowser {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Ready { pid, sandbox } => {
                enc.put_u8(0);
                enc.put_u32(*pid);
                enc.put_str(sandbox);
            }
            Self::Progress { navigation_id, stage, done } => {
                enc.put_u8(1);
                enc.put_u64(*navigation_id);
                enc.put_str(stage);
                enc.put_f32(*done);
            }
            Self::FrameReady {
                navigation_id,
                shm_id,
                shm_name,
                width,
                height,
                scroll_y,
                doc_height,
                dom_version,
                background_rgb,
            } => {
                enc.put_u8(2);
                enc.put_u64(*navigation_id);
                enc.put_u64(*shm_id);
                shm_name.encode(enc);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_f32(*scroll_y);
                enc.put_f32(*doc_height);
                enc.put_u64(*dom_version);
                enc.put_u8(background_rgb[0]);
                enc.put_u8(background_rgb[1]);
                enc.put_u8(background_rgb[2]);
            }
            Self::TitleChanged { navigation_id, title } => {
                enc.put_u8(3);
                enc.put_u64(*navigation_id);
                enc.put_str(title);
            }
            Self::UrlChanged { navigation_id, url, push_history } => {
                enc.put_u8(4);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                enc.put_bool(*push_history);
            }
            Self::LoadFinished { navigation_id, ok, error, live, title, final_url, scripts_emptied } => {
                enc.put_u8(5);
                enc.put_u64(*navigation_id);
                enc.put_bool(*ok);
                error.encode(enc);
                enc.put_bool(*live);
                title.encode(enc);
                enc.put_str(final_url);
                enc.put_bool(*scripts_emptied);
            }
            Self::Console { navigation_id, lines } => {
                enc.put_u8(6);
                enc.put_u64(*navigation_id);
                encode_vec(enc, lines);
            }
            Self::CursorChanged { cursor } => {
                enc.put_u8(7);
                enc.put_u8(*cursor as u8);
            }
            Self::HoverLink { url } => {
                enc.put_u8(8);
                url.encode(enc);
            }
            Self::NavigateRequest { navigation_id, url, post } => {
                enc.put_u8(9);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                post.encode(enc);
            }
            Self::OpenTabRequest { navigation_id, url, activate } => {
                enc.put_u8(10);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                enc.put_bool(*activate);
            }
            Self::AudioState { navigation_id, audible } => {
                enc.put_u8(11);
                enc.put_u64(*navigation_id);
                enc.put_bool(*audible);
            }
            Self::DownloadData { navigation_id, url, name, body } => {
                enc.put_u8(12);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                enc.put_str(name);
                enc.put_bytes(body);
            }
            Self::SandboxSelfTestResult { ok, detail } => {
                enc.put_u8(13);
                enc.put_bool(*ok);
                enc.put_str(detail);
            }
            Self::Fullscreen { navigation_id, enter, video } => {
                enc.put_u8(14);
                enc.put_u64(*navigation_id);
                enc.put_bool(*enter);
                enc.put_bool(video.is_some());
                if let Some(node) = video {
                    enc.put_u64(*node);
                }
            }
            Self::VideoLayers { navigation_id, layers } => {
                enc.put_u8(15);
                enc.put_u64(*navigation_id);
                enc.put_u32(layers.len() as u32);
                for l in layers {
                    enc.put_u64(l.node);
                    for v in l.rect {
                        enc.put_i32(v);
                    }
                    for v in l.full {
                        enc.put_f32(v);
                    }
                }
            }
            Self::VideoFrame { navigation_id, node, shm_id, shm_name, nv12, width, height, y_stride, uv_stride } => {
                enc.put_u8(16);
                enc.put_u64(*navigation_id);
                enc.put_u64(*node);
                enc.put_u64(*shm_id);
                shm_name.encode(enc);
                enc.put_bool(*nv12);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_u32(*y_stride);
                enc.put_u32(*uv_stride);
            }
            Self::DebugInspectResult { id, content_type, body } => {
                enc.put_u8(17);
                enc.put_u64(*id);
                enc.put_str(content_type);
                enc.put_bytes(body);
            }
            Self::FindResult { navigation_id, total, current } => {
                enc.put_u8(18);
                enc.put_u64(*navigation_id);
                enc.put_u32(*total);
                enc.put_u32(*current);
            }
            Self::OpenFilePicker { navigation_id, node, multiple } => {
                enc.put_u8(19);
                enc.put_u64(*navigation_id);
                enc.put_u64(*node);
                enc.put_bool(*multiple);
            }
            Self::CredentialsSubmitted { navigation_id, origin, username, password } => {
                enc.put_u8(20);
                enc.put_u64(*navigation_id);
                enc.put_str(origin);
                enc.put_str(username);
                enc.put_str(password);
            }
            Self::LoginFormDetected { navigation_id, origin } => {
                enc.put_u8(21);
                enc.put_u64(*navigation_id);
                enc.put_str(origin);
            }
            Self::A11yTreeUpdated { navigation_id, title, focus_node, nodes } => {
                enc.put_u8(22);
                enc.put_u64(*navigation_id);
                enc.put_str(title);
                focus_node.encode(enc);
                encode_vec(enc, nodes);
            }
            Self::EditState { navigation_id, caret, color, rects, editing } => {
                enc.put_u8(23);
                enc.put_u64(*navigation_id);
                encode_vec(enc, caret);
                enc.put_u32(*color);
                encode_vec(enc, rects);
                enc.put_bool(*editing);
            }
            Self::OopifLayers { navigation_id, layers } => {
                enc.put_u8(24);
                enc.put_u64(*navigation_id);
                enc.put_u32(layers.len() as u32);
                for l in layers {
                    enc.put_u64(l.frame_id);
                    for v in l.rect {
                        enc.put_i32(v);
                    }
                    for v in l.clip {
                        enc.put_i32(v);
                    }
                    for v in l.css_rect {
                        enc.put_f32(v);
                    }
                }
            }
            Self::PageIndexText { navigation_id, url, title, text } => {
                enc.put_u8(25);
                enc.put_u64(*navigation_id);
                enc.put_str(url);
                enc.put_str(title);
                enc.put_str(text);
            }
        }
    }
}

impl Decode for RendererToBrowser {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Ready { pid: dec.get_u32()?, sandbox: dec.get_str()? }),
            1 => Ok(Self::Progress { navigation_id: dec.get_u64()?, stage: dec.get_str()?, done: dec.get_f32()? }),
            2 => Ok(Self::FrameReady {
                navigation_id: dec.get_u64()?,
                shm_id: dec.get_u64()?,
                shm_name: Decode::decode(dec)?,
                width: dec.get_u32()?,
                height: dec.get_u32()?,
                scroll_y: dec.get_f32()?,
                doc_height: dec.get_f32()?,
                dom_version: dec.get_u64()?,
                background_rgb: [dec.get_u8()?, dec.get_u8()?, dec.get_u8()?],
            }),
            3 => Ok(Self::TitleChanged { navigation_id: dec.get_u64()?, title: dec.get_str()? }),
            4 => Ok(Self::UrlChanged {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                push_history: dec.get_bool()?,
            }),
            5 => Ok(Self::LoadFinished {
                navigation_id: dec.get_u64()?,
                ok: dec.get_bool()?,
                error: Decode::decode(dec)?,
                live: dec.get_bool()?,
                title: Decode::decode(dec)?,
                final_url: dec.get_str()?,
                scripts_emptied: dec.get_bool()?,
            }),
            6 => Ok(Self::Console { navigation_id: dec.get_u64()?, lines: decode_vec(dec)? }),
            7 => Ok(Self::CursorChanged { cursor: CursorShape::from_u8(dec.get_u8()?)? }),
            8 => Ok(Self::HoverLink { url: Decode::decode(dec)? }),
            9 => Ok(Self::NavigateRequest {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                post: Decode::decode(dec)?,
            }),
            10 => Ok(Self::OpenTabRequest {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                activate: dec.get_bool()?,
            }),
            11 => Ok(Self::AudioState { navigation_id: dec.get_u64()?, audible: dec.get_bool()? }),
            12 => Ok(Self::DownloadData {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                name: dec.get_str()?,
                body: dec.get_bytes()?,
            }),
            13 => Ok(Self::SandboxSelfTestResult { ok: dec.get_bool()?, detail: dec.get_str()? }),
            14 => Ok(Self::Fullscreen {
                navigation_id: dec.get_u64()?,
                enter: dec.get_bool()?,
                video: if dec.get_bool()? { Some(dec.get_u64()?) } else { None },
            }),
            15 => {
                let navigation_id = dec.get_u64()?;
                let n = dec.get_u32()?;
                if n > 1024 {
                    return Err(CodecError::InvalidDiscriminant(15));
                }
                let mut layers = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let node = dec.get_u64()?;
                    let rect = [dec.get_i32()?, dec.get_i32()?, dec.get_i32()?, dec.get_i32()?];
                    let full = [dec.get_f32()?, dec.get_f32()?, dec.get_f32()?, dec.get_f32()?];
                    layers.push(VideoLayer { node, rect, full });
                }
                Ok(Self::VideoLayers { navigation_id, layers })
            }
            16 => Ok(Self::VideoFrame {
                navigation_id: dec.get_u64()?,
                node: dec.get_u64()?,
                shm_id: dec.get_u64()?,
                shm_name: Decode::decode(dec)?,
                nv12: dec.get_bool()?,
                width: dec.get_u32()?,
                height: dec.get_u32()?,
                y_stride: dec.get_u32()?,
                uv_stride: dec.get_u32()?,
            }),
            17 => Ok(Self::DebugInspectResult {
                id: dec.get_u64()?,
                content_type: dec.get_str()?,
                body: dec.get_bytes()?,
            }),
            18 => Ok(Self::FindResult {
                navigation_id: dec.get_u64()?,
                total: dec.get_u32()?,
                current: dec.get_u32()?,
            }),
            19 => Ok(Self::OpenFilePicker {
                navigation_id: dec.get_u64()?,
                node: dec.get_u64()?,
                multiple: dec.get_bool()?,
            }),
            20 => Ok(Self::CredentialsSubmitted {
                navigation_id: dec.get_u64()?,
                origin: dec.get_str()?,
                username: dec.get_str()?,
                password: dec.get_str()?,
            }),
            21 => Ok(Self::LoginFormDetected {
                navigation_id: dec.get_u64()?,
                origin: dec.get_str()?,
            }),
            22 => Ok(Self::A11yTreeUpdated {
                navigation_id: dec.get_u64()?,
                title: dec.get_str()?,
                focus_node: Decode::decode(dec)?,
                nodes: decode_vec(dec)?,
            }),
            23 => Ok(Self::EditState {
                navigation_id: dec.get_u64()?,
                caret: decode_vec(dec)?,
                color: dec.get_u32()?,
                rects: decode_vec(dec)?,
                editing: dec.get_bool()?,
            }),
            24 => {
                let navigation_id = dec.get_u64()?;
                let n = dec.get_u32()?;
                if n > 64 {
                    return Err(CodecError::InvalidDiscriminant(24));
                }
                let mut layers = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let frame_id = dec.get_u64()?;
                    let rect = [dec.get_i32()?, dec.get_i32()?, dec.get_i32()?, dec.get_i32()?];
                    let clip = [dec.get_i32()?, dec.get_i32()?, dec.get_i32()?, dec.get_i32()?];
                    let css_rect = [dec.get_f32()?, dec.get_f32()?, dec.get_f32()?, dec.get_f32()?];
                    layers.push(OopifLayer { frame_id, rect, clip, css_rect });
                }
                Ok(Self::OopifLayers { navigation_id, layers })
            }
            25 => Ok(Self::PageIndexText {
                navigation_id: dec.get_u64()?,
                url: dec.get_str()?,
                title: dec.get_str()?,
                text: dec.get_str()?,
            }),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// Wire representation of an HTTP request sent from renderer -> network broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcNetRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub cache_mode: u8,
    pub redirect_mode: u8,
    pub referrer: Option<String>,
    pub referrer_policy: u8,
    pub credentials: bool,
    pub timeout_ms: Option<u64>,
    pub priority: u8,
    pub initiator: Option<String>,
    pub navigation: bool,
    pub destination: u8,
}

impl Encode for IpcNetRequest {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_str(&self.method);
        enc.put_str(&self.url);
        encode_vec(enc, &self.headers);
        self.body.encode(enc);
        enc.put_u8(self.cache_mode);
        enc.put_u8(self.redirect_mode);
        self.referrer.encode(enc);
        enc.put_u8(self.referrer_policy);
        enc.put_bool(self.credentials);
        self.timeout_ms.encode(enc);
        enc.put_u8(self.priority);
        self.initiator.encode(enc);
        enc.put_bool(self.navigation);
        enc.put_u8(self.destination);
    }
}

impl Decode for IpcNetRequest {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            method: dec.get_str()?,
            url: dec.get_str()?,
            headers: decode_vec(dec)?,
            body: Decode::decode(dec)?,
            cache_mode: dec.get_u8()?,
            redirect_mode: dec.get_u8()?,
            referrer: Decode::decode(dec)?,
            referrer_policy: dec.get_u8()?,
            credentials: dec.get_bool()?,
            timeout_ms: Decode::decode(dec)?,
            priority: dec.get_u8()?,
            initiator: Decode::decode(dec)?,
            navigation: dec.get_bool()?,
            destination: dec.get_u8()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcNetResponse {
    pub url: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Encode for IpcNetResponse {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_str(&self.url);
        enc.put_u16(self.status);
        enc.put_str(&self.reason);
        encode_vec(enc, &self.headers);
        enc.put_bytes(&self.body);
    }
}

impl Decode for IpcNetResponse {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            url: dec.get_str()?,
            status: dec.get_u16()?,
            reason: dec.get_str()?,
            headers: decode_vec(dec)?,
            body: dec.get_bytes()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcStreamHead {
    pub stream_id: u64,
    pub url: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl Encode for IpcStreamHead {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_u64(self.stream_id);
        enc.put_str(&self.url);
        enc.put_u16(self.status);
        enc.put_str(&self.reason);
        encode_vec(enc, &self.headers);
    }
}

impl Decode for IpcStreamHead {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            stream_id: dec.get_u64()?,
            url: dec.get_str()?,
            status: dec.get_u16()?,
            reason: dec.get_str()?,
            headers: decode_vec(dec)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcNetError {
    Io(String),
    Tls(String),
    Protocol(String),
    UnsupportedScheme(String),
    NoTlsBackend,
    TooManyRedirects,
    BadUrl(String),
    Blocked,
}

impl Encode for IpcNetError {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Io(s) => { enc.put_u8(0); enc.put_str(s); }
            Self::Tls(s) => { enc.put_u8(1); enc.put_str(s); }
            Self::Protocol(s) => { enc.put_u8(2); enc.put_str(s); }
            Self::UnsupportedScheme(s) => { enc.put_u8(3); enc.put_str(s); }
            Self::NoTlsBackend => enc.put_u8(4),
            Self::TooManyRedirects => enc.put_u8(5),
            Self::BadUrl(s) => { enc.put_u8(6); enc.put_str(s); }
            Self::Blocked => enc.put_u8(7),
        }
    }
}

impl Decode for IpcNetError {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Io(dec.get_str()?)),
            1 => Ok(Self::Tls(dec.get_str()?)),
            2 => Ok(Self::Protocol(dec.get_str()?)),
            3 => Ok(Self::UnsupportedScheme(dec.get_str()?)),
            4 => Ok(Self::NoTlsBackend),
            5 => Ok(Self::TooManyRedirects),
            6 => Ok(Self::BadUrl(dec.get_str()?)),
            7 => Ok(Self::Blocked),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// Synchronous RPC requests initiated by the renderer to the privileged browser broker.
#[derive(Debug, Clone, PartialEq)]
pub enum BrokerRequest {
    NetFetch(IpcNetRequest),
    NetStreamStart(IpcNetRequest),
    NetStreamRead { stream_id: u64, max_bytes: u32 },
    NetStreamClose { stream_id: u64 },
    CookieGet { url: String },
    CookieSet { url: String, header: String },
    LocalStorageGetAll { origin: String },
    LocalStorageSet { origin: String, key: String, value: String },
    LocalStorageRemove { origin: String, key: String },
    LocalStorageClear { origin: String },
    /// A database's generation, and its snapshot and log unless the
    /// renderer has generation `have` already.
    IndexedDbGet { origin: String, name: String, have: u64 },
    /// Commit a transaction made on generation `base` (`u64::MAX`: any):
    /// a log record, or with `snapshot` the whole database at `version`.
    IndexedDbPut { origin: String, name: String, json: String, buffers: Vec<Vec<u8>>, base: u64, snapshot: bool, version: u64 },
    IndexedDbDelete { origin: String, name: String },
    IndexedDbList { origin: String },
    ClipboardRead,
    ClipboardWrite { text: String },
    /// Modal dialog (`kind`: 0 = alert, 1 = confirm, 2 = prompt).
    Dialog {
        origin: String,
        kind: u8,
        message: String,
        default_value: String,
        can_suppress: bool,
    },
    /// Read a system font file validated by the browser broker against system font directories.
    FontRead { path: String },
    /// Spawn a cross-site out-of-process iframe (OOPIF) locked to `url`'s site.
    OopifSpawn { url: String, width: u32, height: u32, scripts: bool, name: String },
    OopifClose { frame_id: u64 },
    OopifClick { frame_id: u64, x: f32, y: f32 },
    OopifWheel { frame_id: u64, dy: f32 },
    OopifKey { frame_id: u64, kind: u8, text: String },
    OopifResize { frame_id: u64, width: u32, height: u32 },
    OopifPostMessage { frame_id: u64, json: String, buffers: Vec<Vec<u8>>, source_name: Option<String> },
    /// Encoded [`MediaRequest`] proxied by the browser to the isolated `--media-process`.
    MediaRpc(Vec<u8>),
    /// Open a brokered audio playback stream in the browser process (the
    /// sandboxed renderer cannot access PulseAudio/PipeWire/WASAPI directly).
    AudioOpen { rate: u32, channels: u16 },
    /// Push interleaved little-endian `f32` PCM samples to a brokered audio
    /// stream and query its `(queued_frames, heard_frames)` status. An empty
    /// buffer polls status without pushing samples.
    AudioWrite { stream_id: u64, pcm_f32_le: Vec<u8> },
    /// Play or pause a brokered audio stream.
    AudioSetPlaying { stream_id: u64, playing: bool },
    /// Flush queued/buffered samples on a brokered audio stream (seeking).
    AudioFlush { stream_id: u64 },
    /// Close and release a brokered audio stream.
    AudioClose { stream_id: u64 },
    /// Open a WebSocket in the browser process, for a document of `origin`
    /// (checked against the renderer's site lock). Answered with
    /// [`BrokerResponse::WsOpened`] once the opening handshake is over.
    WsOpen { url: String, protocols: Vec<String>, origin: String },
    /// Send a text (UTF-8) or binary message on a brokered WebSocket.
    WsSend { socket_id: u64, binary: bool, data: Vec<u8> },
    /// Start the closing handshake of a brokered WebSocket.
    WsClose { socket_id: u64, code: Option<u16>, reason: String },
    /// What has arrived on a brokered WebSocket, waiting up to `wait_ms`
    /// for something to (a long poll): [`BrokerResponse::WsEvents`].
    WsPoll { socket_id: u64, wait_ms: u32 },
    /// Let a brokered WebSocket go (closing it if it is open).
    WsDrop { socket_id: u64 },
    /// Query `PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable()`.
    WebAuthnIsUvpaa,
    /// Execute a browser-mediated WebAuthn `navigator.credentials.create({ publicKey })`
    /// ceremony. Intentionally contains NO `origin` field — the browser broker
    /// always supplies its own verified `committed_origin`.
    WebAuthnCreate(IpcWebAuthnMakeRequest),
    /// Execute a browser-mediated WebAuthn `navigator.credentials.get({ publicKey })`
    /// ceremony. Intentionally contains NO `origin` field — the browser broker
    /// always supplies its own verified `committed_origin`.
    WebAuthnGet(IpcWebAuthnGetRequest),
    /// Post a `BroadcastChannel` message to other tabs in the same container
    /// with the same browser-verified `committed_origin`.
    BroadcastPost {
        channel: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    /// Open a popup/new tab via `window.open(url, target, features)`.
    /// Returns `BrokerResponse::WindowOpened(Ok(window_id))` (`0` when `noopener`/`noreferrer`).
    WindowOpen {
        url: String,
        target: String,
        noopener: bool,
        noreferrer: bool,
    },
    /// Relay `windowProxy.postMessage(data, targetOrigin)` to a linked popup or
    /// opener window in the same container using browser-verified `committed_origin`.
    WindowPostMessage {
        target_window_id: u64,
        target_origin: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    /// Close a linked popup window (or self when `window_id == 0`).
    WindowClose {
        window_id: u64,
    },
    /// Request focus on a linked popup/opener window.
    WindowFocus {
        window_id: u64,
    },
}

/// Wire representation of a WebAuthn `PublicKeyCredentialDescriptor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnCredentialDescriptor {
    pub id: Vec<u8>,
    pub transports: Vec<String>,
}

impl Encode for IpcWebAuthnCredentialDescriptor {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_bytes(&self.id);
        encode_vec(enc, &self.transports);
    }
}

impl Decode for IpcWebAuthnCredentialDescriptor {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            id: dec.get_bytes()?,
            transports: decode_vec(dec)?,
        })
    }
}

/// Wire request for `WebAuthnCreate` (browser fills verified `origin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnMakeRequest {
    pub rp_id: Option<String>,
    pub rp_name: String,
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    pub challenge: Vec<u8>,
    pub pub_key_cred_params: Vec<i32>,
    pub exclude_credentials: Vec<IpcWebAuthnCredentialDescriptor>,
    pub timeout_ms: u32,
    pub user_verification: u8,
    pub resident_key: u8,
    pub attestation: u8,
    pub cross_origin: bool,
}

impl Encode for IpcWebAuthnMakeRequest {
    fn encode(&self, enc: &mut Encoder) {
        self.rp_id.encode(enc);
        enc.put_str(&self.rp_name);
        enc.put_bytes(&self.user_id);
        enc.put_str(&self.user_name);
        enc.put_str(&self.user_display_name);
        enc.put_bytes(&self.challenge);
        encode_vec(enc, &self.pub_key_cred_params);
        encode_vec(enc, &self.exclude_credentials);
        enc.put_u32(self.timeout_ms);
        enc.put_u8(self.user_verification);
        enc.put_u8(self.resident_key);
        enc.put_u8(self.attestation);
        enc.put_bool(self.cross_origin);
    }
}

impl Decode for IpcWebAuthnMakeRequest {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            rp_id: Decode::decode(dec)?,
            rp_name: dec.get_str()?,
            user_id: dec.get_bytes()?,
            user_name: dec.get_str()?,
            user_display_name: dec.get_str()?,
            challenge: dec.get_bytes()?,
            pub_key_cred_params: decode_vec(dec)?,
            exclude_credentials: decode_vec(dec)?,
            timeout_ms: dec.get_u32()?,
            user_verification: dec.get_u8()?,
            resident_key: dec.get_u8()?,
            attestation: dec.get_u8()?,
            cross_origin: dec.get_bool()?,
        })
    }
}

/// Wire response for `WebAuthnCreate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnMakeResponse {
    pub credential_id: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub attestation_object: Vec<u8>,
    pub transports: Vec<String>,
}

impl Encode for IpcWebAuthnMakeResponse {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_bytes(&self.credential_id);
        enc.put_bytes(&self.client_data_json);
        enc.put_bytes(&self.attestation_object);
        encode_vec(enc, &self.transports);
    }
}

impl Decode for IpcWebAuthnMakeResponse {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            credential_id: dec.get_bytes()?,
            client_data_json: dec.get_bytes()?,
            attestation_object: dec.get_bytes()?,
            transports: decode_vec(dec)?,
        })
    }
}

/// Wire request for `WebAuthnGet` (browser fills verified `origin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnGetRequest {
    pub rp_id: Option<String>,
    pub challenge: Vec<u8>,
    pub allow_credentials: Vec<IpcWebAuthnCredentialDescriptor>,
    pub timeout_ms: u32,
    pub user_verification: u8,
    pub cross_origin: bool,
}

impl Encode for IpcWebAuthnGetRequest {
    fn encode(&self, enc: &mut Encoder) {
        self.rp_id.encode(enc);
        enc.put_bytes(&self.challenge);
        encode_vec(enc, &self.allow_credentials);
        enc.put_u32(self.timeout_ms);
        enc.put_u8(self.user_verification);
        enc.put_bool(self.cross_origin);
    }
}

impl Decode for IpcWebAuthnGetRequest {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            rp_id: Decode::decode(dec)?,
            challenge: dec.get_bytes()?,
            allow_credentials: decode_vec(dec)?,
            timeout_ms: dec.get_u32()?,
            user_verification: dec.get_u8()?,
            cross_origin: dec.get_bool()?,
        })
    }
}

/// Wire response for `WebAuthnGet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnGetResponse {
    pub credential_id: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
}

impl Encode for IpcWebAuthnGetResponse {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_bytes(&self.credential_id);
        enc.put_bytes(&self.client_data_json);
        enc.put_bytes(&self.authenticator_data);
        enc.put_bytes(&self.signature);
        self.user_handle.encode(enc);
    }
}

impl Decode for IpcWebAuthnGetResponse {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            credential_id: dec.get_bytes()?,
            client_data_json: dec.get_bytes()?,
            authenticator_data: dec.get_bytes()?,
            signature: dec.get_bytes()?,
            user_handle: Decode::decode(dec)?,
        })
    }
}

/// Wire error for WebAuthn broker ceremonies (`DOMException` name + message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcWebAuthnError {
    pub name: String,
    pub message: String,
}

impl Encode for IpcWebAuthnError {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_str(&self.name);
        enc.put_str(&self.message);
    }
}

impl Decode for IpcWebAuthnError {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            name: dec.get_str()?,
            message: dec.get_str()?,
        })
    }
}

/// What happened on a brokered WebSocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcWsEvent {
    Text(String),
    Binary(Vec<u8>),
    /// The connection is over: the close code and reason, and whether the
    /// closing handshake was completed.
    Closed { code: u16, reason: String, clean: bool },
}

impl Encode for IpcWsEvent {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Text(t) => { enc.put_u8(0); enc.put_str(t); }
            Self::Binary(b) => { enc.put_u8(1); enc.put_bytes(b); }
            Self::Closed { code, reason, clean } => {
                enc.put_u8(2);
                enc.put_u16(*code);
                enc.put_str(reason);
                enc.put_bool(*clean);
            }
        }
    }
}

impl Decode for IpcWsEvent {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Text(dec.get_str()?)),
            1 => Ok(Self::Binary(dec.get_bytes()?)),
            2 => Ok(Self::Closed { code: dec.get_u16()?, reason: dec.get_str()?, clean: dec.get_bool()? }),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

impl Encode for BrokerRequest {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::NetFetch(r) => { enc.put_u8(0); r.encode(enc); }
            Self::NetStreamStart(r) => { enc.put_u8(1); r.encode(enc); }
            Self::NetStreamRead { stream_id, max_bytes } => {
                enc.put_u8(2);
                enc.put_u64(*stream_id);
                enc.put_u32(*max_bytes);
            }
            Self::NetStreamClose { stream_id } => {
                enc.put_u8(3);
                enc.put_u64(*stream_id);
            }
            Self::CookieGet { url } => { enc.put_u8(4); enc.put_str(url); }
            Self::CookieSet { url, header } => { enc.put_u8(5); enc.put_str(url); enc.put_str(header); }
            Self::LocalStorageGetAll { origin } => { enc.put_u8(6); enc.put_str(origin); }
            Self::LocalStorageSet { origin, key, value } => {
                enc.put_u8(7);
                enc.put_str(origin);
                enc.put_str(key);
                enc.put_str(value);
            }
            Self::LocalStorageRemove { origin, key } => {
                enc.put_u8(8);
                enc.put_str(origin);
                enc.put_str(key);
            }
            Self::LocalStorageClear { origin } => { enc.put_u8(9); enc.put_str(origin); }
            Self::IndexedDbGet { origin, name, have } => { enc.put_u8(10); enc.put_str(origin); enc.put_str(name); enc.put_u64(*have); }
            Self::IndexedDbPut { origin, name, json, buffers, base, snapshot, version } => {
                enc.put_u8(11);
                enc.put_str(origin);
                enc.put_str(name);
                enc.put_str(json);
                encode_vec(enc, buffers);
                enc.put_u64(*base);
                enc.put_bool(*snapshot);
                enc.put_u64(*version);
            }
            Self::IndexedDbDelete { origin, name } => { enc.put_u8(12); enc.put_str(origin); enc.put_str(name); }
            Self::IndexedDbList { origin } => { enc.put_u8(13); enc.put_str(origin); }
            Self::ClipboardRead => enc.put_u8(14),
            Self::ClipboardWrite { text } => { enc.put_u8(15); enc.put_str(text); }
            Self::Dialog { origin, kind, message, default_value, can_suppress } => {
                enc.put_u8(16);
                enc.put_str(origin);
                enc.put_u8(*kind);
                enc.put_str(message);
                enc.put_str(default_value);
                enc.put_bool(*can_suppress);
            }
            Self::FontRead { path } => {
                enc.put_u8(17);
                enc.put_str(path);
            }
            Self::OopifSpawn { url, width, height, scripts, name } => {
                enc.put_u8(18);
                enc.put_str(url);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_bool(*scripts);
                enc.put_str(name);
            }
            Self::OopifClose { frame_id } => {
                enc.put_u8(19);
                enc.put_u64(*frame_id);
            }
            Self::OopifClick { frame_id, x, y } => {
                enc.put_u8(20);
                enc.put_u64(*frame_id);
                enc.put_f32(*x);
                enc.put_f32(*y);
            }
            Self::OopifWheel { frame_id, dy } => {
                enc.put_u8(21);
                enc.put_u64(*frame_id);
                enc.put_f32(*dy);
            }
            Self::OopifKey { frame_id, kind, text } => {
                enc.put_u8(22);
                enc.put_u64(*frame_id);
                enc.put_u8(*kind);
                enc.put_str(text);
            }
            Self::OopifResize { frame_id, width, height } => {
                enc.put_u8(23);
                enc.put_u64(*frame_id);
                enc.put_u32(*width);
                enc.put_u32(*height);
            }
            Self::OopifPostMessage { frame_id, json, buffers, source_name } => {
                enc.put_u8(24);
                enc.put_u64(*frame_id);
                enc.put_str(json);
                encode_vec(enc, buffers);
                source_name.encode(enc);
            }
            Self::MediaRpc(raw) => {
                enc.put_u8(25);
                enc.put_bytes(raw);
            }
            Self::AudioOpen { rate, channels } => {
                enc.put_u8(26);
                enc.put_u32(*rate);
                enc.put_u16(*channels);
            }
            Self::AudioWrite { stream_id, pcm_f32_le } => {
                enc.put_u8(27);
                enc.put_u64(*stream_id);
                enc.put_bytes(pcm_f32_le);
            }
            Self::AudioSetPlaying { stream_id, playing } => {
                enc.put_u8(28);
                enc.put_u64(*stream_id);
                enc.put_bool(*playing);
            }
            Self::AudioFlush { stream_id } => {
                enc.put_u8(29);
                enc.put_u64(*stream_id);
            }
            Self::AudioClose { stream_id } => {
                enc.put_u8(30);
                enc.put_u64(*stream_id);
            }
            Self::WsOpen { url, protocols, origin } => {
                enc.put_u8(31);
                enc.put_str(url);
                encode_vec(enc, protocols);
                enc.put_str(origin);
            }
            Self::WsSend { socket_id, binary, data } => {
                enc.put_u8(32);
                enc.put_u64(*socket_id);
                enc.put_bool(*binary);
                enc.put_bytes(data);
            }
            Self::WsClose { socket_id, code, reason } => {
                enc.put_u8(33);
                enc.put_u64(*socket_id);
                code.encode(enc);
                enc.put_str(reason);
            }
            Self::WsPoll { socket_id, wait_ms } => {
                enc.put_u8(34);
                enc.put_u64(*socket_id);
                enc.put_u32(*wait_ms);
            }
            Self::WsDrop { socket_id } => {
                enc.put_u8(35);
                enc.put_u64(*socket_id);
            }
            Self::WebAuthnIsUvpaa => enc.put_u8(36),
            Self::WebAuthnCreate(r) => {
                enc.put_u8(37);
                r.encode(enc);
            }
            Self::WebAuthnGet(r) => {
                enc.put_u8(38);
                r.encode(enc);
            }
            Self::BroadcastPost { channel, json, buffers } => {
                enc.put_u8(39);
                enc.put_str(channel);
                enc.put_str(json);
                encode_vec(enc, buffers);
            }
            Self::WindowOpen { url, target, noopener, noreferrer } => {
                enc.put_u8(40);
                enc.put_str(url);
                enc.put_str(target);
                enc.put_bool(*noopener);
                enc.put_bool(*noreferrer);
            }
            Self::WindowPostMessage { target_window_id, target_origin, json, buffers } => {
                enc.put_u8(41);
                enc.put_u64(*target_window_id);
                enc.put_str(target_origin);
                enc.put_str(json);
                encode_vec(enc, buffers);
            }
            Self::WindowClose { window_id } => {
                enc.put_u8(42);
                enc.put_u64(*window_id);
            }
            Self::WindowFocus { window_id } => {
                enc.put_u8(43);
                enc.put_u64(*window_id);
            }
        }
    }
}

impl Decode for BrokerRequest {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::NetFetch(Decode::decode(dec)?)),
            1 => Ok(Self::NetStreamStart(Decode::decode(dec)?)),
            2 => Ok(Self::NetStreamRead { stream_id: dec.get_u64()?, max_bytes: dec.get_u32()? }),
            3 => Ok(Self::NetStreamClose { stream_id: dec.get_u64()? }),
            4 => Ok(Self::CookieGet { url: dec.get_str()? }),
            5 => Ok(Self::CookieSet { url: dec.get_str()?, header: dec.get_str()? }),
            6 => Ok(Self::LocalStorageGetAll { origin: dec.get_str()? }),
            7 => Ok(Self::LocalStorageSet { origin: dec.get_str()?, key: dec.get_str()?, value: dec.get_str()? }),
            8 => Ok(Self::LocalStorageRemove { origin: dec.get_str()?, key: dec.get_str()? }),
            9 => Ok(Self::LocalStorageClear { origin: dec.get_str()? }),
            10 => Ok(Self::IndexedDbGet { origin: dec.get_str()?, name: dec.get_str()?, have: dec.get_u64()? }),
            11 => Ok(Self::IndexedDbPut {
                origin: dec.get_str()?,
                name: dec.get_str()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
                base: dec.get_u64()?,
                snapshot: dec.get_bool()?,
                version: dec.get_u64()?,
            }),
            12 => Ok(Self::IndexedDbDelete { origin: dec.get_str()?, name: dec.get_str()? }),
            13 => Ok(Self::IndexedDbList { origin: dec.get_str()? }),
            14 => Ok(Self::ClipboardRead),
            15 => Ok(Self::ClipboardWrite { text: dec.get_str()? }),
            16 => Ok(Self::Dialog {
                origin: dec.get_str()?,
                kind: dec.get_u8()?,
                message: dec.get_str()?,
                default_value: dec.get_str()?,
                can_suppress: dec.get_bool()?,
            }),
            17 => Ok(Self::FontRead { path: dec.get_str()? }),
            18 => Ok(Self::OopifSpawn {
                url: dec.get_str()?,
                width: dec.get_u32()?,
                height: dec.get_u32()?,
                scripts: dec.get_bool()?,
                name: dec.get_str()?,
            }),
            19 => Ok(Self::OopifClose { frame_id: dec.get_u64()? }),
            20 => Ok(Self::OopifClick { frame_id: dec.get_u64()?, x: dec.get_f32()?, y: dec.get_f32()? }),
            21 => Ok(Self::OopifWheel { frame_id: dec.get_u64()?, dy: dec.get_f32()? }),
            22 => Ok(Self::OopifKey { frame_id: dec.get_u64()?, kind: dec.get_u8()?, text: dec.get_str()? }),
            23 => Ok(Self::OopifResize { frame_id: dec.get_u64()?, width: dec.get_u32()?, height: dec.get_u32()? }),
            24 => Ok(Self::OopifPostMessage {
                frame_id: dec.get_u64()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
                source_name: Decode::decode(dec)?,
            }),
            25 => Ok(Self::MediaRpc(dec.get_bytes()?)),
            26 => Ok(Self::AudioOpen { rate: dec.get_u32()?, channels: dec.get_u16()? }),
            27 => Ok(Self::AudioWrite { stream_id: dec.get_u64()?, pcm_f32_le: dec.get_bytes()? }),
            28 => Ok(Self::AudioSetPlaying { stream_id: dec.get_u64()?, playing: dec.get_bool()? }),
            29 => Ok(Self::AudioFlush { stream_id: dec.get_u64()? }),
            30 => Ok(Self::AudioClose { stream_id: dec.get_u64()? }),
            31 => Ok(Self::WsOpen { url: dec.get_str()?, protocols: decode_vec(dec)?, origin: dec.get_str()? }),
            32 => Ok(Self::WsSend { socket_id: dec.get_u64()?, binary: dec.get_bool()?, data: dec.get_bytes()? }),
            33 => Ok(Self::WsClose { socket_id: dec.get_u64()?, code: Decode::decode(dec)?, reason: dec.get_str()? }),
            34 => Ok(Self::WsPoll { socket_id: dec.get_u64()?, wait_ms: dec.get_u32()? }),
            35 => Ok(Self::WsDrop { socket_id: dec.get_u64()? }),
            36 => Ok(Self::WebAuthnIsUvpaa),
            37 => Ok(Self::WebAuthnCreate(Decode::decode(dec)?)),
            38 => Ok(Self::WebAuthnGet(Decode::decode(dec)?)),
            39 => Ok(Self::BroadcastPost {
                channel: dec.get_str()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
            }),
            40 => Ok(Self::WindowOpen {
                url: dec.get_str()?,
                target: dec.get_str()?,
                noopener: dec.get_bool()?,
                noreferrer: dec.get_bool()?,
            }),
            41 => Ok(Self::WindowPostMessage {
                target_window_id: dec.get_u64()?,
                target_origin: dec.get_str()?,
                json: dec.get_str()?,
                buffers: decode_vec(dec)?,
            }),
            42 => Ok(Self::WindowClose { window_id: dec.get_u64()? }),
            43 => Ok(Self::WindowFocus { window_id: dec.get_u64()? }),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// Responses from the browser broker to [`BrokerRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerResponse {
    Ok,
    Bool(bool),
    NetFetch(Result<IpcNetResponse, IpcNetError>),
    NetStreamStart(Result<IpcStreamHead, IpcNetError>),
    NetStreamChunk(Result<Vec<u8>, String>),
    CookieValue(String),
    LocalStorageEntries(Vec<(String, String)>),
    /// A database's generation and its parts (snapshot, then log records;
    /// none when the renderer has that generation already).
    IndexedDbValue(Option<(u64, Vec<(String, Vec<Vec<u8>>)>)>),
    /// An origin's databases: name and version.
    IndexedDbNames(Vec<(String, u64)>),
    ClipboardText(Option<String>),
    DialogReply { accepted: bool, text: Option<String>, suppress: bool },
    FontBytes(Option<Vec<u8>>),
    OopifSpawned(Result<u64, String>),
    MediaReply(Vec<u8>),
    /// `(stream_id, device_rate, device_channels)` on success.
    AudioOpened(Result<(u64, u32, u16), String>),
    /// `(queued_frames, heard_frames)` on success.
    AudioWritten(Result<(u64, u64), String>),
    /// `(socket_id, subprotocol)` once a brokered WebSocket is open.
    WsOpened(Result<(u64, String), IpcNetError>),
    WsEvents(Vec<IpcWsEvent>),
    WebAuthnCreated(Result<IpcWebAuthnMakeResponse, IpcWebAuthnError>),
    WebAuthnAssertion(Result<IpcWebAuthnGetResponse, IpcWebAuthnError>),
    /// Browser-allocated cross-tab window handle ID for `window.open` (`0` if `noopener`).
    WindowOpened(Result<u64, String>),
}

impl Encode for BrokerResponse {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Ok => enc.put_u8(0),
            Self::Bool(b) => { enc.put_u8(1); enc.put_bool(*b); }
            Self::NetFetch(r) => { enc.put_u8(2); r.encode(enc); }
            Self::NetStreamStart(r) => { enc.put_u8(3); r.encode(enc); }
            Self::NetStreamChunk(r) => { enc.put_u8(4); r.encode(enc); }
            Self::CookieValue(s) => { enc.put_u8(5); enc.put_str(s); }
            Self::LocalStorageEntries(v) => { enc.put_u8(6); encode_vec(enc, v); }
            Self::IndexedDbValue(v) => {
                enc.put_u8(7);
                match v {
                    None => enc.put_u8(0),
                    Some((generation, parts)) => {
                        enc.put_u8(1);
                        enc.put_u64(*generation);
                        enc.put_u32(u32::try_from(parts.len()).unwrap_or(u32::MAX));
                        for (json, bufs) in parts {
                            enc.put_str(json);
                            encode_vec(enc, bufs);
                        }
                    }
                }
            }
            Self::IndexedDbNames(v) => { enc.put_u8(8); encode_vec(enc, v); }
            Self::ClipboardText(v) => { enc.put_u8(9); v.encode(enc); }
            Self::DialogReply { accepted, text, suppress } => {
                enc.put_u8(10);
                enc.put_bool(*accepted);
                text.encode(enc);
                enc.put_bool(*suppress);
            }
            Self::FontBytes(v) => {
                enc.put_u8(11);
                v.encode(enc);
            }
            Self::OopifSpawned(r) => {
                enc.put_u8(12);
                r.encode(enc);
            }
            Self::MediaReply(raw) => {
                enc.put_u8(13);
                enc.put_bytes(raw);
            }
            Self::AudioOpened(r) => {
                enc.put_u8(14);
                match r {
                    Ok((id, sr, ch)) => {
                        enc.put_u8(0);
                        enc.put_u64(*id);
                        enc.put_u32(*sr);
                        enc.put_u16(*ch);
                    }
                    Err(e) => {
                        enc.put_u8(1);
                        enc.put_str(e);
                    }
                }
            }
            Self::AudioWritten(r) => {
                enc.put_u8(15);
                r.encode(enc);
            }
            Self::WsOpened(r) => {
                enc.put_u8(16);
                r.encode(enc);
            }
            Self::WsEvents(v) => {
                enc.put_u8(17);
                encode_vec(enc, v);
            }
            Self::WebAuthnCreated(r) => {
                enc.put_u8(18);
                r.encode(enc);
            }
            Self::WebAuthnAssertion(r) => {
                enc.put_u8(19);
                r.encode(enc);
            }
            Self::WindowOpened(r) => {
                enc.put_u8(20);
                r.encode(enc);
            }
        }
    }
}

impl Decode for BrokerResponse {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Bool(dec.get_bool()?)),
            2 => Ok(Self::NetFetch(Decode::decode(dec)?)),
            3 => Ok(Self::NetStreamStart(Decode::decode(dec)?)),
            4 => Ok(Self::NetStreamChunk(Decode::decode(dec)?)),
            5 => Ok(Self::CookieValue(dec.get_str()?)),
            6 => Ok(Self::LocalStorageEntries(decode_vec(dec)?)),
            7 => match dec.get_u8()? {
                0 => Ok(Self::IndexedDbValue(None)),
                1 => {
                    let generation = dec.get_u64()?;
                    let n = dec.get_u32()? as usize;
                    if n > MAX_COLLECTION_LEN {
                        return Err(CodecError::LimitExceeded { what: "vec", len: n, max: MAX_COLLECTION_LEN });
                    }
                    let mut parts = Vec::with_capacity(n.min(dec.remaining()));
                    for _ in 0..n {
                        parts.push((dec.get_str()?, decode_vec(dec)?));
                    }
                    Ok(Self::IndexedDbValue(Some((generation, parts))))
                }
                d => Err(CodecError::InvalidDiscriminant(d)),
            },
            8 => Ok(Self::IndexedDbNames(decode_vec(dec)?)),
            9 => Ok(Self::ClipboardText(Decode::decode(dec)?)),
            10 => Ok(Self::DialogReply {
                accepted: dec.get_bool()?,
                text: Decode::decode(dec)?,
                suppress: dec.get_bool()?,
            }),
            11 => Ok(Self::FontBytes(Decode::decode(dec)?)),
            12 => Ok(Self::OopifSpawned(Decode::decode(dec)?)),
            13 => Ok(Self::MediaReply(dec.get_bytes()?)),
            14 => match dec.get_u8()? {
                0 => Ok(Self::AudioOpened(Ok((dec.get_u64()?, dec.get_u32()?, dec.get_u16()?)))),
                1 => Ok(Self::AudioOpened(Err(dec.get_str()?))),
                d => Err(CodecError::InvalidDiscriminant(d)),
            },
            15 => Ok(Self::AudioWritten(Decode::decode(dec)?)),
            16 => Ok(Self::WsOpened(Decode::decode(dec)?)),
            17 => Ok(Self::WsEvents(decode_vec(dec)?)),
            18 => Ok(Self::WebAuthnCreated(Decode::decode(dec)?)),
            19 => Ok(Self::WebAuthnAssertion(Decode::decode(dec)?)),
            20 => Ok(Self::WindowOpened(Decode::decode(dec)?)),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// Wire representation of a decoded YUV420p / NV12 video frame returned by
/// the isolated `--media-process`.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcVideoFrame {
    pub pts: f64,
    pub width: u32,
    pub height: u32,
    /// `0 = Yuv420p`, `1 = Nv12`.
    pub format: u8,
    pub planes: [Vec<u8>; 3],
    pub strides: [u32; 3],
}

impl Encode for IpcVideoFrame {
    fn encode(&self, enc: &mut Encoder) {
        enc.put_f64(self.pts);
        enc.put_u32(self.width);
        enc.put_u32(self.height);
        enc.put_u8(self.format);
        for p in &self.planes {
            enc.put_bytes(p);
        }
        for &s in &self.strides {
            enc.put_u32(s);
        }
    }
}

impl Decode for IpcVideoFrame {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            pts: dec.get_f64()?,
            width: dec.get_u32()?,
            height: dec.get_u32()?,
            format: dec.get_u8()?,
            planes: [dec.get_bytes()?, dec.get_bytes()?, dec.get_bytes()?],
            strides: [dec.get_u32()?, dec.get_u32()?, dec.get_u32()?],
        })
    }
}

/// RPC requests sent to the isolated `--media-process` (H.264 / AAC system
/// decoders isolated from both browser and renderer processes).
#[derive(Debug, Clone, PartialEq)]
pub enum MediaRequest {
    Ping,
    Supports { codec: u8 },
    VideoOpen { codec: u8, config: Vec<u8> },
    VideoDecode { decoder_id: u64, data: Vec<u8>, pts: f64, dts: f64, keyframe: bool },
    VideoFinish { decoder_id: u64 },
    VideoClose { decoder_id: u64 },
    AudioOpen { codec: u8, config: Vec<u8> },
    AudioDecode { decoder_id: u64, data: Vec<u8> },
    AudioClose { decoder_id: u64 },
    RunSandboxSelfTest,
    Shutdown,
}

impl Encode for MediaRequest {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Ping => enc.put_u8(0),
            Self::Supports { codec } => { enc.put_u8(1); enc.put_u8(*codec); }
            Self::VideoOpen { codec, config } => { enc.put_u8(2); enc.put_u8(*codec); enc.put_bytes(config); }
            Self::VideoDecode { decoder_id, data, pts, dts, keyframe } => {
                enc.put_u8(3);
                enc.put_u64(*decoder_id);
                enc.put_bytes(data);
                enc.put_f64(*pts);
                enc.put_f64(*dts);
                enc.put_bool(*keyframe);
            }
            Self::VideoFinish { decoder_id } => { enc.put_u8(4); enc.put_u64(*decoder_id); }
            Self::VideoClose { decoder_id } => { enc.put_u8(5); enc.put_u64(*decoder_id); }
            Self::AudioOpen { codec, config } => { enc.put_u8(6); enc.put_u8(*codec); enc.put_bytes(config); }
            Self::AudioDecode { decoder_id, data } => { enc.put_u8(7); enc.put_u64(*decoder_id); enc.put_bytes(data); }
            Self::AudioClose { decoder_id } => { enc.put_u8(8); enc.put_u64(*decoder_id); }
            Self::RunSandboxSelfTest => enc.put_u8(9),
            Self::Shutdown => enc.put_u8(10),
        }
    }
}

impl Decode for MediaRequest {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Ping),
            1 => Ok(Self::Supports { codec: dec.get_u8()? }),
            2 => Ok(Self::VideoOpen { codec: dec.get_u8()?, config: dec.get_bytes()? }),
            3 => Ok(Self::VideoDecode {
                decoder_id: dec.get_u64()?,
                data: dec.get_bytes()?,
                pts: dec.get_f64()?,
                dts: dec.get_f64()?,
                keyframe: dec.get_bool()?,
            }),
            4 => Ok(Self::VideoFinish { decoder_id: dec.get_u64()? }),
            5 => Ok(Self::VideoClose { decoder_id: dec.get_u64()? }),
            6 => Ok(Self::AudioOpen { codec: dec.get_u8()?, config: dec.get_bytes()? }),
            7 => Ok(Self::AudioDecode { decoder_id: dec.get_u64()?, data: dec.get_bytes()? }),
            8 => Ok(Self::AudioClose { decoder_id: dec.get_u64()? }),
            9 => Ok(Self::RunSandboxSelfTest),
            10 => Ok(Self::Shutdown),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

/// RPC responses returned by `--media-process`.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaResponse {
    Ok,
    Ready { pid: u32, sandbox: String, h264: bool, aac: bool },
    Bool(bool),
    Opened(Result<u64, String>),
    VideoFrames(Result<Vec<IpcVideoFrame>, String>),
    AudioOpened(Result<(u64, u32, u16), String>),
    AudioSamples(Result<Vec<f32>, String>),
    SelfTest { ok: bool, detail: String },
}

impl Encode for MediaResponse {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Self::Ok => enc.put_u8(0),
            Self::Ready { pid, sandbox, h264, aac } => {
                enc.put_u8(1);
                enc.put_u32(*pid);
                enc.put_str(sandbox);
                enc.put_bool(*h264);
                enc.put_bool(*aac);
            }
            Self::Bool(b) => { enc.put_u8(2); enc.put_bool(*b); }
            Self::Opened(r) => { enc.put_u8(3); r.encode(enc); }
            Self::VideoFrames(r) => {
                enc.put_u8(4);
                match r {
                    Ok(frames) => { enc.put_u8(0); encode_vec(enc, frames); }
                    Err(e) => { enc.put_u8(1); enc.put_str(e); }
                }
            }
            Self::AudioOpened(r) => {
                enc.put_u8(5);
                match r {
                    Ok((id, sr, ch)) => { enc.put_u8(0); enc.put_u64(*id); enc.put_u32(*sr); enc.put_u16(*ch); }
                    Err(e) => { enc.put_u8(1); enc.put_str(e); }
                }
            }
            Self::AudioSamples(r) => {
                enc.put_u8(6);
                match r {
                    Ok(samples) => { enc.put_u8(0); encode_vec(enc, samples); }
                    Err(e) => { enc.put_u8(1); enc.put_str(e); }
                }
            }
            Self::SelfTest { ok, detail } => {
                enc.put_u8(7);
                enc.put_bool(*ok);
                enc.put_str(detail);
            }
        }
    }
}

impl Decode for MediaResponse {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Ready {
                pid: dec.get_u32()?,
                sandbox: dec.get_str()?,
                h264: dec.get_bool()?,
                aac: dec.get_bool()?,
            }),
            2 => Ok(Self::Bool(dec.get_bool()?)),
            3 => Ok(Self::Opened(Decode::decode(dec)?)),
            4 => match dec.get_u8()? {
                0 => Ok(Self::VideoFrames(Ok(decode_vec(dec)?))),
                1 => Ok(Self::VideoFrames(Err(dec.get_str()?))),
                d => Err(CodecError::InvalidDiscriminant(d)),
            },
            5 => match dec.get_u8()? {
                0 => Ok(Self::AudioOpened(Ok((dec.get_u64()?, dec.get_u32()?, dec.get_u16()?)))),
                1 => Ok(Self::AudioOpened(Err(dec.get_str()?))),
                d => Err(CodecError::InvalidDiscriminant(d)),
            },
            6 => match dec.get_u8()? {
                0 => Ok(Self::AudioSamples(Ok(decode_vec(dec)?))),
                1 => Ok(Self::AudioSamples(Err(dec.get_str()?))),
                d => Err(CodecError::InvalidDiscriminant(d)),
            },
            7 => Ok(Self::SelfTest { ok: dec.get_bool()?, detail: dec.get_str()? }),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_messages_round_trip() {
        let msgs = vec![
            BrowserToRenderer::Init { width_px: 1280, height_px: 800, scale: 2.0, zoom: 1.25, text_only_zoom: true, scripts_enabled: true, session_id: 7 },
            BrowserToRenderer::Resize { width_px: 1024, height_px: 768, scale: 1.5, zoom: 1.4, text_only_zoom: true },
            BrowserToRenderer::Navigate {
                navigation_id: 42,
                url: "https://example.com/a?b=1".into(),
                reload: false,
                hard: true,
                post: Some(("application/x-www-form-urlencoded".into(), b"x=1".to_vec())),
                initiator: Some("https://origin.test/".into()),
            },
            BrowserToRenderer::Key { down: true, key: "Enter".into(), code: "Enter".into(), key_code: 13, repeat: false, text: Some("\r".into()), modifiers: 3 },
            BrowserToRenderer::FullscreenExited,
            BrowserToRenderer::Shutdown,
            BrowserToRenderer::VideoOverlay { enabled: true },
            BrowserToRenderer::DebugInspect { id: 7, kind: "memory".into() },
        ];
        for m in msgs {
            let bytes = m.to_bytes();
            let decoded = BrowserToRenderer::from_bytes(&bytes).unwrap();
            assert_eq!(m, decoded);
        }

        let r2b = RendererToBrowser::FrameReady {
            navigation_id: 9,
            shm_id: 3,
            shm_name: None,
            width: 1024,
            height: 768,
            scroll_y: 120.5,
            doc_height: 4500.0,
            dom_version: 17,
            background_rgb: [255, 250, 240],
        };
        assert_eq!(RendererToBrowser::from_bytes(&r2b.to_bytes()).unwrap(), r2b);
        for r2b in [
            RendererToBrowser::VideoLayers {
                navigation_id: 9,
                layers: vec![VideoLayer { node: 812, rect: [0, -4, 1920, 1080], full: [0.0, -4.5, 1920.0, 1080.25] }],
            },
            RendererToBrowser::VideoFrame {
                navigation_id: 9,
                node: 812,
                shm_id: 40,
                shm_name: Some("Local\\slop-v".into()),
                nv12: true,
                width: 1920,
                height: 1080,
                y_stride: 1920,
                uv_stride: 1920,
            },
            RendererToBrowser::DebugInspectResult {
                id: 7,
                content_type: "application/json; charset=utf-8".into(),
                body: b"{\"rss_bytes\":1234}".to_vec(),
            },
        ] {
            assert_eq!(RendererToBrowser::from_bytes(&r2b.to_bytes()).unwrap(), r2b);
        }

        let req = BrokerRequest::NetFetch(IpcNetRequest {
            method: "POST".into(),
            url: "https://api.example.com/v1".into(),
            headers: vec![("accept".into(), "application/json".into())],
            body: Some(b"{\"ok\":true}".to_vec()),
            cache_mode: 1,
            redirect_mode: 0,
            referrer: Some("https://example.com/".into()),
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 0,
            initiator: None,
            navigation: false,
            destination: 7,
        });
        assert_eq!(BrokerRequest::from_bytes(&req.to_bytes()).unwrap(), req);

        let resp = BrokerResponse::IndexedDbValue(Some((7, vec![("{\"k\":1}".into(), vec![vec![1, 2, 3]]), ("{}".into(), vec![])])));
        assert_eq!(BrokerResponse::from_bytes(&resp.to_bytes()).unwrap(), resp);
        let resp = BrokerResponse::IndexedDbNames(vec![("notes".into(), 3)]);
        assert_eq!(BrokerResponse::from_bytes(&resp.to_bytes()).unwrap(), resp);
        let req = BrokerRequest::IndexedDbPut { origin: "https://a.test".into(), name: "n".into(), json: "{}".into(), buffers: vec![vec![1]], base: u64::MAX, snapshot: true, version: 2 };
        assert_eq!(BrokerRequest::from_bytes(&req.to_bytes()).unwrap(), req);
    }

    #[test]
    fn websocket_protocol_round_trip() {
        let reqs = vec![
            BrokerRequest::WsOpen { url: "wss://echo.test/s".into(), protocols: vec!["chat".into(), "v2".into()], origin: "https://a.test".into() },
            BrokerRequest::WsSend { socket_id: 3, binary: false, data: b"hej".to_vec() },
            BrokerRequest::WsSend { socket_id: 3, binary: true, data: vec![0, 255] },
            BrokerRequest::WsClose { socket_id: 3, code: Some(1000), reason: "bye".into() },
            BrokerRequest::WsClose { socket_id: 3, code: None, reason: String::new() },
            BrokerRequest::WsPoll { socket_id: 3, wait_ms: 1000 },
            BrokerRequest::WsDrop { socket_id: 3 },
        ];
        for r in reqs {
            assert_eq!(BrokerRequest::from_bytes(&r.to_bytes()).unwrap(), r);
        }
        let resps = vec![
            BrokerResponse::WsOpened(Ok((3, "chat".into()))),
            BrokerResponse::WsOpened(Err(IpcNetError::Blocked)),
            BrokerResponse::WsEvents(vec![]),
            BrokerResponse::WsEvents(vec![
                IpcWsEvent::Text("hej".into()),
                IpcWsEvent::Binary(vec![1, 2]),
                IpcWsEvent::Closed { code: 1000, reason: "bye".into(), clean: true },
            ]),
        ];
        for r in resps {
            assert_eq!(BrokerResponse::from_bytes(&r.to_bytes()).unwrap(), r);
        }
    }

    #[test]
    fn oopif_and_media_protocol_round_trip() {
        let b2r = vec![
            BrowserToRenderer::OopifPicture { frame_id: 5, width: 2, height: 1, rgba: vec![1, 2, 3, 255, 4, 5, 6, 255] },
            BrowserToRenderer::OopifMessage { frame_id: 5, json: "\"hi\"".into(), buffers: vec![vec![9, 8]], origin: "https://child.test".into() },
            BrowserToRenderer::OopifNavigateTop { frame_id: 5, url: "https://top.test/".into() },
            BrowserToRenderer::DeliverPostMessage { json: "{\"a\":1}".into(), buffers: vec![], origin: "https://parent.test".into() },
        ];
        for m in b2r {
            assert_eq!(BrowserToRenderer::from_bytes(&m.to_bytes()).unwrap(), m);
        }

        let brs = vec![
            BrokerRequest::OopifSpawn { url: "https://b.test/f".into(), width: 320, height: 240, scripts: true, name: "child".into() },
            BrokerRequest::OopifClick { frame_id: 7, x: 12.5, y: 34.0 },
            BrokerRequest::OopifWheel { frame_id: 7, dy: -60.0 },
            BrokerRequest::OopifKey { frame_id: 7, kind: 0, text: "a".into() },
            BrokerRequest::OopifResize { frame_id: 7, width: 400, height: 300 },
            BrokerRequest::OopifPostMessage { frame_id: 7, json: "1".into(), buffers: vec![vec![7]], source_name: Some("s".into()) },
            BrokerRequest::OopifClose { frame_id: 7 },
            BrokerRequest::MediaRpc(vec![1, 2, 3]),
            BrokerRequest::AudioOpen { rate: 48_000, channels: 2 },
            BrokerRequest::AudioWrite { stream_id: 42, pcm_f32_le: vec![0, 0, 128, 63, 0, 0, 0, 0] },
            BrokerRequest::AudioSetPlaying { stream_id: 42, playing: true },
            BrokerRequest::AudioFlush { stream_id: 42 },
            BrokerRequest::AudioClose { stream_id: 42 },
        ];
        for r in brs {
            assert_eq!(BrokerRequest::from_bytes(&r.to_bytes()).unwrap(), r);
        }

        let bresps = vec![
            BrokerResponse::AudioOpened(Ok((42, 48_000, 2))),
            BrokerResponse::AudioOpened(Err("no audio device".into())),
            BrokerResponse::AudioWritten(Ok((960, 1440))),
            BrokerResponse::AudioWritten(Err("closed".into())),
        ];
        for r in bresps {
            assert_eq!(BrokerResponse::from_bytes(&r.to_bytes()).unwrap(), r);
        }

        let mreqs = vec![
            MediaRequest::Ping,
            MediaRequest::Supports { codec: 0 },
            MediaRequest::VideoOpen { codec: 0, config: vec![1, 66, 0] },
            MediaRequest::VideoDecode { decoder_id: 3, data: vec![0, 0, 1], pts: 1.5, dts: 1.0, keyframe: true },
            MediaRequest::VideoFinish { decoder_id: 3 },
            MediaRequest::VideoClose { decoder_id: 3 },
            MediaRequest::AudioOpen { codec: 1, config: vec![0x12, 0x10] },
            MediaRequest::AudioDecode { decoder_id: 4, data: vec![0xde, 0xad] },
            MediaRequest::AudioClose { decoder_id: 4 },
            MediaRequest::RunSandboxSelfTest,
            MediaRequest::Shutdown,
        ];
        for r in mreqs {
            assert_eq!(MediaRequest::from_bytes(&r.to_bytes()).unwrap(), r);
        }

        let mresps = vec![
            MediaResponse::Ok,
            MediaResponse::Ready { pid: 1234, sandbox: "landlock+seccomp_bpf".into(), h264: true, aac: true },
            MediaResponse::Bool(true),
            MediaResponse::Opened(Ok(9)),
            MediaResponse::VideoFrames(Ok(vec![IpcVideoFrame {
                pts: 0.25,
                width: 4,
                height: 2,
                format: 0,
                planes: [vec![16; 8], vec![128; 2], vec![128; 2]],
                strides: [4, 2, 2],
            }])),
            MediaResponse::AudioOpened(Ok((5, 48000, 2))),
            MediaResponse::AudioSamples(Ok(vec![0.0, -0.5, 0.5])),
            MediaResponse::SelfTest { ok: true, detail: "ok".into() },
        ];
        for r in mresps {
            assert_eq!(MediaResponse::from_bytes(&r.to_bytes()).unwrap(), r);
        }

        let extras_b2r = vec![
            BrowserToRenderer::ScrollBy { dx: 2.0, dy: 24.0, x_css: 88.0, y_css: 76.0, wheel: Some((2.0, 96.0)) },
            BrowserToRenderer::ScrollBy { dx: 0.0, dy: 12.0, x_css: 88.0, y_css: 76.0, wheel: None },
            BrowserToRenderer::Find { query: "SlopKeyword".into(), index: 2 },
            BrowserToRenderer::FilesPicked {
                navigation_id: 9,
                node: 42,
                files: vec![("doc.txt".into(), "text/plain".into(), b"hej".to_vec())],
            },
            BrowserToRenderer::AutofillCredentials {
                navigation_id: 9,
                username: "alice@example.com".into(),
                password: "secret".into(),
                overwrite: false,
            },
            BrowserToRenderer::A11yAction {
                navigation_id: 9,
                dom_node: 17,
                action: A11Y_ACTION_INVOKE,
                value: String::new(),
            },
        ];
        for m in extras_b2r {
            assert_eq!(BrowserToRenderer::from_bytes(&m.to_bytes()).unwrap(), m);
        }

        let extras_r2b = vec![
            RendererToBrowser::Fullscreen { navigation_id: 9, enter: true, video: Some(26) },
            RendererToBrowser::Fullscreen { navigation_id: 9, enter: false, video: None },
            RendererToBrowser::FindResult { navigation_id: 9, total: 5, current: 2 },
            RendererToBrowser::OpenFilePicker { navigation_id: 9, node: 42, multiple: true },
            RendererToBrowser::CredentialsSubmitted {
                navigation_id: 9,
                origin: "https://example.com".into(),
                username: "alice@example.com".into(),
                password: "secret".into(),
            },
            RendererToBrowser::LoginFormDetected {
                navigation_id: 9,
                origin: "https://example.com".into(),
            },
            RendererToBrowser::PageIndexText {
                navigation_id: 9,
                url: "https://example.com/article".into(),
                title: "Article Title".into(),
                text: "Indexed body text for local full-text search.".into(),
            },
            RendererToBrowser::A11yTreeUpdated {
                navigation_id: 9,
                title: "Demo".into(),
                focus_node: Some(17),
                nodes: vec![A11ySnapshotNode {
                    dom_node: 17,
                    parent_dom_node: None,
                    role: 7,
                    heading_level: 0,
                    flags: A11Y_FLAG_FOCUSABLE,
                    x: 10.0,
                    y: 20.0,
                    w: 100.0,
                    h: 32.0,
                    name: "Click me".into(),
                    value: String::new(),
                    description: String::new(),
                }],
            },
        ];
        for m in extras_r2b {
            assert_eq!(RendererToBrowser::from_bytes(&m.to_bytes()).unwrap(), m);
        }
    }

    #[test]
    fn cross_tab_and_oopif_layers_round_trip() {
        let b2r = vec![
            BrowserToRenderer::BroadcastDeliver {
                channel: "auth".into(),
                origin: "https://accounts.google.com".into(),
                json: "{\"token\":1}".into(),
                buffers: vec![vec![1, 2, 3]],
            },
            BrowserToRenderer::WindowMessage {
                source_window_id: 42,
                origin: "https://accounts.google.com".into(),
                target_origin: "https://mail.google.com".into(),
                json: "\"done\"".into(),
                buffers: vec![],
            },
            BrowserToRenderer::WindowClosed { window_id: 42 },
            BrowserToRenderer::SetWindowOpener { opener_window_id: 7 },
        ];
        for m in b2r {
            assert_eq!(BrowserToRenderer::from_bytes(&m.to_bytes()).unwrap(), m);
        }

        let r2b = RendererToBrowser::OopifLayers {
            navigation_id: 3,
            layers: vec![OopifLayer {
                frame_id: 9,
                rect: [10, 20, 300, 200],
                clip: [10, 20, 280, 180],
                css_rect: [5.0, 10.0, 150.0, 100.0],
            }],
        };
        assert_eq!(RendererToBrowser::from_bytes(&r2b.to_bytes()).unwrap(), r2b);

        let reqs = vec![
            BrokerRequest::BroadcastPost {
                channel: "auth".into(),
                json: "{\"ok\":true}".into(),
                buffers: vec![vec![9, 8]],
            },
            BrokerRequest::WindowOpen {
                url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                target: "oauth_popup".into(),
                noopener: false,
                noreferrer: false,
            },
            BrokerRequest::WindowPostMessage {
                target_window_id: 11,
                target_origin: "https://mail.google.com".into(),
                json: "\"hi\"".into(),
                buffers: vec![vec![4]],
            },
            BrokerRequest::WindowClose { window_id: 11 },
            BrokerRequest::WindowFocus { window_id: 11 },
        ];
        for r in reqs {
            assert_eq!(BrokerRequest::from_bytes(&r.to_bytes()).unwrap(), r);
        }

        let resps = vec![
            BrokerResponse::WindowOpened(Ok(11)),
            BrokerResponse::WindowOpened(Err("blocked".into())),
        ];
        for r in resps {
            assert_eq!(BrokerResponse::from_bytes(&r.to_bytes()).unwrap(), r);
        }
    }
}
