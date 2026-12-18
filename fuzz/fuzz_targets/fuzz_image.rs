#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = slop_image::decode(data);
    let _ = slop_image::decode_animation(data);
    let _ = slop_image::sniff_orientation(data);
});
