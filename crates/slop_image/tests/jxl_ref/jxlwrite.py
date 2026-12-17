"""A minimal JPEG XL codestream writer, written from the format's field
layout (ISO/IEC 18181-1), to make test files for paths no encoder at hand
produces: splines, noise, upsampling with custom weights, LF frames,
progressive passes and VarDCT frames with chroma subsampling.

It favours simplicity over size: every set of distributions is one prefix
code in which all symbols have the same length, the MA tree is one leaf
with the zero predictor, and only the coefficients asked for are coded.
libjxl (through imagecodecs) is the reference: the files must decode the
same way there and in slop_image.
"""
import numpy as np


class BitWriter:
    """Bits least significant first, as the format reads them."""

    def __init__(self):
        self.bits = []

    def w(self, v, n):
        v = int(v)
        assert 0 <= v < (1 << n) or (n == 0 and v == 0), (v, n)
        for i in range(n):
            self.bits.append((v >> i) & 1)

    def bool(self, b):
        self.w(1 if b else 0, 1)

    def u32(self, v, d):
        """`U32`: d is four of ('v', value) or ('b', bits, offset)."""
        for sel, c in enumerate(d):
            if c[0] == 'v' and c[1] == v:
                self.w(sel, 2)
                return
            if c[0] == 'b' and c[2] <= v < c[2] + (1 << c[1]):
                self.w(sel, 2)
                self.w(v - c[2], c[1])
                return
        raise ValueError(f"{v} does not fit {d}")

    def u64(self, v):
        if v == 0:
            self.w(0, 2)
        elif v <= 16:
            self.w(1, 2)
            self.w(v - 1, 4)
        elif v <= 272:
            self.w(2, 2)
            self.w(v - 17, 8)
        else:
            self.w(3, 2)
            self.w(v & 4095, 12)
            v >>= 12
            shift = 12
            while v:
                self.w(1, 1)
                if shift == 60:
                    self.w(v & 15, 4)
                    return
                self.w(v & 255, 8)
                v >>= 8
                shift += 8
            self.w(0, 1)

    def f16(self, x):
        self.w(int(np.array([x], dtype=np.float16).view(np.uint16)[0]), 16)

    def enum(self, v):
        self.u32(v, [('v', 0), ('v', 1), ('b', 4, 2), ('b', 6, 18)])

    def pad(self):
        while len(self.bits) % 8:
            self.bits.append(0)

    def extend(self, other):
        self.bits.extend(other.bits)

    def bytes(self):
        self.pad()
        return bytes(sum(b << i for i, b in enumerate(self.bits[k:k + 8])) for k in range(0, len(self.bits), 8))


def ceil_log2(x):
    return 0 if x <= 1 else (x - 1).bit_length()


def pack_signed(v):
    return 2 * v if v >= 0 else -2 * v - 1


class Entropy:
    """Symbols in `nctx` contexts, all coded with one distribution: a prefix
    code whose symbols all have the same length, and the hybrid-uint
    configuration (4, 0, 0). The contexts are only counted."""

    SPLIT = 4

    def __init__(self, nctx):
        self.nctx = nctx
        self.values = []
        self.k = None

    def add(self, ctx, v):
        assert 0 <= ctx < self.nctx and v >= 0
        self.values.append(int(v))

    def token(self, v):
        if v < (1 << self.SPLIT):
            return v, 0, 0
        n = v.bit_length() - 1
        return (1 << self.SPLIT) + n - self.SPLIT, v - (1 << n), n

    def write_histograms(self, bw):
        bw.bool(False)  # no LZ77
        if self.nctx > 1:
            bw.bool(True)  # simple context map
            bw.w(0, 2)  # 0 bits per entry: every context is cluster 0
        bw.bool(True)  # prefix codes
        bw.w(self.SPLIT, 4)  # split exponent (log_alpha_size 15)
        bw.w(0, 3)  # msb_in_token
        bw.w(0, 3)  # lsb_in_token
        top = max([self.token(v)[0] for v in self.values] + [0])
        self.k = ceil_log2(top + 1)
        if self.k == 0:
            bw.bool(False)  # alphabet size 1: symbol 0, no bits
            return
        n = self.k - 1
        bw.bool(True)
        bw.w(n, 4)
        bw.w((1 << n) - 1, n)  # 1 + 2^n + (2^n - 1) = 2^k symbols
        # Complex prefix code; the code length code has one symbol (k),
        # so every symbol gets length k without further bits.
        bw.w(0, 2)  # hskip
        for o in [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15]:
            if o == self.k:
                bw.w(7, 4)  # code length 1 (any non-zero length)
            else:
                bw.w(0, 2)

    def write_value(self, bw, v):
        t, extra, n = self.token(int(v))
        for i in reversed(range(self.k)):
            bw.w((t >> i) & 1, 1)
        bw.w(extra, n)

    def write_all(self, bw):
        for v in self.values:
            self.write_value(bw, v)


# --- Headers ----------------------------------------------------------

def size_header(bw, w, h):
    d = [('b', 9, 1), ('b', 13, 1), ('b', 18, 1), ('b', 30, 1)]
    bw.bool(False)
    bw.u32(h, d)
    bw.w(0, 3)
    bw.u32(w, d)


def image_header(w, h, xyb=False, bits=8, grey=False, up_weights=None):
    """Signature, SizeHeader, ImageMetadata and CustomTransformData.
    `up_weights` maps 2, 4 or 8 to a list of custom upsampling weights."""
    bw = BitWriter()
    bw.w(0xFF, 8)
    bw.w(0x0A, 8)
    size_header(bw, w, h)
    bw.bool(False)  # metadata not all default
    bw.bool(False)  # no extra fields
    bw.bool(False)  # integer samples
    bw.u32(bits, [('v', 8), ('v', 10), ('v', 12), ('b', 6, 1)])
    bw.bool(True)  # modular 16-bit buffers
    bw.u32(0, [('v', 0), ('v', 1), ('b', 4, 2), ('b', 12, 1)])  # no extra channels
    bw.bool(xyb)
    if grey:
        bw.bool(False)  # colour encoding not all default
        bw.bool(False)  # no ICC
        bw.enum(1)  # grey
        bw.enum(1)  # D65
        bw.bool(False)
        bw.enum(13)  # sRGB transfer
        bw.enum(0)  # perceptual
    else:
        bw.bool(True)  # sRGB
    bw.u64(0)  # extensions
    up_weights = up_weights or {}
    if not up_weights:
        bw.bool(True)  # default transform data
    else:
        bw.bool(False)
        if xyb:
            bw.bool(True)  # default opsin matrix
        mask = sum({2: 1, 4: 2, 8: 4}[k] for k in up_weights)
        bw.w(mask, 3)
        for k, n in ((2, 15), (4, 55), (8, 210)):
            if k in up_weights:
                assert len(up_weights[k]) == n
                for v in up_weights[k]:
                    bw.f16(v)
    bw.pad()
    return bw


FLAG_NOISE, FLAG_PATCHES, FLAG_SPLINES, FLAG_USE_LF_FRAME, FLAG_SKIP_LF_SMOOTHING = 1, 2, 16, 32, 128


def frame_header(xyb, modular=True, frame_type=0, flags=0, ycbcr=False, chroma=(0, 0, 0), upsampling=1,
                 group_shift=1, passes=None, lf_level=1, is_last=True, save_as_reference=0, save_before_ct=False,
                 gab=False, epf=0, x_qm=3, b_qm=2):
    """`passes`: (num_passes, shifts, downsample, last_pass). `chroma`:
    the subsampling mode of Cb, Y, Cr (0: none, 1: 2x2, 2: 2x1, 3: 1x2)."""
    bw = BitWriter()
    bw.bool(False)
    bw.w(frame_type, 2)
    bw.bool(modular)
    bw.u64(flags)
    if not xyb:
        bw.bool(ycbcr)
    if not flags & FLAG_USE_LF_FRAME:
        if ycbcr:
            for c in chroma:
                bw.w(c, 2)
        bw.u32(upsampling, [('v', 1), ('v', 2), ('v', 4), ('v', 8)])
    if modular:
        bw.w(group_shift, 2)
    if not modular and xyb:
        bw.w(x_qm, 3)
        bw.w(b_qm, 3)
    n, shifts, ds, lp = passes or (1, [], [], [])
    if frame_type != 2:
        bw.u32(n, [('v', 1), ('v', 2), ('v', 3), ('b', 3, 4)])
        if n != 1:
            bw.u32(len(ds), [('v', 0), ('v', 1), ('v', 2), ('b', 1, 3)])
            for s in shifts:
                bw.w(s, 2)
            for d in ds:
                bw.u32(d, [('v', 1), ('v', 2), ('v', 4), ('v', 8)])
            for p in lp:
                bw.u32(p, [('v', 0), ('v', 1), ('v', 2), ('b', 3, 0)])
    bw.npasses = n
    if frame_type == 1:
        bw.w(lf_level - 1, 2)
    else:
        bw.bool(False)  # no crop
    normal = frame_type in (0, 3)
    if normal:
        bw.u32(0, [('v', 0), ('v', 1), ('v', 2), ('b', 2, 3)])  # blend: replace
        bw.bool(is_last)
    else:
        is_last = False
    if frame_type != 1 and not is_last:
        bw.w(save_as_reference, 2)
    can_reference = not is_last and frame_type != 1
    if frame_type == 2 or (normal and can_reference):
        bw.bool(save_before_ct)
    bw.u32(0, [('v', 0), ('b', 4, 0), ('b', 5, 16), ('b', 10, 48)])  # no name
    # Restoration filter.
    if gab and epf == 2 and not modular:
        bw.bool(True)
    else:
        bw.bool(False)
        bw.bool(gab)
        if gab:
            bw.bool(False)  # default weights
        bw.w(epf, 2)
        if epf:
            if not modular:
                bw.bool(False)  # default sharpness LUT
            bw.bool(False)  # default channel scale
            bw.bool(False)  # default sigma parameters
            if modular:
                bw.f16(1.0)
        bw.u64(0)
    bw.u64(0)  # extensions
    return bw


def write_toc(bw, sizes):
    bw.bool(False)  # no permutation
    bw.pad()
    for s in sizes:
        bw.u32(s, [('b', 10, 0), ('b', 14, 1024), ('b', 22, 17408), ('b', 30, 4211712)])
    bw.pad()


def frame(header, sections):
    """Frame header, TOC and the sections (BitWriters, each padded)."""
    data = [s.bytes() for s in sections]
    hb = BitWriter()
    hb.extend(header)
    write_toc(hb, [len(d) for d in data])
    return hb.bytes() + b''.join(data)


# --- Modular images ---------------------------------------------------

def tree_single_leaf(bw, predictor=0):
    """An MA tree of one leaf with `predictor`; the caller writes the
    histograms of its data next."""
    e = Entropy(6)
    e.add(1, 0)  # leaf
    e.add(2, predictor)
    e.add(3, 0)  # offset
    e.add(4, 0)  # multiplier log
    e.add(5, 0)  # multiplier bits
    e.write_histograms(bw)
    e.write_all(bw)


def residuals(channels):
    """The distribution for samples coded with predictor 0 (zero): the
    values themselves."""
    e = Entropy(1)
    for c in channels:
        for v in np.asarray(c).ravel():
            e.add(0, pack_signed(int(v)))
    return e


def modular_global_tree(bw, channels_for_hist):
    """`GlobalModular`'s tree: present, one leaf, histograms from the
    samples of all the channels that will be coded with it."""
    bw.bool(True)
    tree_single_leaf(bw)
    e = residuals(channels_for_hist)
    e.write_histograms(bw)
    return e


def modular_stream(bw, channels, ent):
    """A modular stream using the global tree: header, then the samples of
    `channels` with entropy `ent` (whose distribution covers them)."""
    bw.bool(True)  # use global tree
    bw.bool(True)  # default weighted predictor parameters
    bw.u32(0, [('v', 0), ('v', 1), ('b', 4, 2), ('b', 8, 18)])  # no transforms
    for c in channels:
        for v in np.asarray(c).ravel():
            ent.write_value(bw, pack_signed(int(v)))


def lf_global_start(bw, splines=None, noise=None):
    if splines is not None:
        splines(bw)
    if noise is not None:
        for v in noise:
            bw.w(v, 10)
    bw.bool(True)  # default LF channel dequantisation


def modular_frame(channels, group_dim, fh, splines=None, noise=None):
    """A modular frame: channels that fit a group go in the global
    section, the others in pass groups (all channels are decoded in the
    last pass)."""
    h, w = np.asarray(channels[0]).shape
    gx, gy = -(-w // group_dim), -(-h // group_dim)
    npasses = getattr(fh, 'npasses', 1)
    g = BitWriter()
    lf_global_start(g, splines, noise)
    ent = modular_global_tree(g, channels)
    if gx * gy == 1 and npasses == 1:
        modular_stream(g, channels, ent)
        return frame(fh, [g])
    if gx * gy == 1:
        modular_stream(g, channels, ent)
        return frame(fh, [g, BitWriter(), BitWriter()] + [BitWriter() for _ in range(npasses)])
    g.bool(True)  # global stream: use global tree
    g.bool(True)
    g.u32(0, [('v', 0), ('v', 1), ('b', 4, 2), ('b', 8, 18)])
    # (no channel fits the global section, so no samples)
    lf_groups = -(-w // (group_dim * 8)) * -(-h // (group_dim * 8))
    secs = [g] + [BitWriter() for _ in range(lf_groups)] + [BitWriter()]
    for p in range(npasses):
        for y in range(gy):
            for x in range(gx):
                s = BitWriter()
                if p == npasses - 1:
                    part = [np.asarray(c)[y * group_dim:(y + 1) * group_dim, x * group_dim:(x + 1) * group_dim]
                            for c in channels]
                    modular_stream(s, part, ent)
                secs.append(s)
    return frame(fh, secs)


# --- Features -----------------------------------------------------------

def splines_writer(splines, quant_adjust=0):
    """`splines`: list of (control points [(x, y)...], dct [4][32] ints for
    X, Y, B, sigma)."""
    def write(bw):
        e = Entropy(6)
        e.add(2, len(splines) - 1)
        last = None
        for pts, _ in splines:
            x, y = pts[0]
            if last is None:
                e.add(1, x)
                e.add(1, y)
            else:
                e.add(1, pack_signed(x - last[0]))
                e.add(1, pack_signed(y - last[1]))
            last = (x, y)
        e.add(0, pack_signed(quant_adjust))
        for pts, dct in splines:
            e.add(3, len(pts) - 1)
            dx, dy = 0, 0
            for (ax, ay), (bx, by) in zip(pts, pts[1:]):
                ndx, ndy = bx - ax, by - ay
                e.add(4, pack_signed(ndx - dx))
                e.add(4, pack_signed(ndy - dy))
                dx, dy = ndx, ndy
            for c in range(4):
                for v in dct[c]:
                    e.add(5, pack_signed(v))
        e.write_histograms(bw)
        e.write_all(bw)
    return write


# --- VarDCT frames ------------------------------------------------------

# Per transform type: blocks wide, blocks tall.
STRATEGY_SIZE = [(1, 1), (1, 1), (1, 1), (1, 1), (2, 2), (4, 4), (1, 2), (2, 1), (1, 4), (4, 1), (2, 4), (4, 2),
                 (1, 1), (1, 1), (1, 1), (1, 1), (1, 1), (1, 1), (8, 8), (4, 8), (8, 4), (16, 16), (8, 16), (16, 8),
                 (32, 32), (16, 32), (32, 16)]


class VarDctFrame:
    """A VarDCT frame of one group.

    `lf`: three integer planes (X, Y, B order) of quantised LF, one value
    per block of each channel (subsampled channels are smaller).
    `blocks`: (bx, by, strategy, hf_mul) of each varblock, by top-left
    block. `passes`: (shift, {(bx, by, c): {k: value}}) per pass, k the
    index in the block's coefficient order (k >= the number of blocks the
    varblock covers). `shift`: (hshift, vshift) per channel X, Y, B.
    """

    def __init__(self, bw, bh, lf, blocks, passes, shift=((0, 0),) * 3, global_scale=2048, quant_lf=16, corr=None):
        self.bw, self.bh, self.lf, self.blocks, self.passes, self.shift = bw, bh, lf, blocks, passes, shift
        self.global_scale, self.quant_lf = global_scale, quant_lf
        # LfChannelCorrelation: (colour_factor, base_x, base_b, x_lf, b_lf).
        self.corr = corr

    def sections(self, use_lf_frame=False):
        """LF global, LF group, HF global and one pass group per pass; as
        one section when there is one pass."""
        lf_chans = [] if use_lf_frame else [self.lf[1], self.lf[0], self.lf[2]]
        order = sorted(self.blocks, key=lambda b: (b[1], b[0]))
        info = np.zeros((2, len(order)), dtype=np.int64)
        for i, (bx, by, s, q) in enumerate(order):
            info[0, i] = s
            info[1, i] = q - 1
        tw, th = (self.bw + 7) // 8, (self.bh + 7) // 8
        meta = [np.zeros((th, tw)), np.zeros((th, tw)), info, np.zeros((self.bh, self.bw))]
        ent = residuals(lf_chans + meta)
        g = BitWriter()
        g.bool(True)  # default LF dequantisation
        g.u32(self.global_scale, [('b', 11, 1), ('b', 11, 2049), ('b', 12, 4097), ('b', 16, 8193)])
        g.u32(self.quant_lf, [('v', 16), ('b', 5, 1), ('b', 8, 1), ('b', 16, 1)])
        g.bool(True)  # default block context map
        if self.corr is None:
            g.bool(True)  # default LF channel correlation
        else:
            cf, bx, bb, xl, bl = self.corr
            g.bool(False)
            g.u32(cf, [('v', 84), ('v', 256), ('b', 8, 2), ('b', 16, 258)])
            g.f16(bx)
            g.f16(bb)
            g.w(xl, 8)
            g.w(bl, 8)
        g.bool(True)  # global tree
        tree_single_leaf(g)
        ent.write_histograms(g)
        # (no global modular channels)
        lg = BitWriter()
        if not use_lf_frame:
            lg.w(0, 2)  # extra precision
            modular_stream(lg, lf_chans, ent)
        lg.w(len(order) - 1, ceil_log2(self.bw * self.bh))
        modular_stream(lg, meta, ent)
        hg = BitWriter()
        hg.bool(True)  # default dequantisation matrices
        # number of HF presets: ceil_log2(1 group) = 0 bits
        groups = []
        for _, coeffs in self.passes:
            hg.u32(0, [('v', 0x5F), ('v', 0x13), ('v', 0), ('b', 13, 0)])  # natural orders
            e = Entropy(495 * 15)
            self.coeff_values(order, coeffs, e)
            e.write_histograms(hg)
            p = BitWriter()
            e.write_all(p)
            groups.append(p)
        secs = [g, lg, hg] + groups
        if len(self.passes) > 1:
            return secs
        one = BitWriter()
        for s in secs:
            one.extend(s)
        return [one]

    def coeff_values(self, order, coeffs, e):
        for bx, by, s, q in order:
            cx, cy = STRATEGY_SIZE[s]
            ncov = cx * cy
            for c in (1, 0, 2):
                hs, vs = self.shift[c]
                if bx & ((1 << hs) - 1) or by & ((1 << vs) - 1):
                    continue
                block = coeffs.get((bx, by, c), {})
                nz = sorted(k for k, v in block.items() if v)
                assert all(ncov <= k < 64 * ncov for k in nz)
                e.add(0, len(nz))
                if nz:
                    for k in range(ncov, nz[-1] + 1):
                        e.add(0, pack_signed(block.get(k, 0)))
