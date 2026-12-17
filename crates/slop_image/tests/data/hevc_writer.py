#!/usr/bin/env python3
"""A small HEVC (H.265) intra bitstream writer, for tests.

It writes the syntax that x265 never produces (tiles, PCM, dependent slice
segments, the range-extension coding tools, CABAC bypass alignment) with
random content: every syntax element is drawn at random, within the limits
of the specification, and coded with a CABAC encoder written from H.265
9.3 (the informative encoder of 9.3.5). The writer does not reconstruct the
picture; another decoder does (see hevc_generate.py: FFmpeg's hevc decoder,
NVDEC as a second opinion).

    python hevc_writer.py [outdir] [--only name,name]

writes `hevc_w_<name>.hevcfx` fixtures in the format of hevc_generate.py.
"""
import os
import random
import re
import struct
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
CABAC_RS = os.path.join(HERE, "..", "..", "src", "hevc", "cabac.rs")


def _tables():
    """rangeTabLps, transIdxLps and the initValues of I slices: the
    specification's tables, read from the decoder's source so that they are
    typed once."""
    src = open(CABAC_RS).read()

    def array(name):
        body = src[src.index(name):]
        body = body[body.index("= [") + 3:]
        depth, end = 1, 0
        for i, ch in enumerate(body):
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    end = i
                    break
        body = re.sub(r"//[^\n]*", "", body[:end])
        return [int(v) for v in re.findall(r"\d+", body)]

    r = array("static RANGE_LPS")
    rl = [r[i * 4:i * 4 + 4] for i in range(64)]
    return rl, array("static TRANS_LPS"), array("static INIT_VALUES")


RANGE_LPS, TRANS_LPS, INIT_VALUES = _tables()

# Context layout (same order as the decoder's, see cabac.rs).
SAO_MERGE, SAO_TYPE, SPLIT_CU, TRANSQUANT_BYPASS, PART_MODE = 0, 1, 2, 5, 6
PREV_INTRA_LUMA, INTRA_CHROMA, SPLIT_TRANSFORM, CBF_LUMA, CBF_CHROMA = 7, 8, 9, 12, 14
CU_QP_DELTA, CQP_OFF_FLAG, CQP_OFF_IDX, TRANSFORM_SKIP = 19, 21, 22, 23
LAST_X, LAST_Y, CODED_SUB_BLOCK, SIG_COEFF, GREATER1, GREATER2 = 25, 43, 61, 65, 109, 133
LOG2_RES_SCALE, RES_SCALE_SIGN = 139, 147
assert len(INIT_VALUES) == 149


def init_contexts(qp):
    qp = min(max(qp, 0), 51)
    out = []
    for v in INIT_VALUES:
        m = (v >> 4) * 5 - 45
        n = ((v & 15) << 3) - 16
        pre = min(max(((m * qp) >> 4) + n, 1), 126)
        out.append([pre - 64, 1] if pre > 63 else [63 - pre, 0])
    return out


class Bits:
    def __init__(self):
        self.b = []

    def u(self, n, v):
        assert 0 <= v < (1 << n) or n == 0, (n, v)
        for i in reversed(range(n)):
            self.b.append((v >> i) & 1)

    def flag(self, v):
        self.b.append(1 if v else 0)

    def ue(self, v):
        assert v >= 0
        v += 1
        n = v.bit_length()
        self.u(n - 1, 0)
        self.u(n, v)

    def se(self, v):
        self.ue(2 * v - 1 if v > 0 else -2 * v)

    def align_zero(self):
        while len(self.b) % 8:
            self.b.append(0)

    def trailing(self):
        self.b.append(1)
        self.align_zero()

    def bytes(self):
        assert len(self.b) % 8 == 0
        out = bytearray()
        for i in range(0, len(self.b), 8):
            v = 0
            for bit in self.b[i:i + 8]:
                v = v << 1 | bit
            out.append(v)
        return bytes(out)


def escape(rbsp):
    """Emulation prevention (7.4.2): returns the bytes and, for each input
    byte, its position in the output."""
    out, pos, zeros = bytearray(), [], 0
    for b in rbsp:
        if zeros >= 2 and b <= 3:
            out.append(3)
            zeros = 0
        pos.append(len(out))
        out.append(b)
        zeros = zeros + 1 if b == 0 else 0
    return bytes(out), pos


def nal(kind, rbsp):
    return bytes([kind << 1, 1]) + escape(rbsp)[0]


class Cabac:
    """The arithmetic encoder of 9.3.5 (informative in the specification)."""

    def __init__(self, out):
        self.out = out
        self.start()

    def start(self):
        self.low, self.range, self.first, self.outstanding = 0, 510, True, 0

    def put(self, b):
        if self.first:
            self.first = False
        else:
            self.out.append(b)
        while self.outstanding:
            self.out.append(1 - b)
            self.outstanding -= 1

    def renorm(self):
        while self.range < 256:
            if self.low < 256:
                self.put(0)
            elif self.low >= 512:
                self.low -= 512
                self.put(1)
            else:
                self.low -= 256
                self.outstanding += 1
            self.range <<= 1
            self.low <<= 1

    def decision(self, ctx, b):
        s, mps = ctx
        lps = RANGE_LPS[s][(self.range >> 6) & 3]
        self.range -= lps
        if b != mps:
            self.low += self.range
            self.range = lps
            if s == 0:
                ctx[1] = 1 - mps
            ctx[0] = TRANS_LPS[s]
        else:
            ctx[0] = min(s + 1, 62)
        self.renorm()

    def bypass(self, b):
        self.low <<= 1
        if b:
            self.low += self.range
        if self.low >= 1024:
            self.put(1)
            self.low -= 1024
        elif self.low < 512:
            self.put(0)
        else:
            self.low -= 512
            self.outstanding += 1

    def bypass_bits(self, n, v):
        for i in reversed(range(n)):
            self.bypass((v >> i) & 1)

    def terminate(self, b):
        self.range -= 2
        if b:
            self.low += self.range
            self.range = 2
            self.renorm()
            self.put((self.low >> 9) & 1)
            v = ((self.low >> 7) & 3) | 1
            self.out += [v >> 1, v & 1]
        else:
            self.renorm()

    def align_bypass(self):
        """cabac_bypass_alignment (9.3.4.3.6): ivlCurrRange = 256."""
        self.range = 256


# --- scans (6.5.3 to 6.5.5) ---------------------------------------------------

def diag_scan(n):
    out, x, y = [], 0, 0
    while len(out) < n * n:
        while y >= 0:
            if x < n and y < n:
                out.append((x, y))
            y -= 1
            x += 1
        y, x = x, 0
    return out


def scan(n, idx):
    if idx == 0:
        return diag_scan(n)
    if idx == 1:
        return [(x, y) for y in range(n) for x in range(n)]
    return [(x, y) for x in range(n) for y in range(n)]


CTX_IDX_MAP = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8]

# Table 8-3: intra prediction mode for 4:2:2 chroma.
MODE_422 = [0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24, 24,
            25, 25, 26, 27, 27, 28, 28, 29, 29, 30, 31]


def default_cfg():
    return dict(
        w=64, h=48, chroma=1, bd=8, ctb=4, min_cb=3, min_tb=2, max_tb=4, depth_intra=1,
        crop=(0, 0, 0, 0),  # left, right, top, bottom, in units of SubWidthC / SubHeightC
        pcm=None,  # (bits_y, bits_c, min_log2, max_log2, loop_filter_disabled)
        sao=True, strong=True, sps_scaling=None, pps_scaling=None,  # None, "default" or "random"
        sign_hiding=True, tskip=False, ts_max=2, qp_delta_depth=None, cb_off=0, cr_off=0,
        slice_offsets=False, bypass=False, tiles=None, wpp=False, across_slices=True,
        deblock_control=False, deblock=(False, 0, 0), override=False, dep_slices=False,
        segments=None,  # [(first CTB in tile scan, dependent), ...]
        rotation=False, ts_ctx=False, rdpcm=False, smoothing_off=False, rice=False, align=False,
        ccp=False, cqp_list=None,  # (depth, [(cb, cr), ...])
        sao_scale=(0, 0), init_qp=30, slice_qp=None, constrained=False, seed=1,
        p_split=0.5, p_bypass=0.3, p_pcm=0.3, p_tskip=0.4, big_levels=0.05, density=0.5,
    )


class Writer:
    def __init__(self, **kw):
        c = default_cfg()
        for k in kw:
            assert k in c, k
        c.update(kw)
        self.c = c
        self.rng = random.Random(c["seed"])
        self.W, self.H = c["w"], c["h"]
        self.cat = c["chroma"]
        self.sw = 2 if self.cat in (1, 2) else 1
        self.sh = 2 if self.cat == 1 else 1
        self.ctb_log2 = c["ctb"]
        self.ctb = 1 << self.ctb_log2
        self.wc = -(-self.W // self.ctb)
        self.hc = -(-self.H // self.ctb)
        assert self.W % (1 << c["min_cb"]) == 0 and self.H % (1 << c["min_cb"]) == 0
        self.layout()
        self.depth4 = {}
        self.mode4 = {}
        self.ctb_slice = {}

    # --- picture layout (6.5.1) ----------------------------------------------

    def layout(self):
        t = self.c["tiles"]
        if t is None:
            cols, rows = [self.wc], [self.hc]
        else:
            cols, rows = t[0], t[1]
            if isinstance(cols, int):
                cols = [((i + 1) * self.wc) // cols - (i * self.wc) // cols for i in range(cols)]
            if isinstance(rows, int):
                rows = [((i + 1) * self.hc) // rows - (i * self.hc) // rows for i in range(rows)]
            assert sum(cols) == self.wc and sum(rows) == self.hc, (cols, rows)
        self.cols, self.rows = cols, rows
        colbd = [sum(cols[:i]) for i in range(len(cols) + 1)]
        rowbd = [sum(rows[:i]) for i in range(len(rows) + 1)]
        n = self.wc * self.hc
        self.rs2ts = [0] * n
        self.tile = [0] * n
        self.tile_x0 = [0] * n
        for rs in range(n):
            x, y = rs % self.wc, rs // self.wc
            ti = max(i for i in range(len(cols)) if colbd[i] <= x)
            tj = max(j for j in range(len(rows)) if rowbd[j] <= y)
            v = 0
            for i in range(ti):
                v += rows[tj] * cols[i]
            for j in range(tj):
                v += self.wc * rows[j]
            v += (y - rowbd[tj]) * cols[ti] + x - colbd[ti]
            self.rs2ts[rs] = v
            self.tile[rs] = tj * len(cols) + ti
            self.tile_x0[rs] = colbd[ti]
        self.ts2rs = [0] * n
        for rs, ts in enumerate(self.rs2ts):
            self.ts2rs[ts] = rs

    def zaddr(self, x, y):
        rs = (y >> self.ctb_log2) * self.wc + (x >> self.ctb_log2)
        x4, y4 = (x & (self.ctb - 1)) >> 2, (y & (self.ctb - 1)) >> 2
        m = 0
        for i in range(self.ctb_log2 - 2):
            m |= ((x4 >> i) & 1) << (2 * i) | ((y4 >> i) & 1) << (2 * i + 1)
        return (self.rs2ts[rs] << (2 * (self.ctb_log2 - 2))) + m

    def avail(self, xc, yc, xn, yn):
        """6.4.1, z-scan order availability."""
        if xn < 0 or yn < 0 or xn >= self.W or yn >= self.H:
            return False
        if self.zaddr(xn, yn) > self.zaddr(xc, yc):
            return False
        rn = (yn >> self.ctb_log2) * self.wc + (xn >> self.ctb_log2)
        rc = (yc >> self.ctb_log2) * self.wc + (xc >> self.ctb_log2)
        return self.ctb_slice.get(rn) == self.ctb_slice.get(rc) and self.tile[rn] == self.tile[rc]

    def fill(self, m, x0, y0, n, v):
        for y in range(y0, min(y0 + n, self.H), 4):
            for x in range(x0, min(x0 + n, self.W), 4):
                m[(x >> 2, y >> 2)] = v

    # --- parameter sets ------------------------------------------------------

    def rext(self):
        c = self.c
        return (c["chroma"] not in (0, 1) or c["bd"] > 10 or c["rotation"] or c["ts_ctx"] or c["rdpcm"]
                or c["smoothing_off"] or c["rice"] or c["align"] or c["ccp"] or c["cqp_list"]
                or c["ts_max"] != 2 or c["sao_scale"] != (0, 0) or (c["chroma"] == 0 and c["bd"] > 8))

    def ptl(self, b):
        c = self.c
        if self.rext():
            idc = 4
        elif c["bd"] > 8:
            idc = 2
        else:
            idc = 1
        b.u(2, 0)
        b.u(1, 0)
        b.u(5, idc)
        for j in range(32):
            b.flag(j == idc or (idc == 1 and j == 2))
        b.u(4, 0b1001)  # progressive, not interlaced, not non-packed, frame only
        if idc == 4:
            bd = c["bd"]
            b.flag(bd <= 12)  # max_12bit
            b.flag(bd <= 10)  # max_10bit
            b.flag(bd <= 8)  # max_8bit
            b.flag(c["chroma"] <= 2)  # max_422chroma
            b.flag(c["chroma"] <= 1)  # max_420chroma
            b.flag(c["chroma"] == 0)  # max_monochrome
            b.flag(1)  # intra
            b.flag(0)  # one_picture_only
            b.flag(0)  # lower_bit_rate
            b.u(34, 0)
        else:
            b.u(43, 0)
        b.u(1, 0)
        b.u(8, 120)

    def vps(self):
        b = Bits()
        b.u(4, 0)
        b.u(1, 1)
        b.u(1, 1)
        b.u(6, 0)
        b.u(3, 0)
        b.u(1, 1)
        b.u(16, 0xFFFF)
        self.ptl(b)
        b.u(1, 1)
        b.ue(0)
        b.ue(0)
        b.ue(0)
        b.u(6, 0)
        b.ue(0)
        b.u(1, 0)
        b.u(1, 0)
        b.trailing()
        return nal(32, b.bytes())

    def scaling_list_data(self, b, kind):
        if kind == "default":
            return
        rng = self.rng
        for size in range(4):
            step = 3 if size == 3 else 1
            for matrix in range(0, 6, step):
                pred = matrix > 0 and rng.random() < 0.3 or rng.random() < 0.1
                b.flag(not pred)
                if pred:
                    # refMatrixId = matrixId - delta * step; delta 0 means the default list.
                    b.ue(rng.randrange(0, matrix // step + 1))
                    continue
                nxt = 8
                coefs = min(64, 1 << (4 + (size << 1)))
                if size > 1:
                    dc = rng.randrange(1, 64)
                    b.se(dc - 8)
                    nxt = dc
                for _ in range(coefs):
                    target = rng.randrange(4, 60)
                    d = target - nxt
                    d = (d + 128) % 256 - 128
                    b.se(d)
                    nxt = (nxt + d + 256) % 256

    def sps(self):
        c = self.c
        b = Bits()
        b.u(4, 0)
        b.u(3, 0)
        b.u(1, 1)
        self.ptl(b)
        b.ue(0)
        b.ue(c["chroma"])
        if c["chroma"] == 3:
            b.flag(0)
        b.ue(self.W)
        b.ue(self.H)
        crop = c["crop"]
        b.flag(any(crop))
        if any(crop):
            for v in crop:
                b.ue(v)
        b.ue(c["bd"] - 8)
        b.ue(c["bd"] - 8)
        b.ue(4)
        b.u(1, 1)
        b.ue(0)
        b.ue(0)
        b.ue(0)
        b.ue(c["min_cb"] - 3)
        b.ue(c["ctb"] - c["min_cb"])
        b.ue(c["min_tb"] - 2)
        b.ue(c["max_tb"] - c["min_tb"])
        b.ue(0)
        b.ue(c["depth_intra"])
        b.flag(c["sps_scaling"] is not None or c["pps_scaling"] is not None)
        if c["sps_scaling"] is not None or c["pps_scaling"] is not None:
            b.flag(c["sps_scaling"] == "random")
            if c["sps_scaling"] == "random":
                self.scaling_list_data(b, "random")
        b.flag(0)  # amp
        b.flag(c["sao"])
        b.flag(c["pcm"] is not None)
        if c["pcm"]:
            by, bc, lo, hi, nolf = c["pcm"]
            b.u(4, by - 1)
            b.u(4, bc - 1)
            b.ue(lo - 3)
            b.ue(hi - lo)
            b.flag(nolf)
        b.ue(0)  # num_short_term_ref_pic_sets
        b.flag(0)  # long_term_ref_pics_present
        b.flag(0)  # sps_temporal_mvp
        b.flag(c["strong"])
        b.flag(0)  # vui
        rext = self.rext()
        b.flag(rext)
        if rext:
            b.flag(1)
            b.flag(0)
            b.flag(0)
            b.flag(0)
            b.u(4, 0)
            b.flag(c["rotation"])
            b.flag(c["ts_ctx"])
            b.flag(c["rdpcm"])
            b.flag(0)  # explicit_rdpcm (inter only)
            b.flag(0)  # extended_precision_processing
            b.flag(c["smoothing_off"])
            b.flag(0)  # high_precision_offsets (inter only)
            b.flag(c["rice"])
            b.flag(c["align"])
        b.trailing()
        return nal(33, b.bytes())

    def pps(self):
        c = self.c
        b = Bits()
        b.ue(0)
        b.ue(0)
        b.flag(c["dep_slices"])
        b.flag(0)  # output_flag_present
        b.u(3, 0)
        b.flag(c["sign_hiding"])
        b.flag(0)  # cabac_init_present
        b.ue(0)
        b.ue(0)
        b.se(c["init_qp"] - 26)
        b.flag(c["constrained"])
        b.flag(c["tskip"])
        b.flag(c["qp_delta_depth"] is not None)
        if c["qp_delta_depth"] is not None:
            b.ue(c["qp_delta_depth"])
        b.se(c["cb_off"])
        b.se(c["cr_off"])
        b.flag(c["slice_offsets"])
        b.flag(0)
        b.flag(0)
        b.flag(c["bypass"])
        b.flag(c["tiles"] is not None)
        b.flag(c["wpp"])
        if c["tiles"] is not None:
            cols, rows, uniform, across = c["tiles"]
            b.ue(len(self.cols) - 1)
            b.ue(len(self.rows) - 1)
            b.flag(uniform)
            if not uniform:
                for v in self.cols[:-1]:
                    b.ue(v - 1)
                for v in self.rows[:-1]:
                    b.ue(v - 1)
            b.flag(across)
        b.flag(c["across_slices"])
        b.flag(c["deblock_control"])
        if c["deblock_control"]:
            b.flag(c["override"])
            dis, beta, tc = c["deblock"]
            b.flag(dis)
            if not dis:
                b.se(beta)
                b.se(tc)
        b.flag(c["pps_scaling"] is not None)
        if c["pps_scaling"] is not None:
            self.scaling_list_data(b, "random")
        b.flag(0)  # lists_modification
        b.ue(0)  # log2_parallel_merge_level_minus2
        b.flag(0)  # slice_segment_header_extension
        rext = c["ts_max"] != 2 or c["ccp"] or c["cqp_list"] or c["sao_scale"] != (0, 0)
        b.flag(rext)
        if rext:
            b.flag(1)
            b.flag(0)
            b.flag(0)
            b.flag(0)
            b.u(4, 0)
            if c["tskip"]:
                b.ue(c["ts_max"] - 2)
            b.flag(c["ccp"])
            b.flag(c["cqp_list"] is not None)
            if c["cqp_list"] is not None:
                depth, lst = c["cqp_list"]
                b.ue(depth)
                b.ue(len(lst) - 1)
                for cb, cr in lst:
                    b.se(cb)
                    b.se(cr)
            b.ue(c["sao_scale"][0])
            b.ue(c["sao_scale"][1])
        b.trailing()
        return nal(34, b.bytes())

    # --- slices --------------------------------------------------------------

    def slice_params(self):
        c, rng = self.c, self.rng
        s = {}
        s["sao_luma"] = c["sao"] and rng.random() < 0.8
        s["sao_chroma"] = c["sao"] and self.cat != 0 and rng.random() < 0.8
        s["qp"] = c["slice_qp"] if c["slice_qp"] is not None else rng.randrange(18, 40)
        s["cb"] = rng.randrange(-4, 5) if c["slice_offsets"] else 0
        s["cr"] = rng.randrange(-4, 5) if c["slice_offsets"] else 0
        s["cqp"] = c["cqp_list"] is not None and rng.random() < 0.8
        dis, beta, tc = c["deblock"]
        s["override"] = c["override"] and rng.random() < 0.7
        if s["override"]:
            dis = rng.random() < 0.2
            beta, tc = rng.randrange(-6, 7), rng.randrange(-6, 7)
        s["deblock"] = (dis, beta, tc)
        s["across"] = c["across_slices"] and rng.random() < 0.5
        return s

    def slice_header(self, first, dependent, addr, s, entries):
        c = self.c
        b = Bits()
        b.flag(first)
        b.flag(0)  # no_output_of_prior_pics
        b.ue(0)
        if not first:
            if c["dep_slices"]:
                b.flag(dependent)
            n = self.wc * self.hc
            b.u((n - 1).bit_length(), addr)
        if not dependent:
            b.ue(2)  # I slice
            if c["sao"]:
                b.flag(s["sao_luma"])
                if self.cat != 0:
                    b.flag(s["sao_chroma"])
            b.se(s["qp"] - c["init_qp"])
            if c["slice_offsets"]:
                b.se(s["cb"])
                b.se(s["cr"])
            if c["cqp_list"] is not None:
                b.flag(s["cqp"])
            if c["override"]:
                b.flag(s["override"])
            if s["override"]:
                dis, beta, tc = s["deblock"]
                b.flag(dis)
                if not dis:
                    b.se(beta)
                    b.se(tc)
            if c["across_slices"] and (s["sao_luma"] or s["sao_chroma"] or not s["deblock"][0]):
                b.flag(s["across"])
        if c["tiles"] is not None or c["wpp"]:
            b.ue(len(entries))
            if entries:
                bits = max(max(entries).bit_length(), 1)
                b.ue(bits - 1)
                for e in entries:
                    b.u(bits, e - 1)
        b.trailing()  # byte_alignment()
        return b

    def picture(self):
        """Returns [vps, sps, pps], [slice segment NAL units]."""
        c = self.c
        n = self.wc * self.hc
        segs = c["segments"] or [(0, False)]
        assert segs[0] == (0, False)
        out = []
        self.wpp_store = self.ds_store = None
        for k, (start, dep) in enumerate(segs):
            end = segs[k + 1][0] if k + 1 < len(segs) else n
            if not dep:
                self.s = self.slice_params()
                self.slice_addr = self.ts2rs[start]
            subs = [[]]
            self.cab = Cabac(subs[-1])
            for ts in range(start, end):
                rs = self.ts2rs[ts]
                self.ctb_slice[rs] = self.slice_addr
                self.start_ctu(ts, ts == start, dep)
                self.ctu(rs)
                last = ts == end - 1
                self.cab.terminate(1 if last else 0)
                x = rs % self.wc
                if c["wpp"] and x == self.tile_x0[rs] + 1:
                    self.wpp_store = self.snapshot()
                if last:
                    if c["dep_slices"]:
                        self.ds_store = self.snapshot()
                    self.pad(subs[-1])
                    break
                nrs = self.ts2rs[ts + 1]
                if self.tile[nrs] != self.tile[rs] or (c["wpp"] and nrs % self.wc == self.tile_x0[nrs]):
                    self.cab.terminate(1)  # end_of_subset_one_bit
                    self.pad(subs[-1])
                    subs.append([])
                    self.cab = Cabac(subs[-1])
            out.append(self.slice_nal(start == 0, dep, self.ts2rs[start], subs))
        return [self.vps(), self.sps(), self.pps()], out

    @staticmethod
    def pad(bits):
        while len(bits) % 8:
            bits.append(0)

    def slice_nal(self, first, dep, addr, subs):
        datas = []
        for s in subs:
            b = Bits()
            b.b = s
            datas.append(b.bytes())
        entries = [len(d) for d in datas[:-1]]
        for _ in range(10):
            hdr = self.slice_header(first, dep, addr, self.s, entries).bytes()
            rbsp = hdr + b"".join(datas)
            esc, pos = escape(rbsp)
            starts, p = [], len(hdr)
            for d in datas:
                starts.append(p)
                p += len(d)
            real = [pos[starts[i + 1]] - pos[starts[i]] for i in range(len(datas) - 1)]
            if real == entries:
                return bytes([19 << 1, 1]) + esc
            entries = real
        raise RuntimeError("entry points do not settle")

    def snapshot(self):
        return [list(x) for x in self.ctx], list(self.stat)

    def restore(self, snap):
        self.ctx = [list(x) for x in snap[0]]
        self.stat = list(snap[1])

    def init(self):
        self.ctx = init_contexts(self.s["qp"])
        self.stat = [0, 0, 0, 0]

    def start_ctu(self, ts, first_in_seg, dep):
        """9.3.1: initialisation and synchronisation of the context variables."""
        rs = self.ts2rs[ts]
        x, y = rs % self.wc, rs // self.wc
        first_in_tile = ts == 0 or self.tile[self.ts2rs[ts - 1]] != self.tile[rs]
        if first_in_tile:
            self.init()
        elif self.c["wpp"] and x == self.tile_x0[rs]:
            x0, y0 = x << self.ctb_log2, y << self.ctb_log2
            if self.avail(x0, y0, x0 + self.ctb, y0 - self.ctb):
                self.restore(self.wpp_store)
            else:
                self.init()
        elif first_in_seg:
            if dep:
                self.restore(self.ds_store)
            else:
                self.init()

    # --- coding tree unit ----------------------------------------------------

    def d(self, ctx, b):
        self.cab.decision(self.ctx[ctx], 1 if b else 0)

    def ctu(self, rs):
        rx, ry = rs % self.wc, rs // self.wc
        if self.s["sao_luma"] or self.s["sao_chroma"]:
            self.sao(rs, rx, ry)
        self.quadtree(rx << self.ctb_log2, ry << self.ctb_log2, self.ctb_log2, 0)

    def sao(self, rs, rx, ry):
        rng, cab = self.rng, self.cab
        if rx > 0 and rs > self.slice_addr and self.tile[rs - 1] == self.tile[rs]:
            m = rng.random() < 0.3
            self.d(SAO_MERGE, m)
            if m:
                return
        if ry > 0 and rs - self.wc >= self.slice_addr and self.tile[rs - self.wc] == self.tile[rs]:
            m = rng.random() < 0.3
            self.d(SAO_MERGE, m)
            if m:
                return
        kind = [0, 0, 0]
        for ci in range(3 if self.cat else 1):
            if not ((self.s["sao_luma"] and ci == 0) or (self.s["sao_chroma"] and ci > 0)):
                continue
            if ci < 2:
                kind[ci] = rng.randrange(3)
                self.d(SAO_TYPE, kind[ci] != 0)
                if kind[ci]:
                    cab.bypass(kind[ci] == 2)
            else:
                kind[2] = kind[1]
            if not kind[ci]:
                continue
            cmax = (1 << (min(self.c["bd"], 10) - 5)) - 1
            offs = [rng.randrange(cmax + 1) for _ in range(4)]
            for v in offs:
                for i in range(v):
                    cab.bypass(1)
                if v < cmax:
                    cab.bypass(0)
            if kind[ci] == 1:
                for v in offs:
                    if v:
                        cab.bypass(rng.random() < 0.5)
                cab.bypass_bits(5, rng.randrange(32))
            elif ci < 2:
                cab.bypass_bits(2, rng.randrange(4))

    def quadtree(self, x0, y0, log2, depth):
        c, rng = self.c, self.rng
        size = 1 << log2
        if x0 + size <= self.W and y0 + size <= self.H and log2 > c["min_cb"]:
            split = rng.random() < c["p_split"]
            inc = 0
            if self.avail(x0, y0, x0 - 1, y0) and self.depth4[((x0 - 1) >> 2, y0 >> 2)] > depth:
                inc += 1
            if self.avail(x0, y0, x0, y0 - 1) and self.depth4[(x0 >> 2, (y0 - 1) >> 2)] > depth:
                inc += 1
            self.d(SPLIT_CU + inc, split)
        else:
            split = log2 > c["min_cb"]
        if c["qp_delta_depth"] is not None and log2 >= self.ctb_log2 - c["qp_delta_depth"]:
            self.qp_coded = False
        if self.s["cqp"] and log2 >= self.ctb_log2 - c["cqp_list"][0]:
            self.cqp_coded = False
        if split:
            h = size >> 1
            for dy in (0, h):
                for dx in (0, h):
                    if x0 + dx < self.W and y0 + dy < self.H:
                        self.quadtree(x0 + dx, y0 + dy, log2 - 1, depth + 1)
        else:
            self.coding_unit(x0, y0, log2, depth)

    def coding_unit(self, x0, y0, log2, depth):
        c, rng = self.c, self.rng
        n = 1 << log2
        bypass = False
        if c["bypass"]:
            bypass = rng.random() < c["p_bypass"]
            self.d(TRANSQUANT_BYPASS, bypass)
        split = False
        if log2 == c["min_cb"]:
            split = rng.random() < 0.5
            self.d(PART_MODE, not split)
        self.fill(self.depth4, x0, y0, n, depth)
        pcm = False
        if not split and c["pcm"] and c["pcm"][2] <= log2 <= c["pcm"][3]:
            pcm = rng.random() < c["p_pcm"]
            self.cab.terminate(1 if pcm else 0)
        if pcm:
            self.pcm_samples(log2)
            self.fill(self.mode4, x0, y0, n, 1)
            return
        cu = dict(x0=x0, y0=y0, log2=log2, bypass=bypass, split=split,
                  max_depth=c["depth_intra"] + (1 if split else 0))
        self.intra_modes(cu)
        self.transform_tree(cu, x0, y0, x0, y0, log2, 0, 0, None, None)

    def pcm_samples(self, log2):
        out = self.cab.out
        self.pad(out)  # pcm_alignment_zero_bit
        by, bc = self.c["pcm"][0], self.c["pcm"][1]
        b = Bits()
        b.b = out
        for _ in range(1 << (2 * log2)):
            b.u(by, self.rng.randrange(1 << by))
        if self.cat:
            for _ in range((2 << (2 * log2)) // (self.sw * self.sh)):
                b.u(bc, self.rng.randrange(1 << bc))
        assert len(out) % 8 == 0
        self.cab.start()

    def intra_modes(self, cu):
        rng, cab = self.rng, self.cab
        n = 1 << cu["log2"]
        npb, pb = (4, n // 2) if cu["split"] else (1, n)
        prev = [rng.random() < 0.5 for _ in range(npb)]
        for p in prev:
            self.d(PREV_INTRA_LUMA, p)
        luma = []
        for i in range(npb):
            xp, yp = cu["x0"] + (i & 1) * pb, cu["y0"] + (i >> 1) * pb

            def cand(xn, yn, above):
                if not self.avail(xp, yp, xn, yn):
                    return 1
                if above and yn < ((yp >> self.ctb_log2) << self.ctb_log2):
                    return 1
                return self.mode4[(xn >> 2, yn >> 2)]

            a, b = cand(xp - 1, yp, False), cand(xp, yp - 1, True)
            if a == b:
                lst = [0, 1, 26] if a < 2 else [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)]
            else:
                if a != 0 and b != 0:
                    c3 = 0
                elif a != 1 and b != 1:
                    c3 = 1
                else:
                    c3 = 26
                lst = [a, b, c3]
            if prev[i]:
                idx = rng.randrange(3)
                cab.bypass(idx > 0)
                if idx > 0:
                    cab.bypass(idx > 1)
                mode = lst[idx]
            else:
                rem = rng.randrange(32)
                cab.bypass_bits(5, rem)
                mode = rem
                for cnd in sorted(lst):
                    if mode >= cnd:
                        mode += 1
            luma.append(mode)
            self.fill(self.mode4, xp, yp, pb, mode)
        cu["chroma_mode"], cu["dm"] = [], []
        if self.cat == 0:
            return
        for i in range(npb if self.cat == 3 else 1):
            syn = rng.randrange(5)
            self.d(INTRA_CHROMA, syn != 4)
            if syn != 4:
                cab.bypass_bits(2, syn)
            m = [0, 26, 10, 1, luma[i]][syn]
            if syn < 4 and m == luma[i]:
                m = 34
            if self.cat == 2:
                m = MODE_422[m]
            cu["chroma_mode"].append(m)
            cu["dm"].append(syn == 4)

    def transform_tree(self, cu, x0, y0, xb, yb, log2, depth, blk, pcb, pcr):
        c, rng = self.c, self.rng
        if log2 <= c["max_tb"] and log2 > c["min_tb"] and depth < cu["max_depth"] and not (cu["split"] and depth == 0):
            split = rng.random() < 0.4
            self.d(SPLIT_TRANSFORM + 5 - log2, split)
        else:
            split = log2 > c["max_tb"] or (cu["split"] and depth == 0)
        cb, cr = [False, False], [False, False]
        if (log2 > 2 and self.cat != 0) or self.cat == 3:
            two = self.cat == 2 and (not split or log2 == 3)
            for flags, parent in ((cb, pcb), (cr, pcr)):
                if depth == 0 or parent[0]:
                    for t in range(2 if two else 1):
                        flags[t] = rng.random() < 0.6
                        self.d(CBF_CHROMA + depth, flags[t])
        if split:
            h = 1 << (log2 - 1)
            for i in range(4):
                self.transform_tree(cu, x0 + (i & 1) * h, y0 + (i >> 1) * h, x0, y0, log2 - 1, depth + 1, i, cb, cr)
        else:
            luma = rng.random() < 0.7
            self.d(CBF_LUMA + (1 if depth == 0 else 0), luma)
            self.transform_unit(cu, x0, y0, xb, yb, log2, blk, luma, cb, cr, pcb, pcr)

    def chroma_pb(self, cu, x0, y0):
        if cu["split"] and self.cat == 3:
            h = 1 << (cu["log2"] - 1)
            return (1 if x0 >= cu["x0"] + h else 0) + (2 if y0 >= cu["y0"] + h else 0)
        return 0

    def transform_unit(self, cu, x0, y0, xb, yb, log2, blk, luma, cb, cr, pcb, pcr):
        c, rng, cab = self.c, self.rng, self.cab
        small = self.cat != 3 and log2 == 2
        ccb, ccr = (pcb, pcr) if small else (cb, cr)
        chroma = self.cat != 0 and (ccb[0] or ccr[0] or (self.cat == 2 and (ccb[1] or ccr[1])))
        if luma or chroma:
            if c["qp_delta_depth"] is not None and not self.qp_coded:
                off = 6 * (c["bd"] - 8)
                v = rng.choice([0, 0, 1, -1, 2, -3, rng.randrange(-(26 + off // 2), 26 + off // 2)])
                a = abs(v)
                for i in range(min(a, 5)):
                    self.d(CU_QP_DELTA + (1 if i else 0), 1)
                if a < 5:
                    self.d(CU_QP_DELTA + (1 if a else 0), 0)
                else:
                    self.eg(a - 5, 0)
                if a:
                    cab.bypass(v < 0)
                self.qp_coded = True
            if self.s["cqp"] and chroma and not cu["bypass"] and not self.cqp_coded:
                f = rng.random() < 0.7
                self.d(CQP_OFF_FLAG, f)
                ln = len(c["cqp_list"][1])
                if f and ln > 1:
                    idx = rng.randrange(ln)
                    for i in range(idx):
                        self.d(CQP_OFF_IDX, 1)
                    if idx < ln - 1:
                        self.d(CQP_OFF_IDX, 0)
                self.cqp_coded = True
        lmode = self.mode4[(x0 >> 2, y0 >> 2)]
        if luma:
            self.residual(log2, 0, lmode, cu["bypass"])
        if self.cat == 0:
            return
        pbi = self.chroma_pb(cu, x0, y0)
        cmode = cu["chroma_mode"][pbi]
        parts = 2 if self.cat == 2 else 1
        if not small:
            log2c = log2 if self.cat == 3 else log2 - 1
            ccp = c["ccp"] and luma and cu["dm"][pbi]
            for ci, flags in ((1, cb), (2, cr)):
                if ccp:
                    v = rng.choice([0, 0, 1, 2, 3, 4])
                    for i in range(v):
                        self.d(LOG2_RES_SCALE + 4 * (ci - 1) + i, 1)
                    if v < 4:
                        self.d(LOG2_RES_SCALE + 4 * (ci - 1) + v, 0)
                    if v:
                        self.d(RES_SCALE_SIGN + ci - 1, rng.random() < 0.5)
                for t in range(parts):
                    if flags[t]:
                        self.residual(log2c, ci, cmode, cu["bypass"])
        elif blk == 3:
            for ci, flags in ((1, pcb), (2, pcr)):
                for t in range(parts):
                    if flags[t]:
                        self.residual(2, ci, cmode, cu["bypass"])

    def eg(self, v, k):
        """k-th order Exp-Golomb, bypass coded (9.3.3.3)."""
        while v >= (1 << k):
            self.cab.bypass(1)
            v -= 1 << k
            k += 1
        self.cab.bypass(0)
        self.cab.bypass_bits(k, v)

    # --- residual coding (7.3.8.11, 9.3.4.2.4 to 9.3.4.2.7) -------------------

    def residual(self, log2, ci, mode, bypass):
        c, rng, cab = self.c, self.rng, self.cab
        n = 1 << log2
        tskip = False
        if c["tskip"] and not bypass and log2 <= c["ts_max"]:
            tskip = rng.random() < c["p_tskip"]
            self.d(TRANSFORM_SKIP + (1 if ci else 0), tskip)
        scan_idx = 0
        if log2 == 2 or (log2 == 3 and (ci == 0 or self.cat == 3)):
            if 6 <= mode <= 14:
                scan_idx = 2
            elif 22 <= mode <= 30:
                scan_idx = 1
        sub = scan(n >> 2, scan_idx)
        pos4 = scan(4, scan_idx)
        order = [((xs << 2) + xp, (ys << 2) + yp) for (xs, ys) in sub for (xp, yp) in pos4]
        ts_ctx = c["ts_ctx"] and (tskip or bypass)
        rdpcm = c["rdpcm"] and (tskip or bypass) and mode in (10, 26)
        # Choose the coefficients. RDPCM sums them along a line, so they stay
        # small there to keep the residual within 16 bits.
        big = 0 if rdpcm else c["big_levels"]
        total = n * n
        last = int(total * rng.random() ** 2)
        lv = {}
        dens = c["density"] * rng.random()
        for i in range(last + 1):
            if i == last or rng.random() < dens:
                r = rng.random()
                if r < big:
                    a = rng.randrange(1, 3000)
                elif r < 0.3 and not rdpcm:
                    a = rng.randrange(1, 12)
                else:
                    a = rng.randrange(1, 3)
                lv[order[i]] = a
        lx, ly = order[last]
        # last_sig_coeff prefixes and suffixes.
        sx, sy = (ly, lx) if scan_idx == 2 else (lx, ly)
        if ci == 0:
            off, shift = 3 * (log2 - 2) + ((log2 - 1) >> 2), (log2 + 1) >> 2
        else:
            off, shift = 15, log2 - 2
        cmax = (log2 << 1) - 1
        pre = []
        for v in (sx, sy):
            if v < 4:
                pre.append((v, None))
            else:
                for p in range(4, cmax + 1):
                    nb = (p >> 1) - 1
                    base = (1 << nb) * (2 + (p & 1))
                    if base <= v < base + (1 << nb):
                        pre.append((p, (v - base, nb)))
                        break
        for (p, _), ctxb in zip(pre, (LAST_X, LAST_Y)):
            for i in range(p):
                self.d(ctxb + off + (i >> shift), 1)
            if p < cmax:
                self.d(ctxb + off + (p >> shift), 0)
        for p, s in pre:
            if s is not None:
                cab.bypass_bits(s[1], s[0])
        last_sb, last_pos = last >> 4, last & 15
        sign_hidden_ok = c["sign_hiding"] and not bypass and not rdpcm
        sb_type = (2 if ci == 0 else 0) + (1 if tskip or bypass else 0)
        nsb = n >> 2
        coded = set()
        greater1_ctx_prev = None  # greater1Ctx after the previous sub-block's flags
        for i in range(last_sb, -1, -1):
            xs, ys = sub[i]
            nz = [k for k in range(16) if order[i * 16 + k] in lv]
            infer_dc = False
            if 0 < i < last_sb:
                f = bool(nz)
                r = (xs + 1, ys) in coded if xs + 1 < nsb else False
                b = (xs, ys + 1) in coded if ys + 1 < nsb else False
                self.d(CODED_SUB_BLOCK + min(int(r) + int(b), 1) + (2 if ci else 0), f)
                infer_dc = True
            else:
                f = True
            if f:
                coded.add((xs, ys))
            if not f:
                continue
            right = xs + 1 < nsb and (xs + 1, ys) in coded
            below = ys + 1 < nsb and (xs, ys + 1) in coded
            prev_csbf = int(right) + 2 * int(below)
            start = last_pos - 1 if i == last_sb else 15
            # A coded sub-block whose only coefficient would be the inferred DC
            # needs it to be nonzero.
            if infer_dc and not any(k > 0 for k in nz) and 0 not in nz:
                lv[order[i * 16]] = 1
                nz = [0]
            for k in range(start, -1, -1):
                if k == 0 and infer_dc:
                    break
                xc, yc = order[i * 16 + k]
                sig = (xc, yc) in lv
                if ts_ctx:
                    sc = 42 if ci == 0 else 16 + 27
                else:
                    xp, yp = xc & 3, yc & 3
                    if log2 == 2:
                        s_ = CTX_IDX_MAP[(yp << 2) + xp]
                    elif xc + yc == 0:
                        s_ = 0
                    else:
                        if prev_csbf == 0:
                            s_ = 2 if xp + yp == 0 else 1 if xp + yp < 3 else 0
                        elif prev_csbf == 1:
                            s_ = 2 if yp == 0 else 1 if yp == 1 else 0
                        elif prev_csbf == 2:
                            s_ = 2 if xp == 0 else 1 if xp == 1 else 0
                        else:
                            s_ = 2
                        if ci == 0:
                            if (xs, ys) != (0, 0):
                                s_ += 3
                            s_ += (9 if scan_idx == 0 else 15) if log2 == 3 else 21
                        else:
                            s_ += 9 if log2 == 3 else 12
                    sc = s_ if ci == 0 else 27 + s_
                self.d(SIG_COEFF + sc, sig)
                if sig:
                    infer_dc = False
            sigs = [k for k in range(15, -1, -1) if order[i * 16 + k] in lv]
            if not sigs:
                continue
            # greater1 flags.
            ctx_set = 0 if (i == 0 or ci > 0) else 2
            if greater1_ctx_prev is not None and greater1_ctx_prev == 0:
                ctx_set += 1
            g1ctx = 1
            g1 = {}
            first_g1 = None
            escape = False
            for j, k in enumerate(sigs):
                a = lv[order[i * 16 + k]]
                if j < 8:
                    flag = a > 1
                    self.d(GREATER1 + (16 if ci else 0) + ctx_set * 4 + g1ctx, flag)
                    g1[k] = flag
                    if flag:
                        g1ctx = 0
                        if first_g1 is None:
                            first_g1 = k
                        else:
                            escape = True
                    elif g1ctx > 0 and g1ctx < 3:
                        g1ctx += 1
                else:
                    escape = True
            greater1_ctx_prev = g1ctx
            g2 = False
            if first_g1 is not None:
                g2 = lv[order[i * 16 + first_g1]] > 2
                self.d(GREATER2 + ctx_set + (4 if ci else 0), g2)
                if g2:
                    escape = True
            hidden = sign_hidden_ok and sigs[0] - sigs[-1] > 3
            if c["align"] and escape:
                cab.align_bypass()
            signs = {}
            for k in sigs:
                if hidden and k == sigs[-1]:
                    continue
                signs[k] = rng.random() < 0.5
                cab.bypass(signs[k])
            rice = self.stat[sb_type] // 4 if c["rice"] else 0
            first_rem = True
            for j, k in enumerate(sigs):
                a = lv[order[i * 16 + k]]
                base = 1 + (1 if g1.get(k) else 0) + (1 if (k == first_g1 and g2) else 0)
                thr = (3 if k == first_g1 else 2) if j < 8 else 1
                if base == thr:
                    rem = a - base
                    self.remaining(rem, rice)
                    if c["rice"] and first_rem:
                        sh = self.stat[sb_type] // 4
                        if rem >= (3 << sh):
                            self.stat[sb_type] += 1
                        elif 2 * rem < (1 << sh) and self.stat[sb_type] > 0:
                            self.stat[sb_type] -= 1
                    first_rem = False
                    if base + rem > 3 * (1 << rice):
                        rice = rice + 1 if c["rice"] else min(rice + 1, 4)
                else:
                    assert a == base, (a, base)

    def remaining(self, rem, k):
        cab = self.cab
        if (rem >> k) < 4:
            for _ in range(rem >> k):
                cab.bypass(1)
            cab.bypass(0)
            cab.bypass_bits(k, rem & ((1 << k) - 1))
        else:
            for _ in range(4):
                cab.bypass(1)
            self.eg(rem - (4 << k), k + 1)


def write_fixture(path, ps, pic, chroma, bd, planes, size):
    import hevc_generate as g

    out = bytearray(b"HEVCFX01")
    cfg = g.hvcc(ps[0], ps[1], ps[2], chroma, bd, bd)
    out += struct.pack("<I", len(cfg)) + cfg
    data = b"".join(struct.pack(">I", len(n)) + n for n in pic)
    out += struct.pack("<I", len(data)) + data
    out += struct.pack("<IIBB", size[0], size[1], bd, chroma)
    for p in planes:
        out += p
    open(path, "wb").write(out)


PIX = {(1, 8): "yuv420p", (2, 8): "yuv422p", (3, 8): "yuv444p", (0, 8): "gray",
       (1, 10): "yuv420p10le", (2, 10): "yuv422p10le", (3, 10): "yuv444p10le", (0, 10): "gray10le",
       (1, 12): "yuv420p12le", (2, 12): "yuv422p12le", (3, 12): "yuv444p12le", (0, 12): "gray12le"}


def reference(ps, pic, chroma, bd, prefer="nvdec"):
    """FFmpeg's decode; NVDEC's where FFmpeg fails, or where the two
    disagree and `prefer` is "nvdec"."""
    import hevc_generate as g

    annexb = b"".join(b"\0\0\0\1" + n for n in ps + pic)
    fmt = PIX[(chroma, bd)]
    res = {}
    for codec in ("hevc", "hevc_cuvid"):
        try:
            res[codec] = g.decode_planes(codec, annexb, fmt, chroma, bd)
        except Exception as e:  # noqa: BLE001
            res[codec] = e
    sw, hw = res["hevc"], res["hevc_cuvid"]
    if isinstance(sw, Exception) and isinstance(hw, Exception):
        raise RuntimeError(f"no reference decodes it: {sw!r} / {hw!r}")
    if isinstance(sw, Exception):
        return hw, "NVDEC only"
    if isinstance(hw, Exception):
        return sw, "FFmpeg only"
    if sw[0] == hw[0]:
        return sw, "FFmpeg = NVDEC"
    # FFmpeg's SAO differs from 8.7.3 next to a slice whose
    # slice_loop_filter_across_slices_enabled_flag is 0 (and at some CTB
    # corners): see research/images/hevc.md.
    if prefer == "ffmpeg":
        return sw, "FFmpeg != NVDEC (FFmpeg used)"
    return hw, "FFmpeg != NVDEC (NVDEC used)"


SETS = {
    "basic": dict(w=64, h=48, seed=1),
    "tiles_uniform": dict(w=128, h=96, tiles=(3, 2, True, True), seed=2),
    # NVDEC ignores loop_filter_across_tiles_enabled_flag = 0; FFmpeg is the
    # reference (with a seed that has none of its SAO corner deviations).
    "tiles_nolf": dict(w=96, h=80, tiles=([1, 2, 3], [2, 1, 2], False, False), ref="ffmpeg", seed=3),
    "tiles_slices": dict(w=192, h=160, tiles=([5, 7], [6, 4], False, True),
                         segments=[(0, False), (7, False), (30, False), (50, False), (72, False)], seed=4),
    # Neither reference decodes tiles together with WPP: the expected picture
    # is FFmpeg's (or NVDEC's) decode of the same syntax written without WPP.
    "tiles_wpp": dict(w=192, h=160, tiles=([5, 7], [5, 5], False, True), wpp=True,
                      segments=[(0, False), (25, False), (60, False)], equiv=dict(wpp=False), seed=5),
    "wpp_dep": dict(w=192, h=160, wpp=True, dep_slices=True,
                    segments=[(0, False), (3, True), (12, True), (15, True), (24, False), (27, True),
                              (36, True), (40, True), (48, False)], seed=6),
    # A dependent segment starting a CTB row whose top-right CTB is in the same slice but an
    # earlier dependent segment: availableFlagT = 1, so the contexts come from the WPP store, not
    # from the end of the previous segment (9.3.2.1).
    "wpp_dep_sync": dict(w=192, h=160, wpp=True, dep_slices=True,
                         segments=[(0, False), (1, True), (12, True), (13, True), (24, True), (48, False),
                                   (49, True), (60, True)], seed=41),
    # A dependent segment starting a CTB row whose top-right CTB is in an earlier slice:
    # availableFlagT = 0 (6.4.1 compares SliceAddrRs), so the contexts are initialized; the Ds
    # restore is a later "Otherwise" and does not apply at a WPP row start (9.3.2.1). FFmpeg and
    # NVDEC do not follow this, so the reference is the same syntax written without WPP.
    "wpp_dep_init": dict(w=192, h=160, wpp=True, dep_slices=True,
                         segments=[(0, False), (6, False), (12, True), (24, False), (30, False), (36, True),
                                   (48, False)], equiv=dict(wpp=False), seed=42),
    "dep_slices": dict(w=192, h=160, dep_slices=True, qp_delta_depth=1,
                       segments=[(0, False), (2, True), (7, True), (13, False), (15, True), (40, True),
                                 (77, False)], seed=7),
    "tiles_dep": dict(w=192, h=160, tiles=(2, 2, True, True), dep_slices=True,
                      segments=[(0, False), (3, True), (30, True), (45, True), (60, False), (70, True),
                                (90, False), (100, True)], seed=8),
    "pcm": dict(w=64, h=64, pcm=(5, 6, 3, 4, False), seed=9),
    "pcm_nolf_bypass": dict(w=96, h=64, pcm=(8, 7, 3, 5, True), bypass=True, ctb=5, max_tb=5, seed=10),
    "pcm_422_10": dict(w=64, h=48, chroma=2, bd=10, pcm=(9, 4, 3, 3, False), seed=11),
    "pcm_mono": dict(w=48, h=48, chroma=0, pcm=(7, 7, 3, 4, True), seed=12),
    "rext_444": dict(w=160, h=144, chroma=3, tskip=True, ts_max=3, rotation=True, ts_ctx=True, rdpcm=True,
                     rice=True, ccp=True, bypass=True, cqp_list=(1, [(-3, 2), (4, -5), (1, 1)]),
                     slice_offsets=True, seed=13),
    "rext_444_12": dict(w=144, h=144, chroma=3, bd=12, tskip=True, ts_max=5, rotation=True, ts_ctx=True,
                        rdpcm=True, rice=True, ccp=True, sao_scale=(2, 1), smoothing_off=True,
                        ctb=5, max_tb=5, depth_intra=3, big_levels=0.15, seed=14),
    # NVDEC does not decode 4:2:2; FFmpeg does not rotate transquant-bypass
    # blocks and filters next to them differently, and its SAO deviates at
    # some CTB corners: no bypass and no SAO here.
    "rext_422_10": dict(w=64, h=48, chroma=2, bd=10, tskip=True, ts_max=4, rotation=True, ts_ctx=True,
                        rdpcm=True, rice=True, cqp_list=(0, [(6, -6)]), sao=False, big_levels=0.2, seed=15),
    "rext_420": dict(w=192, h=160, tskip=True, ts_max=3, rotation=True, ts_ctx=True, rdpcm=True, rice=True,
                     smoothing_off=True, bypass=True, big_levels=0.2, seed=16),
    "scaling_lists": dict(w=64, h=64, chroma=3, sps_scaling="random", pps_scaling="random", tskip=True,
                          ts_max=5, ctb=5, max_tb=5, seed=17),
    "scaling_sps": dict(w=64, h=64, sps_scaling="random", ctb=5, max_tb=5, seed=18),
    # NVDEC ignores left and top crops: those are checked with FFmpeg only.
    "crop_420": dict(w=208, h=152, crop=(0, 2, 0, 3), seed=19),
    "crop_left": dict(w=72, h=56, crop=(3, 1, 2, 0), ref="ffmpeg", seed=40),
    "crop_422": dict(w=40, h=24, chroma=2, crop=(0, 3, 2, 1), seed=20),
    "qp_deblock": dict(w=192, h=160, bd=10, ctb=5, qp_delta_depth=2, cb_off=3, cr_off=-4, slice_offsets=True,
                       deblock_control=True, override=True, deblock=(False, 3, -2), across_slices=True,
                       segments=[(0, False), (7, False), (20, False)], seed=21),
    # Neither reference implements cabac_bypass_alignment: the expected
    # picture is the decode of the same syntax written without it.
    "bypass_align": dict(w=160, h=144, chroma=3, align=True, rice=True, tskip=True, big_levels=0.3,
                         bypass=True, rdpcm=True, rotation=True, equiv=dict(align=False), seed=24),
    "bypass_align_420": dict(w=64, h=48, align=True, big_levels=0.3, density=0.9, equiv=dict(align=False),
                             seed=25),
    "ctu64": dict(w=128, h=64, ctb=6, min_cb=3, max_tb=5, depth_intra=4, seed=22),
    "nosao_constrained": dict(w=64, h=48, sao=False, strong=False, constrained=True, sign_hiding=False, seed=23),
}


def build(name, outdir, verbose=True):
    kw = dict(SETS[name])
    equiv = kw.pop("equiv", None)
    prefer = kw.pop("ref", "nvdec")
    w = Writer(**kw)
    ps, pic = w.picture()
    chroma, bd = w.cat, w.c["bd"]
    if equiv:
        w2 = Writer(**{**kw, **equiv})
        ps2, pic2 = w2.picture()
        (planes, size), how = reference(ps2, pic2, chroma, bd, prefer)
        how = f"reference from the stream with {equiv}: {how}"
    else:
        (planes, size), how = reference(ps, pic, chroma, bd, prefer)
    path = os.path.join(outdir, f"hevc_w_{name}.hevcfx")
    write_fixture(path, ps, pic, chroma, bd, planes, size)
    if verbose:
        print(f"hevc_w_{name}: {size[0]}x{size[1]} {len(pic)} segments, "
              f"{sum(len(p) for p in pic)} bytes; {how}")


if __name__ == "__main__":
    sys.path.insert(0, HERE)
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    outdir = args[0] if args else HERE
    only = None
    for a in sys.argv[1:]:
        if a.startswith("--only="):
            only = a.split("=", 1)[1].split(",")
    for name in SETS:
        if only and name not in only:
            continue
        try:
            build(name, outdir)
        except Exception as e:  # noqa: BLE001
            print(f"hevc_w_{name}: FAILED {e!r}")
