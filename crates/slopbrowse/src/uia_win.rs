//! Native Windows UI Automation (UIA) server-side accessibility provider,
//! written directly against Win32/COM with zero external crate dependencies.
//!
//! Subclasses the browser `HWND` to handle `WM_GETOBJECT` (`UiaRootObjectId`),
//! returning a COM provider implementing `IRawElementProviderSimple`,
//! `IRawElementProviderFragment`, `IRawElementProviderFragmentRoot`,
//! `IInvokeProvider`, `IValueProvider`, `IToggleProvider`, and
//! `ISelectionItemProvider`. This exposes both browser chrome and out-of-process
//! web documents to Windows Narrator, NVDA, JAWS, and standard UIA clients.

#![cfg(windows)]
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use crate::a11y::{A11yAction, A11yRole, A11yTree, ID_DOCUMENT, ID_WINDOW};
use crate::UserEvent;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::offset_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use winit::event_loop::EventLoopProxy;

type HRESULT = i32;
type LRESULT = isize;
type WPARAM = usize;
type LPARAM = isize;
type HWND = isize;
type BOOL = i32;
type WNDPROC = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

const S_OK: HRESULT = 0;
const E_NOINTERFACE: HRESULT = 0x80004002u32 as i32;
const E_POINTER: HRESULT = 0x80004003u32 as i32;
const E_INVALIDARG: HRESULT = 0x80070057u32 as i32;

const WM_GETOBJECT: u32 = 0x003D;
const GWLP_WNDPROC: i32 = -4;
const UIA_ROOT_OBJECT_ID: i32 = -25;
const UIA_APPEND_RUNTIME_ID: i32 = 3;

const PROVIDER_OPTIONS_SERVER_SIDE: i32 = 0x0000_0002;
const PROVIDER_OPTIONS_USE_COM_THREADING: i32 = 0x0000_0020;

// UIA Pattern IDs
const UIA_INVOKE_PATTERN_ID: i32 = 10000;
const UIA_VALUE_PATTERN_ID: i32 = 10002;
const UIA_SELECTION_ITEM_PATTERN_ID: i32 = 10010;
const UIA_TOGGLE_PATTERN_ID: i32 = 10015;

// UIA Property IDs
const UIA_CONTROL_TYPE_PROPERTY_ID: i32 = 30003;
const UIA_LOCALIZED_CONTROL_TYPE_PROPERTY_ID: i32 = 30004;
const UIA_NAME_PROPERTY_ID: i32 = 30005;
const UIA_HAS_KEYBOARD_FOCUS_PROPERTY_ID: i32 = 30008;
const UIA_IS_KEYBOARD_FOCUSABLE_PROPERTY_ID: i32 = 30009;
const UIA_IS_ENABLED_PROPERTY_ID: i32 = 30010;
const UIA_AUTOMATION_ID_PROPERTY_ID: i32 = 30011;
const UIA_CLASS_NAME_PROPERTY_ID: i32 = 30012;
const UIA_IS_CONTROL_ELEMENT_PROPERTY_ID: i32 = 30016;
const UIA_IS_CONTENT_ELEMENT_PROPERTY_ID: i32 = 30017;
const UIA_IS_PASSWORD_PROPERTY_ID: i32 = 30019;
const UIA_FULL_DESCRIPTION_PROPERTY_ID: i32 = 30159;
const UIA_HEADING_LEVEL_PROPERTY_ID: i32 = 30173;

// UIA ControlType IDs
const UIA_BUTTON_CONTROL_TYPE_ID: i32 = 50000;
const UIA_CHECKBOX_CONTROL_TYPE_ID: i32 = 50002;
const UIA_COMBOBOX_CONTROL_TYPE_ID: i32 = 50003;
const UIA_EDIT_CONTROL_TYPE_ID: i32 = 50004;
const UIA_HYPERLINK_CONTROL_TYPE_ID: i32 = 50005;
const UIA_IMAGE_CONTROL_TYPE_ID: i32 = 50006;
const UIA_LISTITEM_CONTROL_TYPE_ID: i32 = 50007;
const UIA_LIST_CONTROL_TYPE_ID: i32 = 50008;
const UIA_RADIOBUTTON_CONTROL_TYPE_ID: i32 = 50013;
const UIA_SLIDER_CONTROL_TYPE_ID: i32 = 50015;
const UIA_SPINNER_CONTROL_TYPE_ID: i32 = 50016;
const UIA_TAB_CONTROL_TYPE_ID: i32 = 50018;
const UIA_TABITEM_CONTROL_TYPE_ID: i32 = 50019;
const UIA_TEXT_CONTROL_TYPE_ID: i32 = 50020;
const UIA_TOOLBAR_CONTROL_TYPE_ID: i32 = 50021;
const UIA_GROUP_CONTROL_TYPE_ID: i32 = 50026;
const UIA_DATAITEM_CONTROL_TYPE_ID: i32 = 50029;
const UIA_DOCUMENT_CONTROL_TYPE_ID: i32 = 50030;
const UIA_WINDOW_CONTROL_TYPE_ID: i32 = 50032;
const UIA_TABLE_CONTROL_TYPE_ID: i32 = 50036;
const UIA_SEPARATOR_CONTROL_TYPE_ID: i32 = 50038;

// UIA HeadingLevel IDs
const HEADING_LEVEL_NONE: i32 = 80050;
const HEADING_LEVEL_1: i32 = 80051;

// UIA Event IDs & StructureChangeType
const UIA_AUTOMATION_FOCUS_CHANGED_EVENT_ID: i32 = 20005;
const STRUCTURE_CHANGE_TYPE_CHILDREN_INVALIDATED: i32 = 4;

// NavigateDirection
const NAV_PARENT: i32 = 0;
const NAV_NEXT_SIBLING: i32 = 1;
const NAV_PREVIOUS_SIBLING: i32 = 2;
const NAV_FIRST_CHILD: i32 = 3;
const NAV_LAST_CHILD: i32 = 4;

// VARIANT types
const VT_EMPTY: u16 = 0;
const VT_I4: u16 = 3;
const VT_BSTR: u16 = 8;
const VT_BOOL: u16 = 11;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IRAW_ELEMENT_PROVIDER_SIMPLE: GUID = GUID {
    data1: 0xd6dd68d1,
    data2: 0x86fd,
    data3: 0x4332,
    data4: [0x86, 0x66, 0x9a, 0xbe, 0xde, 0xa2, 0xd2, 0x4c],
};
const IID_IRAW_ELEMENT_PROVIDER_FRAGMENT: GUID = GUID {
    data1: 0xf7063da8,
    data2: 0x8359,
    data3: 0x439c,
    data4: [0x92, 0x97, 0xbb, 0xc5, 0x29, 0x9a, 0x7d, 0x87],
};
const IID_IRAW_ELEMENT_PROVIDER_FRAGMENT_ROOT: GUID = GUID {
    data1: 0x620ce2a5,
    data2: 0xab8f,
    data3: 0x40a9,
    data4: [0x86, 0xcb, 0xde, 0x3c, 0x75, 0x59, 0x9b, 0x58],
};
const IID_IINVOKE_PROVIDER: GUID = GUID {
    data1: 0x54fcb24b,
    data2: 0xe18e,
    data3: 0x47a2,
    data4: [0xb4, 0xd3, 0xec, 0xcb, 0xe7, 0x75, 0x99, 0xa2],
};
const IID_IVALUE_PROVIDER: GUID = GUID {
    data1: 0xc7935180,
    data2: 0x6fb3,
    data3: 0x4201,
    data4: [0xb1, 0x74, 0x7d, 0xf7, 0x3a, 0xdb, 0xf6, 0x4a],
};
const IID_ITOGGLE_PROVIDER: GUID = GUID {
    data1: 0x56d00bd0,
    data2: 0xc4f4,
    data3: 0x433c,
    data4: [0xa8, 0x36, 0x1a, 0x52, 0xa5, 0x7e, 0x08, 0x92],
};
const IID_ISELECTION_ITEM_PROVIDER: GUID = GUID {
    data1: 0x2acad808,
    data2: 0xb2d4,
    data3: 0x452d,
    data4: [0xa4, 0x07, 0x91, 0xff, 0x1a, 0xd1, 0x67, 0xb2],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UiaRect {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

/// 24-byte x64 `VARIANT` layout.
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    data: [u64; 2],
}

impl Variant {
    fn empty() -> Self {
        Self { vt: VT_EMPTY, w_reserved1: 0, w_reserved2: 0, w_reserved3: 0, data: [0, 0] }
    }
    fn from_i32(v: i32) -> Self {
        Self { vt: VT_I4, w_reserved1: 0, w_reserved2: 0, w_reserved3: 0, data: [v as u32 as u64, 0] }
    }
    fn from_bool(v: bool) -> Self {
        let vb: u16 = if v { 0xFFFF } else { 0 };
        Self { vt: VT_BOOL, w_reserved1: 0, w_reserved2: 0, w_reserved3: 0, data: [vb as u64, 0] }
    }
    fn from_str(s: &str) -> Self {
        let bstr = alloc_bstr(s);
        if bstr.is_null() {
            Self::empty()
        } else {
            Self { vt: VT_BSTR, w_reserved1: 0, w_reserved2: 0, w_reserved3: 0, data: [bstr as u64, 0] }
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SetWindowLongPtrW(hwnd: HWND, index: i32, new_long: isize) -> isize;
    fn CallWindowProcW(prev: WNDPROC, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    fn ClientToScreen(hwnd: HWND, point: *mut POINT) -> BOOL;
    fn GetWindowRect(hwnd: HWND, rect: *mut RECT) -> BOOL;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SysAllocStringLen(str_in: *const u16, ui: u32) -> *mut u16;
    fn SafeArrayCreateVector(vt: u16, l_lbound: i32, c_elements: u32) -> *mut c_void;
    fn SafeArrayPutElement(psa: *mut c_void, rg_indices: *const i32, pv: *const c_void) -> HRESULT;
}

fn alloc_bstr(s: &str) -> *mut u16 {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    unsafe { SysAllocStringLen(utf16.as_ptr(), utf16.len() as u32) }
}

unsafe fn read_bstr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 65_536 && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

type FnUiaReturnRawElementProvider = unsafe extern "system" fn(HWND, WPARAM, LPARAM, *mut c_void) -> LRESULT;
type FnUiaHostProviderFromHwnd = unsafe extern "system" fn(HWND, *mut *mut c_void) -> HRESULT;
type FnUiaRaiseAutomationEvent = unsafe extern "system" fn(*mut c_void, i32) -> HRESULT;
type FnUiaRaiseStructureChangedEvent = unsafe extern "system" fn(*mut c_void, i32, *const i32, i32) -> HRESULT;
type FnUiaClientsAreListening = unsafe extern "system" fn() -> BOOL;

struct UiaDll {
    return_raw_element_provider: FnUiaReturnRawElementProvider,
    host_provider_from_hwnd: FnUiaHostProviderFromHwnd,
    raise_automation_event: FnUiaRaiseAutomationEvent,
    raise_structure_changed_event: FnUiaRaiseStructureChangedEvent,
    clients_are_listening: FnUiaClientsAreListening,
}

unsafe impl Send for UiaDll {}
unsafe impl Sync for UiaDll {}

fn uia_dll() -> Option<&'static UiaDll> {
    static DLL: OnceLock<Option<UiaDll>> = OnceLock::new();
    DLL.get_or_init(|| {
        let wide: Vec<u16> = "uiautomationcore.dll\0".encode_utf16().collect();
        let h = unsafe { LoadLibraryW(wide.as_ptr()) };
        if h.is_null() {
            return None;
        }
        unsafe {
            let p1 = GetProcAddress(h, c"UiaReturnRawElementProvider".as_ptr());
            let p2 = GetProcAddress(h, c"UiaHostProviderFromHwnd".as_ptr());
            let p3 = GetProcAddress(h, c"UiaRaiseAutomationEvent".as_ptr());
            let p4 = GetProcAddress(h, c"UiaRaiseStructureChangedEvent".as_ptr());
            let p5 = GetProcAddress(h, c"UiaClientsAreListening".as_ptr());
            if p1.is_null() || p2.is_null() || p3.is_null() || p4.is_null() || p5.is_null() {
                return None;
            }
            Some(UiaDll {
                return_raw_element_provider: std::mem::transmute(p1),
                host_provider_from_hwnd: std::mem::transmute(p2),
                raise_automation_event: std::mem::transmute(p3),
                raise_structure_changed_event: std::mem::transmute(p4),
                clients_are_listening: std::mem::transmute(p5),
            })
        }
    })
    .as_ref()
}

struct UiaSharedState {
    hwnd: HWND,
    tree: RwLock<Arc<A11yTree>>,
    proxy: EventLoopProxy<UserEvent>,
}

struct HookEntry {
    orig_wndproc: isize,
    shared: Arc<UiaSharedState>,
}

static HOOKS: OnceLock<Mutex<HashMap<HWND, HookEntry>>> = OnceLock::new();

fn hooks() -> &'static Mutex<HashMap<HWND, HookEntry>> {
    HOOKS.get_or_init(Default::default)
}

/// Active Windows UI Automation bridge bound to a single browser `HWND`.
pub struct UiaBridge {
    hwnd: HWND,
    shared: Arc<UiaSharedState>,
    last_focus: u64,
    last_node_count: usize,
    last_doc_title: String,
}

impl UiaBridge {
    /// Subclass `hwnd` to answer `WM_GETOBJECT` with SlopBrowse's UIA provider.
    pub fn attach(hwnd: HWND, proxy: EventLoopProxy<UserEvent>) -> Option<Self> {
        let _dll = uia_dll()?;
        if hwnd == 0 {
            return None;
        }
        let shared = Arc::new(UiaSharedState {
            hwnd,
            tree: RwLock::new(Arc::new(A11yTree::default())),
            proxy,
        });
        let orig = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, uia_wndproc as *const () as isize) };
        if orig == 0 {
            return None;
        }
        hooks().lock().unwrap_or_else(|e| e.into_inner()).insert(
            hwnd,
            HookEntry { orig_wndproc: orig, shared: Arc::clone(&shared) },
        );
        Some(Self {
            hwnd,
            shared,
            last_focus: 0,
            last_node_count: 0,
            last_doc_title: String::new(),
        })
    }

    /// Publish a fresh accessibility tree and notify listening UIA clients if
    /// focus or document structure changed.
    pub fn update_tree(&mut self, tree: A11yTree) {
        let new_focus = tree.focus;
        let new_count = tree.nodes.len();
        let new_title = tree.get(ID_DOCUMENT).map(|n| n.name.clone()).unwrap_or_default();
        let focus_changed = new_focus != self.last_focus && new_focus != 0;
        let struct_changed = new_count != self.last_node_count || new_title != self.last_doc_title;

        *self.shared.tree.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(tree);
        self.last_focus = new_focus;
        self.last_node_count = new_count;
        self.last_doc_title = new_title;

        if let Some(dll) = uia_dll()
            && unsafe { (dll.clients_are_listening)() != 0 }
        {
            if struct_changed {
                let prov = UiaNodeProvider::new_simple(ID_DOCUMENT, Arc::clone(&self.shared));
                unsafe {
                    let _ = (dll.raise_structure_changed_event)(
                        prov,
                        STRUCTURE_CHANGE_TYPE_CHILDREN_INVALIDATED,
                        std::ptr::null(),
                        0,
                    );
                    provider_release_simple(prov);
                }
            }
            if focus_changed {
                let prov = UiaNodeProvider::new_simple(new_focus, Arc::clone(&self.shared));
                unsafe {
                    let _ = (dll.raise_automation_event)(prov, UIA_AUTOMATION_FOCUS_CHANGED_EVENT_ID);
                    provider_release_simple(prov);
                }
            }
        }
    }

    pub fn snapshot(&self) -> Arc<A11yTree> {
        Arc::clone(&self.shared.tree.read().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for UiaBridge {
    fn drop(&mut self) {
        if let Some(entry) = hooks().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.hwnd) {
            unsafe {
                let _ = SetWindowLongPtrW(self.hwnd, GWLP_WNDPROC, entry.orig_wndproc);
            }
        }
    }
}

unsafe extern "system" fn uia_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let entry = hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&hwnd)
        .map(|e| (e.orig_wndproc, Arc::clone(&e.shared)));
    let Some((orig, shared)) = entry else {
        return 0;
    };
    if msg == WM_GETOBJECT && (lparam as i32) == UIA_ROOT_OBJECT_ID {
        if let Some(dll) = uia_dll() {
            let root = UiaNodeProvider::new_simple(ID_WINDOW, shared);
            let res = unsafe { (dll.return_raw_element_provider)(hwnd, wparam, lparam, root) };
            unsafe { provider_release_simple(root) };
            return res;
        }
    }
    let prev: WNDPROC = unsafe { std::mem::transmute(orig) };
    unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
}

// =========================================================================
// COM Vtables & Multi-Interface Provider Object
// =========================================================================

#[repr(C)]
struct RawElementProviderSimpleVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_provider_options: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    get_pattern_provider: unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT,
    get_property_value: unsafe extern "system" fn(*mut c_void, i32, *mut Variant) -> HRESULT,
    get_host_raw_element_provider: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct RawElementProviderFragmentVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    navigate: unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT,
    get_runtime_id: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    get_bounding_rectangle: unsafe extern "system" fn(*mut c_void, *mut UiaRect) -> HRESULT,
    get_embedded_fragment_roots: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    set_focus: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_fragment_root: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct RawElementProviderFragmentRootVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    element_provider_from_point: unsafe extern "system" fn(*mut c_void, f64, f64, *mut *mut c_void) -> HRESULT,
    get_focus: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct InvokeProviderVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    invoke: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct ValueProviderVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_value: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    get_value: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HRESULT,
    get_is_read_only: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HRESULT,
}

#[repr(C)]
struct ToggleProviderVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    toggle: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_toggle_state: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
}

#[repr(C)]
struct SelectionItemProviderVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    select: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    add_to_selection: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    remove_from_selection: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_is_selected: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HRESULT,
    get_selection_container: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct UiaNodeProvider {
    vtbl_simple: *const RawElementProviderSimpleVtbl,
    vtbl_fragment: *const RawElementProviderFragmentVtbl,
    vtbl_root: *const RawElementProviderFragmentRootVtbl,
    vtbl_invoke: *const InvokeProviderVtbl,
    vtbl_value: *const ValueProviderVtbl,
    vtbl_toggle: *const ToggleProviderVtbl,
    vtbl_selitem: *const SelectionItemProviderVtbl,
    ref_count: AtomicU32,
    node_id: u64,
    shared: Arc<UiaSharedState>,
}

const OFF_SIMPLE: usize = offset_of!(UiaNodeProvider, vtbl_simple);
const OFF_FRAGMENT: usize = offset_of!(UiaNodeProvider, vtbl_fragment);
const OFF_ROOT: usize = offset_of!(UiaNodeProvider, vtbl_root);
const OFF_INVOKE: usize = offset_of!(UiaNodeProvider, vtbl_invoke);
const OFF_VALUE: usize = offset_of!(UiaNodeProvider, vtbl_value);
const OFF_TOGGLE: usize = offset_of!(UiaNodeProvider, vtbl_toggle);
const OFF_SELITEM: usize = offset_of!(UiaNodeProvider, vtbl_selitem);

static VTBL_SIMPLE: RawElementProviderSimpleVtbl = RawElementProviderSimpleVtbl {
    query_interface: qi_thunk::<OFF_SIMPLE>,
    add_ref: add_ref_thunk::<OFF_SIMPLE>,
    release: release_thunk::<OFF_SIMPLE>,
    get_provider_options: simple_get_provider_options,
    get_pattern_provider: simple_get_pattern_provider,
    get_property_value: simple_get_property_value,
    get_host_raw_element_provider: simple_get_host_raw_element_provider,
};

static VTBL_FRAGMENT: RawElementProviderFragmentVtbl = RawElementProviderFragmentVtbl {
    query_interface: qi_thunk::<OFF_FRAGMENT>,
    add_ref: add_ref_thunk::<OFF_FRAGMENT>,
    release: release_thunk::<OFF_FRAGMENT>,
    navigate: fragment_navigate,
    get_runtime_id: fragment_get_runtime_id,
    get_bounding_rectangle: fragment_get_bounding_rectangle,
    get_embedded_fragment_roots: fragment_get_embedded_fragment_roots,
    set_focus: fragment_set_focus,
    get_fragment_root: fragment_get_fragment_root,
};

static VTBL_ROOT: RawElementProviderFragmentRootVtbl = RawElementProviderFragmentRootVtbl {
    query_interface: qi_thunk::<OFF_ROOT>,
    add_ref: add_ref_thunk::<OFF_ROOT>,
    release: release_thunk::<OFF_ROOT>,
    element_provider_from_point: root_element_provider_from_point,
    get_focus: root_get_focus,
};

static VTBL_INVOKE: InvokeProviderVtbl = InvokeProviderVtbl {
    query_interface: qi_thunk::<OFF_INVOKE>,
    add_ref: add_ref_thunk::<OFF_INVOKE>,
    release: release_thunk::<OFF_INVOKE>,
    invoke: invoke_invoke,
};

static VTBL_VALUE: ValueProviderVtbl = ValueProviderVtbl {
    query_interface: qi_thunk::<OFF_VALUE>,
    add_ref: add_ref_thunk::<OFF_VALUE>,
    release: release_thunk::<OFF_VALUE>,
    set_value: value_set_value,
    get_value: value_get_value,
    get_is_read_only: value_get_is_read_only,
};

static VTBL_TOGGLE: ToggleProviderVtbl = ToggleProviderVtbl {
    query_interface: qi_thunk::<OFF_TOGGLE>,
    add_ref: add_ref_thunk::<OFF_TOGGLE>,
    release: release_thunk::<OFF_TOGGLE>,
    toggle: toggle_toggle,
    get_toggle_state: toggle_get_toggle_state,
};

static VTBL_SELITEM: SelectionItemProviderVtbl = SelectionItemProviderVtbl {
    query_interface: qi_thunk::<OFF_SELITEM>,
    add_ref: add_ref_thunk::<OFF_SELITEM>,
    release: release_thunk::<OFF_SELITEM>,
    select: selitem_select,
    add_to_selection: selitem_noop,
    remove_from_selection: selitem_noop,
    get_is_selected: selitem_get_is_selected,
    get_selection_container: selitem_get_selection_container,
};

impl UiaNodeProvider {
    fn new_boxed(node_id: u64, shared: Arc<UiaSharedState>) -> *mut Self {
        Box::into_raw(Box::new(Self {
            vtbl_simple: &VTBL_SIMPLE,
            vtbl_fragment: &VTBL_FRAGMENT,
            vtbl_root: &VTBL_ROOT,
            vtbl_invoke: &VTBL_INVOKE,
            vtbl_value: &VTBL_VALUE,
            vtbl_toggle: &VTBL_TOGGLE,
            vtbl_selitem: &VTBL_SELITEM,
            ref_count: AtomicU32::new(1),
            node_id,
            shared,
        }))
    }

    fn new_simple(node_id: u64, shared: Arc<UiaSharedState>) -> *mut c_void {
        unsafe { Self::new_boxed(node_id, shared).cast::<u8>().add(OFF_SIMPLE).cast() }
    }

    fn new_fragment(node_id: u64, shared: Arc<UiaSharedState>) -> *mut c_void {
        unsafe { Self::new_boxed(node_id, shared).cast::<u8>().add(OFF_FRAGMENT).cast() }
    }

    fn new_root(node_id: u64, shared: Arc<UiaSharedState>) -> *mut c_void {
        unsafe { Self::new_boxed(node_id, shared).cast::<u8>().add(OFF_ROOT).cast() }
    }

    fn tree(&self) -> Arc<A11yTree> {
        Arc::clone(&self.shared.tree.read().unwrap_or_else(|e| e.into_inner()))
    }
}

unsafe fn from_iface<const OFF: usize>(this: *mut c_void) -> *mut UiaNodeProvider {
    unsafe { this.cast::<u8>().sub(OFF).cast::<UiaNodeProvider>() }
}

unsafe fn provider_release_simple(simple: *mut c_void) {
    unsafe {
        release_thunk::<OFF_SIMPLE>(simple);
    }
}

unsafe extern "system" fn add_ref_thunk<const OFF: usize>(this: *mut c_void) -> u32 {
    let obj = unsafe { &*from_iface::<OFF>(this) };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release_thunk<const OFF: usize>(this: *mut c_void) -> u32 {
    let ptr = unsafe { from_iface::<OFF>(this) };
    let prev = unsafe { (*ptr).ref_count.fetch_sub(1, Ordering::Release) };
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(ptr)) };
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn qi_thunk<const OFF: usize>(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = null_mut() };
    let ptr = unsafe { from_iface::<OFF>(this) };
    let obj = unsafe { &*ptr };
    let iid = unsafe { *riid };
    let target_off = if iid == IID_IUNKNOWN || iid == IID_IRAW_ELEMENT_PROVIDER_SIMPLE {
        Some(OFF_SIMPLE)
    } else if iid == IID_IRAW_ELEMENT_PROVIDER_FRAGMENT {
        Some(OFF_FRAGMENT)
    } else if iid == IID_IRAW_ELEMENT_PROVIDER_FRAGMENT_ROOT && obj.node_id == ID_WINDOW {
        Some(OFF_ROOT)
    } else if iid == IID_IINVOKE_PROVIDER {
        Some(OFF_INVOKE)
    } else if iid == IID_IVALUE_PROVIDER {
        Some(OFF_VALUE)
    } else if iid == IID_ITOGGLE_PROVIDER {
        Some(OFF_TOGGLE)
    } else if iid == IID_ISELECTION_ITEM_PROVIDER {
        Some(OFF_SELITEM)
    } else {
        None
    };
    if let Some(off) = target_off {
        obj.ref_count.fetch_add(1, Ordering::Relaxed);
        unsafe { *ppv = ptr.cast::<u8>().add(off).cast() };
        S_OK
    } else {
        E_NOINTERFACE
    }
}

// =========================================================================
// IRawElementProviderSimple
// =========================================================================

unsafe extern "system" fn simple_get_provider_options(_this: *mut c_void, p_ret: *mut i32) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = PROVIDER_OPTIONS_SERVER_SIDE | PROVIDER_OPTIONS_USE_COM_THREADING };
    S_OK
}

unsafe extern "system" fn simple_get_pattern_provider(
    this: *mut c_void,
    pattern_id: i32,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    let ptr = unsafe { from_iface::<OFF_SIMPLE>(this) };
    let obj = unsafe { &*ptr };
    let tree = obj.tree();
    let Some(node) = tree.get(obj.node_id) else {
        return S_OK;
    };
    let off = match pattern_id {
        UIA_INVOKE_PATTERN_ID if node.role.supports_invoke() => Some(OFF_INVOKE),
        UIA_VALUE_PATTERN_ID if node.role.supports_value() => Some(OFF_VALUE),
        UIA_TOGGLE_PATTERN_ID if node.role.supports_toggle() => Some(OFF_TOGGLE),
        UIA_SELECTION_ITEM_PATTERN_ID if matches!(node.role, A11yRole::Tab | A11yRole::OptionItem | A11yRole::RadioButton) => {
            Some(OFF_SELITEM)
        }
        _ => None,
    };
    if let Some(off) = off {
        obj.ref_count.fetch_add(1, Ordering::Relaxed);
        unsafe { *p_ret = ptr.cast::<u8>().add(off).cast() };
    }
    S_OK
}

fn role_to_uia_control_type(role: A11yRole) -> i32 {
    match role {
        A11yRole::Window => UIA_WINDOW_CONTROL_TYPE_ID,
        A11yRole::Toolbar => UIA_TOOLBAR_CONTROL_TYPE_ID,
        A11yRole::TabList => UIA_TAB_CONTROL_TYPE_ID,
        A11yRole::Tab => UIA_TABITEM_CONTROL_TYPE_ID,
        A11yRole::Document => UIA_DOCUMENT_CONTROL_TYPE_ID,
        A11yRole::Heading | A11yRole::Paragraph | A11yRole::Text | A11yRole::Alert => UIA_TEXT_CONTROL_TYPE_ID,
        A11yRole::Link => UIA_HYPERLINK_CONTROL_TYPE_ID,
        A11yRole::Button => UIA_BUTTON_CONTROL_TYPE_ID,
        A11yRole::TextField | A11yRole::SearchBox => UIA_EDIT_CONTROL_TYPE_ID,
        A11yRole::CheckBox => UIA_CHECKBOX_CONTROL_TYPE_ID,
        A11yRole::RadioButton => UIA_RADIOBUTTON_CONTROL_TYPE_ID,
        A11yRole::ComboBox => UIA_COMBOBOX_CONTROL_TYPE_ID,
        A11yRole::ListBox | A11yRole::List => UIA_LIST_CONTROL_TYPE_ID,
        A11yRole::OptionItem | A11yRole::ListItem => UIA_LISTITEM_CONTROL_TYPE_ID,
        A11yRole::Slider => UIA_SLIDER_CONTROL_TYPE_ID,
        A11yRole::SpinButton => UIA_SPINNER_CONTROL_TYPE_ID,
        A11yRole::Image => UIA_IMAGE_CONTROL_TYPE_ID,
        A11yRole::Landmark | A11yRole::Group | A11yRole::Dialog | A11yRole::Row => UIA_GROUP_CONTROL_TYPE_ID,
        A11yRole::Table => UIA_TABLE_CONTROL_TYPE_ID,
        A11yRole::Cell => UIA_DATAITEM_CONTROL_TYPE_ID,
        A11yRole::Separator => UIA_SEPARATOR_CONTROL_TYPE_ID,
    }
}

unsafe extern "system" fn simple_get_property_value(
    this: *mut c_void,
    property_id: i32,
    p_ret: *mut Variant,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = Variant::empty() };
    let obj = unsafe { &*from_iface::<OFF_SIMPLE>(this) };
    let tree = obj.tree();
    let Some(node) = tree.get(obj.node_id) else {
        return S_OK;
    };
    let val = match property_id {
        UIA_CONTROL_TYPE_PROPERTY_ID => Variant::from_i32(role_to_uia_control_type(node.role)),
        UIA_NAME_PROPERTY_ID => Variant::from_str(&node.name),
        UIA_AUTOMATION_ID_PROPERTY_ID => Variant::from_str(&format!("slop-{}", node.id)),
        UIA_CLASS_NAME_PROPERTY_ID => Variant::from_str(if node.id == ID_WINDOW { "SlopBrowseWindow" } else { node.role.as_str() }),
        UIA_LOCALIZED_CONTROL_TYPE_PROPERTY_ID => {
            if node.role == A11yRole::Heading && node.heading_level >= 1 {
                Variant::from_str(&format!("heading level {}", node.heading_level))
            } else {
                Variant::empty()
            }
        }
        UIA_HEADING_LEVEL_PROPERTY_ID => {
            if node.role == A11yRole::Heading && (1..=6).contains(&node.heading_level) {
                Variant::from_i32(HEADING_LEVEL_1 + (node.heading_level as i32 - 1))
            } else {
                Variant::from_i32(HEADING_LEVEL_NONE)
            }
        }
        UIA_IS_ENABLED_PROPERTY_ID => Variant::from_bool(!node.disabled),
        UIA_IS_KEYBOARD_FOCUSABLE_PROPERTY_ID => Variant::from_bool(node.is_keyboard_focusable),
        UIA_HAS_KEYBOARD_FOCUS_PROPERTY_ID => Variant::from_bool(node.focused),
        UIA_IS_PASSWORD_PROPERTY_ID => Variant::from_bool(node.is_password),
        UIA_IS_CONTROL_ELEMENT_PROPERTY_ID => Variant::from_bool(true),
        UIA_IS_CONTENT_ELEMENT_PROPERTY_ID => Variant::from_bool(true),
        UIA_FULL_DESCRIPTION_PROPERTY_ID if !node.description.is_empty() => Variant::from_str(&node.description),
        _ => Variant::empty(),
    };
    unsafe { *p_ret = val };
    S_OK
}

unsafe extern "system" fn simple_get_host_raw_element_provider(
    this: *mut c_void,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    let obj = unsafe { &*from_iface::<OFF_SIMPLE>(this) };
    if obj.node_id == ID_WINDOW {
        if let Some(dll) = uia_dll() {
            return unsafe { (dll.host_provider_from_hwnd)(obj.shared.hwnd, p_ret) };
        }
    }
    S_OK
}

// =========================================================================
// IRawElementProviderFragment
// =========================================================================

unsafe extern "system" fn fragment_navigate(
    this: *mut c_void,
    direction: i32,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    let obj = unsafe { &*from_iface::<OFF_FRAGMENT>(this) };
    let tree = obj.tree();
    let Some(node) = tree.get(obj.node_id) else {
        return S_OK;
    };
    let target = match direction {
        NAV_PARENT => node.parent,
        NAV_FIRST_CHILD => node.children.first().copied(),
        NAV_LAST_CHILD => node.children.last().copied(),
        NAV_NEXT_SIBLING => node.parent.and_then(|pid| {
            let p = tree.get(pid)?;
            let pos = p.children.iter().position(|&c| c == obj.node_id)?;
            p.children.get(pos + 1).copied()
        }),
        NAV_PREVIOUS_SIBLING => node.parent.and_then(|pid| {
            let p = tree.get(pid)?;
            let pos = p.children.iter().position(|&c| c == obj.node_id)?;
            pos.checked_sub(1).and_then(|i| p.children.get(i).copied())
        }),
        _ => return E_INVALIDARG,
    };
    if let Some(tid) = target {
        unsafe { *p_ret = UiaNodeProvider::new_fragment(tid, Arc::clone(&obj.shared)) };
    }
    S_OK
}

unsafe extern "system" fn fragment_get_runtime_id(
    this: *mut c_void,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    let obj = unsafe { &*from_iface::<OFF_FRAGMENT>(this) };
    // Root node lets HWND host supply its runtime ID.
    if obj.node_id == ID_WINDOW {
        return S_OK;
    }
    let psa = unsafe { SafeArrayCreateVector(VT_I4, 0, 3) };
    if psa.is_null() {
        return S_OK;
    }
    let ids = [UIA_APPEND_RUNTIME_ID, (obj.node_id & 0xFFFF_FFFF) as i32, (obj.node_id >> 32) as i32];
    for (i, val) in ids.iter().enumerate() {
        let idx = i as i32;
        let _ = unsafe { SafeArrayPutElement(psa, &idx, (val as *const i32).cast()) };
    }
    unsafe { *p_ret = psa };
    S_OK
}

unsafe extern "system" fn fragment_get_bounding_rectangle(
    this: *mut c_void,
    p_ret: *mut UiaRect,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_FRAGMENT>(this) };
    if obj.node_id == ID_WINDOW {
        let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if unsafe { GetWindowRect(obj.shared.hwnd, &mut wr) } != 0 {
            unsafe {
                *p_ret = UiaRect {
                    left: wr.left as f64,
                    top: wr.top as f64,
                    width: (wr.right - wr.left).max(0) as f64,
                    height: (wr.bottom - wr.top).max(0) as f64,
                };
            }
            return S_OK;
        }
    }
    let tree = obj.tree();
    let Some(node) = tree.get(obj.node_id) else {
        unsafe { *p_ret = UiaRect::default() };
        return S_OK;
    };
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(obj.shared.hwnd, &mut origin) };
    let [x, y, w, h] = node.bounds;
    unsafe {
        *p_ret = UiaRect {
            left: origin.x as f64 + x as f64,
            top: origin.y as f64 + y as f64,
            width: w.max(0.0) as f64,
            height: h.max(0.0) as f64,
        };
    }
    S_OK
}

unsafe extern "system" fn fragment_get_embedded_fragment_roots(
    _this: *mut c_void,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    S_OK
}

unsafe extern "system" fn fragment_set_focus(this: *mut c_void) -> HRESULT {
    let obj = unsafe { &*from_iface::<OFF_FRAGMENT>(this) };
    let _ = obj.shared.proxy.send_event(UserEvent::A11yAction {
        node_id: obj.node_id,
        action: A11yAction::Focus,
    });
    S_OK
}

unsafe extern "system" fn fragment_get_fragment_root(
    this: *mut c_void,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_FRAGMENT>(this) };
    unsafe { *p_ret = UiaNodeProvider::new_root(ID_WINDOW, Arc::clone(&obj.shared)) };
    S_OK
}

// =========================================================================
// IRawElementProviderFragmentRoot
// =========================================================================

unsafe extern "system" fn root_element_provider_from_point(
    this: *mut c_void,
    x: f64,
    y: f64,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_ROOT>(this) };
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(obj.shared.hwnd, &mut origin) };
    let cx = (x - origin.x as f64) as f32;
    let cy = (y - origin.y as f64) as f32;
    let hit_id = obj.tree().node_at_point(cx, cy);
    unsafe { *p_ret = UiaNodeProvider::new_fragment(hit_id, Arc::clone(&obj.shared)) };
    S_OK
}

unsafe extern "system" fn root_get_focus(this: *mut c_void, p_ret: *mut *mut c_void) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_ROOT>(this) };
    let focus_id = obj.tree().focus;
    let id = if focus_id != 0 { focus_id } else { ID_WINDOW };
    unsafe { *p_ret = UiaNodeProvider::new_fragment(id, Arc::clone(&obj.shared)) };
    S_OK
}

// =========================================================================
// IInvokeProvider / IValueProvider / IToggleProvider / ISelectionItemProvider
// =========================================================================

unsafe extern "system" fn invoke_invoke(this: *mut c_void) -> HRESULT {
    let obj = unsafe { &*from_iface::<OFF_INVOKE>(this) };
    let _ = obj.shared.proxy.send_event(UserEvent::A11yAction {
        node_id: obj.node_id,
        action: A11yAction::Invoke,
    });
    S_OK
}

unsafe extern "system" fn value_set_value(this: *mut c_void, val: *const u16) -> HRESULT {
    let obj = unsafe { &*from_iface::<OFF_VALUE>(this) };
    let text = unsafe { read_bstr(val) };
    let _ = obj.shared.proxy.send_event(UserEvent::A11yAction {
        node_id: obj.node_id,
        action: A11yAction::SetValue(text),
    });
    S_OK
}

unsafe extern "system" fn value_get_value(this: *mut c_void, p_ret: *mut *mut u16) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_VALUE>(this) };
    let tree = obj.tree();
    let v = tree.get(obj.node_id).map(|n| n.value.as_str()).unwrap_or("");
    unsafe { *p_ret = alloc_bstr(v) };
    S_OK
}

unsafe extern "system" fn value_get_is_read_only(this: *mut c_void, p_ret: *mut BOOL) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_VALUE>(this) };
    let ro = obj.tree().get(obj.node_id).is_some_and(|n| n.disabled);
    unsafe { *p_ret = if ro { 1 } else { 0 } };
    S_OK
}

unsafe extern "system" fn toggle_toggle(this: *mut c_void) -> HRESULT {
    let obj = unsafe { &*from_iface::<OFF_TOGGLE>(this) };
    let _ = obj.shared.proxy.send_event(UserEvent::A11yAction {
        node_id: obj.node_id,
        action: A11yAction::Toggle,
    });
    S_OK
}

unsafe extern "system" fn toggle_get_toggle_state(this: *mut c_void, p_ret: *mut i32) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_TOGGLE>(this) };
    let state = match obj.tree().get(obj.node_id).and_then(|n| n.checked) {
        Some(true) => 1,  // ToggleState_On
        Some(false) => 0, // ToggleState_Off
        None => 2,        // ToggleState_Indeterminate
    };
    unsafe { *p_ret = state };
    S_OK
}

unsafe extern "system" fn selitem_select(this: *mut c_void) -> HRESULT {
    let obj = unsafe { &*from_iface::<OFF_SELITEM>(this) };
    let _ = obj.shared.proxy.send_event(UserEvent::A11yAction {
        node_id: obj.node_id,
        action: A11yAction::Invoke,
    });
    S_OK
}

unsafe extern "system" fn selitem_noop(_this: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn selitem_get_is_selected(this: *mut c_void, p_ret: *mut BOOL) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    let obj = unsafe { &*from_iface::<OFF_SELITEM>(this) };
    let sel = obj.tree().get(obj.node_id).is_some_and(|n| n.selected);
    unsafe { *p_ret = if sel { 1 } else { 0 } };
    S_OK
}

unsafe extern "system" fn selitem_get_selection_container(
    this: *mut c_void,
    p_ret: *mut *mut c_void,
) -> HRESULT {
    if p_ret.is_null() {
        return E_POINTER;
    }
    unsafe { *p_ret = null_mut() };
    let obj = unsafe { &*from_iface::<OFF_SELITEM>(this) };
    if let Some(pid) = obj.tree().get(obj.node_id).and_then(|n| n.parent) {
        unsafe { *p_ret = UiaNodeProvider::new_simple(pid, Arc::clone(&obj.shared)) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_abi_struct_sizes_match_windows_x64() {
        assert_eq!(std::mem::size_of::<Variant>(), 24);
        assert_eq!(std::mem::size_of::<UiaRect>(), 32);
        assert_eq!(std::mem::size_of::<GUID>(), 16);
        assert_eq!(role_to_uia_control_type(A11yRole::Document), UIA_DOCUMENT_CONTROL_TYPE_ID);
        assert_eq!(role_to_uia_control_type(A11yRole::Link), UIA_HYPERLINK_CONTROL_TYPE_ID);
        assert_eq!(role_to_uia_control_type(A11yRole::Button), UIA_BUTTON_CONTROL_TYPE_ID);
        assert_eq!(role_to_uia_control_type(A11yRole::TextField), UIA_EDIT_CONTROL_TYPE_ID);
        assert_eq!(role_to_uia_control_type(A11yRole::CheckBox), UIA_CHECKBOX_CONTROL_TYPE_ID);
        assert!(uia_dll().is_some(), "uiautomationcore.dll should load on Windows");
    }
}
