"""Write small LUT-based ICC profiles (icc_*.icc) and, for each, the sRGB
that littleCMS gives for a set of device values (icc_*.icc.txt).

The profiles are made up here from the ICC.1:2022 tag layouts (lut8Type,
lut16Type, lutAtoBType, curveType, parametricCurveType); their CLUTs sample
smooth invented functions, so they are not any real device. littleCMS (as
Pillow's ImageCms) is only a black-box reference: it converts the device
values to its built-in sRGB profile with the perceptual intent and
cmsFLAGS_NOOPTIMIZE, so that its own precalculated tables do not add error.

Also writes icc_cmyk.jpg: an Adobe CMYK JPEG with one of the CMYK profiles
embedded, and icc_cmyk.jpg.txt, Pillow's decoding of it through littleCMS.

Run from this directory (crates/slop_image/tests/icc): python icc_generate.py
(needs Pillow with ImageCms). With RSWOP.icm and CNSR0E.ICC present (Windows),
also writes icc_system_*.txt; the profiles themselves are not copied.
"""

import io
import itertools
import math
import struct

from PIL import Image, ImageCms

D50 = (0.9642, 1.0, 0.8249)


def s15(v):
    return struct.pack('>i', int(round(v * 65536)))


def pad4(b):
    return b + b'\0' * (-len(b) % 4)


def xyz_tag(x, y, z):
    return b'XYZ \0\0\0\0' + s15(x) + s15(y) + s15(z)


def curv(values):
    """curveType with these 16-bit entries (one entry: u8Fixed8 gamma)."""
    return pad4(b'curv\0\0\0\0' + struct.pack('>I', len(values)) + b''.join(struct.pack('>H', v) for v in values))


def curv_gamma(g):
    return curv([int(round(g * 256))])


def para(kind, params):
    return pad4(b'para\0\0\0\0' + struct.pack('>HH', kind, 0) + b''.join(s15(p) for p in params))


def gamma_table(g, n):
    return [int(round((i / (n - 1)) ** g * 65535)) for i in range(n)]


def grid_points(dims):
    """All grid positions, first dimension slowest, as fractions 0..1."""
    return itertools.product(*[[k / (g - 1) for k in range(g)] for g in dims])


def lab_encode_v4(lab):
    l, a, b = lab
    return (l / 100, (a + 128) / 255, (b + 128) / 255)


def lab_encode_legacy16(lab):
    l, a, b = lab
    return (l / 100 * 65280 / 65535, (a + 128) * 256 / 65535, (b + 128) * 256 / 65535)


def xyz_encode(xyz):
    return tuple(v * 32768 / 65535 for v in xyz)


def clamp01(v):
    return min(1.0, max(0.0, v))


def xyz_to_lab(xyz):
    def f(t):
        e = 6 / 29
        return t ** (1 / 3) if t > e ** 3 else t / (3 * e * e) + 4 / 29
    fx, fy, fz = (f(max(0.0, v) / w) for v, w in zip(xyz, D50))
    return (116 * fy - 16, 500 * (fx - fy), 200 * (fy - fz))


# A wide-gamut RGB (Adobe-RGB-like primaries, D50-adapted) to XYZ.
WIDE = ((0.6097, 0.2053, 0.1492), (0.3111, 0.6257, 0.0632), (0.0195, 0.0609, 0.7446))


def rgb_model(r, g, b):
    """Linear device RGB (0..1) to XYZ, with a twist so the CLUT is not linear."""
    xyz = [sum(WIDE[i][j] * v for j, v in enumerate((r, g, b))) for i in range(3)]
    t = 0.15 * math.sin(3 * r) * g * (1 - b)
    return (xyz[0] * (1 - t / 3), xyz[1], xyz[2] * (1 + t))


def rgb_lab_model(r, g, b):
    l, a, bb = xyz_to_lab(rgb_model(r, g, b))
    th = 0.3 * (l / 100 - 0.5)
    return (l, a * math.cos(th) - bb * math.sin(th), a * math.sin(th) + bb * math.cos(th))


def cmyk_model(c, m, y, k):
    """Device CMYK ink (0..1) to Lab: a made-up subtractive press."""
    ink = (c, m, y)
    rgb = [(1 - 0.92 * v) * (1 - 0.88 * k) for v in ink]
    # Some cross-talk between the inks.
    rgb = [rgb[0] * (1 - 0.1 * m), rgb[1] * (1 - 0.15 * y), rgb[2] * (1 - 0.05 * c)]
    paper = (0.95, 0.96, 0.93)
    rgb = [clamp01(v * p) ** 2.0 for v, p in zip(rgb, paper)]
    srgb_d50 = ((0.4360747, 0.3850649, 0.1430804), (0.2225045, 0.7168786, 0.0606169), (0.0139322, 0.0971045, 0.7141733))
    xyz = [sum(srgb_d50[i][j] * rgb[j] for j in range(3)) for i in range(3)]
    return xyz_to_lab(xyz)


def mft(sixteen, inputs, grid, in_tables, clut_fn, out_tables):
    """lut8Type / lut16Type. Tables are lists of 0..1 floats; clut_fn maps a
    grid position to three normalised outputs."""
    head = (b'mft2' if sixteen else b'mft1') + b'\0' * 4 + bytes([inputs, 3, grid, 0])
    for i in range(3):
        for j in range(3):
            head += s15(1.0 if i == j else 0.0)
    q = (lambda v: struct.pack('>H', int(round(clamp01(v) * 65535)))) if sixteen else (
        lambda v: bytes([int(round(clamp01(v) * 255))]))
    if sixteen:
        head += struct.pack('>HH', len(in_tables[0]), len(out_tables[0]))
    body = b''.join(q(v) for t in in_tables for v in t)
    body += b''.join(q(v) for p in grid_points([grid] * inputs) for v in clut_fn(p))
    body += b''.join(q(v) for t in out_tables for v in t)
    return pad4(head + body)


def mab(inputs, b_curves, matrix=None, m_curves=None, clut=None, a_curves=None):
    """lutAtoBType. clut is (dims, precision, fn)."""
    parts = []
    offsets = [0] * 5
    at = 32

    def place(slot, data):
        nonlocal at
        offsets[slot] = at
        parts.append(data)
        at += len(data)

    place(0, b''.join(b_curves))
    if matrix is not None:
        place(1, b''.join(s15(v) for v in matrix))
    if m_curves is not None:
        place(2, b''.join(m_curves))
    if clut is not None:
        dims, precision, fn = clut
        data = bytes(dims) + bytes(16 - len(dims)) + bytes([precision, 0, 0, 0])
        for p in grid_points(dims):
            for v in fn(p):
                v = clamp01(v)
                data += struct.pack('>H', int(round(v * 65535))) if precision == 2 else bytes([int(round(v * 255))])
        place(3, pad4(data))
    if a_curves is not None:
        place(4, b''.join(a_curves))
    head = b'mAB \0\0\0\0' + bytes([inputs, 3, 0, 0]) + b''.join(struct.pack('>I', o) for o in offsets)
    return head + b''.join(parts)


def profile(version, cls, space, pcs, tags):
    """A profile with these (signature, data) tags; equal data is shared."""
    tags = [(b'wtpt', xyz_tag(*D50))] + tags
    table = b''
    body = b''
    base = 128 + 4 + 12 * len(tags)
    seen = {}
    for sig, data in tags:
        if data not in seen:
            seen[data] = base + len(body)
            body += pad4(data)
        table += sig + struct.pack('>II', seen[data], len(data))
    header = bytearray(128)
    header[8:12] = struct.pack('>I', version)
    header[12:16] = cls
    header[16:20] = space
    header[20:24] = pcs
    header[24:36] = struct.pack('>6H', 2026, 1, 1, 0, 0, 0)
    header[36:40] = b'acsp'
    header[68:80] = s15(D50[0]) + s15(D50[1]) + s15(D50[2])
    out = bytes(header) + struct.pack('>I', len(tags)) + table + body
    return struct.pack('>I', len(out)) + out[4:]


V2, V4 = 0x02100000, 0x04300000


def make_profiles():
    p = {}
    # v2 RGB scanner, Lab PCS, lut16 with gamma input tables, grid 9.
    p['icc_rgb_lut16_lab_v2'] = profile(V2, b'scnr', b'RGB ', b'Lab ', [
        (b'A2B0', mft(True, 3, 9, [[(i / 255) ** 0.8 for i in range(256)]] * 3,
                      lambda x: lab_encode_legacy16(rgb_lab_model(*(v ** (1.8 / 0.8) for v in x))),
                      [[i / 63 for i in range(64)]] * 3)),
    ])
    # v2 RGB, XYZ PCS, lut8, grid 7, output tables that are not linear (mildly:
    # an 8-bit table of x squared is a staircase near zero that no CMM follows).
    p['icc_rgb_lut8_xyz_v2'] = profile(V2, b'mntr', b'RGB ', b'XYZ ', [
        (b'A2B0', mft(False, 3, 7, [[i / 255 for i in range(256)]] * 3,
                      lambda x: tuple(v ** (1 / 1.2) for v in xyz_encode(rgb_model(*(v ** 2.2 for v in x)))),
                      [[(i / 255) ** 1.2 for i in range(256)]] * 3)),
    ])
    # v4 display: A curves (para), uneven 8-bit CLUT, M curves, matrix, B curves.
    m = (0.9, 0.05, 0.03, 0.02, 0.95, 0.01, 0.0, 0.04, 0.92, 0.01, 0.0, 0.02)
    p['icc_rgb_mab_xyz_v4'] = profile(V4, b'mntr', b'RGB ', b'XYZ ', [
        (b'A2B0', mab(3, [para(0, [1 / 1.5])] * 3, matrix=m,
                      m_curves=[curv(gamma_table(1.2, 40))] * 3,
                      clut=((7, 5, 6), 1, lambda x: xyz_encode(rgb_model(*x))),
                      a_curves=[para(3, [2.4, 1 / 1.055, 0.055 / 1.055, 1 / 12.92, 0.04045]),
                                para(1, [2.0, 1.0, 0.0]), curv_gamma(1.8)])),
    ])
    # v4 RGB, Lab PCS, A curves + 16-bit CLUT + B curves; also an A2B1
    # that must not be used for the perceptual intent.
    p['icc_rgb_mab_lab_v4'] = profile(V4, b'scnr', b'RGB ', b'Lab ', [
        (b'A2B0', mab(3, [curv([])] * 3, clut=((9, 9, 9), 2, lambda x: lab_encode_v4(rgb_lab_model(*x))),
                      a_curves=[curv(gamma_table(2.0, 256))] * 3)),
        (b'A2B1', mab(3, [curv([])] * 3, clut=((2, 2, 2), 2, lambda x: lab_encode_v4((50, 0, 0))),
                      a_curves=[curv([])] * 3)),
    ])
    # v4 RGB with a matrix and curves only (no CLUT), XYZ PCS.
    wm = [WIDE[i][j] * 32768 / 65535 for i in range(3) for j in range(3)] + [0, 0, 0]
    p['icc_rgb_mab_matrix_v4'] = profile(V4, b'mntr', b'RGB ', b'XYZ ', [
        (b'A2B0', mab(3, [curv([])] * 3, matrix=wm, m_curves=[para(2, [2.2, 0.95, 0.05, 0.0])] * 3)),
    ])
    # v4 grey: one input, a 1-D CLUT to Lab.
    p['icc_grey_mab_lab_v4'] = profile(V4, b'mntr', b'GRAY', b'Lab ', [
        (b'A2B0', mab(1, [curv([])] * 3, clut=((17,), 2, lambda x: lab_encode_v4((100 * x[0] ** 0.9, 2 * x[0], -3 * x[0]))),
                      a_curves=[curv_gamma(1.0)])),
    ])
    # v2 CMYK printer, Lab PCS, lut16 with grid 5 (A2B0 and A2B1 shared).
    cm = mft(True, 4, 5, [[i / 255 for i in range(256)]] * 4,
             lambda x: lab_encode_legacy16(cmyk_model(*x)), [[i / 1023 for i in range(1024)]] * 3)
    p['icc_cmyk_lut16_lab_v2'] = profile(V2, b'prtr', b'CMYK', b'Lab ', [(b'A2B0', cm), (b'A2B1', cm)])
    # v4 CMYK printer, mAB with A curves, 16-bit CLUT (uneven grid), B curves.
    p['icc_cmyk_mab_lab_v4'] = profile(V4, b'prtr', b'CMYK', b'Lab ', [
        (b'A2B0', mab(4, [curv([])] * 3, clut=((6, 7, 5, 8), 2, lambda x: lab_encode_v4(cmyk_model(*x))),
                      a_curves=[curv(gamma_table(0.9, 128)), curv_gamma(1.1), curv([]), para(0, [1.2])])),
    ])
    # A CMYK profile with only A2B1 (relative colorimetric), lut8.
    p['icc_cmyk_a2b1_lut8_v2'] = profile(V2, b'prtr', b'CMYK', b'Lab ', [
        (b'A2B1', mft(False, 4, 6, [[i / 255 for i in range(256)]] * 4,
                      lambda x: lab_encode_v4(cmyk_model(*x)), [[i / 255 for i in range(256)]] * 3)),
    ])
    # v2 sRGB as a LUT: sRGB curves, then a CLUT that is linear in linear
    # light (so exact). It changes nothing, and must give no transform.
    srgb_d50 = ((0.4360747, 0.3850649, 0.1430804), (0.2225045, 0.7168786, 0.0606169), (0.0139322, 0.0971045, 0.7141733))
    p['icc_rgb_srgb_mab_v2'] = profile(V2, b'mntr', b'RGB ', b'XYZ ', [
        (b'A2B0', mab(3, [curv([])] * 3,
                      clut=((5, 5, 5), 2, lambda x: xyz_encode([sum(srgb_d50[i][j] * x[j] for j in range(3)) for i in range(3)])),
                      a_curves=[para(3, [2.4, 1 / 1.055, 0.055 / 1.055, 1 / 12.92, 0.04045])] * 3)),
    ])
    return p


LEVELS = (0, 1, 37, 100, 128, 181, 230, 254, 255)
LEVELS4 = (0, 37, 128, 200, 255)


def samples(space, extra=0):
    """A grid of device values, and `extra` pseudo-random ones."""
    if space == b'GRAY':
        return [(v,) for v in range(256)]
    if space == b'RGB ':
        out = list(itertools.product(LEVELS, repeat=3))
    else:
        out = list(itertools.product(LEVELS4, repeat=4))
    seed = 12345
    for _ in range(extra):
        px = []
        for _ in range(len(out[0])):
            seed = (seed * 1103515245 + 12345) % (1 << 31)
            px.append(seed >> 23)
        out.append(tuple(px))
    return out


# Profiles that come with Windows: only littleCMS's results for them are
# written (as icc_system_<name>.txt), never the profiles themselves.
SYSTEM = {
    'rswop': 'C:/Windows/System32/spool/drivers/color/RSWOP.icm',
    'cnsr0e': 'C:/Windows/System32/spool/drivers/color/CNSR0E.ICC',
}


def has_tag(icc, sig):
    count = struct.unpack('>I', icc[128:132])[0]
    return any(icc[132 + 12 * i:136 + 12 * i] == sig for i in range(count))


def reference(icc, space, values, flags=ImageCms.Flags.NOOPTIMIZE):
    mode = {b'GRAY': 'L', b'RGB ': 'RGB', b'CMYK': 'CMYK'}[space]
    src = ImageCms.ImageCmsProfile(io.BytesIO(icc))
    srgb = ImageCms.ImageCmsProfile(ImageCms.createProfile('sRGB'))
    # Perceptual; a profile with only A2B1 (which ICC.1 does not allow) as
    # relative colorimetric, since littleCMS will not fall back to it.
    intent = 0 if has_tag(icc, b'A2B0') else 1
    t = ImageCms.buildTransform(src, srgb, mode, 'RGB', renderingIntent=intent, flags=flags)
    img = Image.frombytes(mode, (len(values), 1), bytes(v for px in values for v in px))
    return list(ImageCms.applyTransform(img, t).get_flattened_data())


def write_reference(name, icc, values):
    space = icc[16:20]
    out = reference(icc, space, values)
    with open(name + '.icc.txt', 'w', newline='\n') as f:
        f.write('# device values -> sRGB from littleCMS %s (perceptual, or relative colorimetric without A2B0; NOOPTIMIZE)\n' % ImageCms.core.littlecms_version)
        for v, o in zip(values, out):
            f.write('%s %s\n' % (','.join(map(str, v)), ','.join(map(str, o))))


def main():
    profiles = make_profiles()
    for name, icc in profiles.items():
        with open(name + '.icc', 'wb') as f:
            f.write(icc)
        write_reference(name, icc, samples(icc[16:20]))
    for name, path in SYSTEM.items():
        try:
            icc = open(path, 'rb').read()
        except OSError:
            continue
        values = samples(icc[16:20], 2000)
        out = reference(icc, icc[16:20], values)
        with open('icc_system_%s.txt' % name, 'w', newline='\n') as f:
            f.write('# %s (%d bytes): device values -> sRGB from littleCMS %s (perceptual, NOOPTIMIZE)\n'
                    % (path, len(icc), ImageCms.core.littlecms_version))
            for v, o in zip(values, out):
                f.write('%s %s\n' % (','.join(map(str, v)), ','.join(map(str, o))))
    # An Adobe CMYK JPEG (Pillow writes CMYK inverted, with an APP14 marker).
    icc = profiles['icc_cmyk_mab_lab_v4']
    w, h = 24, 16
    px = []
    for y in range(h):
        for x in range(w):
            px.append((x * 255 // (w - 1), y * 255 // (h - 1), (x * y * 7) % 256, (x + y) * 6))
    img = Image.frombytes('CMYK', (w, h), bytes(v for p in px for v in p))
    img.save('icc_cmyk.jpg', quality=95, icc_profile=icc, subsampling=0)
    back = Image.open('icc_cmyk.jpg')
    back.load()
    values = list(back.get_flattened_data())
    out = reference(icc, b'CMYK', values)
    with open('icc_cmyk.jpg.txt', 'w', newline='\n') as f:
        f.write('# Pillow decoding of icc_cmyk.jpg (ink values) -> sRGB from littleCMS\n')
        for v, o in zip(values, out):
            f.write('%s %s\n' % (','.join(map(str, v)), ','.join(map(str, o))))


if __name__ == '__main__':
    main()
