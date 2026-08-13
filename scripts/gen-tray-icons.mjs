#!/usr/bin/env node
// Generates the macOS menu-bar (tray) icons for every recorder state.
//
// One spec produces both the SVG (editable source, committed for reference) and
// the PNG (what Tauri actually loads), so the two can never drift apart.
//
// Why not author the SVG by hand and rasterize it: there is no SVG rasterizer on
// this machine, and at 22px a hand-tuned pixel grid beats a rasterized vector —
// menu-bar icons live or die on crisp edges. Every shape here is axis-aligned and
// snaps to whole pixels at 1x.
//
// The output is a macOS *template* image: black pixels plus an alpha channel. The
// system recolors it for light/dark menu bars and for the selected state, so the
// RGB values carry no information and only coverage matters.
//
//   node scripts/gen-tray-icons.mjs

import { deflateSync } from "node:zlib";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const OUT_DIR = join(dirname(fileURLToPath(import.meta.url)), "..", "src-tauri", "icons", "tray");

/** Design canvas. macOS menu bars are 22pt tall; content stays inset from the edges. */
const CANVAS = 22;
const SCALES = [1, 2, 3];

// --- geometry -------------------------------------------------------------

const BAR_W = 1.6;
const BAR_GAP = 1.0;
const MID = CANVAS / 2;

/** Lays out `heights.length` bars centered on the canvas, skipping zero-height ones. */
function waveform(heights) {
  const total = heights.length * BAR_W + (heights.length - 1) * BAR_GAP;
  const x0 = (CANVAS - total) / 2;
  const shapes = [];
  heights.forEach((h, i) => {
    if (h <= 0) return;
    shapes.push({
      type: "rect",
      x: x0 + i * (BAR_W + BAR_GAP),
      y: MID - h / 2,
      w: BAR_W,
      h,
      r: BAR_W / 2,
    });
  });
  return shapes;
}

/** Trailing dots, used to say "working on it" without animation. */
function dots(count, startIndex, totalSlots) {
  const total = totalSlots * BAR_W + (totalSlots - 1) * BAR_GAP;
  const x0 = (CANVAS - total) / 2;
  const shapes = [];
  for (let i = 0; i < count; i++) {
    const slot = startIndex + i;
    shapes.push({
      type: "circle",
      cx: x0 + slot * (BAR_W + BAR_GAP) + BAR_W / 2,
      cy: MID,
      r: BAR_W / 2,
    });
  }
  return shapes;
}

// 5x7 block letters matching the LCD wordmark on the app icon.
const GLYPHS = {
  R: ["11110", "10001", "10001", "11110", "10100", "10010", "10001"],
  E: ["11111", "10000", "10000", "11110", "10000", "10000", "11111"],
  K: ["10001", "10010", "10100", "11000", "10100", "10010", "10001"],
};

/**
 * Renders a word as one rect per lit pixel, snapped to the pixel grid.
 *
 * `px` is the size of one glyph pixel in canvas units. Three 5-wide glyphs plus
 * two 1-wide gaps need 17 units, so anything above px=1 overflows a 22-unit
 * canvas — the reason this mark ends up wide and short.
 */
function wordmark(word, px = 1) {
  const letters = [...word.toUpperCase()];
  const w = letters.length * 5 * px + (letters.length - 1) * px;
  const h = 7 * px;
  const x0 = Math.round((CANVAS - w) / 2);
  const y0 = Math.round((CANVAS - h) / 2);
  const shapes = [];
  letters.forEach((ch, li) => {
    const rows = GLYPHS[ch];
    if (!rows) throw new Error(`no glyph for ${ch}`);
    rows.forEach((row, ry) => {
      [...row].forEach((bit, rx) => {
        if (bit !== "1") return;
        shapes.push({
          type: "rect",
          x: x0 + li * 6 * px + rx * px,
          y: y0 + ry * px,
          w: px,
          h: px,
          r: 0,
        });
      });
    });
  });
  return shapes;
}

// --- the states -----------------------------------------------------------
//
// Silhouettes are deliberately different from each other, not just different
// amplitudes of the same shape: at 22px a subtle amplitude change is invisible
// in peripheral vision, which is exactly how a menu bar is read.

/** Tall and uneven — reads as live level. */
const RECORDING_BARS = [7, 12, 9, 16, 10, 13, 7];

/**
 * Amplitude of each animation frame, as a fraction of the static recording
 * silhouette (plan 14 §3.2). The cycle grows and shrinks, and frame 1 *is* the
 * static icon, so the loop picks up exactly where `update_tray_state` left it.
 *
 * Heights are rounded to whole canvas units: at 22px a bar that lands between
 * pixels reads as blur rather than as a shorter bar, which would make the
 * animation look like a focus problem.
 */
const RECORDING_FRAMES = [1, 0.78, 0.55, 0.78];

const scaleBars = (bars, k) => bars.map((h) => Math.max(2, Math.round(h * k)));

const STATES = {
  // Calm ripple. Low enough to read as "not recording", tall enough to still
  // read as a waveform rather than a row of dots at 22px.
  idle: waveform([4, 6, 5, 8, 5, 6, 4]),
  recording: waveform(RECORDING_BARS),
  ...Object.fromEntries(
    RECORDING_FRAMES.map((k, i) => [`recording-${i + 1}`, waveform(scaleBars(RECORDING_BARS, k))]),
  ),
  // Two blocks with a gap: the universal pause silhouette, built from the same bars.
  paused: waveform([11, 11, 0, 0, 0, 11, 11]),
  // Decaying bars trailing into an ellipsis: work in progress.
  transcribing: [...waveform([13, 9, 5, 0, 0, 0, 0]), ...dots(3, 4, 7)],
  // Alternative mark, kept for comparison at real size.
  wordmark: wordmark("REK", 1),
};

// --- rasterizer -----------------------------------------------------------

const SS = 4; // supersampling factor per axis

function coverage(shape, px, py, scale) {
  // Work in canvas units so the spec stays resolution independent.
  let hits = 0;
  for (let sy = 0; sy < SS; sy++) {
    for (let sx = 0; sx < SS; sx++) {
      const x = (px + (sx + 0.5) / SS) / scale;
      const y = (py + (sy + 0.5) / SS) / scale;
      if (inside(shape, x, y)) hits++;
    }
  }
  return hits / (SS * SS);
}

function inside(s, x, y) {
  if (s.type === "circle") {
    const dx = x - s.cx;
    const dy = y - s.cy;
    return dx * dx + dy * dy <= s.r * s.r;
  }
  const { x: rx, y: ry, w, h, r } = s;
  if (x < rx || x > rx + w || y < ry || y > ry + h) return false;
  if (!r) return true;
  // Rounded caps: only the corners need the distance test.
  const cx = Math.min(Math.max(x, rx + r), rx + w - r);
  const cy = Math.min(Math.max(y, ry + r), ry + h - r);
  const dx = x - cx;
  const dy = y - cy;
  return dx * dx + dy * dy <= r * r;
}

function rasterize(shapes, scale) {
  const size = CANVAS * scale;
  // RGBA, black with per-pixel alpha: the template-image contract.
  const buf = Buffer.alloc(size * size * 4);
  for (let py = 0; py < size; py++) {
    for (let px = 0; px < size; px++) {
      let alpha = 0;
      for (const shape of shapes) {
        alpha = Math.max(alpha, coverage(shape, px, py, scale));
        if (alpha >= 1) break;
      }
      const o = (py * size + px) * 4;
      buf[o] = 0;
      buf[o + 1] = 0;
      buf[o + 2] = 0;
      buf[o + 3] = Math.round(alpha * 255);
    }
  }
  return { buf, size };
}

// --- PNG encoding (no dependencies) --------------------------------------

const CRC_TABLE = (() => {
  const t = new Int32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c;
  }
  return t;
})();

function crc32(buf) {
  let c = -1;
  for (const byte of buf) c = CRC_TABLE[(c ^ byte) & 0xff] ^ (c >>> 8);
  return (c ^ -1) >>> 0;
}

function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body));
  return Buffer.concat([len, body, crc]);
}

function encodePng(rgba, size) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0);
  ihdr.writeUInt32BE(size, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // RGBA
  // Each scanline is prefixed with filter type 0; these images are tiny, so the
  // gain from smarter filtering is not worth the code.
  const raw = Buffer.alloc(size * (size * 4 + 1));
  for (let y = 0; y < size; y++) {
    raw[y * (size * 4 + 1)] = 0;
    rgba.copy(raw, y * (size * 4 + 1) + 1, y * size * 4, (y + 1) * size * 4);
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

// --- SVG emission ---------------------------------------------------------

function toSvg(name, shapes) {
  const body = shapes
    .map((s) =>
      s.type === "circle"
        ? `  <circle cx="${r2(s.cx)}" cy="${r2(s.cy)}" r="${r2(s.r)}"/>`
        : `  <rect x="${r2(s.x)}" y="${r2(s.y)}" width="${r2(s.w)}" height="${r2(s.h)}"${
            s.r ? ` rx="${r2(s.r)}"` : ""
          }/>`,
    )
    .join("\n");
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${CANVAS} ${CANVAS}" width="${CANVAS}" height="${CANVAS}">
  <title>Rekk tray icon — ${name}</title>
  <!-- Generated by scripts/gen-tray-icons.mjs. Edit the spec there, not this file. -->
<g fill="currentColor">
${body}
</g>
</svg>
`;
}

const r2 = (n) => Math.round(n * 100) / 100;

// --- main -----------------------------------------------------------------

mkdirSync(OUT_DIR, { recursive: true });

for (const [name, shapes] of Object.entries(STATES)) {
  writeFileSync(join(OUT_DIR, `${name}.svg`), toSvg(name, shapes));
  for (const scale of SCALES) {
    const { buf, size } = rasterize(shapes, scale);
    const suffix = scale === 1 ? "" : `@${scale}x`;
    writeFileSync(join(OUT_DIR, `${name}${suffix}.png`), encodePng(buf, size));
    console.log(`${name}${suffix}.png  ${size}x${size}`);
  }
}
