# /// script
# requires-python = ">=3.12"
# dependencies = ["fonttools==4.69.1", "uharfbuzz==0.57.0"]
# ///
# iBridge logo versions with the wordmark outlined from Outfit SemiBold (OFL),
# shaped by HarfBuzz with kerning. Writes the ibridge-logo-*.svg and ibridge-icon-*.svg files here.
#
# Usage: uv run site/design/logo/generate.py <fonts dir> site/design/logo
# <fonts dir> holds Outfit.ttf, the variable TTF subset-outfit.py is built from (see ../subset-outfit.py).
# It also writes preview.svg, a contact sheet that is not committed: delete it afterwards.
import io, os, sys
import uharfbuzz as hb
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.boundsPen import BoundsPen

FONTS, OUT = sys.argv[1], sys.argv[2]
WEIGHT = 600
f = instantiateVariableFont(TTFont(f"{FONTS}/Outfit.ttf"), {"wght": WEIGHT})
buf = io.BytesIO(); f.save(buf); data = buf.getvalue()
f = TTFont(io.BytesIO(data)); gs = f.getGlyphSet(); order = f.getGlyphOrder()
cap = f["OS/2"].sCapHeight
hbf = hb.Font(hb.Face(data)); b = hb.Buffer(); b.add_str("iBridge"); b.guess_segment_properties()
hb.shape(hbf, b, {"kern": True, "liga": True})

T = 200                      # mark box (the mark's 52-unit viewBox scaled to T)
capH = 0.40 * T; sc = capH / cap; track = -0.01 * capH / 0.7
pen = SVGPathPen(gs); bp = BoundsPen(gs); x = 0
for info, pos in zip(b.glyph_infos, b.glyph_positions):
    t = (sc, 0, 0, -sc, x + pos.x_offset * sc, -pos.y_offset * sc)
    gs[order[info.codepoint]].draw(TransformPen(pen, t)); gs[order[info.codepoint]].draw(TransformPen(bp, t))
    x += pos.x_advance * sc + track
TEXT = pen.getCommands(); x0, y0, x1, y1 = bp.bounds

CLOUD = "M18 40 A8 8 0 1 1 19 24.05 A12 12 0 0 1 42.87 22.26 A9 9 0 1 1 45 40 Z M22.5 40 V36 A9.5 9.5 0 0 1 41.5 36 V40 Z"
INK, TEAL, CORAL = "#0F2538", "#0B7A80", "#E0532B"
TEAL_D, CORAL_D = "#5CC8CC", "#FF7F57"


def mark(cloud, deck, sw=4.5):
    return (f'<path fill="{cloud}" fill-rule="evenodd" transform="translate(0 4)" d="{CLOUD}"/>'
            f'<path d="M8 52 H56" stroke="{deck}" stroke-width="{sw}" stroke-linecap="round" fill="none"/>')


def mark_at(x, y, size, cloud, deck):
    return f'<g transform="translate({x:.2f} {y:.2f}) scale({size/52:.5f}) translate(-6 -8)">{mark(cloud, deck)}</g>'


def tile(size, fill, uid, knock=True, cloud=None, deck=None, rx=0.22, inner=0.74, bleed=False):
    """Rounded tile; knock=True cuts the mark out of it, else draws the mark on it."""
    r = 0 if bleed else size * rx; m = size * inner; o = (size - m) / 2
    g = f'translate({o:.2f} {o:.2f}) scale({m/52:.5f}) translate(-6 -8)'
    if knock:
        return (f'<defs><mask id="k{uid}" maskUnits="userSpaceOnUse" x="0" y="0" width="{size}" height="{size}">'
                f'<rect width="{size}" height="{size}" rx="{r:.2f}" fill="#fff"/><g transform="{g}">{mark("#000", "#000")}</g></mask></defs>'
                f'<rect width="{size}" height="{size}" rx="{r:.2f}" fill="{fill}" mask="url(#k{uid})"/>')
    return f'<rect width="{size}" height="{size}" rx="{r:.2f}" fill="{fill}"/><g transform="{g}">{mark(cloud, deck)}</g>'


# Logo versions: mark (or knock-out tile) + outlined wordmark.
V = {
    "standard":  dict(kind="mark", cloud=TEAL, deck=CORAL, text=INK),
    "on-dark":   dict(kind="mark", cloud=TEAL_D, deck=CORAL_D, text="#FFFFFF"),
    "on-colour": dict(kind="tile", fill="#FFFFFF", text="#FFFFFF"),
    "mono-dark": dict(kind="mark", cloud=INK, deck=INK, text=INK),
}
gap = 0.22 * T; pad = 0.12 * T
W = pad + T + gap + (x1 - x0) + pad; H = pad + T + pad
base_y = pad + T * 0.62 + capH / 2 - capH * 0.05   # optical centre on the cloud body, above the deck
tx = pad + T + gap - x0


def logo(v, uid):
    if v["kind"] == "mark":
        m = mark_at(pad, pad, T, v["cloud"], v["deck"])
    else:
        m = f'<g transform="translate({pad} {pad})">{tile(T, v["fill"], uid)}</g>'
    return m + f'<path transform="translate({tx:.2f} {base_y:.2f})" d="{TEXT}" fill="{v["text"]}"/>'


# Icons: square marks for each background, plus a full-bleed Stripe icon.
S = 512
LIGHT_BG = '<linearGradient id="gl" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#FFFFFF"/><stop offset="1" stop-color="#E7F3F3"/></linearGradient>'
DARK_BG = '<linearGradient id="gd" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#17344C"/><stop offset="1" stop-color="#0B1826"/></linearGradient>'
ICONS = {
    "standard":  f'<defs>{LIGHT_BG}</defs>' + tile(S, "url(#gl)", "s", knock=False, cloud=TEAL, deck=CORAL, inner=0.72),
    "on-dark":   f'<defs>{DARK_BG}</defs>' + tile(S, "url(#gd)", "d", knock=False, cloud=TEAL_D, deck=CORAL_D, inner=0.72),
    "on-colour": tile(S, "#FFFFFF", "c", inner=0.72),
    "mono-dark": tile(S, INK, "m", inner=0.72),
    "stripe":    f'<defs>{LIGHT_BG}</defs>' + tile(S, "url(#gl)", "x", knock=False, cloud=TEAL, deck=CORAL, inner=0.66, bleed=True),
}

os.makedirs(OUT, exist_ok=True)
for n, v in V.items():
    open(f"{OUT}/ibridge-logo-{n}.svg", "w").write(
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W:.2f} {H:.2f}" width="{W:.0f}" height="{H:.0f}">{logo(v, n)}</svg>')
for n, body in ICONS.items():
    open(f"{OUT}/ibridge-icon-{n}.svg", "w").write(
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {S} {S}" width="{S}" height="{S}">{body}</svg>')

# Preview: every version on the backgrounds it is meant for.
BGS = {
    "standard": [("#FFFFFF", "white"), ("#EAF5F5", "site hero wash"), ("#F3F5F7", "light grey")],
    "on-dark": [(INK, "ink"), ("#0B1826", "site dark"), ("#000000", "black")],
    "on-colour": [(TEAL, "teal (Stripe brand)"), (INK, "ink"), (CORAL, "coral")],
    "mono-dark": [("#FFFFFF", "white"), ("#EAF5F5", "hero wash"), ("#FCEBE4", "coral tint")],
}
lw = 460; lh = lw * H / W; cw = lw + 60; rowh = lh + 80
PW = 40 + 3 * cw + 260; PH = 40 + rowh * 4 + 320
o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{PW:.0f}" height="{PH:.0f}"><rect width="100%" height="100%" fill="#FAFBFC"/>']
for r, (n, bgs) in enumerate(BGS.items()):
    y = 40 + r * rowh
    o.append(f'<text x="40" y="{y+14}" font-family="Helvetica" font-size="16" fill="#55677A">{n}</text>')
    for c, (bg, name) in enumerate(bgs):
        x = 40 + c * cw
        o.append(f'<rect x="{x}" y="{y+24}" width="{lw+40}" height="{lh+30}" rx="12" fill="{bg}" stroke="#E3E8EC"/>')
        o.append(f'<svg x="{x+20}" y="{y+39}" width="{lw}" height="{lh:.1f}" viewBox="0 0 {W:.2f} {H:.2f}">{logo(V[n], f"{n}{c}")}</svg>')
    # matching icon
    ix = 40 + 3 * cw; bg = bgs[0][0]
    o.append(f'<rect x="{ix}" y="{y+24}" width="{lh+30:.0f}" height="{lh+30:.0f}" rx="12" fill="{bg}" stroke="#E3E8EC"/>')
    o.append(f'<svg x="{ix+15}" y="{y+39}" width="{lh:.0f}" height="{lh:.0f}" viewBox="0 0 {S} {S}">{ICONS[n].replace("id=\"g", f"id=\"p{r}g").replace("url(#g", f"url(#p{r}g").replace("id=\"k", f"id=\"p{r}k").replace("url(#k", f"url(#p{r}k")}</svg>')
y = 40 + 4 * rowh
o.append(f'<text x="40" y="{y+14}" font-family="Helvetica" font-size="16" fill="#55677A">Stripe icon (full-bleed square; Stripe rounds or circles it) and small sizes</text>')
for i, (sz, shape) in enumerate([(240, "square"), (240, "circle"), (64, "circle"), (32, "square")]):
    x = 40 + sum([260, 260, 84, 52][:i])
    clip = f'<clipPath id="cl{i}"><circle cx="{sz/2}" cy="{sz/2}" r="{sz/2}"/></clipPath>' if shape == "circle" else ""
    cp = f' clip-path="url(#cl{i})"' if shape == "circle" else ""
    body = ICONS["stripe"].replace('id="gl"', f'id="sg{i}"').replace("url(#gl)", f"url(#sg{i})")
    o.append(f'<svg x="{x}" y="{y+30}" width="{sz}" height="{sz}" viewBox="0 0 {sz} {sz}"><defs>{clip}</defs><g{cp}><svg width="{sz}" height="{sz}" viewBox="0 0 {S} {S}">{body}</svg></g></svg>')
o.append("</svg>")
open(f"{OUT}/preview.svg", "w").write("\n".join(o))
print("ok", f"{W:.0f}x{H:.0f}")
