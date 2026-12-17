//! GIF corner cases, with files written here.

use slop_image::decode;

/// LZW data that never lets the code table grow: a clear code before every
/// few indices keeps the codes `min + 1` bits wide.
fn lzw(indices: &[u8], min: u8) -> Vec<u8> {
    let clear = 1u32 << min;
    let width = u32::from(min) + 1;
    let (mut acc, mut n, mut bytes) = (0u32, 0u32, Vec::new());
    let put = |code: u32, acc: &mut u32, n: &mut u32, bytes: &mut Vec<u8>| {
        *acc |= code << *n;
        *n += width;
        while *n >= 8 {
            bytes.push(*acc as u8);
            *acc >>= 8;
            *n -= 8;
        }
    };
    for chunk in indices.chunks((clear - 2) as usize) {
        put(clear, &mut acc, &mut n, &mut bytes);
        for &i in chunk {
            put(u32::from(i), &mut acc, &mut n, &mut bytes);
        }
    }
    put(clear + 1, &mut acc, &mut n, &mut bytes);
    if n > 0 {
        bytes.push(acc as u8);
    }
    let mut out = vec![min];
    for block in bytes.chunks(255) {
        out.push(block.len() as u8);
        out.extend_from_slice(block);
    }
    out.push(0);
    out
}

/// Black, white, red, green.
const PALETTE: [u8; 12] = [0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 255, 0];

fn image_block(left: u16, top: u16, w: u16, h: u16, indices: &[u8]) -> Vec<u8> {
    let mut b = vec![0x2c];
    for v in [left, top, w, h] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.push(0);
    b.extend(lzw(indices, 2));
    b
}

fn gif(screen: (u16, u16), body: &[u8]) -> Vec<u8> {
    let mut g = b"GIF89a".to_vec();
    g.extend_from_slice(&screen.0.to_le_bytes());
    g.extend_from_slice(&screen.1.to_le_bytes());
    g.extend_from_slice(&[0x81, 0, 0]);
    g.extend_from_slice(&PALETTE);
    g.extend_from_slice(body);
    g.push(0x3b);
    g
}

#[test]
fn first_frame_larger_than_the_screen_enlarges_it() {
    // A 2x2 screen, but a 3x2 frame at (1, 1).
    let g = gif((2, 2), &image_block(1, 1, 3, 2, &[1, 2, 3, 3, 2, 1]));
    let image = decode(&g).unwrap();
    assert_eq!((image.width, image.height), (4, 3));
    let px = |x: usize, y: usize| image.rgba[(y * 4 + x) * 4..][..4].to_vec();
    assert_eq!(px(0, 0), [0, 0, 0, 0]);
    assert_eq!(px(1, 1), [255, 255, 255, 255]);
    assert_eq!(px(3, 1), [0, 255, 0, 255]);
    assert_eq!(px(3, 2), [255, 255, 255, 255]);

    // A zero-sized screen takes the frame's size.
    let image = decode(&gif((0, 0), &image_block(0, 0, 3, 2, &[1, 2, 3, 3, 2, 1]))).unwrap();
    assert_eq!((image.width, image.height), (3, 2));
}
