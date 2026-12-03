// Text and logos as SVG paths, for the generated images (og.png and the README covers).
// Nothing is left for the rasteriser to look up, so no system font can slip in: text is outlined
// from design/outfit.woff2 and the logos are the outlined files in design/logo.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as fontkit from "fontkit";

const DESIGN = join(dirname(fileURLToPath(import.meta.url)), "..", "design");
const font = fontkit.create(readFileSync(join(DESIGN, "outfit.woff2")));
const instances = new Map();
const at = (weight) => instances.get(weight) ?? instances.set(weight, font.getVariation({ wght: weight })).get(weight);

/** One line of Outfit with its baseline at (x, y). `tracking` is in px, like letter-spacing. */
export function text(x, y, string, { size, weight = 400, fill, tracking = 0, anchor = "start" }) {
  const face = at(weight);
  const { glyphs, positions } = face.layout(string);
  const scale = size / face.unitsPerEm;
  const width = positions.reduce((sum, p) => sum + p.xAdvance * scale, 0) + tracking * (glyphs.length - 1);
  let pen = x - { start: 0, middle: width / 2, end: width }[anchor];
  const d = glyphs.map((glyph, i) => {
    if (glyph.id === 0) throw new Error(`Outfit has no glyph for a character in "${string}"`);
    const { xAdvance, xOffset, yOffset } = positions[i];
    const path = glyph.path.scale(scale, -scale).translate(pen + xOffset * scale, y - yOffset * scale).toSVG();
    pen += xAdvance * scale + tracking;
    return path;
  }).join("");
  return `<path fill="${fill}" d="${d}"/>`;
}

const logoFile = (variant) => readFileSync(join(DESIGN, "logo", `ibridge-logo-${variant}.svg`), "utf8");

// logo/generate.py draws the wordmark with a cap height of 80 units; Outfit's cap height is 0.7 em.
const WORDMARK_SIZE = 80 / 0.7;
/** The outlined "iBridge" wordmark alone, baseline at (x, y), at the size of `size` px type. */
export function wordmark(x, y, size, fill) {
  const d = logoFile("standard").match(/<path transform="translate\([^)]*\)" d="([^"]+)" fill="[^"]*"\/><\/svg>$/);
  if (!d) throw new Error("logo svg changed: update the wordmark extraction");
  return `<path fill="${fill}" transform="translate(${x} ${y}) scale(${(size / WORDMARK_SIZE).toFixed(5)})" d="${d[1]}"/>`;
}

/** A whole outlined lockup (mark and wordmark), `height` tall with its padding, from its top left or centre. */
export function lockup(variant, x, y, height, { anchor = "start" } = {}) {
  const svg = logoFile(variant);
  const [, , w, h] = svg.match(/viewBox="([^"]+)"/)[1].split(" ").map(Number);
  const width = (height * w) / h;
  const left = anchor === "middle" ? x - width / 2 : x;
  return `<svg x="${left.toFixed(2)}" y="${y}" width="${width.toFixed(2)}" height="${height}" viewBox="0 0 ${w} ${h}">${svg.slice(svg.indexOf(">") + 1, svg.lastIndexOf("</svg>"))}</svg>`;
}
