// WHATWG URLPattern Standard (https://urlpattern.spec.whatwg.org/).
// Exposes `__makeURLPattern(URL)` for prelude.js.
(function (global) {
  const SPECIAL_SCHEMES = {
    http: '80',
    https: '443',
    ws: '80',
    wss: '443',
    ftp: '21',
    file: '',
  };
  const COMPONENTS = ['protocol', 'username', 'password', 'hostname', 'port', 'pathname', 'search', 'hash'];
  const FULL_WILDCARD_RE = '.*';
  const ID_START_RE = /^\p{ID_Start}$/u;
  const ID_CONTINUE_RE = /^\p{ID_Continue}$/u;

  function isSpecialScheme(s) {
    return Object.prototype.hasOwnProperty.call(SPECIAL_SCHEMES, s);
  }

  function defaultPortFor(scheme) {
    return isSpecialScheme(scheme) ? SPECIAL_SCHEMES[scheme] : '';
  }

  function isAscii(cp) {
    return cp.length === 1 && cp.charCodeAt(0) <= 0x7f;
  }

  function isAsciiDigit(ch) {
    const c = ch.charCodeAt(0);
    return c >= 0x30 && c <= 0x39;
  }

  function isAsciiHexDigit(ch) {
    const c = ch.charCodeAt(0);
    return (c >= 0x30 && c <= 0x39) || (c >= 0x41 && c <= 0x46) || (c >= 0x61 && c <= 0x66);
  }

  function isValidNameCodePoint(cp, first) {
    if (!cp) return false;
    if (cp === '$' || cp === '_') return true;
    if (first) return ID_START_RE.test(cp);
    return cp === '\u200c' || cp === '\u200d' || ID_CONTINUE_RE.test(cp);
  }

  function escapePatternString(input) {
    let out = '';
    for (let i = 0; i < input.length; i++) {
      const ch = input[i];
      if ('+*?:{}()\\'.indexOf(ch) !== -1) out += '\\';
      out += ch;
    }
    return out;
  }

  function escapeRegExpString(input) {
    let out = '';
    for (let i = 0; i < input.length; i++) {
      const ch = input[i];
      if ('.+*?^${}()[]|/\\'.indexOf(ch) !== -1) out += '\\';
      out += ch;
    }
    return out;
  }

  function generateSegmentWildcardRegExp(options) {
    return '[^' + escapeRegExpString(options.delimiterCodePoint) + ']+?';
  }

  // §3.2 Tokenizer
  function tokenize(input, policy) {
    const cps = Array.from(input);
    const len = cps.length;
    const tokens = [];
    let index = 0;

    function processError(nextIndex, tokenIndex) {
      if (policy === 'strict') {
        throw new TypeError(`Invalid URLPattern syntax at index ${tokenIndex}`);
      }
      tokens.push({ type: 'invalid-char', index: tokenIndex, value: cps[tokenIndex] });
      index = nextIndex;
    }

    while (index < len) {
      const ch = cps[index];
      if (ch === '*') {
        tokens.push({ type: 'asterisk', index, value: '*' });
        index += 1;
        continue;
      }
      if (ch === '+' || ch === '?') {
        tokens.push({ type: 'other-modifier', index, value: ch });
        index += 1;
        continue;
      }
      if (ch === '\\') {
        if (index === len - 1) {
          processError(index + 1, index);
          continue;
        }
        tokens.push({ type: 'escaped-char', index, value: cps[index + 1] });
        index += 2;
        continue;
      }
      if (ch === '{') {
        tokens.push({ type: 'open', index, value: '{' });
        index += 1;
        continue;
      }
      if (ch === '}') {
        tokens.push({ type: 'close', index, value: '}' });
        index += 1;
        continue;
      }
      if (ch === ':') {
        let namePos = index + 1;
        let name = '';
        while (namePos < len) {
          const c = cps[namePos];
          const first = namePos === index + 1;
          if (!isValidNameCodePoint(c, first)) break;
          name += c;
          namePos += 1;
        }
        if (name.length === 0) {
          processError(index + 1, index);
          continue;
        }
        tokens.push({ type: 'name', index, value: name });
        index = namePos;
        continue;
      }
      if (ch === '(') {
        let depth = 1;
        let regexpPos = index + 1;
        let regexpValue = '';
        let error = false;
        while (regexpPos < len) {
          const c = cps[regexpPos];
          if (!isAscii(c)) {
            error = true;
            break;
          }
          if (regexpPos === index + 1 && c === '?') {
            error = true;
            break;
          }
          if (c === '\\') {
            if (regexpPos === len - 1) {
              error = true;
              break;
            }
            const nextC = cps[regexpPos + 1];
            if (!isAscii(nextC)) {
              error = true;
              break;
            }
            regexpValue += '\\' + nextC;
            regexpPos += 2;
            continue;
          }
          if (c === ')') {
            depth -= 1;
            if (depth === 0) {
              regexpPos += 1;
              break;
            }
          } else if (c === '(') {
            depth += 1;
            if (regexpPos === len - 1) {
              error = true;
              break;
            }
            if (cps[regexpPos + 1] !== '?') {
              error = true;
              break;
            }
          }
          regexpValue += c;
          regexpPos += 1;
        }
        if (error || depth !== 0 || regexpValue.length === 0) {
          processError(index + 1, index);
          continue;
        }
        tokens.push({ type: 'regexp', index, value: regexpValue });
        index = regexpPos;
        continue;
      }
      tokens.push({ type: 'char', index, value: ch });
      index += 1;
    }
    tokens.push({ type: 'end', index, value: '' });
    return tokens;
  }

  // §3.3 Pattern Parser
  function parsePatternString(input, options, encodingCallback) {
    const tokens = tokenize(input, 'strict');
    const partList = [];
    const seenNames = new Set();
    const segmentWildcardRe = generateSegmentWildcardRegExp(options);
    let pendingFixed = '';
    let index = 0;
    let nextNumericName = 0;

    function getSafeToken(idx) {
      return idx < tokens.length ? tokens[idx] : tokens[tokens.length - 1];
    }

    function isNonSpecialPatternChar(idx, value) {
      const tok = getSafeToken(idx);
      if (tok.value !== value) return false;
      return tok.type === 'char' || tok.type === 'escaped-char' || tok.type === 'invalid-char';
    }

    function tryConsumeToken(type) {
      const tok = getSafeToken(index);
      if (tok.type !== type) return null;
      index += 1;
      return tok;
    }

    function tryConsumeModifierToken() {
      return tryConsumeToken('other-modifier') || tryConsumeToken('asterisk');
    }

    function tryConsumeRegexpOrWildcardToken(nameTok) {
      const tok = tryConsumeToken('regexp');
      if (nameTok === null && tok === null) return tryConsumeToken('asterisk');
      return tok;
    }

    function consumeText() {
      let result = '';
      while (true) {
        const tok = tryConsumeToken('char') || tryConsumeToken('escaped-char');
        if (!tok) break;
        result += tok.value;
      }
      return result;
    }

    function flushPendingFixed() {
      if (pendingFixed.length === 0) return;
      const encoded = encodingCallback(pendingFixed);
      partList.push({
        type: 'fixed-text',
        value: encoded,
        modifier: 'none',
        name: '',
        prefix: '',
        suffix: '',
      });
      pendingFixed = '';
    }

    function convertModifier(tok) {
      if (!tok) return 'none';
      if (tok.value === '?') return 'optional';
      if (tok.value === '*') return 'zero-or-more';
      if (tok.value === '+') return 'one-or-more';
      return 'none';
    }

    function addPart(prefix, nameTok, regexpOrWildcardTok, suffix, modifierTok) {
      let modifier = convertModifier(modifierTok);
      if (nameTok === null && regexpOrWildcardTok === null && modifier === 'none') {
        pendingFixed += prefix;
        return;
      }
      flushPendingFixed();
      if (nameTok === null && regexpOrWildcardTok === null) {
        if (prefix.length === 0) return;
        const encoded = encodingCallback(prefix);
        partList.push({
          type: 'fixed-text',
          value: encoded,
          modifier,
          name: '',
          prefix: '',
          suffix: '',
        });
        return;
      }
      let regexpValue = '';
      if (regexpOrWildcardTok === null) {
        regexpValue = segmentWildcardRe;
      } else if (regexpOrWildcardTok.type === 'asterisk') {
        regexpValue = FULL_WILDCARD_RE;
      } else {
        regexpValue = regexpOrWildcardTok.value;
      }
      let type = 'regexp';
      if (regexpValue === segmentWildcardRe) {
        type = 'segment-wildcard';
        regexpValue = '';
      } else if (regexpValue === FULL_WILDCARD_RE) {
        type = 'full-wildcard';
        regexpValue = '';
      }
      let name = '';
      if (nameTok !== null) {
        name = nameTok.value;
      } else if (regexpOrWildcardTok !== null) {
        name = String(nextNumericName);
        nextNumericName += 1;
      }
      if (seenNames.has(name)) {
        throw new TypeError(`Duplicate URLPattern group name: ${name}`);
      }
      seenNames.add(name);
      const encodedPrefix = encodingCallback(prefix);
      const encodedSuffix = encodingCallback(suffix);
      partList.push({
        type,
        value: regexpValue,
        modifier,
        name,
        prefix: encodedPrefix,
        suffix: encodedSuffix,
      });
    }

    while (index < tokens.length) {
      const charTok = tryConsumeToken('char');
      const nameTok = tryConsumeToken('name');
      let regexpOrWildcardTok = tryConsumeRegexpOrWildcardToken(nameTok);
      if (nameTok !== null || regexpOrWildcardTok !== null) {
        let prefix = '';
        if (charTok !== null) prefix = charTok.value;
        if (prefix !== '' && prefix !== options.prefixCodePoint) {
          pendingFixed += prefix;
          prefix = '';
        }
        flushPendingFixed();
        const modTok = tryConsumeModifierToken();
        addPart(prefix, nameTok, regexpOrWildcardTok, '', modTok);
        continue;
      }
      const fixedTok = charTok || tryConsumeToken('escaped-char');
      if (fixedTok !== null) {
        pendingFixed += fixedTok.value;
        continue;
      }
      const openTok = tryConsumeToken('open');
      if (openTok !== null) {
        const prefix = consumeText();
        const gNameTok = tryConsumeToken('name');
        const gReOrWildTok = tryConsumeRegexpOrWildcardToken(gNameTok);
        const suffix = consumeText();
        if (tryConsumeToken('close') === null) {
          throw new TypeError('Unclosed "{" group in URLPattern');
        }
        const modTok = tryConsumeModifierToken();
        addPart(prefix, gNameTok, gReOrWildTok, suffix, modTok);
        continue;
      }
      flushPendingFixed();
      if (tryConsumeToken('end') !== null) break;
      throw new TypeError(`Unexpected token in URLPattern: ${getSafeToken(index).value}`);
    }
    return partList;
  }

  // §3.4 Regular Expression Generation
  function generateRegExpAndNameList(partList, options) {
    let result = '^';
    const nameList = [];
    const segmentWildcardRe = options.delimiterCodePoint === ''
      ? '[\\s\\S]+?'
      : generateSegmentWildcardRegExp(options);

    for (const part of partList) {
      if (part.type === 'fixed-text') {
        if (part.modifier === 'none') {
          result += escapeRegExpString(part.value);
        } else {
          result += '(?:' + escapeRegExpString(part.value) + ')' + modifierToString(part.modifier);
        }
        continue;
      }
      nameList.push(part.name);
      let reVal = part.value;
      if (part.type === 'segment-wildcard') reVal = segmentWildcardRe;
      else if (part.type === 'full-wildcard') reVal = FULL_WILDCARD_RE;

      if (part.prefix.length === 0 && part.suffix.length === 0) {
        if (part.modifier === 'none' || part.modifier === 'optional') {
          result += '(' + reVal + ')' + modifierToString(part.modifier);
        } else {
          result += '((?:' + reVal + ')' + modifierToString(part.modifier) + ')';
        }
        continue;
      }
      if (part.modifier === 'none' || part.modifier === 'optional') {
        result += '(?:' + escapeRegExpString(part.prefix) + '(' + reVal + ')' + escapeRegExpString(part.suffix) + ')' + modifierToString(part.modifier);
        continue;
      }
      result += '(?:' + escapeRegExpString(part.prefix) + '((?:' + reVal + ')(?:' + escapeRegExpString(part.suffix) + escapeRegExpString(part.prefix) + '(?:' + reVal + '))*)';
      result += escapeRegExpString(part.suffix) + ')';
      if (part.modifier === 'zero-or-more') result += '?';
    }
    result += '$';
    const flags = options.ignoreCase ? 'vi' : 'v';
    let regex;
    try {
      regex = new RegExp(result, flags);
    } catch (e) {
      throw new TypeError(`Invalid regular expression in URLPattern: ${e.message}`);
    }
    return { regex, nameList };
  }

  function modifierToString(mod) {
    if (mod === 'optional') return '?';
    if (mod === 'zero-or-more') return '*';
    if (mod === 'one-or-more') return '+';
    return '';
  }

  // §3.5 Pattern String Generation
  function generatePatternString(partList, options) {
    let result = '';
    for (let i = 0; i < partList.length; i++) {
      const part = partList[i];
      const prev = i > 0 ? partList[i - 1] : null;
      const next = i + 1 < partList.length ? partList[i + 1] : null;

      if (part.type === 'fixed-text') {
        if (part.modifier === 'none') {
          result += escapePatternString(part.value);
        } else {
          result += '{' + escapePatternString(part.value) + '}' + modifierToString(part.modifier);
        }
        continue;
      }
      const customName = part.name.length > 0 && !isAsciiDigit(part.name[0]);
      let needsGrouping = part.suffix.length > 0 || (part.prefix.length > 0 && part.prefix !== options.prefixCodePoint);
      if (!needsGrouping && customName && part.type === 'segment-wildcard' && part.modifier === 'none' && next) {
        if (next.type === 'fixed-text' && next.value.length > 0) {
          const nextFirst = Array.from(next.value)[0];
          if (isValidNameCodePoint(nextFirst, false)) needsGrouping = true;
        } else if (next.prefix.length === 0 && next.suffix.length === 0) {
          const nextCustomName = next.name.length > 0 && !isAsciiDigit(next.name[0]);
          if (!nextCustomName && (next.type === 'regexp' || next.type === 'full-wildcard' || next.type === 'segment-wildcard')) {
            needsGrouping = true;
          }
        }
      }
      if (!needsGrouping && part.prefix.length === 0 && prev && prev.type === 'fixed-text' && prev.value.length > 0) {
        const prevCps = Array.from(prev.value);
        if (prevCps[prevCps.length - 1] === options.prefixCodePoint) needsGrouping = true;
      }
      if (needsGrouping) result += '{';
      result += escapePatternString(part.prefix);
      if (customName) result += ':' + part.name;
      if (part.type === 'regexp') {
        result += '(' + part.value + ')';
      } else if (part.type === 'segment-wildcard' && !customName) {
        result += '(' + generateSegmentWildcardRegExp(options) + ')';
      } else if (part.type === 'full-wildcard') {
        if (!customName && (!prev || prev.type === 'fixed-text' || prev.modifier !== 'none' || needsGrouping || part.prefix.length > 0)) {
          result += '*';
        } else {
          result += '(' + FULL_WILDCARD_RE + ')';
        }
      }
      if (part.type === 'segment-wildcard' && customName && part.suffix.length > 0) {
        const sufFirst = Array.from(part.suffix)[0];
        if (isValidNameCodePoint(sufFirst, false)) result += '\\';
      }
      result += escapePatternString(part.suffix);
      if (needsGrouping) result += '}';
      result += modifierToString(part.modifier);
    }
    return result;
  }

  function makeURLPattern(URLCtor, parseUrlFn) {
    // §1.3 Component Canonicalization
    function canonicalizeProtocol(value) {
      if (value === '') return '';
      let stripped = value.endsWith(':') ? value.slice(0, -1) : value;
      // Strip leading/trailing C0 and space? Per URL spec basic URL parser
      // strips tabs/newlines inside scheme; validate via dummy URL.
      const strippedTabs = stripped.replace(/[\t\n\r]/g, '');
      if (!/^[A-Za-z][A-Za-z0-9+.-]*$/.test(strippedTabs)) {
        throw new TypeError(`Invalid protocol '${value}' in URLPattern`);
      }
      return strippedTabs.toLowerCase();
    }

    function canonicalizeUsername(value) {
      if (value === '') return '';
      const dummy = new URLCtor('http://dummy.test');
      dummy.username = value;
      return dummy.username;
    }

    function canonicalizePassword(value) {
      if (value === '') return '';
      const dummy = new URLCtor('http://dummy.test');
      dummy.password = value;
      return dummy.password;
    }

    function canonicalizeHostname(value) {
      if (value === '') return '';
      const sentinel = 'dummy-sentinel.invalid';
      const dummy = new URLCtor('http://' + sentinel);
      dummy.hostname = value;
      if (dummy.hostname === sentinel) {
        const cleaned = value.replace(/[\t\n\r]/g, '').split(/[/\\?#]/)[0].toLowerCase();
        if (cleaned !== sentinel) {
          throw new TypeError(`Invalid hostname '${value}' in URLPattern`);
        }
      }
      return dummy.hostname;
    }

    function canonicalizeIPv6Hostname(value) {
      let out = '';
      for (let i = 0; i < value.length; i++) {
        const ch = value[i];
        if (!isAsciiHexDigit(ch) && ch !== '[' && ch !== ']' && ch !== ':') {
          throw new TypeError(`Invalid IPv6 hostname '${value}' in URLPattern`);
        }
        out += ch.toLowerCase();
      }
      return out;
    }

    function canonicalizePort(value, protocolValue) {
      if (value === '') return '';
      const cleaned = value.replace(/[\t\n\r]/g, '');
      if (cleaned === '') return '';
      let digits = '';
      for (let i = 0; i < cleaned.length; i++) {
        const ch = cleaned[i];
        if (isAsciiDigit(ch)) {
          digits += ch;
        } else {
          break;
        }
      }
      if (digits === '') {
        throw new TypeError(`Invalid port '${value}' in URLPattern`);
      }
      const num = Number(digits);
      if (!Number.isSafeInteger(num) || num > 65535) {
        throw new TypeError(`Invalid port '${value}' in URLPattern`);
      }
      const serialized = String(num);
      if (protocolValue && defaultPortFor(protocolValue) === serialized) {
        return '';
      }
      return serialized;
    }

    function canonicalizePathname(value) {
      if (value === '') return '';
      const leadingSlash = value[0] === '/';
      const modified = leadingSlash ? value : '/-' + value;
      const dummy = new URLCtor('http://dummy.test');
      dummy.pathname = modified;
      let out = dummy.pathname;
      if (!leadingSlash) out = out.slice(2);
      return out;
    }

    function canonicalizeOpaquePathname(value) {
      if (value === '') return '';
      const stripped = value.replace(/[\t\n\r]/g, '');
      let out = '';
      for (const ch of stripped) {
        const cp = ch.codePointAt(0);
        if (cp <= 0x1f) {
          out += '%' + cp.toString(16).toUpperCase().padStart(2, '0');
        } else if (cp >= 0xd800 && cp <= 0xdfff) {
          out += '%EF%BF%BD';
        } else if (cp > 0x7e) {
          out += encodeURIComponent(ch);
        } else {
          out += ch;
        }
      }
      return out;
    }

    function canonicalizeSearch(value) {
      if (value === '') return '';
      const v = value.startsWith('?') ? value.slice(1) : value;
      const dummy = new URLCtor('http://dummy.test');
      dummy.search = v;
      return dummy.search.startsWith('?') ? dummy.search.slice(1) : dummy.search;
    }

    function canonicalizeHash(value) {
      if (value === '') return '';
      const v = value.startsWith('#') ? value.slice(1) : value;
      const dummy = new URLCtor('http://dummy.test');
      dummy.hash = v;
      return dummy.hash.startsWith('#') ? dummy.hash.slice(1) : dummy.hash;
    }

    function compileComponent(input, encodingCallback, options) {
      const str = input === undefined ? '*' : input;
      const partList = parsePatternString(str, options, encodingCallback);
      const { regex, nameList } = generateRegExpAndNameList(partList, options);
      const patternString = generatePatternString(partList, options);
      const hasRegExpGroups = partList.some(p => p.type === 'regexp');
      const isFullWildcard =
        partList.length === 1 &&
        partList[0].type === 'full-wildcard' &&
        partList[0].prefix === '' &&
        partList[0].suffix === '' &&
        partList[0].modifier === 'none' &&
        nameList.length === 1 &&
        nameList[0] === '0';
      return { patternString, regex, nameList, hasRegExpGroups, isFullWildcard, partList, encodingCallback, options };
    }

    function protocolComponentMatchesSpecialScheme(comp) {
      for (const s of Object.keys(SPECIAL_SCHEMES)) {
        if (comp.regex.test(s)) return true;
      }
      return false;
    }

    function hostnamePatternIsIPv6(input) {
      if (!input || input.length < 2) return false;
      if (input[0] === '[') return true;
      if (input[0] === '{' && input[1] === '[') return true;
      if (input[0] === '\\' && input[1] === '[') return true;
      return false;
    }

    // §2 Constructor String Parser
    function parseConstructorString(input) {
      const tokens = tokenize(input, 'lenient');
      const cps = Array.from(input);
      const result = {};
      let state = 'init';
      let tokenIndex = 0;
      let tokenIncrement = 1;
      let groupDepth = 0;
      let hostnameIPv6BracketDepth = 0;
      let protocolMatchesSpecial = false;
      let componentStart = 0;

      function getSafe(idx) {
        return idx < tokens.length ? tokens[idx] : tokens[tokens.length - 1];
      }

      function isNonSpecial(idx, val) {
        const t = getSafe(idx);
        if (t.value !== val) return false;
        return t.type === 'char' || t.type === 'escaped-char' || t.type === 'invalid-char';
      }

      function isProtocolSuffix() {
        return isNonSpecial(tokenIndex, ':');
      }

      function nextIsAuthoritySlashes() {
        return isNonSpecial(tokenIndex + 1, '/') && isNonSpecial(tokenIndex + 2, '/');
      }

      function isIdentityTerminator() {
        return isNonSpecial(tokenIndex, '@');
      }

      function isPathnameStart() {
        return isNonSpecial(tokenIndex, '/');
      }

      function isSearchPrefix() {
        if (isNonSpecial(tokenIndex, '?')) return true;
        if (getSafe(tokenIndex).value !== '?') return false;
        const prevIdx = tokenIndex - 1;
        if (prevIdx < 0) return true;
        const prev = getSafe(prevIdx);
        return prev.type !== 'name' && prev.type !== 'regexp' && prev.type !== 'close' && prev.type !== 'asterisk';
      }

      function isHashPrefix() {
        return isNonSpecial(tokenIndex, '#');
      }

      function isGroupOpen() {
        return getSafe(tokenIndex).type === 'open';
      }

      function isGroupClose() {
        return getSafe(tokenIndex).type === 'close';
      }

      function isIPv6Open() {
        return isNonSpecial(tokenIndex, '[');
      }

      function isIPv6Close() {
        return isNonSpecial(tokenIndex, ']');
      }

      function isPasswordPrefix() {
        return isNonSpecial(tokenIndex, ':');
      }

      function isPortPrefix() {
        return isNonSpecial(tokenIndex, ':');
      }

      function makeComponentString() {
        const endTok = getSafe(tokenIndex);
        const startIdx = getSafe(componentStart).index;
        return cps.slice(startIdx, endTok.index).join('');
      }

      function computeProtocolSpecial() {
        const protoStr = makeComponentString();
        const comp = compileComponent(protoStr, canonicalizeProtocol, { delimiterCodePoint: '', prefixCodePoint: '', ignoreCase: false });
        protocolMatchesSpecial = protocolComponentMatchesSpecialScheme(comp);
      }

      function rewind() {
        tokenIndex = componentStart;
        tokenIncrement = 0;
      }

      function rewindAndSetState(newState) {
        rewind();
        state = newState;
      }

      function changeState(newState, skip) {
        if (state !== 'init' && state !== 'authority' && state !== 'done') {
          result[state] = makeComponentString();
        }
        if (state !== 'init' && newState !== 'done') {
          if ((state === 'protocol' || state === 'authority' || state === 'username' || state === 'password') &&
              (newState === 'port' || newState === 'pathname' || newState === 'search' || newState === 'hash')) {
            if (result.hostname === undefined) result.hostname = '';
          }
          if ((state === 'protocol' || state === 'authority' || state === 'username' || state === 'password' || state === 'hostname') &&
              (newState === 'pathname' || newState === 'search' || newState === 'hash')) {
            if (result.port === undefined) result.port = '';
          }
          if ((state === 'protocol' || state === 'authority' || state === 'username' || state === 'password' || state === 'hostname' || state === 'port') &&
              (newState === 'search' || newState === 'hash')) {
            if (result.pathname === undefined) {
              result.pathname = protocolMatchesSpecial ? '/' : '';
            }
          }
          if ((state === 'protocol' || state === 'authority' || state === 'username' || state === 'password' || state === 'hostname' || state === 'port' || state === 'pathname') &&
              newState === 'hash') {
            if (result.search === undefined) result.search = '';
          }
        }
        if (state !== 'init' && newState === 'done') {
          if (state === 'protocol' || state === 'authority' || state === 'username' || state === 'password') {
            if (result.hostname === undefined) result.hostname = '';
          }
          if (state === 'protocol' || state === 'authority' || state === 'username' || state === 'password' || state === 'hostname') {
            if (result.port === undefined) result.port = '';
          }
        }
        state = newState;
        tokenIndex += skip;
        componentStart = tokenIndex;
        tokenIncrement = 0;
      }

      while (tokenIndex < tokens.length) {
        tokenIncrement = 1;
        if (getSafe(tokenIndex).type === 'end') {
          if (state === 'init') {
            rewind();
            if (isHashPrefix()) changeState('hash', 1);
            else if (isSearchPrefix()) changeState('search', 1);
            else changeState('pathname', 0);
            continue;
          }
          if (state === 'authority') {
            rewindAndSetState('hostname');
            continue;
          }
          changeState('done', 0);
          break;
        }
        if (isGroupOpen()) {
          groupDepth += 1;
          tokenIndex += tokenIncrement;
          continue;
        }
        if (groupDepth > 0) {
          if (isGroupClose()) groupDepth -= 1;
          else {
            tokenIndex += tokenIncrement;
            continue;
          }
        }
        if (state === 'init') {
          if (isProtocolSuffix()) {
            rewindAndSetState('protocol');
          }
        } else if (state === 'protocol') {
          if (isProtocolSuffix()) {
            computeProtocolSpecial();
            let nextState = 'pathname';
            let skip = 1;
            if (nextIsAuthoritySlashes()) {
              nextState = 'authority';
              skip = 3;
            } else if (protocolMatchesSpecial) {
              nextState = 'authority';
            }
            changeState(nextState, skip);
          }
        } else if (state === 'authority') {
          if (isIdentityTerminator()) {
            rewindAndSetState('username');
          } else if (isPathnameStart() || isSearchPrefix() || isHashPrefix()) {
            rewindAndSetState('hostname');
          }
        } else if (state === 'username') {
          if (isPasswordPrefix()) {
            changeState('password', 1);
          } else if (isIdentityTerminator()) {
            changeState('hostname', 1);
          }
        } else if (state === 'password') {
          if (isIdentityTerminator()) {
            changeState('hostname', 1);
          }
        } else if (state === 'hostname') {
          if (isIPv6Open()) {
            hostnameIPv6BracketDepth += 1;
          } else if (isIPv6Close()) {
            hostnameIPv6BracketDepth -= 1;
          } else if (isPortPrefix() && hostnameIPv6BracketDepth === 0) {
            changeState('port', 1);
          } else if (isPathnameStart()) {
            changeState('pathname', 0);
          } else if (isSearchPrefix()) {
            changeState('search', 1);
          } else if (isHashPrefix()) {
            changeState('hash', 1);
          }
        } else if (state === 'port') {
          if (isPathnameStart()) {
            changeState('pathname', 0);
          } else if (isSearchPrefix()) {
            changeState('search', 1);
          } else if (isHashPrefix()) {
            changeState('hash', 1);
          }
        } else if (state === 'pathname') {
          if (isSearchPrefix()) {
            changeState('search', 1);
          } else if (isHashPrefix()) {
            changeState('hash', 1);
          }
        } else if (state === 'search') {
          if (isHashPrefix()) {
            changeState('hash', 1);
          }
        }
        tokenIndex += tokenIncrement;
      }
      return result;
    }

    function processBaseURLString(input, type) {
      return type === 'pattern' ? escapePatternString(input) : input;
    }

    function processProtocolForInit(value, type) {
      let stripped = value.endsWith(':') ? value.slice(0, -1) : value;
      return type === 'pattern' ? stripped : canonicalizeProtocol(stripped);
    }

    function processUsernameForInit(value, type) {
      return type === 'pattern' ? value : canonicalizeUsername(value);
    }

    function processPasswordForInit(value, type) {
      return type === 'pattern' ? value : canonicalizePassword(value);
    }

    function processHostnameForInit(value, type) {
      return type === 'pattern' ? value : canonicalizeHostname(value);
    }

    function processPortForInit(value, protocolValue, type) {
      return type === 'pattern' ? value : canonicalizePort(value, protocolValue);
    }

    function processPathnameForInit(value, protocolValue, type) {
      if (type === 'pattern') return value;
      if (protocolValue === '' || isSpecialScheme(protocolValue)) {
        return canonicalizePathname(value);
      }
      return canonicalizeOpaquePathname(value);
    }

    function processSearchForInit(value, type) {
      let stripped = value.startsWith('?') ? value.slice(1) : value;
      return type === 'pattern' ? stripped : canonicalizeSearch(stripped);
    }

    function processHashForInit(value, type) {
      let stripped = value.startsWith('#') ? value.slice(1) : value;
      return type === 'pattern' ? stripped : canonicalizeHash(stripped);
    }

    // §1.4 Process a URLPatternInit
    function processURLPatternInit(init, type, protocol, username, password, hostname, port, pathname, search, hash) {
      const result = { protocol, username, password, hostname, port, pathname, search, hash };
      let baseURL = null;
      if (init.baseURL !== undefined) {
        try {
          baseURL = new URLCtor(String(init.baseURL));
        } catch (e) {
          throw new TypeError(`Invalid baseURL '${init.baseURL}' in URLPattern`);
        }
        if (init.protocol === undefined) {
          const p = baseURL.protocol.endsWith(':') ? baseURL.protocol.slice(0, -1) : baseURL.protocol;
          result.protocol = processBaseURLString(p, type);
        }
        if (type !== 'pattern' && init.protocol === undefined && init.hostname === undefined && init.port === undefined && init.username === undefined) {
          result.username = processBaseURLString(baseURL.username, type);
        }
        if (type !== 'pattern' && init.protocol === undefined && init.hostname === undefined && init.port === undefined && init.username === undefined && init.password === undefined) {
          result.password = processBaseURLString(baseURL.password, type);
        }
        if (init.protocol === undefined && init.hostname === undefined) {
          result.hostname = processBaseURLString(baseURL.hostname, type);
        }
        if (init.protocol === undefined && init.hostname === undefined && init.port === undefined) {
          result.port = baseURL.port;
        }
        if (init.protocol === undefined && init.hostname === undefined && init.port === undefined && init.pathname === undefined) {
          result.pathname = processBaseURLString(baseURL.pathname, type);
        }
        if (init.protocol === undefined && init.hostname === undefined && init.port === undefined && init.pathname === undefined && init.search === undefined) {
          const s = baseURL.search.startsWith('?') ? baseURL.search.slice(1) : baseURL.search;
          result.search = processBaseURLString(s, type);
        }
        if (init.protocol === undefined && init.hostname === undefined && init.port === undefined && init.pathname === undefined && init.search === undefined && init.hash === undefined) {
          const h = baseURL.hash.startsWith('#') ? baseURL.hash.slice(1) : baseURL.hash;
          result.hash = processBaseURLString(h, type);
        }
      }

      if (init.protocol !== undefined) result.protocol = processProtocolForInit(String(init.protocol), type);
      if (type !== 'pattern' && result.protocol === undefined) result.protocol = '';
      if (init.username !== undefined) result.username = processUsernameForInit(String(init.username), type);
      if (init.password !== undefined) result.password = processPasswordForInit(String(init.password), type);
      if (init.hostname !== undefined) result.hostname = processHostnameForInit(String(init.hostname), type);
      const targetPort = result.port;
      if (init.port !== undefined) result.port = processPortForInit(String(init.port), result.protocol || '', type);
      if (init.pathname !== undefined) {
        result.pathname = String(init.pathname);
        if (baseURL !== null && !hasOpaquePath(baseURL)) {
          const basePath = processBaseURLString(baseURL.pathname, type);
          const slashIndex = basePath.lastIndexOf('/');
          if (slashIndex !== -1 && !result.pathname.startsWith('/') &&
              !(type === 'pattern' && (result.pathname.startsWith('\\/') || result.pathname.startsWith('{/')))) {
            if (init.protocol === undefined && init.hostname === undefined && init.port === undefined) {
              result.pathname = basePath.slice(0, slashIndex + 1) + result.pathname;
            }
          }
        }
        result.pathname = processPathnameForInit(result.pathname, result.protocol || '', type);
      }
      if (init.search !== undefined) result.search = processSearchForInit(String(init.search), type);
      if (init.hash !== undefined) result.hash = processHashForInit(String(init.hash), type);
      return result;
    }

    function hasOpaquePath(urlObj) {
      const p = urlObj.protocol.endsWith(':') ? urlObj.protocol.slice(0, -1) : urlObj.protocol;
      if (isSpecialScheme(p)) return false;
      // Non-special URL without authority (e.g. `data:foo`, `about:blank`) has an opaque path
      // unless its href starts with `scheme://` or pathname starts with `/`.
      const prefix = urlObj.protocol + '//';
      if (urlObj.href.startsWith(prefix)) return false;
      return !urlObj.pathname.startsWith('/');
    }

    function isAbsolutePathname(str, type) {
      if (!str) return false;
      if (str[0] === '/') return true;
      if (type === 'pattern' && str.length >= 2) {
        if (str[0] === '\\' && str[1] === '/') return true;
        if (str[0] === '{' && str[1] === '/') return true;
      }
      return false;
    }

    function createComponentMatchResult(input, execResult, nameList) {
      const groups = {};
      for (let i = 0; i < nameList.length; i++) {
        groups[nameList[i]] = execResult[i + 1];
      }
      return { input, groups };
    }

    function matchPattern(pattern, input, baseURL, testOnly) {
      let protocol = '', username = '', password = '', hostname = '', port = '', pathname = '', search = '', hash = '';
      const inputs = testOnly ? null : [];
      if (typeof input === 'object' && input !== null) {
        if (baseURL !== undefined) {
          throw new TypeError("Failed to execute 'exec' on 'URLPattern': baseURL cannot be specified with a URLPatternInit dictionary.");
        }
        if (inputs) inputs.push(input);
        let processed;
        try {
          processed = processURLPatternInit(input, 'url', '', '', '', '', '', '', '', '');
        } catch (e) {
          return null;
        }
        protocol = processed.protocol;
        username = processed.username;
        password = processed.password;
        hostname = processed.hostname;
        port = processed.port;
        pathname = processed.pathname;
        search = processed.search;
        hash = processed.hash;
      } else {
        const str = input === undefined ? '' : String(input);
        if (inputs) inputs.push(str);
        let url;
        if (parseUrlFn) {
          if (baseURL !== undefined) {
            const baseStr = String(baseURL);
            if (inputs) inputs.push(baseStr);
            url = parseUrlFn(str, baseStr);
          } else {
            url = parseUrlFn(str, null);
          }
          if (!url) return null;
        } else {
          let baseObj = undefined;
          if (baseURL !== undefined) {
            const baseStr = String(baseURL);
            if (inputs) inputs.push(baseStr);
            try {
              baseObj = new URLCtor(baseStr);
            } catch (e) {
              return null;
            }
          }
          try {
            url = baseObj !== undefined ? new URLCtor(str, baseObj.href) : new URLCtor(str);
          } catch (e) {
            return null;
          }
        }
        protocol = url.protocol.endsWith(':') ? url.protocol.slice(0, -1) : url.protocol;
        username = url.username;
        password = url.password;
        hostname = url.hostname;
        port = url.port;
        pathname = url.pathname;
        search = url.search.startsWith('?') ? url.search.slice(1) : url.search;
        hash = url.hash.startsWith('#') ? url.hash.slice(1) : url.hash;
      }

      const cp = pattern._protocol, cu = pattern._username, cpw = pattern._password,
            ch = pattern._hostname, cpo = pattern._port, cpa = pattern._pathname,
            cs = pattern._search, cha = pattern._hash;
      if (testOnly) {
        if (!cp.isFullWildcard && !cp.regex.test(protocol)) return null;
        if (!cu.isFullWildcard && !cu.regex.test(username)) return null;
        if (!cpw.isFullWildcard && !cpw.regex.test(password)) return null;
        if (!ch.isFullWildcard && !ch.regex.test(hostname)) return null;
        if (!cpo.isFullWildcard && !cpo.regex.test(port)) return null;
        if (!cpa.isFullWildcard && !cpa.regex.test(pathname)) return null;
        if (!cs.isFullWildcard && !cs.regex.test(search)) return null;
        if (!cha.isFullWildcard && !cha.regex.test(hash)) return null;
        return true;
      }

      const pRes = cp.isFullWildcard ? null : cp.regex.exec(protocol);
      if (!cp.isFullWildcard && !pRes) return null;
      const uRes = cu.isFullWildcard ? null : cu.regex.exec(username);
      if (!cu.isFullWildcard && !uRes) return null;
      const pwRes = cpw.isFullWildcard ? null : cpw.regex.exec(password);
      if (!cpw.isFullWildcard && !pwRes) return null;
      const hRes = ch.isFullWildcard ? null : ch.regex.exec(hostname);
      if (!ch.isFullWildcard && !hRes) return null;
      const poRes = cpo.isFullWildcard ? null : cpo.regex.exec(port);
      if (!cpo.isFullWildcard && !poRes) return null;
      const paRes = cpa.isFullWildcard ? null : cpa.regex.exec(pathname);
      if (!cpa.isFullWildcard && !paRes) return null;
      const sRes = cs.isFullWildcard ? null : cs.regex.exec(search);
      if (!cs.isFullWildcard && !sRes) return null;
      const haRes = cha.isFullWildcard ? null : cha.regex.exec(hash);
      if (!cha.isFullWildcard && !haRes) return null;

      return {
        inputs,
        protocol: cp.isFullWildcard ? { input: protocol, groups: { '0': protocol } } : createComponentMatchResult(protocol, pRes, cp.nameList),
        username: cu.isFullWildcard ? { input: username, groups: { '0': username } } : createComponentMatchResult(username, uRes, cu.nameList),
        password: cpw.isFullWildcard ? { input: password, groups: { '0': password } } : createComponentMatchResult(password, pwRes, cpw.nameList),
        hostname: ch.isFullWildcard ? { input: hostname, groups: { '0': hostname } } : createComponentMatchResult(hostname, hRes, ch.nameList),
        port: cpo.isFullWildcard ? { input: port, groups: { '0': port } } : createComponentMatchResult(port, poRes, cpo.nameList),
        pathname: cpa.isFullWildcard ? { input: pathname, groups: { '0': pathname } } : createComponentMatchResult(pathname, paRes, cpa.nameList),
        search: cs.isFullWildcard ? { input: search, groups: { '0': search } } : createComponentMatchResult(search, sRes, cs.nameList),
        hash: cha.isFullWildcard ? { input: hash, groups: { '0': hash } } : createComponentMatchResult(hash, haRes, cha.nameList),
      };
    }

    function buildInitFromDict(obj) {
      const init = {};
      for (const k of ['protocol', 'username', 'password', 'hostname', 'port', 'pathname', 'search', 'hash', 'baseURL']) {
        if (obj[k] !== undefined) init[k] = String(obj[k]);
      }
      return init;
    }

    const PART_TYPE_RANK = {
      'full-wildcard': 0,
      'segment-wildcard': 1,
      'regexp': 2,
      'fixed-text': 3,
    };
    const PART_MODIFIER_RANK = {
      'zero-or-more': 0,
      'optional': 1,
      'one-or-more': 2,
      'none': 3,
    };

    function compareStrings(a, b) {
      if (a < b) return -1;
      if (a > b) return 1;
      return 0;
    }

    function comparePart(left, right) {
      const tr = PART_TYPE_RANK[left.type] - PART_TYPE_RANK[right.type];
      if (tr !== 0) return tr < 0 ? -1 : 1;
      const mr = PART_MODIFIER_RANK[left.modifier] - PART_MODIFIER_RANK[right.modifier];
      if (mr !== 0) return mr < 0 ? -1 : 1;
      const pr = compareStrings(left.prefix, right.prefix);
      if (pr !== 0) return pr;
      const vr = compareStrings(left.value, right.value);
      if (vr !== 0) return vr;
      return compareStrings(left.suffix, right.suffix);
    }

    function comparePartList(leftList, rightList) {
      const len = Math.min(leftList.length, rightList.length);
      for (let i = 0; i < len; i++) {
        const cmp = comparePart(leftList[i], rightList[i]);
        if (cmp !== 0) return cmp;
      }
      if (leftList.length < rightList.length) return -1;
      if (leftList.length > rightList.length) return 1;
      return 0;
    }

    function assertURLPatternBrand(self, op) {
      if (!(self instanceof URLPattern) || !self._protocol) {
        throw new TypeError(`Illegal invocation: '${op}' requires a URLPattern receiver.`);
      }
    }

    function getComponentByName(pattern, component) {
      if (COMPONENTS.indexOf(component) === -1) {
        throw new TypeError(`Invalid URLPattern component '${component}'.`);
      }
      return pattern['_' + component];
    }

    class URLPattern {
      constructor(input, baseURLOrOptions, maybeOptions) {
        let rawInput = input === undefined ? {} : input;
        let baseURL = undefined;
        let options = {};
        if (arguments.length >= 2 && baseURLOrOptions !== undefined) {
          if (typeof baseURLOrOptions === 'object' && baseURLOrOptions !== null) {
            options = baseURLOrOptions;
          } else {
            baseURL = String(baseURLOrOptions);
            if (maybeOptions !== undefined && maybeOptions !== null) {
              if (typeof maybeOptions !== 'object') {
                throw new TypeError("Failed to construct 'URLPattern': options must be an object.");
              }
              options = maybeOptions;
            }
          }
        }
        const ignoreCase = Boolean(options && options.ignoreCase);

        let init;
        if (typeof rawInput === 'object' && rawInput !== null) {
          if (baseURL !== undefined) {
            throw new TypeError("Failed to construct 'URLPattern': baseURL cannot be specified with a URLPatternInit dictionary.");
          }
          init = buildInitFromDict(rawInput);
        } else {
          const str = String(rawInput);
          init = parseConstructorString(str);
          if (baseURL === undefined && init.protocol === undefined) {
            throw new TypeError("Failed to construct 'URLPattern': Relative URLPattern string requires a baseURL.");
          }
          if (baseURL !== undefined) {
            init.baseURL = baseURL;
          }
        }

        const processed = processURLPatternInit(init, 'pattern', undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined);
        // Strip default port if protocol matches a single special scheme (spec §1.4 step 10).
        for (const s of Object.keys(SPECIAL_SCHEMES)) {
          if (processed.protocol === s && processed.port === SPECIAL_SCHEMES[s] && SPECIAL_SCHEMES[s] !== '') {
            processed.port = '';
          }
        }

        const defaultOpts = { delimiterCodePoint: '', prefixCodePoint: '', ignoreCase: false };
        const hostnameOpts = { delimiterCodePoint: '.', prefixCodePoint: '.', ignoreCase: false };
        const pathnameOpts = { delimiterCodePoint: '/', prefixCodePoint: '/', ignoreCase };
        const opaquePathnameOpts = { delimiterCodePoint: '', prefixCodePoint: '', ignoreCase };
        const searchHashOpts = { delimiterCodePoint: '', prefixCodePoint: '', ignoreCase };

        this._protocol = compileComponent(processed.protocol, canonicalizeProtocol, defaultOpts);
        this._username = compileComponent(processed.username, canonicalizeUsername, defaultOpts);
        this._password = compileComponent(processed.password, canonicalizePassword, defaultOpts);
        const isIPv6 = hostnamePatternIsIPv6(processed.hostname);
        this._hostname = compileComponent(
          processed.hostname,
          isIPv6 ? canonicalizeIPv6Hostname : canonicalizeHostname,
          hostnameOpts
        );
        this._port = compileComponent(processed.port, v => canonicalizePort(v, ''), defaultOpts);

        const isSpecial = protocolComponentMatchesSpecialScheme(this._protocol);
        if (isSpecial) {
          this._pathname = compileComponent(processed.pathname, canonicalizePathname, pathnameOpts);
        } else {
          this._pathname = compileComponent(processed.pathname, canonicalizeOpaquePathname, opaquePathnameOpts);
        }
        this._search = compileComponent(processed.search, canonicalizeSearch, searchHashOpts);
        this._hash = compileComponent(processed.hash, canonicalizeHash, searchHashOpts);
      }

      test(input = {}, baseURL = undefined) {
        assertURLPatternBrand(this, 'test');
        return matchPattern(this, input, baseURL, true) !== null;
      }

      exec(input = {}, baseURL = undefined) {
        assertURLPatternBrand(this, 'exec');
        return matchPattern(this, input, baseURL, false);
      }

      generate(component, groups = {}) {
        assertURLPatternBrand(this, 'generate');
        const comp = getComponentByName(this, String(component));
        const grp = groups === undefined || groups === null ? {} : groups;
        if (typeof grp !== 'object') {
          throw new TypeError("Failed to execute 'generate' on 'URLPattern': groups must be an object.");
        }
        let out = '';
        for (const part of comp.partList) {
          if (part.modifier !== 'none') {
            throw new TypeError(`URLPattern.generate() does not support modifier '${part.modifier}'.`);
          }
          if (part.type === 'fixed-text') {
            out += part.value;
          } else if (part.type === 'segment-wildcard') {
            if (!Object.prototype.hasOwnProperty.call(grp, part.name)) {
              throw new TypeError(`Missing group '${part.name}' for URLPattern.generate().`);
            }
            const rawVal = String(grp[part.name]);
            const encodedVal = comp.encodingCallback(rawVal);
            if (encodedVal.length === 0) {
              throw new TypeError(`Empty value for group '${part.name}' in URLPattern.generate().`);
            }
            if (comp.options.delimiterCodePoint && encodedVal.indexOf(comp.options.delimiterCodePoint) !== -1) {
              throw new TypeError(`Value for group '${part.name}' contains delimiter '${comp.options.delimiterCodePoint}'.`);
            }
            out += part.prefix + encodedVal + part.suffix;
          } else {
            throw new TypeError(`URLPattern.generate() does not support part type '${part.type}'.`);
          }
        }
        if (!comp.regex.test(out)) {
          throw new TypeError(`Generated component '${out}' does not match pattern.`);
        }
        return out;
      }

      static compareComponent(component, left, right) {
        const compName = String(component);
        if (COMPONENTS.indexOf(compName) === -1) {
          throw new TypeError(`Invalid URLPattern component '${compName}'.`);
        }
        assertURLPatternBrand(left, 'compareComponent');
        assertURLPatternBrand(right, 'compareComponent');
        return comparePartList(left['_' + compName].partList, right['_' + compName].partList);
      }

      get protocol() { assertURLPatternBrand(this, 'protocol'); return this._protocol.patternString; }
      get username() { assertURLPatternBrand(this, 'username'); return this._username.patternString; }
      get password() { assertURLPatternBrand(this, 'password'); return this._password.patternString; }
      get hostname() { assertURLPatternBrand(this, 'hostname'); return this._hostname.patternString; }
      get port() { assertURLPatternBrand(this, 'port'); return this._port.patternString; }
      get pathname() { assertURLPatternBrand(this, 'pathname'); return this._pathname.patternString; }
      get search() { assertURLPatternBrand(this, 'search'); return this._search.patternString; }
      get hash() { assertURLPatternBrand(this, 'hash'); return this._hash.patternString; }
      get hasRegExpGroups() {
        assertURLPatternBrand(this, 'hasRegExpGroups');
        return this._protocol.hasRegExpGroups ||
          this._username.hasRegExpGroups ||
          this._password.hasRegExpGroups ||
          this._hostname.hasRegExpGroups ||
          this._port.hasRegExpGroups ||
          this._pathname.hasRegExpGroups ||
          this._search.hasRegExpGroups ||
          this._hash.hasRegExpGroups;
      }
    }

    Object.defineProperty(URLPattern.prototype, Symbol.toStringTag, {
      value: 'URLPattern',
      writable: false,
      enumerable: false,
      configurable: true,
    });

    return URLPattern;
  }

  global.__makeURLPattern = makeURLPattern;
})(globalThis);
