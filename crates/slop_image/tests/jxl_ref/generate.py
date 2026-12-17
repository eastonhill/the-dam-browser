"""Generate the JPEG XL fixtures (tests/data/jxl_*.jxl) and their reference
decodes (tests/jxl_ref/*.png, 8-bit RGBA) with imagecodecs (libjxl).

Run from crates/slop_image:  python tests/jxl_ref/generate.py
"""
import os
import numpy as np
import imagecodecs
from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(HERE, "..", "data")


def scene(w, h, seed=1, channels=3, noise=0.04):
    """Something photo-like: smooth gradients, edges, texture and noise."""
    rng = np.random.default_rng(seed)
    y, x = np.mgrid[0:h, 0:w].astype(np.float64)
    out = np.zeros((h, w, channels))
    for c in range(channels):
        v = 0.5 + 0.25 * np.sin(x / (7 + 5 * c) + y / 13) * np.cos(y / (9 + c))
        v += 0.15 * ((x // (11 + c) + y // 17) % 2)
        cx, cy = w * (0.3 + 0.2 * c), h * 0.5
        v += 0.2 * (((x - cx) ** 2 + (y - cy) ** 2) < (min(w, h) * 0.25) ** 2)
        v += noise * rng.standard_normal((h, w))
        out[..., c] = v
    return np.clip(out, 0, 1)


def to8(a):
    return (a * 255 + 0.5).astype(np.uint8)


def save(name, data, linear16=True):
    path = os.path.join(DATA, f"jxl_{name}.jxl")
    with open(path, "wb") as f:
        f.write(data)
    dec = imagecodecs.jpegxl_decode(data)
    if dec.ndim == 4:
        dec = dec[0]
    if dec.dtype == np.uint16 and not linear16:
        dec = ((dec.astype(np.uint32) * 255 + 32767) // 65535).astype(np.uint8)
    elif dec.dtype == np.uint16:
        # imagecodecs tags 16-bit input as linear sRGB, and libjxl returns
        # samples in that space: encode them to sRGB as a browser shows them.
        v = dec.astype(np.float64) / 65535
        colour = v if v.ndim == 2 else v[..., :3]
        colour = np.where(colour <= 0.0031308, 12.92 * colour, 1.055 * np.power(colour, 1 / 2.4) - 0.055)
        if v.ndim == 2:
            v = colour
        else:
            v[..., :3] = colour
        dec = (v * 255 + 0.5).astype(np.uint8)
    elif dec.dtype != np.uint8:
        dec = to8(np.clip(dec, 0, 1))
    if dec.ndim == 2:
        dec = dec[..., None]
    if dec.shape[2] == 1:
        dec = np.repeat(dec, 3, axis=2)
    if dec.shape[2] == 2:
        dec = np.concatenate([np.repeat(dec[..., :1], 3, axis=2), dec[..., 1:]], axis=2)
    if dec.shape[2] == 3:
        dec = np.concatenate([dec, np.full(dec.shape[:2] + (1,), 255, np.uint8)], axis=2)
    Image.fromarray(dec, "RGBA").save(os.path.join(HERE, f"jxl_{name}.png"))
    print(f"jxl_{name}: {len(data)} bytes, {dec.shape[1]}x{dec.shape[0]}")


def bits(v, n):
    return "".join("1" if (v >> i) & 1 else "0" for i in range(n))


def with_epf_iters(data, iters):
    """The file with its all-default frame header (one VarDCT XYB frame, no
    extra channels) written out in full with `iters` passes of the
    edge-preserving filter. The frame's byte offset is found by trying each
    one: the header written with the default two passes must decode exactly
    as the original."""
    want = imagecodecs.jpegxl_decode(data)

    def splice(at, n):
        header = "0" + "00" + "0" + "00" + "00" + bits(3, 3) + bits(2, 3) + "00" + "0" + "00" + "1" + "00"
        header += "0" + "1" + "0" + bits(n, 2) + ("000" if n else "") + "00" + "00"
        out = header + "0"  # no TOC permutation
        out += "0" * (-len(out) % 8)
        packed = bytes(int(out[i:i + 8][::-1], 2) for i in range(0, len(out), 8))
        return data[:at] + packed + data[at + 1:]

    for at in range(2, 64):
        if data[at] & 3 != 1:  # all_default set, no TOC permutation
            continue
        try:
            same = np.array_equal(imagecodecs.jpegxl_decode(splice(at, 2)), want)
        except Exception:
            continue
        if same:
            return splice(at, iters)
    raise SystemExit("frame header not found")


def save_float(name, data):
    """A 16-bit fixture whose libjxl output (linear sRGB) is also kept raw,
    to check the floating-point reconstruction."""
    save(name, data)
    dec = imagecodecs.jpegxl_decode(data).astype("<u2")
    dec.tofile(os.path.join(HERE, f"jxl_{name}.u16"))


def main():
    rgb = to8(scene(48, 40))
    for e in range(1, 10):
        save(f"ll_e{e}", imagecodecs.jpegxl_encode(rgb, effort=e, lossless=True))
    save("ll_grey", imagecodecs.jpegxl_encode(to8(scene(37, 29, 2, 1))[..., 0], effort=7, lossless=True))
    rgba = to8(scene(41, 33, 3, 4))
    save("ll_alpha", imagecodecs.jpegxl_encode(rgba, effort=7, lossless=True))
    s16 = (scene(30, 22, 4) * 65535 + 0.5).astype(np.uint16)
    save("ll_16bit", imagecodecs.jpegxl_encode(s16, effort=7, lossless=True))
    save("ll_1x1", imagecodecs.jpegxl_encode(to8(scene(1, 1, 5)), effort=7, lossless=True))
    save("ll_odd", imagecodecs.jpegxl_encode(to8(scene(7, 13, 6)), effort=7, lossless=True))
    big = to8(scene(300, 270, 7, noise=0.005))
    save("ll_groups_e2", imagecodecs.jpegxl_encode(big, effort=2, lossless=True))
    save("ll_groups_e7", imagecodecs.jpegxl_encode(big, effort=7, lossless=True))
    save("ll_container", imagecodecs.jpegxl_encode(rgb, effort=7, lossless=True, usecontainer=True))
    frames = np.stack([to8(scene(32, 24, 10 + i)) for i in range(3)])
    anim = imagecodecs.jpegxl_encode(frames, effort=7, lossless=True)
    save("ll_anim", anim)
    for i in range(3):
        f = imagecodecs.jpegxl_decode(anim, index=i)
        f = np.concatenate([f, np.full(f.shape[:2] + (1,), 255, np.uint8)], axis=2)
        Image.fromarray(f, "RGBA").save(os.path.join(HERE, f"jxl_ll_anim.{i}.png"))

    photo = to8(scene(64, 48, 8))
    for d in (0.5, 1.0, 3.0, 8.0):
        save(f"d{d:g}_e7", imagecodecs.jpegxl_encode(photo, effort=7, distance=d))
    for e in (1, 3, 5, 9):
        save(f"d1_e{e}", imagecodecs.jpegxl_encode(photo, effort=e, distance=1.0))
    save("d1_alpha", imagecodecs.jpegxl_encode(to8(scene(45, 35, 9, 4)), effort=7, distance=1.0))
    save("d1_grey", imagecodecs.jpegxl_encode(to8(scene(45, 35, 11, 1))[..., 0], effort=7, distance=1.0))
    save("d1_odd", imagecodecs.jpegxl_encode(to8(scene(19, 11, 12)), effort=7, distance=1.0))
    save("d2_groups", imagecodecs.jpegxl_encode(to8(scene(520, 300, 13)), effort=7, distance=2.0))
    save("d1_fast", imagecodecs.jpegxl_encode(photo, effort=7, distance=1.0, decodingspeed=4))
    save("d1_16bit", imagecodecs.jpegxl_encode((scene(40, 30, 14) * 65535).astype(np.uint16), effort=7, distance=1.0))

    # Float fixtures for the restoration filters: small blocks at distance 1,
    # and 32x32 blocks at distance 2 with 0 to 3 passes of the edge-preserving
    # filter written into the frame header.
    save_float("f16_d1", imagecodecs.jpegxl_encode((scene(128, 96, 21) * 65535).astype(np.uint16), effort=7, distance=1.0))
    d2 = imagecodecs.jpegxl_encode((scene(128, 96, 21) * 65535).astype(np.uint16), effort=7, distance=2.0)
    for n in range(4):
        save_float(f"f16_epf{n}", with_epf_iters(d2, n))
    save_float("f16_d4", imagecodecs.jpegxl_encode((scene(128, 96, 21) * 65535).astype(np.uint16), effort=7, distance=4.0))
    jpeg_fixtures()


def jpeg_fixtures():
    """JPEG files recompressed losslessly into JPEG XL (YCbCr VarDCT, with
    and without chroma subsampling)."""
    import io

    def jpeg(a, **kw):
        b = io.BytesIO()
        Image.fromarray(a).save(b, "JPEG", **kw)
        return imagecodecs.jpegxl_encode_jpeg(b.getvalue())

    img = to8(scene(100, 70, 61))
    save("jpeg_444", jpeg(img, quality=85, subsampling=0))
    save("jpeg_422", jpeg(img, quality=85, subsampling=1))
    save("jpeg_420", jpeg(img, quality=85, subsampling=2))
    save("jpeg_grey", jpeg(img[..., 0], quality=85))
    save("jpeg_420_odd", jpeg(to8(scene(37, 29, 107)), quality=75, subsampling=2))
    save("jpeg_420_groups", jpeg(to8(scene(264, 264, 62, noise=0.003)), quality=80, subsampling=2))


# Files written with jxlwrite.py (our own codestream writer) for what no
# encoder at hand produces: splines, upsampling with default and custom
# weights, VarDCT transforms of every size, YCbCr with subsampling and
# chroma from luma, progressive passes and LF frames. Noise is left out:
# libjxl's random field could not be reproduced (research/images/jxl.md).
WRITTEN = ["up2_custom", "up4", "up8_custom", "up2_xyb", "splines_mod_xyb", "splines_mod_rgb", "vd_small",
           "vd_rect", "vd_dct16", "vd_dct32", "vd_big", "ycc420_small", "ycc422_dct8", "ycc440_small",
           "ycc420_dct8_nocfl", "prog2_shift", "prog3_ds", "lfframe_prog"]


def written_fixtures():
    import sys
    sys.path.insert(0, HERE)
    import jxlcases
    cases = jxlcases.cases()
    for name in WRITTEN:
        # 16-bit samples here are sRGB-coded, not linear.
        save("w_" + name, cases[name], linear16=False)


if __name__ == "__main__":
    import sys
    if sys.argv[1:] == ["jpeg"]:
        jpeg_fixtures()
    elif sys.argv[1:] == ["written"]:
        written_fixtures()
    else:
        main()
