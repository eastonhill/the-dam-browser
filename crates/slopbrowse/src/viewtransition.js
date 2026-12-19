// Same-document & element-scoped view transitions (CSS View Transitions 1 & 2):
// `document.startViewTransition()`, `element.startViewTransition()`,
// `document.activeViewTransition`, `element.activeViewTransition`,
// `ViewTransition.prototype.transitionRoot`, `ViewTransitionTypeSet`,
// `:active-view-transition` / `:active-view-transition-type()`,
// capture of old/new named elements (`view-transition-name`, `match-element`,
// `view-transition-class`, `view-transition-group`), pseudo-element tree
// metadata, and Web Animations on the view-transition pseudo-elements.
//
// Like navigation.js this runs before prelude.js, which calls the function
// with what it needs.
Object.defineProperty(globalThis, '__viewTransitionModule', {
  configurable: true,
  value: function viewTransitionModule(deps) {
    'use strict';
    const { global, DOMException, defaultTimeline, setActive, setGroups, captureScope, getPseudoStyle, findKeyframes } = deps;
    const promiseThen = Promise.prototype.then;
    const markHandled = p => { promiseThen.call(p, undefined, () => {}); return p; };
    const token = Symbol('internal');
    const slots = new WeakMap();
    const slot = o => slots.get(o);
    // Stable auto/match-element names per Element.
    const matchElementIds = new WeakMap();
    let nextMatchId = 1;
    function matchElementName(el) {
      let id = matchElementIds.get(el);
      if (!id) {
        id = `-ua-match-element-${nextMatchId++}`;
        matchElementIds.set(el, id);
      }
      return id;
    }
    // How long the update callback may take before the transition is skipped.
    const UPDATE_TIMEOUT_MS = 4000;

    function deferred(realm) {
      const P = (realm && realm.Promise) || Promise;
      let resolve, reject;
      const promise = new P((res, rej) => { resolve = res; reject = rej; });
      return { promise, resolve, reject, settled: false };
    }
    function settle(d, ok, value) {
      if (d.settled) return;
      d.settled = true;
      (ok ? d.resolve : d.reject)(value);
    }

    function parseDurationMs(str, fallback) {
      if (!str || str === 'auto') return fallback;
      const first = String(str).split(',')[0].trim();
      if (first.endsWith('ms')) {
        const n = parseFloat(first);
        return Number.isFinite(n) ? Math.max(0, n) : fallback;
      }
      if (first.endsWith('s')) {
        const n = parseFloat(first);
        return Number.isFinite(n) ? Math.max(0, n * 1000) : fallback;
      }
      return fallback;
    }

    function parseDelayMs(str) {
      if (!str) return 0;
      const first = String(str).split(',')[0].trim();
      if (first.endsWith('ms')) { const n = parseFloat(first); return Number.isFinite(n) ? n : 0; }
      if (first.endsWith('s')) { const n = parseFloat(first); return Number.isFinite(n) ? n * 1000 : 0; }
      return 0;
    }

    function parseIterations(str) {
      if (!str) return 1;
      const first = String(str).split(',')[0].trim().toLowerCase();
      if (first === 'infinite') return Infinity;
      const n = parseFloat(first);
      return Number.isFinite(n) && n >= 0 ? n : 1;
    }

    // ViewTransitionTypeSet: a setlike<DOMString>. Changing it while the
    // transition is active changes what :active-view-transition-type()
    // matches.
    class ViewTransitionTypeSet {
      constructor(t, items, onChange) {
        if (t !== token) throw new TypeError('Illegal constructor');
        slots.set(this, { set: new Set(items), onChange });
      }
      get size() { return slot(this).set.size; }
      has(v) { return slot(this).set.has(String(v)); }
      add(v) { const s = slot(this); s.set.add(String(v)); s.onChange(); return this; }
      delete(v) { const s = slot(this); const r = s.set.delete(String(v)); s.onChange(); return r; }
      clear() { const s = slot(this); s.set.clear(); s.onChange(); }
      forEach(callback, thisArg) {
        if (typeof callback !== 'function') throw new TypeError("Failed to execute 'forEach' on 'ViewTransitionTypeSet': The callback provided as parameter 1 is not a function.");
        for (const v of slot(this).set) callback.call(thisArg, v, v, this);
      }
      values() { return slot(this).set.values(); }
      keys() { return slot(this).set.values(); }
      entries() { return slot(this).set.entries(); }
      [Symbol.iterator]() { return slot(this).set.values(); }
    }
    Object.defineProperty(ViewTransitionTypeSet.prototype, Symbol.toStringTag, { value: 'ViewTransitionTypeSet', configurable: true });

    class ViewTransition {
      constructor(t) { if (t !== token) throw new TypeError('Illegal constructor'); }
      get updateCallbackDone() { return slot(this).updateCallbackDone.promise; }
      get ready() { return slot(this).ready.promise; }
      get finished() { return slot(this).finished.promise; }
      get types() { return slot(this).types; }
      set types(v) {
        // [SameObject] setlike: assigning replaces the contents.
        const s = slot(this);
        const set = slot(s.types).set;
        set.clear();
        for (const x of v) set.add(String(x));
        slot(s.types).onChange();
      }
      get transitionRoot() {
        const s = slot(this);
        return s.scopeEl || s.doc.documentElement;
      }
      skipTransition() {
        const s = slot(this);
        if (s.phase !== 'done') skip(this, new s.realm.DOMException('Transition was skipped', 'AbortError'));
        return undefined;
      }
      // View Transitions 2: finished waits for these as well.
      waitUntil(promise) {
        const s = slot(this);
        if (s.phase === 'done') throw new s.realm.DOMException('The transition has finished.', 'InvalidStateError');
        s.waits.push(Promise.resolve(promise));
      }
    }
    Object.defineProperty(ViewTransition.prototype, Symbol.toStringTag, { value: 'ViewTransition', configurable: true });

    // The active transition of each scope (Document for document transitions,
    // Element for non-root element-scoped transitions).
    const active = new WeakMap();
    function scopeKey(doc, scopeEl) {
      if (!scopeEl || scopeEl === doc.documentElement) return doc;
      return scopeEl;
    }
    function activeOf(target) {
      if (!target) return null;
      if (target.nodeType === 9) return active.get(target) || null;
      const doc = target.ownerDocument;
      if (doc && target === doc.documentElement) return active.get(doc) || null;
      return active.get(target) || null;
    }
    function publish(key) {
      const t = active.get(key);
      setActive(key, t ? Array.from(slot(slot(t).types).set) : null);
    }

    // Capture all elements with a view-transition-name in `doc` / `scopeEl`.
    // Returns a Map<name, { el, rect, classes, group }> or null on duplicate name.
    function capture(doc, scopeEl) {
      const raw = captureScope(doc, scopeEl, matchElementName);
      const map = new Map();
      for (const entry of raw) {
        if (map.has(entry.name)) return null;
        map.set(entry.name, entry);
      }
      return map;
    }

    function encodeGroups(oldMap, newMap) {
      const names = [];
      const seen = new Set();
      if (oldMap) for (const n of oldMap.keys()) { if (!seen.has(n)) { seen.add(n); names.push(n); } }
      if (newMap) for (const n of newMap.keys()) { if (!seen.has(n)) { seen.add(n); names.push(n); } }
      const lines = [];
      for (const name of names) {
        const o = oldMap && oldMap.get(name);
        const n = newMap && newMap.get(name);
        const classes = (n && n.classes && n.classes.length) ? n.classes : (o && o.classes) || [];
        lines.push(`${name}\t${classes.join(' ')}\t${o ? '1' : '0'}\t${n ? '1' : '0'}`);
      }
      return { names, encoded: lines.join('\n') };
    }

    function createPseudoAnimations(transition, root, oldMap, newMap, groupNames) {
      const s = slot(transition);
      const anims = [];
      const doc = s.doc;
      const AnimationCtor = global.Animation;
      const KeyframeEffectCtor = global.KeyframeEffect;
      if (!AnimationCtor || !KeyframeEffectCtor || !root) return anims;

      const spawn = (pseudo, keyframes, duration, delay, easing, iterations, direction, fill, paused) => {
        try {
          const effect = new KeyframeEffectCtor(root, keyframes, {
            duration, delay, easing, iterations, direction, fill, pseudoElement: pseudo,
          });
          const anim = new AnimationCtor(effect, defaultTimeline ? defaultTimeline(doc) : (doc.timeline || global.document.timeline));
          if (paused) anim.pause();
          else anim.play();
          anims.push(anim);
        } catch (_) {}
      };

      const maybeAuthorAnim = (pseudo) => {
        const cs = getPseudoStyle(root, pseudo);
        if (!cs) return null;
        const rawNames = (cs.animationName || 'none').split(',').map(x => x.trim());
        const duration = parseDurationMs(cs.animationDuration, 0);
        const delay = parseDelayMs(cs.animationDelay);
        const easing = (cs.animationTimingFunction || 'ease').split(',')[0].trim() || 'ease';
        const iterations = parseIterations(cs.animationIterationCount);
        const direction = (cs.animationDirection || 'normal').split(',')[0].trim() || 'normal';
        const fill = (cs.animationFillMode || 'none').split(',')[0].trim() || 'none';
        const paused = ((cs.animationPlayState || 'running').split(',')[0].trim().toLowerCase() === 'paused');
        let spawnedAuthor = false;
        for (const animName of rawNames) {
          if (!animName || animName === 'none') continue;
          const kfs = findKeyframes(doc, animName);
          if (kfs && kfs.length) {
            spawn(pseudo, kfs, duration, delay, easing, iterations, direction, fill, paused);
            spawnedAuthor = true;
          }
        }
        return { duration, delay, easing, iterations, direction, fill, paused, spawnedAuthor };
      };

      // ::view-transition root pseudo-element (author animations only).
      maybeAuthorAnim('::view-transition');

      for (const name of groupNames) {
        const o = oldMap && oldMap.get(name);
        const n = newMap && newMap.get(name);

        // ::view-transition-group(name)
        const groupPseudo = `::view-transition-group(${name})`;
        const gInfo = maybeAuthorAnim(groupPseudo);
        if (gInfo && !gInfo.spawnedAuthor && o && n && gInfo.duration > 0) {
          const oR = o.rect, nR = n.rect;
          const kfs = [
            {
              width: `${oR.width}px`,
              height: `${oR.height}px`,
              transform: `matrix(1, 0, 0, 1, ${oR.x}, ${oR.y})`,
            },
            {
              width: `${nR.width}px`,
              height: `${nR.height}px`,
              transform: `matrix(1, 0, 0, 1, ${nR.x}, ${nR.y})`,
            },
          ];
          spawn(groupPseudo, kfs, gInfo.duration, gInfo.delay, gInfo.easing, gInfo.iterations, gInfo.direction, gInfo.fill, gInfo.paused);
        }

        // ::view-transition-image-pair(name)
        maybeAuthorAnim(`::view-transition-image-pair(${name})`);

        // ::view-transition-old(name)
        if (o) {
          const oldPseudo = `::view-transition-old(${name})`;
          const oInfo = maybeAuthorAnim(oldPseudo);
          if (oInfo && !oInfo.spawnedAuthor && oInfo.duration > 0) {
            spawn(oldPseudo, [{ opacity: 1 }, { opacity: 0 }], oInfo.duration, oInfo.delay, oInfo.easing, oInfo.iterations, oInfo.direction, oInfo.fill, oInfo.paused);
          }
        }

        // ::view-transition-new(name)
        if (n) {
          const newPseudo = `::view-transition-new(${name})`;
          const nInfo = maybeAuthorAnim(newPseudo);
          if (nInfo && !nInfo.spawnedAuthor && nInfo.duration > 0) {
            spawn(newPseudo, [{ opacity: 0 }, { opacity: 1 }], nInfo.duration, nInfo.delay, nInfo.easing, nInfo.iterations, nInfo.direction, nInfo.fill, nInfo.paused);
          }
        }
      }

      return anims;
    }

    function startViewTransition(doc, arg, realm, scopeEl) {
      realm = realm || global;
      const isScoped = !!(scopeEl && scopeEl !== doc.documentElement);
      const key = scopeKey(doc, scopeEl);
      const iface = isScoped ? 'Element' : 'Document';
      let callback = null, types = [];
      if (typeof arg === 'function') callback = arg;
      else if (arg !== undefined && arg !== null) {
        if (typeof arg !== 'object') throw new TypeError(`Failed to execute 'startViewTransition' on '${iface}': The provided value is not of type 'StartViewTransitionOptions'.`);
        const update = arg.update;
        if (update !== undefined && update !== null && typeof update !== 'function') throw new TypeError(`Failed to execute 'startViewTransition' on '${iface}': The provided callback is not a function.`);
        callback = update || null;
        const t = arg.types;
        if (t !== undefined && t !== null) {
          if (typeof t !== 'object' || typeof t[Symbol.iterator] !== 'function') throw new TypeError(`Failed to execute 'startViewTransition' on '${iface}': The provided value cannot be converted to a sequence.`);
          types = Array.from(t, String);
        }
      }
      const transition = new ViewTransition(token);
      const s = {
        doc,
        scopeEl: isScoped ? scopeEl : null,
        key,
        realm,
        callback,
        phase: 'pending-capture',
        waits: [],
        anims: [],
        oldMap: null,
        newMap: null,
        timer: null,
        updateCallbackDone: deferred(realm),
        ready: deferred(realm),
        finished: deferred(realm),
      };
      s.types = new ViewTransitionTypeSet(token, types, () => { if (active.get(key) === transition) publish(key); });
      slots.set(transition, s);
      markHandled(s.ready.promise);
      // A hidden document, one without a root element, or a disconnected scope element cannot transition.
      if (doc.visibilityState === 'hidden' || !doc.documentElement || (isScoped && !scopeEl.isConnected)) {
        skip(transition, new realm.DOMException('View transition was skipped because document visibility state is hidden or root is disconnected.', 'InvalidStateError'));
        return transition;
      }
      const current = active.get(key);
      if (current) skip(current, new (slot(current).realm.DOMException)('Skipped by a new transition.', 'AbortError'));
      active.set(key, transition);
      publish(key);
      // The old state is captured at the next rendering opportunity, and the
      // update callback runs in a task after that.
      global.requestAnimationFrame(() => {
        if (s.phase !== 'pending-capture') return;
        const captured = capture(doc, s.scopeEl);
        if (!captured) {
          skip(transition, new realm.DOMException('Unexpected duplicate view-transition-name', 'InvalidStateError'));
          return;
        }
        s.oldMap = captured;
        global.setTimeout(() => { if (s.phase === 'pending-capture') callUpdateCallback(transition); }, 0);
      });
      return transition;
    }

    // "Call the update callback".
    function callUpdateCallback(transition) {
      const s = slot(transition);
      if (s.phase === 'update-callback-called' || s.phase === 'animating') return;
      const skipped = s.phase === 'done';
      if (!skipped) s.phase = 'update-callback-called';
      let p;
      try { p = s.callback ? Promise.resolve(s.callback.call(undefined)) : Promise.resolve(); } catch (e) { p = Promise.reject(e); }
      if (!skipped) {
        s.timer = global.setTimeout(() => {
          if (s.phase === 'update-callback-called') skip(transition, new s.realm.DOMException('View transition update callback timed out.', 'TimeoutError'));
        }, UPDATE_TIMEOUT_MS);
      }
      promiseThen.call(p, () => {
        if (s.timer !== null) { global.clearTimeout(s.timer); s.timer = null; }
        settle(s.updateCallbackDone, true, undefined);
        activate(transition);
      }, reason => {
        if (s.timer !== null) { global.clearTimeout(s.timer); s.timer = null; }
        settle(s.updateCallbackDone, false, reason);
        if (s.phase === 'done') return;
        skip(transition, reason);
      });
    }

    // "Activate view transition": the new state is captured, pseudo-element
    // animations are created, ready resolves, and finished waits for animations.
    function activate(transition) {
      const s = slot(transition);
      if (s.phase === 'done') return;
      const captured = capture(s.doc, s.scopeEl);
      if (!captured) {
        skip(transition, new s.realm.DOMException('Unexpected duplicate view-transition-name', 'InvalidStateError'));
        return;
      }
      s.newMap = captured;
      const root = s.scopeEl || s.doc.documentElement;
      const { names, encoded } = encodeGroups(s.oldMap, s.newMap);
      if (root && setGroups) setGroups(root, encoded);
      s.phase = 'animating';
      s.anims = createPseudoAnimations(transition, root, s.oldMap, s.newMap, names);
      settle(s.ready, true, undefined);

      // Compute wait time from running (non-paused, finite) animations.
      const running = s.anims.filter(a => a.playState === 'running');
      if (running.length === 0) {
        // No running animations (e.g. animation: unset or all paused): if any
        // are paused, don't auto-finish immediately; otherwise finish next tick.
        const hasPaused = s.anims.some(a => a.playState === 'paused');
        if (!hasPaused) {
          global.setTimeout(() => {
            if (s.phase !== 'animating') return;
            promiseThen.call(Promise.all(s.waits), () => finish(transition), () => finish(transition));
          }, 0);
        }
        return;
      }
      const finPromises = running.map(a => a.finished.catch(() => {}));
      promiseThen.call(Promise.all(finPromises), () => {
        if (s.phase !== 'animating') return;
        promiseThen.call(Promise.all(s.waits), () => finish(transition), () => finish(transition));
      });
    }

    function cleanup(transition) {
      const s = slot(transition);
      for (const a of s.anims) {
        try { a.cancel(); } catch (_) {}
      }
      s.anims = [];
      const root = s.scopeEl || (s.doc && s.doc.documentElement);
      if (root && setGroups) setGroups(root, null);
    }

    // The animations ended ("clear view transition").
    function finish(transition) {
      const s = slot(transition);
      if (s.phase === 'done') return;
      s.phase = 'done';
      cleanup(transition);
      if (active.get(s.key) === transition) { active.delete(s.key); publish(s.key); }
      settle(s.finished, true, undefined);
    }

    // "Skip the view transition".
    function skip(transition, reason) {
      const s = slot(transition);
      if (s.phase === 'done') return;
      // The update callback still runs, once.
      if (s.phase === 'pending-capture') global.setTimeout(() => callUpdateCallback(transition), 0);
      cleanup(transition);
      if (active.get(s.key) === transition) { active.delete(s.key); publish(s.key); }
      s.phase = 'done';
      settle(s.ready, false, reason);
      // finished follows updateCallbackDone: fulfilled with undefined, or
      // rejected with its reason.
      promiseThen.call(s.updateCallbackDone.promise, () => settle(s.finished, true, undefined), r => settle(s.finished, false, r));
    }

    return { startViewTransition, activeViewTransition: activeOf, classes: { ViewTransition, ViewTransitionTypeSet } };
  },
});
