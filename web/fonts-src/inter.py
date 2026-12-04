"""Rebuild web/src/fonts/inter-*.woff2 from the official Inter release.

    uv run --no-project --with fonttools --with brotli \
        python3 -I web/fonts-src/inter.py Inter-4.1.zip web/src/fonts

Input: https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip

The single-storey a (cv11) and the open digits (ss01) are made the default
glyphs here rather than switched on in CSS: the same feature tags mean other
things in the system fonts that come first in the stack. Both the weight and
the optical size axis are kept.
"""

import hashlib
import io
import sys
import zipfile

from fontTools.subset import Options, Subsetter, parse_unicodes
from fontTools.ttLib import TTFont

SHA256 = "9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e"
BAKED = ("cv11", "ss01")
# The same ranges as in fonts.css.
RANGES = {
    "latin": "U+0000-00FF,U+0131,U+0152-0153,U+02BB-02BC,U+02C6,U+02DA,U+02DC,"
    "U+0304,U+0308,U+0329,U+2000-206F,U+20AC,U+2122,U+2190-2195,U+21B5,U+21E7,"
    "U+2212,U+2215,U+2303,U+2318,U+2325,U+23CE,U+FEFF,U+FFFD",
    "latin-ext": "U+0100-0130,U+0132-0151,U+0154-02BA,U+02BD-02C5,U+02C7-02CC,"
    "U+02CE-02D7,U+02DD-02FF,U+1D00-1DBF,U+1E00-1E9F,U+1EF2-1EFF,U+2020,"
    "U+20A0-20AB,U+20AD-20C0,U+2113,U+2C60-2C7F,U+A720-A7FF",
}


def bake(font):
    """Point the character map at the alternates of the BAKED features."""
    gsub = font["GSUB"].table
    swaps = {}
    for record in gsub.FeatureList.FeatureRecord:
        if record.FeatureTag not in BAKED:
            continue
        for index in record.Feature.LookupListIndex:
            lookup = gsub.LookupList.Lookup[index]
            for table in lookup.SubTable:
                if lookup.LookupType == 7:
                    table = table.ExtSubTable
                if not hasattr(table, "mapping"):
                    raise SystemExit(f"{record.FeatureTag}: not a single substitution")
                swaps.update(table.mapping)
    for table in font["cmap"].tables:
        if table.isUnicode() and hasattr(table, "cmap"):
            table.cmap = {c: swaps.get(g, g) for c, g in table.cmap.items()}
    return len(swaps)


def main(archive, out):
    data = open(archive, "rb").read()
    if hashlib.sha256(data).hexdigest() != SHA256:
        raise SystemExit("not the expected Inter-4.1.zip")
    release = zipfile.ZipFile(io.BytesIO(data))
    woff2 = release.read("web/InterVariable.woff2")
    for name, ranges in RANGES.items():
        font = TTFont(io.BytesIO(woff2), recalcTimestamp=False)
        count = bake(font)
        options = Options()
        options.flavor = "woff2"
        options.layout_features += ["tnum", "pnum", "case", "zero"]
        subsetter = Subsetter(options)
        subsetter.populate(unicodes=parse_unicodes(ranges))
        subsetter.subset(font)
        path = f"{out}/inter-{name}-opsz-wght-normal.woff2"
        font.flavor = "woff2"
        font.save(path)
        axes = [a.axisTag for a in font["fvar"].axes]
        print(path, count, "alternates,", len(font.getBestCmap()), "characters,", axes)
    with open(f"{out}/OFL-inter.txt", "wb") as licence:
        licence.write(release.read("LICENSE.txt"))


if __name__ == "__main__":
    main(*sys.argv[1:])
