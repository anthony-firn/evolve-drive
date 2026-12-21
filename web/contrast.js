// Automatic text colour on a filled cell: black or white, whichever has the higher WCAG contrast against the fill.
// Without this, the theme's text colour (white in dark mode) lands on a light fill and cannot be read.

const lin = (v) => { const s = v / 255; return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; };

/** Relative luminance of #rrggbb (WCAG 2.x). */
export function luminance(hex) {
  const n = parseInt(hex.slice(1), 16);
  return 0.2126 * lin((n >> 16) & 255) + 0.7152 * lin((n >> 8) & 255) + 0.0722 * lin(n & 255);
}

/** '#000000' or '#ffffff' for text on the fill #rrggbb: the one with the higher contrast ratio. */
export function textOn(bg) {
  const l = luminance(bg);
  return (l + 0.05) / 0.05 >= 1.05 / (l + 0.05) ? '#000000' : '#ffffff';
}
