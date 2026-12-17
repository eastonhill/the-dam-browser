#![no_main]
use libfuzzer_sys::fuzz_target;
use slop_ipc::{BrokerRequest, BrokerResponse, BrowserToRenderer, Decode, MediaRequest, MediaResponse, RendererToBrowser};

fuzz_target!(|data: &[u8]| {
    let _ = BrowserToRenderer::from_bytes(data);
    let _ = RendererToBrowser::from_bytes(data);
    let _ = BrokerRequest::from_bytes(data);
    let _ = BrokerResponse::from_bytes(data);
    let _ = MediaRequest::from_bytes(data);
    let _ = MediaResponse::from_bytes(data);
});
