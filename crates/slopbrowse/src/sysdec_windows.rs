//! H.264 and AAC through Windows Media Foundation.
//!
//! The decoders are the Media Foundation transforms that come with
//! Windows: the H.264 video decoder MFT (`CLSID_CMSH264DecoderMFT`,
//! msmpeg2vdec.dll) and the AAC decoder MFT (`CLSID_MSAACDecMFT`,
//! msauddecmft.dll). They are created with `CoCreateInstance` and driven
//! by hand through `IMFTransform` (mftransform.h): `ProcessInput` with one
//! compressed sample, then `ProcessOutput` until the transform needs more
//! input. Software decoding only: no Direct3D device manager is given, so
//! the H.264 decoder decodes on the CPU (on several threads) and hands out
//! NV12 pictures in system memory.
//!
//! mfplat.dll is loaded at run time (`LoadLibraryW`), as libavcodec is on
//! Linux: Windows "N" editions without the Media Feature Pack have neither
//! it nor the decoders, and the browser still starts there and answers "no"
//! for `avc1` and `mp4a`.
//!
//! The COM interfaces are declared here with only the methods used typed;
//! the order of every vtable is the one in the Windows SDK headers
//! (mfobjects.h, mftransform.h, 10.0.26100.0).

use slop_media::codec::{AacConfig, AudioDecoder, CodecProvider, ExternalCodec, VideoDecoder, VideoFrame, VideoPixelFormat, VideoSample};
use std::ffi::{c_char, c_void};

type Hresult = i32;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Guid(u32, u16, u16, [u8; 8]);

/// A media subtype GUID: a FOURCC or WAVE format tag, then the fixed base.
const fn subtype(tag: u32) -> Guid {
    Guid(tag, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71])
}

const CLSID_H264_DECODER: Guid = Guid(0x62CE7E72, 0x4C71, 0x4D20, [0xB1, 0x5D, 0x45, 0x28, 0x31, 0xA8, 0x7D, 0x9D]);
const CLSID_AAC_DECODER: Guid = Guid(0x32D186A7, 0x218F, 0x4C75, [0x88, 0x76, 0xDD, 0x77, 0x27, 0x3A, 0x89, 0x99]);
const IID_IMF_TRANSFORM: Guid = Guid(0xBF94C121, 0x5B05, 0x4E6F, [0x80, 0x00, 0xBA, 0x59, 0x89, 0x61, 0x41, 0x4D]);

const MF_MT_MAJOR_TYPE: Guid = Guid(0x48EBA18E, 0xF8C9, 0x4687, [0xBF, 0x11, 0x0A, 0x74, 0xC9, 0xF9, 0x6A, 0x8F]);
const MF_MT_SUBTYPE: Guid = Guid(0xF7E34C9A, 0x42E8, 0x4714, [0xB7, 0x4B, 0xCB, 0x29, 0xD7, 0x2C, 0x35, 0xE5]);
const MF_MT_FRAME_SIZE: Guid = Guid(0x1652C33D, 0xD6B2, 0x4012, [0xB8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xA3, 0x7D]);
const MF_MT_MINIMUM_DISPLAY_APERTURE: Guid = Guid(0xD7388766, 0x18FE, 0x48C6, [0xA1, 0x77, 0xEE, 0x89, 0x48, 0x67, 0xC8, 0xC4]);
const MF_MT_AUDIO_NUM_CHANNELS: Guid = Guid(0x37E48BF5, 0x645E, 0x4C5B, [0x89, 0xDE, 0xAD, 0xA9, 0xE2, 0x9B, 0x69, 0x6A]);
const MF_MT_AUDIO_SAMPLES_PER_SECOND: Guid = Guid(0x5FAEEAE7, 0x0290, 0x4C31, [0x9E, 0x8A, 0xC5, 0x34, 0xF6, 0x8D, 0x9D, 0xBA]);
const MF_MT_AUDIO_BITS_PER_SAMPLE: Guid = Guid(0xF2DEB57F, 0x40FA, 0x4764, [0xAA, 0x33, 0xED, 0x4F, 0x2D, 0x1F, 0xF6, 0x69]);
const MF_MT_AAC_PAYLOAD_TYPE: Guid = Guid(0xBFBABE79, 0x7434, 0x4D1C, [0x94, 0xF0, 0x72, 0xA3, 0xB9, 0xE1, 0x71, 0x88]);
const MF_MT_USER_DATA: Guid = Guid(0xB6BC765F, 0x4C3B, 0x40A4, [0xBD, 0x51, 0x25, 0x35, 0xB6, 0x6F, 0xE0, 0x9D]);
const MF_SAMPLE_CLEAN_POINT: Guid = Guid(0x9CDF01D8, 0xA0F0, 0x43BA, [0xB0, 0x77, 0xEA, 0xA0, 0x6C, 0xBD, 0x72, 0x8A]);

const MEDIA_TYPE_VIDEO: Guid = Guid(0x73646976, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
const MEDIA_TYPE_AUDIO: Guid = Guid(0x73647561, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
/// `MFVideoFormat_H264` (FCC 'H264'), `MFVideoFormat_NV12` (FCC 'NV12').
const FORMAT_H264: Guid = subtype(u32::from_le_bytes(*b"H264"));
const FORMAT_NV12: Guid = subtype(u32::from_le_bytes(*b"NV12"));
/// `MFAudioFormat_AAC` (`WAVE_FORMAT_MPEG_HEAAC`), `_Float`, `_PCM`.
const FORMAT_AAC: Guid = subtype(0x1610);
const FORMAT_FLOAT: Guid = subtype(3);
const FORMAT_PCM: Guid = subtype(1);

/// mferror.h.
const MF_E_NOTACCEPTING: Hresult = 0xC00D36B5_u32 as i32;
const MF_E_TRANSFORM_TYPE_NOT_SET: Hresult = 0xC00D6D60_u32 as i32;
const MF_E_TRANSFORM_STREAM_CHANGE: Hresult = 0xC00D6D61_u32 as i32;
const MF_E_TRANSFORM_NEED_MORE_INPUT: Hresult = 0xC00D6D72_u32 as i32;
/// winerror.h: `CoInitializeEx` on a thread already in another apartment.
const RPC_E_CHANGED_MODE: Hresult = 0x80010106_u32 as i32;

/// `MFT_MESSAGE_TYPE` (mftransform.h).
const MESSAGE_COMMAND_FLUSH: u32 = 0;
const MESSAGE_COMMAND_DRAIN: u32 = 1;
const MESSAGE_BEGIN_STREAMING: u32 = 0x1000_0000;
const MESSAGE_START_OF_STREAM: u32 = 0x1000_0003;
/// `MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`, `_CAN_PROVIDE_SAMPLES`.
const OUTPUT_PROVIDES_SAMPLES: u32 = 0x100;
const OUTPUT_CAN_PROVIDE_SAMPLES: u32 = 0x200;

/// `MF_VERSION` (mfapi.h) and `MFSTARTUP_LITE`: no sockets.
const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_LITE: u32 = 1;
const COINIT_MULTITHREADED: u32 = 0;
const CLSCTX_INPROC_SERVER: u32 = 1;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> Hresult;
    fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, ctx: u32, iid: *const Guid, out: *mut *mut c_void) -> Hresult;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

type This = *mut c_void;

/// `IMFAttributes`, the start of `IMFMediaType` and `IMFSample`.
#[repr(C)]
struct AttributesVtbl {
    base: IUnknownVtbl,
    get_item: usize,
    get_item_type: usize,
    compare_item: usize,
    compare: usize,
    get_uint32: unsafe extern "system" fn(This, *const Guid, *mut u32) -> Hresult,
    get_uint64: unsafe extern "system" fn(This, *const Guid, *mut u64) -> Hresult,
    get_double: usize,
    get_guid: unsafe extern "system" fn(This, *const Guid, *mut Guid) -> Hresult,
    get_string_length: usize,
    get_string: usize,
    get_allocated_string: usize,
    get_blob_size: usize,
    get_blob: unsafe extern "system" fn(This, *const Guid, *mut u8, u32, *mut u32) -> Hresult,
    get_allocated_blob: usize,
    get_unknown: usize,
    set_item: usize,
    delete_item: usize,
    delete_all_items: usize,
    set_uint32: unsafe extern "system" fn(This, *const Guid, u32) -> Hresult,
    set_uint64: unsafe extern "system" fn(This, *const Guid, u64) -> Hresult,
    set_double: usize,
    set_guid: unsafe extern "system" fn(This, *const Guid, *const Guid) -> Hresult,
    set_string: usize,
    set_blob: unsafe extern "system" fn(This, *const Guid, *const u8, u32) -> Hresult,
    set_unknown: usize,
    lock_store: usize,
    unlock_store: usize,
    get_count: usize,
    get_item_by_index: usize,
    copy_all_items: usize,
}

#[repr(C)]
struct SampleVtbl {
    attributes: AttributesVtbl,
    get_sample_flags: usize,
    set_sample_flags: usize,
    get_sample_time: unsafe extern "system" fn(This, *mut i64) -> Hresult,
    set_sample_time: unsafe extern "system" fn(This, i64) -> Hresult,
    get_sample_duration: usize,
    set_sample_duration: usize,
    get_buffer_count: usize,
    get_buffer_by_index: usize,
    convert_to_contiguous_buffer: unsafe extern "system" fn(This, *mut *mut c_void) -> Hresult,
    add_buffer: unsafe extern "system" fn(This, *mut c_void) -> Hresult,
}

#[repr(C)]
struct BufferVtbl {
    base: IUnknownVtbl,
    lock: unsafe extern "system" fn(This, *mut *mut u8, *mut u32, *mut u32) -> Hresult,
    unlock: unsafe extern "system" fn(This) -> Hresult,
    get_current_length: unsafe extern "system" fn(This, *mut u32) -> Hresult,
    set_current_length: unsafe extern "system" fn(This, u32) -> Hresult,
}

#[repr(C)]
struct InputStreamInfo {
    max_latency: i64,
    flags: u32,
    size: u32,
    max_lookahead: u32,
    alignment: u32,
}

#[repr(C)]
struct OutputStreamInfo {
    flags: u32,
    size: u32,
    alignment: u32,
}

/// `MFT_OUTPUT_DATA_BUFFER`.
#[repr(C)]
struct OutputDataBuffer {
    stream_id: u32,
    sample: *mut c_void,
    status: u32,
    events: *mut c_void,
}

#[repr(C)]
struct TransformVtbl {
    base: IUnknownVtbl,
    get_stream_limits: usize,
    get_stream_count: usize,
    get_stream_ids: usize,
    get_input_stream_info: unsafe extern "system" fn(This, u32, *mut InputStreamInfo) -> Hresult,
    get_output_stream_info: unsafe extern "system" fn(This, u32, *mut OutputStreamInfo) -> Hresult,
    get_attributes: usize,
    get_input_stream_attributes: usize,
    get_output_stream_attributes: usize,
    delete_input_stream: usize,
    add_input_streams: usize,
    get_input_available_type: usize,
    get_output_available_type: unsafe extern "system" fn(This, u32, u32, *mut *mut c_void) -> Hresult,
    set_input_type: unsafe extern "system" fn(This, u32, *mut c_void, u32) -> Hresult,
    set_output_type: unsafe extern "system" fn(This, u32, *mut c_void, u32) -> Hresult,
    get_input_current_type: usize,
    get_output_current_type: unsafe extern "system" fn(This, u32, *mut *mut c_void) -> Hresult,
    get_input_status: usize,
    get_output_status: usize,
    set_output_bounds: usize,
    process_event: usize,
    process_message: unsafe extern "system" fn(This, u32, usize) -> Hresult,
    process_input: unsafe extern "system" fn(This, u32, *mut c_void, u32) -> Hresult,
    process_output: unsafe extern "system" fn(This, u32, u32, *mut OutputDataBuffer, *mut u32) -> Hresult,
}

/// An owned COM interface pointer whose vtable starts like `V`.
struct Com<V> {
    ptr: *mut c_void,
    _v: std::marker::PhantomData<V>,
}

// SAFETY: the Media Foundation objects used are registered with
// `ThreadingModel=Both` (or are plain mfplat objects), and every thread
// that calls them joins the multithreaded apartment first (`com_thread`).
// A decoder is used by one thread at a time (`&mut self`).
unsafe impl<V> Send for Com<V> {}

impl<V> Com<V> {
    /// Take ownership of `ptr` (one reference), if it is not null.
    fn new(ptr: *mut c_void) -> Option<Com<V>> {
        (!ptr.is_null()).then_some(Com { ptr, _v: std::marker::PhantomData })
    }

    fn vtbl(&self) -> &V {
        // SAFETY: `ptr` is a live COM object whose vtable begins as `V`.
        unsafe { &**(self.ptr as *const *const V) }
    }
}

impl<V> Drop for Com<V> {
    fn drop(&mut self) {
        // SAFETY: every vtable starts with IUnknown; we own one reference.
        unsafe {
            let unknown = &**(self.ptr as *const *const IUnknownVtbl);
            (unknown.release)(self.ptr);
        }
    }
}

type MediaType = Com<AttributesVtbl>;
type Sample = Com<SampleVtbl>;
type Buffer = Com<BufferVtbl>;
type Transform = Com<TransformVtbl>;

fn check(what: &str, hr: Hresult) -> Result<(), String> {
    if hr < 0 { Err(format!("{what} failed: 0x{:08X}", hr as u32)) } else { Ok(()) }
}

/// Join the multithreaded apartment on this thread, once. A thread that is
/// already single-threaded (`RPC_E_CHANGED_MODE`) still calls the
/// decoders directly: they are free-threaded.
fn com_thread() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    DONE.with(|done| {
        if !done.get() {
            // SAFETY: plain call; the apartment is left joined for the
            // thread's life (no `CoUninitialize`), as decoders made on it
            // may outlive any guard.
            let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) };
            if hr >= 0 || hr == RPC_E_CHANGED_MODE {
                done.set(true);
            }
        }
    });
}

/// The functions of mfplat.dll that are used.
#[derive(Clone, Copy)]
struct Api {
    create_media_type: unsafe extern "system" fn(*mut *mut c_void) -> Hresult,
    create_sample: unsafe extern "system" fn(*mut *mut c_void) -> Hresult,
    create_memory_buffer: unsafe extern "system" fn(u32, *mut *mut c_void) -> Hresult,
}

impl Api {
    fn media_type(&self) -> Result<MediaType, String> {
        let mut p = std::ptr::null_mut();
        // SAFETY: a valid out-pointer.
        check("MFCreateMediaType", unsafe { (self.create_media_type)(&mut p) })?;
        Com::new(p).ok_or_else(|| "MFCreateMediaType gave nothing".into())
    }

    /// A sample holding a copy of `data`.
    fn sample(&self, data: &[u8]) -> Result<Sample, String> {
        let mut p = std::ptr::null_mut();
        // SAFETY: valid out-pointers; the buffer is locked while written,
        // and is at least `data.len()` bytes long.
        unsafe {
            check("MFCreateMemoryBuffer", (self.create_memory_buffer)(data.len().max(1) as u32, &mut p))?;
            let buffer: Buffer = Com::new(p).ok_or("MFCreateMemoryBuffer gave nothing")?;
            let mut at = std::ptr::null_mut();
            check("IMFMediaBuffer::Lock", (buffer.vtbl().lock)(buffer.ptr, &mut at, std::ptr::null_mut(), std::ptr::null_mut()))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            (buffer.vtbl().unlock)(buffer.ptr);
            check("IMFMediaBuffer::SetCurrentLength", (buffer.vtbl().set_current_length)(buffer.ptr, data.len() as u32))?;
            let sample = self.empty_sample()?;
            check("IMFSample::AddBuffer", (sample.vtbl().add_buffer)(sample.ptr, buffer.ptr))?;
            Ok(sample)
        }
    }

    /// A sample with an empty buffer of `size` bytes, for output.
    fn output_sample(&self, size: u32) -> Result<Sample, String> {
        let mut p = std::ptr::null_mut();
        // SAFETY: valid out-pointers.
        unsafe {
            check("MFCreateMemoryBuffer", (self.create_memory_buffer)(size.max(1), &mut p))?;
            let buffer: Buffer = Com::new(p).ok_or("MFCreateMemoryBuffer gave nothing")?;
            let sample = self.empty_sample()?;
            check("IMFSample::AddBuffer", (sample.vtbl().add_buffer)(sample.ptr, buffer.ptr))?;
            Ok(sample)
        }
    }

    fn empty_sample(&self) -> Result<Sample, String> {
        let mut p = std::ptr::null_mut();
        // SAFETY: a valid out-pointer.
        check("MFCreateSample", unsafe { (self.create_sample)(&mut p) })?;
        Com::new(p).ok_or_else(|| "MFCreateSample gave nothing".into())
    }
}

/// Read and write the attributes of a media type or sample.
trait Attributes {
    fn attrs(&self) -> (This, &AttributesVtbl);

    fn set_guid(&self, key: &Guid, value: &Guid) -> Result<(), String> {
        let (this, v) = self.attrs();
        // SAFETY: live object, valid GUID pointers.
        check("IMFAttributes::SetGUID", unsafe { (v.set_guid)(this, key, value) })
    }
    fn set_u32(&self, key: &Guid, value: u32) -> Result<(), String> {
        let (this, v) = self.attrs();
        // SAFETY: as above.
        check("IMFAttributes::SetUINT32", unsafe { (v.set_uint32)(this, key, value) })
    }
    fn set_blob(&self, key: &Guid, value: &[u8]) -> Result<(), String> {
        let (this, v) = self.attrs();
        // SAFETY: as above; the blob is copied.
        check("IMFAttributes::SetBlob", unsafe { (v.set_blob)(this, key, value.as_ptr(), value.len() as u32) })
    }
    fn guid(&self, key: &Guid) -> Option<Guid> {
        let (this, v) = self.attrs();
        let mut out = Guid(0, 0, 0, [0; 8]);
        // SAFETY: as above.
        (unsafe { (v.get_guid)(this, key, &mut out) } >= 0).then_some(out)
    }
    fn u32(&self, key: &Guid) -> Option<u32> {
        let (this, v) = self.attrs();
        let mut out = 0;
        // SAFETY: as above.
        (unsafe { (v.get_uint32)(this, key, &mut out) } >= 0).then_some(out)
    }
    fn u64(&self, key: &Guid) -> Option<u64> {
        let (this, v) = self.attrs();
        let mut out = 0;
        // SAFETY: as above.
        (unsafe { (v.get_uint64)(this, key, &mut out) } >= 0).then_some(out)
    }
    fn blob<const N: usize>(&self, key: &Guid) -> Option<[u8; N]> {
        let (this, v) = self.attrs();
        let mut out = [0u8; N];
        let mut len = 0;
        // SAFETY: as above; the blob is written into `out`, at most N bytes.
        (unsafe { (v.get_blob)(this, key, out.as_mut_ptr(), N as u32, &mut len) } >= 0 && len as usize == N).then_some(out)
    }
}

impl Attributes for MediaType {
    fn attrs(&self) -> (This, &AttributesVtbl) {
        (self.ptr, self.vtbl())
    }
}

impl Attributes for Sample {
    fn attrs(&self) -> (This, &AttributesVtbl) {
        (self.ptr, &self.vtbl().attributes)
    }
}

/// Windows' own decoders.
pub struct MediaFoundation {
    api: Api,
    h264: bool,
    aac: bool,
}

impl MediaFoundation {
    /// Start Media Foundation and see which decoders this machine has.
    pub fn load() -> Option<MediaFoundation> {
        com_thread();
        let name: Vec<u16> = "mfplat.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated name; the module is never unloaded, so
        // the function pointers stay valid. Their signatures are those of
        // mfapi.h.
        let api = unsafe {
            let module = LoadLibraryW(name.as_ptr());
            if module.is_null() {
                return None;
            }
            let get = |name: &[u8]| {
                let p = GetProcAddress(module, name.as_ptr().cast());
                (!p.is_null()).then_some(p)
            };
            let startup: unsafe extern "system" fn(u32, u32) -> Hresult = std::mem::transmute(get(b"MFStartup\0")?);
            if startup(MF_VERSION, MFSTARTUP_LITE) < 0 {
                return None;
            }
            Api {
                create_media_type: std::mem::transmute::<*mut c_void, _>(get(b"MFCreateMediaType\0")?),
                create_sample: std::mem::transmute::<*mut c_void, _>(get(b"MFCreateSample\0")?),
                create_memory_buffer: std::mem::transmute::<*mut c_void, _>(get(b"MFCreateMemoryBuffer\0")?),
            }
        };
        // Opening each decoder once also loads its DLL now, before the
        // media process locks itself down.
        let h264 = Video::open(api, &[]).is_ok();
        let aac = Audio::open(api, &[0x12, 0x10]).is_ok();
        (h264 || aac).then_some(MediaFoundation { api, h264, aac })
    }
}

impl CodecProvider for MediaFoundation {
    fn supports(&self, codec: ExternalCodec) -> bool {
        match codec {
            ExternalCodec::H264 => self.h264,
            ExternalCodec::Aac => self.aac,
        }
    }

    fn video(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn VideoDecoder>, String> {
        if codec != ExternalCodec::H264 || !self.h264 {
            return Err("no Media Foundation H.264 decoder".into());
        }
        com_thread();
        Ok(Box::new(Video::open(self.api, config)?))
    }

    fn audio(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn AudioDecoder>, String> {
        if codec != ExternalCodec::Aac || !self.aac {
            return Err("no Media Foundation AAC decoder".into());
        }
        com_thread();
        Ok(Box::new(Audio::open(self.api, config)?))
    }
}

fn create(clsid: &Guid) -> Result<Transform, String> {
    let mut p = std::ptr::null_mut();
    // SAFETY: valid GUIDs and out-pointer.
    check("CoCreateInstance(decoder MFT)", unsafe { CoCreateInstance(clsid, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_IMF_TRANSFORM, &mut p) })?;
    Com::new(p).ok_or_else(|| "CoCreateInstance gave nothing".into())
}

/// Seconds to Media Foundation's 100-ns units and back.
fn hns(seconds: f64) -> i64 {
    (seconds * 1e7).round() as i64
}

/// Shared driving of a decoder transform: input in, output out.
struct Mft {
    transform: Transform,
    api: Api,
}

impl Mft {
    fn message(&self, message: u32) -> Result<(), String> {
        // SAFETY: a live transform.
        check("IMFTransform::ProcessMessage", unsafe { (self.transform.vtbl().process_message)(self.transform.ptr, message, 0) })
    }

    fn set_input(&self, media_type: &MediaType) -> Result<(), String> {
        // SAFETY: a live transform and media type.
        check("IMFTransform::SetInputType", unsafe { (self.transform.vtbl().set_input_type)(self.transform.ptr, 0, media_type.ptr, 0) })
    }

    /// Choose the first output type the decoder offers that `want` accepts,
    /// and return it as set.
    fn choose_output(&self, want: impl Fn(&MediaType) -> bool) -> Result<MediaType, String> {
        let t = &self.transform;
        for i in 0.. {
            let mut p = std::ptr::null_mut();
            // SAFETY: a live transform and a valid out-pointer.
            let hr = unsafe { (t.vtbl().get_output_available_type)(t.ptr, 0, i, &mut p) };
            if hr < 0 {
                return Err(format!("no suitable output type (0x{:08X})", hr as u32));
            }
            let Some(offered) = MediaType::new(p) else { continue };
            if want(&offered) {
                // SAFETY: as above.
                check("IMFTransform::SetOutputType", unsafe { (t.vtbl().set_output_type)(t.ptr, 0, offered.ptr, 0) })?;
                let mut p = std::ptr::null_mut();
                // SAFETY: as above.
                check("IMFTransform::GetOutputCurrentType", unsafe { (t.vtbl().get_output_current_type)(t.ptr, 0, &mut p) })?;
                return MediaType::new(p).ok_or_else(|| "no current output type".into());
            }
        }
        unreachable!()
    }

    /// Give one sample. False when the decoder will not take it until its
    /// output has been taken.
    fn input(&self, sample: &Sample) -> Result<bool, String> {
        // SAFETY: a live transform and sample.
        let hr = unsafe { (self.transform.vtbl().process_input)(self.transform.ptr, 0, sample.ptr, 0) };
        if hr == MF_E_NOTACCEPTING {
            return Ok(false);
        }
        check("IMFTransform::ProcessInput", hr)?;
        Ok(true)
    }

    /// Take one output. `Ok(None)` when the decoder needs more input;
    /// `Ok(Some(None))` when the output type must be chosen again (a
    /// stream change).
    fn output(&self) -> Result<Option<Option<Sample>>, String> {
        let t = &self.transform;
        let mut info = OutputStreamInfo { flags: 0, size: 0, alignment: 0 };
        // SAFETY: a live transform and a valid out-pointer.
        check("IMFTransform::GetOutputStreamInfo", unsafe { (t.vtbl().get_output_stream_info)(t.ptr, 0, &mut info) })?;
        let ours = if info.flags & (OUTPUT_PROVIDES_SAMPLES | OUTPUT_CAN_PROVIDE_SAMPLES) == 0 { Some(self.api.output_sample(info.size)?) } else { None };
        let mut buffer = OutputDataBuffer { stream_id: 0, sample: ours.as_ref().map_or(std::ptr::null_mut(), |s| s.ptr), status: 0, events: std::ptr::null_mut() };
        let mut status = 0;
        // SAFETY: as above; `buffer` lives through the call.
        let hr = unsafe { (t.vtbl().process_output)(t.ptr, 0, 1, &mut buffer, &mut status) };
        if !buffer.events.is_null() {
            // An IMFCollection of events we do not read.
            drop(Com::<IUnknownVtbl>::new(buffer.events));
        }
        // A sample the decoder made is ours to release.
        let theirs = if ours.is_none() { Sample::new(buffer.sample) } else { None };
        match hr {
            MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            MF_E_TRANSFORM_STREAM_CHANGE | MF_E_TRANSFORM_TYPE_NOT_SET => Ok(Some(None)),
            hr => {
                check("IMFTransform::ProcessOutput", hr)?;
                Ok(Some(ours.or(theirs)))
            }
        }
    }
}

/// Lock a sample's data as one buffer and hand it to `f`.
fn with_data<T>(sample: &Sample, f: impl FnOnce(&[u8]) -> T) -> Result<T, String> {
    let mut p = std::ptr::null_mut();
    // SAFETY: a live sample; the buffer is locked while read.
    unsafe {
        check("IMFSample::ConvertToContiguousBuffer", (sample.vtbl().convert_to_contiguous_buffer)(sample.ptr, &mut p))?;
        let buffer: Buffer = Com::new(p).ok_or("no buffer")?;
        let (mut at, mut len) = (std::ptr::null_mut(), 0u32);
        check("IMFMediaBuffer::Lock", (buffer.vtbl().lock)(buffer.ptr, &mut at, std::ptr::null_mut(), &mut len))?;
        let mut current = len;
        (buffer.vtbl().get_current_length)(buffer.ptr, &mut current);
        let out = f(std::slice::from_raw_parts(at, current.min(len) as usize));
        (buffer.vtbl().unlock)(buffer.ptr);
        Ok(out)
    }
}

/// The parameter sets of an `AVCDecoderConfigurationRecord` (ISO/IEC
/// 14496-15 5.3.3.1) as an Annex B byte stream, and the size of the NAL
/// unit length fields of the samples.
fn avcc_to_annex_b(config: &[u8]) -> Option<(Vec<u8>, usize)> {
    let length_size = usize::from(*config.get(4)? & 3) + 1;
    let mut out = Vec::new();
    let mut at = 5;
    for mask in [0x1f, 0xff] {
        let count = usize::from(*config.get(at)? & mask);
        at += 1;
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes([*config.get(at)?, *config.get(at + 1)?]));
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(config.get(at + 2..at + 2 + len)?);
            at += 2 + len;
        }
    }
    Some((out, length_size))
}

/// Length-prefixed NAL units (MP4) to an Annex B byte stream.
fn nal_units_to_annex_b(data: &[u8], length_size: usize, out: &mut Vec<u8>) -> Result<(), String> {
    let mut at = 0;
    while at < data.len() {
        let field = data.get(at..at + length_size).ok_or("truncated NAL unit length")?;
        let len = field.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
        at += length_size;
        let nal = data.get(at..at + len).ok_or("truncated NAL unit")?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        at += len;
    }
    Ok(())
}

/// The layout of the decoder's NV12 pictures.
#[derive(Clone, Copy)]
struct Picture {
    /// Coded size (rows of the luma plane in the buffer).
    coded_height: usize,
    /// Visible area.
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

struct Video {
    mft: Mft,
    /// SPS and PPS in Annex B, put before every key frame.
    header: Vec<u8>,
    length_size: usize,
    picture: Option<Picture>,
}

impl Video {
    fn open(api: Api, config: &[u8]) -> Result<Video, String> {
        let (header, length_size) = if config.is_empty() { (Vec::new(), 4) } else { avcc_to_annex_b(config).ok_or("avcC record not understood")? };
        let mft = Mft { transform: create(&CLSID_H264_DECODER)?, api };
        let input = api.media_type()?;
        input.set_guid(&MF_MT_MAJOR_TYPE, &MEDIA_TYPE_VIDEO)?;
        input.set_guid(&MF_MT_SUBTYPE, &FORMAT_H264)?;
        mft.set_input(&input)?;
        let mut video = Video { mft, header, length_size, picture: None };
        // The decoder may not offer output before it has seen the stream;
        // then the type is chosen at its first stream change.
        let _ = video.choose_output();
        video.mft.message(MESSAGE_BEGIN_STREAMING)?;
        video.mft.message(MESSAGE_START_OF_STREAM)?;
        Ok(video)
    }

    fn choose_output(&mut self) -> Result<(), String> {
        let current = self.mft.choose_output(|t| t.guid(&MF_MT_SUBTYPE) == Some(FORMAT_NV12))?;
        let size = current.u64(&MF_MT_FRAME_SIZE).ok_or("no frame size")?;
        let (coded_width, coded_height) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
        // MFVideoArea: OffsetX and OffsetY (MFOffset: fract u16, value i16),
        // then the size (two LONGs).
        let area = current.blob::<16>(&MF_MT_MINIMUM_DISPLAY_APERTURE).map(|b| {
            let int = |at: usize| i16::from_le_bytes([b[at + 2], b[at + 3]]).max(0) as usize;
            let long = |at: usize| i32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]).max(0) as usize;
            (int(0), int(4), long(8), long(12))
        });
        let (x, y, width, height) = match area {
            Some((x, y, w, h)) if w > 0 && h > 0 && x + w <= coded_width && y + h <= coded_height => (x & !1, y & !1, w, h),
            _ => (0, 0, coded_width, coded_height),
        };
        self.picture = Some(Picture { coded_height, x, y, width, height });
        Ok(())
    }

    fn frame(&self, sample: &Sample, fallback_pts: f64) -> Result<VideoFrame, String> {
        let p = self.picture.ok_or("picture taken before its format was known")?;
        let mut time = 0i64;
        // SAFETY: a live sample and a valid out-pointer.
        let pts = if unsafe { (sample.vtbl().get_sample_time)(sample.ptr, &mut time) } >= 0 { time as f64 / 1e7 } else { fallback_pts };
        with_data(sample, |data| {
            // NV12: the luma plane (stride x coded height), then the
            // interleaved chroma plane (stride x coded height / 2).
            let stride = data.len() * 2 / (3 * p.coded_height.max(1));
            if stride < p.x + p.width || p.height == 0 {
                return Err(format!("NV12 buffer of {} bytes does not hold a {}x{} picture", data.len(), p.width, p.height));
            }
            let (cw, ch) = (p.width.div_ceil(2), p.height.div_ceil(2));
            let y_start = p.y * stride + p.x;
            let uv_start = stride * p.coded_height + (p.y / 2) * stride + p.x;
            let y = data.get(y_start..y_start + stride * (p.height - 1) + p.width).ok_or("luma plane cut short")?;
            let uv = data.get(uv_start..uv_start + stride * (ch - 1) + cw * 2).ok_or("chroma plane cut short")?;
            Ok(VideoFrame { pts, width: p.width, height: p.height, format: VideoPixelFormat::Nv12, planes: [y.to_vec(), uv.to_vec(), Vec::new()], strides: [stride, stride, 0] })
        })?
    }

    /// Take every picture the decoder has ready.
    fn drain(&mut self, fallback_pts: f64, out: &mut Vec<VideoFrame>) -> Result<(), String> {
        loop {
            match self.mft.output()? {
                None => return Ok(()),
                Some(None) => self.choose_output()?,
                Some(Some(sample)) => out.push(self.frame(&sample, fallback_pts)?),
            }
        }
    }
}

impl VideoDecoder for Video {
    fn decode(&mut self, sample: VideoSample<'_>) -> Result<Vec<VideoFrame>, String> {
        com_thread();
        let mut stream = Vec::with_capacity(sample.data.len() + self.header.len() + 16);
        if sample.keyframe {
            stream.extend_from_slice(&self.header);
        }
        nal_units_to_annex_b(sample.data, self.length_size, &mut stream)?;
        let input = self.mft.api.sample(&stream)?;
        // SAFETY: a live sample.
        unsafe { (input.vtbl().set_sample_time)(input.ptr, hns(sample.pts)) };
        if sample.keyframe {
            input.set_u32(&MF_SAMPLE_CLEAN_POINT, 1)?;
        }
        let mut out = Vec::new();
        if !self.mft.input(&input)? {
            self.drain(sample.pts, &mut out)?;
            if !self.mft.input(&input)? {
                return Err("the H.264 decoder takes no input".into());
            }
        }
        self.drain(sample.pts, &mut out)?;
        Ok(out)
    }

    fn finish(&mut self) -> Vec<VideoFrame> {
        com_thread();
        let mut out = Vec::new();
        if self.mft.message(MESSAGE_COMMAND_DRAIN).is_ok() {
            let _ = self.drain(0.0, &mut out);
        }
        // Ready for a new stream (the next group of pictures, or a seek).
        let _ = self.mft.message(MESSAGE_COMMAND_FLUSH);
        let _ = self.mft.message(MESSAGE_START_OF_STREAM);
        out
    }
}

struct Audio {
    mft: Mft,
    /// What the configuration promised, and so what `decode` returns.
    rate: u32,
    channels: u16,
    /// What the decoder outputs: rate, channels, float (else 16-bit).
    output: Option<(u32, usize, bool)>,
    /// Running time of the input, in 100-ns units.
    time: i64,
}

impl Audio {
    fn open(api: Api, config: &[u8]) -> Result<Audio, String> {
        let wanted = AacConfig::parse(config).ok_or("AudioSpecificConfig not understood")?;
        let normalized = AacConfig::strip_same_rate_sbr(config);
        let config = normalized.as_deref().unwrap_or(config);
        // The core coder's rate and channel configuration: the first
        // fields of the AudioSpecificConfig (ISO/IEC 14496-3 1.6.2.1).
        let (core_rate, core_channels) = core_format(config).ok_or("AudioSpecificConfig not understood")?;
        let mft = Mft { transform: create(&CLSID_AAC_DECODER)?, api };
        let input = api.media_type()?;
        input.set_guid(&MF_MT_MAJOR_TYPE, &MEDIA_TYPE_AUDIO)?;
        input.set_guid(&MF_MT_SUBTYPE, &FORMAT_AAC)?;
        input.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, core_rate)?;
        input.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, core_channels)?;
        input.set_u32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        // Raw access units (no ADTS headers).
        input.set_u32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        // The part of HEAACWAVEINFO after its WAVEFORMATEX (payload type 0,
        // profile 0xFE "unknown", the rest zero), then the
        // AudioSpecificConfig (MF_MT_USER_DATA for MFAudioFormat_AAC).
        let mut user_data = vec![0, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        user_data.extend_from_slice(config);
        input.set_blob(&MF_MT_USER_DATA, &user_data)?;
        mft.set_input(&input)?;
        let mut audio = Audio { mft, rate: wanted.sample_rate, channels: wanted.channels, output: None, time: 0 };
        audio.choose_output()?;
        audio.mft.message(MESSAGE_BEGIN_STREAMING)?;
        audio.mft.message(MESSAGE_START_OF_STREAM)?;
        Ok(audio)
    }

    fn choose_output(&mut self) -> Result<(), String> {
        let float = self.mft.choose_output(|t| t.guid(&MF_MT_SUBTYPE) == Some(FORMAT_FLOAT));
        let (current, is_float) = match float {
            Ok(t) => (t, true),
            Err(_) => (self.mft.choose_output(|t| t.guid(&MF_MT_SUBTYPE) == Some(FORMAT_PCM) && t.u32(&MF_MT_AUDIO_BITS_PER_SAMPLE) == Some(16))?, false),
        };
        let rate = current.u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).filter(|r| *r > 0).unwrap_or(self.rate);
        let channels = current.u32(&MF_MT_AUDIO_NUM_CHANNELS).filter(|c| *c > 0).map_or(usize::from(self.channels), |c| c as usize);
        self.output = Some((rate, channels, is_float));
        Ok(())
    }

    /// Interleaved samples from the decoder, as `f32`.
    fn take(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        loop {
            match self.mft.output()? {
                None => return Ok(()),
                Some(None) => self.choose_output()?,
                Some(Some(sample)) => {
                    let float = self.output.is_none_or(|o| o.2);
                    with_data(&sample, |data| {
                        if float {
                            out.extend(data.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                        } else {
                            out.extend(data.chunks_exact(2).map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0));
                        }
                    })?;
                }
            }
        }
    }
}

/// The core sampling rate and channel configuration of an
/// AudioSpecificConfig.
fn core_format(config: &[u8]) -> Option<(u32, u32)> {
    const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];
    let bits = config.iter().take(8).fold(0u64, |v, b| (v << 8) | u64::from(*b)) << (8 * (8 - config.len().min(8)));
    let mut at = 0;
    let mut read = |n: u32| {
        let v = (bits >> (64 - at - n)) & ((1 << n) - 1);
        at += n;
        v as u32
    };
    if read(5) == 31 {
        read(6);
    }
    let rate = match read(4) {
        15 => read(24),
        i => *RATES.get(i as usize)?,
    };
    let channels = match read(4) {
        0 => 2,
        7 => 8,
        c => c,
    };
    (rate > 0).then_some((rate, channels))
}

impl AudioDecoder for Audio {
    fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>, String> {
        com_thread();
        let input = self.mft.api.sample(data)?;
        // SAFETY: a live sample.
        unsafe { (input.vtbl().set_sample_time)(input.ptr, self.time) };
        // An AAC frame is 1024 samples (2048 with SBR), at the core rate.
        self.time += hns(1024.0 / f64::from(self.rate.max(1)));
        let mut interleaved = Vec::new();
        if !self.mft.input(&input)? {
            self.take(&mut interleaved)?;
            if !self.mft.input(&input)? {
                return Err("the AAC decoder takes no input".into());
            }
        }
        self.take(&mut interleaved)?;
        let (rate, channels, _) = self.output.unwrap_or((self.rate, usize::from(self.channels), true));
        Ok(convert(&interleaved, rate, channels, self.rate, usize::from(self.channels)))
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }
}

/// Interleaved sound at `rate` with `channels` to the rate and channel
/// count promised: channels missing take the first one's samples; a rate
/// twice the promised one keeps every other sample; other rates are
/// interpolated linearly.
fn convert(data: &[f32], rate: u32, channels: usize, want_rate: u32, want_channels: usize) -> Vec<f32> {
    let channels = channels.max(1);
    let frames = data.len() / channels;
    if frames == 0 {
        return Vec::new();
    }
    let at = |i: usize, c: usize| data[i * channels + if c < channels { c } else { 0 }];
    let mut out = Vec::new();
    if rate == want_rate || rate == 0 || want_rate == 0 {
        out.reserve(frames * want_channels);
        for i in 0..frames {
            out.extend((0..want_channels).map(|c| at(i, c)));
        }
    } else if rate == want_rate * 2 {
        for i in (0..frames).step_by(2) {
            out.extend((0..want_channels).map(|c| at(i, c)));
        }
    } else {
        let n = (frames as u64 * u64::from(want_rate) / u64::from(rate)) as usize;
        let step = f64::from(rate) / f64::from(want_rate);
        for j in 0..n {
            let pos = j as f64 * step;
            let (i, f) = (pos as usize, (pos.fract()) as f32);
            let next = (i + 1).min(frames - 1);
            out.extend((0..want_channels).map(|c| at(i, c) * (1.0 - f) + at(next, c) * f));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_becomes_annex_b() {
        // Version 1, profile/compat/level, 4-byte lengths, one SPS of 3
        // bytes, one PPS of 2.
        let config = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb, 1, 0, 2, 0x68, 0xcc];
        let (header, length_size) = avcc_to_annex_b(&config).unwrap();
        assert_eq!(length_size, 4);
        assert_eq!(header, [0, 0, 0, 1, 0x67, 0xaa, 0xbb, 0, 0, 0, 1, 0x68, 0xcc]);
        let mut out = Vec::new();
        nal_units_to_annex_b(&[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x06], 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x06]);
        assert!(nal_units_to_annex_b(&[0, 0, 0, 9, 1], 4, &mut out).is_err());
    }

    #[test]
    fn core_format_of_audio_specific_configs() {
        assert_eq!(core_format(&[0x12, 0x10]), Some((44_100, 2)));
        assert_eq!(core_format(&[0x11, 0xB0]), Some((48_000, 6)));
        // Explicit SBR: core 24 kHz stereo.
        assert_eq!(core_format(&[0x2B, 0x11, 0x88]), Some((24_000, 2)));
    }

    #[test]
    fn sound_is_converted_to_the_promised_format() {
        // Mono at twice the rate to stereo.
        assert_eq!(convert(&[1.0, 2.0, 3.0, 4.0], 96_000, 1, 48_000, 2), [1.0, 1.0, 3.0, 3.0]);
        // Half the rate: interpolated.
        assert_eq!(convert(&[0.0, 1.0], 24_000, 1, 48_000, 1), [0.0, 0.5, 1.0, 1.0]);
    }
}
