"""Build a tiny CFF2 variable font (wght 400..800) from Ubuntu's glyphs."""
import sys, os
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer, build as varbuild
from fontTools.subset import Subsetter, Options
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.t2CharStringPen import T2CharStringPen
from fontTools.designspaceLib import DesignSpaceDocument, SourceDescriptor, AxisDescriptor

out_dir = sys.argv[1]
src = '/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf'
text = 'Hamb'

def master(weight, path):
    f = TTFont(src)
    opts = Options()
    opts.layout_features = []
    opts.notdef_outline = True
    s = Subsetter(opts)
    s.populate(text=text)
    s.subset(f)
    f = instancer.instantiateVariableFont(f, {'wght': weight, 'wdth': 100})
    order = f.getGlyphOrder()
    gs = f.getGlyphSet()
    charstrings = {}
    for name in order:
        pen = T2CharStringPen(gs[name].width, gs)
        gs[name].draw(pen)
        charstrings[name] = pen.getCharString()
    fb = FontBuilder(f['head'].unitsPerEm, isTTF=False)
    fb.setupGlyphOrder(order)
    fb.setupCharacterMap(f.getBestCmap())
    fb.setupCFF('TestCFF2', {'FullName': 'Test CFF2'}, charstrings, {})
    fb.setupHorizontalMetrics({n: f['hmtx'][n] for n in order})
    fb.setupHorizontalHeader(ascent=f['hhea'].ascent, descent=f['hhea'].descent)
    fb.setupNameTable({'familyName': 'Test CFF2', 'styleName': 'W%d' % weight})
    fb.setupOS2(usWeightClass=weight)
    fb.setupPost()
    fb.save(path)

a = os.path.join(out_dir, 'm400.otf')
b = os.path.join(out_dir, 'm800.otf')
master(400, a)
master(800, b)
doc = DesignSpaceDocument()
axis = AxisDescriptor()
axis.tag, axis.name, axis.minimum, axis.default, axis.maximum = 'wght', 'Weight', 400, 400, 800
doc.addAxis(axis)
for path, w in ((a, 400), (b, 800)):
    s = SourceDescriptor()
    s.path = path
    s.location = {'Weight': w}
    doc.addSource(s)
vf, _, _ = varbuild(doc)
print(sorted(vf.keys()))
vf.save(os.path.join(out_dir, 'cff2-variable.otf'))
print(os.path.getsize(os.path.join(out_dir, 'cff2-variable.otf')))
