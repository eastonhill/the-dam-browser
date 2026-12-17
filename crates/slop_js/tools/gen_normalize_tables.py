"""Generates crates/slop_js/src/normalize_tables.rs from Python's unicodedata.

Usage: python3 tools/gen_normalize_tables.py src/normalize_tables.rs
"""
import sys
import unicodedata as u

out_path = sys.argv[1]
decomp = []  # (cp, compat, [cps])
for cp in range(0x110000):
    if 0xAC00 <= cp <= 0xD7A3:
        continue  # Hangul syllables are algorithmic
    d = u.decomposition(chr(cp))
    if not d:
        continue
    compat = d.startswith('<')
    parts = d.split()
    if compat:
        parts = parts[1:]
    decomp.append((cp, compat, [int(x, 16) for x in parts]))

data = []
index = []
for cp, compat, parts in decomp:
    off = len(data)
    data.extend(parts)
    assert len(parts) < 128 and off < 65536
    index.append((cp, off, len(parts) | (0x80 if compat else 0)))

ccc = []
cur = None
for cp in range(0x110000):
    c = u.combining(chr(cp))
    if c == 0:
        if cur:
            ccc.append(cur)
            cur = None
        continue
    if cur and cur[1] == cp - 1 and cur[2] == c:
        cur = (cur[0], cp, c)
    else:
        if cur:
            ccc.append(cur)
        cur = (cp, cp, c)
if cur:
    ccc.append(cur)

compose = []
for cp, compat, parts in decomp:
    if compat or len(parts) != 2:
        continue
    if u.normalize('NFC', chr(parts[0]) + chr(parts[1])) == chr(cp):
        compose.append((parts[0], parts[1], cp))
compose.sort()

def rows(items, per):
    lines = []
    for i in range(0, len(items), per):
        lines.append('    ' + ' '.join(items[i:i + per]))
    return '\n'.join(lines)

with open(out_path, 'w') as f:
    f.write('//! Unicode %s normalization data, generated from the Unicode Character\n' % u.unidata_version)
    f.write('//! Database (decompositions, canonical combining classes, primary composites).\n')
    f.write('//! Do not edit by hand: regenerate with tools/gen_normalize_tables.py.\n\n')
    f.write('/// (code point, offset into DECOMP_DATA, length | 0x80 if compatibility)\n')
    f.write('pub static DECOMP: [(u32, u16, u8); %d] = [\n' % len(index))
    f.write(rows(['(0x%X, %d, %d),' % t for t in index], 6))
    f.write('\n];\n\n')
    f.write('pub static DECOMP_DATA: [u32; %d] = [\n' % len(data))
    f.write(rows(['0x%X,' % x for x in data], 12))
    f.write('\n];\n\n')
    f.write('/// (first, last, canonical combining class)\n')
    f.write('pub static CCC: [(u32, u32, u8); %d] = [\n' % len(ccc))
    f.write(rows(['(0x%X, 0x%X, %d),' % t for t in ccc], 6))
    f.write('\n];\n\n')
    f.write('/// (first, second, composite), sorted\n')
    f.write('pub static COMPOSE: [(u32, u32, u32); %d] = [\n' % len(compose))
    f.write(rows(['(0x%X, 0x%X, 0x%X),' % t for t in compose], 5))
    f.write('\n];\n')
print(len(index), len(data), len(ccc), len(compose))
