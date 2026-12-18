// The SVG DOM: the element interfaces of SVG 2 (and of Filter Effects 1 and
// CSS Masking 1), with their typed, reflected attributes, and the geometry
// methods (getBBox, getCTM, getTotalLength, isPointInFill, ...).
//
// Reflection is live and lazy: an SVGAnimatedLength's baseVal reads the
// content attribute each time it is asked and writes it back when changed;
// a list (SVGLengthList, SVGPointList, ...) synchronizes with its attribute
// when it is next used (SVG 2 §4.6.2, "synchronize"). There is no SMIL, so
// animVal is a read-only view of the base value.
//
// The geometry is computed here from the attributes (shapes become paths,
// SVG 2 §9 "equivalent path"), not from what the renderer drew.
//
// Like viewtransition.js this runs before prelude.js, which calls the
// function with what it needs.
Object.defineProperty(globalThis, '__svgDomModule', {
  configurable: true,
  value: function svgDomModule(deps) {
    'use strict';
    const { global, SVGElement, DOMException, DOMRect, DOMTokenList, styleOf, layoutRect, scroll, nodeList, setSvgTime, treeVersion, domVersion, hasCssD } = deps;
    // DOMMatrix and DOMPoint are made after this runs (prelude.js); late() gives them.
    let DOMMatrix = null, DOMPoint = null;
    const SVG_NS = 'http://www.w3.org/2000/svg';
    const XLINK_NS = 'http://www.w3.org/1999/xlink';
    const KEY = Symbol('svg-internal');
    const slots = new WeakMap();
    const slot = o => {
      const s = slots.get(o);
      if (!s) throw new TypeError('Illegal invocation');
      return s;
    };

    // ----- WebIDL conversions -----------------------------------------------------------
    const needArgs = (args, n, what) => {
      if (args.length < n) throw new TypeError(`Failed to execute '${what}': ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
    };
    const toFloat = v => {
      const n = Number(v);
      if (!Number.isFinite(n)) throw new TypeError('The provided float value is non-finite.');
      const f = Math.fround(n);
      if (!Number.isFinite(f)) throw new TypeError('The provided float value is outside the range of a float.');
      return f;
    };
    // A float result, overflow clamped to the largest float.
    const FLT_MAX = 3.4028234663852886e38;
    const clampF = x => { const f = Math.fround(x); return f === Infinity ? FLT_MAX : f === -Infinity ? -FLT_MAX : f; };
    const toUShort = v => {
      const n = Number(v);
      if (!Number.isFinite(n)) return 0;
      let i = Math.trunc(n) % 65536;
      if (i < 0) i += 65536;
      return i;
    };
    const toULong = v => {
      const n = Number(v);
      if (!Number.isFinite(n)) return 0;
      let i = Math.trunc(n) % 4294967296;
      if (i < 0) i += 4294967296;
      return i;
    };
    const toLong = v => Number(v) | 0;
    const readOnlyError = () => new DOMException('The object is read-only.', 'NoModificationAllowedError');
    const indexError = (i, n) => new DOMException(`The index provided (${i}) is greater than or equal to the maximum bound (${n}).`, 'IndexSizeError');

    // The shortest decimal that reads back as the same float.
    function fmt(x) {
      x = Math.fround(x);
      if (x === 0) return '0';
      if ((x | 0) === x) return String(x);
      if (!Number.isFinite(x)) return String(x);
      const s0 = String(x);
      if (s0.length <= 8) return s0;
      const s7 = Number(x.toPrecision(7));
      if (Math.fround(s7) === x) return String(s7);
      const s8 = Number(x.toPrecision(8));
      if (Math.fround(s8) === x) return String(s8);
      const s9 = Number(x.toPrecision(9));
      if (Math.fround(s9) === x) return String(s9);
      return s0;
    }

    // ----- Parsing (SVG 2 §4.2 basic data types, CSS Values for lengths) -----------------
    const WSP = /^[\t\n\f\r ]+|[\t\n\f\r ]+$/g;
    const trimWsp = s => s.replace(WSP, '');
    const NUMBER = /^[+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?$/;
    function parseNumber(s) {
      if (s == null) return null;
      s = trimWsp(String(s));
      if (!NUMBER.test(s)) return null;
      const n = Number(s);
      return Number.isFinite(n) ? n : null;
    }
    function parseInteger(s) {
      if (s == null) return null;
      s = trimWsp(String(s));
      if (!/^[+-]?\d+$/.test(s)) return null;
      return Number(s) | 0;
    }
    // "a" or "a b" or "a, b" (number-optional-number).
    function parsePair(s, parse) {
      if (s == null) return null;
      const parts = trimWsp(String(s)).split(/[\t\n\f\r ]*,[\t\n\f\r ]*|[\t\n\f\r ]+/);
      if (parts.length < 1 || parts.length > 2) return null;
      const a = parse(parts[0]);
      if (a === null) return null;
      if (parts.length === 1) return [a, a];
      const b = parse(parts[1]);
      return b === null ? null : [a, b];
    }
    // SVGLength unit types; other CSS lengths are SVG_LENGTHTYPE_UNKNOWN.
    const UNIT_TYPES = { '': 1, '%': 2, em: 3, ex: 4, px: 5, cm: 6, mm: 7, in: 8, pt: 9, pc: 10 };
    const UNIT_NAMES = ['', '', '%', 'em', 'ex', 'px', 'cm', 'mm', 'in', 'pt', 'pc'];
    const OTHER_UNITS = new Set(['q', 'rem', 'ch', 'cap', 'ic', 'lh', 'rlh', 'rex', 'rch', 'rcap', 'ric',
      'vw', 'vh', 'vmin', 'vmax', 'vi', 'vb', 'svw', 'svh', 'lvw', 'lvh', 'dvw', 'dvh', 'svmin', 'svmax', 'lvmin', 'lvmax', 'dvmin', 'dvmax']);
    const LENGTH = /^([+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?)(%|[a-zA-Z]+)?$/;
    function parseLength(s) {
      if (s == null) return null;
      if (typeof s === 'string' && s.length > 0) {
        if (s === '0' || s === '0px') return { num: 0, unit: s.length === 1 ? '' : 'px' };
        const len = s.length;
        const c0 = s.charCodeAt(0);
        if ((c0 >= 48 && c0 <= 57) || c0 === 45 || c0 === 43 || c0 === 46) {
          const last = s.charCodeAt(len - 1);
          if (last >= 48 && last <= 57) {
            const n = +s;
            if (Number.isFinite(n) && !(c0 === 48 && len > 1 && ((s.charCodeAt(1) | 32) === 120 || (s.charCodeAt(1) | 32) === 98 || (s.charCodeAt(1) | 32) === 111))) {
              return { num: Math.fround(n), unit: '' };
            }
          } else if (len > 2 && last === 120 && s.charCodeAt(len - 2) === 112) {
            const p = s.charCodeAt(len - 3);
            if (p >= 48 && p <= 57) {
              const n = +s.slice(0, len - 2);
              if (Number.isFinite(n) && !(c0 === 48 && len > 3 && ((s.charCodeAt(1) | 32) === 120 || (s.charCodeAt(1) | 32) === 98 || (s.charCodeAt(1) | 32) === 111))) {
                return { num: Math.fround(n), unit: 'px' };
              }
            }
          }
        }
      }
      const m = LENGTH.exec(trimWsp(String(s)));
      if (!m) return null;
      const num = Number(m[1]);
      const unit = (m[2] || '').toLowerCase();
      if (!Number.isFinite(num) || !(unit in UNIT_TYPES || OTHER_UNITS.has(unit))) return null;
      return { num: Math.fround(num), unit };
    }
    const lengthString = v => fmt(v.num) + v.unit;
    // A whitespace- (and for numbers, comma-) separated list.
    function splitList(s, commas) {
      s = trimWsp(String(s));
      if (s === '') return [];
      return s.split(commas ? /[\t\n\f\r ]*,[\t\n\f\r ]*|[\t\n\f\r ]+/ : /[\t\n\f\r ]+/);
    }
    const ANGLE_UNITS = { '': 1, deg: 2, rad: 3, grad: 4 };
    const ANGLE_NAMES = ['', '', 'deg', 'rad', 'grad'];
    function parseAngle(s) {
      if (s == null) return null;
      const m = /^([+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?)([a-zA-Z]+)?$/.exec(trimWsp(String(s)));
      if (!m) return null;
      const unit = (m[2] || '').toLowerCase();
      if (!(unit in ANGLE_UNITS) && unit !== 'turn') return null;
      return { num: Math.fround(Number(m[1])), unit };
    }
    const angleDegrees = a => a.unit === 'rad' ? a.num * 180 / Math.PI : a.unit === 'grad' ? a.num * 0.9 : a.unit === 'turn' ? a.num * 360 : a.num;

    // ----- Element helpers ---------------------------------------------------------------
    const isSvg = (n, name) => !!n && n.nodeType === 1 && n.namespaceURI === SVG_NS && (name === undefined || n.localName === name);
    function getAttr(el, name) {
      if (name === 'href') {
        const v = el.getAttribute('href');
        return v !== null ? v : el.getAttributeNS(XLINK_NS, 'href');
      }
      return el.getAttribute(name);
    }
    function setAttr(el, name, value) {
      if (name === 'href' && !el.hasAttribute('href') && el.hasAttributeNS(XLINK_NS, 'href')) el.setAttributeNS(XLINK_NS, 'xlink:href', value);
      else el.setAttribute(name, value);
    }
    // The nearest ancestor <svg> (ownerSVGElement).
    function ownerSvg(el) {
      for (let n = el.parentNode; n && n.nodeType === 1; n = n.parentNode) {
        if (isSvg(n, 'svg')) return n;
        if (n.namespaceURI !== SVG_NS || n.localName === 'foreignObject') return null;
      }
      return null;
    }
    const cache = new WeakMap();
    function cached(el, key, make) {
      let m = cache.get(el);
      if (!m) cache.set(el, m = new Map());
      let v = m.get(key);
      if (v === undefined) m.set(key, v = make());
      return v;
    }
    const connected = el => !!el && el.isConnected;
    function style(el, prop) {
      if (!connected(el)) return '';
      try { return styleOf(el, prop) || ''; } catch (e) { return ''; }
    }
    // A property's value. The style engine does not apply SVG presentation
    // attributes (SVG 2 §6.6) yet, so an attribute on the element, or for an
    // inherited property on an ancestor, is taken unless a style attribute
    // on the way sets the property.
    const INHERITED = new Set(['fill-rule', 'clip-rule', 'stroke-width', 'stroke-linecap', 'stroke-linejoin', 'stroke-miterlimit', 'stroke-dasharray',
      'stroke-dashoffset', 'stroke', 'fill', 'font-size', 'font-family', 'font-weight', 'font-style', 'text-anchor', 'visibility', 'pointer-events', 'vector-effect-inherit']);
    const styleSetRe = new Map();
    const styleSets = (st, name) => {
      let re = styleSetRe.get(name);
      if (!re) { re = new RegExp('(^|[;\\s])' + name + '\\s*:', 'i'); styleSetRe.set(name, re); }
      return re.test(st);
    };
    let presCacheVer = -1;
    let presCache = new WeakMap();
    function presentation(el, name) {
      if (!el || el.nodeType !== 1) return null;
      const inherited = INHERITED.has(name);
      if (domVersion) {
        const ver = domVersion();
        if (ver !== presCacheVer) {
          presCacheVer = ver;
          presCache = new WeakMap();
        }
        let m = presCache.get(el);
        if (m && name in m) return m[name];
        let res = null;
        const st = el.getAttribute('style');
        if (st && styleSets(st, name)) {
          res = { node: el, value: null };
        } else if (el.namespaceURI === SVG_NS && el.hasAttribute(name)) {
          res = { node: el, value: trimWsp(el.getAttribute(name)) };
        } else if (inherited) {
          res = presentation(el.parentElement, name);
        }
        if (!m) { m = Object.create(null); presCache.set(el, m); }
        m[name] = res;
        return res;
      }
      for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
        const st = n.getAttribute('style');
        if (st && styleSets(st, name)) return { node: n, value: null };
        if (n.namespaceURI === SVG_NS && n.hasAttribute(name)) return { node: n, value: trimWsp(n.getAttribute(name)) };
        if (!inherited) break;
      }
      return null;
    }
    function prop(el, name) {
      const p = presentation(el, name);
      if (p && p.value !== null) return p.value;
      return style(el, name);
    }
    const FONT_KEYWORDS = { 'xx-small': 9, 'x-small': 10, small: 13, medium: 16, large: 18, 'x-large': 24, 'xx-large': 32, 'xxx-large': 48 };
    function fontSize(el) {
      if (!el) return 16;
      const p = presentation(el, 'font-size');
      if (p && p.value !== null) {
        const parent = p.node.parentElement;
        if (p.value in FONT_KEYWORDS) return FONT_KEYWORDS[p.value];
        const v = parseLength(p.value);
        if (v) {
          if (v.unit === '%') return v.num / 100 * fontSize(parent);
          if (v.unit === 'em') return v.num * fontSize(parent);
          if (v.unit === 'ex') return v.num * fontSize(parent) / 2;
          if (v.unit === 'rem') return v.num * rootFontSize(el);
          const px = lengthToUser(v, null, 'x');
          if (px >= 0) return px;
        }
      }
      const v = parseFloat(style(el, 'font-size'));
      return Number.isFinite(v) && v > 0 ? v : 16;
    }
    function rootFontSize(el) {
      const root = el && el.ownerDocument && el.ownerDocument.documentElement;
      return root ? fontSize(root) : 16;
    }
    // The size of the viewport the element's percentages refer to, or null
    // when it has none.
    function viewportSize(el) {
      if (!el) return null;
      const vp = ownerSvg(el);
      if (vp) return svgUserViewport(vp);
      if (isSvg(el, 'svg') && connected(el)) {
        const parent = el.parentElement;
        if (parent && parent.namespaceURI !== SVG_NS) {
          const r = parent.getBoundingClientRect();
          if (r.width || r.height) return [r.width, r.height];
        }
        return [global.innerWidth || 0, global.innerHeight || 0];
      }
      return null;
    }
    // The user coordinate system an <svg> gives its children: its viewBox, or its size.
    function svgUserViewport(svg) {
      const vb = parseViewBox(svg.getAttribute('viewBox'));
      if (vb && vb.w > 0 && vb.h > 0) return [vb.w, vb.h];
      return svgSize(svg);
    }
    function svgSize(svg) {
      if (!ownerSvg(svg) && connected(svg)) {
        const w = parseLength(svg.getAttribute('width')), h = parseLength(svg.getAttribute('height'));
        if (w && h && w.unit !== '%' && h.unit !== '%') return [lengthToUser(w, svg, 'x'), lengthToUser(h, svg, 'y')];
        const box = contentBox(svg);
        if (box) return [box.width, box.height];
      }
      return [lengthAttr(svg, 'width', 'x', '100%'), lengthAttr(svg, 'height', 'y', '100%')];
    }
    // The outermost <svg>'s content box in client coordinates.
    function contentBox(svg) {
      if (!connected(svg)) return null;
      const lr = layoutRect && layoutRect(svg);
      const r = lr ? { left: lr[0], top: lr[1], width: lr[2], height: lr[3] } : svg.getBoundingClientRect();
      const px = p => parseFloat(style(svg, p)) || 0;
      const left = r.left + px('border-left-width') + px('padding-left');
      const top = r.top + px('border-top-width') + px('padding-top');
      const width = Math.max(0, r.width - px('border-left-width') - px('padding-left') - px('border-right-width') - px('padding-right'));
      const height = Math.max(0, r.height - px('border-top-width') - px('padding-top') - px('border-bottom-width') - px('padding-bottom'));
      return { left, top, width, height };
    }
    function lengthToUser(v, el, dir) {
      const n = v.num;
      switch (v.unit) {
        case '': case 'px': return n;
        case '%': {
          const vp = viewportSize(el);
          if (!vp) return n;
          const basis = dir === 'x' ? vp[0] : dir === 'y' ? vp[1] : Math.sqrt((vp[0] * vp[0] + vp[1] * vp[1]) / 2);
          return n / 100 * basis;
        }
        case 'em': return n * fontSize(el);
        case 'ex': return n * exHeight(el);
        case 'ch': case 'cap': return n * fontSize(el) * 0.5;
        case 'ic': return n * fontSize(el);
        case 'lh': {
          const lh = parseFloat(style(el, 'line-height'));
          return n * (Number.isFinite(lh) ? lh : fontSize(el) * 1.2);
        }
        case 'rem': case 'ric': return n * rootFontSize(el);
        case 'rex': case 'rch': case 'rcap': return n * rootFontSize(el) * 0.5;
        case 'rlh': return n * rootFontSize(el) * 1.2;
        case 'cm': return n * 96 / 2.54;
        case 'mm': return n * 96 / 25.4;
        case 'q': return n * 96 / 101.6;
        case 'in': return n * 96;
        case 'pt': return n * 4 / 3;
        case 'pc': return n * 16;
      }
      const w = global.innerWidth || 0, h = global.innerHeight || 0;
      switch (v.unit[0] === 'v' ? v.unit : v.unit.slice(1)) {
        case 'vw': case 'vi': return n * w / 100;
        case 'vh': case 'vb': return n * h / 100;
        case 'vmin': return n * Math.min(w, h) / 100;
        case 'vmax': return n * Math.max(w, h) / 100;
      }
      return n;
    }
    // The factor from one unit to user units (for setting `value`).
    function unitFactor(unit, el, dir) { return lengthToUser({ num: 1, unit }, el, dir); }
    function lengthAttr(el, attr, dir, initial) {
      const v = parseLength(el.getAttribute(attr)) || parseLength(initial);
      return lengthToUser(v, el, dir);
    }

    // ----- Interfaces ---------------------------------------------------------------------
    const interfaces = {};
    function iface(name, C, consts) {
      Object.defineProperty(C, 'name', { value: name });
      Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
      if (consts) {
        for (const [k, v] of Object.entries(consts)) {
          Object.defineProperty(C, k, { value: v, enumerable: true });
          Object.defineProperty(C.prototype, k, { value: v, enumerable: true });
        }
      }
      interfaces[name] = C;
      return C;
    }
    const illegal = token => { if (token !== KEY) throw new TypeError('Illegal constructor'); };

    // SVGNumber
    class SVGNumber {
      constructor(token) { illegal(token); }
      get value() { return itemValue(slot(this)); }
      set value(v) { const n = toFloat(v); itemSet(slot(this), n); }
    }
    iface('SVGNumber', SVGNumber);
    function newNumber(value, s = {}) {
      const o = new SVGNumber(KEY);
      slots.set(o, Object.assign({ kind: 'number', own: value }, s));
      return o;
    }

    // An item of a list, or a free-standing object: reads sync the list first.
    function itemValue(s) {
      if (s.list) syncList(s.list);
      return s.own;
    }
    function itemSet(s, v) {
      if (s.list) syncList(s.list);
      if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
      s.own = v;
      if (s.list) commitList(s.list);
    }

    // SVGLength (SVG 2 §4.5.5)
    const LENGTH_CONSTS = { SVG_LENGTHTYPE_UNKNOWN: 0, SVG_LENGTHTYPE_NUMBER: 1, SVG_LENGTHTYPE_PERCENTAGE: 2, SVG_LENGTHTYPE_EMS: 3, SVG_LENGTHTYPE_EXS: 4,
      SVG_LENGTHTYPE_PX: 5, SVG_LENGTHTYPE_CM: 6, SVG_LENGTHTYPE_MM: 7, SVG_LENGTHTYPE_IN: 8, SVG_LENGTHTYPE_PT: 9, SVG_LENGTHTYPE_PC: 10 };
    function lenGet(s) {
      if (s.attr) {
        if (s.ro) {
          const anim = smilSampleAttr(s.el, s.attr, 'length', s);
          if (anim !== undefined) return anim && !(s.nonNeg && anim.num < 0) ? anim : parseLength(s.initial);
        }
        const v = parseLength(s.el.getAttribute(s.attr));
        // A negative size or radius is an error, which leaves the initial value (SVG 2 §9.2).
        return v && !(s.nonNeg && v.num < 0) ? v : parseLength(s.initial);
      }
      return itemValue(s);
    }
    function lenSet(s, v) {
      if (s.ro) throw readOnlyError();
      if (s.attr) s.el.setAttribute(s.attr, lengthString(v));
      else itemSet(s, v);
    }
    const lenEl = s => s.el || (s.list && s.list.el) || null;
    class SVGLength {
      constructor(token) { illegal(token); }
      get unitType() { const v = lenGet(slot(this)); return v.unit in UNIT_TYPES ? UNIT_TYPES[v.unit] : 0; }
      get value() { const s = slot(this); return clampF(lengthToUser(lenGet(s), lenEl(s), s.dir)); }
      set value(x) {
        const s = slot(this);
        const n = toFloat(x);
        if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
        const cur = lenGet(s);
        const f = unitFactor(cur.unit, lenEl(s), s.dir);
        lenSet(s, { num: clampF(f ? n / f : n), unit: cur.unit });
      }
      get valueInSpecifiedUnits() { return lenGet(slot(this)).num; }
      set valueInSpecifiedUnits(x) {
        const s = slot(this);
        const n = toFloat(x);
        lenSet(s, { num: n, unit: lenGet(s).unit });
      }
      get valueAsString() { return lengthString(lenGet(slot(this))); }
      set valueAsString(x) {
        const s = slot(this);
        if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
        const v = x === null ? null : parseLength(String(x));
        if (!v) throw new DOMException(`The value provided ('${x}') is invalid.`, 'SyntaxError');
        lenSet(s, v);
      }
      newValueSpecifiedUnits(unitType, valueInSpecifiedUnits) {
        needArgs(arguments, 2, 'newValueSpecifiedUnits');
        const t = toUShort(unitType), n = toFloat(valueInSpecifiedUnits);
        const s = slot(this);
        if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
        if (t < 1 || t > 10) throw new DOMException('Cannot set value with unknown or invalid units (' + t + ').', 'NotSupportedError');
        lenSet(s, { num: n, unit: UNIT_NAMES[t] });
      }
      convertToSpecifiedUnits(unitType) {
        needArgs(arguments, 1, 'convertToSpecifiedUnits');
        const t = toUShort(unitType);
        const s = slot(this);
        if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
        if (t < 1 || t > 10) throw new DOMException('Cannot convert to unknown or invalid units (' + t + ').', 'NotSupportedError');
        const el = lenEl(s);
        const user = lengthToUser(lenGet(s), el, s.dir);
        const f = unitFactor(UNIT_NAMES[t], el, s.dir);
        lenSet(s, { num: clampF(f ? user / f : user), unit: UNIT_NAMES[t] });
      }
    }
    iface('SVGLength', SVGLength, LENGTH_CONSTS);
    function newLength(s) { const o = new SVGLength(KEY); slots.set(o, s); return o; }

    // SVGAngle
    const ANGLE_CONSTS = { SVG_ANGLETYPE_UNKNOWN: 0, SVG_ANGLETYPE_UNSPECIFIED: 1, SVG_ANGLETYPE_DEG: 2, SVG_ANGLETYPE_RAD: 3, SVG_ANGLETYPE_GRAD: 4 };
    const angleString = a => fmt(a.num) + a.unit;
    function angGet(s) {
      if (s.attr) {
        if (s.ro) {
          const anim = smilSampleAttr(s.el, s.attr, 'angle', s);
          if (anim !== undefined) return anim || { num: 0, unit: '' };
        }
        return orientAngle(s.el) || { num: 0, unit: '' };
      }
      return s.own;
    }
    function angSet(s, v) {
      if (s.ro) throw readOnlyError();
      if (s.attr) s.el.setAttribute(s.attr, angleString(v));
      else s.own = v;
    }
    function orientAngle(el) {
      const v = el.getAttribute('orient');
      return v === null ? null : parseAngle(v);
    }
    class SVGAngle {
      constructor(token) { illegal(token); }
      get unitType() { const a = angGet(slot(this)); return a.unit in ANGLE_UNITS ? ANGLE_UNITS[a.unit] : 0; }
      get value() { return clampF(angleDegrees(angGet(slot(this)))); }
      set value(x) {
        const s = slot(this), n = toFloat(x);
        const cur = angGet(s);
        const f = angleDegrees({ num: 1, unit: cur.unit });
        angSet(s, { num: clampF(n / f), unit: cur.unit });
      }
      get valueInSpecifiedUnits() { return angGet(slot(this)).num; }
      set valueInSpecifiedUnits(x) { const s = slot(this), n = toFloat(x); angSet(s, { num: n, unit: angGet(s).unit }); }
      get valueAsString() { return angleString(angGet(slot(this))); }
      set valueAsString(x) {
        const s = slot(this);
        if (s.ro) throw readOnlyError();
        const a = x === null ? null : parseAngle(String(x));
        if (!a) throw new DOMException(`The value provided ('${x}') is invalid.`, 'SyntaxError');
        angSet(s, a);
      }
      newValueSpecifiedUnits(unitType, value) {
        needArgs(arguments, 2, 'newValueSpecifiedUnits');
        const t = toUShort(unitType), n = toFloat(value), s = slot(this);
        if (s.ro) throw readOnlyError();
        if (t < 1 || t > 4) throw new DOMException('Cannot set value with unknown or invalid units (' + t + ').', 'NotSupportedError');
        angSet(s, { num: n, unit: ANGLE_NAMES[t] });
      }
      convertToSpecifiedUnits(unitType) {
        needArgs(arguments, 1, 'convertToSpecifiedUnits');
        const t = toUShort(unitType), s = slot(this);
        if (s.ro) throw readOnlyError();
        if (t < 1 || t > 4) throw new DOMException('Cannot convert to unknown or invalid units (' + t + ').', 'NotSupportedError');
        const deg = angleDegrees(angGet(s));
        const f = angleDegrees({ num: 1, unit: ANGLE_NAMES[t] });
        angSet(s, { num: clampF(deg / f), unit: ANGLE_NAMES[t] });
      }
    }
    iface('SVGAngle', SVGAngle, ANGLE_CONSTS);
    function newAngle(s) { const o = new SVGAngle(KEY); slots.set(o, s); return o; }

    // ----- Animated values -----------------------------------------------------------------
    class SVGAnimatedLength {
      constructor(token) { illegal(token); }
      get baseVal() { const s = slot(this); return s.base || (s.base = newLength({ el: s.el, attr: s.attr, dir: s.dir, initial: s.initial, nonNeg: s.nonNeg })); }
      get animVal() { const s = slot(this); return s.anim || (s.anim = newLength({ el: s.el, attr: s.attr, dir: s.dir, initial: s.initial, nonNeg: s.nonNeg, ro: true })); }
    }
    iface('SVGAnimatedLength', SVGAnimatedLength);
    class SVGAnimatedAngle {
      constructor(token) { illegal(token); }
      get baseVal() { const s = slot(this); return s.base || (s.base = newAngle({ el: s.el, attr: 'orient' })); }
      get animVal() { const s = slot(this); return s.anim || (s.anim = newAngle({ el: s.el, attr: 'orient', ro: true })); }
    }
    iface('SVGAnimatedAngle', SVGAnimatedAngle);

    // A number, integer, boolean, string or enumeration read from the attribute.
    function simpleGet(s, isAnim) {
      const animRaw = isAnim ? smilSampleAttr(s.el, s.attr, s.type, s) : undefined;
      const raw = animRaw !== undefined ? animRaw : getAttr(s.el, s.attr);
      switch (s.type) {
        case 'number': case 'integer': {
          if (s.pair !== undefined) {
            const p = parsePair(raw, s.type === 'number' ? parseNumber : parseInteger);
            return p ? (s.type === 'number' ? Math.fround(p[s.pair]) : p[s.pair]) : s.initial;
          }
          if (s.attr === 'offset' && s.el && s.el.localName === 'stop' && raw != null) {
            const m = /^([+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?)%$/.exec(trimWsp(String(raw)));
            if (m) return Math.fround(Number(m[1]) / 100);
          }
          const v = s.type === 'number' ? parseNumber(raw) : parseInteger(raw);
          return v === null ? s.initial : (s.type === 'number' ? Math.fround(v) : v);
        }
        case 'boolean': return raw === 'true';
        case 'string': return raw === null ? '' : raw;
        case 'enum': {
          if (s.get) return s.get(raw);
          const i = raw === null ? -1 : s.keywords.indexOf(raw);
          return i > 0 ? i : s.initial;
        }
      }
    }
    function simpleSet(s, v) {
      switch (s.type) {
        case 'number': case 'integer': {
          const str = s.type === 'number' ? fmt(v) : String(v);
          if (s.pair !== undefined) {
            const p = parsePair(getAttr(s.el, s.attr), s.type === 'number' ? parseNumber : parseInteger);
            const other = p ? p[1 - s.pair] : s.initialPair ? s.initialPair[1 - s.pair] : s.initial;
            const otherStr = s.type === 'number' ? fmt(other) : String(other);
            setAttr(s.el, s.attr, s.pair === 0 ? str + ' ' + otherStr : otherStr + ' ' + str);
          } else setAttr(s.el, s.attr, str);
          return;
        }
        case 'boolean': setAttr(s.el, s.attr, v ? 'true' : 'false'); return;
        case 'string': setAttr(s.el, s.attr, v); return;
        case 'enum':
          if (s.set) s.set(v);
          else setAttr(s.el, s.attr, s.keywords[v]);
      }
    }
    function animatedSimple(name, convert) {
      class C {
        constructor(token) { illegal(token); }
        get baseVal() { return simpleGet(slot(this), false); }
        set baseVal(v) { const s = slot(this); simpleSet(s, convert(v, s)); }
        get animVal() { return simpleGet(slot(this), true); }
      }
      return iface(name, C);
    }
    const SVGAnimatedNumber = animatedSimple('SVGAnimatedNumber', v => toFloat(v));
    const SVGAnimatedInteger = animatedSimple('SVGAnimatedInteger', v => toLong(v));
    const SVGAnimatedBoolean = animatedSimple('SVGAnimatedBoolean', v => !!v);
    const SVGAnimatedString = animatedSimple('SVGAnimatedString', v => String(v));
    const SVGAnimatedEnumeration = animatedSimple('SVGAnimatedEnumeration', (v, s) => {
      const n = toUShort(v);
      if (n === 0 || n >= s.keywords.length) throw new TypeError(`The enumeration value provided (${n}) is outside the range of valid values.`);
      return n;
    });
    const newSimple = (C, s) => { const o = new C(KEY); slots.set(o, s); return o; };

    // SVGAnimatedRect: viewBox, as a DOMRect whose fields are live.
    function parseViewBox(s) {
      if (s == null) return null;
      const parts = splitList(s, true);
      if (parts.length !== 4) return null;
      const n0 = parseNumber(parts[0]), n1 = parseNumber(parts[1]), n2 = parseNumber(parts[2]), n3 = parseNumber(parts[3]);
      if (n0 === null || n1 === null || n2 === null || n3 === null || n2 < 0 || n3 < 0) return null;
      return { x: n0, y: n1, w: n2, h: n3 };
    }
    function liveRect(get, set) {
      const r = new DOMRect(0, 0, 0, 0);
      const fields = ['x', 'y', 'width', 'height'];
      fields.forEach((f, i) => Object.defineProperty(r, f, {
        get() { return get()[i]; },
        set(v) { const n = toFloat(v); const cur = get().slice(); cur[i] = n; set(cur); },
        enumerable: true, configurable: true,
      }));
      return r;
    }
    class SVGAnimatedRect {
      constructor(token) { illegal(token); }
      get baseVal() {
        const s = slot(this);
        if (!s.base) {
          let lastRaw = undefined;
          let lastArr = [0, 0, 0, 0];
          s.base = liveRect(() => {
            const raw = s.el.getAttribute(s.attr);
            if (raw === lastRaw) return lastArr;
            lastRaw = raw;
            const v = parseViewBox(raw);
            lastArr = v ? [Math.fround(v.x), Math.fround(v.y), Math.fround(v.w), Math.fround(v.h)] : [0, 0, 0, 0];
            return lastArr;
          }, v => {
            const text = `${fmt(v[0])} ${fmt(v[1])} ${fmt(v[2])} ${fmt(v[3])}`;
            lastRaw = text;
            lastArr = v;
            s.el.setAttribute(s.attr, text);
          });
        }
        return s.base;
      }
      get animVal() {
        const s = slot(this);
        return s.anim || (s.anim = liveRect(() => {
          const anim = smilSampleAttr(s.el, s.attr, 'rect', s);
          const v = anim !== undefined ? parseViewBox(anim) : parseViewBox(s.el.getAttribute(s.attr));
          return v ? [v.x, v.y, v.w, v.h].map(Math.fround) : [0, 0, 0, 0];
        }, () => { throw readOnlyError(); }));
      }
    }
    iface('SVGAnimatedRect', SVGAnimatedRect);

    // SVGPreserveAspectRatio
    const ALIGNS = ['', 'none', 'xMinYMin', 'xMidYMin', 'xMaxYMin', 'xMinYMid', 'xMidYMid', 'xMaxYMid', 'xMinYMax', 'xMidYMax', 'xMaxYMax'];
    function parsePar(s) {
      const def = { align: 6, meetOrSlice: 1 };
      if (s == null) return def;
      const parts = splitList(s, false);
      if (parts[0] === 'defer') parts.shift();
      if (parts.length < 1 || parts.length > 2) return def;
      const align = ALIGNS.indexOf(parts[0]);
      if (align < 1) return def;
      let mos = 1;
      if (parts.length === 2) {
        if (parts[1] === 'meet') mos = 1;
        else if (parts[1] === 'slice') mos = 2;
        else return def;
      }
      return { align, meetOrSlice: mos };
    }
    const parString = p => ALIGNS[p.align] + (p.meetOrSlice === 2 ? ' slice' : '');
    const PAR_CONSTS = { SVG_PRESERVEASPECTRATIO_UNKNOWN: 0, SVG_PRESERVEASPECTRATIO_NONE: 1, SVG_PRESERVEASPECTRATIO_XMINYMIN: 2, SVG_PRESERVEASPECTRATIO_XMIDYMIN: 3,
      SVG_PRESERVEASPECTRATIO_XMAXYMIN: 4, SVG_PRESERVEASPECTRATIO_XMINYMID: 5, SVG_PRESERVEASPECTRATIO_XMIDYMID: 6, SVG_PRESERVEASPECTRATIO_XMAXYMID: 7,
      SVG_PRESERVEASPECTRATIO_XMINYMAX: 8, SVG_PRESERVEASPECTRATIO_XMIDYMAX: 9, SVG_PRESERVEASPECTRATIO_XMAXYMAX: 10,
      SVG_MEETORSLICE_UNKNOWN: 0, SVG_MEETORSLICE_MEET: 1, SVG_MEETORSLICE_SLICE: 2 };
    function parGet(s) {
      if (s.el) {
        if (s.ro) {
          const anim = smilSampleAttr(s.el, 'preserveAspectRatio', 'par', s);
          if (anim !== undefined) return parsePar(anim);
        }
        return parsePar(s.el.getAttribute('preserveAspectRatio'));
      }
      return s.own;
    }
    function parSet(s, p) {
      if (s.ro) throw readOnlyError();
      if (s.el) s.el.setAttribute('preserveAspectRatio', parString(p)); else s.own = p;
    }
    class SVGPreserveAspectRatio {
      constructor(token) { illegal(token); }
      get align() { return parGet(slot(this)).align; }
      set align(v) {
        const s = slot(this), n = toUShort(v);
        if (s.ro) throw readOnlyError();
        if (n < 1 || n > 10) throw new TypeError(`The alignment provided (${n}) is invalid.`);
        parSet(s, Object.assign({}, parGet(s), { align: n }));
      }
      get meetOrSlice() { return parGet(slot(this)).meetOrSlice; }
      set meetOrSlice(v) {
        const s = slot(this), n = toUShort(v);
        if (s.ro) throw readOnlyError();
        if (n < 1 || n > 2) throw new TypeError(`The meetOrSlice value provided (${n}) is invalid.`);
        parSet(s, Object.assign({}, parGet(s), { meetOrSlice: n }));
      }
    }
    iface('SVGPreserveAspectRatio', SVGPreserveAspectRatio, PAR_CONSTS);
    class SVGAnimatedPreserveAspectRatio {
      constructor(token) { illegal(token); }
      get baseVal() { const s = slot(this); return s.base || (s.base = newSimple(SVGPreserveAspectRatio, { el: s.el })); }
      get animVal() { const s = slot(this); return s.anim || (s.anim = newSimple(SVGPreserveAspectRatio, { el: s.el, ro: true })); }
    }
    iface('SVGAnimatedPreserveAspectRatio', SVGAnimatedPreserveAspectRatio);

    // ----- Lists (SVG 2 §4.6 "List interfaces") -----------------------------------------------
    // A list slot: { el, attr, kind, items, text (the attribute value last seen), ro }.
    // kind: { parse(text) -> values, serialize(values) -> text, value(item),
    //         make(value, list) -> item, set(item, value), check(x), attach(x, list) -> item or null }.
    function listText(l) {
      if (l.el && l.ro) {
        const animKind = l.kind === transformListKind ? 'transformList' : l.kind === lengthListKind ? 'lengthList' : l.kind === numberListKind ? 'numberList' : l.kind === pointListKind ? 'points' : 'string';
        const anim = smilSampleAttr(l.el, l.attr, animKind, l);
        if (anim !== undefined) return anim === null ? '' : anim;
      }
      const v = l.el ? getAttr(l.el, l.attr) : l.detachedText;
      return v === null || v === undefined ? '' : v;
    }
    function syncList(l) {
      if (!l.el) return;
      const text = listText(l);
      if (text === l.text) return;
      l.text = text;
      const values = l.kind.parse(text);
      if (l.kind.strings) { l.items = values; return; }
      // Items past the new length are detached and keep their values; the rest take the new ones.
      for (let i = values.length; i < l.items.length; i++) detachItem(l.items[i]);
      if (l.items.length > values.length) l.items.length = values.length;
      for (let i = 0; i < values.length; i++) {
        if (i < l.items.length) slots.get(l.items[i]).own = values[i];
        else l.items.push(l.kind.make(values[i], l));
      }
    }
    function detachItem(item) {
      const s = slots.get(item);
      if (s && s.list) { s.list = null; s.ro = false; }
    }
    function commitList(l) {
      if (!l.el) return;
      const values = l.kind.strings ? l.items : l.items.map(i => slots.get(i).own);
      const text = l.kind.serialize(values);
      l.text = text;
      if (text === '' && l.items.length === 0 && getAttr(l.el, l.attr) === null) return;
      setAttr(l.el, l.attr, text);
    }
    function listClass(name, kind) {
      class L {
        constructor(token) { illegal(token); }
        get length() { const l = slot(this); syncList(l); return l.items.length; }
        get numberOfItems() { const l = slot(this); syncList(l); return l.items.length; }
        clear() {
          const l = slot(this);
          if (l.ro) throw readOnlyError();
          syncList(l);
          for (const i of l.items) if (!kind.strings) detachItem(i);
          l.items = [];
          commitList(l);
        }
        initialize(newItem) {
          needArgs(arguments, 1, 'initialize');
          const l = slot(this);
          if (l.ro) throw readOnlyError();
          const item = take(l, newItem);
          syncList(l);
          for (const i of l.items) if (!kind.strings) detachItem(i);
          l.items = [item];
          commitList(l);
          return item;
        }
        getItem(index) {
          needArgs(arguments, 1, 'getItem');
          const l = slot(this), i = toULong(index);
          syncList(l);
          if (i >= l.items.length) throw indexError(i, l.items.length);
          return l.items[i];
        }
        insertItemBefore(newItem, index) {
          needArgs(arguments, 2, 'insertItemBefore');
          const l = slot(this);
          let i = toULong(index);
          if (l.ro) throw readOnlyError();
          const item = take(l, newItem);
          syncList(l);
          if (i > l.items.length) i = l.items.length;
          l.items.splice(i, 0, item);
          commitList(l);
          return item;
        }
        replaceItem(newItem, index) {
          needArgs(arguments, 2, 'replaceItem');
          const l = slot(this), i = toULong(index);
          if (l.ro) throw readOnlyError();
          syncList(l);
          if (i >= l.items.length) throw indexError(i, l.items.length);
          const item = take(l, newItem);
          if (!kind.strings) detachItem(l.items[i]);
          l.items[i] = item;
          commitList(l);
          return item;
        }
        removeItem(index) {
          needArgs(arguments, 1, 'removeItem');
          const l = slot(this), i = toULong(index);
          if (l.ro) throw readOnlyError();
          syncList(l);
          if (i >= l.items.length) throw indexError(i, l.items.length);
          const [item] = l.items.splice(i, 1);
          if (!kind.strings) detachItem(item);
          commitList(l);
          return item;
        }
        appendItem(newItem) {
          needArgs(arguments, 1, 'appendItem');
          const l = slot(this);
          if (l.ro) throw readOnlyError();
          const item = take(l, newItem);
          syncList(l);
          const wasEmpty = l.items.length === 0;
          l.items.push(item);
          if (l.el && l.text !== undefined) {
            const val = l.kind.strings ? item : slots.get(item).own;
            const part = l.kind.serialize([val]);
            const sep = l.kind.sep || ' ';
            l.text = (wasEmpty || !l.text) ? part : (l.text + sep + part);
            setAttr(l.el, l.attr, l.text);
          } else {
            commitList(l);
          }
          return item;
        }
      }
      // The new item, or a copy of it when it is already in a list or reflects an attribute.
      function take(l, x) {
        if (kind.strings) return String(x);
        if (!kind.check(x)) throw new TypeError(`The provided value is not of type '${kind.itemName}'.`);
        const s = slots.get(x);
        if (s && (s.list || s.attr || s.ro || s.reflected)) return kind.make(kind.value(x), l);
        return kind.attach(x, l);
      }
      iface(name, L);
      return L;
    }
    // A list object, with indexed access (the getter and setter of WebIDL).
    function makeList(C, l) {
      const target = new C(KEY);
      const proxy = new Proxy(target, {
        get(t, p, r) {
          if (typeof p === 'string' && /^(0|[1-9]\d*)$/.test(p)) { syncList(l); return l.items[+p]; }
          return Reflect.get(t, p, proxy);
        },
        set(t, p, v, r) {
          if (typeof p === 'string' && /^(0|[1-9]\d*)$/.test(p)) {
            const i = +p;
            syncList(l);
            if (i >= l.items.length) throw indexError(i, l.items.length);
            proxy.replaceItem(v, i);
            return true;
          }
          return Reflect.set(t, p, v, proxy);
        },
        has(t, p) {
          if (typeof p === 'string' && /^(0|[1-9]\d*)$/.test(p)) { syncList(l); return +p < l.items.length; }
          return Reflect.has(t, p);
        },
        ownKeys(t) { syncList(l); return l.items.map((_, i) => String(i)).concat(Reflect.ownKeys(t)); },
        getOwnPropertyDescriptor(t, p) {
          if (typeof p === 'string' && /^(0|[1-9]\d*)$/.test(p)) {
            syncList(l);
            if (+p < l.items.length) return { value: l.items[+p], writable: true, enumerable: true, configurable: true };
            return undefined;
          }
          return Reflect.getOwnPropertyDescriptor(t, p);
        },
        defineProperty(t, p, d) {
          if (typeof p === 'string' && /^(0|[1-9]\d*)$/.test(p)) return false;
          return Reflect.defineProperty(t, p, d);
        },
      });
      slots.set(target, l);
      slots.set(proxy, l);
      l.items = [];
      l.text = null;
      return proxy;
    }

    // Number lists: whitespace and comma separated numbers; any error empties the list.
    const numberListKind = {
      itemName: 'SVGNumber',
      parse(text) {
        const parts = splitList(text, true), out = [];
        for (const p of parts) { const n = parseNumber(p); if (n === null) return []; out.push(Math.fround(n)); }
        return out;
      },
      serialize: values => values.map(fmt).join(' '),
      value: x => itemValue(slots.get(x)),
      make: (v, l) => newNumber(v, { list: l }),
      check: x => x instanceof SVGNumber,
      attach(x, l) { const s = slots.get(x); s.list = l; return x; },
    };
    const SVGNumberList = listClass('SVGNumberList', numberListKind);
    const lengthListKind = {
      itemName: 'SVGLength',
      parse(text) {
        const parts = splitList(text, true), out = [];
        for (const p of parts) { const v = parseLength(p); if (!v) return []; out.push(v); }
        return out;
      },
      serialize: values => values.map(lengthString).join(' '),
      value: x => lenGet(slots.get(x)),
      make: (v, l) => newLength({ own: v, list: l, dir: l.dir }),
      check: x => x instanceof SVGLength,
      attach(x, l) { const s = slots.get(x); s.list = l; s.dir = l.dir; return x; },
    };
    const SVGLengthList = listClass('SVGLengthList', lengthListKind);
    const stringListKind = {
      strings: true,
      parse: text => splitList(text, false),
      serialize: values => values.join(' '),
    };
    const SVGStringList = listClass('SVGStringList', stringListKind);
    const commaStringListKind = {
      strings: true,
      sep: ', ',
      parse: text => trimWsp(text) === '' ? [] : text.split(',').map(trimWsp),
      serialize: values => values.join(', '),
    };

    // Points: the items are DOMPoints whose x and y are kept here.
    function parsePoints(text) {
      const s = String(text);
      const len = s.length;
      if (len === 0 || trimWsp(s) === '') return [];
      const re = /[\t\n\f\r ]*([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)/y;
      const sep = /[\t\n\f\r ]*,?[\t\n\f\r ]*/y;
      const nums = [];
      let pos = 0;
      for (;;) {
        re.lastIndex = pos;
        const m = re.exec(s);
        if (!m) break;
        nums.push(Number(m[1]));
        pos = re.lastIndex;
        sep.lastIndex = pos;
        sep.exec(s);
        pos = sep.lastIndex;
        if (pos >= len) break;
      }
      if (pos < len) {
        const rem = trimWsp(s.slice(pos));
        if (rem !== '' && nums.length % 2 === 0) return nums.length && /^[+-]?\d|^\./.test(rem) ? pairsOf(nums) : (nums.length ? [] : []);
        if (rem !== '') return [];
      }
      return pairsOf(nums);
    }
    const pairsOf = nums => {
      const out = [];
      for (let i = 0; i + 1 < nums.length; i += 2) out.push([Math.fround(nums[i]), Math.fround(nums[i + 1])]);
      return out;
    };
    function attachPoint(p, s) {
      s.own = [Math.fround(+p.x), Math.fround(+p.y)];
      slots.set(p, s);
      for (const [f, i] of [['x', 0], ['y', 1]]) {
        Object.defineProperty(p, f, {
          get() { return itemValue(s)[i]; },
          set(v) { const n = toFloat(v); const cur = itemValue(s).slice(); cur[i] = n; itemSet(s, cur); },
          enumerable: true, configurable: true,
        });
      }
      return p;
    }
    const pointListKind = {
      itemName: 'DOMPoint',
      parse: parsePoints,
      serialize: values => values.map(v => fmt(v[0]) + ',' + fmt(v[1])).join(' '),
      value: x => [x.x, x.y],
      make: (v, l) => attachPoint(new DOMPoint(v[0], v[1]), { list: l }),
      check: x => !!DOMPoint && x instanceof DOMPoint,
      attach(x, l) {
        const s = slots.get(x);
        if (s) { s.list = l; return x; }
        return attachPoint(x, { list: l });
      },
    };
    const SVGPointList = listClass('SVGPointList', pointListKind);

    // ----- Transforms (SVG 2 §8.5, §8.6) -----------------------------------------------------
    const TRANSFORM_CONSTS = { SVG_TRANSFORM_UNKNOWN: 0, SVG_TRANSFORM_MATRIX: 1, SVG_TRANSFORM_TRANSLATE: 2, SVG_TRANSFORM_SCALE: 3,
      SVG_TRANSFORM_ROTATE: 4, SVG_TRANSFORM_SKEWX: 5, SVG_TRANSFORM_SKEWY: 6 };
    // A transform value: { type, m: [a b c d e f], angle, cx, cy }.
    const rad = d => d * Math.PI / 180;
    function transformValue(type, args) {
      const v = { type, m: [1, 0, 0, 1, 0, 0], angle: 0, cx: 0, cy: 0 };
      switch (type) {
        case 1: v.m = args.slice(0, 6); break;
        case 2: v.m = [1, 0, 0, 1, args[0], args.length > 1 ? args[1] : 0]; break;
        case 3: v.m = [args[0], 0, 0, args.length > 1 ? args[1] : args[0], 0, 0]; break;
        case 4: {
          const a = args[0], cx = args[1] || 0, cy = args[2] || 0;
          const c = Math.cos(rad(a)), s = Math.sin(rad(a));
          v.m = [c, s, -s, c, cx - c * cx + s * cy, cy - s * cx - c * cy];
          v.angle = a; v.cx = cx; v.cy = cy;
          break;
        }
        case 5: v.m = [1, 0, Math.tan(rad(args[0])), 1, 0, 0]; v.angle = args[0]; break;
        case 6: v.m = [1, Math.tan(rad(args[0])), 0, 1, 0, 0]; v.angle = args[0]; break;
      }
      v.m = v.m.map(Math.fround);
      v.angle = Math.fround(v.angle);
      return v;
    }
    const TRANSFORM_NAMES = { matrix: [1, [6]], translate: [2, [1, 2]], scale: [3, [1, 2]], rotate: [4, [1, 3]], skewX: [5, [1]], skewY: [6, [1]] };
    // The transform attribute (SVG 2 §8.5); an error anywhere gives an empty list.
    function parseTransforms(text) {
      const out = [];
      let s = String(text);
      const head = /^[\t\n\f\r ]*,?[\t\n\f\r ]*(matrix|translate|scale|rotate|skewX|skewY)[\t\n\f\r ]*\(/;
      const num = /^[\t\n\f\r ]*([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)[\t\n\f\r ]*,?/;
      if (trimWsp(s) === '') return out;
      let first = true;
      while (trimWsp(s) !== '') {
        const h = head.exec(s);
        if (!h || (first && /^[\t\n\f\r ]*,/.test(s))) return [];
        first = false;
        s = s.slice(h[0].length);
        const args = [];
        for (;;) {
          const m = num.exec(s);
          if (!m) break;
          args.push(Number(m[1]));
          s = s.slice(m[0].length);
          if (m[0].endsWith(',') && !num.test(s)) return [];
        }
        const close = /^[\t\n\f\r ]*\)/.exec(s);
        if (!close) return [];
        s = s.slice(close[0].length);
        const [type, counts] = TRANSFORM_NAMES[h[1]];
        if (!counts.includes(args.length)) return [];
        out.push(transformValue(type, args));
      }
      return out;
    }
    function transformString(v) {
      const m = v.m;
      switch (v.type) {
        case 2: return `translate(${fmt(m[4])} ${fmt(m[5])})`;
        case 3: return `scale(${fmt(m[0])} ${fmt(m[3])})`;
        case 4: return v.cx || v.cy ? `rotate(${fmt(v.angle)} ${fmt(v.cx)} ${fmt(v.cy)})` : `rotate(${fmt(v.angle)})`;
        case 5: return `skewX(${fmt(v.angle)})`;
        case 6: return `skewY(${fmt(v.angle)})`;
        default: return `matrix(${fmt(m[0])} ${fmt(m[1])} ${fmt(m[2])} ${fmt(m[3])} ${fmt(m[4])} ${fmt(m[5])})`;
      }
    }
    // A DOMMatrix whose a..f are the transform's: changing it makes the transform a matrix.
    function liveMatrix(s) {
      const mat = new DOMMatrix();
      const arr = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
      const write = a => {
        if (s.ro || (s.list && s.list.ro)) throw readOnlyError();
        const v = { type: 1, m: [a[0], a[1], a[4], a[5], a[12], a[13]].map(x => Math.fround(+x)), angle: 0, cx: 0, cy: 0 };
        itemSet(s, v);
      };
      const proxy = new Proxy(arr, { set(t, p, v) { t[p] = v; write(t); return true; } });
      Object.defineProperty(mat, '_m', {
        get() {
          const m = itemValue(s).m;
          arr[0] = m[0]; arr[1] = m[1]; arr[4] = m[2]; arr[5] = m[3]; arr[12] = m[4]; arr[13] = m[5];
          return proxy;
        },
        set(a) { write(Array.from(a)); },
        configurable: true,
      });
      return mat;
    }
    class SVGTransform {
      constructor(token) { illegal(token); }
      get type() { return itemValue(slot(this)).type; }
      get angle() { return itemValue(slot(this)).angle; }
      get matrix() { const s = slot(this); return s.matrix || (s.matrix = liveMatrix(s)); }
      setMatrix(init = {}) {
        const s = slot(this);
        const m = DOMMatrix.fromMatrix(init);
        if (!m.is2D) throw new TypeError('The matrix is not 2D.');
        itemSet(s, { type: 1, m: [m.a, m.b, m.c, m.d, m.e, m.f].map(Math.fround), angle: 0, cx: 0, cy: 0 });
      }
      setTranslate(tx, ty) { needArgs(arguments, 2, 'setTranslate'); itemSet(slot(this), transformValue(2, [toFloat(tx), toFloat(ty)])); }
      setScale(sx, sy) { needArgs(arguments, 2, 'setScale'); itemSet(slot(this), transformValue(3, [toFloat(sx), toFloat(sy)])); }
      setRotate(angle, cx, cy) { needArgs(arguments, 3, 'setRotate'); itemSet(slot(this), transformValue(4, [toFloat(angle), toFloat(cx), toFloat(cy)])); }
      setSkewX(angle) { needArgs(arguments, 1, 'setSkewX'); itemSet(slot(this), transformValue(5, [toFloat(angle)])); }
      setSkewY(angle) { needArgs(arguments, 1, 'setSkewY'); itemSet(slot(this), transformValue(6, [toFloat(angle)])); }
    }
    iface('SVGTransform', SVGTransform, TRANSFORM_CONSTS);
    function newTransform(v, s = {}) { const o = new SVGTransform(KEY); slots.set(o, Object.assign({ own: v }, s)); return o; }
    function transformFromMatrix(init) {
      const m = DOMMatrix.fromMatrix(init || {});
      return newTransform({ type: 1, m: [m.a, m.b, m.c, m.d, m.e, m.f].map(Math.fround), angle: 0, cx: 0, cy: 0 });
    }
    const transformListKind = {
      itemName: 'SVGTransform',
      parse: parseTransforms,
      serialize: values => values.map(transformString).join(' '),
      value: x => itemValue(slots.get(x)),
      make: (v, l) => newTransform(Object.assign({}, v, { m: v.m.slice() }), { list: l }),
      check: x => x instanceof SVGTransform,
      attach(x, l) { slots.get(x).list = l; return x; },
    };
    const SVGTransformList = listClass('SVGTransformList', transformListKind);
    Object.assign(SVGTransformList.prototype, {
      createSVGTransformFromMatrix(matrix = {}) { return transformFromMatrix(matrix); },
      consolidate() {
        const l = slot(this);
        if (l.ro) throw readOnlyError();
        syncList(l);
        if (!l.items.length) return null;
        const m = consolidated(l.items.map(i => itemValue(slots.get(i)).m));
        for (const i of l.items) detachItem(i);
        const item = newTransform({ type: 1, m: m.map(Math.fround), angle: 0, cx: 0, cy: 0 }, { list: l });
        l.items = [item];
        commitList(l);
        return item;
      },
    });
    const mul = (a, b) => [a[0] * b[0] + a[2] * b[1], a[1] * b[0] + a[3] * b[1], a[0] * b[2] + a[2] * b[3], a[1] * b[2] + a[3] * b[3],
      a[0] * b[4] + a[2] * b[5] + a[4], a[1] * b[4] + a[3] * b[5] + a[5]];
    const consolidated = ms => ms.reduce((acc, m) => mul(acc, m), [1, 0, 0, 1, 0, 0]);
    for (const k of ['createSVGTransformFromMatrix', 'consolidate']) Object.defineProperty(SVGTransformList.prototype, k, { enumerable: true });

    function animatedList(name, ListC, kind) {
      class A {
        constructor(token) { illegal(token); }
        get baseVal() { const s = slot(this); return s.base || (s.base = makeList(ListC, Object.assign({ el: s.el, attr: s.attr, kind, dir: s.dir }))); }
        get animVal() { const s = slot(this); return s.anim || (s.anim = makeList(ListC, Object.assign({ el: s.el, attr: s.attr, kind, dir: s.dir, ro: true }))); }
      }
      return iface(name, A);
    }
    const SVGAnimatedNumberList = animatedList('SVGAnimatedNumberList', SVGNumberList, numberListKind);
    const SVGAnimatedLengthList = animatedList('SVGAnimatedLengthList', SVGLengthList, lengthListKind);
    const SVGAnimatedTransformList = animatedList('SVGAnimatedTransformList', SVGTransformList, transformListKind);

    class SVGUnitTypes { constructor(token) { illegal(token); } }
    iface('SVGUnitTypes', SVGUnitTypes, { SVG_UNIT_TYPE_UNKNOWN: 0, SVG_UNIT_TYPE_USERSPACEONUSE: 1, SVG_UNIT_TYPE_OBJECTBOUNDINGBOX: 2 });

    // ----- Reflection helpers for element prototypes -------------------------------------------
    // An element attribute getter: named "get <name>", and only for elements (WebIDL 3.7.6).
    const isElement = o => o !== null && typeof o === 'object' && Object.prototype.hasOwnProperty.call(o, '_id') && o._kind === 1;
    const def = (proto, name, get) => {
      const getter = { [name]() { if (!isElement(this)) throw new TypeError('Illegal invocation'); return get.call(this); } }[name];
      Object.defineProperty(getter, 'name', { value: 'get ' + name });
      Object.defineProperty(proto, name, { get: getter, enumerable: true, configurable: true });
    };
    const NON_NEGATIVE = new Set(['width', 'height', 'r', 'rx', 'ry']);
    function lengths(proto, list) {
      for (const [prop, attr, dir, initial] of list) {
        const nonNeg = NON_NEGATIVE.has(attr);
        def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedLength, { el: this, attr, dir, initial: initial || '0', nonNeg })); });
      }
    }
    function numbers(proto, list) {
      for (const [prop, attr, initial, pair] of list) {
        def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedNumber, { el: this, attr, type: 'number', initial: initial || 0, pair })); });
      }
    }
    function integers(proto, list) {
      for (const [prop, attr, initial, pair] of list) {
        def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedInteger, { el: this, attr, type: 'integer', initial: initial || 0, pair })); });
      }
    }
    function strings(proto, list) {
      for (const [prop, attr] of list) {
        def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedString, { el: this, attr, type: 'string' })); });
      }
    }
    // keywords: index 0 is unused (UNKNOWN).
    function enums(proto, list) {
      for (const [prop, attr, keywords, initial] of list) {
        def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedEnumeration, { el: this, attr, type: 'enum', keywords, initial })); });
      }
    }
    function transformList(proto, prop, attr) {
      def(proto, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedTransformList, { el: this, attr })); });
    }
    function fitToViewBox(proto) {
      def(proto, 'viewBox', function () { return cached(this, 'viewBox', () => newSimple(SVGAnimatedRect, { el: this, attr: 'viewBox' })); });
      def(proto, 'preserveAspectRatio', function () { return cached(this, 'preserveAspectRatio', () => newSimple(SVGAnimatedPreserveAspectRatio, { el: this })); });
    }
    const uriReference = proto => strings(proto, [['href', 'href']]);
    const UNITS = ['', 'userSpaceOnUse', 'objectBoundingBox'];
    const xywh = (initial = ['0', '0', '0', '0']) => [['x', 'x', 'x', initial[0]], ['y', 'y', 'y', initial[1]], ['width', 'width', 'x', initial[2]], ['height', 'height', 'y', initial[3]]];

    // ----- Element interfaces ------------------------------------------------------------------
    const classes = {};
    const protos = Object.create(null);
    function element(name, Base, tags, consts) {
      // Elements are made by the parser and createElementNS, never by the constructor.
      const C = { [name]: class extends Base { constructor() { throw new TypeError('Illegal constructor'); } } }[name];
      iface(name, C, consts);
      classes[name] = C;
      for (const t of tags || []) protos[t] = C.prototype;
      return C;
    }
    def(SVGElement.prototype, 'className', function () { return cached(this, 'className', () => newSimple(SVGAnimatedString, { el: this, attr: 'class', type: 'string' })); });
    def(SVGElement.prototype, 'ownerSVGElement', function () { return ownerSvg(this); });
    def(SVGElement.prototype, 'viewportElement', function () { return ownerSvg(this); });

    const SVGGraphicsElement = element('SVGGraphicsElement', SVGElement);
    transformList(SVGGraphicsElement.prototype, 'transform', 'transform');
    for (const [prop, kind] of [['requiredExtensions', stringListKind], ['systemLanguage', commaStringListKind]]) {
      def(SVGGraphicsElement.prototype, prop, function () { return cached(this, prop, () => makeList(SVGStringList, { el: this, attr: prop, kind })); });
    }
    Object.assign(SVGGraphicsElement.prototype, {
      getBBox(options) { return bboxRect(bbox(this, options || {})); },
      getCTM() { return toDOMMatrix(ctm(this, false)); },
      getScreenCTM() { const m = ctm(this, true); return m ? toDOMMatrix(m) : null; },
    });
    const SVGGeometryElement = element('SVGGeometryElement', SVGGraphicsElement);
    numbers(SVGGeometryElement.prototype, [['pathLength', 'pathLength', 0]]);
    Object.assign(SVGGeometryElement.prototype, {
      isPointInFill(point = {}) { const p = pointInit(point); return pointInFill(this, p.x, p.y); },
      isPointInStroke(point = {}) { const p = pointInit(point); return pointInStroke(this, p.x, p.y); },
      getTotalLength() { return Math.fround(pathOf(this).length()); },
      getPointAtLength(distance) {
        needArgs(arguments, 1, 'getPointAtLength');
        const d = toFloat(distance);
        const path = pathOf(this);
        const p = path.pointAt(d);
        return new DOMPoint(Math.fround(p[0]), Math.fround(p[1]));
      },
    });
    function pointInit(p) {
      if (p !== null && typeof p !== 'object' && typeof p !== 'function') throw new TypeError("parameter 1 is not of type 'DOMPointInit'.");
      const n = (v, d) => { if (v === undefined) return d; const x = Number(v); return x; };
      return { x: n(p && p.x, 0), y: n(p && p.y, 0) };
    }

    const SVGSVGElement = element('SVGSVGElement', SVGGraphicsElement, ['svg']);
    lengths(SVGSVGElement.prototype, xywh(['0', '0', '100%', '100%']));
    fitToViewBox(SVGSVGElement.prototype);
    Object.assign(SVGSVGElement.prototype, {
      createSVGNumber() { return newNumber(0); },
      createSVGLength() { return newLength({ own: { num: 0, unit: '' } }); },
      createSVGAngle() { return newAngle({ own: { num: 0, unit: '' } }); },
      createSVGPoint() { return attachPoint(new DOMPoint(0, 0), {}); },
      createSVGMatrix() { return new DOMMatrix(); },
      createSVGRect() { let v = [0, 0, 0, 0]; return liveRect(() => v, n => { v = n; }); },
      createSVGTransform() { return newTransform(transformValue(1, [1, 0, 0, 1, 0, 0])); },
      createSVGTransformFromMatrix(matrix = {}) { return transformFromMatrix(matrix); },
      getElementById(id) {
        needArgs(arguments, 1, 'getElementById');
        id = String(id);
        const walk = n => {
          for (let c = n.firstElementChild; c; c = c.nextElementSibling) {
            if (c.getAttribute('id') === id) return c;
            const r = walk(c);
            if (r) return r;
          }
          return null;
        };
        return walk(this);
      },
      suspendRedraw() { return 1; },
      unsuspendRedraw() {},
      unsuspendRedrawAll() {},
      forceRedraw() {},
      deselectAll() { const sel = global.getSelection && global.getSelection(); if (sel) sel.removeAllRanges(); },
      getIntersectionList(rect, referenceElement) { needArgs(arguments, 2, 'getIntersectionList'); return hitList(this, rect, referenceElement, false); },
      getEnclosureList(rect, referenceElement) { needArgs(arguments, 2, 'getEnclosureList'); return hitList(this, rect, referenceElement, true); },
      checkIntersection(element, rect) { needArgs(arguments, 2, 'checkIntersection'); return checkHit(this, element, rect, false); },
      checkEnclosure(element, rect) { needArgs(arguments, 2, 'checkEnclosure'); return checkHit(this, element, rect, true); },
      pauseAnimations() { smilPause(this); },
      unpauseAnimations() { smilUnpause(this); },
      animationsPaused() { return smilIsPaused(this); },
      getCurrentTime() { return smilGetCurrentTime(this); },
      setCurrentTime(seconds) { needArgs(arguments, 1, 'setCurrentTime'); toFloat(seconds); smilSetCurrentTime(this, Number(seconds)); },
    });
    {
      const scales = new WeakMap(), translates = new WeakMap();
      Object.defineProperty(SVGSVGElement.prototype, 'currentScale', {
        // Only an outermost <svg> has a current scale (SVG 2 §5.10.1).
        get() { return !ownerSvg(this) && scales.has(this) ? scales.get(this) : 1; },
        set(v) { const n = toFloat(v); if (!ownerSvg(this)) scales.set(this, n); },
        enumerable: true, configurable: true,
      });
      def(SVGSVGElement.prototype, 'currentTranslate', function () {
        let p = translates.get(this);
        // Read-only on an <svg> that is not outermost.
        const svg = this;
        if (!p) translates.set(this, p = attachPoint(new DOMPoint(0, 0), { get ro() { return !!ownerSvg(svg); }, reflected: true }));
        return p;
      });
    }
    element('SVGGElement', SVGGraphicsElement, ['g']);
    element('SVGDefsElement', SVGGraphicsElement, ['defs']);
    element('SVGDescElement', SVGElement, ['desc']);
    element('SVGMetadataElement', SVGElement, ['metadata']);
    element('SVGTitleElement', SVGElement, ['title']);
    const SVGSymbolElement = element('SVGSymbolElement', SVGGraphicsElement, ['symbol']);
    fitToViewBox(SVGSymbolElement.prototype);
    const SVGUseElement = element('SVGUseElement', SVGGraphicsElement, ['use']);
    lengths(SVGUseElement.prototype, xywh());
    uriReference(SVGUseElement.prototype);
    def(SVGUseElement.prototype, 'instanceRoot', function () { return null; });
    def(SVGUseElement.prototype, 'animatedInstanceRoot', function () { return null; });
    element('SVGSwitchElement', SVGGraphicsElement, ['switch']);
    const reflectString = (proto, prop, attr) => Object.defineProperty(proto, prop, {
      get() { const v = this.getAttribute(attr); return v === null ? '' : v; },
      set(v) { this.setAttribute(attr, String(v)); },
      enumerable: true, configurable: true,
    });
    const SVGStyleElement = element('SVGStyleElement', SVGElement, ['style']);
    for (const a of ['type', 'media', 'title']) reflectString(SVGStyleElement.prototype, a, a);
    const SVGScriptElement = element('SVGScriptElement', SVGElement, ['script']);
    reflectString(SVGScriptElement.prototype, 'type', 'type');
    uriReference(SVGScriptElement.prototype);

    // Shapes (SVG 2 §10)
    const SVGPathElement = element('SVGPathElement', SVGGeometryElement, ['path']);
    // SVG Paths: SVGPathData (getPathData, setPathData) and getPathSegmentAtLength.
    Object.assign(SVGPathElement.prototype, {
      getPathData(settings = {}) {
        if (settings !== null && typeof settings !== 'object' && typeof settings !== 'function') throw new TypeError("parameter 1 is not of type 'SVGPathDataSettings'.");
        const segs = pathSegmentsOf(this);
        return (settings && settings.normalize ? normalizedSegments(segs) : segs).map(segmentObject);
      },
      setPathData(pathData) {
        needArgs(arguments, 1, 'setPathData');
        if (pathData == null || typeof pathData[Symbol.iterator] !== 'function' || typeof pathData === 'string') throw new TypeError("parameter 1 is not iterable.");
        const list = [];
        for (const seg of pathData) {
          if (seg === null || typeof seg !== 'object') throw new TypeError("The provided value is not of type 'SVGPathSegment'.");
          if (seg.type === undefined) throw new TypeError("Required member 'type' is undefined.");
          if (seg.values === undefined) throw new TypeError("Required member 'values' is undefined.");
          const type = String(seg.type);
          if (seg.values === null || typeof seg.values !== 'object' || typeof seg.values[Symbol.iterator] !== 'function') throw new TypeError("The provided value cannot be converted to a sequence.");
          const values = Array.from(seg.values, v => Math.fround(Number(v)));
          list.push({ type, values });
        }
        // Valid prefix: the first unknown type, wrong count or non-finite value ends the data.
        const ok = [];
        for (const seg of list) {
          const up = seg.type.length === 1 ? seg.type.toUpperCase() : '';
          if (!(up in PATH_ARGS) || seg.values.length !== PATH_ARGS[up] || !seg.values.every(Number.isFinite)) break;
          if (up === 'A' && !(seg.values[3] === 0 || seg.values[3] === 1) ) break;
          if (up === 'A' && !(seg.values[4] === 0 || seg.values[4] === 1)) break;
          if (!ok.length && up !== 'M') break;
          ok.push(seg);
        }
        if (!ok.length) { this.removeAttribute('d'); return; }
        this.setAttribute('d', ok.map(segString).join(' '));
      },
      getPathSegmentAtLength(distance) {
        needArgs(arguments, 1, 'getPathSegmentAtLength');
        const d = toFloat(distance);
        const path = buildPath(pathSegmentsOf(this));
        if (!path.drawn.length) return null;
        let acc = 0;
        for (const { seg, geom } of path.drawn) {
          acc += geom ? geom.length() : 0;
          if (d <= acc) return segmentObject(seg);
        }
        return segmentObject(path.drawn[path.drawn.length - 1].seg);
      },
    });
    const SVGRectElement = element('SVGRectElement', SVGGeometryElement, ['rect']);
    lengths(SVGRectElement.prototype, xywh().concat([['rx', 'rx', 'x'], ['ry', 'ry', 'y']]));
    const SVGCircleElement = element('SVGCircleElement', SVGGeometryElement, ['circle']);
    lengths(SVGCircleElement.prototype, [['cx', 'cx', 'x'], ['cy', 'cy', 'y'], ['r', 'r', 'other']]);
    const SVGEllipseElement = element('SVGEllipseElement', SVGGeometryElement, ['ellipse']);
    lengths(SVGEllipseElement.prototype, [['cx', 'cx', 'x'], ['cy', 'cy', 'y'], ['rx', 'rx', 'x'], ['ry', 'ry', 'y']]);
    const SVGLineElement = element('SVGLineElement', SVGGeometryElement, ['line']);
    lengths(SVGLineElement.prototype, [['x1', 'x1', 'x'], ['y1', 'y1', 'y'], ['x2', 'x2', 'x'], ['y2', 'y2', 'y']]);
    for (const [name, tag] of [['SVGPolylineElement', 'polyline'], ['SVGPolygonElement', 'polygon']]) {
      const C = element(name, SVGGeometryElement, [tag]);
      def(C.prototype, 'points', function () { return cached(this, 'points', () => makeList(SVGPointList, { el: this, attr: 'points', kind: pointListKind })); });
      def(C.prototype, 'animatedPoints', function () { return cached(this, 'animatedPoints', () => makeList(SVGPointList, { el: this, attr: 'points', kind: pointListKind, ro: true })); });
    }

    // Text (SVG 2 §11)
    const SVGTextContentElement = element('SVGTextContentElement', SVGGraphicsElement, [], { LENGTHADJUST_UNKNOWN: 0, LENGTHADJUST_SPACING: 1, LENGTHADJUST_SPACINGANDGLYPHS: 2 });
    lengths(SVGTextContentElement.prototype, [['textLength', 'textLength', 'x']]);
    enums(SVGTextContentElement.prototype, [['lengthAdjust', 'lengthAdjust', ['', 'spacing', 'spacingAndGlyphs'], 1]]);
    Object.assign(SVGTextContentElement.prototype, {
      getNumberOfChars() {
        const root = textRoot(this);
        if (root && connected(root)) {
          if (!displayed(this)) return 0;
          return charsOf(this).length;
        }
        return (this.textContent || '').length;
      },
      getComputedTextLength() {
        const chars = charsOf(this);
        let sum = 0;
        for (const ch of chars) if (ch.rendered) sum += ch.advance;
        return Math.fround(sum);
      },
      getSubStringLength(charnum, nchars) {
        needArgs(arguments, 2, 'getSubStringLength');
        const chars = charsOf(this), n = chars.length;
        const start = toULong(charnum), count = toULong(nchars);
        if (start >= n) throw indexError(start, n);
        const end = Math.min(start + count, n);
        let sum = 0;
        for (let i = start; i < end; i++) if (chars[i].rendered) sum += chars[i].advance;
        return Math.fround(sum);
      },
      getStartPositionOfChar(charnum) { return charMetric(this, charnum, 'start'); },
      getEndPositionOfChar(charnum) { return charMetric(this, charnum, 'end'); },
      getExtentOfChar(charnum) { return charMetric(this, charnum, 'extent'); },
      getRotationOfChar(charnum) { return charMetric(this, charnum, 'rotation'); },
      getCharNumAtPosition(point) { return charNumAt(this, point); },
      selectSubString(charnum, nchars) {
        needArgs(arguments, 2, 'selectSubString');
        return selectChars(this, charnum, nchars);
      },
    });
    const SVGTextPositioningElement = element('SVGTextPositioningElement', SVGTextContentElement);
    for (const [prop, dir] of [['x', 'x'], ['y', 'y'], ['dx', 'x'], ['dy', 'y']]) {
      def(SVGTextPositioningElement.prototype, prop, function () { return cached(this, prop, () => newSimple(SVGAnimatedLengthList, { el: this, attr: prop, dir })); });
    }
    def(SVGTextPositioningElement.prototype, 'rotate', function () { return cached(this, 'rotate', () => newSimple(SVGAnimatedNumberList, { el: this, attr: 'rotate' })); });
    element('SVGTextElement', SVGTextPositioningElement, ['text']);
    element('SVGTSpanElement', SVGTextPositioningElement, ['tspan']);
    const SVGTextPathElement = element('SVGTextPathElement', SVGTextContentElement, ['textPath'], {
      TEXTPATH_METHODTYPE_UNKNOWN: 0, TEXTPATH_METHODTYPE_ALIGN: 1, TEXTPATH_METHODTYPE_STRETCH: 2,
      TEXTPATH_SPACINGTYPE_UNKNOWN: 0, TEXTPATH_SPACINGTYPE_AUTO: 1, TEXTPATH_SPACINGTYPE_EXACT: 2,
      TEXTPATH_SIDETYPE_UNKNOWN: 0, TEXTPATH_SIDETYPE_LEFT: 1, TEXTPATH_SIDETYPE_RIGHT: 2 });
    lengths(SVGTextPathElement.prototype, [['startOffset', 'startOffset', 'x']]);
    enums(SVGTextPathElement.prototype, [['method', 'method', ['', 'align', 'stretch'], 1], ['spacing', 'spacing', ['', 'auto', 'exact'], 2], ['side', 'side', ['', 'left', 'right'], 1]]);
    uriReference(SVGTextPathElement.prototype);

    // Embedded content (SVG 2 §12)
    const SVGImageElement = element('SVGImageElement', SVGGraphicsElement, ['image']);
    lengths(SVGImageElement.prototype, xywh());
    def(SVGImageElement.prototype, 'preserveAspectRatio', function () { return cached(this, 'preserveAspectRatio', () => newSimple(SVGAnimatedPreserveAspectRatio, { el: this })); });
    uriReference(SVGImageElement.prototype);
    const corsAttr = proto => Object.defineProperty(proto, 'crossOrigin', {
      get() {
        const v = this.getAttribute('crossorigin');
        if (v === null) return null;
        return v.toLowerCase() === 'use-credentials' ? 'use-credentials' : 'anonymous';
      },
      set(v) { if (v === null) this.removeAttribute('crossorigin'); else this.setAttribute('crossorigin', String(v)); },
      enumerable: true, configurable: true,
    });
    corsAttr(SVGImageElement.prototype);
    const REFERRER_POLICIES = new Set([
      'no-referrer', 'no-referrer-when-downgrade', 'same-origin', 'origin',
      'strict-origin', 'origin-when-cross-origin', 'strict-origin-when-cross-origin', 'unsafe-url',
    ]);
    Object.defineProperty(SVGImageElement.prototype, 'referrerPolicy', {
      get() {
        const v = this.getAttribute('referrerpolicy');
        if (v === null) return '';
        const low = v.toLowerCase();
        return REFERRER_POLICIES.has(low) ? low : '';
      },
      set(v) { this.setAttribute('referrerpolicy', String(v)); },
      enumerable: true, configurable: true,
    });
    corsAttr(SVGScriptElement.prototype);
    const SVGForeignObjectElement = element('SVGForeignObjectElement', SVGGraphicsElement, ['foreignObject']);
    lengths(SVGForeignObjectElement.prototype, xywh());

    // Painting (SVG 2 §13, §14)
    const SVGMarkerElement = element('SVGMarkerElement', SVGElement, ['marker'], {
      SVG_MARKERUNITS_UNKNOWN: 0, SVG_MARKERUNITS_USERSPACEONUSE: 1, SVG_MARKERUNITS_STROKEWIDTH: 2,
      SVG_MARKER_ORIENT_UNKNOWN: 0, SVG_MARKER_ORIENT_AUTO: 1, SVG_MARKER_ORIENT_ANGLE: 2, SVG_MARKER_ORIENT_AUTO_START_REVERSE: 3 });
    lengths(SVGMarkerElement.prototype, [['refX', 'refX', 'x'], ['refY', 'refY', 'y'], ['markerWidth', 'markerWidth', 'x', '3'], ['markerHeight', 'markerHeight', 'y', '3']]);
    enums(SVGMarkerElement.prototype, [['markerUnits', 'markerUnits', ['', 'userSpaceOnUse', 'strokeWidth'], 2]]);
    fitToViewBox(SVGMarkerElement.prototype);
    def(SVGMarkerElement.prototype, 'orientType', function () {
      return cached(this, 'orientType', () => newSimple(SVGAnimatedEnumeration, {
        el: this, attr: 'orient', type: 'enum', keywords: ['', 'auto', '', 'auto-start-reverse'], initial: 2,
        get: raw => raw === 'auto' ? 1 : raw === 'auto-start-reverse' ? 3 : 2,
        set: v => {
          if (v === 1) this.setAttribute('orient', 'auto');
          else if (v === 3) this.setAttribute('orient', 'auto-start-reverse');
          else this.setAttribute('orient', angleString(orientAngle(this) || { num: 0, unit: '' }));
        },
      }));
    });
    def(SVGMarkerElement.prototype, 'orientAngle', function () { return cached(this, 'orientAngle', () => newSimple(SVGAnimatedAngle, { el: this })); });
    reflectString(SVGMarkerElement.prototype, 'orient', 'orient');
    Object.assign(SVGMarkerElement.prototype, {
      setOrientToAuto() { this.setAttribute('orient', 'auto'); },
      setOrientToAngle(angle) {
        needArgs(arguments, 1, 'setOrientToAngle');
        if (!(angle instanceof SVGAngle)) throw new TypeError("parameter 1 is not of type 'SVGAngle'.");
        this.setAttribute('orient', angle.valueAsString);
      },
    });
    const SVGGradientElement = element('SVGGradientElement', SVGElement, [], { SVG_SPREADMETHOD_UNKNOWN: 0, SVG_SPREADMETHOD_PAD: 1, SVG_SPREADMETHOD_REFLECT: 2, SVG_SPREADMETHOD_REPEAT: 3 });
    enums(SVGGradientElement.prototype, [['gradientUnits', 'gradientUnits', UNITS, 2], ['spreadMethod', 'spreadMethod', ['', 'pad', 'reflect', 'repeat'], 1]]);
    transformList(SVGGradientElement.prototype, 'gradientTransform', 'gradientTransform');
    uriReference(SVGGradientElement.prototype);
    const SVGLinearGradientElement = element('SVGLinearGradientElement', SVGGradientElement, ['linearGradient']);
    lengths(SVGLinearGradientElement.prototype, [['x1', 'x1', 'x', '0%'], ['y1', 'y1', 'y', '0%'], ['x2', 'x2', 'x', '100%'], ['y2', 'y2', 'y', '0%']]);
    const SVGRadialGradientElement = element('SVGRadialGradientElement', SVGGradientElement, ['radialGradient']);
    lengths(SVGRadialGradientElement.prototype, [['cx', 'cx', 'x', '50%'], ['cy', 'cy', 'y', '50%'], ['r', 'r', 'other', '50%'],
      ['fx', 'fx', 'x', '50%'], ['fy', 'fy', 'y', '50%'], ['fr', 'fr', 'other', '0%']]);
    const SVGStopElement = element('SVGStopElement', SVGElement, ['stop']);
    numbers(SVGStopElement.prototype, [['offset', 'offset', 0]]);
    // The offset may be a percentage.
    def(SVGStopElement.prototype, 'offset', function () {
      return cached(this, 'offset', () => {
        const s = { el: this, attr: 'offset', type: 'number', initial: 0 };
        const o = newSimple(SVGAnimatedNumber, s);
        return o;
      });
    });
    const SVGPatternElement = element('SVGPatternElement', SVGElement, ['pattern']);
    enums(SVGPatternElement.prototype, [['patternUnits', 'patternUnits', UNITS, 2], ['patternContentUnits', 'patternContentUnits', UNITS, 1]]);
    transformList(SVGPatternElement.prototype, 'patternTransform', 'patternTransform');
    lengths(SVGPatternElement.prototype, xywh());
    fitToViewBox(SVGPatternElement.prototype);
    uriReference(SVGPatternElement.prototype);

    // Linking (SVG 2 §16)
    const SVGAElement = element('SVGAElement', SVGGraphicsElement, ['a']);
    strings(SVGAElement.prototype, [['target', 'target']]);
    uriReference(SVGAElement.prototype);
    for (const a of ['download', 'ping', 'rel', 'hreflang', 'type']) reflectString(SVGAElement.prototype, a, a);
    def(SVGAElement.prototype, 'relList', function () { return cached(this, 'relList', () => new DOMTokenList(this, 'rel')); });
    const SVGViewElement = element('SVGViewElement', SVGElement, ['view']);
    fitToViewBox(SVGViewElement.prototype);

    // CSS Masking 1
    const SVGClipPathElement = element('SVGClipPathElement', SVGElement, ['clipPath']);
    enums(SVGClipPathElement.prototype, [['clipPathUnits', 'clipPathUnits', UNITS, 1]]);
    transformList(SVGClipPathElement.prototype, 'transform', 'transform');
    const SVGMaskElement = element('SVGMaskElement', SVGElement, ['mask']);
    enums(SVGMaskElement.prototype, [['maskUnits', 'maskUnits', UNITS, 2], ['maskContentUnits', 'maskContentUnits', UNITS, 1]]);
    lengths(SVGMaskElement.prototype, xywh(['-10%', '-10%', '120%', '120%']));

    // Filter Effects 1
    const SVGFilterElement = element('SVGFilterElement', SVGElement, ['filter']);
    enums(SVGFilterElement.prototype, [['filterUnits', 'filterUnits', UNITS, 2], ['primitiveUnits', 'primitiveUnits', UNITS, 1]]);
    lengths(SVGFilterElement.prototype, xywh(['-10%', '-10%', '120%', '120%']));
    uriReference(SVGFilterElement.prototype);
    const primitive = (name, tags, consts) => {
      const C = element(name, SVGElement, tags, consts);
      lengths(C.prototype, xywh(['0%', '0%', '100%', '100%']));
      strings(C.prototype, [['result', 'result']]);
      return C.prototype;
    };
    const EDGE = { SVG_EDGEMODE_UNKNOWN: 0, SVG_EDGEMODE_DUPLICATE: 1, SVG_EDGEMODE_WRAP: 2, SVG_EDGEMODE_NONE: 3 };
    const EDGE_KEYS = ['', 'duplicate', 'wrap', 'none'];
    const BLEND = ['', 'normal', 'multiply', 'screen', 'darken', 'lighten', 'overlay', 'color-dodge', 'color-burn', 'hard-light', 'soft-light',
      'difference', 'exclusion', 'hue', 'saturation', 'color', 'luminosity'];
    const blendConsts = {};
    BLEND.forEach((k, i) => { blendConsts['SVG_FEBLEND_MODE_' + (i ? k.toUpperCase().replace('-', '_') : 'UNKNOWN')] = i; });
    let p = primitive('SVGFEBlendElement', ['feBlend'], blendConsts);
    strings(p, [['in1', 'in'], ['in2', 'in2']]);
    enums(p, [['mode', 'mode', BLEND, 1]]);
    p = primitive('SVGFEColorMatrixElement', ['feColorMatrix'], { SVG_FECOLORMATRIX_TYPE_UNKNOWN: 0, SVG_FECOLORMATRIX_TYPE_MATRIX: 1, SVG_FECOLORMATRIX_TYPE_SATURATE: 2,
      SVG_FECOLORMATRIX_TYPE_HUEROTATE: 3, SVG_FECOLORMATRIX_TYPE_LUMINANCETOALPHA: 4 });
    strings(p, [['in1', 'in']]);
    enums(p, [['type', 'type', ['', 'matrix', 'saturate', 'hueRotate', 'luminanceToAlpha'], 1]]);
    def(p, 'values', function () { return cached(this, 'values', () => newSimple(SVGAnimatedNumberList, { el: this, attr: 'values' })); });
    p = primitive('SVGFEComponentTransferElement', ['feComponentTransfer']);
    strings(p, [['in1', 'in']]);
    const SVGComponentTransferFunctionElement = element('SVGComponentTransferFunctionElement', SVGElement, [], {
      SVG_FECOMPONENTTRANSFER_TYPE_UNKNOWN: 0, SVG_FECOMPONENTTRANSFER_TYPE_IDENTITY: 1, SVG_FECOMPONENTTRANSFER_TYPE_TABLE: 2,
      SVG_FECOMPONENTTRANSFER_TYPE_DISCRETE: 3, SVG_FECOMPONENTTRANSFER_TYPE_LINEAR: 4, SVG_FECOMPONENTTRANSFER_TYPE_GAMMA: 5 });
    p = SVGComponentTransferFunctionElement.prototype;
    enums(p, [['type', 'type', ['', 'identity', 'table', 'discrete', 'linear', 'gamma'], 1]]);
    def(p, 'tableValues', function () { return cached(this, 'tableValues', () => newSimple(SVGAnimatedNumberList, { el: this, attr: 'tableValues' })); });
    numbers(p, [['slope', 'slope', 1], ['intercept', 'intercept', 0], ['amplitude', 'amplitude', 1], ['exponent', 'exponent', 1], ['offset', 'offset', 0]]);
    for (const c of 'RGBA') element('SVGFEFunc' + c + 'Element', SVGComponentTransferFunctionElement, ['feFunc' + c]);
    p = primitive('SVGFECompositeElement', ['feComposite'], { SVG_FECOMPOSITE_OPERATOR_UNKNOWN: 0, SVG_FECOMPOSITE_OPERATOR_OVER: 1, SVG_FECOMPOSITE_OPERATOR_IN: 2,
      SVG_FECOMPOSITE_OPERATOR_OUT: 3, SVG_FECOMPOSITE_OPERATOR_ATOP: 4, SVG_FECOMPOSITE_OPERATOR_XOR: 5, SVG_FECOMPOSITE_OPERATOR_ARITHMETIC: 6, SVG_FECOMPOSITE_OPERATOR_LIGHTER: 7 });
    strings(p, [['in1', 'in'], ['in2', 'in2']]);
    enums(p, [['operator', 'operator', ['', 'over', 'in', 'out', 'atop', 'xor', 'arithmetic', 'lighter'], 1]]);
    numbers(p, [['k1', 'k1'], ['k2', 'k2'], ['k3', 'k3'], ['k4', 'k4']]);
    p = primitive('SVGFEConvolveMatrixElement', ['feConvolveMatrix'], EDGE);
    strings(p, [['in1', 'in']]);
    integers(p, [['orderX', 'order', 3, 0], ['orderY', 'order', 3, 1], ['targetX', 'targetX', 0], ['targetY', 'targetY', 0]]);
    def(p, 'kernelMatrix', function () { return cached(this, 'kernelMatrix', () => newSimple(SVGAnimatedNumberList, { el: this, attr: 'kernelMatrix' })); });
    numbers(p, [['divisor', 'divisor', 1], ['bias', 'bias', 0], ['kernelUnitLengthX', 'kernelUnitLength', 0, 0], ['kernelUnitLengthY', 'kernelUnitLength', 0, 1]]);
    enums(p, [['edgeMode', 'edgeMode', EDGE_KEYS, 1]]);
    def(p, 'preserveAlpha', function () { return cached(this, 'preserveAlpha', () => newSimple(SVGAnimatedBoolean, { el: this, attr: 'preserveAlpha', type: 'boolean' })); });
    p = primitive('SVGFEDiffuseLightingElement', ['feDiffuseLighting']);
    strings(p, [['in1', 'in']]);
    numbers(p, [['surfaceScale', 'surfaceScale', 1], ['diffuseConstant', 'diffuseConstant', 1], ['kernelUnitLengthX', 'kernelUnitLength', 0, 0], ['kernelUnitLengthY', 'kernelUnitLength', 0, 1]]);
    p = element('SVGFEDistantLightElement', SVGElement, ['feDistantLight']).prototype;
    numbers(p, [['azimuth', 'azimuth'], ['elevation', 'elevation']]);
    p = element('SVGFEPointLightElement', SVGElement, ['fePointLight']).prototype;
    numbers(p, [['x', 'x'], ['y', 'y'], ['z', 'z']]);
    p = element('SVGFESpotLightElement', SVGElement, ['feSpotLight']).prototype;
    numbers(p, [['x', 'x'], ['y', 'y'], ['z', 'z'], ['pointsAtX', 'pointsAtX'], ['pointsAtY', 'pointsAtY'], ['pointsAtZ', 'pointsAtZ'],
      ['specularExponent', 'specularExponent', 1], ['limitingConeAngle', 'limitingConeAngle']]);
    p = primitive('SVGFEDisplacementMapElement', ['feDisplacementMap'], { SVG_CHANNEL_UNKNOWN: 0, SVG_CHANNEL_R: 1, SVG_CHANNEL_G: 2, SVG_CHANNEL_B: 3, SVG_CHANNEL_A: 4 });
    strings(p, [['in1', 'in'], ['in2', 'in2']]);
    numbers(p, [['scale', 'scale']]);
    enums(p, [['xChannelSelector', 'xChannelSelector', ['', 'R', 'G', 'B', 'A'], 4], ['yChannelSelector', 'yChannelSelector', ['', 'R', 'G', 'B', 'A'], 4]]);
    const stdDeviation = {
      setStdDeviation(x, y) {
        needArgs(arguments, 2, 'setStdDeviation');
        this.setAttribute('stdDeviation', fmt(toFloat(x)) + ' ' + fmt(toFloat(y)));
      },
    };
    p = primitive('SVGFEDropShadowElement', ['feDropShadow']);
    strings(p, [['in1', 'in']]);
    numbers(p, [['dx', 'dx', 2], ['dy', 'dy', 2], ['stdDeviationX', 'stdDeviation', 2, 0], ['stdDeviationY', 'stdDeviation', 2, 1]]);
    Object.assign(p, stdDeviation);
    primitive('SVGFEFloodElement', ['feFlood']);
    p = primitive('SVGFEGaussianBlurElement', ['feGaussianBlur'], EDGE);
    strings(p, [['in1', 'in']]);
    numbers(p, [['stdDeviationX', 'stdDeviation', 0, 0], ['stdDeviationY', 'stdDeviation', 0, 1]]);
    enums(p, [['edgeMode', 'edgeMode', EDGE_KEYS, 3]]);
    Object.assign(p, stdDeviation);
    p = primitive('SVGFEImageElement', ['feImage']);
    def(p, 'preserveAspectRatio', function () { return cached(this, 'preserveAspectRatio', () => newSimple(SVGAnimatedPreserveAspectRatio, { el: this })); });
    strings(p, [['crossOrigin', 'crossorigin']]);
    uriReference(p);
    primitive('SVGFEMergeElement', ['feMerge']);
    p = element('SVGFEMergeNodeElement', SVGElement, ['feMergeNode']).prototype;
    strings(p, [['in1', 'in']]);
    p = primitive('SVGFEMorphologyElement', ['feMorphology'], { SVG_MORPHOLOGY_OPERATOR_UNKNOWN: 0, SVG_MORPHOLOGY_OPERATOR_ERODE: 1, SVG_MORPHOLOGY_OPERATOR_DILATE: 2 });
    strings(p, [['in1', 'in']]);
    enums(p, [['operator', 'operator', ['', 'erode', 'dilate'], 1]]);
    numbers(p, [['radiusX', 'radius', 0, 0], ['radiusY', 'radius', 0, 1]]);
    p = primitive('SVGFEOffsetElement', ['feOffset']);
    strings(p, [['in1', 'in']]);
    numbers(p, [['dx', 'dx'], ['dy', 'dy']]);
    p = primitive('SVGFESpecularLightingElement', ['feSpecularLighting']);
    strings(p, [['in1', 'in']]);
    numbers(p, [['surfaceScale', 'surfaceScale', 1], ['specularConstant', 'specularConstant', 1], ['specularExponent', 'specularExponent', 1],
      ['kernelUnitLengthX', 'kernelUnitLength', 0, 0], ['kernelUnitLengthY', 'kernelUnitLength', 0, 1]]);
    p = primitive('SVGFETileElement', ['feTile']);
    strings(p, [['in1', 'in']]);
    p = primitive('SVGFETurbulenceElement', ['feTurbulence'], { SVG_TURBULENCE_TYPE_UNKNOWN: 0, SVG_TURBULENCE_TYPE_FRACTALNOISE: 1, SVG_TURBULENCE_TYPE_TURBULENCE: 2,
      SVG_STITCHTYPE_UNKNOWN: 0, SVG_STITCHTYPE_STITCH: 1, SVG_STITCHTYPE_NOSTITCH: 2 });
    numbers(p, [['baseFrequencyX', 'baseFrequency', 0, 0], ['baseFrequencyY', 'baseFrequency', 0, 1], ['seed', 'seed']]);
    integers(p, [['numOctaves', 'numOctaves', 1]]);
    enums(p, [['stitchTiles', 'stitchTiles', ['', 'stitch', 'noStitch'], 2], ['type', 'type', ['', 'fractalNoise', 'turbulence'], 2]]);

    // SVG Animations (SMIL 3.0 / SVG 2)
    const SVGAnimationElement = element('SVGAnimationElement', SVGElement);
    def(SVGAnimationElement.prototype, 'targetElement', function () {
      const href = getAttr(this, 'href');
      if (href && href[0] === '#') return this.ownerDocument ? this.ownerDocument.getElementById(href.slice(1)) : null;
      return this.parentElement;
    });
    for (const k of ['requiredExtensions', 'systemLanguage']) Object.defineProperty(SVGAnimationElement.prototype, k, Object.getOwnPropertyDescriptor(SVGGraphicsElement.prototype, k));
    Object.assign(SVGAnimationElement.prototype, {
      getStartTime() { return smilGetStartTime(this); },
      getCurrentTime() { return smilGetCurrentTime(this); },
      getSimpleDuration() { return smilGetSimpleDuration(this); },
      beginElement() { smilBeginElementAt(this, 0); },
      beginElementAt(offset) { needArgs(arguments, 1, 'beginElementAt'); smilBeginElementAt(this, toFloat(offset)); },
      endElement() { smilEndElementAt(this, 0); },
      endElementAt(offset) { needArgs(arguments, 1, 'endElementAt'); smilEndElementAt(this, toFloat(offset)); },
      dispatchEvent(ev) {
        if (ev && (ev.type === 'beginEvent' || ev.type === 'endEvent' || ev.type === 'repeatEvent')) {
          const propName = ev.type === 'beginEvent' ? 'onbegin' : ev.type === 'endEvent' ? 'onend' : 'onrepeat';
          const m = smilOnHandlers.get(this);
          if (!m || !m.has(ev.type)) {
            const attrVal = this.getAttribute(propName);
            if (attrVal != null) {
              try { new Function('evt', attrVal).call(this, ev); } catch (e) {}
            }
          }
        }
        return SVGElement.prototype.dispatchEvent.call(this, ev);
      },
    });
    const smilOnHandlers = new WeakMap();
    for (const [propName, evName] of [['onbegin', 'beginEvent'], ['onend', 'endEvent'], ['onrepeat', 'repeatEvent']]) {
      Object.defineProperty(SVGAnimationElement.prototype, propName, {
        get() {
          const m = smilOnHandlers.get(this);
          if (m && m.has(evName)) return m.get(evName).fn;
          const attrVal = this.getAttribute(propName);
          if (attrVal != null) {
            try { return new Function('evt', attrVal); } catch (e) { return null; }
          }
          return null;
        },
        set(fn) {
          let m = smilOnHandlers.get(this);
          if (!m) smilOnHandlers.set(this, m = new Map());
          const next = typeof fn === 'function' ? fn : null;
          let entry = m.get(evName);
          if (!entry) {
            const self = this;
            entry = {
              fn: next,
              listener(ev) { if (typeof entry.fn === 'function') entry.fn.call(self, ev); },
            };
            m.set(evName, entry);
            this.addEventListener(evName, entry.listener);
          } else {
            entry.fn = next;
          }
        },
        enumerable: true, configurable: true,
      });
    }
    element('SVGAnimateElement', SVGAnimationElement, ['animate']);
    element('SVGSetElement', SVGAnimationElement, ['set']);
    element('SVGAnimateMotionElement', SVGAnimationElement, ['animateMotion']);
    element('SVGAnimateTransformElement', SVGAnimationElement, ['animateTransform']);
    uriReference(element('SVGMPathElement', SVGElement, ['mpath']).prototype);
    // Method names are enumerable on interface prototypes.
    for (const C of Object.values(interfaces)) {
      for (const k of Object.getOwnPropertyNames(C.prototype)) {
        if (k === 'constructor') continue;
        const d = Object.getOwnPropertyDescriptor(C.prototype, k);
        if (!d.enumerable && d.configurable) { d.enumerable = true; Object.defineProperty(C.prototype, k, d); }
      }
    }

    // ----- Geometry ----------------------------------------------------------------------------
    // Segments: { kind: 'L', p0, p1 } | { kind: 'C', p0, p1, p2, p3 } | { kind: 'A', ... },
    // grouped in subpaths; a subpath of a lone moveto is a point.
    const GL_X = [-0.9602898564975363, -0.7966664774136267, -0.5255324099163290, -0.1834346424956498, 0.1834346424956498, 0.5255324099163290, 0.7966664774136267, 0.9602898564975363];
    const GL_W = [0.1012285362903763, 0.2223810344533745, 0.3137066458778873, 0.3626837833783620, 0.3626837833783620, 0.3137066458778873, 0.2223810344533745, 0.1012285362903763];
    function integrateCubic(p0x, p0y, p1x, p1y, p2x, p2y, p3x, p3y, a, b, n) {
      const h = (b - a) / n, half = h * 0.5;
      const ax = 3 * (p1x - p0x), ay = 3 * (p1y - p0y);
      const bx = 6 * (p2x - p1x), by = 6 * (p2y - p1y);
      const cx = 3 * (p3x - p2x), cy = 3 * (p3y - p2y);
      let sum = 0;
      for (let i = 0; i < n; i++) {
        const mid = a + (i + 0.5) * h;
        for (let k = 0; k < 8; k++) {
          const t = mid + GL_X[k] * half, u = 1 - t;
          const dx = u * u * ax + u * t * bx + t * t * cx;
          const dy = u * u * ay + u * t * by + t * t * cy;
          sum += GL_W[k] * Math.sqrt(dx * dx + dy * dy);
        }
      }
      return sum * half;
    }
    function integrateArc(t1, dt, rx, ry, cp, sp, a, b, n) {
      const h = (b - a) / n, half = h * 0.5, adt = Math.abs(dt);
      let sum = 0;
      for (let i = 0; i < n; i++) {
        const mid = a + (i + 0.5) * h;
        for (let k = 0; k < 8; k++) {
          const th = t1 + dt * (mid + GL_X[k] * half);
          const c = Math.cos(th), s = Math.sin(th);
          const dx = -rx * cp * s - ry * sp * c;
          const dy = -rx * sp * s + ry * cp * c;
          sum += GL_W[k] * Math.sqrt(dx * dx + dy * dy);
        }
      }
      return sum * half * adt;
    }
    class Segment {
      constructor(kind, data) { Object.assign(this, data); this.kind = kind; this._len = undefined; }
      point(t) {
        switch (this.kind) {
          case 'L': return [this.p0[0] + (this.p1[0] - this.p0[0]) * t, this.p0[1] + (this.p1[1] - this.p0[1]) * t];
          case 'C': {
            const u = 1 - t, a = u * u * u, b = 3 * u * u * t, c = 3 * u * t * t, d = t * t * t;
            return [a * this.p0[0] + b * this.p1[0] + c * this.p2[0] + d * this.p3[0], a * this.p0[1] + b * this.p1[1] + c * this.p2[1] + d * this.p3[1]];
          }
          case 'A': {
            const th = this.t1 + this.dt * t, c = Math.cos(th), s = Math.sin(th);
            return [this.cx + this.rx * this.cp * c - this.ry * this.sp * s, this.cy + this.rx * this.sp * c + this.ry * this.cp * s];
          }
        }
      }
      speed(t) {
        switch (this.kind) {
          case 'L': return Math.hypot(this.p1[0] - this.p0[0], this.p1[1] - this.p0[1]);
          case 'C': {
            const u = 1 - t;
            const dx = 3 * u * u * (this.p1[0] - this.p0[0]) + 6 * u * t * (this.p2[0] - this.p1[0]) + 3 * t * t * (this.p3[0] - this.p2[0]);
            const dy = 3 * u * u * (this.p1[1] - this.p0[1]) + 6 * u * t * (this.p2[1] - this.p1[1]) + 3 * t * t * (this.p3[1] - this.p2[1]);
            return Math.sqrt(dx * dx + dy * dy);
          }
          case 'A': {
            const th = this.t1 + this.dt * t, c = Math.cos(th), s = Math.sin(th);
            const dx = -this.rx * this.cp * s - this.ry * this.sp * c;
            const dy = -this.rx * this.sp * s + this.ry * this.cp * c;
            return Math.abs(this.dt) * Math.sqrt(dx * dx + dy * dy);
          }
        }
      }
      lengthBetween(a, b, n) {
        if (a === b) return 0;
        if (this.kind === 'L') return this.speed(0) * (b - a);
        if (this.kind === 'C') return integrateCubic(this.p0[0], this.p0[1], this.p1[0], this.p1[1], this.p2[0], this.p2[1], this.p3[0], this.p3[1], a, b, n);
        return integrateArc(this.t1, this.dt, this.rx, this.ry, this.cp, this.sp, a, b, n);
      }
      lengthTo(t) {
        if (t <= 0) return 0;
        if (this.kind === 'L') return this.speed(0) * t;
        return this.lengthBetween(0, t, 4);
      }
      length() { if (this._len === undefined) this._len = this.lengthTo(1); return this._len; }
      // The parameter at a distance along the segment (Newton-Raphson with bracketed bisection fallback).
      paramAt(d) {
        const total = this.length();
        if (this.kind === 'L') return total ? d / total : 0;
        if (d <= 0 || total <= 0) return 0;
        if (d >= total) return 1;
        let lo = 0, hi = 1, t = d / total;
        let curT = 0, curLen = 0;
        for (let i = 0; i < 16; i++) {
          const pieces = Math.abs(t - curT) > 0.25 ? 2 : 1;
          curLen += t >= curT ? this.lengthBetween(curT, t, pieces) : -this.lengthBetween(t, curT, pieces);
          curT = t;
          const err = curLen - d;
          if (Math.abs(err) <= 1e-7 * total + 1e-9) return t;
          if (err < 0) lo = t; else hi = t;
          const sp = this.speed(t);
          const next = sp > 1e-9 ? t - err / sp : (lo + hi) * 0.5;
          t = (next > lo && next < hi) ? next : (lo + hi) * 0.5;
          if (hi - lo <= 1e-12) return t;
        }
        return (lo + hi) * 0.5;
      }
      // The parameters where x or y has an extremum.
      extrema() {
        const out = [];
        if (this.kind === 'C') {
          for (let k = 0; k < 2; k++) {
            const a = -this.p0[k] + 3 * this.p1[k] - 3 * this.p2[k] + this.p3[k];
            const b = 2 * (this.p0[k] - 2 * this.p1[k] + this.p2[k]);
            const c = this.p1[k] - this.p0[k];
            if (Math.abs(a) < 1e-12) { if (Math.abs(b) > 1e-12) out.push(-c / b); continue; }
            const disc = b * b - 4 * a * c;
            if (disc < 0) continue;
            const r = Math.sqrt(disc);
            out.push((-b + r) / (2 * a), (-b - r) / (2 * a));
          }
        } else if (this.kind === 'A') {
          const angles = [Math.atan2(-this.ry * this.sp, this.rx * this.cp), Math.atan2(this.ry * this.cp, this.rx * this.sp)];
          for (const base of angles) {
            for (let k = -4; k <= 4; k++) {
              const th = base + k * Math.PI;
              const t = (th - this.t1) / this.dt;
              out.push(t);
            }
          }
        }
        return out.filter(t => t > 0 && t < 1);
      }
      // As cubic curves (for transformed bounding boxes).
      cubics() {
        if (this.kind === 'L') return [[this.p0, this.p0, this.p1, this.p1]];
        if (this.kind === 'C') return [[this.p0, this.p1, this.p2, this.p3]];
        const n = Math.max(1, Math.ceil(Math.abs(this.dt) / (Math.PI / 2) - 1e-9));
        const out = [], step = this.dt / n, k = 4 / 3 * Math.tan(step / 4);
        for (let i = 0; i < n; i++) {
          const a = this.t1 + step * i, b = a + step;
          const pa = this.point(i / n), pb = this.point((i + 1) / n);
          const da = [-this.rx * this.cp * Math.sin(a) - this.ry * this.sp * Math.cos(a), -this.rx * this.sp * Math.sin(a) + this.ry * this.cp * Math.cos(a)];
          const db = [-this.rx * this.cp * Math.sin(b) - this.ry * this.sp * Math.cos(b), -this.rx * this.sp * Math.sin(b) + this.ry * this.cp * Math.cos(b)];
          out.push([pa, [pa[0] + k * da[0], pa[1] + k * da[1]], [pb[0] - k * db[0], pb[1] - k * db[1]], pb]);
        }
        return out;
      }
    }
    // An elliptical arc from its endpoint parameters (SVG 2 Appendix B.2.4).
    function arcSegment(p0, rx, ry, angle, large, sweep, p1) {
      if (p0[0] === p1[0] && p0[1] === p1[1]) return null;
      rx = Math.abs(rx); ry = Math.abs(ry);
      if (!rx || !ry) return new Segment('L', { p0, p1 });
      const phi = rad(angle % 360), cp = Math.cos(phi), sp = Math.sin(phi);
      const dx = (p0[0] - p1[0]) / 2, dy = (p0[1] - p1[1]) / 2;
      const x1 = cp * dx + sp * dy, y1 = -sp * dx + cp * dy;
      const lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
      if (lambda > 1) { const s = Math.sqrt(lambda); rx *= s; ry *= s; }
      if (!Number.isFinite(Math.fround(rx)) || !Number.isFinite(Math.fround(ry))) return new Segment('L', { p0, p1 });
      const num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
      const den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
      let co = den > 0 ? Math.sqrt(Math.max(0, num / den)) : 0;
      if (large === sweep) co = -co;
      const cx1 = co * rx * y1 / ry, cy1 = -co * ry * x1 / rx;
      const cx = cp * cx1 - sp * cy1 + (p0[0] + p1[0]) / 2, cy = sp * cx1 + cp * cy1 + (p0[1] + p1[1]) / 2;
      if (!Number.isFinite(cx) || !Number.isFinite(cy)) return new Segment('L', { p0, p1 });
      const ang = (ux, uy, vx, vy) => Math.atan2(ux * vy - uy * vx, ux * vx + uy * vy);
      const t1 = ang(1, 0, (x1 - cx1) / rx, (y1 - cy1) / ry);
      let dt = ang((x1 - cx1) / rx, (y1 - cy1) / ry, (-x1 - cx1) / rx, (-y1 - cy1) / ry);
      if (!sweep && dt > 0) dt -= 2 * Math.PI;
      else if (sweep && dt < 0) dt += 2 * Math.PI;
      const seg = new Segment('A', { p0, p1, cx, cy, rx, ry, cp, sp, t1, dt });
      return seg;
    }
    class Path {
      constructor() { this.subpaths = []; }
      move(p) { this.subpaths.push({ start: p, segs: [] }); }
      add(seg) { if (seg) this.subpaths[this.subpaths.length - 1].segs.push(seg); }
      get empty() { return this.subpaths.length === 0; }
      segments() { return [].concat(...this.subpaths.map(s => s.segs)); }
      length() { let l = 0; for (const s of this.segments()) l += s.length(); return l; }
      pointAt(d) {
        if (this.empty) throw new DOMException('The element has no path.', 'InvalidStateError');
        const segs = this.segments();
        if (d < 0) d = 0;
        for (const s of segs) {
          const l = s.length();
          if (d <= l) return s.point(s.paramAt(d));
          d -= l;
        }
        if (!segs.length) return this.subpaths[0].start;
        const last = segs[segs.length - 1];
        return last.point(1);
      }
      // [x0, y0, x1, y1] after the transform m (or null for no geometry).
      bounds(m) {
        if (this.empty) return null;
        const b = [Infinity, Infinity, -Infinity, -Infinity];
        const add = p => {
          const x = m ? m[0] * p[0] + m[2] * p[1] + m[4] : p[0], y = m ? m[1] * p[0] + m[3] * p[1] + m[5] : p[1];
          if (x < b[0]) b[0] = x; if (y < b[1]) b[1] = y; if (x > b[2]) b[2] = x; if (y > b[3]) b[3] = y;
        };
        // Subpaths of a lone moveto count only when there is nothing else (then the last one).
        const drawn = this.subpaths.filter(sp => sp.segs.length);
        if (!drawn.length) { add(this.subpaths[this.subpaths.length - 1].start); return b; }
        for (const sp of drawn) {
          add(sp.start);
          for (const s of sp.segs) {
            if (!m || s.kind === 'L') {
              add(s.point(0)); add(s.point(1));
              for (const t of s.extrema()) add(s.point(t));
            } else {
              for (const c of s.cubics()) {
                const tc = c.map(p => [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]]);
                const cs = new Segment('C', { p0: tc[0], p1: tc[1], p2: tc[2], p3: tc[3] });
                for (const t of [0, 1].concat(cs.extrema())) { const q = cs.point(t); if (q[0] < b[0]) b[0] = q[0]; if (q[1] < b[1]) b[1] = q[1]; if (q[0] > b[2]) b[2] = q[0]; if (q[1] > b[3]) b[3] = q[1]; }
              }
            }
          }
        }
        return b;
      }
      // Closed polygons approximating each subpath (for hit testing).
      polygons() {
        if (this._polygons) return this._polygons;
        this._polygons = this.subpaths.map(sp => {
          const pts = [sp.start];
          for (const s of sp.segs) {
            const n = s.kind === 'L' ? 1 : 64;
            for (let i = 1; i <= n; i++) pts.push(s.point(i / n));
          }
          return { pts, closed: sp.closed };
        });
        return this._polygons;
      }
    }
    // Path data (SVG 2 §9.3.9) as written: [{ type, values }], up to the first error.
    const PATH_ARGS = { M: 2, L: 2, H: 1, V: 1, C: 6, S: 4, Q: 4, T: 2, A: 7, Z: 0 };
    function parsePathSegments(d) {
      const out = [];
      if (d == null) return out;
      const s = String(d);
      let i = 0;
      const n = s.length;
      const isWsp = c => c === ' ' || c === '\t' || c === '\n' || c === '\r' || c === '\f';
      const skipWsp = () => { while (i < n && isWsp(s[i])) i++; };
      const skipCommaWsp = () => { skipWsp(); if (s[i] === ',') { i++; skipWsp(); } };
      const NUM = /[+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?/y;
      const number = () => {
        NUM.lastIndex = i;
        const m = NUM.exec(s);
        if (!m) return null;
        // SVG 2 §9.3.9: trailing decimal point with no fractional digits (e.g. "23.") is a parse error.
        if (!m[0].includes('.') && !/[eE]/.test(m[0]) && s[i + m[0].length] === '.' && !/\d/.test(s[i + m[0].length + 1] || '')) return null;
        i += m[0].length;
        return Number(m[0]);
      };
      const flag = () => (s[i] === '0' || s[i] === '1') ? (s[i++] === '1' ? 1 : 0) : null;
      skipWsp();
      if (i < n && s[i] !== 'M' && s[i] !== 'm') return out;
      while (i < n) {
        skipWsp();
        if (i >= n) break;
        const cmd = s[i];
        const upper = cmd.toUpperCase();
        if (!(upper in PATH_ARGS)) break;
        i++;
        if (upper === 'Z') { out.push({ type: cmd, values: [] }); continue; }
        let type = cmd, first = true, failed = false;
        for (;;) {
          skipWsp();
          const save = i, args = [];
          for (let k = 0; k < PATH_ARGS[upper]; k++) {
            if (k > 0) skipCommaWsp();
            const v = upper === 'A' && (k === 3 || k === 4) ? flag() : number();
            if (v === null) break;
            args.push(v);
          }
          if (args.length < PATH_ARGS[upper]) {
            if (first || args.length > 0) failed = true;
            else i = save;
            break;
          }
          out.push({ type, values: args });
          // Coordinates after a moveto are implicit linetos.
          if (upper === 'M') type = cmd === 'M' ? 'L' : 'l';
          first = false;
          const before = i;
          skipCommaWsp();
          if (i >= n || /[A-Za-z]/.test(s[i])) break;
          if (s[before] === ',' && i > before && !/[0-9+\-.]/.test(s[i])) { failed = true; break; }
        }
        if (failed) break;
      }
      return out;
    }
    // Segments with absolute coordinates: { type, values, from, to, ctrl } (Q and T keep their control point).
    function absoluteSegments(segs) {
      const out = [];
      let cur = [0, 0], start = [0, 0], lastC = null, lastQ = null;
      segs.forEach((seg, index) => {
        const up = seg.type.toUpperCase(), rel = seg.type !== up && index > 0, v = seg.values;
        const p = (x, y) => rel ? [cur[0] + x, cur[1] + y] : [x, y];
        const from = cur;
        let a = null;
        switch (up) {
          case 'M': cur = p(v[0], v[1]); start = cur; a = { type: 'M', to: cur }; lastC = lastQ = null; break;
          case 'L': cur = p(v[0], v[1]); a = { type: 'L', to: cur }; lastC = lastQ = null; break;
          case 'H': cur = [rel ? cur[0] + v[0] : v[0], cur[1]]; a = { type: 'L', to: cur }; lastC = lastQ = null; break;
          case 'V': cur = [cur[0], rel ? cur[1] + v[0] : v[0]]; a = { type: 'L', to: cur }; lastC = lastQ = null; break;
          case 'C': { const c1 = p(v[0], v[1]), c2 = p(v[2], v[3]); cur = p(v[4], v[5]); a = { type: 'C', c1, c2, to: cur }; lastC = c2; lastQ = null; break; }
          case 'S': { const c1 = lastC ? [2 * cur[0] - lastC[0], 2 * cur[1] - lastC[1]] : cur; const c2 = p(v[0], v[1]); cur = p(v[2], v[3]); a = { type: 'C', c1, c2, to: cur }; lastC = c2; lastQ = null; break; }
          case 'Q': case 'T': {
            const q = up === 'Q' ? p(v[0], v[1]) : lastQ ? [2 * cur[0] - lastQ[0], 2 * cur[1] - lastQ[1]] : cur;
            cur = up === 'Q' ? p(v[2], v[3]) : p(v[0], v[1]);
            a = { type: 'C', c1: [from[0] + 2 / 3 * (q[0] - from[0]), from[1] + 2 / 3 * (q[1] - from[1])], c2: [cur[0] + 2 / 3 * (q[0] - cur[0]), cur[1] + 2 / 3 * (q[1] - cur[1])], to: cur };
            lastQ = q; lastC = null;
            break;
          }
          case 'A': cur = p(v[5], v[6]); a = { type: 'A', rx: v[0], ry: v[1], angle: v[2], large: !!v[3], sweep: !!v[4], to: cur }; lastC = lastQ = null; break;
          case 'Z': cur = start; a = { type: 'Z', to: start }; lastC = lastQ = null; break;
        }
        a.from = from;
        a.seg = seg;
        out.push(a);
      });
      return out;
    }
    // The geometry: a Path, and for each segment as written the geometric segment it drew.
    function buildPath(segs) {
      const path = new Path();
      const drawn = [];
      for (const a of absoluteSegments(segs)) {
        let g = null;
        switch (a.type) {
          case 'M': path.move(a.to); break;
          case 'L': g = new Segment('L', { p0: a.from, p1: a.to }); break;
          case 'C': g = new Segment('C', { p0: a.from, p1: a.c1, p2: a.c2, p3: a.to }); break;
          case 'A': g = arcSegment(a.from, a.rx, a.ry, a.angle, a.large, a.sweep, a.to); break;
          case 'Z': g = new Segment('L', { p0: a.from, p1: a.to }); path.subpaths[path.subpaths.length - 1].closed = true; break;
        }
        if (g) path.add(g);
        drawn.push({ seg: a.seg, geom: g });
      }
      path.drawn = drawn;
      return path;
    }
    function parsePathData(d) { return buildPath(parsePathSegments(d)); }
    // SVG Paths §5 normalization: absolute M, L, C and Z only.
    function normalizedSegments(segs) {
      const out = [];
      for (const a of absoluteSegments(segs)) {
        switch (a.type) {
          case 'M': case 'L': out.push({ type: a.type, values: a.to.slice() }); break;
          case 'C': out.push({ type: 'C', values: [...a.c1, ...a.c2, ...a.to] }); break;
          case 'Z': out.push({ type: 'Z', values: [] }); break;
          case 'A': {
            const g = arcSegment(a.from, a.rx, a.ry, a.angle, a.large, a.sweep, a.to);
            if (!g) break;
            if (g.kind === 'L') { out.push({ type: 'L', values: a.to.slice() }); break; }
            for (const c of g.cubics()) out.push({ type: 'C', values: [...c[1], ...c[2], ...c[3]] });
            break;
          }
        }
      }
      return out;
    }
    function pathSegmentsOf(el) {
      // The d attribute (not the d property: SVG Paths §5.1).
      return parsePathSegments(el.getAttribute('d'));
    }
    const segString = seg => (seg.type === 'z' ? 'Z' : seg.type) + (seg.values.length ? ' ' + seg.values.map(v => String(Math.fround(v) === v ? v : Math.fround(v))).join(' ') : '');
    function segmentObject(seg) { return { type: seg.type, values: seg.values.slice() }; }

    let noSmilFast = false;
    function lengthOf(el, attr, dir) {
      const anim = noSmilFast ? undefined : smilSampleAttr(el, attr, 'length', { el, attr, dir, initial: '0', nonNeg: NON_NEGATIVE.has(attr) });
      if (anim !== undefined) return anim ? lengthToUser(anim, el, dir) : null;
      const raw = el.getAttribute(attr);
      if (raw === null) return null;
      const len = raw.length;
      if (len > 0) {
        const c0 = raw.charCodeAt(0);
        const last = raw.charCodeAt(len - 1);
        if (last >= 48 && last <= 57 && ((c0 >= 48 && c0 <= 57) || c0 === 45 || c0 === 43 || c0 === 46)) {
          const n = +raw;
          if (Number.isFinite(n) && !(c0 === 48 && len > 1 && ((raw.charCodeAt(1) | 32) === 120 || (raw.charCodeAt(1) | 32) === 98 || (raw.charCodeAt(1) | 32) === 111))) {
            return Math.fround(n);
          }
        }
      }
      const v = parseLength(raw);
      return v ? lengthToUser(v, el, dir) : null;
    }
    // The element's geometry as a path (SVG 2 §10 "equivalent path").
    const shapePathCache = new WeakMap();
    function pathOf(el) {
      const localName = el.localName;
      let cacheVer = -1;
      if (localName !== 'path' && domVersion) {
        const svg = outermostSvg(el);
        if (!svg || collectAnims(svg).length === 0) {
          cacheVer = domVersion();
          const c = shapePathCache.get(el);
          if (c && c.ver === cacheVer) return c.path;
        }
      }
      const path = new Path();
      const L = (attr, dir) => { const v = lengthOf(el, attr, dir); return v === null ? 0 : v; };
      const line = (a, b) => path.add(new Segment('L', { p0: a, p1: b }));
      const arc = (a, rx, ry, b) => path.add(arcSegment(a, rx, ry, 0, false, true, b));
      switch (localName) {
        case 'path': {
          const animD = smilSampleAttr(el, 'd', 'path', {});
          if (animD !== undefined) return parsePathData(animD);
          const dAttr = el.getAttribute('d');
          const stAttr = el.getAttribute('style');
          const ver = treeVersion ? treeVersion() : -1;
          const cached = el._pathCache;
          if (cached && cached.ver === ver && cached.d === dAttr && cached.st === stAttr) {
            return cached.path;
          }
          // The `d` property (SVG 2 §9.3.2) wins over the attribute.
          let parsed;
          const mayHaveCssD = (stAttr && /(?:^|;)\s*d\s*:/i.test(stAttr)) || (hasCssD ? hasCssD() : true);
          const css = (mayHaveCssD && connected(el)) ? style(el, 'd') : '';
          const m = /^path\(\s*(["'])([^]*)\1\s*\)$/.exec(css || '');
          if (m) parsed = parsePathData(m[2]);
          else {
            const ms = stAttr && /(?:^|;)\s*d\s*:\s*path\(\s*(["'])([^]*?)\1\s*\)/i.exec(stAttr);
            parsed = ms ? parsePathData(ms[2]) : parsePathData(dAttr);
          }
          if (!m) el._pathCache = { ver, d: dAttr, st: stAttr, path: parsed };
          return parsed;
        }
        case 'rect': {
          const x = L('x', 'x'), y = L('y', 'y'), w = L('width', 'x'), h = L('height', 'y');
          if (!(w > 0 && h > 0)) return path;
          let rx = lengthOf(el, 'rx', 'x'), ry = lengthOf(el, 'ry', 'y');
          if (rx === null || rx < 0) rx = ry !== null && ry >= 0 ? ry : 0;
          if (ry === null || ry < 0) ry = rx;
          rx = Math.min(rx, w / 2); ry = Math.min(ry, h / 2);
          path.move([x + rx, y]);
          line([x + rx, y], [x + w - rx, y]);
          if (rx && ry) arc([x + w - rx, y], rx, ry, [x + w, y + ry]);
          line([x + w, y + ry], [x + w, y + h - ry]);
          if (rx && ry) arc([x + w, y + h - ry], rx, ry, [x + w - rx, y + h]);
          line([x + w - rx, y + h], [x + rx, y + h]);
          if (rx && ry) arc([x + rx, y + h], rx, ry, [x, y + h - ry]);
          line([x, y + h - ry], [x, y + ry]);
          if (rx && ry) arc([x, y + ry], rx, ry, [x + rx, y]);
          path.subpaths[0].closed = true;
          break;
        }
        case 'circle': case 'ellipse': {
          const cx = L('cx', 'x'), cy = L('cy', 'y');
          let rx, ry;
          if (el.localName === 'circle') rx = ry = L('r', 'other');
          else {
            rx = lengthOf(el, 'rx', 'x'); ry = lengthOf(el, 'ry', 'y');
            if (rx !== null && rx < 0) rx = null;
            if (ry !== null && ry < 0) ry = null;
            if (rx === null) rx = ry; if (ry === null) ry = rx;
            rx = rx || 0; ry = ry || 0;
          }
          if (!(rx > 0 && ry > 0)) break;
          path.move([cx + rx, cy]);
          arc([cx + rx, cy], rx, ry, [cx, cy + ry]);
          arc([cx, cy + ry], rx, ry, [cx - rx, cy]);
          arc([cx - rx, cy], rx, ry, [cx, cy - ry]);
          arc([cx, cy - ry], rx, ry, [cx + rx, cy]);
          path.subpaths[0].closed = true;
          break;
        }
        case 'line': {
          const a = [L('x1', 'x'), L('y1', 'y')], b = [L('x2', 'x'), L('y2', 'y')];
          path.move(a); line(a, b);
          break;
        }
        case 'polyline': case 'polygon': {
          const pts = parsePoints(el.getAttribute('points') || '');
          if (!pts.length) break;
          path.move(pts[0]);
          for (let i = 1; i < pts.length; i++) line(pts[i - 1], pts[i]);
          if (el.localName === 'polygon') { line(pts[pts.length - 1], pts[0]); path.subpaths[0].closed = true; }
          break;
        }
      }
      if (cacheVer >= 0) shapePathCache.set(el, { ver: cacheVer, path });
      return path;
    }
    function windingAt(polys, x, y) {
      let wind = 0, crossings = 0;
      for (const { pts } of polys) {
        for (let i = 0; i < pts.length; i++) {
          const a = pts[i], b = pts[(i + 1) % pts.length];
          if ((a[1] <= y) !== (b[1] <= y)) {
            const xi = a[0] + (y - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
            if (xi > x) { crossings++; wind += b[1] > a[1] ? 1 : -1; }
          }
        }
      }
      return { wind, crossings };
    }
    function onOutline(polys, x, y) {
      for (const { pts } of polys) {
        for (let i = 0; i < pts.length; i++) {
          const a = pts[i], b = pts[(i + 1) % pts.length];
          if (distToSegment(x, y, a, b) < 1e-6) return true;
        }
      }
      return false;
    }
    let circleHitVer = -1;
    let circleHitCache = new WeakMap();
    function getCircleHitInfo(el) {
      const ver = domVersion ? domVersion() : -1;
      if (ver >= 0) {
        if (ver !== circleHitVer) { circleHitVer = ver; circleHitCache = new WeakMap(); }
        const hit = circleHitCache.get(el);
        if (hit !== undefined) return hit;
      }
      const r = lengthOf(el, 'r', 'other');
      if (!(r > 0)) {
        const info = { empty: true };
        if (ver >= 0) circleHitCache.set(el, info);
        return info;
      }
      const cx = lengthOf(el, 'cx', 'x');
      const cy = lengthOf(el, 'cy', 'y');
      const nonScaling = prop(el, 'vector-effect') === 'non-scaling-stroke';
      const rawDash = prop(el, 'stroke-dasharray');
      const dashed = !!(rawDash && rawDash !== 'none');
      const hw = strokeWidth(el) / 2;
      const info = { empty: false, cx, cy, r, r2: r * r, nonScaling, dashed, hw };
      if (ver >= 0) circleHitCache.set(el, info);
      return info;
    }
    let ellipseHitVer = -1;
    let ellipseHitCache = new WeakMap();
    function getEllipseHitInfo(el) {
      const ver = domVersion ? domVersion() : -1;
      if (ver >= 0) {
        if (ver !== ellipseHitVer) { ellipseHitVer = ver; ellipseHitCache = new WeakMap(); }
        const hit = ellipseHitCache.get(el);
        if (hit !== undefined) return hit;
      }
      const rxRaw = lengthOf(el, 'rx', 'x');
      const ryRaw = lengthOf(el, 'ry', 'y');
      const rx = rxRaw === null ? ryRaw : rxRaw;
      const ry = ryRaw === null ? rxRaw : ryRaw;
      if (!(rx > 0) || !(ry > 0)) {
        const info = { empty: true };
        if (ver >= 0) ellipseHitCache.set(el, info);
        return info;
      }
      const cx = lengthOf(el, 'cx', 'x');
      const cy = lengthOf(el, 'cy', 'y');
      const info = { empty: false, cx, cy, invRx: 1 / rx, invRy: 1 / ry };
      if (ver >= 0) ellipseHitCache.set(el, info);
      return info;
    }
    let rectHitVer = -1;
    let rectHitCache = new WeakMap();
    function getRectHitInfo(el) {
      const ver = domVersion ? domVersion() : -1;
      if (ver >= 0) {
        if (ver !== rectHitVer) { rectHitVer = ver; rectHitCache = new WeakMap(); }
        const hit = rectHitCache.get(el);
        if (hit !== undefined) return hit;
      }
      const w = lengthOf(el, 'width', 'x');
      const h = lengthOf(el, 'height', 'y');
      if (!(w > 0) || !(h > 0)) {
        const info = { empty: true };
        if (ver >= 0) rectHitCache.set(el, info);
        return info;
      }
      const rxRaw = lengthOf(el, 'rx', 'x');
      const ryRaw = lengthOf(el, 'ry', 'y');
      const rounded = (rxRaw > 0) || (ryRaw > 0);
      const x = lengthOf(el, 'x', 'x');
      const y = lengthOf(el, 'y', 'y');
      const nonScaling = prop(el, 'vector-effect') === 'non-scaling-stroke';
      const rawDash = prop(el, 'stroke-dasharray');
      const dashed = !!(rawDash && rawDash !== 'none');
      const join = prop(el, 'stroke-linejoin') || 'miter';
      const hw = strokeWidth(el) / 2;
      const info = { empty: false, rounded, x0: x, y0: y, x1: x + w, y1: y + h, nonScaling, dashed, join, hw };
      if (ver >= 0) rectHitCache.set(el, info);
      return info;
    }
    let shapeHitCacheVer = -1;
    let shapeHitCache = new WeakMap();
    function getShapeHitInfo(el) {
      let ver = -1;
      if (domVersion) {
        ver = domVersion();
        if (ver !== shapeHitCacheVer) {
          shapeHitCacheVer = ver;
          shapeHitCache = new WeakMap();
        } else {
          const hit = shapeHitCache.get(el);
          if (hit !== undefined) return hit;
        }
      }
      const path = pathOf(el);
      if (path.empty) {
        const res = { empty: true };
        if (ver >= 0) shapeHitCache.set(el, res);
        return res;
      }
      const polys = path.polygons();
      let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
      for (const { pts } of polys) {
        for (let i = 0; i < pts.length; i++) {
          const px = pts[i][0], py = pts[i][1];
          if (px < minX) minX = px;
          if (px > maxX) maxX = px;
          if (py < minY) minY = py;
          if (py > maxY) maxY = py;
        }
      }
      const res = {
        empty: false,
        path,
        polys,
        evenodd: prop(el, 'fill-rule') === 'evenodd',
        minX, minY, maxX, maxY,
        strokeReady: false,
      };
      if (ver >= 0) shapeHitCache.set(el, res);
      return res;
    }
    function pointInFill(el, x, y) {
      if (!Number.isFinite(x) || !Number.isFinite(y)) return false;
      if (el.localName === 'circle') {
        const c = getCircleHitInfo(el);
        if (c.empty) return false;
        const dx = x - c.cx, dy = y - c.cy;
        return dx * dx + dy * dy <= c.r2 + 1e-6;
      }
      if (el.localName === 'ellipse') {
        const e = getEllipseHitInfo(el);
        if (e.empty) return false;
        const dx = (x - e.cx) * e.invRx, dy = (y - e.cy) * e.invRy;
        return dx * dx + dy * dy <= 1 + 1e-6;
      }
      if (el.localName === 'rect') {
        const r = getRectHitInfo(el);
        if (r.empty) return false;
        if (!r.rounded) return x >= r.x0 - 1e-6 && x <= r.x1 + 1e-6 && y >= r.y0 - 1e-6 && y <= r.y1 + 1e-6;
      }
      const sh = getShapeHitInfo(el);
      if (sh.empty) return false;
      if (x < sh.minX - 1e-6 || x > sh.maxX + 1e-6 || y < sh.minY - 1e-6 || y > sh.maxY + 1e-6) return false;
      const polys = sh.polys;
      if (onOutline(polys, x, y)) return true;
      const { wind, crossings } = windingAt(polys, x, y);
      return sh.evenodd ? crossings % 2 === 1 : wind !== 0;
    }
    function distToSegment(x, y, a, b) {
      const dx = b[0] - a[0], dy = b[1] - a[1], l2 = dx * dx + dy * dy;
      let t = l2 ? ((x - a[0]) * dx + (y - a[1]) * dy) / l2 : 0;
      t = Math.max(0, Math.min(1, t));
      return Math.hypot(x - (a[0] + t * dx), y - (a[1] + t * dy));
    }
    function strokeWidth(el) {
      const v = prop(el, 'stroke-width');
      const l = parseLength(v);
      if (l) return Math.max(0, lengthToUser(l, el, 'other'));
      const n = parseFloat(v);
      return Number.isFinite(n) ? n : 1;
    }
    // The stroke's half width in user units (non-scaling-stroke: in screen units).
    function halfWidth(el) {
      let hw = strokeWidth(el) / 2;
      if (prop(el, 'vector-effect') === 'non-scaling-stroke') {
        const m = ctm(el, true);
        const scale = m ? Math.sqrt(Math.abs(m[0] * m[3] - m[1] * m[2])) : 1;
        if (scale > 0) hw /= scale;
      }
      return hw;
    }
    // The dash pattern in user units: [[start, end], ...] of each subpath's length, or null for solid.
    function dashIntervals(el, total) {
      const raw = prop(el, 'stroke-dasharray');
      if (!raw || raw === 'none') return null;
      const parts = splitList(raw, true).map(p => { const l = parseLength(p); return l ? lengthToUser(l, el, 'other') : NaN; });
      if (!parts.length || parts.some(v => !(v >= 0))) return null;
      let dashes = parts.length % 2 ? parts.concat(parts) : parts;
      const sum = dashes.reduce((a, b) => a + b, 0);
      if (!(sum > 0)) return null;
      const pl = parseNumber(el.getAttribute('pathLength'));
      const scale = pl > 0 && total > 0 ? total / pl : 1;
      dashes = dashes.map(d => d * scale);
      const period = sum * scale;
      let off = parseLength(prop(el, 'stroke-dashoffset'));
      off = off ? lengthToUser(off, el, 'other') * scale : 0;
      off = ((off % period) + period) % period;
      return { dashes, period, off };
    }
    function inDash(d, pos) {
      if (!d) return true;
      let p = ((pos + d.off) % d.period + d.period) % d.period;
      for (let i = 0; i < d.dashes.length; i++) {
        if (p < d.dashes[i] || (p === d.dashes[i] && i % 2 === 0)) return i % 2 === 0;
        p -= d.dashes[i];
      }
      return false;
    }
    // The subpaths flattened: points, distance along the subpath at each, and which are corners.
    function strokeOutline(path) {
      if (path._strokeOutline) return path._strokeOutline;
      path._strokeOutline = path.subpaths.map(sp => {
        const pts = [sp.start], dist = [0], corner = [true];
        let total = 0;
        for (const s of sp.segs) {
          const n = s.kind === 'L' ? 1 : 64;
          let prev = s.point(0);
          for (let i = 1; i <= n; i++) {
            const q = s.point(i / n);
            total += Math.hypot(q[0] - prev[0], q[1] - prev[1]);
            pts.push(q); dist.push(total); corner.push(i === n);
            prev = q;
          }
        }
        return { pts, dist, corner, closed: !!sp.closed, total };
      });
      return path._strokeOutline;
    }
    function pointInStroke(el, x, y, screenM) {
      if (!Number.isFinite(x) || !Number.isFinite(y)) return false;
      if (el.localName === 'circle') {
        const c = getCircleHitInfo(el);
        if (c.empty) return false;
        if (!c.nonScaling && !c.dashed) {
          if (!(c.hw > 0)) return false;
          const d = Math.hypot(x - c.cx, y - c.cy);
          return Math.abs(d - c.r) <= c.hw + 1e-6;
        }
      }
      if (el.localName === 'rect') {
        const r = getRectHitInfo(el);
        if (r.empty) return false;
        if (!r.rounded && !r.nonScaling && !r.dashed && r.join === 'miter') {
          if (!(r.hw > 0)) return false;
          const hw = r.hw + 1e-6;
          const inOuter = x >= r.x0 - hw && x <= r.x1 + hw && y >= r.y0 - hw && y <= r.y1 + hw;
          if (!inOuter) return false;
          const inInner = x > r.x0 + hw && x < r.x1 - hw && y > r.y0 + hw && y < r.y1 - hw;
          return !inInner;
        }
      }
      const sh = getShapeHitInfo(el);
      if (sh.empty) return false;
      if (!sh.strokeReady) {
        sh.nonScaling = prop(el, 'vector-effect') === 'non-scaling-stroke';
        sh.hw = strokeWidth(el) / 2;
        sh.cap = prop(el, 'stroke-linecap') || 'butt';
        sh.join = prop(el, 'stroke-linejoin') || 'miter';
        sh.limit = parseFloat(prop(el, 'stroke-miterlimit')) || 4;
        sh.outlines = strokeOutline(sh.path);
        sh.total = sh.outlines.reduce((a, o) => a + o.total, 0);
        sh.dash = dashIntervals(el, sh.total);
        sh.strokeReady = true;
      }
      const nonScaling = sh.nonScaling;
      let testX = x, testY = y, hw = sh.hw;
      let outlines = sh.outlines;
      if (!(hw > 0)) return false;
      if (nonScaling) {
        const m = screenM || ctm(el, true);
        if (m) {
          testX = m[0] * x + m[2] * y + m[4];
          testY = m[1] * x + m[3] * y + m[5];
          outlines = outlines.map(o => {
            const pts = o.pts.map(p => [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]]);
            const dist = [0];
            let total = 0;
            for (let i = 1; i < pts.length; i++) {
              total += Math.hypot(pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]);
              dist.push(total);
            }
            return { pts, dist, corner: o.corner, closed: o.closed, total };
          });
        }
      } else {
        const pad = hw * Math.max(1.5, sh.join === 'miter' ? sh.limit : 1.5) + 1e-4;
        if (x < sh.minX - pad || x > sh.maxX + pad || y < sh.minY - pad || y > sh.maxY + pad) return false;
      }
      const cap = sh.cap;
      const join = sh.join;
      const limit = sh.limit;
      const eps = 1e-6;
      const dash = nonScaling ? dashIntervals(el, outlines.reduce((a, o) => a + o.total, 0)) : sh.dash;
      for (const { pts, dist, corner, closed } of outlines) {
        const n = pts.length;
        if (n === 1 || dist[n - 1] === 0) {
          // A zero-length subpath: only round and square caps draw it.
          if (dash && !inDash(dash, 0)) continue;
          if (cap === 'round' && Math.hypot(testX - pts[0][0], testY - pts[0][1]) <= hw + eps) return true;
          if (cap === 'square' && Math.abs(testX - pts[0][0]) <= hw + eps && Math.abs(testY - pts[0][1]) <= hw + eps) return true;
          continue;
        }
        for (let i = 0; i + 1 < n; i++) {
          const a = pts[i], b = pts[i + 1];
          const dx = b[0] - a[0], dy = b[1] - a[1], len = Math.hypot(dx, dy);
          if (!len) continue;
          const ux = dx / len, uy = dy / len;
          const along = (testX - a[0]) * ux + (testY - a[1]) * uy, across = Math.abs(-(testX - a[0]) * uy + (testY - a[1]) * ux);
          if (across > hw + eps) continue;
          let lo = 0, hi = len;
          if (!dash && !closed && cap === 'square') { if (i === 0) lo = -hw; if (i === n - 2) hi = len + hw; }
          if (along < lo - eps || along > hi + eps) continue;
          if (dash && !inDash(dash, dist[i] + Math.max(0, Math.min(len, along)))) continue;
          return true;
        }
        // Caps and joins.
        for (let i = 0; i < n; i++) {
          if (dash && !inDash(dash, dist[i])) continue;
          const end = !closed && (i === 0 || i === n - 1);
          if (closed && i === n - 1) continue;
          const v = pts[i];
          const r = Math.hypot(testX - v[0], testY - v[1]);
          if (r > hw * Math.max(limit, 1.5) + eps) continue;
          if (end) {
            if (cap === 'round' && r <= hw + eps) return true;
            continue;
          }
          if (!corner[i] || join === 'round') { if (r <= hw + eps) return true; continue; }
          const prev = i > 0 ? pts[i - 1] : pts[n - 2], next = pts[i + 1];
          if (!prev || !next) continue;
          const d1 = [v[0] - prev[0], v[1] - prev[1]], d2 = [next[0] - v[0], next[1] - v[1]];
          const l1 = Math.hypot(d1[0], d1[1]), l2 = Math.hypot(d2[0], d2[1]);
          if (!l1 || !l2) continue;
          const u1 = [d1[0] / l1, d1[1] / l1], u2 = [d2[0] / l2, d2[1] / l2];
          const out = [u1[0] - u2[0], u1[1] - u2[1]];
          const ol = Math.hypot(out[0], out[1]);
          if (ol < 1e-12) continue;
          const side = (u, o) => { const nrm = [-u[1] * hw, u[0] * hw]; return nrm[0] * o[0] + nrm[1] * o[1] >= 0 ? [v[0] + nrm[0], v[1] + nrm[1]] : [v[0] - nrm[0], v[1] - nrm[1]]; };
          const c1 = side(u1, out), c2 = side(u2, out);
          if (inTriangle(testX, testY, v, c1, c2)) return true;
          if (join === 'bevel') continue;
          const cos = Math.max(-1, Math.min(1, -(u1[0] * u2[0] + u1[1] * u2[1])));
          const theta = Math.acos(cos);
          const ratio = 1 / Math.sin(theta / 2);
          if (!Number.isFinite(ratio) || ratio > limit + 1e-9) continue;
          const tip = [v[0] + out[0] / ol * hw * ratio, v[1] + out[1] / ol * hw * ratio];
          if (inTriangle(testX, testY, c1, tip, c2) || inTriangle(testX, testY, v, c1, tip) || inTriangle(testX, testY, v, tip, c2)) return true;
        }
      }
      return false;
    }
    function inTriangle(x, y, a, b, c) {
      const d1 = (x - b[0]) * (a[1] - b[1]) - (a[0] - b[0]) * (y - b[1]);
      const d2 = (x - c[0]) * (b[1] - c[1]) - (b[0] - c[0]) * (y - c[1]);
      const d3 = (x - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (y - a[1]);
      const neg = d1 < -1e-9 || d2 < -1e-9 || d3 < -1e-9, pos = d1 > 1e-9 || d2 > 1e-9 || d3 > 1e-9;
      return !(neg && pos);
    }
    // The stroke's bounds (approximate for curves): the outline's offsets, caps and miter tips.
    function strokeBounds(el, path, m) {
      const hw = halfWidth(el);
      if (!(hw > 0)) return null;
      const cap = prop(el, 'stroke-linecap') || 'butt';
      const join = prop(el, 'stroke-linejoin') || 'miter';
      const limit = parseFloat(prop(el, 'stroke-miterlimit')) || 4;
      let b = null;
      const add = p => { const q = m ? [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]] : p; b = union(b, [q[0], q[1], q[0], q[1]]); };
      for (const { pts, corner, closed, total } of strokeOutline(path)) {
        const n = pts.length;
        if (n === 1 || total === 0) {
          const v = pts[0];
          if (cap === 'round') { for (let k = 0; k < 32; k++) add([v[0] + hw * Math.cos(k * Math.PI / 16), v[1] + hw * Math.sin(k * Math.PI / 16)]); }
          else if (cap === 'square') { add([v[0] - hw, v[1] - hw]); add([v[0] + hw, v[1] + hw]); }
          continue;
        }
        for (let i = 0; i + 1 < n; i++) {
          const a = pts[i], c = pts[i + 1];
          const dx = c[0] - a[0], dy = c[1] - a[1], len = Math.hypot(dx, dy);
          if (!len) continue;
          const nx = -dy / len * hw, ny = dx / len * hw;
          for (const p of [a, c]) { add([p[0] + nx, p[1] + ny]); add([p[0] - nx, p[1] - ny]); }
          const ux = dx / len * hw, uy = dy / len * hw;
          if (!closed && i === 0 && cap !== 'butt') {
            if (cap === 'square') { add([a[0] - ux + nx, a[1] - uy + ny]); add([a[0] - ux - nx, a[1] - uy - ny]); }
            else for (let k = 0; k < 32; k++) add([a[0] + hw * Math.cos(k * Math.PI / 16), a[1] + hw * Math.sin(k * Math.PI / 16)]);
          }
          if (!closed && i === n - 2 && cap !== 'butt') {
            if (cap === 'square') { add([c[0] + ux + nx, c[1] + uy + ny]); add([c[0] + ux - nx, c[1] + uy - ny]); }
            else for (let k = 0; k < 32; k++) add([c[0] + hw * Math.cos(k * Math.PI / 16), c[1] + hw * Math.sin(k * Math.PI / 16)]);
          }
        }
        for (let i = 0; i < n; i++) {
          if (!corner[i] || (!closed && (i === 0 || i === n - 1)) || (closed && i === n - 1)) continue;
          const v = pts[i], prev = i > 0 ? pts[i - 1] : pts[n - 2], next = pts[i + 1];
          if (join === 'round') { for (let k = 0; k < 32; k++) add([v[0] + hw * Math.cos(k * Math.PI / 16), v[1] + hw * Math.sin(k * Math.PI / 16)]); continue; }
          if (join === 'bevel' || !prev || !next) continue;
          const d1 = [v[0] - prev[0], v[1] - prev[1]], d2 = [next[0] - v[0], next[1] - v[1]];
          const l1 = Math.hypot(d1[0], d1[1]), l2 = Math.hypot(d2[0], d2[1]);
          if (!l1 || !l2) continue;
          const u1 = [d1[0] / l1, d1[1] / l1], u2 = [d2[0] / l2, d2[1] / l2];
          const out = [u1[0] - u2[0], u1[1] - u2[1]], ol = Math.hypot(out[0], out[1]);
          if (ol < 1e-12) continue;
          const ratio = 1 / Math.sin(Math.acos(Math.max(-1, Math.min(1, -(u1[0] * u2[0] + u1[1] * u2[1])))) / 2);
          if (Number.isFinite(ratio) && ratio <= limit) add([v[0] + out[0] / ol * hw * ratio, v[1] + out[1] / ol * hw * ratio]);
        }
      }
      return b;
    }

    // ----- Transforms between coordinate systems ------------------------------------------------
    function parseIndividualTransforms(el) {
      let m = [1, 0, 0, 1, 0, 0];
      const tr = trimWsp(style(el, 'translate') || '');
      if (tr && tr !== 'none') {
        const parts = tr.split(/\s+/);
        const lx = parseLength(parts[0]);
        if (lx) {
          const tx = lengthToUser(lx, el, 'x');
          const ly = parts[1] ? parseLength(parts[1]) : null;
          const ty = ly ? lengthToUser(ly, el, 'y') : 0;
          m = mul(m, [1, 0, 0, 1, tx, ty]);
        }
      }
      const rot = trimWsp(style(el, 'rotate') || '');
      if (rot && rot !== 'none') {
        const parts = rot.split(/\s+/);
        const aStr = parts.length === 1 ? parts[0] : (parts.length === 2 && parts[0].toLowerCase() === 'z' ? parts[1] : null);
        const ang = aStr ? parseAngle(aStr) : null;
        if (ang) {
          const rad = ang.deg * Math.PI / 180;
          const c = Math.cos(rad), s = Math.sin(rad);
          m = mul(m, [c, s, -s, c, 0, 0]);
        }
      }
      const sc = trimWsp(style(el, 'scale') || '');
      if (sc && sc !== 'none') {
        const parts = sc.split(/\s+/);
        const parseS = p => p && p.endsWith('%') ? parseNumber(p.slice(0, -1)) / 100 : parseNumber(p);
        const sx = parseS(parts[0]);
        if (sx !== null && Number.isFinite(sx)) {
          const sy = parts[1] !== undefined ? parseS(parts[1]) : sx;
          m = mul(m, [sx, 0, 0, sy !== null && Number.isFinite(sy) ? sy : sx, 0, 0]);
        }
      }
      return m;
    }
    function ownTransform(el) {
      const tAttr = el.localName === 'linearGradient' || el.localName === 'radialGradient' ? 'gradientTransform' : el.localName === 'pattern' ? 'patternTransform' : 'transform';
      const animT = smilSampleAttr(el, tAttr, 'transformList', {});
      const t = animT !== undefined ? animT : el.getAttribute(tAttr);
      let m = [1, 0, 0, 1, 0, 0];
      if (tAttr === 'transform') {
        m = parseIndividualTransforms(el);
        const css = trimWsp(style(el, 'transform') || '');
        if (animT !== undefined) {
          for (const v of parseTransforms(animT)) m = mul(m, v.m);
        } else if (css && css !== 'none') {
          const cm = parseCssMatrix(css);
          if (cm) m = mul(m, cm);
          else for (const v of parseTransforms(css)) m = mul(m, v.m);
        } else if (t) {
          for (const v of parseTransforms(t)) m = mul(m, v.m);
        }
      } else if (t) {
        for (const v of parseTransforms(t)) m = mul(m, v.m);
      }
      // Supplemental <animateMotion> transform (post-multiplied onto element transform).
      const motionM = smilMotionMatrix(el);
      if (motionM) m = mul(m, motionM);
      return m;
    }
    // The viewBox transform (SVG 2 §8.2) for a viewport of w×h.
    function viewBoxTransform(el, w, h) {
      const vb = parseViewBox(el.getAttribute('viewBox'));
      if (!vb || !(vb.w > 0) || !(vb.h > 0)) return [1, 0, 0, 1, 0, 0];
      const par = parsePar(el.getAttribute('preserveAspectRatio'));
      let sx = w / vb.w, sy = h / vb.h;
      if (par.align !== 1) {
        const s = par.meetOrSlice === 2 ? Math.max(sx, sy) : Math.min(sx, sy);
        sx = sy = s;
      }
      let tx = -vb.x * sx, ty = -vb.y * sy;
      if (par.align !== 1) {
        const ax = (par.align - 2) % 3, ay = Math.floor((par.align - 2) / 3);
        if (ax === 1) tx += (w - vb.w * sx) / 2; else if (ax === 2) tx += w - vb.w * sx;
        if (ay === 1) ty += (h - vb.h * sy) / 2; else if (ay === 2) ty += h - vb.h * sy;
      }
      return [sx, 0, 0, sy, tx, ty];
    }
    // The transform from an <svg>'s user space to its parent's user space.
    function svgTransform(svg) {
      const outer = !ownerSvg(svg);
      const size = svgSize(svg);
      let m = viewBoxTransform(svg, size[0], size[1]);
      if (!outer) m = mul([1, 0, 0, 1, lengthAttr(svg, 'x', 'x', '0'), lengthAttr(svg, 'y', 'y', '0')], m);
      return m;
    }
    // The CTM (screen: to client coordinates; else to the nearest viewport's).
    let ctmCacheVer = -1;
    let ctmCache = new WeakMap();
    function ctm(el, screen) {
      if (domVersion) {
        const ver = domVersion();
        if (ver !== ctmCacheVer) {
          ctmCacheVer = ver;
          ctmCache = new WeakMap();
        }
        const sk = screen && scroll ? scroll().join(',') : '';
        let entry = ctmCache.get(el);
        if (entry) {
          if (!screen && entry[0] !== undefined) return entry[0];
          if (screen && entry[1] !== undefined && entry[2] === sk) return entry[1];
        }
        const res = ctmUncached(el, screen);
        entry = ctmCache.get(el);
        if (!entry) { entry = [undefined, undefined, '']; ctmCache.set(el, entry); }
        if (screen) { entry[1] = res; entry[2] = sk; } else { entry[0] = res; }
        return res;
      }
      return ctmUncached(el, screen);
    }
    function ctmUncached(el, screen) {
      let m = isSvg(el, 'svg') ? [1, 0, 0, 1, 0, 0] : ownTransform(el);
      if (isSvg(el, 'svg')) {
        if (!screen && !ownerSvg(el)) return m;
        m = mul(svgTransform(el), m);
        if (!screen) return m;
      }
      let outer = isSvg(el, 'svg') ? el : null;
      for (let n = el.parentElement; n && n.namespaceURI === SVG_NS; n = n.parentElement) {
        if (n.localName === 'svg') {
          outer = n;
          if (!screen) return mul(svgTransform(n), m);
          m = mul(svgTransform(n), m);
          if (!ownerSvg(n)) break;
          m = mul(ownTransform(n), m);
          continue;
        }
        if (n.localName === 'foreignObject') break;
        m = mul(ownTransform(n), m);
      }
      if (!screen) return m;
      if (!outer || !connected(outer)) return m;
      return mul(cssToClient(outer), m);
    }
    // From an element's content box (before CSS transforms) to client coordinates:
    // its layout position and every CSS transform from the root down (CSS Transforms 1 §6).
    function parseCssMatrix(t) {
      if (!t || t === 'none') return null;
      let mm = /^matrix\(([^)]*)\)$/.exec(t);
      if (mm) { const n = mm[1].split(',').map(Number); return n.length === 6 && n.every(Number.isFinite) ? n : null; }
      mm = /^matrix3d\(([^)]*)\)$/.exec(t);
      if (mm) { const n = mm[1].split(',').map(Number); return n.length === 16 && n.every(Number.isFinite) ? [n[0], n[1], n[4], n[5], n[12], n[13]] : null; }
      return null;
    }
    function cssToClient(el) {
      const r = layoutRect && layoutRect(el);
      if (!r) {
        const box = contentBox(el);
        return box ? [1, 0, 0, 1, box.left, box.top] : [1, 0, 0, 1, 0, 0];
      }
      const px = p => parseFloat(style(el, p)) || 0;
      let m = [1, 0, 0, 1, r[0] + px('border-left-width') + px('padding-left'), r[1] + px('border-top-width') + px('padding-top')];
      for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
        const full = parseCssMatrix(style(n, 'transform'));
        // Layout has already moved the box by the transform's translation
        // (its e and f); what is left is the linear part about the origin
        // of the moved box.
        if (!full || (full[0] === 1 && full[1] === 0 && full[2] === 0 && full[3] === 1)) continue;
        const t = [full[0], full[1], full[2], full[3], 0, 0];
        const nr = n === el ? r : layoutRect(n);
        if (!nr) continue;
        const o = (style(n, 'transform-origin') || '').split(/\s+/).map(parseFloat);
        const ox = nr[0] + (Number.isFinite(o[0]) ? o[0] : nr[2] / 2), oy = nr[1] + (Number.isFinite(o[1]) ? o[1] : nr[3] / 2);
        m = mul(mul(mul([1, 0, 0, 1, ox, oy], t), [1, 0, 0, 1, -ox, -oy]), m);
      }
      const [sx, sy] = scroll ? scroll() : [0, 0];
      return mul([1, 0, 0, 1, -sx, -sy], m);
    }
    function toDOMMatrix(m) { return new DOMMatrix(m.map(Math.fround)); }

    // ----- Bounding boxes (SVG 2 §8.10) ----------------------------------------------------------
    const NOT_RENDERED = new Set(['defs', 'clipPath', 'mask', 'marker', 'pattern', 'linearGradient', 'radialGradient', 'symbol', 'filter', 'title', 'desc', 'metadata', 'style', 'script']);
    function displayed(el) {
      const animDisp = smilSampleAttr(el, 'display', 'string', {});
      if (animDisp !== undefined) return trimWsp(animDisp) !== 'none';
      if (el.getAttribute('display') === 'none') return false;
      const st = el.getAttribute('style');
      if (st && /(^|;)\s*display\s*:\s*none/i.test(st)) return false;
      if (connected(el) && style(el, 'display') === 'none') return false;
      return true;
    }
    function union(a, b) {
      if (!a) return b;
      if (!b) return a;
      return [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])];
    }
    const SWITCH_SKIP = new Set(['animate', 'animateMotion', 'animateTransform', 'set', 'desc', 'title', 'metadata', 'script', 'style', 'foreignObject']);
    function conditionsHold(el) {
      if (el.hasAttribute('requiredExtensions')) return false;
      const rf = el.getAttribute('requiredFeatures');
      if (rf && rf.includes('#Extensibility')) return false;
      if (el.hasAttribute('systemLanguage')) {
        const raw = el.getAttribute('systemLanguage') || '';
        const langs = raw.split(',').map(s => trimWsp(s).toLowerCase()).filter(Boolean);
        if (!langs.length) return false;
        const userLangs = ['en', 'en-us'];
        const ok = langs.some(tag => userLangs.some(u => tag === u || tag.startsWith(u + '-') || u.startsWith(tag + '-')));
        if (!ok) return false;
      }
      return true;
    }
    function switchChoice(el) {
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (c.namespaceURI === SVG_NS && !SWITCH_SKIP.has(c.localName) && conditionsHold(c)) return c;
      }
      return null;
    }
    // Cache for <use> target local bounds (keyed by target element + domVersion + optionsKey).
    const useTargetCache = new WeakMap();
    function transformBoxAxisAligned(b, m) {
      if (!b) return null;
      const x0 = m[0] * b[0] + m[4], x1 = m[0] * b[2] + m[4];
      const y0 = m[3] * b[1] + m[5], y1 = m[3] * b[3] + m[5];
      return [Math.min(x0, x1), Math.min(y0, y1), Math.max(x0, x1), Math.max(y0, y1)];
    }
    // The element's box in its own user space after m, or null when it contributes nothing.
    function boxOf(el, m, options, top) {
      const name = el.localName;
      if ((!top || name === 'symbol') && NOT_RENDERED.has(name)) return null;
      if (!displayed(el) || !conditionsHold(el)) return null;
      let result = null;
      switch (name) {
        case 'rect': case 'circle': case 'ellipse': {
          if ((options.fill || options.stroke) && (!m || (Math.abs(m[1]) < 1e-9 && Math.abs(m[2]) < 1e-9))) {
            let lb = null;
            if (name === 'rect') {
              const x = lengthOf(el, 'x', 'x') || 0, y = lengthOf(el, 'y', 'y') || 0;
              const w = lengthOf(el, 'width', 'x') || 0, h = lengthOf(el, 'height', 'y') || 0;
              if (!(w > 0 && h > 0)) {
                if (!top) return null;
                const ww = w > 0 ? w : 0, hh = h > 0 ? h : 0;
                const zb = [x, y, x + ww, y + hh];
                return m ? transformBoxAxisAligned(zb, m) : zb;
              }
              lb = [x, y, x + w, y + h];
            } else {
              const cx = lengthOf(el, 'cx', 'x') || 0, cy = lengthOf(el, 'cy', 'y') || 0;
              let rx, ry;
              if (name === 'circle') rx = ry = lengthOf(el, 'r', 'other') || 0;
              else {
                rx = lengthOf(el, 'rx', 'x'); ry = lengthOf(el, 'ry', 'y');
                if (rx !== null && rx < 0) rx = null;
                if (ry !== null && ry < 0) ry = null;
                if (rx === null) rx = ry; if (ry === null) ry = rx;
                rx = rx || 0; ry = ry || 0;
              }
              if (!(rx > 0 && ry > 0)) {
                if (!top) return null;
                const zb = [cx, cy, cx, cy];
                return m ? transformBoxAxisAligned(zb, m) : zb;
              }
              lb = [cx - rx, cy - ry, cx + rx, cy + ry];
            }
            if (options.stroke) {
              const paint = prop(el, 'stroke');
              if (paint && paint !== 'none') {
                const hw = halfWidth(el);
                if (hw > 0) lb = [lb[0] - hw, lb[1] - hw, lb[2] + hw, lb[3] + hw];
              } else if (!options.fill) {
                return null;
              }
            }
            result = m ? transformBoxAxisAligned(lb, m) : lb;
            break;
          }
          const path = pathOf(el);
          if (!options.fill && !options.stroke) return null;
          let b = options.fill ? path.bounds(m) : null;
          if (options.stroke && !path.empty) {
            const paint = prop(el, 'stroke');
            if (paint && paint !== 'none') b = union(b, strokeBounds(el, path, m));
          }
          result = b;
          break;
        }
        case 'path': case 'line': case 'polyline': case 'polygon': {
          const path = pathOf(el);
          if (!options.fill && !options.stroke) return null;
          let b = options.fill ? path.bounds(m) : null;
          if (options.stroke && !path.empty) {
            const paint = prop(el, 'stroke');
            if (paint && paint !== 'none') b = union(b, strokeBounds(el, path, m));
          }
          result = b;
          break;
        }
        case 'image': case 'foreignObject': {
          const x = lengthAttr(el, 'x', 'x', '0'), y = lengthAttr(el, 'y', 'y', '0'), w = lengthAttr(el, 'width', 'x', '0'), h = lengthAttr(el, 'height', 'y', '0');
          if (!(w > 0 && h > 0)) return null;
          result = rectBounds(x, y, w, h, m);
          break;
        }
        case 'use': {
          const href = getAttr(el, 'href');
          const target = href && href[0] === '#' && el.ownerDocument ? el.ownerDocument.getElementById(href.slice(1)) : null;
          if (!target || target === el || target.contains(el)) return null;
          const ver = domVersion ? domVersion() : -1;
          const optKey = (options.fill ? 1 : 0) | (options.stroke ? 2 : 0) | (options.markers ? 4 : 0) | (options.clipped ? 8 : 0);
          let cached = ver >= 0 ? useTargetCache.get(target) : null;
          if (!cached || cached.ver !== ver) {
            const disp = displayed(target);
            const ownT = disp ? ownTransform(target) : null;
            cached = { ver, disp, ownT, boxes: new Map() };
            if (ver >= 0) useTargetCache.set(target, cached);
          }
          if (!cached.disp) return null;
          const t = mul(m || [1, 0, 0, 1, 0, 0], [1, 0, 0, 1, lengthAttr(el, 'x', 'x', '0'), lengthAttr(el, 'y', 'y', '0')]);
          if (target.localName === 'symbol' || target.localName === 'svg') {
            const vp = viewportSize(el);
            const useW = lengthOf(el, 'width', 'x'), useH = lengthOf(el, 'height', 'y');
            const w = useW !== null ? useW : (lengthOf(target, 'width', 'x') ?? vp[0]);
            const h = useH !== null ? useH : (lengthOf(target, 'height', 'y') ?? vp[1]);
            if (!(w > 0 && h > 0)) return null;
            const vbM = viewBoxTransform(target, w, h);
            const fullM = mul(mul(t, cached.ownT), vbM);
            if (ver >= 0 && Math.abs(fullM[1]) < 1e-9 && Math.abs(fullM[2]) < 1e-9) {
              let localBox = cached.boxes.get(optKey);
              if (localBox === undefined) {
                localBox = childrenBox(target, [1, 0, 0, 1, 0, 0], options);
                cached.boxes.set(optKey, localBox);
              }
              result = transformBoxAxisAligned(localBox, fullM);
            } else {
              result = childrenBox(target, fullM, options);
            }
          } else {
            const fullM = mul(t, cached.ownT);
            if (ver >= 0 && Math.abs(fullM[1]) < 1e-9 && Math.abs(fullM[2]) < 1e-9) {
              let localBox = cached.boxes.get(optKey);
              if (localBox === undefined) {
                localBox = boxOf(target, [1, 0, 0, 1, 0, 0], options, true);
                cached.boxes.set(optKey, localBox);
              }
              result = transformBoxAxisAligned(localBox, fullM);
            } else {
              result = boxOf(target, fullM, options, true);
            }
          }
          break;
        }
        case 'text': case 'tspan': case 'textPath': result = textBox(el, m); break;
        case 'svg': {
          if (top) result = childrenBox(el, m, options);
          else result = childrenBox(el, mul(m || [1, 0, 0, 1, 0, 0], svgTransform(el)), options);
          break;
        }
        case 'switch': {
          const chosen = switchChoice(el);
          if (chosen) {
            const cm = chosen.localName === 'svg' ? (m || [1, 0, 0, 1, 0, 0]) : mul(m || [1, 0, 0, 1, 0, 0], ownTransform(chosen));
            result = boxOf(chosen, cm, options, false);
          }
          break;
        }
        case 'g': case 'a': case 'symbol': result = childrenBox(el, m, options); break;
      }
      if (result && options.clipped) {
        const cp = prop(el, 'clip-path');
        const cm = cp && /url\(\s*['"]?#([^'")\s]+)['"]?\s*\)/.exec(cp);
        if (cm && el.ownerDocument) {
          const clipEl = el.ownerDocument.getElementById(cm[1]);
          if (clipEl && isSvg(clipEl, 'clipPath')) {
            const cb = childrenBox(clipEl, m, { fill: true });
            if (cb) {
              const x0 = Math.max(result[0], cb[0]), y0 = Math.max(result[1], cb[1]);
              const x1 = Math.min(result[2], cb[2]), y1 = Math.min(result[3], cb[3]);
              result = x0 <= x1 && y0 <= y1 ? [x0, y0, x1, y1] : [0, 0, 0, 0];
            }
          }
        }
      }
      return result;
    }
    function childrenBox(el, m, options) {
      let b = null;
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (c.namespaceURI !== SVG_NS) continue;
        const cm = c.localName === 'svg' ? (m || [1, 0, 0, 1, 0, 0]) : mul(m || [1, 0, 0, 1, 0, 0], ownTransform(c));
        b = union(b, boxOf(c, cm, options, false));
      }
      return b;
    }
    function rectBounds(x, y, w, h, m) {
      const pts = [[x, y], [x + w, y], [x, y + h], [x + w, y + h]];
      let b = null;
      for (const p of pts) {
        const q = m ? [m[0] * p[0] + m[2] * p[1] + m[4], m[1] * p[0] + m[3] * p[1] + m[5]] : p;
        b = union(b, [q[0], q[1], q[0], q[1]]);
      }
      return b;
    }
    // ----- SVG 2 §15.4 / §15.5 Hit-Testing & pointer-events -------------------------------------
    function invertMatrix(m) {
      const det = m[0] * m[3] - m[1] * m[2];
      if (!Number.isFinite(det) || Math.abs(det) < 1e-18) return null;
      const inv = 1 / det;
      return [
        m[3] * inv, -m[1] * inv,
        -m[2] * inv, m[0] * inv,
        (m[2] * m[5] - m[3] * m[4]) * inv,
        (m[1] * m[4] - m[0] * m[5]) * inv,
      ];
    }
    function pointerEventsOf(el) {
      const raw = trimWsp(prop(el, 'pointer-events') || '').toLowerCase();
      if (!raw || raw === 'auto') return 'visiblepainted';
      return raw;
    }
    function isVisible(el) {
      const v = trimWsp(prop(el, 'visibility') || '').toLowerCase();
      return !v || v === 'visible';
    }
    function hasFillPaint(el) {
      const v = trimWsp(prop(el, 'fill') || '').toLowerCase();
      return v !== 'none';
    }
    function hasStrokePaint(el) {
      const v = trimWsp(prop(el, 'stroke') || '').toLowerCase();
      return !!v && v !== 'none';
    }
    function hitPermissions(el) {
      const pe = pointerEventsOf(el);
      if (pe === 'none') return { fill: false, stroke: false, bbox: false };
      if (pe === 'bounding-box') return { fill: false, stroke: false, bbox: true };
      const vis = isVisible(el);
      switch (pe) {
        case 'visiblepainted': return { fill: vis && hasFillPaint(el), stroke: vis && hasStrokePaint(el), bbox: false };
        case 'visiblefill': return { fill: vis, stroke: false, bbox: false };
        case 'visiblestroke': return { fill: false, stroke: vis, bbox: false };
        case 'visible': return { fill: vis, stroke: vis, bbox: false };
        case 'painted': return { fill: hasFillPaint(el), stroke: hasStrokePaint(el), bbox: false };
        case 'fill': return { fill: true, stroke: false, bbox: false };
        case 'stroke': return { fill: false, stroke: true, bbox: false };
        case 'all': return { fill: true, stroke: true, bbox: false };
        default: return { fill: vis && hasFillPaint(el), stroke: vis && hasStrokePaint(el), bbox: false };
      }
    }
    function isPointerSensitive(el) {
      const p = hitPermissions(el);
      return p.fill || p.stroke || p.bbox;
    }
    function pointInBox(b, x, y, eps = 1e-6) {
      return !!b && x >= b[0] - eps && x <= b[2] + eps && y >= b[1] - eps && y <= b[3] + eps;
    }
    function hitTestShape(el, lx, ly, screenM) {
      const perm = hitPermissions(el);
      if (!perm.fill && !perm.stroke && !perm.bbox) return false;
      const name = el.localName;
      if (perm.bbox) {
        return pointInBox(boxOf(el, null, { fill: true }, true), lx, ly);
      }
      // Fast path for axis-aligned unrounded <rect> (covers hot loops like pointer-events permutations).
      if (name === 'rect') {
        const rx = lengthOf(el, 'rx', 'x'), ry = lengthOf(el, 'ry', 'y');
        if ((rx === null || rx <= 0) && (ry === null || ry <= 0)) {
          const x = lengthOf(el, 'x', 'x') || 0, y = lengthOf(el, 'y', 'y') || 0;
          const w = lengthOf(el, 'width', 'x') || 0, h = lengthOf(el, 'height', 'y') || 0;
          if (!(w > 0 && h > 0)) return false;
          if (perm.fill && lx >= x - 1e-6 && lx <= x + w + 1e-6 && ly >= y - 1e-6 && ly <= y + h + 1e-6) return true;
          if (perm.stroke) return pointInStroke(el, lx, ly, screenM);
          return false;
        }
      }
      if (name === 'circle') {
        const r = lengthOf(el, 'r', 'other') || 0;
        if (!(r > 0)) return false;
        if (perm.fill) {
          const cx0 = lengthOf(el, 'cx', 'x') || 0, cy0 = lengthOf(el, 'cy', 'y') || 0;
          if (Math.hypot(lx - cx0, ly - cy0) <= r + 1e-6) return true;
        }
        if (perm.stroke) return pointInStroke(el, lx, ly, screenM);
        return false;
      }
      if (perm.fill && pointInFill(el, lx, ly)) return true;
      if (perm.stroke && pointInStroke(el, lx, ly, screenM)) return true;
      return false;
    }
    function hitTestText(textEl, lx, ly) {
      const chars = layoutTextChars(textEl);
      for (let i = chars.length - 1; i >= 0; i--) {
        const c = chars[i];
        if (!c.rendered || c.isLowSurrogate) continue;
        let inside = false;
        const lb = c.localBox;
        if (lb) {
          const dx = lx - lb.cx, dy = ly - lb.cy;
          const radA = -(lb.angle || 0) * Math.PI / 180;
          const cosA = Math.cos(radA), sinA = Math.sin(radA);
          const clx = dx * cosA - dy * sinA;
          const cly = dx * sinA + dy * cosA;
          inside = clx >= lb.x0 - 1e-6 && clx <= lb.x1 + 1e-6 && cly >= lb.y0 - 1e-6 && cly <= lb.y1 + 1e-6;
        } else {
          inside = lx >= c.extX - 1e-6 && lx <= c.extX + c.extW + 1e-6 && ly >= c.extY - 1e-6 && ly <= c.extY + c.extH + 1e-6;
        }
        if (inside) {
          // SVG 2 §15.5: for text, character cells count as both fill and stroke.
          const target = c.el || textEl;
          const perm = hitPermissions(target);
          if (perm.fill || perm.stroke || perm.bbox) return target;
        }
      }
      // pointer-events: bounding-box on <text> (or <tspan>) catches points in the bbox between glyphs.
      if (hitPermissions(textEl).bbox) {
        const b = textBox(textEl, null);
        if (pointInBox(b, lx, ly)) return textEl;
      }
      return null;
    }
    // Fast conservative bounding-box reject for absolute M/L/Q/C paths (no relative commands/arcs)
    // cached by path string so repeated hit-tests skip 99% of non-overlapping paths in O(1).
    const fastAbsPathBboxCache = new Map();
    function fastAbsPathMiss(d, lx, ly, pad) {
      if (!d) return false;
      let bb = fastAbsPathBboxCache.get(d);
      if (bb === undefined) {
        bb = null;
        if (!/[mlhvcsqtazA]/.test(d)) {
          const nums = d.match(/-?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?/gi);
          if (nums && nums.length >= 2 && (nums.length & 1) === 0) {
            let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
            for (let i = 0; i < nums.length; i += 2) {
              const x = +nums[i], y = +nums[i + 1];
              if (x < minX) minX = x;
              if (x > maxX) maxX = x;
              if (y < minY) minY = y;
              if (y > maxY) maxY = y;
            }
            bb = [minX, minY, maxX, maxY];
          }
        }
        if (fastAbsPathBboxCache.size >= 4096) fastAbsPathBboxCache.clear();
        fastAbsPathBboxCache.set(d, bb);
      }
      if (!bb) return false;
      return lx < bb[0] - pad || lx > bb[2] + pad || ly < bb[1] - pad || ly > bb[3] + pad;
    }
    function hitTestSubtree(el, cx, cy, parentM, depth, ctx) {
      if (!el || el.nodeType !== 1 || el.namespaceURI !== SVG_NS || depth > 64) return null;
      const name = el.localName;
      if (NOT_RENDERED.has(name)) return null;
      const fastCtx = ctx || null;
      const noSmil = fastCtx && !fastCtx.hasSmil;
      const hasStyleAttr = el.hasAttribute('style');
      if (noSmil && !fastCtx.anyCssDisplay && !hasStyleAttr) {
        if (el.getAttribute('display') === 'none') return null;
      } else if (!displayed(el)) {
        return null;
      }
      if (!conditionsHold(el)) return null;
      const isNestedSvg = name === 'svg';
      let screenM, invM, lx, ly;
      if (!isNestedSvg && noSmil && !fastCtx.anyCssTransform && !hasStyleAttr && !el.hasAttribute('transform') && fastCtx.parentInv) {
        screenM = parentM;
        invM = fastCtx.parentInv;
        lx = fastCtx.parentLx;
        ly = fastCtx.parentLy;
      } else {
        const localM = isNestedSvg ? mul(ownTransform(el), svgTransform(el)) : ownTransform(el);
        screenM = mul(parentM, localM);
        invM = invertMatrix(screenM);
        if (!invM) return null;
        lx = invM[0] * cx + invM[2] * cy + invM[4];
        ly = invM[1] * cx + invM[3] * cy + invM[5];
      }
      // Clip to nested <svg> viewport when overflow is not visible.
      if (isNestedSvg) {
        const ov = trimWsp(prop(el, 'overflow') || '').toLowerCase();
        if (ov !== 'visible') {
          const preM = mul(parentM, ownTransform(el));
          const preInv = invertMatrix(preM);
          if (preInv) {
            const vx = preInv[0] * cx + preInv[2] * cy + preInv[4];
            const vy = preInv[1] * cx + preInv[3] * cy + preInv[5];
            const sx = lengthAttr(el, 'x', 'x', '0'), sy = lengthAttr(el, 'y', 'y', '0');
            const sz = svgSize(el);
            if (!(sz[0] > 0 && sz[1] > 0) || vx < sx || vx > sx + sz[0] || vy < sy || vy > sy + sz[1]) return null;
          }
        }
      }
      // Fast conservative geometric reject for common leaf shapes before expensive getComputedStyle / stroke math.
      if (noSmil && !hasStyleAttr && !fastCtx.anyCssGeom) {
        if (name === 'circle') {
          const rAttr = el.getAttribute('r');
          const cxAttr = el.getAttribute('cx');
          const cyAttr = el.getAttribute('cy');
          if (rAttr && !rAttr.includes('%') && (!cxAttr || !cxAttr.includes('%')) && (!cyAttr || !cyAttr.includes('%'))) {
            const r = +rAttr, px = cxAttr ? +cxAttr : 0, py = cyAttr ? +cyAttr : 0;
            const sw = +(el.getAttribute('stroke-width') || '1') || 1;
            const pad = r + sw + 2;
            if (Math.abs(lx - px) > pad || Math.abs(ly - py) > pad) return null;
          }
        } else if (name === 'rect') {
          const wAttr = el.getAttribute('width'), hAttr = el.getAttribute('height');
          const xAttr = el.getAttribute('x'), yAttr = el.getAttribute('y');
          if (wAttr && hAttr && !wAttr.includes('%') && !hAttr.includes('%') && (!xAttr || !xAttr.includes('%')) && (!yAttr || !yAttr.includes('%'))) {
            const rx = xAttr ? +xAttr : 0, ry = yAttr ? +yAttr : 0, rw = +wAttr, rh = +hAttr;
            const sw = +(el.getAttribute('stroke-width') || '1') || 1;
            const pad = sw + 2;
            if (lx < rx - pad || lx > rx + rw + pad || ly < ry - pad || ly > ry + rh + pad) return null;
          }
        } else if (name === 'path') {
          const d = el.getAttribute('d');
          const sw = +(el.getAttribute('stroke-width') || '1') || 1;
          if (fastAbsPathMiss(d, lx, ly, sw + 4)) return null;
        } else if (name === 'text' && !el.firstElementChild && !el.hasAttribute('dx') && !el.hasAttribute('dy') && !el.hasAttribute('rotate')) {
          const xAttr = el.getAttribute('x'), yAttr = el.getAttribute('y');
          if ((!xAttr || !xAttr.includes('%')) && (!yAttr || !yAttr.includes('%'))) {
            const tx = xAttr ? +xAttr : 0, ty = yAttr ? +yAttr : 0;
            const fs = +(el.getAttribute('font-size') || '16') || 16;
            const maxW = (el.textContent ? el.textContent.length : 0) * fs * 1.6 + 32;
            if (lx < tx - maxW || lx > tx + maxW || ly < ty - fs * 2.5 || ly > ty + fs * 2) return null;
          }
        }
      }
      switch (name) {
        case 'path': case 'rect': case 'circle': case 'ellipse': case 'line': case 'polyline': case 'polygon':
          return hitTestShape(el, lx, ly, screenM) ? el : null;
        case 'text':
          return hitTestText(el, lx, ly);
        case 'image': {
          const perm = hitPermissions(el);
          if (!perm.fill && !perm.stroke && !perm.bbox) return null;
          const x = lengthAttr(el, 'x', 'x', '0'), y = lengthAttr(el, 'y', 'y', '0');
          const w = lengthAttr(el, 'width', 'x', '0'), h = lengthAttr(el, 'height', 'y', '0');
          return (w > 0 && h > 0 && lx >= x - 1e-6 && lx <= x + w + 1e-6 && ly >= y - 1e-6 && ly <= y + h + 1e-6) ? el : null;
        }
        case 'use': {
          const href = getAttr(el, 'href');
          if (!href || href[0] !== '#' || !el.ownerDocument) return null;
          const refId = href.slice(1);
          let target;
          if (fastCtx) {
            if (fastCtx.idCache.has(refId)) target = fastCtx.idCache.get(refId);
            else { target = el.ownerDocument.getElementById(refId); fastCtx.idCache.set(refId, target); }
          } else {
            target = el.ownerDocument.getElementById(refId);
          }
          if (!target || target === el || target.contains(el)) return null;
          if (noSmil && !hasStyleAttr && target.localName === 'symbol') {
            const uxAttr = el.getAttribute('x'), uyAttr = el.getAttribute('y');
            const uwAttr = el.getAttribute('width'), uhAttr = el.getAttribute('height');
            if (uwAttr && uhAttr && !uwAttr.includes('%') && !uhAttr.includes('%') && (!uxAttr || !uxAttr.includes('%')) && (!uyAttr || !uyAttr.includes('%'))) {
              const ux = uxAttr ? +uxAttr : 0, uy = uyAttr ? +uyAttr : 0, uw = +uwAttr, uh = +uhAttr;
              if (uw > 0 && uh > 0 && (lx < ux - 2 || lx > ux + uw + 2 || ly < uy - 2 || ly > uy + uh + 2)) return null;
            }
          }
          if (!displayed(target)) return null;
          const useM = mul(screenM, [1, 0, 0, 1, lengthAttr(el, 'x', 'x', '0'), lengthAttr(el, 'y', 'y', '0')]);
          if (target.localName === 'symbol' || target.localName === 'svg') {
            const vp = viewportSize(el);
            const useW = lengthOf(el, 'width', 'x'), useH = lengthOf(el, 'height', 'y');
            const w = useW !== null ? useW : (lengthOf(target, 'width', 'x') ?? vp[0]);
            const h = useH !== null ? useH : (lengthOf(target, 'height', 'y') ?? vp[1]);
            if (!(w > 0 && h > 0)) return null;
            const symM = mul(mul(useM, ownTransform(target)), viewBoxTransform(target, w, h));
            for (let c = target.lastElementChild; c; c = c.previousElementSibling) {
              if (hitTestSubtree(c, cx, cy, symM, depth + 1, null)) return el;
            }
          } else if (hitTestSubtree(target, cx, cy, useM, depth + 1, null)) {
            return el;
          }
          if (hitPermissions(el).bbox && pointInBox(boxOf(el, null, { fill: true }, true), lx, ly)) return el;
          return null;
        }
        case 'switch': {
          const chosen = switchChoice(el);
          if (chosen) {
            const childCtx = fastCtx ? { ...fastCtx, parentInv: invM, parentLx: lx, parentLy: ly } : null;
            const hit = hitTestSubtree(chosen, cx, cy, screenM, depth + 1, childCtx);
            if (hit) return hit;
          }
          if (hitPermissions(el).bbox && pointInBox(boxOf(el, null, { fill: true }, true), lx, ly)) return el;
          return null;
        }
        case 'g': case 'a': case 'svg': {
          // Reverse paint order (last child drawn is on top).
          const childCtx = fastCtx ? { ...fastCtx, parentInv: invM, parentLx: lx, parentLy: ly } : null;
          for (let c = el.lastElementChild; c; c = c.previousElementSibling) {
            const hit = hitTestSubtree(c, cx, cy, screenM, depth + 1, childCtx);
            if (hit) return hit;
          }
          if (hitPermissions(el).bbox && pointInBox(boxOf(el, null, { fill: true }, true), lx, ly)) return el;
          return null;
        }
      }
      return null;
    }
    function pointOutsideBorderRadius(el, x, y) {
      const r = el.getBoundingClientRect ? el.getBoundingClientRect() : null;
      if (!r || !(r.width > 0 && r.height > 0)) return false;
      const parseRad = (propName, w, h) => {
        const raw = trimWsp(style(el, propName) || '');
        if (!raw || raw === '0px' || raw === '0') return [0, 0];
        const parts = raw.split(/\s+/);
        const toPx = (s, ref) => {
          if (!s) return 0;
          if (s.endsWith('%')) return Math.max(0, (parseFloat(s) || 0) / 100 * ref);
          return Math.max(0, parseFloat(s) || 0);
        };
        const rx = toPx(parts[0], w);
        const ry = parts[1] !== undefined ? toPx(parts[1], h) : toPx(parts[0], h);
        return [rx, ry];
      };
      const tl = parseRad('border-top-left-radius', r.width, r.height);
      const tr = parseRad('border-top-right-radius', r.width, r.height);
      const br = parseRad('border-bottom-right-radius', r.width, r.height);
      const bl = parseRad('border-bottom-left-radius', r.width, r.height);
      if (tl[0] <= 0 && tl[1] <= 0 && tr[0] <= 0 && tr[1] <= 0 && br[0] <= 0 && br[1] <= 0 && bl[0] <= 0 && bl[1] <= 0) return false;
      // CSS Backgrounds 3 §4.5 overlapping corner scaling.
      let f = 1;
      const lim = (a, b, s) => { if (a + b > s && a + b > 0) f = Math.min(f, s / (a + b)); };
      lim(tl[0], tr[0], r.width); lim(bl[0], br[0], r.width);
      lim(tl[1], bl[1], r.height); lim(tr[1], br[1], r.height);
      const lx = x - r.left, ly = y - r.top;
      const outsideCorner = (cx, cy, rx, ry) => {
        rx *= f; ry *= f;
        if (!(rx > 0 && ry > 0)) return false;
        const dx = (lx - cx) / rx, dy = (ly - cy) / ry;
        return dx * dx + dy * dy > 1;
      };
      if (lx < tl[0] * f && ly < tl[1] * f && outsideCorner(tl[0] * f, tl[1] * f, tl[0], tl[1])) return true;
      if (lx > r.width - tr[0] * f && ly < tr[1] * f && outsideCorner(r.width - tr[0] * f, tr[1] * f, tr[0], tr[1])) return true;
      if (lx > r.width - br[0] * f && ly > r.height - br[1] * f && outsideCorner(r.width - br[0] * f, r.height - br[1] * f, br[0], br[1])) return true;
      if (lx < bl[0] * f && ly > r.height - bl[1] * f && outsideCorner(bl[0] * f, r.height - bl[1] * f, bl[0], bl[1])) return true;
      return false;
    }
    function svgElementFromPoint(outerSvg, x, y) {
      if (!displayed(outerSvg)) return null;
      const rootM = mul(cssToClient(outerSvg), svgTransform(outerSvg));
      const rootInv = invertMatrix(rootM);
      if (!rootInv) return null;
      const hasSmil = outerSvg.querySelector('animate, animateTransform, animateMotion, set') !== null;
      // Check if any author stylesheet rule that actually matches inside `outerSvg`
      // sets display:none, transform, or SVG geometry properties.
      let anyCssDisplay = false, anyCssTransform = false, anyCssGeom = false;
      try {
        const sheets = outerSvg.ownerDocument && outerSvg.ownerDocument.styleSheets;
        if (sheets) {
          let seen = 0;
          for (let si = 0; si < sheets.length; si++) {
            const rules = sheets[si] && sheets[si].cssRules;
            if (!rules) continue;
            for (let ri = 0; ri < rules.length; ri++) {
              if (++seen > 400) { anyCssDisplay = anyCssTransform = anyCssGeom = true; break; }
              const rule = rules[ri];
              const txt = rule && rule.cssText;
              if (!txt) continue;
              const dHit = !anyCssDisplay && /display\s*:\s*none/i.test(txt);
              const tHit = !anyCssTransform && /(?:^|[{;\s])(?:transform|translate|rotate|scale)\s*:/i.test(txt);
              const gHit = !anyCssGeom && /(?:^|[{;\s])(?:cx|cy|r|rx|ry|d|x|y|width|height|stroke-width|font-size)\s*:/i.test(txt);
              if (!dHit && !tHit && !gHit) continue;
              const sel = rule.selectorText;
              let matchesSvg = true;
              if (sel) {
                try { matchesSvg = outerSvg.querySelector(sel) !== null; } catch (_) { matchesSvg = true; }
              }
              if (matchesSvg) {
                if (dHit) anyCssDisplay = true;
                if (tHit) anyCssTransform = true;
                if (gHit) anyCssGeom = true;
              }
            }
          }
        }
      } catch (_) {
        anyCssDisplay = anyCssTransform = anyCssGeom = true;
      }
      const ctx = {
        hasSmil,
        anyCssDisplay,
        anyCssTransform,
        anyCssGeom,
        idCache: new Map(),
        parentInv: rootInv,
        parentLx: rootInv[0] * x + rootInv[2] * y + rootInv[4],
        parentLy: rootInv[1] * x + rootInv[3] * y + rootInv[5],
      };
      for (let c = outerSvg.lastElementChild; c; c = c.previousElementSibling) {
        const hit = hitTestSubtree(c, x, y, rootM, 0, ctx);
        if (hit) return hit;
      }
      return null;
    }

    // SVG 2 §5.10.1: the elements whose boxes meet a rectangle in an <svg>'s user space.
    const HIT_ELEMENTS = new Set(['path', 'rect', 'circle', 'ellipse', 'line', 'polyline', 'polygon', 'text', 'image', 'use', 'foreignObject']);
    function rectArg(r) {
      if (!r || typeof r !== 'object' || !(r instanceof DOMRect)) throw new TypeError("parameter is not of type 'SVGRect'.");
      return [r.x, r.y, r.x + r.width, r.y + r.height];
    }
    function toAncestor(el, anc) {
      let m = [1, 0, 0, 1, 0, 0];
      for (let n = el; n && n !== anc; n = n.parentElement) m = mul(n.localName === 'svg' ? svgTransform(n) : ownTransform(n), m);
      return m;
    }
    function rendered(el, root) {
      for (let n = el; n && n !== root; n = n.parentElement) {
        if (NOT_RENDERED.has(n.localName) || !displayed(n) || !conditionsHold(n)) return false;
      }
      return true;
    }
    function boxIn(svg, el) { return boxOf(el, toAncestor(el, svg), { fill: true }, true); }
    const meets = (b, r, enclose) => b && (enclose ? b[0] >= r[0] && b[1] >= r[1] && b[2] <= r[2] && b[3] <= r[3] : b[0] <= r[2] && b[2] >= r[0] && b[1] <= r[3] && b[3] >= r[1]);
    function hitList(svg, rect, ref, enclose) {
      const r = rectArg(rect);
      if (ref !== null && ref !== undefined && !(ref instanceof SVGElement)) throw new TypeError("parameter 2 is not of type 'SVGElement'.");
      const root = ref || svg;
      const out = [];
      const walk = n => {
        if (n.localName === 'switch') {
          const chosen = switchChoice(n);
          if (chosen) {
            if (HIT_ELEMENTS.has(chosen.localName)) {
              if (isPointerSensitive(chosen) && (chosen === root || svg.contains(chosen)) && meets(boxIn(svg, chosen), r, enclose)) out.push(chosen);
            } else walk(chosen);
          }
          return;
        }
        for (let c = n.firstElementChild; c; c = c.nextElementSibling) {
          if (c.namespaceURI !== SVG_NS) continue;
          if (NOT_RENDERED.has(c.localName) || !displayed(c) || !conditionsHold(c)) continue;
          if (HIT_ELEMENTS.has(c.localName)) { if (isPointerSensitive(c) && (c === root || svg.contains(c)) && meets(boxIn(svg, c), r, enclose)) out.push(c); }
          else walk(c);
        }
      };
      if (HIT_ELEMENTS.has(root.localName)) { if (rendered(root, svg) && isPointerSensitive(root) && meets(boxIn(svg, root), r, enclose)) out.push(root); }
      else walk(root);
      return nodeList ? nodeList(out) : out;
    }
    function checkHit(svg, el, rect, enclose) {
      if (!(el instanceof SVGElement)) throw new TypeError("parameter 1 is not of type 'SVGElement'.");
      const r = rectArg(rect);
      if (!svg.contains(el) || !rendered(el, svg) || !isPointerSensitive(el)) return false;
      return !!meets(boxIn(svg, el), r, enclose);
    }
    let bboxCacheVer = -1;
    let bboxCache = new WeakMap();
    function bbox(el, options) {
      if (!connected(el) && !['path', 'rect', 'circle', 'ellipse', 'line', 'polyline', 'polygon'].includes(el.localName)) return null;
      const fill = options.fill !== false, stroke = !!options.stroke, clipped = !!options.clipped;
      const runBox = () => {
        const prevNoSmil = noSmilFast;
        if (!prevNoSmil) {
          const svg = outermostSvg(el);
          if (!svg || collectAnims(svg).length === 0) noSmilFast = true;
        }
        try {
          return boxOf(el, null, { fill, stroke, clipped }, true);
        } finally {
          noSmilFast = prevNoSmil;
        }
      };
      if (domVersion) {
        const ver = domVersion();
        const key = (fill ? 1 : 0) | (stroke ? 2 : 0) | (clipped ? 4 : 0);
        if (ver !== bboxCacheVer) {
          bboxCacheVer = ver;
          bboxCache = new WeakMap();
        } else {
          const entry = bboxCache.get(el);
          if (entry && entry[key] !== undefined) return entry[key];
        }
        const b = runBox();
        let entry = bboxCache.get(el);
        if (!entry) { entry = new Array(8); bboxCache.set(el, entry); }
        entry[key] = b;
        return b;
      }
      return runBox();
    }
    function bboxRect(b) {
      const r = b ? [b[0], b[1], b[2] - b[0], b[3] - b[1]].map(Math.fround) : [0, 0, 0, 0];
      return new DOMRect(r[0], r[1], r[2], r[3]);
    }

    // ----- Text layout (an estimate: one line per text chunk, the canvas's font metrics) ----------
    let measureCtx = null;
    let measureCtxFont = '';
    let measureTextCache = new Map();
    function fontFor(el) {
      const fs = fontSize(el);
      const family = prop(el, 'font-family') || 'sans-serif';
      const weight = prop(el, 'font-weight') || 'normal';
      const fstyle = prop(el, 'font-style') || 'normal';
      return { fs, css: `${fstyle} ${weight} ${fs}px ${family}` };
    }
    function measureWithFont(el, text, f) {
      const cacheKey = f.css + '\0' + text;
      const hit = measureTextCache.get(cacheKey);
      if (hit !== undefined) return hit;
      try {
        if (!measureCtx && el.ownerDocument) measureCtx = el.ownerDocument.createElement('canvas').getContext('2d');
        if (measureCtx) {
          if (measureCtxFont !== f.css) {
            measureCtx.font = f.css;
            measureCtxFont = f.css;
          }
          const m = measureCtx.measureText(text);
          const asc = Number.isFinite(m.fontBoundingBoxAscent) ? m.fontBoundingBoxAscent : f.fs * 0.8;
          const desc = Number.isFinite(m.fontBoundingBoxDescent) ? m.fontBoundingBoxDescent : f.fs * 0.2;
          const res = { width: m.width, ascent: asc, descent: desc };
          if (measureTextCache.size >= 2048) measureTextCache.clear();
          measureTextCache.set(cacheKey, res);
          return res;
        }
      } catch (e) { /* no canvas */ }
      return { width: Array.from(text).length * f.fs * 0.5, ascent: f.fs * 0.8, descent: f.fs * 0.2 };
    }
    function measure(el, text) {
      return measureWithFont(el, text, fontFor(el));
    }
    const textAdvance = (el, text) => text ? measure(el, text).width : 0;
    // The x-height, for `ex`: the canvas's measure of an "x".
    function exHeight(el) {
      try {
        const doc = el && el.ownerDocument || global.document;
        if (!measureCtx && doc) measureCtx = doc.createElement('canvas').getContext('2d');
        if (measureCtx) {
          const css = el ? fontFor(el).css : '16px sans-serif';
          if (measureCtxFont !== css) { measureCtx.font = css; measureCtxFont = css; }
          const m = measureCtx.measureText('x');
          if (m.actualBoundingBoxAscent > 0) return m.actualBoundingBoxAscent;
        }
      } catch (e) { /* no canvas */ }
      return fontSize(el) * 0.5;
    }
    const lengthList = (el, attr, dir) => {
      const v = el.getAttribute(attr);
      if (v === null) return [];
      const out = [];
      for (const part of splitList(v, true)) {
        const l = parseLength(part);
        if (l) out.push(lengthToUser(l, el, dir));
      }
      return out;
    };
    const numberList = (el, attr) => {
      const v = el.getAttribute(attr);
      if (v === null) return [];
      const out = [];
      for (const part of splitList(v, true)) {
        const n = Number(part);
        if (Number.isFinite(n)) out.push(n);
      }
      return out;
    };
    function cssLengthProp(el, name, ref) {
      const v = prop(el, name);
      if (!v || v === '0px' || v === '0' || v === 'normal' || v === 'auto' || v === 'baseline') return 0;
      const l = parseLength(v);
      return l ? lengthToUser(l, el, ref || 'x') : 0;
    }
    function isUprightInVertical(cp) {
      return (cp >= 0x2E80 && cp <= 0x9FFF) || (cp >= 0xF900 && cp <= 0xFAFF) ||
        (cp >= 0xFE10 && cp <= 0xFE6F) || (cp >= 0xFF00 && cp <= 0xFFEF) ||
        (cp >= 0xAC00 && cp <= 0xD7AF) || (cp >= 0x20000 && cp <= 0x2FA1F);
    }
    function writingModeInfo(el) {
      const wm = (prop(el, 'writing-mode') || 'horizontal-tb').trim().toLowerCase();
      const to = (prop(el, 'text-orientation') || 'mixed').trim().toLowerCase();
      const isVertical = wm === 'vertical-rl' || wm === 'vertical-lr' || wm === 'tb' || wm === 'tb-rl';
      const isSidewaysRl = wm === 'sideways-rl';
      const isSidewaysLr = wm === 'sideways-lr';
      const isHorizontal = !isVertical && !isSidewaysRl && !isSidewaysLr;
      return { wm, to, isHorizontal, isVertical, isSidewaysRl, isSidewaysLr };
    }
    function baseOrientationRotation(wmInfo, cp) {
      if (wmInfo.isHorizontal) return 0;
      if (wmInfo.isSidewaysRl) return 90;
      if (wmInfo.isSidewaysLr) return -90;
      // vertical-rl / vertical-lr
      if (wmInfo.to === 'upright') return 0;
      if (wmInfo.to === 'sideways') return 90;
      return isUprightInVertical(cp) ? 0 : 90;
    }
    function baselineOffset(el, ascent, descent, fs) {
      const ab = (prop(el, 'alignment-baseline') || '').trim().toLowerCase();
      const db = (ab && ab !== 'auto' && ab !== 'baseline') ? ab : (prop(el, 'dominant-baseline') || 'auto').trim().toLowerCase();
      let off = 0;
      switch (db) {
        case 'middle': off = 0.28 * fs; break;
        case 'central': case 'mathematical': off = (ascent - descent) * 0.5; break;
        case 'hanging': off = ascent * 0.8; break;
        case 'text-before-edge': case 'text-top': case 'before-edge': off = ascent; break;
        case 'text-after-edge': case 'text-bottom': case 'after-edge': case 'ideographic': off = -descent; break;
        default: off = 0; break;
      }
      // Accumulate baseline-shift from ancestors up to <text>.
      let bsTotal = 0;
      for (let n = el; n && n.namespaceURI === SVG_NS; n = n.parentElement) {
        const raw = style(n, 'baseline-shift') || n.getAttribute('baseline-shift');
        if (raw) {
          const s = raw.trim().toLowerCase();
          if (s === 'sub') bsTotal += -0.25 * fontSize(n.parentElement || n);
          else if (s === 'super') bsTotal += 0.4 * fontSize(n.parentElement || n);
          else if (s !== 'baseline' && s !== 'inherit' && s !== 'initial') {
            if (s.endsWith('%')) { const pct = parseFloat(s); if (Number.isFinite(pct)) bsTotal += pct / 100 * fontSize(n); }
            else { const l = parseLength(s); if (l) bsTotal += lengthToUser(l, n, 'y'); }
          }
        }
        if (n.localName === 'text') break;
      }
      return off - bsTotal;
    }
    function decodeFragmentId(raw) {
      if (!raw) return '';
      const s = raw.trim();
      const frag = s.startsWith('#') ? s.slice(1) : '';
      if (!frag) return '';
      try { return decodeURIComponent(frag); } catch (e) { return frag; }
    }
    function buildTextPathGeom(tpEl) {
      const pathAttr = tpEl.getAttribute('path');
      let path = null;
      let targetEl = null;
      let matrix = null;
      let hasPathAttrSegments = false;
      if (pathAttr && pathAttr.trim()) {
        const parsed = parsePathData(pathAttr);
        // SVG 2 §11.6.1: only fall back to href when `path` produces no valid path segments.
        // A lone moveto is a valid path segment (parsed.empty is false) and suppresses href fallback.
        if (parsed && !parsed.empty) {
          hasPathAttrSegments = true;
          if (parsed.segments().length) path = parsed;
        }
      }
      if (!path && !hasPathAttrSegments) {
        const href = getAttr(tpEl, 'href') || '';
        const id = decodeFragmentId(href);
        if (id && tpEl.ownerDocument) {
          targetEl = tpEl.ownerDocument.getElementById(id);
          if (targetEl && targetEl.namespaceURI === SVG_NS) {
            const p = pathOf(targetEl);
            if (p && !p.empty && p.segments().length) {
              path = p;
              const m = ownTransform(targetEl);
              if (m && (m[0] !== 1 || m[1] !== 0 || m[2] !== 0 || m[3] !== 1 || m[4] !== 0 || m[5] !== 0)) {
                matrix = m;
              }
            }
          }
        }
      }
      if (!path) return { valid: false, totalLen: 0, start: 0, sample: () => null };
      const sideRight = (tpEl.getAttribute('side') || '').trim().toLowerCase() === 'right';
      // Flatten subpaths into polylines so reversing subpaths and computing tangents is exact.
      const lines = [];
      for (const sp of path.subpaths) {
        if (!sp.segs.length) continue;
        const pts = [sp.start];
        for (const s of sp.segs) {
          const n = s.kind === 'L' ? 1 : 48;
          for (let k = 1; k <= n; k++) pts.push(s.point(k / n));
        }
        const transformed = matrix
          ? pts.map(p => [matrix[0] * p[0] + matrix[2] * p[1] + matrix[4], matrix[1] * p[0] + matrix[3] * p[1] + matrix[5]])
          : pts;
        lines.push(transformed);
      }
      if (sideRight) {
        lines.reverse();
        for (const l of lines) l.reverse();
      }
      let totalLen = 0;
      for (const l of lines) {
        for (let i = 1; i < l.length; i++) totalLen += Math.hypot(l[i][0] - l[i - 1][0], l[i][1] - l[i - 1][1]);
      }
      let targetPathLength = null;
      if (targetEl) {
        const rawPl = targetEl.getAttribute('pathLength');
        if (rawPl !== null) {
          const pl = Number(rawPl.trim());
          if (Number.isFinite(pl) && pl >= 0) targetPathLength = pl;
        }
      }
      const rawOffset = (tpEl.getAttribute('startOffset') || '0').trim();
      let start = 0;
      if (rawOffset.endsWith('%')) {
        const pct = parseFloat(rawOffset);
        start = Number.isFinite(pct) ? (pct / 100) * totalLen : 0;
      } else {
        const l = parseLength(rawOffset);
        const rawVal = l ? lengthToUser(l, tpEl, 'x') : 0;
        if (targetPathLength === 0) {
          start = rawVal > 0 ? Infinity : rawVal < 0 ? -Infinity : 0;
        } else if (targetPathLength !== null && targetPathLength > 0) {
          start = rawVal * (totalLen / targetPathLength);
        } else {
          start = rawVal;
        }
      }
      const sample = d => {
        if (!(d >= 0 && Number.isFinite(d)) || d > totalLen) return null;
        let left = d;
        for (const l of lines) {
          for (let i = 1; i < l.length; i++) {
            const dx = l[i][0] - l[i - 1][0], dy = l[i][1] - l[i - 1][1];
            const segLen = Math.hypot(dx, dy);
            if (segLen > 0 && left <= segLen) {
              const t = left / segLen;
              return { x: l[i - 1][0] + dx * t, y: l[i - 1][1] + dy * t, angle: Math.atan2(dy, dx) * 180 / Math.PI };
            }
            left -= segLen;
          }
        }
        return null;
      };
      return { valid: true, totalLen, start, sample };
    }
    function preserveSpace(el) {
      const ws = (prop(el, 'white-space') || '').trim().toLowerCase();
      if (ws === 'pre' || ws === 'pre-wrap' || ws === 'break-spaces') return true;
      if (ws === 'normal' || ws === 'nowrap' || ws === 'pre-line') return false;
      for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
        const v = n.getAttributeNS('http://www.w3.org/XML/1998/namespace', 'space') || n.getAttribute('xml:space');
        if (v) return v === 'preserve';
      }
      return false;
    }
    // Full per-character SVG 2 text layout for a <text> root element.
    // Returns an array of per-UTF-16-code-unit entries (with surrogate pairs linked).
    function layoutTextChars(textEl) {
      if (!displayed(textEl)) return [];
      const chars = [];
      const textLengths = [];
      const paths = [];
      let pendingSpace = false, started = false;
      const gather = (el, pathIdx) => {
        if (!displayed(el)) return;
        const start = chars.length;
        const preserve = preserveSpace(el);
        let curPath = pathIdx;
        if (el.localName === 'textPath') {
          paths.push(buildTextPathGeom(el));
          curPath = paths.length - 1;
        }
        for (let c = el.firstChild; c; c = c.nextSibling) {
          if (c.nodeType === 3 || c.nodeType === 4) {
            const raw = c.data || '';
            for (let idx = 0; idx < raw.length; idx++) {
              const code = raw.charCodeAt(idx);
              // CRLF -> single space at the \r position (skip \n)
              if (code === 13 && idx + 1 < raw.length && raw.charCodeAt(idx + 1) === 10) continue;
              const isWs = code === 32 || code === 9 || code === 10 || code === 13;
              if (isWs && !preserve) {
                if (!started || pendingSpace) continue;
                pendingSpace = true;
                chars.push({
                  el, node: c, offset: idx, unitLen: 1, ch: ' ', cp: 32,
                  preserve: false, x: null, y: null, dx: null, dy: null, rotate: null, path: curPath,
                  isLowSurrogate: false,
                });
                continue;
              }
              started = true;
              pendingSpace = isWs;
              // Check UTF-16 surrogate pair
              let cp = code;
              let str = isWs ? ' ' : raw[idx];
              let hasPair = false;
              if (code >= 0xD800 && code <= 0xDBFF && idx + 1 < raw.length) {
                const low = raw.charCodeAt(idx + 1);
                if (low >= 0xDC00 && low <= 0xDFFF) {
                  cp = ((code - 0xD800) << 10) + (low - 0xDC00) + 0x10000;
                  str = raw.slice(idx, idx + 2);
                  hasPair = true;
                }
              }
              chars.push({
                el, node: c, offset: idx, unitLen: hasPair ? 2 : 1, ch: str, cp,
                preserve, x: null, y: null, dx: null, dy: null, rotate: null, path: curPath,
                isLowSurrogate: false,
              });
              if (hasPair) {
                chars.push({
                  el, node: c, offset: idx + 1, unitLen: 0, ch: '', cp,
                  preserve, x: null, y: null, dx: null, dy: null, rotate: null, path: curPath,
                  isLowSurrogate: true,
                });
                idx++;
              }
            }
          } else if (c.nodeType === 1 && c.namespaceURI === SVG_NS && (c.localName === 'tspan' || c.localName === 'a' || c.localName === 'textPath')) {
            gather(c, curPath);
          }
        }
        // Position & rotate lists (inner elements win; textPath ignores x/y/dx/dy/rotate).
        if (el.localName !== 'textPath') {
          const xs = lengthList(el, 'x', 'x'), ys = lengthList(el, 'y', 'y');
          const dxs = lengthList(el, 'dx', 'x'), dys = lengthList(el, 'dy', 'y');
          const rots = numberList(el, 'rotate');
          let charOrd = 0;
          for (let k = start; k < chars.length; k++) {
            const entry = chars[k];
            if (entry.isLowSurrogate) continue;
            if (charOrd < xs.length && entry.x === null) entry.x = xs[charOrd];
            if (charOrd < ys.length && entry.y === null) entry.y = ys[charOrd];
            if (charOrd < dxs.length && entry.dx === null) entry.dx = dxs[charOrd];
            if (charOrd < dys.length && entry.dy === null) entry.dy = dys[charOrd];
            if (rots.length && entry.rotate === null) entry.rotate = rots[Math.min(charOrd, rots.length - 1)];
            charOrd++;
          }
        }
        const tlAttr = el.getAttribute('textLength');
        if (tlAttr !== null && start < chars.length) {
          const parsedTl = parseLength(tlAttr);
          const tlVal = parsedTl ? lengthToUser(parsedTl, el, 'x') : null;
          if (tlVal !== null && tlVal >= 0 && Number.isFinite(tlVal)) {
            const scaleGlyphs = (el.getAttribute('lengthAdjust') || '').trim().toLowerCase() === 'spacingandglyphs';
            textLengths.push({ start, end: chars.length, target: tlVal, scaleGlyphs });
          }
        }
      };
      gather(textEl, -1);
      // Trim trailing non-preserved spaces.
      while (chars.length && chars[chars.length - 1].ch === ' ' && !chars[chars.length - 1].preserve) {
        chars.pop();
      }
      for (const tl of textLengths) tl.end = Math.min(tl.end, chars.length);
      if (!chars.length) return chars;

      // Identify combining marks / dependent vowel signs as continuations of the preceding typographic character.
      const isCombiningMark = cp =>
        (cp >= 0x0300 && cp <= 0x036F) || (cp >= 0x1AB0 && cp <= 0x1AFF) ||
        (cp >= 0x1DC0 && cp <= 0x1DFF) || (cp >= 0x20D0 && cp <= 0x20FF) ||
        (cp >= 0xFE20 && cp <= 0xFE2F) ||
        (cp >= 0x0591 && cp <= 0x05BD) || cp === 0x05BF || (cp >= 0x05C1 && cp <= 0x05C2) ||
        (cp >= 0x05C4 && cp <= 0x05C5) || cp === 0x05C7 ||
        (cp >= 0x0610 && cp <= 0x061A) || (cp >= 0x064B && cp <= 0x065F) || cp === 0x0670 || (cp >= 0x06D6 && cp <= 0x06ED) ||
        (cp >= 0x0900 && cp <= 0x0903) || (cp >= 0x093A && cp <= 0x094F) || (cp >= 0x0951 && cp <= 0x0957) || (cp >= 0x0962 && cp <= 0x0963);
      for (let i = 0; i < chars.length; i++) {
        const c = chars[i];
        c.clusterStr = c.ch;
        c.isClusterCont = false;
        c.clusterBase = i;
        if (c.isLowSurrogate) {
          c.isClusterCont = true;
          c.clusterBase = i > 0 ? chars[i - 1].clusterBase : i;
          continue;
        }
        if (i > 0 && isCombiningMark(c.cp)) {
          const prevBaseIdx = chars[i - 1].clusterBase;
          const base = chars[prevBaseIdx];
          if (base && base.path === c.path && base.ch !== ' ') {
            c.isClusterCont = true;
            c.clusterBase = prevBaseIdx;
            base.clusterStr += c.ch;
          }
        }
      }

      // Measure each character's natural advance and metrics, then position in chunks.
      let penX = 0, penY = 0;
      const chunks = [];
      let curChunk = null;
      let lastEl = null, elWm = null, elFs = 16, elFont = null, elLs = 0, elWs = 0, elHasWs = false, elBaseShift = 0, elBaseKey = '';
      const elPropCache = new Map();
      for (let i = 0; i < chars.length; i++) {
        const c = chars[i];
        if (c.isLowSurrogate || c.isClusterCont) {
          const prev = chars[c.clusterBase];
          c.x0 = prev.x0; c.y0 = prev.y0; c.x1 = prev.x1; c.y1 = prev.y1;
          c.advance = 0; c.ascent = prev.ascent; c.descent = prev.descent;
          c.baseOffset = prev.baseOffset; c.rotation = prev.rotation;
          c.rendered = prev.rendered; c.wmInfo = prev.wmInfo; c.fs = prev.fs;
          c.extX = prev.extX; c.extY = prev.extY; c.extW = prev.extW; c.extH = prev.extH;
          if (curChunk) curChunk.end = i + 1;
          continue;
        }
        if (c.el !== lastEl) {
          lastEl = c.el;
          let ep = elPropCache.get(lastEl);
          if (!ep) {
            const wm = writingModeInfo(lastEl);
            const font = fontFor(lastEl);
            const fs = font.fs;
            const ls = cssLengthProp(lastEl, 'letter-spacing', 'x');
            const ws = cssLengthProp(lastEl, 'word-spacing', 'x');
            const baseKey = (prop(lastEl, 'dominant-baseline', 'auto') || 'auto').trim().toLowerCase();
            const baseShift = baselineOffset(lastEl, fs * 0.8, fs * 0.2, fs);
            ep = { wm, font, fs, ls, ws, hasWs: ws !== 0, baseKey, baseShift };
            elPropCache.set(lastEl, ep);
          }
          elWm = ep.wm; elFont = ep.font; elFs = ep.fs; elLs = ep.ls;
          elWs = ep.ws; elHasWs = ep.hasWs; elBaseKey = ep.baseKey; elBaseShift = ep.baseShift;
        }
        const wmInfo = elWm;
        const fs = elFs;
        const m = measureWithFont(c.el, c.clusterStr, elFont);
        const ls = elLs;
        const ws = (elHasWs && c.ch === ' ') ? elWs : 0;
        const baseAdv = (wmInfo.isHorizontal ? m.width : (wmInfo.isVertical && isUprightInVertical(c.cp) ? fs : m.width)) + ls + ws;
        const bOff = elBaseKey === 'auto' ? elBaseShift : baselineOffset(c.el, m.ascent, m.descent, fs);

        const explicit = c.x !== null || c.y !== null;
        const enteringPath = c.path >= 0 && (i === 0 || chars[i - 1].path !== c.path);
        const leavingPath = c.path < 0 && i > 0 && chars[i - 1].path >= 0;
        if (enteringPath) penX = 0;
        if (c.x !== null) penX = c.x;
        if (c.y !== null) penY = c.y;
        if (c.dx !== null) penX += c.dx;
        if (c.dy !== null) penY += c.dy;

        if (!curChunk || explicit || enteringPath || leavingPath) {
          curChunk = { start: i, end: i, anchorX: penX, anchorY: penY, el: c.el, wmInfo, path: c.path };
          chunks.push(curChunk);
        }
        curChunk.end = i + 1;

        c.wmInfo = wmInfo;
        c.fs = fs;
        c.ascent = m.ascent;
        c.descent = m.descent;
        c.baseOffset = bOff;
        c.advance = baseAdv;
        c.rendered = true;
        c.scaleX = 1;
        c.inlinePos = wmInfo.isHorizontal || c.path >= 0 ? penX : penY;
        c.x0 = penX;
        c.y0 = penY;
        if (wmInfo.isHorizontal || c.path >= 0) {
          penX += baseAdv;
          c.x1 = penX;
          c.y1 = penY;
        } else if (wmInfo.isSidewaysLr) {
          penY -= baseAdv;
          c.x1 = penX;
          c.y1 = penY;
        } else {
          penY += baseAdv;
          c.x1 = penX;
          c.y1 = penY;
        }
      }

      // Apply textLength adjustments (inner-to-outer).
      for (const tl of textLengths) {
        const indices = [];
        for (let i = tl.start; i < tl.end; i++) if (!chars[i].isLowSurrogate && !chars[i].isClusterCont) indices.push(i);
        if (!indices.length) continue;
        const first = chars[indices[0]], last = chars[indices[indices.length - 1]];
        const horiz = first.wmInfo.isHorizontal || first.path >= 0;
        const actual = horiz ? (last.x1 - first.x0) : Math.abs(last.y1 - first.y0);
        if (actual <= 1e-6) continue;
        const delta = tl.target - actual;
        if (tl.scaleGlyphs) {
          const sx = tl.target / actual;
          const originX = first.x0, originY = first.y0;
          for (const idx of indices) {
            const c = chars[idx];
            if (horiz) {
              c.x0 = originX + (c.x0 - originX) * sx;
              c.advance *= sx;
              c.x1 = c.x0 + c.advance;
            } else if (c.wmInfo.isSidewaysLr) {
              c.y0 = originY + (c.y0 - originY) * sx;
              c.advance *= sx;
              c.y1 = c.y0 - c.advance;
            } else {
              c.y0 = originY + (c.y0 - originY) * sx;
              c.advance *= sx;
              c.y1 = c.y0 + c.advance;
            }
            c.scaleX *= sx;
          }
        } else if (indices.length > 1) {
          const step = delta / (indices.length - 1);
          for (let k = 0; k < indices.length; k++) {
            const c = chars[indices[k]];
            const shift = step * k;
            if (horiz) { c.x0 += shift; c.x1 += shift; }
            else if (c.wmInfo.isSidewaysLr) { c.y0 -= shift; c.y1 -= shift; }
            else { c.y0 += shift; c.y1 += shift; }
          }
        }
        // Shift following characters in the same chunk.
        const chunk = chunks.find(ch => tl.end > ch.start && tl.end <= ch.end);
        if (chunk) {
          for (let i = tl.end; i < chunk.end; i++) {
            if (chars[i].isLowSurrogate || chars[i].isClusterCont) continue;
            if (horiz) { chars[i].x0 += delta; chars[i].x1 += delta; }
            else if (chars[i].wmInfo.isSidewaysLr) { chars[i].y0 -= delta; chars[i].y1 -= delta; }
            else { chars[i].y0 += delta; chars[i].y1 += delta; }
          }
        }
      }

      // Apply text-anchor per chunk, and RTL visual ordering for horizontal RTL chunks.
      for (const ch of chunks) {
        const anchor = (prop(ch.el, 'text-anchor') || 'start').trim().toLowerCase();
        const dir = (prop(ch.el, 'direction') || 'ltr').trim().toLowerCase();
        const effAnchor = dir === 'rtl' ? (anchor === 'start' ? 'end' : anchor === 'end' ? 'start' : 'middle') : anchor;
        let lastIdx = ch.end - 1;
        while (lastIdx >= ch.start && (chars[lastIdx].isLowSurrogate || chars[lastIdx].isClusterCont)) lastIdx--;
        if (lastIdx < ch.start) continue;
        const horiz = ch.wmInfo.isHorizontal || ch.path >= 0;
        const span = horiz ? (chars[lastIdx].x1 - ch.anchorX) : Math.abs(chars[lastIdx].y1 - ch.anchorY);
        if (effAnchor !== 'start') {
          const shift = effAnchor === 'middle' ? -span / 2 : -span;
          for (let i = ch.start; i < ch.end; i++) {
            if (chars[i].isLowSurrogate || chars[i].isClusterCont) continue;
            if (horiz) { chars[i].x0 += shift; chars[i].x1 += shift; }
            else if (ch.wmInfo.isSidewaysLr) { chars[i].y0 -= shift; chars[i].y1 -= shift; }
            else { chars[i].y0 += shift; chars[i].y1 += shift; }
          }
        }
        if (dir === 'rtl' && ch.wmInfo.isHorizontal && ch.path < 0) {
          // Mirror character intervals within the chunk span so RTL characters advance right-to-left.
          let minX = Infinity, maxX = -Infinity;
          for (let i = ch.start; i < ch.end; i++) {
            if (chars[i].isLowSurrogate || chars[i].isClusterCont) continue;
            if (chars[i].x0 < minX) minX = chars[i].x0;
            if (chars[i].x1 > maxX) maxX = chars[i].x1;
          }
          if (Number.isFinite(minX) && Number.isFinite(maxX)) {
            for (let i = ch.start; i < ch.end; i++) {
              if (chars[i].isLowSurrogate || chars[i].isClusterCont) continue;
              const ox0 = chars[i].x0, ox1 = chars[i].x1;
              chars[i].x0 = maxX - (ox0 - minX);
              chars[i].x1 = maxX - (ox1 - minX);
              chars[i].isRtl = true;
            }
          }
        }
      }

      // Finalize rotation, <textPath> placement, and glyph extent boxes.
      for (let i = 0; i < chars.length; i++) {
        const c = chars[i];
        if (c.isLowSurrogate || c.isClusterCont) {
          const prev = chars[c.clusterBase];
          c.x0 = prev.x0; c.y0 = prev.y0; c.x1 = prev.x1; c.y1 = prev.y1;
          c.rotation = prev.rotation; c.rendered = prev.rendered;
          c.extX = prev.extX; c.extY = prev.extY; c.extW = prev.extW; c.extH = prev.extH;
          continue;
        }
        const attrRot = c.rotate || 0;
        if (c.path >= 0) {
          const tp = paths[c.path];
          const midDist = tp.start + c.x0 + c.advance / 2;
          const hit = tp.valid ? tp.sample(midDist) : null;
          if (!hit) {
            c.rendered = false;
            c.rotation = attrRot;
            c.extX = 0; c.extY = 0; c.extW = 0; c.extH = 0;
          } else {
            let pathRot = hit.angle + attrRot;
            if (c.wmInfo.isSidewaysLr) pathRot += 180;
            else if (c.wmInfo.isVertical && baseOrientationRotation(c.wmInfo, c.cp) === 0) pathRot -= 90;
            c.rotation = pathRot;
            const radA = hit.angle * Math.PI / 180;
            const cosA = Math.cos(radA), sinA = Math.sin(radA);
            const halfAdv = c.advance / 2;
            c.x0 = hit.x - cosA * halfAdv;
            c.y0 = hit.y - sinA * halfAdv;
            c.x1 = hit.x + cosA * halfAdv;
            c.y1 = hit.y + sinA * halfAdv;
            const by = c.baseOffset;
            // Bounding box of the glyph cell rotated along the path tangent.
            const corners = [
              [-halfAdv, by - c.ascent], [halfAdv, by - c.ascent],
              [halfAdv, by + c.descent], [-halfAdv, by + c.descent],
            ].map(([lx, ly]) => [hit.x + lx * cosA - ly * sinA, hit.y + lx * sinA + ly * cosA]);
            let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
            for (const [cx, cy] of corners) {
              if (cx < minX) minX = cx; if (cy < minY) minY = cy;
              if (cx > maxX) maxX = cx; if (cy > maxY) maxY = cy;
            }
            c.extX = minX; c.extY = minY; c.extW = maxX - minX; c.extH = maxY - minY;
            c.localBox = { cx: hit.x, cy: hit.y, angle: hit.angle, x0: -halfAdv, y0: by - c.ascent, x1: halfAdv, y1: by + c.descent };
          }
        } else {
          const baseRot = baseOrientationRotation(c.wmInfo, c.cp);
          c.rotation = baseRot + attrRot;
          if (attrRot !== 0) {
            const baseAdvAngle = c.wmInfo.isHorizontal ? (c.isRtl ? 180 : 0) : (c.wmInfo.isSidewaysLr ? -90 : 90);
            const radA = (baseAdvAngle + attrRot) * Math.PI / 180;
            c.x1 = c.x0 + c.advance * Math.cos(radA);
            c.y1 = c.y0 + c.advance * Math.sin(radA);
          }
          if (c.wmInfo.isHorizontal) {
            const by = c.y0 + c.baseOffset;
            c.extX = c.isRtl ? c.x1 : c.x0;
            c.extY = by - c.ascent;
            c.extW = c.advance;
            c.extH = c.ascent + c.descent;
            c.localBox = { cx: c.extX, cy: by, angle: attrRot, x0: 0, y0: -c.ascent, x1: c.advance, y1: c.descent };
          } else if (c.wmInfo.isSidewaysLr) {
            c.extX = c.x0 - c.fs / 2;
            c.extY = c.y1;
            c.extW = c.fs;
            c.extH = c.advance;
            c.localBox = { cx: c.x0, cy: c.y0, angle: attrRot, x0: -c.fs / 2, y0: -c.advance, x1: c.fs / 2, y1: 0 };
          } else {
            c.extX = c.x0 - c.fs / 2;
            c.extY = c.y0;
            c.extW = c.fs;
            c.extH = c.advance;
            c.localBox = { cx: c.x0, cy: c.y0, angle: attrRot, x0: -c.fs / 2, y0: 0, x1: c.fs / 2, y1: c.advance };
          }
        }
      }
      return chars;
    }
    const textRoot = el => { for (let n = el; n && n.namespaceURI === SVG_NS; n = n.parentElement) if (n.localName === 'text') return n; return null; };
    let charsCacheVer = -1;
    let charsCache = new WeakMap();
    function charsOf(el) {
      if (domVersion) {
        const ver = domVersion();
        if (ver !== charsCacheVer) {
          charsCacheVer = ver;
          charsCache = new WeakMap();
        } else {
          const hit = charsCache.get(el);
          if (hit !== undefined) return hit;
        }
        const root = textRoot(el);
        const res = (!root || !connected(root) || !displayed(el))
          ? []
          : (el === root ? layoutTextChars(root) : layoutTextChars(root).filter(c => c.el === el || el.contains(c.el)));
        charsCache.set(el, res);
        return res;
      }
      const root = textRoot(el);
      if (!root || !connected(root) || !displayed(el)) return [];
      return layoutTextChars(root).filter(c => c.el === el || el.contains(c.el));
    }
    function textBox(el, m) {
      let b = null;
      for (const c of charsOf(el)) {
        if (!c.rendered || c.isLowSurrogate || c.isClusterCont) continue;
        b = union(b, rectBounds(c.extX, c.extY, c.extW, c.extH, m));
      }
      return b;
    }
    function charMetric(el, charnum, what) {
      const chars = charsOf(el), n = chars.length, i = toULong(charnum);
      if (i >= n) throw indexError(i, n);
      const c = chars[i];
      if (what === 'start') return new DOMPoint(Math.fround(c.x0), Math.fround(c.y0));
      if (what === 'end') return new DOMPoint(Math.fround(c.x1), Math.fround(c.y1));
      if (what === 'rotation') return Math.fround(c.rotation || 0);
      return new DOMRect(Math.fround(c.extX), Math.fround(c.extY), Math.fround(c.extW), Math.fround(c.extH));
    }
    function charNumAt(el, point) {
      if (point === null || point === undefined) return -1;
      const px = Number(point.x || 0), py = Number(point.y || 0);
      if (!Number.isFinite(px) || !Number.isFinite(py)) return -1;
      const chars = charsOf(el);
      // Reverse document order so last-drawn glyph wins on overlap.
      for (let i = chars.length - 1; i >= 0; i--) {
        const c = chars[i];
        if (!c.rendered || c.isLowSurrogate || c.isClusterCont) continue;
        const lb = c.localBox;
        if (lb) {
          const dx = px - lb.cx, dy = py - lb.cy;
          const radA = -(lb.angle || 0) * Math.PI / 180;
          const cosA = Math.cos(radA), sinA = Math.sin(radA);
          const lx = dx * cosA - dy * sinA;
          const ly = dx * sinA + dy * cosA;
          if (lx >= lb.x0 && lx < lb.x1 && ly >= lb.y0 && ly <= lb.y1) return i;
        } else {
          if (px >= c.extX && px < c.extX + c.extW && py >= c.extY && py <= c.extY + c.extH) return i;
        }
      }
      return -1;
    }
    function selectChars(el, charnum, nchars) {
      const chars = charsOf(el), n = chars.length;
      const start = toULong(charnum), count = toULong(nchars);
      if (start >= n) throw indexError(start, n);
      const end = Math.min(start + count, n);
      const doc = el.ownerDocument || global.document;
      const sel = typeof global.getSelection === 'function' ? global.getSelection() : (doc && typeof doc.getSelection === 'function' ? doc.getSelection() : null);
      if (!doc || !sel || typeof doc.createRange !== 'function') return;
      const range = doc.createRange();
      const first = chars[start];
      if (end <= start) {
        range.setStart(first.node, first.offset);
        range.setEnd(first.node, first.offset);
      } else {
        const last = chars[end - 1];
        range.setStart(first.node, first.offset);
        range.setEnd(last.node, last.offset + 1);
      }
      sel.removeAllRanges();
      sel.addRange(range);
    }

    // ----- SMIL 3.0 / SVG 2 Animation Engine ---------------------------------------------------
    const SMIL_TAGS = new Set(['animate', 'set', 'animateTransform', 'animateMotion', 'animateColor']);
    const smilTimelines = new WeakMap();
    const smilAnimData = new WeakMap();
    const smilEventBindings = new WeakMap();
    const smilActiveSvgs = new Set(); // weak-ish: cleaned when disconnected
    let smilSamplingDepth = 0;

    function nowMs() {
      return global.performance && typeof global.performance.now === 'function' ? global.performance.now() : Date.now();
    }
    let outerSvgCacheVer = -1;
    let outerSvgCache = new WeakMap();
    function outermostSvg(el) {
      if (!el) return null;
      if (treeVersion) {
        const ver = treeVersion();
        if (ver !== outerSvgCacheVer) {
          outerSvgCacheVer = ver;
          outerSvgCache = new WeakMap();
        } else {
          const hit = outerSvgCache.get(el);
          if (hit !== undefined) return hit;
        }
        let top = isSvg(el, 'svg') ? el : null;
        for (let n = el.parentNode; n && n.nodeType === 1; n = n.parentNode) {
          if (isSvg(n, 'svg')) top = n;
          else if (n.namespaceURI !== SVG_NS || n.localName === 'foreignObject') break;
        }
        outerSvgCache.set(el, top);
        return top;
      }
      let top = isSvg(el, 'svg') ? el : null;
      for (let n = el.parentNode; n && n.nodeType === 1; n = n.parentNode) {
        if (isSvg(n, 'svg')) top = n;
        else if (n.namespaceURI !== SVG_NS || n.localName === 'foreignObject') break;
      }
      return top;
    }
    function timelineOf(svg) {
      let tl = smilTimelines.get(svg);
      if (!tl) {
        tl = { started: false, paused: false, baseTime: 0, startWallMs: nowMs(), lastEventTime: -1, timerId: null };
        smilTimelines.set(svg, tl);
      }
      return tl;
    }
    function animDataOf(anim) {
      let d = smilAnimData.get(anim);
      if (!d) {
        d = { extraBegins: [], extraEnds: [], intervals: [], firedBegins: new Set(), firedEnds: new Set(), firedRepeats: new Set(), activeInterval: null, wasConnected: false };
        smilAnimData.set(anim, d);
      }
      return d;
    }
    function addFinite(a, b) {
      if (!Number.isFinite(a) || !Number.isFinite(b)) return a + b;
      const s = a + b;
      return Number.isFinite(s) ? s : (s > 0 ? FLT_MAX : -FLT_MAX);
    }
    function smilPassesCond(anim, svg) {
      for (let n = anim; n && n.nodeType === 1; n = n.parentElement) {
        if (n.namespaceURI === SVG_NS) {
          const reqExt = n.getAttribute('requiredExtensions');
          if (reqExt != null && trimWsp(reqExt) !== '') return false;
          const sysLang = n.getAttribute('systemLanguage');
          if (sysLang != null) {
            const langs = sysLang.split(',').map(s => trimWsp(s).toLowerCase()).filter(Boolean);
            const navLang = (global.navigator && global.navigator.language ? String(global.navigator.language) : 'en').toLowerCase();
            if (!langs.length || !langs.some(l => navLang === l || navLang.startsWith(l + '-'))) return false;
          }
        }
        if (n === svg) break;
      }
      return true;
    }
    function smilGetCurrentTime(el) {
      const svg = outermostSvg(el);
      if (!svg) return 0;
      const tl = timelineOf(svg);
      if (!tl.started || tl.paused) return Math.fround(tl.baseTime);
      return Math.fround(tl.baseTime + Math.max(0, (nowMs() - tl.startWallMs) / 1000));
    }
    function smilPause(svg) {
      const outer = outermostSvg(svg);
      if (!outer) return;
      const tl = timelineOf(outer);
      if (!tl.paused) {
        tl.baseTime = smilGetCurrentTime(outer);
        tl.paused = true;
        if (tl.timerId !== null && typeof global.clearTimeout === 'function') {
          global.clearTimeout(tl.timerId);
          tl.timerId = null;
        }
      }
    }
    function smilUnpause(svg) {
      const outer = outermostSvg(svg);
      if (!outer) return;
      const tl = timelineOf(outer);
      if (tl.paused) {
        tl.paused = false;
        tl.startWallMs = nowMs();
        if (tl.started) smilScheduleNext(outer);
      }
    }
    function smilIsPaused(svg) {
      const outer = outermostSvg(svg);
      return outer ? !!timelineOf(outer).paused : false;
    }
    function smilSetCurrentTime(svg, seconds) {
      const outer = outermostSvg(svg);
      if (!outer) return;
      const t = seconds < 0 ? 0 : seconds;
      const tl = timelineOf(outer);
      const prevT = tl.lastEventTime;
      tl.started = true;
      tl.baseTime = t;
      tl.startWallMs = nowMs();
      smilSyncTimeline(outer, prevT, t, true);
      if (setSvgTime) { try { setSvgTime(outer, t); } catch (e) {} }
      if (!tl.paused) smilScheduleNext(outer);
    }

    // Clock-value parsing (SMIL 3.0 §5.4.1)
    function parseClockValue(raw, allowSigned) {
      if (raw == null) return null;
      let s = trimWsp(String(raw));
      if (!s) return null;
      if (s === 'indefinite') return Infinity;
      let sign = 1;
      if (allowSigned && (s[0] === '+' || s[0] === '-')) {
        if (s[0] === '-') sign = -1;
        s = trimWsp(s.slice(1));
      }
      // Full clock: hh:mm:ss(.fff) or partial clock: mm:ss(.fff)
      let m = /^(\d+):(\d{2}):(\d{2}(?:\.\d+)?)$/.exec(s);
      if (m) {
        const hh = Number(m[1]), mm = Number(m[2]), ss = Number(m[3]);
        if (mm >= 60 || ss >= 60) return null;
        return sign * (hh * 3600 + mm * 60 + ss);
      }
      m = /^(\d{2}):(\d{2}(?:\.\d+)?)$/.exec(s);
      if (m) {
        const mm = Number(m[1]), ss = Number(m[2]);
        if (mm >= 60 || ss >= 60) return null;
        return sign * (mm * 60 + ss);
      }
      // Timecount: <digits>(.<digits>)?(h|min|s|ms)?
      m = /^(\d+(?:\.\d+)?|\.\d+)(h|min|s|ms)?$/.exec(s);
      if (m) {
        const n = Number(m[1]);
        if (!Number.isFinite(n)) return null;
        const unit = m[2] || 's';
        const mult = unit === 'h' ? 3600 : unit === 'min' ? 60 : unit === 'ms' ? 0.001 : 1;
        return sign * n * mult;
      }
      return null;
    }

    function splitUnescapedDot(base) {
      let dotIdx = -1;
      for (let i = 0; i < base.length; i++) {
        if (base[i] === '\\') { i++; continue; }
        if (base[i] === '.') dotIdx = i;
      }
      if (dotIdx < 0) return [null, base];
      const rawId = base.slice(0, dotIdx);
      const id = rawId.replace(/\\(.)/g, '$1');
      return [id, base.slice(dotIdx + 1)];
    }

    function parseTimeSpec(raw) {
      const s = trimWsp(raw);
      if (!s) return null;
      if (s === 'indefinite') return { kind: 'indefinite' };
      const clk = parseClockValue(s, true);
      if (clk !== null) return { kind: 'offset', time: clk };
      // accessKey(x)[+/-offset] (case-insensitive per SVG/SMIL)
      let m = /^access[Kk]ey\((.)\)(?:\s*([+-]\s*.+))?$/.exec(s);
      if (m) {
        const off = m[2] ? parseClockValue(m[2], true) : 0;
        return off === null ? null : { kind: 'accessKey', key: m[1], offset: off };
      }
      // Optional trailing offset: split at last '+' or '-' outside parens
      let base = s, offset = 0;
      const offMatch = /^(.+?)\s*([+-])\s*([^+-]+)$/.exec(s);
      if (offMatch) {
        const parsedOff = parseClockValue(offMatch[2] + offMatch[3], true);
        if (parsedOff !== null) {
          base = trimWsp(offMatch[1]);
          offset = parsedOff;
        }
      }
      const [id, evPart] = splitUnescapedDot(base);
      // repeat(n) or id.repeat(n)
      m = /^repeat\((\d+)\)$/.exec(evPart);
      if (m) return { kind: 'repeat', id, iteration: Number(m[1]), offset };
      // id.begin or id.end
      if (id && (evPart === 'begin' || evPart === 'end')) {
        return { kind: 'syncbase', id, event: evPart, offset };
      }
      // id.eventName or eventName
      if (/^[A-Za-z_][\w:-]*$/.test(evPart)) {
        return { kind: 'event', id, event: evPart, offset };
      }
      return null;
    }

    function parseTimeList(attrVal) {
      if (attrVal == null) return null;
      const parts = String(attrVal).split(';');
      const out = [];
      for (const p of parts) {
        const t = trimWsp(p);
        if (!t) continue;
        const spec = parseTimeSpec(t);
        if (spec) out.push(spec);
      }
      return out;
    }

    const smilAnimCache = new WeakMap();
    function collectAnims(svg) {
      if (treeVersion) {
        const ver = treeVersion();
        const cached = smilAnimCache.get(svg);
        if (cached && cached.ver === ver) return cached.list;
        const list = [];
        const walk = n => {
          for (let c = n.firstElementChild; c; c = c.nextElementSibling) {
            if (c.namespaceURI === SVG_NS && SMIL_TAGS.has(c.localName)) list.push(c);
            if (c.firstElementChild) walk(c);
          }
        };
        walk(svg);
        smilAnimCache.set(svg, { ver, list });
        return list;
      }
      const list = [];
      const walk = n => {
        for (let c = n.firstElementChild; c; c = c.nextElementSibling) {
          if (c.namespaceURI === SVG_NS && SMIL_TAGS.has(c.localName)) list.push(c);
          if (c.firstElementChild) walk(c);
        }
      };
      walk(svg);
      return list;
    }

    function simpleDurationOf(anim) {
      const raw = anim.getAttribute('dur');
      if (raw == null) return Infinity;
      const s = trimWsp(raw);
      if (!s || s === 'indefinite' || s === 'media') return Infinity;
      const v = parseClockValue(s, false);
      return v !== null && v > 0 ? v : Infinity;
    }

    function smilGetSimpleDuration(anim) {
      const d = simpleDurationOf(anim);
      if (!Number.isFinite(d)) throw new DOMException('The simple duration is not determined.', 'NotSupportedError');
      return Math.fround(d);
    }

    function activeDurationOf(anim, simpleDur) {
      const rcRaw = anim.getAttribute('repeatCount');
      const rdRaw = anim.getAttribute('repeatDur');
      let rc = null, rd = null;
      if (rcRaw != null) {
        const s = trimWsp(rcRaw);
        if (s === 'indefinite') rc = Infinity;
        else { const n = parseNumber(s); if (n !== null && n > 0) rc = n; }
      }
      if (rdRaw != null) {
        const v = parseClockValue(rdRaw, false);
        if (v !== null && v > 0) rd = v;
      }
      let pad;
      const mulDur = (d, c) => {
        if (d === Infinity || c === Infinity) return Infinity;
        const p = d * c;
        return Number.isFinite(p) ? p : FLT_MAX;
      };
      if (rc === null && rd === null) pad = simpleDur;
      else if (rc !== null && rd === null) pad = mulDur(simpleDur, rc);
      else if (rc === null && rd !== null) pad = rd;
      else pad = Math.min(mulDur(simpleDur, rc), rd);
      let minD = 0, maxD = Infinity;
      const minRaw = anim.getAttribute('min');
      if (minRaw != null) { const v = parseClockValue(minRaw, false); if (v !== null && v >= 0 && Number.isFinite(v)) minD = v; }
      const maxRaw = anim.getAttribute('max');
      if (maxRaw != null) { const v = parseClockValue(maxRaw, false); if (v !== null && v > 0) maxD = v; }
      if (maxD < minD) { minD = 0; maxD = Infinity; }
      return Math.max(minD, Math.min(maxD, pad));
    }

    function ensureEventBindings(svg, anims) {
      const doc = svg.ownerDocument;
      for (const anim of anims) {
        const target = anim.targetElement;
        let bound = smilEventBindings.get(anim);
        if (!bound) { bound = new Map(); smilEventBindings.set(anim, bound); }
        const want = new Map();
        for (const isEnd of [false, true]) {
          const specs = parseTimeList(anim.getAttribute(isEnd ? 'end' : 'begin')) || [];
          for (const sp of specs) {
            if (sp.kind !== 'event') continue;
            const evTarget = sp.id ? (doc ? doc.getElementById(sp.id) : null) : target;
            if (!evTarget) continue;
            const key = (isEnd ? 'E:' : 'B:') + (sp.id || '') + ':' + sp.event + ':' + sp.offset;
            want.set(key, { evTarget, event: sp.event, offset: sp.offset, isEnd });
          }
        }
        // Remove stale bindings
        for (const [key, rec] of bound) {
          if (!want.has(key) || want.get(key).evTarget !== rec.evTarget) {
            rec.evTarget.removeEventListener(rec.event, rec.fn);
            bound.delete(key);
          }
        }
        // Add new bindings
        for (const [key, spec] of want) {
          if (bound.has(key)) continue;
          const fn = () => {
            if (!connected(anim)) return;
            const outer = outermostSvg(anim);
            if (!outer) return;
            const t = smilGetCurrentTime(outer) + spec.offset;
            const data = animDataOf(anim);
            if (spec.isEnd) data.extraEnds.push(t);
            else data.extraBegins.push(t);
            const tl = timelineOf(outer);
            tl.started = true;
            const cur = smilGetCurrentTime(outer);
            smilSyncTimeline(outer, tl.lastEventTime, cur, false);
            if (!tl.paused) smilScheduleNext(outer);
          };
          spec.evTarget.addEventListener(spec.event, fn);
          bound.set(key, { evTarget: spec.evTarget, event: spec.event, fn });
        }
      }
    }

    function buildIntervalsForAnim(anim, beginTimes, endTimes, hasEndAttr) {
      const simpleDur = simpleDurationOf(anim);
      const activeDur = activeDurationOf(anim, simpleDur);
      const restart = trimWsp(anim.getAttribute('restart') || 'always');
      const sortedBegins = beginTimes.filter(Number.isFinite).sort((a, b) => a - b);
      const sortedEnds = endTimes.filter(Number.isFinite).sort((a, b) => a - b);
      const intervals = [];
      let prevEnd = -Infinity;
      for (let i = 0; i < sortedBegins.length; i++) {
        const b = sortedBegins[i];
        if (intervals.length > 0) {
          if (restart === 'never') break;
          if (restart === 'whenNotActive' && b < prevEnd) continue;
          if (restart === 'always' && b < prevEnd) {
            // Truncate previous interval at new begin time
            const prev = intervals[intervals.length - 1];
            if (b === prev.begin) continue;
            prev.end = b;
            prevEnd = b;
          }
        }
        let e = addFinite(b, activeDur);
        if (hasEndAttr) {
          // Find first end >= b
          let foundEnd = null;
          for (let j = 0; j < sortedEnds.length; j++) {
            if (sortedEnds[j] >= b) { foundEnd = sortedEnds[j]; break; }
          }
          if (foundEnd !== null) e = Math.min(e, foundEnd);
          else if (!Number.isFinite(activeDur) && sortedEnds.length > 0) {
            // All explicit ends are < b; still indefinite unless no valid end
            e = Infinity;
          }
        }
        if (e < b) continue;
        intervals.push({ begin: b, end: e, simpleDur, activeDur });
        prevEnd = e;
        if (intervals.length >= 64) break;
      }
      return intervals;
    }

    function computeAllIntervals(svg) {
      const anims = collectAnims(svg);
      if (anims.length === 0) return anims;
      ensureEventBindings(svg, anims);
      const byId = new Map();
      for (const a of anims) {
        const id = a.getAttribute('id');
        if (id && !byId.has(id)) byId.set(id, a);
      }
      const beginSpecs = anims.map(a => {
        const raw = a.getAttribute('begin');
        return raw === null ? [{ kind: 'offset', time: 0 }] : (parseTimeList(raw) || []);
      });
      const endSpecs = anims.map(a => {
        const raw = a.getAttribute('end');
        return raw === null ? null : (parseTimeList(raw) || []);
      });
      // Fixed-point resolution for syncbases
      for (let iter = 0; iter < 12; iter++) {
        let changed = false;
        for (let i = 0; i < anims.length; i++) {
          const anim = anims[i];
          const data = animDataOf(anim);
          const bTimes = data.extraBegins.slice();
          for (const sp of beginSpecs[i]) {
            if (sp.kind === 'offset') bTimes.push(sp.time);
            else if (sp.kind === 'syncbase') {
              const ref = byId.get(sp.id);
              if (ref) {
                for (const iv of animDataOf(ref).intervals) {
                  const t = sp.event === 'begin' ? iv.begin : iv.end;
                  if (Number.isFinite(t)) bTimes.push(addFinite(t, sp.offset));
                }
              }
            } else if (sp.kind === 'repeat') {
              const ref = sp.id ? byId.get(sp.id) : anim;
              if (ref) {
                for (const iv of animDataOf(ref).intervals) {
                  if (Number.isFinite(iv.simpleDur) && sp.iteration >= 1) {
                    const rt = addFinite(iv.begin, sp.iteration * iv.simpleDur);
                    if (rt < iv.end) bTimes.push(addFinite(rt, sp.offset));
                  }
                }
              }
            }
          }
          const eTimes = data.extraEnds.slice();
          if (endSpecs[i]) {
            for (const sp of endSpecs[i]) {
              if (sp.kind === 'offset') eTimes.push(sp.time);
              else if (sp.kind === 'syncbase') {
                const ref = byId.get(sp.id);
                if (ref) {
                  for (const iv of animDataOf(ref).intervals) {
                    const t = sp.event === 'begin' ? iv.begin : iv.end;
                    if (Number.isFinite(t)) eTimes.push(addFinite(t, sp.offset));
                  }
                }
              } else if (sp.kind === 'repeat') {
                const ref = sp.id ? byId.get(sp.id) : anim;
                if (ref) {
                  for (const iv of animDataOf(ref).intervals) {
                    if (Number.isFinite(iv.simpleDur) && sp.iteration >= 1) {
                      const rt = addFinite(iv.begin, sp.iteration * iv.simpleDur);
                      if (rt < iv.end) eTimes.push(addFinite(rt, sp.offset));
                    }
                  }
                }
              }
            }
          }
          const next = smilPassesCond(anim, svg) ? buildIntervalsForAnim(anim, bTimes, eTimes, endSpecs[i] !== null) : [];
          const prev = data.intervals;
          if (next.length !== prev.length || next.some((iv, k) => iv.begin !== prev[k].begin || iv.end !== prev[k].end)) {
            data.intervals = next;
            changed = true;
          }
        }
        if (!changed) break;
      }
      return anims;
    }

    function smilGetStartTime(anim) {
      const svg = outermostSvg(anim);
      if (!svg) throw new DOMException('No current interval.', 'InvalidStateError');
      computeAllIntervals(svg);
      const t = smilGetCurrentTime(svg);
      const intervals = animDataOf(anim).intervals;
      // Current interval: earliest interval that hasn't ended yet (end > t)
      for (const iv of intervals) {
        if (t < iv.end || (iv.begin === iv.end && t === iv.begin)) return clampF(iv.begin);
      }
      throw new DOMException('No current interval.', 'InvalidStateError');
    }

    function smilBeginElementAt(anim, offset) {
      const svg = outermostSvg(anim);
      if (!svg) return;
      const tl = timelineOf(svg);
      const cur = smilGetCurrentTime(svg);
      const t = cur + offset;
      animDataOf(anim).extraBegins.push(t);
      if (tl.started || offset <= 0) {
        smilSyncTimeline(svg, tl.lastEventTime, cur, false);
        if (!tl.paused) smilScheduleNext(svg);
      }
    }

    function smilEndElementAt(anim, offset) {
      const svg = outermostSvg(anim);
      if (!svg) return;
      const tl = timelineOf(svg);
      const cur = smilGetCurrentTime(svg);
      const t = cur + offset;
      animDataOf(anim).extraEnds.push(t);
      if (tl.started) {
        smilSyncTimeline(svg, tl.lastEventTime, cur, false);
        if (!tl.paused) smilScheduleNext(svg);
      }
    }

    const smilEventQueue = [];
    let smilEventFlushScheduled = false;
    function dispatchTimeEvent(anim, type, detail) {
      const ev = new global.Event(type, { bubbles: false, cancelable: false });
      try {
        Object.defineProperty(ev, 'detail', { value: detail || 0, enumerable: true, configurable: true });
        Object.defineProperty(ev, 'view', { value: global, enumerable: true, configurable: true });
      } catch (e) {}
      anim.dispatchEvent(ev);
    }
    function enqueueTimeEvents(evts) {
      if (!evts.length) return;
      for (const e of evts) smilEventQueue.push(e);
      if (!smilEventFlushScheduled) {
        smilEventFlushScheduled = true;
        const flush = () => {
          smilEventFlushScheduled = false;
          const batch = smilEventQueue.splice(0, smilEventQueue.length);
          for (const e of batch) {
            if (connected(e.anim)) dispatchTimeEvent(e.anim, e.type, e.detail);
          }
        };
        if (typeof global.setTimeout === 'function') global.setTimeout(flush, 0);
        else flush();
      }
    }

    function activeIntervalAt(intervals, t) {
      for (let k = 0; k < intervals.length; k++) {
        const iv = intervals[k];
        if (iv.begin <= t && t < iv.end) return iv;
      }
      return null;
    }

    function smilSyncTimeline(svg, prevT, newT, isSeek) {
      const tl = timelineOf(svg);
      let anims = collectAnims(svg);
      if (isSeek && newT < prevT) {
        // SMIL 3.0 §5.4.3: seeking backwards before an element's current interval
        // begin clears stale script-created dynamic instance times.
        let clearedAny = false;
        for (const a of anims) {
          const d = animDataOf(a);
          const curIv = d.activeInterval || activeIntervalAt(d.intervals, prevT);
          if (d.extraBegins.length || d.extraEnds.length) {
            if (!curIv || newT < curIv.begin) {
              d.extraBegins.length = 0;
              d.extraEnds.length = 0;
              clearedAny = true;
            }
          }
        }
        if (clearedAny) anims = computeAllIntervals(svg);
        else anims = computeAllIntervals(svg);
      } else {
        anims = computeAllIntervals(svg);
      }

      const events = [];
      if (isSeek) {
        // Check which anims have repeat(n) dependents so seeking over repeats can coalesce 1 repeatEvent.
        const repeatSources = new Set();
        for (const a of anims) {
          for (const attrN of ['begin', 'end']) {
            const specs = parseTimeList(a.getAttribute(attrN)) || [];
            for (const sp of specs) {
              if (sp.kind === 'repeat' && sp.iteration >= 1) {
                if (sp.id) repeatSources.add(sp.id);
              }
            }
          }
        }
        for (let idx = 0; idx < anims.length; idx++) {
          const a = anims[idx];
          const d = animDataOf(a);
          const prevIv = d.activeInterval;
          const newIv = activeIntervalAt(d.intervals, newT);
          const sameIv = prevIv && newIv && prevIv.begin === newIv.begin && prevIv.end === newIv.end;
          if (!sameIv) {
            if (prevIv) {
              events.push({ time: newT, order: 0, idx, type: 'endEvent', anim: a, detail: 0 });
            }
            if (newIv) {
              events.push({ time: newT, order: 1, idx, type: 'beginEvent', anim: a, detail: 0 });
            }
          }
          // Coalesce a single repeatEvent when seeking forward into a repeat iteration of a repeat(n) source.
          const aid = a.getAttribute('id');
          if (newT > prevT && newIv && aid && repeatSources.has(aid) && Number.isFinite(newIv.simpleDur) && newIv.simpleDur > 0) {
            const rep = Math.floor((newT - newIv.begin + 1e-9) / newIv.simpleDur);
            if (rep >= 1) {
              events.push({ time: newIv.begin + rep * newIv.simpleDur, order: 0, idx, type: 'repeatEvent', anim: a, detail: rep });
            }
          }
          d.activeInterval = newIv;
          // Sync fired sets to newT so subsequent playback does not double-fire past events.
          d.firedBegins.clear();
          d.firedEnds.clear();
          d.firedRepeats.clear();
          for (let k = 0; k < d.intervals.length; k++) {
            const iv = d.intervals[k];
            if (iv.begin <= newT) d.firedBegins.add(k + ':' + iv.begin);
            if (Number.isFinite(iv.end) && iv.end <= newT) d.firedEnds.add(k + ':' + iv.end);
            if (Number.isFinite(iv.simpleDur) && iv.simpleDur > 0 && iv.begin < newT) {
              const maxRep = Math.min(64, Math.floor((Math.min(newT, iv.end) - iv.begin + 1e-9) / iv.simpleDur));
              for (let r = 1; r <= maxRep; r++) {
                const rt = iv.begin + r * iv.simpleDur;
                if (rt < iv.end - 1e-9 && rt <= newT) d.firedRepeats.add(k + ':' + r);
              }
            }
          }
        }
        tl.lastEventTime = newT;
        events.sort((a, b) => a.time - b.time || a.order - b.order || a.idx - b.idx);
        enqueueTimeEvents(events);
        return;
      }

      for (let idx = 0; idx < anims.length; idx++) {
        const a = anims[idx];
        const d = animDataOf(a);
        for (let k = 0; k < d.intervals.length; k++) {
          const iv = d.intervals[k];
          const bKey = k + ':' + iv.begin;
          if (iv.begin <= newT && !d.firedBegins.has(bKey)) {
            d.firedBegins.add(bKey);
            events.push({ time: iv.begin, order: 0, idx, type: 'beginEvent', anim: a, detail: 0 });
          }
          if (Number.isFinite(iv.simpleDur) && iv.simpleDur > 0 && iv.begin < newT) {
            const maxRep = Math.min(64, Math.floor((Math.min(newT, iv.end) - iv.begin + 1e-9) / iv.simpleDur));
            for (let r = 1; r <= maxRep; r++) {
              const rt = iv.begin + r * iv.simpleDur;
              if (rt < iv.end - 1e-9 && rt <= newT) {
                const rKey = k + ':' + r;
                if (!d.firedRepeats.has(rKey)) {
                  d.firedRepeats.add(rKey);
                  events.push({ time: rt, order: 1, idx, type: 'repeatEvent', anim: a, detail: r });
                }
              }
            }
          }
          const eKey = k + ':' + iv.end;
          if (Number.isFinite(iv.end) && iv.end <= newT && !d.firedEnds.has(eKey)) {
            d.firedEnds.add(eKey);
            events.push({ time: iv.end, order: 2, idx, type: 'endEvent', anim: a, detail: 0 });
          }
        }
        d.activeInterval = activeIntervalAt(d.intervals, newT);
      }
      tl.lastEventTime = newT;
      events.sort((a, b) => a.time - b.time || a.order - b.order || a.idx - b.idx);
      enqueueTimeEvents(events);
    }

    function smilScheduleNext(svg) {
      const tl = timelineOf(svg);
      if (tl.timerId !== null && typeof global.clearTimeout === 'function') {
        global.clearTimeout(tl.timerId);
        tl.timerId = null;
      }
      if (tl.paused || !tl.started || !connected(svg) || typeof global.setTimeout !== 'function') return;
      const anims = computeAllIntervals(svg);
      const cur = smilGetCurrentTime(svg);
      let nextTime = Infinity;
      for (const a of anims) {
        const d = animDataOf(a);
        for (let k = 0; k < d.intervals.length; k++) {
          const iv = d.intervals[k];
          if (iv.begin > cur && !d.firedBegins.has(k + ':' + iv.begin)) nextTime = Math.min(nextTime, iv.begin);
          else if (iv.begin <= cur && !d.firedBegins.has(k + ':' + iv.begin)) nextTime = Math.min(nextTime, cur);
          if (Number.isFinite(iv.simpleDur) && iv.simpleDur > 0 && cur < iv.end) {
            const nextRep = Math.max(1, Math.floor((Math.max(0, cur - iv.begin)) / iv.simpleDur) + 1);
            const rt = iv.begin + nextRep * iv.simpleDur;
            if (rt < iv.end - 1e-9 && !d.firedRepeats.has(k + ':' + nextRep)) nextTime = Math.min(nextTime, rt);
          }
          if (Number.isFinite(iv.end) && !d.firedEnds.has(k + ':' + iv.end)) {
            if (iv.end > cur) nextTime = Math.min(nextTime, iv.end);
            else nextTime = Math.min(nextTime, cur);
          }
        }
      }
      if (!Number.isFinite(nextTime) || nextTime - cur > 30) return;
      const delayMs = Math.max(1, Math.ceil((nextTime - cur) * 1000));
      tl.timerId = global.setTimeout(() => {
        tl.timerId = null;
        if (tl.paused || !connected(svg)) return;
        const nowT = smilGetCurrentTime(svg);
        smilSyncTimeline(svg, tl.lastEventTime, nowT, false);
        smilScheduleNext(svg);
      }, delayMs);
    }

    function smilStartAll(doc) {
      if (!doc || !doc.documentElement) return;
      const svgs = [];
      const walk = n => {
        if (isSvg(n, 'svg')) { svgs.push(n); return; }
        for (let c = n.firstElementChild; c; c = c.nextElementSibling) walk(c);
      };
      walk(doc.documentElement);
      for (const svg of svgs) {
        const tl = timelineOf(svg);
        if (!tl.started) {
          tl.started = true;
          tl.startWallMs = nowMs();
          smilSyncTimeline(svg, -1, tl.baseTime, false);
          if (!tl.paused) smilScheduleNext(svg);
        }
      }
    }
    if (global && typeof global.addEventListener === 'function') {
      global.addEventListener('load', () => smilStartAll(global.document));
    }

    // ----- SMIL Color Parsing & Interpolation ---------------------------------------------------
    const NAMED_COLORS = {
      aliceblue: [240,248,255], antiquewhite: [250,235,215], aqua: [0,255,255], aquamarine: [127,255,212],
      azure: [240,255,255], beige: [245,245,220], bisque: [255,228,196], black: [0,0,0],
      blanchedalmond: [255,235,205], blue: [0,0,255], blueviolet: [138,43,226], brown: [165,42,42],
      burlywood: [222,184,135], cadetblue: [95,158,160], chartreuse: [127,255,0], chocolate: [210,105,30],
      coral: [255,127,80], cornflowerblue: [100,149,237], cornsilk: [255,248,220], crimson: [220,20,60],
      cyan: [0,255,255], darkblue: [0,0,139], darkcyan: [0,139,139], darkgoldenrod: [184,134,11],
      darkgray: [169,169,169], darkgreen: [0,100,0], darkgrey: [169,169,169], darkkhaki: [189,183,107],
      darkmagenta: [139,0,139], darkolivegreen: [85,107,47], darkorange: [255,140,0], darkorchid: [153,50,204],
      darkred: [139,0,0], darksalmon: [233,150,122], darkseagreen: [143,188,143], darkslateblue: [72,61,139],
      darkslategray: [47,79,79], darkslategrey: [47,79,79], darkturquoise: [0,206,209], darkviolet: [148,0,211],
      deeppink: [255,20,147], deepskyblue: [0,191,255], dimgray: [105,105,105], dimgrey: [105,105,105],
      dodgerblue: [30,144,255], firebrick: [178,34,34], floralwhite: [255,250,240], forestgreen: [34,139,34],
      fuchsia: [255,0,255], gainsboro: [220,220,220], ghostwhite: [248,248,255], gold: [255,215,0],
      goldenrod: [218,165,32], gray: [128,128,128], green: [0,128,0], greenyellow: [173,255,47],
      grey: [128,128,128], honeydew: [240,255,240], hotpink: [255,105,180], indianred: [205,92,92],
      indigo: [75,0,130], ivory: [255,255,240], khaki: [240,230,140], lavender: [230,230,250],
      lavenderblush: [255,240,245], lawngreen: [124,252,0], lemonchiffon: [255,250,205], lightblue: [173,216,230],
      lightcoral: [240,128,128], lightcyan: [224,255,255], lightgoldenrodyellow: [250,250,210], lightgray: [211,211,211],
      lightgreen: [144,238,144], lightgrey: [211,211,211], lightpink: [255,182,193], lightsalmon: [255,160,122],
      lightseagreen: [32,178,170], lightskyblue: [135,206,250], lightslategray: [119,136,153], lightslategrey: [119,136,153],
      lightsteelblue: [176,196,222], lightyellow: [255,255,224], lime: [0,255,0], limegreen: [50,205,50],
      linen: [250,240,230], magenta: [255,0,255], maroon: [128,0,0], mediumaquamarine: [102,205,170],
      mediumblue: [0,0,205], mediumorchid: [186,85,211], mediumpurple: [147,112,219], mediumseagreen: [60,179,113],
      mediumslateblue: [123,104,238], mediumspringgreen: [0,250,154], mediumturquoise: [72,209,204], mediumvioletred: [199,21,133],
      midnightblue: [25,25,112], mintcream: [245,255,250], mistyrose: [255,228,225], moccasin: [255,228,181],
      navajowhite: [255,222,173], navy: [0,0,128], oldlace: [253,245,230], olive: [128,128,0],
      olivedrab: [107,142,35], orange: [255,165,0], orangered: [255,69,0], orchid: [218,112,214],
      palegoldenrod: [238,232,170], palegreen: [152,251,152], paleturquoise: [175,238,238], palevioletred: [219,112,147],
      papayawhip: [255,239,213], peachpuff: [255,218,185], peru: [205,133,63], pink: [255,192,203],
      plum: [221,160,221], powderblue: [176,224,230], purple: [128,0,128], rebeccapurple: [102,51,153],
      red: [255,0,0], rosybrown: [188,143,143], royalblue: [65,105,225], saddlebrown: [139,69,19],
      salmon: [250,128,114], sandybrown: [244,164,96], seagreen: [46,139,87], seashell: [255,245,238],
      sienna: [160,82,45], silver: [192,192,192], skyblue: [135,206,235], slateblue: [106,90,205],
      slategray: [112,128,144], slategrey: [112,128,144], snow: [255,250,250], springgreen: [0,255,127],
      steelblue: [70,130,180], tan: [210,180,140], teal: [0,128,128], thistle: [216,191,216],
      tomato: [255,99,71], turquoise: [64,224,208], violet: [238,130,238], wheat: [245,222,179],
      white: [255,255,255], whitesmoke: [245,245,245], yellow: [255,255,0], yellowgreen: [154,205,50],
    };
    function parseSmilColor(raw, el) {
      if (raw == null) return null;
      const s = trimWsp(String(raw)).replace(/\\([a-zA-Z])/g, '$1').toLowerCase();
      if (!s || s === 'none') return null;
      if (s === 'transparent') return [0, 0, 0, 0];
      if (s === 'currentcolor') {
        const c = el ? smilResolvedColorProp(el) : null;
        return c || [0, 0, 0, 1];
      }
      if (s in NAMED_COLORS) { const c = NAMED_COLORS[s]; return [c[0], c[1], c[2], 1]; }
      let m = /^#([0-9a-f]{3}|[0-9a-f]{4}|[0-9a-f]{6}|[0-9a-f]{8})$/.exec(s);
      if (m) {
        const h = m[1];
        if (h.length === 3 || h.length === 4) {
          const r = parseInt(h[0] + h[0], 16), g = parseInt(h[1] + h[1], 16), b = parseInt(h[2] + h[2], 16);
          const a = h.length === 4 ? parseInt(h[3] + h[3], 16) / 255 : 1;
          return [r, g, b, a];
        }
        const r = parseInt(h.slice(0, 2), 16), g = parseInt(h.slice(2, 4), 16), b = parseInt(h.slice(4, 6), 16);
        const a = h.length === 8 ? parseInt(h.slice(6, 8), 16) / 255 : 1;
        return [r, g, b, a];
      }
      m = /^rgba?\(\s*([^)]+)\s*\)$/.exec(s);
      if (m) {
        const parts = m[1].split(/[\s,/]+/).filter(Boolean);
        if (parts.length < 3) return null;
        const ch = (v, max) => v.endsWith('%') ? parseFloat(v) / 100 * max : parseFloat(v);
        const r = ch(parts[0], 255), g = ch(parts[1], 255), b = ch(parts[2], 255);
        const a = parts.length >= 4 ? (parts[3].endsWith('%') ? parseFloat(parts[3]) / 100 : parseFloat(parts[3])) : 1;
        if ([r, g, b, a].every(Number.isFinite)) return [r, g, b, Math.max(0, Math.min(1, a))];
      }
      return null;
    }
    function formatSmilColor(c) {
      const r = Math.round(Math.max(0, Math.min(255, c[0])));
      const g = Math.round(Math.max(0, Math.min(255, c[1])));
      const b = Math.round(Math.max(0, Math.min(255, c[2])));
      const a = Math.max(0, Math.min(1, c[3]));
      return a >= 0.999 ? `rgb(${r}, ${g}, ${b})` : `rgba(${r}, ${g}, ${b}, ${Math.round(a * 1000) / 1000})`;
    }
    function smilResolvedColorProp(el) {
      for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
        const anim = n.namespaceURI === SVG_NS ? smilSampleCssPropDirect(n, 'color') : undefined;
        if (anim !== undefined) { const p = parseSmilColor(anim, null); if (p) return p; }
        const st = n.getAttribute('style');
        if (st && styleSets(st, 'color')) {
          const cs = style(n, 'color');
          const p = parseSmilColor(cs, null);
          if (p) return p;
        }
        if (n.namespaceURI === SVG_NS && n.hasAttribute('color')) {
          const p = parseSmilColor(n.getAttribute('color'), null);
          if (p) return p;
        }
      }
      const cs = style(el, 'color');
      return parseSmilColor(cs, null) || [0, 0, 0, 1];
    }

    // ----- Cubic Bezier (keySplines) ------------------------------------------------------------
    function cubicBezierY(x1, y1, x2, y2, x) {
      if (x <= 0) return 0;
      if (x >= 1) return 1;
      const sampleX = u => ((1 - 3 * x2 + 3 * x1) * u + (3 * x2 - 6 * x1)) * u * u + 3 * x1 * u;
      const sampleY = u => ((1 - 3 * y2 + 3 * y1) * u + (3 * y2 - 6 * y1)) * u * u + 3 * y1 * u;
      const sampleDX = u => (3 * (1 - 3 * x2 + 3 * x1) * u + 2 * (3 * x2 - 6 * x1)) * u + 3 * x1;
      let u = x;
      for (let i = 0; i < 8; i++) {
        const err = sampleX(u) - x;
        if (Math.abs(err) < 1e-7) return sampleY(u);
        const dx = sampleDX(u);
        if (Math.abs(dx) < 1e-7) break;
        u -= err / dx;
      }
      let lo = 0, hi = 1;
      u = x;
      for (let i = 0; i < 20; i++) {
        const sx = sampleX(u);
        if (Math.abs(sx - x) < 1e-7) break;
        if (sx < x) lo = u; else hi = u;
        u = (lo + hi) / 2;
      }
      return sampleY(u);
    }

    function parseKeyTimes(raw) {
      if (raw == null) return null;
      let s = trimWsp(String(raw));
      if (s.endsWith(';')) s = trimWsp(s.slice(0, -1));
      if (!s) return null;
      const parts = s.split(';');
      const out = [];
      for (const p of parts) {
        const n = parseNumber(p);
        if (n === null || n < 0 || n > 1) return null;
        if (out.length && n < out[out.length - 1]) return null;
        out.push(n);
      }
      return out;
    }

    function parseKeyPoints(raw) {
      if (raw == null) return null;
      let s = trimWsp(String(raw));
      if (s.endsWith(';')) s = trimWsp(s.slice(0, -1));
      if (!s) return null;
      const parts = s.split(';');
      const out = [];
      for (const p of parts) {
        const n = parseNumber(p);
        if (n === null || n < 0 || n > 1) return null;
        out.push(n);
      }
      return out;
    }

    function parseKeySplines(raw) {
      if (raw == null) return null;
      let s = trimWsp(String(raw));
      if (s.endsWith(';')) s = trimWsp(s.slice(0, -1));
      if (!s) return null;
      const parts = s.split(';');
      const out = [];
      for (const p of parts) {
        const nums = splitList(p, true).map(parseNumber);
        if (nums.length !== 4 || nums.some(v => v === null)) return null;
        if (nums.some(v => v < 0 || v > 1)) return null;
        out.push(nums);
      }
      return out;
    }

    // ----- Path Interpolation -------------------------------------------------------------------
    function toAbsPathSegs(segs) {
      const out = [];
      let cur = [0, 0], start = [0, 0];
      for (let i = 0; i < segs.length; i++) {
        const seg = segs[i], up = seg.type.toUpperCase(), rel = seg.type !== up && i > 0, v = seg.values;
        const px = x => rel ? cur[0] + x : x, py = y => rel ? cur[1] + y : y;
        switch (up) {
          case 'M': { const x = px(v[0]), y = py(v[1]); cur = [x, y]; start = [x, y]; out.push({ type: 'M', values: [x, y] }); break; }
          case 'L': { const x = px(v[0]), y = py(v[1]); cur = [x, y]; out.push({ type: 'L', values: [x, y] }); break; }
          case 'H': { const x = px(v[0]); cur = [x, cur[1]]; out.push({ type: 'H', values: [x] }); break; }
          case 'V': { const y = py(v[0]); cur = [cur[0], y]; out.push({ type: 'V', values: [y] }); break; }
          case 'C': {
            const x1 = px(v[0]), y1 = py(v[1]), x2 = px(v[2]), y2 = py(v[3]), x = px(v[4]), y = py(v[5]);
            cur = [x, y]; out.push({ type: 'C', values: [x1, y1, x2, y2, x, y] }); break;
          }
          case 'S': {
            const x2 = px(v[0]), y2 = py(v[1]), x = px(v[2]), y = py(v[3]);
            cur = [x, y]; out.push({ type: 'S', values: [x2, y2, x, y] }); break;
          }
          case 'Q': {
            const x1 = px(v[0]), y1 = py(v[1]), x = px(v[2]), y = py(v[3]);
            cur = [x, y]; out.push({ type: 'Q', values: [x1, y1, x, y] }); break;
          }
          case 'T': { const x = px(v[0]), y = py(v[1]); cur = [x, y]; out.push({ type: 'T', values: [x, y] }); break; }
          case 'A': {
            const x = px(v[5]), y = py(v[6]);
            cur = [x, y]; out.push({ type: 'A', values: [v[0], v[1], v[2], v[3], v[4], x, y] }); break;
          }
          case 'Z': cur = start; out.push({ type: 'Z', values: [] }); break;
        }
      }
      return out;
    }
    function interpolatePathData(aStr, bStr, f) {
      const aSegs = toAbsPathSegs(parsePathSegments(aStr));
      const bSegs = toAbsPathSegs(parsePathSegments(bStr));
      if (!aSegs.length || aSegs.length !== bSegs.length) return f < 0.5 ? aStr : bStr;
      for (let i = 0; i < aSegs.length; i++) {
        if (aSegs[i].type !== bSegs[i].type) return f < 0.5 ? aStr : bStr;
      }
      const res = aSegs.map((sa, i) => {
        const sb = bSegs[i];
        if (sa.type === 'Z') return { type: 'Z', values: [] };
        const vals = sa.values.map((va, k) => {
          if (sa.type === 'A' && (k === 3 || k === 4)) return f < 0.5 ? va : sb.values[k];
          return va + (sb.values[k] - va) * f;
        });
        return { type: sa.type, values: vals };
      });
      return res.map(segString).join(' ');
    }
    function addPathData(aStr, bStr, mult) {
      const aSegs = toAbsPathSegs(parsePathSegments(aStr));
      const bSegs = toAbsPathSegs(parsePathSegments(bStr));
      if (!aSegs.length || aSegs.length !== bSegs.length) return null;
      for (let i = 0; i < aSegs.length; i++) {
        if (aSegs[i].type !== bSegs[i].type) return null;
      }
      const res = aSegs.map((sa, i) => {
        const sb = bSegs[i];
        if (sa.type === 'Z') return { type: 'Z', values: [] };
        const vals = sa.values.map((va, k) => (sa.type === 'A' && (k === 3 || k === 4)) ? va : va + sb.values[k] * mult);
        return { type: sa.type, values: vals };
      });
      return res.map(segString).join(' ');
    }

    // ----- Value Type Operations ----------------------------------------------------------------
    function smilZeroFor(kind, sampleVal) {
      switch (kind) {
        case 'length': return 0;
        case 'number': case 'integer': return 0;
        case 'pair': return [0, 0];
        case 'angle': return 0;
        case 'color': return [0, 0, 0, 0];
        case 'rect': return [0, 0, 0, 0];
        case 'points': return sampleVal ? sampleVal.map(() => [0, 0]) : [];
        case 'lengthList': case 'numberList': return sampleVal ? sampleVal.map(() => 0) : [];
        case 'path': {
          const segs = toAbsPathSegs(parsePathSegments(sampleVal || ''));
          if (!segs.length) return null;
          return segs.map(seg => ({
            type: seg.type,
            values: seg.type === 'Z' ? [] : seg.values.map(() => 0),
          })).map(segString).join(' ');
        }
        default: return null;
      }
    }
    function smilParseCalcLength(s, el, dir) {
      const m = /^calc\(\s*(.+?)\s*\)$/i.exec(s);
      if (!m) return null;
      let expr = trimWsp(m[1]);
      // Support single length or +/- sum of lengths inside calc(...)
      const single = parseLength(expr);
      if (single) return lengthToUser(single, el, dir);
      const tokens = expr.split(/\s+([+-])\s+/);
      if (tokens.length >= 3 && tokens.length % 2 === 1) {
        let total = 0;
        for (let i = 0; i < tokens.length; i += 2) {
          const l = parseLength(tokens[i]);
          if (!l) return null;
          const v = lengthToUser(l, el, dir);
          const sign = i === 0 ? 1 : (tokens[i - 1] === '-' ? -1 : 1);
          total += sign * v;
        }
        return total;
      }
      return null;
    }
    function smilParseVal(kind, raw, el, meta) {
      if (raw == null) return null;
      const s = trimWsp(String(raw));
      switch (kind) {
        case 'length': {
          const dir = meta && meta.dir || 'x';
          const l = parseLength(s);
          if (l) return lengthToUser(l, el, dir);
          return smilParseCalcLength(s, el, dir);
        }
        case 'number': case 'integer': {
          if (meta && meta.attr === 'offset' && el && el.localName === 'stop') {
            const m = /^([+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?)%$/.exec(s);
            if (m) return Number(m[1]) / 100;
          }
          return parseNumber(s);
        }
        case 'pair': {
          const p = parsePair(s, parseNumber);
          return p ? [p[0], p[1]] : null;
        }
        case 'angle': {
          if (s === 'auto' || s === 'auto-start-reverse') return { keyword: s };
          const a = parseAngle(s);
          return a ? { deg: angleDegrees(a) } : null;
        }
        case 'color': return parseSmilColor(s, el);
        case 'rect': {
          const vb = parseViewBox(s);
          return vb ? [vb.x, vb.y, vb.w, vb.h] : null;
        }
        case 'points': return parsePoints(s);
        case 'lengthList': {
          const parts = splitList(s, true), out = [];
          for (const p of parts) { const l = parseLength(p); if (!l) return null; out.push(lengthToUser(l, el, meta && meta.dir || 'x')); }
          return out;
        }
        case 'numberList': {
          const parts = splitList(s, true), out = [];
          for (const p of parts) { const n = parseNumber(p); if (n === null) return null; out.push(n); }
          return out;
        }
        case 'path': {
          if (s.toLowerCase() === 'inherit') {
            const p = el && el.parentElement;
            if (p) {
              const pcs = connected(p) ? style(p, 'd') : '';
              const pm = /^path\(\s*["']([^"']*)["']\s*\)$/i.exec(trimWsp(pcs || ''));
              if (pm) return pm[1];
              const pa = p.getAttribute('d');
              if (pa != null) return pa;
            }
            return '';
          }
          return s;
        }
        default: return s;
      }
    }
    function smilInterpVal(kind, a, b, f) {
      switch (kind) {
        case 'length': case 'number': return a + (b - a) * f;
        case 'integer': return Math.round(a + (b - a) * f);
        case 'pair': return [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f];
        case 'angle':
          if (a.keyword || b.keyword) return f < 0.5 ? a : b;
          return { deg: a.deg + (b.deg - a.deg) * f };
        case 'color':
          return [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f, a[3] + (b[3] - a[3]) * f];
        case 'rect':
          return [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f, a[3] + (b[3] - a[3]) * f];
        case 'points':
          if (a.length !== b.length) return f < 0.5 ? a : b;
          return a.map((pt, i) => [pt[0] + (b[i][0] - pt[0]) * f, pt[1] + (b[i][1] - pt[1]) * f]);
        case 'lengthList': case 'numberList':
          if (a.length !== b.length) return f < 0.5 ? a : b;
          return a.map((v, i) => v + (b[i] - v) * f);
        case 'path': return interpolatePathData(a, b, f);
        default: return f < 0.5 ? a : b;
      }
    }
    function smilAddVal(kind, a, b, mult = 1) {
      if (a == null || b == null) return b != null ? b : a;
      switch (kind) {
        case 'length': case 'number': return a + b * mult;
        case 'integer': return Math.round(a + b * mult);
        case 'pair': return [a[0] + b[0] * mult, a[1] + b[1] * mult];
        case 'angle':
          if (a.keyword || b.keyword) return b;
          return { deg: a.deg + b.deg * mult };
        case 'color':
          return [a[0] + b[0] * mult, a[1] + b[1] * mult, a[2] + b[2] * mult, Math.min(1, a[3] + b[3] * mult)];
        case 'rect':
          return [a[0] + b[0] * mult, a[1] + b[1] * mult, a[2] + b[2] * mult, a[3] + b[3] * mult];
        case 'points':
          if (a.length !== b.length) return b;
          return a.map((pt, i) => [pt[0] + b[i][0] * mult, pt[1] + b[i][1] * mult]);
        case 'lengthList': case 'numberList':
          if (a.length !== b.length) return b;
          return a.map((v, i) => v + b[i] * mult);
        case 'path': return addPathData(a, b, mult);
        default: return b;
      }
    }
    function smilDistVal(kind, a, b) {
      switch (kind) {
        case 'length': case 'number': case 'integer': return Math.abs(b - a);
        case 'pair': return Math.hypot(b[0] - a[0], b[1] - a[1]);
        case 'angle': return (a.keyword || b.keyword) ? 1 : Math.abs(b.deg - a.deg);
        case 'color': return Math.hypot(b[0] - a[0], b[1] - a[1], b[2] - a[2]);
        case 'rect': return Math.hypot(b[0] - a[0], b[1] - a[1], b[2] - a[2], b[3] - a[3]);
        default: return 1;
      }
    }
    function smilIsDiscreteKind(kind) {
      return kind === 'string' || kind === 'enum' || kind === 'boolean' || kind === 'par';
    }

    // Evaluate timing fraction and repeat iteration for an animation at time t.
    // Returns { active, frozen, f, iter } or null if not in effect.
    function smilEvalTiming(anim, svg, t) {
      const intervals = animDataOf(anim).intervals;
      const fill = trimWsp(anim.getAttribute('fill') || 'remove');
      let best = null;
      for (const iv of intervals) {
        if (t >= iv.begin && t < iv.end) {
          const elapsed = t - iv.begin;
          if (!Number.isFinite(iv.simpleDur) || iv.simpleDur <= 0) {
            best = { active: true, frozen: false, f: 0, iter: 0, begin: iv.begin };
          } else {
            const iter = Math.floor(elapsed / iv.simpleDur);
            const f = (elapsed - iter * iv.simpleDur) / iv.simpleDur;
            best = { active: true, frozen: false, f: Math.max(0, Math.min(1, f)), iter, begin: iv.begin };
          }
        } else if (t >= iv.end && fill === 'freeze') {
          const elapsed = iv.end - iv.begin;
          if (!Number.isFinite(iv.simpleDur) || iv.simpleDur <= 0 || elapsed <= 0) {
            best = { active: false, frozen: true, f: 0, iter: 0, begin: iv.begin };
          } else {
            const ratio = elapsed / iv.simpleDur;
            const rounded = Math.round(ratio);
            if (rounded >= 1 && Math.abs(ratio - rounded) < 1e-6) {
              best = { active: false, frozen: true, f: 1, iter: rounded - 1, begin: iv.begin };
            } else {
              const iter = Math.floor(ratio);
              const f = ratio - iter;
              best = { active: false, frozen: true, f: Math.max(0, Math.min(1, f)), iter, begin: iv.begin };
            }
          }
        }
      }
      return best;
    }

    // Evaluate calcMode / keyTimes / keySplines on parsed values list.
    function smilSampleList(kind, vals, f, calcMode, keyTimes, keySplines) {
      const n = vals.length;
      if (n === 0) return null;
      if (n === 1) return vals[0];
      if (calcMode === 'discrete' || smilIsDiscreteKind(kind)) {
        if (keyTimes && keyTimes.length === n && keyTimes[0] === 0) {
          let idx = 0;
          for (let i = 0; i < n; i++) { if (keyTimes[i] <= f + 1e-9) idx = i; }
          return vals[idx];
        }
        const idx = f >= 1 ? n - 1 : Math.min(n - 1, Math.floor(f * n));
        return vals[idx];
      }
      if (calcMode === 'paced') {
        const dists = [0];
        let total = 0;
        for (let i = 1; i < n; i++) {
          total += smilDistVal(kind, vals[i - 1], vals[i]);
          dists.push(total);
        }
        if (total <= 0) return vals[n - 1];
        const targetD = f * total;
        let seg = n - 2;
        for (let i = 0; i < n - 1; i++) {
          if (targetD <= dists[i + 1] || i === n - 2) { seg = i; break; }
        }
        const span = dists[seg + 1] - dists[seg];
        const localT = span > 0 ? (targetD - dists[seg]) / span : 1;
        return smilInterpVal(kind, vals[seg], vals[seg + 1], Math.max(0, Math.min(1, localT)));
      }
      // linear or spline
      let kt = keyTimes;
      if (calcMode === 'spline') {
        if (!kt || kt.length !== n || kt[0] !== 0 || kt[n - 1] !== 1) return null;
        if (!keySplines || keySplines.length !== n - 1) return null;
      } else if (kt && (kt.length !== n || kt[0] !== 0 || kt[n - 1] !== 1)) {
        kt = null;
      }
      if (!kt) {
        kt = [];
        for (let i = 0; i < n; i++) kt.push(i / (n - 1));
      }
      let seg = n - 2;
      for (let i = 0; i < n - 1; i++) {
        if (f < kt[i + 1] || i === n - 2) { seg = i; break; }
      }
      const span = kt[seg + 1] - kt[seg];
      let localT = span > 0 ? (f - kt[seg]) / span : 1;
      localT = Math.max(0, Math.min(1, localT));
      if (calcMode === 'spline') {
        const sp = keySplines[seg];
        localT = cubicBezierY(sp[0], sp[1], sp[2], sp[3], localT);
      }
      return smilInterpVal(kind, vals[seg], vals[seg + 1], localT);
    }

    function splitValuesAttr(raw) {
      let s = trimWsp(String(raw));
      if (s.endsWith(';')) s = s.slice(0, -1);
      return s.split(';').map(trimWsp);
    }

    function animsTargeting(svg, el, attrName, tagFilter) {
      const all = computeAllIntervals(svg);
      if (all.length === 0) return all;
      const id = el.getAttribute('id');
      const out = [];
      for (let i = 0; i < all.length; i++) {
        const a = all[i];
        if (tagFilter && !tagFilter(a.localName)) continue;
        const href = getAttr(a, 'href');
        const target = href && href[0] === '#' ? (id && href.slice(1) === id ? el : null) : a.parentElement;
        if (target !== el) continue;
        if (attrName !== null) {
          const an = trimWsp(a.getAttribute('attributeName') || '');
          if (an !== attrName) continue;
        }
        out.push({ anim: a, docOrder: i });
      }
      return out;
    }

    // Sample <animateTransform> list on el for attrName ('transform' | 'gradientTransform' | 'patternTransform').
    function smilSampleTransformList(el, attrName) {
      if (noSmilFast) return undefined;
      const svg = outermostSvg(el);
      if (!svg || collectAnims(svg).length === 0) return undefined;
      const list = animsTargeting(svg, el, attrName, tag => tag === 'animateTransform' || tag === 'set');
      if (!list.length) return undefined;
      const t = smilGetCurrentTime(svg);
      const active = [];
      for (const item of list) {
        const timing = smilEvalTiming(item.anim, svg, t);
        if (timing) active.push({ anim: item.anim, docOrder: item.docOrder, timing });
      }
      if (!active.length) return undefined;
      active.sort((a, b) => a.timing.begin - b.timing.begin || a.docOrder - b.docOrder);
      let transforms = parseTransforms(el.getAttribute(attrName) || '');
      const TYPE_MAP = { translate: 2, scale: 3, rotate: 4, skewX: 5, skewY: 6 };
      const parseTfArgs = (typeName, str) => {
        const nums = splitList(str, true).map(parseNumber);
        if (!nums.length || nums.some(v => v === null)) return null;
        if (typeName === 'translate') return [nums[0], nums.length > 1 ? nums[1] : 0];
        if (typeName === 'scale') return [nums[0], nums.length > 1 ? nums[1] : nums[0]];
        if (typeName === 'rotate') return [nums[0], nums.length > 1 ? nums[1] : 0, nums.length > 2 ? nums[2] : 0];
        return [nums[0]];
      };
      for (const { anim, timing } of active) {
        if (anim.localName === 'set') {
          const to = anim.getAttribute('to');
          if (to != null) transforms = parseTransforms(to);
          continue;
        }
        const rawType = anim.getAttribute('type');
        const typeName = rawType === null ? 'translate' : trimWsp(rawType);
        const typeCode = TYPE_MAP[typeName];
        if (!typeCode) continue;
        const valuesAttr = anim.getAttribute('values');
        const fromAttr = anim.getAttribute('from');
        const toAttr = anim.getAttribute('to');
        const byAttr = anim.getAttribute('by');
        let isByOnly = false, isToOnly = false;
        let rawList = null;
        if (valuesAttr != null) rawList = splitValuesAttr(valuesAttr);
        else if (fromAttr != null && toAttr != null) rawList = [fromAttr, toAttr];
        else if (fromAttr != null && byAttr != null) {
          const fa = parseTfArgs(typeName, fromAttr), ba = parseTfArgs(typeName, byAttr);
          if (!fa || !ba) continue;
          const sum = fa.map((v, i) => v + (ba[i] || 0));
          rawList = [fa, sum];
        } else if (toAttr != null) {
          isToOnly = true;
          const ta = parseTfArgs(typeName, toAttr);
          if (!ta) continue;
          const zero = typeName === 'scale' ? [1, 1] : ta.map(() => 0);
          rawList = [zero, ta];
        } else if (byAttr != null) {
          isByOnly = true;
          const ba = parseTfArgs(typeName, byAttr);
          if (!ba) continue;
          const zero = ba.map(() => 0);
          rawList = [zero, ba];
        } else continue;
        const parsed = Array.isArray(rawList[0]) ? rawList : rawList.map(s => parseTfArgs(typeName, s));
        if (parsed.some(v => v === null)) continue;
        const calcMode = trimWsp(anim.getAttribute('calcMode') || 'linear');
        const kt = parseKeyTimes(anim.getAttribute('keyTimes'));
        const ks = parseKeySplines(anim.getAttribute('keySplines'));
        let res = smilSampleList('numberList', parsed, timing.f, calcMode, kt, ks);
        if (!res) continue;
        const accumulate = !isToOnly && trimWsp(anim.getAttribute('accumulate') || 'none') === 'sum';
        if (accumulate && timing.iter > 0) {
          const last = parsed[parsed.length - 1];
          res = res.map((v, i) => v + last[i] * timing.iter);
        }
        const tf = transformValue(typeCode, res);
        const additive = isByOnly || (!isToOnly && trimWsp(anim.getAttribute('additive') || 'replace') === 'sum');
        if (additive) transforms.push(tf);
        else transforms = [tf];
      }
      return transforms.map(transformString).join(' ');
    }

    // Sample <animateMotion> matrix on el.
    function smilMotionMatrix(el) {
      if (noSmilFast) return null;
      const svg = outermostSvg(el);
      if (!svg || collectAnims(svg).length === 0) return null;
      const list = animsTargeting(svg, el, null, tag => tag === 'animateMotion');
      if (!list.length) return null;
      const t = smilGetCurrentTime(svg);
      const active = [];
      for (const item of list) {
        const timing = smilEvalTiming(item.anim, svg, t);
        if (timing) active.push({ anim: item.anim, docOrder: item.docOrder, timing });
      }
      if (!active.length) return null;
      active.sort((a, b) => a.timing.begin - b.timing.begin || a.docOrder - b.docOrder);
      let accM = null;
      for (const { anim, timing } of active) {
        let motionPath = null;
        let discretePts = null;
        let rawPathStr = null;
        // 1. <mpath> child
        for (let c = anim.firstElementChild; c; c = c.nextElementSibling) {
          if (isSvg(c, 'mpath')) {
            const href = getAttr(c, 'href');
            if (href && href[0] === '#' && anim.ownerDocument) {
              const target = anim.ownerDocument.getElementById(href.slice(1));
              if (target) {
                motionPath = pathOf(target);
                if (target.localName === 'path') rawPathStr = target.getAttribute('d');
              }
            }
            break;
          }
        }
        // 2. path attribute
        if (!motionPath) {
          const pAttr = anim.getAttribute('path');
          if (pAttr != null) {
            rawPathStr = pAttr;
            motionPath = parsePathData(pAttr);
          }
        }
        // 3. values / from / to / by coordinate pairs
        if (!motionPath) {
          const parsePt = s => {
            const nums = splitList(s, true).map(parseNumber);
            return nums.length === 2 && nums[0] !== null && nums[1] !== null ? [nums[0], nums[1]] : null;
          };
          const vAttr = anim.getAttribute('values');
          const fAttr = anim.getAttribute('from');
          const tAttr = anim.getAttribute('to');
          const bAttr = anim.getAttribute('by');
          let pts = null;
          if (vAttr != null) pts = splitValuesAttr(vAttr).map(parsePt);
          else if (fAttr != null && tAttr != null) pts = [parsePt(fAttr), parsePt(tAttr)];
          else if (fAttr != null && bAttr != null) {
            const a = parsePt(fAttr), b = parsePt(bAttr);
            if (a && b) pts = [a, [a[0] + b[0], a[1] + b[1]]];
          } else if (tAttr != null) { const b = parsePt(tAttr); if (b) pts = [[0, 0], b]; }
          else if (bAttr != null) { const b = parsePt(bAttr); if (b) pts = [[0, 0], b]; }
          if (pts && pts.length && pts.every(Boolean)) {
            discretePts = pts;
            const dStr = pts.map((p, i) => (i === 0 ? 'M ' : 'L ') + p[0] + ' ' + p[1]).join(' ');
            motionPath = parsePathData(dStr);
          }
        }
        if (!motionPath || motionPath.empty) continue;
        const totalLen = motionPath.length();
        const calcMode = trimWsp(anim.getAttribute('calcMode') || 'paced');
        const kp = parseKeyPoints(anim.getAttribute('keyPoints'));
        const kt = parseKeyTimes(anim.getAttribute('keyTimes'));
        const ks = parseKeySplines(anim.getAttribute('keySplines'));
        let pt = null;
        let dist = 0;
        if (kp && kp.length >= 2) {
          const distFrac = smilSampleList('number', kp, timing.f, calcMode, kt, ks);
          if (distFrac === null) continue;
          dist = Math.max(0, Math.min(totalLen, distFrac * totalLen));
          pt = motionPath.pointAt(dist);
        } else if (calcMode === 'discrete') {
          if (!discretePts && rawPathStr != null) {
            const abs = toAbsPathSegs(parsePathSegments(rawPathStr));
            const collected = [];
            let cx = 0, cy = 0, sx = 0, sy = 0;
            for (const seg of abs) {
              const v = seg.values;
              switch (seg.type) {
                case 'M': cx = v[0]; cy = v[1]; sx = cx; sy = cy; collected.push([cx, cy]); break;
                case 'L': case 'T': cx = v[0]; cy = v[1]; collected.push([cx, cy]); break;
                case 'H': cx = v[0]; collected.push([cx, cy]); break;
                case 'V': cy = v[0]; collected.push([cx, cy]); break;
                case 'C': cx = v[4]; cy = v[5]; collected.push([cx, cy]); break;
                case 'S': case 'Q': cx = v[2]; cy = v[3]; collected.push([cx, cy]); break;
                case 'A': cx = v[5]; cy = v[6]; collected.push([cx, cy]); break;
                case 'Z': cx = sx; cy = sy; collected.push([cx, cy]); break;
              }
            }
            if (collected.length) discretePts = collected;
          }
          if (discretePts && discretePts.length) {
            const nPts = discretePts.length;
            let idx;
            if (kt && kt.length === nPts && kt[0] === 0) {
              idx = 0;
              for (let i = 0; i < nPts; i++) { if (kt[i] <= timing.f + 1e-9) idx = i; }
            } else {
              idx = timing.f >= 1 ? nPts - 1 : Math.min(nPts - 1, Math.floor(timing.f * nPts));
            }
            pt = discretePts[idx];
          } else {
            const segs = motionPath.segments();
            const nPts = segs.length + 1;
            let idx;
            if (kt && kt.length === nPts && kt[0] === 0) {
              idx = 0;
              for (let i = 0; i < nPts; i++) { if (kt[i] <= timing.f + 1e-9) idx = i; }
            } else {
              idx = timing.f >= 1 ? nPts - 1 : Math.min(nPts - 1, Math.floor(timing.f * nPts));
            }
            let accLen = 0;
            for (let i = 0; i < idx && i < segs.length; i++) accLen += segs[i].length();
            dist = Math.max(0, Math.min(totalLen, accLen));
            pt = motionPath.pointAt(dist);
          }
        } else {
          let distFrac = timing.f;
          if (calcMode === 'spline') {
            if (!kt || kt.length < 2 || kt[0] !== 0 || kt[kt.length - 1] !== 1 || !ks || ks.length !== kt.length - 1) continue;
            distFrac = smilSampleList('number', kt.map((_, i) => i / (kt.length - 1)), timing.f, 'spline', kt, ks);
            if (distFrac === null) continue;
          }
          dist = Math.max(0, Math.min(totalLen, distFrac * totalLen));
          pt = motionPath.pointAt(dist);
        }
        let tx = pt[0], ty = pt[1];
        const accumulate = trimWsp(anim.getAttribute('accumulate') || 'none') === 'sum';
        if (accumulate && timing.iter > 0) {
          const endPt = motionPath.pointAt(totalLen);
          tx += endPt[0] * timing.iter;
          ty += endPt[1] * timing.iter;
        }
        let rotDeg = 0;
        const rotAttr = trimWsp(anim.getAttribute('rotate') || '0');
        if (rotAttr === 'auto' || rotAttr === 'auto-reverse') {
          if (totalLen > 0) {
            const eps = Math.min(0.01, totalLen * 0.001);
            const pA = motionPath.pointAt(Math.max(0, dist - eps));
            const pB = motionPath.pointAt(Math.min(totalLen, dist + eps));
            rotDeg = Math.atan2(pB[1] - pA[1], pB[0] - pA[0]) * 180 / Math.PI;
          }
          if (rotAttr === 'auto-reverse') rotDeg += 180;
        } else {
          const n = parseNumber(rotAttr);
          if (n !== null) rotDeg = n;
        }
        let m = [1, 0, 0, 1, tx, ty];
        if (rotDeg) m = mul(m, transformValue(4, [rotDeg, 0, 0]).m);
        const additive = trimWsp(anim.getAttribute('additive') || 'replace') === 'sum';
        accM = (additive && accM) ? mul(accM, m) : m;
      }
      return accM;
    }

    // Sample SMIL animations for an element attribute.
    // Returns undefined when no animation is in effect for (el, attrName).
    function smilSampleAttr(el, attrName, kind, meta) {
      if (noSmilFast || !el || smilSamplingDepth > 8) return undefined;
      const svg = outermostSvg(el);
      if (!svg || collectAnims(svg).length === 0) return undefined;
      if (kind === 'transformList') return smilSampleTransformList(el, attrName);
      smilSamplingDepth++;
      try {
        const list = animsTargeting(svg, el, attrName, tag => tag === 'animate' || tag === 'set' || tag === 'animateColor');
        if (!list.length) return undefined;
        const t = smilGetCurrentTime(svg);
        const active = [];
        for (const item of list) {
          const timing = smilEvalTiming(item.anim, svg, t);
          if (timing) active.push({ anim: item.anim, docOrder: item.docOrder, timing });
        }
        if (!active.length) return undefined;
        active.sort((a, b) => a.timing.begin - b.timing.begin || a.docOrder - b.docOrder);

        // Effective kind for pair attributes (e.g. order, stdDeviation, kernelUnitLength)
        const valKind = (meta && meta.pair !== undefined) ? 'pair' : kind;
        // Underlying value from base attribute (or computed CSS for presentation properties)
        let rawBase = getAttr(el, attrName);
        if (rawBase == null && meta && meta.fromCss && connected(el)) {
          const cs = style(el, attrName);
          if (cs) rawBase = cs;
        }
        if (rawBase == null && meta && meta.initial !== undefined) rawBase = String(meta.initial);
        let underlying = smilParseVal(valKind, rawBase, el, meta);
        let hasResult = false;
        let current = underlying;

        for (const { anim, timing } of active) {
          if (anim.localName === 'set') {
            const to = anim.getAttribute('to');
            if (to == null) continue;
            const pv = smilParseVal(valKind, to, el, meta);
            if (pv !== null) { current = pv; hasResult = true; }
            continue;
          }
          const valuesAttr = anim.getAttribute('values');
          const fromAttr = anim.getAttribute('from');
          const toAttr = anim.getAttribute('to');
          const byAttr = anim.getAttribute('by');
          let vals = null, isByOnly = false, isToOnly = false;
          if (valuesAttr != null) {
            vals = splitValuesAttr(valuesAttr).map(s => smilParseVal(valKind, s, el, meta));
          } else if (fromAttr != null && toAttr != null) {
            vals = [smilParseVal(valKind, fromAttr, el, meta), smilParseVal(valKind, toAttr, el, meta)];
          } else if (fromAttr != null && byAttr != null) {
            if (smilIsDiscreteKind(valKind)) continue;
            const fv = smilParseVal(valKind, fromAttr, el, meta);
            const bv = smilParseVal(valKind, byAttr, el, meta);
            if (fv !== null && bv !== null) {
              const sum = smilAddVal(valKind, fv, bv, 1);
              if (sum !== null) vals = [fv, sum];
            }
          } else if (toAttr != null) {
            isToOnly = true;
            const tv = smilParseVal(valKind, toAttr, el, meta);
            if (tv !== null) vals = [current !== null ? current : smilZeroFor(valKind, tv), tv];
          } else if (byAttr != null) {
            if (smilIsDiscreteKind(valKind)) continue;
            isByOnly = true;
            const bv = smilParseVal(valKind, byAttr, el, meta);
            if (bv !== null) {
              const z = smilZeroFor(valKind, bv);
              if (z !== null) vals = [z, bv];
            }
          }
          if (!vals || !vals.length || vals.some(v => v === null)) continue;
          const calcMode = trimWsp(anim.getAttribute('calcMode') || 'linear');
          const kt = parseKeyTimes(anim.getAttribute('keyTimes'));
          const ks = parseKeySplines(anim.getAttribute('keySplines'));
          let val = smilSampleList(valKind, vals, timing.f, calcMode, kt, ks);
          if (val === null) continue;
          const accumulate = !isToOnly && trimWsp(anim.getAttribute('accumulate') || 'none') === 'sum';
          if (accumulate && timing.iter > 0 && !smilIsDiscreteKind(valKind)) {
            const acc = smilAddVal(valKind, val, vals[vals.length - 1], timing.iter);
            if (acc !== null) val = acc;
          }
          const additive = isByOnly || (!isToOnly && trimWsp(anim.getAttribute('additive') || 'replace') === 'sum');
          if (additive && !smilIsDiscreteKind(valKind) && current !== null) {
            const added = smilAddVal(valKind, current, val, 1);
            if (added !== null) current = added;
            else continue;
          } else {
            current = val;
          }
          hasResult = true;
        }
        if (!hasResult) return undefined;
        // Convert back to the representation expected by caller
        switch (valKind) {
          case 'length': return { num: Math.fround(current), unit: '' };
          case 'number': return fmt(current);
          case 'integer': return String(Math.round(current));
          case 'pair': return (kind === 'integer' ? Math.round(current[0]) + ' ' + Math.round(current[1]) : fmt(current[0]) + ' ' + fmt(current[1]));
          case 'angle': return current.keyword ? null : { num: Math.fround(current.deg), unit: 'deg' };
          case 'color': return formatSmilColor(current);
          case 'rect': return current.map(fmt).join(' ');
          case 'points': return current.map(p => fmt(p[0]) + ',' + fmt(p[1])).join(' ');
          case 'lengthList': case 'numberList': return current.map(fmt).join(' ');
          case 'path': return current;
          default: return String(current);
        }
      } finally {
        smilSamplingDepth--;
      }
    }

    // CSS presentation properties supported by SMIL for getComputedStyle()
    const SMIL_COLOR_PROPS = new Set(['fill', 'stroke', 'color', 'stop-color', 'flood-color', 'lighting-color']);
    const SMIL_LENGTH_PROPS = new Set(['stroke-width', 'stroke-dashoffset', 'font-size', 'x', 'y', 'width', 'height', 'cx', 'cy', 'r', 'rx', 'ry']);
    const SMIL_NUMBER_PROPS = new Set(['opacity', 'fill-opacity', 'stroke-opacity', 'stop-opacity', 'flood-opacity', 'stroke-miterlimit']);
    const SMIL_INHERITED_PROPS = new Set(['color', 'fill', 'stroke', 'fill-opacity', 'stroke-opacity', 'stroke-width', 'font-size', 'visibility', 'fill-rule', 'clip-rule', 'stroke-linecap', 'stroke-linejoin', 'stroke-miterlimit', 'text-anchor']);

    function smilSampleCssPropDirect(el, propName) {
      if (propName === 'd') {
        const v = smilSampleAttr(el, 'd', 'path', {});
        if (v === undefined) return undefined;
        const segs = parsePathSegments(v);
        if (!segs.length) return 'none';
        return `path("${segs.map(segString).join(' ')}")`;
      }
      if (SMIL_COLOR_PROPS.has(propName)) {
        return smilSampleAttr(el, propName, 'color', { attr: propName, fromCss: true, initial: propName === 'fill' ? 'black' : propName === 'color' ? 'black' : 'none' });
      }
      if (SMIL_LENGTH_PROPS.has(propName)) {
        const dir = (propName === 'y' || propName === 'height' || propName === 'cy' || propName === 'ry') ? 'y' : 'x';
        const v = smilSampleAttr(el, propName, 'length', { attr: propName, fromCss: true, dir, initial: '0' });
        return v !== undefined ? fmt(v.num) + 'px' : undefined;
      }
      if (SMIL_NUMBER_PROPS.has(propName)) {
        const init = propName === 'stroke-miterlimit' ? '4' : '1';
        return smilSampleAttr(el, propName, 'number', { attr: propName, fromCss: true, initial: init });
      }
      if (propName === 'transform') {
        const v = smilSampleAttr(el, 'transform', 'transformList', {});
        if (v !== undefined) {
          let m = [1, 0, 0, 1, 0, 0];
          for (const tf of parseTransforms(v)) m = mul(m, tf.m);
          return `matrix(${m.map(fmt).join(', ')})`;
        }
        return undefined;
      }
      return smilSampleAttr(el, propName, 'string', { attr: propName });
    }

    function smilComputedStyle(el, propName) {
      if (!el || el.namespaceURI !== SVG_NS) return null;
      const direct = smilSampleCssPropDirect(el, propName);
      if (direct !== undefined) return direct;
      // Handle fill/stroke="currentColor" when `color` is animated on el or an ancestor!
      if (propName === 'fill' || propName === 'stroke') {
        const raw = trimWsp(el.getAttribute(propName) || '').toLowerCase();
        if (raw === 'currentcolor') {
          for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
            if (n.namespaceURI === SVG_NS && smilSampleCssPropDirect(n, 'color') !== undefined) {
              return formatSmilColor(smilResolvedColorProp(el));
            }
          }
        }
      }
      // Handle inherited properties animated on an ancestor
      if (SMIL_INHERITED_PROPS.has(propName) && !el.hasAttribute(propName)) {
        const st = el.getAttribute('style');
        if (!st || !styleSets(st, propName)) {
          for (let n = el.parentElement; n && n.namespaceURI === SVG_NS; n = n.parentElement) {
            const anc = smilSampleCssPropDirect(n, propName);
            if (anc !== undefined) return anc;
            if (n.hasAttribute(propName)) break;
            const nst = n.getAttribute('style');
            if (nst && styleSets(nst, propName)) break;
          }
        }
      }
      return null;
    }

    return {
      classes: interfaces,
      protos,
      smilComputedStyle,
      // DOMMatrix and DOMPoint exist now: the legacy aliases (Geometry 1 §4).
      late(geometry) {
        DOMMatrix = geometry.DOMMatrix;
        DOMPoint = geometry.DOMPoint;
        for (const [name, C] of [['SVGMatrix', DOMMatrix], ['SVGPoint', DOMPoint], ['SVGRect', DOMRect]]) {
          if (!Object.prototype.hasOwnProperty.call(global, name) || global[name].toString().indexOf('class {}') >= 0) {
            Object.defineProperty(global, name, { value: C, writable: true, configurable: true });
          }
        }
        // Start SMIL timelines on window load (now that global.addEventListener exists).
        if (global && typeof global.addEventListener === 'function') {
          global.addEventListener('load', () => smilStartAll(global.document));
        }
        // Hook Document.prototype.elementFromPoint for accurate SVG 2 hit-testing.
        const DocProto = global.Document && global.Document.prototype;
        if (DocProto && typeof DocProto.elementFromPoint === 'function' && !DocProto.elementFromPoint.__svgWrapped) {
          const origElementFromPoint = DocProto.elementFromPoint;
          const wrapped = function elementFromPoint(x, y) {
            const hit = origElementFromPoint.apply(this, arguments);
            if (!hit || !isSvg(hit)) return hit;
            const nx = Number(x), ny = Number(y);
            let outer = hit;
            while (ownerSvg(outer)) outer = ownerSvg(outer);
            if (!isSvg(outer, 'svg')) return hit;
            if (pointOutsideBorderRadius(outer, nx, ny)) {
              for (let a = outer.parentElement; a; a = a.parentElement) {
                const pe = trimWsp(style(a, 'pointer-events') || '').toLowerCase();
                if (pe === 'none') continue;
                return a;
              }
              return this.body || this.documentElement || null;
            }
            const svgHit = svgElementFromPoint(outer, nx, ny);
            return svgHit || outer;
          };
          wrapped.__svgWrapped = true;
          Object.defineProperty(DocProto, 'elementFromPoint', { value: wrapped, writable: true, configurable: true });
        }
      },
      rootElement(doc) {
        const r = doc.documentElement;
        return isSvg(r, 'svg') ? r : null;
      },
      // CSSOM View §6.1 (getClientRects): an SVG element inside an <svg> has
      // no CSS box; its box is its bounding box (SVG 2 §8.10) with the
      // transforms of the element and its ancestors applied, in client
      // coordinates. undefined: not such an element (layout has the box);
      // null: not rendered, so no box at all.
      clientRect(el) {
        if (!isSvg(el)) return undefined;
        const outer = ownerSvg(el);
        if (!outer) return undefined;
        if (!connected(el)) return null;
        let root = outer;
        while (ownerSvg(root)) root = ownerSvg(root);
        if (!rendered(el, root) || !displayed(root)) return null;
        let b;
        if (el.localName === 'svg') {
          const parent = el.parentElement;
          const m = ctm(parent, true);
          const size = svgSize(el);
          b = rectBounds(lengthAttr(el, 'x', 'x', '0'), lengthAttr(el, 'y', 'y', '0'), size[0], size[1], m);
        } else {
          const local = bbox(el, {});
          const m = ctm(el, true);
          b = local ? rectBounds(local[0], local[1], local[2] - local[0], local[3] - local[1], m) : rectBounds(0, 0, 0, 0, m);
        }
        return b ? [b[0], b[1], b[2] - b[0], b[3] - b[1]] : [0, 0, 0, 0];
      },
      // The used width or height of a <rect>, <image> or <foreignObject>
      // (SVG 2 §10.4: auto is 0 without an image; percentages of the
      // viewport), for the resolved value (CSSOM §9); null: keep `value`.
      usedSize(el, name, value) {
        if (!isSvg(el) || !ownerSvg(el) || !connected(el)) return null;
        // Not rendered (in <defs>, a gradient, a pattern...): no used value.
        let root = ownerSvg(el);
        while (ownerSvg(root)) root = ownerSvg(root);
        if (!rendered(el, root)) return null;
        const v = String(value).trim();
        if (v === 'auto') return el.localName === 'image' && getAttr(el, 'href') ? null : '0px';
        const vp = viewportSize(el);
        const basis = vp ? (name === 'width' ? vp[0] : vp[1]) : 0;
        let m = /^(-?[\d.]+(?:e[+-]?\d+)?)%$/i.exec(v);
        let px = null;
        if (m) px = parseFloat(m[1]) / 100 * basis;
        else if ((m = /^(-?[\d.]+(?:e[+-]?\d+)?)px$/i.exec(v))) px = parseFloat(m[1]);
        else if ((m = /^calc\((-?[\d.]+)%\s*([+-])\s*([\d.]+)px\)$/.exec(v))) px = parseFloat(m[1]) / 100 * basis + (m[2] === '-' ? -1 : 1) * parseFloat(m[3]);
        if (px === null) return null;
        return (Math.round(Math.max(0, px) * 100) / 100) + 'px';
      },
    };
  },
});
