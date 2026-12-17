#!/usr/bin/env python3
"""Regenerates the 12-bit JPEG (`jpeg12_*`) and hierarchical JPEG
(`jpeghier_*`) fixtures in this directory. Run from here; needs numpy and
imagecodecs.

libjpeg-turbo (through imagecodecs) writes sequential 12-bit JPEGs but
neither progressive nor arithmetic-coded ones, and nobody writes the
hierarchical mode of T.81 annex J. So there is a small JPEG encoder below,
written from T.81: forward DCT, Huffman coding with tables made as in
annex K.2, the arithmetic (QM) coder of annex D, sequential, progressive
(spectral selection and successive approximation) and lossless scans, and
the hierarchical control procedure of annex J (downsampling, EXP, the
upsampling filter of J.1.1.2, differential DCT and lossless frames).

Expected pixels: the 12-bit files are decoded by libjpeg-turbo and rounded
to 8 bits. The hierarchical ones cannot be (libjpeg-turbo has no
hierarchical mode): their expected pixels are the encoder's own
reconstruction, which uses the same integer inverse DCT as the decoder in
`src/jpeg/hierarchical.rs`; T.81 leaves the IDCT's exact arithmetic open,
and a lossless last frame is only lossless if both sides agree on it.

Every file `x.jpg` comes with `x.jpg.rgba` (see generate.py).
"""
import math, struct
import numpy as np
import imagecodecs

ZIGZAG = [0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7,
          14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46,
          53, 60, 61, 54, 47, 55, 62, 63]


def expect(name, rgba):
    rgba = np.asarray(rgba, dtype=np.uint8)
    h, w = rgba.shape[:2]
    open(name + ".rgba", "wb").write(struct.pack("<II", w, h) + rgba.tobytes())


def photo(w, h):
    y, x = np.mgrid[0:h, 0:w].astype(np.float64)
    img = np.stack([x / (w - 1), y / (h - 1), ((x + y) / (w + h - 2)) ** 2], axis=-1)
    img[(x - w * 0.35) ** 2 + (y - h * 0.4) ** 2 < (min(w, h) * 0.3) ** 2] = [0.9, 0.15, 0.1]
    img[(x > w * 0.65) & (y > h * 0.55)] = [0.1, 0.8, 0.35]
    img[0, :] = 1.0
    return img


def rgb_to_ycc(rgb, bits):
    m = np.array([[0.299, -0.168736, 0.5], [0.587, -0.331264, -0.418688], [0.114, 0.5, -0.081312]])
    top = (1 << bits) - 1
    ycc = rgb @ m * top + [0, 1 << (bits - 1), 1 << (bits - 1)]
    return np.clip(np.round(ycc), 0, top).astype(np.int64)


def with_alpha(rgb):
    rgb = np.asarray(rgb)
    if rgb.ndim == 2:
        rgb = np.dstack([rgb] * 3)
    return np.dstack([rgb, np.full(rgb.shape[:2], 255)]).astype(np.uint8)


def to8(v, bits, lossless=False):
    """The decoder's reduction to 8 bits."""
    v = np.clip(np.asarray(v, np.int64), 0, (1 << bits) - 1)
    if bits == 8:
        return v
    if lossless:
        return v >> (bits - 8) if bits >= 8 else v * 255 // ((1 << bits) - 1)
    top = (1 << bits) - 1
    return (v * 255 + top // 2) // top


# ---------------------------------------------------------------- transforms

T = np.array([[(math.sqrt(0.5) if u == 0 else 1.0) / 2 * math.cos((2 * x + 1) * u * math.pi / 16) for x in range(8)]
              for u in range(8)])


def fdct(block):
    """A.3.3, in floating point: 8x8 samples (rows y) to coefficients F[v][u]."""
    return T @ block @ T.T


def _fix(x):
    return int(x * 8192.0 + 0.5)


def _idct_1d(v):
    """The decoder's integer IDCT (src/jpeg/hierarchical.rs, idct_1d_wide)."""
    z1 = (v[2] + v[6]) * _fix(0.541196100)
    t2 = z1 - v[6] * _fix(1.847759065)
    t3 = z1 + v[2] * _fix(0.765366865)
    t0 = (v[0] + v[4]) << 13
    t1 = (v[0] - v[4]) << 13
    e0, e3, e1, e2 = t0 + t3, t0 - t3, t1 + t2, t1 - t2
    z1, z2, z3, z4 = v[7] + v[1], v[5] + v[3], v[7] + v[3], v[5] + v[1]
    z5 = (z3 + z4) * _fix(1.175875602)
    z1 = z1 * -_fix(0.899976223)
    z2 = z2 * -_fix(2.562915447)
    z3 = z3 * -_fix(1.961570560) + z5
    z4 = z4 * -_fix(0.390180644) + z5
    o0 = v[7] * _fix(0.298631336) + z1 + z3
    o1 = v[5] * _fix(2.053119869) + z2 + z4
    o2 = v[3] * _fix(3.072711026) + z2 + z3
    o3 = v[1] * _fix(1.501321110) + z1 + z4
    return [e0 + o3, e1 + o2, e2 + o1, e3 + o0, e3 - o0, e2 - o1, e1 - o2, e0 - o3]


def idct(coefs):
    """Dequantised coefficients (natural order, 64 ints) to 8x8 ints, no level shift."""
    ws = [[0] * 8 for _ in range(8)]
    for x in range(8):
        col = _idct_1d([int(coefs[y * 8 + x]) for y in range(8)])
        for y in range(8):
            ws[y][x] = (col[y] + (1 << 10)) >> 11
    out = np.zeros((8, 8), np.int64)
    for y in range(8):
        row = _idct_1d(ws[y])
        for x in range(8):
            out[y, x] = (row[x] + (1 << 17)) >> 18
    return out


# ---------------------------------------------------------------- entropy coding

class Bits:
    def __init__(self):
        self.out, self.acc, self.n = bytearray(), 0, 0

    def put(self, value, length):
        for i in range(length - 1, -1, -1):
            self.acc = self.acc << 1 | (value >> i & 1)
            self.n += 1
            if self.n == 8:
                self.out.append(self.acc)
                if self.acc == 0xFF:
                    self.out.append(0)
                self.acc, self.n = 0, 0

    def flush(self):
        while self.n:
            self.put(1, 1)
        out, self.out = bytes(self.out), bytearray()
        return out


def huffman_table(freq):
    """Annex K.2: code lengths (at most 16) for the symbols used, as BITS and HUFFVAL."""
    freq = dict(freq)
    syms = sorted(freq)
    f = {s: freq[s] for s in syms}
    f[256] = 1  # reserves the all-ones code
    size = {s: 0 for s in f}
    others = {s: None for s in f}
    while True:
        live = [s for s in f if f[s] > 0]
        if len(live) < 2:
            break
        v1 = min(live, key=lambda s: (f[s], -s))
        live.remove(v1)
        v2 = min(live, key=lambda s: (f[s], -s))
        f[v1] += f[v2]
        f[v2] = 0
        size[v1] += 1
        while others[v1] is not None:
            v1 = others[v1]
            size[v1] += 1
        others[v1] = v2
        size[v2] += 1
        while others[v2] is not None:
            v2 = others[v2]
            size[v2] += 1
    bits = [0] * 33
    for s in size:
        if size[s]:
            bits[size[s]] += 1
    i = 32
    while i > 16:
        while bits[i] > 0:
            j = i - 2
            while bits[j] == 0:
                j -= 1
            bits[i] -= 2
            bits[i - 1] += 1
            bits[j + 1] += 2
            bits[j] -= 1
        i -= 1
    while bits[i] == 0:
        i -= 1
    bits[i] -= 1  # drop the reserved code
    order = sorted([s for s in syms], key=lambda s: (size[s], s))
    return bits[1:17], order


def huffman_codes(bits, vals):
    """Annex C: (code, length) of each symbol."""
    codes, code, k = {}, 0, 0
    for length in range(1, 17):
        for _ in range(bits[length - 1]):
            codes[vals[k]] = (code, length)
            code += 1
            k += 1
        code <<= 1
    return codes


def category(v):
    return int(abs(int(v))).bit_length()


def extra_bits(v):
    s = category(v)
    return (v if v >= 0 else v + (1 << s) - 1), s


class QM:
    """The arithmetic encoder of annex D, as tests/jpeg_arithmetic.rs has it."""
    STATES = [
        (0x5a1d, 1, 1, 1), (0x2586, 2, 14, 0), (0x1114, 3, 16, 0), (0x080b, 4, 18, 0), (0x03d8, 5, 20, 0),
        (0x01da, 6, 23, 0), (0x00e5, 7, 25, 0), (0x006f, 8, 28, 0), (0x0036, 9, 30, 0), (0x001a, 10, 33, 0),
        (0x000d, 11, 35, 0), (0x0006, 12, 9, 0), (0x0003, 13, 10, 0), (0x0001, 13, 12, 0), (0x5a7f, 15, 15, 1),
        (0x3f25, 16, 36, 0), (0x2cf2, 17, 38, 0), (0x207c, 18, 39, 0), (0x17b9, 19, 40, 0), (0x1182, 20, 42, 0),
        (0x0cef, 21, 43, 0), (0x09a1, 22, 45, 0), (0x072f, 23, 46, 0), (0x055c, 24, 48, 0), (0x0406, 25, 49, 0),
        (0x0303, 26, 51, 0), (0x0240, 27, 52, 0), (0x01b1, 28, 54, 0), (0x0144, 29, 56, 0), (0x00f5, 30, 57, 0),
        (0x00b7, 31, 59, 0), (0x008a, 32, 60, 0), (0x0068, 33, 62, 0), (0x004e, 34, 63, 0), (0x003b, 35, 32, 0),
        (0x002c, 9, 33, 0), (0x5ae1, 37, 37, 1), (0x484c, 38, 64, 0), (0x3a0d, 39, 65, 0), (0x2ef1, 40, 67, 0),
        (0x261f, 41, 68, 0), (0x1f33, 42, 69, 0), (0x19a8, 43, 70, 0), (0x1518, 44, 72, 0), (0x1177, 45, 73, 0),
        (0x0e74, 46, 74, 0), (0x0bfb, 47, 75, 0), (0x09f8, 48, 77, 0), (0x0861, 49, 78, 0), (0x0706, 50, 79, 0),
        (0x05cd, 51, 48, 0), (0x04de, 52, 50, 0), (0x040f, 53, 50, 0), (0x0363, 54, 51, 0), (0x02d4, 55, 52, 0),
        (0x025c, 56, 53, 0), (0x01f8, 57, 54, 0), (0x01a4, 58, 55, 0), (0x0160, 59, 56, 0), (0x0125, 60, 57, 0),
        (0x00f6, 61, 58, 0), (0x00cb, 62, 59, 0), (0x00ab, 63, 61, 0), (0x008f, 32, 61, 0), (0x5b12, 65, 65, 1),
        (0x4d04, 66, 80, 0), (0x412c, 67, 81, 0), (0x37d8, 68, 82, 0), (0x2fe8, 69, 83, 0), (0x293c, 70, 84, 0),
        (0x2379, 71, 86, 0), (0x1edf, 72, 87, 0), (0x1aa9, 73, 87, 0), (0x174e, 74, 72, 0), (0x1424, 75, 72, 0),
        (0x119c, 76, 74, 0), (0x0f6b, 77, 74, 0), (0x0d51, 78, 75, 0), (0x0bb6, 79, 77, 0), (0x0a40, 48, 77, 0),
        (0x5832, 81, 80, 1), (0x4d1c, 82, 88, 0), (0x438e, 83, 89, 0), (0x3bdd, 84, 90, 0), (0x34ee, 85, 91, 0),
        (0x2eae, 86, 92, 0), (0x299a, 87, 93, 0), (0x2516, 71, 86, 0), (0x5570, 89, 88, 1), (0x4ca9, 90, 95, 0),
        (0x44d9, 91, 96, 0), (0x3e22, 92, 97, 0), (0x3824, 93, 99, 0), (0x32b4, 94, 99, 0), (0x2e17, 86, 93, 0),
        (0x56a8, 96, 95, 1), (0x4f46, 97, 101, 0), (0x47e5, 98, 102, 0), (0x41cf, 99, 103, 0), (0x3c3d, 100, 104, 0),
        (0x375e, 93, 99, 0), (0x5231, 102, 105, 0), (0x4c0f, 103, 106, 0), (0x4639, 104, 107, 0), (0x415e, 99, 103, 0),
        (0x5627, 106, 105, 1), (0x50e7, 107, 108, 0), (0x4b85, 103, 109, 0), (0x5597, 109, 110, 0), (0x504f, 107, 111, 0),
        (0x5a10, 111, 110, 1), (0x5522, 109, 112, 0), (0x59eb, 111, 112, 1), (0x5a1d, 113, 113, 0),
    ]

    def __init__(self):
        self.out = bytearray()
        self.c, self.a, self.sc, self.zc, self.ct, self.buffer = 0, 0x10000, 0, 0, 11, -1

    def emit(self, b):
        self.out.append(b & 0xFF)

    def flush_zeros(self):
        while self.zc > 0:
            self.emit(0)
            self.zc -= 1

    def _byte_out(self, temp):
        if temp > 0xFF:
            if self.buffer >= 0:
                self.flush_zeros()
                self.emit(self.buffer + 1)
                if self.buffer + 1 == 0xFF:
                    self.emit(0)
            self.zc += self.sc
            self.sc = 0
            self.buffer = temp & 0xFF
        elif temp == 0xFF:
            self.sc += 1
        else:
            if self.buffer == 0:
                self.zc += 1
            elif self.buffer >= 0:
                self.flush_zeros()
                self.emit(self.buffer)
            if self.sc > 0:
                self.flush_zeros()
                while self.sc > 0:
                    self.emit(0xFF)
                    self.emit(0)
                    self.sc -= 1
            self.buffer = temp & 0xFF

    def encode(self, stats, i, val):
        sv = stats[i]
        qe, nm, nl, switch = self.STATES[sv & 0x7F]
        nl |= switch << 7
        self.a -= qe
        if int(val) != sv >> 7:
            if self.a >= qe:
                self.c += self.a
                self.a = qe
            stats[i] = (sv & 0x80) ^ nl
        else:
            if self.a >= 0x8000:
                return
            if self.a < qe:
                self.c += self.a
                self.a = qe
            stats[i] = (sv & 0x80) ^ nm
        while True:
            self.a <<= 1
            self.c <<= 1
            self.ct -= 1
            if self.ct == 0:
                self._byte_out(self.c >> 19)
                self.c &= 0x7FFFF
                self.ct += 8
            if self.a >= 0x8000:
                break

    def finish(self):
        temp = (self.a - 1 + self.c) & 0xFFFF0000
        self.c = temp + 0x8000 if temp < self.c else temp
        self.c <<= self.ct
        if self.c & 0xF8000000:
            if self.buffer >= 0:
                self.flush_zeros()
                self.emit(self.buffer + 1)
                if self.buffer + 1 == 0xFF:
                    self.emit(0)
            self.zc += self.sc
            self.sc = 0
        else:
            if self.buffer == 0:
                self.zc += 1
            elif self.buffer >= 0:
                self.flush_zeros()
                self.emit(self.buffer)
            if self.sc > 0:
                self.flush_zeros()
                while self.sc > 0:
                    self.emit(0xFF)
                    self.emit(0)
                    self.sc -= 1
        if self.c & 0x7FFF800:
            self.flush_zeros()
            b = (self.c >> 19) & 0xFF
            self.emit(b)
            if b == 0xFF:
                self.emit(0)
            if self.c & 0x7F800:
                b = (self.c >> 11) & 0xFF
                self.emit(b)
                if b == 0xFF:
                    self.emit(0)
        return bytes(self.out)


class ArithModel:
    """The statistics of F.1.4 and G.1.3, with the default conditioning."""

    def __init__(self):
        self.dc = [[0] * 64 for _ in range(4)]
        self.ac = [[0] * 256 for _ in range(4)]
        self.fixed = [113]
        self.dc_context = [0] * 4
        self.last_dc = [0] * 4

    def dc_value(self, e, slot, tbl, value, l=0, u=1):
        stats = self.dc[tbl]
        s0 = self.dc_context[slot]
        v = value - self.last_dc[slot]
        if v == 0:
            e.encode(stats, s0, 0)
            self.dc_context[slot] = 0
            return
        self.last_dc[slot] = value
        e.encode(stats, s0, 1)
        if v > 0:
            e.encode(stats, s0 + 1, 0)
            st = s0 + 2
            self.dc_context[slot] = 4
        else:
            v = -v
            e.encode(stats, s0 + 1, 1)
            st = s0 + 3
            self.dc_context[slot] = 8
        m = 0
        v -= 1
        if v:
            e.encode(stats, st, 1)
            m = 1
            v2 = v
            st = 20
            while True:
                v2 >>= 1
                if not v2:
                    break
                e.encode(stats, st, 1)
                m <<= 1
                st += 1
        e.encode(stats, st, 0)
        if m < (1 << l) >> 1:
            self.dc_context[slot] = 0
        elif m > (1 << u) >> 1:
            self.dc_context[slot] += 8
        st += 14
        while True:
            m >>= 1
            if not m:
                break
            e.encode(stats, st, 1 if m & v else 0)

    def ac_first(self, e, tbl, block, ss, se, al, kx=5):
        def t(k):
            c = int(block[ZIGZAG[k]])
            return (1 if c > 0 else -1 if c < 0 else 0) * (abs(c) >> al)
        stats = self.ac[tbl]
        ke = next((k for k in range(se, ss - 1, -1) if t(k)), 0)
        k = ss
        while k <= ke:
            st = 3 * (k - 1)
            e.encode(stats, st, 0)
            while True:
                x = t(k)
                if x:
                    e.encode(stats, st + 1, 1)
                    e.encode(self.fixed, 0, 1 if x < 0 else 0)
                    v = abs(x)
                    break
                e.encode(stats, st + 1, 0)
                st += 3
                k += 1
            st += 2
            v -= 1
            m = 0
            if v:
                e.encode(stats, st, 1)
                m = 1
                v2 = v >> 1
                if v2:
                    e.encode(stats, st, 1)
                    m <<= 1
                    st = 189 if k <= kx else 217
                    while True:
                        v2 >>= 1
                        if not v2:
                            break
                        e.encode(stats, st, 1)
                        m <<= 1
                        st += 1
            e.encode(stats, st, 0)
            st += 14
            while True:
                m >>= 1
                if not m:
                    break
                e.encode(stats, st, 1 if m & v else 0)
            k += 1
        if k <= se:
            e.encode(stats, 3 * (k - 1), 1)

    def ac_refine(self, e, tbl, block, ss, se, al):
        stats = self.ac[tbl]
        absv = lambda k, sh: abs(int(block[ZIGZAG[k]])) >> sh
        ke = next((k for k in range(se, ss - 1, -1) if absv(k, al)), 0)
        kex = next((k for k in range(se, ss - 1, -1) if absv(k, al + 1)), 0)
        k = ss
        while k <= ke:
            st = 3 * (k - 1)
            if k > kex:
                e.encode(stats, st, 0)
            while True:
                v = absv(k, al)
                if v:
                    if v >> 1:
                        e.encode(stats, st + 2, v & 1)
                    else:
                        e.encode(stats, st + 1, 1)
                        e.encode(self.fixed, 0, 1 if block[ZIGZAG[k]] < 0 else 0)
                    break
                e.encode(stats, st + 1, 0)
                st += 3
                k += 1
            k += 1
        if k <= se:
            e.encode(stats, 3 * (k - 1), 1)


# ---------------------------------------------------------------- frames

class Frame:
    """One frame: its components' coefficient blocks (DCT) or samples
    (lossless), and how to write them."""

    def __init__(self, planes, comps, precision, width, height):
        self.planes = planes            # per component, at component size
        self.comps = comps              # (id, h, v)
        self.p = precision
        self.width, self.height = width, height
        self.hmax = max(c[1] for c in comps)
        self.vmax = max(c[2] for c in comps)
        self.mcus_x = -(-width // (8 * self.hmax))
        self.mcus_y = -(-height // (8 * self.vmax))

    def comp_size(self, i):
        _, h, v = self.comps[i]
        return -(-self.width * h // self.hmax), -(-self.height * v // self.vmax)

    def dct(self, quant, differential):
        """Quantised coefficients of every block, and the reconstruction."""
        self.quant = quant
        self.blocks, recon = [], []
        for i, plane in enumerate(self.planes):
            _, h, v = self.comps[i]
            bw, bh = self.mcus_x * h, self.mcus_y * v
            cw, ch = self.comp_size(i)
            pad = np.pad(plane, ((0, bh * 8 - ch), (0, bw * 8 - cw)), mode="edge").astype(np.float64)
            if not differential:
                pad -= 1 << (self.p - 1)
            q = np.array(quant[i], np.float64).reshape(8, 8)
            blocks = np.zeros((bh, bw, 64), np.int64)
            rec = np.zeros((bh * 8, bw * 8), np.int64)
            for by in range(bh):
                for bx in range(bw):
                    f = fdct(pad[by * 8:by * 8 + 8, bx * 8:bx * 8 + 8])
                    c = np.round(f / q).astype(np.int64)
                    blocks[by, bx] = c.reshape(64)
                    r = idct((c * q.astype(np.int64)).reshape(64))
                    if not differential:
                        r = np.clip(r + (1 << (self.p - 1)), 0, (1 << self.p) - 1)
                    rec[by * 8:by * 8 + 8, bx * 8:bx * 8 + 8] = r
            self.blocks.append(blocks)
            recon.append(rec[:ch, :cw])
        return recon

    def order(self, which):
        """(slot, component, by, bx) in scan order; MCU boundaries as None."""
        out = []
        if len(which) == 1:
            i = which[0]
            cw, ch = self.comp_size(i)
            for by in range(-(-ch // 8)):
                for bx in range(-(-cw // 8)):
                    out.append([(0, i, by, bx)])
            return out
        for my in range(self.mcus_y):
            for mx in range(self.mcus_x):
                mcu = []
                for slot, i in enumerate(which):
                    _, h, v = self.comps[i]
                    for sub in range(h * v):
                        mcu.append((slot, i, my * v + sub // h, mx * h + sub % h))
                out.append(mcu)
        return out

    def header(self, sof, tables=b""):
        n = len(self.comps)
        return tables + segment(sof, bytes([self.p]) + struct.pack(">HHB", self.height, self.width, n) +
                                b"".join(bytes([cid, h << 4 | v, i if sof not in (0xC3, 0xC7) else 0])
                                         for i, (cid, h, v) in enumerate(self.comps)))

    def dqt(self):
        out = b""
        for i, q in enumerate(self.quant):
            wide = max(q) > 255
            vals = [q[ZIGZAG[k]] for k in range(64)]
            out += segment(0xDB, bytes([(16 if wide else 0) | i]) +
                           (struct.pack(">64H", *vals) if wide else bytes(vals)))
        return out


def segment(marker, body):
    return bytes([0xFF, marker]) + struct.pack(">H", len(body) + 2) + body


def sos(frame, which, ss, se, ah, al, tables=None):
    tables = tables or [(s, s) for s in range(len(which))]
    body = bytes([len(which)])
    for slot, i in enumerate(which):
        body += bytes([frame.comps[i][0], tables[slot][0] << 4 | tables[slot][1]])
    return segment(0xDA, body + bytes([ss, se, ah << 4 | al]))


def huffman_scan(frame, which, ss, se, ah, al, differential, restart=0):
    """A Huffman-coded DCT scan, with its DHT segments: events are gathered
    first (symbols and raw bits), then optimal tables made and the bits written."""
    events = []  # ("dc"|"ac", slot, symbol, bits, n) / ("raw", bits, n) / ("rst",)
    pred = [0] * 4
    state = {"eobrun": 0, "be": [], "slot": 0}

    def flush_eobrun():
        if state["eobrun"]:
            r = state["eobrun"].bit_length() - 1
            events.append(("ac", state["slot"], r << 4, state["eobrun"] - (1 << r), r))
            state["eobrun"] = 0
            for b in state["be"]:
                events.append(("raw", b, 1))
            state["be"] = []

    def block(slot, c):
        if ss == 0 and ah == 0:
            dc = int(c[0]) >> al if se == 0 else int(c[0])
            if differential:
                pred[slot] = 0
            diff = dc - pred[slot]
            pred[slot] = dc
            bits, s = extra_bits(diff)
            events.append(("dc", slot, s, bits, s))
            if se == 0:
                return
        if ss == 0 and ah:
            events.append(("raw", int(c[0]) >> al & 1, 1))
            return
        start = max(ss, 1)
        if se == 63 and ss == 0 and ah == 0 and al == 0 and not frame_progressive[0]:
            # Sequential: run lengths and EOB per block.
            run = 0
            for k in range(1, 64):
                v = int(c[ZIGZAG[k]])
                if v == 0:
                    run += 1
                    continue
                while run >= 16:
                    events.append(("ac", slot, 0xF0, 0, 0))
                    run -= 16
                bits, s = extra_bits(v)
                events.append(("ac", slot, run << 4 | s, bits, s))
                run = 0
            if run:
                events.append(("ac", slot, 0, 0, 0))
            return
        state["slot"] = slot
        if ah == 0:
            # G.1.2.2: first coding of a band, with end-of-band runs.
            run = 0
            for k in range(start, se + 1):
                c0 = int(c[ZIGZAG[k]])
                v = (1 if c0 > 0 else -1) * (abs(c0) >> al) if c0 else 0
                if v == 0:
                    run += 1
                    continue
                flush_eobrun()
                while run >= 16:
                    events.append(("ac", slot, 0xF0, 0, 0))
                    run -= 16
                bits, s = extra_bits(v)
                events.append(("ac", slot, run << 4 | s, bits, s))
                run = 0
            if run:
                state["eobrun"] += 1
                if state["eobrun"] == 0x7FFF:
                    flush_eobrun()
            return
        # G.1.2.3: refinement. Correction bits of coefficients already
        # non-zero ride along with the next symbol (or end-of-band run).
        a = [abs(int(c[ZIGZAG[k]])) >> al for k in range(64)]
        eob = max([k for k in range(start, se + 1) if a[k] == 1], default=0)
        run, br = 0, []
        for k in range(start, se + 1):
            t = a[k]
            if t == 0:
                run += 1
                continue
            while run > 15 and k <= eob:
                flush_eobrun()
                events.append(("ac", slot, 0xF0, 0, 0))
                run -= 16
                for b in br:
                    events.append(("raw", b, 1))
                br = []
            if t > 1:
                br.append(t & 1)
                continue
            flush_eobrun()
            events.append(("ac", slot, run << 4 | 1, 1 if c[ZIGZAG[k]] > 0 else 0, 1))
            for b in br:
                events.append(("raw", b, 1))
            br, run = [], 0
        if run > 0 or br:
            state["eobrun"] += 1
            state["be"] += br
            if state["eobrun"] == 0x7FFF or len(state["be"]) > 937:
                flush_eobrun()

    for m, mcu in enumerate(frame.order(which)):
        if restart and m and m % restart == 0:
            flush_eobrun()
            events.append(("rst", (m // restart - 1) % 8))
            pred = [0] * 4
        for slot, i, by, bx in mcu:
            block(slot, frame.blocks[i][by, bx])
    flush_eobrun()
    return write_huffman(events, len(which), frame, which, (ss, se, ah, al))


frame_progressive = [False]


def write_huffman(events, n, frame, which, params):
    freq = {}
    for e in events:
        if e[0] in ("dc", "ac"):
            freq.setdefault((e[0], e[1]), {}).setdefault(e[2], 0)
            freq[(e[0], e[1])][e[2]] += 1
    out, codes = b"", {}
    for (cls, slot), f in sorted(freq.items()):
        bits, vals = huffman_table(f)
        codes[(cls, slot)] = huffman_codes(bits, vals)
        out += segment(0xC4, bytes([(1 if cls == "ac" else 0) << 4 | slot]) + bytes(bits) + bytes(vals))
    out += sos(frame, which, *params)
    w = Bits()
    for e in events:
        if e[0] == "rst":
            out += w.flush() + bytes([0xFF, 0xD0 + e[1]])
        elif e[0] == "raw":
            w.put(e[1], e[2])
        else:
            code, length = codes[(e[0], e[1])][e[2]]
            w.put(code, length)
            w.put(e[3], e[4])
    return out + w.flush()


def arith_scan(frame, which, ss, se, ah, al, differential, restart=0):
    """An arithmetic-coded DCT scan."""
    out = sos(frame, which, ss, se, ah, al)
    e, m = QM(), ArithModel()
    for n, mcu in enumerate(frame.order(which)):
        if restart and n and n % restart == 0:
            out += e.finish() + bytes([0xFF, 0xD0 + (n // restart - 1) % 8])
            e, m = QM(), ArithModel()
        for slot, i, by, bx in mcu:
            c = frame.blocks[i][by, bx]
            if differential:
                m.last_dc[slot] = 0
            if not frame_progressive[0]:
                m.dc_value(e, slot, slot, int(c[0]))
                m.ac_first(e, slot, c, 1, 63, 0)
            elif ss == 0 and ah == 0:
                m.dc_value(e, slot, slot, int(c[0]) >> al)
            elif ss == 0:
                e.encode(m.fixed, 0, int(c[0]) >> al & 1)
            elif ah == 0:
                m.ac_first(e, slot, c, ss, se, al)
            else:
                m.ac_refine(e, slot, c, ss, se, al)
    return out + e.finish()


def lossless_scan(frame, which, predictor, differential, restart=0):
    """A lossless scan (annex H), or a differential one (predictor 0)."""
    events = []
    w, h = frame.width, frame.height
    p = frame.p
    for i in range(w * h):
        if restart and i and i % restart == 0:
            events.append(("rst", (i // restart - 1) % 8))
        x, y = i % w, i // w
        first = i == 0 or (restart and i % restart == 0)
        first_row = (i // restart * restart) // w if restart else 0
        for slot, ci in enumerate(which):
            s = frame.planes[ci]
            if differential:
                pr = 0
            elif first:
                pr = 1 << (p - 1)
            elif y == first_row:
                pr = int(s[y, x - 1])
            elif x == 0:
                pr = int(s[y - 1, x])
            else:
                ra, rb, rc = int(s[y, x - 1]), int(s[y - 1, x]), int(s[y - 1, x - 1])
                pr = [None, ra, rb, rc, ra + rb - rc, ra + ((rb - rc) >> 1), rb + ((ra - rc) >> 1),
                      (ra + rb) >> 1][predictor]
            d = (int(s[y, x]) - pr) & 0xFFFF
            if d >= 0x8000:
                d -= 0x10000
            if d == -0x8000:
                events.append(("dc", slot, 16, 0, 0))
            else:
                bits, n = extra_bits(d)
                events.append(("dc", slot, n, bits, n))
    return write_huffman(events, len(which), frame, which, (0 if differential else predictor, 0, 0, 0))


def scans(frame, kind, differential, restart, arithmetic):
    """The scans of a DCT frame: sequential, or a progression."""
    all_ = list(range(len(frame.comps)))
    code = arith_scan if arithmetic else huffman_scan
    frame_progressive[0] = kind == "progressive"
    out = b""
    if kind == "sequential":
        return code(frame, all_, 0, 63, 0, 0, differential, restart)
    out += code(frame, all_, 0, 0, 0, 1, differential, restart)
    for i in all_:
        out += code(frame, [i], 1, 5, 0, 2, differential, restart)
        out += code(frame, [i], 6, 63, 0, 1, differential, restart)
    out += code(frame, all_, 0, 0, 1, 0, differential, restart)
    for i in all_:
        out += code(frame, [i], 1, 5, 2, 1, differential, restart)
        out += code(frame, [i], 1, 5, 1, 0, differential, restart)
        out += code(frame, [i], 6, 63, 1, 0, differential, restart)
    return out


def quant_table(base, precision):
    """A quantisation table that grows with frequency."""
    scale = 1 << (precision - 8) if precision > 8 else 1
    return [max(1, int(base * (1 + (k // 8 + k % 8) / 4) * scale)) for k in range(64)]


SOF = {("sequential", False): 0xC1, ("progressive", False): 0xC2, ("sequential", True): 0xC9,
       ("progressive", True): 0xCA}


def encode(planes, comps, precision, width, height, kind="sequential", arithmetic=False, restart=0, q=4,
           app=b""):
    """An ordinary (non-hierarchical) DCT JPEG."""
    f = Frame(planes, comps, precision, width, height)
    f.dct([quant_table(q * (2 if i else 1), precision) for i in range(len(comps))], False)
    out = b"\xff\xd8" + app + f.dqt()
    if restart:
        out += segment(0xDD, struct.pack(">H", restart))
    out += f.header(SOF[(kind, arithmetic)])
    out += scans(f, kind, False, restart, arithmetic)
    return out + b"\xff\xd9"


JFIF = segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0")


# ---------------------------------------------------------------- hierarchical

def expand(r, eh, ev):
    """J.1.1.2: double the width and/or height (truncating means, edges repeated)."""
    r = np.asarray(r, np.int64)
    if eh:
        right = np.concatenate([r[:, 1:], r[:, -1:]], axis=1)
        out = np.zeros((r.shape[0], r.shape[1] * 2), np.int64)
        out[:, 0::2] = r
        out[:, 1::2] = (r + right) >> 1
        r = out
    if ev:
        below = np.concatenate([r[1:], r[-1:]], axis=0)
        out = np.zeros((r.shape[0] * 2, r.shape[1]), np.int64)
        out[0::2] = r
        out[1::2] = (r + below) >> 1
        r = out
    return r


def downsample(s, eh, ev):
    s = np.asarray(s, np.float64)
    if eh:
        s = np.pad(s, ((0, 0), (0, s.shape[1] % 2)), mode="edge")
        s = (s[:, 0::2] + s[:, 1::2]) / 2
    if ev:
        s = np.pad(s, ((0, s.shape[0] % 2), (0, 0)), mode="edge")
        s = (s[0::2] + s[1::2]) / 2
    return np.round(s).astype(np.int64)


def hierarchical(planes, comps, precision, width, height, levels, last_lossless, arithmetic=False,
                 kinds=None, restart=0, first_lossless=False, app=b""):
    """A hierarchical JPEG: `levels` lists the (eh, ev) expansions from the
    first frame up to full size. Returns the file and the decoder's
    reconstruction (per component, modulo 2^16) at full size."""
    hmax = max(c[1] for c in comps)
    vmax = max(c[2] for c in comps)
    # The source at every level, smallest first.
    sizes = [(width, height)]
    pyramid = [planes]
    for eh, ev in reversed(levels):
        w, h = sizes[0]
        sizes.insert(0, ((w + 1) // 2 if eh else w, (h + 1) // 2 if ev else h))
        pyramid.insert(0, [downsample(p, eh, ev) for p in pyramid[0]])
    out = b"\xff\xd8" + app
    out += segment(0xDE, bytes([precision]) + struct.pack(">HHB", height, width, len(comps)) +
                   b"".join(bytes([cid, h << 4 | v, 0]) for cid, h, v in comps))
    if restart:
        out += segment(0xDD, struct.pack(">H", restart))
    kinds = kinds or ["sequential"] * (len(levels) + 1)
    recon = None
    for n, ((w, h), src) in enumerate(zip(sizes, pyramid)):
        f = Frame(None, comps, precision, w, h)
        dims = [f.comp_size(i) for i in range(len(comps))]
        src = [s[:ch, :cw] for s, (cw, ch) in zip(src, dims)]
        lossless = (n == len(sizes) - 1 and last_lossless) or first_lossless
        if n == 0:
            f.planes = src
            if lossless:
                out += f.header(0xC3)
                out += lossless_scan(f, list(range(len(comps))), 1, False, restart)
                recon = [np.asarray(s, np.int64) for s in src]
            else:
                recon = f.dct([quant_table(3 if i == 0 else 5, precision) for i in range(len(comps))], False)
                out += f.dqt() + f.header(SOF[(kinds[0], arithmetic)])
                out += scans(f, kinds[0], False, restart, arithmetic)
            continue
        eh, ev = levels[n - 1]
        out += segment(0xDF, bytes([eh << 4 | ev]))
        ref = [expand(r, eh, ev)[:ch, :cw] for r, (cw, ch) in zip(recon, dims)]
        diff = [((s - r + 0x8000) & 0xFFFF) - 0x8000 for s, r in zip(src, ref)]
        f.planes = diff
        if lossless:
            f.planes = [d & 0xFFFF for d in diff]
            out += f.header(0xC7)
            out += lossless_scan(f, list(range(len(comps))), 0, True, restart)
            recon = [(r + d) & 0xFFFF for r, d in zip(ref, diff)]
        else:
            kind = kinds[n]
            sof = {("sequential", False): 0xC5, ("progressive", False): 0xC6, ("sequential", True): 0xCD,
                   ("progressive", True): 0xCE}[(kind, arithmetic)]
            rd = f.dct([quant_table(2 if i == 0 else 3, precision) for i in range(len(comps))], True)
            out += f.dqt() + f.header(sof)
            out += scans(f, kind, True, restart, arithmetic)
            recon = [(r + d) & 0xFFFF for r, d in zip(ref, rd)]
    return out + b"\xff\xd9", recon


def shown(recon, precision, lossless):
    """The decoder's 8-bit samples from a reconstruction modulo 2^16."""
    r = np.asarray(recon, np.int64) & 0xFFFF
    if precision < 16:
        r = np.where(r >= 0x8000, 0, r)
    return to8(np.minimum(r, (1 << precision) - 1), precision, lossless)


def ycc_to_rgb8(y, cb, cr):
    """The decoder's YCbCr to RGB (16-bit fixed point, src/jpeg.rs)."""
    y, cb, cr = [np.asarray(v, np.int64) for v in (y, cb, cr)]
    cb, cr = cb - 128, cr - 128
    r = y + ((91881 * cr + 32768) >> 16)
    g = y + ((-22554 * cb - 46802 * cr + 32768) >> 16)
    b = y + ((116130 * cb + 32768) >> 16)
    return np.clip(np.dstack([r, g, b]), 0, 255)


# ---------------------------------------------------------------- fixtures

def libjpeg(name, data, bits):
    """Write a file, and libjpeg-turbo's decode of it as the expected pixels."""
    open(name, "wb").write(data)
    d = imagecodecs.jpeg8_decode(data)
    expect(name, with_alpha(to8(d, bits)))


def twelve_bit():
    w, h = 45, 29
    rgb = photo(w, h)
    grey12 = np.round((rgb @ np.array([0.3, 0.5, 0.2])) * 4095).astype(np.uint16)
    rgb12 = np.round(rgb * 4095).astype(np.uint16)
    # libjpeg-turbo's own 12-bit sequential files.
    libjpeg("jpeg12_libjpeg_grey.jpg", imagecodecs.jpeg8_encode(grey12, level=90, bitspersample=12), 12)
    for sub in ["444", "420"]:
        data = imagecodecs.jpeg8_encode(rgb12, level=88, bitspersample=12, subsampling=sub)
        libjpeg("jpeg12_libjpeg_%s.jpg" % sub, data, 12)
    data = imagecodecs.jpeg8_encode(rgb12, level=95, bitspersample=12, optimize=True)
    libjpeg("jpeg12_libjpeg_optimized.jpg", data, 12)

    # This encoder's: progressive and arithmetic, grey and YCbCr 4:2:0.
    ycc = rgb_to_ycc(rgb, 12)
    planes420 = [ycc[:, :, 0], downsample(ycc[:, :, 1], 1, 1), downsample(ycc[:, :, 2], 1, 1)]
    comps420 = [(1, 2, 2), (2, 1, 1), (3, 1, 1)]
    for kind in ["sequential", "progressive"]:
        for arith in [False, True]:
            if kind == "sequential" and not arith:
                continue
            tag = ("arith_" if arith else "") + kind
            libjpeg("jpeg12_%s_grey.jpg" % tag, encode([grey12.astype(np.int64)], [(1, 1, 1)], 12, w, h, kind,
                                                       arith), 12)
            libjpeg("jpeg12_%s_420.jpg" % tag, encode(planes420, comps420, 12, w, h, kind, arith, app=JFIF), 12)
    libjpeg("jpeg12_progressive_420_restart.jpg",
            encode(planes420, comps420, 12, w, h, "progressive", False, restart=3, app=JFIF), 12)
    libjpeg("jpeg12_arith_sequential_restart.jpg",
            encode(planes420, comps420, 12, w, h, "sequential", True, restart=4, app=JFIF), 12)
    # The encoder at 8 bits, checked against libjpeg-turbo too.
    ycc8 = rgb_to_ycc(rgb, 8)
    libjpeg("jpeg12_encoder_check_8bit.jpg",
            encode([ycc8[:, :, 0], downsample(ycc8[:, :, 1], 1, 1), downsample(ycc8[:, :, 2], 1, 1)], comps420, 8,
                   w, h, "progressive", False, app=JFIF), 8)


def hierarchical_fixtures():
    w, h = 37, 23
    rgb = photo(w, h)
    grey8 = np.round((rgb @ np.array([0.3, 0.5, 0.2])) * 255).astype(np.int64)
    # Three DCT stages from a quarter of the size, then a lossless last frame:
    # the picture comes back exactly.
    data, rec = hierarchical([grey8], [(1, 1, 1)], 8, w, h, [(1, 1), (1, 1)], True)
    open("jpeghier_grey_dct_lossless.jpg", "wb").write(data)
    assert np.array_equal(rec[0], grey8)
    expect("jpeghier_grey_dct_lossless.jpg", with_alpha(shown(rec[0], 8, True)))
    # DCT only, progressive differential frames, a horizontal-only expansion.
    data, rec = hierarchical([grey8], [(1, 1, 1)], 8, w, h, [(1, 0), (0, 1)], False,
                             kinds=["progressive", "progressive", "sequential"])
    open("jpeghier_grey_progressive.jpg", "wb").write(data)
    expect("jpeghier_grey_progressive.jpg", with_alpha(shown(rec[0], 8, False)))
    # Arithmetic coding, restart intervals.
    data, rec = hierarchical([grey8], [(1, 1, 1)], 8, w, h, [(1, 1)], False, arithmetic=True,
                             kinds=["progressive", "sequential"], restart=2)
    open("jpeghier_grey_arith.jpg", "wb").write(data)
    expect("jpeghier_grey_arith.jpg", with_alpha(shown(rec[0], 8, False)))
    # RGB (components named R, G, B: no colour transform), lossless last frame.
    rgb8 = np.round(rgb * 255).astype(np.int64)
    planes = [rgb8[:, :, i] for i in range(3)]
    data, rec = hierarchical(planes, [(ord("R"), 1, 1), (ord("G"), 1, 1), (ord("B"), 1, 1)], 8, w, h, [(1, 1)],
                             True)
    open("jpeghier_rgb_lossless.jpg", "wb").write(data)
    assert all(np.array_equal(r, p) for r, p in zip(rec, planes))
    expect("jpeghier_rgb_lossless.jpg", with_alpha(np.dstack([shown(r, 8, True) for r in rec])))
    # YCbCr (JFIF), DCT only.
    ycc = rgb_to_ycc(rgb, 8)
    planes = [ycc[:, :, i] for i in range(3)]
    data, rec = hierarchical(planes, [(1, 1, 1), (2, 1, 1), (3, 1, 1)], 8, w, h, [(1, 1)], False, app=JFIF)
    open("jpeghier_ycbcr.jpg", "wb").write(data)
    expect("jpeghier_ycbcr.jpg", with_alpha(ycc_to_rgb8(*[shown(r, 8, False) for r in rec])))
    # 12 bits, DCT then lossless.
    grey12 = np.round((rgb @ np.array([0.3, 0.5, 0.2])) * 4095).astype(np.int64)
    data, rec = hierarchical([grey12], [(1, 1, 1)], 12, w, h, [(1, 1)], True)
    open("jpeghier_grey12_lossless.jpg", "wb").write(data)
    assert np.array_equal(rec[0], grey12)
    expect("jpeghier_grey12_lossless.jpg", with_alpha(shown(rec[0], 12, True)))
    # 16 bits, lossless all the way (a lossless first frame, then differences).
    grey16 = np.round((rgb @ np.array([0.3, 0.5, 0.2])) * 65535).astype(np.int64)
    data, rec = hierarchical([grey16], [(1, 1, 1)], 16, w, h, [(1, 1)], True, first_lossless=True)
    open("jpeghier_grey16_lossless.jpg", "wb").write(data)
    assert np.array_equal(rec[0], grey16)
    expect("jpeghier_grey16_lossless.jpg", with_alpha(shown(rec[0], 16, True)))
    # A single frame: hierarchical in name only.
    data, rec = hierarchical([grey8], [(1, 1, 1)], 8, w, h, [], False)
    open("jpeghier_one_frame.jpg", "wb").write(data)
    expect("jpeghier_one_frame.jpg", with_alpha(shown(rec[0], 8, False)))


if __name__ == "__main__":
    twelve_bit()
    hierarchical_fixtures()
