#!/usr/bin/env python3
"""Regenerates the fixtures in this directory with Python's zlib (run from here)."""
import gzip, struct, zlib

def corpus(n, seed):
    """Must match `corpus()` in ../inflate.rs."""
    words = [b"the", b"quick", b"brown", b"fox", b"jumps", b"over", b"lazy", b"dog", b"GET", b"/index.html",
             b"HTTP/1.1", b"200", b"404", b"<div class=\"mw-body\">", b"</div>", b"\n", b"  ", b"0123456789",
             b"\xc3\xa5\xc3\xa4\xc3\xb6", b"SlopBrowse"]
    out = bytearray()
    x = seed
    while len(out) < n:
        x = (x * 1103515245 + 12345) & 0x7fffffff
        r = x >> 8
        if r % 7 == 0:
            out += bytes([(r >> 3) & 0xff, (r >> 11) & 0xff])
        else:
            out += words[r % len(words)] + b" "
    return bytes(out[:n])

def big(small):
    """Four megabytes built from overlapping slices of `small`."""
    out = bytearray()
    i = 0
    while len(out) < 4_000_000:
        start = (i * 37) % 50000
        out += b"%08d" % i + small[start:start + 3000]
        i += 1
    return bytes(out)

small = corpus(60000, 1)
for lvl in (0, 1, 6, 9):
    open(f"small.{lvl}.zz", "wb").write(zlib.compress(small, lvl))

c = zlib.compressobj(9, zlib.DEFLATED, -15, 9, zlib.Z_FIXED)
open("small.fixed.raw", "wb").write(c.compress(small) + c.flush())

# Many blocks, with empty stored blocks in between.
c = zlib.compressobj(6, zlib.DEFLATED, -15)
parts = []
for i in range(0, len(small), 7000):
    parts += [c.compress(small[i:i + 7000]), c.flush(zlib.Z_FULL_FLUSH)]
open("small.flushed.raw", "wb").write(b"".join(parts) + c.flush())

def member(data, lvl):
    """A gzip member with every optional header field."""
    c = zlib.compressobj(lvl, zlib.DEFLATED, -15)
    body = c.compress(data) + c.flush()
    extra = b"AB\x03\x00xyz"
    hdr = b"\x1f\x8b\x08" + bytes([0x02 | 0x04 | 0x08 | 0x10]) + b"\0\0\0\0\x00\x03"
    hdr += struct.pack("<H", len(extra)) + extra + b"name.txt\0" + b"a comment\0"
    hdr += struct.pack("<H", zlib.crc32(hdr) & 0xffff)
    return hdr + body + struct.pack("<II", zlib.crc32(data), len(data))

open("multi.gz", "wb").write(member(small[:30000], 9) + gzip.compress(small[30000:], 1, mtime=0) + b"\0" * 17)

data = big(small)
open("big.6.gz", "wb").write(gzip.compress(data, 6, mtime=0))
print("small", zlib.crc32(small), zlib.adler32(small))
print("big", len(data), zlib.crc32(data), zlib.adler32(data))
