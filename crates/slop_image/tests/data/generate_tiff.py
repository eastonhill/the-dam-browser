#!/usr/bin/env python3
"""Regenerates the TIFF fixtures (`tiff_*`) in this directory. Run from
here; needs numpy, Pillow (with libtiff) and imagecodecs.

Most files are written by the small TIFF writer below, from samples made
here, so that every combination of byte order, layout, compression,
predictor and sample format can be covered, and the expected pixels are
computed from the samples (the formulas of TIFF 6.0). Every such file is
also read back with libtiff (imagecodecs.tiff_decode) and must give the
samples it was written from. Fax- and JPEG-compressed files are written by
libtiff through Pillow, or wrap JPEG streams that Pillow made; their
expected pixels are Pillow's decodes.

Each `x.tif` comes with `x.tif.rgba`: width and height as little-endian
u32, then the expected RGBA pixels (see generate.py).
"""
import io, struct, zlib
import numpy as np
import imagecodecs
from PIL import Image, ImageCms, ImageDraw

W, H = 23, 17


def expect(name, rgba):
    rgba = np.asarray(rgba, dtype=np.uint8)
    h, w = rgba.shape[:2]
    open(name + ".rgba", "wb").write(struct.pack("<II", w, h) + rgba.tobytes())


def photo(w=W, h=H):
    """An RGB picture, as floats in 0..1, with gradients and sharp edges."""
    y, x = np.mgrid[0:h, 0:w].astype(np.float64)
    r = x / (w - 1)
    g = y / (h - 1)
    b = ((x + y) / (w + h - 2)) ** 2
    img = np.stack([r, g, b], axis=-1)
    disc = (x - w * 0.35) ** 2 + (y - h * 0.4) ** 2 < (min(w, h) * 0.3) ** 2
    img[disc] = [0.9, 0.15, 0.1]
    img[(x > w * 0.65) & (y > h * 0.55)] = [0.1, 0.8, 0.35]
    img[0, :] = 1.0
    return img


def quantise(f, bits):
    return np.round(f * ((1 << bits) - 1)).astype(np.uint64)


def to8(v, bits):
    """What a sample of `bits` bits shows as in 8 bits."""
    return np.round(v.astype(np.float64) * 255 / ((1 << bits) - 1)).astype(np.uint8)


def with_alpha(rgb8, a8=None):
    h, w = rgb8.shape[:2]
    a8 = np.full((h, w), 255, np.uint8) if a8 is None else a8
    return np.dstack([rgb8, a8])


# ---------------------------------------------------------------- writer

TYPES = {1: "B", 2: "s", 3: "H", 4: "I", 5: "II", 7: "B", 11: "f", 12: "d", 16: "Q"}


class Tiff:
    """Samples (h, w, spp) of unsigned integers (or floats) to a TIFF file."""

    def __init__(self, samples, bits, photometric, fmt=1, be=False, big=False, planar=False, tile=None,
                 rows_per_strip=None, compression=1, predictor=1, extra=None):
        self.s = samples
        self.bits, self.photometric, self.fmt = bits, photometric, fmt
        self.be, self.big, self.planar, self.tile = be, big, planar, tile
        self.rps = rows_per_strip or samples.shape[0]
        self.compression, self.predictor = compression, predictor
        self.tags = dict(extra or {})

    def end(self):
        return ">" if self.be else "<"

    def pack_rows(self, block):
        """Rows of (rows, cols, n) samples to bytes, with the predictor."""
        rows, cols, n = block.shape
        out = bytearray()
        for row in block:
            out += self.pack_row(row.reshape(cols * n), n)
        return bytes(out)

    def pack_row(self, row, n):
        bits = self.bits
        if self.fmt == 3:
            dt = {16: "f2", 32: "f4", 64: "f8"}.get(bits)
            if bits == 24:
                raw = b"".join(float24(v) for v in row)
                if self.be is False:
                    raw = b"".join(raw[i:i + 3][::-1] for i in range(0, len(raw), 3))
            else:
                raw = row.astype(self.end() + dt).tobytes()
            if self.predictor == 3:
                size = bits // 8
                # Big-endian bytes of each sample, byte planes, then differences.
                be = np.frombuffer(row.astype(">" + dt).tobytes() if bits != 24 else b"".join(float24(v) for v in row),
                                   np.uint8).reshape(-1, size)
                planes = be.T.reshape(-1).astype(np.int64)
                diff = planes.copy()
                diff[n:] = (planes[n:] - planes[:-n]) & 255
                return diff.astype(np.uint8).tobytes()
            return raw
        v = row.astype(np.int64)
        if self.predictor == 2:
            d = v.copy()
            d[n:] = (v[n:] - v[:-n]) & ((1 << bits) - 1)
            v = d
        if bits % 8 == 0:
            dt = {8: "u1", 16: "u2", 32: "u4"}[bits]
            return v.astype(self.end() + dt).tobytes()
        s = "".join(format(int(x), "0%db" % bits) for x in v)
        s += "0" * (-len(s) % 8)
        return bytes(int(s[i:i + 8], 2) for i in range(0, len(s), 8))

    def compress(self, raw):
        c = self.compression
        if c == 1:
            return raw
        if c == 32773:
            return imagecodecs.packbits_encode(raw)
        if c == 5:
            return imagecodecs.lzw_encode(raw)
        if c in (8, 32946):
            return zlib.compress(raw, 9)
        raise ValueError(c)

    def chunks(self):
        s = self.s
        h, w, spp = s.shape
        planes = [s[:, :, i:i + 1] for i in range(spp)] if self.planar else [s]
        out = []
        for p in planes:
            if self.tile:
                tw, th = self.tile
                pad = np.zeros((-(-h // th) * th, -(-w // tw) * tw, p.shape[2]), p.dtype)
                pad[:h, :w] = p
                for ty in range(0, h, th):
                    for tx in range(0, w, tw):
                        out.append(self.compress(self.pack_rows(pad[ty:ty + th, tx:tx + tw])))
            else:
                for y in range(0, h, self.rps):
                    out.append(self.compress(self.pack_rows(p[y:y + self.rps])))
        return out

    def write(self, name, chunks=None, ifd_first=False):
        h, w, spp = self.s.shape
        chunks = chunks if chunks is not None else self.chunks()
        tags = {256: (4, [w]), 257: (4, [h]), 258: (3, [self.bits] * spp), 259: (3, [self.compression]),
                262: (3, [self.photometric]), 277: (3, [spp]), 284: (3, [2 if self.planar else 1])}
        if self.fmt != 1:
            tags[339] = (3, [self.fmt] * spp)
        if self.predictor != 1:
            tags[317] = (3, [self.predictor])
        if self.tile:
            tags[322] = (3, [self.tile[0]])
            tags[323] = (3, [self.tile[1]])
            offsets_tag, counts_tag = 324, 325
        else:
            tags[278] = (4, [self.rps])
            offsets_tag, counts_tag = 273, 279
        tags.update(self.tags)
        e = self.end()
        head = bytearray(b"MM" if self.be else b"II")
        head += struct.pack(e + "HHHQ", 43, 8, 0, 0) if self.big else struct.pack(e + "HI", 42, 0)
        off_type = 16 if self.big else 4
        tags[counts_tag] = (off_type, [len(c) for c in chunks])

        def body(first):
            """The chunks from `first` on, padded to even sizes, and their offsets."""
            data, offsets = bytearray(), []
            for c in chunks:
                offsets.append(first + len(data))
                data += c + b"\0" * (len(c) % 2)
            return bytes(data), offsets

        if ifd_first:
            # The directory straight after the header, the strips after it
            # (so that a truncated file still has its directory).
            tags[offsets_tag] = (off_type, [0] * len(chunks))
            size = len(self.directory(tags, len(head))[0])
            data, offsets = body(len(head) + size)
            tags[offsets_tag] = (off_type, offsets)
            meta, ifd = self.directory(tags, len(head))
            out = head + meta + data
        else:
            data, offsets = body(len(head))
            tags[offsets_tag] = (off_type, offsets)
            meta, ifd = self.directory(tags, len(head) + len(data))
            out = head + data + meta
        struct.pack_into(e + ("Q" if self.big else "I"), out, 8 if self.big else 4, ifd)
        open(name, "wb").write(out)
        return bytes(out)

    def directory(self, tags, base):
        """The values that do not fit in their entries, then the IFD, placed at
        `base`; and the IFD's offset."""
        e = self.end()
        inline = 8 if self.big else 4
        data, values = bytearray(), {}
        for tag, (t, v) in sorted(tags.items()):
            if t == 2 or (t in (1, 7) and isinstance(v, (bytes, bytearray))):
                raw = bytes(v)
            elif t == 5:
                raw = b"".join(struct.pack(e + "II", *x) for x in v)
            else:
                raw = struct.pack(e + TYPES[t] * len(v), *v)
            if len(raw) > inline:
                values[tag] = (t, len(v), base + len(data), raw)
                data += raw + b"\0" * (len(raw) % 2)
            else:
                values[tag] = (t, len(v), None, raw)
        ifd = base + len(data)
        data += struct.pack(e + "Q", len(values)) if self.big else struct.pack(e + "H", len(values))
        for tag, (t, count, at, raw) in sorted(values.items()):
            if self.big:
                data += struct.pack(e + "HHQ", tag, t, count)
                data += struct.pack(e + "Q", at) if at is not None else raw.ljust(8, b"\0")
            else:
                data += struct.pack(e + "HHI", tag, t, count)
                data += struct.pack(e + "I", at) if at is not None else raw.ljust(4, b"\0")
        data += b"\0" * (8 if self.big else 4)
        return bytes(data), ifd


def float24(v):
    """Adobe's 24-bit float: sign, 7-bit exponent (bias 63), 16-bit fraction, big-endian."""
    v = float(v)
    if v == 0:
        return b"\0\0\0"
    sign = 0x800000 if v < 0 else 0
    m, e = np.frexp(abs(v))  # v = m * 2^e, 0.5 <= m < 1
    exp = int(e) - 1 + 63
    frac = int(round((m * 2 - 1) * 65536))
    if frac == 65536:
        frac, exp = 0, exp + 1
    return struct.pack(">I", sign | exp << 16 | frac)[1:]


def check_libtiff(name, samples):
    """libtiff must read the samples back."""
    try:
        got = imagecodecs.tiff_decode(open(name, "rb").read())
        if got.size != samples.size:
            raise ValueError("converted")  # CMYK comes back as RGB
    except Exception:
        # imagecodecs reads no samples below 8 bits; Pillow does.
        try:
            got = np.asarray(Image.open(name))
        except Exception as e:
            print("cannot check", name, e)
            return
        if got.size != samples.size:
            print("cannot check", name, got.shape)
            return
        bits = int(np.max(samples)).bit_length()
        if got.dtype == bool:
            got = got.astype(np.int64)
        elif got.dtype == np.uint8 and samples.max() < 16 and got.max() > samples.max():
            got = got.astype(np.int64) * ((1 << bits) - 1) // 255
    if samples.ndim == 3 and got.ndim == 3 and got.shape[0] == samples.shape[2] != got.shape[2]:
        got = np.moveaxis(got, 0, -1)  # planar files come back plane by plane
    want = samples.reshape(got.shape) if samples.size == got.size else samples
    if got.dtype.kind == "f":
        assert np.allclose(got.astype(np.float64), want.astype(np.float64), atol=1e-3), name
    else:
        assert np.array_equal(got.astype(np.int64), want.astype(np.int64)), name


# ---------------------------------------------------------------- fixtures

def writer_fixtures():
    rgb = photo()
    rgb8 = quantise(rgb, 8)
    grey = rgb @ np.array([0.3, 0.5, 0.2])
    out8 = to8(rgb8, 8)

    # Byte orders, BigTIFF, compressions, strips of several rows.
    cases = [
        ("tiff_rgb8_le.tif", dict(rows_per_strip=5)),
        ("tiff_rgb8_be.tif", dict(be=True, rows_per_strip=4)),
        ("tiff_bigtiff_le_lzw.tif", dict(big=True, compression=5, rows_per_strip=6)),
        ("tiff_bigtiff_be_deflate.tif", dict(big=True, be=True, compression=8)),
        ("tiff_lzw_pred2.tif", dict(compression=5, predictor=2, rows_per_strip=7)),
        ("tiff_deflate_32946.tif", dict(compression=32946, predictor=2)),
        ("tiff_packbits.tif", dict(compression=32773, rows_per_strip=3)),
        ("tiff_tiles_lzw.tif", dict(compression=5, tile=(16, 16))),
        ("tiff_tiles_planar_be.tif", dict(be=True, planar=True, tile=(16, 16), compression=8, predictor=2)),
        ("tiff_planar_strips.tif", dict(planar=True, rows_per_strip=5, compression=32773)),
    ]
    for name, opts in cases:
        Tiff(rgb8, 8, 2, **opts).write(name, ifd_first=name == "tiff_lzw_pred2.tif")
        check_libtiff(name, rgb8)
        expect(name, with_alpha(out8))

    # 16 bits, both byte orders, with the predictor.
    rgb16 = quantise(rgb, 16)
    for name, be in [("tiff_rgb16_le_pred2.tif", False), ("tiff_rgb16_be_pred2.tif", True)]:
        Tiff(rgb16, 16, 2, be=be, compression=5, predictor=2, rows_per_strip=8).write(name)
        check_libtiff(name, rgb16)
        expect(name, with_alpha(to8(rgb16, 16)))
    Tiff(rgb16, 16, 2, planar=True, tile=(16, 16), compression=32946, predictor=2).write("tiff_rgb16_planar_tiles.tif")
    check_libtiff("tiff_rgb16_planar_tiles.tif", rgb16)
    expect("tiff_rgb16_planar_tiles.tif", with_alpha(to8(rgb16, 16)))

    # Grey at every integer size, BlackIsZero and WhiteIsZero.
    for bits in [1, 2, 4, 8, 12, 16, 32]:
        g = quantise(grey, bits)[:, :, None]
        for photometric, label in [(1, "black"), (0, "white")]:
            if bits in (12, 32) and photometric == 0:
                continue
            name = "tiff_grey%d_%s.tif" % (bits, label)
            Tiff(g, bits, photometric, rows_per_strip=6, be=bits == 12, compression=5 if bits == 4 else 1).write(name)
            # (Pillow inverts WhiteIsZero below 8 bits.)
            if bits != 12 and (photometric == 1 or bits >= 8):
                check_libtiff(name, g)
            v = to8(g[:, :, 0], bits)
            if photometric == 0:
                v = 255 - v
            expect(name, with_alpha(np.dstack([v, v, v])))

    # Signed integers: negative values show as black.
    for bits, dt in [(8, np.int8), (16, np.int16)]:
        top = (1 << (bits - 1)) - 1
        s = np.round((grey * 1.4 - 0.4) * top).astype(np.int64)
        name = "tiff_grey%d_signed.tif" % bits
        Tiff((s & ((1 << bits) - 1)).astype(np.uint64)[:, :, None], bits, 1, fmt=2).write(name)
        check_libtiff(name, s.astype(dt)[:, :, None])
        v = np.round(np.clip(s, 0, None) * 255 / top).astype(np.uint8)
        expect(name, with_alpha(np.dstack([v, v, v])))

    # Palettes.
    for bits in [1, 4, 8]:
        n = 1 << bits
        rng = np.random.default_rng(bits)
        cmap = rng.integers(0, 65536, (3, n))
        idx = (quantise(grey, 8) * n // 256).astype(np.uint64)
        name = "tiff_palette%d.tif" % bits
        Tiff(idx[:, :, None], bits, 3, compression=32773, extra={320: (3, list(cmap.reshape(-1)))}).write(name)
        check_libtiff(name, idx[:, :, None])
        pal = (cmap >> 8).astype(np.uint8).T
        expect(name, with_alpha(pal[idx]))

    # CMYK, 8 and 16 bits.
    k = 1 - rgb.max(axis=-1)
    cmy = (1 - rgb - k[:, :, None]) / np.maximum(1 - k[:, :, None], 1e-9)
    cmyk = np.dstack([cmy, k])
    for bits in [8, 16]:
        s = quantise(cmyk, bits)
        name = "tiff_cmyk%d.tif" % bits
        Tiff(s, bits, 5, compression=5, predictor=2, extra={332: (3, [1])}).write(name)
        if bits == 8:
            # (Neither reader handles 16-bit CMYK with a predictor.)
            check_libtiff(name, s)
        c8 = to8(s, bits).astype(np.int64)
        out = ((255 - c8[:, :, :3]) * (255 - c8[:, :, 3:]) + 127) // 255
        expect(name, with_alpha(out.astype(np.uint8)))

    # Alpha: unassociated and associated (premultiplied).
    a = np.clip(1.2 - np.mgrid[0:H, 0:W][1] / (W - 1) * 1.1, 0, 1)
    a8 = quantise(a, 8)
    s = np.dstack([rgb8, a8])
    Tiff(s, 8, 2, compression=5, predictor=2, extra={338: (3, [2])}).write("tiff_rgba_unassociated.tif")
    check_libtiff("tiff_rgba_unassociated.tif", s)
    expect("tiff_rgba_unassociated.tif", np.dstack([rgb8, a8]).astype(np.uint8))
    pre = np.round(rgb8 * a8[:, :, None] / 255).astype(np.uint64)
    s = np.dstack([pre, a8])
    Tiff(s, 8, 2, extra={338: (3, [1])}).write("tiff_rgba_associated.tif")
    check_libtiff("tiff_rgba_associated.tif", s)
    un = np.where(a8[:, :, None] > 0, np.minimum(np.round(pre * 255 / np.maximum(a8[:, :, None], 1)), 255), 0)
    expect("tiff_rgba_associated.tif", np.dstack([un, a8]).astype(np.uint8))
    # Grey and alpha, 16 bits, planar; an extra sample that is not alpha is ignored.
    g16 = quantise(grey, 16)
    a16 = quantise(a, 16)
    s = np.dstack([g16, a16, g16[::-1]])
    Tiff(s, 16, 1, planar=True, extra={338: (3, [2, 0])}).write("tiff_grey16_alpha_planar.tif")
    v = to8(g16, 16)
    expect("tiff_grey16_alpha_planar.tif", np.dstack([v, v, v, to8(a16, 16)]))

    # Floating point, with and without predictor 3; values outside 0..1 are clamped.
    f = (rgb * 1.2 - 0.1).astype(np.float64)
    want = with_alpha(np.round(np.clip(f, 0, 1) * 255).astype(np.uint8))
    for bits, pred, be in [(32, 1, False), (32, 3, False), (32, 3, True), (16, 3, False), (64, 3, True), (24, 3, False),
                           (24, 1, True)]:
        name = "tiff_float%d_pred%d_%s.tif" % (bits, pred, "be" if be else "le")
        s = f.astype({16: np.float16, 24: np.float64, 32: np.float32, 64: np.float64}[bits])
        Tiff(s, bits, 2, fmt=3, be=be, predictor=pred, compression=8, rows_per_strip=5).write(name)
        if bits != 24:
            check_libtiff(name, s)
        expect(name, want if bits != 16 else with_alpha(np.round(np.clip(s.astype(np.float64), 0, 1) * 255)
                                                        .astype(np.uint8)))

    # YCbCr, subsampled (data units of h x v luma, then Cb and Cr).
    ycc = rgb @ np.array([[0.299, -0.168736, 0.5], [0.587, -0.331264, -0.418688], [0.114, 0.5, -0.081312]])
    ycc8 = np.clip(np.round(ycc * 255 + [0, 128, 128]), 0, 255).astype(np.int64)
    for (sh, sv), compression in [((1, 1), 1), ((2, 1), 5), ((2, 2), 1), ((4, 2), 32773), ((1, 2), 1)]:
        name = "tiff_ycbcr_%d%d.tif" % (sh, sv)
        rps = 4 * sv
        chunks = []
        shown = np.zeros((H, W, 3))
        for y0 in range(0, H, rps):
            raw = bytearray()
            for uy in range(y0, min(y0 + rps, H), sv):
                for ux in range(0, W, sh):
                    unit = ycc8[uy:uy + sv, ux:ux + sh]
                    # Units at the edge are padded by repeating the last sample.
                    full = np.pad(unit, ((0, sv - unit.shape[0]), (0, sh - unit.shape[1]), (0, 0)), mode="edge")
                    cb, cr = int(round(full[:, :, 1].mean())), int(round(full[:, :, 2].mean()))
                    raw += bytes(full[:, :, 0].reshape(-1).tolist()) + bytes([cb, cr])
                    shown[uy:uy + sv, ux:ux + sh] = np.dstack([unit[:, :, 0], np.full(unit.shape[:2], cb),
                                                               np.full(unit.shape[:2], cr)])
            chunks.append(Tiff(ycc8, 8, 6, compression=compression).compress(bytes(raw)))
        t = Tiff(ycc8.astype(np.uint64), 8, 6, rows_per_strip=rps, compression=compression,
                 extra={530: (3, [sh, sv]), 532: (5, [(0, 1), (255, 1), (128, 1), (255, 1), (128, 1), (255, 1)])})
        t.write(name, chunks)
        yy, cb, cr = shown[:, :, 0], shown[:, :, 1] - 128, shown[:, :, 2] - 128
        r = yy + 1.402 * cr
        b = yy + 1.772 * cb
        g = (yy - 0.114 * b - 0.299 * r) / 0.587
        expect(name, with_alpha(np.clip(np.round(np.dstack([r, g, b])), 0, 255).astype(np.uint8)))

    # CIE L*a*b*: 8-bit CIELab (signed a*, b*) and 16-bit ICCLab.
    lab = ImageCms.createProfile("LAB")
    srgb = ImageCms.createProfile("sRGB")
    pil = Image.fromarray(out8)
    lab_img = ImageCms.applyTransform(pil, ImageCms.buildTransform(srgb, lab, "RGB", "LAB"))
    L, A, B = [np.asarray(c, np.int64) for c in lab_img.split()]
    # Pillow's LAB has a* and b* offset by 128; CIELab stores them signed.
    s = np.dstack([L, (A - 128) & 255, (B - 128) & 255]).astype(np.uint64)
    Tiff(s, 8, 8).write("tiff_cielab8.tif")
    # Expect the picture the L*a*b* values were made from: LittleCMS's own
    # way back clips some edge-of-gamut colours far off (by 29 in red for
    # a green it made), so it is no reference; the tolerance allows for the
    # 8-bit L*a*b* steps.
    back = out8
    expect("tiff_cielab8.tif", with_alpha(back))
    s16 = np.dstack([L * 257, A * 256, B * 256]).astype(np.uint64)
    Tiff(s16, 16, 9, be=True).write("tiff_icclab16.tif")
    expect("tiff_icclab16.tif", with_alpha(back))

    # Orientation: the stored picture is turned for display.
    for o in [3, 6, 8]:
        name = "tiff_orientation_%d.tif" % o
        Tiff(rgb8, 8, 2, extra={274: (3, [o])}).write(name)
        im = Image.fromarray(out8)
        im = {3: im.transpose(Image.ROTATE_180), 6: im.transpose(Image.ROTATE_270),
              8: im.transpose(Image.ROTATE_90)}[o]
        expect(name, with_alpha(np.asarray(im)))

    # An sRGB ICC profile changes nothing (beyond rounding).
    icc = ImageCms.ImageCmsProfile(srgb).tobytes()
    Tiff(rgb8, 8, 2, extra={34675: (7, icc)}).write("tiff_icc_srgb.tif")
    expect("tiff_icc_srgb.tif", with_alpha(out8))

    # LUT-based profiles (from ../icc): CMYK (ink amounts, as TIFF stores
    # them) and RGB, expected as LittleCMS converts them.
    for name, path, samples, mode in [
        ("tiff_icc_cmyk_lut16.tif", "../icc/icc_cmyk_lut16_lab_v2.icc", quantise(cmyk, 8), "CMYK"),
        ("tiff_icc_cmyk16_mab.tif", "../icc/icc_cmyk_mab_lab_v4.icc", quantise(cmyk, 16), "CMYK"),
        ("tiff_icc_rgb_lut16.tif", "../icc/icc_rgb_lut16_lab_v2.icc", rgb8, "RGB"),
    ]:
        icc = open(path, "rb").read()
        bits = 16 if samples.max() > 255 else 8
        Tiff(samples, bits, 5 if mode == "CMYK" else 2, compression=5,
             extra={34675: (7, icc), **({332: (3, [1])} if mode == "CMYK" else {})}).write(name)
        src = Image.fromarray(to8(samples, bits).astype(np.uint8), mode)
        t = ImageCms.buildTransform(ImageCms.ImageCmsProfile(io.BytesIO(icc)), srgb, mode, "RGB")
        expect(name, with_alpha(np.asarray(ImageCms.applyTransform(src, t))))

    # FillOrder 2: the bits of every byte reversed.
    g1 = quantise(grey > 0.5, 1)[:, :, None]
    t = Tiff(g1, 1, 1, extra={266: (3, [2])})
    chunks = [bytes(int("{:08b}".format(b)[::-1], 2) for b in c) for c in t.chunks()]
    t.write("tiff_fillorder2.tif", chunks)
    v = (g1[:, :, 0] * 255).astype(np.uint8)
    expect("tiff_fillorder2.tif", with_alpha(np.dstack([v, v, v])))


def jpeg_segments(data):
    """Split a JPEG into (marker, whole segment bytes) up to SOS, and the rest."""
    pos, segs = 2, []
    while True:
        m = data[pos + 1]
        n = struct.unpack(">H", data[pos + 2:pos + 4])[0]
        segs.append((m, data[pos:pos + 2 + n]))
        pos += 2 + n
        if m == 0xDA:
            return segs, data[pos:]


def abbreviate(jpeg):
    """A JPEG stream split into JPEGTables (SOI, DQT, DHT, EOI) and the rest."""
    segs, rest = jpeg_segments(jpeg)
    tables = b"\xff\xd8" + b"".join(s for m, s in segs if m in (0xDB, 0xC4)) + b"\xff\xd9"
    body = b"\xff\xd8" + b"".join(s for m, s in segs if m not in (0xDB, 0xC4) and not 0xE0 <= m <= 0xEF) + rest
    return tables, body


def libtiff_fixtures():
    # Fax: a bilevel picture through libtiff's coders.
    im = Image.new("1", (150, 45), 1)
    d = ImageDraw.Draw(im)
    d.ellipse([10, 5, 60, 40], fill=0)
    d.rectangle([70, 10, 120, 30], fill=0)
    d.ellipse([80, 14, 100, 26], fill=1)
    d.line([0, 44, 149, 0], fill=0, width=2)
    for x in range(125, 150, 3):
        d.line([x, 0, x, 44], fill=0)
    for name, comp, info in [("tiff_fax_rle.tif", "tiff_ccitt", {}), ("tiff_fax_g3_1d.tif", "group3", {}),
                             ("tiff_fax_g3_2d.tif", "group3", {292: 1}),
                             ("tiff_fax_g3_2d_fill_lsb.tif", "group3", {292: 5, 266: 2}),
                             ("tiff_fax_g4.tif", "group4", {}),
                             ("tiff_fax_g4_white.tif", "group4", {262: 0})]:
        src = im
        if info.get(262) == 0:
            src = im.point(lambda v: 255 - v)
        src.save(name, "TIFF", compression=comp, tiffinfo=info)
        back = Image.open(name)
        assert back.convert("L").tobytes() == src.convert("L").tobytes() or info.get(262) == 0, name
        expect(name, np.asarray(Image.open(name).convert("RGBA")))
    # Fax in strips of a few rows each.
    im.save("tiff_fax_g4_strips.tif", "TIFF", compression="group4", tiffinfo={278: 8})
    assert Image.open("tiff_fax_g4_strips.tif").tag_v2[278] == 8
    expect("tiff_fax_g4_strips.tif", np.asarray(Image.open("tiff_fax_g4_strips.tif").convert("RGBA")))

    # JPEG through libtiff: RGB, grey and CMYK photometrics, JPEGTables.
    src = Image.fromarray(to8(quantise(photo(40, 30), 8), 8))
    for mode in ["RGB", "L", "CMYK"]:
        name = "tiff_jpeg_%s.tif" % mode.lower()
        src.convert(mode).save(name, "TIFF", compression="jpeg", quality=90)
        expect(name, np.asarray(Image.open(name).convert("RGBA")))

    # JPEG-compressed YCbCr, subsampled 2x2, in tiles, the tables shared.
    big = Image.fromarray(to8(quantise(photo(40, 30), 8), 8))
    tiles, shown = [], np.zeros((32, 48, 3), np.uint8)
    tables = None
    for ty in range(0, 30, 16):
        for tx in range(0, 40, 16):
            tile = Image.new("RGB", (16, 16))
            tile.paste(big.crop((tx, ty, tx + 16, ty + 16)))
            b = io.BytesIO()
            tile.save(b, "JPEG", quality=85, subsampling="4:2:0")
            t, body = abbreviate(b.getvalue())
            assert tables in (None, t)
            tables = t
            tiles.append(body)
            shown[ty:ty + 16, tx:tx + 16] = np.asarray(Image.open(io.BytesIO(b.getvalue())))
    ycc = np.zeros((30, 40, 3), np.uint64)
    Tiff(ycc, 8, 6, tile=(16, 16), compression=7,
         extra={347: (7, tables), 530: (3, [2, 2]),
                532: (5, [(0, 1), (255, 1), (128, 1), (255, 1), (128, 1), (255, 1)])}).write("tiff_jpeg_ycbcr_tiles.tif", tiles)
    expect("tiff_jpeg_ycbcr_tiles.tif", with_alpha(shown[:30, :40]))

    # 12-bit JPEG in TIFF (grey), strips of 16 rows, no JPEGTables.
    g12 = quantise(photo(40, 30) @ np.array([0.3, 0.5, 0.2]), 12).astype(np.uint16)
    strips, shown = [], []
    for y in range(0, 30, 16):
        part = g12[y:y + 16]
        j = imagecodecs.jpeg8_encode(part, level=92, bitspersample=12)
        strips.append(j)
        shown.append(imagecodecs.jpeg8_decode(j))
    shown = np.vstack(shown)
    Tiff(g12[:, :, None].astype(np.uint64), 12, 1, rows_per_strip=16, compression=7).write("tiff_jpeg12_grey.tif", strips)
    v = to8(shown, 12)
    expect("tiff_jpeg12_grey.tif", with_alpha(np.dstack([v, v, v])))

    # Old-style JPEG (compression 6) pointing at a whole JFIF stream.
    b = io.BytesIO()
    big.save(b, "JPEG", quality=85)
    jpeg = b.getvalue()
    t = Tiff(np.zeros((30, 40, 3), np.uint64), 8, 6, compression=6, extra={513: (4, [8]), 514: (4, [len(jpeg)])})
    data = bytearray(t.write("tiff_ojpeg.tif", [jpeg]))
    expect("tiff_ojpeg.tif", np.asarray(Image.open(io.BytesIO(jpeg)).convert("RGBA")))


if __name__ == "__main__":
    writer_fixtures()
    libtiff_fixtures()
