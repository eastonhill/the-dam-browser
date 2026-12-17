"""Generates crates/slop_js/src/regex/unicode_tables.rs from Python's unicodedata.

Usage: python3 tools/gen_regex_unicode_tables.py src/regex/unicode_tables.rs

The General_Category table is exact for the Unicode version of the Python
used; Bidi_Mirrored and Unified_Ideograph come from the same database.
"""
import sys
import unicodedata as u

out_path = sys.argv[1]
# Index order of the categories; regex.rs has matching GC_* constants.
CATS = ['Lu', 'Ll', 'Lt', 'Lm', 'Lo', 'Mn', 'Mc', 'Me', 'Nd', 'Nl', 'No',
        'Pc', 'Pd', 'Ps', 'Pe', 'Pi', 'Pf', 'Po', 'Sm', 'Sc', 'Sk', 'So',
        'Zs', 'Zl', 'Zp', 'Cc', 'Cf', 'Cs', 'Co', 'Cn']

runs = []
prev = None
for cp in range(0x110000):
    c = u.category(chr(cp))
    if c != prev:
        runs.append((cp, CATS.index(c)))
        prev = c


def ranges(pred):
    out = []
    for cp in range(0x110000):
        if pred(cp):
            if out and out[-1][1] == cp - 1:
                out[-1][1] = cp
            else:
                out.append([cp, cp])
    return out


mirrored = ranges(lambda cp: u.mirrored(chr(cp)) == 1)
# The twelve unified ideographs in the CJK Compatibility Ideographs block.
COMPAT_UNIFIED = {0xFA0E, 0xFA0F, 0xFA11, 0xFA13, 0xFA14, 0xFA1F, 0xFA21,
                  0xFA23, 0xFA24, 0xFA27, 0xFA28, 0xFA29}
unified = ranges(lambda cp: cp in COMPAT_UNIFIED
                 or u.name(chr(cp), '').startswith('CJK UNIFIED IDEOGRAPH-'))


def rows(items, per):
    lines = []
    for i in range(0, len(items), per):
        lines.append('    ' + ' '.join(items[i:i + per]))
    return '\n'.join(lines)


def table(f, doc, name, rs):
    f.write('/// %s\n' % doc)
    f.write('pub(super) static %s: [(u32, u32); %d] = [\n' % (name, len(rs)))
    f.write(rows(['(0x%X, 0x%X),' % tuple(r) for r in rs], 8))
    f.write('\n];\n\n')


with open(out_path, 'w') as f:
    f.write('//! Unicode %s property data for regular expressions, generated from the\n' % u.unidata_version)
    f.write('//! Unicode Character Database. Do not edit by hand: regenerate with\n')
    f.write('//! tools/gen_regex_unicode_tables.py.\n\n')
    f.write('/// General_Category runs: (first code point, category index), sorted; a\n')
    f.write('/// run lasts until the next one starts. Index order: %s.\n' % ' '.join(CATS))
    f.write('pub(super) static GC_RUNS: [(u32, u8); %d] = [\n' % len(runs))
    f.write(rows(['(0x%X, %d),' % r for r in runs], 10))
    f.write('\n];\n\n')
    table(f, 'Bidi_Mirrored=Yes.', 'BIDI_MIRRORED', mirrored)
    table(f, 'Unified_Ideograph=Yes.', 'UNIFIED_IDEOGRAPH', unified)
print(len(runs), len(mirrored), len(unified))
