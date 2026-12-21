// This file is part of Privatium
// apps/sketch/web/clip.js
// Author(s): Gabriel Mongefranco
// Created: 2026-09-07
// Last Modified: 2026-12-21
// Summary: Copy, cut and paste over marks, and the SVG the clipboard carries. Our own clipboard SVG is
//          stamped, so a paste can tell it from a foreign one and use the real marks rather
//          than a re-read of their outlines. The SVG reader is deliberately small: straight
//          geometry, the curves this app writes, and colour inside closed shapes, and it says
//          what it left behind.
// Notes: See README file for documentation and full license information.
//
// Copyright © 2026 Gabriel Mongefranco
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

import { SHEET_W, SHEET_H } from './sheet.js';
import { areaFilled, areaOf, moved, textSize } from './strokes.js';
import { dashFor } from './paint.js';

const STAMP = 'data-sketch-clip';

const round = v => Math.round(v * 10) / 10;
const escape = text => String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

/** The curve a freehand mark traces: quadratics through the sample midpoints, the same
 *  path the canvas draws. `close` shuts it, which is what the colour inside it needs. */
function freehandPath(points, close) {
  let d = 'M ' + round(points[0][0]) + ' ' + round(points[0][1]);
  for (let i = 1; i < points.length - 1; i++) {
    d += ' Q ' + round(points[i][0]) + ' ' + round(points[i][1]) + ' ' +
      round((points[i][0] + points[i + 1][0]) / 2) + ' ' + round((points[i][1] + points[i + 1][1]) / 2);
  }
  d += ' L ' + round(points[points.length - 1][0]) + ' ' + round(points[points.length - 1][1]);
  return close ? d + ' Z' : d;
}

/** A fill's area, as the element that draws it. The geometry is the fill's own, so this
 *  is a transcription rather than a reconstruction. */
function areaElement(area, colour) {
  if (!area) return null;
  if (area.shape === 'free') {
    return '<path d="' + freehandPath(area.points, true) + '" fill="' + colour + '" stroke="none"/>';
  }
  const x0 = Math.min(area.a.x, area.b.x), x1 = Math.max(area.a.x, area.b.x);
  const y0 = Math.min(area.a.y, area.b.y), y1 = Math.max(area.a.y, area.b.y);
  if (area.shape === 'rect') {
    return '<rect x="' + round(x0) + '" y="' + round(y0) + '" width="' + round(x1 - x0) +
      '" height="' + round(y1 - y0) + '" fill="' + colour + '"/>';
  }
  return '<ellipse cx="' + round((x0 + x1) / 2) + '" cy="' + round((y0 + y1) / 2) +
    '" rx="' + round((x1 - x0) / 2) + '" ry="' + round((y1 - y0) / 2) + '" fill="' + colour + '"/>';
}

/**
 * Serialise marks as SVG, given as [id, mark] pairs in painting order. Freehand becomes
 * one path of quadratic segments — the same curve the canvas draws — and a translucent
 * mark is wrapped in a group, which composites as a unit so overlaps inside it stay
 * normal. A fill is the inside of one mark and carries that area itself, so it transcribes
 * directly; the one thing that cannot be written is a fill from an older log that named no
 * mark, and those are counted.
 */
export function toSvg(entries, stamp, page) {
  const out = ['<svg xmlns="http://www.w3.org/2000/svg"' + (stamp ? ' ' + STAMP + '="' + stamp + '"' : '') +
    ' width="' + SHEET_W + '" height="' + SHEET_H + '" viewBox="0 0 ' + SHEET_W + ' ' + SHEET_H + '">',
    '<rect width="' + SHEET_W + '" height="' + SHEET_H + '" fill="' + (page || '#FFFFFF') + '"/>'];
  let skipped = 0;
  const byId = new Map(entries);

  for (const [, mark] of entries) {
    if (mark.kind === 'page') continue;                  // it is the surface, drawn above
    if (mark.kind === 'fill') {
      const area = areaElement(areaFilled(mark, mark.anchor ? byId.get(mark.anchor) : null), mark.color);
      if (area) out.push(area);
      else skipped++;
      continue;
    }
    const width = mark.width || 6;
    const dash = mark.dash
      ? ' stroke-dasharray="' + dashFor(width, mark.dash).map(round).join(',') + '"'
      : '';
    const body = [];

    if (mark.kind === 'text') {
      body.push('<text x="' + round(mark.x) + '" y="' + round(mark.y) + '" fill="' + mark.color +
        '" font-family="system-ui, sans-serif" font-weight="600" font-size="' + textSize(mark) +
        '" dominant-baseline="middle">' + escape(mark.text) + '</text>');
    } else if (mark.kind === 'line') {
      body.push('<line x1="' + round(mark.a.x) + '" y1="' + round(mark.a.y) + '" x2="' + round(mark.b.x) +
        '" y2="' + round(mark.b.y) + '" stroke="' + mark.color + '" stroke-width="' + width +
        '" stroke-linecap="round"' + dash + '/>');
    } else if (mark.kind === 'rect') {
      body.push('<rect x="' + round(Math.min(mark.a.x, mark.b.x)) + '" y="' + round(Math.min(mark.a.y, mark.b.y)) +
        '" width="' + round(Math.abs(mark.b.x - mark.a.x)) + '" height="' + round(Math.abs(mark.b.y - mark.a.y)) +
        '" fill="none" stroke="' + mark.color + '" stroke-width="' + width + '"' + dash + '/>');
    } else if (mark.kind === 'ellipse') {
      body.push('<ellipse cx="' + round((mark.a.x + mark.b.x) / 2) + '" cy="' + round((mark.a.y + mark.b.y) / 2) +
        '" rx="' + round(Math.abs(mark.b.x - mark.a.x) / 2) + '" ry="' + round(Math.abs(mark.b.y - mark.a.y) / 2) +
        '" fill="none" stroke="' + mark.color + '" stroke-width="' + width + '"' + dash + '/>');
    } else {
      const points = mark.points || [];
      if (points.length < 2) continue;
      const base = points[0][2] || width;
      if (points.every(p => (p[2] || width) === base)) {
        const d = freehandPath(points, false);
        body.push('<path d="' + d + '" fill="none" stroke="' + mark.color + '" stroke-width="' + round(base) +
          '" stroke-linecap="round" stroke-linejoin="round"/>');
      } else {
        for (let i = 1; i < points.length; i++)
          body.push('<line x1="' + round(points[i - 1][0]) + '" y1="' + round(points[i - 1][1]) +
            '" x2="' + round(points[i][0]) + '" y2="' + round(points[i][1]) + '" stroke="' + mark.color +
            '" stroke-width="' + round(((points[i - 1][2] || width) + (points[i][2] || width)) / 2) +
            '" stroke-linecap="round"/>');
      }
    }

    if (mark.blend === 'multiply') out.push('<g style="mix-blend-mode:multiply">', ...body, '</g>');
    else out.push(...body);
  }

  out.push('</svg>');
  return { text: out.join('\n'), skipped };
}

/** Whether clipboard text is the SVG this app wrote for the given stamp. */
export function isOurs(text, stamp) {
  return !!stamp && !!text && text.includes(STAMP + '="' + stamp + '"');
}

/** The longest foreign SVG a paste reads; anything longer is refused unread. */
const SVG_MAX_CHARS = 2000000;

/** The deepest nesting a paste reads. Drawings nest far less; reading stops here. */
const SVG_MAX_DEPTH = 256;

/** Elements whose content is not drawn where it stands. Nothing inside them is read. */
const NOT_DRAWN = new Set(['defs', 'clippath', 'mask', 'pattern', 'symbol', 'marker']);

const isSpace = ch => ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r';

/** The paint properties this reader takes from an element or its parents. */
const PAINT = ['fill', 'stroke', 'stroke-width', 'opacity', 'fill-opacity', 'stroke-opacity'];

/** The paint properties an element sets, from its attributes and then its `style`, which
 *  takes precedence as it does in a browser. `inherit` leaves the parent's value. */
function ownPaint(attrs) {
  const paint = {};
  const set = (name, raw) => {
    const value = String(raw).replace(/!important\s*$/i, '').trim();
    if (value.toLowerCase() === 'inherit') return;
    if (name === 'mix-blend-mode') paint.blend = value.toLowerCase();
    else if (PAINT.includes(name)) paint[name] = value;
  };
  for (const name of PAINT) if (name in attrs) set(name, attrs[name]);
  for (const declaration of (attrs.style || '').split(';')) {
    const colon = declaration.indexOf(':');
    if (colon >= 0) set(declaration.slice(0, colon).trim().toLowerCase(), declaration.slice(colon + 1));
  }
  return paint;
}

/**
 * The elements inside the first `<svg>` of `text`, in document order, as `{ tag, attrs,
 * paint }` with `tag` lowercased and stripped of any prefix, and nothing inside a NOT_DRAWN
 * element, together with the `<svg>` element's own attributes as `root`. `paint` is the
 * fill, stroke and stroke width the element draws with, its own or a parent's, and
 * `blend` when a parent group multiplies. Null when there is no `<svg>`.
 *
 * This reads tags and attributes by hand rather than with DOMParser, because an XML parser
 * expands the entities a DOCTYPE declares, and a few lines of them can expand to gigabytes
 * and freeze the tab. Here a DOCTYPE, a comment, CDATA and a processing instruction are
 * stepped over unread, and `&` means nothing, so every pass is one walk along the text.
 * Attribute values are kept as written; the caller accepts only numbers and #RRGGBB.
 */
function svgElements(text) {
  const elements = [];
  const open = [];
  // The paint each open element passes to its children, beside it in `open`.
  const inherited = [];
  let root = null;
  // How many of each name are open, so a closing tag for a name that is not open costs
  // nothing and the scan stays one pass however many stray closing tags a paste holds.
  const openCount = new Map();
  let inside = 0;
  let hidden = 0;
  let found = false;
  let i = 0;
  const skipTo = (from, marker) => {
    const at = text.indexOf(marker, from);
    return at < 0 ? text.length : at + marker.length;
  };
  while (i < text.length) {
    const lt = text.indexOf('<', i);
    if (lt < 0) break;
    if (text.startsWith('<!--', lt)) { i = skipTo(lt + 4, '-->'); continue; }
    if (text.startsWith('<![CDATA[', lt)) { i = skipTo(lt + 9, ']]>'); continue; }
    if (text.startsWith('<?', lt)) { i = skipTo(lt + 2, '?>'); continue; }
    if (text.startsWith('<!', lt)) {
      // A DOCTYPE may hold an internal subset in brackets, with `>` inside it.
      // Look for `[` only inside this declaration, so a paste of many short ones stays
      // one pass.
      const gt = text.indexOf('>', lt);
      const end = gt < 0 ? text.length : gt;
      let bracket = -1;
      for (let k = lt + 2; k < end; k++) if (text[k] === '[') { bracket = k; break; }
      i = bracket >= 0 ? skipTo(skipTo(bracket, ']'), '>') : skipTo(lt, '>');
      continue;
    }
    if (text[lt + 1] === '/') {
      const gt = text.indexOf('>', lt);
      const name = localName(text.slice(lt + 2, gt < 0 ? text.length : gt).trim());
      if (openCount.get(name)) {
        const at = open.lastIndexOf(name);
        inherited.splice(at);
        for (const closed of open.splice(at)) {
          openCount.set(closed, openCount.get(closed) - 1);
          if (closed === 'svg') inside--;
          if (NOT_DRAWN.has(closed)) hidden--;
        }
        if (found && inside === 0) break;
      }
      i = gt < 0 ? text.length : gt + 1;
      continue;
    }

    let j = lt + 1;
    while (j < text.length && !isSpace(text[j]) && text[j] !== '>' && text[j] !== '/') j++;
    const tag = localName(text.slice(lt + 1, j));
    const attrs = {};
    let closed = false;
    let ended = false;
    while (j < text.length) {
      while (j < text.length && isSpace(text[j])) j++;
      if (text[j] === '>') { j++; ended = true; break; }
      if (text[j] === '/') { closed = true; j++; continue; }
      const nameStart = j;
      while (j < text.length && !isSpace(text[j]) && !'=>/'.includes(text[j])) j++;
      const name = text.slice(nameStart, j);
      while (j < text.length && isSpace(text[j])) j++;
      if (text[j] !== '=') { if (name) attrs[name] = ''; continue; }
      j++;
      while (j < text.length && isSpace(text[j])) j++;
      let value;
      if (text[j] === '"' || text[j] === "'") {
        const quote = text.indexOf(text[j], j + 1);
        value = text.slice(j + 1, quote < 0 ? text.length : quote);
        j = quote < 0 ? text.length : quote + 1;
      } else {
        const valueStart = j;
        while (j < text.length && !isSpace(text[j]) && text[j] !== '>') j++;
        value = text.slice(valueStart, j);
      }
      if (name) attrs[name] = value;
    }
    i = j;
    if (!ended) break;
    if (!tag) continue;
    if (tag === 'svg') { found = true; inside++; }
    if (tag === 'svg' && !root) root = attrs;
    const parent = inherited.length ? inherited[inherited.length - 1] : {};
    const own = ownPaint(attrs);
    // A group that multiplies composites its children together, so it stays multiplied
    // whatever a child says. An element that sets nothing shares its parent's paint.
    const paint = Object.keys(own).length
      ? { ...parent, ...own, blend: own.blend === 'multiply' ? 'multiply' : parent.blend }
      : parent;
    if (inside > 0 && hidden === 0 && tag !== 'svg') elements.push({ tag, attrs, paint });
    if (!closed) {
      if (open.length >= SVG_MAX_DEPTH) break;
      open.push(tag);
      inherited.push(paint);
      openCount.set(tag, (openCount.get(tag) || 0) + 1);
      if (NOT_DRAWN.has(tag)) hidden++;
    } else if (tag === 'svg') {
      inside--;
      if (inside === 0) break;
    }
  }
  return found ? { root, elements } : null;
}

/** An element or attribute name, lowercased, without a namespace prefix such as `svg:`. */
function localName(name) {
  return name.slice(name.indexOf(':') + 1).toLowerCase();
}

/** The numbers in a list such as `10,20 30 40`, or null when one of them is not a number. */
function numbersIn(text) {
  const trimmed = text.trim();
  if (!trimmed) return [];
  const values = trimmed.split(/[\s,]+/).map(Number);
  return values.every(Number.isFinite) ? values : null;
}

/** Whether two points are the same once each was rounded to a tenth for the file. */
const near = (p, q) => Math.abs(p[0] - q[0]) <= 0.15 && Math.abs(p[1] - q[1]) <= 0.15;

/** How many points each quadratic of another program's path is sampled at. */
const CURVE_SAMPLES = 8;

/**
 * The points of a path that uses only absolute M, L, Q and Z, and whether it ends closed.
 *
 * This app draws freehand as quadratics that each sample steers, ending halfway to the
 * next sample. When every curve of a path ends that way, the path is read as the points
 * that steer it, so this app's own freehand comes back as its samples. Any other path has
 * each curve sampled at points along it instead, because its steering points drawn this
 * app's way would make a different curve. Null for any other path: relative commands, H, V
 * and the other curves need more than pairs of numbers.
 */
function pathPoints(d) {
  if (/[^MLQZ0-9\s,.eE+-]/.test(d) || d.trim()[0] !== 'M') return null;
  const commands = d.match(/[MLQZ][^MLQZ]*/g).map(command => ({ op: command[0], values: numbersIn(command.slice(1)) }));
  if (commands.some(command => !command.values)) return null;

  // Each point to draw to, a curve as its steering point and its end.
  const segments = [];
  let closed = false;
  for (let c = 0; c < commands.length; c++) {
    const { op, values } = commands[c];
    if (op === 'Z') {
      if (values.length) return null;
      closed = c === commands.length - 1;                // a Z between subpaths closes only the first
      continue;
    }
    const step = op === 'Q' ? 4 : 2;
    if (!values.length || values.length % step) return null;
    for (let i = 0; i < values.length; i += step) {
      segments.push(op === 'Q'
        ? { op, control: [values[i], values[i + 1]], end: [values[i + 2], values[i + 3]] }
        : { op, end: [values[i], values[i + 1]] });
    }
  }

  const steered = segments.some(segment => segment.op === 'Q') && segments.every((segment, i) => {
    if (segment.op !== 'Q') return true;
    const next = segments[i + 1];
    if (!next || next.op === 'M') return false;
    const q = next.control || next.end;
    return near(segment.end, [(segment.control[0] + q[0]) / 2, (segment.control[1] + q[1]) / 2]);
  });

  const points = [];
  let at = null;
  for (const segment of segments) {
    if (segment.op !== 'Q') points.push(segment.end);
    else if (steered) points.push(segment.control);
    else {
      const [x0, y0] = at || segment.control;
      const [cx, cy] = segment.control;
      const [x1, y1] = segment.end;
      for (let k = 1; k <= CURVE_SAMPLES; k++) {
        const t = k / CURVE_SAMPLES, u = 1 - t;
        points.push([u * u * x0 + 2 * u * t * cx + t * t * x1, u * u * y0 + 2 * u * t * cy + t * t * y1]);
      }
    }
    at = segment.end;
  }
  return { points, closed };
}

/** A paint value as this reader uses it: undefined when it is not set, null for `none`,
 *  `#RRGGBB` for a hex colour, and '' for any other colour, which the pen's colour stands
 *  in for rather than a guess. */
function paintOf(value) {
  if (value === undefined) return undefined;
  const v = String(value).trim().toLowerCase();
  if (v === 'none' || v === 'transparent') return null;
  if (/^#[0-9a-f]{6}$/.test(v)) return v.toUpperCase();
  if (/^#[0-9a-f]{3}$/.test(v)) return ('#' + v[1] + v[1] + v[2] + v[2] + v[3] + v[3]).toUpperCase();
  return '';
}

/**
 * What an element draws, by SVG's rules: an outline when a stroke is named, and colour
 * inside when a fill is named. One that names neither is read as an outline in the pen's
 * colour, since its paint most likely comes from a stylesheet this reader does not apply.
 * An opacity of 0 turns off what it applies to.
 */
function drawnBy(el) {
  const clear = name => { const v = parseFloat(el.paint[name]); return Number.isFinite(v) && v <= 0; };
  const gone = clear('opacity');
  let fill = gone || clear('fill-opacity') ? null : paintOf(el.paint.fill);
  const stroke = gone || clear('stroke-opacity') ? null : paintOf(el.paint.stroke);
  // With its stroke turned off and no fill named, a shape is drawn in SVG's default black.
  if (fill === undefined && stroke === null && !gone && !clear('fill-opacity')) fill = '#000000';
  return {
    fill, stroke,
    outlined: stroke === undefined ? fill === undefined : stroke !== null,
    filled: fill !== undefined && fill !== null
  };
}

/** The most outlines a fill is compared with. Outlines that share a centre or a first
 *  point are rare; this keeps a paste of many of them to one quick pass. */
const MAX_HOST_CANDIDATES = 32;

/** A shape's box, as [x0, y0, x1, y1]. */
const boxOf = shape => [Math.min(shape.a.x, shape.b.x), Math.min(shape.a.y, shape.b.y),
  Math.max(shape.a.x, shape.b.x), Math.max(shape.a.y, shape.b.y)];

/**
 * The outlines read so far, so a fill written apart from its outline (as this app writes
 * one) can be tied back to it without comparing it with every mark. A rectangle or an
 * ellipse is found by its centre, because resizing a filled shape moves the fill's edges
 * by more than its outline's; a freehand outline by its first point, since its fill is its
 * own samples.
 */
class Outlines {
  constructor() { this.byKey = new Map(); this.count = 0; }

  static keyPoint(region) {
    if (region.shape === 'free') return region.points[0];
    const [x0, y0, x1, y1] = boxOf(region);
    return [(x0 + x1) / 2, (y0 + y1) / 2];
  }

  /** The grid cells a point within a tenth of `point` can fall in. */
  static cells(point) {
    const xs = new Set([Math.floor(point[0] - 0.15), Math.floor(point[0] + 0.15)]);
    const ys = new Set([Math.floor(point[1] - 0.15), Math.floor(point[1] + 0.15)]);
    const out = [];
    for (const x of xs) for (const y of ys) out.push(x + ',' + y);
    return out;
  }

  add(mark) {
    const region = mark.kind === 'rect' || mark.kind === 'ellipse' ? { shape: mark.kind, a: mark.a, b: mark.b }
      : areaOf(mark);
    if (!region) return;
    const point = Outlines.keyPoint(region);
    const key = Math.floor(point[0]) + ',' + Math.floor(point[1]);
    if (!this.byKey.has(key)) this.byKey.set(key, []);
    this.byKey.get(key).push({ mark, region, order: this.count++ });
  }

  /**
   * The outline `region` is the inside of: for a rectangle or an ellipse, the smallest of
   * the same kind with the same centre whose box holds it; for freehand, the latest with
   * the same points. Each to the tenth the file was written to.
   */
  find(region) {
    const candidates = [];
    for (const key of Outlines.cells(Outlines.keyPoint(region))) {
      candidates.push(...(this.byKey.get(key) || []).slice(-MAX_HOST_CANDIDATES));
    }
    candidates.sort((p, q) => q.order - p.order);
    let best = null, bestSize = Infinity;
    for (const { mark, region: own } of candidates.slice(0, MAX_HOST_CANDIDATES)) {
      if (own.shape !== region.shape) continue;
      if (region.shape === 'free') {
        if (own.points.length === region.points.length && own.points.every((point, i) => near(point, region.points[i]))) return mark;
        continue;
      }
      const [x0, y0, x1, y1] = boxOf(own);
      const [u0, v0, u1, v1] = boxOf(region);
      const centred = near([(x0 + x1) / 2, (y0 + y1) / 2], [(u0 + u1) / 2, (v0 + v1) / 2]);
      const holds = u0 >= x0 - 0.15 && v0 >= y0 - 0.15 && u1 <= x1 + 0.15 && v1 <= y1 + 0.15;
      const size = (x1 - x0) * (y1 - y0);
      if (centred && holds && size < bestSize) { best = mark; bestSize = size; }
    }
    return best;
  }
}

/**
 * Read marks out of SVG: straight lines, rectangles, ellipses, circles, polylines,
 * polygons, and paths using only absolute M, L, Q and Z. Other paths, and text, image,
 * use, filter, clipPath, mask and pattern elements, are counted as skipped rather than
 * guessed at. Other elements, such as g, title and script, are passed over without being
 * counted, and nothing inside defs, clipPath, mask, pattern, symbol or marker is read.
 *
 * Paint follows SVG: an element draws an outline when it or a parent names a stroke, and
 * a closed shape is coloured inside when a fill is named. A shape that names neither is
 * read as an outline in the pen's colour, since its paint most likely comes from a
 * stylesheet this reader does not apply. A colour inside becomes a fill tied to its
 * outline, so it moves and is deleted with it: the outline drawn with it, the outline
 * earlier in the file it was written for (which is how this app writes a fill), or else an
 * outline one unit wide in the same colour. Colour in an open shape, or in one too thin to
 * hold it, is drawn as that thin outline alone. A rectangle drawn first that covers the
 * whole drawing is its background and is passed over. A parent group that multiplies its
 * colours makes its marks highlighter marks. Transforms are not applied. Geometry that
 * would land off the sheet is translated onto it. Null when the text is too long, holds no
 * `<svg>`, or has nothing to draw.
 */
export function fromSvg(text, fallbackColor, fallbackWidth) {
  if (typeof text !== 'string' || text.length > SVG_MAX_CHARS) return null;
  const read = svgElements(text);
  if (!read) return null;
  const { root, elements } = read;

  const at = (el, name) => { const n = parseFloat(el.attrs[name]); return Number.isFinite(n) ? n : 0; };
  const widthOf = el => {
    const value = parseFloat(el.paint['stroke-width']);
    return Number.isFinite(value) && value > 0 ? value : fallbackWidth;
  };

  const marks = [];
  let skipped = 0;
  let tied = 0;

  // The first shape drawn, when it is a coloured rectangle as large as the drawing.
  const drawable = ['line', 'rect', 'ellipse', 'circle', 'polyline', 'polygon', 'path'];
  const first = elements.find(el => drawable.includes(el.tag));
  // The drawing's size: the svg element's own, or its view box's when it names none or a
  // percentage.
  const size = (name, box) => {
    const value = String((root && root[name]) || '').trim();
    const number = value.endsWith('%') ? NaN : parseFloat(value);
    if (Number.isFinite(number) && number > 0) return number;
    const view = numbersIn(String((root && root.viewBox) || '')) || [];
    return view.length === 4 && view[box] > 0 ? view[box] : null;
  };
  const covers = (el, name, box) => {
    const value = (el.attrs[name] || '').trim();
    return value === '100%' || (size(name, box) !== null && parseFloat(value) === size(name, box));
  };
  const background = first && first.tag === 'rect' && !at(first, 'x') && !at(first, 'y') &&
    covers(first, 'width', 2) && covers(first, 'height', 3) &&
    drawnBy(first).filled && !drawnBy(first).outlined ? first : null;
  const outlines = new Outlines();

  for (const el of elements) {
    if (el === background) continue;
    const tag = el.tag;
    const { fill, stroke, outlined, filled } = drawnBy(el);
    const style = { color: stroke || fallbackColor, width: widthOf(el) };
    if (el.paint.blend === 'multiply') style.blend = 'multiply';

    let shape = null;
    let closed = false;
    if (tag === 'line') {
      shape = { kind: 'line', a: { x: at(el, 'x1'), y: at(el, 'y1') }, b: { x: at(el, 'x2'), y: at(el, 'y2') } };
    } else if (tag === 'rect') {
      shape = { kind: 'rect', a: { x: at(el, 'x'), y: at(el, 'y') },
        b: { x: at(el, 'x') + at(el, 'width'), y: at(el, 'y') + at(el, 'height') } };
      closed = true;
    } else if (tag === 'ellipse' || tag === 'circle') {
      const rx = tag === 'circle' ? at(el, 'r') : at(el, 'rx');
      const ry = tag === 'circle' ? at(el, 'r') : at(el, 'ry');
      shape = { kind: 'ellipse', a: { x: at(el, 'cx') - rx, y: at(el, 'cy') - ry },
        b: { x: at(el, 'cx') + rx, y: at(el, 'cy') + ry } };
      closed = true;
    } else if (tag === 'polyline' || tag === 'polygon') {
      const values = numbersIn(el.attrs.points || '') || [];
      const points = [];
      for (let i = 0; i + 1 < values.length; i += 2) points.push([values[i], values[i + 1]]);
      if (tag === 'polygon' && points.length > 2) points.push([points[0][0], points[0][1]]);
      if (points.length > 1) shape = { points };
      closed = tag === 'polygon';
    } else if (tag === 'path') {
      const path = pathPoints(el.attrs.d || '');
      if (!path || path.points.length < 2) { skipped++; continue; }
      shape = { points: path.points };
      closed = path.closed;
    } else if (['text', 'image', 'use', 'filter', 'clippath', 'mask', 'pattern'].includes(tag)) {
      skipped++;
    }
    if (!shape) continue;

    let host = null;
    if (outlined) {
      host = { ...shape, ...style };
      marks.push(host);
      outlines.add(host);
    }
    if (!filled) continue;

    // The area the colour covers: inside the element's own outline; or, for colour drawn
    // alone, inside an earlier outline it was written for, as this app writes a fill; or
    // inside an outline one unit wide in the colour, so the colour can still be selected
    // and deleted. An open shape, or one too thin to hold colour, is that outline alone.
    let area = null;
    if (host) {
      area = closed ? areaOf(host) : null;
    } else {
      const region = shape.points ? { shape: 'free', points: shape.points } : { shape: shape.kind, a: shape.a, b: shape.b };
      host = closed ? outlines.find(region) : null;
      if (host) {
        area = region;
      } else {
        host = { ...shape, color: fill || fallbackColor, width: 1 };
        if (style.blend) host.blend = style.blend;
        marks.push(host);
        outlines.add(host);
        area = closed ? areaOf(host) : null;
      }
    }
    if (!area) continue;
    if (!host.from) host.from = 'svg-' + (++tied);
    const mark = { kind: 'fill', shape: area.shape, color: fill || fallbackColor, anchor: host.from };
    if (area.shape === 'free') mark.points = area.points;
    else { mark.a = area.a; mark.b = area.b; }
    marks.push(mark);
  }

  if (!marks.length) return null;

  // Where the geometry itself starts, not the padded box a click uses, so a mark drawn at
  // the edge does not move the paste.
  let x0 = Infinity, y0 = Infinity;
  for (const mark of marks) {
    const corners = mark.points || (mark.a && mark.b ? [[mark.a.x, mark.a.y], [mark.b.x, mark.b.y]] : []);
    for (const [x, y] of corners) {
      if (x < x0) x0 = x;
      if (y < y0) y0 = y;
    }
  }
  const dx = (x0 < 0 || x0 > SHEET_W - 40) ? 80 - x0 : 0;
  const dy = (y0 < 0 || y0 > SHEET_H - 40) ? 80 - y0 : 0;
  return { marks: (dx || dy) ? marks.map(m => moved(m, dx, dy)) : marks, skipped };
}
