"""用 fontTools 4.46.0 从 NotoSansCJK-Regular.ttc 生成内嵌子集。"""
import sys
from fontTools import subset, ttLib

font = ttLib.TTFont(sys.argv[1], fontNumber=7, recalcTimestamp=False)
assert font['name'].getDebugName(6) == 'NotoSansMonoCJKsc-Regular'
# GB 2312 一级汉字、ASCII、中文与通用标点。
hanzi = bytes(b for hi in range(0xB0, 0xD8)
              for lo in range(0xA1, 0xFA if hi == 0xD7 else 0xFF)
              for b in (hi, lo)).decode('gb2312')
assert len(hanzi) == 3755
options = subset.Options()
options.hinting = False
options.layout_features = []
options.name_IDs += [13, 14]
cut = subset.Subsetter(options)
cut.populate(unicodes=[*range(32, 127), *range(0x2000, 0x2070),
                       *range(0x3000, 0x3040), *range(0xFF01, 0xFF61), *map(ord, hanzi)])
cut.subset(font)
for record in font['name'].names:
    if record.nameID in (1, 3, 4, 6, 16, 21):
        record.string = ('SnapMono-Regular' if record.nameID == 6 else 'Snap Mono').encode(record.getEncoding())
cff = font['CFF '].cff
cff.fontNames[0] = 'SnapMono-Regular'
cff.topDictIndex[0].FamilyName = 'Snap Mono'
cff.topDictIndex[0].FullName = 'Snap Mono Regular'
font.save(sys.argv[2])
print(font['name'].getDebugName(0), len(font.getBestCmap()))
