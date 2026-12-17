#!/usr/bin/env python3
"""Makes the HEVC fixtures `hevc_*.hevcfx` (needs PyAV with libx265, numpy).

    python hevc_generate.py [outdir] [--big]

Each fixture holds one intra picture encoded by x265 and the planes that
FFmpeg's HEVC decoder (used as a black box through PyAV) makes of it:

    b"HEVCFX01"
    u32 len, hvcC payload (ISO/IEC 14496-15 8.3.3.1, built here from the
             VPS/SPS/PPS the encoder wrote)
    u32 len, the picture's NAL units, each with a 4-byte length
    u32 width, u32 height, u8 bit depth, u8 chroma (0 mono, 1 4:2:0,
             2 4:2:2, 3 4:4:4)
    the planes Y, U, V, cropped, row by row: one byte per sample at 8 bits,
             else u16 little-endian

`--big` writes larger, slower variants for local testing (not committed).
"""
import struct, sys
import numpy as np
import av
from fractions import Fraction

FMT = {
    "yuv420p": (8, 1), "yuv422p": (8, 2), "yuv444p": (8, 3), "gray": (8, 0),
    "yuv420p10le": (10, 1), "yuv422p10le": (10, 2), "yuv444p10le": (10, 3), "gray10le": (10, 0),
    "yuv420p12le": (12, 1), "yuv444p12le": (12, 3), "gray12le": (12, 0),
}


def picture(w, h, seed):
    """A synthetic test picture: gradients, edges at many angles, texture, noise."""
    rng = np.random.default_rng(seed)
    y, x = np.mgrid[0:h, 0:w].astype(np.float64)
    img = np.zeros((h, w, 3))
    img[..., 0] = 0.5 + 0.5 * np.sin(x / 7.0 + y / 11.0)
    img[..., 1] = x / max(w - 1, 1)
    img[..., 2] = y / max(h - 1, 1)
    cx, cy = w * 0.6, h * 0.4
    r = np.hypot(x - cx, y - cy)
    img[r < min(w, h) * 0.25] = [0.9, 0.2, 0.1]
    ang = np.arctan2(y - h / 2, x - w / 3)
    img[..., 1] += 0.3 * (np.sin(ang * 9) > 0)
    img[(x // 8 + y // 8) % 2 == 0, 2] *= 0.5
    img[int(h * 0.7):, : w // 3] = rng.random((h - int(h * 0.7), w // 3, 3))
    img += rng.normal(0, 0.03, img.shape)
    return (np.clip(img, 0, 1) * 255).astype(np.uint8)


def annexb_nals(data):
    out, i, n = [], 0, len(data)
    starts = []
    while i + 3 <= n:
        if data[i] == 0 and data[i + 1] == 0 and data[i + 2] == 1:
            starts.append(i + 3)
            i += 3
        else:
            i += 1
    for k, s in enumerate(starts):
        e = starts[k + 1] - 3 if k + 1 < len(starts) else n
        nal = data[s:e]
        while k + 1 < len(starts) and nal.endswith(b"\x00"):
            nal = nal[:-1]
        out.append(nal)
    return out


def rbsp(nal):
    out, zeros = bytearray(), 0
    for b in nal:
        if zeros >= 2 and b == 3:
            zeros = 0
            continue
        out.append(b)
        zeros = zeros + 1 if b == 0 else 0
    return bytes(out)


def hvcc(vps, sps, pps, chroma, bd_l, bd_c):
    s = rbsp(sps)
    ptl = s[3:3 + 12]  # after 2-byte NAL header + 1 byte (vps id/max sub layers/nesting)
    out = bytearray([1])
    out += ptl[0:1] + ptl[1:5] + ptl[5:11] + ptl[11:12]
    out += struct.pack(">H", 0xF000)
    out += bytes([0xFC, 0xFC | chroma, 0xF8 | (bd_l - 8), 0xF8 | (bd_c - 8)])
    out += struct.pack(">H", 0)
    out += bytes([0x0F])  # constantFrameRate 0, 1 temporal layer, nested, 4-byte lengths
    arrays = [(32, vps), (33, sps), (34, pps)]
    out.append(len(arrays))
    for typ, nal in arrays:
        out.append(0x80 | typ)
        out += struct.pack(">H", 1) + struct.pack(">H", len(nal)) + nal
    return bytes(out)


def decode_planes(codec, annexb, pix_fmt, chroma, bd):
    dec = av.CodecContext.create(codec, "r")
    # Without this, FFmpeg reduces a left crop that would misalign the planes.
    dec.flags |= av.codec.context.Flags.unaligned
    frames = dec.decode(av.Packet(annexb))
    frames += dec.decode(None)
    f = frames[0]
    if f.format.name != pix_fmt:
        f = f.reformat(format=pix_fmt)
    planes = []
    bps = 1 if bd == 8 else 2
    for i in range(1 if chroma == 0 else 3):
        p = f.planes[i]
        arr = np.frombuffer(bytes(p), dtype=np.uint8).reshape(p.height, p.line_size)[:, : p.width * bps]
        planes.append(arr.tobytes())
    return planes, (f.width, f.height)


def encode(name, w, h, pix_fmt, params, seed=1, preset="medium", outdir="."):
    bd, chroma = FMT[pix_fmt]
    rgb = picture(w, h, seed)
    frame = av.VideoFrame.from_ndarray(rgb, format="rgb24").reformat(format=pix_fmt)
    enc = av.CodecContext.create("libx265", "w")
    enc.width, enc.height, enc.pix_fmt = w, h, pix_fmt
    enc.time_base = Fraction(1, 25)
    enc.options = {"preset": preset, "x265-params": "log-level=error:keyint=1:" + params}
    stream = b"".join(bytes(p) for p in enc.encode(frame)) + b"".join(bytes(p) for p in enc.encode(None))
    nals = annexb_nals(stream)
    vps = sps = pps = None
    pic = []
    for nal in nals:
        t = (nal[0] >> 1) & 63
        if t == 32 and vps is None:
            vps = nal
        elif t == 33 and sps is None:
            sps = nal
        elif t == 34 and pps is None:
            pps = nal
        elif t < 32:
            if pic and (nal[2] & 0x80):
                break  # first_slice_segment_in_pic_flag of a second picture
            pic.append(nal)
    annexb = b"".join(b"\0\0\0\1" + n for n in [vps, sps, pps] + pic)
    planes = decode_planes("hevc", annexb, pix_fmt, chroma, bd)
    # FFmpeg's decoder is the reference; where NVIDIA's hardware decoder
    # (an independent implementation) can decode the picture too and the two
    # disagree, the hardware wins: see research/images/hevc.md.
    try:
        hw = decode_planes("hevc_cuvid", annexb, pix_fmt, chroma, bd)
    except Exception:
        hw = None
    if hw is not None and hw[0] != planes[0]:
        print(f"  hevc_{name}: FFmpeg and NVDEC disagree; using NVDEC")
        planes = hw
    elif hw is not None:
        print(f"  hevc_{name}: FFmpeg and NVDEC agree")
    w, h = planes[1]
    planes = planes[0]
    out = bytearray(b"HEVCFX01")
    c = hvcc(vps, sps, pps, chroma, bd, bd)
    out += struct.pack("<I", len(c)) + c
    data = b"".join(struct.pack(">I", len(n)) + n for n in pic)
    out += struct.pack("<I", len(data)) + data
    out += struct.pack("<IIBB", w, h, bd, chroma)
    for p in planes:
        out += p
    open(f"{outdir}/hevc_{name}.hevcfx", "wb").write(out)
    print(f"hevc_{name}: {w}x{h} {pix_fmt} {len(data)} bytes of NALs, {len(pic)} slices")


SMALL = [
    # name, w, h, pix_fmt, x265 params
    ("basic", 64, 48, "yuv420p", "crf=22"),
    ("odd_size", 74, 42, "yuv420p", "crf=26"),
    ("odd_444", 75, 41, "yuv444p", "crf=24"),
    ("nosao_nodeblock", 64, 64, "yuv420p", "crf=20:no-sao=1:no-deblock=1"),
    ("deblock_offsets", 64, 64, "yuv420p", "crf=30:deblock=3,-2:no-sao=1"),
    ("lowqp", 48, 48, "yuv420p", "qp=4"),
    ("highqp", 96, 64, "yuv420p", "qp=45"),
    ("wpp", 96, 80, "yuv420p", "crf=24:wpp=1:ctu=16", 2),
    ("wpp_slices", 160, 144, "yuv420p", "crf=30:wpp=1:ctu=16:slices=2", 3),
    ("slices", 96, 96, "yuv420p", "crf=24:slices=3:ctu=16"),
    ("scaling_list", 64, 64, "yuv420p", "crf=24:scaling-list=default"),
    ("tskip", 64, 64, "yuv420p", "crf=18:tskip=1"),
    ("lossless", 32, 32, "yuv420p", "lossless=1"),
    ("ctu16", 80, 48, "yuv420p", "crf=24:ctu=16:min-cu-size=8"),
    ("ctu32_tu32", 96, 64, "yuv420p", "crf=16:ctu=32:max-tu-size=32:tu-intra-depth=4"),
    ("aq_qpdelta", 128, 64, "yuv420p", "crf=24:aq-mode=2:qg-size=16"),
    ("chroma_offsets", 64, 48, "yuv420p", "crf=24:cbqpoffs=-5:crqpoffs=4"),
    ("main10", 64, 48, "yuv420p10le", "crf=20"),
    ("main10_lossless", 24, 24, "yuv420p10le", "lossless=1"),
    ("yuv422", 64, 48, "yuv422p", "crf=22"),
    ("yuv444", 64, 48, "yuv444p", "crf=22"),
    ("yuv444_10", 48, 32, "yuv444p10le", "crf=22:tskip=1"),
    ("mono", 64, 48, "gray", "crf=22"),
    ("mono10", 32, 32, "gray10le", "crf=22"),
    ("main12", 32, 32, "yuv420p12le", "crf=22"),
    ("nostrong_constrained", 64, 64, "yuv420p", "crf=20:no-strong-intra-smoothing=1:constrained-intra=1"),
    ("ctu64", 128, 64, "yuv420p", "crf=34:ctu=64"),
    ("nosignhide", 64, 48, "yuv420p", "crf=12:signhide=0:rdoq-level=0"),
]

BIG = [
    ("big_basic", 512, 512, "yuv420p", "crf=22"),
    ("big_wpp_slices", 512, 384, "yuv420p", "crf=18:wpp=1:slices=4"),
    ("big_tskip_sl", 320, 240, "yuv420p", "crf=20:tskip=1:scaling-list=default:aq-mode=3:qg-size=8"),
    ("big_422_10", 256, 192, "yuv422p10le", "crf=20:tskip=1"),
    ("big_444", 256, 192, "yuv444p", "crf=16:tskip=1"),
    ("big_lossless", 128, 96, "yuv420p", "lossless=1"),
    ("big_hq", 512, 512, "yuv420p", "crf=8"),
    ("big_10", 512, 512, "yuv420p10le", "crf=18"),
]

if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    outdir = args[0] if args else "."
    for entry in (BIG if "--big" in sys.argv else SMALL):
        name, w, h, fmt, params = entry[:5]
        seed = entry[5] if len(entry) > 5 else 1
        try:
            encode(name, w, h, fmt, params, seed=seed, outdir=outdir)
        except Exception as e:  # an option this x265 build lacks
            print(f"hevc_{name}: FAILED {e!r}")
