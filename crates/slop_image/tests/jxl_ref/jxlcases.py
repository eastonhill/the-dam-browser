"""Test images for paths no encoder at hand produces, built with
jxlwrite (see generate.py, `written_fixtures`)."""
import numpy as np
from jxlwrite import *


def modular_img(w, h, chans, bits=8, xyb=False, fh=None, ih=None, splines=None, noise=None, grey=False):
    ih = ih or image_header(w, h, xyb=xyb, bits=bits, grey=grey)
    fh = fh or frame_header(xyb)
    sec = BitWriter()
    lf_global_start(sec, splines, noise)
    ent = modular_global_tree(sec, chans)
    modular_stream(sec, chans, ent)
    return ih.bytes() + frame(fh, [sec])


def xyb_chans(w, h, seed=0):
    y, x = np.mgrid[0:h, 0:w]
    Y = 150 + (x * 5 + y * 3) % 160          # / 512
    X = ((x - w // 2) * 2) % 40 - 20         # / 4096
    B = -60 + (y * 4) % 50 - 25              # (B + Y) / 256
    return [Y, X, B]


def cases():
    out = {}
    y, x = np.mgrid[0:24, 0:32]
    rgb = [(x * 7 + y) % 256, (x * 3 + y * 5) % 256, (255 - x * 4) % 256]
    out['plain'] = modular_img(32, 24, rgb)
    out['xyb'] = modular_img(32, 24, xyb_chans(32, 24), bits=16, xyb=True)
    rng = np.random.default_rng(1)
    small = [rng.integers(8000, 58000, (12, 10)) for _ in range(3)]
    for k in (2, 4, 8):
        out[f'up{k}'] = modular_img(10 * k - 1, 12 * k - 1, small, bits=16, fh=frame_header(False, upsampling=k))
        cw = {k: list(rng.normal(0.03, 0.05, {2: 15, 4: 55, 8: 210}[k]))}
        out[f'up{k}_custom'] = modular_img(10 * k - 1, 12 * k - 1, small, bits=16, fh=frame_header(False, upsampling=k),
                                            ih=image_header(10 * k - 1, 12 * k - 1, bits=16, up_weights=cw))
    out['up2_xyb'] = modular_img(63, 47, xyb_chans(32, 24), bits=16, xyb=True, fh=frame_header(True, upsampling=2))
    dct = [[0] * 32 for _ in range(4)]
    dct[0][0], dct[1][0], dct[2][0], dct[3][0] = 30, 40, -20, 12
    dct[1][1], dct[3][2] = 15, 5
    sp = [([(4, 5), (20, 9), (28, 20)], dct), ([(25, 3)], dct), ([(2, 20), (10, 15), (12, 22), (30, 21)], dct)]
    out['splines_xyb'] = modular_img(32, 24, xyb_chans(32, 24), bits=16, xyb=True,
                                     fh=frame_header(True, flags=FLAG_SPLINES), splines=splines_writer(sp))
    out['splines_xyb_qa'] = modular_img(32, 24, xyb_chans(32, 24), bits=16, xyb=True,
                                        fh=frame_header(True, flags=FLAG_SPLINES), splines=splines_writer(sp, -5))
    out['splines_rgb'] = modular_img(32, 24, [c * 200 for c in rgb], bits=16,
                                     fh=frame_header(False, flags=FLAG_SPLINES), splines=splines_writer(sp))
    mod = [[v // 3 for v in row] for row in dct]
    out['splines_mod_xyb'] = modular_img(32, 24, xyb_chans(32, 24), bits=16, xyb=True,
                                         fh=frame_header(True, flags=FLAG_SPLINES), splines=splines_writer([(p, [[v // 4 for v in row] for row in dct]) for p, _ in sp], -2))
    out['splines_mod_rgb'] = modular_img(32, 24, [c * 200 for c in rgb], bits=16,
                                         fh=frame_header(False, flags=FLAG_SPLINES), splines=splines_writer([(p, mod) for p, _ in sp]))
    lut = [80, 200, 300, 500, 600, 400, 300, 100]
    out['noise_xyb'] = modular_img(32, 24, xyb_chans(32, 24), bits=16, xyb=True,
                                   fh=frame_header(True, flags=FLAG_NOISE), noise=lut)
    out['noise_xyb_big'] = modular_img(300, 280, xyb_chans(300, 280), bits=16, xyb=True,
                                       fh=frame_header(True, flags=FLAG_NOISE, group_shift=3), noise=lut)
    vardct_cases(out)
    ycc_cases(out)
    prog_cases(out)
    return out


def vardct_img(w, h, vf, xyb=True, bits=16, ycbcr=False, chroma=(0, 0, 0), flags=0, gab=False, epf=0, passes=None):
    ih = image_header(w, h, xyb=xyb, bits=bits)
    fh = frame_header(xyb, modular=False, ycbcr=ycbcr, chroma=chroma, flags=flags, gab=gab, epf=epf, passes=passes)
    return ih.bytes() + frame(fh, vf.sections())


def lf_planes(bw, bh, shift=((0, 0),) * 3, seed=3):
    rng = np.random.default_rng(seed)
    out = []
    for c, base, spread in ((0, 0, 6), (1, 128, 30), (2, 0, 10)):
        hs, vs = shift[c]
        out.append(base + rng.integers(-spread, spread + 1, (-(-bh // (1 << vs)), -(-bw // (1 << hs)))))
    return out


def random_coeffs(blocks, shift=((0, 0),) * 3, seed=5, n=6, amp=4):
    rng = np.random.default_rng(seed)
    co = {}
    for bx, by, s, q in blocks:
        cx, cy = STRATEGY_SIZE[s]
        ncov = cx * cy
        for c in range(3):
            hs, vs = shift[c]
            if bx & ((1 << hs) - 1) or by & ((1 << vs) - 1):
                continue
            ks = rng.choice(np.arange(ncov, min(64 * ncov, ncov + 40)), size=n, replace=False)
            co[(bx, by, c)] = {int(k): int(rng.integers(-amp, amp + 1)) or 1 for k in ks}
    return co


def tile(bw, bh, pattern, qbase=1):
    """Varblocks: `pattern` is a list of (strategy) tried in order at each
    free block; falls back to DCT8."""
    used = np.zeros((bh, bw), bool)
    blocks = []
    i = 0
    for by in range(bh):
        for bx in range(bw):
            if used[by, bx]:
                continue
            for s in pattern[i % len(pattern):] + pattern[:i % len(pattern)] + [0]:
                cx, cy = STRATEGY_SIZE[s]
                if bx + cx <= bw and by + cy <= bh and not used[by:by + cy, bx:bx + cx].any():
                    used[by:by + cy, bx:bx + cx] = True
                    blocks.append((bx, by, s, qbase + (bx + by) % 3))
                    i += 1
                    break
    return blocks


def vardct_cases(out):
    bw, bh = 4, 4
    blocks = tile(bw, bh, [0])
    vf = VarDctFrame(bw, bh, lf_planes(bw, bh), blocks, [(0, {})])
    out['vd_lf_only'] = vardct_img(32, 32, vf)
    vf = VarDctFrame(bw, bh, lf_planes(bw, bh), blocks, [(0, random_coeffs(blocks))])
    out['vd_dct8'] = vardct_img(32, 32, vf)
    for name, pat in [('small', [1, 2, 3, 12, 13, 14, 15, 16, 17]), ('rect', [6, 7, 8, 9, 10, 11]), ('dct16', [4]),
                      ('dct32', [5]), ('big', [19, 20, 18])]:
        bw = bh = 8 if name != 'big' else 16
        blocks = tile(bw, bh, pat)
        vf = VarDctFrame(bw, bh, lf_planes(bw, bh), blocks, [(0, random_coeffs(blocks))])
        out[f'vd_{name}'] = vardct_img(bw * 8, bh * 8, vf)


def ycc_cases(out):
    # Sampling factors per (Cb, Y, Cr), as in JPEG: luma 2x2 (mode 1), 2x1
    # (mode 2) or 1x2 (mode 3); the chroma channels are subsampled.
    for cname, chroma in [('444', (0, 0, 0)), ('420', (0, 1, 0)), ('422', (0, 2, 0)), ('440', (0, 3, 0))]:
        hs, vs = {0: (0, 0), 1: (1, 1), 2: (1, 0), 3: (0, 1)}[chroma[1]]
        shift = ((hs, vs), (0, 0), (hs, vs))
        for name, pat, n in [('dct8', [0], 8), ('small', [1, 2, 3, 12, 13, 14, 15, 16, 17, 0], 8)] + ([('mix', [4, 6, 7, 0, 5, 2, 3], 8)] if cname == '444' else []):
            blocks = tile(n, n, pat, qbase=12)
            lf = lf_planes(n, n, shift)
            lf = [lf[0] // 4, (lf[1] - 128) // 2, lf[2] // 4]
            vf = VarDctFrame(n, n, lf, blocks, [(0, random_coeffs(blocks, shift))], shift=shift)
            out[f'ycc{cname}_{name}_nocfl'] = vardct_img(n * 8, n * 8, VarDctFrame(n, n, lf, blocks, [(0, random_coeffs(blocks, shift))], shift=shift, corr=(84, 0.0, 0.0, 128, 128)), xyb=False, bits=8, ycbcr=True, chroma=chroma, flags=FLAG_SKIP_LF_SMOOTHING)
            out[f'ycc{cname}_{name}'] = vardct_img(n * 8, n * 8, vf, xyb=False, bits=8, ycbcr=True, chroma=chroma, flags=FLAG_SKIP_LF_SMOOTHING)


def split_passes(co, nps, shifts):
    """Spread the coefficients over passes: each value goes to a pass by
    its index; with shifts the later pass carries the low bits."""
    out = [dict() for _ in range(nps)]
    for key, blk in co.items():
        for k, v in blk.items():
            p = k % nps
            out[p].setdefault(key, {})[k] = v
    return [(shifts[i] if i < len(shifts) else 0, out[i]) for i in range(nps)]


def split_shift(co, shift):
    """Two passes: pass 0 has v >> shift (to nearest), pass 1 the rest."""
    a, b = {}, {}
    for key, blk in co.items():
        for k, v in blk.items():
            hi = int(np.sign(v) * (abs(v) >> shift))
            lo = v - (hi << shift)
            if hi:
                a.setdefault(key, {})[k] = hi
            if lo:
                b.setdefault(key, {})[k] = lo
    return [(shift, a), (0, b)]


def prog_cases(out):
    n = 8
    blocks = tile(n, n, [0, 4, 6, 7, 3, 5])
    lf = lf_planes(n, n)
    co = random_coeffs(blocks, amp=12)
    out['prog_ref'] = vardct_img(n * 8, n * 8, VarDctFrame(n, n, lf, blocks, [(0, co)]))
    ps = split_passes(co, 2, [0])
    out['prog2'] = vardct_img(n * 8, n * 8, VarDctFrame(n, n, lf, blocks, ps), passes=(2, [0], [], []))
    ps = split_shift(co, 2)
    out['prog2_shift'] = vardct_img(n * 8, n * 8, VarDctFrame(n, n, lf, blocks, ps), passes=(2, [2], [], []))
    ps = split_passes(co, 3, [0, 0])
    out['prog3_ds'] = vardct_img(n * 8, n * 8, VarDctFrame(n, n, lf, blocks, ps), passes=(3, [0, 0], [4, 2], [0, 1]))
    # LF frame (modular XYB, lf_level 1) then a VarDCT frame using it.
    out['lfframe'] = lf_frame_img(n, lf, blocks, co)
    out['lfframe_prog'] = lf_frame_img(n, lf, blocks, co, passes=2)


def lf_frame_img(n, lf, blocks, co, passes=1):
    ih = image_header(n * 8, n * 8, xyb=True, bits=16)
    # The LF frame holds the dequantised LF in XYB; a modular XYB frame
    # takes integer Y (x1/512 ... ) -- use the same quantised values: the
    # LF dequantisation of the VarDCT frame is X 1/4096, Y 1/512, B 1/256
    # (times 1/quant_lf * 16), the same as modular XYB's factors when
    # quant_lf is 16 and B is coded as B - Y.
    y, x, b = lf[1], lf[0], lf[2]
    lfh = frame_header(True, modular=True, frame_type=1, lf_level=1, group_shift=1)
    data = ih.bytes() + modular_frame([y, x, b - y], 128, lfh)
    if passes == 1:
        ps, pp = [(0, co)], None
    else:
        ps, pp = split_passes(co, 2, [0]), (2, [0], [], [])
    vf = VarDctFrame(n, n, lf, blocks, ps)
    fh = frame_header(True, modular=False, flags=FLAG_USE_LF_FRAME, passes=pp)
    return data + frame(fh, vf.sections(use_lf_frame=True))
