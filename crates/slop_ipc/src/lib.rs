//! Zero-dependency IPC, framing, shared-memory pixel buffers, and typed
//! browser ↔ renderer protocol for SlopBrowse's multi-process architecture.

pub mod channel;
pub mod codec;
pub mod protocol;
pub mod shm;
pub mod transport;

pub use channel::{Incoming, IpcError, IpcSender, start_channel};
pub use codec::{CodecError, Decode, Decoder, Encode, Encoder, MAX_COLLECTION_LEN, MAX_FRAME_BYTES};
pub use protocol::{
    A11Y_ACTION_FOCUS, A11Y_ACTION_INVOKE, A11Y_ACTION_SET_VALUE, A11Y_ACTION_TOGGLE,
    A11Y_FLAG_CHECKABLE, A11Y_FLAG_CHECKED, A11Y_FLAG_DISABLED, A11Y_FLAG_FOCUSABLE,
    A11Y_FLAG_PASSWORD, A11Y_FLAG_SELECTED, A11ySnapshotNode, BrokerRequest, BrokerResponse,
    BrowserToRenderer, CursorShape, IpcNetError, IpcNetRequest, IpcNetResponse, IpcStreamHead,
    IpcVideoFrame, IpcWebAuthnCredentialDescriptor, IpcWebAuthnError, IpcWebAuthnGetRequest,
    IpcWebAuthnGetResponse, IpcWebAuthnMakeRequest, IpcWebAuthnMakeResponse, IpcWsEvent,
    MediaRequest, MediaResponse, OopifLayer, RendererToBrowser, VideoLayer, tags,
};
pub use shm::{MAX_SHM_BYTES, ShmHandle, ShmRegion};
pub use transport::{FrameKind, RawFrame, Transport};
