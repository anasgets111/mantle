# fire.ttf

One `COLR` version 0 glyph at U+1F525: a yellow square with a red one inside. Drawn for Mantle's
tests and under the repository's licence. fontTools wrote it with:

```python
import sys
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen
def box(a,b,c,d):
    p=TTGlyphPen(None); p.moveTo((a,b)); p.lineTo((a,d)); p.lineTo((c,d)); p.lineTo((c,b)); p.closePath(); return p.glyph()
fb=FontBuilder(1000,isTTF=True)
fb.setupGlyphOrder(['.notdef','fire','l0','l1']); fb.setupCharacterMap({0x1F525:'fire'})
fb.setupGlyf({'.notdef':box(0,0,1,1),'fire':box(50,0,950,800),'l0':box(50,0,950,800),'l1':box(300,200,700,600)})
fb.setupHorizontalMetrics({g:(1000,0) for g in ['.notdef','fire','l0','l1']}); fb.setupHorizontalHeader(ascent=900,descent=-200)
fb.setupNameTable({'familyName':'Mantle Test COLR','styleName':'Regular','psName':'MantleTestCOLR-Regular'}); fb.setupOS2(); fb.setupPost()
fb.setupCOLR({'fire':[('l0',0),('l1',1)]},version=0); fb.setupCPAL([[(1,.8,0,1),(1,0,0,1)]]); fb.save(sys.argv[1])
```
