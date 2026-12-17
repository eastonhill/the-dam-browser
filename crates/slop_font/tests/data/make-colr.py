"""Build tests/data/colr.ttf: "A" is a COLR glyph of a red square with a
blue square over its top right quarter; "B" is a red square layer under a
foreground-coloured one. Run: python3 make-colr.py colr.ttf"""
import sys
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen


def square(x0, y0, x1, y1):
    pen = TTGlyphPen(None)
    pen.moveTo((x0, y0))
    pen.lineTo((x0, y1))
    pen.lineTo((x1, y1))
    pen.lineTo((x1, y0))
    pen.closePath()
    return pen.glyph()


fb = FontBuilder(1000, isTTF=True)
order = ['.notdef', 'A', 'B', 'big', 'corner']
fb.setupGlyphOrder(order)
fb.setupCharacterMap({ord('A'): 'A', ord('B'): 'B'})
glyphs = {
    '.notdef': square(0, 0, 500, 700),
    'A': square(0, 0, 1000, 1000),
    'B': square(0, 0, 1000, 1000),
    'big': square(0, 0, 1000, 1000),
    'corner': square(500, 500, 1000, 1000),
}
fb.setupGlyf(glyphs)
fb.setupHorizontalMetrics({n: (1000, 0) for n in order})
fb.setupHorizontalHeader(ascent=1000, descent=0)
fb.setupNameTable({'familyName': 'Test COLR', 'styleName': 'Regular'})
fb.setupOS2()
fb.setupPost()
fb.setupCPAL([[(1, 0, 0, 1), (0, 0, 1, 1)]])
fb.setupCOLR({'A': [('big', 0), ('corner', 1)], 'B': [('big', 0), ('corner', 0xFFFF)]}, version=0)
fb.save(sys.argv[1])
