// Intl (ECMA-402) for pages.
//
// The options are read as the specification says (order, coercion,
// errors, resolvedOptions); the formatting itself is driven by locale data
// in intl_data/ (CLDR, as ICU gives it, made by tools/intl/gen_intl_data.mjs):
// templates per combination of options, name lists, and a few numbers per
// locale. Plural rules are code (CLDR's rules, by language family).
// Collation is by base letter, accent and case, with the letters some
// languages sort after z.
(function (global) {
  'use strict';
  // Lists built here must not go through Array.prototype, which a page may
  // have changed (ECMA-402 §9.1: a List is an internal type).
  const defineOwn = Object.defineProperty;
  const put = (list, ...values) => { for (const v of values) defineOwn(list, list.length, { value: v, writable: true, enumerable: true, configurable: true }); return list.length; };
  const getData = global.__intlData || (() => undefined);
  delete global.__intlData;
  const collateAscii = global.__collateAscii || (() => 2);
  delete global.__collateAscii;
  const DEFAULT_TAG = global.__locale || 'en-US';
  delete global.__locale;
  // The local time zone's name.
  const LOCAL_ZONE = global.__timeZone || 'UTC';
  delete global.__timeZone;
  // Seconds east of UTC in a named zone at a time, and its abbreviation there; null for no such zone.
  const zoneOffset = global.__zoneOffset || (() => null);
  delete global.__zoneOffset;

  const CORE = JSON.parse(getData('core') || '{"locales":["en"],"likely":{},"digits":{},"timeZones":[],"currencies":[],"units":[]}');
  const AVAILABLE = CORE.locales;
  const AVAILABLE_LOWER = new Map(AVAILABLE.map(t => [t.toLowerCase(), t]));
  const dataCache = new Map();
  const loadData = tag => {
    let d = dataCache.get(tag);
    if (d === undefined) {
      const text = getData(tag);
      d = text ? JSON.parse(text) : null;
      dataCache.set(tag, d);
    }
    return d;
  };

  const NUM = '\u0001', SIGN = '\u0002', PCT = '\u0003', CUR = '\u0004', CMP = '\u0005', END = '\u0006', UNIT = '\u0007';
  const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
  const lower = s => {
    let out = '', start = 0;
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      if (c >= 65 && c <= 90) { out += s.slice(start, i) + String.fromCharCode(c + 32); start = i + 1; }
    }
    return start ? out + s.slice(start) : s;
  };
  const upper = s => {
    let out = '', start = 0;
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      if (c >= 97 && c <= 122) { out += s.slice(start, i) + String.fromCharCode(c - 32); start = i + 1; }
    }
    return start ? out + s.slice(start) : s;
  };
  const title = s => upper(s.slice(0, 1)) + lower(s.slice(1));
  const define = (o, name, value) => Object.defineProperty(o, name, { value, writable: true, configurable: true, enumerable: false });
  // A built-in function that is no constructor: a method, so it has no
  // prototype property; its length is the specification's.
  const method = (name, length, fn) => {
    const f = { [name](...args) { return fn.apply(this, args); } }[name];
    return Object.defineProperty(f, 'length', { value: length, configurable: true });
  };
  // Internal records have no prototype, so setters a page puts on
  // Object.prototype never see them (ECMA-402 §9.1); `plain` copies one into
  // an ordinary object with CreateDataProperty.
  const nullProto = o => Object.setPrototypeOf(o, null);
  const plain = o => {
    const r = {};
    for (const k of Object.keys(o)) Object.defineProperty(r, k, { value: o[k], writable: true, enumerable: true, configurable: true });
    return r;
  };
  const toStringTag = (C, tag) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: tag, configurable: true });

  // ---- language tags (UTS #35 unicode_locale_id, ECMA-402 §6.2) ----------

  const isAlphaCode = c => (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
  const isDigitCode = c => c >= 48 && c <= 57;
  const isAlnumCode = c => isAlphaCode(c) || isDigitCode(c);
  const isAsciiAlpha = s => { if (!s.length) return false; for (let i = 0; i < s.length; i++) if (!isAlphaCode(s.charCodeAt(i))) return false; return true; };
  const isAsciiDigit = s => { if (!s.length) return false; for (let i = 0; i < s.length; i++) if (!isDigitCode(s.charCodeAt(i))) return false; return true; };
  const isAsciiAlnum = s => { if (!s.length) return false; for (let i = 0; i < s.length; i++) if (!isAlnumCode(s.charCodeAt(i))) return false; return true; };
  const isUKey = s => s.length === 2 && isAlnumCode(s.charCodeAt(0)) && isAlphaCode(s.charCodeAt(1));
  const isTKey = s => s.length === 2 && isAlphaCode(s.charCodeAt(0)) && isDigitCode(s.charCodeAt(1));
  const isTypeSequence = s => {
    if (!s.length) return false;
    let seg = 0;
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      if (c === 45) { if (seg < 3 || seg > 8) return false; seg = 0; }
      else if (isAlnumCode(c)) { seg++; if (seg > 8) return false; }
      else return false;
    }
    return seg >= 3 && seg <= 8;
  };
  const LANGUAGE_ALIASES = { iw: 'he', in: 'id', ji: 'yi', jw: 'jv', mo: 'ro', tl: 'fil', sh: 'sr-Latn', cmn: 'zh', arb: 'ar', aju: 'jrb', swh: 'sw', zsm: 'ms', als: 'sq', aar: 'aa', eng: 'en', swe: 'sv', deu: 'de', ger: 'de', fra: 'fr', fre: 'fr', spa: 'es', ita: 'it', jpn: 'ja', rus: 'ru', zho: 'zh', chi: 'zh', nld: 'nl', dut: 'nl', nor: 'no', dan: 'da', fin: 'fi', por: 'pt', pol: 'pl', ces: 'cs', cze: 'cs', tur: 'tr', ara: 'ar', heb: 'he', hin: 'hi', kor: 'ko', ell: 'el', gre: 'el', hun: 'hu', ron: 'ro', rum: 'ro', ukr: 'uk', bul: 'bg', hrv: 'hr', srp: 'sr', slk: 'sk', slo: 'sk', slv: 'sl', est: 'et', lav: 'lv', lit: 'lt', isl: 'is', ice: 'is', tha: 'th', vie: 'vi', ind: 'id', msa: 'ms', may: 'ms', fas: 'fa', per: 'fa', cat: 'ca' };
  const REGION_ALIASES = { DD: 'DE', BU: 'MM', ZR: 'CD', TP: 'TL', YU: 'RS', FX: 'FR', UK: 'GB', SU: 'RU', CS: 'RS', AN: 'CW', NT: 'SA', YD: 'YE', DY: 'BJ', HV: 'BF', RH: 'ZW', VD: 'VN', QU: 'EU', 840: 'US', 752: 'SE', 826: 'GB', 276: 'DE', 250: 'FR' };
  const VALUE_ALIASES = { ca: { islamicc: 'islamic-civil', 'ethiopic-amete-alem': 'ethioaa' }, ks: { primary: 'level1', tertiary: 'level3' }, ms: { imperial: 'uksystem' }, tz: { cnckg: 'cnsha', eire: 'iedub', est: 'papty', gmt0: 'gmt', uct: 'utc', zulu: 'utc' } };
  const T_VALUE_ALIASES = { m0: { names: 'prprname' } };
  const KEY_TRUE_DROP = true;
  // Sorting that a page cannot change by replacing Array.prototype.sort:
  // a stable insertion sort on a copy (lists here are a handful of items).
  const defaultCmp = (a, b) => (`${a}` < `${b}` ? -1 : `${a}` > `${b}` ? 1 : 0);
  function sorted(list, cmp = defaultCmp) {
    const out = [];
    for (let i = 0; i < list.length; i++) {
      const v = list[i];
      let j = out.length;
      while (j > 0 && cmp(out[j - 1], v) > 0) { out[j] = out[j - 1]; j--; }
      out[j] = v;
    }
    return out;
  }

  // A tag split into its parts, or null if it is not a valid unicode_locale_id.
  function parseTag(tag) {
    if (typeof tag !== 'string' || !tag) return null;
    if (tag.charCodeAt(0) === 45 || tag.charCodeAt(tag.length - 1) === 45) return null;
    for (let k = 0; k < tag.length; k++) {
      const c = tag.charCodeAt(k);
      if (c === 45) { if (tag.charCodeAt(k + 1) === 45) return null; }
      else if (!isAlnumCode(c)) return null;
    }
    const sub = tag.split('-');
    let i = 0;
    const r = { language: '', script: '', region: '', variants: [], extensions: [], privateuse: '' };
    const lang = sub[i];
    if (!isAsciiAlpha(lang) || !(lang.length >= 2 && lang.length <= 3 || lang.length >= 5 && lang.length <= 8)) return null;
    r.language = lower(lang); i++;
    if (i < sub.length && sub[i].length === 4 && isAsciiAlpha(sub[i])) r.script = title(sub[i++]);
    if (i < sub.length && (sub[i].length === 2 && isAsciiAlpha(sub[i]) || sub[i].length === 3 && isAsciiDigit(sub[i]))) r.region = upper(sub[i++]);
    while (i < sub.length && (sub[i].length >= 5 && sub[i].length <= 8 && isAsciiAlnum(sub[i]) || sub[i].length === 4 && isDigitCode(sub[i].charCodeAt(0)) && isAsciiAlnum(sub[i]))) {
      const v = lower(sub[i++]);
      if (r.variants.includes(v)) return null;
      put(r.variants, v);
    }
    const singletons = new Set();
    while (i < sub.length) {
      const s = lower(sub[i]);
      if (s.length !== 1 || !isAsciiAlnum(s)) return null;
      i++;
      if (s === 'x') {
        const rest = sub.slice(i);
        if (!rest.length || rest.some(p => p.length > 8 || !isAsciiAlnum(p))) return null;
        r.privateuse = lower(rest.join('-'));
        i = sub.length;
        break;
      }
      if (singletons.has(s)) return null;
      singletons.add(s);
      const start = i;
      while (i < sub.length && sub[i].length > 1) i++;
      const body = sub.slice(start, i).map(lower);
      if (!body.length) return null;
      if (s === 'u') {
        const u = { attributes: [], keywords: [] };
        let j = 0;
        while (j < body.length && body[j].length >= 3 && body[j].length <= 8 && isAsciiAlnum(body[j])) put(u.attributes, body[j++]);
        while (j < body.length) {
          const key = body[j];
          if (!isUKey(key)) return null;
          j++;
          const vals = [];
          while (j < body.length && body[j].length >= 3 && body[j].length <= 8 && isAsciiAlnum(body[j])) put(vals, body[j++]);
          put(u.keywords, [key, vals.join('-')]);
        }
        put(r.extensions, ['u', u]);
      } else if (s === 't') {
        let j = 0;
        const tlang = [];
        if (body.length && isAsciiAlpha(body[0]) && !isTKey(body[0])) {
          // tlang: a unicode_language_id up to the first tfield key.
          while (j < body.length && !isTKey(body[j])) put(tlang, body[j++]);
          const parsed = parseTag(tlang.join('-'));
          if (!parsed || parsed.extensions.length || parsed.privateuse) return null;
        }
        const fields = [];
        while (j < body.length) {
          const key = body[j];
          if (!isTKey(key)) return null;
          j++;
          const vals = [];
          while (j < body.length && body[j].length >= 3 && body[j].length <= 8 && isAsciiAlnum(body[j])) put(vals, body[j++]);
          if (!vals.length) return null;
          put(fields, [key, vals.join('-')]);
        }
        if (!tlang.length && !fields.length) return null;
        put(r.extensions, ['t', { tlang: tlang.join('-'), fields }]);
      } else {
        if (body.some(p => p.length < 2 || p.length > 8 || !isAsciiAlnum(p))) return null;
        put(r.extensions, [s, body.join('-')]);
      }
    }
    return r;
  }

  // The alias rules of UTS #35 Annex C (CLDR supplemental metadata), as
  // core.json's `alias` holds them (tools/intl/gen_intl_data.mjs).
  const ALIAS = CORE.alias || { lang: {}, pair: {}, region: {} };
  // A replacement "lang[-Script][-RG][-variants]": its language replaces
  // the tag's unless it is "und"; its script and region fill empty fields
  // (or replace the field the rule matched); its variants are added.
  function applyAlias(r, rep, replaceRegion) {
    const p = rep.split('-');
    let i = 1;
    if (p[0] !== 'und') r.language = p[0];
    if (p[i] && p[i].length === 4 && p[i].charCodeAt(0) >= 65 && p[i].charCodeAt(0) <= 90 && isAsciiAlpha(p[i])) { if (!r.script) r.script = p[i]; i++; }
    if (p[i] && ((p[i].length === 2 && isAsciiAlpha(p[i]) && p[i] === upper(p[i])) || (p[i].length === 3 && isAsciiDigit(p[i])))) { if (!r.region || replaceRegion) r.region = p[i]; i++; }
    for (; i < p.length; i++) if (!r.variants.includes(p[i])) put(r.variants, p[i]);
  }
  function canonicalLanguageId(r) {
    // Language and variant rules ("art-lojban", "hy-arevmda"), and variant
    // rules of any language ("und-heploc"), longest first.
    if (r.variants.includes('hepburn') && r.variants.includes('heploc') && ALIAS.pair['und-hepburn-heploc']) {
      r.variants = r.variants.filter(v => v !== 'hepburn' && v !== 'heploc');
      applyAlias(r, ALIAS.pair['und-hepburn-heploc']);
    }
    for (let changed = true, n = 0; changed && n < 8; n++) {
      changed = false;
      for (const v of r.variants) {
        const rep = ALIAS.pair[r.language + '-' + v] || ALIAS.pair['und-' + v];
        if (rep) {
          r.variants = r.variants.filter(x => x !== v);
          applyAlias(r, rep);
          changed = true;
          break;
        }
      }
    }
    // Sign languages by region ("sgn-GR" is gss).
    if (r.language === 'sgn' && r.region && ALIAS.pair['sgn-' + r.region]) {
      const rep = ALIAS.pair['sgn-' + r.region];
      r.region = '';
      applyAlias(r, rep);
    }
    // Aliases of the language (one may bring a script or region with it).
    const alias = ALIAS.lang[r.language] || LANGUAGE_ALIASES[r.language];
    if (alias) applyAlias(r, alias);
    // Region aliases; one with several replacements takes the likely
    // region of the language if it is one of them, else the first.
    const regions = r.region && ALIAS.region[r.region];
    if (regions) {
      let pick = regions[0];
      if (regions.length > 1) {
        const likely = likelyLookup(r.language, r.script, '');
        const lr = likely && likely.split('-').pop();
        if (lr && regions.includes(lr)) pick = lr;
      }
      r.region = pick;
    } else if (r.region && REGION_ALIASES[r.region] && !CORE.alias) r.region = REGION_ALIASES[r.region];
    r.variants = sorted(r.variants);
    return r;
  }

  function tagToString(r) {
    let s = r.language;
    if (r.script) s += '-' + r.script;
    if (r.region) s += '-' + r.region;
    for (const v of r.variants) s += '-' + v;
    const ext = sorted(r.extensions, (a, b) => a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0);
    for (const [k, v] of ext) {
      if (k === 'u') {
        // Attributes sort and lose their duplicates (UTS 35 §3.2.1).
        const parts = sorted(v.attributes).filter((a, i, all) => all.indexOf(a) === i);
        const kw = sorted(v.keywords, (a, b) => a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0);
        const seen = new Set();
        for (const [key, value] of kw) {
          if (seen.has(key)) continue;
          seen.add(key);
          let val = value;
          if (VALUE_ALIASES[key] && VALUE_ALIASES[key][val]) val = VALUE_ALIASES[key][val];
          if (key === 'tz' && ALIAS.tz && ALIAS.tz[val]) val = ALIAS.tz[val];
          if ((key === 'rg' || key === 'sd') && ALIAS.sd && ALIAS.sd[val]) val = ALIAS.sd[val];
          // "yes" is the alias of "true" for the boolean collation keys
          // (CLDR bcp47/collation.xml); other keys keep it.
          if (val === 'yes' && (key === 'kb' || key === 'kc' || key === 'kh' || key === 'kk' || key === 'kn')) val = 'true';
          put(parts, key);
          if (val && !(KEY_TRUE_DROP && val === 'true')) put(parts, val);
        }
        if (parts.length) s += '-u-' + parts.join('-');
      } else if (k === 't') {
        const parts = [];
        if (v.tlang) put(parts, tagToString(canonicalLanguageId(parseTag(v.tlang))).toLowerCase());
        for (const [key, value] of sorted(v.fields, (a, b) => a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)) {
          const val = (T_VALUE_ALIASES[key] && T_VALUE_ALIASES[key][value]) || value;
          put(parts, key, val);
        }
        s += '-t-' + parts.join('-');
      } else s += '-' + k + '-' + v;
    }
    if (r.privateuse) s += '-x-' + r.privateuse;
    return s;
  }

  function canonicalizeTag(tag) {
    const r = parseTag(tag);
    if (!r) throw new RangeError('Incorrect locale information provided');
    return tagToString(canonicalLanguageId(r));
  }

  const localeTags = new WeakMap(); // Intl.Locale objects and their tags

  // CanonicalizeLocaleList (ECMA-402 9.2.1).
  function canonicalizeLocaleList(locales) {
    if (locales === undefined) return [];
    const seen = [];
    let O;
    if (typeof locales === 'string' || localeTags.has(locales)) O = [locales];
    else {
      if (locales === null) throw new TypeError('Cannot convert null to object');
      O = Object(locales);
    }
    const len = Math.min(Math.max(Math.trunc(Number(O.length)) || 0, 0), Number.MAX_SAFE_INTEGER);
    for (let k = 0; k < len; k++) {
      if (!(k in O)) continue;
      const v = O[k];
      if (typeof v !== 'string' && (typeof v !== 'object' || v === null)) throw new TypeError('Language ID should be string or object.');
      const tag = localeTags.has(v) ? localeTags.get(v) : canonicalizeTag(String(v));
      if (!seen.includes(tag)) put(seen, tag);
    }
    return seen;
  }

  // ---- locale data and resolution (ECMA-402 9.2) -------------------------

  // Regions in which a language with data is available as its own locale.
  const WIDE = new Set(['en', 'es', 'fr', 'pt', 'ar', 'de', 'nl', 'it', 'zh', 'ru', 'sw', 'ms', 'sv']);
  const expandLikely = (k, v) => v === 1 ? k : typeof v === 'string' ? (v.charCodeAt(0) === 45 ? k + v : v) : Array.isArray(v) ? v[0] : null;
  function likelyRegion(language) {
    const m = expandLikely(language, CORE.likely[language]);
    return m ? m.split('-').pop() : '';
  }
  function likelyScript(language) {
    const m = expandLikely(language, CORE.likely[language]);
    return m ? m.split('-')[1] || '' : '';
  }
  // The locale data for a tag without extensions.
  function dataTagFor(tag) {
    const r = parseTag(tag);
    if (!r) return 'en';
    const exact = AVAILABLE_LOWER.get(tag.toLowerCase());
    if (exact) return exact;
    const lang = r.language === 'no' ? 'nb' : r.language;
    if (lang === 'zh') {
      if (r.region === 'HK' || r.region === 'MO') return 'zh-HK';
      if (r.script === 'Hant' || r.region === 'TW') return 'zh-TW';
      return 'zh';
    }
    if (lang === 'en' && r.region && !['US', 'PH', 'AS', 'GU', 'MP', 'PR', 'UM', 'VI'].includes(r.region)) {
      const own = AVAILABLE_LOWER.get('en-' + r.region.toLowerCase());
      return own || 'en-GB';
    }
    if (lang === 'es' && r.region && !['ES', 'GQ', 'EA', 'IC'].includes(r.region)) return AVAILABLE_LOWER.get('es-' + r.region.toLowerCase()) || 'es-419';
    if (lang === 'pt' && r.region && r.region !== 'BR') return 'pt-PT';
    if (r.region) {
      const withRegion = AVAILABLE_LOWER.get(lang + '-' + r.region.toLowerCase());
      if (withRegion) return withRegion;
    }
    return AVAILABLE_LOWER.get(lang) || null;
  }
  // Whether a tag (without extensions) is an available locale.
  function isAvailable(tag) {
    if (AVAILABLE_LOWER.has(tag.toLowerCase())) return true;
    const r = parseTag(tag);
    if (!r || r.variants.length) return false;
    const lang = r.language;
    if (!AVAILABLE_LOWER.has(lang) && lang !== 'no' && !(lang === 'zh')) return false;
    if (r.script && !(lang === 'zh' && (r.script === 'Hans' || r.script === 'Hant')) && r.script !== likelyScript(lang)) return false;
    if (!r.region) return true;
    if (r.region === likelyRegion(lang)) return true;
    if (WIDE.has(lang)) {
      const d = loadData('en');
      return !!(d && d.names.region[r.region]);
    }
    return false;
  }
  // BestAvailableLocale (9.2.2).
  function bestAvailable(tag) {
    let candidate = tag;
    for (;;) {
      if (isAvailable(candidate)) return candidate;
      let pos = candidate.lastIndexOf('-');
      if (pos < 0) return undefined;
      if (pos >= 2 && candidate[pos - 2] === '-') pos -= 2;
      candidate = candidate.slice(0, pos);
    }
  }
  // A tag without its extensions and private use part.
  const baseTag = tag => {
    const r = parseTag(tag);
    return r ? tagToString({ language: r.language, script: r.script, region: r.region, variants: r.variants, extensions: [], privateuse: '' }) : tag;
  };
  const unicodeKeywords = tag => {
    const r = parseTag(tag);
    const u = r && r.extensions.find(e => e[0] === 'u');
    return u ? u[1].keywords : [];
  };
  const DEFAULT_LOCALE = (() => {
    try { const t = canonicalizeTag(DEFAULT_TAG); return bestAvailable(t) || 'en-US'; } catch (e) { return 'en-US'; }
  })();

  // Supported values of the extension keys.
  // The numbering systems with simple digit mappings (ECMA-402 Table 10),
  // by their zero digit.
  const NUMBERING = { adlm: '𞥐', ahom: '𑜰', arab: '٠', arabext: '۰', bali: '᭐', beng: '০', bhks: '𑱐', brah: '𑁦', cakm: '𑄶', cham: '꩐', deva: '०', diak: '𑥐', fullwide: '０', gara: '𐵀', gong: '𑶠', gonm: '𑵐', gujr: '૦', gukh: '𖄰', guru: '੦', hanidec: '〇一二三四五六七八九', hmng: '𖭐', hmnp: '𞅀', java: '꧐', kali: '꤀', kawi: '𑽐', khmr: '០', knda: '೦', krai: '𖵰', lana: '᪀', lanatham: '᪐', laoo: '໐', latn: '0', lepc: '᱀', limb: '᥆', mathbold: '𝟎', mathdbl: '𝟘', mathmono: '𝟶', mathsanb: '𝟬', mathsans: '𝟢', mlym: '൦', modi: '𑙐', mong: '᠐', mroo: '𖩠', mtei: '꯰', mymr: '၀', mymrepka: '𑛚', mymrpao: '𑛐', mymrshan: '႐', mymrtlng: '꧰', nagm: '𞓰', newa: '𑑐', nkoo: '߀', olck: '᱐', onao: '𞗱', orya: '୦', osma: '𐒠', outlined: '𜳰', rohg: '𐴰', saur: '꣐', segment: '🯰', shrd: '𑇐', sind: '𑋰', sinh: '෦', sora: '𑃰', sund: '᮰', sunu: '𑯰', takr: '𑛀', talu: '᧐', tamldec: '௦', telu: '౦', thai: '๐', tibt: '༠', tirh: '𑓐', tnsa: '𖫀', tols: '𑷠', vaii: '꘠', wara: '𑣠', wcho: '𞋰' };
  const digitsOf = nu => {
    const z = NUMBERING[nu];
    if (!z || nu === 'latn') return null;
    if (Array.from(z).length === 10) return Array.from(z);
    return Array.from({ length: 10 }, (_, i) => String.fromCodePoint(z.codePointAt(0) + i));
  };
  const SUPPORTED_EXT = {
    ca: ['chinese', 'dangi', 'gregory', 'islamic-civil', 'iso8601'],
    nu: Object.keys(NUMBERING),
    hc: ['h11', 'h12', 'h23', 'h24'],
    co: ['emoji', 'eor'],
    kn: ['true', 'false'],
    kf: ['upper', 'lower', 'false'],
  };
  const supportedExtFor = (key, found) => {
    if (key === 'co') {
      const r = parseTag(found);
      return r && r.language === 'de' ? ['emoji', 'eor', 'phonebk'] : SUPPORTED_EXT.co;
    }
    return SUPPORTED_EXT[key] || [];
  };

  // ResolveLocale (9.2.7): the locale, its data, and the extension values.
  function resolveLocale(requested, options, relevant, availFn = bestAvailable) {
    let found = null, foundTag = null;
    for (const tag of requested) {
      const best = availFn(baseTag(tag));
      if (best) { found = best; foundTag = tag; break; }
    }
    if (!found) { found = DEFAULT_LOCALE; foundTag = null; }
    const keywords = foundTag ? unicodeKeywords(foundTag) : [];
    const result = nullProto({ locale: found, dataLocale: found });
    const supportedExt = [];
    for (const key of relevant) {
      const supported = supportedExtFor(key, found);
      let value = null, ext = '';
      const kw = keywords.find(k => k[0] === key);
      if (kw) {
        const v = kw[1] === '' ? 'true' : kw[1];
        if (supported.includes(v)) { value = v; ext = '-' + key + (v === 'true' ? '' : '-' + v); }
      }
      if (options && hasOwn(options, key)) {
        const ov = options[key];
        if (ov === null) {
          if (value !== null) { value = null; ext = ''; }
        } else if (ov !== undefined) {
          const os = String(ov);
          if (supported.includes(os) || key === 'kn' && (os === 'true' || os === 'false')) {
            if (os !== value) { value = os; ext = ''; }
          }
        }
      }
      result[key] = value;
      if (ext) put(supportedExt, ext);
    }
    if (supportedExt.length) {
      const pu = found.indexOf('-x-');
      result.locale = pu < 0 ? found + '-u' + supportedExt.join('') : found.slice(0, pu) + '-u' + supportedExt.join('') + found.slice(pu);
    }
    result.data = loadData(dataTagFor(found) || 'en') || loadData('en');
    return result;
  }

  function supportedLocalesOf(locales, options, availFn = bestAvailable) {
    const requested = canonicalizeLocaleList(locales);
    const o = coerceOptions(options);
    getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
    const out = [];
    for (const tag of requested) {
      if (availFn(baseTag(tag))) put(out, tag);
    }
    return out;
  }

  // ---- options (ECMA-402 9.2.10-) -----------------------------------------

  function coerceOptions(options) {
    if (options === undefined) return Object.create(null);
    if (options === null) throw new TypeError('Cannot convert null to object');
    return Object(options);
  }
  function getOptionsObject(options) {
    if (options === undefined) return Object.create(null);
    if (typeof options === 'object' && options !== null || typeof options === 'function') return options;
    throw new TypeError('Options must be an object');
  }
  function getOption(o, prop, type, values, fallback) {
    let v = o[prop];
    if (v === undefined) return fallback;
    if (type === 'boolean') v = Boolean(v);
    else if (type === 'number') { v = Number(v); if (Number.isNaN(v)) throw new RangeError(prop + ' value is out of range.'); }
    else v = `${v}`;
    if (values !== undefined && !values.includes(v)) throw new RangeError(`Value ${v} out of range for Intl options property ${prop}`);
    return v;
  }
  function defaultNumberOption(v, min, max, fallback) {
    if (v === undefined) return fallback;
    v = Number(v);
    if (Number.isNaN(v) || v < min || v > max) throw new RangeError('Value out of range.');
    return Math.floor(v);
  }
  const getNumberOption = (o, prop, min, max, fallback) => defaultNumberOption(o[prop], min, max, fallback);
  const TYPE_SEQUENCE = { test: isTypeSequence };

  // ---- decimals ----------------------------------------------------------
  // A number as m × 10^e with a BigInt m >= 0 and a sign, exact.

  const ZERO = BigInt(0), ONE = BigInt(1), TEN = BigInt(10);
  const POW10_TABLE = [];
  { let p = ONE; for (let i = 0; i <= 32; i++) { POW10_TABLE.push(p); p *= TEN; } }
  const pow10 = n => (n >= 0 && n <= 32 ? POW10_TABLE[n] : TEN ** BigInt(n));
  function decimalOf(x) {
    // x: a Number, BigInt or string already checked.
    if (typeof x === 'bigint') return { neg: x < ZERO, m: x < ZERO ? -x : x, e: 0 };
    if (typeof x === 'string') return decimalOfString(x);
    if (Number.isNaN(x)) return { nan: true };
    if (!Number.isFinite(x)) return { inf: true, neg: x < 0 };
    const neg = x < 0 || Object.is(x, -0);
    return decimalOfString(String(Math.abs(x)), neg);
  }
  function decimalOfString(s, neg) {
    let sign = !!neg;
    let start = 0;
    const c0 = s.charCodeAt(0);
    if (c0 === 45) { sign = true; start = 1; } else if (c0 === 43) start = 1;
    let exp = 0;
    let end = s.length;
    let ei = s.indexOf('e', start);
    if (ei < 0) ei = s.indexOf('E', start);
    if (ei >= 0) { exp = Number(s.slice(ei + 1)); end = ei; }
    const dot = s.indexOf('.', start);
    let digits;
    if (dot >= 0 && dot < end) {
      digits = s.slice(start, dot) + s.slice(dot + 1, end);
      exp -= end - dot - 1;
    } else {
      digits = start === 0 && end === s.length ? s : s.slice(start, end);
    }
    let nz = 0;
    while (nz < digits.length && digits.charCodeAt(nz) === 48) nz++;
    if (nz >= digits.length) return { neg: sign, m: ZERO, e: exp };
    if (nz > 0) digits = digits.slice(nz);
    return { neg: sign, m: BigInt(digits), e: exp };
  }
  // ToIntlMathematicalValue: a string is read as a decimal, exactly.
  function toIntlValue(v) {
    if (typeof v === 'bigint') return decimalOf(v);
    const p = typeof v === 'object' && v !== null ? (typeof v.valueOf === 'function' || typeof v[Symbol.toPrimitive] === 'function' ? toPrimitive(v) : v) : v;
    if (typeof p === 'bigint') return decimalOf(p);
    if (typeof p === 'string') {
      const t = p.trim();
      if (t === '') return decimalOf(0);
      if (/^[+-]?Infinity$/.test(t)) return { inf: true, neg: t[0] === '-' };
      if (/^[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?$/i.test(t)) {
        const d = decimalOfString(t);
        if (d.m === ZERO && t[0] === '-') d.neg = true;
        return d;
      }
      if (/^0[xob]/i.test(t)) { const n = Number(t); return Number.isNaN(n) ? { nan: true } : decimalOf(BigInt(t)); }
      return { nan: true };
    }
    return decimalOf(Number(p));
  }
  const toPrimitive = v => {
    const f = v[Symbol.toPrimitive];
    if (f !== undefined && f !== null) {
      const r = f.call(v, 'number');
      if (typeof r === 'object' && r !== null) throw new TypeError('Cannot convert object to primitive value');
      return r;
    }
    for (const name of ['valueOf', 'toString']) {
      const g = v[name];
      if (typeof g === 'function') { const r = g.call(v); if (typeof r !== 'object' || r === null) return r; }
    }
    throw new TypeError('Cannot convert object to primitive value');
  };
  // The decimal exponent of the leading digit (floor(log10 |x|)); 0 for 0.
  const magnitude = d => d.m === ZERO ? 0 : d.m.toString().length - 1 + d.e;

  // Rounds to a multiple of increment × 10^pos.
  function roundAt(d, pos, mode, increment) {
    if (d.m === ZERO) return { neg: d.neg, m: ZERO, e: pos };
    let m = d.m, e = d.e;
    if (e >= pos && increment === 1) return { neg: d.neg, m: m * pow10(e - pos), e: pos };
    if (e > pos) { m *= pow10(e - pos); e = pos; }
    const unit = BigInt(increment) * pow10(pos - e);
    let q = m / unit;
    const r = m % unit;
    if (r !== ZERO) {
      const twice = r * BigInt(2);
      const half = twice === unit ? 0 : twice > unit ? 1 : -1;
      // Modes as for a positive number; ceil and floor depend on the sign.
      let up;
      switch (mode) {
        case 'ceil': up = !d.neg; break;
        case 'floor': up = d.neg; break;
        case 'expand': up = true; break;
        case 'trunc': up = false; break;
        case 'halfCeil': up = half > 0 || half === 0 && !d.neg; break;
        case 'halfFloor': up = half > 0 || half === 0 && d.neg; break;
        case 'halfTrunc': up = half > 0; break;
        case 'halfEven': up = half > 0 || half === 0 && q % BigInt(2) === ONE; break;
        default: up = half >= 0; // halfExpand
      }
      if (up) q += ONE;
    }
    return { neg: d.neg, m: q * BigInt(increment), e: pos };
  }
  // The digits of a rounded decimal with at least minFrac fraction digits (and
  // fraction zeros beyond that cut), at least minInt integer digits.
  function digitStrings(d, minFrac, maxFrac, minInt) {
    let s = d.m.toString();
    let frac = '';
    if (d.e < 0) {
      const k = -d.e;
      if (s.length <= k) s = '0'.repeat(k - s.length + 1) + s;
      frac = s.slice(s.length - k);
      s = s.slice(0, s.length - k);
    } else if (d.e > 0) s += '0'.repeat(d.e);
    while (frac.length > minFrac && frac.endsWith('0')) frac = frac.slice(0, -1);
    while (frac.length < minFrac) frac += '0';
    if (maxFrac !== undefined && frac.length > maxFrac) frac = frac.slice(0, maxFrac);
    s = s.replace(/^0+(?=\d)/, '');
    while (s.length < minInt) s = '0' + s;
    return [s, frac];
  }

  // ---- plural rules (CLDR) -------------------------------------------------
  // Operands from a formatted number: n, i, v, f, t (and e = 0).

  // LDML plural operands of a decimal string; `exponent` (the c/e operand)
  // shifts the digits to the whole value first.
  function operands(int, frac, exponent) {
    if (exponent) {
      let digits = int + frac, point = int.length + exponent;
      if (point <= 0) { digits = '0'.repeat(1 - point) + digits; point = 1; }
      if (digits.length < point) digits += '0'.repeat(point - digits.length);
      int = digits.slice(0, point).replace(/^0+(?=\d)/, ''); frac = digits.slice(point);
    }
    const t = frac.replace(/0+$/, '');
    return { n: Number(int + (frac ? '.' + frac : '')), i: Number(int), v: frac.length, f: Number(frac || '0'), t: Number(t || '0'), w: t.length, e: exponent || 0 };
  }
  const inR = (x, a, b) => Number.isInteger(x) && x >= a && x <= b;
  const MILLION = o => o.e === 0 && o.i !== 0 && o.i % 1000000 === 0 && o.v === 0 || !(o.e >= 0 && o.e <= 5);
  const CARDINAL = {
    one_i1v0: o => o.i === 1 && o.v === 0 ? 'one' : 'other',
    one_n1: o => o.n === 1 ? 'one' : 'other',
    none: () => 'other',
    fr: o => o.i === 0 || o.i === 1 ? 'one' : MILLION(o) ? 'many' : 'other',
    pt: o => inR(o.i, 0, 1) ? 'one' : MILLION(o) ? 'many' : 'other',
    it: o => o.i === 1 && o.v === 0 ? 'one' : MILLION(o) ? 'many' : 'other',
    es: o => o.n === 1 ? 'one' : MILLION(o) ? 'many' : 'other',
    da: o => o.n === 1 || o.t !== 0 && (o.i === 0 || o.i === 1) ? 'one' : 'other',
    is: o => o.t === 0 && o.i % 10 === 1 && o.i % 100 !== 11 || o.t % 10 === 1 && o.t % 100 !== 11 ? 'one' : 'other',
    lv: o => {
      const n10 = o.n % 10, n100 = o.n % 100, f10 = o.f % 10, f100 = o.f % 100;
      if (n10 === 0 || inR(n100, 11, 19) || o.v === 2 && inR(f100, 11, 19)) return 'zero';
      if (n10 === 1 && n100 !== 11 || o.v === 2 && f10 === 1 && f100 !== 11 || o.v !== 2 && f10 === 1) return 'one';
      return 'other';
    },
    lt: o => {
      const n10 = o.n % 10, n100 = o.n % 100;
      if (n10 === 1 && !inR(n100, 11, 19)) return 'one';
      if (inR(n10, 2, 9) && !inR(n100, 11, 19)) return 'few';
      if (o.f !== 0) return 'many';
      return 'other';
    },
    pl: o => {
      if (o.i === 1 && o.v === 0) return 'one';
      const i10 = o.i % 10, i100 = o.i % 100;
      if (o.v === 0 && inR(i10, 2, 4) && !inR(i100, 12, 14)) return 'few';
      if (o.v === 0 && (o.i !== 1 && inR(i10, 0, 1) || inR(i10, 5, 9) || inR(i100, 12, 14))) return 'many';
      return 'other';
    },
    cs: o => o.i === 1 && o.v === 0 ? 'one' : inR(o.i, 2, 4) && o.v === 0 ? 'few' : o.v !== 0 ? 'many' : 'other',
    ru: o => {
      const i10 = o.i % 10, i100 = o.i % 100;
      if (o.v === 0 && i10 === 1 && i100 !== 11) return 'one';
      if (o.v === 0 && inR(i10, 2, 4) && !inR(i100, 12, 14)) return 'few';
      if (o.v === 0 && (i10 === 0 || inR(i10, 5, 9) || inR(i100, 11, 14))) return 'many';
      return 'other';
    },
    hr: o => {
      const i10 = o.i % 10, i100 = o.i % 100, f10 = o.f % 10, f100 = o.f % 100;
      if (o.v === 0 && i10 === 1 && i100 !== 11 || f10 === 1 && f100 !== 11) return 'one';
      if (o.v === 0 && inR(i10, 2, 4) && !inR(i100, 12, 14) || inR(f10, 2, 4) && !inR(f100, 12, 14)) return 'few';
      return 'other';
    },
    sl: o => {
      const i100 = o.i % 100;
      if (o.v === 0 && i100 === 1) return 'one';
      if (o.v === 0 && i100 === 2) return 'two';
      if (o.v === 0 && inR(i100, 3, 4) || o.v !== 0) return 'few';
      return 'other';
    },
    ro: o => o.i === 1 && o.v === 0 ? 'one' : o.v !== 0 || o.n === 0 || o.n !== 1 && inR(o.n % 100, 1, 19) ? 'few' : 'other',
    he: o => o.i === 1 && o.v === 0 || o.i === 0 && o.v !== 0 ? 'one' : o.i === 2 && o.v === 0 ? 'two' : 'other',
    ar: o => {
      const n100 = o.n % 100;
      if (o.n === 0) return 'zero';
      if (o.n === 1) return 'one';
      if (o.n === 2) return 'two';
      if (inR(n100, 3, 10)) return 'few';
      if (inR(n100, 11, 99)) return 'many';
      return 'other';
    },
    hi: o => o.i === 0 || o.n === 1 ? 'one' : 'other',
    fil: o => o.v === 0 && (o.i === 1 || o.i === 2 || o.i === 3) || o.v === 0 && ![4, 6, 9].includes(o.i % 10) || o.v !== 0 && ![4, 6, 9].includes(o.f % 10) ? 'one' : 'other',
    ptPT: o => o.i === 1 && o.v === 0 ? 'one' : MILLION(o) ? 'many' : 'other',
    gv: o => {
      if (o.v !== 0) return 'many';
      const i10 = o.i % 10, i100 = o.i % 100;
      if (i10 === 1) return 'one';
      if (i10 === 2) return 'two';
      if (i100 === 0 || i100 === 20 || i100 === 40 || i100 === 60 || i100 === 80) return 'few';
      return 'other';
    },
  };
  const ORDINAL = {
    none: () => 'other',
    en: o => {
      const n10 = o.n % 10, n100 = o.n % 100;
      return n10 === 1 && n100 !== 11 ? 'one' : n10 === 2 && n100 !== 12 ? 'two' : n10 === 3 && n100 !== 13 ? 'few' : 'other';
    },
    sv: o => (o.n % 10 === 1 || o.n % 10 === 2) && o.n % 100 !== 11 && o.n % 100 !== 12 ? 'one' : 'other',
    one1: o => o.n === 1 ? 'one' : 'other',
    hu: o => o.n === 1 || o.n === 5 ? 'one' : 'other',
    it: o => [11, 8, 80, 800].includes(o.n) ? 'many' : 'other',
    ca: o => o.n === 1 || o.n === 3 ? 'one' : o.n === 2 ? 'two' : o.n === 4 ? 'few' : 'other',
    hi: o => o.n === 1 ? 'one' : o.n === 2 || o.n === 3 ? 'two' : o.n === 4 ? 'few' : o.n === 6 ? 'many' : 'other',
    uk: o => o.n % 10 === 3 && o.n % 100 !== 13 ? 'few' : 'other',
    ka: o => o.i === 1 ? 'one' : o.i === 0 || inR(o.i % 100, 2, 20) || o.i % 100 === 40 || o.i % 100 === 60 || o.i % 100 === 80 ? 'many' : 'other',
  };
  const CARDINAL_OF = {
    en: 'one_i1v0', de: 'one_i1v0', nl: 'one_i1v0', sv: 'one_i1v0', fi: 'one_i1v0', et: 'one_i1v0', nn: 'one_n1', ca: 'it', it: 'it', ur: 'one_i1v0', sw: 'one_i1v0', gl: 'one_i1v0', fy: 'one_i1v0', ji: 'one_i1v0', yi: 'one_i1v0',
    nb: 'one_n1', no: 'one_n1', el: 'one_n1', bg: 'one_n1', hu: 'one_n1', tr: 'one_n1', af: 'one_n1', sq: 'one_n1', az: 'one_n1', eu: 'one_n1', ka: 'one_n1', kk: 'one_n1', ky: 'one_n1', mn: 'one_n1', ta: 'one_n1', te: 'one_n1', uz: 'one_n1', ml: 'one_n1',
    ja: 'none', ko: 'none', zh: 'none', th: 'none', vi: 'none', id: 'none', ms: 'none', my: 'none', lo: 'none', km: 'none', yue: 'none',
    fr: 'fr', pt: 'pt', es: 'es', da: 'da', is: 'is', lv: 'lv', lt: 'lt', pl: 'pl', cs: 'cs', sk: 'cs', ru: 'ru', uk: 'ru', be: 'ru', hr: 'hr', sr: 'hr', bs: 'hr', sl: 'sl', ro: 'ro', mo: 'ro', he: 'he', iw: 'he', ar: 'ar', hi: 'hi', fa: 'hi', bn: 'hi', gu: 'hi', kn: 'hi', mr: 'one_n1', zu: 'hi', am: 'hi', fil: 'fil', tl: 'fil', gv: 'gv',
  };
  const EXTRA_PLURAL_CATS = { gv: { cardinal: ['one', 'two', 'few', 'many', 'other'], ordinal: ['other'] } };
  function bestAvailablePlural(tag) {
    const b = bestAvailable(tag);
    if (b) return b;
    const r = parseTag(tag);
    if (r && !r.script && !r.region && !r.variants.length && hasOwn(EXTRA_PLURAL_CATS, r.language)) return r.language;
    return undefined;
  }
  const ORDINAL_OF = { en: 'en', sv: 'sv', fr: 'one1', ro: 'one1', ms: 'one1', vi: 'one1', fil: 'one1', tl: 'one1', ga: 'one1', hy: 'one1', lo: 'one1', hu: 'hu', it: 'it', ca: 'ca', hi: 'hi', gu: 'hi', uk: 'uk', ka: 'ka' };
  function pluralFn(locale, type) {
    const r = parseTag(locale) || { language: 'en', region: '' };
    if (type === 'ordinal') return ORDINAL[ORDINAL_OF[r.language] || 'none'];
    if (r.language === 'pt' && r.region && r.region !== 'BR') return CARDINAL.ptPT;
    return CARDINAL[CARDINAL_OF[r.language] || 'one_i1v0'];
  }
  const CATEGORY_ORDER = ['zero', 'one', 'two', 'few', 'many', 'other'];

  // ---- NumberFormat (ECMA-402 §16) ---------------------------------------

  const STYLES = ['decimal', 'percent', 'currency', 'unit'];
  const SANCTIONED = new Set(['acre', 'bit', 'byte', 'celsius', 'centimeter', 'day', 'degree', 'fahrenheit', 'fluid-ounce', 'foot', 'gallon', 'gigabit', 'gigabyte', 'gram', 'hectare', 'hour', 'inch', 'kilobit', 'kilobyte', 'kilogram', 'kilometer', 'liter', 'megabit', 'megabyte', 'meter', 'microsecond', 'mile', 'mile-scandinavian', 'milliliter', 'millimeter', 'millisecond', 'minute', 'month', 'nanosecond', 'ounce', 'percent', 'petabyte', 'pound', 'second', 'stone', 'terabit', 'terabyte', 'week', 'yard', 'year']);
  const isWellFormedUnit = u => {
    if (SANCTIONED.has(u)) return true;
    const i = u.indexOf('-per-');
    return i > 0 && SANCTIONED.has(u.slice(0, i)) && SANCTIONED.has(u.slice(i + 5));
  };
  const INCREMENTS = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000];
  const ROUNDING_MODES = ['ceil', 'floor', 'expand', 'trunc', 'halfCeil', 'halfFloor', 'halfExpand', 'halfTrunc', 'halfEven'];

  // SetNumberFormatDigitOptions (16.1.3).
  function digitOptions(s, o, mnfdDefault, mxfdDefault, notation) {
    const mnid = getNumberOption(o, 'minimumIntegerDigits', 1, 21, 1);
    const mnfd = o.minimumFractionDigits, mxfd = o.maximumFractionDigits;
    const mnsd = o.minimumSignificantDigits, mxsd = o.maximumSignificantDigits;
    s.minimumIntegerDigits = mnid;
    const increment = getNumberOption(o, 'roundingIncrement', 1, 5000, 1);
    if (!INCREMENTS.includes(increment)) throw new RangeError('roundingIncrement value is out of range.');
    const mode = getOption(o, 'roundingMode', 'string', ROUNDING_MODES, 'halfExpand');
    const priority = getOption(o, 'roundingPriority', 'string', ['auto', 'morePrecision', 'lessPrecision'], 'auto');
    const tzd = getOption(o, 'trailingZeroDisplay', 'string', ['auto', 'stripIfInteger'], 'auto');
    if (increment !== 1) mxfdDefault = mnfdDefault;
    s.roundingIncrement = increment; s.roundingMode = mode; s.trailingZeroDisplay = tzd;
    const hasSd = mnsd !== undefined || mxsd !== undefined;
    const hasFd = mnfd !== undefined || mxfd !== undefined;
    let needSd = true, needFd = true;
    if (priority === 'auto') {
      needSd = hasSd;
      if (needSd || !hasFd && notation === 'compact') needFd = false;
    }
    if (needSd) {
      if (hasSd) {
        s.minimumSignificantDigits = defaultNumberOption(mnsd, 1, 21, 1);
        s.maximumSignificantDigits = defaultNumberOption(mxsd, s.minimumSignificantDigits, 21, 21);
      } else { s.minimumSignificantDigits = 1; s.maximumSignificantDigits = 21; }
    }
    if (needFd) {
      if (hasFd) {
        let a = defaultNumberOption(mnfd, 0, 100, undefined), b = defaultNumberOption(mxfd, 0, 100, undefined);
        if (a === undefined) a = Math.min(mnfdDefault, b);
        else if (b === undefined) b = Math.max(mxfdDefault, a);
        else if (a > b) throw new RangeError('maximumFractionDigits value is out of range.');
        s.minimumFractionDigits = a; s.maximumFractionDigits = b;
      } else { s.minimumFractionDigits = mnfdDefault; s.maximumFractionDigits = mxfdDefault; }
    }
    if (!needSd && !needFd) {
      s.minimumFractionDigits = 0; s.maximumFractionDigits = 0; s.minimumSignificantDigits = 1; s.maximumSignificantDigits = 2;
      s.roundingType = 'morePrecision'; s.roundingPriority = 'morePrecision';
    } else if (priority === 'auto') {
      s.roundingType = hasSd ? 'significantDigits' : 'fractionDigits'; s.roundingPriority = 'auto';
    } else { s.roundingType = priority; s.roundingPriority = priority; }
    if (increment !== 1) {
      if (s.roundingType !== 'fractionDigits') throw new TypeError('roundingIncrement is only allowed with fraction digits');
      if (s.maximumFractionDigits !== s.minimumFractionDigits) throw new RangeError('maximumFractionDigits must equal minimumFractionDigits with a rounding increment');
    }
  }

  // Rounds |x| as the settings say: the decimal and its digits.
  function roundNumber(s, d) {
    let pickR, pickMinFrac;
    if (s.roundingType === 'fractionDigits') {
      pickR = roundAt(d, -s.maximumFractionDigits, s.roundingMode, s.roundingIncrement);
      pickMinFrac = s.minimumFractionDigits;
    } else if (s.roundingType === 'significantDigits') {
      const mag = magnitude(d);
      pickR = roundAt(d, mag - s.maximumSignificantDigits + 1, s.roundingMode, 1);
      const m2 = magnitude(pickR);
      pickMinFrac = Math.max(0, s.minimumSignificantDigits - m2 - 1);
    } else {
      const mag = magnitude(d);
      const sdPos = mag - s.maximumSignificantDigits + 1;
      const sdR = roundAt(d, sdPos, s.roundingMode, 1);
      const sdMinFrac = Math.max(0, s.minimumSignificantDigits - magnitude(sdR) - 1);
      const fdPos = -s.maximumFractionDigits;
      const fdR = roundAt(d, fdPos, s.roundingMode, s.roundingIncrement);
      const fdMinFrac = s.minimumFractionDigits;
      const useSd = s.roundingType === 'morePrecision' ? sdPos <= fdPos : sdPos > fdPos;
      pickR = useSd ? sdR : fdR;
      pickMinFrac = useSd ? sdMinFrac : fdMinFrac;
    }
    let [int, frac] = digitStrings(pickR, pickMinFrac, undefined, s.minimumIntegerDigits);
    if (s.trailingZeroDisplay === 'stripIfInteger' && /^0*$/.test(frac)) frac = '';
    return { r: pickR, int, frac };
  }

  function groupInt(int, data, useGrouping, acc) {
    if (!useGrouping) return [int];
    const g1 = data.num.g1, g2 = acc && data.num.accG2 ? data.num.accG2 : data.num.g2;
    let min = useGrouping === 'min2' ? 2 : useGrouping === 'always' ? 1 : data.num.minGrp;
    if (int.length < g1 + min) return [int];
    const groups = [int.slice(-g1)];
    let rest = int.slice(0, -g1);
    while (rest.length > g2) { groups.unshift(rest.slice(-g2)); rest = rest.slice(0, -g2); }
    if (rest) groups.unshift(rest);
    return groups;
  }

  // The parts of a template, with the number's own parts at NUM.
  function fillTemplate(tpl, numParts, values) {
    const parts = [];
    let lit = '';
    const flush = () => { if (lit) { put(parts, { type: 'literal', value: lit }); lit = ''; } };
    for (let i = 0; i < tpl.length; i++) {
      const c = tpl[i];
      if (c === NUM) { flush(); put(parts, ...numParts); }
      else if (c === SIGN) { flush(); if (values.sign) put(parts, values.sign); }
      else if (c === PCT) { flush(); put(parts, { type: 'percentSign', value: values.percent }); }
      else if (c === CUR) { flush(); put(parts, { type: 'currency', value: values.currency }); }
      else if (c === CMP || c === UNIT) {
        flush();
        const j = tpl.indexOf(END, i);
        put(parts, { type: c === CMP ? 'compact' : 'unit', value: tpl.slice(i + 1, j) });
        i = j;
      } else lit += c;
    }
    flush();
    return parts;
  }

  const FALLBACK_SYMBOL = Symbol('IntlLegacyConstructedSymbol');
  const legacyCtors = new Map();
  const isPrototypeOf = Object.prototype.isPrototypeOf;
  // OrdinaryHasInstance (ECMA-262 §7.3.21) for a constructor with an
  // ordinary, non-writable `prototype`.
  function ordinaryHasInstance(C, o) {
    if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return false;
    return Reflect.apply(isPrototypeOf, C.prototype, [o]);
  }
  function unwrapLegacy(o, slots) {
    if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return o;
    const F = legacyCtors.get(slots === nfSlots ? NumberFormat : DateTimeFormat);
    if (!slots.has(o) && F && ordinaryHasInstance(F, o)) return o[FALLBACK_SYMBOL];
    return o;
  }
  const nfSlots = new WeakMap();
  function nfState(nf, method) {
    if (method === 'format' || method === 'resolvedOptions') nf = unwrapLegacy(nf, nfSlots);
    const s = nfSlots.get(nf);
    if (!s) throw new TypeError(`Method Intl.NumberFormat.prototype.${method} called on incompatible receiver`);
    return s;
  }

  class NumberFormat {
    constructor(locales, options) {
      const requested = canonicalizeLocaleList(locales);
      const o = coerceOptions(options);
      const s = Object.create(null);
      const opt = Object.create(null);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const nu = getOption(o, 'numberingSystem', 'string', undefined, undefined);
      if (nu !== undefined && !TYPE_SEQUENCE.test(nu)) throw new RangeError('Invalid numberingSystem : ' + nu);
      opt.nu = nu;
      const r = resolveLocale(requested, opt, ['nu']);
      s.locale = r.locale; s.data = r.data; s.dataLocale = r.dataLocale;
      s.numberingSystem = r.nu || 'latn';
      // SetNumberFormatUnitOptions.
      const style = getOption(o, 'style', 'string', STYLES, 'decimal');
      s.style = style;
      const currency = getOption(o, 'currency', 'string', undefined, undefined);
      if (currency !== undefined && !(currency.length === 3 && isAsciiAlpha(currency))) throw new RangeError('Invalid currency code : ' + currency);
      if (style === 'currency' && currency === undefined) throw new TypeError('Currency code is required with currency style.');
      const currencyDisplay = getOption(o, 'currencyDisplay', 'string', ['code', 'symbol', 'narrowSymbol', 'name'], 'symbol');
      const currencySign = getOption(o, 'currencySign', 'string', ['standard', 'accounting'], 'standard');
      const unit = getOption(o, 'unit', 'string', undefined, undefined);
      if (unit !== undefined && !isWellFormedUnit(unit)) throw new RangeError('Invalid unit argument for Intl.NumberFormat() \'' + unit + '\'');
      if (style === 'unit' && unit === undefined) throw new TypeError('Unit is required with unit style.');
      const unitDisplay = getOption(o, 'unitDisplay', 'string', ['short', 'narrow', 'long'], 'short');
      if (style === 'currency') { s.currency = upper(currency); s.currencyDisplay = currencyDisplay; s.currencySign = currencySign; }
      if (style === 'unit') { s.unit = unit; s.unitDisplay = unitDisplay; }
      const notation = getOption(o, 'notation', 'string', ['standard', 'scientific', 'engineering', 'compact'], 'standard');
      s.notation = notation;
      let mnfdDefault, mxfdDefault;
      if (style === 'currency' && notation === 'standard') {
        const cd = hasOwn(CORE.digits, s.currency) ? CORE.digits[s.currency] : 2;
        mnfdDefault = cd; mxfdDefault = cd;
      } else { mnfdDefault = 0; mxfdDefault = style === 'percent' ? 0 : 3; }
      digitOptions(s, o, mnfdDefault, mxfdDefault, notation);
      const compactDisplay = getOption(o, 'compactDisplay', 'string', ['short', 'long'], 'short');
      if (notation === 'compact') s.compactDisplay = compactDisplay;
      const defaultGrouping = notation === 'compact' ? 'min2' : 'auto';
      let g = o.useGrouping;
      if (g === undefined) g = defaultGrouping;
      else if (g === true) g = 'always';
      else if (!g) g = false;
      else {
        g = String(g);
        if (g === 'true' || g === 'false') g = defaultGrouping;
        else if (!['min2', 'auto', 'always'].includes(g)) throw new RangeError('Value ' + g + ' out of range for Intl.NumberFormat options property useGrouping');
      }
      s.useGrouping = g;
      s.signDisplay = getOption(o, 'signDisplay', 'string', ['auto', 'never', 'always', 'exceptZero', 'negative'], 'auto');
      nfSlots.set(this, s);
    }
    get format() {
      const s = nfState(this, 'format');
      if (!s.bound) {
        let fast = null;
        if (
          s.notation === 'standard' &&
          s.numberingSystem === 'latn' &&
          s.roundingIncrement === 1 &&
          s.roundingMode === 'halfExpand' &&
          s.roundingPriority === 'auto' &&
          s.minimumSignificantDigits === undefined &&
          s.signDisplay === 'auto' &&
          s.trailingZeroDisplay === 'auto' &&
          (s.style === 'decimal' || (s.style === 'currency' && s.currencyDisplay !== 'name') || s.style === 'percent' || s.style === 'unit')
        ) {
          const splitAffix = parts => {
            let pre = '', suf = '', seenNum = false;
            for (let i = 0; i < parts.length; i++) {
              const t = parts[i].type;
              if (t === 'integer' || t === 'group' || t === 'decimal' || t === 'fraction') seenNum = true;
              else if (!seenNum) pre += parts[i].value;
              else suf += parts[i].value;
            }
            return [pre, suf];
          };
          const [posPre1, posSuf1] = splitAffix(formatNumberToParts(s, toIntlValue(1)));
          const [negPre1, negSuf1] = splitAffix(formatNumberToParts(s, toIntlValue(-1)));
          let posPre = posPre1, posSuf = posSuf1, negPre = negPre1, negSuf = negSuf1;
          let unitPluralEn = false;
          let canFast = true;
          if (s.style === 'unit') {
            const [posPre2, posSuf2] = splitAffix(formatNumberToParts(s, toIntlValue(2)));
            const [negPre2, negSuf2] = splitAffix(formatNumberToParts(s, toIntlValue(-2)));
            const sameAll = posPre1 === posPre2 && posSuf1 === posSuf2 && negPre1 === negPre2 && negSuf1 === negSuf2;
            const isEn = s.locale === 'en' || s.locale.startsWith('en-');
            if (sameAll) {
              // Check if unit table has any non-identical plural forms in non-en locales.
              const u = s.data.num.units[s.unit];
              if (!isEn && u) {
                const tbl = u[s.unitDisplay] || u.short || {};
                const vals = Object.values(tbl);
                if (vals.some(v => v !== vals[0])) canFast = false;
              }
            } else if (isEn) {
              unitPluralEn = true;
              posPre = posPre2; posSuf = posSuf2; negPre = negPre2; negSuf = negSuf2;
            } else {
              canFast = false;
            }
          }
          const num = s.data.num;
          const g1 = num.g1, g2 = (s.style === 'currency' && s.currencySign === 'accounting' && num.accG2) ? num.accG2 : num.g2;
          const grpMin = !s.useGrouping ? 1e9 : g1 + (s.useGrouping === 'min2' ? 2 : s.useGrouping === 'always' ? 1 : num.minGrp);
          const grpSep = num.grp, decSep = num.dec;
          const scale = s.style === 'percent' ? 100 : 1;
          const minInt = s.minimumIntegerDigits || 1;
          const minFrac = s.minimumFractionDigits || 0;
          const maxFrac = s.maximumFractionDigits !== undefined ? s.maximumFractionDigits : 3;
          const pow10 = maxFrac <= 10 ? Math.pow(10, maxFrac) : 0;
          if (canFast && pow10 > 0) {
            fast = (value) => {
              if (typeof value !== 'number' || !Number.isFinite(value)) return formatNumberToString(s, toIntlValue(value));
              const neg = value < 0 || Object.is(value, -0);
              const abs = (neg ? -value : value) * scale;
              if (abs >= 1e12) return formatNumberToString(s, toIntlValue(value));
              const sp = abs * pow10;
              const fracPart = sp - Math.floor(sp);
              // Delegate exact half-way ties to BigInt decimal rounding for 100% spec parity.
              if (Math.abs(fracPart - 0.5) < 1e-7) return formatNumberToString(s, toIntlValue(value));
              const rounded = Math.floor(sp + 0.5);
              let intStr, fracStr = '';
              if (maxFrac === 0) {
                intStr = String(rounded);
              } else {
                const digits = String(rounded);
                if (digits.length <= maxFrac) {
                  intStr = '0';
                  fracStr = '0'.repeat(maxFrac - digits.length) + digits;
                } else {
                  intStr = digits.slice(0, digits.length - maxFrac);
                  fracStr = digits.slice(digits.length - maxFrac);
                }
                if (minFrac < maxFrac) {
                  let end = fracStr.length;
                  while (end > minFrac && fracStr.charCodeAt(end - 1) === 48) end--;
                  if (end !== fracStr.length) fracStr = fracStr.slice(0, end);
                }
              }
              const isOne = unitPluralEn && intStr === '1' && !fracStr;
              if (intStr.length < minInt) intStr = '0'.repeat(minInt - intStr.length) + intStr;
              if (intStr.length >= grpMin) {
                let out = intStr.slice(-g1);
                let pos = intStr.length - g1;
                while (pos > g2) {
                  out = intStr.slice(pos - g2, pos) + grpSep + out;
                  pos -= g2;
                }
                if (pos > 0) out = intStr.slice(0, pos) + grpSep + out;
                intStr = out;
              }
              const body = fracStr ? intStr + decSep + fracStr : intStr;
              if (isOne) return (neg ? negPre1 : posPre1) + body + (neg ? negSuf1 : posSuf1);
              return (neg ? negPre : posPre) + body + (neg ? negSuf : posSuf);
            };
          }
        } else if (
          s.notation === 'compact' &&
          s.style === 'decimal' &&
          s.numberingSystem === 'latn' &&
          s.roundingIncrement === 1 &&
          s.roundingMode === 'halfExpand' &&
          s.roundingType === 'morePrecision' &&
          s.minimumFractionDigits === 0 &&
          s.maximumFractionDigits === 0 &&
          s.minimumSignificantDigits === 1 &&
          s.maximumSignificantDigits === 2 &&
          s.signDisplay === 'auto' &&
          s.trailingZeroDisplay === 'auto' &&
          (s.minimumIntegerDigits || 1) === 1 &&
          (s.locale === 'en' || s.locale.startsWith('en-'))
        ) {
          const num = s.data.num;
          const table = num.compact[s.compactDisplay] || {};
          const decSep = num.dec;
          const minusSign = num.minus;
          // Pre-extract plain prefix/suffix for each magnitude entry.
          const stripTpl = tpl => {
            if (!tpl) return null;
            const i = tpl.indexOf(NUM);
            if (i < 0) return null;
            // Drop the template's internal markers: the compact-symbol
            // brackets (CMP/END) and the private-use literal markers.
            const clean = str => str.replace(/[\u0005\u0006\uE000-\uE00F]/g, '');
            return [clean(tpl.slice(0, i)), clean(tpl.slice(i + 1))];
          };
          const entries = new Array(16).fill(null);
          for (let p = 3; p <= 15; p++) {
            let q = p;
            while (q >= 3 && !table[q]) q--;
            const e = q >= 3 ? table[q] : null;
            if (e) {
              const t = e[1];
              const a1 = stripTpl(t['=1'] !== undefined ? t['=1'] : (t.one || t.other));
              const a2 = stripTpl(t.other || t.one);
              if (a1 && a2) entries[p] = { exp: e[0], div: Math.pow(10, e[0]), a1, a2, next: !!table[p + 1] };
            }
          }
          fast = (value) => {
            if (typeof value !== 'number' || !Number.isFinite(value)) return formatNumberToString(s, toIntlValue(value));
            const neg = value < 0 || Object.is(value, -0);
            const abs = neg ? -value : value;
            if (abs < 1000) {
              if (abs >= 999.5) return formatNumberToString(s, toIntlValue(value));
              if (abs >= 9.95 || abs === 0) {
                const fp = abs - Math.floor(abs);
                if (Math.abs(fp - 0.5) < 1e-7) return formatNumberToString(s, toIntlValue(value));
                return (neg ? minusSign : '') + String(Math.floor(abs + 0.5));
              }
              return formatNumberToString(s, toIntlValue(value));
            }
            if (abs >= 1e15) return formatNumberToString(s, toIntlValue(value));
            const mag = Math.floor(Math.log10(abs) + 1e-12);
            const ent = entries[mag];
            if (!ent) return formatNumberToString(s, toIntlValue(value));
            const scaled = abs / ent.div;
            let body, isOne = false;
            if (scaled >= 9.95) {
              const fp = scaled - Math.floor(scaled);
              if (Math.abs(fp - 0.5) < 1e-7) return formatNumberToString(s, toIntlValue(value));
              const r = Math.floor(scaled + 0.5);
              if (String(r).length > mag - ent.exp + 1 && ent.next) return formatNumberToString(s, toIntlValue(value));
              body = String(r);
            } else {
              const sp = scaled * 10;
              const fp = sp - Math.floor(sp);
              if (Math.abs(fp - 0.5) < 1e-7) return formatNumberToString(s, toIntlValue(value));
              const r = Math.floor(sp + 0.5);
              const q = Math.floor(r / 10), rem = r % 10;
              if (rem === 0) { body = String(q); isOne = q === 1; }
              else body = q + decSep + rem;
            }
            const aff = isOne ? ent.a1 : ent.a2;
            return (neg ? minusSign : '') + aff[0] + body + aff[1];
          };
        }
        const fn = fast
          ? { [''](value) { return fast(value); } }['']
          : { [''](value) { return formatNumberToString(s, toIntlValue(value)); } }[''];
        s.bound = Object.defineProperty(fn, 'length', { value: 1, configurable: true });
      }
      return s.bound;
    }
    formatToParts(value) { return formatNumberToParts(nfState(this, 'formatToParts'), toIntlValue(value)); }
    formatRange(start, end) {
      const s = nfState(this, 'formatRange');
      return formatNumberRange(s, start, end).map(p => p.value).join('');
    }
    formatRangeToParts(start, end) { return formatNumberRange(nfState(this, 'formatRangeToParts'), start, end); }
    resolvedOptions() {
      const s = nfState(this, 'resolvedOptions');
      const out = Object.create(null);
      const keys = ['locale', 'numberingSystem', 'style', 'currency', 'currencyDisplay', 'currencySign', 'unit', 'unitDisplay', 'minimumIntegerDigits', 'minimumFractionDigits', 'maximumFractionDigits', 'minimumSignificantDigits', 'maximumSignificantDigits', 'useGrouping', 'notation', 'compactDisplay', 'signDisplay', 'roundingIncrement', 'roundingMode', 'roundingPriority', 'trailingZeroDisplay'];
      for (const k of keys) if (s[k] !== undefined) out[k] = s[k];
      return plain(out);
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(NumberFormat, 'Intl.NumberFormat');

  const localDigits = (s, text) => {
    const d = digitsOf(s.numberingSystem) || (s.numberingSystem === 'latn' ? null : null);
    return d ? text.replace(/[0-9]/g, c => d[+c]) : text;
  };

  // The parts of the number itself (no sign, currency or unit).
  function numberCore(s, x, notationOverride) {
    const data = s.data;
    const parts = [];
    const num = data.num;
    let exponent = null, compact = null;
    let d = { neg: x.neg, m: x.m, e: x.e };
    if (s.style === 'percent') d.e += 2;
    let rounded;
    const notation = notationOverride || s.notation;
    if (notation === 'scientific' || notation === 'engineering') {
      let mag = magnitude(d);
      for (let pass = 0; pass < 2; pass++) {
        let ex = mag;
        if (notation === 'engineering') ex -= ((ex % 3) + 3) % 3;
        const scaled = { neg: d.neg, m: d.m, e: d.e - ex };
        rounded = roundNumber(s, scaled);
        exponent = d.m === ZERO ? 0 : ex;
        const step = notation === 'engineering' ? 3 : 1;
        if (rounded.int.length > step && d.m !== ZERO && rounded.int.replace(/^0+/, '').length > step) { mag = ex + step; continue; }
        break;
      }
    } else if (notation === 'compact') {
      let mag = magnitude(d);
      for (let pass = 0; pass < 2; pass++) {
        const table = num.compact[s.compactDisplay] || {};
        let p = mag;
        while (p >= 3 && !table[p]) p--;
        const entry = p >= 3 ? table[p] : null;
        if (entry && d.m !== ZERO) {
          const scaled = { neg: d.neg, m: d.m, e: d.e - entry[0] };
          rounded = roundNumber(s, scaled);
          compact = entry;
          // 999 999 → "1M", not "1000K".
          if (rounded.int.length > mag - entry[0] + 1 && table[mag + 1] && pass === 0) { mag++; continue; }
        } else {
          rounded = roundNumber(s, d);
          if (mag < 3 && rounded.int.length >= 4 && table[3] && pass === 0) { mag = 3; continue; }
        }
        break;
      }
    } else rounded = roundNumber(s, d);
    const { int, frac } = rounded;
    const groups = groupInt(int, data, exponent === null ? s.useGrouping : false, s.style === 'currency' && s.currencySign === 'accounting');
    groups.forEach((g, i) => {
      if (i) put(parts, { type: 'group', value: num.grp });
      put(parts, { type: 'integer', value: localDigits(s, g) });
    });
    if (frac) put(parts, { type: 'decimal', value: num.dec }, { type: 'fraction', value: localDigits(s, frac) });
    if (exponent !== null) {
      put(parts, { type: 'exponentSeparator', value: num.exp });
      if (exponent < 0) {
        // Direction marks that come before a minus sign come before this one too.
        const before = num.decimal[1].slice(0, num.decimal[1].indexOf(SIGN));
        if (before) put(parts, { type: 'literal', value: before });
        put(parts, { type: 'exponentMinusSign', value: num.minus });
      }
      put(parts, { type: 'exponentInteger', value: localDigits(s, String(Math.abs(exponent))) });
    }
    const zero = rounded.r.m === ZERO;
    return { parts, int, frac, zero, compact, scale: exponent !== null ? exponent : compact ? compact[0] : 0 };
  }

  // The plural category of a formatted number. With an exponent, the
  // operands are those of the whole value (LDML, plural operand rules).
  function categoryOf(s, int, frac, exponent) {
    return pluralFn(s.locale, 'cardinal')(operands(int, frac, exponent));
  }
  const pickCat = (table, cat) => table[cat] !== undefined ? table[cat] : table.other !== undefined ? table.other : table[Object.keys(table)[0]];

  function formatNumberToParts(s, x) {
    const data = s.data, num = data.num;
    let core;
    // NaN takes the style's pattern, and a plus sign only with "always".
    if (x.nan) core = { parts: [{ type: 'nan', value: num.nan }], int: '', frac: '', zero: true, compact: null, scale: 0 };
    else if (x.inf) core = { parts: [{ type: 'infinity', value: num.inf }], int: '', frac: '', zero: false, compact: null };
    else core = numberCore(s, x);
    // The sign.
    const neg = !x.nan && x.neg;
    let showSign = null;
    switch (s.signDisplay) {
      case 'never': break;
      case 'always': showSign = neg ? 'minus' : 'plus'; break;
      case 'exceptZero': showSign = core.zero ? null : neg ? 'minus' : 'plus'; break;
      case 'negative': showSign = neg && !core.zero ? 'minus' : null; break;
      default: showSign = neg ? 'minus' : null;
    }
    let numParts = core.parts;
    if (core.compact) {
      const table = core.compact[1];
      const tpl = table['=1'] !== undefined && core.int === '1' && !core.frac ? table['=1'] : pickCat(table, categoryOf(s, core.int, core.frac));
      numParts = fillTemplate(tpl, numParts, {});
    }
    const sign = showSign === 'minus' ? { type: 'minusSign', value: num.minus } : showSign === 'plus' ? { type: 'plusSign', value: num.plus } : null;
    let pair, values = { sign, percent: num.pct };
    if (s.style === 'currency') {
      const c = s.currency;
      let symbol;
      if (s.currencyDisplay === 'code') symbol = c;
      else if (s.currencyDisplay === 'name') {
        const names = num.names[c];
        symbol = names ? pickCat(names, categoryOf(s, core.int, core.frac, core.scale)) : c;
      } else if (s.currencyDisplay === 'narrowSymbol') symbol = num.narrow[c] || num.symbols[c] || c;
      else symbol = num.symbols[c] || c;
      values.currency = symbol;
      if (s.currencyDisplay === 'name') pair = num.curName;
      else {
        const before = num.curSym[0].indexOf(CUR) < num.curSym[0].indexOf(NUM);
        const edge = before ? symbol[symbol.length - 1] : symbol[0];
        const alpha = /\p{L}/u.test(edge || '');
        pair = s.currencySign === 'accounting' ? (alpha ? num.accAlpha : num.accSym) : (alpha ? num.curAlpha : num.curSym);
      }
    } else if (s.style === 'percent') pair = num.percent;
    else if (s.style === 'unit') {
      const u = num.units[s.unit];
      let tpl;
      if (u) tpl = pickCat(u[s.unitDisplay] || u.short, categoryOf(s, core.int, core.frac, core.scale));
      else {
        // A compound unit without data: the two units joined by "/".
        const i = s.unit.indexOf('-per-');
        const a = num.units[s.unit.slice(0, i)], b = num.units[s.unit.slice(i + 5)];
        const ta = a ? pickCat(a[s.unitDisplay] || a.short, categoryOf(s, core.int, core.frac, core.scale)) : NUM + ' ' + UNIT + s.unit + END;
        const tb = b ? pickCat(b.short, 'one') : NUM + UNIT + s.unit.slice(i + 5) + END;
        const unitB = tb.slice(tb.indexOf(UNIT) + 1, tb.indexOf(END));
        tpl = ta.replace(END, '/' + unitB + END);
      }
      // The sign as a plain negative number has it (with any direction marks).
      pair = [tpl, tpl.replace(NUM, num.decimal[1])];
    } else pair = num.decimal;
    let tpl = sign ? pair[1] : pair[0];
    // Accounting negatives in brackets carry no sign of their own; a plus
    // sign there goes before the positive form.
    if (sign && sign.type === 'plusSign' && pair[1].indexOf(SIGN) < 0) tpl = SIGN + pair[0];
    return fillTemplate(tpl, numParts, values);
  }
  const formatNumberToString = (s, x) => formatNumberToParts(s, x).map(p => p.value).join('');

  function formatNumberRange(s, start, end) {
    if (start === undefined || end === undefined) throw new TypeError('start or end is undefined');
    const x = toIntlValue(start), y = toIntlValue(end);
    if (x.nan || y.nan) throw new RangeError('Invalid number range');
    const a = formatNumberToParts(s, x), b = formatNumberToParts(s, y);
    const as = a.map(p => p.value).join(''), bs = b.map(p => p.value).join('');
    if (as === bs) return [{ type: 'approximatelySign', value: '~', source: 'shared' }, ...a.map(p => Object.assign({}, p, { source: 'shared' }))];
    const isNumPart = p => p.type === 'integer' || p.type === 'group' || p.type === 'decimal' || p.type === 'fraction' || p.type === 'exponentSeparator' || p.type === 'exponentMinusSign' || p.type === 'exponentInteger' || p.type === 'nan' || p.type === 'infinity' || p.type === 'compact';
    const splitParts = ps => {
      let lo = ps.findIndex(isNumPart), hi = ps.length - 1;
      if (lo < 0) return [[], ps, []];
      while (hi > lo && !isNumPart(ps[hi])) hi--;
      return [ps.slice(0, lo), ps.slice(lo, hi + 1), ps.slice(hi + 1)];
    };
    const sameParts = (u, v) => u.length === v.length && u.every((p, i) => p.type === v[i].type && p.value === v[i].value);
    const [aPre, aMid, aSuf] = splitParts(a);
    const [bPre, bMid, bSuf] = splitParts(b);
    let aOut = a, bOut = b;
    let stripASuf = false, stripBPre = false;
    if (aSuf.length && sameParts(aSuf, bSuf)) {
      const hasUnit = aSuf.some(p => p.type === 'currency' || p.type === 'unit');
      const hasPct = aSuf.some(p => p.type === 'percentSign');
      const sameSign = aPre.some(p => p.type === 'minusSign' || p.type === 'plusSign') && sameParts(aPre, bPre);
      if (hasUnit || (hasPct && sameSign)) stripASuf = true;
    }
    if (aPre.length && sameParts(aPre, bPre)) {
      const hasSign = aPre.some(p => p.type === 'minusSign' || p.type === 'plusSign');
      const hasCur = aPre.some(p => p.type === 'currency');
      const hasUnit = aPre.some(p => p.type === 'unit');
      if (s.style === 'currency') {
        if (hasSign) stripBPre = true;
        else if (hasCur && (s.currencyDisplay === 'code' || s.currencyDisplay === 'name' || aPre.some(p => p.type === 'literal' && /\s/.test(p.value)))) stripBPre = true;
      } else if (s.style === 'unit' && hasUnit && !hasSign) {
        stripBPre = true;
      } else if (s.style === 'percent' && hasSign && stripASuf) {
        stripBPre = true;
      }
    }
    if (stripASuf) aOut = aPre.concat(aMid);
    if (stripBPre) bOut = bMid.concat(bSuf);
    let sepVal = s.data.num.rangeSep || '–';
    if (sepVal && !/\s/.test(sepVal[0]) && !/\s/.test(sepVal[sepVal.length - 1])) {
      const leftStr = aOut.map(p => p.value).join('');
      const rightStr = bOut.map(p => p.value).join('');
      const lc = leftStr.slice(-1), rc = rightStr.slice(0, 1);
      if (!/[0-9\p{Nd}]/u.test(lc) || !/[0-9\p{Nd}]/u.test(rc)) sepVal = ' ' + sepVal + ' ';
    }
    const sep = { type: 'literal', value: sepVal, source: 'shared' };
    return [...aOut.map(p => Object.assign({}, p, { source: 'startRange' })), sep, ...bOut.map(p => Object.assign({}, p, { source: 'endRange' }))];
  }

  // ---- PluralRules (§17) -------------------------------------------------

  const prSlots = new WeakMap();
  class PluralRules {
    constructor(locales, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.PluralRules requires \'new\'');
      const requested = canonicalizeLocaleList(locales);
      const o = coerceOptions(options);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const type = getOption(o, 'type', 'string', ['cardinal', 'ordinal'], 'cardinal');
      const notation = getOption(o, 'notation', 'string', ['standard', 'scientific', 'engineering', 'compact'], 'standard');
      const compactDisplay = getOption(o, 'compactDisplay', 'string', ['short', 'long'], 'short');
      const s = nullProto({ type, notation, style: 'decimal', useGrouping: false });
      if (notation === 'compact') s.compactDisplay = compactDisplay;
      digitOptions(s, o, 0, 3, notation);
      const r = resolveLocale(requested, null, [], bestAvailablePlural);
      // Plural rules are per language (Portugal's apart), and so is the locale reported.
      const lr = parseTag(r.locale);
      s.locale = lr.language === 'pt' && lr.region === 'PT' ? 'pt-PT' : lr.language;
      s.data = r.data;
      s.fn = pluralFn(s.locale, type);
      prSlots.set(this, s);
    }
    select(n) {
      const s = prSlots.get(this);
      if (!s) throw new TypeError('Method Intl.PluralRules.prototype.select called on incompatible receiver');
      return selectPlural(s, Number(n));
    }
    selectRange(start, end) {
      const s = prSlots.get(this);
      if (!s) throw new TypeError('Method Intl.PluralRules.prototype.selectRange called on incompatible receiver');
      if (start === undefined || end === undefined) throw new TypeError('start or end is undefined');
      const x = Number(start), y = Number(end);
      if (Number.isNaN(x) || Number.isNaN(y)) throw new RangeError('Invalid number range');
      return selectPlural(s, y);
    }
    resolvedOptions() {
      const s = prSlots.get(this);
      if (!s) throw new TypeError('Method Intl.PluralRules.prototype.resolvedOptions called on incompatible receiver');
      const out = nullProto({ locale: s.locale, type: s.type, notation: s.notation });
      if (s.compactDisplay !== undefined) out.compactDisplay = s.compactDisplay;
      out.minimumIntegerDigits = s.minimumIntegerDigits;
      if (s.minimumFractionDigits !== undefined) { out.minimumFractionDigits = s.minimumFractionDigits; out.maximumFractionDigits = s.maximumFractionDigits; }
      if (s.minimumSignificantDigits !== undefined) { out.minimumSignificantDigits = s.minimumSignificantDigits; out.maximumSignificantDigits = s.maximumSignificantDigits; }
      const cats = (hasOwn(EXTRA_PLURAL_CATS, s.locale) ? EXTRA_PLURAL_CATS[s.locale][s.type] : s.data.plural && s.data.plural[s.type]) || ['other'];
      out.pluralCategories = ['zero', 'one', 'two', 'few', 'many', 'other'].filter(c => cats.includes(c));
      out.roundingIncrement = s.roundingIncrement; out.roundingMode = s.roundingMode; out.roundingPriority = s.roundingPriority; out.trailingZeroDisplay = s.trailingZeroDisplay;
      return plain(out);
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options, bestAvailablePlural); }
  }
  toStringTag(PluralRules, 'Intl.PluralRules');
  const intPluralOp = { n: 0, i: 0, v: 0, f: 0, t: 0, w: 0, e: 0 };
  function selectPlural(s, n) {
    if (!Number.isFinite(n)) return 'other';
    if (s.notation === 'standard' && s.minimumFractionDigits === 0 && s.roundingIncrement === 1 && s.minimumSignificantDigits === undefined && Number.isInteger(n)) {
      const abs = Math.abs(n);
      intPluralOp.n = abs;
      intPluralOp.i = abs;
      return s.fn(intPluralOp);
    }
    if (s.notation !== 'standard') {
      // As the number would be formatted: the exponent is an operand.
      const core = numberCore(s, decimalOf(Math.abs(n)));
      return s.fn(operands(core.int, core.frac, core.scale));
    }
    const { int, frac } = roundNumber(s, decimalOf(Math.abs(n)));
    return s.fn(operands(int, frac));
  }

  // ---- DateTimeFormat (§11) ----------------------------------------------

  const DATE_FIELDS = [
    ['weekday', ['narrow', 'short', 'long']],
    ['era', ['narrow', 'short', 'long']],
    ['year', ['2-digit', 'numeric']],
    ['month', ['2-digit', 'numeric', 'narrow', 'short', 'long']],
    ['day', ['2-digit', 'numeric']],
    ['dayPeriod', ['narrow', 'short', 'long']],
    ['hour', ['2-digit', 'numeric']],
    ['minute', ['2-digit', 'numeric']],
    ['second', ['2-digit', 'numeric']],
    ['fractionalSecondDigits', null],
    ['timeZoneName', ['short', 'long', 'shortOffset', 'longOffset', 'shortGeneric', 'longGeneric']],
  ];
  const KEYCHAR = { undefined: '-', numeric: 'n', '2-digit': '2', long: 'l', short: 's', narrow: 'w', shortOffset: 'o', longOffset: 'O', shortGeneric: 'g', longGeneric: 'G' };
  const UTC_NAMES = new Set(['utc', 'gmt', 'etc/utc', 'etc/gmt', 'etc/uct', 'etc/universal', 'etc/zulu', 'etc/gmt0', 'etc/gmt+0', 'etc/gmt-0', 'universal', 'zulu', 'uct', 'gmt0', 'gmt+0', 'gmt-0', 'greenwich', 'etc/greenwich']);
  const NON_IANA_ZONES = new Set(['act', 'aet', 'agt', 'art', 'ast', 'bet', 'bst', 'cat', 'cnt', 'cst', 'ctt', 'eat', 'ect', 'iet', 'ist', 'jst', 'mit', 'net', 'nst', 'plt', 'pnt', 'prt', 'pst', 'sst', 'vst']);
  const ZONE_LOWER = new Map(CORE.timeZones.map(z => [lower(z), z]));
  function parseOffsetZone(name) {
    const len = name.length;
    if (len !== 3 && len !== 5 && len !== 6) return null;
    const c0 = name.charCodeAt(0);
    if (c0 !== 43 && c0 !== 45) return null; // only ASCII '+' or '-'
    if (!isDigitCode(name.charCodeAt(1)) || !isDigitCode(name.charCodeAt(2))) return null;
    const h = +name.slice(1, 3);
    let m = 0, mStr = '00';
    if (len === 5) {
      if (!isDigitCode(name.charCodeAt(3)) || !isDigitCode(name.charCodeAt(4))) return null;
      mStr = name.slice(3, 5); m = +mStr;
    } else if (len === 6) {
      if (name.charCodeAt(3) !== 58 || !isDigitCode(name.charCodeAt(4)) || !isDigitCode(name.charCodeAt(5))) return null;
      mStr = name.slice(4, 6); m = +mStr;
    }
    if (h > 23 || m > 59) return null;
    if (h === 0 && m === 0) return '+00:00';
    return name[0] + name.slice(1, 3) + ':' + mStr;
  }
  function canonicalZone(name) {
    if (!name) return null;
    for (let i = 0; i < name.length; i++) if (name.charCodeAt(i) > 127) return null;
    const off = parseOffsetZone(name);
    if (off !== null) return off;
    const lc = lower(name);
    if (UTC_NAMES.has(lc)) return 'UTC';
    if (NON_IANA_ZONES.has(lc)) return null;
    const known = ZONE_LOWER.get(lc);
    if (known) return known;
    if (zoneOffset(name, 0) !== null) return name;
    // The system's database may write it with other case.
    const titled = name.split('/').map(p => p.split('_').map(w => w.length > 3 || !isAsciiAlpha(w) ? title(w) : upper(w) === 'GMT' ? 'GMT' : title(w)).join('_')).join('/');
    if (zoneOffset(titled, 0) !== null) return titled;
    return null;
  }

  const dtfSlots = new WeakMap();
  function dtfState(o, method) {
    if (method === 'format' || method === 'resolvedOptions') o = unwrapLegacy(o, dtfSlots);
    const s = dtfSlots.get(o);
    if (!s) throw new TypeError(`Method Intl.DateTimeFormat.prototype.${method} called on incompatible receiver`);
    return s;
  }

  // CreateDateTimeFormat (11.1.2); `required` and `defaults` for toLocale*String.
  function createDateTimeFormat(target, locales, options, required, defaults) {
    const requested = canonicalizeLocaleList(locales);
    const o = coerceOptions(options);
    const opt = Object.create(null);
    getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
    const calendar = getOption(o, 'calendar', 'string', undefined, undefined);
    if (calendar !== undefined && !TYPE_SEQUENCE.test(calendar)) throw new RangeError('Invalid calendar : ' + calendar);
    if (calendar !== undefined) {
      const lc = lower(calendar);
      opt.ca = (VALUE_ALIASES.ca && VALUE_ALIASES.ca[lc]) || lc;
    } else opt.ca = undefined;
    const nu = getOption(o, 'numberingSystem', 'string', undefined, undefined);
    if (nu !== undefined && !TYPE_SEQUENCE.test(nu)) throw new RangeError('Invalid numberingSystem : ' + nu);
    opt.nu = nu !== undefined ? lower(nu) : undefined;
    const hour12 = getOption(o, 'hour12', 'boolean', undefined, undefined);
    let hourCycle = getOption(o, 'hourCycle', 'string', ['h11', 'h12', 'h23', 'h24'], undefined);
    if (hour12 !== undefined) hourCycle = null;
    opt.hc = hourCycle;
    const r = resolveLocale(requested, opt, ['ca', 'hc', 'nu']);
    const s = nullProto({ locale: r.locale, data: r.data, calendar: r.ca || 'gregory', numberingSystem: r.nu || 'latn' });
    let tz = o.timeZone;
    if (tz === undefined) tz = LOCAL_ZONE;
    else {
      tz = String(tz);
      const c = canonicalZone(tz);
      if (c === null) throw new RangeError('Invalid time zone specified: ' + tz);
      tz = c;
    }
    s.timeZone = tz;
    const f = Object.create(null);
    for (const [name, values] of DATE_FIELDS) {
      if (name === 'fractionalSecondDigits') f[name] = getNumberOption(o, name, 1, 3, undefined);
      else f[name] = getOption(o, name, 'string', values, undefined);
    }
    getOption(o, 'formatMatcher', 'string', ['basic', 'best fit'], 'best fit');
    const dateStyle = getOption(o, 'dateStyle', 'string', ['full', 'long', 'medium', 'short'], undefined);
    const timeStyle = getOption(o, 'timeStyle', 'string', ['full', 'long', 'medium', 'short'], undefined);
    s.dateStyle = dateStyle; s.timeStyle = timeStyle;
    if (dateStyle !== undefined || timeStyle !== undefined) {
      if (DATE_FIELDS.some(([n]) => f[n] !== undefined)) throw new TypeError('Can\'t set option ' + DATE_FIELDS.find(([n]) => f[n] !== undefined)[0] + ' when dateStyle or timeStyle is used');
      if (required === 'date' && dateStyle === undefined) throw new TypeError('Invalid option : timeStyle');
      if (required === 'time' && timeStyle === undefined) throw new TypeError('Invalid option : dateStyle');
    } else {
      let need = true;
      if ((required === 'date' || required === 'any') && ['weekday', 'year', 'month', 'day'].some(k => f[k] !== undefined)) need = false;
      if ((required === 'time' || required === 'any') && ['dayPeriod', 'hour', 'minute', 'second', 'fractionalSecondDigits'].some(k => f[k] !== undefined)) need = false;
      if (need && (defaults === 'date' || defaults === 'all')) Object.assign(f, { year: 'numeric', month: 'numeric', day: 'numeric' });
      if (need && (defaults === 'time' || defaults === 'all')) Object.assign(f, { hour: 'numeric', minute: 'numeric', second: 'numeric' });
    }
    s.fields = f;
    // The hour cycle, when there is an hour.
    const hasHour = f.hour !== undefined || timeStyle !== undefined;
    if (hasHour) {
      const localeHc = r.data.hc || 'h23';
      let hc = r.hc || localeHc;
      if (hour12 === true) hc = localeHc === 'h11' ? 'h11' : 'h12';
      else if (hour12 === false) hc = 'h23';
      s.hourCycle = hc;
      // Hour numbers are changed from the pattern's only for an explicit
      // hourCycle (hour12 picks the locale's own 12- or 24-hour pattern).
      s.hcExplicit = hour12 === undefined && !!r.hc;
      s.hcKey = hour12 === undefined && !r.hc ? 'd' : hc === 'h11' || hc === 'h12' ? 'a' : 'b';
      if (s.hcKey !== 'd' && (s.hcKey === 'a') === (localeHc === 'h11' || localeHc === 'h12')) s.hcKey = 'd';
    }
    s.pattern = choosePattern(s);
    s.resolvedFields = fieldsOfPattern(s.pattern, s);
    dtfSlots.set(target, s);
    return target;
  }

  // Replace exact token occurrences without invoking RegExp.
  function replaceTokens(p, map) {
    let out = '', i = 0;
    while (i < p.length) {
      if (p[i] === '{') {
        if (p[i + 1] === '{') { out += '{{'; i += 2; continue; }
        const j = p.indexOf('}', i + 1);
        if (j > i) {
          const tok = p.slice(i + 1, j);
          out += hasOwn(map, tok) ? map[tok] : p.slice(i, j + 1);
          i = j + 1; continue;
        }
      }
      out += p[i++];
    }
    return out;
  }
  function escapeBraces(s) {
    let out = '';
    for (let i = 0; i < s.length; i++) out += (s[i] === '{' || s[i] === '}') ? s[i] + s[i] : s[i];
    return out;
  }

  // The pattern for the options.
  function choosePattern(s) {
    const D = s.data.date;
    const f = s.fields;
    const pat = i => i >= 0 ? D.pats[i] : '';
    if (s.dateStyle || s.timeStyle) {
      const key = (s.dateStyle ? s.dateStyle[0] : '-') + (s.timeStyle ? s.timeStyle[0] : '-') + (s.timeStyle ? s.hcKey || 'd' : 'd');
      let p = pat(D.styles[key] !== undefined ? D.styles[key] : D.styles[key.slice(0, 2) + 'd']);
      if (s.calendar === 'chinese' || s.calendar === 'dangi') p = replaceTokens(p, { y: '{r}', yy: '{r}' });
      return adjustHourCycle(p, s);
    }
    const dkey = KEYCHAR[f.weekday] + KEYCHAR[f.era] + KEYCHAR[f.year] + KEYCHAR[f.month] + KEYCHAR[f.day];
    const hasTime = f.hour !== undefined || f.minute !== undefined || f.second !== undefined;
    let tkey = KEYCHAR[f.hour] + KEYCHAR[f.minute] + KEYCHAR[f.second] + KEYCHAR[f.timeZoneName] + (f.hour !== undefined ? s.hcKey || 'd' : 'd');
    let datePat = '';
    if (dkey !== '-----') {
      if (D.date[dkey] !== undefined) datePat = pat(D.date[dkey]);
      else if (dkey[0] !== '-' && dkey[1] !== '-' && D.date['-' + dkey.slice(1)] !== undefined && D.date[dkey[0] + '----'] !== undefined) {
        datePat = pat(D.date[dkey[0] + '----']) + ', ' + pat(D.date['-' + dkey.slice(1)]);
      } else if (D.date['-' + dkey.slice(1)] !== undefined) datePat = pat(D.date['-' + dkey.slice(1)]);
    }
    if ((s.calendar === 'chinese' || s.calendar === 'dangi') && datePat) {
      const isZh = baseTag(s.locale).startsWith('zh');
      if (f.year !== undefined && f.month === undefined && f.day === undefined && f.weekday === undefined) {
        datePat = isZh ? '{r}{U}年' : '{r}({U})';
      } else {
        datePat = replaceTokens(datePat, { y: '{r}', yy: '{r}' });
      }
    }
    let timePat = hasTime ? pat(D.time[tkey] !== undefined ? D.time[tkey] : D.time[tkey.slice(0, 3) + '-' + tkey[4]] !== undefined ? D.time[tkey.slice(0, 3) + '-' + tkey[4]] : -1) : '';
    // A time zone name with no time: after the date.
    if (!hasTime && f.timeZoneName && datePat) datePat = datePat + ' {z}';
    let p;
    if (datePat && timePat) {
      if (D.both && D.both[dkey] !== undefined && tkey === 'n2--' + (s.hcKey || 'd')) p = pat(D.both[dkey]);
      else {
        const glue = D.glue[dkey] !== undefined ? D.glue[dkey] : D.glueDefault;
        p = glue.replace('{0}', () => datePat).replace('{1}', () => timePat);
      }
    } else p = datePat || timePat;
    // Fractions of a second after the seconds.
    if (f.fractionalSecondDigits) {
      const frac = '{' + 'S'.repeat(f.fractionalSecondDigits) + '}';
      const fsep = escapeBraces(s.numberingSystem === 'arab' || s.numberingSystem === 'arabext' ? '\u066b' : D.fracSep);
      if (p.includes('{ss}')) p = p.replace('{ss}', () => '{ss}' + fsep + frac);
      else if (p.includes('{s}')) p = p.replace('{s}', () => '{s}' + fsep + frac);
      else p = p ? p + ' ' + frac : frac;
    }
    // A period of the day ("in the afternoon") in place of AM/PM, or alone;
    // with the hour alone the locale has a pattern of its own.
    const onlyHour = f.hour !== undefined && !datePat && f.minute === undefined && f.second === undefined && !f.timeZoneName && !f.fractionalSecondDigits;
    if (f.dayPeriod && onlyHour && D.periodPat && (s.hcKey === 'd' || s.hcKey === 'a')) {
      const hp = D.periodPat[f.dayPeriod + (s.hcKey === 'a' ? 'a' : 'd')];
      // The hour as the usual pattern writes it, the period where the locale puts it.
      let hourTok = '{h}';
      for (const cand of ['{hh}', '{h}', '{HH}', '{H}', '{kk}', '{k}', '{KK}', '{K}']) if (p.includes(cand)) { hourTok = cand; break; }
      if (hp && hp.includes('{B}')) p = replaceTokens(hp, { h: hourTok, H: hourTok });
    } else if (f.dayPeriod) {
      if (p.includes('{a}')) p = p.replace('{a}', '{B}');
      else if (!p) p = '{B}';
      else if (!p.includes('{h') && !p.includes('{H') && !p.includes('{k') && !p.includes('{K')) p = p + ' {B}';
    }
    return adjustHourCycle(p, s);
  }
  // h11 and h24 are h12 and h23 with other hour numbers.
  function adjustHourCycle(p, s) {
    if (!s.hcExplicit) return p;
    if (s.hourCycle === 'h11') return replaceTokens(p, { h: '{K}', hh: '{KK}' });
    if (s.hourCycle === 'h24') return replaceTokens(p, { H: '{k}', HH: '{kk}' });
    if (s.hourCycle === 'h12') return replaceTokens(p, { K: '{h}', KK: '{hh}' });
    if (s.hourCycle === 'h23') return replaceTokens(p, { k: '{H}', kk: '{HH}' });
    return p;
  }
  // The resolved value of each field, from the tokens of the pattern.
  function fieldsOfPattern(p, s) {
    const out = Object.create(null);
    if (s.dateStyle || s.timeStyle) return out;
    const f = s.fields;
    for (let i = 0; i < p.length; i++) {
      if (p[i] !== '{') continue;
      if (p[i + 1] === '{') { i++; continue; }
      const j = p.indexOf('}', i + 1);
      if (j < 0) break;
      const t = p.slice(i + 1, j);
      i = j;
      if (!t.length) continue;
      const c = t[0], n = t.length;
      if (t[1] === ':') { if (c === 'E') out.weekday = f.weekday; else out.month = f.month; }
      else if (c === 'E' || c === 'c') out.weekday = n === 4 ? 'long' : n === 5 ? 'narrow' : 'short';
      else if (c === 'G') out.era = n === 4 ? 'long' : n === 5 ? 'narrow' : 'short';
      else if (c === 'y' || c === 'r') out.year = n === 2 ? '2-digit' : 'numeric';
      else if (c === 'M' || c === 'L') out.month = n === 1 ? 'numeric' : n === 2 ? '2-digit' : n === 3 ? 'short' : n === 4 ? 'long' : 'narrow';
      else if (c === 'd') out.day = n === 2 ? '2-digit' : 'numeric';
      else if (c === 'B') out.dayPeriod = f.dayPeriod;
      else if ('hHkK'.includes(c)) out.hour = n === 2 ? '2-digit' : 'numeric';
      else if (c === 'm') out.minute = n === 2 ? '2-digit' : 'numeric';
      else if (c === 's') out.second = n === 2 ? '2-digit' : 'numeric';
      else if (c === 'S') out.fractionalSecondDigits = n;
      else if (c === 'z') out.timeZoneName = f.timeZoneName;
    }
    // Fields asked for that the pattern has no place for are still reported.
    // Names are reported in the width asked for (the pattern may use the
    // same names for two widths, or figures where the names are short).
    for (const k of ['weekday', 'era', 'month']) if (['long', 'short', 'narrow'].includes(out[k]) && ['long', 'short', 'narrow'].includes(f[k])) out[k] = f[k];
    return out;
  }

  // Seconds east of UTC in the formatter's zone at a time.
  function offsetAt(zone, t) {
    if (zone === 'UTC') return 0;
    const fixed = /^([+-])(\d{2}):(\d{2})$/.exec(zone);
    if (fixed) return (fixed[1] === '-' ? -1 : 1) * (+fixed[2] * 3600 + +fixed[3] * 60);
    if (zone === LOCAL_ZONE) return -new Date(t).getTimezoneOffset() * 60;
    const r = zoneOffset(zone, t);
    return r ? r[0] : 0;
  }
  function gmtText(data, seconds, long) {
    const tz = data.date.tz;
    const sample = long ? tz.longOffset : tz.shortOffset;
    const prefix = sample[0].slice(0, sample[0].search(/[+\-−]/));
    // What follows the offset (a direction mark in Hebrew).
    const suffix = sample[0].slice(sample[0].lastIndexOf('1') + 1);
    if (seconds === 0) return long ? tz.gmtZero[1].replace(/[+\-−].*$/, '') || prefix : prefix;
    const minus = sample[2].charAt(prefix.length);
    const sep = sample[1].charAt(prefix.length + (long ? 3 : 2));
    const a = Math.abs(seconds), h = Math.floor(a / 3600), m = Math.floor(a % 3600 / 60);
    const sign = seconds < 0 ? minus : '+';
    if (long) return prefix + sign + String(h).padStart(2, '0') + sep + String(m).padStart(2, '0') + suffix;
    return prefix + sign + h + (m ? sep + String(m).padStart(2, '0') : '') + suffix;
  }
  function zoneName(s, kind, t, offset) {
    const data = s.data;
    const names = data.date.tz.names[s.timeZone === 'UTC' ? 'UTC' : s.timeZone];
    const k = { short: 's', long: 'l', shortGeneric: 'g', longGeneric: 'G' }[kind];
    if (k && names && names[k] !== undefined) {
      const v = names[k];
      if (!Array.isArray(v)) return v;
      // Summer time: more than the year's least offset.
      const y = new Date(t).getUTCFullYear();
      const jan = offsetAt(s.timeZone, Date.UTC(y, 0, 1)), jul = offsetAt(s.timeZone, Date.UTC(y, 6, 1));
      return offset > Math.min(jan, jul) ? v[1] : v[0];
    }
    if (s.timeZone === 'UTC' && (kind === 'short' || kind === 'shortGeneric')) return 'UTC';
    return gmtText(data, offset, kind === 'long' || kind === 'longOffset' || kind === 'longGeneric');
  }

  const STEMS_ZH = '甲乙丙丁戊己庚辛壬癸', BRANCHES_ZH = '子丑寅卯辰巳午未申酉戌亥';
  const STEMS_EN = ['jia', 'yi', 'bing', 'ding', 'wu', 'ji', 'geng', 'xin', 'ren', 'gui'];
  const BRANCHES_EN = ['zi', 'chou', 'yin', 'mao', 'chen', 'si', 'wu', 'wei', 'shen', 'you', 'xu', 'hai'];
  function sexagenary(year, isZh) {
    const idx = ((year - 4) % 60 + 60) % 60;
    return isZh ? STEMS_ZH[idx % 10] + BRANCHES_ZH[idx % 12] : STEMS_EN[idx % 10] + '-' + BRANCHES_EN[idx % 12];
  }
  function lunarDate(cal, Y, M, D) {
    const tab = CORE.lunar && CORE.lunar[cal];
    const base = CORE.lunar && CORE.lunar.base;
    if (!tab) return { ry: Y, m: M + 1, leap: false, d: D };
    const DAY = 86400000;
    const t = Date.UTC(Y, M, D);
    let ry = Y;
    const nyMs = y => {
      const i = y - base;
      if (i < 0 || i >= tab.length) return null;
      return Date.UTC(y, 0, 1) + (tab[i] >>> 17) * DAY;
    };
    let start = nyMs(ry);
    if (start === null) return { ry: Y, m: M + 1, leap: false, d: D };
    if (t < start) { ry--; start = nyMs(ry); if (start === null) return { ry: Y, m: M + 1, leap: false, d: D }; }
    const packed = tab[ry - base];
    const leap = (packed >>> 13) & 15;
    const bits = packed & 0x1FFF;
    let rem = Math.round((t - start) / DAY);
    let m = 1, isLeap = false;
    for (let idx = 0; idx < 13; idx++) {
      const len = (bits & (1 << idx)) ? 30 : 29;
      if (rem < len) return { ry, m, leap: isLeap, d: rem + 1 };
      rem -= len;
      if (!isLeap && m === leap) isLeap = true;
      else { isLeap = false; m++; }
    }
    return { ry: ry + 1, m: 1, leap: false, d: rem + 1 };
  }
  // Tabular Islamic (islamic-civil) calendar from Gregorian Y, M (0-based), D.
  function islamicCivilDate(Y, M, D) {
    const a = Math.floor((14 - (M + 1)) / 12);
    const y = Y + 4800 - a, m = (M + 1) + 12 * a - 3;
    const jd = D + Math.floor((153 * m + 2) / 5) + 365 * y + Math.floor(y / 4) - Math.floor(y / 100) + Math.floor(y / 400) - 32045;
    let l = jd - 1948440 + 10632;
    const n = Math.floor((l - 1) / 10631);
    l = l - 10631 * n + 354;
    const j = Math.floor((10985 - l) / 5316) * Math.floor((50 * l) / 17719) + Math.floor(l / 5670) * Math.floor((43 * l) / 15238);
    l = l - Math.floor((30 - j) / 15) * Math.floor((17719 * j) / 50) - Math.floor(j / 16) * Math.floor((15238 * j) / 43) + 29;
    const im = Math.floor((24 * l) / 709);
    const id = l - Math.floor((709 * im) / 24);
    const iy = 30 * n + j - 30;
    return { y: iy, m: im - 1, d: id };
  }

  const pad2 = n => String(n).padStart(2, '0');
  function formatDateToParts(s, x) {
    let t;
    if (x === undefined) t = Date.now();
    else t = Number(typeof x === 'object' && x !== null && x instanceof Date ? x.valueOf() : x);
    if (!Number.isFinite(t) || Math.abs(t) > 8.64e15) throw new RangeError('Invalid time value');
    t = Math.trunc(t) + 0;
    const offset = offsetAt(s.timeZone, t);
    const d = new Date(t + offset * 1000);
    let Y = d.getUTCFullYear(), M = d.getUTCMonth(), D = d.getUTCDate();
    const W = d.getUTCDay();
    let relatedY = Y, leapMonth = false;
    if (s.calendar === 'chinese' || s.calendar === 'dangi') {
      const ld = lunarDate(s.calendar, Y, M, D);
      relatedY = ld.ry; Y = ld.ry; M = ld.m - 1; D = ld.d; leapMonth = ld.leap;
    } else if (s.calendar === 'islamic-civil') {
      const id = islamicCivilDate(Y, M, D);
      Y = id.y; M = id.m; D = id.d;
    }
    const h = d.getUTCHours(), mi = d.getUTCMinutes(), se = d.getUTCSeconds(), ms = d.getUTCMilliseconds();
    const L = s.data.date.lists;
    const digits = digitsOf(s.numberingSystem);
    const num = v => digits ? String(v).replace(/[0-9]/g, c => digits[+c]) : String(v);
    const parts = [];
    let lit = '';
    const flush = () => { if (lit) { put(parts, { type: 'literal', value: lit }); lit = ''; } };
    const p = s.pattern;
    for (let i = 0; i < p.length; i++) {
      const c = p[i];
      if (c === '{' && p[i + 1] === '{') { lit += '{'; i++; continue; }
      if (c === '}' && p[i + 1] === '}') { lit += '}'; i++; continue; }
      if (c !== '{') { lit += c; continue; }
      const j = p.indexOf('}', i);
      const tok = p.slice(i + 1, j);
      i = j;
      flush();
      const k = tok[0], n = tok.length;
      let type, value;
      // A list of names of the pattern's own: {M:i} or {E:i}.
      if (tok[1] === ':') {
        const list = L.extra[+tok.slice(2)];
        if (k === 'M') put(parts, { type: 'month', value: list[M] });
        else put(parts, { type: 'weekday', value: list[W] });
        continue;
      }
      switch (k) {
        case 'y': type = 'year'; { const yy = L.Gwide && /G/.test(p) && Y <= 0 ? 1 - Y : Y; value = n === 2 ? num(pad2(((yy % 100) + 100) % 100)) : num(yy); } break;
        case 'r': type = 'relatedYear'; value = num(relatedY); break;
        case 'U': type = 'yearName'; value = sexagenary(relatedY, baseTag(s.locale).startsWith('zh')); break;
        case 'M': case 'L':
          type = 'month';
          value = n <= 2 ? num(n === 2 ? pad2(M + 1) : M + 1) + (leapMonth ? 'bis' : '') : L[(k === 'M' ? 'M' : 'L') + (n === 3 ? 'abbr' : n === 4 ? 'wide' : 'narrow')][M];
          break;
        case 'd': type = 'day'; value = num(n === 2 ? pad2(D) : D); break;
        case 'E': case 'c': type = 'weekday'; value = L[(k === 'E' ? 'E' : 'c') + (n === 4 ? 'wide' : n === 5 ? 'narrow' : 'abbr')][W]; break;
        case 'G': type = 'era'; value = L['G' + (n === 4 ? 'wide' : n === 5 ? 'narrow' : 'abbr')][Y > 0 ? 1 : 0]; break;
        case 'h': type = 'hour'; value = num(n === 2 ? pad2(h % 12 || 12) : h % 12 || 12); break;
        case 'K': type = 'hour'; value = num(n === 2 ? pad2(h % 12) : h % 12); break;
        case 'H': type = 'hour'; value = num(n === 2 ? pad2(h) : h); break;
        case 'k': type = 'hour'; value = num(n === 2 ? pad2(h || 24) : h || 24); break;
        case 'm': type = 'minute'; value = num(n === 2 ? pad2(mi) : mi); break;
        case 's': type = 'second'; value = num(n === 2 ? pad2(se) : se); break;
        case 'S': type = 'fractionalSecond'; value = num(String(ms).padStart(3, '0').slice(0, n)); break;
        case 'a': type = 'dayPeriod'; value = L.ampm[h < 12 ? 0 : 1]; break;
        case 'B': {
          type = 'dayPeriod';
          const w = s.fields.dayPeriod || 'short';
          const per = s.data.date.periods;
          value = mi === 0 && se === 0 && h === 0 && per[w + '0'] ? per[w + '0'] : mi === 0 && se === 0 && h === 12 && per[w + '12'] ? per[w + '12'] : per[w][h];
          break;
        }
        case 'z': type = 'timeZoneName'; value = zoneName(s, s.fields.timeZoneName || (s.timeStyle === 'full' ? 'long' : 'short'), t, offset); break;
        default: type = 'literal'; value = tok;
      }
      put(parts, { type, value });
    }
    flush();
    return parts;
  }
  // The string form has ordinary spaces where CLDR puts a narrow no-break
  // space (before AM/PM): pages split and compare these strings, and the
  // other engines changed it back for that reason. formatToParts keeps it.
  const formatDate = (s, x) => formatDateToParts(s, x).map(p => p.value).join('').replace(/\u202f/g, ' ');

  // CLDR's interval format for the pattern and the largest field that
  // differs, as the generator took it from formatRangeToParts; null when
  // there is none, or it needs a field the pattern does not show.
  function rangeFromData(s, x, y, pa, pb) {
    const D = s.data.date;
    if (!D.ranges || !D.rangeTpls) return null;
    if (s.patIndex === undefined) s.patIndex = D.pats.indexOf(s.pattern);
    const list = s.patIndex >= 0 ? D.ranges[s.patIndex] : null;
    if (typeof list !== 'string') return null;
    const local = t => { const d = new Date(t + offsetAt(s.timeZone, t) * 1000); return [d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate(), d.getUTCHours() < 12, d.getUTCHours(), d.getUTCMinutes(), d.getUTCSeconds(), d.getUTCDay()]; };
    const fa = local(x), fb = local(y);
    const level = fa.slice(0, 7).findIndex((v, i) => v !== fb[i]);
    if (level < 0) return null;
    const code = list.split(',')[level];
    if (code === undefined) return null;
    if (code === '') return pa.map(p => Object.assign({}, p, { source: 'shared' }));
    const tpl = D.rangeTpls[parseInt(code, 36)];
    const L = D.lists;
    // A field the single pattern does not show, made from its token.
    const make = (type, tok, f) => {
      if (type === 'year') return tok === 'yy' ? String(f[0] % 100).padStart(2, '0') : String(f[0]);
      if (type === 'month' || type === 'day') {
        const v = type === 'month' ? f[1] : f[2];
        if (/^\d$/.test(tok || '')) return tok === '2' ? String(type === 'month' ? v + 1 : v).padStart(2, '0') : String(type === 'month' ? v + 1 : v);
        const key = { MMMM: 'Mwide', MMM: 'Mabbr', MMMMM: 'Mnarrow', LLLL: 'Lwide', LLL: 'Labbr', LLLLL: 'Lnarrow' }[tok];
        return key && L[key] ? L[key][v] : null;
      }
      if (type === 'weekday') {
        const key = { EEEE: 'Ewide', E: 'Eabbr', EEEEE: 'Enarrow', cccc: 'cwide', ccc: 'cabbr', ccccc: 'cnarrow' }[tok];
        return key && L[key] ? L[key][f[7]] : null;
      }
      return null;
    };
    const digits = digitsOf(s.numberingSystem);
    const out = [];
    let lit = '';
    const flush = () => { if (lit) { put(out, { type: 'literal', value: lit, source: 'shared' }); lit = ''; } };
    for (let i = 0; i < tpl.length; i++) {
      const c = tpl[i];
      if ((c === '{' || c === '}') && tpl[i + 1] === c) { lit += c; i++; continue; }
      if (c !== '{') { lit += c; continue; }
      const j = tpl.indexOf('}', i);
      const [src, type, tok] = tpl.slice(i + 1, j).split(':');
      i = j;
      const part = (src === 'e' ? pb : pa).find(p => p.type === type);
      let value;
      // Names come in the width the interval format asks for, which may differ from the pattern's.
      const named = tok && !/^(\d|yy?)$/.test(tok) ? make(type, tok, src === 'e' ? fb : fa) : null;
      if (named !== null) value = named;
      else if (part) {
        value = part.value;
        // The interval pattern may pad a number the single pattern does not, or the reverse.
        if ((tok === '1' || tok === '2') && /^\d+$/.test(value)) value = tok === '2' ? value.padStart(2, '0') : String(Number(value));
      } else {
        value = make(type, tok, src === 'e' ? fb : fa);
        if (value === null) return null;
        if (digits) value = value.replace(/[0-9]/g, d => digits[+d]);
      }
      flush();
      put(out, { type, value, source: src === 's' ? 'startRange' : src === 'e' ? 'endRange' : 'shared' });
    }
    flush();
    // Literals take the source of the fields around them, as ICU gives it.
    for (let i = 0; i < out.length; i++) {
      if (out[i].type !== 'literal') continue;
      const prev = out[i - 1], next = out[i + 1];
      if (prev && next && prev.source === next.source) out[i].source = prev.source;
    }
    return out;
  }

  function formatDateRange(s, a, b) {
    if (a === undefined || b === undefined) throw new TypeError('startDate or endDate is undefined');
    const x = Number(a instanceof Date ? a.valueOf() : a), y = Number(b instanceof Date ? b.valueOf() : b);
    if (!Number.isFinite(x) || !Number.isFinite(y)) throw new RangeError('Invalid time value');
    const pa = formatDateToParts(s, x), pb = formatDateToParts(s, y);
    const as = pa.map(p => p.value).join(''), bs = pb.map(p => p.value).join('');
    // A field the pattern does not show can still differ (ECMA-402 §11.5.9):
    // the interval format then shows more, so the data comes first.
    const fromData = (s.calendar === 'gregory' || s.calendar === 'iso8601') ? rangeFromData(s, x, y, pa, pb) : null;
    if (fromData) return fromData;
    if (as === bs) return pa.map(p => Object.assign({}, p, { source: 'shared' }));
    // The fields that differ from the largest one down are shown twice;
    // the shared ones around them once.
    const order = ['era', 'year', 'relatedYear', 'yearName', 'month', 'day', 'weekday', 'dayPeriod', 'hour', 'minute', 'second', 'fractionalSecond', 'timeZoneName'];
    const same = pa.length === pb.length && pa.every((p, i) => p.type === pb[i].type);
    const sep = s.data.date.rangeSep || ' – ';
    if (same) {
      const differs = new Set(pa.filter((p, i) => p.type !== 'literal' && p.value !== pb[i].value).map(p => p.type));
      const top = order.find(t => differs.has(t));
      const dateOnly = !pa.some(p => ['hour', 'minute', 'second'].includes(p.type));
      if (top && dateOnly && top !== 'era' && top !== 'relatedYear') {
        // The run from the first differing field through the last differing one.
        const idx = pa.map((p, i) => differs.has(p.type) ? i : -1).filter(i => i >= 0);
        let first = idx[0], last = idx[idx.length - 1];
        // Fields below the largest differing one that share a run are part of it.
        const below = order.slice(order.indexOf(top));
        for (let i = 0; i < pa.length; i++) if (pa[i].type !== 'literal' && below.includes(pa[i].type)) { first = Math.min(first, i); last = Math.max(last, i); }
        const head = pa.slice(0, first).map(p => Object.assign({}, p, { source: 'shared' }));
        const midA = pa.slice(first, last + 1).map(p => Object.assign({}, p, { source: 'startRange' }));
        const midB = pb.slice(first, last + 1).map(p => Object.assign({}, p, { source: 'endRange' }));
        const tail = pa.slice(last + 1).map(p => Object.assign({}, p, { source: 'shared' }));
        return [...head, ...midA, { type: 'literal', value: sep, source: 'shared' }, ...midB, ...tail];
      }
    }
    return [...pa.map(p => Object.assign({}, p, { source: 'startRange' })), { type: 'literal', value: sep, source: 'shared' }, ...pb.map(p => Object.assign({}, p, { source: 'endRange' }))];
  }

  class DateTimeFormat {
    constructor(locales, options) { createDateTimeFormat(this, locales, options, 'any', 'date'); }
    get format() {
      const s = dtfState(this, 'format');
      if (!s.bound) {
        const fn = { [''](date) { return formatDate(s, date); } }[''];
        s.bound = Object.defineProperty(fn, 'length', { value: 1, configurable: true });
      }
      return s.bound;
    }
    formatToParts(date) { return formatDateToParts(dtfState(this, 'formatToParts'), date); }
    formatRange(a, b) {
      const parts = formatDateRange(dtfState(this, 'formatRange'), a, b);
      const text = parts.map(p => p.value).join('');
      // One date shown is format()'s text, U+202F included (as V8 gives it).
      return parts.every(p => p.source === 'shared') ? text.replace(/\u202f/g, ' ') : text;
    }
    formatRangeToParts(a, b) { return formatDateRange(dtfState(this, 'formatRangeToParts'), a, b); }
    resolvedOptions() {
      const s = dtfState(this, 'resolvedOptions');
      const out = nullProto({ locale: s.locale, calendar: s.calendar, numberingSystem: s.numberingSystem, timeZone: s.timeZone });
      if (s.hourCycle !== undefined && (s.resolvedFields.hour !== undefined || s.timeStyle)) { out.hourCycle = s.hourCycle; out.hour12 = s.hourCycle === 'h11' || s.hourCycle === 'h12'; }
      for (const [k] of DATE_FIELDS) if (s.resolvedFields[k] !== undefined) out[k] = s.resolvedFields[k];
      if (s.dateStyle) out.dateStyle = s.dateStyle;
      if (s.timeStyle) out.timeStyle = s.timeStyle;
      return plain(out);
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(DateTimeFormat, 'Intl.DateTimeFormat');

  // ---- RelativeTimeFormat (§18) ------------------------------------------

  const rtfSlots = new WeakMap();
  const REL_UNITS = { second: 'second', seconds: 'second', minute: 'minute', minutes: 'minute', hour: 'hour', hours: 'hour', day: 'day', days: 'day', week: 'week', weeks: 'week', month: 'month', months: 'month', quarter: 'quarter', quarters: 'quarter', year: 'year', years: 'year' };
  const relNumberFormats = new Map();
  class RelativeTimeFormat {
    constructor(locales, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.RelativeTimeFormat requires \'new\'');
      const requested = canonicalizeLocaleList(locales);
      const o = coerceOptions(options);
      const opt = Object.create(null);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const nu = getOption(o, 'numberingSystem', 'string', undefined, undefined);
      if (nu !== undefined && !TYPE_SEQUENCE.test(nu)) throw new RangeError('Invalid numberingSystem : ' + nu);
      opt.nu = nu;
      const r = resolveLocale(requested, opt, ['nu']);
      const style = getOption(o, 'style', 'string', ['long', 'short', 'narrow'], 'long');
      const numeric = getOption(o, 'numeric', 'string', ['always', 'auto'], 'always');
      // The number format depends only on the locale and numbering system; pages make many of these.
      const nfTag = baseTag(r.locale) + (r.nu ? '-u-nu-' + r.nu : '');
      let nf = relNumberFormats.get(nfTag);
      if (!nf) { nf = nfSlots.get(new NumberFormat(nfTag)); relNumberFormats.set(nfTag, nf); }
      rtfSlots.set(this, { locale: r.locale, data: r.data, style, numeric, numberingSystem: r.nu || 'latn', nf, plural: pluralFn(r.locale, 'cardinal') });
    }
    format(value, unit) { return relString(rtf(this, 'format'), value, unit); }
    formatToParts(value, unit) { return relParts(rtf(this, 'formatToParts'), value, unit); }
    resolvedOptions() {
      const s = rtf(this, 'resolvedOptions');
      return { locale: s.locale, style: s.style, numeric: s.numeric, numberingSystem: s.numberingSystem };
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(RelativeTimeFormat, 'Intl.RelativeTimeFormat');
  function rtf(o, method) {
    const s = rtfSlots.get(o);
    if (!s) throw new TypeError(`Method Intl.RelativeTimeFormat.prototype.${method} called on incompatible receiver`);
    return s;
  }
  function relString(s, value, unit) {
    value = Number(value);
    unit = `${unit}`;
    if (!Number.isFinite(value)) throw new RangeError('Invalid value');
    const u = REL_UNITS[unit];
    if (!u) throw new RangeError('Invalid unit argument for format() \'' + unit + '\'');
    const table = s.data.rel[s.style][u];
    if (s.numeric === 'auto') {
      const key = Object.is(value, -0) ? '-0' : String(value);
      if (table.auto[key] !== undefined) return table.auto[key];
      if (key === '-0' && table.auto['0'] !== undefined) return table.auto['0'];
    }
    const past = value < 0 || Object.is(value, -0);
    const abs = past ? -value : value;
    if (s.numberingSystem === 'latn' && Number.isInteger(abs) && abs < 1000) {
      const numStr = String(abs);
      const cat = s.plural({ n: abs, i: abs, v: 0, w: 0, f: 0, t: 0, c: 0 });
      const tpl = pickCat(table[past ? 'past' : 'future'], cat);
      if (tpl.indexOf('{{') < 0 && tpl.indexOf('}}') < 0) return tpl.replace('{0}', numStr);
    }
    return relParts(s, value, unit).map(p => p.value).join('');
  }
  function relParts(s, value, unit) {
    value = Number(value);
    unit = `${unit}`;
    if (!Number.isFinite(value)) throw new RangeError('Invalid value');
    const u = REL_UNITS[unit];
    if (!u) throw new RangeError('Invalid unit argument for format() \'' + unit + '\'');
    const table = s.data.rel[s.style][u];
    if (s.numeric === 'auto') {
      const key = Object.is(value, -0) ? '-0' : String(value);
      if (table.auto[key] !== undefined) return [{ type: 'literal', value: table.auto[key] }];
      if (key === '-0' && table.auto['0'] !== undefined) return [{ type: 'literal', value: table.auto['0'] }];
    }
    const past = value < 0 || Object.is(value, -0);
    const numParts = formatNumberToParts(s.nf, decimalOf(Math.abs(value)));
    const int = numParts.filter(p => p.type === 'integer').map(p => p.value).join('');
    const frac = numParts.filter(p => p.type === 'fraction').map(p => p.value).join('');
    const cat = pluralFn(s.locale, 'cardinal')(operands(int.replace(/\D/g, '') || '0', frac));
    const tpl = pickCat(table[past ? 'past' : 'future'], cat);
    const out = [];
    const pieces = tpl.split('{0}');
    pieces.forEach((piece, i) => {
      if (i) for (const p of numParts) put(out, { type: p.type, value: p.value, unit: u });
      const text = piece.replace(/\{\{/g, '{').replace(/\}\}/g, '}');
      if (text) put(out, { type: 'literal', value: text });
    });
    return out;
  }

  // ---- ListFormat (§13) --------------------------------------------------

  const lfSlots = new WeakMap();
  class ListFormat {
    constructor(locales, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.ListFormat requires \'new\'');
      const requested = canonicalizeLocaleList(locales);
      const o = getOptionsObject(options);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const r = resolveLocale(requested, null, []);
      const type = getOption(o, 'type', 'string', ['conjunction', 'disjunction', 'unit'], 'conjunction');
      const style = getOption(o, 'style', 'string', ['long', 'short', 'narrow'], 'long');
      lfSlots.set(this, { locale: r.locale, data: r.data, type, style });
    }
    format(list) { return listParts(lf(this, 'format'), list).map(p => p.value).join(''); }
    formatToParts(list) { return listParts(lf(this, 'formatToParts'), list); }
    resolvedOptions() { const s = lf(this, 'resolvedOptions'); return { locale: s.locale, type: s.type, style: s.style }; }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(ListFormat, 'Intl.ListFormat');
  function lf(o, method) {
    const s = lfSlots.get(o);
    if (!s) throw new TypeError(`Method Intl.ListFormat.prototype.${method} called on incompatible receiver`);
    return s;
  }
  function stringList(iterable) {
    if (iterable === undefined) return [];
    const out = [];
    for (const v of iterable) {
      if (typeof v !== 'string') throw new TypeError('Iterable yielded ' + String(v) + ' which is not a string');
      put(out, v);
    }
    return out;
  }
  function listParts(s, list) {
    const items = stringList(list);
    const [pair, start, middle, end, prefix, suffix] = s.data.list[s.type[0] + s.style[0]];
    const out = [];
    const el = v => put(out, { type: 'element', value: v });
    const lit = v => { if (v) put(out, { type: 'literal', value: v }); };
    // Spanish: "y" before an /i/ sound is "e", "o" before an /o/ sound is "u".
    const fix = (sep, next) => {
      if (/^es/.test(s.locale)) {
        if (sep === ' y ' && /^(i|hi)(?!a|e|o|u)/i.test(next)) return ' e ';
        if (sep === ' o ' && /^(o|ho|8|11(?!\d))/i.test(next)) return ' u ';
      }
      return sep;
    };
    if (items.length === 0) return out;
    if (items.length === 1) { el(items[0]); return out; }
    lit(prefix);
    if (items.length === 2) { el(items[0]); lit(fix(pair, items[1])); el(items[1]); lit(suffix); return out; }
    el(items[0]);
    for (let i = 1; i < items.length; i++) {
      const sep = i === 1 ? start : i === items.length - 1 ? end : middle;
      lit(i === items.length - 1 ? fix(sep, items[i]) : sep);
      el(items[i]);
    }
    lit(suffix);
    return out;
  }

  // ---- Collator (§10) ----------------------------------------------------

  // Letters some languages sort as letters of their own, after the letter
  // named (the Nordic ones after z), in the order given.
  const TAILOR = {
    sv: [['z', 'åäæöøœ']], fi: [['z', 'åäöæø']], nb: [['z', 'æøå']], nn: [['z', 'æøå']], no: [['z', 'æøå']], da: [['z', 'æøå']],
    is: [['a', 'á'], ['d', 'ð'], ['e', 'é'], ['i', 'í'], ['o', 'ó'], ['u', 'ú'], ['y', 'ý'], ['z', 'þæö']],
    et: [['s', 'šzž'], ['w', 'õäöü']], tr: [['c', 'ç'], ['g', 'ğ'], ['h', 'ı'], ['o', 'ö'], ['s', 'ş'], ['u', 'ü']], az: [['c', 'ç'], ['g', 'ğ'], ['h', 'ı'], ['o', 'ö'], ['s', 'ş'], ['u', 'ü']],
    es: [['n', 'ñ']], pl: [['a', 'ą'], ['c', 'ć'], ['e', 'ę'], ['l', 'ł'], ['n', 'ń'], ['o', 'ó'], ['s', 'ś'], ['z', 'źż']],
    cs: [['c', 'č'], ['r', 'ř'], ['s', 'š'], ['z', 'ž']], sk: [['a', 'ä'], ['c', 'č'], ['o', 'ô'], ['r', 'ř'], ['s', 'š'], ['z', 'ž']],
    hr: [['c', 'čć'], ['d', 'đ'], ['s', 'š'], ['z', 'ž']], bs: [['c', 'čć'], ['d', 'đ'], ['s', 'š'], ['z', 'ž']], sl: [['c', 'č'], ['s', 'š'], ['z', 'ž']],
    ro: [['a', 'ăâ'], ['i', 'î'], ['s', 'șş'], ['t', 'țţ']], hu: [['o', 'ö'], ['u', 'ü']], lt: [['c', 'č'], ['s', 'š'], ['z', 'ž']],
    lv: [['c', 'č'], ['g', 'ģ'], ['k', 'ķ'], ['l', 'ļ'], ['n', 'ņ'], ['s', 'š'], ['z', 'ž']],
  };
  // Letters sorted as a variant of another letter (same first level).
  const NORDIC_VARIANTS = { 'ä': 'æ', 'ö': 'ø' };
  const VARIANT = { fi: { 'æ': 'ä', 'ø': 'ö' }, nb: NORDIC_VARIANTS, nn: NORDIC_VARIANTS, no: NORDIC_VARIANTS, da: NORDIC_VARIANTS };
  function tailoring(lang) {
    const t = TAILOR[lang];
    if (!t) return null;
    const m = new Map();
    for (const [after, letters] of t) Array.from(letters).forEach((c, i) => m.set(c, [0x10000 + after.codePointAt(0) * 16 + i + 1, 0]));
    for (const [c, base] of Object.entries(VARIANT[lang] || {})) m.set(c, [m.get(base)[0], 20]);
    return m;
  }
  // Letters written as two (primary "ss", told apart at the third level).
  const EXPAND = { 'ß': 'ss', 'æ': 'ae', 'œ': 'oe', 'ĳ': 'ij', 'ﬁ': 'fi', 'ﬂ': 'fl' };
  // Letters that are another letter with a mark that does not decompose.
  const STROKE = { 'ø': 'o', 'đ': 'd', 'ł': 'l', 'ħ': 'h', 'ı': 'i', 'ŧ': 't', 'ð': 'd', 'ƀ': 'b' };
  // Accents in the order the root collation gives them (second level).
  const ACCENTS = '̨̧́̀̆̂̌̊̈̋̃̇̄';
  const PUNCT_ORDER = ' _-,;:!?.\'"()[]{}@*/\\&#%`^+<=>|~$';
  const DE_EXPAND = { 'ä': 'ae', 'ö': 'oe', 'ü': 'ue' };
  const PINYIN_TONES = { '\u0304': -4, '\u0301': -3, '\u030c': -2, '\u0300': -1 };
  const RE_NON_ASCII = /[^\x00-\x7f]/;
  const RE_WS = /\s/;
  const RE_WS_OR_P = /[\s\p{P}]/u;
  const RE_P = /\p{P}/u;
  const RE_S = /\p{S}/u;
  const RE_N = /\p{N}/u;
  const RE_M = /\p{M}/u;
  const ASCII_PRIM = new Int32Array(128);
  const ASCII_CASE = new Uint8Array(128);
  const ASCII_IGN = new Uint8Array(128);
  for (let code = 0; code < 128; code++) {
    const ch = String.fromCharCode(code);
    const isUpper = code >= 65 && code <= 90;
    const lc = isUpper ? code + 32 : code;
    const c = String.fromCharCode(lc);
    ASCII_CASE[code] = isUpper ? 1 : 0;
    if (RE_WS_OR_P.test(ch)) ASCII_IGN[code] = 1;
    let p;
    if (RE_WS.test(c)) p = 0x100 + lc;
    else if (lc >= 48 && lc <= 57) p = 0x2000 + lc;
    else {
      const pi = PUNCT_ORDER.indexOf(c);
      if (pi >= 0) p = 0x1000 + pi;
      else if (RE_P.test(c)) p = 0x1100 + lc % 0x800;
      else if (RE_S.test(c)) p = 0x1900 + lc % 0x600;
      else p = 0x10000 + lc * 16;
    }
    ASCII_PRIM[code] = p;
  }
  // Keys of one non-ASCII (or tailored) character at three levels, cached per collator.
  function computeNonAsciiKey(ch, own, deExpand, pinyin) {
    if (own && own.has(ch)) { const v = own.get(ch); return [v[0], v[1], 0]; }
    const lowerCh = ch.toLowerCase();
    const upperCase = ch !== lowerCh ? 1 : 0;
    if (own && own.has(lowerCh)) { const v = own.get(lowerCh); return [v[0], v[1], upperCase]; }
    if (deExpand && DE_EXPAND[lowerCh]) {
      const arr = [];
      for (const c of DE_EXPAND[lowerCh]) arr.push(0x10000 + c.codePointAt(0) * 16, 0, upperCase + 2);
      return arr;
    }
    if (EXPAND[lowerCh]) {
      const arr = [];
      for (const c of EXPAND[lowerCh]) arr.push(0x10000 + c.codePointAt(0) * 16, 0, upperCase + 2);
      return arr;
    }
    if (STROKE[lowerCh]) return [0x10000 + STROKE[lowerCh].codePointAt(0) * 16, 40, upperCase];
    const nfd = lowerCh.normalize('NFD');
    const c = nfd[0] === undefined ? ch : String.fromCodePoint(nfd.codePointAt(0));
    const marks = nfd.slice(c.length);
    let sec = 0;
    if (pinyin && marks.length === 1 && 'aeiou'.includes(c) && hasOwn(PINYIN_TONES, marks)) {
      sec = PINYIN_TONES[marks];
    } else {
      for (const m of marks) { const i = ACCENTS.indexOf(m); sec = sec * 64 + (i >= 0 ? i + 1 : 30); }
    }
    let p;
    if (RE_WS.test(c)) p = 0x100 + c.charCodeAt(0);
    else if (c.length === 1 && c.charCodeAt(0) >= 48 && c.charCodeAt(0) <= 57) p = 0x2000 + c.charCodeAt(0);
    else if (PUNCT_ORDER.includes(c)) p = 0x1000 + PUNCT_ORDER.indexOf(c);
    else if (RE_P.test(c)) p = 0x1100 + c.codePointAt(0) % 0x800;
    else if (RE_S.test(c)) p = 0x1900 + c.codePointAt(0) % 0x600;
    else if (RE_N.test(c)) p = 0x2000 + 0x30 + (Number(c) || 0);
    else if (RE_M.test(c)) return null; // combining mark attached to previous
    else p = 0x10000 + c.codePointAt(0) * 16;
    return [p, sec, upperCase];
  }
  // %SegmentsPrototype% (ECMA-402 18.6.2): its methods check that they are
  // called on a Segments object.
  const segmentsSlots = new WeakMap();
  const segmentData = (segment, index, s, g, wordLike) => (g === 'word' ? { segment, index, input: s, isWordLike: wordLike } : { segment, index, input: s });
  const SegmentsPrototype = {
    containing(index) {
      const st = segmentsSlots.get(this);
      if (!st) throw new TypeError('%Segments.prototype%.containing called on incompatible receiver');
      // ToIntegerOrInfinity: unary plus throws for Symbols and BigInts.
      let i = index === undefined ? 0 : +index;
      i = Number.isNaN(i) ? 0 : Math.trunc(i);
      if (i < 0 || i >= st.s.length) return undefined;
      for (const p of st.parts) if (i < p[1] + p[0].length) return segmentData(p[0], p[1], st.s, st.g, p[2]);
      return undefined;
    },
    [Symbol.iterator]() {
      const st = segmentsSlots.get(this);
      if (!st) throw new TypeError('%Segments.prototype%[@@iterator] called on incompatible receiver');
      return st.parts.map(p => segmentData(p[0], p[1], st.s, st.g, p[2]))[Symbol.iterator]();
    },
  };
  function collationKeys(text, s) {
    const own = s.own;
    const ignorePunctuation = s.ignorePunctuation;
    const turkic = s.turkic;
    const deExpand = s.deExpand;
    const pinyin = s.pinyin;
    const hasAsciiOwn = s.hasAsciiOwn;
    const charCache = s.charCache;
    const p0 = [], p1 = [], p2 = [];
    const len = text.length;
    for (let i = 0; i < len; i++) {
      const code = text.charCodeAt(i);
      if (code < 128 && !hasAsciiOwn && !(turkic && code === 73)) {
        if (ignorePunctuation && ASCII_IGN[code]) continue;
        p0.push(ASCII_PRIM[code]);
        p1.push(0);
        p2.push(ASCII_CASE[code]);
        continue;
      }
      let ch;
      if (code >= 0xD800 && code <= 0xDBFF && i + 1 < len) {
        const low = text.charCodeAt(i + 1);
        if (low >= 0xDC00 && low <= 0xDFFF) { ch = text.slice(i, i + 2); i++; }
        else ch = text[i];
      } else {
        ch = text[i];
      }
      if (ignorePunctuation && RE_WS_OR_P.test(ch)) continue;
      // Turkish I is the capital of ı, and İ that of i.
      if (turkic) {
        if (ch === 'I') { p0.push(own.get('ı')[0]); p1.push(0); p2.push(1); continue; }
        if (ch === 'İ') ch = 'I';
      }
      let entry = charCache.get(ch);
      if (entry === undefined) {
        entry = computeNonAsciiKey(ch, own, deExpand, pinyin);
        if (charCache.size < 2048) charCache.set(ch, entry);
      }
      if (entry === null) {
        if (p1.length) p1[p1.length - 1] = p1[p1.length - 1] * 64 + 30;
      } else if (entry.length === 3) {
        p0.push(entry[0]); p1.push(entry[1]); p2.push(entry[2]);
      } else {
        for (let j = 0; j < entry.length; j += 3) {
          p0.push(entry[j]); p1.push(entry[j + 1]); p2.push(entry[j + 2]);
        }
      }
    }
    return [p0, p1, p2];
  }
  function cachedCollationKeys(text, s) {
    const cache = s.keyCache;
    let k = cache.get(text);
    if (k !== undefined) return k;
    k = collationKeys(text, s);
    if (cache.size >= 16384) cache.clear();
    cache.set(text, k);
    return k;
  }
  const cmpArr = (a, b) => {
    const n = a.length < b.length ? a.length : b.length;
    for (let i = 0; i < n; i++) if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1;
    return a.length === b.length ? 0 : a.length < b.length ? -1 : 1;
  };
  const cmpArrUpperFirst = (a, b) => {
    const n = a.length < b.length ? a.length : b.length;
    for (let i = 0; i < n; i++) {
      const av = a[i] ^ 1, bv = b[i] ^ 1;
      if (av !== bv) return av < bv ? -1 : 1;
    }
    return a.length === b.length ? 0 : a.length < b.length ? -1 : 1;
  };
  function collate(s, a, b) {
    if (a === b) return 0;
    // Canonically equivalent strings compare equal (ECMA-402 10.3.3.1): the
    // weights are for composed letters, so compare the composed forms.
    if (RE_NON_ASCII.test(a)) a = a.normalize('NFC');
    if (RE_NON_ASCII.test(b)) b = b.normalize('NFC');
    if (a === b) return 0;
    if (s.numeric) {
      // Zero-allocation scanner: compare ASCII digit runs by numeric value
      // (with exact arbitrary-length precision) and non-digit runs by primary
      // collation weights, skipping identical prefix runs without slicing.
      let ia = 0, ib = 0;
      const la = a.length, lb = b.length;
      while (ia < la && ib < lb) {
        const ca = a.charCodeAt(ia), cb = b.charCodeAt(ib);
        const da = ca >= 48 && ca <= 57, db = cb >= 48 && cb <= 57;
        if (da && db) {
          let ja = ia + 1; while (ja < la) { const c = a.charCodeAt(ja); if (c < 48 || c > 57) break; ja++; }
          let jb = ib + 1; while (jb < lb) { const c = b.charCodeAt(jb); if (c < 48 || c > 57) break; jb++; }
          let sa = ia; while (sa < ja - 1 && a.charCodeAt(sa) === 48) sa++;
          let sb = ib; while (sb < jb - 1 && b.charCodeAt(sb) === 48) sb++;
          const na = ja - sa, nb = jb - sb;
          if (na !== nb) return na < nb ? -1 : 1;
          for (let k = 0; k < na; k++) {
            const d = a.charCodeAt(sa + k) - b.charCodeAt(sb + k);
            if (d) return d < 0 ? -1 : 1;
          }
          ia = ja; ib = jb;
        } else if (!da && !db) {
          let ja = ia + 1; while (ja < la) { const c = a.charCodeAt(ja); if (c >= 48 && c <= 57) break; ja++; }
          let jb = ib + 1; while (jb < lb) { const c = b.charCodeAt(jb); if (c >= 48 && c <= 57) break; jb++; }
          const na = ja - ia, nb = jb - ib;
          let same = na === nb;
          if (same) {
            for (let k = 0; k < na; k++) {
              if (a.charCodeAt(ia + k) !== b.charCodeAt(ib + k)) { same = false; break; }
            }
          }
          if (!same) {
            const c = cmpArr(cachedCollationKeys(a.slice(ia, ja), s)[0], cachedCollationKeys(b.slice(ib, jb), s)[0]);
            if (c) return c;
          }
          ia = ja; ib = jb;
        } else {
          let ja = ia + 1; while (ja < la) { const c = a.charCodeAt(ja); if ((c >= 48 && c <= 57) !== da) break; ja++; }
          let jb = ib + 1; while (jb < lb) { const c = b.charCodeAt(jb); if ((c >= 48 && c <= 57) !== db) break; jb++; }
          const c = cmpArr(cachedCollationKeys(a.slice(ia, ja), s)[0], cachedCollationKeys(b.slice(ib, jb), s)[0]);
          if (c) return c;
          ia = ja; ib = jb;
        }
      }
      if (ia < la || ib < lb) {
        const c = cmpArr(cachedCollationKeys(a.replace(/\d+/g, '0'), s)[0], cachedCollationKeys(b.replace(/\d+/g, '0'), s)[0]);
        if (c) return c;
      }
    }
    const ka = cachedCollationKeys(a, s);
    const kb = cachedCollationKeys(b, s);
    let c = cmpArr(ka[0], kb[0]);
    if (c) return c;
    if (s.sensitivity === 'base') return 0;
    if (s.sensitivity !== 'case') { c = cmpArr(ka[1], kb[1]); if (c) return c; }
    if (s.sensitivity === 'accent') return 0;
    // Upper case first flips the case bit only, not the bit for expansions.
    c = s.upperFirst ? cmpArrUpperFirst(ka[2], kb[2]) : cmpArr(ka[2], kb[2]);
    if (c) return c;
    if (s.sensitivity === 'case' || s.ignorePunctuation) return 0;
    return a < b ? -1 : a > b ? 1 : 0;
  }
  const collSlots = new WeakMap();
  class Collator {
    constructor(locales, options) {
      const requested = canonicalizeLocaleList(locales);
      const o = coerceOptions(options);
      const usage = getOption(o, 'usage', 'string', ['sort', 'search'], 'sort');
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const collation = getOption(o, 'collation', 'string', undefined, undefined);
      if (collation !== undefined && !TYPE_SEQUENCE.test(collation)) throw new RangeError('Invalid collation : ' + collation);
      const opt = Object.create(null);
      opt.co = collation !== undefined ? lower(collation) : undefined;
      const numeric = getOption(o, 'numeric', 'boolean', undefined, undefined);
      opt.kn = numeric === undefined ? undefined : String(numeric);
      opt.kf = getOption(o, 'caseFirst', 'string', ['upper', 'lower', 'false'], undefined);
      const r = resolveLocale(requested, opt, usage === 'search' ? ['kf', 'kn'] : ['co', 'kf', 'kn']);
      let sensitivity = getOption(o, 'sensitivity', 'string', ['base', 'accent', 'case', 'variant'], undefined);
      if (sensitivity === undefined) sensitivity = 'variant';
      const lang = (parseTag(r.locale) || { language: 'en' }).language;
      const ignorePunctuation = getOption(o, 'ignorePunctuation', 'boolean', undefined, lang === 'th');
      const own = tailoring(lang);
      const resolvedCollation = usage === 'search' ? 'default' : (r.co || 'default');
      const s = nullProto({ locale: r.locale, usage, sensitivity, ignorePunctuation, collation: resolvedCollation, numeric: r.kn === 'true', caseFirst: r.kf || (lang === 'da' ? 'upper' : 'false'), own, turkic: lang === 'tr' || lang === 'az', deExpand: lang === 'de' && (usage === 'search' || resolvedCollation === 'phonebk'), pinyin: lang === 'zh', hasAsciiOwn: false, charCache: new Map(), keyCache: new Map() });
      if (own) { for (const k of own.keys()) { if (k.charCodeAt(0) < 128) { s.hasAsciiOwn = true; break; } } }
      s.upperFirst = s.caseFirst === 'upper';
      collSlots.set(this, s);
    }
    get compare() {
      const s = collSlots.get(this);
      if (!s) throw new TypeError('Method Intl.Collator.prototype.compare called on incompatible receiver');
      if (!s.bound) {
        const fast = !s.hasAsciiOwn && !s.turkic && !s.deExpand && !s.pinyin && !s.ignorePunctuation && s.sensitivity === 'variant';
        const fn = fast
          ? { [''](x, y) { const a = String(x), b = String(y); if (a === b) return 0; const r = collateAscii(a, b, s.numeric, s.upperFirst); return r !== 2 ? r : collate(s, a, b); } }['']
          : { [''](x, y) { return collate(s, String(x), String(y)); } }[''];
        s.bound = Object.defineProperty(fn, 'length', { value: 2, configurable: true });
      }
      return s.bound;
    }
    resolvedOptions() {
      const s = collSlots.get(this);
      if (!s) throw new TypeError('Method Intl.Collator.prototype.resolvedOptions called on incompatible receiver');
      return { locale: s.locale, usage: s.usage, sensitivity: s.sensitivity, ignorePunctuation: s.ignorePunctuation, collation: s.collation, numeric: s.numeric, caseFirst: s.caseFirst };
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(Collator, 'Intl.Collator');
  const collatorCache = new Map();
  define(String.prototype, 'localeCompare', method('localeCompare', 1, function (that, locales, options) {
    if (this === undefined || this === null) throw new TypeError('String.prototype.localeCompare called on null or undefined');
    const a = String(this), b = String(that);
    if (options === undefined && (locales === undefined || typeof locales === 'string')) {
      const key = locales === undefined ? '' : locales;
      let c = collatorCache.get(key);
      if (!c) { c = collSlots.get(new Collator(locales)); collatorCache.set(key, c); }
      return collate(c, a, b);
    }
    return collate(collSlots.get(new Collator(locales, options)), a, b);
  }));

  // ---- Segmenter (§19): an approximation of UAX #29 ------------------------
  // Graphemes keep combining marks, variation selectors, emoji modifiers,
  // ZWJ sequences, regional indicator pairs and CR LF together; words are
  // runs of letters, digits, marks, `_` and inner apostrophes; sentences
  // end after . ! ? and spaces.
  const MARK = /^[\p{M}\u{200C}\u{FE0F}\u{1F3FB}-\u{1F3FF}\u{E0020}-\u{E007F}]$/u;
  const REGIONAL = /^[\u{1F1E6}-\u{1F1FF}]$/u;
  const WORD_CHAR = /[\p{L}\p{N}\p{M}_]/u;
  // Hangul_Syllable_Type (UAX #29 GB6-GB8): L, V, T, LV or LVT.
  function hangulType(ch) {
    const c = ch.codePointAt(0);
    if ((c >= 0x1100 && c <= 0x115F) || (c >= 0xA960 && c <= 0xA97C)) return 'L';
    if ((c >= 0x1160 && c <= 0x11A7) || (c >= 0xD7B0 && c <= 0xD7C6)) return 'V';
    if ((c >= 0x11A8 && c <= 0x11FF) || (c >= 0xD7CB && c <= 0xD7FB)) return 'T';
    if (c >= 0xAC00 && c <= 0xD7A3) return (c - 0xAC00) % 28 === 0 ? 'LV' : 'LVT';
    return null;
  }
  function hangulJoins(a, b) {
    if (!a || !b) return false;
    if (a === 'L') return b === 'L' || b === 'V' || b === 'LV' || b === 'LVT';
    if (a === 'LV' || a === 'V') return b === 'V' || b === 'T';
    return b === 'T';
  }
  function graphemes(s) {
    const out = [];
    const len = s.length;
    let i = 0;
    while (i < len) {
      const c = s.charCodeAt(i);
      if (c < 128) {
        if (c === 13 && i + 1 < len && s.charCodeAt(i + 1) === 10) {
          out.push(['\r\n', i]);
          i += 2;
          continue;
        }
        if (i + 1 >= len || s.charCodeAt(i + 1) < 128) {
          out.push([s[i], i]);
          i++;
          continue;
        }
      }
      const start = i;
      let seg;
      if (c >= 0xD800 && c <= 0xDBFF && i + 1 < len) {
        const low = s.charCodeAt(i + 1);
        if (low >= 0xDC00 && low <= 0xDFFF) { seg = s.slice(i, i + 2); i += 2; }
        else { seg = s[i++]; }
      } else {
        seg = s[i++];
      }
      const nextChar = () => {
        if (i >= len) return null;
        const nc = s.charCodeAt(i);
        if (nc >= 0xD800 && nc <= 0xDBFF && i + 1 < len) {
          const low = s.charCodeAt(i + 1);
          if (low >= 0xDC00 && low <= 0xDFFF) return s.slice(i, i + 2);
        }
        return s[i];
      };
      if (REGIONAL.test(seg)) {
        const nxt = nextChar();
        if (nxt && REGIONAL.test(nxt)) { seg += nxt; i += nxt.length; }
      } else {
        let last = hangulType(seg);
        for (;;) {
          if (i >= len) break;
          const nc = s.charCodeAt(i);
          if (nc < 128) break;
          const nxt = nextChar();
          if (last && hangulJoins(last, hangulType(nxt))) { last = hangulType(nxt); seg += nxt; i += nxt.length; continue; }
          if (MARK.test(nxt)) { seg += nxt; i += nxt.length; last = null; continue; }
          if (nc === 0x200D && i + 1 < len) {
            i++;
            const after = nextChar();
            if (after) { seg += '\u{200D}' + after; i += after.length; continue; }
            seg += '\u{200D}';
            break;
          }
          break;
        }
      }
      out.push([seg, start]);
    }
    return out;
  }
  function words(s) {
    const len = s.length;
    if (len === 0) return [];
    let ascii = true;
    for (let k = 0; k < len; k++) {
      if (s.charCodeAt(k) >= 128) { ascii = false; break; }
    }
    if (ascii) {
      const out = [];
      let i = 0;
      while (i < len) {
        const c = s.charCodeAt(i);
        if ((c >= 65 && c <= 90) || (c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 95) {
          const start = i++;
          while (i < len) {
            const nc = s.charCodeAt(i);
            if ((nc >= 65 && nc <= 90) || (nc >= 97 && nc <= 122) || (nc >= 48 && nc <= 57) || nc === 95) {
              i++;
            } else if (i + 1 < len) {
              const prev = s.charCodeAt(i - 1);
              const nxt = s.charCodeAt(i + 1);
              if ((nc === 39 || nc === 46 || nc === 58)
                  && ((prev >= 65 && prev <= 90) || (prev >= 97 && prev <= 122))
                  && ((nxt >= 65 && nxt <= 90) || (nxt >= 97 && nxt <= 122))) {
                i += 2;
              } else if ((nc === 46 || nc === 44 || nc === 59 || nc === 39)
                  && (prev >= 48 && prev <= 57)
                  && (nxt >= 48 && nxt <= 57)) {
                i += 2;
              } else {
                break;
              }
            } else {
              break;
            }
          }
          out.push([s.slice(start, i), start, true]);
        } else if (c === 32 || c === 9 || c === 13 || c === 10 || c === 11 || c === 12) {
          const start = i++;
          if (c === 13 && i < len && s.charCodeAt(i) === 10) i++;
          while (i < len) {
            const nc = s.charCodeAt(i);
            if (nc === 32 || nc === 9 || nc === 13 || nc === 11 || nc === 12) {
              i++;
              if (nc === 13 && i < len && s.charCodeAt(i) === 10) i++;
            } else {
              break;
            }
          }
          out.push([s.slice(start, i), start, false]);
        } else {
          out.push([s[i], i, false]);
          i++;
        }
      }
      return out;
    }
    const out = [];
    const gs = graphemes(s);
    let i = 0;
    while (i < gs.length) {
      const [g, index] = gs[i];
      if (WORD_CHAR.test(g)) {
        let seg = g; i++;
        // WB6/WB7: letters around MidLetter/MidNumLet; WB11/WB12: digits
        // around MidNum/MidNumLet (1.23, 1,000).
        const mid = (c, letters) => letters ? (c === "'" || c === '\u{2019}' || c === '.' || c === ':' || c === '\u{00B7}') : (c === '.' || c === ',' || c === ';' || c === "'" || c === '\u{2019}' || c === '\u{066B}' || c === '\u{066C}');
        while (i < gs.length && (WORD_CHAR.test(gs[i][0])
          || (i + 1 < gs.length && mid(gs[i][0], true) && /^\p{L}/u.test(gs[i + 1][0]) && /\p{L}\p{M}*$/u.test(seg))
          || (i + 1 < gs.length && mid(gs[i][0], false) && /^\p{Nd}/u.test(gs[i + 1][0]) && /\p{Nd}$/u.test(seg)))) seg += gs[i++][0];
        put(out, [seg, index, true]);
      } else if (/^\s$/u.test(g)) {
        let seg = g; i++;
        while (i < gs.length && /^\s$/u.test(gs[i][0]) && gs[i][0] !== '\n') seg += gs[i++][0];
        put(out, [seg, index, false]);
      } else {
        put(out, [g, index, false]); i++;
      }
    }
    return out;
  }
  function sentences(s) {
    const out = [];
    const re = /[^.!?\u{3002}]*(?:[.!?\u{3002}]+|$)\s*/gu;
    let m;
    while ((m = re.exec(s)) && m[0]) put(out, [m[0], m.index]);
    return out;
  }
  const segSlots = new WeakMap();
  class Segmenter {
    constructor(locales, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.Segmenter requires \'new\'');
      const requested = canonicalizeLocaleList(locales);
      const o = getOptionsObject(options);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const r = resolveLocale(requested, null, []);
      const g = getOption(o, 'granularity', 'string', ['grapheme', 'word', 'sentence'], 'grapheme');
      segSlots.set(this, { locale: r.locale, granularity: g });
    }
    segment(input) {
      const st = segSlots.get(this);
      if (!st) throw new TypeError('Method Intl.Segmenter.prototype.segment called on incompatible receiver');
      const s = `${input}`, g = st.granularity; // ToString: a Symbol throws
      const parts = g === 'word' ? words(s) : g === 'sentence' ? sentences(s) : graphemes(s);
      const segments = Object.create(SegmentsPrototype);
      segmentsSlots.set(segments, { parts, s, g });
      return segments;
    }
    resolvedOptions() {
      const st = segSlots.get(this);
      if (!st) throw new TypeError('Method Intl.Segmenter.prototype.resolvedOptions called on incompatible receiver');
      return { locale: st.locale, granularity: st.granularity };
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(Segmenter, 'Intl.Segmenter');

  // ---- DisplayNames (§12) ------------------------------------------------

  const dnSlots = new WeakMap();
  const DN_TYPES = ['language', 'region', 'script', 'currency', 'calendar', 'dateTimeField'];
  const DT_FIELDS = ['era', 'year', 'quarter', 'month', 'weekOfYear', 'weekday', 'day', 'dayPeriod', 'hour', 'minute', 'second', 'timeZoneName'];
  class DisplayNames {
    constructor(locales, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.DisplayNames requires \'new\'');
      const requested = canonicalizeLocaleList(locales);
      if (options === undefined) throw new TypeError('Intl.DisplayNames requires an options object');
      const o = getOptionsObject(options);
      getOption(o, 'localeMatcher', 'string', ['lookup', 'best fit'], 'best fit');
      const r = resolveLocale(requested, null, []);
      const style = getOption(o, 'style', 'string', ['narrow', 'short', 'long'], 'long');
      const type = getOption(o, 'type', 'string', DN_TYPES, undefined);
      if (type === undefined) throw new TypeError('Intl.DisplayNames: the type option is required');
      const fallback = getOption(o, 'fallback', 'string', ['code', 'none'], 'code');
      const languageDisplay = getOption(o, 'languageDisplay', 'string', ['dialect', 'standard'], 'dialect');
      dnSlots.set(this, { locale: r.locale, data: r.data, style, type, fallback, languageDisplay });
    }
    of(code) {
      const s = dnSlots.get(this);
      if (!s) throw new TypeError('Method Intl.DisplayNames.prototype.of called on incompatible receiver');
      code = String(code);
      const names = s.data.names;
      let key;
      switch (s.type) {
        case 'region':
          if (!/^([a-z]{2}|[0-9]{3})$/i.test(code)) throw new RangeError('invalid_argument');
          key = upper(code);
          break;
        case 'script':
          if (!/^[a-z]{4}$/i.test(code)) throw new RangeError('invalid_argument');
          key = title(code);
          break;
        case 'currency':
          if (!/^[a-z]{3}$/i.test(code)) throw new RangeError('invalid_argument');
          key = upper(code);
          break;
        case 'calendar':
          if (!TYPE_SEQUENCE.test(code)) throw new RangeError('invalid_argument');
          key = lower(code) === 'gregorian' ? 'gregory' : lower(code);
          break;
        case 'dateTimeField':
          if (!DT_FIELDS.includes(code)) throw new RangeError('invalid_argument');
          return names.dateTimeField[s.style[0] + code];
        default: {
          const r = parseTag(code);
          if (!r || r.extensions.length || r.privateuse) throw new RangeError('invalid_argument');
          key = tagToString(canonicalLanguageId(r));
          if (s.languageDisplay === 'dialect' && names.language[key]) return names.language[key];
          const base = names.language[r.language];
          if (!base) return s.fallback === 'code' ? key : undefined;
          const extra = [];
          if (r.script) put(extra, names.script[r.script] || r.script);
          if (r.region) put(extra, names.region[r.region] || r.region);
          for (const v of r.variants) put(extra, v);
          return extra.length ? base + ' (' + extra.join(', ') + ')' : base;
        }
      }
      const table = names[s.type];
      if (table && table[key] !== undefined) return table[key];
      return s.fallback === 'code' ? key : undefined;
    }
    resolvedOptions() {
      const s = dnSlots.get(this);
      if (!s) throw new TypeError('Method Intl.DisplayNames.prototype.resolvedOptions called on incompatible receiver');
      const out = nullProto({ locale: s.locale, style: s.style, type: s.type, fallback: s.fallback });
      if (s.type === 'language') out.languageDisplay = s.languageDisplay;
      return plain(out);
    }
    static supportedLocalesOf(locales, options) { return supportedLocalesOf(locales, options); }
  }
  toStringTag(DisplayNames, 'Intl.DisplayNames');

  // ---- Locale (§14) ------------------------------------------------------

  function likelyLookup(lang, script, region) {
    const L = CORE.likely;
    const get = k => expandLikely(k, L[k]);
    return (script && region && get(lang + '-' + script + '-' + region)) || (region && get(lang + '-' + region)) || (script && get(lang + '-' + script)) || get(lang) ||
      (script && get('und-' + script)) || (region && get('und-' + region)) || null;
  }
  function maximize(r) {
    const found = likelyLookup(r.language, r.script, r.region);
    if (!found) return r;
    const [l, s, g] = found.split('-');
    return Object.assign({}, r, { language: r.language === 'und' ? l : r.language, script: r.script || s, region: r.region || g });
  }
  function minimize(r) {
    const max = maximize(r);
    const same = (a, b) => a.language === b.language && a.script === b.script && a.region === b.region;
    for (const trial of [{ language: max.language, script: '', region: '' }, { language: max.language, script: '', region: max.region }, { language: max.language, script: max.script, region: '' }]) {
      if (same(maximize(Object.assign({}, r, trial)), max)) return Object.assign({}, r, trial);
    }
    return max;
  }
  const LOCALE_KEYS = [['calendar', 'ca'], ['collation', 'co'], ['hourCycle', 'hc'], ['caseFirst', 'kf'], ['numeric', 'kn'], ['numberingSystem', 'nu']];
  class Locale {
    constructor(tag, options) {
      if (new.target === undefined) throw new TypeError('Constructor Intl.Locale requires \'new\'');
      if (typeof tag !== 'string' && (typeof tag !== 'object' || tag === null)) throw new TypeError('First argument to Intl.Locale constructor can\'t be empty or missing');
      tag = localeTags.has(tag) ? localeTags.get(tag) : String(tag);
      const o = coerceOptions(options);
      const r = parseTag(tag);
      if (!r) throw new RangeError('Incorrect locale information provided');
      canonicalLanguageId(r);
      const language = getOption(o, 'language', 'string', undefined, undefined);
      if (language !== undefined) { if (!/^([a-z]{2,3}|[a-z]{5,8})$/i.test(language)) throw new RangeError('Incorrect locale information provided'); r.language = lower(language); }
      const script = getOption(o, 'script', 'string', undefined, undefined);
      if (script !== undefined) { if (!/^[a-z]{4}$/i.test(script)) throw new RangeError('Incorrect locale information provided'); r.script = title(script); }
      const region = getOption(o, 'region', 'string', undefined, undefined);
      if (region !== undefined) { if (!/^([a-z]{2}|[0-9]{3})$/i.test(region)) throw new RangeError('Incorrect locale information provided'); r.region = upper(region); }
      // `variants` (ECMA-402 14.1.2, UpdateLanguageId): unicode_variant_subtags
      // joined by "-", none twice; they replace the tag's own.
      const variants = getOption(o, 'variants', 'string', undefined, undefined);
      if (variants !== undefined) {
        const list = variants.split('-');
        const ok = variants !== '' && list.every(v => /^([a-z0-9]{5,8}|[0-9][a-z0-9]{3})$/i.test(v)) && list.every((v, i) => list.findIndex(w => lower(w) === lower(v)) === i);
        if (!ok) throw new RangeError('Incorrect locale information provided');
        r.variants = list.map(lower);
      }
      if (language !== undefined || script !== undefined || region !== undefined || variants !== undefined) canonicalLanguageId(r);
      const set = Object.create(null);
      const calendar = getOption(o, 'calendar', 'string', undefined, undefined);
      if (calendar !== undefined && !TYPE_SEQUENCE.test(calendar)) throw new RangeError('Incorrect locale information provided');
      set.ca = calendar;
      const collation = getOption(o, 'collation', 'string', undefined, undefined);
      if (collation !== undefined && !TYPE_SEQUENCE.test(collation)) throw new RangeError('Incorrect locale information provided');
      set.co = collation;
      set.hc = getOption(o, 'hourCycle', 'string', ['h11', 'h12', 'h23', 'h24'], undefined);
      set.kf = getOption(o, 'caseFirst', 'string', ['upper', 'lower', 'false'], undefined);
      const numeric = getOption(o, 'numeric', 'boolean', undefined, undefined);
      set.kn = numeric === undefined ? undefined : String(numeric);
      const nu = getOption(o, 'numberingSystem', 'string', undefined, undefined);
      if (nu !== undefined && !TYPE_SEQUENCE.test(nu)) throw new RangeError('Incorrect locale information provided');
      set.nu = nu;
      let u = r.extensions.find(e => e[0] === 'u');
      for (const [, key] of LOCALE_KEYS) {
        if (set[key] === undefined) continue;
        if (!u) { u = ['u', { attributes: [], keywords: [] }]; put(r.extensions, u); }
        u[1].keywords = u[1].keywords.filter(k => k[0] !== key);
        put(u[1].keywords, [key, set[key]]);
      }
      localeTags.set(this, tagToString(r));
    }
    toString() { return tagOf(this); }
    toJSON() { return tagOf(this); }
    maximize() { const r = parseTag(tagOf(this)); return new Locale(tagToString(Object.assign(r, maximize(r)))); }
    minimize() { const r = parseTag(tagOf(this)); return new Locale(tagToString(Object.assign(r, minimize(r)))); }
    get baseName() { const r = parseTag(tagOf(this)); return tagToString({ language: r.language, script: r.script, region: r.region, variants: r.variants, extensions: [], privateuse: '' }); }
    get language() { return parseTag(tagOf(this)).language; }
    get script() { return parseTag(tagOf(this)).script || undefined; }
    get region() { return parseTag(tagOf(this)).region || undefined; }
    get variants() { const v = parseTag(tagOf(this)).variants; return v.length ? v.join('-') : undefined; }
    get calendar() { return keyword(this, 'ca'); }
    get collation() { return keyword(this, 'co'); }
    get hourCycle() { return keyword(this, 'hc'); }
    get caseFirst() { const v = keyword(this, 'kf'); return v === '' ? '' : v; }
    get numeric() { const v = keyword(this, 'kn'); return v === '' || v === 'true'; }
    get numberingSystem() { return keyword(this, 'nu'); }
    getCalendars() { tagOf(this); const c = keyword(this, 'ca'); return [c || 'gregory']; }
    getCollations() { tagOf(this); const c = keyword(this, 'co'); return [c || 'emoji', 'eor'].filter((v, i, a) => a.indexOf(v) === i).sort(); }
    getHourCycles() { tagOf(this); const c = keyword(this, 'hc'); if (c) return [c]; const d = loadData(dataTagFor(this.baseName) || 'en'); return [d ? d.hc : 'h23']; }
    getNumberingSystems() { tagOf(this); const c = keyword(this, 'nu'); return [c || 'latn']; }
    getTimeZones() { const region = this.region; if (!region) return undefined; return CORE.timeZones.filter(z => zoneRegion(z) === region).sort(); }
    getTextInfo() { tagOf(this); return { direction: /^(ar|he|fa|ur|ps|yi|dv|ckb|sd|ug)$/.test(this.language) && this.script !== 'Latn' || /^(Arab|Hebr|Thaa|Syrc|Nkoo|Adlm|Rohg)$/.test(this.script || '') ? 'rtl' : 'ltr' }; }
    getWeekInfo() {
      tagOf(this);
      const region = this.region || (maximize(parseTag(tagOf(this))).region);
      const sunday = ['US', 'CA', 'JP', 'BR', 'MX', 'IL', 'IN', 'KR', 'TW', 'HK', 'PH', 'ZA', 'AU', 'SA', 'AR', 'CO', 'PE'];
      const saturday = ['AE', 'AF', 'BH', 'DJ', 'DZ', 'EG', 'IQ', 'IR', 'JO', 'KW', 'LY', 'OM', 'QA', 'SD', 'SY'];
      const first = sunday.includes(region) ? 7 : saturday.includes(region) ? 6 : 1;
      const weekend = ['IR', 'AF'].includes(region) ? [5] : saturday.includes(region) ? [5, 6] : region === 'IN' ? [7] : [6, 7];
      return { firstDay: first, weekend, minimalDays: ['SE', 'DE', 'FI', 'NO', 'DK', 'GB', 'FR', 'NL', 'BE', 'AT', 'CH', 'IT', 'ES', 'PL', 'CZ', 'IE', 'IS', 'EE', 'LT', 'LU', 'HU', 'SK', 'BG', 'RU'].includes(region) ? 4 : 1 };
    }
  }
  toStringTag(Locale, 'Intl.Locale');
  function tagOf(o) {
    const t = localeTags.get(o);
    if (t === undefined) throw new TypeError('Method called on incompatible receiver');
    return t;
  }
  function keyword(o, key) {
    const k = unicodeKeywords(tagOf(o)).find(k => k[0] === key);
    if (!k) return undefined;
    return k[1] === '' && (key === 'kn' || key === 'kf') ? '' : k[1] || 'true';
  }
  const ZONE_REGIONS = { 'Europe/Stockholm': 'SE', 'Europe/Oslo': 'NO', 'Europe/Copenhagen': 'DK', 'Europe/Helsinki': 'FI', 'Europe/Berlin': 'DE', 'Europe/Busingen': 'DE', 'Europe/London': 'GB', 'Europe/Paris': 'FR', 'Europe/Madrid': 'ES', 'Africa/Ceuta': 'ES', 'Atlantic/Canary': 'ES', 'Europe/Rome': 'IT', 'Europe/Amsterdam': 'NL', 'Europe/Warsaw': 'PL', 'Asia/Tokyo': 'JP', 'Asia/Shanghai': 'CN', 'Asia/Urumqi': 'CN', 'Asia/Kolkata': 'IN', 'Europe/Dublin': 'IE', 'Atlantic/Reykjavik': 'IS', 'Europe/Tallinn': 'EE', 'Europe/Riga': 'LV', 'Europe/Vilnius': 'LT' };
  function zoneRegion(z) {
    if (ZONE_REGIONS[z]) return ZONE_REGIONS[z];
    if (/^America\/(New_York|Chicago|Denver|Los_Angeles|Phoenix|Anchorage|Boise|Detroit|Indiana|Kentucky|North_Dakota|Juneau|Sitka|Metlakatla|Yakutat|Nome|Adak|Menominee)/.test(z) || z === 'Pacific/Honolulu') return 'US';
    return null;
  }

  // ---- the Intl object ---------------------------------------------------

  // NumberFormat, DateTimeFormat and Collator may be called without `new`
  // (ECMA-402 §16.1.1, §11.1.1, §10.1.1).
  // NumberFormat and DateTimeFormat called as functions on an object that
  // inherits from their prototype store the new formatter on it under
  // %Intl%.[[FallbackSymbol]] (ECMA-402 §16.1.1 ChainNumberFormat, §11.1.1
  // ChainDateTimeFormat, normative optional); their `format` getter and
  // `resolvedOptions` read it back (UnwrapNumberFormat, UnwrapDateTimeFormat).
  const callable = (C, length, chain) => {
    const F = { [C.name]: function (...args) {
      const obj = Reflect.construct(C, args, new.target || F);
      if (chain && new.target === undefined && ordinaryHasInstance(F, this)) {
        Object.defineProperty(this, FALLBACK_SYMBOL, { value: obj, writable: false, enumerable: false, configurable: false });
        return this;
      }
      return obj;
    } }[C.name];
    if (chain) legacyCtors.set(C, F);
    Object.defineProperty(F, 'length', { value: length, configurable: true });
    Object.defineProperty(F, 'prototype', { value: C.prototype, writable: false, enumerable: false, configurable: false });
    Object.defineProperty(C.prototype, 'constructor', { value: F, writable: true, configurable: true });
    for (const k of Object.getOwnPropertyNames(C)) if (!['length', 'name', 'prototype'].includes(k)) Object.defineProperty(F, k, Object.getOwnPropertyDescriptor(C, k));
    return F;
  };
  const fixLength = (C, n) => Object.defineProperty(C, 'length', { value: n, configurable: true });
  fixLength(PluralRules, 0); fixLength(RelativeTimeFormat, 0); fixLength(ListFormat, 0); fixLength(Segmenter, 0); fixLength(DisplayNames, 2); fixLength(Locale, 1);
  for (const C of [NumberFormat, DateTimeFormat, PluralRules, RelativeTimeFormat, ListFormat, Collator, Segmenter, DisplayNames]) {
    Object.defineProperty(C.supportedLocalesOf, 'length', { value: 1, configurable: true });
  }
  const Intl = {};
  const SUPPORTED_VALUES = {
    calendar: () => ['chinese', 'dangi', 'gregory', 'islamic-civil', 'iso8601'],
    collation: () => ['emoji', 'eor', 'phonebk'],
    currency: () => CORE.currencies.slice(),
    numberingSystem: () => Object.keys(NUMBERING).sort(),
    // The IANA zones plus the non-continental Etc/GMT±N and UTC, sorted
    // by code unit (ECMA-402 AvailableNamedTimeZoneIdentifiers).
    timeZone: () => {
      const extra = ['UTC'];
      for (let n = 1; n <= 12; n++) put(extra, 'Etc/GMT+' + n);
      for (let n = 1; n <= 14; n++) put(extra, 'Etc/GMT-' + n);
      return Array.from(new Set(CORE.timeZones.concat(extra))).sort((a, b) => a < b ? -1 : a > b ? 1 : 0);
    },
    unit: () => Array.from(SANCTIONED).sort(),
  };
  define(Intl, 'getCanonicalLocales', function getCanonicalLocales(locales) { return canonicalizeLocaleList(locales); });
  define(Intl, 'supportedValuesOf', method('supportedValuesOf', 1, function (key) {
    key = `${key}`;
    if (!hasOwn(SUPPORTED_VALUES, key)) throw new RangeError('Invalid key : ' + key);
    return SUPPORTED_VALUES[key]();
  }));
  define(Intl, 'Collator', callable(Collator, 0));
  define(Intl, 'DateTimeFormat', callable(DateTimeFormat, 0, true));
  define(Intl, 'DisplayNames', DisplayNames);
  define(Intl, 'ListFormat', ListFormat);
  define(Intl, 'Locale', Locale);
  define(Intl, 'NumberFormat', callable(NumberFormat, 0, true));
  define(Intl, 'PluralRules', PluralRules);
  define(Intl, 'RelativeTimeFormat', RelativeTimeFormat);
  define(Intl, 'Segmenter', Segmenter);
  Object.defineProperty(Intl, Symbol.toStringTag, { value: 'Intl', configurable: true });
  if (!('Intl' in global)) Object.defineProperty(global, 'Intl', { value: Intl, writable: true, configurable: true });

  // ---- the locale-sensitive methods of the built-ins (ECMA-402 §20) ------

  // Formatters for the common calls (no options), kept.
  const nfCache = new Map(), dtfCache = new Map();
  const cachedNf = locales => {
    const key = locales === undefined ? '' : locales;
    let s = nfCache.get(key);
    if (!s) { s = nfSlots.get(new NumberFormat(locales)); if (nfCache.size < 64) nfCache.set(key, s); }
    return s;
  };
  define(Number.prototype, 'toLocaleString', method('toLocaleString', 0, function (locales, options) {
    const x = Number.prototype.valueOf.call(this);
    const s = options === undefined && (locales === undefined || typeof locales === 'string') ? cachedNf(locales) : nfSlots.get(new NumberFormat(locales, options));
    return formatNumberToString(s, decimalOf(x));
  }));
  if (typeof BigInt === 'function') define(BigInt.prototype, 'toLocaleString', method('toLocaleString', 0, function (locales, options) {
    const x = BigInt.prototype.valueOf.call(this);
    return formatNumberToString(nfSlots.get(new NumberFormat(locales, options)), decimalOf(x));
  }));
  const dateValue = d => Date.prototype.getTime.call(d);
  const dateMethod = (name, required, defaults) => define(Date.prototype, name, method(name, 0, function (locales, options) {
      const t = dateValue(this);
      if (Number.isNaN(t)) return 'Invalid Date';
      let s;
      if (options === undefined && (locales === undefined || typeof locales === 'string')) {
        const key = name + '|' + (locales === undefined ? '' : locales);
        s = dtfCache.get(key);
        if (!s) {
          const target = Object.create(DateTimeFormat.prototype);
          createDateTimeFormat(target, locales, undefined, required, defaults);
          s = dtfSlots.get(target);
          if (dtfCache.size < 64) dtfCache.set(key, s);
        }
      } else {
        const target = Object.create(DateTimeFormat.prototype);
        createDateTimeFormat(target, locales, options, required, defaults);
        s = dtfSlots.get(target);
      }
      return formatDate(s, t);
  }));
  dateMethod('toLocaleString', 'any', 'all');
  dateMethod('toLocaleDateString', 'date', 'date');
  dateMethod('toLocaleTimeString', 'time', 'time');
  // Locale-sensitive case mapping: Turkish, Azeri and Lithuanian dotted i.
  const caseLocale = locales => {
    const list = canonicalizeLocaleList(locales);
    const tag = list.length ? list[0] : DEFAULT_LOCALE;
    return (parseTag(tag) || { language: '' }).language;
  };
  // The language-sensitive mappings of SpecialCasing.txt (Unicode §3.13),
  // with its casing contexts. A canonical combining class is read from how
  // NFD reorders a mark against marks of known class: 0, 230 (Above) or
  // another nonzero class is all the contexts need.
  const cccCache = new Map();
  const cccOf = ch => {
    let c = cccCache.get(ch);
    if (c !== undefined) return c;
    const swaps = (a, b) => ('a' + a + b).normalize('NFD') === 'a' + b + a;
    if (!/\p{M}/u.test(ch)) c = 0;
    else if (!swaps(ch, '̴') && !swaps('́', ch)) c = 0;
    // Above 228 (U+302B) and below 232 (U+0315): 230.
    else if (swaps(ch, '〫') && swaps('̕', ch)) c = 230;
    else c = 1;
    if (cccCache.size < 4096) cccCache.set(ch, c);
    return c;
  };
  // Before C, skipping marks of other classes, is there a character
  // matching `test` (After_I, After_Soft_Dotted)?
  const after = (cps, i, test) => {
    for (let j = i - 1; j >= 0; j--) {
      const c = cccOf(cps[j]);
      if (c === 1) continue;
      return c === 0 && test(cps[j]);
    }
    return false;
  };
  // After C, skipping marks of other classes, is there a character of
  // class 230 (More_Above), or U+0307 (Before_Dot)?
  const moreAbove = (cps, i) => {
    for (let j = i + 1; j < cps.length; j++) {
      const c = cccOf(cps[j]);
      if (c === 0) return false;
      if (c === 230) return true;
    }
    return false;
  };
  const beforeDot = (cps, i) => {
    for (let j = i + 1; j < cps.length; j++) {
      if (cps[j] === '̇') return true;
      const c = cccOf(cps[j]);
      if (c === 0 || c === 230) return false;
    }
    return false;
  };
  const softDotted = ch => /\p{Soft_Dotted}/u.test(ch);
  define(String.prototype, 'toLocaleUpperCase', method('toLocaleUpperCase', 0, function (locales) {
    if (this === undefined || this === null) throw new TypeError('String.prototype.toLocaleUpperCase called on null or undefined');
    const s = String(this), lang = caseLocale(locales);
    if (lang === 'tr' || lang === 'az') return s.replace(/i/g, 'İ').toUpperCase();
    if (lang === 'lt') {
      const cps = Array.from(s);
      let out = '';
      for (let i = 0; i < cps.length; i++) {
        if (cps[i] === '̇' && after(cps, i, softDotted)) continue;
        out += cps[i];
      }
      return out.toUpperCase();
    }
    return s.toUpperCase();
  }));
  define(String.prototype, 'toLocaleLowerCase', method('toLocaleLowerCase', 0, function (locales) {
    if (this === undefined || this === null) throw new TypeError('String.prototype.toLocaleLowerCase called on null or undefined');
    const s = String(this), lang = caseLocale(locales);
    if (lang === 'tr' || lang === 'az') {
      const cps = Array.from(s);
      let out = '';
      for (let i = 0; i < cps.length; i++) {
        const ch = cps[i];
        if (ch === 'İ') out += 'i';
        else if (ch === '̇' && after(cps, i, c => c === 'I')) continue;
        else if (ch === 'I') out += beforeDot(cps, i) ? 'i' : 'ı';
        else out += ch;
      }
      return out.toLowerCase();
    }
    if (lang === 'lt') {
      const cps = Array.from(s);
      let out = '';
      for (let i = 0; i < cps.length; i++) {
        const ch = cps[i];
        if (ch === 'Ì') out += 'i̇̀';
        else if (ch === 'Í') out += 'i̇́';
        else if (ch === 'Ĩ') out += 'i̇̃';
        else if ((ch === 'I' || ch === 'J' || ch === 'Į') && moreAbove(cps, i)) out += ch.toLowerCase() + '̇';
        else out += ch;
      }
      return out.toLowerCase();
    }
    return s.toLowerCase();
  }));
})(globalThis);
