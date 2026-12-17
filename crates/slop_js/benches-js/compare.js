function t(name, f) { const a = Date.now(); const r = f(); console.log(name + "\t" + (Date.now() - a) + " ms\t" + r); }
t("loop+arith", () => { let s = 0; for (let i = 0; i < 3e7; i++) s = (s + i * 3) | 0; return s; });
t("calls(fib30)", () => { function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } return fib(30); });
t("props", () => { const o = { x: 1, y: 2, z: 3 }; let s = 0; for (let i = 0; i < 1e7; i++) { o.x = o.y + o.z; s += o.x; } return s; });
t("alloc", () => { let s = 0; for (let i = 0; i < 3e6; i++) { const p = { a: i, b: [i, i + 1] }; s += p.b[1] - p.a; } return s; });
t("array", () => { const a = []; for (let i = 0; i < 2e6; i++) a.push(i); return a.map(x => x * 2).filter(x => x % 3 == 0).reduce((p, c) => p + c, 0); });
t("strings", () => { let s = ""; for (let i = 0; i < 3e5; i++) s += i % 10; let n = 0; for (const part of s.split("7")) n += part.length; return n; });
t("map/set", () => { const m = new Map(); for (let i = 0; i < 1e6; i++) m.set("k" + (i % 5000), i); let s = 0; for (const v of m.values()) s += v; return s; });
t("regex", () => { const re = /(\d+)-(\w+)/g; const text = "12-ab 345-cde x 6-f ".repeat(20000); let n = 0; for (const m of text.matchAll(re)) n += m[1].length; return n; });
t("closures", () => { const fs = []; for (let i = 0; i < 1e6; i++) fs.push(() => i); let s = 0; for (const f of fs) s += f(); return s; });
t("typedarray", () => { const a = new Float64Array(1e6); for (let k = 0; k < 10; k++) for (let i = 0; i < a.length; i++) a[i] = a[i] * 0.5 + i; return a[999999] | 0; });
t("json", () => { const o = []; for (let i = 0; i < 1e5; i++) o.push({ id: i, name: "n" + i, tags: ["a", "b"] }); return JSON.parse(JSON.stringify(o)).length; });
t("try/class", () => { class P { constructor(x) { this.x = x; } get d() { return this.x * 2; } } let s = 0; for (let i = 0; i < 3e6; i++) { try { s += new P(i).d; } catch (e) {} } return s; });
