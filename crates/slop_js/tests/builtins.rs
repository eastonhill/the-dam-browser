//! Standard library behaviour.

mod common;
use common::{check, eval_log, run};

#[test]
fn array_basics() {
    check(&[
        ("var a = [3, 1, 2]; a.push(4, 5) + ',' + a.pop() + ',' + a.shift() + ',' + a.unshift(9, 8) + ',' + a.join('')", "5,5,3,5,98124"),
        ("[1, 2, 3, 4, 5].slice(1, -1).join() + '|' + [1, 2, 3].slice(-2).join() + '|' + [1, 2, 3].slice().length", "2,3,4|2,3|3"),
        ("var a = [1, 2, 3, 4, 5]; var r = a.splice(1, 2, 'x', 'y', 'z'); r.join() + '|' + a.join()", "2,3|1,x,y,z,4,5"),
        ("var a = [1, 2, 3]; a.splice(1); a.join() + '|' + [1, 2, 3].splice(-1).join()", "1|3"),
        ("[1, [2, [3, [4]]]].flat().length + ',' + [1, [2, [3, [4]]]].flat(Infinity).join() + ',' + [1, 2].flatMap(x => [x, x * 2]).join()", "3,1,2,3,4,1,2,2,4"),
        ("[1, 2, 3].indexOf(2) + ',' + [1, 2, 1].lastIndexOf(1) + ',' + [NaN].indexOf(NaN) + ',' + [NaN].includes(NaN) + ',' + [1, 2, 3].includes(2, 2)", "1,2,-1,true,false"),
        ("[1, 2, 3, 4].find(x => x > 2) + ',' + [1, 2, 3, 4].findIndex(x => x > 2) + ',' + [1, 2, 3, 4].findLast(x => x < 3) + ',' + [1, 2, 3, 4].findLastIndex(x => x > 9)", "3,2,2,-1"),
        ("[1, 2, 3].map((x, i, arr) => x * i + arr.length).join() + '|' + [1, 2, 3, 4].filter(x => x % 2).join() + '|' + [1, 2, 3].reduce((a, b) => a + b) + '|' + [[1], [2]].reduceRight((a, b) => a.concat(b)).join()", "3,5,9|1,3|6|2,1"),
        ("[].reduce((a, b) => a + b)", "TypeError: Reduce of empty array with no initial value"),
        ("[1, 2, 3].some(x => x > 2) + ',' + [1, 2, 3].every(x => x > 2) + ',' + [].every(x => false) + ',' + [].some(x => true)", "true,false,true,false"),
        ("[1, 2, 3].reverse().join() + '|' + [1, 2, 3].fill(0, 1).join() + '|' + [1, 2, 3, 4, 5].copyWithin(0, 3).join() + '|' + new Array(3).fill().length", "3,2,1|1,0,0|4,5,3,4,5|3"),
        ("[1, 2, 3].at(-1) + ',' + [1, 2, 3].at(5) + ',' + [...'ab'].at(0)", "3,undefined,a"),
        ("Array.from('abc').join() + '|' + Array.from({length: 3}, (_, i) => i * 2).join() + '|' + Array.from(new Set([1, 1, 2])).join() + '|' + Array.of(7, 8).join() + '|' + Array.from({length: 2, 0: 'x'}).join()", "a,b,c|0,2,4|1,2|7,8|x,"),
        ("Array.isArray([]) + ',' + Array.isArray({length: 0}) + ',' + Array.isArray(new Array()) + ',' + Array.isArray(Array.prototype)", "true,false,true,true"),
        ("new Array(3).length + ',' + new Array(3, 4).length + ',' + new Array('3').length + ',' + Array(2).join('-')", "3,2,1,-"),
        ("var a = [1, 2, 3]; a.length = 1; a[3] = 'x'; a.length + ',' + (1 in a) + ',' + a.join()", "4,false,1,,,x"),
        ("var a = []; a[1e6] = 1; a.length + ',' + Object.keys(a).length", "1000001,1"),
        ("var a = [1, 2, 3]; delete a[1]; a.length + ',' + a.join() + ',' + (1 in a) + ',' + JSON.stringify(a)", "3,1,,3,false,[1,null,3]"),
        ("var r = []; [1, , 3].forEach((x, i) => r.push(i)); r.join() + '|' + [1, , 3].map(x => x * 2).join() + '|' + Object.keys([1, , 3]).join()", "0,2|2,,6|0,2"),
        ("[1, 2, 3].join() + [1, [2, [3]]].toString() + [null, undefined, 1].join('-') + [].join()", "1,2,31,2,3--1"),
        ("[3, 1, 2].keys().next().value + ',' + [...[7, 8].entries()].join(';') + ',' + [...[7, 8].values()].join()", "0,0,7;1,8,7,8"),
        ("var a = [1, 2, 3]; [a.toReversed().join(), a.toSorted((x, y) => y - x).join(), a.toSpliced(0, 1).join(), a.with(1, 9).join(), a.join()].join('|')", "3,2,1|3,2,1|2,3|1,9,3|1,2,3"),
        ("[1, 2, 3].concat(4, [5, [6]], {length: 1, 0: 'no'}).length", "7"),
        ("var spreadable = {length: 2, 0: 'a', 1: 'b', [Symbol.isConcatSpreadable]: true}; [].concat(spreadable).join()", "a,b"),
        ("Array.prototype.map.call('abc', c => c.toUpperCase()).join('') + Array.prototype.join.call({length: 2, 0: 'x', 1: 'y'}, '+')", "ABCx+y"),
        ("var a = [1, 2, 3]; a.forEach((x, i) => { if (i == 0) a.push(4) }); a.length", "4"),
        ("[10, 9, 1].sort().join() + '|' + [10, 9, 1].sort((a, b) => a - b).join() + '|' + ['b', undefined, 'a', , 'c'].sort().length + '|' + ['B', 'a', 'C'].sort().join()", "1,10,9|1,9,10|5|B,C,a"),
        ("[3, undefined, 1, , 2].sort().join()", "1,2,3,,"),
        ("[1, 2, 3].sort(5)", "TypeError: The comparison function must be either a function or undefined"),
        ("typeof [][Symbol.iterator] + [].constructor.name + Array.prototype.length", "functionArray0"),
        ("var big = []; for (var i = 0; i < 10000; i++) big.push(i); big.length + big.slice(-1)[0] + big.indexOf(9999)", "29998"),
    ]);
}

#[test]
fn sort_is_stable() {
    run(r#"
        var items = [];
        for (var i = 0; i < 500; i++) items.push({ key: i % 7, seq: i });
        items.sort(function(a, b) { return a.key - b.key });
        for (var i = 1; i < items.length; i++) {
            var p = items[i - 1], c = items[i];
            assert(p.key < c.key || (p.key === c.key && p.seq < c.seq), 'unstable at ' + i);
        }
        // Reverse-sorted and already-sorted inputs, odd sizes.
        [0, 1, 2, 3, 7, 8, 9, 15, 16, 17, 100, 257].forEach(function(n) {
            var a = []; for (var i = 0; i < n; i++) a.push((i * 7919) % 101);
            var s = a.slice().sort(function(x, y) { return x - y });
            for (var i = 1; i < n; i++) assert(s[i - 1] <= s[i], 'order n=' + n);
            assertEq(s.length, n);
            var d = a.slice().sort(function(x, y) { return y - x });
            for (var i = 1; i < n; i++) assert(d[i - 1] >= d[i], 'desc n=' + n);
        });
        // A comparator returning booleans or garbage must not crash.
        [5, 1, 4].sort(function(a, b) { return a > b });
        [5, 1, 4, 2, 9, 7].sort(function() { return NaN });
        [5, 1, 4, 2, 9, 7].sort(function() { return Math.random() - 0.5 });
        // The comparator may throw: the error propagates.
        assertThrows(function() { [2, 1].sort(function() { throw new RangeError('cmp') }) }, RangeError);
        // Strings sort by UTF-16 code units.
        assertEq(['é', 'z', 'a', 'Z', '10', '9', '\ud83d\ude00', '\uffff'].sort(), ['10', '9', 'Z', 'a', 'z', 'é', '\ud83d\ude00', '\uffff']);
    "#);
}

#[test]
fn string_methods() {
    check(&[
    ]);
    check(&[
        ("'hello'.charAt(9) === '' && isNaN('x'.charCodeAt(5)) && 'abc'[5] === undefined", "true"),
        ("'a-b-c'.split('-').join() + '|' + 'abc'.split('').length + '|' + 'a,b'.split(',', 1).join() + '|' + 'abc'.split().length + '|' + ''.split(',').length + '|' + ''.split('').length", "a,b,c|3|a|1|1|0"),
        ("'a1b22c'.split(/\\d+/).join() + '|' + 'a1b'.split(/(\\d)/).join() + '|' + 'abc'.split(/(?:)/).join()", "a,b,c|a,1,b|a,b,c"),
        ("'Hello World'.indexOf('o') + ',' + 'Hello World'.lastIndexOf('o') + ',' + 'Hello'.indexOf('x') + ',' + 'aaa'.indexOf('a', 1) + ',' + 'abc'.indexOf('')", "4,7,-1,1,0"),
        ("'abc'.includes('b') + ',' + 'abc'.startsWith('b', 1) + ',' + 'abc'.endsWith('b', 2) + ',' + 'abc'.includes('')", "true,true,true,true"),
        ("'abc'.includes(/b/)", "TypeError: First argument to String.prototype.includes must not be a regular expression"),
        ("'abcdef'.slice(1, -1) + '|' + 'abcdef'.substring(4, 1) + '|' + 'abcdef'.substr(-3, 2) + '|' + 'abc'.slice(2, 1) + '|' + 'abc'.substring(-5, 2)", "bcde|bcd|de||ab"),
        ("'AbC'.toUpperCase() + 'AbC'.toLowerCase() + 'ß'.toUpperCase() + 'İ'.toLowerCase().length + 'ΑΣ'.toLowerCase()", "ABCabcSS2ας"),
        ("'  x  '.trim() + '|' + '  x  '.trimStart() + '|' + '  x  '.trimEnd() + '|' + '\\u00a0\\ufeff\\n x'.trim()", "x|x  |  x|x"),
        ("'5'.padStart(3, '0') + '|' + 'ab'.padEnd(5, 'xy') + '|' + 'abc'.padStart(2) + '|' + 'a'.padStart(3) + '|' + 'ab'.repeat(3) + '|' + ''.repeat(5)", "005|abxyx|abc|  a|ababab|"),
        ("'x'.repeat(-1)", "RangeError: Invalid count value"),
        ("'a-b-c'.replace('-', '+') + '|' + 'a-b-c'.replaceAll('-', '+') + '|' + 'abc'.replace('b', '[$&$`$\\'$$]') + '|' + 'abc'.replace('b', (m, i, s) => m.toUpperCase() + i + s)", "a+b-c|a+b+c|a[bac$]c|aB1abcc"),
        ("'aaa'.replaceAll('a', (m, i) => i) + '|' + 'abc'.replaceAll('', '-') + '|' + 'x'.replace('', '_')", "012|-a-b-c-|_x"),
        ("'abc'.replaceAll(/b/, 'x')", "TypeError: replaceAll must be called with a global RegExp"),
        ("'a'.concat('b', 1, null) + String(null) + String(undefined) + String(123) + String(true) + String([1, [2]]) + String({}) + String(Symbol('s'))", "ab1nullnullundefined123true1,2[object Object]Symbol(s)"),
        ("'b'.localeCompare('a') + ',' + 'a'.localeCompare('b') + ',' + 'a'.localeCompare('a')", "1,-1,0"),
        ("String.fromCharCode(72, 105, 0x1F600) + String.fromCodePoint(0x1F600).length + String.fromCharCode(0xD83D, 0xDE00).codePointAt(0)", "Hi\u{f600}2128512"),
        ("String.fromCodePoint(-1)", "RangeError: Invalid code point -1"),
        ("'' + 'abc'.length + new String('abc').length + typeof new String('a') + typeof String('a') + (new String('a') == 'a') + (new String('a') === 'a')", "33objectstringtruefalse"),
        ("var s = 'abc'; s.foo = 1; s[0] = 'z'; s.foo + s", "undefinedabc"),
        ("Object.keys('ab').join() + ('0' in Object('ab')) + Object('ab')[1]", "0,1trueb"),
        ("'a\\u0301'.normalize('NFC').length >= 1 && 'x'.normalize() === 'x'", "true"),
        ("['a\\u0301'.normalize() === '\\u00e1', '\\u00e9'.normalize('NFD').length, 'Cr\\u00e8me Br\\u00fbl\\u00e9e'.normalize('NFD').replace(/[\\u0300-\\u036f]/g, ''), '\\ufb01x\\u00b2'.normalize('NFKC'), '\\ufb01'.normalize('NFC') === '\\ufb01', '\\ud55c'.normalize('NFD').length, '\\u1112\\u1161\\u11ab'.normalize() === '\\ud55c'].join()", "true,2,Creme Brulee,fix2,true,3,true"),
        ("'x'.normalize('bad')", "RangeError: The normalization form should be one of NFC, NFD, NFKC, NFKD. Got bad"),
        ("'abc' < 'abd' && 'a' < 'b' && 'B' < 'a' && '' < 'a' && !('a' < 'a')", "true"),
        ("'%E4%F6%FC'.length + escape('ä b') + unescape('%E4%u0041')", "9%E4%20bäA"),
        ("encodeURIComponent('a b&c/d?é😀') + '|' + encodeURI('a b&c/d?é#') + '|' + decodeURIComponent('%F0%9F%98%80%20x') + '|' + decodeURI('%2F%20')", "a%20b%26c%2Fd%3F%C3%A9%F0%9F%98%80|a%20b&c/d?%C3%A9#|😀 x|%2F "),
        ("encodeURIComponent('\\ud800')", "URIError: URI malformed"),
        ("'abc'.anchor('x\"y') + 'b'.bold() + 'l'.link('u')", "<a name=\"x&quot;y\">abc</a><b>b</b><a href=\"u\">l</a>"),
        ("'a,b'.split(',').map(s => s.toUpperCase()).join('')", "AB"),
        ("'x'.isWellFormed() + ',' + '\\ud800'.isWellFormed() + ',' + '\\ud800x'.toWellFormed().charCodeAt(0)", "true,false,65533"),
    ]);
}

#[test]
fn strings_are_utf16() {
    run(r#"
        var s = 'a😀b';                       // U+1F600 is a surrogate pair
        assertEq(s.length, 4);
        assertEq(s.charCodeAt(1), 0xD83D);
        assertEq(s.charCodeAt(2), 0xDE00);
        assertEq(s.codePointAt(1), 0x1F600);
        assertEq(s.codePointAt(2), 0xDE00);
        assertEq([...s].length, 3);
        assertEq(Array.from(s)[1], '😀');
        assertEq(s.split('').length, 4);
        assertEq(s.slice(1, 3), '😀');
        assertEq(s.slice(1, 2).length, 1);            // a lone high surrogate
        assertEq(s.slice(1, 2) + s.slice(2, 3), '😀'); // re-joins into the pair
        assertEq(s.indexOf('\uDE00'), 2);
        assertEq(s.at(-1), 'b');
        assertEq('😀'.length, 2);
        assertEq(JSON.stringify('😀'), '"😀"');
        assertEq(JSON.stringify('\uD83D'), '"\\ud83d"');
        assertEq(JSON.parse('"\\ud83d\\ude00"'), '😀');
        assertEq(encodeURIComponent('😀'), '%F0%9F%98%80');
        assertEq('😀'.toUpperCase(), '😀');
        assertEq(/^.$/.test('😀'), false);
        assertEq(/^.$/u.test('😀'), true);
        assertEq('😀'.match(/./gu).length, 1);
        assertEq('😀'.match(/./g).length, 2);
        assertEq('\u{10FFFF}'.length, 2);
        assertEq(String.fromCodePoint(0x10000).charCodeAt(0), 0xD800);
        assertEq('x'.padEnd(3, '😀').length, 3);
        var o = {}; o['😀'] = 1; assertEq(Object.keys(o)[0].length, 2);
        assertEq('e\u0301'.length + '\u00e9'.length, 3);        // precomposed vs combining
        assertEq('\0'.length, 1);
        assertEq('a\u0000b'.indexOf('b'), 2);
        // Long strings built piecewise stay linear and correct.
        var big = ''; for (var i = 0; i < 20000; i++) big += i % 10;
        assertEq(big.length, 20000);
        assertEq(big.charAt(12345), '5');
        assertEq(big.slice(-3), '789');
        var parts = []; for (var i = 0; i < 1000; i++) parts.push('ab'); assertEq(parts.join('').length, 2000);
    "#);
}

#[test]
fn regexp() {
    check(&[
        ("/(\\d+)-(\\d+)/.exec('tel 12-345 x').join('|') + /(\\d+)-(\\d+)/.exec('tel 12-345 x').index", "12-345|12|3454"),
    ]);
    check(&[
        ("var m = 'on 2024-05-06'.match(/(?<y>\\d{4})-(?<m>\\d\\d)/); m.groups.y + '/' + m.groups.m + '/' + m.index", "2024/05/3"),
        ("'a1b22c333'.match(/\\d+/g).join() + '|' + 'abc'.match(/x/) + '|' + 'abc'.match(/x/g) + '|' + 'aBc'.match(/b/i)[0]", "1,22,333|null|null|B"),
        ("[...'a1b22'.matchAll(/[a-z](\\d+)/g)].map(m => m[1] + '@' + m.index).join()", "1@0,22@2"),
        ("'abc'.matchAll(/b/)", "TypeError: String.prototype.matchAll called with a non-global RegExp argument"),
        ("'John Smith'.replace(/(\\w+)\\s(\\w+)/, '$2, $1') + '|' + 'aaa'.replace(/a/g, (m, i) => i) + '|' + 'x-y'.replace(/(?<l>\\w)-(?<r>\\w)/, '$<r>-$<l>') + '|' + 'abc'.replace(/(b)/, '[$1$2$01]')", "Smith, John|012|y-x|a[b$2b]c"),
        ("'2020-01-02'.replace(/(\\d+)-(\\d+)-(\\d+)/, (m, y, mo, d, off, str) => [d, mo, y, off, str.length].join('/'))", "02/01/2020/0/10"),
        ("'a.b*c'.replace(/[.*+?^${}()|[\\]\\\\]/g, '\\\\$&')", "a\\.b\\*c"),
        ("'abc'.search(/c/) + ',' + 'abc'.search(/x/) + ',' + 'abc'.search('b')", "2,-1,1"),
        ("var re = /a/g; re.test('aa'); var i1 = re.lastIndex; re.test('aa'); var i2 = re.lastIndex; re.test('aa'); [i1, i2, re.lastIndex].join()", "1,2,0"),
        ("var re = /a/y; re.lastIndex = 1; re.test('ba') + ',' + re.lastIndex + ',' + re.test('ba') + ',' + re.lastIndex", "true,2,false,0"),
        ("var re = /x/g; re.lastIndex = 5; 'x'.replace(re, 'y') + re.lastIndex", "y0"),
        ("/^[\\w.+-]+@[\\w-]+\\.[\\w.-]+$/.test('first.last+tag@example-site.co.uk') + ',' + /^\\d{3}-\\d{4}$/.test('555-1234') + ',' + /^\\d{3}-\\d{4}$/.test('555-12345')", "true,true,false"),
        ("/a.c/.test('a\\nc') + ',' + /a.c/s.test('a\\nc') + ',' + /^b/m.test('a\\nb') + ',' + /^b/.test('a\\nb') + ',' + /a$/m.test('a\\nb')", "false,true,true,false,true"),
        ("/\\bfoo\\b/.test('a foo b') + ',' + /\\bfoo\\b/.test('afoob') + ',' + /\\Boo\\b/.test('foo') + ',' + /\\s+/.test('\\u00a0') + ',' + /\\S/.test(' ')", "true,false,true,true,false"),
        ("'aaa'.match(/a+?/)[0] + '|' + 'aaa'.match(/a{2,}/)[0] + '|' + 'aaa'.match(/a{1,2}?/)[0] + '|' + '<a><b>'.match(/<.+?>/)[0] + '|' + '<a><b>'.match(/<.+>/)[0]", "a|aaa|a|<a>|<a><b>"),
        ("/(a)|(b)/.exec('b').map(String).join() + '|' + /(?:a|b)+(c)?/.exec('abab').map(String).join() + '|' + /(a*)*/.exec('b')[0].length", "b,undefined,b|abab,undefined|0"),
        ("/(\\w)\\1/.exec('hello')[0] + '|' + /(?<q>['\"]).*?\\k<q>/.exec('say \"hi\" now')[0] + '|' + /\\1(a)/.exec('a')[0]", "ll|\"hi\"|a"),
        ("'price: $42'.match(/(?<=\\$)\\d+/)[0] + '|' + 'a1 b2'.match(/\\d(?!\\s)/)[0] + '|' + 'ab'.match(/(?<!a)b|a(?=b)/)[0] + '|' + /(?<=(\\d)(\\d))x/.exec('12x').slice(1).join()", "42|2|a|1,2"),
        ("/[^a-c]+/.exec('abcdefabc')[0] + '|' + /[\\d\\s-]+/.exec('x12 3-4y')[0] + '|' + /[\\]\\\\]/.test(']') + '|' + /[a-]/.test('-') + '|' + /[\\b]/.test('\\b')", "def|12 3-4|true|true|true"),
        ("/\\u0041\\x42\\cJ\\t/.test('AB\\n\\t') + ',' + /\\u{1F600}/u.test('😀') + ',' + /^\\p{Lu}\\p{Ll}+$/u.test('Hello') + ',' + /[😀]/u.test('😀') + ',' + /^[^x]$/u.test('😀')", "true,true,true,true,true"),
    ]);
    check(&[
        ("var re = /a/gi; [re.flags, re.source, re.global, re.ignoreCase, re.multiline, re.sticky, String(re)].join()", "gi,a,true,true,false,false,/a/gi"),
    ]);
    check(&[
        ("new RegExp('a/b').source + '|' + new RegExp('').source + '|' + String(new RegExp('\\n')) + '|' + new RegExp(/x/gi).flags + '|' + new RegExp(/x/g, 'i').flags", "a\\/b|(?:)|/\\n/|gi|i"),
        ("new RegExp('[')", "SyntaxError: Invalid regular expression: /[/: Unterminated character class"),
        // The legacy static properties: what the last match found.
        ("/(\\d+)-(\\d+)/.exec('ab 12-34 cd'); [RegExp.$1, RegExp.$2, RegExp.$3, RegExp.lastMatch, RegExp['$&'], RegExp.leftContext, RegExp.rightContext, RegExp.input, RegExp.lastParen].join('|')", "12|34||12-34|12-34|ab | cd|ab 12-34 cd|34"),
        ("'x=1'.replace(/(\\w)=(\\w)/, ''); /zzz/.test('abc'); RegExp.$1 + RegExp.$2 + RegExp['$_']", "x1x=1"),
        ("new RegExp('a', 'gg')", "SyntaxError: Invalid flags supplied to RegExp constructor 'gg'"),
        ("/(?:a+)+b/.test('a'.repeat(28) + 'c')", "RangeError: Regular expression too complex (backtracking limit exceeded)"),
        ("var long = 'a'.repeat(200000); /^a*$/.test(long) + ',' + long.replace(/a/g, 'b').length + ',' + /(?:ab)*c/.test('ab'.repeat(50000) + 'c')", "true,200000,true"),
        ("'a\\nb\\r\\nc'.split(/\\r?\\n/).join('|') + ',' + 'A1B2'.split(/(?=[A-Z])/).join('|') + ',' + 'a, b ,c'.split(/\\s*,\\s*/).join('|')", "a|b|c,A1|B2,a|b|c"),
        ("var re = /(\\d+)/g, s = 'a1b22', out = [], m; while ((m = re.exec(s))) out.push(m[1] + ':' + re.lastIndex); out.join()", "1:2,22:5"),
        ("'aBc'.replace(/b/i, '$&$&') + 'x'.replace(/x/, '$0') + 'abc'.replace(/(?<n>b)/, '$<n>$<zz>')", "aBBc$0abc"),
        ("var m = /a(?<g>b)?/d.exec('xa'); m.indices[0].join() + '|' + m.indices[1] + '|' + m.indices.groups.g", "1,2|undefined|undefined"),
        ("Object.prototype.toString.call(/x/) + (/x/ instanceof RegExp) + typeof /x/ + RegExp.prototype.exec.call(/b/, 'abc').index", "[object RegExp]trueobject1"),
        ("/[/]/.test('/') + '' + /\\//.test('/') + /a|b/.test('b') + /^$/.test('') + /()/.exec('')[1].length", "truetruetruetrue0"),
        ("var re = /./g; re.exec = function() { return null }; re.test('a')", "false"),
        ("class R extends RegExp { [Symbol.match](s) { return 'custom:' + s } } 'x'.match(new R('x'))", "custom:x"),
        ("'x'.replace({[Symbol.replace](s, r) { return s + '>' + r }}, 'y')", "x>y"),
        ("'abc'.replace(/b/g, '$`') + '|' + 'abc'.replace(/b/g, \"$'\") + '|' + 'aaa'.lastIndexOf('a') + '|' + 'a.b'.split('.', 5).length", "aac|acc|2|2"),
        ("'The Quick Brown'.replace(/\\b\\w/g, c => c.toLowerCase()).replace(/\\s+(\\w)/g, (_, c) => c.toUpperCase())", "theQuickBrown"),
        ("'CamelCaseString'.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase() + '|' + '  a  b  '.replace(/^\\s+|\\s+$/g, '').replace(/\\s+/g, ' ')", "camel_case_string|a b"),
    ]);
}

#[test]
fn regexp_es2025() {
    check(&[
        // Pattern modifiers.
        ("[/(?i:a)b/.test('Ab'), /(?i:a)b/.test('AB'), /a(?-i:b)/i.test('Ab'), /a(?-i:b)/i.test('AB'), /(?m:^b)/.test('a\\nb'), /(?s:.)/.test('\\n')].join()", "true,false,true,false,true,true"),
        ("/(?ii:a)/", "SyntaxError: Invalid regular expression: /(?ii:a)/: Invalid regular expression modifiers"),
        // The v flag: set operations, nested classes, strings.
        ("[/[\\p{L}--[a-z]]/v.test('A'), /[\\p{L}--[a-z]]/v.test('a'), /[\\p{L}&&\\p{ASCII}]/v.test('é'), /^[\\q{abc|d}x]+$/v.test('abcxd'), /a/v.unicodeSets, /a/v.flags, /^\\p{RGI_Emoji}$/v.test('👍🏽')].join()", "true,false,false,true,true,v,true"),
        ("new RegExp('a', 'uv')", "SyntaxError: Invalid flags supplied to RegExp constructor 'uv'"),
        // Duplicate named groups in different alternatives.
        ("var re = /(?<y>\\d{4})-(?<m>\\d\\d)|(?<m>\\d\\d)\\/(?<y>\\d{4})/; JSON.stringify(['2024-05'.match(re).groups, '05/2024'.match(re).groups]) + '05/2024'.replace(re, '$<y>.$<m>')", "[{\"y\":\"2024\",\"m\":\"05\"},{\"y\":\"2024\",\"m\":\"05\"}]2024.05"),
        ("JSON.stringify(/(?<a>x)|(?<a>y)/d.exec('x').indices.groups) + /(?:(?<c>a)|(?<c>b))\\k<c>/.exec('abb')[0]", "{\"a\":[0,1]}bb"),
        ("/(?<a>x)(?<a>y)/", "SyntaxError: Invalid regular expression: /(?<a>x)(?<a>y)/: Duplicate capture group name"),
    ]);
}

#[test]
fn json() {
    check(&[
        ("JSON.stringify({a: 1, b: 'x', c: [1, null, true], d: {e: undefined, f() {}, g: Symbol()}, h: NaN, i: -0, j: new Date(0)})", "{\"a\":1,\"b\":\"x\",\"c\":[1,null,true],\"d\":{},\"h\":null,\"i\":0,\"j\":\"1970-01-01T00:00:00.000Z\"}"),
        ("JSON.stringify([undefined, function() {}, Symbol()]) + JSON.stringify(undefined) + JSON.stringify(function() {}) + JSON.stringify(null) + JSON.stringify('s') + JSON.stringify(1e21)", "[null,null,null]undefinedundefinednull\"s\"1e+21"),
        ("JSON.stringify('\"\\\\\\n\\t\\u0001\\u2028é\\ud800')", "\"\\\"\\\\\\n\\t\\u0001\u{2028}é\\ud800\""),
        ("JSON.stringify({a: [1, {b: 2}], c: {}}, null, 2)", "{\n  \"a\": [\n    1,\n    {\n      \"b\": 2\n    }\n  ],\n  \"c\": {}\n}"),
        ("JSON.stringify([1, [2]], null, '--') + JSON.stringify({a: 1}, null, 20).length + JSON.stringify([], null, 2) + JSON.stringify({}, null, 2)", "[\n--1,\n--[\n----2\n--]\n]20[]{}"),
        ("JSON.stringify({a: 1, b: 2, c: {a: 3, d: 4}}, ['a', 'c'])", "{\"a\":1,\"c\":{\"a\":3}}"),
        ("JSON.stringify({a: 1, b: 'x', c: [2]}, (k, v) => typeof v === 'number' ? v * 10 : v)", "{\"a\":10,\"b\":\"x\",\"c\":[20]}"),
        ("JSON.stringify({a: 1, b: 2}, function(k, v) { return k === 'a' ? undefined : v })", "{\"b\":2}"),
        // 15 shapes fill the serializer's shape cache; the 16th object's first
        // value is a new shape that evicts it (this panicked on microsoft.com).
        ("var xs = []; for (var i = 0; i < 15; i++) { var o = {}; o['s' + i] = i; xs.push(o) } xs.push({k0: {x: 1}, k1: 2, k2: 3, k3: {y: {z: 1}}, k4: 5}); var j = JSON.stringify(xs); j.slice(j.indexOf('{\"k0'))",
         "{\"k0\":{\"x\":1},\"k1\":2,\"k2\":3,\"k3\":{\"y\":{\"z\":1}},\"k4\":5}]"),
        ("JSON.stringify({toJSON() { return {x: 1} }}) + JSON.stringify({d: {toJSON(k) { return 'key:' + k }}}) + JSON.stringify(new Number(3)) + JSON.stringify(new String('s')) + JSON.stringify(Object(true))", "{\"x\":1}{\"d\":\"key:d\"}3\"s\"true"),
        ("var o = {}; o.self = o; JSON.stringify(o)", "TypeError: Converting circular structure to JSON"),
        ("var shared = {v: 1}; JSON.stringify({a: shared, b: shared})", "{\"a\":{\"v\":1},\"b\":{\"v\":1}}"),
        ("JSON.stringify({b: 1, a: 2, 1: 3})", "{\"1\":3,\"b\":1,\"a\":2}"),
        ("JSON.stringify(JSON.parse(' { \"a\" : [ 1 , 2.5e1 , -0.5 , true , false , null , \"s\\\\n\\\\u0041\" ] , \"b\" : { } } '))", "{\"a\":[1,25,-0.5,true,false,null,\"s\\nA\"],\"b\":{}}"),
        ("JSON.parse('1') + JSON.parse('\"x\"') + JSON.parse('null') + JSON.parse('[]').length + JSON.parse(' true ')", "1xnull0true"),
        ("JSON.parse('{\"a\":1,\"a\":2}').a + ',' + Object.keys(JSON.parse('{\"b\":1,\"a\":2,\"1\":3}')).join() + ',' + JSON.parse('{\"__proto__\":5}').__proto__", "2,1,b,a,5"),
        ("JSON.parse('[1, {\"a\": 2}]', (k, v) => typeof v === 'number' ? v + 1 : v)[1].a + JSON.stringify(JSON.parse('{\"a\":1,\"b\":2}', (k, v) => k === 'a' ? undefined : v))", "3{\"b\":2}"),
        ("JSON.parse('{\"d\":\"2020-01-01T00:00:00.000Z\"}', (k, v) => k === 'd' ? new Date(v).getUTCFullYear() : v).d", "2020"),
        ("JSON.parse('-0') === 0 && 1 / JSON.parse('-0') === -Infinity && JSON.parse('1E2') === 100", "true"),
        ("Object.prototype.toString.call(JSON) + typeof JSON.parse", "[object JSON]function"),
    ]);
    for bad in ["", "{", "[1,]", "{\"a\":1,}", "{a:1}", "'x'", "01", "1.", ".5", "+1", "[1 2]", "\"\\x41\"", "\"line\nbreak\"", "nul", "undefined", "NaN", "{\"a\" 1}", "[1]]", "\"unterminated", "\t\u{a0}1"] {
        let src = format!("try {{ JSON.parse({}) ; 'no error' }} catch (e) {{ e.name }}", serde_free_quote(bad));
        assert_eq!(common::eval(&src), "SyntaxError", "JSON.parse({bad:?})");
    }
}

/// JS string literal for arbitrary text (tests only).
fn serde_free_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[test]
fn json_round_trips() {
    run(r#"
        var samples = [
            0, -0.5, 1e21, 1e-7, 123456789.123, 5e-324, 1.7976931348623157e308, 0.1 + 0.2,
            '', 'plain', 'quo"te', 'back\\slash', 'nl\n\r\t', '\u0000\u001f', 'é😀\u2028\u2029', '\ud83d',
            true, false, null, [], {}, [[], [[]], {}], {a: {b: {c: [1, 2, {d: null}]}}},
            {'': 1, ' ': 2, 'key with "quotes"': 3, '\n': 4, '0': 5, '-1': 6},
            [1, 'two', [3, [4, [5, [6]]]], {seven: 7}]
        ];
        samples.forEach(function(v, i) {
            var once = JSON.stringify(v);
            var back = JSON.parse(once);
            assertEq(JSON.stringify(back), once, 'sample ' + i);
            var pretty = JSON.stringify(v, null, '\t');
            assertEq(JSON.stringify(JSON.parse(pretty)), once, 'pretty sample ' + i);
        });
        // Numbers survive exactly.
        [0.1, 1 / 3, 2 / 3, 1e300, 123456789012345680000, 4.35, 0.000001234, 9007199254740993].forEach(function(n) {
            assert(JSON.parse(JSON.stringify(n)) === n, 'number ' + n);
            assert(Number(String(n)) === n, 'String/Number ' + n);
            assert(parseFloat(n.toString()) === n, 'parseFloat ' + n);
        });
        // Deep but reasonable nesting.
        var deep = 1; for (var i = 0; i < 200; i++) deep = [deep];
        assertEq(JSON.parse(JSON.stringify(deep)).length, 1);
        // Large array.
        var big = []; for (var i = 0; i < 5000; i++) big.push({i: i, s: 'v' + i});
        assertEq(JSON.parse(JSON.stringify(big))[4999].s, 'v4999');
    "#);
}

#[test]
fn math_and_number_objects() {
    check(&[
        ("[Math.floor(-1.5), Math.ceil(-1.5), Math.abs(-3), Math.pow(2, 10), Math.sqrt(16), Math.max(1, 3, 2), Math.min(), Math.max(1, NaN), Math.atan2(1, 1) * 4 === Math.PI, Math.log2(8), Math.log10(1000), Math.expm1(0), Math.sinh(0), Math.E > 2.718].join()", "-2,-1,3,1024,4,3,Infinity,NaN,true,3,3,0,0,true"),
        ("var r = Math.random(); r >= 0 && r < 1 && Math.random() !== Math.random()", "true"),
        ("Object.is(Math.round(-0.4), -0) + ',' + Object.is(Math.max(-0, 0), 0) + ',' + Object.is(Math.min(0, -0), -0) + ',' + (2 ** -1074) + ',' + Math.pow(NaN, 0) + ',' + (1 ** Infinity)", "true,true,true,5e-324,1,NaN"),
        ("typeof new Number(5) + (new Number(5) + 1) + new Number(5).toFixed(1) + (5).constructor.name + Number.prototype.valueOf.call(7)", "object65.0Number7"),
        ("Number.prototype.toString.call('x')", "TypeError: Number.prototype.toString requires that 'this' be a Number"),
        ("(25).toString(36) + (0.1).toString(3).slice(0, 6) + (-7).toString(2) + (1e21).toString(7).length + (255.5).toString(16)", "p0.0022-11125ff.8"),
        ("(1.5).toString(1)", "RangeError: toString() radix must be between 2 and 36"),
        ("[isNaN('x'), isNaN('1'), isFinite('1'), isFinite(Infinity), Number.isNaN('x'), Number.isFinite('1'), Number.parseFloat === parseFloat].join()", "true,false,true,false,false,false,true"),
        ("[parseInt('  -42abc'), parseInt('0x'), parseInt('1e3'), parseInt('z', 36), parseInt('12', 3), parseInt(null), parseInt('9007199254740993'), parseInt(0.0000005), parseInt('-0') === 0].join()", "-42,NaN,1,35,5,NaN,9007199254740992,5,true"),
        ("[typeof Boolean(1), new Boolean(false) ? 'truthy' : 'falsy', Boolean('false'), Boolean(''), true.toString(), Object(false).valueOf()].join()", "boolean,truthy,true,false,true,false"),
        ("(1234567.891).toLocaleString() + '|' + (0.5).toLocaleString() + '|' + (-1000).toLocaleString()", "1,234,567.891|0.5|-1,000"),
        ("Number.MIN_VALUE + ',' + Number.EPSILON + ',' + Number.MAX_VALUE + ',' + (Number.MAX_VALUE * 2) + ',' + -Number.MIN_VALUE / 2", "5e-324,2.220446049250313e-16,1.7976931348623157e+308,Infinity,0"),
        ("0.1 + 0.7 + ',' + 1.1 * 3 + ',' + 4.35 * 100 + ',' + 1e16 + 1 + ',' + 123e-20 + ',' + 0.000001 + ',' + 1e-7 + ',' + 1e21 + ',' + 1e20", "0.7999999999999999,3.3000000000000003,434.99999999999994,100000000000000001,1.23e-18,0.000001,1e-7,1e+21,100000000000000000000"),
        ("[5 % 3, -5 % 3, 5 % -3, 5.5 % 2, 5 % 0, Infinity % 2, 2 % Infinity, -0 % 1].map(x => Object.is(x, -0) ? '-0' : x).join()", "2,-2,2,1.5,NaN,NaN,2,-0"),
        ("[1 / 0, -1 / 0, 0 / 0, 2 ** 53 + 1, 0.1 * 0.1, 1e308 * 10, 5e-324 / 2].join()", "Infinity,-Infinity,NaN,9007199254740992,0.010000000000000002,Infinity,0"),
        ("[1 << 32, 1 << 31, 2 ** 32 >> 0, 2 ** 32 >>> 0, 2 ** 31 | 0, -(2 ** 31) | 0, 1.9 | 0, -1.9 | 0, NaN | 0, '12' | 0, 5 & 3, 5 | 3, 5 ^ 3, ~~-5.7].join()", "1,-2147483648,0,0,-2147483648,-2147483648,1,-1,0,12,1,7,6,-5"),
    ]);
}

#[test]
fn dates() {
    check(&[
        ("new Date(0).toISOString() + '|' + new Date(1e12).toISOString() + '|' + new Date(-1).toISOString() + '|' + new Date(2020, 1, 29, 12, 30, 45, 678).toISOString()", "1970-01-01T00:00:00.000Z|2001-09-09T01:46:40.000Z|1969-12-31T23:59:59.999Z|2020-02-29T12:30:45.678Z"),
        ("Date.UTC(2000, 0, 1) + ',' + Date.UTC(1970, 0, 1, 0, 0, 1) + ',' + Date.UTC(99, 11, 31) + ',' + Date.UTC(2020) + ',' + new Date(2020, 0).getTime()", "946684800000,1000,946598400000,1577836800000,1577836800000"),
        ("[Date.parse('2020-02-29T12:00:00Z'), Date.parse('2020-02-29'), Date.parse('2020-02-29T12:00:00+02:00'), Date.parse('2020-02-29T12:00:00.5Z'), Date.parse('2020'), Date.parse('2020-02')].join()", "1582977600000,1582934400000,1582970400000,1582977600500,1577836800000,1580515200000"),
        ("[Date.parse('Thu, 01 Jan 1970 00:00:01 GMT'), Date.parse('Jan 2, 1970'), Date.parse('2 January 1970 00:00:00 UTC'), Date.parse('1970/01/02'), Date.parse('01/02/1970'), Date.parse('Fri Jan 02 1970 01:00:00 GMT+0100 (CET)'), Date.parse('January 2, 1970 12:00 AM')].join()", "1000,86400000,86400000,86400000,86400000,86400000,86400000"),
        ("[Date.parse('nope'), Date.parse('2020-13-01'), Date.parse('2020-02-30T25:00:00Z'), Date.parse('')].join() + new Date('x').getTime() + String(new Date(NaN))", "NaN,NaN,NaN,NaNNaNInvalid Date"),
        ("new Date(NaN).toISOString()", "RangeError: Invalid time value"),
        ("var d = new Date(Date.UTC(2021, 11, 31, 23, 59, 58, 7)); [d.getFullYear(), d.getMonth(), d.getDate(), d.getDay(), d.getHours(), d.getMinutes(), d.getSeconds(), d.getMilliseconds(), d.getUTCDay(), d.getTimezoneOffset(), d.getYear()].join()", "2021,11,31,5,23,59,58,7,5,0,121"),
        ("var d = new Date(Date.UTC(2021, 0, 31)); d.setMonth(1); var a = d.toISOString().slice(0, 10); d.setDate(0); var b = d.toISOString().slice(0, 10); d.setFullYear(2024, 1, 29); d.setHours(25, 61, 61, 1001); a + '|' + b + '|' + d.toISOString()", "2021-03-03|2021-02-28|2024-03-01T02:02:02.001Z"),
        ("var d = new Date(0); d.setTime(86400000 * 365.25 * 30); d.setUTCMinutes(90); d.getUTCHours() + ':' + d.getUTCMinutes() + '|' + d.setMilliseconds(NaN) + '|' + d.getTime()", "13:30|NaN|NaN"),
        ("var d = new Date(Date.UTC(2022, 2, 1, 10, 5, 9)); [String(d), d.toDateString(), d.toTimeString(), d.toUTCString(), d.toLocaleDateString(), d.toLocaleTimeString(), d.toLocaleString(), JSON.stringify(d), d.toJSON()].join('|')", "Tue Mar 01 2022 10:05:09 GMT+0000 (Coordinated Universal Time)|Tue Mar 01 2022|10:05:09 GMT+0000 (Coordinated Universal Time)|Tue, 01 Mar 2022 10:05:09 GMT|3/1/2022|10:05:09 AM|3/1/2022, 10:05:09 AM|\"2022-03-01T10:05:09.000Z\"|2022-03-01T10:05:09.000Z"),
        ("var a = new Date(1000), b = new Date(3000); (b - a) + ',' + (a < b) + ',' + (+a) + ',' + (a + 1).slice(0, 3) + ',' + (a == a) + ',' + (new Date(a) == a) + ',' + (new Date(a).getTime() === a.getTime()) + ',' + a.valueOf()", "2000,true,1000,Thu,true,false,true,1000"),
        ("typeof Date.now() + (Date.now() > 1.6e12) + (new Date() - new Date() <= 0) + typeof Date() + Object.prototype.toString.call(new Date())", "numbertruetruestring[object Date]"),
        ("new Date(2020, 0, 1, 0, 0, 0).getTime() === new Date('2020-01-01T00:00:00').getTime() && new Date(8.64e15).getTime() === 8.64e15 && isNaN(new Date(8.64e15 + 1))", "true"),
        ("new Date(-1, 0).getFullYear() + ',' + new Date(0, 0).getFullYear() + ',' + new Date(99, 0).getFullYear() + ',' + new Date(100, 0).getFullYear() + ',' + new Date(Date.UTC(-271821, 3, 20)).toISOString() + ',' + new Date(Date.UTC(10000, 0)).toISOString()", "-1,1900,1999,100,-271821-04-20T00:00:00.000Z,+010000-01-01T00:00:00.000Z"),
        ("Date.prototype.getTime.call({})", "TypeError: this is not a Date object."),
        ("var d = new Date(Date.UTC(2000, 1, 29)); d.setUTCFullYear(2001); d.toISOString().slice(0, 10) + '|' + new Date(Date.UTC(1900, 1, 29)).getUTCMonth() + '|' + new Date(Date.UTC(2000, 11, 31)).getUTCDay() + '|' + new Date(Date.UTC(1969, 11, 31)).getUTCDay()", "2001-03-01|2|0|3"),
    ]);
}

#[test]
fn map_set_weak() {
    check(&[
        ("var m = new Map([[1, 'a'], ['1', 'b']]); m.set(NaN, 'n').set(-0, 'z'); [m.size, m.get(1), m.get('1'), m.get(NaN), m.get(0), m.has(2), m.delete(1), m.size, [...m.keys()].length].join()", "4,a,b,n,z,false,true,3,3"),
        ("var m = new Map(); var k = {}; m.set(k, 1); m.set({}, 2); m.get(k) + ',' + m.get({}) + ',' + m.size", "1,undefined,2"),
        ("var m = new Map([['b', 1], ['a', 2]]); m.set('b', 3); m.delete('a'); m.set('a', 4); [...m].join(';') + '|' + [...m.entries()].length + '|' + [...m.values()].join()", "b,3;a,4|2|3,4"),
        ("var m = new Map([[1, 1], [2, 2], [3, 3]]); var seen = []; m.forEach((v, k, mm) => { seen.push(k); if (k == 1) { m.delete(2); m.set(4, 4) } }); seen.join()", "1,3,4"),
        ("var m = new Map([[1, 1]]); var it = m.keys(); m.set(2, 2); m.clear(); m.set(3, 3); JSON.stringify(it.next())", "{\"value\":3,\"done\":false}"),
        // Deleting most entries compacts the tombstones; open iterators and
        // forEach continue at the entry they would have reached anyway.
        ("var m = new Map(); for (var i = 0; i < 100; i++) m.set(i, i); var it = m.keys(), it2 = m.values(); for (var i = 0; i < 10; i++) it.next(); for (var i = 0; i < 90; i++) if (i != 50) m.delete(i); m.set('new', 'n'); [...it].join() + '|' + [...it2].join()", "50,90,91,92,93,94,95,96,97,98,99,new|50,90,91,92,93,94,95,96,97,98,99,n"),
        ("var s = new Set(); for (var i = 0; i < 50; i++) s.add(i); var seen = []; s.forEach(v => { seen.push(v); if (v == 5) for (var j = 0; j < 45; j++) s.delete(j); if (v < 3) s.add(100 + v) }); seen.join()", "0,1,2,3,4,5,45,46,47,48,49,100,101,102"),
        ("var s = new Set(); for (var i = 0; i < 40; i++) s.add(i); var calls = 0; var other = {size: 100, has(v) { calls++; if (v == 1) for (var j = 2; j < 38; j++) s.delete(j); return v % 2 == 1 }, keys() { return [][Symbol.iterator]() }}; s.intersection(other).size + ',' + [...s.intersection(other)].join() + ',' + calls", "2,1,39,8"),
        // LRU: evict the oldest via keys().next() on every insert.
        ("var m = new Map(); for (var i = 0; i < 20000; i++) { m.set(i, i); if (m.size > 10) m.delete(m.keys().next().value) } [...m.keys()].join()", "19990,19991,19992,19993,19994,19995,19996,19997,19998,19999"),
        ("var s = new Set([3, 1, 3, 2, 1]); s.add(1).add(5); [s.size, [...s].join(''), s.has(3), s.delete(3), s.has(3), [...s.entries()][0].join(), s.keys === s.values].join()", "4,3125,true,true,false,1,1,true"),
        ("var s = new Set('hello'); [...s].join('') + s.size", "helo4"),
        ("var s = new Set([NaN, NaN, 0, -0, '0']); s.size", "3"),
        ("var out = []; new Set([1, 2]).forEach(function(v, k, set) { out.push(v === k, set.size, this.t) }, {t: 'T'}); out.join()", "true,2,T,true,2,T"),
        ("var wm = new WeakMap(); var k = {}; wm.set(k, 'v'); [wm.get(k), wm.has(k), wm.has({}), wm.delete(k), wm.has(k)].join()", "v,true,false,true,false"),
        ("new WeakMap().set(1, 1)", "TypeError: Invalid value used as weak map key"),
        ("var ws = new WeakSet(); var o = {}; ws.add(o); ws.has(o) + ',' + ws.has({}) + ',' + typeof new WeakRef(o).deref()", "true,false,object"),
        ("Map()", "TypeError: Constructor requires 'new'"),
        ("new Map([1])", "TypeError: Iterator value is not an entry object"),
        ("Map.prototype.get.call(new Set(), 1)", "TypeError: Method called on incompatible receiver"),
        ("Object.prototype.toString.call(new Map()) + Object.prototype.toString.call(new Set()) + new Map()[Symbol.iterator].name + new Set()[Symbol.iterator].name + Object.prototype.toString.call(new Map().keys())", "[object Map][object Set]entriesvalues[object Map Iterator]"),
        ("var m = new Map(); for (var i = 0; i < 5000; i++) m.set('k' + i, i); for (var i = 0; i < 5000; i += 2) m.delete('k' + i); m.size + ',' + m.get('k4999') + ',' + [...m.keys()][0]", "2500,4999,k1"),
        ("class Tally extends Map { inc(k) { this.set(k, (this.get(k) || 0) + 1); return this } } var t = new Tally().inc('a').inc('a'); t.get('a') + ',' + (t instanceof Map) + ',' + t.size", "2,true,1"),
        ("JSON.stringify(Object.fromEntries(Map.groupBy([1, 2, 3, 4], x => x % 2 ? 'odd' : 'even'))) + JSON.stringify(Object.groupBy([1, 2, 3], x => x > 1 ? 'big' : 'small'))", "{\"odd\":[1,3],\"even\":[2,4]}{\"small\":[1],\"big\":[2,3]}"),
    ]);
}

#[test]
fn iterator_helpers() {
    check(&[
        ("[1, 2, 3, 4].values().map((x, i) => x * 10 + i).filter(x => x > 15).toArray().join()", "21,32,43"),
        ("function* nat() { var i = 0; while (true) yield i++ } nat().drop(2).take(3).toArray().join() + '|' + nat().take(0).toArray().length", "2,3,4|0"),
        ("['a b', 'c'].values().flatMap(s => s.split(' ')).toArray().join()", "a,b,c"),
        ("[...[1, 2].values().flatMap(x => 'ab')]", "TypeError: Value is not an iterator or iterable"),
        ("[1, 2, 3].values().reduce((a, b) => a + b) + ',' + [1, 2].values().reduce((a, b) => a + b, 10) + ',' + [1, 2, 3].values().some(x => x == 2) + ',' + [1, 2].values().every(x => x < 2) + ',' + [5, 6].values().find(x => x > 5)", "6,13,true,false,6"),
        ("[].values().reduce((a, b) => a)", "TypeError: Reduce of empty iterator with no initial value"),
        ("var seen = []; new Set(['x', 'y']).values().forEach((v, i) => seen.push(v + i)); seen.join()", "x0,y1"),
        // Laziness, closing and the counter.
        ("var log = []; function* g() { try { log.push('y1'); yield 1; log.push('y2'); yield 2 } finally { log.push('fin') } } var it = g().map(x => { log.push('m' + x); return x }); log.push('made'); it.next(); it.return(); log.join()", "made,y1,m1,fin"),
        ("var closed = 0; function* g() { try { yield 1; yield 2 } finally { closed++ } } g().some(x => x == 1) + ',' + g().find(x => x == 9) + ',' + closed", "true,undefined,2"),
        ("var closed = 0; function* g() { try { yield 1 } finally { closed++ } } try { g().map(() => { throw new Error('boom') }).next() } catch (e) { closed + e.message }", "1boom"),
        ("var closed = false; var it = {next() { return {done: false} }, return() { closed = true; return {} }, __proto__: Iterator.prototype}; try { it.map(1) } catch (e) { e.name + closed }", "TypeErrortrue"),
        ("[1].values().take(-1)", "RangeError: -1 must be positive"),
        ("[1].values().drop(NaN)", "RangeError: NaN must be positive"),
        ("var it = [1, 2].values().map(x => it.next()); it.next()", "TypeError: Generator is already running"),
        // Iterator.from and the Iterator constructor.
        ("var plain = {i: 0, next() { return {value: this.i++, done: this.i > 3} }}; var w = Iterator.from(plain); [w instanceof Iterator, w.map(x => x * 2).toArray().join(), Iterator.from('ab').toArray().join(), Iterator.from([1].values()) instanceof Iterator].join()", "true,0,2,4,a,b,true"),
        ("var it = [1].values(); Iterator.from(it) === it", "true"),
        ("Iterator.from({next() {}, return() { return {done: true, value: 'r'} }}).return().value", "r"),
        ("new Iterator()", "TypeError: Iterator is an abstract class and cannot be constructed directly"),
        ("class Count extends Iterator { constructor() { super(); this.n = 0 } next() { return {value: this.n, done: this.n++ > 2} } } new Count().map(x => x + 1).toArray().join() + ',' + (new Count() instanceof Iterator)", "1,2,3,true"),
        ("[typeof Iterator, Iterator.prototype === Object.getPrototypeOf(Object.getPrototypeOf([].values())), Iterator.prototype.constructor === Iterator, Iterator.prototype[Symbol.toStringTag], Object.prototype.toString.call([].values().map(x => x))].join()", "function,true,true,Iterator,[object Iterator Helper]"),
        ("var o = Object.create(Iterator.prototype); o[Symbol.toStringTag] = 'Mine'; String(o) + Iterator.prototype[Symbol.toStringTag]", "[object Mine]Iterator"),
    ]);
}

#[test]
fn bigint() {
    check(&[
        ("[2n ** 64n, -7n / 2n, -7n % 3n, 5n & 3n, -5n ^ 3n, ~5n, -8n >> 1n, 1n << 70n, 12345678901234567890n * 98765432109876543210n].join()", "18446744073709551616,-3,-1,1,-8,-6,-4,1180591620717411303424,1219326311370217952237463801111263526900"),
        ("[typeof 1n, typeof Object(1n), 0x1fn, 0o7n, 0b11n, 1_000n, String(-12n), `${3n}`, (255n).toString(16), (-255n).toString(2)].join()", "bigint,object,31,7,3,1000,-12,3,ff,-11111111"),
        ("[10n > 5, 2n == 2, 2n == '2', 2n === 2, 1n < 1.5, 2n > 1.5, 1n < '2', 0n == '', !!0n, !!1n, Object.is(0n, -0n), 1n == 1n].join()", "true,true,true,false,true,true,true,true,false,true,true,true"),
        ("[BigInt(42), BigInt('0x1f'), BigInt('  -12  '), BigInt(true), BigInt(1e21), BigInt(Number.MAX_SAFE_INTEGER) + 2n, Number(2n ** 53n + 1n)].join()", "42,31,-12,1,1000000000000000000000,9007199254740993,9007199254740992"),
        ("[BigInt.asUintN(64, -1n), BigInt.asIntN(64, 2n ** 63n), BigInt.asIntN(8, 255n), BigInt.asUintN(8, 257n), BigInt.asIntN(200, -5n)].join()", "18446744073709551615,-9223372036854775808,-1,1,-5"),
        ("var x = 1n; x++; x += 2n; x *= 3n; x--; x **= 2n; [x, -x, (2n ** 1000n).toString().length, (10n ** 30n / 7n)].join()", "121,-121,302,142857142857142857142857142857"),
        ("1n + 1", "TypeError: Cannot mix BigInt and other types, use explicit conversions"),
        ("+1n", "TypeError: Cannot convert a BigInt value to a number"),
        ("1n / 0n", "RangeError: Division by zero"),
        ("2n ** -1n", "RangeError: Exponent must be non-negative"),
        ("1n >>> 0n", "TypeError: BigInts have no unsigned right shift, use >> instead"),
        ("BigInt(1.5)", "RangeError: The number 1.5 cannot be converted to a BigInt because it is not an integer"),
        ("BigInt('1.5')", "SyntaxError: Cannot convert 1.5 to a BigInt"),
        ("new BigInt(1)", "TypeError: BigInt is not a constructor"),
        ("JSON.stringify({a: 1n})", "TypeError: Do not know how to serialize a BigInt"),
        ("BigInt.prototype.toJSON = function() { return this.toString() + '!' }; JSON.stringify({a: 1n})", "{\"a\":\"1!\"}"),
        ("1.5n", "SyntaxError: Invalid BigInt literal"),
        ("[new Map([[1n, 'a']]).get(1n), new Set([1n, 1n, 2n]).size, [1n, 2n].includes(2n), ({1n: 'k'})[1], Object.prototype.toString.call(1n), (1234567n).toLocaleString(), [3n, 1n, 2n].sort().join('')].join()", "a,2,true,k,[object BigInt],1,234,567,123"),
        ("var o = {valueOf() { return 3n }}; o * 2n + BigInt(o)", "9"),
        // BigInt64Array, BigUint64Array and the DataView accessors.
        ("var a = new BigInt64Array([1n, -2n]); a[0] = 2n ** 63n; var u = new BigUint64Array(2); u[0] = -1n; u.fill(5n, 1); [a.join(), u.join(), a.byteLength, BigInt64Array.BYTES_PER_ELEMENT].join('|')", "-9223372036854775808,-2|18446744073709551615,5|16|8"),
        ("new BigInt64Array([1])", "TypeError: Cannot convert 1 to a BigInt"),
        ("var d = new DataView(new ArrayBuffer(8)); d.setBigUint64(0, 0x0102030405060708n); [d.getBigUint64(0), d.getUint8(0), d.getBigInt64(0, true)].join()", "72623859790382856,1,578437695752307201"),
    ]);
}

#[test]
fn typed_array_change_by_copy() {
    check(&[
        ("var a = new Int8Array([3, 1, 2]); [a.toReversed().join(), a.toSorted().join(), a.toSorted((x, y) => y - x).join(), a.with(0, 9).join(), a.with(-1, 300).join(), a.join()].join('|')", "2,1,3|1,2,3|3,2,1|9,1,2|3,1,44|3,1,2"),
        ("var f = new Float64Array([2, NaN, -1]).toSorted(); Object.prototype.toString.call(f) + f.join()", "[object Float64Array]-1,2,NaN"),
        ("new BigInt64Array([2n, -3n]).toSorted().join() + '|' + new BigInt64Array([1n]).with(0, 5n).join()", "-3,2|5"),
        ("new Uint8Array(2).with(2, 1)", "RangeError: Invalid typed array index"),
        ("new Uint8Array(2).toSorted(1)", "TypeError: The comparison function must be either a function or undefined"),
        ("new BigInt64Array(1).with(0, 1)", "TypeError: Cannot convert 1 to a BigInt"),
    ]);
}

#[test]
fn es2025_statics() {
    // Settlement order is not part of the test: sort the log.
    let sorted = |s: String| {
        let mut v: Vec<String> = s.split(',').map(String::from).collect();
        v.sort();
        v.join(",")
    };
    assert_eq!(
        sorted(eval_log(
            "Array.fromAsync([Promise.resolve(1), 2]).then(v => log.push('a:' + v.join('+')));
             Array.fromAsync({length: 2, 0: 'x', 1: Promise.resolve('y')}, (v, i) => v + i).then(v => log.push('b:' + v.join('+')));
             async function* g() { yield 1; yield 2 }
             Array.fromAsync(g(), async x => x * 10).then(v => log.push('c:' + v.join('+')));
             class MyArr { } Array.fromAsync.call(MyArr, [1]).then(v => log.push('d:' + (v instanceof MyArr) + v.length + v[0]));
             Array.fromAsync(null).catch(e => log.push('e:' + e.name));
             Array.fromAsync([1], 5).catch(e => log.push('f:' + e.name));
             Promise.try(() => 7).then(v => log.push('t1:' + v));
             Promise.try(() => { throw 8 }).catch(v => log.push('t2:' + v));
             Promise.try((a, b) => a + b, 1, 2).then(v => log.push('t3:' + v));"
        )),
        "a:1+2,b:x0+y1,c:10+20,d:true11,e:TypeError,f:TypeError,t1:7,t2:8,t3:3"
    );
    check(&[
        ("[Array.fromAsync.length, Array.fromAsync.name, typeof Promise.try, Promise.try.length].join()", "1,fromAsync,function,1"),
        ("[Error.isError(new TypeError()), Error.isError(new AggregateError([])), Error.isError({}), Error.isError(Object.create(Error.prototype)), Error.isError(new Proxy(new Error(), {}))].join()", "true,true,false,false,false"),
        ("[RegExp.escape('foo.bar'), RegExp.escape('a-b c'), RegExp.escape('(x)*'), RegExp.escape('1+1=2'), RegExp.escape('\\u2028\\ud800')].join(' ')", "\\x66oo\\.bar \\x61\\x2db\\x20c \\(x\\)\\* \\x31\\+1\\x3d2 \\u2028\\ud800"),
        ("new RegExp(RegExp.escape('[a].b?')).test('x[a].b?y')", "true"),
        ("RegExp.escape(1)", "TypeError: RegExp.escape requires a string"),
        ("var fr = new FinalizationRegistry(() => {}); var tok = {}; fr.register({}, 'held', tok); [fr.unregister(tok), fr.unregister(tok), fr.register({}, 1), Object.prototype.toString.call(fr)].join()", "true,false,,[object FinalizationRegistry]"),
        ("new FinalizationRegistry(() => {}).register(1, 2)", "TypeError: FinalizationRegistry.prototype.register: invalid target"),
        ("FinalizationRegistry.prototype.register.call(new WeakMap(), {}, 1)", "TypeError: Method called on incompatible receiver"),
    ]);
}

#[test]
fn set_methods() {
    check(&[
        ("var a = new Set([1, 2, 3]), b = new Set([3, 4]); [[...a.union(b)], [...a.intersection(b)], [...a.difference(b)], [...a.symmetricDifference(b)]].join('|')", "1,2,3,4|3|1,2|1,2,4"),
        ("var a = new Set([1, 2]); [a.isSubsetOf(new Set([1, 2, 3])), a.isSubsetOf(new Set([1])), a.isSupersetOf(new Set([2])), a.isSupersetOf(new Set([5])), a.isDisjointFrom(new Set([3])), a.isDisjointFrom(new Set([2, 9]))].join()", "true,false,true,false,true,false"),
        // Set-like arguments: Maps (keys) and plain records with size/has/keys.
        ("[...new Set([1, 2]).union(new Map([[5, 'x']]))].join() + '|' + [...new Set([1, 2, 3]).intersection({size: 1, has: x => x == 2, keys: () => [2].values()})].join()", "1,2,5|2"),
        // The larger side is iterated through keys(), the smaller through has().
        ("var calls = []; var big = {size: 10, has(x) { calls.push('has' + x); return x == 1 }, keys() { calls.push('keys'); return [1].values() }}; [...new Set([1, 2]).intersection(big)].join() + '|' + calls.join()", "1|has1,has2"),
        ("var calls = []; var small = {size: 1, has(x) { calls.push('has'); return true }, keys() { calls.push('keys'); return [2].values() }}; [...new Set([1, 2, 3]).intersection(small)].join() + '|' + calls.join()", "2|keys"),
        ("[...new Set([0]).union(new Set([-0]))].length + ',' + Object.is([...new Set().union(new Set([-0]))][0], 0)", "1,true"),
        ("new Set([1]).union([1, 2])", "TypeError: The 'size' property of a set-like object must be a number"),
        ("new Set([1]).union({size: -1, has() {}, keys() {}})", "RangeError: The 'size' property of a set-like object must not be negative"),
        ("new Set().isSubsetOf({size: 0, has: 1, keys() {}})", "TypeError: The 'has' property of a set-like object must be a function"),
        ("var closed = false; var it = {next() { return {value: 9, done: false} }, return() { closed = true; return {} }}; new Set([1, 2]).isSupersetOf({size: 1, has() {}, keys() { return it }}) + ',' + closed", "false,true"),
        ("class S extends Set {} new S([1]).union(new Set()) instanceof S", "false"),
        ("Set.prototype.union.length + Set.prototype.isDisjointFrom.name", "1isDisjointFrom"),
    ]);
}

#[test]
fn reflect_proxy_symbols() {
    check(&[
        ("Reflect.ownKeys({b: 1, 1: 1, [Symbol.iterator]: 1, a: 1}).map(String).join()", "1,b,a,Symbol(Symbol.iterator)"),
        ("[Reflect.has({a: 1}, 'a'), Reflect.get({get x() { return this.v }}, 'x', {v: 5}), Reflect.set({}, 'a', 1), Reflect.defineProperty(Object.freeze({}), 'a', {value: 1}), Reflect.getPrototypeOf([]) === Array.prototype, Reflect.apply(Math.max, null, [1, 2]), Reflect.construct(Date, [0]).getTime(), Reflect.deleteProperty({a: 1}, 'a'), Reflect.isExtensible(Object.preventExtensions({}))].join()", "true,5,true,false,true,2,0,true,false"),
        ("function A() { this.nt = new.target } function B() {} Reflect.construct(A, [], B).nt === B && Reflect.construct(A, [], B) instanceof B", "true"),
        ("var log2 = []; var p = new Proxy({a: 1}, { get(t, k, r) { log2.push('get ' + String(k)); return k in t ? t[k] : 'default' }, has(t, k) { return k === 'virtual' || k in t }, set(t, k, v) { t[k] = v * 2; return true }, deleteProperty(t, k) { log2.push('del ' + k); return delete t[k] }, ownKeys(t) { return ['a', 'z'] }, getOwnPropertyDescriptor(t, k) { return {value: t[k], enumerable: true, configurable: true} } }); p.b = 5; [p.a, p.missing, 'virtual' in p, p.b, delete p.a, Object.keys(p).join('+'), log2.join(';')].join()", "1,default,true,10,true,a+z,get a;get missing;get b;del a"),
        ("var f = new Proxy(function(a, b) { return a + b }, { apply(t, thisArg, args) { return t(...args) * 10 }, construct(t, args) { return {made: args[0]} } }); f(1, 2) + ',' + new f(7).made + ',' + typeof f", "30,7,function"),
        ("var p = new Proxy([1, 2, 3], {}); Array.isArray(p) + ',' + p.length + ',' + p.map(x => x * 2).join() + ',' + JSON.stringify(p)", "true,3,2,4,6,[1,2,3]"),
        ("var r = Proxy.revocable({}, {}); r.revoke(); try { r.proxy.x } catch (e) { e.name }", "TypeError"),
        // Trap-less proxies forward natively: a huge chain throws RangeError
        // instead of overflowing the Rust stack; a short chain still works.
        ("var p = {x: 1}, f = function() { return 2 }, h = {}, q = {}; for (var i = 0; i < 100000; i++) { p = new Proxy(p, {}); f = new Proxy(f, {}); h = new Proxy({}, h); q = Object.create(new Proxy(q, {})) } var r = []; for (var g of [() => p.x, () => { p.y = 1 }, () => 'x' in p, () => delete p.x, () => Object.keys(p), () => Object.getPrototypeOf(p), () => Object.isExtensible(p), () => f(), () => new f(), () => h.x, () => new Proxy({}, h).x, () => q.x]) { try { g(); r.push('ok') } catch (e) { r.push(e instanceof RangeError) } } r.join()", "true,true,true,true,true,true,true,true,true,true,true,true"),
        ("var p = {x: 1}, f = function() { return 2 }; for (var i = 0; i < 50; i++) { p = new Proxy(p, {}); f = new Proxy(f, {}) } p.y = 3; [p.x, p.y, 'x' in p, Object.keys(p).join(), f(), typeof new f()].join()", "1,3,true,x,y,2,object"),
        ("var target = {}; var p = new Proxy(target, {}); p.x = 1; target.x + ',' + (p instanceof Object) + ',' + Object.getPrototypeOf(p) === Object.prototype + ''", "false"),
        ("var o = {[Symbol.toPrimitive]: () => 7, [Symbol.toStringTag]: 'T'}; var cls = {[Symbol.hasInstance](v) { return v === 1 }}; (o * 2) + String(o) + (1 instanceof cls) + (2 instanceof cls) + Object.prototype.toString.call(o)", "147truefalse[object T]"),
        ("var it = {[Symbol.iterator]: function*() { yield 1; yield 2 }}; var ai = Symbol.asyncIterator.toString(); [...it].join() + ai + Symbol.iterator.description + typeof Symbol.species", "1,2Symbol(Symbol.asyncIterator)Symbol.iteratorsymbol"),
        ("new Symbol()", "TypeError: Symbol is not a constructor"),
        ("var s = Symbol('x'); var o = {[s]: 1, y: 2}; JSON.stringify(o) + Object.keys(o).length + (s in o) + Object(s).toString() + (typeof Object(s))", "{\"y\":2}1trueSymbol(x)object"),
        ("var u8 = new Uint8Array([1, 2, 300]); var f = new Float64Array(2); f[0] = 1.5; var dv = new DataView(new ArrayBuffer(4)); dv.setUint16(0, 0x1234); [u8.length, u8[2], u8.byteLength, f[0], f[1], dv.getUint8(0), dv.getUint16(0, true), new Uint8Array(u8.buffer, 1).length, [...u8].join('-'), u8.subarray(1).length, Object.prototype.toString.call(u8), new Int16Array([70000])[0], new Uint8ClampedArray([300, -5, 1.5])[0]].join()", "3,44,3,1.5,0,18,13330,2,1-2-44,2,[object Uint8Array],4464,255"),
    ]);
}

#[test]
fn global_object_and_misc() {
    check(&[
        ("[typeof globalThis, globalThis === this, typeof console.log, typeof Intl, typeof setTimeout, typeof escape, Object.keys(globalThis).includes('Array')].join()", "object,true,function,undefined,undefined,function,false"),
        ("var names = ['Object', 'Function', 'Array', 'String', 'Number', 'Boolean', 'Symbol', 'Math', 'JSON', 'Date', 'RegExp', 'Map', 'Set', 'WeakMap', 'WeakSet', 'Promise', 'Error', 'TypeError', 'RangeError', 'SyntaxError', 'ReferenceError', 'EvalError', 'URIError', 'Reflect', 'Proxy', 'ArrayBuffer', 'Uint8Array', 'parseInt', 'parseFloat', 'isNaN', 'isFinite', 'encodeURIComponent', 'decodeURIComponent', 'encodeURI', 'decodeURI', 'eval', 'globalThis', 'console', 'NaN', 'Infinity', 'undefined']; names.filter(n => !(n in globalThis)).join()", ""),
        ("undefined = 1; NaN = 2; Infinity = 3; [undefined, NaN, Infinity].join()", ",NaN,Infinity"),
        ("console.log('a', 1, {b: [1, 2]}, null, undefined, () => {}); console.warn('w'); console.error(new Error('e')); typeof console.info + typeof console.debug", "functionfunction"),
        ("Function.prototype.call.call(function() { return this.v }, {v: 9}) + Function.prototype.apply.call(Math.max, null, [1, 5])", "14"),
        ("var f = Function.prototype.call.bind(Array.prototype.slice); f([1, 2, 3], 1).join()", "2,3"),
        ("Object.getOwnPropertyNames(function f(a, b) {}).sort().join() + '|' + (function(a, b = 1, c) {}).length + '|' + (() => {}).hasOwnProperty('prototype') + '|' + typeof (function() {}).prototype", "length,name,prototype|1|false|object"),
        ("typeof Object.getPrototypeOf(async function() {}) + Object.getPrototypeOf(Object.prototype) + Object.getPrototypeOf(Function.prototype) === Object.prototype", "false"),
        ("var desc = Object.getOwnPropertyDescriptor(globalThis, 'Array'); [desc.writable, desc.enumerable, desc.configurable].join() + '|' + Object.getOwnPropertyDescriptor(globalThis, 'NaN').writable", "true,false,true|false"),
    ]);
}

#[test]
fn math_sum_precise_and_f16round() {
    check(&[
        ("[Math.sumPrecise([1e20, 0.1, -1e20]), Math.sumPrecise([0.1, 0.2]), Math.sumPrecise([2 ** 53, 1, 1e-300]), Math.sumPrecise([5e-324, 5e-324])].join()", "0.1,0.30000000000000004,9007199254740994,1e-323"),
        ("[Math.sumPrecise([]), Math.sumPrecise([-0, -0]), Math.sumPrecise([-0, 0]), Math.sumPrecise([1, -1])].map(show).join()", "-0,-0,0,0"),
        ("[Math.sumPrecise([1e308, 1e308, -1e308]), Math.sumPrecise([1e308, 1e308]), Math.sumPrecise([-1e308, -1e308]), Math.sumPrecise([Infinity, -Infinity]), Math.sumPrecise([Infinity, 1]), Math.sumPrecise([NaN, Infinity])].join()", "1e+308,Infinity,-Infinity,NaN,Infinity,NaN"),
        ("Math.sumPrecise(new Set([1.5, 2.5])) + ',' + Math.sumPrecise.length", "4,1"),
        ("var closed = 0; var it = {[Symbol.iterator]() { return {next() { return {value: '1', done: false} }, return() { closed++; return {} }} }}; assertThrows(() => Math.sumPrecise(it), TypeError); assertThrows(() => Math.sumPrecise(), TypeError); assertThrows(() => Math.sumPrecise([1n]), TypeError); closed", "1"),
        ("[1.337, 65504, 65519.99, 65520, -1e9, 5.960464477539063e-8, 2.9802322387695312e-8, 2.980232238769532e-8, 1.00048828125, 1.00146484375, 6.097555160522461e-5].map(Math.f16round).join()", "1.3369140625,65504,65504,Infinity,-Infinity,5.960464477539063e-8,0,5.960464477539063e-8,1,1.001953125,0.00006097555160522461"),
        ("[Math.f16round(NaN), show(Math.f16round(-0)), show(Math.f16round(-1e-10)), Math.f16round.length].join()", "NaN,-0,-0,1"),
    ]);
}

#[test]
fn float16_array() {
    check(&[
        ("var f = new Float16Array([1.337, 70000, -0.5, NaN, 65519]); [Array.from(f).join(), Float16Array.BYTES_PER_ELEMENT, f.byteLength, Object.prototype.toString.call(f), Object.getPrototypeOf(Float16Array).name, Float16Array.length].join('|')", "1.3369140625,Infinity,-0.5,NaN,65504|2|10|[object Float16Array]|TypedArray|3"),
        ("var u = new Uint16Array(new Float16Array([1, -2, Infinity, 5.960464477539063e-8]).buffer); [...u].map(x => x.toString(16)).join()", "3c00,c000,7c00,1"),
        ("var dv = new DataView(new ArrayBuffer(4)); dv.setFloat16(0, 1.5); dv.setFloat16(2, 3.14159, true); [dv.getUint16(0), dv.getFloat16(0), dv.getFloat16(2, true), dv.getUint8(2)].join()", "15872,1.5,3.140625,72"),
        ("[...new Float16Array([3, -1, 2]).sort()].join() + ',' + new Float16Array(2).map((_, i) => i / 3).join(';')", "-1,2,3,0;0.333251953125"),
    ]);
}

#[test]
fn proxy_invariants() {
    check(&[
        ("var t = Object.freeze({a: 1}); new Proxy(t, {get() { return 2 }}).a", "TypeError: 'get' on proxy: the result must match a non-writable, non-configurable data property of the target"),
        ("var t = {}; Object.defineProperty(t, 'g', {get: undefined, set() {}}); assertThrows(() => new Proxy(t, {get() { return 1 }}).g, TypeError); new Proxy(t, {get() { return undefined }}).g", "undefined"),
        ("var t = {}; Object.defineProperty(t, 'a', {value: 1}); [assertThrows(() => 'a' in new Proxy(t, {has() { return false }}), TypeError).name, 'b' in new Proxy(t, {has() { return false }})].join()", "TypeError,false"),
        ("var t = Object.preventExtensions({a: 1}); [() => Object.keys(new Proxy(t, {ownKeys() { return ['a', 'b'] }})), () => Object.keys(new Proxy(t, {ownKeys() { return [] }})), () => Object.keys(new Proxy(Object.seal({x: 1}), {ownKeys() { return [] }}))].map(f => assertThrows(f, TypeError).name).join()", "TypeError,TypeError,TypeError"),
        ("Reflect.ownKeys(new Proxy({c: 1}, {ownKeys() { return ['z', 'y'] }})).join() + '|' + Reflect.ownKeys(new Proxy(Object.freeze({x: 1}), {ownKeys(t) { return Reflect.ownKeys(t) }})).join()", "z,y|x"),
        ("var t = Object.preventExtensions({}); [() => Object.isExtensible(new Proxy(t, {isExtensible() { return true }})), () => Object.preventExtensions(new Proxy({}, {preventExtensions() { return true }})), () => Object.getPrototypeOf(new Proxy(t, {getPrototypeOf() { return Array.prototype }})), () => Object.setPrototypeOf(new Proxy(t, {setPrototypeOf() { return true }}), Array.prototype)].map(f => assertThrows(f, TypeError).name).join()", "TypeError,TypeError,TypeError,TypeError"),
        ("[() => Object.getOwnPropertyDescriptor(new Proxy({}, {getOwnPropertyDescriptor() { return {value: 1, configurable: false} }}), 'x'), () => Object.getOwnPropertyDescriptor(new Proxy(Object.seal({x: 1}), {getOwnPropertyDescriptor() {}}), 'x'), () => Object.getOwnPropertyDescriptor(new Proxy(Object.preventExtensions({}), {getOwnPropertyDescriptor() { return {value: 1, configurable: true} }}), 'x')].map(f => assertThrows(f, TypeError).name).join()", "TypeError,TypeError,TypeError"),
        ("var t = {}; Object.defineProperty(t, 'w', {value: 1, writable: true}); [() => Object.defineProperty(new Proxy({}, {defineProperty() { return true }}), 'x', {value: 1, configurable: false}), () => Object.defineProperty(new Proxy(Object.preventExtensions({}), {defineProperty() { return true }}), 'x', {value: 1}), () => Object.defineProperty(new Proxy(t, {defineProperty() { return true }}), 'w', {writable: false})].map(f => assertThrows(f, TypeError).name).join()", "TypeError,TypeError,TypeError"),
        ("var t = Object.seal({a: 1}); [assertThrows(() => delete new Proxy(t, {deleteProperty() { return true }}).a, TypeError).name, delete new Proxy({a: 1}, {deleteProperty() { return true }}).a].join()", "TypeError,true"),
        ("'use strict'; var t = {}; Object.defineProperty(t, 'x', {value: 1}); assertThrows(() => { new Proxy(t, {set() { return true }}).x = 2 }, TypeError); new Proxy(t, {set() { return true }}).x = 1; 'ok'", "ok"),
    ]);
}

#[test]
fn resizable_and_transferable_buffers() {
    check(&[
        ("var b = new ArrayBuffer(4, {maxByteLength: 16}); var t = new Uint8Array(b); var f = new Uint8Array(b, 0, 4); var dv = new DataView(b); b.resize(8); var r1 = [t.length, f.length, dv.byteLength, b.byteLength, b.maxByteLength, b.resizable]; b.resize(2); var r2 = [t.length, f.length, f.byteOffset, f.byteLength, dv.byteLength]; r1.join() + '|' + r2.join()", "8,4,8,8,16,true|2,0,0,0,2"),
        ("var b = new ArrayBuffer(4); [b.resizable, b.maxByteLength, b.detached].join() + ',' + assertThrows(() => b.resize(2), TypeError).name", "false,4,false,TypeError"),
        ("var b = new ArrayBuffer(4, {maxByteLength: 8}); var dv = new DataView(b, 0, 4); b.resize(2); if (dv.byteLength !== 0 || dv.byteOffset !== 0) throw new Error('out-of-bounds DataView should report 0'); assertThrows(() => dv.getUint8(0), TypeError); assertThrows(() => b.resize(9), RangeError); assertThrows(() => new ArrayBuffer(8, {maxByteLength: 4}), RangeError); 'ok'", "ok"),
        ("var b = new ArrayBuffer(2, {maxByteLength: 8}); var u = new Uint8Array(b); u[1] = 5; b.resize(1); b.resize(4); [...u].join() + '|' + u.subarray(1).length + '|' + (b.resize(6), u.subarray(1).length)", "0,0,0,0|3|5"),
        ("var b = new ArrayBuffer(8); var u = new Uint8Array(b); u[0] = 7; var c = b.transfer(); [b.detached, b.byteLength, u.length, u.byteOffset, u[0], c.byteLength, new Uint8Array(c)[0], c.resizable].join()", "true,0,0,0,,8,7,false"),
        ("var b = new ArrayBuffer(4, {maxByteLength: 8}); new Uint8Array(b)[3] = 9; var c = b.transfer(6); var x = [c.resizable, c.maxByteLength, c.byteLength, new Uint8Array(c).join()]; var d = c.transferToFixedLength(2); x.concat([d.resizable, d.byteLength, c.detached, c.maxByteLength]).join('|')", "true|8|6|0,0,0,9,0,0|false|2|true|0"),
        ("var b = new ArrayBuffer(4); var u = new Uint8Array(b); b.transfer(); [() => b.slice(), () => b.transfer(), () => u.fill(1), () => { for (var x of u); }, () => new Uint8Array(u), () => new DataView(b)].map(f => assertThrows(f, TypeError).name).join()", "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError"),
        ("var b = new ArrayBuffer(4); b.transfer(); assertThrows(() => b.transfer(), TypeError); Object.keys(new Uint8Array(b)).length", "TypeError: Cannot perform this operation on a detached ArrayBuffer"),
    ]);
}

#[test]
fn uint8array_base64_hex() {
    check(&[
        ("[new Uint8Array([72, 101, 108, 108, 111]).toBase64(), new Uint8Array([251, 255]).toBase64({alphabet: 'base64url'}), new Uint8Array([1]).toBase64({omitPadding: true}), new Uint8Array([]).toBase64(), new Uint8Array([0, 15, 255]).toHex()].join('|')", "SGVsbG8=|-_8=|AQ||000fff"),
        ("[Uint8Array.fromBase64(' SGVs\\nbG8= ').join(), Uint8Array.fromBase64('-_8', {alphabet: 'base64url'}).join(), Uint8Array.fromHex('DEADbeef').join(), Uint8Array.fromBase64('Zm9vYg').join(), Object.getPrototypeOf(Uint8Array.fromHex('')) === Uint8Array.prototype].join('|')", "72,101,108,108,111|251,255|222,173,190,239|102,111,111,98|true"),
        ("var a = new Uint8Array(4); var r = a.setFromBase64('Zm9vYmFy'); var b = new Uint8Array(8); var s = b.setFromHex('0aff'); [r.read, r.written, a.join(), s.read, s.written, b.join(), Object.keys(r).join()].join('|')", "4|3|102,111,111,0|4|2|10,255,0,0,0,0,0,0|read,written"),
        ("var a = new Uint8Array(4); var e = assertThrows(() => a.setFromHex('01zz'), SyntaxError); a.join()", "1,0,0,0"),
        ("var r = new Uint8Array(4).setFromBase64('Zm9vYg', {lastChunkHandling: 'stop-before-partial'}); r.read + ',' + r.written", "4,3"),
        ("assertThrows(() => Uint8Array.fromBase64('Zm9vYg', {lastChunkHandling: 'strict'}), SyntaxError); assertThrows(() => Uint8Array.fromBase64('Zm9vYh==', {lastChunkHandling: 'strict'}), SyntaxError); assertThrows(() => Uint8Array.fromBase64('Z==='), SyntaxError); assertThrows(() => Uint8Array.fromBase64('ab+/', {alphabet: 'base64url'}), SyntaxError); assertThrows(() => Uint8Array.fromHex('abc'), SyntaxError); 'ok'", "ok"),
        ("assertThrows(() => Uint8Array.fromBase64(1), TypeError); assertThrows(() => Uint8Array.fromBase64('', {alphabet: 'x'}), TypeError); assertThrows(() => Uint8Array.fromBase64('', 1), TypeError); assertThrows(() => Uint8Array.prototype.toHex.call(new Uint8ClampedArray(1)), TypeError); typeof Uint8ClampedArray.prototype.toHex", "undefined"),
    ]);
}

#[test]
fn regex_scan_skipping_keeps_every_match() {
    // A failed leading loop lets the scan skip ahead, but not past a match
    // that a later start finds through captures or lookaround.
    check(&[
        (r"JSON.stringify(/(a*)b\1$/.exec('aaaba'))", r#"["aba","a"]"#),
        (r"'aaab'.search(/a*(?=b)b$/)", "0"),
        (r"'xxaay'.replace(/a*y/, '-')", "xx-"),
        (r"'text   '.replace(/\s+$/, '')", "text"),
        (r"/\p{L}+/u.test('é') + ',' + /\p{Script=Greek}/u.test('α') + ',' + /\p{Emoji}/u.test('😀') + ',' + /\p{Lu}/u.test('a')", "true,true,true,false"),
    ]);
}

/// With a local time zone set, the local methods of Date follow it (also
/// across the change to and from summer time), and UTC ones do not.
#[test]
fn date_in_a_local_time_zone() {
    slop_js::timezone::set_local(slop_js::timezone::TimeZone::from_rule("Europe/Stockholm", "CET-1CEST,M3.5.0,M10.5.0/3"));
    check(&[
        ("var d = new Date(Date.UTC(2026, 0, 15, 23, 30)); [d.getHours(), d.getDate(), d.getDay(), d.getUTCHours(), d.getUTCDate(), d.getTimezoneOffset()].join()", "0,16,5,23,15,-60"),
        ("var d = new Date(Date.UTC(2026, 6, 1, 12)); [d.getHours(), d.getTimezoneOffset(), d.toString()].join('|')", "14|-120|Wed Jul 01 2026 14:00:00 GMT+0200 (CEST)"),
        ("new Date(2026, 0, 15, 8, 30).toISOString() + '|' + new Date(2026, 6, 1).toISOString()", "2026-01-15T07:30:00.000Z|2026-06-30T22:00:00.000Z"),
        ("new Date('2026-01-15T08:30:00').toISOString() + '|' + new Date('2026-01-15').toISOString() + '|' + new Date('2026-01-15T08:30:00Z').getHours() + '|' + new Date('2026-01-15T08:30:00+05:00').toISOString()", "2026-01-15T07:30:00.000Z|2026-01-15T00:00:00.000Z|9|2026-01-15T03:30:00.000Z"),
        ("new Date('Jan 15, 2026 08:30').toISOString() + '|' + new Date('Thu, 15 Jan 2026 08:30:00 GMT').toISOString()", "2026-01-15T07:30:00.000Z|2026-01-15T08:30:00.000Z"),
        ("var d = new Date(2026, 2, 28, 12); d.setDate(29); var e = new Date(2026, 2, 29, 2, 30); [d.getHours(), d.getTimezoneOffset(), (d - new Date(2026, 2, 28, 12)) / 3600000, e.getHours()].join()", "12,-120,23,3"),
        ("var d = new Date(2026, 0, 31, 10); d.setMonth(6); d.setHours(0, 0, 0, 0); d.toISOString() + '|' + d.setUTCHours(5) + '|' + d.getHours()", "2026-07-30T22:00:00.000Z|1785387600000|7"),
        ("var d = new Date(2026, 5, 1, 9, 5); var again = new Date(d.toString()); (again - d) + '|' + d.toDateString() + '|' + d.toTimeString() + '|' + d.getYear()", "0|Mon Jun 01 2026|09:05:00 GMT+0200 (CEST)|126"),
        ("new Date(NaN).getTimezoneOffset() + '|' + new Date(NaN).getHours() + '|' + String(new Date(NaN))", "NaN|NaN|Invalid Date"),
    ]);
    slop_js::timezone::set_local(None);
    check(&[("new Date(2026, 6, 1, 12).toISOString() + '|' + new Date(0).getTimezoneOffset() + '|' + new Date(0).toString()", "2026-07-01T12:00:00.000Z|0|Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)")]);
}
