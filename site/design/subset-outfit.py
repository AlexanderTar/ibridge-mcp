# /// script
# requires-python = ">=3.10"
# dependencies = ["fonttools[woff]==4.69.1"]
# ///
"""Builds outfit.woff2, the one self-hosted font, from the upstream variable TTF.

Source: ofl/outfit/Outfit[wght].ttf in github.com/google/fonts at a3ce071d (OFL-Outfit.txt).
Run:    uv run site/design/subset-outfit.py <path to Outfit.ttf>
Then:   node site/scripts/sync-design.mjs and copy the file to crates/ibridge-hosted/assets/design/.
site/scripts/check.mjs fails when a page uses a character this subset lacks.
"""

import sys
from pathlib import Path

from fontTools.subset import Options, Subsetter, parse_unicodes
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

# Latin and Latin Extended-A for names and addresses the portal echoes, then the
# punctuation, currency, arrows and symbols the pages use or are likely to.
UNICODES = (
    "U+0020-007E,U+00A0-017F,U+0218-021B,U+02BC,U+02C6-02DD,U+0300-0328,"
    "U+1E80-1E85,U+1E9E,U+1EF2-1EF3,U+2013-2044,U+2074,U+20AC,U+2120-2122,"
    "U+2190-2199,U+2212-2215,U+2713,U+FB01-FB02"
)

font = TTFont(sys.argv[1], recalcTimestamp=False)
# 400 body, 500 medium, 600 headings and wordmark, 700 display.
font = instantiateVariableFont(font, {"wght": (400, 400, 700)})
options = Options()
options.layout_features = ["ccmp", "kern", "liga", "mark", "mkmk", "rvrn", "tnum"]
options.name_IDs = ["*"]  # keeps the copyright and licence names (OFL)
options.flavor = "woff2"
subsetter = Subsetter(options)
subsetter.populate(unicodes=parse_unicodes(UNICODES))
subsetter.subset(font)
font.flavor = "woff2"
out = Path(__file__).with_name("outfit.woff2")
font.save(out)
print(f"wrote {out.name}: {out.stat().st_size} bytes, {len(font.getBestCmap())} code points")
