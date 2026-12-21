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
import { areaFilled, areaOf, bounds, moved, textSize } from './strokes.js';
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

/** The paint properties an element sets, from its attributes and then its `style`, which
 *  takes precedence as it does in a browser. */
function ownPaint(attrs) {
  const paint = {};
  for (const name of ['fill', 'stroke', 'stroke-width']) if (name in attrs) paint[name] = attrs[name];
  for (const declaration of (attrs.style || '').split(';')) {
    const colon = declaration.indexOf(':');
    if (colon < 0) continue;
    const name = declaration.slice(0, colon).trim().toLowerCase();
    const value = declaration.slice(colon + 1).trim();
    if (name === 'fill' || name === 'stroke' || name === 'stroke-width') paint[name] = value;
    if (name === 'mix-blend-mode') paint.blend = value.toLowerCase();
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
    const paint = { ...parent, ...own, blend: own.blend === 'multiply' ? 'multiply' : parent.blend };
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

/**
 * The points of a path that uses only absolute M, L, Q and Z, and whether it is closed.
 * A quadratic gives the point that steers it, which is how this app draws freehand: each
 * sample steers a curve that ends halfway to the next. So a curve's end is kept only when
 * it is not that halfway point, and this app's own freehand comes back as its samples.
 * Null for any other path: relative commands, H, V and the other curves need more than
 * pairs of numbers.
 */
function pathPoints(d) {
  if (/[^MLQZ0-9\s,.eE+-]/.test(d) || d.trim()[0] !== 'M') return null;
  const commands = d.match(/[MLQZ][^MLQZ]*/g).map(command => ({ op: command[0], values: numbersIn(command.slice(1)) }));
  if (commands.some(command => !command.values)) return null;
  const points = [];
  let closed = false;
  for (let c = 0; c < commands.length; c++) {
    const { op, values } = commands[c];
    if (op === 'Z') {
      if (values.length) return null;
      closed = true;
      continue;
    }
    const step = op === 'Q' ? 4 : 2;
    if (!values.length || values.length % step) return null;
    for (let i = 0; i < values.length; i += step) {
      if (op !== 'Q') { points.push([values[i], values[i + 1]]); continue; }
      const control = [values[i], values[i + 1]];
      const end = [values[i + 2], values[i + 3]];
      points.push(control);
      const following = commands[c + 1];
      const next = i + step < values.length ? [values[i + 4], values[i + 5]]
        : following && (following.op === 'Q' || following.op === 'L') && following.values.length
          ? [following.values[0], following.values[1]] : null;
      if (!next || !near(end, [(control[0] + next[0]) / 2, (control[1] + next[1]) / 2])) points.push(end);
    }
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
 */
function drawnBy(el) {
  const fill = paintOf(el.paint.fill);
  const stroke = paintOf(el.paint.stroke);
  return {
    fill, stroke,
    outlined: stroke === undefined ? fill === undefined : stroke !== null,
    filled: fill !== undefined && fill !== null
  };
}

/** The most outlines a fill is compared with. Outlines that start their inside at the same
 *  place are rare; this keeps a paste of many of them to one quick pass. */
const MAX_HOST_CANDIDATES = 32;

/**
 * The outlines read so far, found by where their inside starts, so a fill written apart
 * from its outline (as this app writes one) can be tied back to it without comparing it
 * with every mark.
 */
class Outlines {
  constructor() { this.byStart = new Map(); this.count = 0; }

  static start(area) {
    return area.shape === 'free' ? area.points[0] : [area.a.x, area.a.y];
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
    const inside = areaOf(mark);
    if (!inside) return;
    const start = Outlines.start(inside);
    const key = Math.floor(start[0]) + ',' + Math.floor(start[1]);
    if (!this.byStart.has(key)) this.byStart.set(key, []);
    this.byStart.get(key).push({ mark, inside, order: this.count++ });
  }

  /** The latest outline whose inside is `area`, to the tenth the file was written to. */
  find(area) {
    const candidates = [];
    for (const key of Outlines.cells(Outlines.start(area))) candidates.push(...(this.byStart.get(key) || []).slice(-MAX_HOST_CANDIDATES));
    candidates.sort((p, q) => q.order - p.order);
    for (const { mark, inside } of candidates.slice(0, MAX_HOST_CANDIDATES)) {
      if (inside.shape !== area.shape) continue;
      if (area.shape !== 'free') {
        if (near([inside.a.x, inside.a.y], [area.a.x, area.a.y]) && near([inside.b.x, inside.b.y], [area.b.x, area.b.y])) return mark;
      } else if (inside.points.length === area.points.length && inside.points.every((point, i) => near(point, area.points[i]))) {
        return mark;
      }
    }
    return null;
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
 * earlier in the file it lies inside (which is how this app writes a fill), or else an
 * outline one unit wide in the same colour. A rectangle drawn first that covers the whole
 * drawing is its background and is passed over. A parent group that multiplies its colours
 * makes its marks highlighter marks. Transforms are not applied. Geometry that would land
 * off the sheet is translated onto it. Null when the text is too long, holds no `<svg>`,
 * or has nothing to draw.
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
  const size = (name, box) => {
    const value = (root && root[name]) || '';
    const view = numbersIn(String((root && root.viewBox) || '').replace(/,/g, ' ')) || [];
    return value === '100%' ? null : parseFloat(value) || view[box] || null;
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

    const inside = filled && closed;
    if (!outlined && !inside) continue;                   // nothing a browser would draw
    let host = null;
    if (outlined) {
      host = { ...shape, ...style };
      marks.push(host);
      outlines.add(host);
    }
    if (!inside) continue;

    if (!host) {
      // This app writes a fill as the inside of its outline, apart from it.
      const region = shape.points ? { shape: 'free', points: shape.points } : { shape: shape.kind, a: shape.a, b: shape.b };
      host = outlines.find(region);
    }
    if (!host) {
      host = { ...shape, color: fill || fallbackColor, width: 1 };
      if (style.blend) host.blend = style.blend;
      if (!areaOf(host)) continue;                        // too small to hold any colour
      marks.push(host);
      outlines.add(host);
    }
    const area = areaOf(host);
    if (!area) continue;
    if (!host.from) host.from = 'svg-' + (++tied);
    const mark = { kind: 'fill', shape: area.shape, color: fill || fallbackColor, anchor: host.from };
    if (area.shape === 'free') mark.points = area.points;
    else { mark.a = area.a; mark.b = area.b; }
    marks.push(mark);
  }

  if (!marks.length) return null;

  let x0 = Infinity, y0 = Infinity;
  for (const mark of marks) {
    const box = bounds(mark);
    if (!box) continue;
    x0 = Math.min(x0, box[0]);
    y0 = Math.min(y0, box[1]);
  }
  const dx = (x0 < 0 || x0 > SHEET_W - 40) ? 80 - x0 : 0;
  const dy = (y0 < 0 || y0 > SHEET_H - 40) ? 80 - y0 : 0;
  return { marks: (dx || dy) ? marks.map(m => moved(m, dx, dy)) : marks, skipped };
}
