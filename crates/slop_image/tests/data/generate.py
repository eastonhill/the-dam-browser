#!/usr/bin/env python3
"""Regenerates the fixtures in this directory (run from here; needs Pillow).
`./generate.py webp` redoes just one section.

Every image `x.ext` comes with `x.ext.rgba`: width and height as little-endian
u32, then the expected RGBA pixels. PNGs, the hand-made GIF and some BMPs are
written by the code below, so that every corner of the formats is covered and
the expected pixels are known exactly; JPEGs and the rest are written and
decoded by Pillow.
"""
import io, random, struct, zlib
from PIL import Image, ImageDraw, ImageOps

random.seed(1234)

def expect(name, w, h, rgba):
    assert len(rgba) == w * h * 4, (name, w, h, len(rgba))
    open(name + ".rgba", "wb").write(struct.pack("<II", w, h) + bytes(rgba))

def expect_pil(name, im):
    im = im.convert("RGBA")
    expect(name, im.width, im.height, im.tobytes())

# ---------------------------------------------------------------- PNG

def chunk(kind, body):
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    return a if pa <= pb and pa <= pc else b if pb <= pc else c

def filter_row(kind, bpp, prev, cur):
    out = bytearray([kind])
    for i, x in enumerate(cur):
        a = cur[i - bpp] if i >= bpp else 0
        b = prev[i]
        c = prev[i - bpp] if i >= bpp else 0
        out.append((x - [0, a, b, (a + b) // 2, paeth(a, b, c)][kind]) & 255)
    return out

ADAM7 = [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)]

def write_png(name, w, h, ctype, depth, samples, interlace=False, plte=None, trns=None, extra=b"", level=9):
    """`samples[y][x]` is a tuple of channel values at the file's bit depth."""
    channels = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[ctype]
    bpp = max(1, channels * depth // 8)

    def pack(pixels):
        if depth == 16:
            return b"".join(struct.pack(">H", v) for px in pixels for v in px)
        if depth == 8:
            return bytes(v for px in pixels for v in px)
        bits = "".join(format(px[0], "0%db" % depth) for px in pixels)
        bits += "0" * (-len(bits) % 8)
        return bytes(int(bits[i:i + 8], 2) for i in range(0, len(bits), 8))

    raw = bytearray()
    passes = ADAM7 if interlace else [(0, 0, 1, 1)]
    n = 0
    for x0, y0, dx, dy in passes:
        rows = [pack(samples[y][x0::dx]) for y in range(y0, h, dy)]
        if not rows or not rows[0]:
            continue
        prev = bytes(len(rows[0]))
        for row in rows:
            raw += filter_row(n % 5, bpp, prev, row)
            prev = row
            n += 1
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, depth, ctype, 0, 0, int(interlace)))
    png += extra
    if plte:
        png += chunk(b"PLTE", bytes(v for c in plte for v in c))
    if trns is not None:
        png += chunk(b"tRNS", trns)
    z = zlib.compress(bytes(raw), level)
    # Split the data over several IDAT chunks, one of them empty.
    cut = len(z) // 3
    png += chunk(b"IDAT", z[:cut]) + chunk(b"IDAT", b"") + chunk(b"IDAT", z[cut:]) + chunk(b"IEND", b"")
    open(name, "wb").write(png)
    return png

def png_fixtures():
    w, h = 13, 11
    palette = [(random.randrange(256), random.randrange(256), random.randrange(256)) for _ in range(256)]
    palette_alpha = [random.choice([0, 255, 255, random.randrange(256)]) for _ in range(200)]
    for interlace in (False, True):
        tag = "i" if interlace else "n"
        for ctype, depth in [(0, 1), (0, 2), (0, 4), (0, 8), (0, 16), (2, 8), (2, 16), (3, 1), (3, 2), (3, 4), (3, 8),
                             (4, 8), (4, 16), (6, 8), (6, 16)]:
            channels = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[ctype]
            top = (1 << depth) - 1
            # Smooth-ish data with noise, so that the filters have something to do.
            samples = [[tuple(min(top, max(0, (x * (c + 3) + y * 5) * top // 120 + random.randrange(-top // 8 - 1, top // 8 + 2)))
                              for c in range(channels)) for x in range(w)] for y in range(h)]
            for with_trns in (False, True):
                if with_trns and ctype in (4, 6):
                    continue
                name = "png_c%d_d%02d_%s%s.png" % (ctype, depth, tag, "_trns" if with_trns else "")
                # 16-bit samples are rounded to the nearest 8-bit value, not truncated.
                to8 = (lambda v: (v * 255 + 32767) // 65535) if depth == 16 else (lambda v: v * 255 // top)
                plte = trns = None
                rgba = bytearray()
                if ctype == 3:
                    plte = palette[:1 << depth]
                    alpha = palette_alpha[:(1 << depth) - 1] if with_trns else []
                    trns = bytes(alpha) if with_trns else None
                    for row in samples:
                        for (i,) in row:
                            rgba += bytes(plte[i]) + bytes([alpha[i] if i < len(alpha) else 255])
                else:
                    key = samples[3][4][:3] if ctype == 2 else samples[3][4][:1]
                    if with_trns:
                        trns = b"".join(struct.pack(">H", v) for v in key)
                    for row in samples:
                        for px in row:
                            if ctype in (0, 4):
                                rgb = [to8(px[0])] * 3
                            else:
                                rgb = [to8(v) for v in px[:3]]
                            a = to8(px[-1]) if ctype in (4, 6) else 0 if with_trns and px == key else 255
                            rgba += bytes(rgb + [a])
                write_png(name, w, h, ctype, depth, samples, interlace, plte, trns)
                expect(name, w, h, rgba)
                # Pillow agrees, where it decodes faithfully (not 16-bit, nor its odd grey + tRNS path).
                if depth <= 8 and not (with_trns and ctype == 0):
                    assert Image.open(name).convert("RGBA").tobytes() == bytes(rgba), name

    # Tiny sizes exercise the empty Adam7 passes.
    for w, h in [(1, 1), (2, 3), (5, 1), (1, 9), (9, 2)]:
        samples = [[(random.randrange(256), random.randrange(256), random.randrange(256), random.randrange(256))
                    for _ in range(w)] for _ in range(h)]
        name = "png_tiny_%dx%d.png" % (w, h)
        write_png(name, w, h, 6, 8, samples, True)
        expect(name, w, h, [v for row in samples for px in row for v in px])

    # A bigger image through Pillow's encoder, with ancillary chunks, one of them with a bad CRC.
    im = photo(64, 48).convert("RGBA")
    im.putalpha(Image.linear_gradient("L").resize((64, 48)))
    buf = io.BytesIO()
    im.save(buf, "PNG", optimize=True, dpi=(96, 96))
    data = buf.getvalue()
    bad = chunk(b"tEXt", b"Comment\0hello")[:-1] + b"\x00"
    open("png_pillow_rgba.png", "wb").write(data[:33] + bad + data[33:])
    expect_pil("png_pillow_rgba.png", im)

    # An animated PNG: the default image (IDAT) is what we show.
    samples = [[(x * 20, y * 20, 100) for x in range(8)] for y in range(8)]
    actl = chunk(b"acTL", struct.pack(">II", 2, 0))
    fctl = chunk(b"fcTL", struct.pack(">IIIIIHHBB", 0, 8, 8, 0, 0, 1, 10, 0, 0))
    png = write_png("png_apng.png", 8, 8, 2, 8, samples, extra=actl + fctl)
    frame2 = zlib.compress(b"".join(b"\0" + bytes([255, 0, 0] * 8) for _ in range(8)))
    extra = chunk(b"fcTL", struct.pack(">IIIIIHHBB", 1, 8, 8, 0, 0, 1, 10, 0, 0)) + chunk(b"fdAT", struct.pack(">I", 2) + frame2)
    open("png_apng.png", "wb").write(png[:-12] + extra + png[-12:])
    expect("png_apng.png", 8, 8, [v for row in samples for px in row for v in px + (255,)])

# ---------------------------------------------------------------- photo-like source

def photo(w, h):
    im = Image.new("RGB", (w, h))
    px = im.load()
    for y in range(h):
        for x in range(w):
            px[x, y] = (x * 255 // w, y * 255 // h, (x + y) * 255 // (w + h))
    d = ImageDraw.Draw(im)
    d.ellipse([w // 5, h // 6, w // 2, h * 2 // 3], fill=(230, 40, 30))
    d.rectangle([w * 3 // 5, h // 2, w - 4, h - 5], fill=(20, 200, 90))
    d.line([0, h - 1, w - 1, 0], fill=(255, 255, 255), width=2)
    d.polygon([(w // 2, h - 3), (w * 2 // 3, h // 5), (w - 2, h // 3)], fill=(30, 60, 220))
    return im

# ---------------------------------------------------------------- JPEG

def jpeg_fixtures():
    src = photo(51, 37)
    variants = {
        "444": dict(subsampling="4:4:4", quality=90),
        "422": dict(subsampling="4:2:2", quality=85),
        "420": dict(subsampling="4:2:0", quality=85),
        "420_q30": dict(subsampling="4:2:0", quality=30),
        "444_optimized": dict(subsampling="4:4:4", quality=75, optimize=True),
        "420_restart": dict(subsampling="4:2:0", quality=80, restart_marker_blocks=3),
        "444_restart_rows": dict(subsampling="4:4:4", quality=80, restart_marker_rows=1),
        "progressive_444": dict(subsampling="4:4:4", quality=85, progressive=True),
        "progressive_420": dict(subsampling="4:2:0", quality=80, progressive=True),
        "progressive_422_restart": dict(subsampling="4:2:2", quality=70, progressive=True, restart_marker_blocks=2),
        "q100": dict(subsampling="4:4:4", quality=100),
    }
    for name, opts in variants.items():
        name = "jpeg_%s.jpg" % name
        src.save(name, "JPEG", **opts)
        expect_pil(name, Image.open(name))
    # Pillow cannot write 4:1:1 or 4:4:0. But their MCUs hold as many blocks
    # as those of 4:2:0 and 4:2:2, so with the right image size, changing the
    # luma sampling factors in the frame header gives a valid (scrambled) file.
    for name, size, sub, old, new in [("411", (64, 32), "4:2:0", 0x22, 0x41), ("440", (32, 32), "4:2:2", 0x21, 0x12)]:
        buf = io.BytesIO()
        photo(*size).save(buf, "JPEG", quality=85, subsampling=sub)
        data = bytearray(buf.getvalue())
        sof = data.index(b"\xff\xc0")
        assert data[sof + 11] == old
        data[sof + 11] = new
        name = "jpeg_%s.jpg" % name
        open(name, "wb").write(data)
        expect_pil(name, Image.open(name))
    grey = src.convert("L")
    grey.save("jpeg_grey.jpg", "JPEG", quality=85)
    grey.save("jpeg_grey_progressive.jpg", "JPEG", quality=85, progressive=True)
    src.convert("CMYK").save("jpeg_cmyk.jpg", "JPEG", quality=90)
    src.save("jpeg_rgb.jpg", "JPEG", quality=90, keep_rgb=True)
    # Flip the Adobe segment's transform byte: the same data read as YCCK.
    data = bytearray(open("jpeg_cmyk.jpg", "rb").read())
    adobe = data.index(b"Adobe")
    assert data[adobe + 11] == 0
    data[adobe + 11] = 2
    open("jpeg_ycck.jpg", "wb").write(data)
    assert Image.open("jpeg_ycck.jpg").convert("RGB").tobytes() != Image.open("jpeg_cmyk.jpg").convert("RGB").tobytes()
    for name in ["jpeg_grey.jpg", "jpeg_grey_progressive.jpg", "jpeg_cmyk.jpg", "jpeg_ycck.jpg", "jpeg_rgb.jpg"]:
        expect_pil(name, Image.open(name).convert("RGB"))
    for w, h in [(1, 1), (7, 9), (16, 16), (17, 33)]:
        for sub in ("4:4:4", "4:2:0"):
            name = "jpeg_%dx%d_%s.jpg" % (w, h, sub.replace(":", ""))
            photo(40, 40).crop((0, 0, w, h)).save(name, "JPEG", quality=88, subsampling=sub)
            expect_pil(name, Image.open(name))
    # Exif orientations: expect the image the way it should be shown.
    small = photo(20, 12)
    for o in range(1, 9):
        name = "jpeg_orientation_%d.jpg" % o
        exif = Image.Exif()
        exif[0x0112] = o
        small.save(name, "JPEG", quality=90, subsampling="4:4:4", exif=exif)
        expect_pil(name, ImageOps.exif_transpose(Image.open(name)))

# ---------------------------------------------------------------- GIF

def lzw(indices, min_code):
    """GIF LZW with clear codes when the table fills."""
    clear, end = 1 << min_code, (1 << min_code) + 1
    out, bits, nbits = bytearray(), 0, 0
    def emit(code, width):
        nonlocal bits, nbits
        bits |= code << nbits
        nbits += width
        while nbits >= 8:
            out.append(bits & 255)
            bits >>= 8
            nbits -= 8
    table = {(i,): i for i in range(clear)}
    width, nxt = min_code + 1, end + 1
    emit(clear, width)
    cur = ()
    for i in indices:
        if cur + (i,) in table:
            cur += (i,)
            continue
        emit(table[cur], width)
        if nxt < 4096:
            table[cur + (i,)] = nxt
            if nxt == 1 << width and width < 12:
                width += 1
            nxt += 1
        else:
            emit(clear, width)
            table = {(i,): i for i in range(clear)}
            width, nxt = min_code + 1, end + 1
        cur = (i,)
    emit(table[cur], width)
    emit(end, width)
    if nbits:
        out.append(bits)
    return bytes([min_code]) + b"".join(bytes([len(out[i:i + 255])]) + out[i:i + 255] for i in range(0, len(out), 255)) + b"\0"

def gif_fixtures():
    src = photo(40, 30)
    pal = src.quantize(64)
    pal.save("gif_plain.gif", interlace=False)
    pal.save("gif_interlaced.gif", interlace=True)
    for name in ["gif_plain.gif", "gif_interlaced.gif"]:
        expect_pil(name, Image.open(name))
    # Transparency.
    t = pal.copy()
    t.paste(63, [5, 5, 20, 12])
    t.save("gif_transparent.gif", transparency=63)
    expect_pil("gif_transparent.gif", Image.open("gif_transparent.gif"))
    # Animation: we want the first frame.
    frames = [pal, ImageOps.mirror(pal), ImageOps.flip(pal)]
    frames[0].save("gif_animated.gif", save_all=True, append_images=frames[1:], duration=100, loop=0)
    expect_pil("gif_animated.gif", Image.open("gif_animated.gif"))
    # Hand-made: a frame smaller than the screen, with a local palette, an
    # application extension and a comment first; enough noise to fill the
    # LZW table more than once (clear codes).
    sw, sh, left, top, fw, fh = 90, 70, 7, 5, 80, 60
    glob = bytes([9, 9, 9] * 4)
    local = bytes(random.randrange(256) for _ in range(3 * 256))
    indices = [random.randrange(256) if (x // 8 + y // 8) % 2 else (x + y) % 7 for y in range(fh) for x in range(fw)]
    gif = b"GIF89a" + struct.pack("<HHBBB", sw, sh, 0x80 | 1, 0, 0) + glob
    gif += b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00" + b"\x21\xfe\x05hello\x00"
    gif += b"\x21\xf9\x04\x01\x00\x00\x03\x00"  # transparent index 3
    gif += b"\x2c" + struct.pack("<HHHHB", left, top, fw, fh, 0x80 | 7) + local + lzw(indices, 8) + b"\x3b"
    open("gif_offset_local.gif", "wb").write(gif)
    rgba = bytearray(sw * sh * 4)
    for i, index in enumerate(indices):
        x, y = left + i % fw, top + i // fw
        if index != 3:
            rgba[(y * sw + x) * 4:(y * sw + x) * 4 + 4] = local[index * 3:index * 3 + 3] + b"\xff"
    expect("gif_offset_local.gif", sw, sh, rgba)
    pil = Image.open("gif_offset_local.gif").convert("RGBA").tobytes()
    assert all(pil[i:i + 4] == rgba[i:i + 4] or pil[i + 3] == rgba[i + 3] == 0 for i in range(0, len(rgba), 4))
    # Two colours (the smallest code size).
    bw = [(x ^ y) & 1 if x < 9 else 0 for y in range(11) for x in range(17)]
    gif = b"GIF87a" + struct.pack("<HHBBB", 17, 11, 0x80, 0, 0) + bytes([0, 0, 0, 255, 255, 255])
    gif += b"\x2c" + struct.pack("<HHHHB", 0, 0, 17, 11, 0) + lzw(bw, 2) + b"\x3b"
    open("gif_two_colours.gif", "wb").write(gif)
    expect("gif_two_colours.gif", 17, 11, b"".join(bytes([v * 255] * 3 + [255]) for v in bw))

# ---------------------------------------------------------------- BMP, ICO

def bmp_file(header, palette, pixels):
    off = 14 + len(header) + len(palette)
    return b"BM" + struct.pack("<IHHI", off + len(pixels), 0, 0, off) + header + palette + pixels

def bmp_fixtures():
    src = photo(21, 14)
    for name, im in [("bmp_24.bmp", src), ("bmp_8.bmp", src.quantize(200)), ("bmp_4.bmp", src.quantize(16)),
                     ("bmp_1.bmp", src.convert("1")), ("bmp_grey.bmp", src.convert("L"))]:
        im.save(name)
        expect_pil(name, Image.open(name))
    rgba = src.convert("RGBA")
    rgba.putalpha(Image.linear_gradient("L").resize(src.size))
    # Plain 32-bit: the fourth byte is padding, whatever it holds (as browsers and Pillow read it).
    rgba.save("bmp_32.bmp")
    expect_pil("bmp_32.bmp", Image.open("bmp_32.bmp"))
    # BITMAPV4HEADER with an alpha mask, channels in an unusual order (ARGB bytes).
    rows = b"".join(bytes(v for x in range(rgba.width) for v in (lambda p: (p[3], p[0], p[1], p[2]))(rgba.getpixel((x, y))))
                    for y in reversed(range(rgba.height)))
    v4 = struct.pack("<IiiHHIIiiII", 108, rgba.width, rgba.height, 1, 32, 3, len(rows), 0, 0, 0, 0)
    v4 += struct.pack("<IIII", 0x0000ff00, 0x00ff0000, 0xff000000, 0x000000ff) + b"\0" * 52
    open("bmp_v4_alpha.bmp", "wb").write(bmp_file(v4, b"", rows))
    expect_pil("bmp_v4_alpha.bmp", rgba)
    w, h = 5, 3
    px = [[(x * 50, y * 100, 255 - x * 40) for x in range(w)] for y in range(h)]
    flat = [v for row in px for p in row for v in p + (255,)]
    # Top-down 24-bit (negative height).
    rows = b"".join(b"".join(bytes([b, g, r]) for r, g, b in row) + b"\0" for row in px)
    open("bmp_24_topdown.bmp", "wb").write(bmp_file(struct.pack("<IiiHHIIiiII", 40, w, -h, 1, 24, 0, len(rows), 0, 0, 0, 0), b"", rows))
    expect("bmp_24_topdown.bmp", w, h, flat)
    # OS/2 BITMAPCOREHEADER, 24-bit.
    rows_up = b"".join(b"".join(bytes([b, g, r]) for r, g, b in row) + b"\0" for row in reversed(px))
    open("bmp_core.bmp", "wb").write(bmp_file(struct.pack("<IHHHH", 12, w, h, 1, 24), b"", rows_up))
    expect("bmp_core.bmp", w, h, flat)
    # 16-bit 5-6-5 with BI_BITFIELDS, and plain 5-5-5.
    def pack16(rbits, gbits, bbits):
        out, exp = b"", []
        for row in reversed(px):
            line = b""
            for r, g, b in row:
                r, g, b = r >> (8 - rbits), g >> (8 - gbits), b >> (8 - bbits)
                line += struct.pack("<H", r << (gbits + bbits) | g << bbits | b)
            out += line + b"\0" * (-len(line) % 4)
        for row in px:
            for r, g, b in row:
                exp += [(r >> (8 - rbits)) * 255 // ((1 << rbits) - 1), (g >> (8 - gbits)) * 255 // ((1 << gbits) - 1),
                        (b >> (8 - bbits)) * 255 // ((1 << bbits) - 1), 255]
        return out, exp
    data, exp = pack16(5, 6, 5)
    masks = struct.pack("<III", 0xf800, 0x07e0, 0x001f)
    open("bmp_565.bmp", "wb").write(bmp_file(struct.pack("<IiiHHIIiiII", 40, w, h, 1, 16, 3, len(data), 0, 0, 0, 0) + masks, b"", data))
    expect("bmp_565.bmp", w, h, exp)
    data, exp = pack16(5, 5, 5)
    open("bmp_555.bmp", "wb").write(bmp_file(struct.pack("<IiiHHIIiiII", 40, w, h, 1, 16, 0, len(data), 0, 0, 0, 0), b"", data))
    expect("bmp_555.bmp", w, h, exp)
    # RLE8: runs, literals (odd length, so padded), a delta, end of line / bitmap.
    pal = [(i * 60, 255 - i * 60, i * 30) for i in range(4)]
    palette = b"".join(bytes([b, g, r, 0]) for r, g, b in pal)
    rle = bytes([4, 1, 2, 2, 0, 0,          # row 0 (bottom): 1 1 1 1 2 2
                 0, 3, 3, 2, 1, 0, 3, 3, 0, 0,  # row 1: literal 3 2 1, then 3 3 3
                 0, 2, 2, 1, 2, 3, 2, 0, 0, 1])  # delta (+2, +1) to row 3, x=2: 3 3 0 0
    grid = [[0] * 6 for _ in range(4)]
    grid[0] = [1, 1, 1, 1, 2, 2]
    grid[1] = [3, 2, 1, 3, 3, 3]
    grid[3][2:4] = [3, 3]
    open("bmp_rle8.bmp", "wb").write(bmp_file(struct.pack("<IiiHHIIiiII", 40, 6, 4, 1, 8, 1, len(rle), 0, 0, 4, 0), palette, rle))
    expect("bmp_rle8.bmp", 6, 4, [v for row in reversed(grid) for i in row for v in pal[i] + (255,)])
    assert Image.open("bmp_rle8.bmp").convert("RGBA").tobytes() == open("bmp_rle8.bmp.rgba", "rb").read()[8:]

    # Icons: BMP entries (with AND mask) and PNG entries; the largest wins.
    icon = photo(32, 32).convert("RGBA")
    icon.putalpha(Image.radial_gradient("L").resize((32, 32)).point(lambda v: 255 - v))
    icon.save("ico_bmp.ico", sizes=[(16, 16), (32, 32)], bitmap_format="bmp")
    icon.save("ico_png.ico", sizes=[(16, 16), (32, 32), (24, 24)])
    for name in ["ico_bmp.ico", "ico_png.ico"]:
        im = Image.open(name)
        assert im.size == (32, 32)
        expect_pil(name, im)
    # 4-bit icon whose transparency comes from the AND mask alone.
    w = h = 9
    pal16 = [(i * 17, 255 - i * 17, (i * 53) % 256) for i in range(16)]
    idx = [[(x + y) % 16 for x in range(w)] for y in range(h)]
    hole = [[(x - 4) ** 2 + (y - 4) ** 2 > 17 for x in range(w)] for y in range(h)]
    xor = b""
    for row in reversed(idx):
        line = bytes((row[i] << 4 | (row[i + 1] if i + 1 < w else 0)) for i in range(0, w, 2))
        xor += line + b"\0" * (-len(line) % 4)
    and_mask = b""
    for row in reversed(hole):
        bits = "".join("1" if t else "0" for t in row).ljust(32, "0")
        and_mask += int(bits, 2).to_bytes(4, "big")
    dib = struct.pack("<IiiHHIIiiII", 40, w, h * 2, 1, 4, 0, 0, 0, 0, 0, 0) + b"".join(bytes([b, g, r, 0]) for r, g, b in pal16) + xor + and_mask
    ico = struct.pack("<HHH", 0, 1, 1) + struct.pack("<BBBBHHII", w, h, 16, 0, 1, 4, len(dib), 22) + dib
    open("ico_4bit_mask.ico", "wb").write(ico)
    expect("ico_4bit_mask.ico", w, h, [v for y in range(h) for x in range(w) for v in pal16[idx[y][x]] + ((0,) if hole[y][x] else (255,))])
    assert Image.open("ico_4bit_mask.ico").convert("RGBA").tobytes() == open("ico_4bit_mask.ico.rgba", "rb").read()[8:]

# ---------------------------------------------------------------- WebP
#
# Pillow writes the plain files. Encoder settings it does not expose (simple
# loop filter, several token partitions, raw alpha) go through libwebp itself
# with ctypes; alpha filters and animation frames at an offset are assembled
# here. Expected pixels are always libwebp's own decode, through Pillow.

def libwebp_encode(im, **overrides):
    """Lossy-encode an RGB(A) image with libwebp, setting WebPConfig fields by name."""
    import ctypes
    lib = ctypes.CDLL("libwebp.so.7")
    fields = ["lossless", "quality", "method", "image_hint", "target_size", "target_PSNR", "segments",
              "sns_strength", "filter_strength", "filter_sharpness", "filter_type", "autofilter",
              "alpha_compression", "alpha_filtering", "alpha_quality", "pass", "show_compressed",
              "preprocessing", "partitions", "partition_limit"]
    config = ctypes.create_string_buffer(512)
    lib.WebPConfigInitInternal.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_float, ctypes.c_int]
    assert lib.WebPConfigInitInternal(config, 0, ctypes.c_float(75.0), 0x0200)
    # Sanity-check the layout we assume against the documented defaults.
    assert struct.unpack_from("<if5i", config.raw, 0)[1:3] == (75.0, 4)
    assert struct.unpack_from("<6i", config.raw, 24) == (4, 50, 60, 0, 1, 0)
    for name, value in overrides.items():
        struct.pack_into("<f" if name in ("quality", "target_PSNR") else "<i", config, 4 * fields.index(name), value)
    assert lib.WebPValidateConfig(config)
    im = im.convert("RGBA")
    pic = ctypes.create_string_buffer(1024)
    assert lib.WebPPictureInitInternal(pic, 0x0200)
    struct.pack_into("<II", pic, 8, im.width, im.height)
    rgba = ctypes.create_string_buffer(im.tobytes())
    assert lib.WebPPictureImportRGBA(pic, rgba, im.width * 4)
    writer = ctypes.create_string_buffer(64)
    lib.WebPMemoryWriterInit(writer)
    struct.pack_into("<QQ", pic, 96, ctypes.cast(lib.WebPMemoryWrite, ctypes.c_void_p).value, ctypes.addressof(writer))
    assert lib.WebPEncode(config, pic)
    mem, size = struct.unpack_from("<QQ", writer.raw, 0)
    out = ctypes.string_at(mem, size)
    lib.WebPPictureFree(pic)
    lib.WebPMemoryWriterClear(writer)
    return out

def riff_chunk(kind, body):
    return kind + struct.pack("<I", len(body)) + body + b"\0" * (len(body) & 1)

def riff(chunks):
    body = b"WEBP" + b"".join(chunks)
    return b"RIFF" + struct.pack("<I", len(body)) + body

def webp_chunks(data):
    """The top-level chunks of a WebP file, as (fourcc, body)."""
    out, pos = [], 12
    while pos + 8 <= len(data):
        size = struct.unpack_from("<I", data, pos + 4)[0]
        out.append((data[pos:pos + 4], data[pos + 8:pos + 8 + size]))
        pos += 8 + size + (size & 1)
    return out

def vp8x(flags, w, h):
    return riff_chunk(b"VP8X", struct.pack("<I", flags) + (w - 1).to_bytes(3, "little") + (h - 1).to_bytes(3, "little"))

def webp_fixtures():
    rng = random.Random(5678)

    def noisy(w, h, amount=24):
        im = photo(w, h)
        px = im.load()
        for y in range(h):
            for x in range(w):
                px[x, y] = tuple(max(0, min(255, c + rng.randrange(-amount, amount + 1))) for c in px[x, y])
        return im

    def with_alpha(im):
        im = im.convert("RGBA")
        w, h = im.size
        alpha = Image.new("L", (w, h))
        alpha.putdata([0 if (x - w // 3) ** 2 + (y - h // 2) ** 2 < (h // 4) ** 2 else min(255, (x * 7 + y * 3) % 300)
                       for y in range(h) for x in range(w)])
        im.putalpha(alpha)
        return im

    def save(name, im, **opts):
        im.save(name, "WEBP", **opts)
        expect_webp(name)

    def expect_webp(name):
        im = Image.open(name)
        assert im.format == "WEBP"
        im.seek(0)
        expect_pil(name, im)

    # Lossless: photo-like (predictor, cross-colour and subtract-green
    # transforms, colour cache, meta prefix codes), palettes with pixel
    # bundling at 1, 2 and 4 bits and without, alpha, a single pixel.
    save("webp_lossless_photo.webp", noisy(61, 43, 6), lossless=True, quality=100, method=6)
    save("webp_lossless_photo_fast.webp", noisy(61, 43, 6), lossless=True, quality=0, method=0)
    save("webp_lossless_big.webp", noisy(130, 97, 2), lossless=True, quality=50, method=4)
    save("webp_lossless_alpha.webp", with_alpha(noisy(47, 39, 4)), lossless=True, quality=90, method=5, exact=True)
    # Random pixels, so that a palette beats everything else.
    for colours in [2, 3, 11, 16, 200]:
        palette = [(rng.randrange(256), rng.randrange(256), rng.randrange(256), rng.choice([255, 255, 0, 128]))
                   for _ in range(colours)]
        im = Image.new("RGBA", (53, 31))
        im.putdata([palette[rng.randrange(colours)] for _ in range(53 * 31)])
        save("webp_lossless_palette_%d.webp" % colours, im, lossless=True, quality=100, method=6, exact=True)
    save("webp_lossless_1x1.webp", Image.new("RGBA", (1, 1), (10, 20, 30, 40)), lossless=True)

    # Lossy at a few qualities and sizes (not multiples of 16), with alpha.
    save("webp_lossy_q90.webp", noisy(83, 61), quality=90)
    save("webp_lossy_q40.webp", noisy(83, 61), quality=40, method=6)
    save("webp_lossy_q5.webp", noisy(50, 33), quality=5)
    save("webp_lossy_flat.webp", photo(40, 24), quality=75)
    save("webp_lossy_1x1.webp", Image.new("RGB", (1, 1), (200, 100, 50)), quality=80)
    save("webp_lossy_alpha.webp", with_alpha(noisy(57, 40)), quality=70, alpha_quality=100)
    save("webp_lossy_alpha_q30.webp", with_alpha(noisy(57, 40)), quality=50, alpha_quality=30)

    # Encoder settings Pillow cannot reach.
    def raw(name, data):
        open(name, "wb").write(data)
        expect_webp(name)
    raw("webp_lossy_simple_filter.webp", libwebp_encode(noisy(70, 50), quality=60, filter_type=0, filter_strength=50))
    raw("webp_lossy_partitions.webp", libwebp_encode(noisy(70, 50), quality=70, partitions=3, segments=4, filter_sharpness=5))
    raw("webp_lossy_sharp_filter.webp", libwebp_encode(noisy(70, 50), quality=30, filter_strength=100, filter_sharpness=2, segments=2))
    raw("webp_lossy_alpha_raw.webp", libwebp_encode(with_alpha(noisy(35, 26)), quality=60, alpha_compression=0))

    # Key frames from libvpx (through ffmpeg), which libwebp's encoder
    # cannot make: several token partitions, skipped macroblocks.
    def libvpx_encode(im, *args):
        import subprocess
        ivf = subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgb24",
                              "-s", "%dx%d" % im.size, "-i", "-", "-frames:v", "1", "-c:v", "libvpx"] + list(args) + ["-f", "ivf", "-"],
                             input=im.convert("RGB").tobytes(), capture_output=True, check=True).stdout
        size = struct.unpack_from("<I", ivf, 32)[0]
        return riff([riff_chunk(b"VP8 ", ivf[44:44 + size])])
    raw("webp_lossy_libvpx_4_partitions.webp", libvpx_encode(noisy(90, 70, 10), "-slices", "4", "-b:v", "200k"))
    raw("webp_lossy_libvpx_8_partitions.webp", libvpx_encode(photo(60, 140), "-slices", "8", "-b:v", "100k"))

    # Raw alpha planes run through each of the three prediction filters.
    base = with_alpha(noisy(33, 22))
    w, h = base.size
    alpha = base.getchannel("A").tobytes()
    vp8 = dict(webp_chunks(libwebp_encode(base.convert("RGB"), quality=80)))[b"VP8 "]
    def at(x, y):
        return alpha[y * w + x]
    for method in [1, 2, 3]:
        out = bytearray()
        for y in range(h):
            for x in range(w):
                if x == 0 and y == 0:
                    pred = 0
                elif y == 0:
                    pred = at(x - 1, 0)
                elif x == 0:
                    pred = at(0, y - 1)
                elif method == 1:
                    pred = at(x - 1, y)
                elif method == 2:
                    pred = at(x, y - 1)
                else:
                    pred = max(0, min(255, at(x - 1, y) + at(x, y - 1) - at(x - 1, y - 1)))
                out.append((at(x, y) - pred) & 255)
        raw("webp_alpha_filter_%d.webp" % method,
            riff([vp8x(0x10, w, h), riff_chunk(b"ALPH", bytes([method << 2]) + bytes(out)), riff_chunk(b"VP8 ", vp8)]))

    # Animation: the first frame. One from Pillow (libwebp's anim encoder),
    # and one whose first frame is smaller than the canvas, with metadata
    # chunks around it.
    frames = [with_alpha(noisy(40, 30)), noisy(40, 30), photo(40, 30)]
    frames[0].save("webp_anim.webp", "WEBP", save_all=True, append_images=frames[1:], duration=100, loop=0, quality=80)
    expect_webp("webp_anim.webp")
    buf = io.BytesIO()
    with_alpha(noisy(21, 13)).save(buf, "WEBP", lossless=True)
    small = dict(webp_chunks(buf.getvalue()))[b"VP8L"]
    frame = (4).to_bytes(3, "little") + (3).to_bytes(3, "little") + (20).to_bytes(3, "little") + (12).to_bytes(3, "little")
    frame += (100).to_bytes(3, "little") + b"\x02"
    second = dict(webp_chunks(libwebp_encode(noisy(30, 20), quality=50)))[b"VP8 "]
    frame2 = bytes(6) + (29).to_bytes(3, "little") + (19).to_bytes(3, "little") + (100).to_bytes(3, "little") + b"\0"
    raw("webp_anim_offset.webp", riff([
        vp8x(0x02 | 0x10 | 0x20 | 0x08, 40, 30), riff_chunk(b"ICCP", b"not really a profile"),
        riff_chunk(b"ANIM", bytes([0, 0, 255, 255]) + struct.pack("<H", 0)),
        riff_chunk(b"ANMF", frame + riff_chunk(b"VP8L", small)),
        riff_chunk(b"ANMF", frame2 + riff_chunk(b"VP8 ", second)),
        riff_chunk(b"EXIF", b"II*\0\x08\0\0\0\0\0")]))

import sys
sections = {"png": png_fixtures, "jpeg": jpeg_fixtures, "gif": gif_fixtures, "bmp": bmp_fixtures, "webp": webp_fixtures}
for section in sys.argv[1:] or sections:
    sections[section]()
